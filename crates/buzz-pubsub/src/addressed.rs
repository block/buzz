//! The payload of an addressed topic: an event plus the channel the relay
//! resolved for it.
//!
//! A `Channel(id)` topic names its channel in the topic. An addressed topic
//! is shared by many channels, so each message carries its channel id
//! explicitly. The id is the one the publishing relay stored the event under;
//! a receiver never derives it from the event's `h` tag, because some
//! relay-published events (audio lifecycle, side effects) carry a parent
//! channel id that differs from their tags.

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

/// Decode one pub/sub payload for `topic` into its event and the channel the
/// relay resolved for it: the topic's own channel, the envelope's channel, or
/// none for a community-global event.
pub(crate) fn decode_payload(
    topic: crate::EventTopic,
    payload: &str,
) -> Result<(Event, Option<Uuid>), String> {
    match topic {
        crate::EventTopic::Channel(channel_id) => Event::from_json(payload)
            .map(|event| (event, Some(channel_id)))
            .map_err(|e| e.to_string()),
        crate::EventTopic::Global => Event::from_json(payload)
            .map(|event| (event, None))
            .map_err(|e| e.to_string()),
        crate::EventTopic::Addressed(_) => AddressedEnvelope::decode(payload)
            .map(|envelope| (envelope.event, Some(envelope.channel_id)))
            .map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topic::AddressedShard;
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
        }
        .encode()
        .expect("encode");
        let (decoded, channel) = decode_payload(
            EventTopic::Addressed(AddressedShard::for_channel(channel_id)),
            &payload,
        )
        .expect("decode");
        assert_eq!(decoded.id, event.id);
        assert_eq!(channel, Some(channel_id));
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
        let shard = EventTopic::Addressed(AddressedShard::for_channel(channel_id));
        assert!(decode_payload(shard, &bare).is_err());
        let envelope = AddressedEnvelope { channel_id, event }
            .encode()
            .expect("encode");
        assert!(decode_payload(EventTopic::Global, &envelope).is_err());
    }
}
