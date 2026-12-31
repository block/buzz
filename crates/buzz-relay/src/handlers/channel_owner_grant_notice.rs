//! Publishes what a relay operator's channel owner grant changed.
//!
//! The grant commits a [`GRANT_NOTICE_KIND`] outbox item with the roster
//! write. This worker refreshes the channel's relay-signed discovery and
//! roster events, drops cached membership, posts the kind:40099 channel
//! notice and sends the receiver a kind:44100 member-added notification, so a
//! client that was not subscribed to the channel learns of its new seat. Both
//! events are signed at delivery, so a late first delivery stays within the
//! old-event limit on new channel events, and are stored with their ids on
//! the grant's action in one transaction, with a bit for each publish not
//! yet made. A failed publish leaves its bit set; a redelivery sends only the
//! pending publishes (the channel's current discovery heads and the original
//! notices) and clears the bits that succeed. The grant itself is never
//! repeated.

use std::sync::Arc;

use buzz_core::kind::{
    KIND_MEMBER_ADDED_NOTIFICATION, KIND_NIP29_GROUP_ADMINS, KIND_NIP29_GROUP_MEMBERS,
    KIND_NIP29_GROUP_METADATA,
};
use buzz_core::TenantContext;
use buzz_db::channel_owner_grant::{pending, GrantNotices, GRANT_NOTICE_KIND};
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use buzz_pubsub::EventTopic;
use tokio_util::sync::CancellationToken;

use super::event::deliver_relay_event;
use super::side_effects::{
    emit_group_discovery_events_awaited, sign_system_message, sign_typed_membership_notification,
};
use crate::state::AppState;

/// The relay-signed discovery events a grant refreshes, in publish order,
/// with their [`pending`] bits.
const DISCOVERY: [(u32, i16); 3] = [
    (KIND_NIP29_GROUP_METADATA, pending::METADATA),
    (KIND_NIP29_GROUP_ADMINS, pending::ADMINS),
    (KIND_NIP29_GROUP_MEMBERS, pending::MEMBERS),
];
const DISCOVERY_BITS: i16 = pending::METADATA | pending::ADMINS | pending::MEMBERS;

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
        let recorded = match state
            .db
            .channel_owner_grant_notices(scope.clone(), payload.action_id)
            .await
        {
            Ok(recorded) => recorded,
            Err(e) => return gone_or_retry(e),
        };
        // `resent`: the notices were stored before this attempt, so its
        // publishes are a retry's.
        let (notices, published, resent) = match recorded {
            Some(notices) => match self.resend(&tenant, &scope, channel_id, &notices).await {
                Ok(published) => (notices, published, true),
                Err(e) => return retry(e),
            },
            None => match self
                .first_delivery(&tenant, &scope, channel_id, &payload, &actor, &receiver)
                .await
            {
                Ok(delivered) => delivered,
                Err(outcome) => return outcome,
            },
        };
        let finished = published == notices.pending;
        // A first delivery that published everything makes no extra write; a
        // retry clears what it sent, so a stop before the item finishes does
        // not send it all again.
        if published != 0 && (resent || !finished) {
            if let Err(e) = state
                .db
                .clear_channel_owner_grant_published(scope, payload.action_id, published)
                .await
            {
                return retry(e);
            }
        }
        if finished {
            return Outcome::Done;
        }
        retry("a channel owner grant event was not published to Redis")
    }
}

impl GrantNoticeHandler {
    /// Send a redelivery's pending publishes: the channel's current
    /// discovery head for each pending kind and the original notices, to
    /// Redis only (this relay's subscribers read them back from it). The
    /// bits that published.
    async fn resend(
        &self,
        tenant: &TenantContext,
        scope: &Scope,
        channel_id: uuid::Uuid,
        notices: &GrantNotices,
    ) -> buzz_db::Result<i16> {
        let state = &self.state;
        let mut published = 0;
        if notices.pending & DISCOVERY_BITS != 0 {
            let mut query = buzz_db::EventQuery::for_community(tenant.community());
            query.channel_id = Some(channel_id);
            query.kinds = Some(
                DISCOVERY
                    .iter()
                    .filter(|&&(_, bit)| notices.pending & bit != 0)
                    .map(|&(kind, _)| kind as i32)
                    .collect(),
            );
            query.d_tag = Some(channel_id.to_string());
            let mut events = state.db.query_events(scope.clone(), &query).await?;
            // A kind's head is its newest event, then its lowest id.
            events.sort_by_key(|s| (std::cmp::Reverse(s.event.created_at), s.event.id));
            for (kind, bit) in DISCOVERY {
                if notices.pending & bit == 0 {
                    continue;
                }
                let head = events
                    .iter()
                    .find(|s| u32::from(s.event.kind.as_u16()) == kind);
                // No head to send means nothing is owed for the kind.
                let sent = match head {
                    Some(head) => publish(state, tenant, head).await,
                    None => true,
                };
                if sent {
                    published |= bit;
                }
            }
        }
        for (stored, bit) in [
            (&notices.channel, pending::CHANNEL),
            (&notices.receiver, pending::RECEIVER),
        ] {
            if notices.pending & bit != 0 && publish(state, tenant, stored).await {
                published |= bit;
            }
        }
        Ok(published)
    }

    /// Refresh the channel's discovery events, sign and store the grant's
    /// notices with every publish not yet made as pending, then deliver the
    /// notices. The notices, the bits that published and whether they are a
    /// retry's, because another delivery stored the notices first.
    async fn first_delivery(
        &self,
        tenant: &TenantContext,
        scope: &Scope,
        channel_id: uuid::Uuid,
        payload: &Payload,
        actor: &[u8],
        receiver: &[u8],
    ) -> Result<(GrantNotices, i16, bool), Outcome> {
        let state = &self.state;
        let discovery = emit_group_discovery_events_awaited(tenant, state, channel_id)
            .await
            .map_err(gone_or_retry)?;
        let failed_discovery = DISCOVERY
            .iter()
            .zip(discovery)
            .filter(|(_, published)| !published)
            .fold(0, |bits, ((_, bit), _)| bits | bit);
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
        let (notices, stored) = state
            .db
            .store_channel_owner_grant_notices(
                scope.clone(),
                payload.action_id,
                &channel_notice,
                &receiver_notice,
                failed_discovery | pending::CHANNEL | pending::RECEIVER,
            )
            .await
            .map_err(retry)?;
        if !stored {
            // Another delivery stored first: send what it recorded.
            let published = self
                .resend(tenant, scope, channel_id, &notices)
                .await
                .map_err(retry)?;
            return Ok((notices, published, true));
        }
        // Both go to this relay's subscribers even when Redis fails.
        let mut published = 0;
        if deliver_relay_event(state, tenant, &notices.channel).await {
            published |= pending::CHANNEL;
        }
        if deliver_relay_event(state, tenant, &notices.receiver).await {
            published |= pending::RECEIVER;
        }
        Ok((notices, published, false))
    }
}

/// Publish `stored` to its Redis topic only: no local fan-out and no
/// local-echo mark, so this relay's subscribers get it back from Redis.
async fn publish(
    state: &AppState,
    tenant: &TenantContext,
    stored: &buzz_core::StoredEvent,
) -> bool {
    let topic = match stored.channel_id {
        Some(channel) => EventTopic::Channel(channel),
        None => EventTopic::Global,
    };
    match state
        .pubsub
        .publish_event(tenant, topic, &stored.event)
        .await
    {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(event_id = %stored.event.id.to_hex(), "Redis publish failed: {e}");
            false
        }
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
