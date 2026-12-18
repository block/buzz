//! Bounded, writer-authoritative checks for admitted sockets on this relay.

use std::collections::HashMap;
use std::sync::Arc;

use buzz_core::CommunityId;
use futures_util::future::BoxFuture;
use futures_util::stream::{self, StreamExt};
use tokio::time::Instant as TokioInstant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{AppState, CommunityConnectionControl, CommunityConnectionRegistry, ConnectionManager};

/// Maximum time between authoritative rechecks for live member authorization.
pub const LIVE_AUTHORIZATION_REVALIDATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5);
/// A short database outage may preserve the most recent decision for this long.
pub(crate) const LIVE_AUTHORIZATION_DB_FAILURE_GRACE: std::time::Duration =
    std::time::Duration::from_secs(5);
/// Spread outage-driven closes across scans without extending the 30s budget.
const LIVE_AUTHORIZATION_OUTAGE_JITTER: std::time::Duration = std::time::Duration::from_secs(9);
/// A live session must not keep a stale authorization decision beyond this budget.
pub(crate) const LIVE_AUTHORIZATION_MAX_STALENESS: std::time::Duration =
    std::time::Duration::from_secs(30);
const LIVE_AUTHORIZATION_BATCH_SIZE: usize = 500;
const LIVE_AUTHORIZATION_QUERY_CONCURRENCY: usize = 4;
const LIVE_AUTHORIZATION_QUERY_TIMEOUT: std::time::Duration =
    buzz_db::LIVE_AUTHORIZATION_QUERY_TIMEOUT;
const LIVE_AUTHORIZATION_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
// Conservative schedule: allow grace and jitter plus a full current/next scan, the
// cadence, and one query deadline. Keep the documented session budget above it.
const LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS: u64 = LIVE_AUTHORIZATION_DB_FAILURE_GRACE
    .as_secs()
    + LIVE_AUTHORIZATION_OUTAGE_JITTER.as_secs()
    + LIVE_AUTHORIZATION_REVALIDATION_INTERVAL.as_secs()
    + 2 * LIVE_AUTHORIZATION_SCAN_TIMEOUT.as_secs()
    + LIVE_AUTHORIZATION_QUERY_TIMEOUT.as_secs();
const _: () = assert!(
    LIVE_AUTHORIZATION_WORST_CASE_STALENESS_SECS <= LIVE_AUTHORIZATION_MAX_STALENESS.as_secs()
);
fn live_authorization_failure_grace(connection_id: Uuid) -> std::time::Duration {
    // Connection IDs are server-generated random UUIDs. A stable offset means
    // repeated failures cannot move a session's cutoff or add timers per socket.
    let offset_ms = (connection_id.as_u128() % LIVE_AUTHORIZATION_OUTAGE_JITTER.as_millis()) as u64;
    LIVE_AUTHORIZATION_DB_FAILURE_GRACE + std::time::Duration::from_millis(offset_ms)
}

/// The only owner credentials that can confer membership; a stored link alone cannot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OwnerGrant {
    None,
    Tag,
    Token,
}

#[derive(Debug, Clone)]
pub(super) struct LiveAuthorizationRecord {
    pubkey: [u8; 32],
    owner_pubkey: Option<[u8; 32]>,
    owner_was_relay_member_at_admission: bool,
    owner_grant: OwnerGrant,
    route: crate::nip_fi_session::NipFiWsRoute,
    last_checked_at: TokioInstant,
}

/// One admitted socket and the policy facts captured when it was authorized.
#[derive(Debug, Clone)]
struct LiveAuthorizationSession {
    connection_id: Uuid,
    community_id: CommunityId,
    admission: LiveAuthorizationRecord,
}

impl CommunityConnectionControl {
    /// Mark the socket admitted after its final authoritative policy check.
    pub(crate) fn mark_live_authorized(
        &self,
        pubkey: [u8; 32],
        owner_pubkey: Option<[u8; 32]>,
        owner_was_relay_member_at_admission: bool,
        owner_grant: OwnerGrant,
        route: crate::nip_fi_session::NipFiWsRoute,
        checked_at: TokioInstant,
    ) {
        let mut slot = self
            .live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(LiveAuthorizationRecord {
            pubkey,
            owner_pubkey,
            owner_was_relay_member_at_admission,
            owner_grant,
            route,
            last_checked_at: checked_at,
        });
    }

    fn live_authorization(&self) -> Option<LiveAuthorizationRecord> {
        self.live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record_live_authorization_check(&self, checked_at: TokioInstant) {
        if self.cancel.is_cancelled() {
            return;
        }
        let mut slot = self
            .live_authorization
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = slot.as_mut() {
            record.last_checked_at = checked_at;
        }
    }
}

impl CommunityConnectionRegistry {
    fn live_authorization_sessions(&self) -> Vec<LiveAuthorizationSession> {
        self.connections
            .iter()
            .filter_map(|entry| {
                let (community_id, control) = entry.value();
                if control.cancel.is_cancelled() {
                    return None;
                }
                Some(LiveAuthorizationSession {
                    connection_id: *entry.key(),
                    community_id: *community_id,
                    admission: control.live_authorization()?,
                })
            })
            .collect()
    }

    fn record_live_authorization_check(
        &self,
        community_id: CommunityId,
        connection_id: Uuid,
        checked_at: TokioInstant,
    ) {
        if let Some(entry) = self.connections.get(&connection_id) {
            let (registered_community, control) = entry.value();
            if *registered_community == community_id {
                control.record_live_authorization_check(checked_at);
            }
        }
    }

    fn disconnect_live_authorization(
        &self,
        community_id: CommunityId,
        connection_id: Uuid,
        class: buzz_auth::DenialClass,
    ) -> bool {
        let Some(entry) = self.connections.get(&connection_id) else {
            return false;
        };
        let (registered_community, control) = entry.value();
        if *registered_community != community_id || control.cancel.is_cancelled() {
            return false;
        }
        let Some(record) = control.live_authorization() else {
            return false;
        };
        if record.route != crate::nip_fi_session::NipFiWsRoute::Audio {
            return false;
        }
        control.disconnect_live_authorization(record.route, class);
        true
    }
}

impl ConnectionManager {
    pub(super) fn disconnect_live_authorization(
        &self,
        community: CommunityId,
        conn_id: Uuid,
        class: buzz_auth::DenialClass,
    ) -> bool {
        let Some(entry) = self.connections.get(&conn_id) else {
            return false;
        };
        if entry.community_id != community || entry.cancel.is_cancelled() {
            return false;
        }

        let nip_fi = entry.nip_fi.read().is_ok_and(|issuer| issuer.is_some());
        if nip_fi {
            entry
                .community_control
                .manager_disconnect_nip_fi_with_class(&entry.terminal_ctrl_tx, class, |_| {});
        } else {
            entry
                .community_control
                .disconnect_live_authorization(crate::nip_fi_session::NipFiWsRoute::Root, class);
        }
        true
    }
}

impl AppState {
    /// Revalidate every authenticated root and audio socket against current
    /// community membership, agent ownership, and ban state.
    ///
    /// The loop bounds a scan to four concurrent writer queries, 500
    /// authorization targets per query, and five seconds total. It fails closed
    /// after a socket's bounded grace if no authoritative answer is available.
    pub async fn revalidate_live_authorizations(&self) -> usize {
        let db = self.db.clone();
        let lookup: LiveAuthorizationBatchLookup = Arc::new(move |targets| {
            let db = db.clone();
            Box::pin(async move { db.live_authorization_state_batch(&targets).await })
        });
        let report = revalidate_live_authorization_sessions(
            &self.community_connections,
            &self.conn_manager,
            self.config.require_relay_membership,
            self.config.allow_nip_oa_auth,
            &self.community_revalidator_cancel,
            lookup,
        )
        .await;
        if report.closed_sessions > 0 {
            tracing::info!(
                closed = report.closed_sessions,
                checked_targets = report.checked_targets,
                failed_targets = report.failed_targets,
                "closed live sessions whose current authorization could not be retained"
            );
        }
        report.closed_sessions
    }
}

type LiveAuthorizationBatchLookup = Arc<
    dyn Fn(
            Vec<buzz_db::LiveAuthorizationTarget>,
        ) -> BoxFuture<'static, buzz_db::Result<Vec<buzz_db::LiveAuthorizationState>>>
        + Send
        + Sync,
>;

#[derive(Debug, Clone, Copy)]
enum LiveAuthorizationFailure {
    Database,
    QueryTimeout,
    IncompleteResult,
    ScanTimeout,
}

impl LiveAuthorizationFailure {
    const fn label(self) -> &'static str {
        match self {
            Self::Database => "database_error",
            Self::QueryTimeout => "query_timeout",
            Self::IncompleteResult => "incomplete_result",
            Self::ScanTimeout => "scan_timeout",
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct LiveAuthorizationRevalidationReport {
    checked_targets: usize,
    failed_targets: usize,
    closed_sessions: usize,
    closed_for_db_failure: usize,
    scan_timed_out: bool,
}

/// Accept a batch only as a whole. Requests are unique, so equal lengths and
/// one row for every requested tuple exclude missing, duplicate and foreign rows.
fn complete_batch(
    batch: &[buzz_db::LiveAuthorizationTarget],
    rows: Vec<buzz_db::LiveAuthorizationState>,
) -> Option<HashMap<buzz_db::LiveAuthorizationTarget, buzz_db::LiveAuthorizationState>> {
    if rows.len() != batch.len() {
        return None;
    }
    let states: HashMap<_, _> = rows
        .into_iter()
        .map(|row| {
            let key = buzz_db::LiveAuthorizationTarget {
                community_id: row.community_id,
                pubkey: row.pubkey,
                session_owner_pubkey: row.session_owner_pubkey,
            };
            (key, row)
        })
        .collect();
    batch
        .iter()
        .all(|target| states.contains_key(target))
        .then_some(states)
}

async fn revalidate_live_authorization_sessions(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    require_relay_membership: bool,
    allow_nip_oa_auth: bool,
    cancel: &CancellationToken,
    lookup: LiveAuthorizationBatchLookup,
) -> LiveAuthorizationRevalidationReport {
    let started_at = TokioInstant::now();
    let scan_deadline = started_at + LIVE_AUTHORIZATION_SCAN_TIMEOUT;
    let sessions = registry.live_authorization_sessions();
    metrics::gauge!("buzz_live_authorization_sessions").set(sessions.len() as f64);
    if sessions.is_empty() {
        return LiveAuthorizationRevalidationReport::default();
    }

    let mut sessions_by_target: HashMap<_, Vec<_>> = HashMap::new();
    for session in sessions {
        sessions_by_target
            .entry(buzz_db::LiveAuthorizationTarget {
                community_id: session.community_id,
                pubkey: session.admission.pubkey,
                session_owner_pubkey: session.admission.owner_pubkey,
            })
            .or_default()
            .push(session);
    }
    let mut targets = sessions_by_target.keys().copied().collect::<Vec<_>>();
    targets.sort_by_cached_key(|target| {
        // A stale session that was omitted by a deadline keeps its previous
        // successful check time. Use the oldest socket for each target so a
        // newer sibling cannot keep that authorization behind the same tail.
        // Identity fields make equal-age targets deterministic.
        let oldest_check = sessions_by_target
            .get(target)
            .and_then(|sessions| {
                sessions
                    .iter()
                    .map(|session| session.admission.last_checked_at)
                    .min()
            })
            .unwrap_or(started_at);
        (
            oldest_check,
            target.community_id,
            target.pubkey,
            target.session_owner_pubkey,
        )
    });
    let batches = targets
        .chunks(LIVE_AUTHORIZATION_BATCH_SIZE)
        .map(|batch| batch.to_vec())
        .collect::<Vec<_>>();

    let mut outcomes = HashMap::with_capacity(targets.len());
    let batch_queries = stream::iter(batches.into_iter().map(|batch| {
        let lookup = Arc::clone(&lookup);
        async move {
            let checked_at = TokioInstant::now();
            let query = lookup(batch.clone());
            let result = tokio::time::timeout(LIVE_AUTHORIZATION_QUERY_TIMEOUT, query).await;
            (batch, checked_at, result)
        }
    }))
    .buffer_unordered(LIVE_AUTHORIZATION_QUERY_CONCURRENCY);
    tokio::pin!(batch_queries);

    let scan_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => return LiveAuthorizationRevalidationReport::default(),
        result = tokio::time::timeout_at(scan_deadline, async {
            while let Some((batch, checked_at, result)) = batch_queries.next().await {
                let (failure, label) = match result {
                    Ok(Ok(rows)) => {
                        if let Some(states) = complete_batch(&batch, rows) {
                            outcomes.extend(states.into_iter().map(|(key, row)| (key, Ok((row, checked_at)))));
                            continue;
                        }
                        tracing::error!(batch_size = batch.len(), "invalid live authorization batch");
                        (LiveAuthorizationFailure::IncompleteResult, "incomplete_result")
                    }
                    Ok(Err(error)) => (LiveAuthorizationFailure::Database, error.authorization_failure_class()),
                    Err(_) => (LiveAuthorizationFailure::QueryTimeout, "query_timeout"),
                };
                metrics::counter!("buzz_live_authorization_batches_total", "outcome" => label).increment(1);
                tracing::warn!(batch_size = batch.len(), error_class = label, "live authorization lookup failed");
                outcomes.extend(batch.into_iter().map(|key| (key, Err(failure))));
            }
        }) => result,
    };

    let mut report = LiveAuthorizationRevalidationReport {
        scan_timed_out: scan_result.is_err(),
        ..LiveAuthorizationRevalidationReport::default()
    };
    if report.scan_timed_out {
        metrics::counter!(
            "buzz_live_authorization_batches_total",
            "outcome" => "scan_timeout",
        )
        .increment(1);
        tracing::warn!(
            target_count = targets.len(),
            scan_budget_ms = LIVE_AUTHORIZATION_SCAN_TIMEOUT.as_millis() as u64,
            "live authorization revalidation exceeded its scan budget"
        );
    }
    for target in targets {
        let Some(sessions) = sessions_by_target.get(&target) else {
            continue;
        };
        match outcomes
            .remove(&target)
            .unwrap_or(Err(LiveAuthorizationFailure::ScanTimeout))
        {
            Ok((access, checked_at)) => {
                report.checked_targets += 1;
                let mut target_revoked = false;
                for session in sessions {
                    if live_authorization_allowed(
                        session,
                        &access,
                        require_relay_membership,
                        allow_nip_oa_auth,
                    ) {
                        registry.record_live_authorization_check(
                            session.community_id,
                            session.connection_id,
                            checked_at,
                        );
                    } else {
                        let closed = disconnect_live_authorization_session(
                            registry,
                            conn_manager,
                            session,
                            buzz_auth::DenialClass::AuthorizationDenied,
                        );
                        report.closed_sessions += usize::from(closed);
                        target_revoked |= closed;
                    }
                }
                metrics::counter!(
                    "buzz_live_authorization_targets_total",
                    "outcome" => if target_revoked { "revoked" } else { "allowed" },
                )
                .increment(1);
            }
            Err(failure) => {
                report.failed_targets += 1;
                metrics::counter!(
                    "buzz_live_authorization_targets_total",
                    "outcome" => failure.label(),
                )
                .increment(1);
                let now = TokioInstant::now();
                for session in sessions {
                    if now.saturating_duration_since(session.admission.last_checked_at)
                        < live_authorization_failure_grace(session.connection_id)
                    {
                        continue;
                    }
                    let closed = disconnect_live_authorization_session(
                        registry,
                        conn_manager,
                        session,
                        buzz_auth::DenialClass::AuthorizationUnavailable,
                    );
                    report.closed_sessions += usize::from(closed);
                    report.closed_for_db_failure += usize::from(closed);
                }
            }
        }
    }
    metrics::histogram!("buzz_live_authorization_scan_duration_seconds")
        .record(started_at.elapsed().as_secs_f64());
    if report.closed_for_db_failure > 0 {
        metrics::counter!("buzz_live_authorization_fail_closed_sessions_total")
            .increment(report.closed_for_db_failure as u64);
    }
    report
}

fn live_authorization_allowed(
    session: &LiveAuthorizationSession,
    access: &buzz_db::LiveAuthorizationState,
    require_relay_membership: bool,
    allow_nip_oa_auth: bool,
) -> bool {
    // A direct member stays authorized through its own membership. The
    // captured owner's prior membership is only a revocation signal for a
    // later roster removal, never a source of membership for the principal.
    // The first stored owner link also invalidates sockets admitted before
    // that link existed, matching materialize_nip_oa_owner's immediate
    // ownerless-session disconnect when a pod misses its fan-out.
    let admission = &session.admission;
    if session.community_id != access.community_id
        || admission.pubkey != access.pubkey
        || admission.owner_pubkey != access.session_owner_pubkey
        || (admission.owner_pubkey.is_none() && access.agent_owner_pubkey.is_some())
        || (admission.owner_grant != OwnerGrant::None
            && admission.owner_pubkey != access.agent_owner_pubkey)
        || access.banned
        || (admission.owner_was_relay_member_at_admission && !access.session_owner_is_relay_member)
    {
        return false;
    }
    if !(require_relay_membership || access.require_relay_membership) || access.relay_member {
        return true;
    }
    // A grant's captured and current owners matched above: only one roster read is needed.
    let delegation_enabled = match admission.owner_grant {
        OwnerGrant::Token => true,
        OwnerGrant::Tag => allow_nip_oa_auth,
        OwnerGrant::None => false,
    };
    delegation_enabled && admission.owner_pubkey.is_some() && access.session_owner_is_relay_member
}

fn disconnect_live_authorization_session(
    registry: &CommunityConnectionRegistry,
    conn_manager: &ConnectionManager,
    session: &LiveAuthorizationSession,
    class: buzz_auth::DenialClass,
) -> bool {
    match session.admission.route {
        crate::nip_fi_session::NipFiWsRoute::Root => conn_manager.disconnect_live_authorization(
            session.community_id,
            session.connection_id,
            class,
        ),
        crate::nip_fi_session::NipFiWsRoute::Audio => registry.disconnect_live_authorization(
            session.community_id,
            session.connection_id,
            class,
        ),
    }
}

#[cfg(test)]
mod tests;
