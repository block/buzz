//! Search backfill: queues the keys of events stored before the search index
//! existed, so they reach it through the same outbox as live writes.
//!
//! Each community's `search_backfill` row holds a cursor that moves in the
//! same transaction as the batch it queues, so a restart resumes from the
//! last committed batch. A community without a row starts from its newest
//! event: deleting the row is how an operator backfills again. Queuing an
//! indexed event again only rewrites its document.
//!
//! Progress belongs to one index generation (see [`crate::search_index`]):
//! a row of another generation counts as not started, so a new index never
//! inherits a backfill that filled the index before it. A row without a
//! generation, written before generations were recorded, belongs to
//! [`FIRST_GENERATION`].

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgExecutor, PgPool, Row};
use uuid::Uuid;

use crate::search_index::FIRST_GENERATION;
use crate::search_outbox::SEARCHABLE_KINDS;
use crate::Result;

/// Communities a step may pass over because their deletion fenced them
/// between candidate selection and admission.
const STEP_COMMUNITY_CANDIDATES: usize = 8;

/// Test seam between candidate selection and admission. Task-local.
#[cfg(any(test, feature = "test-support"))]
pub mod test_hooks {
    use std::sync::Arc;

    use uuid::Uuid;

    /// Each candidate a step chooses is sent on `chosen`, and the step waits
    /// for a permit on `resume` before it admits the community.
    #[derive(Clone)]
    pub struct Pause {
        /// The step sends every candidate here once it has chosen it.
        pub chosen: tokio::sync::mpsc::UnboundedSender<Uuid>,
        /// The step takes one permit per candidate before it continues.
        pub resume: Arc<tokio::sync::Semaphore>,
    }

    tokio::task_local! {
        static AFTER_CANDIDATE: Pause;
    }

    /// Run `future` so every backfill step pauses after it has chosen a
    /// community and before it admits it.
    pub async fn with_pause_after_candidate<F: std::future::Future>(
        pause: Pause,
        future: F,
    ) -> F::Output {
        AFTER_CANDIDATE.scope(pause, future).await
    }

    pub(super) async fn after_candidate(candidate: Uuid) {
        if let Ok(pause) = AFTER_CANDIDATE.try_with(Clone::clone) {
            let _ = pause.chosen.send(candidate);
            if let Ok(permit) = pause.resume.acquire().await {
                permit.forget();
            }
        }
    }
}

/// What one [`step`] queued for a community, and where its backfill stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillStep {
    /// The community the step backfilled.
    pub community: CommunityId,
    /// Event keys this step queued.
    pub queued: u64,
    /// Event keys queued since the community's backfill started.
    pub total_queued: i64,
    /// Creation time of the oldest event queued so far: everything newer has
    /// been queued.
    pub cursor: Option<DateTime<Utc>>,
    /// Whether no older event is left to queue.
    pub completed: bool,
}

/// Whether the outbox holds fewer than `bound` active (unparked) rows the
/// indexer can drain. Rows of a community fenced for deletion and parked
/// rows are left out: normal claims skip them, so counting them could hold
/// back every other community's backfill. Reads at most `bound` rows, so it
/// stays cheap however large the queue grows.
pub async fn outbox_below(pool: &PgPool, bound: i64) -> Result<bool> {
    // scope-lint: fleet: the indexer checks queue depth across all communities
    let depth: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ( \
             SELECT 1 FROM search_outbox o \
             JOIN communities c ON c.id = o.community_id \
             WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
               AND o.parked_at IS NULL \
             LIMIT $1 \
         ) AS bounded",
    )
    .bind(bound)
    .fetch_one(pool)
    .await?;
    Ok(depth < bound)
}

/// How many active communities have stored events left to queue into
/// `generation`: those whose backfill of it has not completed, including
/// those not yet started.
pub async fn remaining(pool: &PgPool, generation: i64) -> Result<u64> {
    remaining_with(pool, generation).await
}

/// [`remaining`] over any executor (such as an open transaction).
pub(crate) async fn remaining_with<'e>(
    executor: impl PgExecutor<'e>,
    generation: i64,
) -> Result<u64> {
    // scope-lint: fleet: counts backfill work left in every community
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM communities c \
         LEFT JOIN search_backfill b ON b.community_id = c.id \
         WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
           AND (b.completed_at IS NULL OR COALESCE(b.generation, $2) <> $1)",
    )
    .bind(generation)
    .bind(FIRST_GENERATION)
    .fetch_one(executor)
    .await?;
    Ok(u64::try_from(remaining).unwrap_or_default())
}

/// Forget every community's backfill progress, so each is backfilled again
/// from its newest event, and return how many rows were removed. Before
/// creating a new, empty index: the progress described the index it
/// replaces. Deleting rows
/// needs no community admission: it only removes rows that a community
/// deletion's purge removes too.
pub async fn reset(pool: &PgPool) -> Result<u64> {
    // scope-lint: fleet: an operator reset clears backfill state in every community
    let reset = sqlx::query("DELETE FROM search_backfill")
        .execute(pool)
        .await?;
    Ok(reset.rows_affected())
}

/// Queue up to `limit` more event keys, for index generation `generation`,
/// for the active community not in `skip` whose backfill of that generation
/// is incomplete and least recently advanced, newest events first, and
/// advance its cursor.
///
/// Returns `None` when every active community's backfill is complete.
/// Communities take turns, one batch each, so a large one does not hold
/// back the rest; those with progress of another generation go first, as
/// not started.
pub async fn step(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    generation: i64,
) -> Result<Option<BackfillStep>> {
    step_counted_as(
        pool,
        limit,
        skip,
        generation,
        crate::observability::WriterOperation::Maintenance,
    )
    .await
}

/// [`step`], with its checkouts counted under `operation`'s pool.
pub(crate) async fn step_counted_as(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    generation: i64,
    operation: crate::observability::WriterOperation,
) -> Result<Option<BackfillStep>> {
    let mut refused: Vec<Uuid> = skip.iter().map(|community| *community.as_uuid()).collect();
    for _ in 0..STEP_COMMUNITY_CANDIDATES {
        // scope-lint: fleet: picks the next community with backfill work
        let candidate: Option<Uuid> = sqlx::query_scalar(
            "SELECT c.id FROM communities c \
             LEFT JOIN search_backfill b ON b.community_id = c.id \
             WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
               AND (b.completed_at IS NULL OR COALESCE(b.generation, $3) <> $2) \
               AND c.id <> ALL($1) \
             ORDER BY CASE WHEN COALESCE(b.generation, $3) = $2 THEN b.updated_at END \
                      NULLS FIRST, c.id LIMIT 1",
        )
        .bind(&refused)
        .bind(generation)
        .bind(FIRST_GENERATION)
        .fetch_optional(pool)
        .await?;
        let Some(id) = candidate else {
            return Ok(None);
        };
        let community = CommunityId::from_uuid(id);
        #[cfg(any(test, feature = "test-support"))]
        test_hooks::after_candidate(id).await;
        let Some(mut tx) =
            crate::begin_community_sweep_transaction(pool, community, operation).await?
        else {
            refused.push(id);
            continue;
        };
        // Fence this step against a concurrent `abort` or `promote`: verify
        // inside the transaction (before locking `search_backfill`, matching
        // `abort_building`'s lock order) that `generation` is still the one
        // being backfilled (`building` if one exists, else `active`).
        let backfill_target: Option<i64> = sqlx::query_scalar(
            "SELECT generation FROM search_index_generations \
             WHERE state IN ('building', 'active') \
             ORDER BY CASE WHEN state = 'building' THEN 0 ELSE 1 END \
             LIMIT 1 \
             FOR SHARE",
        )
        .fetch_optional(tx.conn())
        .await?;
        if backfill_target != Some(generation) {
            return Ok(None);
        }
        let outbox_generation = Some(generation);

        let marker = sqlx::query(
            "SELECT cursor_created_at, cursor_event_id, completed_at, \
                    COALESCE(generation, $2) AS generation \
             FROM search_backfill WHERE community_id = $1 FOR UPDATE",
        )
        .bind(id)
        .bind(FIRST_GENERATION)
        .fetch_optional(tx.conn())
        .await?;
        let mut cursor: Option<(DateTime<Utc>, Vec<u8>)> = None;
        let marker = match marker {
            Some(marker) if marker.try_get::<i64, _>("generation")? != generation => {
                // Progress of another index: this generation starts over.
                sqlx::query("DELETE FROM search_backfill WHERE community_id = $1")
                    .bind(id)
                    .execute(tx.conn())
                    .await?;
                None
            }
            marker => marker,
        };
        if let Some(marker) = marker {
            if marker
                .try_get::<Option<DateTime<Utc>>, _>("completed_at")?
                .is_some()
            {
                // Completed since the candidate read.
                refused.push(id);
                continue;
            }
            let at: Option<DateTime<Utc>> = marker.try_get("cursor_created_at")?;
            let event: Option<Vec<u8>> = marker.try_get("cursor_event_id")?;
            cursor = at.zip(event);
        }

        // The events primary key (community_id, created_at, id), scanned
        // backwards from the cursor; other kinds are skipped as it goes.
        let below_cursor = if cursor.is_some() {
            "AND (e.created_at, e.id) < ($5, $6)"
        } else {
            ""
        };
        // scope-lint: manual: events and search_outbox use community_id = $1; only {below_cursor} varies
        let sql = format!(
            "WITH batch AS ( \
                 SELECT e.id, e.created_at FROM events e \
                 WHERE e.community_id = $1 AND e.kind = ANY($2) AND e.deleted_at IS NULL \
                   {below_cursor} \
                 ORDER BY e.created_at DESC, e.id DESC LIMIT $3 \
             ), queued AS ( \
                 INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
                 SELECT $1, id, created_at, $4 FROM batch \
                 RETURNING event_id, event_created_at \
             ) \
             SELECT count(*) AS queued, \
                    min(event_created_at) AS oldest_at, \
                    (array_agg(event_id ORDER BY event_created_at, event_id))[1] AS oldest_id \
             FROM queued"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(SEARCHABLE_KINDS.as_slice())
            .bind(limit)
            .bind(outbox_generation);
        if let Some((at, event)) = &cursor {
            query = query.bind(at).bind(event);
        }
        let row = query.fetch_one(tx.conn()).await?;
        let queued: i64 = row.try_get("queued")?;
        let oldest_at: Option<DateTime<Utc>> = row.try_get("oldest_at")?;
        let oldest_id: Option<Vec<u8>> = row.try_get("oldest_id")?;
        let completed = queued < limit;

        let progress = sqlx::query(
            "INSERT INTO search_backfill \
                 (community_id, cursor_created_at, cursor_event_id, enqueued, completed_at, \
                  generation) \
             VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN now() END, $6) \
             ON CONFLICT (community_id) DO UPDATE SET \
                 cursor_created_at = COALESCE(EXCLUDED.cursor_created_at, \
                                              search_backfill.cursor_created_at), \
                 cursor_event_id = COALESCE(EXCLUDED.cursor_event_id, \
                                            search_backfill.cursor_event_id), \
                 enqueued = search_backfill.enqueued + EXCLUDED.enqueued, \
                 completed_at = EXCLUDED.completed_at, \
                 generation = EXCLUDED.generation, \
                 updated_at = now() \
             RETURNING enqueued, cursor_created_at",
        )
        .bind(id)
        .bind(oldest_at)
        .bind(oldest_id)
        .bind(queued)
        .bind(completed)
        .bind(generation)
        .fetch_one(tx.conn())
        .await?;
        let step = BackfillStep {
            community,
            queued: u64::try_from(queued).unwrap_or_default(),
            total_queued: progress.try_get("enqueued")?,
            cursor: progress.try_get("cursor_created_at")?,
            completed,
        };
        tx.commit().await?;
        return Ok(Some(step));
    }
    Ok(None)
}
