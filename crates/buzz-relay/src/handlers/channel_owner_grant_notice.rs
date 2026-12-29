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

use buzz_core::kind::KIND_MEMBER_ADDED_NOTIFICATION;
use buzz_core::TenantContext;
use buzz_db::channel_owner_grant::GRANT_NOTICE_KIND;
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use buzz_pubsub::EventTopic;
use tokio_util::sync::CancellationToken;

use super::side_effects::{
    emit_group_discovery_events, publish_membership_notification, sign_system_message,
    sign_typed_membership_notification,
};
use crate::state::AppState;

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

        state.invalidate_membership(&tenant, channel_id, &receiver);
        if let Err(e) = emit_group_discovery_events(&tenant, state, channel_id).await {
            return retry(e);
        }
        let notice = serde_json::json!({
            "type": "owner_granted",
            "actor": payload.actor,
            "target": payload.receiver,
            "action_id": payload.action_id,
        });
        let channel_type = match state
            .db
            .channel_type_of(Scope::Channel(item.community, channel_id))
            .await
        {
            Ok(Some(channel_type)) => channel_type,
            // A deleted channel's purge removes this item.
            Ok(None) => return Outcome::Done,
            Err(e) => return retry(e),
        };
        let signed = nostr::Tag::parse(["action_id", &payload.action_id.to_string()])
            .map_err(anyhow::Error::from)
            .and_then(|tag| {
                Ok((
                    sign_system_message(state, channel_id, notice, chrono::Utc::now())?,
                    tag,
                ))
            });
        let (channel_notice, action_tag) = match signed {
            Ok(signed) => signed,
            Err(e) => {
                return Outcome::Fail {
                    error: e.to_string(),
                }
            }
        };
        let receiver_notice = match sign_typed_membership_notification(
            state,
            channel_id,
            &channel_type,
            &receiver,
            &actor,
            KIND_MEMBER_ADDED_NOTIFICATION,
            &[action_tag],
        )
        .await
        {
            Ok(event) => event,
            Err(e) => {
                return Outcome::Fail {
                    error: e.to_string(),
                }
            }
        };
        let stored = match state
            .db
            .store_channel_owner_grant_notices(
                Scope::Channel(item.community, channel_id),
                payload.action_id,
                &channel_notice,
                &receiver_notice,
            )
            .await
        {
            Ok(stored) => stored,
            Err(e) => return retry(e),
        };
        // A failed publish retries; the redelivery finds both events stored
        // and republishes them.
        if let Err(e) = state
            .pubsub
            .publish_event(
                &tenant,
                EventTopic::Channel(channel_id),
                &stored.channel.event,
            )
            .await
        {
            return retry(e);
        }
        if let Err(e) =
            publish_membership_notification(&tenant, state, channel_id, &receiver, &stored.receiver)
                .await
        {
            return retry(e);
        }
        Outcome::Done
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
