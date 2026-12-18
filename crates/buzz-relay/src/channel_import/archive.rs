//! S3 reader for pre-staged per-channel export archives.
//!
//! Expected object layout per community under `{prefix}/{community_id}/`
//! (or `{community_id}/` when `s3_prefix` is empty):
//! - `<prefix>/<community_id>/index.json` — channel catalog with message/thread counts and object keys
//! - `<prefix>/<community_id>/users.json` — external user directory (display names and emails)
//! - `<prefix>/<community_id>/channels/<name>.json.gz` — pre-merged, timestamp-sorted channel messages

use std::sync::Arc;

use async_compression::tokio::bufread::GzipDecoder;
use buzz_core::CommunityId;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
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

/// Validate a relative archive key so it cannot escape the community prefix.
fn validate_relative_key(relative: &str) -> Result<&str, ArchiveError> {
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(ArchiveError::Config(format!(
            "invalid relative archive key: {relative}"
        )));
    }
    Ok(relative)
}

/// Collect chunks from an S3 response stream up to `max_bytes`, dropping the
/// stream immediately if the cumulative size would exceed `max_bytes`.
async fn collect_bounded_stream<S, E>(
    mut stream: S,
    key: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ArchiveError>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    ArchiveError: From<E>,
{
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let new_len = buf.len().saturating_add(chunk.len());
        if new_len > max_bytes {
            drop(stream);
            return Err(ArchiveError::TooLarge {
                key: key.to_string(),
                size: new_len as u64,
                max: max_bytes as u64,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// S3-backed reader for pre-staged channel import archives, bound to one
/// community's `{prefix}/{community_id}/` namespace.
#[derive(Clone)]
pub struct S3ImportArchive {
    bucket: Arc<Bucket>,
    community_id: CommunityId,
    prefix: String,
}

impl S3ImportArchive {
    /// Construct an archive reader scoped to `community_id` from operator configuration.
    pub fn for_community(
        config: &ChannelImportConfig,
        community_id: CommunityId,
    ) -> Result<Self, ArchiveError> {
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

        let base_prefix = config.s3_prefix.trim_matches('/');
        let prefix = if base_prefix.is_empty() {
            community_id.to_string()
        } else {
            format!("{base_prefix}/{community_id}")
        };

        Ok(Self {
            bucket: Arc::from(bucket),
            community_id,
            prefix,
        })
    }

    /// Community this archive reader is scoped to.
    pub fn community_id(&self) -> CommunityId {
        self.community_id
    }

    /// Resolve a relative archive path strictly under `{prefix}/{community_id}/`.
    pub fn object_key(&self, relative: &str) -> Result<String, ArchiveError> {
        let rel = validate_relative_key(relative)?;
        Ok(format!("{}/{rel}", self.prefix))
    }

    async fn get_bytes(&self, relative: &str, max_bytes: usize) -> Result<Vec<u8>, ArchiveError> {
        let key = self.object_key(relative)?;
        let response = self
            .bucket
            .get_object_stream(&key)
            .await
            .map_err(|err| match err {
                S3Error::HttpFailWithBody(404, _) => ArchiveError::NotFound(key.clone()),
                other => ArchiveError::Backend(other),
            })?;
        let status = response.status_code;
        if status == 404 {
            return Err(ArchiveError::NotFound(key));
        }
        if !(200..300).contains(&status) {
            return Err(ArchiveError::Backend(S3Error::HttpFailWithBody(
                status,
                format!("unexpected HTTP status {status} fetching {key}"),
            )));
        }
        collect_bounded_stream(response.bytes, &key, max_bytes).await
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
        validate_relative_key(relative_key)?;
        let raw = self.get_bytes(relative_key, MAX_METADATA_BYTES).await?;
        let json_bytes = if relative_key.ends_with(".gz") {
            let mut decoder =
                GzipDecoder::new(raw.as_slice()).take(MAX_DECOMPRESSED_CHANNEL_BYTES + 1);
            let mut out = Vec::new();
            decoder.read_to_end(&mut out).await?;
            if (out.len() as u64) > MAX_DECOMPRESSED_CHANNEL_BYTES {
                return Err(ArchiveError::TooLarge {
                    key: self.object_key(relative_key)?,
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
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use uuid::Uuid;

    use super::*;

    struct CountingChunkStream {
        chunks: Vec<Result<Bytes, S3Error>>,
        index: usize,
        polled: Arc<AtomicUsize>,
    }

    impl Stream for CountingChunkStream {
        type Item = Result<Bytes, S3Error>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.index >= self.chunks.len() {
                return Poll::Ready(None);
            }
            self.polled.fetch_add(1, Ordering::SeqCst);
            let idx = self.index;
            self.index += 1;
            let item = std::mem::replace(&mut self.chunks[idx], Ok(Bytes::new()));
            Poll::Ready(Some(item))
        }
    }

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

    #[tokio::test]
    async fn bounded_stream_stops_immediately_when_limit_exceeded() {
        let polled = Arc::new(AtomicUsize::new(0));
        let stream = CountingChunkStream {
            chunks: vec![
                Ok(Bytes::from_static(b"1234")),
                Ok(Bytes::from_static(b"56789")),
                Ok(Bytes::from_static(b"never-read")),
            ],
            index: 0,
            polled: Arc::clone(&polled),
        };

        let err = collect_bounded_stream(stream, "imports/c1/index.json", 8)
            .await
            .expect_err("stream exceeding max_bytes must fail");

        assert!(
            matches!(
                err,
                ArchiveError::TooLarge {
                    ref key,
                    size: 9,
                    max: 8,
                } if key == "imports/c1/index.json"
            ),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            polled.load(Ordering::SeqCst),
            2,
            "stream must stop after the overflowing chunk without polling subsequent chunks"
        );
    }

    #[tokio::test]
    async fn bounded_stream_accepts_payload_at_exact_limit() {
        let polled = Arc::new(AtomicUsize::new(0));
        let stream = CountingChunkStream {
            chunks: vec![
                Ok(Bytes::from_static(b"1234")),
                Ok(Bytes::from_static(b"5678")),
            ],
            index: 0,
            polled: Arc::clone(&polled),
        };

        let bytes = collect_bounded_stream(stream, "imports/c1/index.json", 8)
            .await
            .expect("payload equal to max_bytes should succeed");
        assert_eq!(bytes, b"12345678");
        assert_eq!(polled.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn community_archives_have_disjoint_prefixes_and_reject_escape() {
        let c1 = CommunityId::from_uuid(Uuid::new_v4());
        let c2 = CommunityId::from_uuid(Uuid::new_v4());

        // With non-empty prefix (trimmed of leading/trailing slashes).
        let cfg = ChannelImportConfig::for_test("archive-bucket", "/imports/");
        let a1 = S3ImportArchive::for_community(&cfg, c1).unwrap();
        let a2 = S3ImportArchive::for_community(&cfg, c2).unwrap();

        let k1_index = a1.object_key("index.json").unwrap();
        let k2_index = a2.object_key("index.json").unwrap();
        assert_eq!(k1_index, format!("imports/{c1}/index.json"));
        assert_eq!(k2_index, format!("imports/{c2}/index.json"));
        assert_ne!(k1_index, k2_index);

        let k1_chan = a1.object_key("channels/general.json.gz").unwrap();
        let k2_chan = a2.object_key("channels/general.json.gz").unwrap();
        assert!(k1_chan.starts_with(&format!("imports/{c1}/")));
        assert!(k2_chan.starts_with(&format!("imports/{c2}/")));
        assert!(!k1_chan.starts_with(&format!("imports/{c2}/")));
        assert!(!k2_chan.starts_with(&format!("imports/{c1}/")));

        // With empty prefix.
        let empty_cfg = ChannelImportConfig::for_test("archive-bucket", "");
        let a1_empty = S3ImportArchive::for_community(&empty_cfg, c1).unwrap();
        let a2_empty = S3ImportArchive::for_community(&empty_cfg, c2).unwrap();
        assert_eq!(
            a1_empty.object_key("users.json").unwrap(),
            format!("{c1}/users.json")
        );
        assert_eq!(
            a2_empty.object_key("users.json").unwrap(),
            format!("{c2}/users.json")
        );

        // Path-escape attempts cannot reach outside {community_id}/ (including sibling communities).
        let escape_attempts = [
            format!("../{c2}/index.json"),
            format!("channels/../../{c2}/channels/general.json.gz"),
            format!("/{c2}/index.json"),
            "/index.json".to_string(),
            "channels/../secret.json".to_string(),
            "channels\\..\\secret.json".to_string(),
            "./index.json".to_string(),
            "channels//general.json.gz".to_string(),
            "".to_string(),
        ];
        for bad in &escape_attempts {
            assert!(
                matches!(a1.object_key(bad), Err(ArchiveError::Config(_))),
                "expected traversal/invalid key {bad:?} to be rejected"
            );
            assert!(
                matches!(a1_empty.object_key(bad), Err(ArchiveError::Config(_))),
                "expected traversal/invalid key {bad:?} to be rejected with empty prefix"
            );
        }
    }
}
