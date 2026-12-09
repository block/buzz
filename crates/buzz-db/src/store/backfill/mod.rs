//! Durable data backfills: PostgreSQL authority for registration, lifecycle,
//! exclusive claims, fenced batches and validated completion.
//!
//! This implements the persistence half of `docs/data-backfills.md`. One row
//! in `backfills` per stable ID holds the lifecycle, the captured bound, the
//! checkpoint, the claim and its generation, retry state and the latest
//! validation result. The relay (`buzz-relay/src/backfill.rs`) drives these
//! operations; this module owns every statement, so the SQLx boundary stays
//! in `buzz-db`.
//!
//! Fencing: claiming a row and every operator transition advance its
//! generation. Every write that can advance execution checks, in the same
//! statement that makes it, that the lifecycle allows it, that the generation
//! is the caller's and, for workers, that the caller still holds an unexpired
//! claim by `clock_timestamp()`. A batch's mutations and its checkpoint commit
//! in one transaction, so a stale worker's batch rolls back whole. Writes
//! serialize on the row lock, and every takeover or operator transition
//! changes the row, so a write that waited on that lock re-checks the new
//! generation and is rejected.

mod definition;
mod types;

#[cfg(test)]
mod postgres_tests;

use std::time::Duration;

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

pub use definition::{AnyBackfill, Backfill, BackfillTx, BoxFuture, StepResult};
pub use types::{
    BackfillId, BackfillRecord, BackfillState, Batch, BatchOutcome, BatchProgress, Claim, Control,
    Disposition, ExecutionLimits, InvalidBackfillId, InvalidLimits, RetryPolicy, StepError,
    StepErrorKind, Validation, ValidationOutcome, ValidationResult, MAX_DESCRIPTION_CHARS,
    MAX_DIAGNOSTIC_CHARS, MAX_ID_LEN, MAX_POSITION_BYTES,
};

use types::bounded;

use crate::{Db, DbError, Result};

/// Every column of `backfills`, in [`record`] order.
macro_rules! columns {
    () => {
        "id, description, state, upper_bound, checkpoint, generation, claim_owner, \
         claim_until, attempts, retry_at, batches, items, last_error, validation_outcome, \
         validation_detail, validated_at, registered_at, started_at, completed_at, updated_at"
    };
}

/// The state `resume` and `retry` return a row to: `validating` when no
/// admitted work remains, otherwise `running`.
macro_rules! resume_state {
    () => {
        "CASE WHEN upper_bound IS NULL OR checkpoint = upper_bound \
         THEN 'validating' ELSE 'running' END"
    };
}

/// A row a worker may claim: started, unclaimed or with a lapsed claim, and
/// past any retry backoff.
macro_rules! claimable {
    ($alias:literal) => {
        concat!(
            $alias,
            ".state IN ('running', 'validating') AND (",
            $alias,
            ".claim_owner IS NULL OR ",
            $alias,
            ".claim_until <= clock_timestamp()) AND (",
            $alias,
            ".retry_at IS NULL OR ",
            $alias,
            ".retry_at <= clock_timestamp())"
        )
    };
}

impl Db {
    /// The durable backfill store.
    pub fn backfill_store(&self) -> BackfillStore {
        BackfillStore {
            pool: self.pool.clone(),
            #[cfg(test)]
            commit_delay: None,
        }
    }
}

/// PostgreSQL persistence for backfills. Cheap to clone.
#[derive(Clone, Debug)]
pub struct BackfillStore {
    pool: PgPool,
    /// Test-only pause between a batch's fenced write and its commit.
    #[cfg(test)]
    commit_delay: Option<Duration>,
}

/// A batch that either finished without writing, or is ready to commit.
enum Prepared {
    Done(BatchOutcome),
    Commit(BackfillTx, BatchOutcome),
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

fn millis(duration: Duration) -> u128 {
    duration.as_millis().max(1)
}

fn record(row: &PgRow) -> Result<BackfillRecord> {
    let id: String = row.try_get("id")?;
    let state: String = row.try_get("state")?;
    let outcome: Option<String> = row.try_get("validation_outcome")?;
    Ok(BackfillRecord {
        id: BackfillId::new(id).map_err(|error| DbError::InvalidData(error.to_string()))?,
        description: row.try_get("description")?,
        state: BackfillState::parse(&state)?,
        upper_bound: row.try_get("upper_bound")?,
        checkpoint: row.try_get("checkpoint")?,
        generation: row.try_get("generation")?,
        claim_owner: row.try_get("claim_owner")?,
        claim_until: row.try_get("claim_until")?,
        attempts: row.try_get("attempts")?,
        retry_at: row.try_get("retry_at")?,
        batches: row.try_get("batches")?,
        items: row.try_get("items")?,
        last_error: row.try_get("last_error")?,
        validation_outcome: outcome
            .as_deref()
            .map(ValidationResult::parse)
            .transpose()?,
        validation_detail: row.try_get("validation_detail")?,
        validated_at: row.try_get("validated_at")?,
        registered_at: row.try_get("registered_at")?,
        started_at: row.try_get("started_at")?,
        completed_at: row.try_get("completed_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// Serialize a position, refusing ones the row cannot hold.
fn encode<P: Serialize>(position: &P) -> StepResult<Value> {
    let value = serde_json::to_value(position)
        .map_err(|_| StepError::blocked("position does not serialize"))?;
    if value.is_null() {
        return Err(StepError::blocked("position serializes to null"));
    }
    if value.to_string().len() > MAX_POSITION_BYTES {
        return Err(StepError::blocked("position exceeds the stored size bound"));
    }
    Ok(value)
}

/// Read a stored position as this process's definition understands it. A
/// value it cannot read fails closed: the row blocks for an operator.
fn decode<P: DeserializeOwned>(value: Option<&Value>, what: &str) -> StepResult<Option<P>> {
    value
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|_| {
                StepError::blocked(format!(
                    "cannot interpret the stored {what}; is another definition registered under this id?"
                ))
            })
        })
        .transpose()
}

/// Where a checkpoint leaves the row after a batch.
fn next_state<P: Ord>(last: Option<&P>, bound: &P) -> BackfillState {
    match last {
        Some(last) if last < bound => BackfillState::Running,
        _ => BackfillState::Validating,
    }
}

impl BackfillStore {
    /// Pause `delay` between each batch's fenced write and its commit.
    #[cfg(test)]
    pub(crate) fn with_commit_delay(mut self, delay: Duration) -> Self {
        self.commit_delay = Some(delay);
        self
    }

    /// Register `id`, or refresh its description. Idempotent: repeated, late
    /// or out-of-order registration converges on one row and never changes
    /// lifecycle, bound, checkpoint or claim.
    pub async fn register(&self, id: &BackfillId, description: &str) -> Result<BackfillRecord> {
        let description = bounded_description(description);
        let row = sqlx::query(concat!(
            "INSERT INTO backfills (id, description) VALUES ($1, $2) \
             ON CONFLICT (id) DO UPDATE SET description = EXCLUDED.description RETURNING ",
            columns!()
        ))
        .bind(id.as_str())
        .bind(&description)
        .fetch_one(&self.pool)
        .await?;
        record(&row)
    }

    /// The row for `id`, read fresh.
    pub async fn get(&self, id: &BackfillId) -> Result<Option<BackfillRecord>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM backfills WHERE id = $1"
        ))
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(record).transpose()
    }

    /// Every row, ordered by ID.
    pub async fn list(&self) -> Result<Vec<BackfillRecord>> {
        // The table holds one row per definition ever shipped: application
        // code bounds it.
        let rows = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM backfills ORDER BY id"
        ))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(record).collect()
    }

    /// The IDs in `ids` that are not `completed`, including unregistered ones.
    pub async fn incomplete(&self, ids: &[BackfillId]) -> Result<Vec<BackfillId>> {
        let ids: Vec<&str> = ids.iter().map(BackfillId::as_str).collect();
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT wanted.id FROM unnest($1::text[]) AS wanted(id) \
             LEFT JOIN backfills b ON b.id = wanted.id \
             WHERE b.state IS DISTINCT FROM 'completed' ORDER BY wanted.id",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|id| BackfillId::new(id).map_err(|error| DbError::InvalidData(error.to_string())))
            .collect()
    }

    /// `start`: from `pending`, capture the bound and enter `running` (or
    /// `validating` when the source set is empty) in one transaction. Any
    /// other state is already started and returns [`Control::Unchanged`].
    pub async fn start<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
    ) -> Result<Control> {
        let mut tx = BackfillTx {
            tx: self.pool.begin().await?,
        };
        set_batch_timeouts(&mut tx, limits).await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM backfills WHERE id = $1 FOR UPDATE"
        ))
        .bind(definition.id().as_str())
        .fetch_optional(&mut *tx.tx)
        .await?;
        let Some(row) = row else {
            return Ok(Control::Missing);
        };
        let current = record(&row)?;
        if current.state != BackfillState::Pending {
            return Ok(Control::Unchanged(current));
        }
        let bound = match definition
            .capture_bound(&mut tx)
            .await
            .and_then(|bound| bound.as_ref().map(encode).transpose())
        {
            Ok(bound) => bound,
            Err(error) => {
                drop(tx);
                self.note_start_failure(definition.id(), &error).await?;
                return Err(step_error_to_db(error));
            }
        };
        let state = if bound.is_some() {
            BackfillState::Running
        } else {
            BackfillState::Validating
        };
        let row = sqlx::query(concat!(
            "UPDATE backfills SET state = $2, upper_bound = $3, last_error = NULL, \
                 started_at = clock_timestamp(), generation = generation + 1, \
                 updated_at = clock_timestamp() \
             WHERE id = $1 AND state = 'pending' RETURNING ",
            columns!()
        ))
        .bind(definition.id().as_str())
        .bind(state.as_str())
        .bind(&bound)
        .fetch_one(&mut *tx.tx)
        .await?;
        let started = record(&row)?;
        tx.tx.commit().await?;
        Ok(Control::Applied(started))
    }

    /// Keep a failed `start`'s diagnostic on the still-`pending` row, so an
    /// operator can see why it has not started.
    async fn note_start_failure(&self, id: &BackfillId, error: &StepError) -> Result<()> {
        sqlx::query(
            "UPDATE backfills SET last_error = $2, updated_at = clock_timestamp() \
             WHERE id = $1 AND state = 'pending'",
        )
        .bind(id.as_str())
        .bind(bounded(error.diagnostic.clone()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `pause`: from `running` or `validating`, enter `paused`, advance the
    /// generation and drop the claim, so in-flight work fails its fence.
    pub async fn pause(&self, id: &BackfillId) -> Result<Control> {
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = 'paused', claim_owner = NULL, claim_until = NULL, \
                 generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state IN ('running', 'validating') RETURNING ",
            columns!()
        ));
        self.control(id, query, &[BackfillState::Paused]).await
    }

    /// `resume`: from `paused`, enter `running`, or `validating` when no
    /// admitted work remains.
    pub async fn resume(&self, id: &BackfillId) -> Result<Control> {
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = ",
            resume_state!(),
            ", generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state = 'paused' RETURNING ",
            columns!()
        ));
        self.control(
            id,
            query,
            &[BackfillState::Running, BackfillState::Validating],
        )
        .await
    }

    /// `retry`: from `blocked` or `failed`, return to `running` (or
    /// `validating`) at the existing bound and checkpoint, with fresh attempt
    /// accounting.
    pub async fn retry(&self, id: &BackfillId) -> Result<Control> {
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = ",
            resume_state!(),
            ", attempts = 0, retry_at = NULL, last_error = NULL, \
                 generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state IN ('blocked', 'failed') RETURNING ",
            columns!()
        ));
        self.control(
            id,
            query,
            &[BackfillState::Running, BackfillState::Validating],
        )
        .await
    }

    /// Apply an operator transition: `transition` updates the row bound to
    /// `$1` when its state allows, advancing the generation. Otherwise a row
    /// already in one of `converged` is unchanged and any other conflicts.
    async fn control(
        &self,
        id: &BackfillId,
        transition: sqlx::query::Query<'static, sqlx::Postgres, sqlx::postgres::PgArguments>,
        converged: &[BackfillState],
    ) -> Result<Control> {
        let row = transition
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        if let Some(row) = row {
            return Ok(Control::Applied(record(&row)?));
        }
        Ok(match self.get(id).await? {
            None => Control::Missing,
            Some(current) if converged.contains(&current.state) => Control::Unchanged(current),
            Some(current) => Control::Conflict(current),
        })
    }

    /// Claim one claimable row among `known`: `running` or `validating`, not
    /// claimed by anyone else, and past any retry backoff. The least recently
    /// changed row goes first, so backfills take turns. Rows this process
    /// does not know are never claimed.
    pub async fn claim(
        &self,
        known: &[BackfillId],
        owner: &str,
        lease: Duration,
    ) -> Result<Option<Claim>> {
        let known: Vec<&str> = known.iter().map(BackfillId::as_str).collect();
        let row = sqlx::query(concat!(
            "UPDATE backfills b SET generation = b.generation + 1, claim_owner = $2, \
                 claim_until = clock_timestamp() + make_interval(secs => $3), \
                 updated_at = clock_timestamp() \
             FROM (SELECT c.id FROM backfills c WHERE c.id = ANY($1) AND ",
            claimable!("c"),
            " ORDER BY c.updated_at, c.id LIMIT 1 FOR UPDATE SKIP LOCKED) picked \
             WHERE b.id = picked.id AND ",
            claimable!("b"),
            " RETURNING b.id, b.generation, b.state"
        ))
        .bind(&known)
        .bind(owner)
        .bind(seconds(lease))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id: String = row.try_get("id")?;
        let state: String = row.try_get("state")?;
        Ok(Some(Claim {
            id: BackfillId::new(id).map_err(|error| DbError::InvalidData(error.to_string()))?,
            owner: owner.to_owned(),
            generation: row.try_get("generation")?,
            state: BackfillState::parse(&state)?,
        }))
    }

    /// Extend `claim` by `lease`. Returns `false` when the claim is no longer
    /// current; the caller must stop.
    pub async fn renew(&self, claim: &Claim, lease: Duration) -> Result<bool> {
        let renewed = sqlx::query(
            "UPDATE backfills SET claim_until = clock_timestamp() + make_interval(secs => $4) \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 \
               AND claim_until > clock_timestamp() AND state IN ('running', 'validating')",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(seconds(lease))
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(renewed == 1)
    }

    /// Give up `claim` if it is still current. The row keeps its state, so
    /// another worker may claim it at once.
    pub async fn release(&self, claim: &Claim) -> Result<()> {
        sqlx::query(
            "UPDATE backfills SET claim_owner = NULL, claim_until = NULL \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Run one batch of `definition` under `claim`.
    ///
    /// The batch's mutations, the checkpoint advance, its counters and the
    /// claim renewal commit together, and only while `claim` is current. A
    /// definition error, a timeout, an out-of-range checkpoint or a failed
    /// fence rolls everything back. Errors are then durably recorded with
    /// [`BackfillStore::record_failure`].
    ///
    /// The time bound covers the work, not the `COMMIT`. A failed `COMMIT`
    /// may still have committed, so it returns an error without recording a
    /// failure; the next batch resumes from whatever checkpoint committed.
    pub async fn run_batch<B: Backfill>(
        &self,
        definition: &B,
        claim: &Claim,
        limits: &ExecutionLimits,
    ) -> Result<BatchOutcome> {
        check_definition(definition.id(), claim)?;
        let attempt = tokio::time::timeout(
            limits.batch_timeout,
            self.batch_transaction(definition, claim, limits),
        )
        .await;
        let error = match attempt {
            Ok(Ok(Prepared::Done(outcome))) => return Ok(outcome),
            Ok(Ok(Prepared::Commit(tx, outcome))) => {
                self.commit_batch(tx).await?;
                return Ok(outcome);
            }
            Ok(Err(error)) => error,
            Err(_) => StepError::retryable("batch exceeded its time bound"),
        };
        let disposition = self
            .record_failure(claim, BackfillState::Running, &error, &limits.retry)
            .await?;
        Ok(BatchOutcome::Failed(disposition))
    }

    async fn commit_batch(&self, tx: BackfillTx) -> Result<()> {
        #[cfg(test)]
        if let Some(delay) = self.commit_delay {
            tokio::time::sleep(delay).await;
        }
        tx.tx.commit().await?;
        Ok(())
    }

    async fn batch_transaction<B: Backfill>(
        &self,
        definition: &B,
        claim: &Claim,
        limits: &ExecutionLimits,
    ) -> StepResult<Prepared> {
        let mut tx = BackfillTx {
            tx: self.pool.begin().await?,
        };
        set_batch_timeouts(&mut tx, limits).await?;
        let Some(current) = self.current(&mut tx, claim).await? else {
            return Ok(Prepared::Done(BatchOutcome::Stale));
        };
        match current.state {
            BackfillState::Running => {}
            BackfillState::Validating => return Ok(Prepared::Done(BatchOutcome::NeedsValidation)),
            _ => return Ok(Prepared::Done(BatchOutcome::Stale)),
        }
        let bound: Option<B::Position> = decode(current.upper_bound.as_ref(), "bound")?;
        let checkpoint: Option<B::Position> = decode(current.checkpoint.as_ref(), "checkpoint")?;
        let (last, items) = match &bound {
            // An empty source set, or a checkpoint already at the bound,
            // leaves no admitted work.
            None => (None, 0),
            Some(bound) if checkpoint.as_ref() >= Some(bound) => (None, 0),
            Some(bound) => {
                let limit = definition.batch_limit();
                let progress = definition
                    .run_batch(
                        &mut tx,
                        Batch {
                            after: checkpoint.as_ref(),
                            through: bound,
                            limit,
                        },
                    )
                    .await?;
                if progress.items > limit.get() {
                    return Err(StepError::blocked("batch exceeded its declared item bound"));
                }
                if let Some(last) = &progress.last {
                    if checkpoint
                        .as_ref()
                        .is_some_and(|checkpoint| last <= checkpoint)
                    {
                        return Err(StepError::blocked("checkpoint did not advance"));
                    }
                    if last > bound {
                        return Err(StepError::blocked("checkpoint passed the bound"));
                    }
                }
                (progress.last, progress.items)
            }
        };
        let state = match (&bound, last.as_ref()) {
            (Some(bound), Some(last)) => next_state(Some(last), bound),
            _ => BackfillState::Validating,
        };
        let new_checkpoint = match (&last, &bound) {
            (Some(last), _) => Some(encode(last)?),
            // No source rows remain through the bound, so every position is
            // covered. Recording that keeps a later resume or retry in
            // validation instead of rerunning exhausted work.
            (None, Some(bound)) => Some(encode(bound)?),
            (None, None) => None,
        };
        let committed = sqlx::query(
            "UPDATE backfills SET checkpoint = COALESCE($5, checkpoint), state = $6, \
                 batches = batches + 1, items = items + $7, attempts = 0, retry_at = NULL, \
                 last_error = NULL, \
                 claim_until = clock_timestamp() + make_interval(secs => $8), \
                 updated_at = clock_timestamp() \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 \
               AND claim_until > clock_timestamp() AND state = 'running' \
               AND checkpoint IS NOT DISTINCT FROM $4",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(&current.checkpoint)
        .bind(&new_checkpoint)
        .bind(state.as_str())
        .bind(i64::from(items))
        .bind(seconds(limits.lease))
        .execute(&mut *tx.tx)
        .await?
        .rows_affected();
        if committed != 1 {
            // Dropping the transaction rolls the batch back.
            return Ok(Prepared::Done(BatchOutcome::Stale));
        }
        Ok(Prepared::Commit(
            tx,
            match state {
                BackfillState::Running => BatchOutcome::Advanced { items },
                _ => BatchOutcome::ReachedBound { items },
            },
        ))
    }

    /// The row, when `claim` is still current on it.
    async fn current(&self, tx: &mut BackfillTx, claim: &Claim) -> Result<Option<BackfillRecord>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM backfills WHERE id = $1 AND generation = $2 \
               AND claim_owner = $3 AND claim_until > clock_timestamp()"
        ))
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .fetch_optional(&mut *tx.tx)
        .await?;
        row.as_ref().map(record).transpose()
    }

    /// Durably classify a failed step under `claim`, which held the row in
    /// `state`, and drop the claim. A retryable error counts an attempt and
    /// schedules a retry with exponential backoff, or fails the row once
    /// `policy.max_attempts` is reached. A blocking error blocks the row.
    pub async fn record_failure(
        &self,
        claim: &Claim,
        state: BackfillState,
        error: &StepError,
        policy: &RetryPolicy,
    ) -> Result<Disposition> {
        let blocked = error.kind == StepErrorKind::Blocked;
        let row = sqlx::query(
            "UPDATE backfills SET \
                 attempts = CASE WHEN $5 THEN attempts ELSE attempts + 1 END, \
                 state = CASE WHEN $5 THEN 'blocked' \
                              WHEN attempts + 1 >= $6 THEN 'failed' ELSE state END, \
                 retry_at = CASE WHEN $5 OR attempts + 1 >= $6 THEN NULL \
                     ELSE clock_timestamp() + make_interval(secs => \
                         LEAST($8::float8, $7::float8 * power(2::float8, attempts))) END, \
                 last_error = $9, claim_owner = NULL, claim_until = NULL, \
                 updated_at = clock_timestamp() \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 AND state = $4 \
             RETURNING state",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(state.as_str())
        .bind(blocked)
        .bind(i32::try_from(policy.max_attempts).unwrap_or(i32::MAX))
        .bind(seconds(policy.initial_backoff))
        .bind(seconds(policy.max_backoff))
        .bind(bounded(error.diagnostic.clone()))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(Disposition::Stale);
        };
        let state: String = row.try_get("state")?;
        Ok(match BackfillState::parse(&state)? {
            BackfillState::Blocked => Disposition::Blocked,
            BackfillState::Failed => Disposition::Failed,
            _ => Disposition::RetryScheduled,
        })
    }

    /// Validate `definition` under `claim` and complete the row when the
    /// postcondition holds.
    ///
    /// The claim is first extended to cover the whole validation, so nothing
    /// renews beside it and validation needs one connection. Validation runs
    /// in a read-only transaction. The result then commits in a second
    /// statement that checks the row is still `validating` under this claim,
    /// so a paused or taken-over validation cannot complete. A violated
    /// postcondition fails the row; a step error is recorded like a batch
    /// error. If the worker dies mid-validation, takeover waits for the
    /// extended claim: at most `validation_timeout + lease`.
    pub async fn validate_and_complete<B: Backfill>(
        &self,
        definition: &B,
        claim: &Claim,
        limits: &ExecutionLimits,
    ) -> Result<ValidationOutcome> {
        check_definition(definition.id(), claim)?;
        if !self
            .renew(claim, limits.validation_timeout + limits.lease)
            .await?
        {
            return Ok(ValidationOutcome::Stale);
        }
        let verdict = tokio::time::timeout(
            limits.validation_timeout,
            self.read_validation(definition, claim, limits),
        )
        .await;
        let verdict = match verdict {
            Ok(Ok(Some(verdict))) => verdict,
            Ok(Ok(None)) => return Ok(ValidationOutcome::Stale),
            Ok(Err(error)) => {
                return self
                    .record_failure(claim, BackfillState::Validating, &error, &limits.retry)
                    .await
                    .map(ValidationOutcome::Failed);
            }
            Err(_) => {
                let error = StepError::retryable("validation exceeded its time bound");
                return self
                    .record_failure(claim, BackfillState::Validating, &error, &limits.retry)
                    .await
                    .map(ValidationOutcome::Failed);
            }
        };
        let (state, outcome, detail) = match &verdict {
            Validation::Holds => (BackfillState::Completed, ValidationResult::Success, None),
            Validation::Violated(why) => (
                BackfillState::Failed,
                ValidationResult::Failure,
                Some(bounded(why.clone())),
            ),
        };
        let committed = sqlx::query(
            "UPDATE backfills SET state = $4, validation_outcome = $5, validation_detail = $6, \
                 validated_at = clock_timestamp(), \
                 completed_at = CASE WHEN $4 = 'completed' THEN clock_timestamp() END, \
                 claim_owner = NULL, claim_until = NULL, updated_at = clock_timestamp() \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 \
               AND claim_until > clock_timestamp() AND state = 'validating'",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(state.as_str())
        .bind(outcome.as_str())
        .bind(&detail)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(match (committed, verdict) {
            (1, Validation::Holds) => ValidationOutcome::Completed,
            (1, Validation::Violated(_)) => ValidationOutcome::Failed(Disposition::Failed),
            _ => ValidationOutcome::Stale,
        })
    }

    /// Run the definition's validation on a read-only transaction. `None`
    /// when the claim is not current or the row is not `validating`.
    async fn read_validation<B: Backfill>(
        &self,
        definition: &B,
        claim: &Claim,
        limits: &ExecutionLimits,
    ) -> StepResult<Option<Validation>> {
        let mut tx = BackfillTx {
            tx: self.pool.begin().await?,
        };
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx.tx)
            .await?;
        set_statement_timeout(&mut tx, limits.validation_timeout).await?;
        let Some(current) = self.current(&mut tx, claim).await? else {
            return Ok(None);
        };
        if current.state != BackfillState::Validating {
            return Ok(None);
        }
        let bound: Option<B::Position> = decode(current.upper_bound.as_ref(), "bound")?;
        let verdict = definition.validate(&mut tx, bound.as_ref()).await?;
        tx.tx.rollback().await?;
        Ok(Some(verdict))
    }
}

/// Refuse to run `claim` with another definition: its steps would mutate or
/// validate one target and advance another's row.
fn check_definition(id: &BackfillId, claim: &Claim) -> Result<()> {
    if id == &claim.id {
        Ok(())
    } else {
        Err(DbError::InvalidData(format!(
            "backfill definition {id} cannot run the claim for {}",
            claim.id
        )))
    }
}

async fn set_batch_timeouts(tx: &mut BackfillTx, limits: &ExecutionLimits) -> Result<()> {
    set_statement_timeout(tx, limits.batch_timeout).await?;
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(millis(limits.lock_timeout).to_string())
        .execute(&mut *tx.tx)
        .await?;
    Ok(())
}

async fn set_statement_timeout(tx: &mut BackfillTx, timeout: Duration) -> Result<()> {
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(millis(timeout).to_string())
        .execute(&mut *tx.tx)
        .await?;
    Ok(())
}

fn bounded_description(description: &str) -> String {
    description.chars().take(MAX_DESCRIPTION_CHARS).collect()
}

/// `start` runs outside a claim, so a failing bound capture is the caller's
/// error, not a retry-counted failure: the row stays `pending` with the
/// diagnostic in `last_error`.
fn step_error_to_db(error: StepError) -> DbError {
    DbError::InvalidData(format!("backfill start failed: {}", error.diagnostic))
}
