//! Revocation for the NIP-FI virtual issuer: the live use check and closing
//! sockets whose grant was retired, through the existing NIP-FI disconnect
//! path.
//!
//! ```text
//! community edit / operator switch ──commit──▶ nip_fi_virtual_grants
//!   │ edit: (issuer, principal, generation)          │ generation
//!   │ disable: (issuer, generations ≤ through)       ├◀─ admission captures it
//!   ├─▶ local disconnect_nip_fi scan                 ├◀─ each WS REQ/EVENT/COUNT
//!   └─▶ one NipFiDisconnect on the main channel      └◀─ enqueue / release (in tx)
//!         ─▶ peers' same scan, in every mode
//!   poll every 24–30 s, and within 5 s of a reconnect or lag ─▶ same scan
//! ```
//!
//! The grant row is the only authority. A removal is in force once it
//! commits: the next request, REQ/EVENT and release refuse on every pod
//! without waiting for any notification. Closing idle sockets is asynchronous
//! and matches the retired generation, so a session admitted after a regrant
//! stays open.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use buzz_db::nip_fi_virtual::{RetiredGrant, RetiredIssuer};
use tokio_util::sync::CancellationToken;

use crate::nip_fi_core::NipFiSession;
use crate::state::AppState;

/// Maximum sleep before a grant-table scan. Scan time is additional.
const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum downward jitter of every rescan delay, decorrelating pods across
/// the fleet without exceeding [`POLL_INTERVAL`].
const POLL_JITTER_FRACTION: f64 = 0.2;

/// First retry delay after a failed grant read.
const RETRY_INITIAL: Duration = Duration::from_secs(1);

/// A requested rescan runs within this window.
const RESCAN_SPREAD: Duration = Duration::from_secs(5);

/// Whether the virtual grant connection `conn_id` was admitted under still
/// carries its generation, coalesced per community through the pod's zero-TTL
/// batcher. `Ok(true)` for a JWT session or one not yet authenticated, which
/// this does not govern.
pub(crate) async fn live_grant_current(state: &AppState, conn_id: uuid::Uuid) -> Result<bool, ()> {
    let Some((community, grant)) = state.conn_manager.virtual_grant(conn_id) else {
        return Ok(true);
    };
    state
        .nip_fi_virtual_grant_batcher
        .check(&state.db, community, grant)
        .await
}

/// Batch-check live virtual grants for a set of connection IDs, grouped by
/// community and deduplicated by principal through the pod's zero-TTL batcher.
///
/// Non-virtual connections return `Some(true)` with zero database I/O; revoked
/// virtual connections return `Some(false)`; database read errors return `None`
/// (fail closed).
pub(crate) async fn check_virtual_conns(
    state: &AppState,
    conn_ids: &[uuid::Uuid],
) -> std::collections::HashMap<uuid::Uuid, Option<bool>> {
    use std::collections::HashMap;

    let mut verdicts = HashMap::with_capacity(conn_ids.len());
    let mut by_community: HashMap<buzz_core::CommunityId, Vec<(uuid::Uuid, Grant)>> =
        HashMap::new();
    for &conn_id in conn_ids {
        match state.conn_manager.virtual_grant(conn_id) {
            Some((community, grant)) => {
                by_community
                    .entry(community)
                    .or_default()
                    .push((conn_id, grant));
            }
            None => {
                verdicts.insert(conn_id, Some(true));
            }
        }
    }
    for (community, entries) in by_community {
        let grants: Vec<Grant> = entries.iter().map(|(_, grant)| *grant).collect();
        let outcomes = state
            .nip_fi_virtual_grant_batcher
            .check_batch(&state.db, community, grants)
            .await;
        for ((conn_id, _), outcome) in entries.into_iter().zip(outcomes) {
            verdicts.insert(conn_id, outcome.ok());
        }
    }
    verdicts
}

/// A Client must remain unowned. A delegated session uses the owner's grant
/// and must not be judged as a Client of that same principal.
#[derive(Clone, Copy)]
pub(crate) struct Grant {
    principal: [u8; 32],
    generation: i64,
    client: bool,
}

impl Grant {
    pub(crate) fn from_session(session: &NipFiSession, proven: &[u8]) -> Option<Self> {
        let (_, principal, generation) = session.virtual_grant(proven)?;
        Some(Self {
            principal,
            generation,
            client: session.owner().is_none(),
        })
    }

    fn matches(self, row: &buzz_db::nip_fi_virtual::LiveGrant) -> bool {
        self.generation == row.generation && !(self.client && row.has_owner)
    }
}

mod audio_batch;
pub(crate) use audio_batch::{drain_audio_batch, AudioFrameVerdict, VirtualGrantBatcher};

/// An audio socket's admitted virtual grant, checked before each media frame
/// or drained frame batch it sends or receives, the audio twin of the root
/// per-frame gate.
#[derive(Clone)]
pub(crate) struct AudioLiveGrant {
    state: Arc<AppState>,
    control: crate::state::CommunityConnectionControl,
    community: buzz_core::CommunityId,
    grant: Grant,
}

impl AudioLiveGrant {
    /// The gate for a socket authenticated in `community`; `None` for a JWT
    /// or Off session, which this does not govern.
    pub(crate) fn new(
        state: &Arc<AppState>,
        community: buzz_core::CommunityId,
        control: &crate::state::CommunityConnectionControl,
    ) -> Option<Self> {
        let grant = control.virtual_grant()?;
        Some(Self {
            state: Arc::clone(state),
            control: control.clone(),
            community,
            grant,
        })
    }

    /// Check the socket's grant via the pod's zero-TTL community batcher. A
    /// withdrawn grant closes the socket through the NIP-FI denial transition;
    /// a failed read drops the frame(s) and keeps the socket open.
    pub(crate) async fn check(&self) -> AudioFrameVerdict {
        match self
            .state
            .nip_fi_virtual_grant_batcher
            .check(&self.state.db, self.community, self.grant)
            .await
        {
            Ok(true) => AudioFrameVerdict::Admitted,
            Ok(false) => {
                self.control.disconnect_nip_fi();
                AudioFrameVerdict::Revoked
            }
            Err(()) => AudioFrameVerdict::Unavailable,
        }
    }
}

/// Checks whether the frame (or drained frame batch) may pass when `gate` is
/// present; returns [`AudioFrameVerdict::Admitted`] for non-virtual sessions.
pub(crate) async fn audio_frame_admitted(gate: Option<&AudioLiveGrant>) -> AudioFrameVerdict {
    match gate {
        Some(gate) => gate.check().await,
        None => AudioFrameVerdict::Admitted,
    }
}

/// Close this pod's sockets admitted under a removed grant, then tell peers
/// to do the same. Call after the removing transaction commits.
pub fn revoke_virtual_grant(state: &Arc<AppState>, grant: &RetiredGrant) {
    revoke(state, revocation_message(grant));
}

/// Close this pod's sockets admitted under any grant a community disable
/// retired, then tell peers with one message for the whole list. Call after
/// the disabling transaction commits.
pub fn revoke_virtual_issuer(state: &Arc<AppState>, retired: &RetiredIssuer) {
    revoke(state, issuer_revocation(retired));
}

/// Apply `message` here exactly as a peer will, then publish it on the
/// channel every mode subscribes to: a virtual revocation is never a shadow
/// observation. Peers that miss it close the sockets on their next rescan.
fn revoke(state: &Arc<AppState>, message: buzz_pubsub::NipFiDisconnect) {
    let closed = apply_virtual_revocation(state, &message).unwrap_or(0);
    if closed > 0 {
        tracing::debug!(closed, "nip-fi virtual revocation: closed sessions");
    }
    let pubsub = Arc::clone(&state.pubsub);
    state.nip_fi_publish_tasks.spawn(async move {
        let channel = buzz_pubsub::conn_control::NIP_FI_DISCONNECT_CHANNEL;
        if let Err(e) = pubsub.publish_nip_fi_disconnect(channel, &message).await {
            // The rescan closes peers' sockets; trust never waits on this.
            tracing::warn!("nip-fi virtual revocation: publish failed: {e}");
        }
    });
}

/// The disconnect message for a removed grant. `until` is unused: a virtual
/// revocation keeps no deny entry, because the grant row is the authority.
pub(crate) fn revocation_message(grant: &RetiredGrant) -> buzz_pubsub::NipFiDisconnect {
    buzz_pubsub::NipFiDisconnect {
        issuer: grant.issuer.clone(),
        pubkey_bytes: grant.pubkey.to_vec(),
        until_unix: 0,
        until_unix_nanos: 0,
        revoke_through: None,
        virtual_generation: Some(grant.generation),
        virtual_through: None,
    }
}

/// The disconnect message for a community disable: every generation of the
/// issuer up to `through`. Generations come from one increasing sequence and
/// a disable retires all of the community's grants, so every generation at or
/// below `through` is retired and every later one is fresh.
pub(crate) fn issuer_revocation(retired: &RetiredIssuer) -> buzz_pubsub::NipFiDisconnect {
    buzz_pubsub::NipFiDisconnect {
        issuer: retired.issuer.clone(),
        pubkey_bytes: Vec::new(),
        until_unix: 0,
        until_unix_nanos: 0,
        revoke_through: None,
        virtual_generation: None,
        virtual_through: Some(retired.through),
    }
}

/// Apply a virtual revocation, the origin's or a peer's: the same scan on
/// every pod. `None` when `message` is not a virtual revocation.
pub(crate) fn apply_virtual_revocation(
    state: &AppState,
    message: &buzz_pubsub::NipFiDisconnect,
) -> Option<usize> {
    if message.virtual_generation.is_none() && message.virtual_through.is_none() {
        return None;
    }
    let issuer = message.issuer.as_str();
    if !buzz_auth::nip_fi::virtual_issuer::is_virtual_issuer(issuer) {
        return Some(0);
    }
    // Exactly one shape: a whole-issuer cutoff without a key, or one key's
    // generation. A mixed message closes nothing; the poll still applies.
    let key = <[u8; 32]>::try_from(message.pubkey_bytes.as_slice());
    let closed = match (message.virtual_through, message.virtual_generation, key) {
        (Some(through), None, _) if message.pubkey_bytes.is_empty() => {
            close_where(state, |(i, _, g)| i == issuer && g <= through)
        }
        (None, Some(generation), Ok(pubkey)) => {
            close_where(state, |grant| grant == (issuer, pubkey, generation))
        }
        _ => 0,
    };
    Some(closed)
}

/// Whether live subscription `s` may follow revocations this pod never
/// heard: each live epoch after the first, once. Epoch 1 is a boot
/// subscription confirmed at the first try, with no loss before it; any
/// later live epoch follows a loss, at boot or after, even one that
/// happened before the consumer started. `seen` is the last live epoch.
pub(crate) fn missed_revocations(seen: &mut u64, s: buzz_pubsub::NipFiSubscription) -> bool {
    if !s.live || s.epoch <= *seen {
        return false;
    }
    *seen = s.epoch;
    s.epoch > 1
}

/// Ask the poller for a prompt, fleet-spread rescan: a lost subscription or
/// a lag may have dropped a virtual revocation.
pub(crate) fn request_rescan(state: &AppState) {
    state.nip_fi_virtual_rescan.notify_one();
}

/// Apply peers' virtual revocations on a pod without a deny map, and request
/// a rescan after each lag and each reconnect. The first subscription needs
/// none: the poll covers sockets admitted while the pod booted.
pub(crate) async fn consume_revocations(
    state: &AppState,
    mut rx: tokio::sync::broadcast::Receiver<buzz_pubsub::NipFiDisconnect>,
    mut subscription: tokio::sync::watch::Receiver<buzz_pubsub::NipFiSubscription>,
) {
    use tokio::sync::broadcast::error::RecvError;
    let mut seen = 0;
    if missed_revocations(&mut seen, *subscription.borrow_and_update()) {
        request_rescan(state);
    }
    loop {
        tokio::select! {
            message = rx.recv() => match message {
                Ok(message) => {
                    apply_virtual_revocation(state, &message);
                }
                Err(RecvError::Lagged(_)) => request_rescan(state),
                Err(RecvError::Closed) => return,
            },
            changed = subscription.changed() => {
                if changed.is_err() {
                    return;
                }
                if missed_revocations(&mut seen, *subscription.borrow_and_update()) {
                    request_rescan(state);
                }
            }
        }
    }
}

/// Close root and audio sockets whose virtual grant is one of `retired`.
fn close_retired(state: &AppState, retired: &[RetiredGrant]) -> usize {
    let retired: HashSet<(&str, [u8; 32], i64)> = retired
        .iter()
        .map(|g| (g.issuer.as_str(), g.pubkey, g.generation))
        .collect();
    close_where(state, |grant| retired.contains(&grant))
}

/// Only reconcile generations present before the read. A new generation
/// admitted while the query runs must wait for its own snapshot.
pub(crate) async fn close_withdrawn_sessions(state: &AppState) -> Result<usize, buzz_db::DbError> {
    let mut local = HashSet::new();
    let mut collect = |session: &NipFiSession, proven: &[u8]| {
        if let Some((issuer, key, generation)) = session.virtual_grant(proven) {
            local.insert((issuer.to_owned(), key, generation));
        }
    };
    state.conn_manager.visit_nip_fi_sessions(&mut collect);
    state.community_connections.visit_nip_fi_sessions(collect);
    if local.is_empty() {
        return Ok(0);
    }
    let retired = state.db.withdrawn_virtual_grants(&local).await?;
    Ok(close_retired(state, &retired))
}

/// The existing NIP-FI disconnect scan on both registries, matching virtual
/// sessions by `(issuer, principal, generation)`.
fn close_where(state: &AppState, retired: impl Fn((&str, [u8; 32], i64)) -> bool) -> usize {
    let matches =
        |session: &NipFiSession, proven: &[u8]| session.virtual_grant(proven).is_some_and(&retired);
    state.conn_manager.disconnect_nip_fi_where(matches)
        + state.community_connections.disconnect_nip_fi_where(matches)
}

/// Delay before the next grant-table rescan: the 30 s poll after a success,
/// or a backoff from 1 s doubling to the poll after `failures` consecutive
/// read errors. Every delay, the first included, jitters down by up to 20%
/// so a restarted fleet spreads its scans and never exceeds the poll.
fn poll_delay(failures: u32, jitter_unit: f64) -> Duration {
    let base = match failures {
        0 => POLL_INTERVAL,
        n => RETRY_INITIAL
            .saturating_mul(1 << (n - 1).min(5))
            .min(POLL_INTERVAL),
    };
    base.mul_f64(1.0 - jitter_unit.clamp(0.0, 1.0) * POLL_JITTER_FRACTION)
}

/// Rescan sockets on a jittered schedule to catch missed peer notifications,
/// sooner when a consumer requests it. Pods with no virtual sessions skip
/// the database read.
pub async fn run_virtual_trust_poller(state: Arc<AppState>, cancel: CancellationToken) {
    let rescan = Arc::clone(&state.nip_fi_virtual_rescan);
    poll_loop(&rescan, &cancel, || close_withdrawn_sessions(&state)).await;
}

/// The poller's schedule around one `scan`.
async fn poll_loop<F, Fut>(rescan: &tokio::sync::Notify, cancel: &CancellationToken, mut scan: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<usize, buzz_db::DbError>>,
{
    let mut failures = 0;
    let mut next = tokio::time::Instant::now() + poll_delay(failures, rand::random());
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = rescan.notified() => {
                // Spread a fleet-wide reconnect's rescans.
                let soon = RESCAN_SPREAD.mul_f64(rand::random());
                next = next.min(tokio::time::Instant::now() + soon);
                continue;
            }
            () = tokio::time::sleep_until(next) => {}
        }
        match scan().await {
            Ok(closed) => {
                failures = 0;
                if closed > 0 {
                    tracing::info!(closed, "nip-fi virtual poll: closed revoked sessions");
                }
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                tracing::warn!(error = %e, failures, "nip-fi virtual poll: grant read failed");
            }
        }
        next = tokio::time::Instant::now() + poll_delay(failures, rand::random());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU8;
    use tokio::sync::Mutex;

    use buzz_core::CommunityId;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::*;
    use crate::state::{CommunityConnectionControl, ConnectionManager};

    const ISSUER: &str = "urn:buzz:nip-fi:allowlist:https://a.example.org";
    const OTHER: &str = "urn:buzz:nip-fi:allowlist:https://b.example.org";

    fn root(
        mgr: &ConnectionManager,
        proven: [u8; 32],
        session: NipFiSession,
    ) -> (Uuid, CancellationToken) {
        let conn_id = Uuid::new_v4();
        let cancel = CancellationToken::new();
        mgr.register(
            conn_id,
            mpsc::channel(8).0,
            mpsc::channel(8).0,
            mpsc::channel(1).0,
            None,
            cancel.clone(),
            CommunityId::from_uuid(Uuid::from_u128(0xa)),
            Arc::new(AtomicU8::new(0)),
            Arc::new(Mutex::new(HashMap::new())),
            3,
            CommunityConnectionControl::new(cancel.clone()),
        );
        mgr.set_authenticated_identity(conn_id, proven.to_vec(), Some(session));
        (conn_id, cancel)
    }

    fn audio(
        state: &AppState,
        proven: [u8; 32],
        session: NipFiSession,
    ) -> (CancellationToken, crate::state::CommunityConnectionGuard) {
        let cancel = CancellationToken::new();
        let control = CommunityConnectionControl::new(cancel.clone());
        control.set_proven_identity(proven.to_vec(), Some(session));
        let guard = state.community_connections.register(
            Uuid::new_v4(),
            CommunityId::from_uuid(Uuid::from_u128(0xa)),
            control,
        );
        (cancel, guard)
    }

    fn retired(pubkey: [u8; 32], generation: i64) -> RetiredGrant {
        RetiredGrant {
            issuer: ISSUER.to_owned(),
            pubkey,
            generation,
        }
    }

    /// A retired grant closes its signer's and its delegated agents' root and
    /// audio sockets, and only those admitted under the retired generation:
    /// a regranted session, another community's issuer and a JWT session of
    /// the same key stay open.
    /// Mutations: dropping the generation from `virtual_grant` closes the
    /// regranted sockets; matching the proven key only spares the agents.
    #[tokio::test]
    async fn retired_grant_closes_only_its_generation_on_root_and_audio() {
        let state = crate::state::tests::test_state().await;
        let (block, agent, other) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let mgr = &state.conn_manager;
        let (_, self_old) = root(mgr, block, NipFiSession::virtual_for_test(ISSUER, None, 7));
        let (_, agent_old) = root(
            mgr,
            agent,
            NipFiSession::virtual_for_test(ISSUER, Some(block), 7),
        );
        let (_, self_new) = root(mgr, block, NipFiSession::virtual_for_test(ISSUER, None, 9));
        let (_, agent_new) = root(
            mgr,
            agent,
            NipFiSession::virtual_for_test(ISSUER, Some(block), 9),
        );
        let (_, other_issuer) = root(mgr, block, NipFiSession::virtual_for_test(OTHER, None, 7));
        let (_, jwt) = root(mgr, block, NipFiSession::new(ISSUER, None));
        let (_, unrelated) = root(mgr, other, NipFiSession::virtual_for_test(ISSUER, None, 7));
        let (audio_old, _g1) = audio(
            &state,
            agent,
            NipFiSession::virtual_for_test(ISSUER, Some(block), 7),
        );
        let (audio_new, _g2) = audio(
            &state,
            block,
            NipFiSession::virtual_for_test(ISSUER, None, 9),
        );

        assert_eq!(close_retired(&state, &[retired(block, 7)]), 3);

        for closed in [&self_old, &agent_old, &audio_old] {
            assert!(closed.is_cancelled());
        }
        for open in [
            &self_new,
            &agent_new,
            &other_issuer,
            &jwt,
            &unrelated,
            &audio_new,
        ] {
            assert!(!open.is_cancelled());
        }
    }

    /// A peer applies a virtual revocation through the same scan, without the
    /// deny map, and the message survives the pubsub encoding.
    /// Mutation: dropping `virtual_generation` from the wire format makes the
    /// peer fall through to the deny map, which closes nothing here.
    #[tokio::test]
    async fn peer_revocation_round_trips_and_closes_the_retired_generation() {
        let state = crate::state::tests::test_state().await;
        let block = [1u8; 32];
        let (_, old) = root(
            &state.conn_manager,
            block,
            NipFiSession::virtual_for_test(ISSUER, None, 4),
        );
        let (_, fresh) = root(
            &state.conn_manager,
            block,
            NipFiSession::virtual_for_test(ISSUER, None, 5),
        );
        let wire = buzz_pubsub::encode_nip_fi_disconnect(&revocation_message(&retired(block, 4)))
            .expect("encode");
        let message = buzz_pubsub::decode_nip_fi_disconnect(&wire).expect("decode");

        assert_eq!(
            crate::api::nip_fi::apply_nip_fi_disconnect(&state, &message, chrono::Utc::now),
            crate::api::nip_fi::NipFiDisconnectApplyResult::VirtualRevoked(1)
        );
        assert!(old.is_cancelled());
        assert!(!fresh.is_cancelled());
    }

    /// A JWT-issuer message never takes the virtual path, even with a
    /// generation attached.
    #[tokio::test]
    async fn virtual_generation_on_a_jwt_issuer_closes_nothing() {
        let state = crate::state::tests::test_state().await;
        let key = [1u8; 32];
        let (_, jwt) = root(
            &state.conn_manager,
            key,
            NipFiSession::new("https://idp.example.org", None),
        );
        let mut message = revocation_message(&retired(key, 1));
        message.issuer = "https://idp.example.org".to_owned();
        assert_eq!(apply_virtual_revocation(&state, &message), Some(0));
        assert!(!jwt.is_cancelled());
    }

    /// The live gate reads the grant only for a virtual session: a JWT
    /// session passes without touching the database, and a virtual session
    /// whose grant cannot be read fails closed instead of passing.
    /// Mutation: returning `Ok(true)` before the read lets the virtual
    /// session through.
    #[tokio::test]
    async fn live_gate_reads_only_virtual_sessions_and_fails_closed() {
        let state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://u@127.0.0.1:1/x",
        )
        .await;
        let (jwt, _) = root(
            &state.conn_manager,
            [1u8; 32],
            NipFiSession::new("https://idp.example.org", None),
        );
        let (virt, _) = root(
            &state.conn_manager,
            [2u8; 32],
            NipFiSession::virtual_for_test(ISSUER, None, 7),
        );
        assert!(live_grant_current(&state, jwt).await.expect("no read"));
        assert!(live_grant_current(&state, virt).await.is_err());
    }

    /// A pod with no virtual sessions (empty, or holding only JWT root and
    /// audio sockets) skips the grant-table read completely; adding either a
    /// root or an audio virtual socket reaches the database.
    /// Mutations: removing the empty snapshot guard makes the idle and
    /// JWT cases error against the unreachable DB; dropping either registry
    /// makes that transport's virtual socket return `Ok(0)`.
    #[tokio::test]
    async fn close_withdrawn_sessions_skips_database_without_virtual_sessions() {
        let root_state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://u@127.0.0.1:1/x",
        )
        .await;
        assert_eq!(close_withdrawn_sessions(&root_state).await.unwrap(), 0);

        let _jwt_root = root(
            &root_state.conn_manager,
            [1u8; 32],
            NipFiSession::new("https://idp.example.org", None),
        );
        let (_jwt_audio_cancel, _jwt_audio_guard) = audio(
            &root_state,
            [2u8; 32],
            NipFiSession::new("https://idp.example.org", None),
        );
        assert_eq!(close_withdrawn_sessions(&root_state).await.unwrap(), 0);

        let _virt_root = root(
            &root_state.conn_manager,
            [3u8; 32],
            NipFiSession::virtual_for_test(ISSUER, None, 7),
        );
        assert!(
            close_withdrawn_sessions(&root_state).await.is_err(),
            "root virtual session must trigger the grant-table read"
        );

        let audio_state = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://u@127.0.0.1:1/x",
        )
        .await;
        let (_virt_audio_cancel, _virt_audio_guard) = audio(
            &audio_state,
            [4u8; 32],
            NipFiSession::virtual_for_test(ISSUER, None, 8),
        );
        assert!(
            close_withdrawn_sessions(&audio_state).await.is_err(),
            "audio virtual session must trigger the grant-table read"
        );
    }

    /// A community disable is one message: every generation of the issuer
    /// up to `through` closes on root and audio, here and on a peer after
    /// the wire round trip, while a later generation and another issuer's
    /// session stay open.
    /// Mutations: matching `g < through` spares the newest retired socket;
    /// dropping the issuer check closes the other community's session.
    #[tokio::test]
    async fn issuer_revocation_closes_every_retired_generation_once() {
        let state = crate::state::tests::test_state().await;
        let (block, agent) = ([1u8; 32], [2u8; 32]);
        let mgr = &state.conn_manager;
        let (_, oldest) = root(mgr, block, NipFiSession::virtual_for_test(ISSUER, None, 3));
        let (_, newest) = root(
            mgr,
            agent,
            NipFiSession::virtual_for_test(ISSUER, Some(block), 8),
        );
        let (audio_retired, _g1) = audio(
            &state,
            agent,
            NipFiSession::virtual_for_test(ISSUER, None, 5),
        );
        let (_, fresh) = root(mgr, block, NipFiSession::virtual_for_test(ISSUER, None, 9));
        let (_, other) = root(mgr, block, NipFiSession::virtual_for_test(OTHER, None, 3));
        let (_, jwt) = root(mgr, block, NipFiSession::new(ISSUER, None));
        let message = issuer_revocation(&RetiredIssuer {
            issuer: ISSUER.to_owned(),
            through: 8,
        });
        let wire = buzz_pubsub::encode_nip_fi_disconnect(&message).expect("encode");
        let decoded = buzz_pubsub::decode_nip_fi_disconnect(&wire).expect("decode");
        assert_eq!(decoded, message);

        assert_eq!(
            crate::api::nip_fi::apply_nip_fi_disconnect(&state, &decoded, chrono::Utc::now),
            crate::api::nip_fi::NipFiDisconnectApplyResult::VirtualRevoked(3)
        );
        for closed in [&oldest, &newest, &audio_retired] {
            assert!(closed.is_cancelled());
        }
        for open in [&fresh, &other, &jwt] {
            assert!(!open.is_cancelled());
        }
    }

    /// A message mixing the two shapes closes nothing: a cutoff with a key or
    /// a generation, or a key's generation without a 32-byte key.
    /// Mutation: letting `virtual_through` win closes every listed session.
    #[tokio::test]
    async fn mixed_revocation_shapes_close_nothing() {
        let state = crate::state::tests::test_state().await;
        let key = [1u8; 32];
        let (_, open) = root(
            &state.conn_manager,
            key,
            NipFiSession::virtual_for_test(ISSUER, None, 3),
        );
        let cutoff = issuer_revocation(&RetiredIssuer {
            issuer: ISSUER.to_owned(),
            through: 8,
        });
        let mut with_key = cutoff.clone();
        with_key.pubkey_bytes = key.to_vec();
        let mut with_generation = cutoff.clone();
        with_generation.virtual_generation = Some(3);
        let mut short_key = revocation_message(&retired(key, 3));
        short_key.pubkey_bytes.pop();
        for message in [with_key, with_generation, short_key] {
            assert_eq!(apply_virtual_revocation(&state, &message), Some(0));
        }
        assert!(!open.is_cancelled());
        assert_eq!(apply_virtual_revocation(&state, &cutoff), Some(1));
    }

    /// Only a live epoch after the first, and each one once, may have missed
    /// revocations; a loss before the consumer started still counts.
    /// Mutation: treating epoch 1 like the rest fails the boot case.
    #[test]
    fn missed_revocations_skips_only_a_first_try_boot_subscription() {
        let at = |epoch, live| buzz_pubsub::NipFiSubscription { epoch, live };
        let mut seen = 0;
        assert!(!missed_revocations(&mut seen, at(0, false)));
        assert!(
            !missed_revocations(&mut seen, at(1, true)),
            "boot at first try"
        );
        assert!(!missed_revocations(&mut seen, at(1, true)), "same epoch");
        assert!(!missed_revocations(&mut seen, at(2, false)));
        assert!(missed_revocations(&mut seen, at(3, true)), "reconnect");
        assert!(
            !missed_revocations(&mut seen, at(3, true)),
            "once per epoch"
        );
        let mut seen = 0;
        assert!(
            missed_revocations(&mut seen, at(2, true)),
            "boot after a failed try"
        );
        let mut seen = 0;
        assert!(
            missed_revocations(&mut seen, at(3, true)),
            "a drop before the consumer ran"
        );
    }

    /// A pod without a deny map asks the poller for a rescan on each lag and
    /// after each reconnect, including one before it started, but not for a
    /// first-try boot subscription, and still applies the messages it does
    /// receive.
    /// Mutations: dropping either `request_rescan` call leaves that wait
    /// hanging; requesting on the first subscription fails the quiet check.
    #[tokio::test]
    async fn consumer_without_deny_map_requests_rescans_after_lag_and_reconnect() {
        let state = crate::state::tests::test_state().await;
        assert!(state.nip_fi_deny_map.is_none());
        let rescan = Arc::clone(&state.nip_fi_virtual_rescan);
        let requested = || {
            let rescan = Arc::clone(&rescan);
            async move {
                tokio::time::timeout(Duration::from_secs(5), rescan.notified())
                    .await
                    .expect("rescan requested");
            }
        };
        let (_, kept) = root(
            &state.conn_manager,
            [1u8; 32],
            NipFiSession::virtual_for_test(ISSUER, None, 5),
        );
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let (sub, sub_rx) = tokio::sync::watch::channel(buzz_pubsub::NipFiSubscription::default());
        let consumer = tokio::spawn(crate::api::nip_fi::run_nip_fi_disconnect_consumer(
            Arc::clone(&state),
            rx,
            sub_rx,
            Vec::new(),
        ));
        let live = |live| {
            sub.send_modify(|s| {
                s.epoch += 1;
                s.live = live;
            })
        };
        live(true);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rescan.notified())
                .await
                .is_err(),
            "the first subscription requests no rescan"
        );

        // Overflow the one-slot channel before the consumer runs.
        for generation in 1..=3 {
            tx.send(revocation_message(&retired([1u8; 32], generation)))
                .expect("send");
        }
        requested().await;
        assert!(!kept.is_cancelled());

        live(false);
        tokio::task::yield_now().await;
        live(true);
        requested().await;
        tx.send(revocation_message(&retired([1u8; 32], 5)))
            .expect("send");
        tokio::time::timeout(Duration::from_secs(5), kept.cancelled())
            .await
            .expect("a received revocation still applies");
        consumer.abort();

        // The subscription dropped and came back before the consumer started.
        let (_tx, rx) = tokio::sync::broadcast::channel(1);
        let (sub, sub_rx) = tokio::sync::watch::channel(buzz_pubsub::NipFiSubscription {
            epoch: 3,
            live: true,
        });
        let consumer = tokio::spawn(crate::api::nip_fi::run_nip_fi_disconnect_consumer(
            Arc::clone(&state),
            rx,
            sub_rx,
            Vec::new(),
        ));
        requested().await;
        drop(sub);
        consumer.abort();
    }

    /// The poll delay is 30 s jittered down by at most 20% after a success,
    /// first tick included, and after `n` failed reads a backoff from 1 s
    /// doubling to the poll, jittered the same way.
    #[test]
    fn poll_delay_jitters_every_tick_and_backs_off_after_failures() {
        let s = Duration::from_secs;
        let floor = |d: Duration| d.mul_f64(1.0 - POLL_JITTER_FRACTION);
        for jitter in [-1.0, 0.0] {
            assert_eq!(poll_delay(0, jitter), POLL_INTERVAL);
        }
        for jitter in [1.0, 2.0] {
            assert_eq!(poll_delay(0, jitter), s(24));
        }
        let mid = poll_delay(0, 0.5);
        assert!(mid > s(24) && mid < POLL_INTERVAL);
        let backoff: Vec<_> = (1..=7).map(|n| poll_delay(n, 0.0)).collect();
        assert_eq!(backoff, [s(1), s(2), s(4), s(8), s(16), s(30), s(30)]);
        assert_eq!(poll_delay(1, 1.0), floor(s(1)));
        assert_eq!(poll_delay(u32::MAX, 1.0), s(24));
    }

    /// Driven by the real schedule on a paused clock: the first scan lands
    /// in the jittered 24–30 s window and differs between pods; a requested
    /// rescan runs within 5 s; a failed read retries after about 1 s, then
    /// about 2 s; success returns to the poll.
    /// Mutations: an unjittered first tick makes every pod scan at 30 s;
    /// ignoring the request or the failure waits a whole poll.
    #[tokio::test(start_paused = true)]
    async fn poller_spreads_first_scans_retries_failures_and_honors_requests() {
        use tokio::time::Instant;

        async fn first_scan() -> Duration {
            let rescan = tokio::sync::Notify::new();
            let cancel = CancellationToken::new();
            let start = Instant::now();
            let mut at = None;
            let scan = || {
                at.get_or_insert_with(Instant::now);
                cancel.cancel();
                async { Ok(0) }
            };
            poll_loop(&rescan, &cancel, scan).await;
            at.expect("scanned") - start
        }
        let mut firsts = Vec::new();
        for _ in 0..8 {
            let first = first_scan().await;
            assert!(first >= Duration::from_secs(24) && first <= POLL_INTERVAL);
            firsts.push(first);
        }
        firsts.dedup();
        assert!(
            firsts.len() > 1,
            "pods must not scan in lockstep: {firsts:?}"
        );

        let rescan = Arc::new(tokio::sync::Notify::new());
        let cancel = CancellationToken::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut script = vec![
            Ok(0),
            Ok(0),
            Err(buzz_db::DbError::InvalidData("down".into())),
            Err(buzz_db::DbError::InvalidData("down".into())),
            Ok(1),
            Ok(0),
        ]
        .into_iter();
        let poller = {
            let (rescan, cancel) = (Arc::clone(&rescan), cancel.clone());
            tokio::spawn(async move {
                poll_loop(&rescan, &cancel, || {
                    tx.send(Instant::now()).expect("record scan");
                    let result = script.next().unwrap_or(Ok(0));
                    async move { result }
                })
                .await;
            })
        };
        let between = |gap: Duration, low: f64, high: f64| {
            assert!(
                gap >= Duration::from_secs_f64(low) && gap <= Duration::from_secs_f64(high),
                "{gap:?} outside {low}..={high} s"
            );
        };
        let first = rx.recv().await.expect("scan");
        rescan.notify_one();
        let asked = Instant::now();
        let requested = rx.recv().await.expect("scan");
        between(requested - asked, 0.0, 5.0);
        let failed = rx.recv().await.expect("scan");
        between(failed - requested, 24.0, 30.0);
        let retry = rx.recv().await.expect("scan");
        between(retry - failed, 0.8, 1.0);
        let recovered = rx.recv().await.expect("scan");
        between(recovered - retry, 1.6, 2.0);
        let polled = rx.recv().await.expect("scan");
        between(polled - recovered, 24.0, 30.0);
        assert!(first < requested);
        cancel.cancel();
        poller.await.expect("poller exits on cancel");
    }
}
