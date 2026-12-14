//! Operator-assigned message rate tiers for agent identities.
//!
//! Every agent starts at [`AgentTier::Standard`]. An operator can move one
//! agent pubkey to a higher tier for the whole deployment. The relay reads the
//! tier each time it checks an agent's message quota, so a change applies to
//! the next write on every replica without a restart.

use buzz_core::CommunityId;
use buzz_pubsub::RedisConnection;
use nostr::PublicKey;
use redis::RedisResult;
use serde::{Deserialize, Serialize};

use crate::{
    admission::AdmissionError,
    settings::{
        registry::Live, AGENT_ELEVATED_MESSAGES_PER_MIN, AGENT_PLATFORM_MESSAGES_PER_MIN,
        AGENT_STANDARD_MESSAGES_PER_MIN,
    },
    state::AppState,
};

/// Redis hash of agent pubkey (lowercase hex) to tier name. Standard agents
/// have no field.
const KEY: &str = "buzz:ratelimit:agent_tiers";

/// The message rate tier of an agent identity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AgentTier {
    /// The default tier: [`AGENT_STANDARD_MESSAGES_PER_MIN`].
    #[default]
    Standard,
    /// [`AGENT_ELEVATED_MESSAGES_PER_MIN`], floored at the standard limit.
    Elevated,
    /// [`AGENT_PLATFORM_MESSAGES_PER_MIN`], floored at the elevated limit.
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

    /// The tier's message limit per minute, reading each tier setting through
    /// `limit`.
    ///
    /// Each tier is floored at the tier below it, so the limits never descend
    /// even when the configured values do. Standard is then always the lowest
    /// limit, which keeps the standard fallback for an unreadable tier safe.
    pub(crate) fn messages_per_min(self, limit: impl Fn(&Live<u64>) -> u64) -> u64 {
        let standard = limit(&AGENT_STANDARD_MESSAGES_PER_MIN);
        if self == Self::Standard {
            return standard;
        }
        let elevated = limit(&AGENT_ELEVATED_MESSAGES_PER_MIN).max(standard);
        match self {
            Self::Platform => limit(&AGENT_PLATFORM_MESSAGES_PER_MIN).max(elevated),
            _ => elevated,
        }
    }
}

/// The tier name stored for `pubkey`, if any.
async fn stored(redis: &RedisConnection, pubkey: &PublicKey) -> RedisResult<Option<String>> {
    redis::cmd("HGET")
        .arg(KEY)
        .arg(pubkey.to_hex())
        .query_async(&mut redis.clone())
        .await
}

/// Reads `pubkey`'s tier. A pubkey with no stored tier is standard. An unknown
/// stored value is an error.
pub(crate) async fn read(redis: &RedisConnection, pubkey: &PublicKey) -> RedisResult<AgentTier> {
    match stored(redis, pubkey).await? {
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
    let mut connection = redis.clone();
    match tier {
        AgentTier::Standard => {
            redis::cmd("HDEL")
                .arg(KEY)
                .arg(pubkey.to_hex())
                .query_async(&mut connection)
                .await
        }
        _ => {
            redis::cmd("HSET")
                .arg(KEY)
                .arg(pubkey.to_hex())
                .arg(tier.as_str())
                .query_async(&mut connection)
                .await
        }
    }
}

/// The message limit per minute for the agent `pubkey` in `community`.
///
/// An unknown stored tier gives the standard limit. That is the lowest agent
/// limit (see [`AgentTier::messages_per_min`]), so a bad value never raises an
/// agent's quota. A Redis error is [`AdmissionError::Unavailable`]: the quota
/// counters use the same Redis, so the write fails closed now instead of
/// waiting for a second timeout in the quota check.
pub(crate) async fn agent_messages_per_min(
    state: &AppState,
    community: CommunityId,
    pubkey: &PublicKey,
) -> Result<u64, AdmissionError> {
    let tier = match stored(&state.redis_pool, pubkey).await {
        Ok(None) => AgentTier::Standard,
        Ok(Some(value)) => AgentTier::parse(&value).unwrap_or_else(|| {
            tracing::warn!(
                agent_pubkey = %pubkey.to_hex(),
                stored = %value,
                "unknown agent rate tier; using the standard tier",
            );
            AgentTier::Standard
        }),
        Err(error) => {
            tracing::warn!(
                %error,
                agent_pubkey = %pubkey.to_hex(),
                "agent rate tier unavailable",
            );
            return Err(AdmissionError::Unavailable);
        }
    };
    Ok(tier.messages_per_min(|setting| state.feature_flags.for_community(setting, community)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::Keys;

    /// Reads the three tier settings as `standard`, `elevated` and `platform`.
    fn tiers(standard: u64, elevated: u64, platform: u64) -> impl Fn(&Live<u64>) -> u64 {
        move |setting| match setting.env {
            "BUZZ_RATE_LIMIT_AGENT_STANDARD_MESSAGES_PER_MIN" => standard,
            "BUZZ_RATE_LIMIT_AGENT_ELEVATED_MESSAGES_PER_MIN" => elevated,
            "BUZZ_RATE_LIMIT_AGENT_PLATFORM_MESSAGES_PER_MIN" => platform,
            other => panic!("{other} is not an agent tier setting"),
        }
    }

    fn redis() -> RedisConnection {
        let url =
            std::env::var("BUZZ_TEST_REDIS_URL").expect("explicit isolated BUZZ_TEST_REDIS_URL");
        buzz_pubsub::redis_connection(&url).unwrap()
    }

    #[test]
    fn each_tier_uses_its_configured_limit() {
        let limits = tiers(1, 2, 3);
        assert_eq!(AgentTier::Standard.messages_per_min(&limits), 1);
        assert_eq!(AgentTier::Elevated.messages_per_min(&limits), 2);
        assert_eq!(AgentTier::Platform.messages_per_min(&limits), 3);
    }

    /// Mutation: return each configured limit raw → RED (elevated and
    /// platform fall below standard, so the standard fallback would raise them).
    #[test]
    fn out_of_order_limits_are_floored_at_the_tier_below() {
        let limits = tiers(400, 300, 200);
        assert_eq!(AgentTier::Standard.messages_per_min(&limits), 400);
        assert_eq!(AgentTier::Elevated.messages_per_min(&limits), 400);
        assert_eq!(AgentTier::Platform.messages_per_min(&limits), 400);

        let limits = tiers(10, 50, 20);
        assert_eq!(AgentTier::Elevated.messages_per_min(&limits), 50);
        assert_eq!(AgentTier::Platform.messages_per_min(&limits), 50);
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
        assert_eq!(
            stored(&redis, &pubkey).await.unwrap().as_deref(),
            Some("platform")
        );

        set(&redis, &pubkey, AgentTier::Standard).await.unwrap();
        assert_eq!(read(&redis, &pubkey).await.unwrap(), AgentTier::Standard);
        assert_eq!(stored(&redis, &pubkey).await.unwrap(), None);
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

        // Standard configured above elevated: the fallback must not raise an
        // elevated agent whose stored tier became unreadable.
        let mut state = (*crate::state::tests::test_state().await).clone();
        state.redis_pool = redis.clone();
        state.feature_flags =
            std::sync::Arc::new(crate::settings::provider::FeatureFlags::fixed([
                (
                    AGENT_STANDARD_MESSAGES_PER_MIN.key,
                    crate::settings::flags::Value::Int(400),
                ),
                (
                    AGENT_ELEVATED_MESSAGES_PER_MIN.key,
                    crate::settings::flags::Value::Int(300),
                ),
            ]));
        let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
        let fallback = agent_messages_per_min(&state, community, &pubkey)
            .await
            .unwrap();
        let limit = |setting: &Live<u64>| state.feature_flags.for_community(setting, community);
        assert_eq!(fallback, 400);
        for tier in [AgentTier::Elevated, AgentTier::Platform] {
            assert!(fallback <= tier.messages_per_min(limit));
        }
        set(&redis, &pubkey, AgentTier::Standard).await.unwrap();
    }

    /// Mutation: fall back to the standard limit on a Redis error → RED.
    #[tokio::test]
    async fn an_unreachable_tier_store_fails_closed() {
        let state = crate::state::tests::test_state().await;
        let pubkey = Keys::generate().public_key();
        assert_eq!(
            agent_messages_per_min(
                &state,
                CommunityId::from_uuid(uuid::Uuid::new_v4()),
                &pubkey
            )
            .await,
            Err(AdmissionError::Unavailable)
        );
    }
}
