//! The durable follow-up of a committed membership change: re-signing the
//! channel's discovery events (kind:39000 and kind:39001, whose admins follow
//! the membership, and the relay's kind:39002 roster).
//!
//! The relay re-signs them after the change commits, best effort. An accepted
//! authority list that changes membership, and an ordinary kind:9000 or
//! kind:9001 applied to a channel, also queue an item of the generic outbox
//! (`buzz_db::outbox`, kind [`KIND`]) in the same transaction, due after a
//! short grace. A strong read of the channel's member list runs the same
//! refresh while the item is pending, so it never serves a roster the refresh
//! has not caught up. [`worker`] runs it by re-signing from the channel's current
//! roster, retrying with backoff until it succeeds, so a failed refresh never
//! leaves the relay's admin list disagreeing with the accepted membership. It
//! does not take a live event's timestamp as proof of a refresh (each
//! replacement is stamped past the last, so two changes in one second can leave
//! a newer event that still shows the older roster); it compares tags, and
//! leaves an event, the roster included, that already carries the current ones
//! alone.

use buzz_db::membership_authority::AUTHORITY_DISCOVERY_KIND;
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

use crate::state::AppState;

/// The generic outbox kind of the follow-up.
pub const KIND: &str = AUTHORITY_DISCOVERY_KIND;

/// How a worker runs [`KIND`]: batches of 16 under a 30-second lease, with
/// backoff from one second to five minutes. Done items are not kept.
pub fn policy() -> Policy {
    Policy {
        batch: 16,
        lease: Duration::from_secs(30),
        backoff_base: Duration::from_secs(1),
        backoff_max: Duration::from_secs(300),
        ..Policy::new(KIND)
    }
}

/// A worker over the generic outbox that re-signs channels' discovery events.
pub fn worker(state: &Arc<AppState>) -> Worker<buzz_outbox::OutboxStore, DiscoveryHandler> {
    Worker::new(
        state.db.outbox_store(),
        DiscoveryHandler {
            state: Arc::clone(state),
        },
        policy(),
    )
}

/// Runs a claimed follow-up.
pub struct DiscoveryHandler {
    state: Arc<AppState>,
}

impl Handler for DiscoveryHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let Some(channel_id) = item.channel_id else {
            return Outcome::Fail {
                error: "outbox item has no channel".into(),
            };
        };
        match refresh(&self.state, item, channel_id).await {
            Ok(()) => Outcome::Done,
            Err(error) => {
                warn!(
                    outbox_id = %item.id,
                    channel = %channel_id,
                    attempt = item.attempt,
                    error = %error,
                    "authority list discovery refresh failed"
                );
                Outcome::Retry { error, after: None }
            }
        }
    }
}

async fn refresh(
    state: &Arc<AppState>,
    item: &ClaimedItem,
    channel_id: uuid::Uuid,
) -> Result<(), String> {
    let host = state
        .db
        .lookup_community_host(Scope::Fleet, item.community)
        .await
        .map_err(|e| format!("host lookup failed: {e}"))?;
    // The community is gone: nothing to refresh.
    let Some(host) = host else {
        return Ok(());
    };
    let tenant = buzz_core::tenant::TenantContext::resolved(item.community, host);
    let scope = || Scope::Channel(item.community, channel_id);
    // A channel deleted since has no discovery events to keep in step.
    match state.db.get_channel(scope()).await {
        Err(buzz_db::DbError::ChannelNotFound(_)) => return Ok(()),
        Err(e) => return Err(format!("channel read failed: {e}")),
        Ok(channel) if channel.deleted_at.is_some() => return Ok(()),
        Ok(_) => {}
    }
    crate::handlers::side_effects::refresh_group_discovery_events(&tenant, state, channel_id)
        .await
        .map_err(|e| format!("discovery emission failed: {e}"))
}
