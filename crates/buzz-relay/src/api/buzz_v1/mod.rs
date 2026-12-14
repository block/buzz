//! Private accessory API. Conversation authority remains signed Nostr events.

mod auth;
mod handlers;
mod signal;

use crate::state::AppState;
use axum::{
    routing::{get, post},
    Router,
};
use std::sync::Arc;

/// Public accessory prefix, shared by routing and capability discovery.
pub const BASE_PATH: &str = "/buzz/v1";

/// The contract version discovery advertises. It stays 2: an addition never
/// changes what version 2 defines, so a client built for 2 keeps working
/// against every later relay (`docs/buzz-v1-activity.md`, Compatibility).
pub const VERSION: u32 = 2;

/// Additions to version 2 this relay serves, by name, as discovery lists
/// them. A client sends a new intent type or parameter only when its name is
/// here, and ignores names it does not know. Add a name with the addition.
///
/// `read_state_signal`: a committed write sends the person's own connections
/// a kind-24260 event (`docs/buzz-v1-activity.md`, Read-state signal). Listed
/// only when `BUZZ_V1_READ_STATE_SIGNAL_ENABLED` is set; see
/// [`advertised_features`].
pub const FEATURES: &[&str] = &[READ_STATE_SIGNAL];

/// The name of the read-state signal feature.
const READ_STATE_SIGNAL: &str = "read_state_signal";

/// The names discovery lists on this relay: `FEATURES` less the ones an
/// operator has not turned on yet.
pub fn advertised_features(config: &crate::config::Config) -> Vec<String> {
    FEATURES
        .iter()
        .filter(|name| **name != READ_STATE_SIGNAL || config.buzz_v1_read_state_signal_enabled)
        .map(|name| (*name).to_owned())
        .collect()
}

/// Narrow versioned router; unknown accessory paths never return SPA HTML.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/me/activity", get(handlers::activity))
        .route("/me/mentions", get(handlers::mentions))
        .route("/me/read-state", post(handlers::write))
        .fallback(|| async { auth::Error::new(axum::http::StatusCode::NOT_FOUND, "not_found") })
        .with_state(state)
}

#[cfg(test)]
mod postgres_tests;
