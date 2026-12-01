#![deny(unsafe_code)]
// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

pub mod connection;
pub mod error;
pub mod message;

pub use connection::{publish_event, NostrWsConnection};
pub use error::WsClientError;
pub use message::{build_auth_event, parse_relay_message, OkResponse, RelayMessage};
pub use tokio_tungstenite::tungstenite::http::{HeaderMap, HeaderName, HeaderValue};

/// TLS connector used for an explicitly configured relay connection.
pub use tokio_tungstenite::Connector;
