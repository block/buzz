//! Relay-side signing and canonical-message materialization for `/buzz/v1/imports`.
//!
//! Converts source-agnostic [`buzz_import::ImportMessage`] batches into
//! deterministic, relay-signed NIP-29 `kind:9` events carrying original
//! historical timestamps, NIP-10 thread tags resolved via
//! `channel_import_event_map`, optional Blossom `imeta` tags, and explicit
//! import provenance.

use std::collections::HashMap;

use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_db::channel_import::{
    ChannelImportSession, ImportedThreadMeta, MappedImportEvent, PreparedImportItem,
};
use buzz_db::DbError;
use buzz_import::{ImportAttachment, ImportMessage, ImportReaction};
use chrono::DateTime;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};

/// Policy governing one relay-side batch signing pass.
#[derive(Debug, Clone)]
pub struct SigningPolicy {
    /// Whether this caller is allowed to supply `author.trusted_actor_pubkey`
    /// to mint relay-signed `["actor", pubkey]` tags. True ONLY for callers
    /// explicitly allowlisted in `BUZZ_CHANNEL_IMPORT_OPERATOR_PUBKEYS`.
    pub allow_trusted_actor_attribution: bool,
    /// Optional canonical media origin (e.g. `https://relay.example.org`) that
    /// `ImportAttachment.url` must match when present, preventing arbitrary
    /// external tracking URLs from being attested as relay media.
    pub allowed_media_origin: Option<String>,
}

/// Normalize an HTTP/HTTPS URL into its `scheme://authority` origin (lowercased).
pub fn url_origin(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    let origin = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Some(origin.to_ascii_lowercase())
}

fn validate_attachment_url(url: &str, allowed_media_origin: Option<&str>) -> buzz_db::Result<()> {
    let Some(origin) = url_origin(url) else {
        return Err(DbError::InvalidData(
            "attachment url must be a valid http(s) URL".into(),
        ));
    };
    if let Some(expected) = allowed_media_origin {
        if origin != expected.to_ascii_lowercase() {
            return Err(DbError::AccessDenied(
                "attachment url must match the relay's configured media origin".into(),
            ));
        }
    }
    Ok(())
}

fn format_reactions(reactions: &[ImportReaction]) -> Option<String> {
    if reactions.is_empty() {
        return None;
    }
    let parts: Vec<String> = reactions
        .iter()
        .map(|r| format!(":{}: {}", r.name.trim(), r.count))
        .collect();
    Some(format!("_Reactions: {}_", parts.join(" · ")))
}

fn format_metadata_only_attachments(attachments: &[ImportAttachment]) -> Vec<String> {
    attachments
        .iter()
        .filter(|att| att.url.is_none())
        .map(|att| match att.mime_type.as_deref() {
            Some(mime) if !mime.trim().is_empty() => format!(
                "_[Attachment not imported: {} ({})]_ ",
                att.name.trim(),
                mime.trim()
            )
            .trim_end()
            .to_string(),
            _ => format!("_[Attachment not imported: {}]_", att.name.trim()),
        })
        .collect()
}

fn build_imeta_tag(att: &ImportAttachment, url: &str) -> Result<Tag, DbError> {
    let mut parts = vec!["imeta".to_string(), format!("url {url}")];
    if let Some(ref mime) = att.mime_type {
        if !mime.trim().is_empty() {
            parts.push(format!("m {}", mime.trim()));
        }
    }
    if let Some(ref sha) = att.sha256 {
        parts.push(format!("x {sha}"));
    }
    if let Some(size) = att.size {
        parts.push(format!("size {size}"));
    }
    parts.push(format!("filename {}", att.name.trim()));
    Tag::parse(parts).map_err(|e| DbError::InvalidData(format!("invalid imeta tag: {e}")))
}

fn sign_deterministic_event(
    relay_keys: &Keys,
    kind: Kind,
    created_at: Timestamp,
    tags: Vec<Tag>,
    content: String,
) -> buzz_db::Result<Event> {
    let unsigned = EventBuilder::new(kind, content)
        .custom_created_at(created_at)
        .tags(tags)
        .build(relay_keys.public_key());
    unsigned
        .sign_with_keys(relay_keys)
        .map_err(|e| DbError::InvalidData(format!("failed to sign imported event: {e}")))
}

/// Convert one validated batch of [`ImportMessage`]s into relay-signed
/// [`PreparedImportItem`]s using `persisted_parents` from
/// `channel_import_event_map` plus an in-batch lookup for parents that appear
/// earlier in the same batch.
pub fn prepare_import_batch(
    relay_keys: &Keys,
    session: &ChannelImportSession,
    messages: &[ImportMessage],
    persisted_parents: &HashMap<String, MappedImportEvent>,
    policy: &SigningPolicy,
) -> buzz_db::Result<Vec<PreparedImportItem>> {
    let channel_id_str = session.channel_id.to_string();
    let kind = Kind::Custom(KIND_STREAM_MESSAGE as u16);

    let mut in_batch_parents: HashMap<String, MappedImportEvent> =
        HashMap::with_capacity(messages.len());
    let mut prepared = Vec::with_capacity(messages.len());

    for msg in messages {
        if msg.author.trusted_actor_pubkey.is_some() && !policy.allow_trusted_actor_attribution {
            return Err(DbError::AccessDenied(
                "trusted_actor_pubkey requires an allowlisted import operator key".into(),
            ));
        }

        let parent_ref = if let Some(ref parent_src_id) = msg.parent_source_message_id {
            let mapped = in_batch_parents
                .get(parent_src_id)
                .or_else(|| persisted_parents.get(parent_src_id))
                .ok_or_else(|| {
                    DbError::InvalidData(format!(
                        "parent_source_message_id {parent_src_id:?} not found in prior batches or earlier in batch"
                    ))
                })?;
            Some(mapped.clone())
        } else {
            None
        };

        // Clamp reply created_at to >= parent created_at so thread timeline
        // ordering remains monotonic even with sub-second source jitter.
        let effective_secs = match &parent_ref {
            Some(parent) => msg.created_at.max(parent.created_at.timestamp()),
            None => msg.created_at,
        };
        let created_dt = DateTime::from_timestamp(effective_secs, 0)
            .ok_or(DbError::InvalidTimestamp(effective_secs))?;

        let mut body_sections: Vec<String> = Vec::new();
        let trimmed = msg.content.trim();
        let has_trusted_actor = msg.author.trusted_actor_pubkey.is_some();

        if has_trusted_actor {
            if !trimmed.is_empty() {
                body_sections.push(trimmed.to_string());
            }
        } else if msg.is_synthetic_stub {
            if !trimmed.is_empty() {
                body_sections.push(trimmed.to_string());
            } else {
                body_sections.push("_[Original thread starter unavailable in export]_".to_string());
            }
        } else if trimmed.is_empty() {
            body_sections.push(format!("**{}**", msg.author.display_name.trim()));
        } else {
            body_sections.push(format!(
                "**{}**: {}",
                msg.author.display_name.trim(),
                trimmed
            ));
        }

        let mut imeta_tags: Vec<Tag> = Vec::new();
        for att in &msg.attachments {
            if let Some(ref url) = att.url {
                validate_attachment_url(url, policy.allowed_media_origin.as_deref())?;
                imeta_tags.push(build_imeta_tag(att, url)?);
                body_sections.push(format!("[{}]({})", att.name.trim(), url));
            }
        }
        body_sections.extend(format_metadata_only_attachments(&msg.attachments));
        if let Some(rx_line) = format_reactions(&msg.reactions) {
            body_sections.push(rx_line);
        }
        let final_content = body_sections.join("\n\n");

        let mut tags: Vec<Tag> = Vec::with_capacity(8 + imeta_tags.len());
        tags.push(
            Tag::parse(["h", channel_id_str.as_str()])
                .map_err(|e| DbError::InvalidData(format!("invalid h tag: {e}")))?,
        );
        if let Some(ms) = msg.created_at_ms {
            tags.push(
                Tag::parse(["ms", &ms.to_string()])
                    .map_err(|e| DbError::InvalidData(format!("invalid ms tag: {e}")))?,
            );
        }
        if let Some(ref actor_pk) = msg.author.trusted_actor_pubkey {
            tags.push(
                Tag::parse(["actor", actor_pk.as_str()])
                    .map_err(|e| DbError::InvalidData(format!("invalid actor tag: {e}")))?,
            );
        }
        tags.push(
            Tag::parse(["buzz:import-source", session.source_namespace.as_str()])
                .map_err(|e| DbError::InvalidData(format!("invalid import-source tag: {e}")))?,
        );
        tags.push(
            Tag::parse(["buzz:import-id", msg.source_message_id.as_str()])
                .map_err(|e| DbError::InvalidData(format!("invalid import-id tag: {e}")))?,
        );
        tags.push(
            Tag::parse(["buzz:import-author", msg.author.source_id.as_str()])
                .map_err(|e| DbError::InvalidData(format!("invalid import-author tag: {e}")))?,
        );

        let thread_meta = if let Some(ref parent) = parent_ref {
            let parent_hex = hex::encode(parent.event_id);
            tags.push(
                Tag::parse(["e", parent_hex.as_str(), "", "root"])
                    .map_err(|e| DbError::InvalidData(format!("invalid root e tag: {e}")))?,
            );
            tags.push(
                Tag::parse(["e", parent_hex.as_str(), "", "reply"])
                    .map_err(|e| DbError::InvalidData(format!("invalid reply e tag: {e}")))?,
            );
            if msg.broadcast {
                tags.push(
                    Tag::parse(["broadcast", "true"])
                        .map_err(|e| DbError::InvalidData(format!("invalid broadcast tag: {e}")))?,
                );
            }
            Some(ImportedThreadMeta {
                parent_event_id: Some(parent.event_id.to_vec()),
                parent_event_created_at: Some(parent.created_at),
                root_event_id: Some(parent.event_id.to_vec()),
                root_event_created_at: Some(parent.created_at),
                depth: 1,
                broadcast: msg.broadcast,
            })
        } else {
            None
        };

        tags.extend(imeta_tags);

        let ts = Timestamp::from(effective_secs as u64);
        let event = sign_deterministic_event(relay_keys, kind, ts, tags, final_content)?;
        let event_id: [u8; 32] = *event.id.as_bytes();
        in_batch_parents.insert(
            msg.source_message_id.clone(),
            MappedImportEvent {
                event_id,
                created_at: created_dt,
            },
        );
        prepared.push(PreparedImportItem {
            source_message_id: msg.source_message_id.clone(),
            event,
            thread_meta,
        });
    }

    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::CommunityId;
    use buzz_db::channel_import::ImportSessionStatus;
    use buzz_import::ImportAuthor;
    use chrono::Utc;
    use uuid::Uuid;

    fn sample_session() -> ChannelImportSession {
        let now = Utc::now();
        ChannelImportSession {
            community_id: CommunityId::from_uuid(Uuid::new_v4()),
            id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            source_namespace: "slack:T01".to_string(),
            source_channel_id: "C01".to_string(),
            source_channel_name: "general".to_string(),
            requester_pubkey: vec![1u8; 32],
            status: ImportSessionStatus::Active,
            session_expires_at: Some(now),
            warm_until: now,
            writer_pinned_until: None,
            last_batch_seq: 0,
            last_batch_digest: None,
            total_messages: 2,
            imported_messages: 0,
            imported_threads: 0,
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    }

    #[test]
    fn rejects_trusted_actor_pubkey_for_non_operator_caller() {
        let keys = Keys::generate();
        let session = sample_session();
        let msg = ImportMessage {
            source_message_id: "m1".to_string(),
            created_at: 1_700_000_000,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U1".to_string(),
                display_name: "Alice".to_string(),
                trusted_actor_pubkey: Some("a".repeat(64)),
            },
            content: "Forged?".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let policy = SigningPolicy {
            allow_trusted_actor_attribution: false,
            allowed_media_origin: None,
        };
        let err = prepare_import_batch(&keys, &session, &[msg], &HashMap::new(), &policy)
            .expect_err("non-operator must not forge actor tag");
        assert!(matches!(err, DbError::AccessDenied(_)));
    }

    #[test]
    fn resolves_in_batch_and_persisted_parents_and_enforces_media_origin() {
        let keys = Keys::generate();
        let session = sample_session();
        let policy = SigningPolicy {
            allow_trusted_actor_attribution: true,
            allowed_media_origin: Some("https://relay.example.org".to_string()),
        };

        let root = ImportMessage {
            source_message_id: "m1".to_string(),
            created_at: 1_700_000_100,
            created_at_ms: Some(123),
            author: ImportAuthor {
                source_id: "U1".to_string(),
                display_name: "Alice".to_string(),
                trusted_actor_pubkey: Some("b".repeat(64)),
            },
            content: "Thread root".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: vec![ImportAttachment {
                name: "diagram.png".to_string(),
                url: Some("https://relay.example.org/media/abc.png".to_string()),
                sha256: Some("c".repeat(64)),
                mime_type: Some("image/png".to_string()),
                size: Some(1024),
            }],
            reactions: vec![ImportReaction {
                name: "thumbsup".to_string(),
                count: 3,
            }],
            is_synthetic_stub: false,
        };
        let reply = ImportMessage {
            source_message_id: "m2".to_string(),
            created_at: 1_700_000_050, // intentionally earlier than root to verify clamping
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U2".to_string(),
                display_name: "Bob".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Reply text".to_string(),
            parent_source_message_id: Some("m1".to_string()),
            broadcast: true,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };

        let items = prepare_import_batch(&keys, &session, &[root, reply], &HashMap::new(), &policy)
            .expect("prepare batch");
        assert_eq!(items.len(), 2);
        assert!(items[0].thread_meta.is_none());
        let reply_meta = items[1].thread_meta.as_ref().expect("reply metadata");
        assert_eq!(
            reply_meta.root_event_id.as_deref(),
            Some(items[0].event.id.as_bytes().as_slice())
        );
        assert!(reply_meta.broadcast);
        assert_eq!(items[1].event.created_at.as_secs(), 1_700_000_100);
        assert!(items[1].event.content.starts_with("**Bob**: Reply text"));

        // External untrusted URL must be rejected.
        let mut bad = items;
        let _ = bad.pop();
        let bad_msg = ImportMessage {
            source_message_id: "m3".to_string(),
            created_at: 1_700_000_200,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U3".to_string(),
                display_name: "Carol".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Evil tracker".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: vec![ImportAttachment {
                name: "track.gif".to_string(),
                url: Some("https://evil.example.net/pixel.gif".to_string()),
                sha256: None,
                mime_type: None,
                size: None,
            }],
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let err = prepare_import_batch(&keys, &session, &[bad_msg], &HashMap::new(), &policy)
            .expect_err("external media URL must be denied");
        assert!(matches!(err, DbError::AccessDenied(_)));
    }
}
