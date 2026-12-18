//! Source-agnostic per-channel historical import sessions and batched event writes.
//!
//! Historical imports stream bounded batches of messages into an existing active
//! `stream` channel inside community-admitted, channel-scoped transactions.
//! Because imported events carry historical `created_at` timestamps older than
//! the replica freshness floor (`CREATED_AT_FLOOR_SECS`), each session arms a
//! [`IMPORT_WARMUP_SECS`] warm-up barrier (strictly longer than
//! [`crate::replica_fence::MAX_ACCEPTED_PROOF_AGE`]) before accepting its first
//! batch and holds a [`IMPORT_POST_COMMIT_PIN_SECS`] writer pin after every
//! committed batch and terminal transition. Covered replica reads inspect
//! `channel_import_jobs` on the same `REPEATABLE READ` reader snapshot and fail
//! closed to the writer while a session is live or within its post-commit pin
//! window.

use std::collections::HashMap;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::event::{extract_d_tag, extract_not_before, ThreadMetadataParams};
use crate::store::nip_fi_disconnect::lock_nip_fi_targets_shared;
use crate::store::scheduled_send::{self, NipFiAdmissionContext};
use crate::{CommunityTx, Db, DbError, NipFiDisconnectMode, Result, Scope, WriteScope};

/// Minimum seconds an active import session must be visible before accepting
/// historical rows older than [`crate::replica_fence::CREATED_AT_FLOOR_SECS`].
/// Strictly exceeds [`crate::replica_fence::MAX_ACCEPTED_PROOF_AGE`] (60 s) so
/// every reader snapshot capable of proving a valid fence entry observes the
/// session and routes covered reads for `channel_id` to the writer.
pub const IMPORT_WARMUP_SECS: i64 = 75;

const _: () = assert!(
    IMPORT_WARMUP_SECS as u64 > crate::runtime::replica_fence::MAX_ACCEPTED_PROOF_AGE.as_secs(),
    "IMPORT_WARMUP_SECS must strictly exceed MAX_ACCEPTED_PROOF_AGE"
);

/// Seconds a target channel remains writer-pinned after each committed batch
/// and after session completion or abort so replicas replay committed rows
/// before resuming covered reads.
pub const IMPORT_POST_COMMIT_PIN_SECS: i64 = 75;

/// Grace window past `session_expires_at` during which covered replica reads
/// still stay pinned to the writer. Strictly exceeds
/// [`crate::replica_fence::MAX_ACCEPTED_PROOF_AGE`] (60 s) so a batch committed
/// before `session_expires_at - IMPORT_EXPIRY_COMMIT_MARGIN_SECS` cannot leave
/// a lagging replica observing an expired session with a still-valid proof.
pub const IMPORT_PIN_EXPIRY_GRACE_SECS: i64 = 75;

const _: () = assert!(
    IMPORT_PIN_EXPIRY_GRACE_SECS as u64
        > crate::runtime::replica_fence::MAX_ACCEPTED_PROOF_AGE.as_secs(),
    "IMPORT_PIN_EXPIRY_GRACE_SECS must strictly exceed MAX_ACCEPTED_PROOF_AGE"
);

/// Safety margin before `session_expires_at` inside which the writer refuses to
/// commit new batches so the full reader grace window remains intact.
pub const IMPORT_EXPIRY_COMMIT_MARGIN_SECS: i64 = 5;

/// Remaining session-lifetime threshold below which resuming a session re-arms
/// a fresh post-commit warm-up rather than assuming continuous pin coverage.
pub const IMPORT_RESUME_REWARM_BUFFER_SECS: i64 = 15;

const _: () = assert!(
    IMPORT_RESUME_REWARM_BUFFER_SECS > IMPORT_EXPIRY_COMMIT_MARGIN_SECS,
    "IMPORT_RESUME_REWARM_BUFFER_SECS must exceed IMPORT_EXPIRY_COMMIT_MARGIN_SECS"
);

/// Fail-closed far-future placeholder written during step 1 of session
/// publication before step 2 anchors `warm_until` strictly after commit.
const IMPORT_WARMUP_PLACEHOLDER_SECS: i64 = 3600;

/// Maximum future skew permitted for imported `kind:9` `created_at` timestamps
/// (matching regular relay ingest and strictly inside `recent_pass::MAX_FUTURE`).
pub const IMPORT_MAX_FUTURE_SECS: i64 = 900;

/// Idle lifetime of an open import session in seconds. If a client abandons a
/// session without completing or aborting it, the session stops pinning reads
/// once `session_expires_at + IMPORT_PIN_EXPIRY_GRACE_SECS` elapses, and
/// resuming it re-arms the full [`IMPORT_WARMUP_SECS`] post-commit warm-up
/// before accepting more batches.
pub const IMPORT_SESSION_IDLE_SECS: i64 = 300;

const _: () = assert!(
    IMPORT_SESSION_IDLE_SECS > IMPORT_WARMUP_SECS,
    "IMPORT_SESSION_IDLE_SECS must exceed IMPORT_WARMUP_SECS"
);

/// Maximum events accepted in a single historical import batch transaction.
pub const MAX_IMPORT_BATCH_SIZE: usize = 500;

/// Lifecycle state of a channel import session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSessionStatus {
    /// Armed and waiting for [`IMPORT_WARMUP_SECS`] to elapse before writes.
    WarmingUp,
    /// Actively accepting sequential historical batches.
    Active,
    /// Completed normally; channel remains writer-pinned until `writer_pinned_until`.
    Completed,
    /// Aborted explicitly or expired after abandonment.
    Aborted,
}

impl ImportSessionStatus {
    /// Canonical database value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WarmingUp => "warming_up",
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
        }
    }

    /// Parse a database value.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "warming_up" => Ok(Self::WarmingUp),
            "active" => Ok(Self::Active),
            "completed" => Ok(Self::Completed),
            "aborted" => Ok(Self::Aborted),
            other => Err(DbError::InvalidData(format!(
                "unknown channel import status: {other}"
            ))),
        }
    }
}

/// Durable row in `channel_import_jobs`.
#[derive(Debug, Clone)]
pub struct ChannelImportSession {
    /// Owning community.
    pub community_id: CommunityId,
    /// Unique session identifier.
    pub id: Uuid,
    /// Target active `stream` channel UUID.
    pub channel_id: Uuid,
    /// Source namespace identifier (e.g. `"slack:T012345"` or `"slack"`).
    pub source_namespace: String,
    /// External channel identifier.
    pub source_channel_id: String,
    /// External channel display slug/name.
    pub source_channel_name: String,
    /// 32-byte public key of the requester who initiated the session.
    pub requester_pubkey: Vec<u8>,
    /// Whether this session requires the target Buzz channel to remain `private`
    /// on start, resume, and every batch commit (e.g. when importing a private
    /// Slack group without an explicit disclosure override).
    pub require_private_target: bool,
    /// Current lifecycle state.
    pub status: ImportSessionStatus,
    /// Idle expiry timestamp for an open session (`None` once terminal).
    pub session_expires_at: Option<DateTime<Utc>>,
    /// Earliest DB timestamp at which backdated writes are permitted.
    pub warm_until: DateTime<Utc>,
    /// Timestamp until which covered replica reads for `channel_id` stay on the writer.
    pub writer_pinned_until: Option<DateTime<Utc>>,
    /// Highest committed sequential batch number (`0` before the first batch).
    pub last_batch_seq: i64,
    /// 32-byte SHA-256 digest of the last committed batch for idempotent retries.
    pub last_batch_digest: Option<Vec<u8>>,
    /// Expected total messages to import (informational, supplied by caller).
    pub total_messages: i32,
    /// Messages processed across committed batches.
    pub imported_messages: i32,
    /// Reply/thread items processed across committed batches.
    pub imported_threads: i32,
    /// When the session was created.
    pub created_at: DateTime<Utc>,
    /// When the session was last updated.
    pub updated_at: DateTime<Utc>,
    /// When the session reached a terminal state.
    pub completed_at: Option<DateTime<Utc>>,
}

/// Per-request caller authorization context enforced transactionally on every
/// mutating channel-import operation.
#[derive(Clone, Copy, Debug)]
pub struct ChannelImportAuth<'a> {
    /// Authenticated caller's 32-byte Nostr public key.
    pub requester_pubkey: &'a [u8; 32],
    /// Whether the relay operator explicitly allowlisted this pubkey to run
    /// imports without holding a target-channel `owner`/`admin` role.
    pub allow_operator_override: bool,
    /// Optional NIP-FI admission context for serialized disconnect and virtual
    /// grant enforcement inside the write transaction.
    pub nip_fi: Option<NipFiAdmissionContext<'a>>,
    /// Active NIP-FI disconnect modes enforced by this relay pod.
    pub nip_fi_modes: &'a [NipFiDisconnectMode],
}

/// Input parameters for starting or resuming a channel import session.
#[derive(Debug, Clone)]
pub struct StartImportSessionParams {
    /// Target active `stream` channel UUID.
    pub channel_id: Uuid,
    /// Optional existing session UUID to resume.
    pub resume_job_id: Option<Uuid>,
    /// Source namespace identifier (e.g. `"slack:T012345"`).
    pub source_namespace: String,
    /// External channel identifier.
    pub source_channel_id: String,
    /// External channel display slug/name.
    pub source_channel_name: String,
    /// Informational total message count.
    pub total_messages: i32,
    /// Require the target Buzz channel to remain `private` for the entire session.
    pub require_private_target: bool,
}

/// Resolved `(event_id, event_created_at)` and native thread ancestry recorded
/// in `channel_import_event_map` + `thread_metadata` for a previously committed
/// source message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedImportEvent {
    /// 32-byte Nostr event ID.
    pub event_id: [u8; 32],
    /// Original historical event creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Thread root event ID if this message is itself a reply (`None` for roots).
    pub root_event_id: Option<[u8; 32]>,
    /// Thread root creation timestamp if this message is itself a reply.
    pub root_created_at: Option<DateTime<Utc>>,
    /// Nesting depth (`0` for channel roots, `>= 1` for replies).
    pub depth: i32,
    /// Whether this mapped parent (and its thread root, if any) is currently
    /// live (`deleted_at IS NULL`) and locked `FOR SHARE` in the batch tx.
    /// `false` when a previously imported parent was deleted between batches,
    /// allowing the caller to degrade orphaned replies to top-level roots
    /// rather than permanently stalling the import session.
    pub is_live: bool,
}

/// Prepared batch returned by the caller's signing closure inside
/// [`Db::commit_channel_import_batch`].
#[derive(Debug, Clone)]
pub struct PreparedImportBatch {
    /// Relay-signed events and thread metadata to persist atomically.
    pub items: Vec<PreparedImportItem>,
    /// Canonical local Blossom SHA-256 hashes already authorized for the
    /// authenticated importer to record in `media_publications` transactionally.
    pub media_publication_hashes: Vec<String>,
}

/// Owned thread-ancestry fields for one imported message in a batch.
#[derive(Debug, Clone)]
pub struct ImportedThreadMeta {
    /// Direct parent event ID (32 bytes), if this is a reply.
    pub parent_event_id: Option<Vec<u8>>,
    /// Direct parent creation time.
    pub parent_event_created_at: Option<DateTime<Utc>>,
    /// Thread root event ID (32 bytes), if this is a reply.
    pub root_event_id: Option<Vec<u8>>,
    /// Thread root creation time.
    pub root_event_created_at: Option<DateTime<Utc>>,
    /// Nesting depth (`1` for direct replies to root).
    pub depth: i32,
    /// Whether the reply was also broadcast to the channel timeline.
    pub broadcast: bool,
}

/// One relay-signed historical event and its source mapping for atomic batch commit.
#[derive(Debug, Clone)]
pub struct PreparedImportItem {
    /// Caller-provided source message ID persisted in `channel_import_event_map`.
    pub source_message_id: String,
    /// Relay-signed Nostr `kind:9` event carrying the historical `created_at`.
    pub event: Event,
    /// Thread metadata when this event is a thread reply.
    pub thread_meta: Option<ImportedThreadMeta>,
}

/// Outcome of [`Db::commit_channel_import_batch`].
#[derive(Debug, Clone)]
pub enum BatchCommitOutcome {
    /// Batch committed atomically along with event mappings and session progress.
    Committed {
        /// Updated session row after commit.
        session: ChannelImportSession,
        /// Number of new event rows inserted (excluding idempotent duplicates).
        newly_inserted: usize,
    },
    /// Exact retry of `last_batch_seq` with matching digest; returned idempotently.
    DuplicateAck {
        /// Current session row.
        session: ChannelImportSession,
    },
    /// Session warm-up barrier has not yet elapsed on the DB clock (`425 Too Early`).
    WarmingUp {
        /// Timestamp when writes become admissible.
        warm_until: DateTime<Utc>,
        /// Remaining whole seconds (rounded up, at least 1).
        retry_after_secs: u64,
    },
    /// Session idle timeout elapsed; caller must call start/resume to re-arm warm-up.
    SessionExpired,
    /// Batch sequence did not match `last_batch_seq + 1` (or digest differed on replay).
    SequenceConflict {
        /// Next expected sequence number.
        expected_seq: i64,
    },
    /// Session is already terminal (`completed` or `aborted`).
    SessionClosed {
        /// Terminal session status.
        status: ImportSessionStatus,
    },
}

fn row_to_session(row: &sqlx::postgres::PgRow) -> Result<ChannelImportSession> {
    let community_uuid: Uuid = row.try_get("community_id")?;
    let status: String = row.try_get("status")?;
    Ok(ChannelImportSession {
        community_id: CommunityId::from_uuid(community_uuid),
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        source_namespace: row.try_get("source_namespace")?,
        source_channel_id: row.try_get("source_channel_id")?,
        source_channel_name: row.try_get("source_channel_name")?,
        requester_pubkey: row.try_get("requester_pubkey")?,
        require_private_target: row.try_get("require_private_target")?,
        status: ImportSessionStatus::parse(&status)?,
        session_expires_at: row.try_get("session_expires_at")?,
        warm_until: row.try_get("warm_until")?,
        writer_pinned_until: row.try_get("writer_pinned_until")?,
        last_batch_seq: row.try_get("last_batch_seq")?,
        last_batch_digest: row.try_get("last_batch_digest")?,
        total_messages: row.try_get("total_messages")?,
        imported_messages: row.try_get("imported_messages")?,
        imported_threads: row.try_get("imported_threads")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        completed_at: row.try_get("completed_at")?,
    })
}

/// Check on the caller's snapshot (e.g. a proved `REPEATABLE READ` replica
/// transaction) whether covered reads for `channel_id` (or any channel in
/// `community_id` when `channel_id` is `None`) must stay on the writer because
/// an import session is live, inside its expiry grace window, or within its
/// post-commit replay window.
pub(crate) async fn is_channel_writer_pinned_on(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
) -> Result<bool> {
    let grace_secs = IMPORT_PIN_EXPIRY_GRACE_SECS as f64;
    let pinned: bool = match channel_id {
        Some(ch) => {
            sqlx::query_scalar(
                "SELECT EXISTS( \
                     SELECT 1 FROM channel_import_jobs \
                     WHERE community_id = $1 \
                       AND channel_id = $2 \
                       AND ( \
                           (status IN ('warming_up', 'active') \
                               AND session_expires_at + make_interval(secs => $3::double precision) > NOW()) \
                           OR writer_pinned_until > NOW() \
                       ) \
                 )",
            )
            .bind(community_id.as_uuid())
            .bind(ch)
            .bind(grace_secs)
            .fetch_one(conn)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "SELECT EXISTS( \
                     SELECT 1 FROM channel_import_jobs \
                     WHERE community_id = $1 \
                       AND ( \
                           (status IN ('warming_up', 'active') \
                               AND session_expires_at + make_interval(secs => $2::double precision) > NOW()) \
                           OR writer_pinned_until > NOW() \
                       ) \
                 )",
            )
            .bind(community_id.as_uuid())
            .bind(grace_secs)
            .fetch_one(conn)
            .await?
        }
    };
    Ok(pinned)
}

/// Enforce serialized NIP-FI disconnect, authority-deadline, and virtual-grant
/// fencing inside the caller's admitted transaction, holding shared target and
/// grant locks through commit.
async fn enforce_nip_fi_in_transaction(
    tx: &mut CommunityTx,
    auth: &ChannelImportAuth<'_>,
) -> Result<()> {
    let Some(fi) = auth.nip_fi else {
        return Ok(());
    };
    if auth.nip_fi_modes.is_empty() {
        return Ok(());
    }
    lock_nip_fi_targets_shared(
        tx.conn(),
        auth.nip_fi_modes,
        fi.issuer,
        auth.requester_pubkey,
        fi.admission_owner,
    )
    .await?;
    let (admitted_secs, admitted_nanos) = fi.admission.on_storage_clock(tx.conn()).await?;
    if scheduled_send::is_admission_fenced(
        tx.conn(),
        auth.nip_fi_modes,
        fi.issuer,
        fi.iat_secs,
        fi.iat_nanos,
        admitted_secs,
        admitted_nanos,
        auth.requester_pubkey,
        fi.admission_owner,
    )
    .await?
    {
        return Err(DbError::ChannelImportDisconnected);
    }
    if scheduled_send::is_authority_expired(tx.conn(), fi.authority_deadline).await? {
        return Err(DbError::ChannelImportDisconnected);
    }
    if scheduled_send::is_grant_withdrawn(
        tx,
        fi.grant_generation,
        auth.requester_pubkey,
        fi.admission_owner,
    )
    .await?
    {
        return Err(DbError::ChannelImportDisconnected);
    }
    Ok(())
}

/// Re-check the NIP-FI authority deadline after blocking lock waits and batch
/// writes, right before commit.
async fn recheck_nip_fi_authority_deadline(
    tx: &mut CommunityTx,
    auth: &ChannelImportAuth<'_>,
) -> Result<()> {
    let Some(fi) = auth.nip_fi else {
        return Ok(());
    };
    if auth.nip_fi_modes.is_empty() {
        return Ok(());
    }
    if scheduled_send::is_authority_expired(tx.conn(), fi.authority_deadline).await? {
        return Err(DbError::ChannelImportDisconnected);
    }
    Ok(())
}

/// Enforce serialized community moderation (bans and active timeouts) inside
/// the writer transaction under the shared community admission lock. Applies
/// uniformly to all callers, including allowlisted import operators.
async fn enforce_moderation_in_transaction(
    tx: &mut CommunityTx,
    auth: &ChannelImportAuth<'_>,
) -> Result<()> {
    let community_id = tx.community();
    crate::relay_invite::lock_admission_shared(tx.conn(), community_id).await?;
    let state =
        crate::moderation::restriction_state_on(tx.conn(), community_id, auth.requester_pubkey)
            .await?;
    if state.banned || state.muted_until.is_some() {
        return Err(DbError::ChannelImportRestricted {
            banned: state.banned,
            own_banned: state.own_banned,
        });
    }
    Ok(())
}

/// Enforce channel lock order (membership lock -> channel row `FOR NO KEY UPDATE`),
/// active permanent `stream` channel check, and transactional `owner`/`admin`
/// authority (unless `auth.allow_operator_override` is set). Returns the locked
/// channel's `visibility` string (`"open"` or `"private"`) so callers can
/// enforce `require_private_target` under the exact same channel lock.
///
/// For non-operators, missing, soft-deleted, and unauthorized channels return a
/// uniform `AccessDenied` error so callers cannot probe private channel UUIDs.
async fn lock_and_authorize_import_channel(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    auth: &ChannelImportAuth<'_>,
) -> Result<String> {
    let community_id = tx.community();
    let _membership_locks =
        crate::channel_members::lock_channel_memberships_in_transaction(tx, &[channel_id]).await?;

    let row = sqlx::query(
        "SELECT channel_type::text AS channel_type, visibility::text AS visibility, \
                archived_at, deleted_at, ttl_seconds \
         FROM channels \
         WHERE community_id = $1 AND id = $2 \
         FOR NO KEY UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;

    let Some(row) = row else {
        return if auth.allow_operator_override {
            Err(DbError::ChannelNotFound(channel_id))
        } else {
            Err(DbError::AccessDenied(
                "channel not accessible for import".into(),
            ))
        };
    };
    let channel_type: String = row.try_get("channel_type")?;
    let visibility: String = row.try_get("visibility")?;
    let archived_at: Option<DateTime<Utc>> = row.try_get("archived_at")?;
    let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
    let ttl_seconds: Option<i32> = row.try_get("ttl_seconds")?;

    if !auth.allow_operator_override {
        if deleted_at.is_some() {
            return Err(DbError::AccessDenied(
                "channel not accessible for import".into(),
            ));
        }
        let role = crate::channel_members::active_role_in_transaction(
            tx,
            channel_id,
            auth.requester_pubkey,
        )
        .await?;
        if !matches!(role.as_deref(), Some("owner" | "admin")) {
            return Err(DbError::AccessDenied(
                "channel not accessible for import".into(),
            ));
        }
    } else if deleted_at.is_some() {
        return Err(DbError::ChannelNotFound(channel_id));
    }

    if archived_at.is_some() || channel_type != "stream" {
        return Err(DbError::AccessDenied(
            "imports require an active stream channel".into(),
        ));
    }
    if ttl_seconds.is_some() {
        return Err(DbError::AccessDenied(
            "imports are not supported on TTL channels".into(),
        ));
    }
    Ok(visibility)
}

/// Lock a live `kind:9` message in `channel_id` `FOR SHARE` so concurrent
/// soft-deletes (`UPDATE events SET deleted_at = ...`, which take
/// `FOR NO KEY UPDATE`) and user-deletion content batches (`FOR UPDATE`)
/// serialize cleanly against reply attachment.
async fn lock_live_import_parent(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    event_id: &[u8],
    created_at: DateTime<Utc>,
) -> Result<bool> {
    let exists = sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM events \
         WHERE community_id = $1 \
           AND id = $2 \
           AND created_at = $3 \
           AND channel_id = $4 \
           AND kind = 9 \
           AND deleted_at IS NULL \
         FOR SHARE",
    )
    .bind(tx.community().as_uuid())
    .bind(event_id)
    .bind(created_at)
    .bind(channel_id)
    .persistent(false)
    .fetch_optional(tx.conn())
    .await?
    .is_some();
    Ok(exists)
}

/// Insert a bounded batch of relay-signed historical events, thread metadata,
/// and `channel_import_event_map` rows inside an already-admitted, locked
/// channel write transaction.
///
/// Enforces [`crate::replica_fence::guard_event_created_at_floor_for_channel_import`],
/// re-locks reply parents `FOR KEY SHARE` against concurrent deletion, and calls
/// [`crate::store::event_follow_up::after_admitted_import_insert`] to enqueue
/// search indexing while skipping push wakes, live fan-out, and mention writes.
async fn insert_imported_events_batch_tx(
    tx: &mut CommunityTx,
    job_id: Uuid,
    channel_id: Uuid,
    db_now: DateTime<Utc>,
    items: &[PreparedImportItem],
    media_publication_hashes: &[String],
) -> Result<(usize, usize)> {
    if items.is_empty() {
        return Ok((0, 0));
    }
    if items.len() > MAX_IMPORT_BATCH_SIZE {
        return Err(DbError::InvalidData(format!(
            "import batch size {} exceeds maximum {}",
            items.len(),
            MAX_IMPORT_BATCH_SIZE
        )));
    }

    let community_id = tx.community();
    crate::replica_fence::guard_event_created_at_floor_for_channel_import(tx, channel_id, job_id)
        .await?;

    // Reject duplicate source_message_ids across batches atomically before inserting any event.
    let batch_source_ids: Vec<&str> = items.iter().map(|i| i.source_message_id.as_str()).collect();
    let existing_source_id: Option<String> = sqlx::query_scalar(
        "SELECT source_message_id \
         FROM channel_import_event_map \
         WHERE community_id = $1 \
           AND job_id = $2 \
           AND source_message_id = ANY($3) \
         LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(job_id)
    .bind(&batch_source_ids)
    .fetch_optional(tx.conn())
    .await?;
    if let Some(dup) = existing_source_id {
        return Err(DbError::InvalidData(format!(
            "source_message_id '{dup}' already committed in this import session"
        )));
    }

    let max_future_ts = db_now + chrono::Duration::seconds(IMPORT_MAX_FUTURE_SECS);
    let mut newly_inserted = 0usize;
    let mut thread_replies = 0usize;

    for item in items {
        let event = &item.event;
        let kind_u16 = event.kind.as_u16();
        let kind_i32 = i32::from(kind_u16);
        if kind_u16 != buzz_core::kind::KIND_STREAM_MESSAGE as u16 {
            return Err(DbError::InvalidData(format!(
                "imported channel event must be kind 9, got kind {kind_u16}"
            )));
        }

        let id_bytes = event.id.as_bytes();
        let pubkey_bytes = event.pubkey.to_bytes();
        let sig_bytes = event.sig.serialize();
        let tags_json = serde_json::to_value(&event.tags)?;
        let created_at_secs = event.created_at.as_secs() as i64;
        let created_at = DateTime::from_timestamp(created_at_secs, 0)
            .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
        if created_at > max_future_ts {
            return Err(DbError::InvalidData(
                "imported event created_at exceeds maximum future skew".into(),
            ));
        }
        let received_at = Utc::now();
        let d_tag = extract_d_tag(event);
        let not_before = extract_not_before(event);

        // Lock live reply parent (and distinct root) FOR SHARE BEFORE inserting
        // the child event so soft-deletes (FOR NO KEY UPDATE) and user-deletion
        // batches (parent -> child FOR UPDATE) serialize without deadlocks or
        // tombstone attachments.
        if let Some(ref meta_owned) = item.thread_meta {
            if let (Some(parent), Some(parent_created)) = (
                meta_owned.parent_event_id.as_deref(),
                meta_owned.parent_event_created_at,
            ) {
                let exists =
                    lock_live_import_parent(tx, channel_id, parent, parent_created).await?;
                if !exists {
                    return Err(DbError::InvalidData(
                        "reply parent missing or deleted before persistence".into(),
                    ));
                }
                if let (Some(root), Some(root_created)) = (
                    meta_owned.root_event_id.as_deref(),
                    meta_owned.root_event_created_at,
                ) {
                    if root != parent {
                        let root_exists =
                            lock_live_import_parent(tx, channel_id, root, root_created).await?;
                        if !root_exists {
                            return Err(DbError::InvalidData(
                                "thread root missing or deleted before persistence".into(),
                            ));
                        }
                    }
                }
            }
        }

        crate::channel_members::guard_channel_roster_event(
            tx,
            kind_i32,
            Some(channel_id),
            &tags_json,
        )
        .await?;

        let result = sqlx::query(
            r#"
            INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag, not_before)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(id_bytes.as_slice())
        .bind(pubkey_bytes.as_slice())
        .bind(created_at)
        .bind(kind_i32)
        .bind(&tags_json)
        .bind(&event.content)
        .bind(sig_bytes.as_slice())
        .bind(received_at)
        .bind(crate::channel_to_db(Some(channel_id)))
        .bind(d_tag.as_deref())
        .bind(not_before)
        .execute(tx.conn())
        .await?;

        // Enforce immutable source-message mapping atomically via PK uniqueness.
        sqlx::query(
            "INSERT INTO channel_import_event_map \
                 (community_id, job_id, source_message_id, event_id, event_created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(&item.source_message_id)
        .bind(id_bytes.as_slice())
        .bind(created_at)
        .execute(tx.conn())
        .await?;

        if result.rows_affected() == 0 {
            continue;
        }
        newly_inserted += 1;

        crate::store::event_follow_up::after_admitted_import_insert(
            tx,
            id_bytes.as_slice(),
            created_at,
            kind_i32,
            Some(channel_id),
        )
        .await?;

        if let Some(ref meta_owned) = item.thread_meta {
            thread_replies += 1;
            let meta = ThreadMetadataParams {
                event_id: id_bytes.as_slice(),
                event_created_at: created_at,
                channel_id,
                parent_event_id: meta_owned.parent_event_id.as_deref(),
                parent_event_created_at: meta_owned.parent_event_created_at,
                root_event_id: meta_owned.root_event_id.as_deref(),
                root_event_created_at: meta_owned.root_event_created_at,
                depth: meta_owned.depth,
                broadcast: meta_owned.broadcast,
            };

            let tm_result = sqlx::query(
                r#"
                INSERT INTO thread_metadata
                    (community_id, event_created_at, event_id, channel_id,
                     parent_event_id, parent_event_created_at,
                     root_event_id, root_event_created_at,
                     depth, broadcast)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(community_id.as_uuid())
            .bind(meta.event_created_at)
            .bind(meta.event_id)
            .bind(meta.channel_id)
            .bind(meta.parent_event_id)
            .bind(meta.parent_event_created_at)
            .bind(meta.root_event_id)
            .bind(meta.root_event_created_at)
            .bind(meta.depth)
            .bind(meta.broadcast)
            .execute(tx.conn())
            .await?;

            if tm_result.rows_affected() > 0 {
                if let Some(pid) = meta.parent_event_id {
                    let parent_ts = meta
                        .parent_event_created_at
                        .unwrap_or(meta.event_created_at);
                    sqlx::query(
                        r#"
                        INSERT INTO thread_metadata
                            (community_id, event_created_at, event_id, channel_id,
                             parent_event_id, parent_event_created_at,
                             root_event_id, root_event_created_at,
                             depth, broadcast)
                        VALUES ($1, $2, $3, $4, NULL, NULL, NULL, NULL, 0, false)
                        ON CONFLICT DO NOTHING
                        "#,
                    )
                    .bind(community_id.as_uuid())
                    .bind(parent_ts)
                    .bind(pid)
                    .bind(meta.channel_id)
                    .execute(tx.conn())
                    .await?;

                    if let Some(root_id) = meta.root_event_id {
                        if root_id != pid {
                            let root_ts =
                                meta.root_event_created_at.unwrap_or(meta.event_created_at);
                            sqlx::query(
                                r#"
                                INSERT INTO thread_metadata
                                    (community_id, event_created_at, event_id, channel_id,
                                     parent_event_id, parent_event_created_at,
                                     root_event_id, root_event_created_at,
                                     depth, broadcast)
                                VALUES ($1, $2, $3, $4, NULL, NULL, NULL, NULL, 0, false)
                                ON CONFLICT DO NOTHING
                                "#,
                            )
                            .bind(community_id.as_uuid())
                            .bind(root_ts)
                            .bind(root_id)
                            .bind(meta.channel_id)
                            .execute(tx.conn())
                            .await?;
                        }
                    }

                    // Preserve historical reply timestamp instead of stamping NOW().
                    sqlx::query(
                        r#"
                        UPDATE thread_metadata
                        SET reply_count = reply_count + 1,
                            last_reply_at = GREATEST(COALESCE(last_reply_at, $3), $3)
                        WHERE community_id = $1 AND event_id = $2
                        "#,
                    )
                    .bind(community_id.as_uuid())
                    .bind(pid)
                    .bind(meta.event_created_at)
                    .execute(tx.conn())
                    .await?;

                    if let Some(root_id) = meta.root_event_id {
                        sqlx::query(
                            r#"
                            UPDATE thread_metadata
                            SET descendant_count = descendant_count + 1
                            WHERE community_id = $1 AND event_id = $2
                            "#,
                        )
                        .bind(community_id.as_uuid())
                        .bind(root_id)
                        .execute(tx.conn())
                        .await?;
                    }
                }
            }
        }
    }

    if !media_publication_hashes.is_empty() {
        crate::media::record_media_publications_in_transaction(tx, media_publication_hashes)
            .await?;
    }

    Ok((newly_inserted, thread_replies))
}

impl Db {
    /// Step 2 of post-commit warm-up anchoring: strictly after the session's
    /// `warming_up` state has committed in step 1, stamp `warm_until` relative
    /// to the database clock so even an arbitrarily slow step-1 commit cannot
    /// shorten the `IMPORT_WARMUP_SECS` barrier below `MAX_ACCEPTED_PROOF_AGE`.
    async fn anchor_post_commit_warmup(
        &self,
        community_id: CommunityId,
        channel_id: Uuid,
        job_id: Uuid,
    ) -> Result<ChannelImportSession> {
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, channel_id))
            .await?;
        let row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET warm_until = clock_timestamp() + make_interval(secs => $3::double precision), \
                 session_expires_at = clock_timestamp() + make_interval(secs => $4::double precision), \
                 updated_at = clock_timestamp() \
             WHERE community_id = $1 AND id = $2 AND status = 'warming_up' \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(IMPORT_WARMUP_SECS as f64)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .fetch_one(tx.conn())
        .await?;
        let session = row_to_session(&row)?;
        tx.commit().await?;
        Ok(session)
    }

    /// Start a new channel import session or resume an existing open session
    /// for an active permanent `stream` channel.
    ///
    /// - Enforces serialized NIP-FI disconnect/grant checks, transactional
    ///   community moderation under the shared admission lock, channel
    ///   membership locking, active permanent `stream` validation, and
    ///   `owner`/`admin` role (unless `allow_operator_override`).
    /// - When creating a session or resuming one that expired (or is within
    ///   [`IMPORT_RESUME_REWARM_BUFFER_SECS`] of expiry), publishes
    ///   `status = 'warming_up'` with a fail-closed placeholder in tx 1 and
    ///   anchors `warm_until = clock_timestamp() + IMPORT_WARMUP_SECS` strictly
    ///   after commit in tx 2.
    /// - When starting a new session, automatically expires any abandoned idle
    ///   session on the same channel while preserving its reader grace pin.
    pub async fn start_or_resume_channel_import_session(
        &self,
        scope: Scope,
        auth: &ChannelImportAuth<'_>,
        params: StartImportSessionParams,
    ) -> Result<ChannelImportSession> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, params.channel_id))
            .await?;

        enforce_nip_fi_in_transaction(&mut tx, auth).await?;
        enforce_moderation_in_transaction(&mut tx, auth).await?;
        let channel_visibility =
            lock_and_authorize_import_channel(&mut tx, params.channel_id, auth).await?;
        if params.require_private_target && channel_visibility != "private" {
            return Err(DbError::AccessDenied(
                "import requires a private target channel".into(),
            ));
        }

        if let Some(job_id) = params.resume_job_id {
            let existing = sqlx::query(
                "SELECT community_id, id, channel_id, source_namespace, source_channel_id, \
                        source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                        warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                        total_messages, imported_messages, imported_threads, \
                        created_at, updated_at, completed_at, \
                        clock_timestamp() AS db_now \
                 FROM channel_import_jobs \
                 WHERE community_id = $1 AND id = $2 \
                 FOR UPDATE",
            )
            .bind(community_id.as_uuid())
            .bind(job_id)
            .fetch_optional(tx.conn())
            .await?;

            let Some(row) = existing else {
                return Err(DbError::NotFound(format!(
                    "import session {job_id} not found"
                )));
            };
            let db_now: DateTime<Utc> = row.try_get("db_now")?;
            let current = row_to_session(&row)?;
            if current.channel_id != params.channel_id {
                return Err(DbError::InvalidData(
                    "resume_job_id does not belong to target channel".into(),
                ));
            }
            if !auth.allow_operator_override
                && current.requester_pubkey.as_slice() != auth.requester_pubkey
            {
                return Err(DbError::AccessDenied(
                    "import session belongs to another requester".into(),
                ));
            }
            if !matches!(
                current.status,
                ImportSessionStatus::WarmingUp | ImportSessionStatus::Active
            ) {
                return Err(DbError::InvalidData(format!(
                    "cannot resume {} import session",
                    current.status.as_str()
                )));
            }
            if current.source_namespace != params.source_namespace
                || current.source_channel_id != params.source_channel_id
            {
                return Err(DbError::InvalidData(
                    "resume_job_id source_namespace/source_channel_id does not match session"
                        .into(),
                ));
            }
            let effective_require_private =
                current.require_private_target || params.require_private_target;
            if effective_require_private && channel_visibility != "private" {
                return Err(DbError::AccessDenied(
                    "import requires a private target channel".into(),
                ));
            }

            let needs_rewarm = current.session_expires_at.is_none_or(|exp| {
                exp <= db_now + chrono::Duration::seconds(IMPORT_RESUME_REWARM_BUFFER_SECS)
            });

            if needs_rewarm {
                sqlx::query(
                    "UPDATE channel_import_jobs \
                     SET status = 'warming_up', \
                         require_private_target = $5, \
                         warm_until = clock_timestamp() + make_interval(secs => $3::double precision), \
                         session_expires_at = clock_timestamp() + make_interval(secs => $4::double precision), \
                         updated_at = clock_timestamp() \
                     WHERE community_id = $1 AND id = $2",
                )
                .bind(community_id.as_uuid())
                .bind(job_id)
                .bind(IMPORT_WARMUP_PLACEHOLDER_SECS as f64)
                .bind(IMPORT_SESSION_IDLE_SECS as f64)
                .bind(effective_require_private)
                .execute(tx.conn())
                .await?;
                recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
                tx.commit().await?;
                return self
                    .anchor_post_commit_warmup(community_id, params.channel_id, job_id)
                    .await;
            }

            let updated_row = sqlx::query(
                "UPDATE channel_import_jobs \
                 SET require_private_target = $4, \
                     session_expires_at = clock_timestamp() + make_interval(secs => $3::double precision), \
                     updated_at = clock_timestamp() \
                 WHERE community_id = $1 AND id = $2 \
                 RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                           source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                           warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                           total_messages, imported_messages, imported_threads, \
                           created_at, updated_at, completed_at",
            )
            .bind(community_id.as_uuid())
            .bind(job_id)
            .bind(IMPORT_SESSION_IDLE_SECS as f64)
            .bind(effective_require_private)
            .fetch_one(tx.conn())
            .await?;

            recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
            let session = row_to_session(&updated_row)?;
            tx.commit().await?;
            return Ok(session);
        }

        // Reap any idle-expired abandoned session on this channel while preserving
        // its full reader grace pin so lagging replicas cannot lose coverage.
        sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = 'aborted', \
                 writer_pinned_until = GREATEST( \
                     COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                     session_expires_at + make_interval(secs => $3::double precision) \
                 ), \
                 session_expires_at = NULL, \
                 completed_at = clock_timestamp(), \
                 updated_at = clock_timestamp() \
             WHERE community_id = $1 \
               AND channel_id = $2 \
               AND status IN ('warming_up', 'active') \
               AND session_expires_at <= clock_timestamp()",
        )
        .bind(community_id.as_uuid())
        .bind(params.channel_id)
        .bind(IMPORT_PIN_EXPIRY_GRACE_SECS as f64)
        .execute(tx.conn())
        .await?;

        let job_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channel_import_jobs \
                 (community_id, id, channel_id, source_namespace, source_channel_id, \
                  source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                  warm_until, total_messages) \
             VALUES ( \
                 $1, $2, $3, $4, $5, $6, $7, $8, 'warming_up', \
                 clock_timestamp() + make_interval(secs => $9::double precision), \
                 clock_timestamp() + make_interval(secs => $10::double precision), \
                 $11 \
             )",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(params.channel_id)
        .bind(&params.source_namespace)
        .bind(&params.source_channel_id)
        .bind(&params.source_channel_name)
        .bind(auth.requester_pubkey.as_slice())
        .bind(params.require_private_target)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .bind(IMPORT_WARMUP_PLACEHOLDER_SECS as f64)
        .bind(params.total_messages.max(0))
        .execute(tx.conn())
        .await?;

        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
        tx.commit().await?;
        self.anchor_post_commit_warmup(community_id, params.channel_id, job_id)
            .await
    }

    /// Commit one sequential historical import batch atomically inside a single
    /// channel-admitted transaction.
    ///
    /// Resolves previously committed `parent_source_message_ids` from
    /// `channel_import_event_map` joined with `thread_metadata` and passes them
    /// to `prepare_items` so the caller can sign deterministic `kind:9` events
    /// with exact native NIP-10 ancestry tags inside the same transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_channel_import_batch<F>(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        batch_seq: i64,
        batch_digest: [u8; 32],
        parent_source_message_ids: &[String],
        prepare_items: F,
    ) -> Result<BatchCommitOutcome>
    where
        F: FnOnce(
            &ChannelImportSession,
            &HashMap<String, MappedImportEvent>,
        ) -> Result<PreparedImportBatch>,
    {
        if batch_seq <= 0 {
            return Err(DbError::InvalidData("batch_seq must be positive".into()));
        }
        let community_id = scope.community_key()?;

        // Resolve immutable target channel_id so we can open a WriteScope::Channel tx.
        let channel_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT channel_id FROM channel_import_jobs WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(channel_id) = channel_id else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };

        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, channel_id))
            .await?;

        enforce_nip_fi_in_transaction(&mut tx, auth).await?;
        enforce_moderation_in_transaction(&mut tx, auth).await?;
        let channel_visibility =
            lock_and_authorize_import_channel(&mut tx, channel_id, auth).await?;

        let row = sqlx::query(
            "SELECT community_id, id, channel_id, source_namespace, source_channel_id, \
                    source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                    warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                    total_messages, imported_messages, imported_threads, \
                    created_at, updated_at, completed_at, \
                    clock_timestamp() AS db_now \
             FROM channel_import_jobs \
             WHERE community_id = $1 AND id = $2 \
             FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(tx.conn())
        .await?;

        let Some(row) = row else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };
        let db_now: DateTime<Utc> = row.try_get("db_now")?;
        let session = row_to_session(&row)?;

        if session.require_private_target && channel_visibility != "private" {
            return Err(DbError::AccessDenied(
                "import requires a private target channel".into(),
            ));
        }

        if !auth.allow_operator_override
            && session.requester_pubkey.as_slice() != auth.requester_pubkey
        {
            return Err(DbError::AccessDenied(
                "import session belongs to another requester".into(),
            ));
        }
        if !matches!(
            session.status,
            ImportSessionStatus::WarmingUp | ImportSessionStatus::Active
        ) {
            return Ok(BatchCommitOutcome::SessionClosed {
                status: session.status,
            });
        }
        if session.session_expires_at.is_none_or(|exp| {
            exp <= db_now + chrono::Duration::seconds(IMPORT_EXPIRY_COMMIT_MARGIN_SECS)
        }) {
            return Ok(BatchCommitOutcome::SessionExpired);
        }

        // Exact retry of the most recently committed sequence returns idempotently.
        if batch_seq == session.last_batch_seq
            && session.last_batch_digest.as_deref() == Some(batch_digest.as_slice())
        {
            tx.rollback().await?;
            return Ok(BatchCommitOutcome::DuplicateAck { session });
        }
        if batch_seq != session.last_batch_seq + 1 {
            tx.rollback().await?;
            return Ok(BatchCommitOutcome::SequenceConflict {
                expected_seq: session.last_batch_seq + 1,
            });
        }

        if session.warm_until > db_now {
            let remaining = (session.warm_until - db_now).num_seconds().max(0) as u64 + 1;
            tx.rollback().await?;
            return Ok(BatchCommitOutcome::WarmingUp {
                warm_until: session.warm_until,
                retry_after_secs: remaining,
            });
        }

        // Load previously committed parent mappings joined with thread ancestry.
        let mut parent_map: HashMap<String, MappedImportEvent> = HashMap::new();
        if !parent_source_message_ids.is_empty() {
            let mapped_rows = sqlx::query(
                "SELECT m.source_message_id, m.event_id, m.event_created_at, \
                        tm.root_event_id, tm.root_event_created_at, COALESCE(tm.depth, 0) AS depth \
                 FROM channel_import_event_map m \
                 LEFT JOIN thread_metadata tm \
                   ON tm.community_id = m.community_id \
                  AND tm.event_id = m.event_id \
                  AND tm.event_created_at = m.event_created_at \
                 WHERE m.community_id = $1 \
                   AND m.job_id = $2 \
                   AND m.source_message_id = ANY($3)",
            )
            .bind(community_id.as_uuid())
            .bind(job_id)
            .bind(parent_source_message_ids)
            .fetch_all(tx.conn())
            .await?;

            for mr in mapped_rows {
                let source_id: String = mr.try_get("source_message_id")?;
                let event_id_vec: Vec<u8> = mr.try_get("event_id")?;
                let event_id: [u8; 32] = event_id_vec
                    .try_into()
                    .map_err(|_| DbError::InvalidData("mapped event_id must be 32 bytes".into()))?;
                let created_at: DateTime<Utc> = mr.try_get("event_created_at")?;
                let root_event_id: Option<[u8; 32]> = mr
                    .try_get::<Option<Vec<u8>>, _>("root_event_id")?
                    .map(|v| {
                        v.try_into().map_err(|_| {
                            DbError::InvalidData("mapped root_event_id must be 32 bytes".into())
                        })
                    })
                    .transpose()?;
                let root_created_at: Option<DateTime<Utc>> = mr.try_get("root_event_created_at")?;
                let depth: i32 = mr.try_get("depth")?;
                // Lock live parent (and distinct root) FOR SHARE up front so
                // concurrent deletes serialize cleanly and already-deleted
                // parents report `is_live = false` (allowing the caller to
                // degrade orphaned replies to roots without stalling the session).
                let parent_live =
                    lock_live_import_parent(&mut tx, channel_id, &event_id, created_at).await?;
                let root_live = match (parent_live, root_event_id, root_created_at) {
                    (true, Some(root_id), Some(root_ts)) if root_id != event_id => {
                        lock_live_import_parent(&mut tx, channel_id, &root_id, root_ts).await?
                    }
                    (live, _, _) => live,
                };
                parent_map.insert(
                    source_id,
                    MappedImportEvent {
                        event_id,
                        created_at,
                        root_event_id,
                        root_created_at,
                        depth,
                        is_live: parent_live && root_live,
                    },
                );
            }
        }

        let prepared = prepare_items(&session, &parent_map)?;
        let (newly_inserted, thread_replies) = insert_imported_events_batch_tx(
            &mut tx,
            job_id,
            channel_id,
            db_now,
            &prepared.items,
            &prepared.media_publication_hashes,
        )
        .await?;
        let inserted_delta = i32::try_from(newly_inserted).unwrap_or(i32::MAX);
        let threads_delta = i32::try_from(thread_replies).unwrap_or(i32::MAX);

        // Re-verify both the replica-fence expiry margin and the NIP-FI authority
        // deadline after all blocking inserts, right before advancing session state.
        crate::replica_fence::guard_event_created_at_floor_for_channel_import(
            &mut tx, channel_id, job_id,
        )
        .await?;
        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;

        let updated_row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = 'active', \
                 last_batch_seq = $3, \
                 last_batch_digest = $4, \
                 imported_messages = imported_messages + $5, \
                 imported_threads = imported_threads + $6, \
                 session_expires_at = clock_timestamp() + make_interval(secs => $7::double precision), \
                 writer_pinned_until = clock_timestamp() + make_interval(secs => $8::double precision), \
                 updated_at = clock_timestamp() \
             WHERE community_id = $1 AND id = $2 \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(batch_seq)
        .bind(batch_digest.as_slice())
        .bind(inserted_delta)
        .bind(threads_delta)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .bind(IMPORT_POST_COMMIT_PIN_SECS as f64)
        .fetch_one(tx.conn())
        .await?;

        let updated = row_to_session(&updated_row)?;
        tx.commit().await?;
        Ok(BatchCommitOutcome::Committed {
            session: updated,
            newly_inserted,
        })
    }

    /// Finish an import session cleanly (`completed` or `aborted`), holding the
    /// post-commit replica writer pin for [`IMPORT_POST_COMMIT_PIN_SECS`].
    /// Idempotent when called on a session already in `target_status`.
    pub async fn finish_channel_import_session(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        target_status: ImportSessionStatus,
    ) -> Result<ChannelImportSession> {
        if !matches!(
            target_status,
            ImportSessionStatus::Completed | ImportSessionStatus::Aborted
        ) {
            return Err(DbError::InvalidData(
                "finish target status must be completed or aborted".into(),
            ));
        }
        let community_id = scope.community_key()?;
        let channel_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT channel_id FROM channel_import_jobs WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(channel_id) = channel_id else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };

        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, channel_id))
            .await?;

        enforce_nip_fi_in_transaction(&mut tx, auth).await?;
        enforce_moderation_in_transaction(&mut tx, auth).await?;
        let _channel_visibility =
            lock_and_authorize_import_channel(&mut tx, channel_id, auth).await?;

        let existing = sqlx::query(
            "SELECT community_id, id, channel_id, source_namespace, source_channel_id, \
                    source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                    warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                    total_messages, imported_messages, imported_threads, \
                    created_at, updated_at, completed_at \
             FROM channel_import_jobs \
             WHERE community_id = $1 AND id = $2 \
             FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(tx.conn())
        .await?;

        let Some(row) = existing else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };
        let current = row_to_session(&row)?;
        if !auth.allow_operator_override
            && current.requester_pubkey.as_slice() != auth.requester_pubkey
        {
            return Err(DbError::AccessDenied(
                "import session belongs to another requester".into(),
            ));
        }
        if current.status == target_status {
            tx.rollback().await?;
            return Ok(current);
        }
        if !matches!(
            current.status,
            ImportSessionStatus::WarmingUp | ImportSessionStatus::Active
        ) {
            return Err(DbError::InvalidData(format!(
                "cannot transition {} import session to {}",
                current.status.as_str(),
                target_status.as_str()
            )));
        }

        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;

        let updated_row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = $3, \
                 session_expires_at = NULL, \
                 completed_at = clock_timestamp(), \
                 updated_at = clock_timestamp(), \
                 writer_pinned_until = GREATEST( \
                     COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                     clock_timestamp() + make_interval(secs => $4::double precision) \
                 ) \
             WHERE community_id = $1 AND id = $2 \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(target_status.as_str())
        .bind(IMPORT_POST_COMMIT_PIN_SECS as f64)
        .fetch_one(tx.conn())
        .await?;

        let session = row_to_session(&updated_row)?;
        tx.commit().await?;
        Ok(session)
    }

    /// Fetch one channel import session by ID within a community, only when
    /// `reader_pubkey` currently has fresh primary-DB read access to its target
    /// channel (no membership cache staleness).
    pub async fn get_channel_import_session_for_reader(
        &self,
        scope: Scope,
        job_id: Uuid,
        reader_pubkey: &[u8],
    ) -> Result<Option<ChannelImportSession>> {
        let community_id = scope.community_key()?;
        let row = sqlx::query(
            "SELECT j.community_id, j.id, j.channel_id, j.source_namespace, j.source_channel_id, \
                    j.source_channel_name, j.requester_pubkey, j.require_private_target, j.status, \
                    j.session_expires_at, j.warm_until, j.writer_pinned_until, j.last_batch_seq, \
                    j.last_batch_digest, j.total_messages, j.imported_messages, j.imported_threads, \
                    j.created_at, j.updated_at, j.completed_at \
             FROM channel_import_jobs j \
             JOIN channels c \
               ON c.community_id = j.community_id \
              AND c.id = j.channel_id \
             WHERE j.community_id = $1 \
               AND j.id = $2 \
               AND c.deleted_at IS NULL \
               AND ( \
                   (c.visibility = 'open' AND NOT c.unlisted) \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.community_id = c.community_id \
                         AND cm.channel_id = c.id \
                         AND cm.pubkey = $3 \
                         AND cm.removed_at IS NULL \
                         AND cm.role::text <> 'writer' \
                   ) \
               )",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(reader_pubkey)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_session).transpose()
    }

    /// List recent channel import sessions for a community that `reader_pubkey`
    /// currently has fresh primary-DB read access to, newest first.
    pub async fn list_channel_import_sessions_for_reader(
        &self,
        scope: Scope,
        reader_pubkey: &[u8],
    ) -> Result<Vec<ChannelImportSession>> {
        let community_id = scope.community_key()?;
        let rows = sqlx::query(
            "SELECT j.community_id, j.id, j.channel_id, j.source_namespace, j.source_channel_id, \
                    j.source_channel_name, j.requester_pubkey, j.require_private_target, j.status, \
                    j.session_expires_at, j.warm_until, j.writer_pinned_until, j.last_batch_seq, \
                    j.last_batch_digest, j.total_messages, j.imported_messages, j.imported_threads, \
                    j.created_at, j.updated_at, j.completed_at \
             FROM channel_import_jobs j \
             JOIN channels c \
               ON c.community_id = j.community_id \
              AND c.id = j.channel_id \
             WHERE j.community_id = $1 \
               AND c.deleted_at IS NULL \
               AND ( \
                   (c.visibility = 'open' AND NOT c.unlisted) \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.community_id = c.community_id \
                         AND cm.channel_id = c.id \
                         AND cm.pubkey = $2 \
                         AND cm.removed_at IS NULL \
                         AND cm.role::text <> 'writer' \
                   ) \
               ) \
             ORDER BY j.created_at DESC, j.id DESC LIMIT 500",
        )
        .bind(community_id.as_uuid())
        .bind(reader_pubkey)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_session).collect()
    }

    /// Find the earliest non-deleted `kind:9` message timestamp (`created_at`,
    /// Unix seconds) currently stored in `channel_id`.
    pub async fn earliest_channel_message_ts(
        &self,
        scope: Scope,
        channel_id: Uuid,
    ) -> Result<Option<i64>> {
        let community_id = scope.community_key()?;
        let ts: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT MIN(created_at) \
             FROM events \
             WHERE community_id = $1 \
               AND channel_id = $2 \
               AND kind = 9 \
               AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(ts.map(|dt| dt.timestamp()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_round_trip() {
        for status in [
            ImportSessionStatus::WarmingUp,
            ImportSessionStatus::Active,
            ImportSessionStatus::Completed,
            ImportSessionStatus::Aborted,
        ] {
            assert_eq!(ImportSessionStatus::parse(status.as_str()).unwrap(), status);
        }
        assert!(ImportSessionStatus::parse("running").is_err());
    }

    #[test]
    fn warmup_pin_and_idle_invariants_hold() {
        let staleness_secs = crate::replica_fence::FENCE_STALENESS.as_secs() as i64;
        let max_proof_age_secs = crate::replica_fence::MAX_ACCEPTED_PROOF_AGE.as_secs() as i64;
        assert!(max_proof_age_secs > staleness_secs);
        assert!(IMPORT_WARMUP_SECS > max_proof_age_secs);
        assert!(IMPORT_POST_COMMIT_PIN_SECS > max_proof_age_secs);
        assert!(IMPORT_PIN_EXPIRY_GRACE_SECS > max_proof_age_secs);
        let idle_secs = std::hint::black_box(IMPORT_SESSION_IDLE_SECS);
        assert!(idle_secs > IMPORT_WARMUP_SECS);
    }
}

#[cfg(test)]
mod postgres_tests;
