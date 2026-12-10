//! Sampling events for the search index consistency check, and queueing the
//! repair of what it finds.
//!
//! The check compares a sample of each community's events with the active
//! generation's index. What the index should hold is decided by
//! `search_outbox::read_documents`, the read the indexer itself writes
//! from: an event it returns must be in the index, any other sampled event
//! must not be. Every read here is bounded by a `LIMIT` on an index scan, so
//! the cost of a sample does not grow with the size of `events` or of a
//! community.
//!
//! Postgres keeps a deleted or scrubbed event's row with `deleted_at` set, so
//! those can be sampled. An event removed from `events` outright (account
//! erasure, retention-free purges, community deletion) leaves nothing to
//! sample, so a document it leaves behind cannot be found this way.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::search_index::FIRST_GENERATION;
use crate::search_outbox::{self, SearchOutboxStore, SEARCHABLE_KINDS};
use crate::{CommunityTx, DbError, Result};

/// How much of a community one [`sample`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleLimits {
    /// Searchable events taken from a random place in the community's events.
    pub events: i64,
    /// Searchable events taken from the community's recent deletions.
    pub deleted: i64,
    /// Rows read per event taken, before other kinds are left out: the bound
    /// on each scan is this times the events it takes.
    pub scan_factor: i64,
    /// Only events stored, or deleted, longer ago than this are taken, so a
    /// change the indexer has yet to apply is never mistaken for a mismatch.
    pub grace: Duration,
    /// How far back recent deletions go.
    pub deleted_window: Duration,
    /// A community with more `search_outbox` rows than this, parked rows
    /// included, is not sampled: its queue is behind, so its index is
    /// expected to differ, and the rows are read to leave out queued events.
    pub outbox_cap: i64,
}

/// Where in a community a [`sample`] reads. Random per call, so successive
/// checks cover different events.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplePoint {
    /// Events are taken in id order from here, wrapping around. Event ids
    /// are hashes, so this is a uniform pick over the community's events.
    pub event_id: [u8; 32],
    /// Recent deletions are taken newest first from this point of the
    /// deletion window, `0.0` its newest end and `1.0` its oldest.
    pub deleted_at: f64,
}

/// A sampled event and what the index should say about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledEvent {
    /// Event id.
    pub event_id: [u8; 32],
    /// Signed creation time, half of the event's key.
    pub created_at: DateTime<Utc>,
    /// Whether the indexer would write the event: the index must hold it if
    /// so, and must not hold it otherwise.
    pub indexable: bool,
}

/// Why a community was not sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleSkip {
    /// Its deletion no longer admits writes; the deletion purges its
    /// documents.
    Fenced,
    /// Its backfill of the generation is not complete, so stored events may
    /// not be queued yet.
    BackfillIncomplete,
    /// It has more queued rows than [`SampleLimits::outbox_cap`].
    QueueBusy,
}

/// What [`sample`] found for one community.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sample {
    /// The community was not sampled.
    Skipped(SampleSkip),
    /// The sampled events, none of them queued in `search_outbox`.
    Events(Vec<SampledEvent>),
}

/// What [`repair`] did with the mismatches it was given.
#[derive(Debug)]
pub enum Repair {
    /// `generation` is no longer active, so the check's lookups described an
    /// index searches no longer read: nothing was confirmed or queued.
    GenerationChanged,
    /// The community's deletion fenced it: nothing was confirmed or queued.
    Fenced,
    /// The mismatches a fresh read still confirms, and whether their repair
    /// rows were queued. A failed queue leaves the confirmed list intact so
    /// the caller still counts them.
    Confirmed {
        /// Events whose state in Postgres is unchanged and that have no
        /// queued row.
        mismatches: Vec<SampledEvent>,
        /// Queueing one `search_outbox` row per mismatch, for `generation`.
        queued: Result<()>,
    },
}

/// Up to `limit` active communities in id order from `start`, wrapping
/// around: a uniform pick of where to start, read through the primary key.
pub async fn communities(pool: &PgPool, start: Uuid, limit: i64) -> Result<Vec<CommunityId>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM ( \
             (SELECT id FROM communities \
              WHERE id >= $1 AND deletion_state = 'active' AND deleted_at IS NULL \
              ORDER BY id LIMIT $2) \
             UNION ALL \
             (SELECT id FROM communities \
              WHERE id < $1 AND deletion_state = 'active' AND deleted_at IS NULL \
              ORDER BY id LIMIT $2) \
             LIMIT $2 \
         ) AS picked",
    )
    .bind(start)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(CommunityId::from_uuid).collect())
}

/// Sample `community`'s searchable events for a check of `generation`, and
/// say for each whether the index should hold it. Leaves out every event
/// with a `search_outbox` row, queued or parked: its index state is about to
/// change, or is already counted as parked.
///
/// Runs in one admitted transaction, so a community fenced for deletion is
/// skipped, and only once the community's backfill of `generation` is
/// complete (or a blue/green build's backfill has reached it, which needed
/// that).
pub(crate) async fn sample(
    pool: &PgPool,
    community: CommunityId,
    generation: i64,
    limits: &SampleLimits,
    point: SamplePoint,
    operation: crate::observability::WriterOperation,
) -> Result<Sample> {
    let Some(mut tx) = crate::begin_community_sweep_transaction(pool, community, operation).await?
    else {
        return Ok(Sample::Skipped(SampleSkip::Fenced));
    };
    // A blue/green build takes over each community's row as its backfill
    // reaches it. `search_index::start` refuses unless `generation`'s
    // backfill is complete, and `replace` refuses while a build runs, so a
    // row of the newer `building` generation means `generation`'s is
    // complete too.
    let backfilled: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 FROM search_backfill \
             WHERE community_id = $1 \
               AND ((completed_at IS NOT NULL AND COALESCE(generation, $3) = $2) \
                    OR generation = (SELECT generation FROM search_index_generations \
                                     WHERE state = 'building' AND generation > $2)) \
         )",
    )
    .bind(community.as_uuid())
    .bind(generation)
    .bind(FIRST_GENERATION)
    .fetch_one(tx.conn())
    .await?;
    if !backfilled {
        return Ok(Sample::Skipped(SampleSkip::BackfillIncomplete));
    }

    let grace_secs = limits.grace.as_secs_f64();
    // Events in id order from a random id, wrapping around. Each branch reads
    // `idx_events_community_id` in every partition, merged, and stops after
    // `scan` rows; other kinds are left out after the limit, so a community
    // of few messages costs no more.
    let scan = limits.events.saturating_mul(limits.scan_factor.max(1));
    let random_rows = sqlx::query(
        "SELECT id, created_at FROM ( \
             (SELECT e.id, e.created_at, e.kind, e.received_at, e.deleted_at FROM events e \
              WHERE e.community_id = $1 AND e.id >= $2 ORDER BY e.id LIMIT $3) \
             UNION ALL \
             (SELECT e.id, e.created_at, e.kind, e.received_at, e.deleted_at FROM events e \
              WHERE e.community_id = $1 AND e.id < $2 ORDER BY e.id LIMIT $3) \
             LIMIT $3 \
         ) AS scanned \
         WHERE scanned.kind = ANY($4) \
           AND CASE WHEN scanned.deleted_at IS NULL \
                    THEN scanned.received_at < now() - make_interval(secs => $5) \
                    ELSE scanned.deleted_at < now() - make_interval(secs => $5) END \
         LIMIT $6",
    )
    .bind(community.as_uuid())
    .bind(point.event_id.as_slice())
    .bind(scan)
    .bind(SEARCHABLE_KINDS.as_slice())
    .bind(grace_secs)
    .bind(limits.events)
    .fetch_all(tx.conn())
    .await?;

    // Recent deletions, newest first from a random point of the window,
    // through `idx_events_community_deleted` in every partition.
    let window_secs = limits.deleted_window.as_secs_f64().max(grace_secs);
    let newest_secs = grace_secs + point.deleted_at.clamp(0.0, 1.0) * (window_secs - grace_secs);
    let scan = limits.deleted.saturating_mul(limits.scan_factor.max(1));
    let deleted_rows = sqlx::query(
        "SELECT id, created_at FROM ( \
             SELECT e.id, e.created_at, e.kind FROM events e \
             WHERE e.community_id = $1 \
               AND e.deleted_at >= now() - make_interval(secs => $2) \
               AND e.deleted_at < now() - make_interval(secs => $3) \
             ORDER BY e.deleted_at DESC LIMIT $4 \
         ) AS scanned \
         WHERE scanned.kind = ANY($5) \
         LIMIT $6",
    )
    .bind(community.as_uuid())
    .bind(window_secs)
    .bind(newest_secs)
    .bind(scan)
    .bind(SEARCHABLE_KINDS.as_slice())
    .bind(limits.deleted)
    .fetch_all(tx.conn())
    .await?;

    let mut keys = BTreeMap::<[u8; 32], DateTime<Utc>>::new();
    for row in random_rows.iter().chain(&deleted_rows) {
        keys.insert(bytes32(row.try_get("id")?)?, row.try_get("created_at")?);
    }
    if keys.is_empty() {
        tx.commit().await?;
        return Ok(Sample::Events(Vec::new()));
    }
    let Some(indexable) = expected_state(&mut tx, &keys, limits.outbox_cap).await? else {
        return Ok(Sample::Skipped(SampleSkip::QueueBusy));
    };
    tx.commit().await?;
    Ok(Sample::Events(
        keys.into_iter()
            .filter_map(|(event_id, created_at)| {
                indexable.get(&event_id).map(|&indexable| SampledEvent {
                    event_id,
                    created_at,
                    indexable,
                })
            })
            .collect(),
    ))
}

/// Read again the events the index disagrees with, in one admitted
/// transaction, and queue a `search_outbox` row tagged with `generation` for
/// each that still disagrees: its state in Postgres is unchanged and it has
/// no queued row. The indexer then writes or removes its document in the
/// active generation as it would any change. A mismatch already queued is
/// left alone, so running this again queues nothing twice.
///
/// Refuses, queueing nothing, unless `generation` is still active (held
/// `FOR SHARE`, in the order a backfill step takes it, so a promote or a
/// replace waits for this transaction).
pub(crate) async fn repair(
    pool: &PgPool,
    community: CommunityId,
    generation: i64,
    candidates: &[SampledEvent],
    outbox_cap: i64,
    operation: crate::observability::WriterOperation,
) -> Result<Repair> {
    let Some(mut tx) = crate::begin_community_sweep_transaction(pool, community, operation).await?
    else {
        return Ok(Repair::Fenced);
    };
    let active: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM search_index_generations \
         WHERE state = 'active' FOR SHARE",
    )
    .fetch_optional(tx.conn())
    .await?;
    if active != Some(generation) {
        return Ok(Repair::GenerationChanged);
    }
    let keys: BTreeMap<[u8; 32], DateTime<Utc>> = candidates
        .iter()
        .map(|event| (event.event_id, event.created_at))
        .collect();
    let Some(indexable) = expected_state(&mut tx, &keys, outbox_cap).await? else {
        // Its queue grew past the cap since the sample: those rows will
        // rewrite the index, so nothing is confirmed.
        tx.commit().await?;
        return Ok(Repair::Confirmed {
            mismatches: Vec::new(),
            queued: Ok(()),
        });
    };
    let mismatches: Vec<SampledEvent> = candidates
        .iter()
        .filter(|event| indexable.get(&event.event_id) == Some(&event.indexable))
        .copied()
        .collect();
    if mismatches.is_empty() {
        tx.commit().await?;
        return Ok(Repair::Confirmed {
            mismatches,
            queued: Ok(()),
        });
    }
    let queued = queue_repairs(tx, generation, &mismatches).await;
    Ok(Repair::Confirmed { mismatches, queued })
}

async fn queue_repairs(
    mut tx: CommunityTx,
    generation: i64,
    mismatches: &[SampledEvent],
) -> Result<()> {
    let community = tx.community();
    let ids: Vec<&[u8]> = mismatches.iter().map(|m| m.event_id.as_slice()).collect();
    let created: Vec<DateTime<Utc>> = mismatches.iter().map(|m| m.created_at).collect();
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
         SELECT $1, k.id, k.created_at, $4 \
         FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at)",
    )
    .bind(community.as_uuid())
    .bind(&ids)
    .bind(&created)
    .bind(generation)
    .execute(tx.conn())
    .await?;
    tx.commit().await
}

/// Whether the indexer would write each of `keys`, for those with no
/// `search_outbox` row; `None` if the community has more than `outbox_cap`
/// rows. The queue is read after the events, so an event changed in between
/// is left out by its new row.
async fn expected_state(
    tx: &mut CommunityTx,
    keys: &BTreeMap<[u8; 32], DateTime<Utc>>,
    outbox_cap: i64,
) -> Result<Option<BTreeMap<[u8; 32], bool>>> {
    let written: BTreeSet<[u8; 32]> = search_outbox::read_documents(tx, keys)
        .await?
        .into_iter()
        .map(|document| document.event_id)
        .collect();
    let community = tx.community();
    let ids: Vec<&[u8]> = keys.keys().map(|id| id.as_slice()).collect();
    // Reads at most `outbox_cap + 1` of the community's rows through the
    // primary key, so a long queue costs no more than a full one.
    let row = sqlx::query(
        "SELECT count(*) AS queued, \
                COALESCE(array_agg(event_id) FILTER (WHERE event_id = ANY($2)), '{}') AS pending \
         FROM (SELECT event_id FROM search_outbox WHERE community_id = $1 LIMIT $3) AS bounded",
    )
    .bind(community.as_uuid())
    .bind(&ids)
    .bind(outbox_cap.saturating_add(1))
    .fetch_one(tx.conn())
    .await?;
    let queued: i64 = row.try_get("queued")?;
    if queued > outbox_cap {
        return Ok(None);
    }
    let pending = row
        .try_get::<Vec<Vec<u8>>, _>("pending")?
        .into_iter()
        .map(bytes32)
        .collect::<Result<BTreeSet<_>>>()?;
    Ok(Some(
        keys.keys()
            .filter(|id| !pending.contains(*id))
            .map(|id| (*id, written.contains(id)))
            .collect(),
    ))
}

impl SearchOutboxStore {
    /// See [`communities`].
    pub async fn consistency_communities(
        &self,
        start: Uuid,
        limit: i64,
    ) -> Result<Vec<CommunityId>> {
        communities(&self.pool, start, limit).await
    }

    /// See [`sample`].
    pub async fn consistency_sample(
        &self,
        community: CommunityId,
        generation: i64,
        limits: &SampleLimits,
        point: SamplePoint,
    ) -> Result<Sample> {
        sample(
            &self.pool,
            community,
            generation,
            limits,
            point,
            self.operation,
        )
        .await
    }

    /// See [`repair`].
    pub async fn consistency_repair(
        &self,
        community: CommunityId,
        generation: i64,
        candidates: &[SampledEvent],
        outbox_cap: i64,
    ) -> Result<Repair> {
        repair(
            &self.pool,
            community,
            generation,
            candidates,
            outbox_cap,
            self.operation,
        )
        .await
    }
}

fn bytes32(bytes: Vec<u8>) -> Result<[u8; 32]> {
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| DbError::InvalidData(format!("expected 32 bytes, got {}", bytes.len())))
}
