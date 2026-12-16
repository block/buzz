//! The durable default-channel join of a roster admission.
//!
//! A roster admission commits `relay_members` (the home step) and queues one
//! `relay_member.default_channels` outbox item in the same transaction. The
//! admitting request runs the channel steps right after it commits; this worker
//! is the backstop for a request that died or failed first, so the work no
//! longer waits for the member's next sign-in. Each channel step runs in its
//! own channel transaction ([`super::side_effects::finish_default_channel_joins`]),
//! and a pass that fails on any channel retries the whole set, which is
//! idempotent.

use std::sync::Arc;

use buzz_core::TenantContext;
use buzz_db::relay_members::DEFAULT_CHANNEL_JOIN_KIND;
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tokio_util::sync::CancellationToken;

use crate::state::AppState;

/// Runs the default-channel work an item names.
pub struct DefaultChannelJoinHandler {
    state: Arc<AppState>,
}

impl DefaultChannelJoinHandler {
    /// A handler that joins channels through `state`.
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

impl Handler for DefaultChannelJoinHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let Some(pubkey) = item.payload.get("pubkey").and_then(|value| value.as_str()) else {
            return Outcome::Fail {
                error: "default-channel item names no member".to_owned(),
            };
        };
        let Some(token) = item
            .payload
            .get("token")
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse::<uuid::Uuid>().ok())
        else {
            return Outcome::Fail {
                error: "default-channel item names no admission".to_owned(),
            };
        };
        // The item belongs to one admission. A removal or re-admission since
        // then makes it a no-op, so a late item never completes the next
        // admission, which has its own item.
        match self
            .state
            .db
            .pending_default_channel_join(Scope::Home(item.community), pubkey)
            .await
        {
            Ok(Some(current)) if current.token == token => {}
            Ok(_) => return Outcome::Done,
            Err(error) => {
                return Outcome::Retry {
                    error: format!("admission lookup failed: {error}"),
                    after: None,
                }
            }
        }
        let host = match self
            .state
            .db
            .lookup_community_host(Scope::Fleet, item.community)
            .await
        {
            Ok(Some(host)) => host,
            // The community is gone; its rows go with the deletion purge.
            Ok(None) => return Outcome::Done,
            Err(error) => {
                return Outcome::Retry {
                    error: format!("community host lookup failed: {error}"),
                    after: None,
                }
            }
        };
        let tenant = TenantContext::resolved(item.community, host);
        match super::side_effects::finish_default_channel_joins(&tenant, &self.state, pubkey, None)
            .await
        {
            Ok(()) => Outcome::Done,
            Err(error) => Outcome::Retry {
                error: error.to_string(),
                after: None,
            },
        }
    }
}

/// How the worker runs the kind: backoff from five seconds to ten minutes. An
/// item that exhausts its attempts leaves the roster token, so the member's
/// next sign-in still finishes the work.
pub fn policy() -> Policy {
    Policy {
        batch: 16,
        backoff_base: std::time::Duration::from_secs(5),
        ..Policy::new(DEFAULT_CHANNEL_JOIN_KIND)
    }
}

/// The worker for `relay_member.default_channels` items.
pub fn worker(
    state: &Arc<AppState>,
) -> Worker<buzz_outbox::OutboxStore, DefaultChannelJoinHandler> {
    Worker::new(
        state.db.outbox_store(),
        DefaultChannelJoinHandler::new(Arc::clone(state)),
        policy(),
    )
}

/// Run the worker until `shutdown` is cancelled.
pub async fn run_worker(state: Arc<AppState>, shutdown: CancellationToken) {
    worker(&state).run(shutdown).await;
}
