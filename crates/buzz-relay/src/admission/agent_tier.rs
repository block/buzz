//! Operator-assigned message rate tiers for agent identities.
//!
//! Every agent starts at [`AgentTier::Standard`]. An operator can move one
//! agent pubkey to a higher tier for the whole deployment. The relay reads the
//! tier each time it checks an agent's message quota, so a change applies to
//! the next write on every replica without a restart.

use buzz_auth::RateLimitConfig;
use buzz_pubsub::RedisConnection;
use nostr::PublicKey;
use redis::RedisResult;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

/// Redis hash of agent pubkey (lowercase hex) to tier name. Standard agents
/// have no field.
const KEY: &str = "buzz:ratelimit:agent_tiers";

/// The message rate tier of an agent identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AgentTier {
    /// The default tier: `agent_standard_messages_per_min`.
    #[default]
    Standard,
    /// `agent_elevated_messages_per_min`.
    Elevated,
    /// `agent_platform_messages_per_min`.
    Platform,
}

impl AgentTier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Elevated => "elevated",
            Self::Platform => "platform",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [Self::Standard, Self::Elevated, Self::Platform]
            .into_iter()
            .find(|tier| tier.as_str() == value)
    }

    /// The tier's message limit per minute under `limits`.
    pub(crate) fn messages_per_min(self, limits: &RateLimitConfig) -> u64 {
        match self {
            Self::Standard => limits.agent_standard_messages_per_min,
            Self::Elevated => limits.agent_elevated_messages_per_min,
            Self::Platform => limits.agent_platform_messages_per_min,
        }
    }
}

/// Reads `pubkey`'s tier. A pubkey with no stored tier is standard.
pub(crate) async fn read(redis: &RedisConnection, pubkey: &PublicKey) -> RedisResult<AgentTier> {
    let stored: Option<String> = redis::cmd("HGET")
        .arg(KEY)
        .arg(pubkey.to_hex())
        .query_async(&mut redis.clone())
        .await?;
    match stored {
        None => Ok(AgentTier::Standard),
        Some(value) => AgentTier::parse(&value).ok_or_else(|| {
            redis::RedisError::from((
                redis::ErrorKind::UnexpectedReturnType,
                "invalid agent rate tier",
            ))
        }),
    }
}

/// Stores `pubkey`'s tier. Standard removes the stored tier, so the hash only
/// holds agents an operator raised.
pub(crate) async fn set(
    redis: &RedisConnection,
    pubkey: &PublicKey,
    tier: AgentTier,
) -> RedisResult<()> {
    let mut command = match tier {
        AgentTier::Standard => redis::cmd("HDEL"),
        _ => redis::cmd("HSET"),
    };
    command.arg(KEY).arg(pubkey.to_hex());
    if tier != AgentTier::Standard {
        command.arg(tier.as_str());
    }
    command.query_async::<()>(&mut redis.clone()).await
}

/// The message limit per minute for the agent `pubkey`.
///
/// If the tier cannot be read, the agent gets the standard limit: the lowest
/// agent limit, never a higher one.
pub(crate) async fn agent_messages_per_min(state: &AppState, pubkey: &PublicKey) -> u64 {
    let limits = &state.auth.config().rate_limits;
    match read(&state.redis_pool, pubkey).await {
        Ok(tier) => tier.messages_per_min(limits),
        Err(error) => {
            tracing::warn!(%error, "agent rate tier unavailable; using the standard tier");
            limits.agent_standard_messages_per_min
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    fn redis() -> RedisConnection {
        let url =
            std::env::var("BUZZ_TEST_REDIS_URL").expect("explicit isolated BUZZ_TEST_REDIS_URL");
        buzz_pubsub::redis_connection(&url).unwrap()
    }

    async fn stored(redis: &RedisConnection, pubkey: &PublicKey) -> Option<String> {
        redis::cmd("HGET")
            .arg(KEY)
            .arg(pubkey.to_hex())
            .query_async(&mut redis.clone())
            .await
            .unwrap()
    }

    #[test]
    fn each_tier_uses_its_configured_limit() {
        let limits = RateLimitConfig {
            agent_standard_messages_per_min: 1,
            agent_elevated_messages_per_min: 2,
            agent_platform_messages_per_min: 3,
            ..RateLimitConfig::default()
        };
        assert_eq!(AgentTier::Standard.messages_per_min(&limits), 1);
        assert_eq!(AgentTier::Elevated.messages_per_min(&limits), 2);
        assert_eq!(AgentTier::Platform.messages_per_min(&limits), 3);
    }

    #[test]
    fn tier_names_round_trip_through_serde_and_storage() {
        for tier in [
            AgentTier::Standard,
            AgentTier::Elevated,
            AgentTier::Platform,
        ] {
            let json = serde_json::to_value(tier).unwrap();
            assert_eq!(json, serde_json::json!(tier.as_str()));
            assert_eq!(serde_json::from_value::<AgentTier>(json).unwrap(), tier);
            assert_eq!(AgentTier::parse(tier.as_str()), Some(tier));
        }
        assert_eq!(AgentTier::parse("Elevated"), None);
    }

    #[tokio::test]
    #[ignore = "requires explicit isolated BUZZ_TEST_REDIS_URL"]
    async fn a_raised_tier_is_stored_and_standard_removes_it() {
        let redis = redis();
        let pubkey = Keys::generate().public_key();
        assert_eq!(read(&redis, &pubkey).await.unwrap(), AgentTier::Standard);

        set(&redis, &pubkey, AgentTier::Platform).await.unwrap();
        assert_eq!(read(&redis, &pubkey).await.unwrap(), AgentTier::Platform);
        assert_eq!(stored(&redis, &pubkey).await.as_deref(), Some("platform"));

        set(&redis, &pubkey, AgentTier::Standard).await.unwrap();
        assert_eq!(read(&redis, &pubkey).await.unwrap(), AgentTier::Standard);
        assert_eq!(stored(&redis, &pubkey).await, None);
    }

    #[tokio::test]
    #[ignore = "requires explicit isolated BUZZ_TEST_REDIS_URL"]
    async fn an_unknown_stored_tier_is_an_error_and_admission_uses_standard() {
        let redis = redis();
        let pubkey = Keys::generate().public_key();
        let _: () = redis::cmd("HSET")
            .arg(KEY)
            .arg(pubkey.to_hex())
            .arg("gold")
            .query_async(&mut redis.clone())
            .await
            .unwrap();
        assert!(read(&redis, &pubkey).await.is_err());

        let mut state = (*crate::state::tests::test_state().await).clone();
        state.redis_pool = redis.clone();
        let limits = &state.auth.config().rate_limits;
        assert_eq!(
            agent_messages_per_min(&state, &pubkey).await,
            limits.agent_standard_messages_per_min
        );
        set(&redis, &pubkey, AgentTier::Standard).await.unwrap();
    }
}
