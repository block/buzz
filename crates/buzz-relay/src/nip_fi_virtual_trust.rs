//! Revocation for the NIP-FI virtual issuer: the live use check and closing
//! sockets whose grant was retired, through the existing NIP-FI disconnect
//! path.
//!
//! ```text
//! community edit / operator switch ──commit──▶ nip_fi_virtual_grants
//!   │ retired (issuer, principal, generation)        │ generation
//!   ├─▶ local disconnect_nip_fi scan                 ├◀─ admission captures it
//!   └─▶ NipFiDisconnect pubsub ─▶ peers' same scan   ├◀─ each WS REQ/EVENT/COUNT
//!                     poll every 30 s ─▶ same scan   └◀─ enqueue / release (in tx)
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

use buzz_db::nip_fi_virtual::RetiredGrant;
use tokio_util::sync::CancellationToken;

use crate::nip_fi_core::NipFiSession;
use crate::state::AppState;

/// Maximum interval between grant-table rescans on each pod, the backstop for
/// a missed peer notification.
const POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum downward jitter fraction applied to poll intervals after the first
/// tick, decorrelating pods across the fleet without exceeding
/// [`POLL_INTERVAL`].
const POLL_JITTER_FRACTION: f64 = 0.2;

/// Maximum number of concurrent Redis publishes in flight for one virtual
/// revocation batch.
const MAX_PUBLISH_CONCURRENCY: usize = 8;

/// Whether the virtual grant connection `conn_id` was admitted under still
/// carries its generation. `Ok(true)` for a JWT session or one not yet
/// authenticated, which this does not govern.
pub(crate) async fn live_grant_current(
    state: &AppState,
    conn_id: uuid::Uuid,
) -> Result<bool, buzz_db::DbError> {
    grant_current(state, state.conn_manager.virtual_grant(conn_id).as_ref()).await
}

/// Whether `grant` still carries its generation in shared storage; `Ok(true)`
/// when there is no virtual grant to check.
async fn grant_current(state: &AppState, grant: Option<&Grant>) -> Result<bool, buzz_db::DbError> {
    let Some((community, principal, generation)) = grant else {
        return Ok(true);
    };
    state
        .db
        .nip_fi_virtual_grant_current(buzz_db::Scope::Home(*community), principal, *generation)
        .await
}

/// A live virtual grant as `(community, principal, generation)`.
type Grant = (buzz_core::CommunityId, [u8; 32], i64);

/// An audio socket's admitted virtual grant, checked before each media frame
/// it sends or receives, the audio twin of the root per-frame gate.
#[derive(Clone)]
pub(crate) struct AudioLiveGrant {
    state: Arc<AppState>,
    control: crate::state::CommunityConnectionControl,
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
        let (principal, generation) = control.virtual_grant()?;
        Some(Self {
            state: Arc::clone(state),
            control: control.clone(),
            grant: (community, principal, generation),
        })
    }

    /// Whether the next frame may pass. A withdrawn grant closes the socket
    /// through the NIP-FI denial transition; a failed read drops the frame.
    pub(crate) async fn admits(&self) -> bool {
        match grant_current(&self.state, Some(&self.grant)).await {
            Ok(true) => true,
            Ok(false) => {
                self.control.disconnect_nip_fi();
                false
            }
            Err(error) => {
                tracing::warn!(%error, "nip-fi virtual grant read failed");
                false
            }
        }
    }
}

/// Lets the frame through when `gate` is absent or admits it.
pub(crate) async fn audio_frame_admitted(gate: Option<&AudioLiveGrant>) -> bool {
    match gate {
        Some(gate) => gate.admits().await,
        None => true,
    }
}

/// Close this pod's sockets admitted under `retired`, then tell peers to do
/// the same. Call after the retiring transaction commits.
///
/// Peer notifications run inside one spawned task with bounded concurrency so
/// disabling a large allowlist never fans out an unbounded number of tasks or
/// Redis publishes.
pub async fn revoke_virtual_grants(state: &Arc<AppState>, retired: &[RetiredGrant]) {
    if retired.is_empty() {
        return;
    }
    let closed = close_retired(state, retired);
    if closed > 0 {
        tracing::debug!(closed, "nip-fi virtual revocation: closed sessions");
    }
    let channel = crate::api::nip_fi::disconnect_publish_channel(state.config.nip_fi.mode);
    let pubsub = Arc::clone(&state.pubsub);
    let messages: Vec<_> = retired.iter().map(revocation_message).collect();
    state.nip_fi_publish_tasks.spawn(async move {
        publish_bounded(messages, MAX_PUBLISH_CONCURRENCY, |message| {
            let pubsub = Arc::clone(&pubsub);
            async move {
                pubsub
                    .publish_nip_fi_disconnect(channel, &message)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
        })
        .await;
    });
}

/// Publish a batch of revocation messages with bounded concurrency, logging
/// individual failures so one error never aborts the remaining notifications.
async fn publish_bounded<F, Fut>(
    messages: Vec<buzz_pubsub::NipFiDisconnect>,
    concurrency: usize,
    publish: F,
) where
    F: Fn(buzz_pubsub::NipFiDisconnect) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    use futures_util::stream::{self, StreamExt as _};
    stream::iter(messages)
        .for_each_concurrent(concurrency.max(1), |message| async {
            if let Err(e) = publish(message).await {
                // The poll closes peers' sockets; trust never waits on this.
                tracing::warn!("nip-fi virtual revocation: publish failed: {e}");
            }
        })
        .await;
}

/// The disconnect message for a retired grant. `until` is unused: a virtual
/// revocation keeps no deny entry, because the grant row is the authority.
pub(crate) fn revocation_message(grant: &RetiredGrant) -> buzz_pubsub::NipFiDisconnect {
    buzz_pubsub::NipFiDisconnect {
        issuer: grant.issuer.clone(),
        pubkey_bytes: grant.pubkey.to_vec(),
        until_unix: 0,
        until_unix_nanos: 0,
        revoke_through: None,
        virtual_generation: Some(grant.generation),
    }
}

/// Apply a peer's virtual revocation: the same scan as the origin pod's.
/// `None` when `message` is not a virtual revocation.
pub(crate) fn apply_virtual_revocation(
    state: &AppState,
    message: &buzz_pubsub::NipFiDisconnect,
) -> Option<usize> {
    let generation = message.virtual_generation?;
    let Ok(pubkey) = <[u8; 32]>::try_from(message.pubkey_bytes.as_slice()) else {
        return Some(0);
    };
    if !buzz_auth::nip_fi::virtual_issuer::is_virtual_issuer(&message.issuer) {
        return Some(0);
    }
    let grant = RetiredGrant {
        issuer: message.issuer.clone(),
        pubkey,
        generation,
    };
    Some(close_retired(state, std::slice::from_ref(&grant)))
}

/// Apply peers' virtual revocations on a pod without a deny map. A lag
/// rescans the grant table instead, since the dropped message is unknown.
pub(crate) async fn consume_revocations(
    state: &AppState,
    mut rx: tokio::sync::broadcast::Receiver<buzz_pubsub::NipFiDisconnect>,
) {
    use tokio::sync::broadcast::error::RecvError;
    loop {
        match rx.recv().await {
            Ok(message) => {
                apply_virtual_revocation(state, &message);
            }
            Err(RecvError::Lagged(_)) => {
                if let Err(e) = close_withdrawn_sessions(state).await {
                    tracing::warn!(error = %e, "nip-fi virtual revocation: rescan failed");
                }
            }
            Err(RecvError::Closed) => return,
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

/// Whether this pod currently holds any root or audio socket admitted under
/// a virtual grant.
fn has_virtual_sessions(state: &AppState) -> bool {
    let is_virtual =
        |session: &NipFiSession, proven: &[u8]| session.virtual_grant(proven).is_some();
    state.conn_manager.any_nip_fi_session(is_virtual)
        || state.community_connections.any_nip_fi_session(is_virtual)
}

/// Close every socket whose virtual grant no longer carries the generation it
/// was admitted under, reading the grant table once. Skips the database read
/// completely when this pod holds no virtual-grant sockets.
pub(crate) async fn close_withdrawn_sessions(state: &AppState) -> Result<usize, buzz_db::DbError> {
    if !has_virtual_sessions(state) {
        return Ok(0);
    }
    let active: HashSet<(String, [u8; 32], i64)> = state
        .db
        .nip_fi_virtual_grants()
        .await?
        .into_iter()
        .collect();
    Ok(close_where(state, |(issuer, principal, generation)| {
        !active.contains(&(issuer.to_owned(), principal, generation))
    }))
}

/// The existing NIP-FI disconnect scan on both registries, matching virtual
/// sessions by `(issuer, principal, generation)`.
fn close_where(state: &AppState, retired: impl Fn((&str, [u8; 32], i64)) -> bool) -> usize {
    let matches =
        |session: &NipFiSession, proven: &[u8]| session.virtual_grant(proven).is_some_and(&retired);
    state.conn_manager.disconnect_nip_fi_where(matches)
        + state.community_connections.disconnect_nip_fi_where(matches)
}

/// Delay before the next grant-table rescan.
///
/// The first tick waits the full [`POLL_INTERVAL`] (30 s); subsequent ticks
/// jitter down by up to 20% (`24..=30 s`), decorrelating pods across the fleet
/// while strictly preserving the 30 s upper bound.
fn poll_delay(first_tick: bool, jitter_unit: f64) -> Duration {
    if first_tick {
        return POLL_INTERVAL;
    }
    let scale = 1.0 - jitter_unit.clamp(0.0, 1.0) * POLL_JITTER_FRACTION;
    POLL_INTERVAL.mul_f64(scale)
}

/// Rescan sockets against the grant table at most every [`POLL_INTERVAL`], so
/// a pod that missed a notification still closes revoked sockets. Pods with no
/// virtual sessions skip the database read on each tick.
pub async fn run_virtual_trust_poller(state: Arc<AppState>, cancel: CancellationToken) {
    let mut first_tick = true;
    loop {
        let delay = poll_delay(first_tick, rand::random::<f64>());
        first_tick = false;
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
        match close_withdrawn_sessions(&state).await {
            Ok(0) => {}
            Ok(closed) => tracing::info!(closed, "nip-fi virtual poll: closed revoked sessions"),
            Err(e) => tracing::warn!(error = %e, "nip-fi virtual poll: grant read failed"),
        }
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

    /// A pod with no JWT command issuer has no deny map, yet its disconnect
    /// consumer still applies a peer's virtual revocation.
    /// Mutation: returning when the deny map is absent leaves the socket open.
    #[tokio::test]
    async fn consumer_without_deny_map_applies_peer_revocations() {
        let state = crate::state::tests::test_state().await;
        assert!(state.nip_fi_deny_map.is_none());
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
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let (_sub, sub_rx) = tokio::sync::watch::channel(buzz_pubsub::NipFiSubscription::default());
        let consumer = tokio::spawn(crate::api::nip_fi::run_nip_fi_disconnect_consumer(
            Arc::clone(&state),
            rx,
            sub_rx,
            Vec::new(),
        ));
        tx.send(revocation_message(&retired(block, 4)))
            .expect("send");
        tokio::time::timeout(std::time::Duration::from_secs(5), old.cancelled())
            .await
            .expect("peer revocation closes the retired socket");
        assert!(!fresh.is_cancelled());
        consumer.abort();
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
    /// Mutations: removing the `has_virtual_sessions` guard makes the idle and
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

    /// Retiring many grants spawns exactly one background publish task, and
    /// `publish_bounded` caps in-flight publishes at `MAX_PUBLISH_CONCURRENCY`
    /// while delivering every remaining message even when individual publishes
    /// fail.
    /// Mutations: spawning one task per grant fails the task-count assertion;
    /// removing the concurrency bound lets `max_in_flight` exceed the cap.
    #[tokio::test]
    async fn revoke_virtual_grants_bounds_tasks_and_publish_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let state = crate::state::tests::test_state().await;
        let batch: Vec<RetiredGrant> = (1u8..=20).map(|i| retired([i; 32], i64::from(i))).collect();
        revoke_virtual_grants(&state, &batch).await;
        assert_eq!(
            state.nip_fi_publish_tasks.len(),
            1,
            "a batch of retired grants must spawn one publish task, not one per grant"
        );
        state.nip_fi_publish_tasks.close();
        state.nip_fi_publish_tasks.wait().await;

        let messages: Vec<_> = batch.iter().map(revocation_message).collect();
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));

        publish_bounded(messages, MAX_PUBLISH_CONCURRENCY, |message| {
            let in_flight = Arc::clone(&in_flight);
            let max_in_flight = Arc::clone(&max_in_flight);
            let completed = Arc::clone(&completed);
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(current, Ordering::SeqCst);
                tokio::task::yield_now().await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                completed.fetch_add(1, Ordering::SeqCst);
                if message.virtual_generation.unwrap_or(0) % 3 == 0 {
                    Err("simulated redis publish failure".to_owned())
                } else {
                    Ok(())
                }
            }
        })
        .await;

        assert_eq!(completed.load(Ordering::SeqCst), batch.len());
        let observed_max = max_in_flight.load(Ordering::SeqCst);
        assert!(
            observed_max > 1 && observed_max <= MAX_PUBLISH_CONCURRENCY,
            "expected bounded concurrency in 2..={MAX_PUBLISH_CONCURRENCY}, got {observed_max}"
        );
    }

    /// The first poll waits the full 30 s interval; subsequent polls jitter
    /// strictly inside `[24s, 30s]` so pods decorrelate without exceeding the
    /// 30 s upper bound.
    #[test]
    fn poll_delay_preserves_first_tick_and_thirty_second_upper_bound() {
        for jitter in [-1.0, 0.0, 0.5, 1.0, 2.0] {
            assert_eq!(poll_delay(true, jitter), POLL_INTERVAL);
        }
        let min_expected = POLL_INTERVAL.mul_f64(1.0 - POLL_JITTER_FRACTION);
        assert_eq!(poll_delay(false, 0.0), POLL_INTERVAL);
        assert_eq!(poll_delay(false, 1.0), min_expected);
        assert_eq!(poll_delay(false, -0.5), POLL_INTERVAL);
        assert_eq!(poll_delay(false, 1.5), min_expected);
        let mid = poll_delay(false, 0.5);
        assert!(mid > min_expected && mid < POLL_INTERVAL);
    }
}
