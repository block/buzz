//! Community-scoped Redis event topics.
//!
//! Pub/sub topics are a routing/performance boundary, not an authorization
//! boundary. Tenant identity still comes from [`TenantContext`] on publish /
//! retain paths, and the relay re-checks access before local fan-out.

use buzz_core::{CommunityId, TenantContext};
use uuid::Uuid;

use crate::error::PubSubError;

/// Redis key prefix for Buzz-scoped pub/sub topics and keys.
pub const BUZZ_PREFIX: &str = "buzz";

/// How many addressed partitions one community has.
///
/// A node with an addressed (live mention) subscription retains every
/// partition of the community, so this is the most topics one community adds
/// to a node. More partitions spread one community's addressed events over
/// more delivery workers; fewer cost fewer Redis subscriptions. Changing it
/// is a protocol change: every node must agree on where a channel's events go.
pub const ADDRESSED_SHARDS: u8 = 16;

/// One partition of a community's addressed events, chosen by channel.
///
/// A channel always maps to the same partition, so a channel's events stay
/// ordered on the one delivery worker that serves it, while a community's
/// channels spread over [`ADDRESSED_SHARDS`] partitions instead of one hot
/// topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AddressedShard(u8);

impl AddressedShard {
    /// The partition that carries `channel_id`'s addressed events.
    pub fn for_channel(channel_id: Uuid) -> Self {
        let bits = channel_id.as_u128();
        // Fold both halves so a time-ordered UUID's constant high bits do not
        // decide the partition.
        let folded = (bits ^ (bits >> 64)) as u64;
        Self((folded % u64::from(ADDRESSED_SHARDS)) as u8)
    }

    /// The partition numbered `index`, or `None` past [`ADDRESSED_SHARDS`].
    pub fn from_index(index: u8) -> Option<Self> {
        (index < ADDRESSED_SHARDS).then_some(Self(index))
    }

    /// Every partition of a community.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..ADDRESSED_SHARDS).map(Self)
    }

    /// This partition's number, below [`ADDRESSED_SHARDS`].
    pub fn index(self) -> u8 {
        self.0
    }
}

/// A tenant-local event routing scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventTopic {
    /// Events for one exact channel id.
    Channel(Uuid),
    /// Community-global events that are not exact-channel routed.
    Global,
    /// Channel events that carry a `p` tag, for readers that subscribed to
    /// mentions without naming channels. The partition is chosen by the
    /// event's channel; the payload is an
    /// [`AddressedEnvelope`](crate::addressed::AddressedEnvelope), which names
    /// the channel the relay resolved for the event.
    Addressed(AddressedShard),
}

/// A fully qualified event topic, including its server-resolved community.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EventTopicKey {
    /// Server-resolved community id.
    pub community_id: CommunityId,
    /// Tenant-local routing scope.
    pub topic: EventTopic,
}

impl EventTopicKey {
    /// Build a topic key from a resolved tenant context.
    pub fn from_context(ctx: &TenantContext, topic: EventTopic) -> Self {
        Self {
            community_id: ctx.community(),
            topic,
        }
    }

    /// Redis pub/sub channel name for this topic.
    pub fn redis_channel(&self) -> String {
        match self.topic {
            EventTopic::Channel(channel_id) => {
                format!("{BUZZ_PREFIX}:{}:channel:{channel_id}", self.community_id)
            }
            EventTopic::Global => format!("{BUZZ_PREFIX}:{}:global", self.community_id),
            EventTopic::Addressed(shard) => {
                format!("{BUZZ_PREFIX}:{}:addressed:{}", self.community_id, shard.0)
            }
        }
    }

    /// Parse a Redis pub/sub channel name into a scoped event topic.
    pub fn parse_redis_channel(channel: &str) -> Result<Self, PubSubError> {
        let mut parts = channel.split(':');
        let Some(prefix) = parts.next() else {
            return Err(PubSubError::InvalidChannelKey(channel.to_string()));
        };
        if prefix != BUZZ_PREFIX {
            return Err(PubSubError::InvalidChannelKey(channel.to_string()));
        }

        let Some(community) = parts.next() else {
            return Err(PubSubError::InvalidChannelKey(channel.to_string()));
        };
        let community_id = Uuid::parse_str(community)
            .map(CommunityId::from_uuid)
            .map_err(|_| PubSubError::InvalidChannelKey(channel.to_string()))?;

        let Some(scope) = parts.next() else {
            return Err(PubSubError::InvalidChannelKey(channel.to_string()));
        };

        let topic = match scope {
            "global" => {
                if parts.next().is_some() {
                    return Err(PubSubError::InvalidChannelKey(channel.to_string()));
                }
                EventTopic::Global
            }
            "channel" => {
                let Some(channel_id) = parts.next() else {
                    return Err(PubSubError::InvalidChannelKey(channel.to_string()));
                };
                if parts.next().is_some() {
                    return Err(PubSubError::InvalidChannelKey(channel.to_string()));
                }
                EventTopic::Channel(
                    Uuid::parse_str(channel_id)
                        .map_err(|_| PubSubError::InvalidChannelKey(channel.to_string()))?,
                )
            }
            "addressed" => {
                let Some(shard) = parts.next() else {
                    return Err(PubSubError::InvalidChannelKey(channel.to_string()));
                };
                if parts.next().is_some() {
                    return Err(PubSubError::InvalidChannelKey(channel.to_string()));
                }
                let shard = shard
                    .parse::<u8>()
                    .ok()
                    .and_then(AddressedShard::from_index)
                    .ok_or_else(|| PubSubError::InvalidChannelKey(channel.to_string()))?;
                EventTopic::Addressed(shard)
            }
            _ => return Err(PubSubError::InvalidChannelKey(channel.to_string())),
        };

        Ok(Self {
            community_id,
            topic,
        })
    }
}

/// Redis channel for exact-channel events under `ctx`.
pub fn channel_key(ctx: &TenantContext, channel_id: Uuid) -> String {
    EventTopicKey::from_context(ctx, EventTopic::Channel(channel_id)).redis_channel()
}

/// Redis channel for community-global events under `ctx`.
pub fn global_key(ctx: &TenantContext) -> String {
    EventTopicKey::from_context(ctx, EventTopic::Global).redis_channel()
}

/// Redis channel for the addressed partition that carries `channel_id`'s
/// events under `ctx`.
pub fn addressed_key(ctx: &TenantContext, channel_id: Uuid) -> String {
    EventTopicKey::from_context(
        ctx,
        EventTopic::Addressed(AddressedShard::for_channel(channel_id)),
    )
    .redis_channel()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(id: u128, host: &str) -> TenantContext {
        TenantContext::resolved(CommunityId::from_uuid(Uuid::from_u128(id)), host)
    }

    #[test]
    fn channel_key_includes_community_and_channel() {
        let ctx = ctx(0xaaaa, "a.example");
        let channel_id = Uuid::from_u128(0xbbbb);

        assert_eq!(
            channel_key(&ctx, channel_id),
            format!("buzz:{}:channel:{channel_id}", ctx.community())
        );
    }

    #[test]
    fn global_key_includes_community() {
        let ctx = ctx(0xaaaa, "a.example");

        assert_eq!(global_key(&ctx), format!("buzz:{}:global", ctx.community()));
    }

    #[test]
    fn same_channel_in_two_communities_has_different_topics() {
        let community_a = ctx(0xaaaa, "a.example");
        let community_b = ctx(0xbbbb, "b.example");
        let channel_id = Uuid::from_u128(0xcccc);

        assert_ne!(
            channel_key(&community_a, channel_id),
            channel_key(&community_b, channel_id)
        );
    }

    #[test]
    fn parses_channel_topic() {
        let community_id = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let channel_id = Uuid::from_u128(0xbbbb);
        let raw = format!("buzz:{community_id}:channel:{channel_id}");

        assert_eq!(
            EventTopicKey::parse_redis_channel(&raw).unwrap(),
            EventTopicKey {
                community_id,
                topic: EventTopic::Channel(channel_id),
            }
        );
    }

    #[test]
    fn parses_global_topic() {
        let community_id = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        let raw = format!("buzz:{community_id}:global");

        assert_eq!(
            EventTopicKey::parse_redis_channel(&raw).unwrap(),
            EventTopicKey {
                community_id,
                topic: EventTopic::Global,
            }
        );
    }

    #[test]
    fn addressed_topic_round_trips_every_shard() {
        let community_id = CommunityId::from_uuid(Uuid::from_u128(0xaaaa));
        for shard in AddressedShard::all() {
            let key = EventTopicKey {
                community_id,
                topic: EventTopic::Addressed(shard),
            };
            assert_eq!(
                key.redis_channel(),
                format!("buzz:{community_id}:addressed:{}", shard.index())
            );
            assert_eq!(
                EventTopicKey::parse_redis_channel(&key.redis_channel()).unwrap(),
                key
            );
        }
        assert_eq!(AddressedShard::all().count(), usize::from(ADDRESSED_SHARDS));
    }

    #[test]
    fn addressed_shard_is_stable_in_range_and_spreads_channels() {
        let channel = Uuid::from_u128(0x1234_5678_9abc_def0_1111_2222_3333_4444);
        assert_eq!(
            AddressedShard::for_channel(channel),
            AddressedShard::for_channel(channel)
        );
        let mut seen = std::collections::HashSet::new();
        for n in 0..4096u128 {
            let shard =
                AddressedShard::for_channel(Uuid::from_u128(n.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            assert!(shard.index() < ADDRESSED_SHARDS);
            seen.insert(shard);
        }
        assert_eq!(
            seen.len(),
            usize::from(ADDRESSED_SHARDS),
            "channels reach every partition, so no one topic is hot"
        );
        // A time-ordered UUID's constant high bits must not pick the shard.
        let ordered: std::collections::HashSet<_> = (0..256u128)
            .map(|n| AddressedShard::for_channel(Uuid::from_u128((0x0190_0000_0000u128 << 80) | n)))
            .collect();
        assert!(ordered.len() > 1);
    }

    #[test]
    fn rejects_malformed_addressed_topics() {
        let community = "00000000-0000-0000-0000-00000000aaaa";
        for raw in [
            format!("buzz:{community}:addressed"),
            format!("buzz:{community}:addressed:16"),
            format!("buzz:{community}:addressed:-1"),
            format!("buzz:{community}:addressed:x"),
            format!("buzz:{community}:addressed:1:extra"),
        ] {
            assert!(
                EventTopicKey::parse_redis_channel(&raw).is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }

    #[test]
    fn rejects_malformed_or_wrong_prefix_topics() {
        for raw in [
            "",
            "not-buzz:00000000-0000-0000-0000-00000000aaaa:global",
            "buzz:not-a-uuid:global",
            "buzz:00000000-0000-0000-0000-00000000aaaa",
            "buzz:00000000-0000-0000-0000-00000000aaaa:global:extra",
            "buzz:00000000-0000-0000-0000-00000000aaaa:channel",
            "buzz:00000000-0000-0000-0000-00000000aaaa:channel:not-a-uuid",
            "buzz:00000000-0000-0000-0000-00000000aaaa:presence:abc",
        ] {
            assert!(
                EventTopicKey::parse_redis_channel(raw).is_err(),
                "expected {raw:?} to be rejected"
            );
        }
    }
}
