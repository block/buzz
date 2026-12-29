//! Publishes what a relay operator's channel owner grant changed.
//!
//! The grant commits a [`GRANT_NOTICE_KIND`] outbox item with the roster
//! write. This worker refreshes the channel's relay-signed discovery and
//! roster events, drops cached membership, posts the kind:40099 channel
//! notice and sends the receiver a kind:44100 member-added notification, so a
//! client that was not subscribed to the channel learns of its new seat. Both
//! events are signed at delivery, so a late first delivery stays within the
//! old-event limit on new channel events, and are stored with their ids on
//! the grant's action in one transaction. A redelivery after a crash finds
//! them there and republishes them instead of signing new ones. The grant
//! itself is never repeated.

use std::sync::Arc;

use buzz_core::kind::{
    KIND_MEMBER_ADDED_NOTIFICATION, KIND_NIP29_GROUP_ADMINS, KIND_NIP29_GROUP_MEMBERS,
    KIND_NIP29_GROUP_METADATA,
};
use buzz_core::TenantContext;
use buzz_db::channel_owner_grant::{GrantNotices, GRANT_NOTICE_KIND};
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tokio_util::sync::CancellationToken;

use super::event::deliver_relay_event;
use super::side_effects::{
    emit_group_discovery_events_awaited, sign_system_message, sign_typed_membership_notification,
};
use crate::state::AppState;

/// The relay-signed discovery events a grant refreshes.
const DISCOVERY_KINDS: [u32; 3] = [
    KIND_NIP29_GROUP_METADATA,
    KIND_NIP29_GROUP_ADMINS,
    KIND_NIP29_GROUP_MEMBERS,
];

/// Delivers [`GRANT_NOTICE_KIND`] items.
pub struct GrantNoticeHandler {
    state: Arc<AppState>,
}

#[derive(serde::Deserialize)]
struct Payload {
    action_id: uuid::Uuid,
    actor: String,
    receiver: String,
}

fn retry(error: impl std::fmt::Display) -> Outcome {
    Outcome::Retry {
        error: error.to_string(),
        after: None,
    }
}

impl GrantNoticeHandler {
    /// A handler publishing through `state`.
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

impl Handler for GrantNoticeHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let state = &self.state;
        let (Some(channel_id), Ok(payload)) = (
            item.channel_id,
            serde_json::from_value::<Payload>(item.payload.clone()),
        ) else {
            return Outcome::Fail {
                error: "malformed channel owner grant item".to_owned(),
            };
        };
        let (Ok(actor), Ok(receiver)) =
            (hex::decode(&payload.actor), hex::decode(&payload.receiver))
        else {
            return Outcome::Fail {
                error: "malformed channel owner grant pubkey".to_owned(),
            };
        };
        let host = match state
            .db
            .lookup_community_host(Scope::Fleet, item.community)
            .await
        {
            Ok(Some(host)) => host,
            // Archived (reversible) or being deleted (its purge removes this
            // item): wait without spending an attempt.
            Ok(None) => {
                return Outcome::Defer {
                    after: std::time::Duration::from_secs(600),
                }
            }
            Err(e) => return retry(e),
        };
        let tenant = TenantContext::resolved(item.community, host);
        let scope = Scope::Channel(item.community, channel_id);

        state.invalidate_membership(&tenant, channel_id, &receiver);
        // A redelivery republishes the stored notices and the channel's
        // current discovery heads: rebuilding discovery would hand
        // subscribers a new roster event on every retry.
        let (stored, discovery_published) = match state
            .db
            .channel_owner_grant_notices(scope.clone(), payload.action_id)
            .await
        {
            Ok(Some(stored)) => match self.republish_discovery(&tenant, scope, channel_id).await {
                Ok(published) => (stored, published),
                Err(e) => return retry(e),
            },
            Ok(None) => match self
                .store(&tenant, scope, channel_id, &payload, &actor, &receiver)
                .await
            {
                Ok(stored) => stored,
                Err(outcome) => return outcome,
            },
            Err(e) => return gone_or_retry(e),
        };
        // Both go to this relay's subscribers even when Redis fails; a
        // failed publish retries so other pods get them too.
        let channel_published = deliver_relay_event(state, &tenant, &stored.channel).await;
        let receiver_published = deliver_relay_event(state, &tenant, &stored.receiver).await;
        if discovery_published && channel_published && receiver_published {
            Outcome::Done
        } else {
            retry("a channel owner grant event was not published to Redis")
        }
    }
}

impl GrantNoticeHandler {
    /// Republish the channel's live discovery heads, one per kind, as
    /// stored: no new signature, audit or workflow run.
    async fn republish_discovery(
        &self,
        tenant: &TenantContext,
        scope: Scope,
        channel_id: uuid::Uuid,
    ) -> buzz_db::Result<bool> {
        let state = &self.state;
        let mut query = buzz_db::EventQuery::for_community(tenant.community());
        query.channel_id = Some(channel_id);
        query.kinds = Some(DISCOVERY_KINDS.iter().map(|&k| k as i32).collect());
        query.d_tag = Some(channel_id.to_string());
        let mut events = state.db.query_events(scope, &query).await?;
        events.sort_by_key(|s| std::cmp::Reverse(s.event.created_at));
        let mut published = true;
        for kind in DISCOVERY_KINDS {
            if let Some(head) = events
                .iter()
                .find(|s| u32::from(s.event.kind.as_u16()) == kind)
            {
                published &= deliver_relay_event(state, tenant, head).await;
            }
        }
        Ok(published)
    }

    /// Refresh the channel's discovery events, then sign and store the
    /// grant's notices. The flag says whether Redis took all discovery.
    async fn store(
        &self,
        tenant: &TenantContext,
        scope: Scope,
        channel_id: uuid::Uuid,
        payload: &Payload,
        actor: &[u8],
        receiver: &[u8],
    ) -> Result<(GrantNotices, bool), Outcome> {
        let state = &self.state;
        let discovery_published = emit_group_discovery_events_awaited(tenant, state, channel_id)
            .await
            .map_err(gone_or_retry)?;
        let notice = serde_json::json!({
            "type": "owner_granted",
            "actor": payload.actor,
            "target": payload.receiver,
            "action_id": payload.action_id,
        });
        let channel_type = match state.db.channel_type_of(scope.clone()).await {
            Ok(Some(channel_type)) => channel_type,
            // A deleted channel's purge removes this item.
            Ok(None) => return Err(Outcome::Done),
            Err(e) => return Err(retry(e)),
        };
        let fail = |e: anyhow::Error| Outcome::Fail {
            error: e.to_string(),
        };
        let action_tag = nostr::Tag::parse(["action_id", &payload.action_id.to_string()])
            .map_err(|e| fail(e.into()))?;
        let channel_notice =
            sign_system_message(state, channel_id, notice, chrono::Utc::now()).map_err(fail)?;
        let receiver_notice = sign_typed_membership_notification(
            state,
            channel_id,
            &channel_type,
            receiver,
            actor,
            KIND_MEMBER_ADDED_NOTIFICATION,
            &[action_tag],
        )
        .await
        .map_err(fail)?;
        state
            .db
            .store_channel_owner_grant_notices(
                scope,
                payload.action_id,
                &channel_notice,
                &receiver_notice,
            )
            .await
            .map(|notices| (notices, discovery_published))
            .map_err(retry)
    }
}

/// `Done` once the channel is deleted (its purge removes the item); else a
/// retry.
fn gone_or_retry(error: impl Into<anyhow::Error>) -> Outcome {
    let error = error.into();
    match error.downcast_ref::<buzz_db::DbError>() {
        Some(buzz_db::DbError::ChannelNotFound(_)) => Outcome::Done,
        _ => retry(error),
    }
}

/// The worker for [`GRANT_NOTICE_KIND`] items.
pub async fn run_worker(state: Arc<AppState>, shutdown: CancellationToken) {
    let queue = state.db.outbox_store();
    let handler = GrantNoticeHandler::new(Arc::clone(&state));
    Worker::new(queue, handler, Policy::new(GRANT_NOTICE_KIND))
        .run(shutdown)
        .await;
}
