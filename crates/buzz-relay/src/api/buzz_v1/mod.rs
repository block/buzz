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
/// a kind-24260 event (`docs/buzz-v1-activity.md`, Read-state signal).
pub const FEATURES: &[&str] = &["read_state_signal"];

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
