//! Source-agnostic per-channel historical import sessions and batched event writes.
//!
//! Historical imports stream bounded batches of messages into an existing active
//! `stream` channel inside community-admitted, channel-scoped transactions.
//! Because imported events carry historical `created_at` timestamps older than
//! the replica freshness floor (`CREATED_AT_FLOOR_SECS`), each session arms a
//! [`IMPORT_WARMUP_SECS`] warm-up barrier (strictly exceeding
//! [`crate::replica_fence::FENCE_STALENESS`] plus probe latency) before
//! accepting its first batch, and the writer probe in
//! [`crate::runtime::replica_fence`] collects active and recently-ended
//! `channel_import_jobs` pins on the writer clock so covered replica reads stay
//! sound with zero extra per-read queries.

use std::collections::{BTreeMap, HashMap, HashSet};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::Row;
use uuid::Uuid;

use crate::event::{extract_d_tag, extract_not_before};
use crate::store::nip_fi_disconnect::lock_nip_fi_targets_shared;
use crate::store::scheduled_send::{self, NipFiAdmissionContext};
use crate::{CommunityTx, Db, DbError, NipFiDisconnectMode, Result, Scope, WriteScope};

/// Minimum seconds an active import session must be visible before accepting
/// historical rows older than [`crate::replica_fence::CREATED_AT_FLOOR_SECS`].
/// Strictly exceeds [`crate::replica_fence::FENCE_STALENESS`] (30 s) so every
/// live pod's writer probe has observed the session and pinned covered reads
/// for `channel_id` to the writer before the first backdated row can commit.
pub const IMPORT_WARMUP_SECS: i64 = 75;

const _: () = assert!(
    IMPORT_WARMUP_SECS as u64 > crate::runtime::replica_fence::FENCE_STALENESS.as_secs() + 15,
    "IMPORT_WARMUP_SECS must strictly exceed FENCE_STALENESS plus probe latency margin"
);

/// Retention window (seconds) during which a terminal import job stays visible
/// to the writer probe's pin index so lagging replica sessions holding older
/// retained heartbeat tokens stay pinned until they observe a post-completion
/// writer heartbeat. Strictly exceeds
/// [`crate::runtime::replica_fence::MAX_IMPORT_RING_PROOF_AGE`] (1500 s).
pub const IMPORT_PIN_RETENTION_SECS: i64 = 1800;

const _: () = assert!(
    IMPORT_PIN_RETENTION_SECS as u64
        > crate::runtime::replica_fence::MAX_IMPORT_RING_PROOF_AGE.as_secs(),
    "IMPORT_PIN_RETENTION_SECS must strictly exceed MAX_IMPORT_RING_PROOF_AGE"
);

/// Safety margin before `session_expires_at` inside which the writer refuses to
/// commit new batches so the pin transition stays unambiguous.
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

/// Minimum historical age (seconds) required for imported `kind:9` `created_at`
/// timestamps: the 30-day unread retention horizon
/// ([`crate::activity::HORIZON_SECONDS`]) plus a 15-minute
/// clock-skew margin. Gating recent imports keeps mobile unread catch-up (which
/// scans up to 30 days back and enforces a per-channel page limit) from
/// counting imported posts as unread or overflowing its catch-up window, and
/// strictly rejects future-dated imports.
pub const IMPORT_MIN_AGE_SECS: i64 = crate::activity::HORIZON_SECONDS + 900;

/// Idle lifetime of an open import session in seconds. If a client abandons a
/// session without completing or aborting it, resuming it re-arms the full
/// [`IMPORT_WARMUP_SECS`] post-commit warm-up before accepting more batches.
pub const IMPORT_SESSION_IDLE_SECS: i64 = 300;

const _: () = assert!(
    IMPORT_SESSION_IDLE_SECS > IMPORT_WARMUP_SECS,
    "IMPORT_SESSION_IDLE_SECS must exceed IMPORT_WARMUP_SECS"
);

/// Maximum events accepted in a single historical import batch transaction.
/// Kept at 100 so set-based `UNNEST` writes hold channel and admission locks
/// for only a few milliseconds per batch.
pub const MAX_IMPORT_BATCH_SIZE: usize = 100;

/// Maximum concurrently open (`warming_up` or `active`, non-expired) import
/// sessions permitted per community to cap aggregate writer load.
pub const MAX_OPEN_SESSIONS_PER_COMMUNITY: i64 = 4;

/// Lifecycle state of a channel import session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSessionStatus {
    /// Armed and waiting for [`IMPORT_WARMUP_SECS`] to elapse before writes.
    WarmingUp,
    /// Actively accepting sequential historical batches.
    Active,
    /// Completed normally; writer probe retains its end timestamp for lagging replicas.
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
    /// on start, resume, every batch commit, and future visibility updates.
    pub require_private_target: bool,
    /// Current lifecycle state.
    pub status: ImportSessionStatus,
    /// Idle expiry timestamp for an open session (`None` once terminal).
    pub session_expires_at: Option<DateTime<Utc>>,
    /// Earliest DB timestamp at which backdated writes are permitted.
    pub warm_until: DateTime<Utc>,
    /// Timestamp until which the writer probe retains this job in its pin table.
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
    /// Whether the caller holds the relay's Operator role (`RELAY_OPERATOR_PUBKEYS`,
    /// owner fallback, or `relay_operators`), allowing imports without a
    /// target-channel `owner`/`admin` role.
    pub allow_operator_override: bool,
    /// Optional NIP-FI admission context for serialized disconnect and virtual
    /// grant enforcement inside the write transaction.
    pub nip_fi: Option<NipFiAdmissionContext<'a>>,
    /// Active NIP-FI disconnect modes enforced by this relay pod.
    pub nip_fi_modes: &'a [NipFiDisconnectMode],
}

/// Optional transaction-scoped callback invoked immediately before committing a
/// channel-import mutation, receiving the active [`CommunityTx`] and `job_id`.
///
/// Used by the relay to append durable operator audit rows atomically with the
/// import state change so a closed channel or audit error rolls back the
/// mutation rather than dropping the audit record.
pub type ImportCommitHook<'a> = Box<
    dyn for<'tx> FnOnce(
            &'tx mut CommunityTx,
            Uuid,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<()>> + Send + 'tx>,
        > + Send
        + 'a,
>;

async fn run_commit_hook(
    on_commit: Option<ImportCommitHook<'_>>,
    tx: &mut CommunityTx,
    job_id: Uuid,
) -> Result<()> {
    if let Some(hook) = on_commit {
        hook(tx, job_id).await?;
    }
    Ok(())
}

/// Serialize community-wide open-session capacity checks and enforce
/// [`MAX_OPEN_SESSIONS_PER_COMMUNITY`] across concurrent channel starts and
/// expired-session reactivations.
async fn enforce_community_import_capacity(tx: &mut CommunityTx) -> Result<()> {
    let community_id = tx.community();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_import_capacity:{community_id}"))
        .execute(tx.conn())
        .await?;
    let open_in_community: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM channel_import_jobs \
         WHERE community_id = $1 \
           AND status IN ('warming_up', 'active') \
           AND session_expires_at > clock_timestamp()",
    )
    .bind(community_id.as_uuid())
    .fetch_one(tx.conn())
    .await?;
    if open_in_community >= MAX_OPEN_SESSIONS_PER_COMMUNITY {
        return Err(DbError::ChannelImportConflict(format!(
            "community already has {open_in_community} active import session(s) (max {MAX_OPEN_SESSIONS_PER_COMMUNITY})"
        )));
    }
    Ok(())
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
    /// Require the target Buzz channel to remain `private` for the entire session
    /// and permanently prohibit later private-to-open transitions on the channel.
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
    /// live (`deleted_at IS NULL`). `false` when a previously imported parent
    /// was deleted between batches, allowing the caller to degrade orphaned
    /// replies to top-level roots rather than stalling the import session.
    pub is_live: bool,
}

/// Pre-signed batch supplied to [`Db::commit_channel_import_batch`], built
/// outside the DB write lock so Schnorr signing never extends lock holds.
#[derive(Debug, Clone)]
pub struct PreparedImportBatch {
    /// Relay-signed events and thread metadata to persist atomically.
    pub items: Vec<PreparedImportItem>,
    /// Source message IDs intentionally skipped in this batch (e.g., previously
    /// imported replies whose parent is tombstoned) so no event is published,
    /// while recording a `(event_id = NULL, event_created_at = NULL)` marker in
    /// `channel_import_event_map` for job-wide duplicate checks and cross-batch
    /// parent resolution.
    pub skipped_source_message_ids: Vec<String>,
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

/// Outcome of [`Db::preflight_channel_import_batch`] run outside the write lock
/// before media authorization and Schnorr signing.
#[derive(Debug, Clone)]
pub enum BatchPreflightOutcome {
    /// Caller is authorized and the session is ready to sign and commit `batch_seq`.
    Ready {
        /// Current session snapshot.
        session: ChannelImportSession,
        /// Previously committed cross-batch parents with live status.
        parent_map: HashMap<String, MappedImportEvent>,
    },
    /// Exact retry of `last_batch_seq` with matching digest; return idempotently
    /// without touching media storage or signing.
    DuplicateAck {
        /// Current session row.
        session: ChannelImportSession,
    },
    /// Session warm-up barrier has not yet elapsed (`425 Too Early`).
    WarmingUp {
        /// Timestamp when writes become admissible.
        warm_until: DateTime<Utc>,
        /// Remaining whole seconds (rounded up, at least 1).
        retry_after_secs: u64,
    },
    /// Session idle timeout elapsed; caller must call start/resume to re-arm.
    SessionExpired,
    /// Batch sequence did not match `last_batch_seq + 1`.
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
    /// A reply parent or thread root was deleted concurrently between preflight
    /// and the locked commit transaction; the caller should re-preflight and
    /// re-sign once so orphaned replies degrade cleanly to roots.
    ParentStale,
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
/// uniformly to all callers, including relay operators.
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

/// Insert a bounded batch of relay-signed historical events, thread metadata,
/// and `channel_import_event_map` rows inside an already-admitted, locked
/// channel write transaction using set-based `UNNEST` statements.
///
/// Enforces [`crate::replica_fence::guard_event_created_at_floor_for_channel_import`],
/// batch-locks cross-batch reply parents `FOR SHARE` against concurrent
/// deletion (matching [`crate::reference_check::lock_event`] semantics), sets
/// `received_at = created_at` so activity rebuilds never surface historical
/// posts as newly arrived today, and calls
/// [`crate::store::event_follow_up::after_admitted_import_insert`] once per
/// batch to enqueue search indexing while skipping push wakes, live fan-out,
/// and mention writes.
async fn insert_imported_events_batch_tx(
    tx: &mut CommunityTx,
    job_id: Uuid,
    channel_id: Uuid,
    db_now: DateTime<Utc>,
    items: &[PreparedImportItem],
    skipped_source_message_ids: &[String],
    media_publication_hashes: &[String],
) -> Result<std::result::Result<(usize, usize), ()>> {
    let total_source_entries = items.len().saturating_add(skipped_source_message_ids.len());
    if total_source_entries == 0 {
        return Ok(Ok((0, 0)));
    }
    if total_source_entries > MAX_IMPORT_BATCH_SIZE {
        return Err(DbError::InvalidData(format!(
            "import batch size {total_source_entries} exceeds maximum {MAX_IMPORT_BATCH_SIZE}"
        )));
    }

    let community_id = tx.community();
    crate::replica_fence::guard_event_created_at_floor_for_channel_import(tx, channel_id, job_id)
        .await?;

    // Validate all events and skipped markers up front before executing any batch write.
    let max_created_at_ts = db_now - chrono::Duration::seconds(IMPORT_MIN_AGE_SECS);
    let mut seen_source_ids: HashSet<&str> = HashSet::with_capacity(total_source_entries);
    let mut in_batch_ids: HashSet<[u8; 32]> = HashSet::with_capacity(items.len());

    let mut map_source_ids: Vec<&str> = Vec::with_capacity(total_source_entries);
    let mut map_event_ids: Vec<Option<Vec<u8>>> = Vec::with_capacity(total_source_entries);
    let mut map_created_ats: Vec<Option<DateTime<Utc>>> = Vec::with_capacity(total_source_entries);

    let mut event_ids: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    let mut pubkeys: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    let mut created_ats: Vec<DateTime<Utc>> = Vec::with_capacity(items.len());
    let mut kinds: Vec<i32> = Vec::with_capacity(items.len());
    let mut tags_jsons: Vec<serde_json::Value> = Vec::with_capacity(items.len());
    let mut contents: Vec<String> = Vec::with_capacity(items.len());
    let mut sigs: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    let mut d_tags: Vec<Option<String>> = Vec::with_capacity(items.len());
    let mut not_befores: Vec<Option<i64>> = Vec::with_capacity(items.len());

    for item in items {
        if !seen_source_ids.insert(item.source_message_id.as_str()) {
            return Err(DbError::ChannelImportConflict(format!(
                "duplicate source_message_id '{}' within batch",
                item.source_message_id
            )));
        }
        let event = &item.event;
        let kind_u16 = event.kind.as_u16();
        let kind_i32 = i32::from(kind_u16);
        if kind_u16 != buzz_core::kind::KIND_STREAM_MESSAGE as u16 {
            return Err(DbError::InvalidData(format!(
                "imported channel event must be kind 9, got kind {kind_u16}"
            )));
        }
        if !buzz_core::attention::is_imported(event) {
            return Err(DbError::InvalidData(
                "imported channel event must carry buzz:import-source tag".into(),
            ));
        }
        let created_at_secs = event.created_at.as_secs() as i64;
        let created_at = DateTime::from_timestamp(created_at_secs, 0)
            .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
        if created_at > max_created_at_ts {
            return Err(DbError::InvalidTimestamp(created_at_secs));
        }

        let id_arr = event.id.to_bytes();
        let id_vec = id_arr.to_vec();
        in_batch_ids.insert(id_arr);
        map_source_ids.push(item.source_message_id.as_str());
        map_event_ids.push(Some(id_vec.clone()));
        map_created_ats.push(Some(created_at));

        event_ids.push(id_vec);
        pubkeys.push(event.pubkey.to_bytes().to_vec());
        created_ats.push(created_at);
        kinds.push(kind_i32);
        tags_jsons.push(serde_json::to_value(&event.tags)?);
        contents.push(event.content.clone());
        sigs.push(event.sig.serialize().to_vec());
        d_tags.push(extract_d_tag(event));
        not_befores.push(extract_not_before(event));
    }

    for skip_id in skipped_source_message_ids {
        if skip_id.is_empty() || skip_id.len() > 256 {
            return Err(DbError::InvalidData(
                "skipped source_message_id must be 1..=256 bytes".into(),
            ));
        }
        if !seen_source_ids.insert(skip_id.as_str()) {
            return Err(DbError::ChannelImportConflict(format!(
                "duplicate source_message_id '{skip_id}' within batch"
            )));
        }
        map_source_ids.push(skip_id.as_str());
        map_event_ids.push(None);
        map_created_ats.push(None);
    }

    // Reject duplicate source_message_ids across batches (both published and
    // skipped) atomically before inserting any event or map row.
    let existing_source_id: Option<String> = sqlx::query_scalar(
        "SELECT source_message_id \
         FROM channel_import_event_map \
         WHERE community_id = $1 \
           AND channel_id = $2 \
           AND job_id = $3 \
           AND source_message_id = ANY($4) \
         LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(job_id)
    .bind(&map_source_ids)
    .fetch_optional(tx.conn())
    .await?;
    if let Some(dup) = existing_source_id {
        return Err(DbError::ChannelImportConflict(format!(
            "source_message_id '{dup}' already committed in this import session"
        )));
    }

    // Collect distinct reply parents and roots referenced by this batch.
    // External (cross-batch) references must exist live (`deleted_at IS NULL`)
    // Lock ALL existing referenced parent/root rows — both external parents and
    // any in-batch parents that already exist in `events` on a re-import — in
    // one global deterministic `(created_at, id)` order `FOR SHARE` so
    // concurrent soft-deletes (`FOR NO KEY UPDATE`) and user-deletion batches
    // (`FOR UPDATE`) serialize cleanly without deadlocks or post-check deletes.
    // Value is `true` for external parents (must exist and be live) and `false`
    // for in-batch parents (may be newly inserted in this batch, or if already
    // present in `events` must have `deleted_at IS NULL`).
    let mut all_parents: BTreeMap<(DateTime<Utc>, [u8; 32]), bool> = BTreeMap::new();
    for item in items {
        let Some(ref meta) = item.thread_meta else {
            continue;
        };
        if let (Some(parent), Some(parent_ts)) = (
            meta.parent_event_id.as_deref(),
            meta.parent_event_created_at,
        ) {
            let pid: [u8; 32] = parent
                .try_into()
                .map_err(|_| DbError::InvalidData("parent_event_id must be 32 bytes".into()))?;
            let is_external = !in_batch_ids.contains(&pid);
            all_parents
                .entry((parent_ts, pid))
                .and_modify(|ext| *ext |= is_external)
                .or_insert(is_external);
        }
        if let (Some(root), Some(root_ts)) =
            (meta.root_event_id.as_deref(), meta.root_event_created_at)
        {
            let rid: [u8; 32] = root
                .try_into()
                .map_err(|_| DbError::InvalidData("root_event_id must be 32 bytes".into()))?;
            let is_external = !in_batch_ids.contains(&rid);
            all_parents
                .entry((root_ts, rid))
                .and_modify(|ext| *ext |= is_external)
                .or_insert(is_external);
        }
    }

    if !all_parents.is_empty() {
        let parent_ts: Vec<DateTime<Utc>> = all_parents.keys().map(|(ts, _)| *ts).collect();
        let parent_ids: Vec<Vec<u8>> = all_parents.keys().map(|(_, id)| id.to_vec()).collect();
        let locked_rows = sqlx::query(
            "SELECT e.id, e.deleted_at \
             FROM events e \
             JOIN UNNEST($3::timestamptz[], $4::bytea[]) AS p(created_at, id) \
               ON e.created_at = p.created_at AND e.id = p.id \
             WHERE e.community_id = $1 \
               AND e.channel_id = $2 \
               AND e.kind = 9 \
             ORDER BY e.created_at ASC, e.id ASC \
             FOR SHARE OF e",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(&parent_ts)
        .bind(&parent_ids)
        .fetch_all(tx.conn())
        .await?;

        let mut live_locked_ids: HashSet<[u8; 32]> = HashSet::with_capacity(locked_rows.len());
        for row in locked_rows {
            let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
            if deleted_at.is_some() {
                return Ok(Err(()));
            }
            let id_vec: Vec<u8> = row.try_get("id")?;
            if let Ok(arr) = <[u8; 32]>::try_from(id_vec.as_slice()) {
                live_locked_ids.insert(arr);
            }
        }
        for ((_, pid), is_external) in &all_parents {
            if *is_external && !live_locked_ids.contains(pid) {
                return Ok(Err(()));
            }
        }
    }

    // All batch events are validated kind:9 above; call roster guard once to
    // satisfy the repo's event-insert source policy with 0 DB round trips.
    let empty_tags = serde_json::Value::Array(Vec::new());
    crate::channel_members::guard_channel_roster_event(
        tx,
        buzz_core::kind::KIND_STREAM_MESSAGE as i32,
        Some(channel_id),
        &empty_tags,
    )
    .await?;

    let mut inserted_set: HashSet<[u8; 32]> = HashSet::with_capacity(items.len());
    let mut inserted_ids: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    let mut inserted_created_ats: Vec<DateTime<Utc>> = Vec::with_capacity(items.len());
    if !items.is_empty() {
        // Set `received_at = LEAST(created_at, clock_timestamp())` for historical
        // imports so activity reads never rank imported posts ahead of live
        // messages or stamp an arrival time in the future of the writer's clock.
        let inserted_rows = sqlx::query(
            r#"
            INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag, not_before)
            SELECT
                $1, u.id, u.pubkey, u.created_at, u.kind, u.tags, u.content, u.sig,
                LEAST(u.created_at, clock_timestamp()), $2, u.d_tag, u.not_before
            FROM UNNEST(
                $3::bytea[],
                $4::bytea[],
                $5::timestamptz[],
                $6::int4[],
                $7::jsonb[],
                $8::text[],
                $9::bytea[],
                $10::text[],
                $11::int8[]
            ) AS u(id, pubkey, created_at, kind, tags, content, sig, d_tag, not_before)
            ON CONFLICT DO NOTHING
            RETURNING id, created_at
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(crate::channel_to_db(Some(channel_id)))
        .bind(&event_ids)
        .bind(&pubkeys)
        .bind(&created_ats)
        .bind(&kinds)
        .bind(&tags_jsons)
        .bind(&contents)
        .bind(&sigs)
        .bind(&d_tags)
        .bind(&not_befores)
        .fetch_all(tx.conn())
        .await?;

        for row in inserted_rows {
            let id_vec: Vec<u8> = row.try_get("id")?;
            let ts: DateTime<Utc> = row.try_get("created_at")?;
            if let Ok(arr) = <[u8; 32]>::try_from(id_vec.as_slice()) {
                inserted_set.insert(arr);
            }
            inserted_ids.push(id_vec);
            inserted_created_ats.push(ts);
        }
    }

    // Persist immutable channel-scoped source-message mappings (both published
    // events and `(NULL, NULL)` skipped markers) in one statement.
    let map_res = sqlx::query(
        "INSERT INTO channel_import_event_map \
             (community_id, channel_id, job_id, source_message_id, event_id, event_created_at) \
         SELECT $1, $2, $3, u.source_message_id, u.event_id, u.event_created_at \
         FROM UNNEST($4::text[], $5::bytea[], $6::timestamptz[]) \
           AS u(source_message_id, event_id, event_created_at)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(job_id)
    .bind(&map_source_ids)
    .bind(&map_event_ids)
    .bind(&map_created_ats)
    .execute(tx.conn())
    .await;
    if let Err(err) = map_res {
        return match DbError::from(err) {
            DbError::Conflict(_) => Err(DbError::ChannelImportConflict(
                "duplicate source_message_id in import session".into(),
            )),
            other => Err(other),
        };
    }

    let newly_inserted = inserted_ids.len();
    crate::store::event_follow_up::after_admitted_import_insert(
        tx,
        &inserted_ids,
        &inserted_created_ats,
        Some(channel_id),
    )
    .await?;

    // Collect thread metadata rows ONLY for newly inserted reply events, and
    // aggregate parent `reply_count`/`last_reply_at` and root `descendant_count`
    // updates to one set-based statement each.
    let mut tm_event_ts: Vec<DateTime<Utc>> = Vec::new();
    let mut tm_event_ids: Vec<Vec<u8>> = Vec::new();
    let mut tm_parent_ids: Vec<Option<Vec<u8>>> = Vec::new();
    let mut tm_parent_ts: Vec<Option<DateTime<Utc>>> = Vec::new();
    let mut tm_root_ids: Vec<Option<Vec<u8>>> = Vec::new();
    let mut tm_root_ts: Vec<Option<DateTime<Utc>>> = Vec::new();
    let mut tm_depths: Vec<i32> = Vec::new();
    let mut tm_broadcasts: Vec<bool> = Vec::new();

    // Candidate root/parent placeholder rows (`depth = 0`) that must exist
    // before counter updates.
    let mut stub_roots: BTreeMap<[u8; 32], DateTime<Utc>> = BTreeMap::new();
    let mut reply_meta_by_id: HashMap<[u8; 32], (&ImportedThreadMeta, DateTime<Utc>)> =
        HashMap::new();

    for (idx, item) in items.iter().enumerate() {
        let Some(ref meta) = item.thread_meta else {
            continue;
        };
        let id_arr = item.event.id.to_bytes();
        if !inserted_set.contains(&id_arr) {
            continue;
        }
        let created_at = created_ats[idx];
        tm_event_ts.push(created_at);
        tm_event_ids.push(id_arr.to_vec());
        tm_parent_ids.push(meta.parent_event_id.clone());
        tm_parent_ts.push(meta.parent_event_created_at);
        tm_root_ids.push(meta.root_event_id.clone());
        tm_root_ts.push(meta.root_event_created_at);
        tm_depths.push(meta.depth);
        tm_broadcasts.push(meta.broadcast);
        reply_meta_by_id.insert(id_arr, (meta, created_at));

        if let Some(pid) = meta.parent_event_id.as_deref() {
            if let Ok(pid_arr) = <[u8; 32]>::try_from(pid) {
                stub_roots
                    .entry(pid_arr)
                    .or_insert(meta.parent_event_created_at.unwrap_or(created_at));
            }
        }
        if let Some(rid) = meta.root_event_id.as_deref() {
            if let Ok(rid_arr) = <[u8; 32]>::try_from(rid) {
                stub_roots
                    .entry(rid_arr)
                    .or_insert(meta.root_event_created_at.unwrap_or(created_at));
            }
        }
    }

    let mut thread_replies = 0usize;
    if !tm_event_ids.is_empty() {
        // 1. Insert all reply thread_metadata rows in one statement and capture
        //    only the ones newly inserted (for exact counter deltas).
        let inserted_tm_ids: Vec<Vec<u8>> = sqlx::query_scalar(
            r#"
            INSERT INTO thread_metadata (
                community_id, event_created_at, event_id, channel_id,
                parent_event_id, parent_event_created_at,
                root_event_id, root_event_created_at,
                depth, broadcast
            )
            SELECT
                $1, u.event_created_at, u.event_id, $2,
                u.parent_event_id, u.parent_event_created_at,
                u.root_event_id, u.root_event_created_at,
                u.depth, u.broadcast
            FROM UNNEST(
                $3::timestamptz[],
                $4::bytea[],
                $5::bytea[],
                $6::timestamptz[],
                $7::bytea[],
                $8::timestamptz[],
                $9::int4[],
                $10::bool[]
            ) AS u(
                event_created_at, event_id,
                parent_event_id, parent_event_created_at,
                root_event_id, root_event_created_at,
                depth, broadcast
            )
            ON CONFLICT DO NOTHING
            RETURNING event_id
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(&tm_event_ts)
        .bind(&tm_event_ids)
        .bind(&tm_parent_ids)
        .bind(&tm_parent_ts)
        .bind(&tm_root_ids)
        .bind(&tm_root_ts)
        .bind(&tm_depths)
        .bind(&tm_broadcasts)
        .fetch_all(tx.conn())
        .await?;

        thread_replies = inserted_tm_ids.len();

        // 2. Ensure parent/root summary rows exist in one statement.
        if !stub_roots.is_empty() {
            let root_ts: Vec<DateTime<Utc>> = stub_roots.values().copied().collect();
            let root_ids: Vec<Vec<u8>> = stub_roots.keys().map(|id| id.to_vec()).collect();
            sqlx::query(
                r#"
                INSERT INTO thread_metadata (
                    community_id, event_created_at, event_id, channel_id,
                    parent_event_id, parent_event_created_at,
                    root_event_id, root_event_created_at,
                    depth, broadcast
                )
                SELECT $1, u.event_created_at, u.event_id, $2, NULL, NULL, NULL, NULL, 0, false
                FROM UNNEST($3::timestamptz[], $4::bytea[]) AS u(event_created_at, event_id)
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(&root_ts)
            .bind(&root_ids)
            .execute(tx.conn())
            .await?;
        }

        // 3. Aggregate per-parent (reply_count delta, max last_reply_at) and
        //    per-root (descendant_count delta) updates — one statement each.
        let mut parent_agg: BTreeMap<[u8; 32], (i32, DateTime<Utc>)> = BTreeMap::new();
        let mut root_agg: BTreeMap<[u8; 32], i32> = BTreeMap::new();
        for id_vec in &inserted_tm_ids {
            let Ok(id_arr) = <[u8; 32]>::try_from(id_vec.as_slice()) else {
                continue;
            };
            let Some((meta, created_at)) = reply_meta_by_id.get(&id_arr) else {
                continue;
            };
            if let Some(pid) = meta.parent_event_id.as_deref() {
                if let Ok(pid_arr) = <[u8; 32]>::try_from(pid) {
                    parent_agg
                        .entry(pid_arr)
                        .and_modify(|(cnt, max_ts)| {
                            *cnt += 1;
                            if *created_at > *max_ts {
                                *max_ts = *created_at;
                            }
                        })
                        .or_insert((1, *created_at));
                }
            }
            if let Some(rid) = meta.root_event_id.as_deref() {
                if let Ok(rid_arr) = <[u8; 32]>::try_from(rid) {
                    *root_agg.entry(rid_arr).or_insert(0) += 1;
                }
            }
        }

        if !parent_agg.is_empty() {
            let p_ids: Vec<Vec<u8>> = parent_agg.keys().map(|id| id.to_vec()).collect();
            let p_counts: Vec<i32> = parent_agg.values().map(|(c, _)| *c).collect();
            let p_max_ts: Vec<DateTime<Utc>> = parent_agg.values().map(|(_, ts)| *ts).collect();
            sqlx::query(
                r#"
                UPDATE thread_metadata tm
                SET reply_count = tm.reply_count + u.delta,
                    last_reply_at = GREATEST(COALESCE(tm.last_reply_at, u.max_ts), u.max_ts)
                FROM UNNEST($2::bytea[], $3::int4[], $4::timestamptz[])
                  AS u(event_id, delta, max_ts)
                WHERE tm.community_id = $1
                  AND tm.event_id = u.event_id
                "#,
            )
            .bind(community_id.as_uuid())
            .bind(&p_ids)
            .bind(&p_counts)
            .bind(&p_max_ts)
            .execute(tx.conn())
            .await?;
        }

        if !root_agg.is_empty() {
            let r_ids: Vec<Vec<u8>> = root_agg.keys().map(|id| id.to_vec()).collect();
            let r_counts: Vec<i32> = root_agg.values().copied().collect();
            sqlx::query(
                r#"
                UPDATE thread_metadata tm
                SET descendant_count = tm.descendant_count + u.delta
                FROM UNNEST($2::bytea[], $3::int4[]) AS u(event_id, delta)
                WHERE tm.community_id = $1
                  AND tm.event_id = u.event_id
                "#,
            )
            .bind(community_id.as_uuid())
            .bind(&r_ids)
            .bind(&r_counts)
            .execute(tx.conn())
            .await?;
        }
    }

    if !media_publication_hashes.is_empty() {
        crate::media::record_media_publications_in_transaction(tx, media_publication_hashes)
            .await?;
    }

    Ok(Ok((newly_inserted, thread_replies)))
}

impl Db {
    /// Step 2 of post-commit warm-up anchoring: strictly after the session's
    /// `warming_up` state has committed in step 1, stamp `warm_until` relative
    /// to the database clock so even an arbitrarily slow step-1 commit cannot
    /// shorten the `IMPORT_WARMUP_SECS` barrier below `FENCE_STALENESS`.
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
             SET warm_until = clock_timestamp() + make_interval(secs => $4::double precision), \
                 session_expires_at = clock_timestamp() + make_interval(secs => $5::double precision), \
                 writer_pinned_until = GREATEST( \
                     COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                     clock_timestamp() + make_interval(secs => $6::double precision) \
                 ), \
                 updated_at = clock_timestamp() \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 AND status = 'warming_up' \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .bind(IMPORT_WARMUP_SECS as f64)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .bind((IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_RETENTION_SECS) as f64)
        .fetch_optional(tx.conn())
        .await?;
        let Some(row) = row else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} is no longer warming up"
            )));
        };
        let session = row_to_session(&row)?;
        tx.commit().await?;
        Ok(session)
    }

    /// Start a new channel import session or resume an existing open session
    /// for an active permanent `stream` channel.
    ///
    /// - Enforces serialized NIP-FI disconnect/grant checks, transactional
    ///   community moderation under the shared admission lock, channel
    ///   membership locking, active permanent `stream` validation,
    ///   serialized per-community open session caps (including expired-session
    ///   reactivations), and `owner`/`admin` role (unless
    ///   `allow_operator_override`).
    /// - When creating a session or resuming one that expired, has an
    ///   unanchored placeholder `warm_until`, or is within
    ///   [`IMPORT_RESUME_REWARM_BUFFER_SECS`] of expiry, publishes
    ///   `status = 'warming_up'` with a fail-closed placeholder in tx 1 and
    ///   anchors `warm_until = clock_timestamp() + IMPORT_WARMUP_SECS` strictly
    ///   after commit in tx 2.
    /// - When starting a new session, automatically expires any abandoned idle
    ///   session on the same channel while preserving its pin retention window.
    pub async fn start_or_resume_channel_import_session(
        &self,
        scope: Scope,
        auth: &ChannelImportAuth<'_>,
        params: StartImportSessionParams,
    ) -> Result<ChannelImportSession> {
        self.start_or_resume_channel_import_session_with_hook(scope, auth, params, None)
            .await
    }

    /// Variant of [`Self::start_or_resume_channel_import_session`] that runs an
    /// optional transaction-scoped commit hook (e.g. durable operator audit
    /// append) immediately before committing the state change.
    pub async fn start_or_resume_channel_import_session_with_hook(
        &self,
        scope: Scope,
        auth: &ChannelImportAuth<'_>,
        params: StartImportSessionParams,
        on_commit: Option<ImportCommitHook<'_>>,
    ) -> Result<ChannelImportSession> {
        let (community_id, scope_channel_id) = scope.channel_key()?;
        if scope_channel_id != params.channel_id {
            return Err(DbError::InvalidData(
                "scope channel_id does not match params.channel_id".into(),
            ));
        }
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
                 WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
                 FOR UPDATE",
            )
            .bind(community_id.as_uuid())
            .bind(params.channel_id)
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
                return Err(DbError::ChannelImportConflict(format!(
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

            // If this resume reactivates an expired session, it increases the
            // community's live open-session count and must pass the serialized
            // community capacity check before renewing its lease.
            let was_expired = current.session_expires_at.is_none_or(|exp| exp <= db_now);
            if was_expired {
                enforce_community_import_capacity(&mut tx).await?;
            }

            // Re-arm warm-up when the session expired, is near expiry, or was
            // left with an unanchored 1-hour placeholder from a crashed step 2.
            let unanchored_placeholder = current.status == ImportSessionStatus::WarmingUp
                && current.warm_until > db_now + chrono::Duration::seconds(IMPORT_WARMUP_SECS);
            let needs_rewarm = unanchored_placeholder
                || current.session_expires_at.is_none_or(|exp| {
                    exp <= db_now + chrono::Duration::seconds(IMPORT_RESUME_REWARM_BUFFER_SECS)
                });

            if needs_rewarm {
                sqlx::query(
                    "UPDATE channel_import_jobs \
                     SET status = 'warming_up', \
                         require_private_target = $6, \
                         warm_until = clock_timestamp() + make_interval(secs => $4::double precision), \
                         session_expires_at = clock_timestamp() + make_interval(secs => $5::double precision), \
                         writer_pinned_until = GREATEST( \
                             COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                             clock_timestamp() + make_interval(secs => $7::double precision) \
                         ), \
                         updated_at = clock_timestamp() \
                     WHERE community_id = $1 AND channel_id = $2 AND id = $3",
                )
                .bind(community_id.as_uuid())
                .bind(params.channel_id)
                .bind(job_id)
                .bind(IMPORT_WARMUP_PLACEHOLDER_SECS as f64)
                .bind(IMPORT_SESSION_IDLE_SECS as f64)
                .bind(effective_require_private)
                .bind((IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_RETENTION_SECS) as f64)
                .execute(tx.conn())
                .await?;
                run_commit_hook(on_commit, &mut tx, job_id).await?;
                recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
                tx.commit().await?;
                return self
                    .anchor_post_commit_warmup(community_id, params.channel_id, job_id)
                    .await;
            }

            let updated_row = sqlx::query(
                "UPDATE channel_import_jobs \
                 SET require_private_target = $5, \
                     session_expires_at = clock_timestamp() + make_interval(secs => $4::double precision), \
                     writer_pinned_until = GREATEST( \
                         COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                         clock_timestamp() + make_interval(secs => $6::double precision) \
                     ), \
                     updated_at = clock_timestamp() \
                 WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
                 RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                           source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                           warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                           total_messages, imported_messages, imported_threads, \
                           created_at, updated_at, completed_at",
            )
            .bind(community_id.as_uuid())
            .bind(params.channel_id)
            .bind(job_id)
            .bind(IMPORT_SESSION_IDLE_SECS as f64)
            .bind(effective_require_private)
            .bind((IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_RETENTION_SECS) as f64)
            .fetch_one(tx.conn())
            .await?;

            let session = row_to_session(&updated_row)?;
            run_commit_hook(on_commit, &mut tx, job_id).await?;
            recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
            tx.commit().await?;
            return Ok(session);
        }

        // Reap any idle-expired abandoned session on this channel while
        // preserving its pin retention window for lagging replicas.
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
        .bind(IMPORT_PIN_RETENTION_SECS as f64)
        .execute(tx.conn())
        .await?;

        // Serialize and cap concurrently open non-expired import sessions across
        // all channels in this community.
        enforce_community_import_capacity(&mut tx).await?;

        let job_id = Uuid::new_v4();
        let insert_res = sqlx::query(
            "INSERT INTO channel_import_jobs \
                 (community_id, channel_id, id, source_namespace, source_channel_id, \
                  source_channel_name, requester_pubkey, require_private_target, status, \
                  session_expires_at, warm_until, writer_pinned_until, total_messages) \
             VALUES ( \
                 $1, $2, $3, $4, $5, $6, $7, $8, 'warming_up', \
                 clock_timestamp() + make_interval(secs => $9::double precision), \
                 clock_timestamp() + make_interval(secs => $10::double precision), \
                 clock_timestamp() + make_interval(secs => $11::double precision), \
                 $12 \
             )",
        )
        .bind(community_id.as_uuid())
        .bind(params.channel_id)
        .bind(job_id)
        .bind(&params.source_namespace)
        .bind(&params.source_channel_id)
        .bind(&params.source_channel_name)
        .bind(auth.requester_pubkey.as_slice())
        .bind(params.require_private_target)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .bind(IMPORT_WARMUP_PLACEHOLDER_SECS as f64)
        .bind((IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_RETENTION_SECS) as f64)
        .bind(params.total_messages.max(0))
        .execute(tx.conn())
        .await;
        if let Err(err) = insert_res {
            return match DbError::from(err) {
                DbError::Conflict(_) => Err(DbError::ChannelImportConflict(
                    "channel already has an active import session".into(),
                )),
                other => Err(other),
            };
        }

        run_commit_hook(on_commit, &mut tx, job_id).await?;
        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
        tx.commit().await?;
        self.anchor_post_commit_warmup(community_id, params.channel_id, job_id)
            .await
    }

    /// Read-only preflight check for one import batch run OUTSIDE any write
    /// lock, BEFORE media authorization I/O or Schnorr signing.
    ///
    /// Verifies channel access/role, session ownership, status, duplicate-ack
    /// idempotency, sequence order, expiry, warm-up, and loads previously
    /// committed parent mappings (with live status) so the relay can sign
    /// events off the lock in `spawn_blocking`.
    #[allow(clippy::too_many_arguments)]
    pub async fn preflight_channel_import_batch(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        batch_seq: i64,
        batch_digest: [u8; 32],
        parent_source_message_ids: &[String],
    ) -> Result<BatchPreflightOutcome> {
        if batch_seq <= 0 {
            return Err(DbError::InvalidData("batch_seq must be positive".into()));
        }
        let (community_id, channel_id) = scope.channel_key()?;

        let mut conn = self.pool.acquire().await?;

        // Check channel existence, permanent stream invariant, visibility, and role.
        let ch_row = sqlx::query(
            "SELECT c.channel_type::text AS channel_type, \
                    c.visibility::text AS visibility, \
                    c.archived_at, c.deleted_at, c.ttl_seconds, \
                    (SELECT cm.role::text FROM channel_members cm \
                     WHERE cm.community_id = c.community_id \
                       AND cm.channel_id = c.id \
                       AND cm.pubkey = $3 \
                       AND cm.removed_at IS NULL \
                       AND cm.role::text <> 'writer' \
                     LIMIT 1) AS caller_role \
             FROM channels c \
             WHERE c.community_id = $1 AND c.id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(auth.requester_pubkey.as_slice())
        .fetch_optional(&mut *conn)
        .await?;

        let Some(ch_row) = ch_row else {
            return if auth.allow_operator_override {
                Err(DbError::ChannelNotFound(channel_id))
            } else {
                Err(DbError::AccessDenied(
                    "channel not accessible for import".into(),
                ))
            };
        };
        let channel_type: String = ch_row.try_get("channel_type")?;
        let visibility: String = ch_row.try_get("visibility")?;
        let archived_at: Option<DateTime<Utc>> = ch_row.try_get("archived_at")?;
        let deleted_at: Option<DateTime<Utc>> = ch_row.try_get("deleted_at")?;
        let ttl_seconds: Option<i32> = ch_row.try_get("ttl_seconds")?;
        let caller_role: Option<String> = ch_row.try_get("caller_role")?;

        if !auth.allow_operator_override {
            if deleted_at.is_some() || !matches!(caller_role.as_deref(), Some("owner" | "admin")) {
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

        let row = sqlx::query(
            "SELECT community_id, id, channel_id, source_namespace, source_channel_id, \
                    source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                    warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                    total_messages, imported_messages, imported_threads, \
                    created_at, updated_at, completed_at, \
                    clock_timestamp() AS db_now \
             FROM channel_import_jobs \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .fetch_optional(&mut *conn)
        .await?;

        let Some(row) = row else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };
        let db_now: DateTime<Utc> = row.try_get("db_now")?;
        let session = row_to_session(&row)?;

        if session.require_private_target && visibility != "private" {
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
            return Ok(BatchPreflightOutcome::SessionClosed {
                status: session.status,
            });
        }
        if session.session_expires_at.is_none_or(|exp| {
            exp <= db_now + chrono::Duration::seconds(IMPORT_EXPIRY_COMMIT_MARGIN_SECS)
        }) {
            return Ok(BatchPreflightOutcome::SessionExpired);
        }
        if batch_seq == session.last_batch_seq
            && session.last_batch_digest.as_deref() == Some(batch_digest.as_slice())
        {
            return Ok(BatchPreflightOutcome::DuplicateAck { session });
        }
        if batch_seq != session.last_batch_seq + 1 {
            return Ok(BatchPreflightOutcome::SequenceConflict {
                expected_seq: session.last_batch_seq + 1,
            });
        }
        if session.warm_until > db_now {
            let remaining = (session.warm_until - db_now).num_seconds().max(0) as u64 + 1;
            return Ok(BatchPreflightOutcome::WarmingUp {
                warm_until: session.warm_until,
                retry_after_secs: remaining,
            });
        }

        let mut parent_map: HashMap<String, MappedImportEvent> = HashMap::new();
        if !parent_source_message_ids.is_empty() {
            let mapped_rows = sqlx::query(
                "SELECT m.source_message_id, m.event_id, m.event_created_at, \
                        tm.root_event_id, tm.root_event_created_at, COALESCE(tm.depth, 0) AS depth, \
                        (pe.id IS NOT NULL AND pe.deleted_at IS NULL \
                         AND (tm.root_event_id IS NULL OR (re.id IS NOT NULL AND re.deleted_at IS NULL))) AS is_live \
                 FROM channel_import_event_map m \
                 LEFT JOIN thread_metadata tm \
                   ON tm.community_id = m.community_id \
                  AND tm.event_id = m.event_id \
                  AND tm.event_created_at = m.event_created_at \
                 LEFT JOIN events pe \
                   ON pe.community_id = m.community_id \
                  AND pe.created_at = m.event_created_at \
                  AND pe.id = m.event_id \
                  AND pe.channel_id = m.channel_id \
                  AND pe.kind = 9 \
                 LEFT JOIN events re \
                   ON re.community_id = m.community_id \
                  AND re.created_at = tm.root_event_created_at \
                  AND re.id = tm.root_event_id \
                  AND re.channel_id = m.channel_id \
                  AND re.kind = 9 \
                 WHERE m.community_id = $1 \
                   AND m.channel_id = $2 \
                   AND m.job_id = $3 \
                   AND m.source_message_id = ANY($4)",
            )
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(job_id)
            .bind(parent_source_message_ids)
            .fetch_all(&mut *conn)
            .await?;

            for mr in mapped_rows {
                let source_id: String = mr.try_get("source_message_id")?;
                let raw_event_id: Option<Vec<u8>> = mr.try_get("event_id")?;
                let raw_created_at: Option<DateTime<Utc>> = mr.try_get("event_created_at")?;
                let Some((id_vec, created_at)) = raw_event_id.zip(raw_created_at) else {
                    // Explicitly skipped source message from an earlier batch
                    // of this session (published no event); expose as non-live
                    // so cross-batch children can skip or degrade cleanly.
                    parent_map.insert(
                        source_id,
                        MappedImportEvent {
                            event_id: [0u8; 32],
                            created_at: db_now,
                            root_event_id: None,
                            root_created_at: None,
                            depth: 0,
                            is_live: false,
                        },
                    );
                    continue;
                };
                let event_id: [u8; 32] = id_vec
                    .try_into()
                    .map_err(|_| DbError::InvalidData("mapped event_id must be 32 bytes".into()))?;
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
                let is_live: bool = mr.try_get("is_live")?;
                parent_map.insert(
                    source_id,
                    MappedImportEvent {
                        event_id,
                        created_at,
                        root_event_id,
                        root_created_at,
                        depth,
                        is_live,
                    },
                );
            }
        }

        Ok(BatchPreflightOutcome::Ready {
            session,
            parent_map,
        })
    }

    /// Return the subset of `event_ids` that already exist in `channel_id` as
    /// soft-deleted tombstones (`deleted_at IS NOT NULL`).
    ///
    /// Called before signing reply events whose parent is a deterministic root
    /// in the same batch so re-importing a previously soft-deleted root
    /// degrades its children cleanly to top-level roots instead of rolling back.
    pub async fn lookup_tombstoned_event_ids(
        &self,
        scope: Scope,
        event_ids: &[[u8; 32]],
    ) -> Result<HashSet<[u8; 32]>> {
        if event_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let (community_id, channel_id) = scope.channel_key()?;
        let id_vecs: Vec<Vec<u8>> = event_ids.iter().map(|id| id.to_vec()).collect();
        let rows: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT id FROM events \
             WHERE community_id = $1 \
               AND channel_id = $2 \
               AND id = ANY($3) \
               AND deleted_at IS NOT NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(&id_vecs)
        .fetch_all(&self.pool)
        .await?;
        let mut out = HashSet::with_capacity(rows.len());
        for id_vec in rows {
            if let Ok(arr) = <[u8; 32]>::try_from(id_vec.as_slice()) {
                out.insert(arr);
            }
        }
        Ok(out)
    }

    /// Return the subset of `source_message_ids` that were already imported
    /// into this `(community_id, channel_id)` from `(source_namespace,
    /// source_channel_id)` in any session (prior or current).
    ///
    /// Used before promoting an orphan reply whose parent is tombstoned so a
    /// previously imported reply (whether subsequently soft-deleted or still
    /// live) is never re-signed without its `e` tag and republished or
    /// duplicated under a new event ID.
    pub async fn lookup_prior_source_message_ids(
        &self,
        scope: Scope,
        source_namespace: &str,
        source_channel_id: &str,
        source_message_ids: &[String],
    ) -> Result<HashSet<String>> {
        if source_message_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let (community_id, channel_id) = scope.channel_key()?;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT m.source_message_id \
             FROM channel_import_event_map m \
             JOIN channel_import_jobs j \
               ON j.community_id = m.community_id \
              AND j.channel_id = m.channel_id \
              AND j.id = m.job_id \
             WHERE m.community_id = $1 \
               AND m.channel_id = $2 \
               AND m.source_message_id = ANY($3) \
               AND m.event_id IS NOT NULL \
               AND j.source_namespace = $4 \
               AND j.source_channel_id = $5",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(source_message_ids)
        .bind(source_namespace)
        .bind(source_channel_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Commit one sequential pre-signed historical import batch atomically
    /// inside a single channel-admitted transaction.
    ///
    /// All Schnorr signing runs outside this method before acquiring DB locks;
    /// this transaction re-verifies NIP-FI, moderation, channel authority,
    /// `require_private_target`, session state, and parent liveness `FOR SHARE`
    /// before executing set-based `UNNEST` writes.
    pub async fn commit_channel_import_batch(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        batch_seq: i64,
        batch_digest: [u8; 32],
        prepared: PreparedImportBatch,
    ) -> Result<BatchCommitOutcome> {
        self.commit_channel_import_batch_with_hook(
            scope,
            job_id,
            auth,
            batch_seq,
            batch_digest,
            prepared,
            None,
        )
        .await
    }

    /// Variant of [`Self::commit_channel_import_batch`] that runs an optional
    /// transaction-scoped commit hook immediately before committing new batch
    /// writes (not called on idempotent duplicate acks).
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_channel_import_batch_with_hook(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        batch_seq: i64,
        batch_digest: [u8; 32],
        prepared: PreparedImportBatch,
        on_commit: Option<ImportCommitHook<'_>>,
    ) -> Result<BatchCommitOutcome> {
        if batch_seq <= 0 {
            return Err(DbError::InvalidData("batch_seq must be positive".into()));
        }
        let (community_id, channel_id) = scope.channel_key()?;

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
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
             FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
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

        let (newly_inserted, thread_replies) = match insert_imported_events_batch_tx(
            &mut tx,
            job_id,
            channel_id,
            db_now,
            &prepared.items,
            &prepared.skipped_source_message_ids,
            &prepared.media_publication_hashes,
        )
        .await?
        {
            Ok(counts) => counts,
            Err(()) => {
                tx.rollback().await?;
                return Ok(BatchCommitOutcome::ParentStale);
            }
        };
        let inserted_delta = i32::try_from(newly_inserted).unwrap_or(i32::MAX);
        let threads_delta = i32::try_from(thread_replies).unwrap_or(i32::MAX);

        // Re-verify the replica-fence expiry margin after all blocking inserts,
        // right before advancing session state.
        crate::replica_fence::guard_event_created_at_floor_for_channel_import(
            &mut tx, channel_id, job_id,
        )
        .await?;

        let updated_row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = 'active', \
                 last_batch_seq = $4, \
                 last_batch_digest = $5, \
                 imported_messages = imported_messages + $6, \
                 imported_threads = imported_threads + $7, \
                 session_expires_at = clock_timestamp() + make_interval(secs => $8::double precision), \
                 writer_pinned_until = GREATEST( \
                     COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                     clock_timestamp() + make_interval(secs => $9::double precision) \
                 ), \
                 updated_at = clock_timestamp() \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .bind(batch_seq)
        .bind(batch_digest.as_slice())
        .bind(inserted_delta)
        .bind(threads_delta)
        .bind(IMPORT_SESSION_IDLE_SECS as f64)
        .bind((IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_RETENTION_SECS) as f64)
        .fetch_one(tx.conn())
        .await?;

        let updated = row_to_session(&updated_row)?;
        run_commit_hook(on_commit, &mut tx, job_id).await?;
        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
        tx.commit().await?;
        Ok(BatchCommitOutcome::Committed {
            session: updated,
            newly_inserted,
        })
    }

    /// Finish an import session cleanly (`completed` or `aborted`), retaining
    /// its completion timestamp in the writer-probe pin table for
    /// [`IMPORT_PIN_RETENTION_SECS`].
    ///
    /// - Idempotent when called on a session already in `target_status`.
    /// - Returns [`DbError::ChannelImportConflict`] when attempting to
    ///   transition a terminal session to a different terminal status.
    /// - `Aborted` allows the original requester, any current channel
    ///   owner/admin, or a relay operator to clean up an open session even if
    ///   the channel was archived, deleted, or turned into a TTL channel.
    pub async fn finish_channel_import_session(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        target_status: ImportSessionStatus,
    ) -> Result<ChannelImportSession> {
        self.finish_channel_import_session_with_hook(scope, job_id, auth, target_status, None)
            .await
    }

    /// Variant of [`Self::finish_channel_import_session`] that runs an optional
    /// transaction-scoped commit hook immediately before committing the status
    /// transition (not called on idempotent no-op finishes).
    pub async fn finish_channel_import_session_with_hook(
        &self,
        scope: Scope,
        job_id: Uuid,
        auth: &ChannelImportAuth<'_>,
        target_status: ImportSessionStatus,
        on_commit: Option<ImportCommitHook<'_>>,
    ) -> Result<ChannelImportSession> {
        if !matches!(
            target_status,
            ImportSessionStatus::Completed | ImportSessionStatus::Aborted
        ) {
            return Err(DbError::InvalidData(
                "finish target status must be completed or aborted".into(),
            ));
        }
        let (community_id, channel_id) = scope.channel_key()?;

        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, channel_id))
            .await?;

        enforce_nip_fi_in_transaction(&mut tx, auth).await?;
        enforce_moderation_in_transaction(&mut tx, auth).await?;

        let is_channel_admin = if target_status == ImportSessionStatus::Completed {
            let _channel_visibility =
                lock_and_authorize_import_channel(&mut tx, channel_id, auth).await?;
            true
        } else {
            // Abort may run even after channel archive/delete/TTL change so an
            // open session never stays stuck pinned until idle timeout.
            let _membership_locks =
                crate::channel_members::lock_channel_memberships_in_transaction(
                    &mut tx,
                    &[channel_id],
                )
                .await?;
            if auth.allow_operator_override {
                true
            } else {
                let role = crate::channel_members::active_role_in_transaction(
                    &mut tx,
                    channel_id,
                    auth.requester_pubkey,
                )
                .await?;
                matches!(role.as_deref(), Some("owner" | "admin"))
            }
        };

        let existing = sqlx::query(
            "SELECT community_id, id, channel_id, source_namespace, source_channel_id, \
                    source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                    warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                    total_messages, imported_messages, imported_threads, \
                    created_at, updated_at, completed_at \
             FROM channel_import_jobs \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
             FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .fetch_optional(tx.conn())
        .await?;

        let Some(row) = existing else {
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        };
        let current = row_to_session(&row)?;
        let is_requester = current.requester_pubkey.as_slice() == auth.requester_pubkey;
        if target_status == ImportSessionStatus::Completed {
            if !auth.allow_operator_override && !is_requester {
                return Err(DbError::AccessDenied(
                    "import session belongs to another requester".into(),
                ));
            }
        } else if !auth.allow_operator_override && !is_requester && !is_channel_admin {
            // Return the same NotFound error as a missing job so aborting an
            // unreadable job does not act as a job-existence oracle.
            return Err(DbError::NotFound(format!(
                "import session {job_id} not found"
            )));
        }

        if current.status == target_status {
            tx.rollback().await?;
            return Ok(current);
        }
        if !matches!(
            current.status,
            ImportSessionStatus::WarmingUp | ImportSessionStatus::Active
        ) {
            return Err(DbError::ChannelImportConflict(format!(
                "cannot transition {} import session to {}",
                current.status.as_str(),
                target_status.as_str()
            )));
        }

        let updated_row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = $4, \
                 session_expires_at = NULL, \
                 completed_at = clock_timestamp(), \
                 updated_at = clock_timestamp(), \
                 writer_pinned_until = GREATEST( \
                     COALESCE(writer_pinned_until, '-infinity'::timestamptz), \
                     clock_timestamp() + make_interval(secs => $5::double precision) \
                 ) \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 \
             RETURNING community_id, id, channel_id, source_namespace, source_channel_id, \
                       source_channel_name, requester_pubkey, require_private_target, status, session_expires_at, \
                       warm_until, writer_pinned_until, last_batch_seq, last_batch_digest, \
                       total_messages, imported_messages, imported_threads, \
                       created_at, updated_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .bind(target_status.as_str())
        .bind(IMPORT_PIN_RETENTION_SECS as f64)
        .fetch_one(tx.conn())
        .await?;

        let session = row_to_session(&updated_row)?;
        run_commit_hook(on_commit, &mut tx, job_id).await?;
        recheck_nip_fi_authority_deadline(&mut tx, auth).await?;
        tx.commit().await?;
        Ok(session)
    }

    /// Fetch one channel import session by `(community_id, channel_id, job_id)`,
    /// only when `reader_pubkey` currently has fresh primary-DB read access to
    /// its target channel or `allow_operator_override` is set.
    pub async fn get_channel_import_session_for_reader(
        &self,
        scope: Scope,
        job_id: Uuid,
        reader_pubkey: &[u8],
        allow_operator_override: bool,
    ) -> Result<Option<ChannelImportSession>> {
        let (community_id, channel_id) = scope.channel_key()?;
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
               AND j.channel_id = $2 \
               AND j.id = $3 \
               AND c.deleted_at IS NULL \
               AND ( \
                   $5 \
                   OR (c.visibility = 'open' AND NOT c.unlisted) \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.community_id = c.community_id \
                         AND cm.channel_id = c.id \
                         AND cm.pubkey = $4 \
                         AND cm.removed_at IS NULL \
                         AND cm.role::text <> 'writer' \
                   ) \
               )",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(job_id)
        .bind(reader_pubkey)
        .bind(allow_operator_override)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_session).transpose()
    }

    /// List recent channel import sessions for one channel (`Scope::Channel`)
    /// that `reader_pubkey` currently has fresh primary-DB read access to (or
    /// when `allow_operator_override` is set), newest first.
    pub async fn list_channel_import_sessions_for_reader(
        &self,
        scope: Scope,
        reader_pubkey: &[u8],
        allow_operator_override: bool,
    ) -> Result<Vec<ChannelImportSession>> {
        let (community_id, channel_id) = scope.channel_key()?;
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
               AND j.channel_id = $2 \
               AND c.deleted_at IS NULL \
               AND ( \
                   $4 \
                   OR (c.visibility = 'open' AND NOT c.unlisted) \
                   OR EXISTS ( \
                       SELECT 1 FROM channel_members cm \
                       WHERE cm.community_id = c.community_id \
                         AND cm.channel_id = c.id \
                         AND cm.pubkey = $3 \
                         AND cm.removed_at IS NULL \
                         AND cm.role::text <> 'writer' \
                   ) \
               ) \
             ORDER BY j.created_at DESC, j.id DESC LIMIT 500",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(reader_pubkey)
        .bind(allow_operator_override)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_session).collect()
    }

    /// Find the earliest non-deleted `kind:9` message timestamp (`created_at`,
    /// Unix seconds) currently stored in `channel_id`, gated on fresh primary-DB
    /// read access for `reader_pubkey` (or `allow_operator_override`).
    pub async fn earliest_channel_message_ts(
        &self,
        scope: Scope,
        reader_pubkey: &[u8],
        allow_operator_override: bool,
    ) -> Result<Option<i64>> {
        let (community_id, channel_id) = scope.channel_key()?;
        let can_read: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM channels c \
                 WHERE c.community_id = $1 \
                   AND c.id = $2 \
                   AND c.deleted_at IS NULL \
                   AND ( \
                       $4 \
                       OR (c.visibility = 'open' AND NOT c.unlisted) \
                       OR EXISTS ( \
                           SELECT 1 FROM channel_members cm \
                           WHERE cm.community_id = c.community_id \
                             AND cm.channel_id = c.id \
                             AND cm.pubkey = $3 \
                             AND cm.removed_at IS NULL \
                             AND cm.role::text <> 'writer' \
                       ) \
                   ) \
             )",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(reader_pubkey)
        .bind(allow_operator_override)
        .fetch_one(&self.pool)
        .await?;
        if !can_read {
            return Err(DbError::AccessDenied("channel not accessible".into()));
        }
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

    /// Whether the search outbox has headroom below `bound` (the search
    /// indexer's backfill queue ceiling) before admitting another historical
    /// import batch. Returns `true` immediately when search outbox enqueueing
    /// is disabled on this process.
    pub async fn search_outbox_has_backfill_headroom(&self, bound: i64) -> Result<bool> {
        if !crate::search_outbox::is_enabled() {
            return Ok(true);
        }
        crate::search_backfill::outbox_below(&self.pool, bound).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_round_trips() {
        for status in [
            ImportSessionStatus::WarmingUp,
            ImportSessionStatus::Active,
            ImportSessionStatus::Completed,
            ImportSessionStatus::Aborted,
        ] {
            assert_eq!(ImportSessionStatus::parse(status.as_str()).unwrap(), status);
        }
        assert!(ImportSessionStatus::parse("bogus").is_err());
    }
}

#[cfg(test)]
mod postgres_tests;
