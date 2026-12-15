//! Private accessory API. Conversation authority remains signed Nostr events.

mod auth;
mod handlers;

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
/// against every later relay (`docs/buzz-v1-activity.md`, Compatibility). An
/// addition is named in NIP-11 `supported_extensions` as `buzz-v1-<name>`,
/// pushed inside the `buzz_v1_enabled` block of `nip11_document`, where the
/// `buzz_v1` descriptor is set.
pub const VERSION: u32 = 2;

/// Opt-in channel-wide recipient evidence on `/me/mentions`
/// (`include_channel_mentions=true`), listed only with the fleet switch on.
pub const CHANNEL_MENTIONS_EXTENSION: &str = "buzz-v1-channel-mentions";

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
