#![deny(unsafe_code)]
#![warn(missing_docs)]
//! NIP-01 WebSocket relay for Buzz private team communication.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

/// Stdout access log: reads, auth attempts, and connection lifecycle.
pub(crate) mod access;
/// Live mention subscriptions: opt-in marker, request validation, NIP-11 descriptor.
pub mod addressed;
mod admission;
mod build_info;
#[cfg(test)]
mod clippy_ban_witness;
mod community_active;
mod fenced_cache;
mod host_cache;
mod invite_preview;
mod rejection;

/// Shared NIP-FI assertion evaluation, denial rendering, and key pairing.
pub(crate) mod nip_fi_core;
/// NIP-FI session admission gate — per-connection effect-permit and quiescence barrier.
pub(crate) mod nip_fi_gate;
pub(crate) mod nip_fi_session;
pub(crate) mod nip_fi_shadow;
pub(crate) mod nip_fi_shadow_session;
/// NIP-FI test hooks — production barriers for deterministic B1/B2 witnesses.
#[cfg(test)]
pub(crate) mod nip_fi_test_hooks;
/// NIP-FI assertion validation at WebSocket upgrade.
pub(crate) mod nip_fi_upgrade;

/// REST API route handlers.
pub mod api;
/// WebSocket audio relay for huddle voice channels.
pub mod audio;
/// Data backfill registration, automatic start, execution, and readiness.
pub mod backfill;
/// Operator-tunable concurrency caps, re-read from feature flags at runtime.
pub mod concurrency_limits;
/// Relay configuration from environment variables.
pub mod config;
/// Runtime conformance harness — abstract trace emission at the
/// ingest/read accept-reject boundary, replayed against
/// `docs/spec/MultiTenantRelay.tla` by the independent `buzz-conformance`
/// checker.
pub mod conformance;
/// WebSocket connection lifecycle and state.
pub mod connection;
/// Relay error types.
pub mod error;
/// WebSocket message handlers for NIP-01 client commands.
pub mod handlers;
/// Stateless HMAC-signed relay invite tokens (mint/verify).
pub mod invite_token;
/// Fixed-schema evidence for the relay's earliest startup steps.
pub mod lifecycle;
/// Fences cache refills against invalidation.
mod load_fence;
mod members_only;
mod membership_cache;
/// Inter-relay mesh startup wiring (`BUZZ_MESH` seam).
pub mod mesh_boot;
/// Prometheus metrics: recorder, upkeep, HTTP middleware.
pub mod metrics;
/// NIP-11 relay information document.
pub mod nip11;
mod nip98;
/// NIP-FI relay configuration: mode, issuer registry, JWKS warm/refresh.
pub mod nip_fi_config;
/// NIP-FI HTTP ingress enforcement: assertion extraction, verification,
/// key-pairing check, and deny-map gate for every protected HTTP surface.
pub(crate) mod nip_fi_http;
/// NIP-FI Nostr issuer policy for host-bound communities.
pub mod nip_fi_nostr_policy;
pub(crate) mod nip_fi_policy;
pub mod nip_fi_resolver;
/// PostgreSQL-backed NIP-FI command replay guard, disconnect store, and pruner.
pub mod nip_fi_store;
/// Live session reconciliation after community allowlist changes.
pub mod nip_fi_virtual_trust;
/// Deployment-global operator-listener mention delivery worker.
pub mod operator_listener;
/// Parsers for env vars read outside `Config`.
pub mod process_env;
/// NIP-01 client/relay message parsing.
pub mod protocol;
/// Durable NIP-PL matcher and delivery worker.
pub mod push_runtime;
/// Readiness-probe telemetry and the per-pod dependency sampler behind `/_status`.
pub mod readiness;
/// Axum router construction.
pub mod router;
/// The worker that re-queues a channel's messages for search when whether
/// every reader reads it changes.
pub mod search_channel_requeue;
pub mod settings;
/// Lets concurrent identical author lookups on `/query` share one read.
mod shared_lookups;
/// Per-key gates that let concurrent cache misses share one database read.
mod shared_reads;
/// Timing for startup work between metrics bind and serving.
pub mod startup_steps;
/// Shared application state.
pub mod state;
pub mod storage_sweep;
/// Push each new per-community storage snapshot to an operator endpoint.
pub mod storage_usage_delivery;
/// Subscription registry with (channel, kind) fan-out index.
pub mod subscription;
/// OpenTelemetry tracing initialisation (tracer provider + OTLP exporter).
pub mod telemetry;
/// Row-zero host binding: resolve the request community from the connection host.
pub mod tenant;
#[cfg(test)]
mod test_support;
/// Relay-side tunnel session directory and routing.
pub mod tunnel;
/// The worker that fills the per-user mentions index from the outbox.
pub mod user_mentions_index;
/// Webhook secret generation and constant-time comparison.
pub mod webhook_secret;
/// Workflow action sink — relay-side implementation of [`buzz_workflow::ActionSink`].
pub mod workflow_sink;

pub use config::Config;
pub use error::{RelayError, Result};
pub use state::AppState;

/// Optional relay-signed verified profiles.
pub mod verified_profiles;

mod single_community;
