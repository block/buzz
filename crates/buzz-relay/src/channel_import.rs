//! Relay-side signing and canonical-message materialization for `/buzz/v1/imports`.
//!
//! Converts source-agnostic [`buzz_import::ImportMessage`] batches into
//! deterministic, relay-signed NIP-29 `kind:9` events carrying original
//! historical timestamps, native NIP-10 thread ancestry tags resolved via
//! `channel_import_event_map`, authorized Blossom `imeta` tags, and explicit
//! import provenance.

use std::collections::{BTreeSet, HashMap, HashSet};

use buzz_core::attention::IMPORT_SOURCE_TAG;
use buzz_core::kind::KIND_STREAM_MESSAGE;
use buzz_db::channel_import::{
    ChannelImportSession, ImportedThreadMeta, MappedImportEvent, PreparedImportBatch,
    PreparedImportItem, IMPORT_MIN_AGE_SECS,
};
use buzz_db::DbError;
use buzz_import::{ImportAttachment, ImportMessage, ImportReaction};
use chrono::{DateTime, Utc};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sha2::{Digest, Sha256};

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

/// Deterministic, privacy-preserving 16-hex-char discriminator for the source
/// channel included in `["buzz:import-channel", ...]` so identical messages
/// cross-posted across two external channels imported into the same Buzz
/// channel never collide on Nostr event IDs, without exposing private slugs.
fn source_channel_discriminator(session: &ChannelImportSession) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"buzz-channel-import-ch-v1:");
    hasher.update(session.source_namespace.as_bytes());
    hasher.update([0u8]);
    hasher.update(session.source_channel_id.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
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
/// against the authenticated importer before signing or persisting.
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

fn build_unsigned_event_id(
    relay_keys: &Keys,
    kind: Kind,
    created_at: Timestamp,
    tags: Vec<Tag>,
    content: String,
) -> buzz_db::Result<[u8; 32]> {
    let unsigned = EventBuilder::new(kind, content)
        .custom_created_at(created_at)
        .tags(tags)
        .build(relay_keys.public_key());
    Ok(unsigned
        .id
        .ok_or_else(|| DbError::InvalidData("unsigned event missing id".into()))?
        .to_bytes())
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
        Tag::parse(["buzz:import-channel", channel_disc])
            .map_err(|e| DbError::InvalidData(format!("invalid import-channel tag: {e}")))?,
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
        if let Some(parent) = parent_ref {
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
                    Tag::parse(["e", parent_hex.as_str(), "", "reply"])
                        .map_err(|e| DbError::InvalidData(format!("invalid reply e tag: {e}")))?,
                );
            }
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

/// Compute the deterministic event IDs of any top-level messages in `messages`
/// that are referenced as a parent by another message in the same batch.
///
/// Called before signing so `Db::lookup_tombstoned_event_ids` can flag any
/// previously soft-deleted root in the same batch, letting its same-batch
/// children degrade cleanly to roots instead of rolling back on every retry.
/// Compute deterministic event IDs for every in-batch message (top-level roots
/// AND nested replies) referenced as a `parent_source_message_id` by another
/// message in `messages`, simulating [`prepare_import_batch`]'s parent
/// resolution against `persisted_parents` and `known_tombstoned` without
/// performing Schnorr signing.
///
/// The HTTP handler runs this in a small fixed-point loop against
/// [`buzz_db::Db::lookup_tombstoned_event_ids`] so soft-deleted in-batch roots
/// AND soft-deleted nested replies are detected before signing their children.
pub fn compute_in_batch_parent_ids(
    relay_keys: &Keys,
    session: &ChannelImportSession,
    messages: &[ImportMessage],
    persisted_parents: &HashMap<String, MappedImportEvent>,
    known_tombstoned: &HashSet<[u8; 32]>,
    prior_source_ids: &HashSet<String>,
    policy: &SigningPolicy,
) -> buzz_db::Result<Vec<[u8; 32]>> {
    let referenced: HashSet<&str> = messages
        .iter()
        .filter_map(|m| m.parent_source_message_id.as_deref())
        .collect();
    if referenced.is_empty() {
        return Ok(Vec::new());
    }
    let channel_id_str = session.channel_id.to_string();
    let channel_disc = source_channel_discriminator(session);
    let kind = Kind::Custom(KIND_STREAM_MESSAGE as u16);
    let max_created_at_secs = policy.now_secs.saturating_sub(IMPORT_MIN_AGE_SECS);
    let mut dummy_media = BTreeSet::new();
    let mut in_batch_parents: HashMap<String, MappedImportEvent> =
        HashMap::with_capacity(referenced.len());
    let mut parent_ids = Vec::with_capacity(referenced.len());

    for msg in messages {
        if !referenced.contains(msg.source_message_id.as_str()) {
            continue;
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
            if mapped.is_live {
                Some(mapped.clone())
            } else if prior_source_ids.contains(&msg.source_message_id) {
                // Previously imported reply whose parent is now tombstoned will
                // be skipped (never promoted to a new top-level event ID);
                // record a dead placeholder so nested children also see it as dead.
                in_batch_parents.insert(
                    msg.source_message_id.clone(),
                    MappedImportEvent {
                        event_id: [0u8; 32],
                        created_at: DateTime::from_timestamp(msg.created_at, 0)
                            .unwrap_or_else(Utc::now),
                        root_event_id: None,
                        root_created_at: None,
                        depth: 0,
                        is_live: false,
                    },
                );
                continue;
            } else {
                None
            }
        } else {
            None
        };
        let (
            effective_secs,
            created_dt,
            final_content,
            tags,
            _,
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
            &mut dummy_media,
        )?;
        let id = build_unsigned_event_id(
            relay_keys,
            kind,
            Timestamp::from(effective_secs as u64),
            tags,
            final_content,
        )?;
        let is_live = !known_tombstoned.contains(&id);
        in_batch_parents.insert(
            msg.source_message_id.clone(),
            MappedImportEvent {
                event_id: id,
                created_at: created_dt,
                root_event_id: mapped_root_id,
                root_created_at: mapped_root_ts,
                depth: mapped_depth,
                is_live,
            },
        );
        parent_ids.push(id);
    }
    Ok(parent_ids)
}

/// Convert one validated batch of [`ImportMessage`]s into a relay-signed
/// [`PreparedImportBatch`] using `persisted_parents` from
/// `channel_import_event_map` + `thread_metadata`, `tombstoned_event_ids` for
/// previously soft-deleted deterministic in-batch parents, `prior_source_ids`
/// for source messages already imported into this channel from the same source
/// (so re-importing a reply whose parent was deleted never mints a new top-level
/// event ID that republishes deleted text or duplicates a live reply), and an
/// in-batch lookup for parents appearing earlier in the same batch.
pub fn prepare_import_batch(
    relay_keys: &Keys,
    session: &ChannelImportSession,
    messages: &[ImportMessage],
    persisted_parents: &HashMap<String, MappedImportEvent>,
    tombstoned_event_ids: &HashSet<[u8; 32]>,
    prior_source_ids: &HashSet<String>,
    policy: &SigningPolicy,
) -> buzz_db::Result<PreparedImportBatch> {
    let channel_id_str = session.channel_id.to_string();
    let channel_disc = source_channel_discriminator(session);
    let kind = Kind::Custom(KIND_STREAM_MESSAGE as u16);
    let max_created_at_secs = policy.now_secs.saturating_sub(IMPORT_MIN_AGE_SECS);

    let mut in_batch_parents: HashMap<String, MappedImportEvent> =
        HashMap::with_capacity(messages.len());
    let mut prepared = Vec::with_capacity(messages.len());
    let mut skipped_source_message_ids: Vec<String> = Vec::new();
    let mut media_publications: BTreeSet<String> = BTreeSet::new();

    for msg in messages {
        let parent_ref = if let Some(ref parent_src_id) = msg.parent_source_message_id {
            // Parent MUST exist in this job (earlier in this batch or in a prior
            // batch's `channel_import_event_map`, including explicit skipped rows).
            // Never fall back to `prior_source_ids` for parent existence so an
            // out-of-order reply referencing a prior-job parent not submitted in
            // this job is still rejected with `InvalidData`.
            let mapped = in_batch_parents
                .get(parent_src_id)
                .or_else(|| persisted_parents.get(parent_src_id))
                .ok_or_else(|| {
                    DbError::InvalidData(format!(
                        "parent_source_message_id {parent_src_id:?} not found in prior batches or earlier in batch"
                    ))
                })?;
            if mapped.is_live {
                Some(mapped.clone())
            } else if prior_source_ids.contains(&msg.source_message_id) {
                // This reply was already imported into this channel in a prior
                // session (and may have been soft-deleted or remain live under
                // its original reply event ID). Do NOT drop its `e` tag to mint
                // a new top-level event ID — skip it cleanly and persist a
                // job-local skipped marker in `channel_import_event_map`.
                skipped_source_message_ids.push(msg.source_message_id.clone());
                in_batch_parents.insert(
                    msg.source_message_id.clone(),
                    MappedImportEvent {
                        event_id: [0u8; 32],
                        created_at: DateTime::from_timestamp(msg.created_at, 0)
                            .unwrap_or_else(Utc::now),
                        root_event_id: None,
                        root_created_at: None,
                        depth: 0,
                        is_live: false,
                    },
                );
                continue;
            } else {
                // Never-imported reply whose parent was soft-deleted degrades
                // safely to a top-level channel root so the session advances.
                None
            }
        } else {
            None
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
        let event_id: [u8; 32] = *event.id.as_bytes();
        let is_live = !tombstoned_event_ids.contains(&event_id);

        in_batch_parents.insert(
            msg.source_message_id.clone(),
            MappedImportEvent {
                event_id,
                created_at: created_dt,
                root_event_id: mapped_root_id,
                root_created_at: mapped_root_ts,
                depth: mapped_depth,
                is_live,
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
        skipped_source_message_ids,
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
        let err = prepare_import_batch(
            &keys,
            &session,
            &[msg],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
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
            &[root, reply1, reply2],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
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
            &[unauth_msg],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
        .expect_err("unauthorized local media blob must be rejected");
        assert!(matches!(err, DbError::AccessDenied(_)));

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
            let err = prepare_import_batch(
                &keys,
                &session,
                &[bad_msg],
                &HashMap::new(),
                &HashSet::new(),
                &HashSet::new(),
                &policy,
            )
            .expect_err("recent and future messages must be rejected");
            assert!(
                matches!(err, DbError::InvalidTimestamp(ts) if ts == bad_ts),
                "unexpected error for {id}: {err:?}"
            );
        }
    }

    #[test]
    fn synthetic_stub_tombstoned_in_batch_root_and_source_channel_discrimination() {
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
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
        .expect("stub prepares");
        assert_eq!(batch_a.items[0].event.content, SYNTHETIC_STUB_CONTENT);

        // Two distinct source channels importing an identical message into the
        // same Buzz channel must produce distinct event IDs.
        let batch_b = prepare_import_batch(
            &keys,
            &session_b,
            &[forged_stub],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
        .expect("session b prepares");
        assert_ne!(batch_a.items[0].event.id, batch_b.items[0].event.id);

        // Same-batch root whose deterministic ID is tombstoned degrades its
        // same-batch child reply cleanly to a top-level root.
        let root = ImportMessage {
            source_message_id: "r1".into(),
            created_at: 1_700_000_100,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U1".into(),
                display_name: "Alice".into(),
                trusted_actor_pubkey: None,
            },
            content: "Previously deleted root".into(),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let child = ImportMessage {
            source_message_id: "c1".into(),
            created_at: 1_700_000_200,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U2".into(),
                display_name: "Bob".into(),
                trusted_actor_pubkey: None,
            },
            content: "Child of tombstoned root".into(),
            parent_source_message_id: Some("r1".into()),
            broadcast: true,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let root_ids = compute_in_batch_parent_ids(
            &keys,
            &session_a,
            &[root.clone(), child.clone()],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
        .expect("compute parent ids");
        assert_eq!(root_ids.len(), 1);
        let tombstones: HashSet<[u8; 32]> = root_ids.into_iter().collect();

        // When `child` has NEVER been imported before (`prior_source_ids` empty),
        // it safely degrades to a top-level root.
        let degraded = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone()],
            &HashMap::new(),
            &tombstones,
            &HashSet::new(),
            &policy,
        )
        .expect("never-imported child of tombstoned in-batch root degrades cleanly");
        assert_eq!(degraded.items.len(), 2);
        assert!(degraded.items[1].thread_meta.is_none());
        assert!(!degraded.items[1].event.tags.iter().any(|t| t
            .as_slice()
            .first()
            .map(String::as_str)
            == Some("e")));

        // Both-deleted (or root-deleted + live-reply) re-import in a fresh job:
        // `child` is already in `prior_source_ids`, so it MUST be skipped rather
        // than re-signed without its `e` tag and republished as a live post.
        let prior_ids: HashSet<String> = ["r1".to_string(), "c1".to_string()].into_iter().collect();
        let reimport_skipped = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone()],
            &HashMap::new(),
            &tombstones,
            &prior_ids,
            &policy,
        )
        .expect("previously imported reply under tombstoned root must be skipped");
        assert_eq!(
            reimport_skipped.items.len(),
            1,
            "previously imported reply must NOT be republished as a new top-level event"
        );
        assert_eq!(reimport_skipped.items[0].source_message_id, "r1");
        assert_eq!(
            reimport_skipped.skipped_source_message_ids,
            vec!["c1".to_string()],
            "skipped reply B must be persisted in job-local skipped_source_message_ids"
        );

        // 1. Nested reply C in the SAME batch as skipped B (both brand-new and previously imported).
        let cross_batch_child = ImportMessage {
            source_message_id: "g_cross".into(),
            created_at: 1_700_000_350,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U3".into(),
                display_name: "Cara".into(),
                trusted_actor_pubkey: None,
            },
            content: "Nested reply to skipped B".into(),
            parent_source_message_id: Some("c1".into()),
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let same_batch_new_c = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone(), cross_batch_child.clone()],
            &HashMap::new(),
            &tombstones,
            &prior_ids,
            &policy,
        )
        .expect("same-batch brand-new C under skipped B degrades cleanly");
        assert_eq!(same_batch_new_c.items.len(), 2);
        assert_eq!(same_batch_new_c.items[1].source_message_id, "g_cross");
        assert!(same_batch_new_c.items[1].thread_meta.is_none());
        assert_eq!(
            same_batch_new_c.skipped_source_message_ids,
            vec!["c1".to_string()]
        );

        let mut prior_with_cross = prior_ids.clone();
        prior_with_cross.insert("g_cross".to_string());
        let same_batch_old_c = prepare_import_batch(
            &keys,
            &session_a,
            &[root.clone(), child.clone(), cross_batch_child.clone()],
            &HashMap::new(),
            &tombstones,
            &prior_with_cross,
            &policy,
        )
        .expect("same-batch previously imported C under skipped B skips cleanly");
        assert_eq!(same_batch_old_c.items.len(), 1);
        assert_eq!(
            same_batch_old_c.skipped_source_message_ids,
            vec!["c1".to_string(), "g_cross".to_string()]
        );

        // 2. Nested reply C in the NEXT batch after skipped B, where B is loaded
        //    from THIS job's `channel_import_event_map` (`persisted_parents`, `is_live: false`).
        let mut persisted_with_skipped_b = HashMap::new();
        persisted_with_skipped_b.insert(
            "c1".to_string(),
            MappedImportEvent {
                event_id: [0u8; 32],
                created_at: DateTime::from_timestamp(1_700_000_200, 0).unwrap(),
                root_event_id: None,
                root_created_at: None,
                depth: 0,
                is_live: false,
            },
        );
        let cross_new = prepare_import_batch(
            &keys,
            &session_a,
            std::slice::from_ref(&cross_batch_child),
            &persisted_with_skipped_b,
            &HashSet::new(),
            &prior_ids,
            &policy,
        )
        .expect("next-batch brand-new C under job-local skipped B degrades cleanly");
        assert_eq!(cross_new.items.len(), 1);
        assert!(cross_new.items[0].thread_meta.is_none());
        assert!(cross_new.skipped_source_message_ids.is_empty());

        let cross_prev = prepare_import_batch(
            &keys,
            &session_a,
            std::slice::from_ref(&cross_batch_child),
            &persisted_with_skipped_b,
            &HashSet::new(),
            &prior_with_cross,
            &policy,
        )
        .expect("next-batch previously imported C under job-local skipped B skips cleanly");
        assert!(cross_prev.items.is_empty());
        assert_eq!(
            cross_prev.skipped_source_message_ids,
            vec!["g_cross".to_string()]
        );

        // 3. Out-of-order reply referencing a prior-job parent `c1` that THIS job
        //    has NOT submitted (absent from both `in_batch_parents` and
        //    `persisted_parents`) MUST fail with InvalidData even though `c1`
        //    is present in `prior_source_ids`.
        let out_of_order_err = prepare_import_batch(
            &keys,
            &session_a,
            &[cross_batch_child],
            &HashMap::new(),
            &HashSet::new(),
            &prior_ids,
            &policy,
        )
        .expect_err("reply to prior-job parent not submitted in this job must fail");
        assert!(matches!(out_of_order_err, DbError::InvalidData(_)));

        // Nested reply chain A -> B -> C where B is soft-deleted must also be
        // discovered by `compute_in_batch_parent_ids` so C degrades cleanly.
        let grandchild = ImportMessage {
            source_message_id: "g1".into(),
            created_at: 1_700_000_300,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U3".into(),
                display_name: "Cara".into(),
                trusted_actor_pubkey: None,
            },
            content: "Reply to tombstoned nested reply B".into(),
            parent_source_message_id: Some("c1".into()),
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        };
        let nested_parent_ids = compute_in_batch_parent_ids(
            &keys,
            &session_a,
            &[root.clone(), child.clone(), grandchild.clone()],
            &HashMap::new(),
            &HashSet::new(),
            &HashSet::new(),
            &policy,
        )
        .expect("compute nested parent ids");
        assert_eq!(
            nested_parent_ids.len(),
            2,
            "must include both root A and nested reply B"
        );
        let b_only_tombstone: HashSet<[u8; 32]> = [nested_parent_ids[1]].into_iter().collect();
        let nested_prepared = prepare_import_batch(
            &keys,
            &session_a,
            &[root, child, grandchild],
            &HashMap::new(),
            &b_only_tombstone,
            &HashSet::new(),
            &policy,
        )
        .expect("grandchild of tombstoned nested reply B degrades cleanly");
        assert!(
            nested_prepared.items[1].thread_meta.is_some(),
            "B links to live root A"
        );
        assert!(
            nested_prepared.items[2].thread_meta.is_none(),
            "C must degrade to top-level root when nested parent B is tombstoned"
        );
    }
}
