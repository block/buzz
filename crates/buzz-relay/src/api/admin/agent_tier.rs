//! Operator routes that read and set an agent's message rate tier.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    Json,
};
use nostr::PublicKey;
use serde::{Deserialize, Serialize};

use crate::{
    access::AccessSlot,
    admission::agent_tier::{self, AgentTier},
    state::AppState,
};

use super::{auth, error::ApiError};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SetTier {
    tier: AgentTier,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TierEntry {
    pubkey: String,
    tier: AgentTier,
    messages_per_minute: u64,
}

impl TierEntry {
    fn new(state: &AppState, pubkey: &PublicKey, tier: AgentTier) -> Self {
        Self {
            pubkey: pubkey.to_hex(),
            tier,
            messages_per_minute: tier
                .messages_per_min(|setting| state.feature_flags.deployment_default(setting)),
        }
    }
}

pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
) -> Result<Json<TierEntry>, ApiError> {
    auth::authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .operator(&slot)?;
    let pubkey = parse_pubkey(&pubkey_hex)?;

    let tier = agent_tier::read(&state.redis_pool, &pubkey)
        .await
        .map_err(storage_unavailable)?;
    Ok(Json(TierEntry::new(&state, &pubkey, tier)))
}

pub(super) async fn put(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
    body: Bytes,
) -> Result<Json<TierEntry>, ApiError> {
    let operator = auth::authorize_write(&state, &slot, &headers, &method, &uri, Some(&body))
        .await?
        .operator(&slot)?;
    let pubkey = parse_pubkey(&pubkey_hex)?;
    let SetTier { tier } = serde_json::from_slice(&body).map_err(|_| {
        ApiError::bad_request(
            "invalid_body",
            "tier must be standard, elevated or platform",
        )
    })?;

    agent_tier::set(&state.redis_pool, &pubkey, tier)
        .await
        .map_err(storage_unavailable)?;
    tracing::info!(
        operator_pubkey = %hex::encode(operator.pubkey),
        agent_pubkey = %pubkey.to_hex(),
        ?tier,
        "agent rate tier updated",
    );
    Ok(Json(TierEntry::new(&state, &pubkey, tier)))
}

/// A path pubkey: 64 hex characters naming a valid key, else 404 like the
/// other pubkey routes.
fn parse_pubkey(hex: &str) -> Result<PublicKey, ApiError> {
    if hex.len() != 64 {
        return Err(ApiError::not_found());
    }
    PublicKey::from_hex(hex).map_err(|_| ApiError::not_found())
}

fn storage_unavailable(error: redis::RedisError) -> ApiError {
    tracing::warn!(%error, "agent rate tier storage unavailable");
    ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "agent_rate_tier_unavailable",
        message: "agent rate tier storage unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_pubkey_must_be_a_full_valid_key() {
        let key = nostr::Keys::generate().public_key();
        assert_eq!(parse_pubkey(&key.to_hex()).unwrap(), key);
        assert_eq!(
            parse_pubkey(&key.to_hex().to_ascii_uppercase()).unwrap(),
            key
        );
        for bad in ["", "ab", &"g".repeat(64), &format!("{}00", key.to_hex())] {
            assert_eq!(parse_pubkey(bad).unwrap_err().status, StatusCode::NOT_FOUND);
        }
    }
}
