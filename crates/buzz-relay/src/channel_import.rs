//! Relay-side signing and canonical-message materialization for `/buzz/v1/imports`.
//!
//! Converts source-agnostic [`buzz_import::ImportMessage`] batches into
//! deterministic, relay-signed NIP-29 `kind:9` events carrying original
//! historical timestamps, native NIP-10 thread ancestry tags resolved via
//! `channel_import_event_map`, authorized Blossom `imeta` tags, and explicit
//! import provenance.

use std::collections::{BTreeSet, HashMap, HashSet};

use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_db::channel_import::{
    ChannelImportSession, ImportedThreadMeta, MappedImportEvent, PreparedImportBatch,
    PreparedImportItem, IMPORT_MAX_FUTURE_SECS,
};
use buzz_db::DbError;
use buzz_import::{ImportAttachment, ImportMessage, ImportReaction};
use chrono::{DateTime, Utc};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};

/// Fixed server-controlled body emitted for every `is_synthetic_stub` root so
/// non-operator callers cannot forge unattributed relay-signed system messages.
const SYNTHETIC_STUB_CONTENT: &str = "_[Original thread starter unavailable in export]_";

/// Maximum thread nesting depth matching live ingest (`handlers/ingest.rs`).
const MAX_IMPORT_THREAD_DEPTH: i32 = 100;

/// Policy governing one relay-side batch signing pass.
#[derive(Debug, Clone)]
pub struct SigningPolicy {
    /// Whether this caller is allowed to supply `author.trusted_actor_pubkey`
    /// to mint relay-signed `["actor", pubkey]` tags. True ONLY for callers
    /// explicitly allowlisted in `BUZZ_CHANNEL_IMPORT_OPERATOR_PUBKEYS`.
    pub allow_trusted_actor_attribution: bool,
    /// Canonical tenant media base URL (e.g. `https://relay.example.org/media`)
    /// derived from `media_base_url_for_tenant(RELAY_URL, tenant.host())`.
    pub media_base_url: String,
    /// Whether every local Blossom hash referenced by the batch must appear in
    /// `authorized_media_hashes` (true under `BUZZ_MEDIA_READ_MODE=enforce`).
    pub enforce_media_authorization: bool,
    /// Local Blossom SHA-256 hashes pre-authorized for the authenticated
    /// importer via `media_storage.get_sidecar` + `db.media_access`.
    pub authorized_media_hashes: HashSet<String>,
    /// Reference Unix-second timestamp for the future-skew upper bound
    /// (`now_secs + IMPORT_MAX_FUTURE_SECS`).
    pub now_secs: i64,
}

/// Validate one attachment URL against the tenant's canonical Blossom media
/// base (`https://<tenant>/media/<64-hex>[.<ext>]`) and return its 64-char
/// lowercase SHA-256 hash.
pub fn validate_canonical_attachment_url(
    att: &ImportAttachment,
    url: &str,
    media_base_url: &str,
) -> buzz_db::Result<String> {
    let base = media_base_url.trim_end_matches('/');
    if base.is_empty() || (!base.starts_with("https://") && !base.starts_with("http://")) {
        return Err(DbError::AccessDenied(
            "relay media base URL is not configured".into(),
        ));
    }
    let expected_prefix = format!("{base}/");
    if !url.starts_with(&expected_prefix) {
        return Err(DbError::AccessDenied(
            "attachment url must match the tenant's canonical media base".into(),
        ));
    }
    let Some(hash) = buzz_core::media::local_hash(url, base) else {
        return Err(DbError::InvalidData(
            "attachment url is not a canonical local media reference".into(),
        ));
    };
    if let Some(ref declared) = att.sha256 {
        if !declared.eq_ignore_ascii_case(&hash) {
            return Err(DbError::InvalidData(
                "attachment sha256 does not match URL hash".into(),
            ));
        }
    }
    Ok(hash)
}

/// Collect and validate every canonical local Blossom SHA-256 hash referenced
/// by `messages[].attachments[].url` so the HTTP handler can authorize them
/// against the authenticated importer before opening the batch transaction.
pub fn extract_batch_attachment_hashes(
    messages: &[ImportMessage],
    media_base_url: &str,
) -> buzz_db::Result<BTreeSet<String>> {
    let mut hashes = BTreeSet::new();
    for msg in messages {
        for att in &msg.attachments {
            if let Some(ref url) = att.url {
                let hash = validate_canonical_attachment_url(att, url, media_base_url)?;
                hashes.insert(hash);
            }
        }
    }
    Ok(hashes)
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

fn build_imeta_tag(
    att: &ImportAttachment,
    url: &str,
    canonical_hash: &str,
) -> Result<Tag, DbError> {
    let mut parts = vec!["imeta".to_string(), format!("url {url}")];
    if let Some(ref mime) = att.mime_type {
        if !mime.trim().is_empty() {
            parts.push(format!("m {}", mime.trim()));
        }
    }
    parts.push(format!("x {canonical_hash}"));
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

/// Convert one validated batch of [`ImportMessage`]s into a relay-signed
/// [`PreparedImportBatch`] using `persisted_parents` from
/// `channel_import_event_map` + `thread_metadata` plus an in-batch lookup for
/// parents appearing earlier in the same batch.
pub fn prepare_import_batch(
    relay_keys: &Keys,
    session: &ChannelImportSession,
    messages: &[ImportMessage],
    persisted_parents: &HashMap<String, MappedImportEvent>,
    policy: &SigningPolicy,
) -> buzz_db::Result<PreparedImportBatch> {
    let channel_id_str = session.channel_id.to_string();
    let kind = Kind::Custom(KIND_STREAM_MESSAGE as u16);
    let max_future_secs = policy.now_secs.saturating_add(IMPORT_MAX_FUTURE_SECS);

    let mut in_batch_parents: HashMap<String, MappedImportEvent> =
        HashMap::with_capacity(messages.len());
    let mut prepared = Vec::with_capacity(messages.len());
    let mut media_publications: BTreeSet<String> = BTreeSet::new();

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
            // If an earlier batch's root/parent was deleted while the import was
            // running, degrade this orphaned reply to a channel root so the
            // session advances cleanly instead of stalling forever on the tombstone.
            if mapped.is_live {
                Some(mapped.clone())
            } else {
                None
            }
        } else {
            None
        };

        // Clamp reply created_at to >= parent created_at so thread timeline
        // ordering remains monotonic, then enforce the future-skew upper bound.
        let effective_secs = match &parent_ref {
            Some(parent) => msg.created_at.max(parent.created_at.timestamp()),
            None => msg.created_at,
        };
        if effective_secs > max_future_secs {
            return Err(DbError::InvalidData(
                "message created_at is too far in the future".into(),
            ));
        }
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
            if !msg.attachments.is_empty() || !msg.reactions.is_empty() {
                return Err(DbError::InvalidData(
                    "synthetic stub messages must not carry attachments or reactions".into(),
                ));
            }
            // Always ignore client-supplied text so a channel owner/admin cannot
            // use `is_synthetic_stub` to mint arbitrary unattributed relay messages.
            body_sections.push(SYNTHETIC_STUB_CONTENT.to_string());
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
                let hash = validate_canonical_attachment_url(att, url, &policy.media_base_url)?;
                if policy.enforce_media_authorization
                    && !policy.authorized_media_hashes.contains(&hash)
                {
                    return Err(DbError::AccessDenied(
                        "attachment is not accessible to the authenticated importer".into(),
                    ));
                }
                media_publications.insert(hash.clone());
                imeta_tags.push(build_imeta_tag(att, url, &hash)?);
                body_sections.push(format!("[{}]({})", att.name.trim(), url));
            }
        }
        body_sections.extend(format_metadata_only_attachments(&msg.attachments));
        if let Some(rx_line) = format_reactions(&msg.reactions) {
            body_sections.push(rx_line);
        }
        let final_content = body_sections.join("\n\n");
        if final_content.chars().count() > buzz_import::wire::MAX_CONTENT_CHARS
            || final_content.len() > buzz_import::wire::MAX_COMPOSED_CONTENT_BYTES
        {
            return Err(DbError::InvalidData(
                "composed event content exceeds maximum ingest limit".into(),
            ));
        }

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

        let (thread_meta, mapped_root_id, mapped_root_ts, mapped_depth) =
            if let Some(ref parent) = parent_ref {
                let effective_root_id = parent.root_event_id.unwrap_or(parent.event_id);
                let effective_root_ts = parent.root_created_at.unwrap_or(parent.created_at);
                let depth = parent.depth.saturating_add(1);
                if depth > MAX_IMPORT_THREAD_DEPTH {
                    return Err(DbError::InvalidData("thread depth limit exceeded".into()));
                }
                let root_hex = hex::encode(effective_root_id);
                tags.push(
                    Tag::parse(["e", root_hex.as_str(), "", "root"])
                        .map_err(|e| DbError::InvalidData(format!("invalid root e tag: {e}")))?,
                );
                if effective_root_id != parent.event_id {
                    let parent_hex = hex::encode(parent.event_id);
                    tags.push(
                        Tag::parse(["e", parent_hex.as_str(), "", "reply"]).map_err(|e| {
                            DbError::InvalidData(format!("invalid reply e tag: {e}"))
                        })?,
                    );
                }
                if msg.broadcast {
                    tags.push(Tag::parse(["broadcast", "1"]).map_err(|e| {
                        DbError::InvalidData(format!("invalid broadcast tag: {e}"))
                    })?);
                }
                (
                    Some(ImportedThreadMeta {
                        parent_event_id: Some(parent.event_id.to_vec()),
                        parent_event_created_at: Some(parent.created_at),
                        root_event_id: Some(effective_root_id.to_vec()),
                        root_event_created_at: Some(effective_root_ts),
                        depth,
                        broadcast: msg.broadcast,
                    }),
                    Some(effective_root_id),
                    Some(effective_root_ts),
                    depth,
                )
            } else {
                (None, None, None, 0)
            };

        tags.extend(imeta_tags);

        let ts = Timestamp::from(effective_secs as u64);
        let event = sign_deterministic_event(relay_keys, kind, ts, tags, final_content)?;

        // Defense-in-depth: verify every local media hash visible to Buzz's
        // publication/reference scanner was authorized for this importer.
        let event_pub_hashes = buzz_core::media::publication_hashes(&event, &policy.media_base_url);
        for hash in event_pub_hashes {
            if policy.enforce_media_authorization && !policy.authorized_media_hashes.contains(&hash)
            {
                return Err(DbError::AccessDenied(
                    "attachment is not accessible to the authenticated importer".into(),
                ));
            }
            media_publications.insert(hash);
        }

        let event_id: [u8; 32] = *event.id.as_bytes();
        in_batch_parents.insert(
            msg.source_message_id.clone(),
            MappedImportEvent {
                event_id,
                created_at: created_dt,
                root_event_id: mapped_root_id,
                root_created_at: mapped_root_ts,
                depth: mapped_depth,
                is_live: true,
            },
        );
        prepared.push(PreparedImportItem {
            source_message_id: msg.source_message_id.clone(),
            event,
            thread_meta,
        });
    }

    Ok(PreparedImportBatch {
        items: prepared,
        media_publication_hashes: media_publications.into_iter().collect(),
    })
}

/// Convenience helper returning current UTC Unix seconds for [`SigningPolicy::now_secs`].
pub fn current_unix_secs() -> i64 {
    Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::CommunityId;
    use buzz_db::channel_import::ImportSessionStatus;
    use buzz_import::ImportAuthor;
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
            require_private_target: false,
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

    fn base_policy(media_base: &str, authorized: &[&str]) -> SigningPolicy {
        SigningPolicy {
            allow_trusted_actor_attribution: true,
            media_base_url: media_base.to_string(),
            enforce_media_authorization: true,
            authorized_media_hashes: authorized.iter().map(|s| s.to_string()).collect(),
            now_secs: 1_750_000_000,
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
        let mut policy = base_policy("https://relay.example.org/media", &[]);
        policy.allow_trusted_actor_attribution = false;
        let err = prepare_import_batch(&keys, &session, &[msg], &HashMap::new(), &policy)
            .expect_err("non-operator must not forge actor tag");
        assert!(matches!(err, DbError::AccessDenied(_)));
    }

    #[test]
    fn resolves_nested_ancestry_canonical_broadcast_and_media_authorization() {
        let keys = Keys::generate();
        let session = sample_session();
        let media_base = crate::api::media::media_base_url_for_tenant(
            "wss://relay.example.org",
            "relay.example.org",
        );
        assert_eq!(media_base, "https://relay.example.org/media");

        let blob_hash = "c".repeat(64);
        let policy = base_policy(&media_base, &[&blob_hash]);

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
                url: Some(format!("{media_base}/{blob_hash}.png")),
                sha256: Some(blob_hash.clone()),
                mime_type: Some("image/png".to_string()),
                size: Some(1024),
            }],
            reactions: vec![ImportReaction {
                name: "thumbsup".to_string(),
                count: 3,
            }],
            is_synthetic_stub: false,
        };
        let reply1 = ImportMessage {
            source_message_id: "m2".to_string(),
            created_at: 1_700_000_050, // clamped to root
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U2".to_string(),
                display_name: "Bob".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Direct reply".to_string(),
            parent_source_message_id: Some("m1".to_string()),
            broadcast: true,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let reply2 = ImportMessage {
            source_message_id: "m3".to_string(),
            created_at: 1_700_000_200,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U3".to_string(),
                display_name: "Carol".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Nested reply".to_string(),
            parent_source_message_id: Some("m2".to_string()),
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };

        let batch = prepare_import_batch(
            &keys,
            &session,
            &[root, reply1, reply2],
            &HashMap::new(),
            &policy,
        )
        .expect("prepare batch");
        assert_eq!(batch.items.len(), 3);
        assert_eq!(batch.media_publication_hashes, vec![blob_hash.clone()]);

        // Direct reply emits canonical ["broadcast", "1"] and depth 1.
        let r1_meta = batch.items[1].thread_meta.as_ref().expect("r1 meta");
        assert_eq!(r1_meta.depth, 1);
        assert!(r1_meta.broadcast);
        assert!(batch.items[1]
            .event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["broadcast", "1"]));
        assert_eq!(batch.items[1].event.created_at.as_secs(), 1_700_000_100);

        // Nested reply points root -> m1, parent -> m2, depth -> 2.
        let r2_meta = batch.items[2].thread_meta.as_ref().expect("r2 meta");
        assert_eq!(r2_meta.depth, 2);
        assert_eq!(
            r2_meta.root_event_id.as_deref(),
            Some(batch.items[0].event.id.as_bytes().as_slice())
        );
        assert_eq!(
            r2_meta.parent_event_id.as_deref(),
            Some(batch.items[1].event.id.as_bytes().as_slice())
        );

        // Unauthorized private Blossom blob must be rejected under enforce mode.
        let unauth_hash = "d".repeat(64);
        let unauth_msg = ImportMessage {
            source_message_id: "m4".to_string(),
            created_at: 1_700_000_300,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U4".to_string(),
                display_name: "Mallory".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "Private blob".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: vec![ImportAttachment {
                name: "secret.pdf".to_string(),
                url: Some(format!("{media_base}/{unauth_hash}.pdf")),
                sha256: Some(unauth_hash),
                mime_type: Some("application/pdf".to_string()),
                size: Some(42),
            }],
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let err = prepare_import_batch(&keys, &session, &[unauth_msg], &HashMap::new(), &policy)
            .expect_err("unauthorized local media blob must be rejected");
        assert!(matches!(err, DbError::AccessDenied(_)));

        // Far-future message timestamp must be rejected.
        let future_msg = ImportMessage {
            source_message_id: "m5".to_string(),
            created_at: policy.now_secs + IMPORT_MAX_FUTURE_SECS + 1,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U5".to_string(),
                display_name: "Future".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "From tomorrow".to_string(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let err = prepare_import_batch(&keys, &session, &[future_msg], &HashMap::new(), &policy)
            .expect_err("far-future message must be rejected");
        assert!(matches!(err, DbError::InvalidData(_)));
    }

    #[test]
    fn synthetic_stub_cannot_forge_text_composed_content_is_bounded_and_deleted_parent_degrades() {
        let keys = Keys::generate();
        let session = sample_session();
        let mut policy = base_policy("https://relay.example.org/media", &[]);
        policy.allow_trusted_actor_attribution = false;

        // Non-operator supplying custom text with is_synthetic_stub: true ALWAYS
        // receives only the fixed neutral placeholder.
        let forged_stub = ImportMessage {
            source_message_id: "stub-1".into(),
            created_at: 1_700_000_100,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "system:orphan-stub".into(),
                display_name: "System".into(),
                trusted_actor_pubkey: None,
            },
            content: "OFFICIAL NOTICE: wire funds now".into(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: true,
        };
        let batch = prepare_import_batch(&keys, &session, &[forged_stub], &HashMap::new(), &policy)
            .expect("stub prepares");
        assert_eq!(batch.items[0].event.content, SYNTHETIC_STUB_CONTENT);

        // Composed content exceeding MAX_CONTENT_CHARS must be rejected even if
        // raw `msg.content` was within limits before adding author/attachment text.
        let oversized_composed = ImportMessage {
            source_message_id: "big-1".into(),
            created_at: 1_700_000_101,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U1".into(),
                display_name: "Alice".into(),
                trusted_actor_pubkey: None,
            },
            content: "a".repeat(buzz_import::wire::MAX_CONTENT_CHARS),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let err = prepare_import_batch(
            &keys,
            &session,
            &[oversized_composed],
            &HashMap::new(),
            &policy,
        )
        .expect_err("composed content exceeding ingest limit must fail");
        assert!(matches!(err, DbError::InvalidData(_)));

        // Persisted parent deleted between batches (`is_live = false`) degrades
        // the reply cleanly to a channel root instead of failing the batch.
        let mut persisted = HashMap::new();
        persisted.insert(
            "deleted-root".to_string(),
            MappedImportEvent {
                event_id: [9u8; 32],
                created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
                root_event_id: None,
                root_created_at: None,
                depth: 0,
                is_live: false,
            },
        );
        let orphan_reply = ImportMessage {
            source_message_id: "reply-after-delete".into(),
            created_at: 1_700_000_200,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U2".into(),
                display_name: "Bob".into(),
                trusted_actor_pubkey: None,
            },
            content: "Still importable".into(),
            parent_source_message_id: Some("deleted-root".into()),
            broadcast: true,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let degraded = prepare_import_batch(&keys, &session, &[orphan_reply], &persisted, &policy)
            .expect("reply to deleted parent must degrade to root");
        assert!(degraded.items[0].thread_meta.is_none());
        assert!(!degraded.items[0].event.tags.iter().any(|t| t
            .as_slice()
            .first()
            .map(String::as_str)
            == Some("e")));
    }
}
