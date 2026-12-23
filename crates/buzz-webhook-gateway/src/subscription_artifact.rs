//! The channel-owned webhook subscription record (NIP-AR kind 45010).
use crate::filter::{compile_filter, compile_transform, CompileError, Filter, Transform};
use chrono::{DateTime, Utc};
use nostr::{Event, PublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// The NIP-AR artifact revision kind.
pub const KIND: u16 = 45010;
/// The namespaced artifact type.
pub const RECORD_TYPE: &str = "webhook.subscription";

/// The versioned content of a webhook subscription artifact.
#[derive(Debug, Serialize, Deserialize)]
pub struct Content {
    pub version: u8,
    pub filter: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    /// Stop matching deliveries at this instant. Omitted for permanent rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Derive the NIP-AR UUIDv8 using the agent's lowercase hex public key as the key.
pub fn id(channel: Uuid, agent: PublicKey) -> Uuid {
    let hash = Sha256::digest(format!(
        "nip-ar-artifact\0{channel}\0{RECORD_TYPE}\0{}",
        agent.to_hex()
    ));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

pub(crate) fn tag<'a>(event: &'a Event, name: &str) -> Option<&'a str> {
    event.tags.iter().find_map(|tag| match tag.as_slice() {
        [key, value, ..] if key == name => Some(value.as_str()),
        _ => None,
    })
}

#[derive(Debug)]
pub(crate) struct Rule {
    pub id: Uuid,
    pub channel: Uuid,
    pub filter: Filter,
    pub expires_at: Option<DateTime<Utc>>,
    _transform: Option<Transform>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RuleError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Compile(#[from] CompileError),
}

impl Rule {
    pub(crate) fn compile(event: &Event, artifact: Uuid, channel: Uuid) -> Result<Self, RuleError> {
        let content: Content =
            serde_json::from_str(&event.content).map_err(|e| RuleError::Invalid(e.to_string()))?;
        if content.version != 1 {
            return Err(RuleError::Invalid(
                "unsupported subscription artifact version".into(),
            ));
        }
        let filter = compile_filter(&content.filter)?;
        let transform = content
            .transform
            .as_deref()
            .map(compile_transform)
            .transpose()?;
        Ok(Self {
            id: artifact,
            channel,
            filter,
            expires_at: content.expires_at,
            _transform: transform,
        })
    }
}
