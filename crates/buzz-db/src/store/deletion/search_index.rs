//! OpenSearch purge progress and the late re-sweep of a finished deletion.
//!
//! A community's search documents are purged in `postgres_purged` and
//! verified absent in `cache_purged`. An indexer bulk request that OpenSearch
//! applies after that verification brings documents back. Once a request has
//! been `retention_pending` long enough that no such request can still land,
//! the deletion drain leases it once more, purges the community's documents
//! again and records the count under [`SEARCH_INDEX_RESWEEP_UNIT`].

use super::{
    bound_text, checkpoint_completed_tx, checkpoint_failed_tx, checkpoint_purge_progress_tx,
    require_fence_generation, reset_retry_streak_tx, row_to_request, stale_lease_error,
    verify_lease_and_fence, ClaimedDeletion, DeletionStage, DeletionStore, Duration, LeaseToken,
    Result,
};
use uuid::Uuid;

/// Checkpoint unit, in the `retention_pending` stage, recording the late
/// search-index re-sweep. A completed one means the re-sweep is done.
pub const SEARCH_INDEX_RESWEEP_UNIT: &str = "search_index_resweep";

/// Checkpoint unit, in each stage that purges search documents, adding up the
/// documents that stage deleted.
const SEARCH_INDEX_PURGE_UNIT: &str = "search_index_purge";

impl DeletionStore {
    /// Record that one OpenSearch purge batch in `stage` deleted `documents`.
    ///
    /// Like a PostgreSQL purge batch, this clears the retry streak and marks
    /// the attempt as one that made progress (see [`Self::record_retry`]), so a
    /// large community whose purge keeps failing part-way is not blocked while
    /// each attempt still deletes documents. Fails if the lease or fence is no
    /// longer current.
    pub async fn record_search_index_purge_progress(
        &self,
        token: &LeaseToken,
        stage: DeletionStage,
        documents: u64,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT id FROM community_deletion_requests WHERE id = $1 FOR UPDATE")
            .bind(token.request_id)
            .execute(&mut *tx)
            .await?;
        verify_lease_and_fence(&mut tx, token, stage, generation).await?;
        if documents > 0 {
            reset_retry_streak_tx(&mut tx, token).await?;
        }
        checkpoint_purge_progress_tx(
            &mut tx,
            token,
            stage,
            SEARCH_INDEX_PURGE_UNIT,
            documents,
            false,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Mark the OpenSearch purge in `stage` finished, if any batch in it has
    /// deleted documents, so `inspect` does not show it as still running.
    /// Fails if the lease or fence is no longer current.
    pub async fn complete_search_index_purge(
        &self,
        token: &LeaseToken,
        stage: DeletionStage,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, stage, generation).await?;
        sqlx::query(
            "UPDATE community_deletion_checkpoints \
             SET status = 'completed', completed_at = now() \
             WHERE request_id = $1 AND stage = $2 AND unit_key = $3 \
               AND status <> 'completed'",
        )
        .bind(token.request_id)
        .bind(stage.to_string())
        .bind(SEARCH_INDEX_PURGE_UNIT)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Lease the request whose search-index re-sweep has waited longest, or
    /// `request_id` alone, skipping the requests in `exclude`.
    ///
    /// A request is due once it has been `retention_pending` for `due_after`
    /// and has no completed [`SEARCH_INDEX_RESWEEP_UNIT`] checkpoint. Like
    /// stage claims, it must carry its approval and fence, be unblocked, past
    /// `next_attempt_at`, and not leased by a live executor. The stage does
    /// not change; the lease only fences the re-sweep's own writes.
    pub async fn claim_search_index_resweep(
        &self,
        request_id: Option<Uuid>,
        exclude: &[Uuid],
        owner: &str,
        lease_duration: Duration,
        due_after: Duration,
    ) -> Result<Option<ClaimedDeletion>> {
        let lease_seconds = i64::try_from(lease_duration.as_secs()).unwrap_or(i64::MAX);
        let due_seconds = i64::try_from(due_after.as_secs()).unwrap_or(i64::MAX);
        let mut tx = self.pool.begin().await?;
        let signers = crate::store::operator_commands::signer_mode_for_write(&mut tx).await?;
        let row = sqlx::query(
            r#"WITH candidate AS (
                SELECT request.id FROM community_deletion_requests request
                JOIN community_deletion_approvals approval ON approval.request_id = request.id
                 AND approval.community_id = request.community_id
                 AND approval.inventory_digest = request.inventory_digest
                 AND ($7::smallint = 1 OR EXISTS (SELECT 1 FROM operator_commands command
                         WHERE command.id = approval.command_id
                           AND command.kind = 'community_deletion_approve'
                           AND command.executed_at IS NOT NULL
                           AND (command.intent->>'request_id')::uuid = request.id
                           AND command.intent->>'inventory_digest'
                               = encode(approval.inventory_digest, 'hex')))
                WHERE ($1::uuid IS NULL OR request.id = $1)
                  AND NOT (request.id = ANY($6))
                  AND request.stage = 'retention_pending'
                  AND request.fence_generation IS NOT NULL
                  AND request.completed_at <= now() - make_interval(secs => $4)
                  AND request.blocked_at IS NULL AND request.next_attempt_at <= now()
                  AND (request.lease_until IS NULL OR request.lease_until < now())
                  AND NOT EXISTS (SELECT 1 FROM community_deletion_checkpoints checkpoint
                      WHERE checkpoint.request_id = request.id
                        AND checkpoint.stage = 'retention_pending'
                        AND checkpoint.unit_key = $5 AND checkpoint.status = 'completed')
                ORDER BY request.completed_at, request.id
                FOR UPDATE OF request SKIP LOCKED LIMIT 1
            )
            UPDATE community_deletion_requests request
            SET lease_owner = $2, lease_generation = lease_generation + 1,
                lease_until = now() + make_interval(secs => $3), updated_at = now()
            FROM candidate WHERE request.id = candidate.id
            RETURNING request.*"#,
        )
        .bind(request_id)
        .bind(owner)
        .bind(lease_seconds)
        .bind(due_seconds)
        .bind(SEARCH_INDEX_RESWEEP_UNIT)
        .bind(exclude)
        .bind(i16::from(signers))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let request = row_to_request(row)?;
        let lease = LeaseToken {
            request_id: request.id,
            owner: owner.to_owned(),
            generation: request.lease_generation,
            community_id: request.community_id,
            fence_generation: request.fence_generation,
        };
        Ok(Some(ClaimedDeletion { request, lease }))
    }

    /// Record the finished re-sweep under [`SEARCH_INDEX_RESWEEP_UNIT`],
    /// release its lease and return the documents it deleted.
    ///
    /// The count covers every attempt, including failed ones: each purge
    /// batch adds to the `retention_pending` purge checkpoint as it commits,
    /// so documents an earlier attempt deleted before failing are still
    /// reported.
    pub async fn complete_search_index_resweep(
        &self,
        token: &LeaseToken,
        search_index: bool,
    ) -> Result<u64> {
        let generation = require_fence_generation(token)?;
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::RetentionPending, generation).await?;
        let deleted: i64 = sqlx::query_scalar(
            "SELECT COALESCE((SELECT (detail->>'rows')::bigint \
               FROM community_deletion_checkpoints \
               WHERE request_id = $1 AND stage = 'retention_pending' AND unit_key = $2), 0)",
        )
        .bind(token.request_id)
        .bind(SEARCH_INDEX_PURGE_UNIT)
        .fetch_one(&mut *tx)
        .await?;
        let deleted = u64::try_from(deleted).unwrap_or(0);
        checkpoint_completed_tx(
            &mut tx,
            token,
            DeletionStage::RetentionPending,
            SEARCH_INDEX_RESWEEP_UNIT,
            serde_json::json!({
                "search_index": search_index,
                "deleted_search_documents": deleted,
            }),
        )
        .await?;
        release_resweep_lease_tx(&mut tx, token, None).await?;
        tx.commit().await?;
        Ok(deleted)
    }

    /// Record a failed re-sweep on its checkpoint and release the lease until
    /// `retry_after` has passed. The request stays finished: its `last_error`
    /// and block state describe the deletion, not the re-sweep, and a failed
    /// re-sweep never blocks it.
    pub async fn record_search_index_resweep_failure(
        &self,
        token: &LeaseToken,
        error: &str,
        retry_after: Duration,
    ) -> Result<()> {
        let generation = require_fence_generation(token)?;
        let bounded = bound_text(error, 4096);
        let mut tx = self.pool.begin().await?;
        verify_lease_and_fence(&mut tx, token, DeletionStage::RetentionPending, generation).await?;
        checkpoint_failed_tx(
            &mut tx,
            token,
            DeletionStage::RetentionPending,
            SEARCH_INDEX_RESWEEP_UNIT,
            &bounded,
        )
        .await?;
        release_resweep_lease_tx(&mut tx, token, Some(retry_after)).await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn release_resweep_lease_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    token: &LeaseToken,
    retry_after: Option<Duration>,
) -> Result<()> {
    let retry_seconds = retry_after.map(|delay| i64::try_from(delay.as_secs()).unwrap_or(i64::MAX));
    let affected = sqlx::query(
        "UPDATE community_deletion_requests \
         SET lease_owner = NULL, lease_until = NULL, updated_at = now(), \
             next_attempt_at = CASE WHEN $4::bigint IS NULL THEN next_attempt_at \
                                    ELSE now() + make_interval(secs => $4) END \
         WHERE id = $1 AND stage = 'retention_pending' \
           AND lease_owner = $2 AND lease_generation = $3",
    )
    .bind(token.request_id)
    .bind(&token.owner)
    .bind(token.generation)
    .bind(retry_seconds)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if affected != 1 {
        return Err(stale_lease_error(token));
    }
    Ok(())
}
