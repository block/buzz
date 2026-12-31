//! Private accessory API. Conversation authority remains signed Nostr events.

mod agents;
mod auth;
mod eligible;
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
/// against every later relay (`docs/buzz-v1-activity.md`, Compatibility). An
/// addition is named in NIP-11 `supported_extensions` as `buzz-v1-<name>`,
/// pushed inside the `buzz_v1_enabled` block of `nip11_document`, where the
/// `buzz_v1` descriptor is set.
pub const VERSION: u32 = 2;

/// The `supported_extensions` name of the read-state signal, an addition to
/// version 2 (`docs/buzz-v1-activity.md`, Read-state signal). Discovery lists it
/// only where `buzz_v1` is served and only when
/// `BUZZ_V1_READ_STATE_SIGNAL_ENABLED` is set.
pub const READ_STATE_SIGNAL_EXTENSION: &str = "buzz-v1-read-state-signal";

/// The `supported_extensions` name of the owner-linked agent directory, an
/// addition to version 2 (`docs/community-agent-directory.md`). Discovery lists
/// it wherever `buzz_v1` is served, since the route is mounted with it.
pub const COMMUNITY_AGENTS_EXTENSION: &str = "buzz-v1-community-agents";

/// The installation-scoped push preview lookup.
pub const PUSH_ELIGIBLE_EXTENSION: &str = "buzz-v1-push-eligible";

/// Application timeout for a preview outside protected NIP-FI admission.
pub(crate) fn preview_unavailable() -> axum::response::Response {
    use axum::response::IntoResponse;
    auth::Error::unavailable().into_response()
}

/// Narrow versioned router; unknown accessory paths never return SPA HTML.
pub fn router(state: Arc<AppState>) -> Router {
    let mut router = Router::new();
    // Existing v2 leases still need lookups while advertisement rolls back.
    if state.config.push_enabled {
        router = router.route(
            "/push/eligible",
            post(eligible::lookup).layer(axum::extract::DefaultBodyLimit::max(8192)),
        );
    }
    router
        .route("/me/activity", get(handlers::activity))
        .route("/me/mentions", get(handlers::mentions))
        .route("/me/follows", get(handlers::follows))
        .route("/me/read-state", post(handlers::write))
        .route("/community/agents", get(agents::list))
        .fallback(|| async { auth::Error::new(axum::http::StatusCode::NOT_FOUND, "not_found") })
        .with_state(state)
}

#[cfg(test)]
mod postgres_tests;
