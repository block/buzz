//! Git hosting — Smart HTTP transport, permission hooks, and policy engine.
//!
//! # Module structure
//!
//! - `transport` — Smart HTTP protocol (info/refs, upload-pack, receive-pack)
//! - `hook` — Pre-receive hook script and injection
//! - `policy` — Internal policy endpoint (HMAC-authenticated callback from hook)
//! - `land` — The governed land: the transaction in which a change takes effect
//! - `reads` — The record of every read of a governed repository
//! - `scan` — The secret scan of everything a push brings, read before the land
//! - `signers` — Who signed each commit a push brings, read before the land

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use tower_http::limit::RequestBodyLimitLayer;

use crate::state::AppState;

pub(crate) mod authority;
pub mod binding;
pub mod cas_publish;
pub(crate) mod gate;
pub mod hook;
pub mod hydrate;
mod introducers;
pub(crate) mod land;
pub mod manifest;
pub mod manifest_event;
pub mod pack_cache;
pub mod policy;
pub(crate) mod reads;
mod scan;
mod settings;
pub(crate) mod signers;
pub mod store;
pub mod transport;

#[cfg(test)]
mod nip_fi_policy_postgres_tests;

pub use transport::git_router;

/// Middleware that rejects requests from non-loopback addresses.
///
/// Defense-in-depth: the internal policy endpoint should only be reachable
/// from localhost (the pre-receive hook runs on the same host as the relay).
async fn require_localhost(req: Request<Body>, next: Next) -> Response {
    let is_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false);

    if !is_loopback {
        return (StatusCode::FORBIDDEN, "internal endpoint: localhost only").into_response();
    }

    next.run(req).await
}

/// Build the internal git policy router.
///
/// Mounted at `/internal/git/policy` — only accessible from localhost.
/// The pre-receive hook calls this to authorize pushes.
/// Body limit: 1 MB (500 refs × ~200 bytes each = ~100 KB typical; 1 MB is generous).
pub fn git_policy_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/internal/git/policy", post(policy::hook_policy_check))
        // Scope both guards to this path; Router::layer also wraps the default
        // fallback, which would reject unrelated unknown URLs after merging.
        .route_layer(RequestBodyLimitLayer::new(1024 * 1024)) // 1 MB
        .route_layer(middleware::from_fn(require_localhost))
        .with_state(state)
}
