//! Discover every channel before opening the channel-scoped rule subscriptions.
use super::{tag, RelaySession, CHANNELS_PER_SYNC, NOTICES, SYNC_TIMEOUT};
use buzz_ws_client::{RelayMessage, WsClientError};
use nostr::{Event, EventId, Timestamp};
use serde_json::{json, Value};
use std::{cmp::Reverse, collections::BTreeSet};
use tokio::time::Instant;
use uuid::Uuid;

const PAGE_SIZE: usize = 1_000;
// One subscription watches joins/leaves; the others can each watch one rule chunk.
const MAX_CHANNELS: usize = (buzz_core::relay::MAX_SUBSCRIPTIONS - 1) * CHANNELS_PER_SYNC;
const COUNT: &str = "membership-count";
const CHANNEL_TYPES: [&str; 5] = ["stream", "forum", "dm", "workflow", "system"];

// Buzz orders ordinary REQ history by created_at descending, then ID ascending.
type Cursor = (Reverse<Timestamp>, EventId);

pub(super) async fn discover(
    relay: &mut RelaySession,
    agent_hex: &str,
) -> Result<BTreeSet<Uuid>, WsClientError> {
    relay
        .request(
            NOTICES,
            vec![json!({
                "kinds": [44100, 44101],
                "#p": [agent_hex],
                "#t": CHANNEL_TYPES,
                "limit": 0,
            })],
        )
        .await?;
    read_snapshot(relay, NOTICES, |_| Ok(())).await?;
    let filter = json!({"kinds": [39002], "#p": [agent_hex], "#t": CHANNEL_TYPES});
    let mut channels = BTreeSet::new();
    let mut after: Option<Cursor> = None;
    loop {
        // Distinct IDs prevent late live frames from a closed page being
        // mistaken for history on its successor, including on shared sockets.
        let id = format!("membership-{}", channels.len() / PAGE_SIZE);
        let mut request = filter.clone();
        request["limit"] = json!(PAGE_SIZE);
        if let Some((Reverse(time), event_id)) = after {
            request["until"] = json!(time.as_secs());
            request["before_id"] = json!(event_id);
        }
        relay.request(&id, vec![request]).await?;
        let mut last = after;
        let mut rows = 0;
        read_snapshot(relay, &id, |event| {
            let cursor = (Reverse(event.created_at), event.id);
            if after.is_some_and(|boundary| cursor <= boundary) || rows >= PAGE_SIZE {
                return Err(WsClientError::UnexpectedMessage(
                    "relay returned a membership outside the requested page".into(),
                ));
            }
            let channel = tag(&event, "d")
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| {
                    WsClientError::UnexpectedMessage("invalid channel membership".into())
                })?;
            if !channels.insert(channel) {
                return Err(WsClientError::UnexpectedMessage(
                    "duplicate channel membership during discovery".into(),
                ));
            }
            last = last.max(Some(cursor));
            rows += 1;
            Ok(())
        })
        .await?;
        relay.close(&id).await?;
        if channels.len() > MAX_CHANNELS {
            return Err(WsClientError::UnexpectedMessage(
                "memberships exceed the rule subscription capacity of one relay connection".into(),
            ));
        }
        if rows < PAGE_SIZE {
            if after.is_some() {
                verify_count(relay, filter, channels.len()).await?;
            }
            return Ok(channels);
        }
        after = last;
    }
}

// A roster can be replaced between pages even if the posting identity never
// joins or leaves: its new revision can move ahead of our cursor. Membership
// notices fence changes to the identity's set. An exact count detects a skipped
// channel within that set before we expose rules to fan-out.
async fn verify_count(
    relay: &mut RelaySession,
    filter: Value,
    discovered: usize,
) -> Result<(), WsClientError> {
    relay.count(COUNT, filter).await?;
    match next_reply(relay, COUNT, Instant::now() + SYNC_TIMEOUT).await? {
        RelayMessage::Count { count, .. } if count == discovered as u64 => Ok(()),
        RelayMessage::Count { count, .. } => Err(WsClientError::UnexpectedMessage(format!(
            "membership discovery found {discovered} channels but relay counted {count}"
        ))),
        _ => Err(WsClientError::UnexpectedMessage(
            "expected a membership count".into(),
        )),
    }
}

async fn read_snapshot(
    relay: &mut RelaySession,
    subscription: &str,
    mut on_event: impl FnMut(Box<Event>) -> Result<(), WsClientError>,
) -> Result<(), WsClientError> {
    let deadline = Instant::now() + SYNC_TIMEOUT;
    loop {
        match next_reply(relay, subscription, deadline).await? {
            RelayMessage::Event { event, .. } => on_event(event)?,
            RelayMessage::Eose { .. } => return Ok(()),
            _ => {
                return Err(WsClientError::UnexpectedMessage(
                    "expected a membership snapshot".into(),
                ))
            }
        }
    }
}

/// Only the active request and the membership watch can affect this step.
/// A late EVENT, EOSE or CLOSED from a previously closed page is harmless.
async fn next_reply(
    relay: &mut RelaySession,
    subscription: &str,
    deadline: Instant,
) -> Result<RelayMessage, WsClientError> {
    loop {
        let message = relay
            .next(deadline.saturating_duration_since(Instant::now()))
            .await?;
        match &message {
            RelayMessage::Event {
                subscription_id, ..
            }
            | RelayMessage::Eose { subscription_id }
            | RelayMessage::Count {
                subscription_id, ..
            } if subscription_id == subscription => return Ok(message),
            RelayMessage::Event {
                subscription_id, ..
            } if subscription_id == NOTICES => {
                return Err(WsClientError::UnexpectedMessage(
                    "membership changed during discovery".into(),
                ));
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id == subscription || subscription_id == NOTICES => {
                return Err(WsClientError::UnexpectedMessage(message.clone()));
            }
            RelayMessage::Notice { message } => {
                return Err(WsClientError::UnexpectedMessage(message.clone()))
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
