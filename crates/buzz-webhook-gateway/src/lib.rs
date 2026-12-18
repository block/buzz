//! Webhook webhook gateway: verifies provider deliveries at the edge, stores
//! them durably, fans each out to the channel subscriptions of its
//! integration, and sends the matches to the owning community relay as signed
//! kind-9 channel messages.
pub mod channel_subscriptions;
pub mod config;
pub mod fanout;
pub mod filter;
pub mod forwarder;
pub mod http;
pub mod intake;
pub mod management;
pub mod metrics;
pub mod postgres;
pub mod providers;
pub mod relay_client;
pub mod relay_ws;
pub mod remote_signer;
pub mod secrets;
pub mod signer;
pub mod store;
pub mod subscription_artifact;
mod worker;
pub use http::{private_router, router, AppState};

/// Select the gateway log filter, including delivery outcomes by default.
pub fn log_env_filter(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::new(
        rust_log.unwrap_or(
            "error,buzz_webhook_gateway=warn,buzz_webhook_gateway::delivery_outcome=info",
        ),
    )
}
