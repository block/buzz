//! Canonical source-agnostic wire types for `/buzz/v1/imports` sessions.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Wire protocol version advertised in NIP-11 `channel_import.version`.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum canonical messages accepted in one batch request.
pub const MAX_BATCH_MESSAGES: usize = 100;
/// Maximum serialized JSON body size accepted by `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/batches` (2 MiB).
pub const MAX_BATCH_BYTES: usize = 2 * 1024 * 1024;
/// Maximum serialized JSON body size accepted by `POST /buzz/v1/imports/jobs` (16 KiB).
pub const MAX_START_REQUEST_BYTES: usize = 16 * 1024;
/// Maximum character length of a wire `ImportMessage.content` field, leaving
/// headroom below [`MAX_CONTENT_CHARS`] for the `**display_name**: ` prefix,
/// attachment notes, and reaction footer composed by the relay.
pub const MAX_WIRE_CONTENT_CHARS: usize = 60_000;
/// Maximum character length of a relay-composed `kind:9` event body.
pub const MAX_CONTENT_CHARS: usize = 65_536;
/// Maximum UTF-8 bytes accepted for a relay-composed `kind:9` event body.
pub const MAX_COMPOSED_CONTENT_BYTES: usize = 256 * 1024;
/// Maximum estimated serialized tag bytes per relay-signed imported event.
pub const MAX_EVENT_TAG_BYTES: usize = 32 * 1024;
/// Maximum character length of an attachment MIME type.
pub const MAX_MIME_TYPE_CHARS: usize = 128;
/// Maximum attachments per imported message.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 32;
/// Maximum reaction entries per imported message.
pub const MAX_REACTIONS_PER_MESSAGE: usize = 64;

/// Validation error returned before persisting or signing an import request.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ValidationError {
    /// Field is empty, too long, or contains disallowed control characters.
    #[error("invalid {field}: {reason}")]
    InvalidField {
        /// Field name.
        field: &'static str,
        /// Human-readable reason.
        reason: &'static str,
    },
    /// Batch size or message count violates protocol bounds.
    #[error("invalid batch: {0}")]
    InvalidBatch(&'static str),
}

/// Author provenance for one imported historical message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportAuthor {
    /// Stable external author identifier (e.g. `"U012345"` or `"bot:B1"`).
    pub source_id: String,
    /// Human-readable display name preserved from the source system.
    pub display_name: String,
    /// Optional 64-char lowercase hex Buzz pubkey for verified `["actor", pubkey]`
    /// attribution. Accepted by `buzz-relay` ONLY when the authenticated caller
    /// holds the relay's Operator role (`RELAY_OPERATOR_PUBKEYS`, owner fallback,
    /// or `relay_operators`); rejected otherwise so channel admins cannot mint
    /// verified Buzz actor tags for other users.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_actor_pubkey: Option<String>,
}

/// Optional attachment descriptor on an imported message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportAttachment {
    /// Original filename or title.
    pub name: String,
    /// Optional Blossom URL where the client uploaded the blob before pushing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Optional 64-char lowercase hex SHA-256 hash matching NIP-94 `imeta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional MIME type (e.g. `"image/png"`, `"application/pdf"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Optional byte size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// Aggregated historical reaction summary rendered as a compact footer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportReaction {
    /// Emoji shortcode or glyph (e.g. `"thumbsup"`).
    pub name: String,
    /// Total reaction count.
    pub count: u32,
}

/// One canonical historical message sent inside a `/batches` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportMessage {
    /// Unique, stable message ID within the import session (e.g. Slack `"1700000100.000200"`).
    /// Must be opaque: it outlives account cleanup, so it must not contain a
    /// name, an email address or other personal data. The relay does not check.
    pub source_message_id: String,
    /// Original historical creation timestamp in Unix seconds.
    pub created_at: i64,
    /// Optional sub-second millisecond component (`0..=999`) preserved as a `ms` tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u16>,
    /// Source author provenance.
    pub author: ImportAuthor,
    /// Buzz Markdown message body (already converted from the source format).
    pub content: String,
    /// Parent/root `source_message_id` when this message is a thread reply.
    /// Parents MUST appear in an earlier batch or earlier in the same batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_source_message_id: Option<String>,
    /// Whether this reply was also broadcast to the main channel timeline.
    #[serde(default)]
    pub broadcast: bool,
    /// Optional attachments (either Blossom-backed `url`+`sha256` or metadata-only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ImportAttachment>,
    /// Optional historical reaction counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ImportReaction>,
    /// Marks a synthetic placeholder root inserted by the converter for orphan replies.
    #[serde(default)]
    pub is_synthetic_stub: bool,
}

/// Request body for `POST /buzz/v1/imports/jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartImportSessionRequest {
    /// Existing active `stream` channel UUID to import into.
    pub channel_id: Uuid,
    /// Optional existing open session UUID to resume (re-arms warm-up if idle-expired).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_job_id: Option<Uuid>,
    /// Source namespace identifier (e.g. `"slack:T012345"` or `"slack"`).
    pub source_namespace: String,
    /// External source channel identifier (e.g. `"C012345"`).
    pub source_channel_id: String,
    /// External source channel display slug/name (e.g. `"engineering"`).
    pub source_channel_name: String,
    /// Informational total message count expected for progress reporting.
    #[serde(default)]
    pub total_messages: i32,
    /// Require the target Buzz channel to remain `private` on start, resume,
    /// and every batch commit (prevents private-to-open races during warm-up).
    #[serde(default)]
    pub require_private_target: bool,
}

/// Serialized representation of one channel import session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSessionResponse {
    /// Session UUID.
    pub id: Uuid,
    /// Target Buzz `stream` channel UUID.
    pub channel_id: Uuid,
    /// Source namespace identifier.
    pub source_namespace: String,
    /// External source channel identifier.
    pub source_channel_id: String,
    /// External source channel name.
    pub source_channel_name: String,
    /// Current session state (`warming_up`, `active`, `completed`, `aborted`).
    pub status: String,
    /// Whether this session enforces a `private` target channel on every batch.
    #[serde(default)]
    pub require_private_target: bool,
    /// Unix-second timestamp when replica warm-up finishes and batches become admissible.
    pub warm_until: i64,
    /// Remaining whole seconds until `warm_until` (`0` when already warmed).
    pub retry_after_secs: u64,
    /// Unix-second idle expiry timestamp while open (`None` once terminal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_expires_at: Option<i64>,
    /// Highest committed batch sequence number (`0` before batch 1).
    pub last_batch_seq: i64,
    /// Lowercase 64-char hex SHA-256 digest of the last committed batch, used by
    /// clients on `--resume` to verify local input parity before skipping committed batches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_batch_digest: Option<String>,
    /// Informational total expected messages.
    pub total_messages: i32,
    /// Cumulative messages processed across committed batches.
    pub imported_messages: i32,
    /// Cumulative thread replies processed across committed batches.
    pub imported_threads: i32,
    /// Maximum messages accepted per batch request.
    pub max_batch_messages: usize,
    /// Maximum JSON payload bytes accepted per batch request.
    pub max_batch_bytes: usize,
    /// Session creation timestamp (Unix seconds).
    pub created_at: i64,
    /// Last update timestamp (Unix seconds).
    pub updated_at: i64,
    /// Terminal completion timestamp (Unix seconds), if finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

/// Request body for `POST /buzz/v1/imports/jobs/{id}/batches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitImportBatchRequest {
    /// Strictly sequential 1-based batch number (`last_batch_seq + 1`, or exact
    /// `last_batch_seq` with identical content for an idempotent retry).
    pub seq: i64,
    /// Chronologically ordered canonical messages (`1..=MAX_BATCH_MESSAGES`).
    pub messages: Vec<ImportMessage>,
}

/// Response body for `POST /buzz/v1/imports/jobs/{id}/batches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitImportBatchResponse {
    /// Updated session snapshot.
    pub session: ImportSessionResponse,
    /// Number of newly inserted event rows (`0` on an idempotent duplicate retry).
    pub newly_inserted: usize,
    /// True when this response acknowledged a retry of `last_batch_seq`.
    pub duplicate: bool,
}

/// Response body for `GET /buzz/v1/imports/jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportSessionListResponse {
    /// Recent sessions visible to the authenticated principal.
    pub sessions: Vec<ImportSessionResponse>,
}

fn validate_identifier(
    value: &str,
    field: &'static str,
    max_len: usize,
) -> Result<(), ValidationError> {
    if value.is_empty()
        || value != value.trim()
        || value.len() > max_len
        || value.chars().any(|c| c.is_control())
    {
        return Err(ValidationError::InvalidField {
            field,
            reason: "must be non-empty, trimmed, bounded, and free of control characters",
        });
    }
    Ok(())
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a [`StartImportSessionRequest`] before touching storage.
pub fn validate_start_request(req: &StartImportSessionRequest) -> Result<(), ValidationError> {
    validate_identifier(&req.source_namespace, "source_namespace", 128)?;
    validate_identifier(&req.source_channel_id, "source_channel_id", 128)?;
    validate_identifier(&req.source_channel_name, "source_channel_name", 256)?;
    if req.total_messages < 0 {
        return Err(ValidationError::InvalidField {
            field: "total_messages",
            reason: "must be non-negative",
        });
    }
    Ok(())
}

/// Validate a [`CommitImportBatchRequest`] before opening a DB transaction.
pub fn validate_batch_request(req: &CommitImportBatchRequest) -> Result<(), ValidationError> {
    if req.seq <= 0 {
        return Err(ValidationError::InvalidBatch("seq must be >= 1"));
    }
    if req.messages.is_empty() {
        return Err(ValidationError::InvalidBatch(
            "messages must contain at least one item",
        ));
    }
    if req.messages.len() > MAX_BATCH_MESSAGES {
        return Err(ValidationError::InvalidBatch(
            "messages exceeds MAX_BATCH_MESSAGES",
        ));
    }

    let mut seen_ids = HashSet::with_capacity(req.messages.len());
    for msg in &req.messages {
        validate_identifier(&msg.source_message_id, "source_message_id", 256)?;
        if !seen_ids.insert(msg.source_message_id.as_str()) {
            return Err(ValidationError::InvalidBatch(
                "duplicate source_message_id within batch",
            ));
        }
        if msg.created_at <= 0 {
            return Err(ValidationError::InvalidField {
                field: "created_at",
                reason: "must be a positive Unix timestamp",
            });
        }
        if msg.created_at_ms.is_some_and(|ms| ms > 999) {
            return Err(ValidationError::InvalidField {
                field: "created_at_ms",
                reason: "must be within 0..=999",
            });
        }
        validate_identifier(&msg.author.source_id, "author.source_id", 128)?;
        validate_identifier(&msg.author.display_name, "author.display_name", 256)?;
        if let Some(ref pk) = msg.author.trusted_actor_pubkey {
            if !is_lower_hex_64(pk) {
                return Err(ValidationError::InvalidField {
                    field: "author.trusted_actor_pubkey",
                    reason: "must be a 64-character lowercase hex pubkey",
                });
            }
        }
        if msg.content.chars().count() > MAX_WIRE_CONTENT_CHARS {
            return Err(ValidationError::InvalidField {
                field: "content",
                reason: "exceeds maximum length",
            });
        }
        if let Some(ref parent) = msg.parent_source_message_id {
            validate_identifier(parent, "parent_source_message_id", 256)?;
            if parent == &msg.source_message_id {
                return Err(ValidationError::InvalidField {
                    field: "parent_source_message_id",
                    reason: "cannot reference self",
                });
            }
        }
        if msg.attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(ValidationError::InvalidField {
                field: "attachments",
                reason: "too many attachments on one message",
            });
        }
        for att in &msg.attachments {
            validate_identifier(&att.name, "attachments.name", 256)?;
            if let Some(ref mime) = att.mime_type {
                validate_identifier(mime, "attachments.mime_type", MAX_MIME_TYPE_CHARS)?;
                if mime.trim().chars().any(char::is_whitespace) {
                    return Err(ValidationError::InvalidField {
                        field: "attachments.mime_type",
                        reason: "must not contain whitespace",
                    });
                }
            }
            if let Some(ref sha) = att.sha256 {
                if !is_lower_hex_64(sha) {
                    return Err(ValidationError::InvalidField {
                        field: "attachments.sha256",
                        reason: "must be a 64-character lowercase hex SHA-256",
                    });
                }
            }
        }
        if msg.reactions.len() > MAX_REACTIONS_PER_MESSAGE {
            return Err(ValidationError::InvalidField {
                field: "reactions",
                reason: "too many reaction entries on one message",
            });
        }
        for rx in &msg.reactions {
            validate_identifier(&rx.name, "reactions.name", 64)?;
            if rx.count == 0 {
                return Err(ValidationError::InvalidField {
                    field: "reactions.count",
                    reason: "must be positive",
                });
            }
        }
    }
    Ok(())
}

/// Compute a deterministic SHA-256 digest of a batch's sequence number and
/// canonical JSON serialization for idempotent retry CAS.
pub fn compute_batch_digest(req: &CommitImportBatchRequest) -> Result<[u8; 32], serde_json::Error> {
    let canonical = serde_json::to_vec(req)?;
    let mut hasher = Sha256::new();
    hasher.update(b"buzz-channel-import-batch-v1:");
    hasher.update(&canonical);
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_message(id: &str) -> ImportMessage {
        ImportMessage {
            source_message_id: id.to_string(),
            created_at: 1_700_000_100,
            created_at_ms: Some(250),
            author: ImportAuthor {
                source_id: "U1".to_string(),
                display_name: "Alice Example".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Hello historical world".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        }
    }

    #[test]
    fn start_request_validation_enforces_bounds() {
        let good = StartImportSessionRequest {
            channel_id: Uuid::new_v4(),
            resume_job_id: None,
            source_namespace: "slack:T01".to_string(),
            source_channel_id: "C01".to_string(),
            source_channel_name: "general".to_string(),
            total_messages: 42,
            require_private_target: false,
        };
        assert!(validate_start_request(&good).is_ok());

        let mut bad = good.clone();
        bad.source_namespace = "  ".to_string();
        assert!(validate_start_request(&bad).is_err());

        let mut neg = good;
        neg.total_messages = -1;
        assert!(validate_start_request(&neg).is_err());
    }

    #[test]
    fn batch_validation_rejects_duplicates_self_parent_and_bad_hex() {
        let good = CommitImportBatchRequest {
            seq: 1,
            messages: vec![sample_message("m1")],
        };
        assert!(validate_batch_request(&good).is_ok());

        let dup = CommitImportBatchRequest {
            seq: 1,
            messages: vec![sample_message("m1"), sample_message("m1")],
        };
        assert!(validate_batch_request(&dup).is_err());

        let mut self_parent = sample_message("m1");
        self_parent.parent_source_message_id = Some("m1".to_string());
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![self_parent],
        })
        .is_err());

        let mut bad_pk = sample_message("m1");
        bad_pk.author.trusted_actor_pubkey = Some("NOT_HEX".to_string());
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![bad_pk],
        })
        .is_err());

        let mut huge_mime = sample_message("m1");
        huge_mime.attachments.push(ImportAttachment {
            name: "a.bin".into(),
            url: None,
            sha256: None,
            mime_type: Some("x".repeat(MAX_MIME_TYPE_CHARS + 1)),
            size: None,
        });
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![huge_mime],
        })
        .is_err());

        let mut ctrl_mime = sample_message("m1");
        ctrl_mime.attachments.push(ImportAttachment {
            name: "a.bin".into(),
            url: None,
            sha256: None,
            mime_type: Some("text/plain\ninjected".into()),
            size: None,
        });
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![ctrl_mime],
        })
        .is_err());

        // Leading/trailing whitespace padding on identifiers must be rejected.
        let mut padded_author = sample_message("m1");
        padded_author.author.source_id = format!("{}U1", " ".repeat(200));
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![padded_author],
        })
        .is_err());

        let mut padded_msg_id = sample_message(" m1 ");
        padded_msg_id.source_message_id = " m1 ".into();
        assert!(validate_batch_request(&CommitImportBatchRequest {
            seq: 1,
            messages: vec![padded_msg_id],
        })
        .is_err());
    }

    #[test]
    fn batch_digest_is_deterministic_and_sensitive_to_changes() {
        let b1 = CommitImportBatchRequest {
            seq: 1,
            messages: vec![sample_message("m1")],
        };
        let b2 = CommitImportBatchRequest {
            seq: 2,
            messages: vec![sample_message("m1")],
        };
        assert_eq!(
            compute_batch_digest(&b1).unwrap(),
            compute_batch_digest(&b1).unwrap()
        );
        assert_ne!(
            compute_batch_digest(&b1).unwrap(),
            compute_batch_digest(&b2).unwrap()
        );
    }
}
