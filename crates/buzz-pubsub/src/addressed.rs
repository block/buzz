//! The payload of an addressed topic: an event plus the channel the relay
//! resolved for it.
//!
//! A `Channel(id)` topic names its channel in the topic. An addressed topic
//! is shared by many channels, so each message carries its channel id
//! explicitly. The id is the one the publishing relay stored the event under;
//! a receiver never derives it from the event's `h` tag, because some
//! relay-published events (audio lifecycle, side effects) carry a parent
//! channel id that differs from their tags.

use chrono::{DateTime, Utc};
use nostr::{Event, JsonUtil};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One message on an addressed topic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddressedEnvelope {
    /// The channel the publishing relay resolved for the event.
    pub channel_id: Uuid,
    /// The event.
    pub event: Event,
    /// When the publishing relay stored the event (`StoredEvent::received_at`).
    /// A receiver that gates delivery on the receive time (a group mention
    /// counts only from the reader's membership start) must compare this, not
    /// the time it happens to read the message: Redis delivery can lag the
    /// commit past a join.
    ///
    /// Optional for a mixed fleet. A relay that predates the field ignores it
    /// when decoding, and an envelope from one that does not send it decodes
    /// as `None`, which a receiver replaces with its own clock, as before the
    /// field existed. Never sent when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at: Option<DateTime<Utc>>,
}

impl AddressedEnvelope {
    /// The JSON payload published to Redis.
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Parse a payload read from an addressed topic.
    pub fn decode(payload: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(payload)
    }
}

/// One decoded pub/sub payload: the event, the channel the relay resolved for
/// it, and when the publisher stored it when the payload says.
pub(crate) type DecodedPayload = (Event, Option<Uuid>, Option<DateTime<Utc>>);

/// Decode one pub/sub payload for `topic` into its event, the channel the
/// relay resolved for it (the topic's own channel, the envelope's channel, or
/// none for a community-global event), and the publisher's receive time, which
/// only an addressed envelope can carry.
pub(crate) fn decode_payload(
    topic: crate::EventTopic,
    payload: &str,
) -> Result<DecodedPayload, String> {
    match topic {
        crate::EventTopic::Channel(channel_id) => Event::from_json(payload)
            .map(|event| (event, Some(channel_id), None))
            .map_err(|e| e.to_string()),
        crate::EventTopic::Global => Event::from_json(payload)
            .map(|event| (event, None, None))
            .map_err(|e| e.to_string()),
        crate::EventTopic::Addressed => AddressedEnvelope::decode(payload)
            .map(|envelope| {
                (
                    envelope.event,
                    Some(envelope.channel_id),
                    envelope.received_at,
                )
            })
            .map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventTopic;
    use nostr::{EventBuilder, Keys, Kind};

    fn event() -> Event {
        EventBuilder::new(Kind::Custom(9), "hi")
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    #[test]
    fn envelope_round_trips_the_channel_the_relay_resolved() {
        let event = event();
        let channel_id = Uuid::new_v4();
        let payload = AddressedEnvelope {
            channel_id,
            event: event.clone(),
            received_at: None,
        }
        .encode()
        .expect("encode");
        let (decoded, channel, _) =
            decode_payload(EventTopic::Addressed, &payload).expect("decode");
        assert_eq!(decoded.id, event.id);
        assert_eq!(channel, Some(channel_id));
    }

    /// The publisher's receive time rides the envelope. A relay that predates
    /// the field decodes the same payload and ignores it; an envelope without
    /// it decodes with none, and the payload of a publisher with none to send
    /// has no such key.
    /// Mutation: drop `skip_serializing_if` → the absent-key assertion fails;
    /// drop `default` → the old payload fails to decode; stop decoding the
    /// field → the round-trip assertion fails → RED.
    #[test]
    fn envelope_carries_the_receive_time_compatibly_with_older_relays() {
        /// The envelope as relays before the field read it.
        #[derive(Deserialize)]
        struct Earlier {
            channel_id: Uuid,
            event: Event,
        }
        let event = event();
        let channel_id = Uuid::new_v4();
        let received_at = "2026-01-02T03:04:05.123456789Z"
            .parse::<DateTime<Utc>>()
            .expect("time");
        let new = AddressedEnvelope {
            channel_id,
            event: event.clone(),
            received_at: Some(received_at),
        }
        .encode()
        .expect("encode");
        let (_, _, decoded) = decode_payload(EventTopic::Addressed, &new).expect("decode");
        assert_eq!(decoded, Some(received_at));
        let earlier: Earlier = serde_json::from_str(&new).expect("an older relay reads it");
        assert_eq!(
            (earlier.channel_id, earlier.event.id),
            (channel_id, event.id)
        );

        let without = AddressedEnvelope {
            channel_id,
            event,
            received_at: None,
        }
        .encode()
        .expect("encode");
        assert!(!without.contains("received_at"), "{without}");
        let (_, _, decoded) = decode_payload(EventTopic::Addressed, &without).expect("decode");
        assert_eq!(decoded, None, "an envelope from an older relay");
    }

    #[test]
    fn each_topic_decodes_its_own_payload_shape() {
        let event = event();
        let channel_id = Uuid::new_v4();
        let bare = event.as_json();
        assert_eq!(
            decode_payload(EventTopic::Channel(channel_id), &bare)
                .expect("channel")
                .1,
            Some(channel_id)
        );
        assert_eq!(
            decode_payload(EventTopic::Global, &bare).expect("global").1,
            None
        );
        // A bare event is not an envelope, and an envelope is not an event.
        assert!(decode_payload(EventTopic::Addressed, &bare).is_err());
        let envelope = AddressedEnvelope {
            channel_id,
            event,
            received_at: None,
        }
        .encode()
        .expect("encode");
        assert!(decode_payload(EventTopic::Global, &envelope).is_err());
    }
}
