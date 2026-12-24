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
//! generation. Every worker write first takes the row lock, then checks in
//! its own statement that the lifecycle allows it, that the generation is the
//! caller's, and that the caller still holds an unexpired claim by
//! `clock_timestamp()`. Locking first means the time is read after any lock
//! wait, so a claim that expired while the write waited is rejected. A batch's
//! mutations and its checkpoint commit in one transaction, so a stale
//! worker's batch rolls back whole.

mod definition;
mod example;
mod types;

#[cfg(test)]
mod postgres_tests;

use std::time::Duration;

use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};

pub use definition::{AnyBackfill, Backfill, BackfillTx, BoxFuture, StepResult};
pub use example::{EventPosition, EventsWalk, EXAMPLE_BACKFILL_ID};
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

/// The `SET` list that classifies a failed step, from `$kind` (a
/// [`StepErrorKind`] name), `$max` (`max_attempts`) and the backoff seconds
/// `$initial` and `$cap`. A retryable error counts an attempt and backs off
/// exponentially, or fails the row at `$max`. A blocking error blocks it. A
/// deferral waits `$cap` and counts nothing.
macro_rules! failure_accounting {
    ($kind:literal, $max:literal, $initial:literal, $cap:literal) => {
        concat!(
            "attempts = CASE WHEN ",
            $kind,
            " = 'retryable' THEN attempts + 1 ELSE attempts END, \
             state = CASE WHEN ",
            $kind,
            " = 'blocked' THEN 'blocked' \
                 WHEN ",
            $kind,
            " = 'retryable' AND attempts + 1 >= ",
            $max,
            " THEN 'failed' \
                 ELSE state END, \
             retry_at = CASE WHEN ",
            $kind,
            " = 'blocked' \
                     OR (",
            $kind,
            " = 'retryable' AND attempts + 1 >= ",
            $max,
            ") THEN NULL \
                 WHEN ",
            $kind,
            " = 'deferred' \
                     THEN clock_timestamp() + make_interval(secs => ",
            $cap,
            "::float8) \
                 ELSE clock_timestamp() + make_interval(secs => \
                     LEAST(",
            $cap,
            "::float8, ",
            $initial,
            "::float8 * power(2::float8, attempts))) END"
        )
    };
}

/// Extra client-side time a bound capture gets past its `statement_timeout`,
/// so the server cancels a slow statement first and the failure is recorded
/// on the same connection.
const CAPTURE_GRACE: Duration = Duration::from_secs(1);

// Declared after the SQL macros, which it uses.
mod operator;

use operator::{read_row, try_validation_lock, validate_read_only, Admission};
pub use operator::{Audited, Checked, LatestCheck, OperatorAction, OperatorRequest, Outcome};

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
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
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
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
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
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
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
    /// `validating` when the source set is empty) in one transaction, audited
    /// for `request`. A row that is `running`, `validating` or `completed` has
    /// started and returns [`Control::Unchanged`]; a `paused`, `blocked` or
    /// `failed` one needs `resume` or `retry` and returns
    /// [`Control::Conflict`].
    ///
    /// Capture runs under the row lock, in a savepoint, within
    /// `batch_timeout`. A failed capture is recorded like a failed batch: a
    /// retryable error counts an attempt and sets `retry_at`, and the row
    /// stays `pending` until `max_attempts` fails it; a blocking error blocks
    /// it. It returns [`Control::StartFailed`]. `retry` returns a row that
    /// never started to `pending`, so its bound is still captured at its
    /// first successful start.
    pub async fn start<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
        request: &OperatorRequest,
    ) -> Result<Audited<Control>> {
        self.start_inner(definition, limits, Some(request)).await
    }

    /// `start` for automatic startup: a `pending` row still waiting out a
    /// failed start's backoff is left alone and returns [`Control::Unchanged`].
    /// A row another replica is starting is skipped, and the backoff is
    /// rechecked under the row lock, so replicas that race on one due row
    /// make one attempt. Automatic starts are not operator controls and are
    /// not audited.
    pub async fn start_when_due<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
    ) -> Result<Control> {
        match self.start_inner(definition, limits, None).await? {
            Audited::Fresh(control) => Ok(control),
            other => Err(DbError::InvalidData(format!(
                "an unaudited start returned {other:?}"
            ))),
        }
    }

    /// The IDs in `ids` that are `pending` and past any start backoff.
    pub async fn due_starts(&self, ids: &[BackfillId]) -> Result<Vec<BackfillId>> {
        let ids: Vec<&str> = ids.iter().map(BackfillId::as_str).collect();
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM backfills WHERE id = ANY($1) AND state = 'pending' \
               AND (retry_at IS NULL OR retry_at <= clock_timestamp()) ORDER BY id",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|id| BackfillId::new(id).map_err(|error| DbError::InvalidData(error.to_string())))
            .collect()
    }

    /// `start` with an operator `request`, or automatic when `None`. Only an
    /// automatic start skips a locked row and honors the start backoff.
    async fn start_inner<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
        request: Option<&OperatorRequest>,
    ) -> Result<Audited<Control>> {
        let id = definition.id();
        let action = OperatorAction::Start;
        let mut tx = self.pool.begin().await?;
        if let Some(request) = request {
            // An operator start is an `Operators` action; an automatic start
            // is not. The mode lock comes before the request lock, the order
            // a `backfill_start` command takes them in.
            crate::store::operator_commands::require_single_signer(&mut tx).await?;
            operator::lock_request(&mut tx, request).await?;
        }
        set_batch_timeouts(&mut tx, limits).await?;
        let tx = match request {
            Some(request) => {
                lock_row(&mut tx, id).await?;
                match self.admit(tx, request, action, id).await? {
                    Admission::Proceed(tx) => tx,
                    Admission::Done(done) => return Ok(*done),
                }
            }
            None => {
                // Another replica holding the lock is already starting it.
                let locked =
                    sqlx::query("SELECT 1 FROM backfills WHERE id = $1 FOR UPDATE SKIP LOCKED")
                        .bind(id.as_str())
                        .fetch_optional(&mut *tx)
                        .await?
                        .is_some();
                if !locked {
                    drop(tx);
                    return Ok(Audited::Fresh(match self.get(id).await? {
                        Some(current) => Control::Unchanged(current),
                        None => Control::Missing,
                    }));
                }
                tx
            }
        };
        let current =
            match start_locked(BackfillTx { tx }, definition, limits, request.is_some()).await? {
                Started::Settle(tx, prior, control) => {
                    return self.settle(tx, request, action, id, prior, control).await
                }
                Started::TimedOut(current) => current,
            };
        // The capture timed out and its transaction was dropped; SQLx rolls
        // it back when the connection returns to the pool. Record the attempt
        // in a new pooled transaction, fenced to the row and generation as
        // read.
        let error = StepError::retryable("bound capture exceeded its time bound");
        let mut fresh = self.begin(request).await?;
        set_batch_timeouts(&mut fresh, limits).await?;
        lock_row(&mut fresh, id).await?;
        // A use of this request ID that committed meanwhile answers instead.
        if let Some(request) = request {
            fresh = match self.admit(fresh, request, action, id).await? {
                Admission::Proceed(tx) => tx,
                Admission::Done(done) => return Ok(*done),
            };
        }
        let failed = record_start_failure(
            &mut fresh,
            &current,
            &error,
            &limits.retry,
            request.is_some(),
        )
        .await?;
        let prior = Some(current.state);
        self.settle(fresh, request, action, id, prior, failed).await
    }

    /// An operator `start` of `definition` on `tx`, which the caller commits
    /// with other work (an operator command's receipt). Nothing commits here:
    /// a request ID another action or actor used answers
    /// [`Audited::RequestReused`] with its audit row staged on `tx`. A
    /// capture that times out takes `tx` with it and answers
    /// [`TransactionStart::TimedOut`]: the caller records the attempt with
    /// [`Self::record_start_timeout_in_transaction`] on a fresh transaction,
    /// as a direct start does. The batch time limits set for the capture are
    /// reset before returning.
    pub async fn start_in_transaction<B: Backfill>(
        &self,
        mut tx: Transaction<'static, Postgres>,
        definition: &B,
        limits: &ExecutionLimits,
        request: &OperatorRequest,
    ) -> Result<TransactionStart> {
        let id = definition.id();
        let action = OperatorAction::Start;
        operator::lock_request(&mut tx, request).await?;
        set_batch_timeouts(&mut tx, limits).await?;
        lock_row(&mut tx, id).await?;
        let audited = match self.admit_open(&mut tx, request, action, id).await? {
            Some(done) => done,
            None => match start_locked(BackfillTx { tx }, definition, limits, true).await? {
                Started::Settle(settled, prior, control) => {
                    tx = settled;
                    operator::append_outcome(&mut tx, request, action, id, prior, &control).await?;
                    Audited::Fresh(control)
                }
                Started::TimedOut(current) => {
                    return Ok(TransactionStart::TimedOut(Box::new(current)))
                }
            },
        };
        reset_timeouts(&mut tx).await?;
        Ok(TransactionStart::Settled(tx, Box::new(audited)))
    }

    /// Record a [`TransactionStart::TimedOut`] start attempt on `tx`, a
    /// fresh transaction the caller commits with its own work: the same
    /// bounded retry and failure accounting as a direct start's timeout,
    /// fenced to `current`'s row and generation. A use of the request ID
    /// that committed meanwhile answers instead.
    pub async fn record_start_timeout_in_transaction(
        &self,
        mut tx: Transaction<'static, Postgres>,
        current: &BackfillRecord,
        limits: &ExecutionLimits,
        request: &OperatorRequest,
    ) -> Result<(Transaction<'static, Postgres>, Audited<Control>)> {
        let id = &current.id;
        let action = OperatorAction::Start;
        operator::lock_request(&mut tx, request).await?;
        set_batch_timeouts(&mut tx, limits).await?;
        lock_row(&mut tx, id).await?;
        let audited = match self.admit_open(&mut tx, request, action, id).await? {
            Some(done) => done,
            None => {
                let error = StepError::retryable("bound capture exceeded its time bound");
                let failed =
                    record_start_failure(&mut tx, current, &error, &limits.retry, true).await?;
                let prior = Some(current.state);
                operator::append_outcome(&mut tx, request, action, id, prior, &failed).await?;
                Audited::Fresh(failed)
            }
        };
        reset_timeouts(&mut tx).await?;
        Ok((tx, audited))
    }

    /// `pause`: from `running` or `validating`, enter `paused`, advance the
    /// generation and drop the claim, so in-flight work fails its fence.
    pub async fn pause(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
    ) -> Result<Audited<Control>> {
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = 'paused', claim_owner = NULL, claim_until = NULL, \
                 generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state IN ('running', 'validating') RETURNING ",
            columns!()
        ));
        self.control(
            id,
            request,
            OperatorAction::Pause,
            query,
            &[BackfillState::Paused],
        )
        .await
    }

    /// `resume`: from `paused`, enter `running`, or `validating` when no
    /// admitted work remains.
    pub async fn resume(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
    ) -> Result<Audited<Control>> {
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = ",
            resume_state!(),
            ", generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state = 'paused' RETURNING ",
            columns!()
        ));
        self.control(
            id,
            request,
            OperatorAction::Resume,
            query,
            &[BackfillState::Running, BackfillState::Validating],
        )
        .await
    }

    /// `retry`: from `blocked` or `failed`, return to `running` (or
    /// `validating`) at the existing bound and checkpoint, with fresh attempt
    /// accounting. A row whose start failed has no bound yet and returns to
    /// `pending`.
    pub async fn retry(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
    ) -> Result<Audited<Control>> {
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
        let query = sqlx::query(concat!(
            "UPDATE backfills SET state = CASE WHEN started_at IS NULL THEN 'pending' ELSE ",
            resume_state!(),
            " END, attempts = 0, retry_at = NULL, last_error = NULL, \
                 generation = generation + 1, updated_at = clock_timestamp() \
             WHERE id = $1 AND state IN ('blocked', 'failed') RETURNING ",
            columns!()
        ));
        self.control(
            id,
            request,
            OperatorAction::Retry,
            query,
            &[
                BackfillState::Pending,
                BackfillState::Running,
                BackfillState::Validating,
            ],
        )
        .await
    }

    /// Apply an operator transition under the row lock and audit it in the
    /// same transaction: `transition` updates the row bound to `$1` when its
    /// state allows, advancing the generation. Otherwise a row already in one
    /// of `converged` is unchanged and any other conflicts. A settled
    /// `request` replays its recorded outcome.
    async fn control(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
        action: OperatorAction,
        transition: sqlx::query::Query<'static, sqlx::Postgres, sqlx::postgres::PgArguments>,
        converged: &[BackfillState],
    ) -> Result<Audited<Control>> {
        let mut tx = self.begin(Some(request)).await?;
        lock_row(&mut tx, id).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(*done),
        };
        let Some(prior) = read_row(&mut tx, id).await? else {
            return self
                .settle(tx, Some(request), action, id, None, Control::Missing)
                .await;
        };
        let control = match transition
            .bind(id.as_str())
            .fetch_optional(&mut *tx)
            .await?
        {
            Some(row) => Control::Applied(record(&row)?),
            None if converged.contains(&prior.state) => Control::Unchanged(prior.clone()),
            None => Control::Conflict(prior.clone()),
        };
        self.settle(tx, Some(request), action, id, Some(prior.state), control)
            .await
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
        // The pick runs once as a materialized CTE. As a FROM subquery the
        // planner may rescan it per joined row, and each rescan can lock and
        // claim another row that this call never returns.
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
        let row = sqlx::query(concat!(
            "WITH picked AS MATERIALIZED (SELECT c.id FROM backfills c WHERE c.id = ANY($1) AND ",
            claimable!("c"),
            " ORDER BY c.updated_at, c.id LIMIT 1 FOR UPDATE SKIP LOCKED) \
             UPDATE backfills b SET generation = b.generation + 1, claim_owner = $2, \
                 claim_until = clock_timestamp() + make_interval(secs => $3), \
                 updated_at = clock_timestamp() \
             FROM picked WHERE b.id = picked.id \
             RETURNING b.id, b.generation, b.state"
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
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, &claim.id).await?;
        let renewed = sqlx::query(
            "UPDATE backfills SET claim_until = clock_timestamp() + make_interval(secs => $4) \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 \
               AND claim_until > clock_timestamp() AND state IN ('running', 'validating')",
        )
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(seconds(lease))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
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
    /// The work and the `COMMIT` each get `batch_timeout`. A `COMMIT` that
    /// fails or times out may still have committed, so it returns an error
    /// without recording a failure; the next batch rereads whatever
    /// checkpoint committed.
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
                tokio::time::timeout(limits.batch_timeout, self.commit_batch(tx))
                    .await
                    .map_err(|_| commit_timed_out())??;
                return Ok(outcome);
            }
            Ok(Err(error)) => error,
            Err(_) => StepError::retryable("batch exceeded its time bound"),
        };
        let disposition = self
            .record_failure(claim, BackfillState::Running, &error, limits)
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
        set_batch_timeouts(&mut tx.tx, limits).await?;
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
        lock_row(&mut tx.tx, &claim.id).await?;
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
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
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
    /// `max_attempts` is reached. A blocking error blocks the row. A
    /// deferral waits `max_backoff` and counts nothing. A claim that expired
    /// records nothing and returns [`Disposition::Stale`].
    pub async fn record_failure(
        &self,
        claim: &Claim,
        state: BackfillState,
        error: &StepError,
        limits: &ExecutionLimits,
    ) -> Result<Disposition> {
        let policy = &limits.retry;
        let mut tx = self.pool.begin().await?;
        // Bounded like a batch: with `lease >= 2 * batch_timeout` (see
        // [`ExecutionLimits::validated`]) the write ends inside the claim.
        set_batch_timeouts(&mut tx, limits).await?;
        lock_row(&mut tx, &claim.id).await?;
        // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
        let row = sqlx::query(concat!(
            "UPDATE backfills SET ",
            failure_accounting!("$5::text", "$6", "$7", "$8"),
            ", last_error = $9, claim_owner = NULL, claim_until = NULL, \
                 updated_at = clock_timestamp() \
             WHERE id = $1 AND generation = $2 AND claim_owner = $3 AND state = $4 \
               AND claim_until > clock_timestamp() \
             RETURNING state"
        ))
        .bind(claim.id.as_str())
        .bind(claim.generation)
        .bind(&claim.owner)
        .bind(state.as_str())
        .bind(error.kind.as_str())
        .bind(i32::try_from(policy.max_attempts).unwrap_or(i32::MAX))
        .bind(seconds(policy.initial_backoff))
        .bind(seconds(policy.max_backoff))
        .bind(bounded(error.diagnostic.clone()))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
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
    /// renews beside it and validation needs one connection. One transaction
    /// takes the backfill's validation lock, runs validation in a read-only
    /// savepoint and commits the result in a statement that checks the row is
    /// still `validating` under this claim, so a paused or taken-over
    /// validation cannot complete and an operator's diagnostic validation
    /// never overlaps it. While one runs, this returns
    /// [`ValidationOutcome::Busy`]. A violated postcondition fails the row; a
    /// step error is recorded like a batch error. If the worker dies
    /// mid-validation, takeover waits for the extended claim: at most
    /// `validation_timeout + lease`.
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
        let read = tokio::time::timeout(
            limits.validation_timeout,
            self.read_validation(definition, claim, limits),
        )
        .await;
        let (mut tx, verdict) = match read {
            Ok(Ok(ValidationRead::Verdict(tx, verdict))) => (tx, verdict),
            Ok(Ok(ValidationRead::Stale)) => return Ok(ValidationOutcome::Stale),
            Ok(Ok(ValidationRead::Busy)) => return Ok(ValidationOutcome::Busy),
            Ok(Err(error)) => {
                return self
                    .record_failure(claim, BackfillState::Validating, &error, limits)
                    .await
                    .map(ValidationOutcome::Failed);
            }
            Err(_) => {
                let error = StepError::retryable("validation exceeded its time bound");
                return self
                    .record_failure(claim, BackfillState::Validating, &error, limits)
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
        lock_row(&mut tx, &claim.id).await?;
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
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(match (committed, verdict) {
            (1, Validation::Holds) => ValidationOutcome::Completed,
            (1, Validation::Violated(_)) => ValidationOutcome::Failed(Disposition::Failed),
            _ => ValidationOutcome::Stale,
        })
    }

    /// Run the definition's validation under the validation lock, in a
    /// read-only savepoint of the transaction it returns with the verdict.
    async fn read_validation<B: Backfill>(
        &self,
        definition: &B,
        claim: &Claim,
        limits: &ExecutionLimits,
    ) -> StepResult<ValidationRead> {
        let mut tx = BackfillTx {
            tx: self.pool.begin().await?,
        };
        set_statement_timeout(&mut tx.tx, limits.validation_timeout).await?;
        if !try_validation_lock(&mut tx.tx, &claim.id).await? {
            return Ok(ValidationRead::Busy);
        }
        let Some(current) = self.current(&mut tx, claim).await? else {
            return Ok(ValidationRead::Stale);
        };
        if current.state != BackfillState::Validating {
            return Ok(ValidationRead::Stale);
        }
        let bound: Option<B::Position> = decode(current.upper_bound.as_ref(), "bound")?;
        let verdict = validate_read_only(&mut tx, definition, bound.as_ref()).await??;
        Ok(ValidationRead::Verdict(tx.tx, verdict))
    }
}

/// What the worker's validation read found.
enum ValidationRead {
    /// The claim is not current or the row is not `validating`.
    Stale,
    /// Another validation holds the lock.
    Busy,
    /// The verdict, with the transaction that holds the validation lock.
    Verdict(sqlx::Transaction<'static, sqlx::Postgres>, Validation),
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

async fn set_batch_timeouts(conn: &mut PgConnection, limits: &ExecutionLimits) -> Result<()> {
    set_statement_timeout(conn, limits.batch_timeout).await?;
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(millis(limits.lock_timeout).to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn set_statement_timeout(conn: &mut PgConnection, timeout: Duration) -> Result<()> {
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(millis(timeout).to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Take the row lock for `id` (a no-op when the row is missing). Every
/// worker write takes it before its guarded statement, so that statement
/// reads `clock_timestamp()` after any lock wait.
/// Return `tx`'s statement and lock timeouts to the defaults after a
/// bounded capture, for the caller's work that commits with it.
async fn reset_timeouts(tx: &mut Transaction<'static, Postgres>) -> Result<()> {
    sqlx::query("SET LOCAL statement_timeout TO DEFAULT")
        .execute(&mut **tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout TO DEFAULT")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn lock_row(conn: &mut PgConnection, id: &BackfillId) -> Result<()> {
    sqlx::query("SELECT 1 FROM backfills WHERE id = $1 FOR UPDATE")
        .bind(id.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// What [`BackfillStore::start_in_transaction`] left the caller.
pub enum TransactionStart {
    /// Settled on the transaction, to commit with the caller's work.
    Settled(Transaction<'static, Postgres>, Box<Audited<Control>>),
    /// The capture timed out and its transaction is gone. Carries the row
    /// as read before the capture, for
    /// [`BackfillStore::record_start_timeout_in_transaction`].
    TimedOut(Box<BackfillRecord>),
}

enum Started {
    /// Settle `control` (prior state, outcome) on the transaction.
    Settle(
        sqlx::Transaction<'static, sqlx::Postgres>,
        Option<BackfillState>,
        Control,
    ),
    /// The capture timed out; its transaction is gone. Carries the row as
    /// read before the capture.
    TimedOut(BackfillRecord),
}

/// The start of `definition` on `tx`, which holds the row lock and has
/// admitted the request: read the row, then capture the bound and enter
/// `running` or `validating`, or record a failed capture. `operator` is
/// whether an operator asked; an automatic start honors the backoff.
async fn start_locked<B: Backfill>(
    mut tx: BackfillTx,
    definition: &B,
    limits: &ExecutionLimits,
    operator: bool,
) -> Result<Started> {
    let id = definition.id();
    // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
    let row = sqlx::query(concat!(
        "SELECT ",
        columns!(),
        ", (retry_at IS NULL OR retry_at <= clock_timestamp()) AS due \
         FROM backfills WHERE id = $1"
    ))
    .bind(id.as_str())
    .fetch_optional(&mut *tx.tx)
    .await?;
    let Some(row) = row else {
        return Ok(Started::Settle(tx.tx, None, Control::Missing));
    };
    let current = record(&row)?;
    let due: bool = row.try_get("due")?;
    if current.state != BackfillState::Pending || (!operator && !due) {
        let prior = Some(current.state);
        return Ok(Started::Settle(
            tx.tx,
            prior,
            not_startable(current, operator),
        ));
    }
    sqlx::query("SAVEPOINT backfill_capture")
        .execute(&mut *tx.tx)
        .await?;
    let captured = tokio::time::timeout(
        limits.batch_timeout + CAPTURE_GRACE,
        definition.capture_bound(&mut tx),
    )
    .await;
    let bound = match captured {
        Ok(Ok(bound)) => bound.as_ref().map(encode).transpose(),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            drop(tx);
            return Ok(Started::TimedOut(current));
        }
    };
    let prior = Some(current.state);
    let bound = match bound {
        Ok(bound) => bound,
        Err(error) => {
            sqlx::query("ROLLBACK TO SAVEPOINT backfill_capture")
                .execute(&mut *tx.tx)
                .await?;
            let failed =
                record_start_failure(&mut tx.tx, &current, &error, &limits.retry, operator).await?;
            return Ok(Started::Settle(tx.tx, prior, failed));
        }
    };
    let state = if bound.is_some() {
        BackfillState::Running
    } else {
        BackfillState::Validating
    };
    // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
    let row = sqlx::query(concat!(
        "UPDATE backfills SET state = $2, upper_bound = $3, attempts = 0, retry_at = NULL, \
             last_error = NULL, started_at = clock_timestamp(), generation = generation + 1, \
             updated_at = clock_timestamp() \
         WHERE id = $1 AND state = 'pending' RETURNING ",
        columns!()
    ))
    .bind(id.as_str())
    .bind(state.as_str())
    .bind(&bound)
    .fetch_one(&mut *tx.tx)
    .await?;
    Ok(Started::Settle(
        tx.tx,
        prior,
        Control::Applied(record(&row)?),
    ))
}

/// The answer to a start of `current`, a row that is not a `pending` row
/// this start may begin: `conflict` for an operator start of a row that
/// needs `resume` or `retry`, else `unchanged`.
fn not_startable(current: BackfillRecord, operator: bool) -> Control {
    let needs_other_action = matches!(
        current.state,
        BackfillState::Paused | BackfillState::Blocked | BackfillState::Failed
    );
    if operator && needs_other_action {
        Control::Conflict(current)
    } else {
        Control::Unchanged(current)
    }
}

/// Record a failed start on `current`, a `pending` row read under the lock
/// `conn` holds, and return the row after it. The write is fenced to the
/// generation, attempt and backoff as read, so a racing start that already
/// recorded this window counts nothing more. When the fence matched no row
/// and the row has left `pending` (another start won after a timed-out
/// capture), the start answers as one that found the row so: see
/// [`not_startable`].
async fn record_start_failure(
    conn: &mut PgConnection,
    current: &BackfillRecord,
    error: &StepError,
    policy: &RetryPolicy,
    operator: bool,
) -> Result<Control> {
    // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
    let recorded = sqlx::query(concat!(
        "UPDATE backfills SET ",
        failure_accounting!("$4::text", "$5", "$6", "$7"),
        ", last_error = $8, updated_at = clock_timestamp() \
         WHERE id = $1 AND state = 'pending' AND generation = $9 AND attempts = $2 \
           AND retry_at IS NOT DISTINCT FROM $3"
    ))
    .bind(current.id.as_str())
    .bind(current.attempts)
    .bind(current.retry_at)
    .bind(error.kind.as_str())
    .bind(i32::try_from(policy.max_attempts).unwrap_or(i32::MAX))
    .bind(seconds(policy.initial_backoff))
    .bind(seconds(policy.max_backoff))
    .bind(bounded(error.diagnostic.clone()))
    .bind(current.generation)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    let current = read_row(conn, &current.id)
        .await?
        .ok_or_else(|| DbError::InvalidData(format!("backfill {} vanished", current.id)))?;
    if recorded == 0 && current.state != BackfillState::Pending {
        return Ok(not_startable(current, operator));
    }
    Ok(Control::StartFailed {
        current,
        diagnostic: bounded(error.diagnostic.clone()),
    })
}

/// A batch `COMMIT` whose acknowledgement did not arrive in time. The
/// outcome is unknown, so nothing is recorded against the attempt.
fn commit_timed_out() -> DbError {
    DbError::Unavailable(crate::error::DriverError(sqlx::Error::Io(
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "backfill batch COMMIT acknowledgement timed out",
        ),
    )))
}

fn bounded_description(description: &str) -> String {
    description.chars().take(MAX_DESCRIPTION_CHARS).collect()
}
