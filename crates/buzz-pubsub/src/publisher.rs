//! Event publishing — PUBLISH to Redis via pool connection.

use crate::RedisConnection;
use buzz_core::TenantContext;
use nostr::JsonUtil;
use uuid::Uuid;

use crate::error::PubSubError;
use crate::topic::{self, EventTopic};

/// Returns the Redis pub/sub channel key for `channel_id` under `ctx`.
pub fn channel_key(ctx: &TenantContext, channel_id: Uuid) -> String {
    topic::channel_key(ctx, channel_id)
}

/// Returns the Redis pub/sub channel key for community-global events under `ctx`.
pub fn global_key(ctx: &TenantContext) -> String {
    topic::global_key(ctx)
}

/// Publish `event`, stored under `channel_id`, to the community's addressed
/// topic, with the time the relay stored it.
/// Returns the number of subscribers that received the message.
pub async fn publish_addressed_event(
    pool: &RedisConnection,
    ctx: &TenantContext,
    channel_id: Uuid,
    event: &nostr::Event,
    received_at: chrono::DateTime<chrono::Utc>,
) -> Result<i64, PubSubError> {
    let mut conn = pool.clone();
    let key = topic::addressed_key(ctx);
    let payload = crate::addressed::AddressedEnvelope {
        channel_id,
        event: event.clone(),
        received_at: Some(received_at),
    }
    .encode()?;
    let subscriber_count: i64 = redis::cmd("PUBLISH")
        .arg(&key)
        .arg(&payload)
        .query_async(&mut conn)
        .await?;
    Ok(subscriber_count)
}

/// Returns the number of subscribers that received the message.
pub async fn publish_event(
    pool: &RedisConnection,
    ctx: &TenantContext,
    topic: EventTopic,
    event: &nostr::Event,
) -> Result<i64, PubSubError> {
    let mut conn = pool.clone();
    let key = crate::topic::EventTopicKey::from_context(ctx, topic).redis_channel();
    let payload = event.as_json();
    let subscriber_count: i64 = redis::cmd("PUBLISH")
        .arg(&key)
        .arg(&payload)
        .query_async(&mut conn)
        .await?;
    Ok(subscriber_count)
}
