//! NIP-SL schedule state: one `scheduled_sends` row per schedule address.
//!
//! Every writer goes through community admission, and every state change is a
//! conditional update of one row. Per-author writes serialize on a transaction
//! advisory lock for pending quota and ended-instruction retention. The
//! instruction and status events live in `events`; an instruction that is
//! replaced or erased is deleted, never soft-deleted, so its copy of the
//! message does not stay in storage.

use buzz_core::kind::{KIND_SCHEDULE_INSTRUCTION, KIND_SCHEDULE_STATUS};
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::DateTime;
use nostr::Event;
use sqlx::Row;
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::observability::WriterOperation;
use crate::store::nip_fi_disconnect::{
    lock_nip_fi_targets_shared, nip_fi_fence_sql, storage_clock_now_on, NipFiDisconnectMode,
};
use crate::store::nip_fi_virtual::virtual_grant_is_current;
use crate::user_mentions::MentionRow;
use crate::{CommunityTx, Db, WriteScope};

/// Namespaces used to fence deferred actions under the relay's shadow bridge policy.
pub const fn deferred_disconnect_modes(accept_shadow: bool) -> &'static [NipFiDisconnectMode] {
    use NipFiDisconnectMode::{Enforce, Shadow};
    if accept_shadow {
        &[Enforce, Shadow]
    } else {
        &[Enforce]
    }
}

/// Latest record in the selected namespaces, including in-place scope merges.
pub(super) async fn latest_disconnect_recorded(
    conn: &mut sqlx::PgConnection,
    modes: &[NipFiDisconnectMode],
) -> Result<Option<(i64, i32)>> {
    let mut latest = None;
    for mode in modes {
        let recorded: Option<(i64, i32)> = sqlx::query_as(
            "SELECT recorded_at_secs, recorded_at_nanos FROM nip_fi_disconnects \
             WHERE mode = $1 ORDER BY recorded_at_secs DESC, recorded_at_nanos DESC, id DESC LIMIT 1",
        )
        .bind(mode.as_str())
        .fetch_optional(&mut *conn)
        .await?;
        latest = latest.max(recorded);
    }
    Ok(latest)
}

/// The stored head of one schedule address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduleHead {
    /// Generation of the stored instruction.
    pub generation: i64,
    /// Current state (`pending`, `sent`, `failed`, `missed`, `cancelled`, or `author_cancelled`).
    pub state: String,
    /// ID of the instruction that set this generation.
    pub instruction_id: Vec<u8>,
    /// That instruction's `created_at`.
    pub instruction_created_at: i64,
    /// Whether the instruction event is still stored at this address.
    pub instruction_stored: bool,
}

/// How a NIP-FI deferred-action admission timestamp is supplied to
/// [`Db::store_schedule_instruction`].
#[derive(Clone, Copy, Debug)]
pub enum NipFiAdmissionTime {
    /// Local monotonic instant captured no later than the deny-set check.
    /// Elapsed duration is measured right after Postgres `clock_timestamp()`
    /// returns inside the write transaction (after pool/lock waits) and
    /// back-projected with a proportional 500 ppm drift margin + 10 ms floor so
    /// WS upgrades and non-`30360` HTTP events execute zero DB clock queries
    /// while lock waits never bias `T0` late.
    Monotonic(std::time::Instant),
    /// Explicit `(secs, nanos)` storage-clock timestamp (for deterministic
    /// boundary tests).
    Exact(i64, i32),
}

impl NipFiAdmissionTime {
    pub(super) async fn on_storage_clock(
        self,
        conn: &mut sqlx::PgConnection,
    ) -> Result<(i64, i32)> {
        match self {
            Self::Monotonic(admitted_at_mono) => {
                let (_, secs, nanos) = storage_clock_now_on(conn).await?;
                Ok(reconstruct_admission_time(
                    (secs, nanos),
                    admitted_at_mono.elapsed(),
                ))
            }
            Self::Exact(secs, nanos) => Ok((secs, nanos)),
        }
    }
}

/// NIP-FI admission metadata carried by a deferred-action instruction.
///
/// Checked inside the acceptance transaction against durable disconnect records
/// and stored on `scheduled_sends` so the background disconnect sweep cancels
/// matching pending sends and release-time enforcement re-checks disconnect
/// records (serialized against [`Db::claim_nip_fi_disconnect`]) before any send can
/// execute (NIP-FI §Deferred actions).
#[derive(Clone, Copy, Debug)]
pub struct NipFiAdmissionContext<'a> {
    /// Issuer (`iss`) that admitted the session or HTTP request.
    pub issuer: &'a str,
    /// Verified assertion `iat` (seconds since epoch).
    pub iat_secs: i64,
    /// Verified assertion `iat` sub-second nanoseconds (`0..1_000_000_000`).
    pub iat_nanos: i32,
    /// Admission instant (monotonic elapsed since admission or explicit storage clock).
    pub admission: NipFiAdmissionTime,
    /// Recorded owner of the admitting session/request, if any (checked on
    /// both active instructions and cancels).
    pub admission_owner: Option<[u8; 32]>,
    /// Grant generation a virtual-issuer admission captured; `None` for a
    /// JWT issuer. Acceptance requires the principal's grant to still carry it.
    pub grant_generation: Option<i64>,
    /// Earliest upstream authority deadline `(secs, nanos)` from the verified
    /// assertion (`exp`, `iat + max_age`, and any NIP-OA `created_at < T`).
    /// Acceptance checks `clock_timestamp() < deadline` after lock acquisition;
    /// already-accepted releases remain independent of expiry.
    pub authority_deadline: Option<(i64, i32)>,
}

/// Outcome of [`mark_schedule_sent_in_transaction`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MarkSentOutcome {
    /// Schedule transitioned `pending` -> `sent`, instruction erased, status stored.
    /// Carries the signed `sent` status committed at the post-lock clock instant.
    Sent(Box<Event>),
    /// Schedule was no longer `pending` at `generation` (cancelled, replaced, or sent).
    AlreadyEnded,
    /// Post-lock clock exceeded `not_before + release_window`; caller must roll
    /// back and end the schedule as `missed`.
    WindowExpired,
    /// Schedule's NIP-FI admission is fenced by a durable disconnect record
    /// (for example, committed while its community was write-fenced before
    /// aborting back to `active`). Caller must roll back and cancel as `disconnected`.
    Disconnected,
}

/// NIP-FI provenance carried by a [`DueSchedule`] for release-time disconnect
/// re-checking inside [`mark_schedule_sent_in_transaction`].
#[derive(Clone, Copy, Debug)]
pub struct DueNipFi<'a> {
    /// Disconnect mode namespaces enforced by this pod (`['enforce']`, or
    /// `['enforce', 'shadow']` on enforce pods with shadow bridge enabled).
    pub modes: &'a [NipFiDisconnectMode],
    /// Issuer (`iss`) that admitted the schedule.
    pub issuer: &'a str,
    /// Verified assertion `iat` (seconds).
    pub iat_secs: i64,
    /// Verified assertion `iat` sub-second nanoseconds.
    pub iat_nanos: i32,
    /// Stored storage-clock admission time (seconds).
    pub admitted_at_secs: i64,
    /// Stored storage-clock admission time (nanoseconds).
    pub admitted_at_nanos: i32,
    /// Verified owner recorded at acceptance, if any.
    pub owner: Option<[u8; 32]>,
    /// Grant generation stored at acceptance for a virtual issuer.
    pub grant_generation: Option<i64>,
}

/// Small fixed floor (10 ms) added to the back-projection drift margin.
const BASE_DRIFT_MARGIN_NANOS: u128 = 10_000_000;
/// Single source of truth for the maximum NIP-SL schedule horizon (120 days, in seconds).
pub const MAX_NOT_BEFORE_DELTA_SECS: i64 = 120 * 24 * 60 * 60;
/// Single source of truth for the NIP-SL release window (15 minutes, in seconds).
/// Shared between `buzz-relay` (enforcement + NIP-11 descriptor) and `buzz-db`.
pub const RELEASE_WINDOW_SECS: i64 = 15 * 60;
/// Maximum age of a per-process monotonic-to-storage clock calibration anchor
/// before admission falls back to in-transaction back-projection.
pub const STORAGE_CLOCK_ANCHOR_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(120);
/// Maximum rows deleted per `DELETE ... USING UNNEST` statement so Postgres
/// keeps runtime partition pruning on `events` instead of switching to a
/// cross-partition hash join.
const DELETE_EVENTS_BATCH_CHUNK: usize = 50;
/// Maximum rows expired per short transaction in [`expire_in_transaction`].
const EXPIRE_BATCH_LIMIT: i64 = 500;
/// Maximum retention batches drained per community on a single sweep pass.
const MAX_EXPIRE_BATCHES_PER_PASS: usize = 20;

/// One per-process calibration sample pairing a Postgres `clock_timestamp()`
/// reading with the local monotonic `Instant` captured right after the read
/// returned.
///
/// Projecting an admission instant `admitted_at_mono` against a fresh anchor
/// freezes the session's storage-clock admission timestamp at admission with a
/// small constant early bias (`ceil(|delta| * 500 ppm) + 10ms`, `<= 70 ms`
/// within [`STORAGE_CLOCK_ANCHOR_MAX_AGE`]) so long-lived sessions never drift
/// backward across an earlier disconnect record as they age.
#[derive(Clone, Copy, Debug)]
pub struct StorageClockAnchor {
    /// Postgres `clock_timestamp()` sampled at calibration (`(secs, nanos)`).
    pub storage_time: (i64, i32),
    /// Local monotonic instant captured immediately after the DB read returned.
    pub mono_after: std::time::Instant,
}

impl StorageClockAnchor {
    /// Project a local monotonic admission instant onto Postgres's storage
    /// clock, biased conservatively early by `ceil(|delta| * 500 ppm) + 10ms`.
    /// Returns `None` when `admitted_at_mono` is farther than
    /// [`STORAGE_CLOCK_ANCHOR_MAX_AGE`] from this anchor.
    pub fn project_admission_time(
        self,
        admitted_at_mono: std::time::Instant,
    ) -> Option<(i64, i32)> {
        let (forward, delta) = if admitted_at_mono >= self.mono_after {
            (true, admitted_at_mono.duration_since(self.mono_after))
        } else {
            (false, self.mono_after.duration_since(admitted_at_mono))
        };
        if delta > STORAGE_CLOCK_ANCHOR_MAX_AGE {
            return None;
        }
        let delta_ns = delta.as_nanos();
        let margin_ns = delta_ns
            .div_ceil(2_000)
            .saturating_add(BASE_DRIFT_MARGIN_NANOS);
        let base_ns = i128::from(self.storage_time.0)
            .saturating_mul(1_000_000_000)
            .saturating_add(i128::from(self.storage_time.1));
        let projected_ns = if forward {
            base_ns
                .saturating_add(delta_ns.min(i128::MAX as u128) as i128)
                .saturating_sub(margin_ns.min(i128::MAX as u128) as i128)
        } else {
            base_ns
                .saturating_sub(delta_ns.min(i128::MAX as u128) as i128)
                .saturating_sub(margin_ns.min(i128::MAX as u128) as i128)
        };
        let secs = projected_ns.div_euclid(1_000_000_000) as i64;
        let nanos = projected_ns.rem_euclid(1_000_000_000) as i32;
        Some((secs, nanos))
    }
}

/// Reconstruct a session or request's storage-clock admission instant from
/// Postgres `storage_now` and the local monotonic `elapsed` duration since
/// admission, biased conservatively early by `ceil(elapsed * 500 ppm) + 10ms`.
pub fn reconstruct_admission_time(
    storage_now: (i64, i32),
    elapsed: std::time::Duration,
) -> (i64, i32) {
    let elapsed_ns = elapsed.as_nanos();
    let slew_ns = elapsed_ns.div_ceil(2_000);
    let total_back_ns = elapsed_ns
        .saturating_add(slew_ns)
        .saturating_add(BASE_DRIFT_MARGIN_NANOS);
    let now_ns = i128::from(storage_now.0)
        .saturating_mul(1_000_000_000)
        .saturating_add(i128::from(storage_now.1));
    let admitted_ns = now_ns.saturating_sub(total_back_ns.min(i128::MAX as u128) as i128);
    let secs = admitted_ns.div_euclid(1_000_000_000) as i64;
    let nanos = admitted_ns.rem_euclid(1_000_000_000) as i32;
    (secs, nanos)
}

/// A validated instruction to store at its address.
#[derive(Clone, Copy, Debug)]
pub struct ScheduleInstruction<'a> {
    /// The signed kind:30360 event.
    pub event: &'a Event,
    /// Its `d` tag.
    pub schedule_id: &'a str,
    /// Its `generation` tag.
    pub generation: i64,
    /// What the active form adds; `None` for the cancel form.
    pub active: Option<ActiveSchedule>,
    /// NIP-FI admission context, if the session/request was admitted under NIP-FI.
    pub nip_fi: Option<NipFiAdmissionContext<'a>>,
    /// Disconnect mode namespaces enforced by this pod (`['enforce']`, or
    /// `['enforce', 'shadow']` on enforce pods with shadow bridge enabled).
    pub disconnect_modes: &'a [NipFiDisconnectMode],
    /// Pending schedules one author may hold in a community, and ended
    /// instructions the relay keeps for that author.
    pub max_pending: i32,
}

/// How `scheduled_sends.owner` was established at acceptance.
///
/// Release-time relay membership (`ViaOwner`) honors `owner` only when it was
/// cryptographically proven at acceptance — always for [`Self::NipFi`], and
/// only while `allow_nip_oa_auth` is enabled for [`Self::NipOa`] — matching
/// live-post enforcement. Owners populated from `users.agent_owner_pubkey`
/// without a proven token or NIP-OA tag record [`Self::None`] so they still
/// enforce ban/mute/disconnect checks without granting `ViaOwner` membership.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OwnerProvenance {
    /// Owner absent or loaded from `users.agent_owner_pubkey` without proof at acceptance.
    #[default]
    None,
    /// Owner supplied directly by the admitting NIP-FI assertion.
    NipFi,
    /// Owner proven by a verified NIP-OA `auth` tag at acceptance.
    NipOa,
}

impl OwnerProvenance {
    /// Wire/DB representation stored in `scheduled_sends.owner_provenance`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NipFi => "nip_fi",
            Self::NipOa => "nip_oa",
        }
    }

    /// Parse `scheduled_sends.owner_provenance`, failing closed to [`Self::None`]
    /// on any unrecognized value.
    pub fn from_db_str(value: &str) -> Self {
        match value {
            "nip_fi" => Self::NipFi,
            "nip_oa" => Self::NipOa,
            _ => Self::None,
        }
    }

    /// Clamp provenance to satisfy `scheduled_sends_owner_provenance_complete`.
    fn clamped(self, has_owner: bool, has_issuer: bool) -> Self {
        match self {
            Self::NipFi if has_owner && has_issuer => Self::NipFi,
            Self::NipOa if has_owner => Self::NipOa,
            _ => Self::None,
        }
    }
}

/// What an active instruction records beside its event.
#[derive(Clone, Copy, Debug)]
pub struct ActiveSchedule {
    /// Release time, seconds.
    pub not_before: i64,
    /// Channel the message is addressed to.
    pub channel_id: Uuid,
    /// The owner recorded for an agent author at acceptance, if any.
    pub owner: Option<[u8; 32]>,
    /// How `owner` was proven at acceptance (NIP-FI token, NIP-OA tag, or none).
    pub owner_provenance: OwnerProvenance,
}

/// What became of an instruction offered to [`Db::store_schedule_instruction`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstructionOutcome {
    /// Stored as the new head of its address.
    Stored,
    /// It already is the head of its address.
    Duplicate,
    /// The schedule at this address has ended.
    Ended,
    /// Its generation is not the stored generation plus one.
    StaleGeneration,
    /// It does not sort after the stored instruction.
    StaleReplacement,
    /// A cancel names an address that holds no schedule.
    NoSuchSchedule,
    /// The author already holds the maximum of pending schedules.
    QuotaExceeded,
    /// A durable NIP-FI disconnect record fences the admitting session/request.
    Disconnected,
}

/// Outcome of [`Db::cancel_disconnected_schedules`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DisconnectSweepOutcome {
    /// Number of pending scheduled sends cancelled in this batch.
    pub cancelled: u64,
    /// Highest `(recorded_at_secs, recorded_at_nanos)` visible in
    /// `nip_fi_disconnects` for the queried modes when the sweep began (`None` if empty).
    pub max_recorded: Option<(i64, i32)>,
    /// Whether the query returned fewer than `limit` candidate rows (so no
    /// additional matching schedules remain in this snapshot).
    pub drained: bool,
}

impl InstructionOutcome {
    /// What the stored `head` of an address already decides about an
    /// instruction, or `None` when the instruction may be written over it.
    ///
    /// [`Db::store_schedule_instruction`] applies this to the head it reads in
    /// its transaction. A caller may apply it to [`Db::schedule_head`] first,
    /// to refuse an instruction before it does more expensive work.
    pub fn decided_by_head(
        head: Option<&ScheduleHead>,
        event: &Event,
        generation: i64,
        active: bool,
    ) -> Option<Self> {
        let Some(head) = head else {
            return match (active, generation) {
                (false, _) => Some(Self::NoSuchSchedule),
                (true, 1) => None,
                (true, _) => Some(Self::StaleGeneration),
            };
        };
        if head.instruction_stored && head.instruction_id == event.id.as_bytes() {
            Some(Self::Duplicate)
        } else if head.state != "pending" {
            Some(Self::Ended)
        } else if generation != head.generation + 1 {
            Some(Self::StaleGeneration)
        } else if !replaces(event, head) {
            Some(Self::StaleReplacement)
        } else {
            None
        }
    }
}

/// A pending schedule whose release time has come.
#[derive(Clone, Debug)]
pub struct DueSchedule {
    /// Community that owns the schedule.
    pub community_id: CommunityId,
    /// Normalized host mapped to that community.
    pub host: String,
    /// Whether the community currently stores `requires_nip_fi = true`.
    pub community_requires_nip_fi: bool,
    /// Author key.
    pub author: Vec<u8>,
    /// Schedule address.
    pub schedule_id: String,
    /// Generation to release.
    pub generation: i64,
    /// Release time, seconds.
    pub not_before: i64,
    /// ID of the stored instruction.
    pub instruction_id: Vec<u8>,
    /// `created_at` of the stored instruction (seconds), for partition-pruned lookup.
    pub instruction_created_at: i64,
    /// Owner recorded at acceptance for an agent author, if any.
    pub owner: Option<Vec<u8>>,
    /// How `owner` was proven at acceptance (so release-time membership honors
    /// `ViaOwner` only for proven NIP-FI or NIP-OA credentials, matching live
    /// posts).
    pub owner_provenance: OwnerProvenance,
    /// Admitting NIP-FI issuer, if accepted under NIP-FI.
    pub issuer: Option<String>,
    /// Verified NIP-FI assertion `iat` (seconds), if any.
    pub iat_secs: Option<i64>,
    /// Verified NIP-FI assertion `iat` (nanoseconds), if any.
    pub iat_nanos: Option<i32>,
    /// Reconstructed storage-clock admission time (seconds), if any.
    pub admitted_at_secs: Option<i64>,
    /// Reconstructed storage-clock admission time (nanoseconds), if any.
    pub admitted_at_nanos: Option<i32>,
    /// Virtual-issuer grant generation captured at acceptance, if any.
    pub virtual_grant_generation: Option<i64>,
}

/// A schedule the relay cancelled whose status is not stored yet.
#[derive(Clone, Debug)]
pub struct UnpublishedCancellation {
    /// Community that owns the schedule.
    pub community_id: CommunityId,
    /// Normalized host mapped to that community.
    pub host: String,
    /// Author key.
    pub author: Vec<u8>,
    /// Schedule address.
    pub schedule_id: String,
    /// Generation that was cancelled.
    pub generation: i64,
    /// Why the relay cancelled it.
    pub reason: String,
    /// Unix timestamp (seconds) when the send was cancelled; status `created_at`
    /// must be `>= ended_at` (NIP-SL §Status).
    pub ended_at: i64,
}

/// One pending generation of one schedule, as a release addresses it.
#[derive(Clone, Copy, Debug)]
pub struct PendingSchedule<'a> {
    /// Author key.
    pub author: &'a [u8],
    /// Schedule address.
    pub schedule_id: &'a str,
    /// Generation the release read.
    pub generation: i64,
}

fn timestamp(secs: i64) -> Result<DateTime<chrono::Utc>> {
    DateTime::from_timestamp(secs, 0).ok_or(DbError::InvalidTimestamp(secs))
}

fn head_from_row(row: &sqlx::postgres::PgRow) -> Result<ScheduleHead> {
    Ok(ScheduleHead {
        generation: row.try_get("generation")?,
        state: row.try_get("state")?,
        instruction_id: row.try_get("instruction_id")?,
        instruction_created_at: row.try_get("instruction_created_at")?,
        instruction_stored: row.try_get("instruction_stored")?,
    })
}

/// Sorts before every author key in the due-schedule cursor.
const NO_AUTHOR: &[u8] = &[];

/// Delete one stored schedule event by its primary key.
async fn delete_schedule_event(
    tx: &mut CommunityTx,
    kind: u32,
    id: &[u8],
    created_at: i64,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM events WHERE community_id = $1 AND created_at = $2 AND id = $3 AND kind = $4",
    )
    .bind(tx.community().as_uuid())
    .bind(timestamp(created_at)?)
    .bind(id)
    .bind(kind as i32)
    .execute(tx.conn())
    .await?;
    if kind == KIND_SCHEDULE_STATUS {
        let gone: Vec<MentionRow> = sqlx::query_as(
            "DELETE FROM event_mentions WHERE community_id = $1 AND event_id = $2 \
             RETURNING event_id, event_created_at, channel_id, pubkey_hex",
        )
        .bind(tx.community().as_uuid())
        .bind(id)
        .fetch_all(tx.conn())
        .await?;
        stage_removed_status_events(tx, gone).await?;
    }
    Ok(())
}

/// Queue the per-user index cleanup of the status events whose mention rows
/// were just deleted. Status events belong to no channel.
async fn stage_removed_status_events(tx: &mut CommunityTx, gone: Vec<MentionRow>) -> Result<()> {
    let removed: Vec<_> = crate::user_mentions::removed_from_rows(gone)
        .into_iter()
        .map(|removed| crate::user_mentions::Removed {
            channel_id: None,
            ..removed
        })
        .collect();
    crate::user_mentions::stage_removed(tx, &removed).await
}

/// Set-based batch deletion of stored schedule events by `(community_id,
/// created_at, id, kind)` chunked to [`DELETE_EVENTS_BATCH_CHUNK`] rows so
/// Postgres keeps runtime monthly partition pruning (nested loop) instead of
/// switching to a cross-partition hash join on large batches.
async fn delete_schedule_events_batch(
    tx: &mut CommunityTx,
    kind: u32,
    ids: &[Vec<u8>],
    created_ats: &[DateTime<chrono::Utc>],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    for (id_chunk, ts_chunk) in ids
        .chunks(DELETE_EVENTS_BATCH_CHUNK)
        .zip(created_ats.chunks(DELETE_EVENTS_BATCH_CHUNK))
    {
        sqlx::query(
            "DELETE FROM events e \
             USING UNNEST($2::bytea[], $3::timestamptz[]) AS d(id, created_at) \
             WHERE e.community_id = $1 AND e.created_at = d.created_at \
               AND e.id = d.id AND e.kind = $4",
        )
        .bind(tx.community().as_uuid())
        .bind(id_chunk)
        .bind(ts_chunk)
        .bind(kind as i32)
        .execute(tx.conn())
        .await?;
    }
    if kind == KIND_SCHEDULE_STATUS {
        let gone: Vec<MentionRow> = sqlx::query_as(
            "DELETE FROM event_mentions WHERE community_id = $1 AND event_id = ANY($2) \
             RETURNING event_id, event_created_at, channel_id, pubkey_hex",
        )
        .bind(tx.community().as_uuid())
        .bind(ids)
        .fetch_all(tx.conn())
        .await?;
        stage_removed_status_events(tx, gone).await?;
    }
    Ok(())
}

/// Delete the stored `kind:30360` instruction event for each returned row in
/// one set-based batch statement.
async fn delete_instruction_rows(
    tx: &mut CommunityTx,
    rows: &[sqlx::postgres::PgRow],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(rows.len());
    let mut created_ats = Vec::with_capacity(rows.len());
    for row in rows {
        ids.push(row.try_get::<Vec<u8>, _>("instruction_id")?);
        created_ats.push(timestamp(row.try_get::<i64, _>("instruction_created_at")?)?);
    }
    delete_schedule_events_batch(tx, KIND_SCHEDULE_INSTRUCTION, &ids, &created_ats).await
}

/// Store a schedule event, which no other writer stores.
async fn insert_schedule_event(tx: &mut CommunityTx, event: &Event) -> Result<()> {
    let (_, inserted) = crate::event::insert_event_in_transaction(tx, event, None).await?;
    if inserted {
        // Status events (`kind:30361`) carry `["p", "<author>"]` and are read
        // via `#p` (`INNER JOIN event_mentions`). Index mentions atomically
        // inside the same transaction so `#p` queries always see them.
        if u32::from(event.kind.as_u16()) == KIND_SCHEDULE_STATUS {
            crate::insert_mentions_in_transaction(tx, event, None).await?;
        }
        Ok(())
    } else {
        Err(DbError::InvalidData(
            "schedule event is already stored".to_string(),
        ))
    }
}

/// Whether `event` sorts after the stored instruction under NIP-01: a later
/// `created_at`, or the same second and a lexically lower id.
fn replaces(event: &Event, head: &ScheduleHead) -> bool {
    let created_at = event.created_at.as_secs() as i64;
    created_at > head.instruction_created_at
        || (created_at == head.instruction_created_at
            && event.id.as_bytes().as_slice() < head.instruction_id.as_slice())
}

/// Keep at most `max` ended instructions of `author`: erase those of the
/// schedules that ended earliest. Their addresses stay closed.
///
/// Locks rows in primary-key order `(community_id, author, schedule_id)` so
/// concurrent retention sweeps cannot deadlock with per-author trims.
/// Callers MUST hold [`lock_author_schedules`] so concurrent ends cannot exceed
/// `max`.
async fn trim_ended_instructions(tx: &mut CommunityTx, author: &[u8], max: i32) -> Result<()> {
    let erased = sqlx::query(
        "WITH targets AS ( \
             SELECT schedule_id FROM scheduled_sends \
             WHERE community_id = $1 AND author = $2 AND instruction_stored \
               AND state <> 'pending' \
             ORDER BY ended_at DESC, schedule_id OFFSET $3 \
         ), \
         locked AS ( \
             SELECT s.community_id, s.author, s.schedule_id \
             FROM scheduled_sends s \
             JOIN targets t ON s.schedule_id = t.schedule_id \
             WHERE s.community_id = $1 AND s.author = $2 AND s.instruction_stored \
             ORDER BY s.community_id, s.author, s.schedule_id \
             FOR UPDATE \
         ) \
         UPDATE scheduled_sends s SET instruction_stored = false \
         FROM locked \
         WHERE s.community_id = locked.community_id \
           AND s.author = locked.author \
           AND s.schedule_id = locked.schedule_id \
         RETURNING s.instruction_id, s.instruction_created_at",
    )
    .bind(tx.community().as_uuid())
    .bind(author)
    .bind(i64::from(max))
    .fetch_all(tx.conn())
    .await?;
    delete_instruction_rows(tx, &erased).await
}

pub(super) async fn lock_author_schedules(tx: &mut CommunityTx, author: &[u8]) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
             hashtextextended('buzz_scheduled_sends:' || $1::text || ':' || encode($2, 'hex'), 0))",
    )
    .bind(tx.community().as_uuid())
    .bind(author)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Whether any durable NIP-FI disconnect record in `modes` fences an admission
/// with `(issuer, iat, admitted_at)` for `author` or `owner`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn is_admission_fenced(
    conn: &mut sqlx::PgConnection,
    modes: &[NipFiDisconnectMode],
    issuer: &str,
    iat_secs: i64,
    iat_nanos: i32,
    admitted_at_secs: i64,
    admitted_at_nanos: i32,
    author: &[u8; 32],
    owner: Option<[u8; 32]>,
) -> Result<bool> {
    if modes.is_empty() {
        return Ok(false);
    }
    let mode_strs: Vec<&str> = modes.iter().map(|m| m.as_str()).collect();
    let mut targets: Vec<&[u8]> = Vec::with_capacity(2);
    targets.push(author.as_slice());
    if let Some(ref owner) = owner {
        if owner != author {
            targets.push(owner.as_slice());
        }
    }
    // scope-lint: manual: nip_fi_disconnects is operator-global (no community_id); macro builds predicate only
    let fenced: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS( \
             SELECT 1 FROM nip_fi_disconnects \
             WHERE mode = ANY($1) \
               AND issuer = $2 \
               AND target_pubkey = ANY($3) \
               AND ",
        nip_fi_fence_sql!("", "$4", "$5", "$6", "$7"),
        " )"
    ))
    .bind(&mode_strs)
    .bind(issuer)
    .bind(&targets)
    .bind(iat_secs)
    .bind(iat_nanos)
    .bind(admitted_at_secs)
    .bind(admitted_at_nanos)
    .fetch_one(conn)
    .await?;
    Ok(fenced)
}

/// Whether a virtual-issuer admission lost its grant: the principal (the
/// recorded owner of an agent, else the author) no longer holds a grant in
/// the transaction's community carrying `generation`. Locks the grant row
/// `FOR SHARE`, so a removal serializes with this transaction. Expiry plays
/// no part.
pub(super) async fn is_grant_withdrawn(
    tx: &mut CommunityTx,
    generation: Option<i64>,
    author: &[u8; 32],
    owner: Option<[u8; 32]>,
) -> Result<bool> {
    let Some(generation) = generation else {
        return Ok(false);
    };
    let principal = owner.as_ref().unwrap_or(author);
    let community = tx.community();
    Ok(!virtual_grant_is_current(tx.conn(), community, principal, generation).await?)
}

/// Whether the verified assertion's earliest upstream authority deadline has
/// been reached on the shared storage clock (`now >= deadline`). Equality is
/// expired per NIP-FI.
pub(super) async fn is_authority_expired(
    conn: &mut sqlx::PgConnection,
    deadline: Option<(i64, i32)>,
) -> Result<bool> {
    let Some((deadline_secs, deadline_nanos)) = deadline else {
        return Ok(false);
    };
    let (_, now_secs, now_nanos) = storage_clock_now_on(conn).await?;
    Ok((now_secs, now_nanos) >= (deadline_secs, deadline_nanos))
}

/// Write `instruction` over the locked head of its address.
///
/// Returns `(outcome, should_commit)`: `should_commit` is true when the
/// instruction was stored OR when a fenced-but-unswept pending head was
/// durably cancelled as `disconnected` inside this transaction.
async fn write_instruction(
    tx: &mut CommunityTx,
    instruction: &ScheduleInstruction<'_>,
    now: i64,
) -> Result<(InstructionOutcome, bool)> {
    let community = tx.community();
    let event = instruction.event;
    let author = event.pubkey.to_bytes();
    let id = event.id.as_bytes().as_slice();
    let created_at = event.created_at.as_secs() as i64;
    lock_author_schedules(tx, &author).await?;
    if super::agent_key_revocation::revoked(tx, &author).await? {
        return Ok((InstructionOutcome::Disconnected, false));
    }

    let head_row = sqlx::query(
        "SELECT generation, state, instruction_id, instruction_created_at, instruction_stored, \
                issuer, owner, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos, \
                virtual_grant_generation \
         FROM scheduled_sends \
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
         FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(author.as_slice())
    .bind(instruction.schedule_id)
    .fetch_optional(tx.conn())
    .await?;

    let head = head_row.as_ref().map(head_from_row).transpose()?;

    if let Some(refusal) = InstructionOutcome::decided_by_head(
        head.as_ref(),
        event,
        instruction.generation,
        instruction.active.is_some(),
    ) {
        return Ok((refusal, false));
    }

    // NIP-SL check 12 (applies to both active instructions and cancels):
    // reconstruct `T0` on Postgres's storage clock inside this transaction and
    // refuse if any durable disconnect record already fences the admission.
    // Even if a disconnect commits concurrently without blocking this write,
    // `admitted_at <= recorded_at` holds on the shared storage clock so the
    // disconnect sweep and release-time check cancel it before execution.
    let grant_generation = instruction.nip_fi.and_then(|fi| fi.grant_generation);
    let (issuer, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos) =
        if let Some(fi) = instruction.nip_fi {
            let (admitted_secs, admitted_nanos) = fi.admission.on_storage_clock(tx.conn()).await?;
            let owner = fi
                .admission_owner
                .or_else(|| instruction.active.and_then(|a| a.owner));
            if is_admission_fenced(
                tx.conn(),
                instruction.disconnect_modes,
                fi.issuer,
                fi.iat_secs,
                fi.iat_nanos,
                admitted_secs,
                admitted_nanos,
                &author,
                owner,
            )
            .await?
                || is_grant_withdrawn(tx, fi.grant_generation, &author, owner).await?
                || is_authority_expired(tx.conn(), fi.authority_deadline).await?
            {
                return Ok((InstructionOutcome::Disconnected, false));
            }
            (
                Some(fi.issuer),
                Some(fi.iat_secs),
                Some(fi.iat_nanos),
                Some(admitted_secs),
                Some(admitted_nanos),
            )
        } else {
            (None, None, None, None, None)
        };

    // If an existing pending send is already fenced by a disconnect record that
    // the background sweep has not yet cancelled, a fresh valid login MUST NOT
    // replace it ("a cancelled action stays cancelled"): cancel it durably now
    // and refuse the replacement as `Ended`.
    if let (Some(row), Some(stored_head)) = (head_row.as_ref(), head.as_ref()) {
        if stored_head.state == "pending" {
            let stored_issuer: Option<String> = row.try_get("issuer")?;
            let stored_iat_secs: Option<i64> = row.try_get("iat_secs")?;
            let stored_iat_nanos: Option<i32> = row.try_get("iat_nanos")?;
            let stored_adm_secs: Option<i64> = row.try_get("admitted_at_secs")?;
            let stored_adm_nanos: Option<i32> = row.try_get("admitted_at_nanos")?;
            let stored_owner: Option<[u8; 32]> = row
                .try_get::<Option<Vec<u8>>, _>("owner")?
                .and_then(|bytes| bytes.try_into().ok());
            let stored_grant: Option<i64> = row.try_get("virtual_grant_generation")?;
            if let (Some(s_iss), Some(s_iat_s), Some(s_iat_n), Some(s_adm_s), Some(s_adm_n)) = (
                stored_issuer.as_deref(),
                stored_iat_secs,
                stored_iat_nanos,
                stored_adm_secs,
                stored_adm_nanos,
            ) {
                if is_admission_fenced(
                    tx.conn(),
                    instruction.disconnect_modes,
                    s_iss,
                    s_iat_s,
                    s_iat_n,
                    s_adm_s,
                    s_adm_n,
                    &author,
                    stored_owner,
                )
                .await?
                    || is_grant_withdrawn(tx, stored_grant, &author, stored_owner).await?
                {
                    cancel_schedules_in_transaction(
                        tx,
                        CancelTarget::Schedule {
                            author: author.as_slice(),
                            schedule_id: instruction.schedule_id,
                            generation: stored_head.generation,
                        },
                        "disconnected",
                        now,
                    )
                    .await?;
                    return Ok((InstructionOutcome::Ended, true));
                }
            }
        }
    }

    let Some(head) = head else {
        let Some(active) = instruction.active else {
            return Ok((InstructionOutcome::NoSuchSchedule, false));
        };
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM scheduled_sends \
             WHERE community_id = $1 AND author = $2 AND state = 'pending'",
        )
        .bind(community.as_uuid())
        .bind(author.as_slice())
        .fetch_one(tx.conn())
        .await?;
        if pending >= i64::from(instruction.max_pending) {
            return Ok((InstructionOutcome::QuotaExceeded, false));
        }
        let owner_provenance = active
            .owner_provenance
            .clamped(active.owner.is_some(), issuer.is_some());
        sqlx::query(
            "INSERT INTO scheduled_sends (community_id, author, schedule_id, generation, state, \
                 not_before, instruction_id, instruction_created_at, instruction_stored, \
                 channel_id, issuer, iat_secs, iat_nanos, admitted_at_secs, admitted_at_nanos, \
                 owner, owner_provenance, virtual_grant_generation) \
             VALUES ($1, $2, $3, 1, 'pending', $4, $5, $6, true, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(community.as_uuid())
        .bind(author.as_slice())
        .bind(instruction.schedule_id)
        .bind(active.not_before)
        .bind(id)
        .bind(created_at)
        .bind(active.channel_id)
        .bind(issuer)
        .bind(iat_secs)
        .bind(iat_nanos)
        .bind(admitted_at_secs)
        .bind(admitted_at_nanos)
        .bind(active.owner.as_ref().map(<[u8; 32]>::as_slice))
        .bind(owner_provenance.as_str())
        .bind(grant_generation)
        .execute(tx.conn())
        .await?;
        insert_schedule_event(tx, event).await?;
        return Ok((InstructionOutcome::Stored, true));
    };

    // Row is locked FOR UPDATE and verified pending at `head.generation`.
    let replaced = match instruction.active {
        Some(active) => {
            let owner_provenance = active
                .owner_provenance
                .clamped(active.owner.is_some(), issuer.is_some());
            sqlx::query(
                "UPDATE scheduled_sends SET generation = $5, not_before = $6, instruction_id = $7, \
                     instruction_created_at = $8, channel_id = $9, issuer = $10, iat_secs = $11, \
                     iat_nanos = $12, admitted_at_secs = $13, admitted_at_nanos = $14, \
                     owner = $15, owner_provenance = $16, virtual_grant_generation = $17, \
                     claimed_until = NULL \
                 WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
                   AND state = 'pending' AND generation = $4",
            )
            .bind(community.as_uuid())
            .bind(author.as_slice())
            .bind(instruction.schedule_id)
            .bind(head.generation)
            .bind(instruction.generation)
            .bind(active.not_before)
            .bind(id)
            .bind(created_at)
            .bind(active.channel_id)
            .bind(issuer)
            .bind(iat_secs)
            .bind(iat_nanos)
            .bind(admitted_at_secs)
            .bind(admitted_at_nanos)
            .bind(active.owner.as_ref().map(<[u8; 32]>::as_slice))
            .bind(owner_provenance.as_str())
            .bind(grant_generation)
        }
        None => sqlx::query(
            "UPDATE scheduled_sends SET generation = $5, state = 'author_cancelled', \
                 instruction_id = $6, instruction_created_at = $7, channel_id = NULL, \
                 ended_at = $8 \
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
               AND state = 'pending' AND generation = $4",
        )
        .bind(community.as_uuid())
        .bind(author.as_slice())
        .bind(instruction.schedule_id)
        .bind(head.generation)
        .bind(instruction.generation)
        .bind(id)
        .bind(created_at)
        .bind(now),
    }
    .execute(tx.conn())
    .await?
    .rows_affected();
    if replaced != 1 {
        return Err(DbError::InvalidData(
            "locked schedule row did not update".to_string(),
        ));
    }
    delete_schedule_event(
        tx,
        KIND_SCHEDULE_INSTRUCTION,
        &head.instruction_id,
        head.instruction_created_at,
    )
    .await?;
    insert_schedule_event(tx, event).await?;
    if instruction.active.is_none() {
        trim_ended_instructions(tx, &author, instruction.max_pending).await?;
    }
    Ok((InstructionOutcome::Stored, true))
}

/// End a pending generation and store its status, returning `false` when the
/// schedule is no longer pending at that generation (or when `release_window`
/// is supplied and `now > not_before + release_window`).
#[allow(clippy::too_many_arguments)]
async fn end_pending(
    tx: &mut CommunityTx,
    schedule: &PendingSchedule<'_>,
    state: &str,
    reason: Option<&str>,
    status: &Event,
    keep_instruction: bool,
    now: i64,
    release_window: Option<i64>,
) -> Result<bool> {
    let ended = sqlx::query(
        "UPDATE scheduled_sends SET state = $5, reason = $6, channel_id = NULL, \
             ended_at = $7, status_id = $8, status_created_at = $9, \
             instruction_stored = $10 \
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
           AND state = 'pending' AND generation = $4 \
           AND ($11::bigint IS NULL OR $7 <= not_before + $11) \
         RETURNING instruction_id, instruction_created_at",
    )
    .bind(tx.community().as_uuid())
    .bind(schedule.author)
    .bind(schedule.schedule_id)
    .bind(schedule.generation)
    .bind(state)
    .bind(reason)
    .bind(now)
    .bind(status.id.as_bytes().as_slice())
    .bind(status.created_at.as_secs() as i64)
    .bind(keep_instruction)
    .bind(release_window)
    .fetch_optional(tx.conn())
    .await?;
    let Some(ended) = ended else {
        return Ok(false);
    };
    if !keep_instruction {
        let id: Vec<u8> = ended.try_get("instruction_id")?;
        delete_schedule_event(
            tx,
            KIND_SCHEDULE_INSTRUCTION,
            &id,
            ended.try_get("instruction_created_at")?,
        )
        .await?;
    }
    insert_schedule_event(tx, status).await?;
    Ok(true)
}

/// Which pending schedules of a community the relay cancels.
#[derive(Clone, Copy, Debug)]
pub enum CancelTarget<'a> {
    /// Those a key authored and those of the agents it owns.
    Pubkey(&'a [u8]),
    /// Those addressed to this channel.
    Channel(Uuid),
    /// One specific pending generation of a schedule (for release-time NIP-FI
    /// disconnect recheck).
    Schedule {
        /// Author key.
        author: &'a [u8],
        /// Schedule address.
        schedule_id: &'a str,
        /// Pending generation that was found fenced; prevents cancelling a newer
        /// post-disconnect replacement generation.
        generation: i64,
    },
}

macro_rules! bulk_cancel_sql {
    ($predicate:expr, $reason_param:literal, $now_param:literal) => {
        // scope-lint: manual: locked CTE filters scheduled_sends by community_id = $1 and UPDATE joins on locked.community_id
        concat!(
            "WITH locked AS ( \
                 SELECT community_id, author, schedule_id FROM scheduled_sends \
                 WHERE community_id = $1 AND state = 'pending'",
            $predicate,
            " ORDER BY author, schedule_id FOR UPDATE \
             ) \
             UPDATE scheduled_sends s \
             SET state = 'cancelled', reason = ",
            $reason_param,
            ", channel_id = NULL, claimed_until = NULL, ended_at = ",
            $now_param,
            ", instruction_stored = false \
             FROM locked \
             WHERE s.community_id = locked.community_id \
               AND s.author = locked.author \
               AND s.schedule_id = locked.schedule_id \
             RETURNING s.instruction_id, s.instruction_created_at"
        )
    };
}

/// Cancel the pending schedules `target` selects, in the caller's transaction,
/// and erase their instructions. Returns how many were cancelled. Their
/// statuses are stored later ([`Db::schedules_awaiting_status`]).
///
/// Bulk targets acquire row locks in deterministic `(author, schedule_id)` PK
/// order so overlapping cancellations (e.g., channel deletion racing a ban)
/// cannot deadlock with `40P01`.
///
/// Call it in the transaction that records the ban or channel deletion, so
/// that the cancellation and its cause are one change.
pub async fn cancel_schedules_in_transaction(
    tx: &mut CommunityTx,
    target: CancelTarget<'_>,
    reason: &str,
    now: i64,
) -> Result<u64> {
    let community = *tx.community().as_uuid();
    let cancelled = match target {
        CancelTarget::Pubkey(pubkey) => {
            // scope-lint: manual: bulk_cancel_sql! binds community_id = $1 from CommunityTx
            sqlx::query(bulk_cancel_sql!(
                " AND (author = $2 OR owner = $2)",
                "$3",
                "$4"
            ))
            .bind(community)
            .bind(pubkey)
            .bind(reason)
            .bind(now)
            .fetch_all(tx.conn())
            .await?
        }
        CancelTarget::Channel(channel_id) => {
            // scope-lint: manual: bulk_cancel_sql! binds community_id = $1 from CommunityTx
            sqlx::query(bulk_cancel_sql!(" AND channel_id = $2", "$3", "$4"))
                .bind(community)
                .bind(channel_id)
                .bind(reason)
                .bind(now)
                .fetch_all(tx.conn())
                .await?
        }
        CancelTarget::Schedule {
            author,
            schedule_id,
            generation,
        } => {
            sqlx::query(
                "UPDATE scheduled_sends \
                 SET state = 'cancelled', reason = $5, channel_id = NULL, \
                     claimed_until = NULL, ended_at = $6, instruction_stored = false \
                 WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
                   AND state = 'pending' AND generation = $4 \
                 RETURNING instruction_id, instruction_created_at",
            )
            .bind(community)
            .bind(author)
            .bind(schedule_id)
            .bind(generation)
            .bind(reason)
            .bind(now)
            .fetch_all(tx.conn())
            .await?
        }
    };
    delete_instruction_rows(tx, &cancelled).await?;
    Ok(cancelled.len() as u64)
}

/// End a pending schedule as `sent` in the caller's transaction, which has
/// already stored its message. That message does not move its author's read
/// position, since they may be away when it is sent.
///
/// If `due_nip_fi` is present, acquires shared per-`(issuer, target)` advisory
/// locks and re-checks `nip_fi_disconnects` inside the same transaction,
/// serializing against [`Db::claim_nip_fi_disconnect`] so no release can
/// commit after a disconnect answers `200` and no schedule in a community that
/// later aborts deletion back to `active` can release.
///
/// Locks the pending `scheduled_sends` row `FOR UPDATE` BEFORE invoking
/// `sample_and_sign`, so the commit timestamp and signed `sent` status are
/// sampled after every blocking lock wait (message insert, channel TTL/row
/// lock, NIP-FI shared locks, and schedule row lock) and `status.created_at`
/// always equals `ended_at`. Returns [`MarkSentOutcome::WindowExpired`] when
/// the post-lock timestamp exceeds `not_before + release_window`, or
/// [`MarkSentOutcome::AlreadyEnded`] / [`MarkSentOutcome::Disconnected`] when
/// the caller must roll back.
pub async fn mark_schedule_sent_in_transaction<F>(
    tx: &mut CommunityTx,
    schedule: &PendingSchedule<'_>,
    due_nip_fi: Option<DueNipFi<'_>>,
    release_window: i64,
    sample_and_sign: F,
) -> Result<MarkSentOutcome>
where
    F: FnOnce() -> Result<(i64, Event)>,
{
    // A pending row is also locked by bulk cancellation. A release either
    // commits before that cancellation or loses its pending generation.
    if super::agent_key_revocation::revoked(tx, schedule.author).await? {
        return Ok(MarkSentOutcome::Disconnected);
    }
    if let Some(fi) = due_nip_fi {
        let author: [u8; 32] = schedule
            .author
            .try_into()
            .map_err(|_| DbError::InvalidData("schedule author must be 32 bytes".to_string()))?;
        lock_nip_fi_targets_shared(tx.conn(), fi.modes, fi.issuer, &author, fi.owner).await?;
        if is_admission_fenced(
            tx.conn(),
            fi.modes,
            fi.issuer,
            fi.iat_secs,
            fi.iat_nanos,
            fi.admitted_at_secs,
            fi.admitted_at_nanos,
            &author,
            fi.owner,
        )
        .await?
        {
            return Ok(MarkSentOutcome::Disconnected);
        }
        if is_grant_withdrawn(tx, fi.grant_generation, &author, fi.owner).await? {
            return Ok(MarkSentOutcome::Disconnected);
        }
    }
    let not_before: Option<i64> = sqlx::query_scalar(
        "SELECT not_before FROM scheduled_sends \
         WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
           AND state = 'pending' AND generation = $4 \
         FOR UPDATE",
    )
    .bind(tx.community().as_uuid())
    .bind(schedule.author)
    .bind(schedule.schedule_id)
    .bind(schedule.generation)
    .fetch_optional(tx.conn())
    .await?;
    let Some(not_before) = not_before else {
        return Ok(MarkSentOutcome::AlreadyEnded);
    };

    let (commit_now, status) = sample_and_sign()?;
    if commit_now > not_before.saturating_add(release_window) {
        return Ok(MarkSentOutcome::WindowExpired);
    }

    if end_pending(
        tx,
        schedule,
        "sent",
        None,
        &status,
        false,
        commit_now,
        Some(release_window),
    )
    .await?
    {
        crate::store::activity::released(tx, schedule.author);
        Ok(MarkSentOutcome::Sent(Box::new(status)))
    } else {
        Ok(MarkSentOutcome::AlreadyEnded)
    }
}

/// Remove a bounded batch (`EXPIRE_BATCH_LIMIT`) of what the retention periods
/// no longer keep in one community, using set-based `UNNEST` event deletions
/// so large post-burst expirations never run N+1 deletes or risk statement timeouts.
///
/// Locks rows in primary-key order `(community_id, author, schedule_id)` so
/// concurrent per-author trims cannot deadlock with retention sweeps.
async fn expire_in_transaction(
    tx: &mut CommunityTx,
    text_cutoff: i64,
    status_cutoff: i64,
) -> Result<(u64, bool)> {
    let community = tx.community();
    let erased = sqlx::query(
        "WITH targets AS ( \
             SELECT community_id, author, schedule_id FROM scheduled_sends \
             WHERE community_id = $1 AND instruction_stored \
               AND state IN ('failed', 'missed') AND ended_at <= $2 \
             ORDER BY ended_at ASC LIMIT $3 \
         ), \
         locked AS ( \
             SELECT s.community_id, s.author, s.schedule_id \
             FROM scheduled_sends s \
             JOIN targets t \
               ON s.community_id = t.community_id \
              AND s.author = t.author \
              AND s.schedule_id = t.schedule_id \
             WHERE s.instruction_stored \
             ORDER BY s.community_id, s.author, s.schedule_id \
             FOR UPDATE \
         ) \
         UPDATE scheduled_sends s SET instruction_stored = false \
         FROM locked \
         WHERE s.community_id = locked.community_id \
           AND s.author = locked.author \
           AND s.schedule_id = locked.schedule_id \
         RETURNING s.instruction_id, s.instruction_created_at",
    )
    .bind(community.as_uuid())
    .bind(text_cutoff)
    .bind(EXPIRE_BATCH_LIMIT)
    .fetch_all(tx.conn())
    .await?;
    let removed = sqlx::query(
        "WITH targets AS ( \
             SELECT community_id, author, schedule_id FROM scheduled_sends \
             WHERE community_id = $1 AND ended_at <= $2 \
               AND (status_created_at IS NULL OR status_created_at <= $2) \
               AND NOT (state = 'cancelled' AND status_id IS NULL) \
             ORDER BY ended_at ASC LIMIT $3 \
         ), \
         locked AS ( \
             SELECT s.community_id, s.author, s.schedule_id \
             FROM scheduled_sends s \
             JOIN targets t \
               ON s.community_id = t.community_id \
              AND s.author = t.author \
              AND s.schedule_id = t.schedule_id \
             ORDER BY s.community_id, s.author, s.schedule_id \
             FOR UPDATE \
         ) \
         DELETE FROM scheduled_sends s \
         USING locked \
         WHERE s.community_id = locked.community_id \
           AND s.author = locked.author \
           AND s.schedule_id = locked.schedule_id \
         RETURNING s.instruction_id, s.instruction_created_at, s.instruction_stored, \
                   s.status_id, s.status_created_at",
    )
    .bind(community.as_uuid())
    .bind(status_cutoff)
    .bind(EXPIRE_BATCH_LIMIT)
    .fetch_all(tx.conn())
    .await?;

    let mut instr_ids = Vec::with_capacity(erased.len() + removed.len());
    let mut instr_created = Vec::with_capacity(erased.len() + removed.len());
    for row in &erased {
        instr_ids.push(row.try_get::<Vec<u8>, _>("instruction_id")?);
        instr_created.push(timestamp(row.try_get::<i64, _>("instruction_created_at")?)?);
    }
    let mut status_ids = Vec::with_capacity(removed.len());
    let mut status_created = Vec::with_capacity(removed.len());
    for row in &removed {
        if row.try_get::<bool, _>("instruction_stored")? {
            instr_ids.push(row.try_get::<Vec<u8>, _>("instruction_id")?);
            instr_created.push(timestamp(row.try_get::<i64, _>("instruction_created_at")?)?);
        }
        let status: Option<Vec<u8>> = row.try_get("status_id")?;
        let created_at: Option<i64> = row.try_get("status_created_at")?;
        if let (Some(id), Some(created_at)) = (status, created_at) {
            status_ids.push(id);
            status_created.push(timestamp(created_at)?);
        }
    }
    delete_schedule_events_batch(tx, KIND_SCHEDULE_INSTRUCTION, &instr_ids, &instr_created).await?;
    delete_schedule_events_batch(tx, KIND_SCHEDULE_STATUS, &status_ids, &status_created).await?;
    let hit_limit =
        erased.len() as i64 >= EXPIRE_BATCH_LIMIT || removed.len() as i64 >= EXPIRE_BATCH_LIMIT;
    Ok(((erased.len() + removed.len()) as u64, hit_limit))
}

impl Db {
    /// The stored head of a schedule address, if the address holds a schedule.
    #[datastore_span(name = "schedule_head", system = "postgresql")]
    pub async fn schedule_head(
        &self,
        community: CommunityId,
        author: &[u8],
        schedule_id: &str,
    ) -> Result<Option<ScheduleHead>> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Authorization)
                .await?;
        sqlx::query(
            "SELECT generation, state, instruction_id, instruction_created_at, instruction_stored \
             FROM scheduled_sends \
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
        )
        .bind(community.as_uuid())
        .bind(author)
        .bind(schedule_id)
        .fetch_optional(&mut *conn)
        .await?
        .as_ref()
        .map(head_from_row)
        .transpose()
    }

    /// Store a validated instruction at its address, in one transaction with
    /// the ended, generation, ordering and quota checks.
    ///
    /// The active form opens an address at generation 1 or replaces a pending
    /// head at the next generation. The cancel form replaces a pending head
    /// and ends the schedule as cancelled by its author. Either way the replaced instruction
    /// is deleted. `now` is the end time a cancel records.
    #[datastore_span(name = "store_schedule_instruction", system = "postgresql")]
    pub async fn store_schedule_instruction(
        &self,
        community: CommunityId,
        instruction: &ScheduleInstruction<'_>,
        now: i64,
    ) -> Result<InstructionOutcome> {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::EventWrite,
        )
        .await?;
        let (outcome, should_commit) = write_instruction(&mut tx, instruction, now).await?;
        if should_commit {
            tx.commit().await?;
        }
        Ok(outcome)
    }

    /// Pending schedules whose release time is at or before `now` and that
    /// no process holds, oldest first, after the schedule `after` names when
    /// given.
    #[datastore_span(name = "due_schedules", system = "postgresql")]
    pub async fn due_schedules(
        &self,
        now: i64,
        after: Option<&DueSchedule>,
        limit: i64,
    ) -> Result<Vec<DueSchedule>> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        let (not_before, community, author, schedule_id) = match after {
            Some(due) => (
                due.not_before,
                *due.community_id.as_uuid(),
                due.author.as_slice(),
                due.schedule_id.as_str(),
            ),
            None => (i64::MIN, Uuid::nil(), NO_AUTHOR, ""),
        };
        // scope-lint: fleet: single-leader release scheduler lists due schedules across active communities
        let rows = sqlx::query(
            "SELECT s.community_id, c.host, c.requires_nip_fi, s.author, s.schedule_id, \
                    s.generation, s.not_before, s.instruction_id, s.instruction_created_at, \
                    s.owner, s.owner_provenance, s.issuer, s.iat_secs, s.iat_nanos, \
                    s.admitted_at_secs, s.admitted_at_nanos, s.virtual_grant_generation \
             FROM scheduled_sends s JOIN communities c ON c.id = s.community_id \
             WHERE c.deleted_at IS NULL AND c.deletion_state = 'active' \
               AND s.state = 'pending' AND s.not_before <= $1 \
               AND (s.claimed_until IS NULL OR s.claimed_until <= $1) \
               AND (s.not_before, s.community_id, s.author, s.schedule_id) > ($2, $3, $4, $5) \
             ORDER BY s.not_before, s.community_id, s.author, s.schedule_id LIMIT $6",
        )
        .bind(now)
        .bind(not_before)
        .bind(community)
        .bind(author)
        .bind(schedule_id)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
        rows.iter()
            .map(|row| {
                let owner_provenance_raw: String = row.try_get("owner_provenance")?;
                Ok(DueSchedule {
                    community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                    host: row.try_get("host")?,
                    community_requires_nip_fi: row.try_get("requires_nip_fi")?,
                    author: row.try_get("author")?,
                    schedule_id: row.try_get("schedule_id")?,
                    generation: row.try_get("generation")?,
                    not_before: row.try_get("not_before")?,
                    instruction_id: row.try_get("instruction_id")?,
                    instruction_created_at: row.try_get("instruction_created_at")?,
                    owner: row.try_get("owner")?,
                    owner_provenance: OwnerProvenance::from_db_str(&owner_provenance_raw),
                    issuer: row.try_get("issuer")?,
                    iat_secs: row.try_get("iat_secs")?,
                    iat_nanos: row.try_get("iat_nanos")?,
                    admitted_at_secs: row.try_get("admitted_at_secs")?,
                    admitted_at_nanos: row.try_get("admitted_at_nanos")?,
                    virtual_grant_generation: row.try_get("virtual_grant_generation")?,
                })
            })
            .collect()
    }

    /// Take up a due schedule until `until`. Returns `false` when another
    /// process holds it or it is no longer pending at that generation.
    ///
    /// The claim keeps several processes from running one release at once
    /// and spaces the attempts at it. It decides nothing: whether a release
    /// applies is decided by the change that ends the schedule.
    #[datastore_span(name = "claim_schedule", system = "postgresql")]
    pub async fn claim_schedule(
        &self,
        community: CommunityId,
        schedule: &PendingSchedule<'_>,
        now: i64,
        until: i64,
    ) -> Result<bool> {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::Maintenance,
        )
        .await?;
        let claimed = sqlx::query(
            "UPDATE scheduled_sends SET claimed_until = $6 \
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
               AND state = 'pending' AND generation = $4 \
               AND (claimed_until IS NULL OR claimed_until <= $5)",
        )
        .bind(community.as_uuid())
        .bind(schedule.author)
        .bind(schedule.schedule_id)
        .bind(schedule.generation)
        .bind(now)
        .bind(until)
        .execute(tx.conn())
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(claimed == 1)
    }

    /// Cancel the pending schedules `target` selects in one transaction: see
    /// [`cancel_schedules_in_transaction`]. For a cause that a release finds
    /// already in force.
    #[datastore_span(name = "cancel_schedules", system = "postgresql")]
    pub async fn cancel_schedules(
        &self,
        community: CommunityId,
        target: CancelTarget<'_>,
        reason: &str,
        now: i64,
    ) -> Result<u64> {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::EventWrite,
        )
        .await?;
        let cancelled = cancel_schedules_in_transaction(&mut tx, target, reason, now).await?;
        tx.commit().await?;
        Ok(cancelled)
    }

    /// End a pending generation as `failed` (when `reason` is `Some`) or
    /// `missed` (when `None`) and store `status`, in one transaction. The
    /// instruction stays readable until text retention passes or the author
    /// holds more than `max_pending` ended instructions. Returns `false` when
    /// the schedule is no longer pending at that generation.
    #[datastore_span(name = "end_schedule", system = "postgresql")]
    pub async fn end_schedule(
        &self,
        community: CommunityId,
        schedule: &PendingSchedule<'_>,
        reason: Option<&str>,
        status: &Event,
        max_pending: i32,
        now: i64,
    ) -> Result<bool> {
        let state = if reason.is_some() { "failed" } else { "missed" };
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::EventWrite,
        )
        .await?;
        lock_author_schedules(&mut tx, schedule.author).await?;
        let ended = end_pending(&mut tx, schedule, state, reason, status, true, now, None).await?;
        if ended {
            trim_ended_instructions(&mut tx, schedule.author, max_pending).await?;
            tx.commit().await?;
        }
        Ok(ended)
    }

    /// Schedules the relay cancelled whose status is not stored yet and that
    /// no process currently holds a claim on.
    #[datastore_span(name = "schedules_awaiting_status", system = "postgresql")]
    pub async fn schedules_awaiting_status(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<Vec<UnpublishedCancellation>> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        // scope-lint: fleet: single-leader status publisher lists unpublished cancellations across active communities
        let rows = sqlx::query(
            "SELECT s.community_id, c.host, s.author, s.schedule_id, s.generation, s.reason, \
                    s.ended_at \
             FROM scheduled_sends s JOIN communities c ON c.id = s.community_id \
             WHERE c.deleted_at IS NULL AND c.deletion_state = 'active' \
               AND s.state = 'cancelled' AND s.status_id IS NULL \
               AND (s.claimed_until IS NULL OR s.claimed_until <= $1) \
             ORDER BY s.not_before LIMIT $2",
        )
        .bind(now)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(UnpublishedCancellation {
                    community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                    host: row.try_get("host")?,
                    author: row.try_get("author")?,
                    schedule_id: row.try_get("schedule_id")?,
                    generation: row.try_get("generation")?,
                    reason: row
                        .try_get::<Option<String>, _>("reason")?
                        .unwrap_or_default(),
                    ended_at: row.try_get::<Option<i64>, _>("ended_at")?.unwrap_or(0),
                })
            })
            .collect()
    }

    /// Claim an unpublished cancellation row until `until` so only one relay
    /// process signs and stores its `kind:30361` status at a time.
    #[datastore_span(name = "claim_cancellation_status", system = "postgresql")]
    pub async fn claim_cancellation_status(
        &self,
        community: CommunityId,
        author: &[u8],
        schedule_id: &str,
        now: i64,
        until: i64,
    ) -> Result<bool> {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::Maintenance,
        )
        .await?;
        let claimed = sqlx::query(
            "UPDATE scheduled_sends SET claimed_until = $5 \
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
               AND state = 'cancelled' AND status_id IS NULL \
               AND (claimed_until IS NULL OR claimed_until <= $4)",
        )
        .bind(community.as_uuid())
        .bind(author)
        .bind(schedule_id)
        .bind(now)
        .bind(until)
        .execute(tx.conn())
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(claimed == 1)
    }

    /// Store the status of a schedule the relay cancelled. Returns `false`
    /// when another process stored one first.
    #[datastore_span(name = "store_cancellation_status", system = "postgresql")]
    pub async fn store_cancellation_status(
        &self,
        community: CommunityId,
        author: &[u8],
        schedule_id: &str,
        status: &Event,
    ) -> Result<bool> {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            WriteScope::Home(community),
            WriterOperation::EventWrite,
        )
        .await?;
        let recorded = sqlx::query(
            "UPDATE scheduled_sends SET status_id = $4, status_created_at = $5 \
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3 \
               AND state = 'cancelled' AND status_id IS NULL",
        )
        .bind(community.as_uuid())
        .bind(author)
        .bind(schedule_id)
        .bind(status.id.as_bytes().as_slice())
        .bind(status.created_at.as_secs() as i64)
        .execute(tx.conn())
        .await?
        .rows_affected();
        if recorded == 0 {
            return Ok(false);
        }
        insert_schedule_event(&mut tx, status).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Cancel up to `limit` pending scheduled sends in active communities that
    /// are fenced by any durable record in `nip_fi_disconnects` matching
    /// `modes` with `(recorded_at_secs, recorded_at_nanos) > after_recorded`
    /// (or all matching records when `after_recorded` is `None`), one community
    /// per admitted transaction.
    ///
    /// First checks the latest `(recorded_at_secs, recorded_at_nanos)` via an
    /// O(1) index scan on `idx_nip_fi_disconnects_sweep_recorded` so idle
    /// leader passes when no new or merged disconnect records exist skip the
    /// join altogether. Using `(recorded_at_secs, recorded_at_nanos)` instead
    /// of `id` ensures in-place active-row merges (which widen scope without
    /// changing `id`) are also swept promptly.
    #[datastore_span(name = "cancel_disconnected_schedules", system = "postgresql")]
    pub async fn cancel_disconnected_schedules(
        &self,
        modes: &[NipFiDisconnectMode],
        now: i64,
        after_recorded: Option<(i64, i32)>,
        limit: i64,
    ) -> Result<DisconnectSweepOutcome> {
        if modes.is_empty() || limit <= 0 {
            return Ok(DisconnectSweepOutcome {
                cancelled: 0,
                max_recorded: None,
                drained: true,
            });
        }
        let mode_strs: Vec<&str> = modes.iter().map(|m| m.as_str()).collect();
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        let max_recorded = latest_disconnect_recorded(&mut conn, modes).await?;

        let Some(max_rec) = max_recorded else {
            return Ok(DisconnectSweepOutcome {
                cancelled: 0,
                max_recorded: None,
                drained: true,
            });
        };
        if let Some(after) = after_recorded {
            if max_rec <= after {
                return Ok(DisconnectSweepOutcome {
                    cancelled: 0,
                    max_recorded: Some(max_rec),
                    drained: true,
                });
            }
        }

        let (after_secs, after_nanos) = after_recorded.unwrap_or((i64::MIN, -1));
        // scope-lint: fleet: disconnect sweep matches operator-global nip_fi_disconnects across active communities; cancellations run per community via sweep_admitted_communities
        let rows = sqlx::query(concat!(
            "WITH d AS ( \
                 SELECT issuer, target_pubkey, revoke_through, \
                        recorded_at_secs, recorded_at_nanos, \
                        until_secs, until_nanos \
                 FROM nip_fi_disconnects \
                 WHERE mode = ANY($2) \
                   AND (recorded_at_secs, recorded_at_nanos) > ($3, $4) \
             ) \
             SELECT fenced.community_id, fenced.author, fenced.schedule_id, fenced.generation \
             FROM ( \
                 SELECT s.community_id, s.author, s.schedule_id, s.generation \
                 FROM d \
                 JOIN scheduled_sends s \
                   ON s.state = 'pending' \
                  AND s.issuer = d.issuer \
                  AND s.author = d.target_pubkey \
                  AND ",
            nip_fi_fence_sql!(
                "d.",
                "s.iat_secs",
                "s.iat_nanos",
                "s.admitted_at_secs",
                "s.admitted_at_nanos"
            ),
            " UNION \
                 SELECT s.community_id, s.author, s.schedule_id, s.generation \
                 FROM d \
                 JOIN scheduled_sends s \
                   ON s.state = 'pending' \
                  AND s.issuer = d.issuer \
                  AND s.owner = d.target_pubkey \
                  AND ",
            nip_fi_fence_sql!(
                "d.",
                "s.iat_secs",
                "s.iat_nanos",
                "s.admitted_at_secs",
                "s.admitted_at_nanos"
            ),
            " ) fenced \
             JOIN communities c \
               ON c.id = fenced.community_id \
              AND c.deleted_at IS NULL \
              AND c.deletion_state = 'active' \
             ORDER BY fenced.community_id, fenced.author, fenced.schedule_id \
             LIMIT $1"
        ))
        .bind(limit)
        .bind(&mode_strs)
        .bind(after_secs)
        .bind(after_nanos)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);

        let mut drained = (rows.len() as i64) < limit;
        if rows.is_empty() {
            return Ok(DisconnectSweepOutcome {
                cancelled: 0,
                max_recorded: Some(max_rec),
                drained: true,
            });
        }

        let (total, committed) = self.cancel_as_disconnected(rows, now).await?;
        drained &= committed;
        Ok(DisconnectSweepOutcome {
            cancelled: total,
            max_recorded: Some(max_rec),
            drained,
        })
    }

    /// Cancel up to `limit` pending schedules a virtual issuer admitted whose
    /// principal (the recorded owner, else the author) no longer holds a grant
    /// with the generation captured at acceptance. Returns how many were
    /// cancelled and whether none remain.
    ///
    /// When NIP-FI evaluates JWTs, the worker sweeps a bounded number of batches
    /// each pass. Release itself checks the grant in every mode.
    #[datastore_span(name = "cancel_ungranted_schedules", system = "postgresql")]
    pub async fn cancel_ungranted_schedules(&self, now: i64, limit: i64) -> Result<(u64, bool)> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        // scope-lint: fleet: grant sweep spans every active community; cancellations run per community
        let rows = sqlx::query(
            "SELECT s.community_id, s.author, s.schedule_id, s.generation \
             FROM scheduled_sends s \
             JOIN communities c \
               ON c.id = s.community_id AND c.deleted_at IS NULL \
              AND c.deletion_state = 'active' \
             WHERE s.state = 'pending' AND s.virtual_grant_generation IS NOT NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM nip_fi_virtual_grants g \
                   WHERE g.community_id = s.community_id \
                     AND g.pubkey = COALESCE(s.owner, s.author) \
                     AND g.generation = s.virtual_grant_generation) \
             ORDER BY s.community_id, s.author, s.schedule_id \
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let drained = (rows.len() as i64) < limit;
        let (cancelled, committed) = self.cancel_as_disconnected(rows, now).await?;
        Ok((cancelled, drained && committed))
    }

    /// Cancel the given pending schedules (`community_id, author,
    /// schedule_id, generation` rows) as `disconnected`, one admitted
    /// community per transaction. Returns how many were cancelled and whether
    /// every community's batch committed.
    async fn cancel_as_disconnected(
        &self,
        rows: Vec<sqlx::postgres::PgRow>,
        now: i64,
    ) -> Result<(u64, bool)> {
        let mut committed = true;
        #[derive(Default)]
        struct CancelBatch {
            authors: Vec<Vec<u8>>,
            schedule_ids: Vec<String>,
            generations: Vec<i64>,
        }
        let mut by_community: std::collections::BTreeMap<Uuid, CancelBatch> =
            std::collections::BTreeMap::new();
        for row in rows {
            let cid: Uuid = row.try_get("community_id")?;
            let author: Vec<u8> = row.try_get("author")?;
            let schedule_id: String = row.try_get("schedule_id")?;
            let generation: i64 = row.try_get("generation")?;
            let entry = by_community.entry(cid).or_default();
            entry.authors.push(author);
            entry.schedule_ids.push(schedule_id);
            entry.generations.push(generation);
        }

        let mut total = 0u64;
        for (cid, batch_rows) in by_community {
            let batch = crate::sweep_admitted_communities(
                &self.pool,
                vec![cid],
                WriterOperation::Maintenance,
                "cancel_disconnected_schedules",
                |community, mut tx| {
                    let authors = batch_rows.authors.clone();
                    let schedule_ids = batch_rows.schedule_ids.clone();
                    let generations = batch_rows.generations.clone();
                    async move {
                        let cancelled = sqlx::query(
                            "WITH targets AS ( \
                                 SELECT author, schedule_id, generation \
                                 FROM UNNEST($2::bytea[], $3::text[], $4::bigint[]) \
                                     AS t(author, schedule_id, generation) \
                             ), \
                             locked AS ( \
                                 SELECT s.community_id, s.author, s.schedule_id \
                                 FROM scheduled_sends s \
                                 JOIN targets t \
                                   ON s.community_id = $1 \
                                  AND s.author = t.author \
                                  AND s.schedule_id = t.schedule_id \
                                  AND s.generation = t.generation \
                                 WHERE s.state = 'pending' \
                                 ORDER BY s.author, s.schedule_id \
                                 FOR UPDATE \
                             ) \
                             UPDATE scheduled_sends s \
                             SET state = 'cancelled', reason = 'disconnected', \
                                 channel_id = NULL, claimed_until = NULL, \
                                 ended_at = $5, instruction_stored = false \
                             FROM locked \
                             WHERE s.community_id = locked.community_id \
                               AND s.author = locked.author \
                               AND s.schedule_id = locked.schedule_id \
                             RETURNING s.instruction_id, s.instruction_created_at",
                        )
                        .bind(community)
                        .bind(&authors)
                        .bind(&schedule_ids)
                        .bind(&generations)
                        .bind(now)
                        .fetch_all(tx.conn())
                        .await?;
                        delete_instruction_rows(&mut tx, &cancelled).await?;
                        tx.commit().await?;
                        Ok(cancelled.len() as u64)
                    }
                },
            )
            .await;
            if batch.is_empty() {
                committed = false;
            }
            total += batch.into_iter().sum::<u64>();
        }
        Ok((total, committed))
    }

    /// Apply the retention periods in every community that has something past
    /// them in bounded batches (`EXPIRE_BATCH_LIMIT` per short transaction).
    /// Returns how many schedules changed.
    #[datastore_span(name = "expire_schedules", system = "postgresql")]
    pub async fn expire_schedules(&self, text_cutoff: i64, status_cutoff: i64) -> Result<u64> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        // scope-lint: fleet: retention sweep discovers communities with expired schedules; deletions run per community via sweep_admitted_communities
        let communities: Vec<Uuid> = sqlx::query_scalar(
            "SELECT community_id FROM ( \
                 SELECT DISTINCT community_id FROM scheduled_sends \
                 WHERE ended_at IS NOT NULL AND ended_at <= $1 \
                   AND (status_created_at IS NULL OR status_created_at <= $1) \
                   AND NOT (state = 'cancelled' AND status_id IS NULL) \
                 UNION \
                 SELECT DISTINCT community_id FROM scheduled_sends \
                 WHERE instruction_stored AND state IN ('failed', 'missed') \
                   AND ended_at <= $2 \
             ) AS expired_communities",
        )
        .bind(status_cutoff)
        .bind(text_cutoff)
        .fetch_all(&mut *conn)
        .await?;
        drop(conn);
        let mut total = 0u64;
        for community_uuid in communities {
            for _ in 0..MAX_EXPIRE_BATCHES_PER_PASS {
                let batch = crate::sweep_admitted_communities(
                    &self.pool,
                    vec![community_uuid],
                    WriterOperation::Maintenance,
                    "scheduled_send_retention",
                    |_, mut tx| async move {
                        let (changed, hit_limit) =
                            expire_in_transaction(&mut tx, text_cutoff, status_cutoff).await?;
                        tx.commit().await?;
                        Ok((changed, hit_limit))
                    },
                )
                .await;
                let Some((changed, hit_limit)) = batch.into_iter().next() else {
                    break;
                };
                total += changed;
                if !hit_limit {
                    break;
                }
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reconstruct_admission_time_applies_bounded_proportional_drift_margin() {
        let now = (1_900_000_000, 500_000_000);
        // Zero elapsed -> biased early by 10 ms base floor.
        assert_eq!(
            reconstruct_admission_time(now, Duration::ZERO),
            (1_900_000_000, 490_000_000)
        );
        // 50 ms elapsed -> 50 ms + 25 us (500 ppm) + 10 ms = 60.025 ms early.
        assert_eq!(
            reconstruct_admission_time(now, Duration::from_millis(50)),
            (1_900_000_000, 439_975_000)
        );
        // 1 hour elapsed -> 3600 s + 1.8 s (500 ppm) + 10 ms = 3601.81 s early.
        assert_eq!(
            reconstruct_admission_time(now, Duration::from_secs(3600)),
            (1_899_996_398, 690_000_000)
        );
        // 24 hours elapsed -> 86400 s + 43.2 s (500 ppm, uncapped) + 10 ms = 86443.21 s early.
        assert_eq!(
            reconstruct_admission_time(now, Duration::from_secs(86_400)),
            (1_899_913_557, 290_000_000)
        );
    }

    #[test]
    fn storage_clock_anchor_freezes_admission_with_bounded_margin() {
        let mono_after = std::time::Instant::now();
        let anchor = StorageClockAnchor {
            storage_time: (1_900_000_000, 0),
            mono_after,
        };
        // Admission 60 s after calibration -> +60 s - 30 ms (500 ppm) - 10 ms = +59.960 s.
        assert_eq!(
            anchor.project_admission_time(mono_after + Duration::from_secs(60)),
            Some((1_900_000_059, 960_000_000))
        );
        // Admission 120 s after calibration (max age) -> +120 s - 60 ms - 10 ms = +119.930 s.
        assert_eq!(
            anchor.project_admission_time(mono_after + STORAGE_CLOCK_ANCHOR_MAX_AGE),
            Some((1_900_000_119, 930_000_000))
        );
        // Beyond max age -> None (caller falls back to Monotonic back-projection).
        assert_eq!(
            anchor.project_admission_time(
                mono_after + STORAGE_CLOCK_ANCHOR_MAX_AGE + Duration::from_millis(1)
            ),
            None
        );
    }
}

#[cfg(test)]
mod postgres_tests;
