//! Test-only barriers for authorization and lifecycle journeys.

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

// `after_virtual_verify`: fires in HTTP admission after a virtual-issuer event
// verified and its `verified` trace step was recorded, immediately before the
// grant and stored-owner recheck. Removing a grant here must still refuse.
make_hook!(virtual_verify_hook, after_virtual_verify);

// Huddle admission barriers retained for the LiveKit HTTP journeys.
// `before_git_membership`: fires in the Git transport after NIP-FI admission,
// immediately before the relay membership lookup. Closing the pool here makes
// that lookup fail with the tenant already bound.
make_hook!(git_membership_hook, before_git_membership);
// `before_git_swap`: fires in the governed land after the decision, under the
// land's locks, immediately before the row swap. An assertion that lapses
// here was live at the door and must still refuse the swap.
make_hook!(git_swap_hook, before_git_swap);
// `before_git_land`: fires in `transport::finalize_push` after receive-pack
// preflight, the pre-receive hook, and `prepare_publish` have all succeeded,
// immediately before `land::land` starts its transaction. Lowering a floor cap
// here exercises the final-land recheck on an in-flight push.
make_hook!(git_before_land_hook, before_git_land);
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
make_hook!(huddle_membership_lock_hook, before_membership_lock);
make_hook!(huddle_participant_commit_hook, before_participant_commit);
make_hook!(huddle_owner_lock_hook, before_huddle_owner_lock);
// `before_huddle_mint_authority_read`: fires in a huddle mint immediately
// before its one-statement relay-membership and restriction read.
make_hook!(
    huddle_mint_authority_hook,
    before_huddle_mint_authority_read
);
// `before_huddle_presence_read`: fires in a seat's presence check after its
// relay-membership reads, immediately before the channel snapshot.
make_hook!(huddle_presence_read_hook, before_huddle_presence_read);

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
// `before_deny_set_check`: fires in the root WS auth handler after the proven identity is registered and before `is_denied`, so a
// straddle witness can insert a deny entry in that window.  [FI-TRACE-DENY-SET]
make_hook!(deny_set_check_hook, before_deny_set_check);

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
