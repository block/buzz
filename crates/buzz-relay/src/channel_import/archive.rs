//! S3 reader for pre-staged per-channel export archives.
//!
//! Expected object layout under `prefix`:
//! - `<prefix>/index.json` — channel catalog with message/thread counts and object keys
//! - `<prefix>/users.json` — external user directory (display names and emails)
//! - `<prefix>/channels/<name>.json.gz` — pre-merged, timestamp-sorted channel messages

use std::sync::Arc;

use async_compression::tokio::bufread::GzipDecoder;
use s3::creds::Credentials;
use s3::error::S3Error;
use s3::{Bucket, Region};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;

use crate::channel_import::slack::SlackMessage;
use crate::config::ChannelImportConfig;

/// Maximum compressed object size accepted for `index.json` or `users.json` (64 MiB).
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
/// Maximum decompressed JSON size accepted for a single channel archive (256 MiB).
const MAX_DECOMPRESSED_CHANNEL_BYTES: u64 = 256 * 1024 * 1024;

/// Errors returned when reading pre-staged import archives from object storage.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    /// Storage backend configuration is invalid.
    #[error("channel import archive config error: {0}")]
    Config(String),
    /// Requested object was not found in S3.
    #[error("archive object not found: {0}")]
    NotFound(String),
    /// Object exceeded the bounded size limit.
    #[error("archive object too large: {key} ({size} bytes, max {max})")]
    TooLarge {
        /// Object key.
        key: String,
        /// Observed size.
        size: u64,
        /// Allowed maximum.
        max: u64,
    },
    /// Underlying S3 request failed.
    #[error("s3 error: {0}")]
    Backend(#[from] S3Error),
    /// Decompression failed.
    #[error("gzip decompression error: {0}")]
    Decompress(#[from] std::io::Error),
    /// JSON deserialization failed.
    #[error("archive json parse error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Top-level catalog (`index.json`) describing channels available for opt-in import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveIndex {
    /// Schema version (currently `1`).
    #[serde(default = "default_index_version")]
    pub version: u32,
    /// Export source type (e.g. `"slack"`).
    #[serde(default = "default_source_type")]
    pub source_type: String,
    /// Available channels.
    pub channels: Vec<ArchiveChannelEntry>,
}

fn default_index_version() -> u32 {
    1
}

fn default_source_type() -> String {
    "slack".to_string()
}

/// One channel entry inside `index.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveChannelEntry {
    /// External channel ID (e.g. `C01234567`).
    pub source_channel_id: String,
    /// External channel slug/name.
    pub name: String,
    /// Optional channel purpose.
    #[serde(default)]
    pub purpose: Option<String>,
    /// Optional channel topic.
    #[serde(default)]
    pub topic: Option<String>,
    /// Total messages in this channel archive.
    pub message_count: i32,
    /// Total thread roots with replies in this channel archive.
    #[serde(default)]
    pub thread_count: i32,
    /// Earliest message timestamp string (`"secs.micros"`).
    #[serde(default)]
    pub first_ts: Option<String>,
    /// Latest message timestamp string (`"secs.micros"`).
    #[serde(default)]
    pub last_ts: Option<String>,
    /// Relative key under the configured prefix (e.g. `"channels/general.json.gz"`).
    pub s3_key: String,
}

/// One user entry inside `users.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveUser {
    /// External user ID (e.g. `U01234567`).
    pub id: String,
    /// Handle / username.
    #[serde(default)]
    pub name: String,
    /// Full real name.
    #[serde(default)]
    pub real_name: Option<String>,
    /// Preferred display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Email address used to match a verified community identity.
    #[serde(default)]
    pub email: Option<String>,
    /// Whether this account is a bot/app user.
    #[serde(default)]
    pub is_bot: bool,
    /// Whether this account was deactivated.
    #[serde(default)]
    pub deleted: bool,
    /// Optional nested Slack `profile` object for raw `users.json` compatibility.
    #[serde(default)]
    pub profile: Option<ArchiveUserProfile>,
}

/// Subset of Slack's nested `user.profile` JSON object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveUserProfile {
    /// Preferred display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Real name.
    #[serde(default)]
    pub real_name: Option<String>,
    /// Email address.
    #[serde(default)]
    pub email: Option<String>,
}

impl ArchiveUser {
    /// Best human-readable display name for this user.
    pub fn best_display_name(&self) -> String {
        for s in [
            self.display_name.as_deref(),
            self.profile
                .as_ref()
                .and_then(|p| p.display_name.as_deref()),
            self.real_name.as_deref(),
            self.profile.as_ref().and_then(|p| p.real_name.as_deref()),
            Some(self.name.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        self.id.clone()
    }

    /// Lowercased email address if present.
    pub fn best_email(&self) -> Option<String> {
        let raw = self
            .email
            .as_deref()
            .or_else(|| self.profile.as_ref().and_then(|p| p.email.as_deref()))?;
        let trimmed = raw.trim().to_ascii_lowercase();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

/// S3-backed reader for pre-staged channel import archives.
#[derive(Clone)]
pub struct S3ImportArchive {
    bucket: Arc<Bucket>,
    prefix: String,
}

impl S3ImportArchive {
    /// Construct an archive reader from operator configuration.
    pub fn from_config(config: &ChannelImportConfig) -> Result<Self, ArchiveError> {
        let region = match config.s3_endpoint.as_deref() {
            Some(endpoint) if !endpoint.is_empty() => Region::Custom {
                region: config.s3_region.clone(),
                endpoint: endpoint.to_string(),
            },
            _ => config
                .s3_region
                .parse::<Region>()
                .map_err(|e| ArchiveError::Config(format!("invalid S3 region: {e}")))?,
        };

        let creds = match (config.s3_access_key(), config.s3_secret_key()) {
            (Some(ak), Some(sk)) if !ak.is_empty() && !sk.is_empty() => {
                Credentials::new(Some(ak), Some(sk), None, None, None)
            }
            (None, None) => Credentials::default(),
            (Some(""), Some("")) => Credentials::default(),
            _ => {
                return Err(ArchiveError::Config(
                    "channel import S3 access_key and secret_key must both be set or both empty"
                        .to_string(),
                ));
            }
        }
        .map_err(|e| ArchiveError::Backend(S3Error::Credentials(e)))?;

        let bucket = Bucket::new(&config.s3_bucket, region, creds)?;
        let bucket = if config.s3_path_style {
            bucket.with_path_style()
        } else {
            bucket
        };

        Ok(Self {
            bucket: Arc::from(bucket),
            prefix: config.s3_prefix.trim_matches('/').to_string(),
        })
    }

    /// Resolve a relative archive path under the configured prefix.
    pub fn object_key(&self, relative: &str) -> String {
        let rel = relative.trim_start_matches('/');
        if self.prefix.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{rel}", self.prefix)
        }
    }

    async fn get_bytes(&self, relative: &str, max_bytes: usize) -> Result<Vec<u8>, ArchiveError> {
        let key = self.object_key(relative);
        let response = self
            .bucket
            .get_object(&key)
            .await
            .map_err(|err| match err {
                S3Error::HttpFailWithBody(404, _) => ArchiveError::NotFound(key.clone()),
                other => ArchiveError::Backend(other),
            })?;
        let status = response.status_code();
        if status == 404 {
            return Err(ArchiveError::NotFound(key));
        }
        if !(200..300).contains(&status) {
            return Err(ArchiveError::Backend(S3Error::HttpFailWithBody(
                status,
                String::from_utf8_lossy(response.as_slice()).into_owned(),
            )));
        }
        let bytes = response.into_bytes();
        if bytes.len() > max_bytes {
            return Err(ArchiveError::TooLarge {
                key,
                size: bytes.len() as u64,
                max: max_bytes as u64,
            });
        }
        Ok(bytes.to_vec())
    }

    /// Fetch and parse `index.json`.
    pub async fn load_index(&self) -> Result<ArchiveIndex, ArchiveError> {
        let bytes = self.get_bytes("index.json", MAX_METADATA_BYTES).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Fetch and parse `users.json`.
    pub async fn load_users(&self) -> Result<Vec<ArchiveUser>, ArchiveError> {
        let bytes = self.get_bytes("users.json", MAX_METADATA_BYTES).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Fetch, optionally gunzip, and parse one pre-merged channel JSON archive.
    pub async fn load_channel_messages(
        &self,
        relative_key: &str,
    ) -> Result<Vec<SlackMessage>, ArchiveError> {
        // Reject path traversal outside the archive prefix.
        if relative_key.contains("..") || relative_key.starts_with('/') {
            return Err(ArchiveError::Config(format!(
                "invalid relative channel key: {relative_key}"
            )));
        }
        let raw = self.get_bytes(relative_key, MAX_METADATA_BYTES).await?;
        let json_bytes = if relative_key.ends_with(".gz") {
            let mut decoder =
                GzipDecoder::new(raw.as_slice()).take(MAX_DECOMPRESSED_CHANNEL_BYTES + 1);
            let mut out = Vec::new();
            decoder.read_to_end(&mut out).await?;
            if (out.len() as u64) > MAX_DECOMPRESSED_CHANNEL_BYTES {
                return Err(ArchiveError::TooLarge {
                    key: self.object_key(relative_key),
                    size: out.len() as u64,
                    max: MAX_DECOMPRESSED_CHANNEL_BYTES,
                });
            }
            out
        } else {
            raw
        };
        Ok(serde_json::from_slice(&json_bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_user_prefers_display_name_and_lowercases_email() {
        let user = ArchiveUser {
            id: "U1".to_string(),
            name: "alice".to_string(),
            real_name: Some("Alice Example".to_string()),
            display_name: None,
            email: None,
            is_bot: false,
            deleted: false,
            profile: Some(ArchiveUserProfile {
                display_name: Some("Alice E.".to_string()),
                real_name: Some("Alice Example".to_string()),
                email: Some("Alice@Example.ORG ".to_string()),
            }),
        };
        assert_eq!(user.best_display_name(), "Alice E.");
        assert_eq!(user.best_email().as_deref(), Some("alice@example.org"));
    }

    #[test]
    fn archive_index_deserializes_with_defaults() {
        let raw = r#"{
            "channels": [{
                "source_channel_id": "C123",
                "name": "engineering",
                "message_count": 42,
                "s3_key": "channels/engineering.json.gz"
            }]
        }"#;
        let idx: ArchiveIndex = serde_json::from_str(raw).unwrap();
        assert_eq!(idx.version, 1);
        assert_eq!(idx.source_type, "slack");
        assert_eq!(idx.channels.len(), 1);
        assert_eq!(idx.channels[0].name, "engineering");
    }
}
