//! Test-only barriers for NIP-FI B2 witness tests.
//!
//! Each function is a named production hook that is inert in production
//! (`#[cfg(test)]` guards ensure zero-cost at runtime) but acts as a
//! deterministic barrier in tests. A test arms the gate, dispatches work,
//! waits for the arrived notification, fires expiry, then releases the gate.
//!
//! Pattern (same as `publish_test_hooks` in `side_effects.rs`):
//! - `arm(community)` → `(arrived_rx, release_notify)`
//! - Production code calls `before_X(community).await`
//! - Test awaits `arrived_rx.await` → knows production reached the hook
//! - Test fires expiry
//! - Test calls `release_notify.notify_one()` → production proceeds
//!
//! Only one gate per community-slot is supported at a time (static Mutex<HashMap>).
//! Tests using different communities can run concurrently — each gets its own gate.
//! Tests using the same community must not run concurrently (they will interfere).
//!
//! # Per-witness mutation-red table
//!
//! Every witness listed below follows the same structure:
//!
//! | Witness | Hook location (production file:line) | One-line mutation | Failing assertion |
//! |---------|--------------------------------------|-------------------|-------------------|
//! | **W1** (auth barrier) | `handlers/auth.rs` — immediately before `acquire_effect()`, ahead of NIP-OA materialization and the AUTH commit | Delete `before_auth_commit(...)` call | `arrived_rx` times out → test panics |
//! | **W1** (auth barrier) | same | Remove `acquire_effect()` from auth.rs | `auth_state is NOT Authenticated` → assertion panics |
//! | **W1** (auth barrier) | same | Change gate to `off_mode` | same as above |
//! | **W2** (event barrier) | `handlers/event.rs:784` — immediately before `acquire_effect()` in event ingest path | Delete `before_event_ingest(...)` call | `arrived_rx` times out → test panics |
//! | **W2** (event barrier) | same | Remove `acquire_effect()` from event.rs | "session expired" OK(false) not sent → first `try_recv` panics |
//! | **W2** (event barrier) | same | Change gate to `off_mode` | same as above |
//! | **W3** (REQ barrier) | `handlers/req.rs:280` — immediately before `acquire_effect()` in REQ path | Delete `before_req_registration(...)` call | `arrived_rx` times out → test panics |
//! | **W3** (REQ barrier) | same | Remove `acquire_effect()` from req.rs | subscription IS inserted → `subs.is_empty()` panics |
//! | **W3** (REQ barrier) | same | Change gate to `off_mode` | same as above |
//! | **W4** (COUNT barrier) | `handlers/count.rs:112` — immediately before `acquire_effect()` in COUNT path | Delete `before_count_query(...)` call | `arrived_rx` times out → test panics |
//! | **W4** (COUNT barrier) | same | Remove `acquire_effect()` from count.rs | CLOSED message changes from "session expired" → assertion panics |
//! | **W4** (COUNT barrier) | same | Change gate to `off_mode` | no CLOSED sent → `try_recv` returns `Err` → assertion panics |
//! | **P1-a** (huddle-liveness REQ barrier) | `handlers/req.rs` — immediately before `acquire_effect()` in `filters_are_huddle_liveness_only` branch | Delete `before_liveness_req(...)` call | `arrived_rx` times out → test panics |
//! | **P1-a** (huddle-liveness REQ barrier) | same | Remove `acquire_effect()` from liveness branch | handler proceeds to `huddle_started_links` DB call → `liveness_query_counter` = 1 → `assert_eq!(count, 0)` panics |
//! | **P1-b** (agent-observer EVENT barrier) | `handlers/event.rs` — immediately before `acquire_effect()` in `KIND_AGENT_OBSERVER_FRAME` branch | Delete `before_observer_event(...)` call | `arrived_rx` times out → test panics |
//! | **P1-b** (agent-observer EVENT barrier) | same | Remove `acquire_effect()` from observer branch | handler proceeds to fan-out → OK(true, "") sent → `t.contains("session expired")` assertion panics |
//! | **W5** (audio B1 expired-at-pairing) | `audio/handler.rs`, B1 deadline check after NIP-42 auth | Remove the already-expired deadline check | frame text changes to "not a relay member" → byte assertion panics |
//! | **W6** (audio B1 mid-admission) | `audio/handler.rs`, biased `cancel.cancelled()` in auth select | Remove `_ = cancel.cancelled() => return` | handler proceeds to auth exchange; close assertion fires on 3s timeout |
//! | **B1-pre-auth** (audio already-expired pre-auth fast path) | `audio/handler.rs` — synchronous fast-path before NIP-42 challenge | Remove pre-auth already-expired block | challenge sent before denial → first received message is Text challenge → restricted frame never arrives → timeout panics |
//! | **B1-pre-auth** (audio already-expired pre-auth fast path) | same | Remove `denial_frame` send from fast-path | no restricted frame → timeout panics |
//! | **B1-pre-auth** (audio already-expired pre-auth fast path) | same | Remove `cancel.cancel()` from fast-path | `cancel_for_assert.is_cancelled()` panics |
//! | **P2-verify-fence** (audio verify_auth_event cancel fence) | `audio/handler.rs` — biased `select!` around `verify_auth_event` | Remove the select (bare `.await`) | verify completes post-cancel → pairing bookkeeping reached → `pairing_reached_after_cancel` counter > 0 → assertion panics |
//! | **P2-verify-fence** (audio verify_auth_event cancel fence) | same | Delete `before_auth_verify(...)` call | `arrived_rx` times out → test panics |
//! | **W7** (audio B3 expiry writer) | `nip_fi_session::spawn_nip_fi_expiry_task`, audio enqueue | Delete the audio denial enqueue | `frames[0]` is not the expected restricted JSON → assertion panics |
//! | **W8** (audio membership barrier) | `audio/handler.rs:1572` — entry of `check_membership_for_admission` | Delete `before_membership_check(...)` call | `arrived_rx` times out → test panics |
//! | **W8** (audio membership barrier) | same | Move hook to after `state.db.get_channel()` | DB error fires before hook on lazy pool → `arrived_rx` times out |
//! | **W9** (audio participant-commit barrier) | `audio/handler.rs:1796` — between uncommitted 48101 insert and `acquire_effect()` | Delete `before_participant_commit(...)` call | `arrived_rx` times out — test panics |
//! | **W9** (audio participant-commit barrier) | same | Remove `tx.rollback()` from `SessionExpired` branch | sqlx rolls back on drop regardless — mutation does NOT change test outcome (explicit rollback is belt-and-suspenders); covered by W9C instead |
//! | **W9** (audio participant-commit barrier) | same | Remove `acquire_effect()` entirely | commit proceeds despite cancel — row committed — row-count assertion panics |
//! | **W10** (concurrent committers, different pubkeys) | same as W9 | Delete `before_participant_commit(...)` call | `arrived_rx` times out — test panics |
//! | **W10** (concurrent committers, different pubkeys) | same | Remove `acquire_effect()` from `commit_participant_join` | second task commits too — two rows present — row-count assertion panics |
//! | **W10-reaffirm** (same pubkey twice) | same as W9 | Delete `before_participant_commit(...)` call | `arrived_rx` times out — test panics |
//! | **CW5** (AutoAddRequired joint-tx rollback) | `audio/handler.rs` — `before_participant_commit` fires after BOTH membership insert AND 48101 insert are in the uncommitted tx | Delete `before_participant_commit(...)` call | `arrived_rx` times out — test panics |
//! | **CW5** (AutoAddRequired joint-tx rollback) | same | Remove `acquire_effect()` from `commit_participant_join` | both rows committed — membership row-count assertion panics |
//! | **CW5** (AutoAddRequired joint-tx rollback) | same | Change `membership_admission` to `Existing` | auto-add path never entered; membership seam not covered — test fails at isolation |
//! | **CW5-variant** (concurrent external membership add) | `audio/handler.rs` — `before_membership_lock` fires in `commit_participant_join` immediately before the channel membership locks | Delete `before_membership_lock(...)` call | `arrived_rx` times out — test panics |
//! | **CW5-variant** (concurrent external membership add) | same | Remove the `still_absent` re-read and always insert | external membership may be double-written (ON CONFLICT behaviour) — re-read path is the contract seam; removing it bypasses the contract |
//! | **CW5-variant** (concurrent external membership add) | same | Remove the `if still_absent { insert }` guard | same as above — auto-add fires unconditionally alongside the external row |
//! | **CW8** (post-add_peer cancel → cleanup) | `audio/handler.rs` — `after_add_peer` fires immediately after `room.add_peer` succeeds and before `check_cancel!(cleanup:...)` | Delete `after_add_peer(...)` call | `arrived_rx` times out — test panics |
//! | **CW8** (post-add_peer cancel → cleanup) | same | Delete `room.remove_peer(peer_id)` from cleanup block | room is non-empty — `room.is_empty()` assertion panics |
//! | **CW8** (post-add_peer cancel → cleanup) | same | Move `after_add_peer` hook to before `room.add_peer` | cancel fires before add_peer — check_cancel! exits without cleanup arm — room empty but hook fired at wrong seam |
//! | **CW10** (commit-won/quiescence: expiry blocked at barrier) | `audio/handler.rs` — `after_participant_fanout` fires after `tx.commit()` + fan-out, before `_permit` drops | Delete `after_participant_fanout(...)` call | `arrived_rx` times out — test panics |
//! | **CW10** (commit-won/quiescence: expiry blocked at barrier) | same | Remove `acquire_effect()` from `commit_participant_join` | permit never held — expiry completes before hook fires — `expire_done` is true before check — "expiry must be blocked" assertion panics |
//! | **CW10-full** (full-handler lifecycle: committed join → exactly one 48102) | `audio/handler.rs` — full `handle_active_audio_connection` via WS; hook at `after_participant_fanout`, then disconnect triggers normal teardown | Remove `emit_participant_event(48102, ...)` from handler epilogue | 48102 count stays 0 — assertion panics |
//! | **CW10-full** (full-handler lifecycle) | same | Remove `room.remove_peer_and_check_ended` from teardown | room entry persists — `audio_rooms.get()` returns Some — room assertion panics |
//! | **CW6** (guard-level: unattached lease released on pre-commit exit) | `audio/handler.rs` — `HuddleAdmissionGuard::release_before_commit` with injected `CountingDir` double (no Redis/mesh required) | Remove `if let Some((lease, directory)) = self.lease.take()` block from `release_before_commit` | `directory.release()` never called — `release_calls` stays 0 — assertion panics |
//! | **CW6** (guard-level: unattached lease released on pre-commit exit) | same | Short-circuit `release_before_commit` to return immediately before the lease block | same as above — `release_calls` stays 0 — assertion panics |
//! | **CW7** (guard-level: clean close sent on remote stream pre-commit exit) | `audio/handler.rs` — `HuddleAdmissionGuard::release_before_commit` with injected `RecordingSend` stub MeshStream + `RemoteHuddleSession::for_test` | Remove `if let (Some(session), Some(ref mut stream)) = ...` block from `release_before_commit` | `send_frame` never called — `goodbye_sent` is false — assertion panics |
//! | **CW7** (guard-level: clean close sent on remote stream pre-commit exit) | same | Swap `UnregisterPeer` and `Goodbye` frame order in `send_clean_close` | frames recorded in wrong order — assertion on Goodbye position panics |
//!
//! # Teardown ordering (quiescence citations)
//!
//! The quiescence requirement from the contract (e5bc0382): the expiry task must complete
//! (i.e., acquire and release the write guard after cancellation) before subscription/peer
//! cleanup runs. This prevents post-`remove_connection` subscription leaks.
//!
//! **Root WS** (`connection.rs:449-453`):
//! ```text
//! if let Some(task) = nip_fi_expiry_task { let _ = task.await; }  // line 449
//! for removed in state.sub_registry.remove_connection(...)  // line 453 — after expiry
//! ```
//!
//! **Audio WS** (`audio/handler.rs:1128-1138`):
//! ```text
//! if let Some(expiry_task) = nip_fi_audio_expiry_task { let _ = expiry_task.await; }  // line 1128
//! room.remove_peer_and_check_ended(peer_id)  // line 1138 — after expiry
//! ```
//!
//! **Pre-existing cleanup helpers** (audio expiry path):
//! - `send_clean_close` (`audio/join.rs`) — sends WS close frame for remote session path
//! - `cleanup_if_empty` (`audio/rooms.rs`) — removes room when peer count drops to zero
//! - `room.remove_peer` (`audio/room.rs`) — removes peer from in-memory room roster

use buzz_core::CommunityId;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::{oneshot, Notify};

struct Gate {
    arrived: oneshot::Sender<()>,
    release: Arc<Notify>,
}

macro_rules! make_hook {
    ($mod_name:ident, $fn_name:ident) => {
        pub(crate) mod $mod_name {
            use super::*;

            // Keyed by CommunityId so concurrent tests with different communities
            // can arm independent gates without overwriting each other.
            static GATE: LazyLock<Mutex<HashMap<CommunityId, Gate>>> =
                LazyLock::new(|| Mutex::new(HashMap::new()));

            /// Arm a one-shot barrier for `community`.
            ///
            /// Returns `(arrived_rx, release)`. Await `arrived_rx` to know when
            /// the production code has reached this hook; call `release.notify_one()`
            /// to let it continue.
            pub(crate) fn arm(community: CommunityId) -> (oneshot::Receiver<()>, Arc<Notify>) {
                let (tx, rx) = oneshot::channel();
                let release = Arc::new(Notify::new());
                GATE.lock().unwrap().insert(
                    community,
                    Gate {
                        arrived: tx,
                        release: release.clone(),
                    },
                );
                (rx, release)
            }

            /// Remove an armed barrier that production code never reached.
            #[allow(dead_code)]
            pub(crate) fn disarm(community: CommunityId) {
                GATE.lock().unwrap().remove(&community);
            }

            pub(crate) async fn trigger(community: CommunityId) {
                let gate = GATE.lock().unwrap().remove(&community);
                if let Some(g) = gate {
                    let _ = g.arrived.send(());
                    g.release.notified().await;
                }
            }
        }

        pub(crate) async fn $fn_name(community: CommunityId) {
            $mod_name::trigger(community).await;
        }
    };
}

make_hook!(community_registration_hook, before_community_registration);
make_hook!(auth_commit_hook, before_auth_commit);
make_hook!(event_ingest_hook, before_event_ingest);
make_hook!(req_registration_hook, before_req_registration);
make_hook!(count_query_hook, before_count_query);
make_hook!(liveness_req_hook, before_liveness_req);
make_hook!(observer_event_hook, before_observer_event);
// `before_req_history` / `before_search_query`: fire inside the read-only
// delivery raced against gate cancellation in `handle_req`, after the permit
// (and, for REQ, registration). Stalling here stands in for a stalled read.
make_hook!(req_history_hook, before_req_history);
make_hook!(search_query_hook, before_search_query);

// ── Audio NIP-42 verify_auth_event fence hook ──────────────────────────────
// `before_auth_verify`: fires in `audio/handler.rs` immediately before the
// biased `select!` that fences `verify_auth_event` against `cancel.cancelled()`.
// Arms expiry here → proves that a cancellation fired while verification is in
// flight prevents pairing bookkeeping from being reached.
make_hook!(audio_auth_verify_hook, before_auth_verify);

// `after_virtual_verify`: fires in HTTP admission after a virtual-issuer event
// verified and its `verified` trace step was recorded, immediately before the
// grant and stored-owner recheck. Removing a grant here must still refuse.
make_hook!(virtual_verify_hook, after_virtual_verify);

// ── Audio B1 hooks ─────────────────────────────────────────────────────────
// `before_membership_check`: fires between NIP-42 pairing and the membership
// DB read inside `check_membership_for_admission`. Arms expiry here → proves
// that a cancellation before membership check produces zero DB side effects.
//
// `before_membership_lock`: fires in `commit_participant_join` (all paths),
// immediately before the membership locks of the huddle and its parent. Arms an external
// membership insert here → proves that a concurrent add is observed by the
// re-read and the auto-add insert is skipped, leaving membership preserved.
//
// `before_participant_commit`: fires between the 48101 insert and the
// `acquire_effect()` + `tx.commit()` inside `commit_participant_join`. Arms
// expiry here → proves that a cancellation before the permit acquisition
// rolls back the transaction and produces zero post-expiry 48101/membership
// writes.
//
// `after_participant_fanout`: fires inside `commit_participant_join` after the
// 48101 is committed AND fan-out is complete but BEFORE `_permit` drops.
// Used by CW10: arms expiry here → proves expiry is blocked at the write
// guard while the permit is held; releasing the hook drops the permit and
// unblocks expiry.
//
// `after_add_peer`: fires in `handle_active_audio_connection` immediately
// after a successful `room.add_peer` call and before the subsequent
// `check_cancel!` fence. Arms cancel here → proves the cleanup branch
// (`room.remove_peer` + `cleanup_if_empty`) runs before the handler returns.
make_hook!(audio_membership_check_hook, before_membership_check);
// `before_git_membership`: fires in the Git transport after NIP-FI admission,
// immediately before the relay membership lookup. Closing the pool here makes
// that lookup fail with the tenant already bound.
make_hook!(git_membership_hook, before_git_membership);
// `before_git_swap`: fires in the governed land after the decision, under the
// land's locks, immediately before the row swap. An assertion that lapses
// here was live at the door and must still refuse the swap.
make_hook!(git_swap_hook, before_git_swap);
// `before_git_cache_advance`: fires when a write's load advances a cache at
// the chain bound, under the advance's lease, before its CAS. Moving the
// pointer here makes that CAS lose.
make_hook!(git_cache_advance_hook, before_git_cache_advance);
// `after_git_read_picked`: fires when a read door has picked what it shows:
// a Git door before its decision, a state door under its decision's locks,
// before it commits.
make_hook!(git_read_picked_hook, after_git_read_picked);
// `after_git_read_held`: fires when a Git door's read is decided, under its
// decision's locks, before it is recorded and commits.
make_hook!(git_read_held_hook, after_git_read_held);
// `after_git_read_decided`: fires when a read is decided and committed,
// before the door serves what it picked.
make_hook!(git_read_decided_hook, after_git_read_decided);

// Park a governance enable after admission and before its repository sweep.
make_hook!(git_governance_sweep_hook, before_git_governance_sweep);
// `before_auto_join_channel`: fires in the admission auto-join before each
// default channel's effect permit. Cancelling the socket here proves that
// channel is not joined.
make_hook!(auto_join_channel_hook, before_auto_join_channel);
// `after_auto_join`: fires when an admission auto-join task has finished, so
// a test can assert what it did (or did not) write.
make_hook!(auto_join_done_hook, after_auto_join);
// `before_group_state_lock`: fires immediately before a kind:39000/39001
// publisher takes its replacement lock. Anything it read before this point
// was read outside the lock; a publisher held here while the channel is
// edited and republished must still store the edit's state.
make_hook!(group_state_lock_hook, before_group_state_lock);
// `after_group_state_read`: fires when a kind:39000/39001 publisher has read
// the channel and its members behind the lock, before it signs and stores.
// A publisher held here makes a racing edit wait for it.
make_hook!(group_state_read_hook, after_group_state_read);
// `before_http_ban_recheck`: fires in `buzz_v1` and Git settings after the
// shared membership check passes, immediately before the fresh ban reread.
// A ban or closed pool here makes only the reread refuse.
make_hook!(http_ban_recheck_hook, before_http_ban_recheck);

// After preview selection, before repeating membership and ban checks.
make_hook!(preview_recheck_hook, before_preview_recheck);
// `before_write_ban_check`: fires in ingest's write-restriction gates (plain
// and cached) immediately before the restriction read.
// `before_command_ban_check`: fires in the moderation and relay-admin command
// handlers immediately before their own ban reread, after the write gate.
make_hook!(write_ban_check_hook, before_write_ban_check);
make_hook!(command_ban_check_hook, before_command_ban_check);
make_hook!(audio_membership_lock_hook, before_membership_lock);
make_hook!(audio_participant_commit_hook, before_participant_commit);
// `before_audio_refusal_frames`: fires in `audio/handler.rs` once a NIP-42
// failure or relay-membership refusal is decided, before its frames are
// written. `before_join_refusal_rollback`: fires in `commit_participant_join`
// once the early archived check refuses, before `tx.rollback()`. A test holds
// either window to prove the shadow session already retired.
make_hook!(audio_refusal_frames_hook, before_audio_refusal_frames);
make_hook!(join_refusal_rollback_hook, before_join_refusal_rollback);
// `before_participant_fanout`: fires in `commit_participant_join` after the
// room commit and before the first await of the fan-out.
make_hook!(audio_before_fanout_hook, before_participant_fanout);
// `before_remote_reservation`: fires in `audio/join.rs` between a remote
// registration's first owner check and its slot. Losing the lease here proves
// that the second check gives the slot back.
make_hook!(audio_remote_reservation_hook, before_remote_reservation);
make_hook!(audio_participant_fanout_hook, after_participant_fanout);
make_hook!(audio_add_peer_hook, after_add_peer);
// `before_audio_teardown_cleanup`: fires in `run_active_audio_connection` once
// the writer has sent its Close and the socket is handed off, before the
// teardown that writes to Postgres and Redis. Holding it stands in for a
// stalled cleanup that must not hold the socket open.
make_hook!(audio_teardown_cleanup_hook, before_audio_teardown_cleanup);
// `before_leave_published`: fires in the same teardown after the peer has left
// the room and before its leave is published. The room is removed only after
// that, so holding it here gives another join or owner time to use the room.
make_hook!(audio_leave_hook, before_leave_published);
// `before_room_archive_recheck`: fires in `run_active_audio_connection` after the
// membership check, just before the archive re-check, so a test can archive
// the channel between the two and drive the archived-channel exit.
make_hook!(room_archive_recheck_hook, before_room_archive_recheck);
// `before_archived_exit_cleanup`: fires on the archived-channel exit once the
// socket is handed off, before the lease release. Holding it stands in for a
// stalled Redis release that must not hold the socket open.
make_hook!(archived_exit_cleanup_hook, before_archived_exit_cleanup);
// `before_lease_permit`: fires in `handle_active_audio_connection` immediately
// before the effect permit that covers join-owner resolution. Cancelling here
// proves the resolver (and its lease CAS) never runs without a permit.
make_hook!(audio_lease_permit_hook, before_lease_permit);
// `before_owner_permit`: fires in `handle_active_audio_connection` immediately
// before the effect permit that covers a delegated agent's owner-link write.
make_hook!(audio_owner_permit_hook, before_owner_permit);
// `after_directory_cas`: fires in `SessionDirectory::acquire` once the Redis
// CAS reply is in hand and before the serving-write guard's post-write
// verification, so a test can stall that verification after the lease landed.
make_hook!(directory_cas_hook, after_directory_cas);
// `after_directory_acquire`: fires in `SessionDirectory::acquire` after the
// fenced Redis write and before the serving-write bookkeeping release, so a
// test can stall that release after the CAS has landed.
make_hook!(directory_acquire_hook, after_directory_acquire);
// `before_archive_recheck`: fires in `commit_participant_join` immediately
// after the membership and TTL locks and the `SELECT archived_at ... FOR NO
// KEY UPDATE` row lock are acquired and the snapshot value is read, but before the archived check / any write. At this
// point the channels row is locked in the active transaction. A test can
// attempt a concurrent archive UPDATE here to prove it blocks (55P03) and is
// serialized against the join commit.
make_hook!(audio_archive_recheck_hook, before_archive_recheck);

// ── Login decision hook ────────────────────────────────────────────────────
// `before_auth_decision`: fires synchronously in the root WS auth handler
// after its last cancellation check and before the login decides it won.
// The armed action runs inline, with no await, so a disconnect lands in the
// window a concurrent thread would hit, without the handler being dropped.
pub(crate) mod auth_decision_hook {
    use super::*;

    type Action = Box<dyn FnOnce(&crate::connection::ConnectionState) + Send>;

    static ACTIONS: LazyLock<Mutex<HashMap<CommunityId, Action>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Run `action` once when a login in `community` reaches its decision.
    pub(crate) fn arm(
        community: CommunityId,
        action: impl FnOnce(&crate::connection::ConnectionState) + Send + 'static,
    ) {
        ACTIONS.lock().unwrap().insert(community, Box::new(action));
    }

    pub(crate) fn trigger(conn: &crate::connection::ConnectionState) {
        let action = ACTIONS.lock().unwrap().remove(&conn.tenant.community());
        if let Some(action) = action {
            action(conn);
        }
    }
}

pub(crate) fn before_auth_decision(conn: &crate::connection::ConnectionState) {
    auth_decision_hook::trigger(conn);
}

// ── Deny-set admission hooks ───────────────────────────────────────────────
// `before_deny_set_check`: fires in both the root WS auth handler and the audio
// handler after the proven identity is registered and before `is_denied`, so a
// straddle witness can insert a deny entry in that window.  [FI-TRACE-DENY-SET]
make_hook!(deny_set_check_hook, before_deny_set_check);

// `after_deny_set_check_passed`: fires in the audio handler after the deny-set
// check completes without denying.  Used by `w_audio_deny_absent`.
make_hook!(
    audio_after_deny_check_passed_hook,
    after_deny_set_check_passed
);

// `handlers/auth.rs::admitted_owner`, after the stored-owner read returns and
// before the caller records it. A test links the owner here to race admission.
make_hook!(stored_owner_read_hook, after_stored_owner_read);

// ── Publication-attempt counter ────────────────────────────────────────────
// `before_event_publish`: fires immediately before `state.pubsub.publish_event`
// in `dispatch_persistent_event_inner`. Used by W2: after handle_event returns
// under session-expired, assert this counter is 0 — proves `publish_event` was
// never called (real publication boundary, not a proxy).
//
// Mutation evidence (W2):
//   Remove `acquire_effect()` from event.rs → ingest_event is called →
//   dispatch_persistent_event_inner runs → before_event_publish fires →
//   counter = 1 → `assert_eq!(publish_count, 0)` panics.
pub(crate) mod event_publish_counter {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTERS: LazyLock<Mutex<HashMap<CommunityId, Arc<AtomicU32>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Register a counter for `community` and return it. The counter starts at 0
    /// and is incremented each time `before_event_publish` fires for this community.
    pub(crate) fn register(community: CommunityId) -> Arc<AtomicU32> {
        let counter = Arc::new(AtomicU32::new(0));
        COUNTERS.lock().unwrap().insert(community, counter.clone());
        counter
    }

    /// Deregister the counter for `community` (call after the test assertion).
    pub(crate) fn deregister(community: CommunityId) {
        COUNTERS.lock().unwrap().remove(&community);
    }

    pub(crate) fn increment(community: CommunityId) {
        if let Some(counter) = COUNTERS.lock().unwrap().get(&community) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn before_event_publish(community: CommunityId) {
    event_publish_counter::increment(community);
}

// ── Huddle liveness query-attempt counter ─────────────────────────────────
// `liveness_query_counter`: increments each time `handle_huddle_liveness_req`
// calls `state.db.huddle_started_links`. Used by P1-a: after handle_req returns
// under session-expired, assert this counter is 0 — proves the DB query was
// never attempted (real DB-call boundary, not the denial-text seam).
//
// Mutation evidence (P1-a):
//   Remove `acquire_effect()` from the liveness branch → handler reaches
//   `huddle_started_links` → liveness_query_counter = 1 →
//   `assert_eq!(count, 0)` panics.
pub(crate) mod liveness_query_counter {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTERS: LazyLock<Mutex<HashMap<CommunityId, Arc<AtomicU32>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Register a counter for `community` and return it.
    pub(crate) fn register(community: CommunityId) -> Arc<AtomicU32> {
        let counter = Arc::new(AtomicU32::new(0));
        COUNTERS.lock().unwrap().insert(community, counter.clone());
        counter
    }

    /// Deregister the counter for `community`.
    pub(crate) fn deregister(community: CommunityId) {
        COUNTERS.lock().unwrap().remove(&community);
    }

    pub(crate) fn increment(community: CommunityId) {
        if let Some(counter) = COUNTERS.lock().unwrap().get(&community) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn before_liveness_query(community: CommunityId) {
    liveness_query_counter::increment(community);
}

// ── P2-verify-fence: pairing-reached-after-cancel counter ─────────────────
// `pairing_reached_after_cancel_counter`: increments each time NIP-FI key
// pairing is entered AFTER the cancel token is already set. Used by P2 witness:
// assert this counter is 0 after the session fires expiry mid-verify — proves
// pairing bookkeeping is never reached when verify is fenced by the cancel
// select. Incremented inside `audio/handler.rs` at the pairing call site,
// guarded by `cancel.is_cancelled()` at that point.
//
// Mutation evidence (P2-verify-fence):
//   Remove the biased cancel select around `verify_auth_event` → verify
//   completes after cancel fires → pairing call site is reached →
//   counter = 1 → `assert_eq!(count, 0)` panics.
pub(crate) mod pairing_reached_counter {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTERS: LazyLock<Mutex<HashMap<CommunityId, Arc<AtomicU32>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(crate) fn register(community: CommunityId) -> Arc<AtomicU32> {
        let counter = Arc::new(AtomicU32::new(0));
        COUNTERS.lock().unwrap().insert(community, counter.clone());
        counter
    }

    pub(crate) fn deregister(community: CommunityId) {
        COUNTERS.lock().unwrap().remove(&community);
    }

    pub(crate) fn increment(community: CommunityId) {
        if let Some(counter) = COUNTERS.lock().unwrap().get(&community) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn record_pairing_reached_after_cancel(community: CommunityId) {
    pairing_reached_counter::increment(community);
}
