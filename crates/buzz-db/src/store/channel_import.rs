//! Opt-in per-channel historical import jobs and batched historical event writes.
//!
//! Backfills read pre-staged per-channel archives from object storage and write
//! directly into PostgreSQL in bounded, community-admitted transactions.
//! Because imported events carry historical `created_at` timestamps older than
//! the replica freshness floor (`CREATED_AT_FLOOR_SECS`), each active job
//! warms for [`IMPORT_WARMUP_SECS`] before its first write and keeps the target
//! channel pinned to the writer for [`IMPORT_POST_COMMIT_PIN_SECS`] after
//! completion. Covered replica reads inspect `channel_import_jobs` on the same
//! `REPEATABLE READ` reader snapshot and fail closed to the writer while a job
//! is running or within its post-commit pin window.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::event::{extract_d_tag, extract_not_before, ThreadMetadataParams};
use crate::store::scheduled_send::{self, NipFiAdmissionTime};
use crate::{CommunityTx, Db, DbError, NipFiDisconnectMode, Result, Scope, WriteScope};

/// Minimum seconds a running import job must be visible before writing rows
/// older than [`crate::replica_fence::CREATED_AT_FLOOR_SECS`]. Strictly
/// exceeds [`crate::replica_fence::MAX_ACCEPTED_PROOF_AGE`] (60 s) so every
/// reader snapshot capable of proving a valid fence entry observes the running
/// job and routes that channel to the writer.
pub const IMPORT_WARMUP_SECS: i64 = 75;

const _: () = assert!(
    IMPORT_WARMUP_SECS as u64 > crate::runtime::replica_fence::MAX_ACCEPTED_PROOF_AGE.as_secs(),
    "IMPORT_WARMUP_SECS must strictly exceed MAX_ACCEPTED_PROOF_AGE"
);

/// Seconds a target channel remains writer-pinned after an import job finishes
/// (completed or failed after partial batches) so replicas finish replaying
/// the final committed rows before resuming covered reads.
pub const IMPORT_POST_COMMIT_PIN_SECS: i64 = 75;

/// Lease duration in seconds granted to a worker claiming or renewing a
/// running channel import job. If a worker crashes without renewing, another
/// worker may reclaim the job once `lease_expires_at` elapses.
pub const IMPORT_LEASE_SECS: i64 = 180;

const _: () = assert!(
    IMPORT_LEASE_SECS > IMPORT_WARMUP_SECS,
    "IMPORT_LEASE_SECS must exceed IMPORT_WARMUP_SECS"
);

/// Maximum events accepted in a single historical import batch transaction.
pub const MAX_IMPORT_BATCH_SIZE: usize = 500;

/// Supported external export sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSourceType {
    /// Standard Slack export JSON archive.
    Slack,
}

impl ImportSourceType {
    /// Canonical database value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Slack => "slack",
        }
    }

    /// Parse a database value.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "slack" => Ok(Self::Slack),
            other => Err(DbError::InvalidData(format!(
                "unknown import source_type: {other}"
            ))),
        }
    }
}

/// Whether an import targets an existing channel or creates a new archive channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportTargetMode {
    /// Interweave historical messages chronologically into an existing channel.
    Existing,
    /// Create a new dedicated archive channel (e.g. `#team-slack`).
    New,
}

impl ImportTargetMode {
    /// Canonical database value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Existing => "existing",
            Self::New => "new",
        }
    }

    /// Parse a database value.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "existing" => Ok(Self::Existing),
            "new" => Ok(Self::New),
            other => Err(DbError::InvalidData(format!(
                "unknown import target_mode: {other}"
            ))),
        }
    }
}

/// Lifecycle state of a channel import job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelImportStatus {
    /// Enqueued and awaiting worker claim.
    Queued,
    /// Claimed by a worker (warming up or writing batches).
    Running,
    /// Finished importing all eligible messages.
    Completed,
    /// Terminated with an error (partial batches remain idempotent on retry).
    Failed,
}

impl ChannelImportStatus {
    /// Canonical database value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// Parse a database value.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(DbError::InvalidData(format!(
                "unknown channel import status: {other}"
            ))),
        }
    }
}

/// Durable NIP-FI deferred-action provenance persisted on a channel import job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelImportNipFi {
    /// Issuer (`iss`) that admitted the enqueue request.
    pub issuer: String,
    /// Verified delegated owner pubkey (32 bytes), if any.
    pub owner: Option<[u8; 32]>,
    /// Verified assertion `iat` (seconds since epoch).
    pub iat_secs: i64,
    /// Verified assertion `iat` sub-second nanoseconds (`0..1_000_000_000`).
    pub iat_nanos: i32,
    /// Storage-clock admission timestamp (seconds since epoch).
    pub admitted_at_secs: i64,
    /// Storage-clock admission sub-second nanoseconds (`0..1_000_000_000`).
    pub admitted_at_nanos: i32,
}

/// NIP-FI admission input passed when enqueueing a channel import job.
#[derive(Debug, Clone)]
pub struct EnqueueChannelImportNipFi {
    /// Issuer (`iss`) that admitted the enqueue request.
    pub issuer: String,
    /// Verified delegated owner pubkey (32 bytes), if any.
    pub owner: Option<[u8; 32]>,
    /// Verified assertion `iat` (seconds since epoch).
    pub iat_secs: i64,
    /// Verified assertion `iat` sub-second nanoseconds (`0..1_000_000_000`).
    pub iat_nanos: i32,
    /// Admission instant (projected to storage clock inside the enqueue transaction).
    pub admission: NipFiAdmissionTime,
    /// Disconnect mode namespaces enforced by this pod.
    pub disconnect_modes: Vec<NipFiDisconnectMode>,
}

/// Durable row in `channel_import_jobs`.
#[derive(Debug, Clone)]
pub struct ChannelImportJob {
    /// Owning community.
    pub community_id: CommunityId,
    /// Unique job identifier.
    pub id: Uuid,
    /// External archive format.
    pub source_type: ImportSourceType,
    /// External channel identifier (e.g. Slack channel ID).
    pub source_channel_id: String,
    /// External channel slug/name.
    pub source_channel_name: String,
    /// Whether this job targets an existing channel or creates a new one.
    pub target_mode: ImportTargetMode,
    /// Target Buzz channel UUID (`Some` for existing targets, or once reserved/created for new targets).
    pub target_channel_id: Option<Uuid>,
    /// Target Buzz channel name.
    pub target_channel_name: String,
    /// Optional Unix-second upper bound (exclusive) for existing-channel imports.
    pub cutoff_before_ts: Option<i64>,
    /// 32-byte public key of the user who requested the import.
    pub requester_pubkey: Vec<u8>,
    /// Current lifecycle state.
    pub status: ChannelImportStatus,
    /// Lease token held by the worker currently running this job, if any.
    pub lease_token: Option<Uuid>,
    /// Timestamp when the active worker lease expires and another worker may reclaim the job.
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Frozen source-user -> Buzz pubkey attribution map captured before the first batch,
    /// ensuring deterministic event IDs across lease recovery retries.
    pub attribution_map: Option<serde_json::Value>,
    /// NIP-FI deferred-action provenance recorded when the enqueue request carried a NIP-FI assertion.
    pub nip_fi: Option<ChannelImportNipFi>,
    /// Earliest DB timestamp at which backdated writes are permitted.
    pub warm_until: Option<DateTime<Utc>>,
    /// Timestamp until which covered replica reads for `target_channel_id` stay on the writer.
    pub writer_pinned_until: Option<DateTime<Utc>>,
    /// Expected total messages to import (from archive index).
    pub total_messages: i32,
    /// Messages imported so far.
    pub imported_messages: i32,
    /// Threads reconstructed so far.
    pub imported_threads: i32,
    /// Terminal error description when `status == Failed`.
    pub error_message: Option<String>,
    /// When the job was enqueued.
    pub created_at: DateTime<Utc>,
    /// When a worker claimed the job.
    pub started_at: Option<DateTime<Utc>>,
    /// When the job reached a terminal state.
    pub completed_at: Option<DateTime<Utc>>,
}

/// Input parameters for enqueueing a new opt-in channel import job.
#[derive(Debug, Clone)]
pub struct EnqueueChannelImportParams {
    /// External export format.
    pub source_type: ImportSourceType,
    /// External channel identifier.
    pub source_channel_id: String,
    /// External channel slug/name.
    pub source_channel_name: String,
    /// Existing channel or new archive channel.
    pub target_mode: ImportTargetMode,
    /// Existing target channel UUID (required for `Existing`, `None` for `New`).
    pub target_channel_id: Option<Uuid>,
    /// Target Buzz channel name.
    pub target_channel_name: String,
    /// Optional Unix-second cutoff (exclusive) so existing channels don't interleave live chat.
    pub cutoff_before_ts: Option<i64>,
    /// 32-byte public key of the requester.
    pub requester_pubkey: Vec<u8>,
    /// Expected message count from the archive manifest.
    pub total_messages: i32,
    /// Optional NIP-FI deferred-action admission context for disconnect fencing.
    pub nip_fi: Option<EnqueueChannelImportNipFi>,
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

/// One signed historical event and its optional thread ancestry for batched persistence.
#[derive(Debug, Clone)]
pub struct ImportedEventItem {
    /// Relay-signed Nostr event carrying the original historical `created_at`.
    pub event: Event,
    /// Thread metadata when this event is a thread reply.
    pub thread_meta: Option<ImportedThreadMeta>,
}

fn row_to_job(row: &sqlx::postgres::PgRow) -> Result<ChannelImportJob> {
    let community_uuid: Uuid = row.try_get("community_id")?;
    let source_type: String = row.try_get("source_type")?;
    let target_mode: String = row.try_get("target_mode")?;
    let status: String = row.try_get("status")?;
    let nip_fi_issuer: Option<String> = row.try_get("nip_fi_issuer")?;
    let nip_fi = match nip_fi_issuer {
        Some(issuer) => {
            let owner_vec: Option<Vec<u8>> = row.try_get("nip_fi_owner")?;
            let owner = match owner_vec {
                Some(bytes) => {
                    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
                        DbError::InvalidData("nip_fi_owner must be 32 bytes".into())
                    })?;
                    Some(arr)
                }
                None => None,
            };
            let iat_secs: i64 = row
                .try_get::<Option<i64>, _>("nip_fi_iat_secs")?
                .ok_or_else(|| DbError::InvalidData("missing nip_fi_iat_secs".into()))?;
            let iat_nanos: i32 = row
                .try_get::<Option<i32>, _>("nip_fi_iat_nanos")?
                .ok_or_else(|| DbError::InvalidData("missing nip_fi_iat_nanos".into()))?;
            let admitted_at_secs: i64 = row
                .try_get::<Option<i64>, _>("nip_fi_admitted_at_secs")?
                .ok_or_else(|| {
                DbError::InvalidData("missing nip_fi_admitted_at_secs".into())
            })?;
            let admitted_at_nanos: i32 = row
                .try_get::<Option<i32>, _>("nip_fi_admitted_at_nanos")?
                .ok_or_else(|| DbError::InvalidData("missing nip_fi_admitted_at_nanos".into()))?;
            Some(ChannelImportNipFi {
                issuer,
                owner,
                iat_secs,
                iat_nanos,
                admitted_at_secs,
                admitted_at_nanos,
            })
        }
        None => None,
    };
    Ok(ChannelImportJob {
        community_id: CommunityId::from_uuid(community_uuid),
        id: row.try_get("id")?,
        source_type: ImportSourceType::parse(&source_type)?,
        source_channel_id: row.try_get("source_channel_id")?,
        source_channel_name: row.try_get("source_channel_name")?,
        target_mode: ImportTargetMode::parse(&target_mode)?,
        target_channel_id: row.try_get("target_channel_id")?,
        target_channel_name: row.try_get("target_channel_name")?,
        cutoff_before_ts: row.try_get("cutoff_before_ts")?,
        requester_pubkey: row.try_get("requester_pubkey")?,
        status: ChannelImportStatus::parse(&status)?,
        lease_token: row.try_get("lease_token")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        attribution_map: row.try_get("attribution_map")?,
        nip_fi,
        warm_until: row.try_get("warm_until")?,
        writer_pinned_until: row.try_get("writer_pinned_until")?,
        total_messages: row.try_get("total_messages")?,
        imported_messages: row.try_get("imported_messages")?,
        imported_threads: row.try_get("imported_threads")?,
        error_message: row.try_get("error_message")?,
        created_at: row.try_get("created_at")?,
        started_at: row.try_get("started_at")?,
        completed_at: row.try_get("completed_at")?,
    })
}

/// Check on the caller's snapshot (e.g. a proved `REPEATABLE READ` replica
/// transaction) whether covered reads for `channel_id` (or any channel in
/// `community_id` when `channel_id` is `None`) must stay on the writer because
/// an import job is currently running or within its post-commit replay window.
pub(crate) async fn is_channel_writer_pinned_on(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
) -> Result<bool> {
    let pinned: bool = match channel_id {
        Some(ch) => {
            sqlx::query_scalar(
                "SELECT EXISTS( \
                     SELECT 1 FROM channel_import_jobs \
                     WHERE community_id = $1 \
                       AND target_channel_id = $2 \
                       AND (status = 'running' OR writer_pinned_until > NOW()) \
                 )",
            )
            .bind(community_id.as_uuid())
            .bind(ch)
            .fetch_one(conn)
            .await?
        }
        None => {
            sqlx::query_scalar(
                "SELECT EXISTS( \
                     SELECT 1 FROM channel_import_jobs \
                     WHERE community_id = $1 \
                       AND (status = 'running' OR writer_pinned_until > NOW()) \
                 )",
            )
            .bind(community_id.as_uuid())
            .fetch_one(conn)
            .await?
        }
    };
    Ok(pinned)
}

/// Insert a bounded batch of historical imported events and their thread
/// metadata inside an already-admitted channel write transaction.
///
/// Enforces [`crate::replica_fence::guard_event_created_at_floor_for_channel_import`]
/// so backdated rows can only commit while `job_id` is `running` for
/// `channel_id` and past its `warm_until` barrier. Calls
/// [`crate::store::event_follow_up::after_admitted_import_insert`] to enqueue
/// search indexing while deliberately skipping push notifications, live
/// fan-out, and mention writes.
pub(crate) async fn insert_imported_events_batch_tx(
    tx: &mut CommunityTx,
    job_id: Uuid,
    lease_token: Uuid,
    channel_id: Uuid,
    nip_fi_modes: &[NipFiDisconnectMode],
    items: &[ImportedEventItem],
) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    if items.len() > MAX_IMPORT_BATCH_SIZE {
        return Err(DbError::InvalidData(format!(
            "import batch size {} exceeds maximum {}",
            items.len(),
            MAX_IMPORT_BATCH_SIZE
        )));
    }

    let community_id = tx.community();
    crate::replica_fence::guard_event_created_at_floor_for_channel_import(
        tx,
        channel_id,
        job_id,
        lease_token,
    )
    .await?;
    if !nip_fi_modes.is_empty() {
        let nip_fi_row = sqlx::query(
            "SELECT requester_pubkey, nip_fi_issuer, nip_fi_owner, \
                    nip_fi_iat_secs, nip_fi_iat_nanos, \
                    nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos \
             FROM channel_import_jobs \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(tx.conn())
        .await?;
        if let Some(row) = nip_fi_row {
            let issuer: Option<String> = row.try_get("nip_fi_issuer")?;
            if let Some(issuer) = issuer {
                let requester: Vec<u8> = row.try_get("requester_pubkey")?;
                let author: [u8; 32] = requester.try_into().map_err(|_| {
                    DbError::InvalidData("requester_pubkey must be 32 bytes".into())
                })?;
                let owner_vec: Option<Vec<u8>> = row.try_get("nip_fi_owner")?;
                let owner = match owner_vec {
                    Some(bytes) => {
                        let arr: [u8; 32] = bytes.try_into().map_err(|_| {
                            DbError::InvalidData("nip_fi_owner must be 32 bytes".into())
                        })?;
                        Some(arr)
                    }
                    None => None,
                };
                let iat_secs: i64 = row
                    .try_get::<Option<i64>, _>("nip_fi_iat_secs")?
                    .ok_or_else(|| DbError::InvalidData("missing nip_fi_iat_secs".into()))?;
                let iat_nanos: i32 = row
                    .try_get::<Option<i32>, _>("nip_fi_iat_nanos")?
                    .ok_or_else(|| DbError::InvalidData("missing nip_fi_iat_nanos".into()))?;
                let admitted_at_secs: i64 = row
                    .try_get::<Option<i64>, _>("nip_fi_admitted_at_secs")?
                    .ok_or_else(|| {
                        DbError::InvalidData("missing nip_fi_admitted_at_secs".into())
                    })?;
                let admitted_at_nanos: i32 = row
                    .try_get::<Option<i32>, _>("nip_fi_admitted_at_nanos")?
                    .ok_or_else(|| {
                        DbError::InvalidData("missing nip_fi_admitted_at_nanos".into())
                    })?;
                if scheduled_send::is_admission_fenced(
                    tx.conn(),
                    nip_fi_modes,
                    &issuer,
                    iat_secs,
                    iat_nanos,
                    admitted_at_secs,
                    admitted_at_nanos,
                    &author,
                    owner,
                )
                .await?
                {
                    return Err(DbError::ChannelImportDisconnected);
                }
            }
        }
    }
    crate::store::reference_check::require_channel(tx.conn(), community_id, channel_id).await?;

    let mut inserted_count = 0usize;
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
        let received_at = Utc::now();
        let d_tag = extract_d_tag(event);
        let not_before = extract_not_before(event);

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

        if result.rows_affected() == 0 {
            continue;
        }
        inserted_count += 1;

        crate::store::event_follow_up::after_admitted_import_insert(
            tx,
            id_bytes.as_slice(),
            created_at,
            kind_i32,
            Some(channel_id),
        )
        .await?;

        if let Some(ref meta_owned) = item.thread_meta {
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

                    // Preserve the historical reply timestamp rather than stamping NOW().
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

    Ok(inserted_count)
}

impl Db {
    /// Enqueue an opt-in channel import job inside a community-admitted write transaction.
    ///
    /// Fails with a unique-constraint error if an active (`queued`, `running`) or
    /// `completed` job already exists for `(community_id, source_type, source_channel_id)`.
    pub async fn enqueue_channel_import_job(
        &self,
        scope: Scope,
        params: EnqueueChannelImportParams,
    ) -> Result<ChannelImportJob> {
        let community_id = scope.community_key()?;
        if params.requester_pubkey.len() != 32 {
            return Err(DbError::InvalidData(
                "requester_pubkey must be 32 bytes".into(),
            ));
        }
        if params.target_mode == ImportTargetMode::Existing && params.target_channel_id.is_none() {
            return Err(DbError::InvalidData(
                "existing target_mode requires target_channel_id".into(),
            ));
        }
        if params.target_mode == ImportTargetMode::New && params.target_channel_id.is_some() {
            return Err(DbError::InvalidData(
                "new target_mode must not specify target_channel_id".into(),
            ));
        }

        let job_id = Uuid::new_v4();
        let write_scope = match params.target_channel_id {
            Some(channel) => WriteScope::Channel(community_id, channel),
            None => WriteScope::Community(community_id),
        };
        let mut tx = self.begin_event_write_transaction(write_scope).await?;
        if let Some(ch) = params.target_channel_id {
            crate::store::reference_check::require_channel(tx.conn(), community_id, ch).await?;
        }
        let author_arr: [u8; 32] = params
            .requester_pubkey
            .as_slice()
            .try_into()
            .map_err(|_| DbError::InvalidData("requester_pubkey must be 32 bytes".into()))?;
        let nip_fi_stored = if let Some(ref nf) = params.nip_fi {
            let (admitted_at_secs, admitted_at_nanos) =
                nf.admission.on_storage_clock(tx.conn()).await?;
            if scheduled_send::is_admission_fenced(
                tx.conn(),
                &nf.disconnect_modes,
                &nf.issuer,
                nf.iat_secs,
                nf.iat_nanos,
                admitted_at_secs,
                admitted_at_nanos,
                &author_arr,
                nf.owner,
            )
            .await?
            {
                return Err(DbError::ChannelImportDisconnected);
            }
            Some((
                nf.issuer.as_str(),
                nf.owner.map(|o| o.to_vec()),
                nf.iat_secs,
                nf.iat_nanos,
                admitted_at_secs,
                admitted_at_nanos,
            ))
        } else {
            None
        };

        let row = sqlx::query(
            "INSERT INTO channel_import_jobs \
                 (community_id, id, source_type, source_channel_id, source_channel_name, \
                  target_mode, target_channel_id, target_channel_name, cutoff_before_ts, \
                  requester_pubkey, total_messages, \
                  nip_fi_issuer, nip_fi_owner, nip_fi_iat_secs, nip_fi_iat_nanos, \
                  nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17) \
             RETURNING community_id, id, source_type, source_channel_id, source_channel_name, \
                       target_mode, target_channel_id, target_channel_name, cutoff_before_ts, \
                       requester_pubkey, status, lease_token, lease_expires_at, \
                       attribution_map, nip_fi_issuer, nip_fi_owner, nip_fi_iat_secs, \
                       nip_fi_iat_nanos, nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos, \
                       warm_until, writer_pinned_until, \
                       total_messages, imported_messages, imported_threads, error_message, \
                       created_at, started_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(params.source_type.as_str())
        .bind(&params.source_channel_id)
        .bind(&params.source_channel_name)
        .bind(params.target_mode.as_str())
        .bind(params.target_channel_id)
        .bind(&params.target_channel_name)
        .bind(params.cutoff_before_ts)
        .bind(&params.requester_pubkey)
        .bind(params.total_messages.max(0))
        .bind(nip_fi_stored.as_ref().map(|v| v.0))
        .bind(nip_fi_stored.as_ref().and_then(|v| v.1.as_deref()))
        .bind(nip_fi_stored.as_ref().map(|v| v.2))
        .bind(nip_fi_stored.as_ref().map(|v| v.3))
        .bind(nip_fi_stored.as_ref().map(|v| v.4))
        .bind(nip_fi_stored.as_ref().map(|v| v.5))
        .fetch_one(tx.conn())
        .await?;

        let job = row_to_job(&row)?;
        tx.commit().await?;
        Ok(job)
    }

    /// Fetch one channel import job by ID within a community.
    pub async fn get_channel_import_job(
        &self,
        scope: Scope,
        job_id: Uuid,
    ) -> Result<Option<ChannelImportJob>> {
        let community_id = scope.community_key()?;
        let row = sqlx::query(
            "SELECT community_id, id, source_type, source_channel_id, source_channel_name, \
                    target_mode, target_channel_id, target_channel_name, cutoff_before_ts, \
                    requester_pubkey, status, lease_token, lease_expires_at, \
                    attribution_map, nip_fi_issuer, nip_fi_owner, nip_fi_iat_secs, \
                    nip_fi_iat_nanos, nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos, \
                    warm_until, writer_pinned_until, \
                    total_messages, imported_messages, imported_threads, error_message, \
                    created_at, started_at, completed_at \
             FROM channel_import_jobs WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_job).transpose()
    }

    /// List channel import jobs for a community, newest first.
    pub async fn list_channel_import_jobs(&self, scope: Scope) -> Result<Vec<ChannelImportJob>> {
        let community_id = scope.community_key()?;
        let rows = sqlx::query(
            "SELECT community_id, id, source_type, source_channel_id, source_channel_name, \
                    target_mode, target_channel_id, target_channel_name, cutoff_before_ts, \
                    requester_pubkey, status, lease_token, lease_expires_at, \
                    attribution_map, nip_fi_issuer, nip_fi_owner, nip_fi_iat_secs, \
                    nip_fi_iat_nanos, nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos, \
                    warm_until, writer_pinned_until, \
                    total_messages, imported_messages, imported_threads, error_message, \
                    created_at, started_at, completed_at \
             FROM channel_import_jobs WHERE community_id = $1 \
             ORDER BY created_at DESC, id DESC LIMIT 500",
        )
        .bind(community_id.as_uuid())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(row_to_job).collect()
    }

    /// Claim the oldest queued or lease-expired running channel import job
    /// across active communities.
    ///
    /// Transitions the job to `running`, preserves `started_at` on lease
    /// recovery, mints a fresh `lease_token` valid for [`IMPORT_LEASE_SECS`],
    /// and sets `warm_until` for jobs that already have a `target_channel_id`
    /// inside a community-admitted transaction.
    pub async fn claim_next_channel_import_job(&self) -> Result<Option<ChannelImportJob>> {
        // scope-lint: fleet: background worker claims the oldest queued or lease-expired import job across active communities
        let candidates: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT j.community_id, j.id \
             FROM channel_import_jobs j \
             JOIN communities c ON c.id = j.community_id \
             WHERE (j.status = 'queued' \
                    OR (j.status = 'running' \
                        AND (j.lease_expires_at IS NULL \
                             OR j.lease_expires_at <= clock_timestamp()))) \
               AND c.deletion_state = 'active' \
               AND c.deleted_at IS NULL \
             ORDER BY j.created_at ASC, j.id ASC \
             LIMIT 8 \
             FOR UPDATE OF j SKIP LOCKED",
        )
        .fetch_all(&self.pool)
        .await?;

        for (community_uuid, job_id) in candidates {
            let community_id = CommunityId::from_uuid(community_uuid);
            let lease_token = Uuid::new_v4();
            let mut tx = self
                .begin_event_write_transaction(WriteScope::Community(community_id))
                .await?;

            let row = sqlx::query(
                "WITH claimed AS ( \
                     SELECT community_id, id \
                     FROM channel_import_jobs \
                     WHERE community_id = $1 \
                       AND id = $2 \
                       AND (status = 'queued' \
                            OR (status = 'running' \
                                AND (lease_expires_at IS NULL \
                                     OR lease_expires_at <= clock_timestamp()))) \
                     FOR UPDATE SKIP LOCKED \
                 ) \
                 UPDATE channel_import_jobs j \
                 SET status = 'running', \
                     started_at = COALESCE(j.started_at, clock_timestamp()), \
                     lease_token = $3, \
                     lease_expires_at = clock_timestamp() + make_interval(secs => $4::double precision), \
                     warm_until = CASE \
                         WHEN j.target_channel_id IS NOT NULL THEN \
                             COALESCE( \
                                 j.warm_until, \
                                 clock_timestamp() + make_interval(secs => $5::double precision) \
                             ) \
                         ELSE j.warm_until \
                     END \
                 FROM claimed \
                 WHERE j.community_id = $1 \
                   AND j.id = claimed.id \
                 RETURNING j.community_id, j.id, j.source_type, j.source_channel_id, \
                           j.source_channel_name, j.target_mode, j.target_channel_id, \
                           j.target_channel_name, j.cutoff_before_ts, j.requester_pubkey, \
                           j.status, j.lease_token, j.lease_expires_at, \
                           j.attribution_map, j.nip_fi_issuer, j.nip_fi_owner, \
                           j.nip_fi_iat_secs, j.nip_fi_iat_nanos, \
                           j.nip_fi_admitted_at_secs, j.nip_fi_admitted_at_nanos, \
                           j.warm_until, \
                           j.writer_pinned_until, j.total_messages, j.imported_messages, \
                           j.imported_threads, j.error_message, j.created_at, j.started_at, \
                           j.completed_at",
            )
            .bind(community_id.as_uuid())
            .bind(job_id)
            .bind(lease_token)
            .bind(IMPORT_LEASE_SECS as f64)
            .bind(IMPORT_WARMUP_SECS as f64)
            .fetch_optional(tx.conn())
            .await?;

            if let Some(row) = row {
                let job = row_to_job(&row)?;
                tx.commit().await?;
                return Ok(Some(job));
            }
            tx.rollback().await?;
        }
        Ok(None)
    }

    /// Extend the active worker lease on a running channel import job.
    ///
    /// Returns `true` if `lease_token` still owns the running job and the
    /// lease was renewed, or `false` if ownership was lost.
    pub async fn renew_channel_import_lease(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let result = sqlx::query(
            "UPDATE channel_import_jobs \
             SET lease_expires_at = clock_timestamp() + make_interval(secs => $4::double precision) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND lease_token = $3",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(IMPORT_LEASE_SECS as f64)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Durably reserve a target channel UUID on a running `new`-mode job BEFORE
    /// creating the channel with [`Db::create_channel_with_id`], refreshing the
    /// worker lease and establishing `warm_until`.
    ///
    /// Uses `COALESCE(target_channel_id, $4)` so a resumed worker never
    /// overwrites an already-reserved UUID; paired with idempotent
    /// `create_channel_with_id`, a crash at any point between reservation and
    /// creation reuses the exact same channel UUID instead of colliding on
    /// `idx_channels_listed_name`.
    ///
    /// Returns [`DbError::ChannelImportLeaseLost`] if `lease_token` no longer
    /// owns the running job.
    pub async fn reserve_channel_import_target_channel(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        reserved_channel_id: Uuid,
    ) -> Result<ChannelImportJob> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let row = sqlx::query(
            "UPDATE channel_import_jobs \
             SET target_channel_id = COALESCE(target_channel_id, $4), \
                 lease_expires_at = clock_timestamp() + make_interval(secs => $5::double precision), \
                 warm_until = COALESCE( \
                     warm_until, \
                     clock_timestamp() + make_interval(secs => $6::double precision) \
                 ) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND target_mode = 'new' \
               AND lease_token = $3 \
             RETURNING community_id, id, source_type, source_channel_id, source_channel_name, \
                       target_mode, target_channel_id, target_channel_name, cutoff_before_ts, \
                       requester_pubkey, status, lease_token, lease_expires_at, \
                       attribution_map, nip_fi_issuer, nip_fi_owner, nip_fi_iat_secs, \
                       nip_fi_iat_nanos, nip_fi_admitted_at_secs, nip_fi_admitted_at_nanos, \
                       warm_until, writer_pinned_until, \
                       total_messages, imported_messages, imported_threads, error_message, \
                       created_at, started_at, completed_at",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(reserved_channel_id)
        .bind(IMPORT_LEASE_SECS as f64)
        .bind(IMPORT_WARMUP_SECS as f64)
        .fetch_optional(tx.conn())
        .await?;
        let Some(row) = row else {
            return Err(DbError::ChannelImportLeaseLost);
        };
        let job = row_to_job(&row)?;
        tx.commit().await?;
        Ok(job)
    }

    /// Freeze the resolved source-user attribution map on a running job before
    /// its first event batch so lease-recovery retries generate identical actor
    /// tags, content, and deterministic event IDs even if user handles change.
    ///
    /// Uses `COALESCE(attribution_map, $4)` so the first frozen snapshot wins
    /// permanently and returns the canonical stored map.
    pub async fn freeze_channel_import_attribution_map(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        attribution_map: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let stored: Option<Option<serde_json::Value>> = sqlx::query_scalar(
            "UPDATE channel_import_jobs \
             SET attribution_map = COALESCE(attribution_map, $4), \
                 lease_expires_at = clock_timestamp() + make_interval(secs => $5::double precision) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND lease_token = $3 \
             RETURNING attribution_map",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(attribution_map)
        .bind(IMPORT_LEASE_SECS as f64)
        .fetch_optional(tx.conn())
        .await?;
        let Some(Some(canonical)) = stored else {
            return Err(DbError::ChannelImportLeaseLost);
        };
        tx.commit().await?;
        Ok(canonical)
    }

    /// Check whether a channel import job's stored NIP-FI admission is fenced by
    /// any durable record in `nip_fi_disconnects` for the active `modes`.
    pub async fn is_channel_import_nip_fi_fenced(
        &self,
        scope: Scope,
        job: &ChannelImportJob,
        modes: &[NipFiDisconnectMode],
    ) -> Result<bool> {
        let _community_id = scope.community_key()?;
        let Some(ref nf) = job.nip_fi else {
            return Ok(false);
        };
        if modes.is_empty() {
            return Ok(false);
        }
        let author: [u8; 32] = job
            .requester_pubkey
            .as_slice()
            .try_into()
            .map_err(|_| DbError::InvalidData("requester_pubkey must be 32 bytes".into()))?;
        let mut conn = self.pool.acquire().await?;
        scheduled_send::is_admission_fenced(
            &mut conn,
            modes,
            &nf.issuer,
            nf.iat_secs,
            nf.iat_nanos,
            nf.admitted_at_secs,
            nf.admitted_at_nanos,
            &author,
            nf.owner,
        )
        .await
    }

    /// Update progress counters and refresh the active lease on a running
    /// channel import job. Returns `false` if `lease_token` no longer owns
    /// the job.
    pub async fn update_channel_import_progress(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        imported_messages: i32,
        imported_threads: i32,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let result = sqlx::query(
            "UPDATE channel_import_jobs \
             SET imported_messages = $4, \
                 imported_threads = $5, \
                 lease_expires_at = clock_timestamp() + make_interval(secs => $6::double precision) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND lease_token = $3",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(imported_messages.max(0))
        .bind(imported_threads.max(0))
        .bind(IMPORT_LEASE_SECS as f64)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Mark a running channel import job as completed, clearing its lease
    /// while keeping the target channel writer-pinned for
    /// [`IMPORT_POST_COMMIT_PIN_SECS`] so replicas replay the final committed
    /// rows before serving covered reads. Returns `false` if `lease_token` no
    /// longer owns the job.
    pub async fn complete_channel_import_job(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        imported_messages: i32,
        imported_threads: i32,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let result = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = 'completed', \
                 lease_token = NULL, \
                 lease_expires_at = NULL, \
                 imported_messages = $4, \
                 imported_threads = $5, \
                 completed_at = clock_timestamp(), \
                 writer_pinned_until = clock_timestamp() + make_interval(secs => $6::double precision) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND lease_token = $3",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(imported_messages.max(0))
        .bind(imported_threads.max(0))
        .bind(IMPORT_POST_COMMIT_PIN_SECS as f64)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Mark a running channel import job as failed, clearing its lease while
    /// retaining the post-commit writer pin in case earlier batches already
    /// committed. Returns `false` if `lease_token` no longer owns the job.
    pub async fn fail_channel_import_job(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        error_message: &str,
    ) -> Result<bool> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Community(community_id))
            .await?;
        let truncated: String = error_message.chars().take(1024).collect();
        let result = sqlx::query(
            "UPDATE channel_import_jobs \
             SET status = 'failed', \
                 lease_token = NULL, \
                 lease_expires_at = NULL, \
                 error_message = $4, \
                 completed_at = clock_timestamp(), \
                 writer_pinned_until = clock_timestamp() + make_interval(secs => $5::double precision) \
             WHERE community_id = $1 \
               AND id = $2 \
               AND status = 'running' \
               AND lease_token = $3",
        )
        .bind(community_id.as_uuid())
        .bind(job_id)
        .bind(lease_token)
        .bind(&truncated)
        .bind(IMPORT_POST_COMMIT_PIN_SECS as f64)
        .execute(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }

    /// Insert one bounded batch of historical imported events for an active,
    /// warmed channel import job inside a single admitted transaction fenced
    /// on `lease_token` and durable NIP-FI disconnect records.
    pub async fn insert_imported_events_batch(
        &self,
        scope: Scope,
        job_id: Uuid,
        lease_token: Uuid,
        channel_id: Uuid,
        nip_fi_modes: &[NipFiDisconnectMode],
        items: &[ImportedEventItem],
    ) -> Result<usize> {
        let community_id = scope.community_key()?;
        let mut tx = self
            .begin_event_write_transaction(WriteScope::Channel(community_id, channel_id))
            .await?;
        let inserted = insert_imported_events_batch_tx(
            &mut tx,
            job_id,
            lease_token,
            channel_id,
            nip_fi_modes,
            items,
        )
        .await?;
        tx.commit().await?;
        Ok(inserted)
    }

    /// Find the earliest non-deleted message timestamp (`created_at`, Unix seconds)
    /// currently stored in `channel_id`, used as a suggested cutoff when opting
    /// an existing channel into historical import.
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
    fn source_target_status_round_trip() {
        assert_eq!(
            ImportSourceType::parse(ImportSourceType::Slack.as_str()).unwrap(),
            ImportSourceType::Slack
        );
        assert!(ImportSourceType::parse("unknown").is_err());

        for mode in [ImportTargetMode::Existing, ImportTargetMode::New] {
            assert_eq!(ImportTargetMode::parse(mode.as_str()).unwrap(), mode);
        }
        assert!(ImportTargetMode::parse("other").is_err());

        for status in [
            ChannelImportStatus::Queued,
            ChannelImportStatus::Running,
            ChannelImportStatus::Completed,
            ChannelImportStatus::Failed,
        ] {
            assert_eq!(ChannelImportStatus::parse(status.as_str()).unwrap(), status);
        }
        assert!(ChannelImportStatus::parse("cancelled").is_err());
    }

    #[test]
    fn warmup_and_pin_exceed_accepted_proof_age() {
        let staleness_secs = crate::replica_fence::FENCE_STALENESS.as_secs() as i64;
        let max_proof_age_secs = crate::replica_fence::MAX_ACCEPTED_PROOF_AGE.as_secs() as i64;
        assert!(
            max_proof_age_secs > staleness_secs,
            "max accepted proof age ({max_proof_age_secs}s) must exceed replica fence staleness ({staleness_secs}s)"
        );
        assert!(
            IMPORT_WARMUP_SECS > max_proof_age_secs,
            "warmup ({IMPORT_WARMUP_SECS}s) must exceed max accepted proof age ({max_proof_age_secs}s)"
        );
        assert!(
            IMPORT_POST_COMMIT_PIN_SECS > max_proof_age_secs,
            "post-commit pin ({IMPORT_POST_COMMIT_PIN_SECS}s) must exceed max accepted proof age ({max_proof_age_secs}s)"
        );
    }
}
