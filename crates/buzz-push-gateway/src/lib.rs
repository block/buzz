//! Stateful, capability-gated APNs and FCM last hop for NIP-PL.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

pub mod android_attestation;
pub mod apns;
pub mod app_attest;
pub mod authority;
pub mod aws_credentials;
pub mod aws_sigv4;
pub mod config;
pub mod fcm;
pub(crate) mod fcm_federation;
pub mod grant;
pub mod http;
pub mod metrics;
pub mod model;
pub mod postgres;
pub mod signed_call_limiter;
pub(crate) mod strict_json;
pub mod token;
pub use http::{router, router_with_metrics, AppState};

#[cfg(test)]
mod http_delivery_tests;
