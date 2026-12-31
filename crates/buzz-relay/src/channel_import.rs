//! Relay-side signing and canonical-message materialization for `/buzz/v1/imports`.
//!
//! Converts source-agnostic [`buzz_import::ImportMessage`] batches into
//! deterministic, relay-signed NIP-29 `kind:9` events carrying original
//! historical timestamps, native NIP-10 thread ancestry tags resolved against
//! earlier messages in the batch or events already imported into the channel,
//! authorized Blossom `imeta` tags, and explicit import provenance.

use std::collections::{BTreeSet, HashMap, HashSet};

use buzz_core::attention::IMPORT_SOURCE_TAG;
use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_db::channel_import::{
    ChannelImportSession, ImportedThreadMeta, MappedImportEvent, PreparedImportBatch,
    PreparedImportItem, IMPORT_CHANNEL_TAG, IMPORT_ID_TAG, IMPORT_MIN_AGE_SECS,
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
    /// holding the relay's Operator role (`RELAY_OPERATOR_PUBKEYS`, owner
    /// fallback, or `relay_operators`).
    pub allow_trusted_actor_attribution: bool,
    /// Canonical tenant media base URL (e.g. `https://relay.example.org/media`)
    /// derived from `media_base_url_for_tenant(RELAY_URL, tenant.host())`.
    pub media_base_url: String,
    /// Whether every local Blossom hash referenced by `attachments[].url` must
    /// appear in `authorized_media_hashes` (true under `BUZZ_MEDIA_READ_MODE=enforce`).
    pub enforce_media_authorization: bool,
    /// Local Blossom SHA-256 hashes pre-authorized for the authenticated
    /// importer via `media_storage.get_sidecar` + `db.media_access`.
    pub authorized_media_hashes: HashSet<String>,
    /// Reference Unix-second timestamp for the historical minimum-age upper
    /// bound (`now_secs - IMPORT_MIN_AGE_SECS`).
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

/// Validate every `messages[].attachments[].url` and collect the canonical
/// local Blossom SHA-256 hashes the batch can publish, so the HTTP handler can
/// authorize them against the authenticated importer before signing or
/// persisting. A malformed URL is an error in any message, but the hashes of
/// messages in `imported` are left out: [`prepare_import_batch`] skips those
/// messages, so their attachments are not published again.
pub fn extract_batch_attachment_hashes(
    messages: &[ImportMessage],
    imported: &HashMap<String, MappedImportEvent>,
    media_base_url: &str,
) -> buzz_db::Result<BTreeSet<String>> {
    let mut hashes = BTreeSet::new();
    for msg in messages {
        let skipped = imported.contains_key(&msg.source_message_id);
        for att in &msg.attachments {
            if let Some(ref url) = att.url {
                let hash = validate_canonical_attachment_url(att, url, media_base_url)?;
                if !skipped {
                    hashes.insert(hash);
                }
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

fn estimate_tags_bytes(tags: &[Tag]) -> usize {
    tags.iter()
        .map(|tag| {
            tag.as_slice()
                .iter()
                .map(|elem| elem.len() + 3)
                .sum::<usize>()
                + 3
        })
        .sum()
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

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn materialize_message_parts(
    session: &ChannelImportSession,
    channel_id_str: &str,
    channel_disc: &str,
    msg: &ImportMessage,
    parent_ref: Option<&MappedImportEvent>,
    policy: &SigningPolicy,
    max_created_at_secs: i64,
    media_publications: &mut BTreeSet<String>,
) -> buzz_db::Result<(
    i64,
    DateTime<Utc>,
    String,
    Vec<Tag>,
    Option<ImportedThreadMeta>,
    Option<[u8; 32]>,
    Option<DateTime<Utc>>,
    i32,
)> {
    if msg.author.trusted_actor_pubkey.is_some() && !policy.allow_trusted_actor_attribution {
        return Err(DbError::AccessDenied(
            "trusted_actor_pubkey requires a relay operator role".into(),
        ));
    }

    // Clamp reply created_at to >= parent created_at so thread timeline
    // ordering remains monotonic, then enforce the historical minimum-age
    // cutoff (which also strictly rejects future-dated messages).
    let effective_secs = match parent_ref {
        Some(parent) => msg.created_at.max(parent.created_at.timestamp()),
        None => msg.created_at,
    };
    if effective_secs > max_created_at_secs {
        return Err(DbError::InvalidTimestamp(effective_secs));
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
            if policy.enforce_media_authorization && !policy.authorized_media_hashes.contains(&hash)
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

    let mut tags: Vec<Tag> = Vec::with_capacity(9 + imeta_tags.len());
    tags.push(
        Tag::parse(["h", channel_id_str])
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
        Tag::parse([IMPORT_SOURCE_TAG, session.source_namespace.as_str()])
            .map_err(|e| DbError::InvalidData(format!("invalid import-source tag: {e}")))?,
    );
    tags.push(
        Tag::parse([IMPORT_CHANNEL_TAG, channel_disc])
            .map_err(|e| DbError::InvalidData(format!("invalid import-channel tag: {e}")))?,
    );
    tags.push(
        Tag::parse([IMPORT_ID_TAG, msg.source_message_id.as_str()])
            .map_err(|e| DbError::InvalidData(format!("invalid import-id tag: {e}")))?,
    );
    tags.push(
        Tag::parse(["buzz:import-author", msg.author.source_id.as_str()])
            .map_err(|e| DbError::InvalidData(format!("invalid import-author tag: {e}")))?,
    );

    let (thread_meta, mapped_root_id, mapped_root_ts, mapped_depth) =
        if let Some(parent) = parent_ref {
            let effective_root_id = parent.root_event_id.unwrap_or(parent.event_id);
            let effective_root_ts = parent.root_created_at.unwrap_or(parent.created_at);
            let depth = parent.depth.saturating_add(1);
            if depth > MAX_IMPORT_THREAD_DEPTH {
                return Err(DbError::InvalidData("thread depth limit exceeded".into()));
            }
            // As the SDK marks replies: a direct reply names only its parent, as
            // `reply`. A lone `root` marker would read as a top-level message.
            if effective_root_id != parent.event_id {
                let root_hex = hex::encode(effective_root_id);
                tags.push(
                    Tag::parse(["e", root_hex.as_str(), "", "root"])
                        .map_err(|e| DbError::InvalidData(format!("invalid root e tag: {e}")))?,
                );
            }
            let parent_hex = hex::encode(parent.event_id);
            tags.push(
                Tag::parse(["e", parent_hex.as_str(), "", "reply"])
                    .map_err(|e| DbError::InvalidData(format!("invalid reply e tag: {e}")))?,
            );
            if msg.broadcast {
                tags.push(
                    Tag::parse(["broadcast", "1"])
                        .map_err(|e| DbError::InvalidData(format!("invalid broadcast tag: {e}")))?,
                );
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
    if estimate_tags_bytes(&tags) > buzz_import::wire::MAX_EVENT_TAG_BYTES {
        return Err(DbError::InvalidData(
            "event tags exceed maximum serialized byte budget".into(),
        ));
    }

    Ok((
        effective_secs,
        created_dt,
        final_content,
        tags,
        thread_meta,
        mapped_root_id,
        mapped_root_ts,
        mapped_depth,
    ))
}

/// Convert one validated batch of [`ImportMessage`]s into a relay-signed
/// [`PreparedImportBatch`].
///
/// `imported` holds the events already imported into the channel from this
/// source channel, keyed by source message ID, live or deleted
/// ([`buzz_db::channel_import::BatchPreflightOutcome::Ready`]). A message
/// found there is skipped: the channel keeps its first imported version, and a
/// message deleted in Buzz stays deleted. A reply resolves its parent earlier
/// in the batch or in `imported`, so it can attach to a parent from an earlier
/// session. A new reply whose parent is deleted becomes a top-level message.
pub fn prepare_import_batch(
    relay_keys: &Keys,
    session: &ChannelImportSession,
    messages: &[ImportMessage],
    imported: &HashMap<String, MappedImportEvent>,
    policy: &SigningPolicy,
) -> buzz_db::Result<PreparedImportBatch> {
    let channel_id_str = session.channel_id.to_string();
    let channel_disc = session.source_channel_discriminator();
    let kind = Kind::Custom(KIND_STREAM_MESSAGE as u16);
    let max_created_at_secs = policy.now_secs.saturating_sub(IMPORT_MIN_AGE_SECS);

    let mut in_batch_parents: HashMap<String, MappedImportEvent> =
        HashMap::with_capacity(messages.len());
    let mut prepared = Vec::with_capacity(messages.len());
    let mut media_publications: BTreeSet<String> = BTreeSet::new();

    for msg in messages {
        if in_batch_parents.contains_key(&msg.source_message_id) {
            return Err(DbError::ChannelImportConflict(format!(
                "duplicate source_message_id '{}' within batch",
                msg.source_message_id
            )));
        }
        if let Some(existing) = imported.get(&msg.source_message_id) {
            in_batch_parents.insert(msg.source_message_id.clone(), existing.clone());
            continue;
        }
        let parent_ref = match msg.parent_source_message_id {
            Some(ref parent_src_id) => {
                let mapped = in_batch_parents
                    .get(parent_src_id)
                    .or_else(|| imported.get(parent_src_id))
                    .ok_or_else(|| {
                        DbError::InvalidData(format!(
                            "parent_source_message_id {parent_src_id:?} not found earlier in batch or in the channel"
                        ))
                    })?;
                mapped.is_live.then(|| mapped.clone())
            }
            None => None,
        };

        let (
            effective_secs,
            created_dt,
            final_content,
            tags,
            thread_meta,
            mapped_root_id,
            mapped_root_ts,
            mapped_depth,
        ) = materialize_message_parts(
            session,
            &channel_id_str,
            &channel_disc,
            msg,
            parent_ref.as_ref(),
            policy,
            max_created_at_secs,
            &mut media_publications,
        )?;

        let ts = Timestamp::from(effective_secs as u64);
        let event = sign_deterministic_event(relay_keys, kind, ts, tags, final_content)?;

        in_batch_parents.insert(
            msg.source_message_id.clone(),
            MappedImportEvent {
                event_id: *event.id.as_bytes(),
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
            // A plain link to a relay media URL in message text must NOT stall enforce mode.
            content: format!("Thread root linking {media_base}/{}.png", "e".repeat(64)),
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
            &[root.clone(), reply1, reply2],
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
        let err = prepare_import_batch(
            &keys,
            &session,
            std::slice::from_ref(&unauth_msg),
            &HashMap::new(),
            &policy,
        )
        .expect_err("unauthorized local media blob must be rejected");
        assert!(matches!(err, DbError::AccessDenied(_)));

        // Once imported, the message is skipped, so a re-import neither asks
        // for access to its media nor fails without it.
        let batch = [unauth_msg, root];
        let already = HashMap::from([(
            "m4".to_string(),
            MappedImportEvent {
                event_id: [4; 32],
                created_at: DateTime::from_timestamp(1_700_000_300, 0).unwrap(),
                root_event_id: None,
                root_created_at: None,
                depth: 0,
                is_live: false,
            },
        )]);
        let hashes = |imported: &HashMap<String, MappedImportEvent>| {
            extract_batch_attachment_hashes(&batch, imported, &media_base).expect("valid URLs")
        };
        assert_eq!(hashes(&HashMap::new()).len(), 2);
        assert_eq!(hashes(&already), BTreeSet::from([blob_hash.clone()]));
        let prepared = prepare_import_batch(&keys, &session, &batch, &already, &policy)
            .expect("a skipped message needs no media access");
        assert_eq!(prepared.items.len(), 1);

        // A malformed attachment is still an error in a skipped message.
        let mut malformed = batch.clone();
        malformed[0].attachments[0].url = Some("https://elsewhere.example/a.pdf".to_string());
        extract_batch_attachment_hashes(&malformed, &already, &media_base)
            .expect_err("skipped messages are still validated");

        // Recent messages within the 30-day unread catch-up window and any
        // future-dated message must be rejected with `InvalidTimestamp`.
        for (id, bad_ts) in [
            ("m5-recent", policy.now_secs - 86_400),
            ("m5-boundary", policy.now_secs - IMPORT_MIN_AGE_SECS + 1),
            ("m5-future", policy.now_secs + 300),
        ] {
            let bad_msg = ImportMessage {
                source_message_id: id.to_string(),
                created_at: bad_ts,
                created_at_ms: None,
                author: ImportAuthor {
                    source_id: "U5".to_string(),
                    display_name: "RecentOrFuture".to_string(),
                    trusted_actor_pubkey: None,
                },
                content: "Too recent or future".to_string(),
                parent_source_message_id: None,
                broadcast: false,
                attachments: Vec::new(),
                reactions: Vec::new(),
                is_synthetic_stub: false,
            };
            let err = prepare_import_batch(&keys, &session, &[bad_msg], &HashMap::new(), &policy)
                .expect_err("recent and future messages must be rejected");
            assert!(
                matches!(err, DbError::InvalidTimestamp(ts) if ts == bad_ts),
                "unexpected error for {id}: {err:?}"
            );
        }
    }

    #[test]
    fn synthetic_stub_source_channel_discrimination_and_already_imported_messages() {
        let keys = Keys::generate();
        let session_a = sample_session();
        let mut session_b = session_a.clone();
        session_b.source_channel_id = "C02".to_string();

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
        let batch_a = prepare_import_batch(
            &keys,
            &session_a,
            std::slice::from_ref(&forged_stub),
            &HashMap::new(),
            &policy,
        )
        .expect("stub prepares");
        assert_eq!(batch_a.items[0].event.content, SYNTHETIC_STUB_CONTENT);

        // Two distinct source channels importing an identical message into the
        // same Buzz channel must produce distinct event IDs.
        let batch_b =
            prepare_import_batch(&keys, &session_b, &[forged_stub], &HashMap::new(), &policy)
                .expect("session b prepares");
        assert_ne!(batch_a.items[0].event.id, batch_b.items[0].event.id);

        let message = |id: &str, ts: i64, parent: Option<&str>| ImportMessage {
            source_message_id: id.into(),
            created_at: ts,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U1".into(),
                display_name: "Alice".into(),
                trusted_actor_pubkey: None,
            },
            content: format!("message {id}"),
            parent_source_message_id: parent.map(Into::into),
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let existing = |byte: u8, is_live: bool| MappedImportEvent {
            event_id: [byte; 32],
            created_at: DateTime::from_timestamp(1_700_000_100, 0).unwrap(),
            root_event_id: None,
            root_created_at: None,
            depth: 0,
            is_live,
        };
        let has_e_tag = |event: &Event| {
            event
                .tags
                .iter()
                .any(|t| t.as_slice().first().map(String::as_str) == Some("e"))
        };
        let root = message("r1", 1_700_000_100, None);
        let child = message("c1", 1_700_000_200, Some("r1"));
        let grandchild = message("g1", 1_700_000_300, Some("c1"));

        // A message already in the channel is skipped whether it is live or
        // deleted: a re-import neither duplicates it nor brings it back.
        for is_live in [true, false] {
            let imported = HashMap::from([
                ("r1".to_string(), existing(1, is_live)),
                ("c1".to_string(), existing(2, is_live)),
            ]);
            let batch = prepare_import_batch(
                &keys,
                &session_a,
                &[root.clone(), child.clone()],
                &imported,
                &policy,
            )
            .expect("already-imported messages are skipped");
            assert!(batch.items.is_empty(), "is_live={is_live}");
        }

        // A new reply attaches to a live parent from an earlier import.
        let imported = HashMap::from([("r1".to_string(), existing(1, true))]);
        let batch = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone()],
            &imported,
            &policy,
        )
        .expect("reply to an earlier import");
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].source_message_id, "c1");
        let meta = batch.items[0].thread_meta.as_ref().expect("reply meta");
        assert_eq!(meta.parent_event_id.as_deref(), Some([1u8; 32].as_slice()));
        assert_eq!(meta.root_event_id.as_deref(), Some([1u8; 32].as_slice()));
        assert_eq!(meta.depth, 1);
        // A direct reply carries only the `reply` marker, so other clients see
        // that it is in the thread.
        let parent = hex::encode([1u8; 32]);
        assert_eq!(
            buzz_core::nip10::parse_thread_markers(&batch.items[0].event.tags).resolve(),
            Some((parent.clone(), parent))
        );

        // A new reply under an imported reply whose root is deleted (so the
        // lookup reports it not live) becomes a top-level message.
        let imported = HashMap::from([
            ("r1".to_string(), existing(1, false)),
            ("c1".to_string(), existing(2, false)),
        ]);
        let batch = prepare_import_batch(
            &keys,
            &session_a,
            std::slice::from_ref(&grandchild),
            &imported,
            &policy,
        )
        .expect("orphaned reply degrades");
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].source_message_id, "g1");
        assert!(batch.items[0].thread_meta.is_none());
        assert!(!has_e_tag(&batch.items[0].event));

        // New replies under a deleted root: the first becomes top-level and the
        // next still replies to it.
        let imported = HashMap::from([("r1".to_string(), existing(1, false))]);
        let batch = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone(), grandchild.clone()],
            &imported,
            &policy,
        )
        .expect("new replies under a deleted root degrade");
        assert_eq!(batch.items.len(), 2);
        assert!(batch.items[0].thread_meta.is_none(), "c1 becomes top-level");
        assert!(!has_e_tag(&batch.items[0].event));
        let g_meta = batch.items[1]
            .thread_meta
            .as_ref()
            .expect("g1 replies to c1");
        assert_eq!(
            g_meta.parent_event_id.as_deref(),
            Some(batch.items[0].event.id.as_bytes().as_slice())
        );

        // A reply whose parent is neither earlier in the batch nor in the
        // channel is rejected.
        let err = prepare_import_batch(
            &keys,
            &session_a,
            std::slice::from_ref(&child),
            &HashMap::new(),
            &policy,
        )
        .expect_err("unknown parent");
        assert!(matches!(err, DbError::InvalidData(_)));

        // A source ID twice in one batch is a conflict, even when it is
        // already in the channel.
        for imported in [
            HashMap::new(),
            HashMap::from([("r1".to_string(), existing(1, true))]),
        ] {
            let err = prepare_import_batch(
                &keys,
                &session_a,
                &[root.clone(), root.clone()],
                &imported,
                &policy,
            )
            .expect_err("duplicate within batch");
            assert!(matches!(err, DbError::ChannelImportConflict(_)));
        }

        // The discriminator tag names the source channel.
        let batch = prepare_import_batch(&keys, &session_a, &[root], &HashMap::new(), &policy)
            .expect("root");
        let disc = session_a.source_channel_discriminator();
        assert!(batch.items[0]
            .event
            .tags
            .iter()
            .any(|t| t.as_slice() == [IMPORT_CHANNEL_TAG, disc.as_str()]));
        assert_ne!(disc, session_b.source_channel_discriminator());
    }
}
