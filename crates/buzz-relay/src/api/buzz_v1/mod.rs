//! Private accessory API. Conversation authority remains signed Nostr events.

mod agents;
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

/// Narrow versioned router; unknown accessory paths never return SPA HTML.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/me/activity", get(handlers::activity))
        .route("/me/mentions", get(handlers::mentions))
        .route("/me/read-state", post(handlers::write))
        .route("/community/agents", get(agents::list))
        .fallback(|| async { auth::Error::new(axum::http::StatusCode::NOT_FOUND, "not_found") })
        .with_state(state)
}

#[cfg(test)]
mod postgres_tests;
