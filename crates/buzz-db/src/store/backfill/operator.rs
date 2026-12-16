//! Operator controls: audit, request correlation and diagnostic validation.
//!
//! See "Relay admin API" in `docs/data-backfills.md`. Every operator attempt
//! writes one `backfill_audit` row in the transaction that settles it, so an
//! unaudited change never commits. A request ID belongs to the actor, action
//! and backfill that settled it, or else that first used it, and settles at
//! most once: repeating it replays the recorded outcome with the current row,
//! and any other use is refused and audited as `reused`. Diagnostic validation
//! reads in a read-only savepoint under a per-ID validation lock that it holds
//! until its audit row commits, and writes nothing else.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    bounded, decode, lock_row, record, set_statement_timeout, Backfill, BackfillId, BackfillRecord,
    BackfillState, BackfillStore, BackfillTx, Control, ExecutionLimits, StepResult, Validation,
};
use crate::{DbError, Result};

/// An authorized operator's request: who asked, and the ID that correlates
/// its retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperatorRequest {
    /// Client-chosen request ID. Repeating it repeats the same request.
    pub request_id: Uuid,
    /// The authorized operator's public key.
    pub actor: [u8; 32],
}

/// The operator actions the API supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorAction {
    /// Capture the bound and begin execution.
    Start,
    /// Stop execution, keeping progress.
    Pause,
    /// Continue a paused backfill.
    Resume,
    /// Leave `blocked` or `failed` with fresh attempt accounting.
    Retry,
    /// Run diagnostic validation.
    Validate,
}

impl OperatorAction {
    /// The stable name in the API and audit.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Retry => "retry",
            Self::Validate => "validate",
        }
    }

    /// Parse an action name.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "start" => Self::Start,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "retry" => Self::Retry,
            "validate" => Self::Validate,
            _ => return None,
        })
    }
}

/// The result of an operator request.
#[derive(Clone, Debug, PartialEq)]
pub enum Audited<T> {
    /// The request ran now and its audit row committed with it.
    Fresh(T),
    /// The request ID had already settled: its recorded outcome, with the
    /// row as it is now.
    Replayed(T),
    /// The request ID belongs to another actor, action or backfill. The
    /// attempt is audited and nothing else changed: the requested backfill's
    /// row as it is now, if it exists.
    RequestReused(Option<Box<BackfillRecord>>),
}

/// Outcome of diagnostic validation.
#[derive(Clone, Debug, PartialEq)]
pub enum Checked {
    /// Validation ran and the postcondition held.
    Success(BackfillRecord),
    /// Validation ran and rejected the state.
    Failure {
        /// The row validated.
        current: BackfillRecord,
        /// Bounded reason.
        diagnostic: String,
    },
    /// Validation did not run or has no result: the row as read and why.
    CurrentState {
        /// The row as read.
        current: BackfillRecord,
        /// Bounded reason.
        reason: String,
    },
    /// No backfill has this ID.
    Missing,
}

/// The latest diagnostic validation of one backfill, from its audit row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatestCheck {
    /// `success`, `failure`, or an inconclusive `current_state`.
    pub outcome: String,
    /// Bounded diagnostic of a failure, or why there is no result.
    pub detail: Option<String>,
    /// When it was recorded.
    pub at: DateTime<Utc>,
    /// The request that ran it.
    pub request_id: Uuid,
}

/// An operator outcome as the audit records it.
pub trait Outcome {
    /// The stable outcome name in the API and audit.
    fn name(&self) -> &'static str;
    /// The row it reports.
    fn row(&self) -> Option<&BackfillRecord>;
    /// Its bounded detail.
    fn detail(&self) -> Option<&str>;
}

/// An outcome a replay rebuilds from its audit row.
pub(super) trait Rebuild: Outcome + Sized {
    /// Rebuild the settled outcome `name` over the current row.
    fn rebuild(name: &str, detail: Option<String>, current: Option<BackfillRecord>)
        -> Result<Self>;
}

impl Outcome for Control {
    fn name(&self) -> &'static str {
        self.outcome()
    }

    fn row(&self) -> Option<&BackfillRecord> {
        self.record()
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::StartFailed { diagnostic, .. } => Some(diagnostic),
            Self::Refused { reason, .. } => Some(reason),
            _ => None,
        }
    }
}

impl Rebuild for Control {
    fn rebuild(
        name: &str,
        detail: Option<String>,
        current: Option<BackfillRecord>,
    ) -> Result<Self> {
        let Some(current) = current else {
            return Ok(Self::Missing);
        };
        Ok(match (name, detail) {
            ("applied", _) => Self::Applied(current),
            ("unchanged", _) => Self::Unchanged(current),
            ("conflict", None) => Self::Conflict(current),
            ("conflict", Some(reason)) => Self::Refused { current, reason },
            ("failed", detail) => Self::StartFailed {
                current,
                diagnostic: detail.unwrap_or_default(),
            },
            ("missing", _) => Self::Missing,
            (other, _) => {
                return Err(DbError::InvalidData(format!(
                    "backfill audit outcome {other:?} cannot settle a lifecycle control"
                )))
            }
        })
    }
}

impl Checked {
    /// The same outcome over `row`.
    fn with_row(self, row: BackfillRecord) -> Self {
        match self {
            Self::Success(_) => Self::Success(row),
            Self::Failure { diagnostic, .. } => Self::Failure {
                current: row,
                diagnostic,
            },
            Self::CurrentState { reason, .. } => Self::CurrentState {
                current: row,
                reason,
            },
            Self::Missing => Self::Missing,
        }
    }
}

impl Outcome for Checked {
    fn name(&self) -> &'static str {
        match self {
            Self::Success(_) => "success",
            Self::Failure { .. } => "failure",
            Self::CurrentState { .. } => "current_state",
            Self::Missing => "missing",
        }
    }

    fn row(&self) -> Option<&BackfillRecord> {
        match self {
            Self::Success(current)
            | Self::Failure { current, .. }
            | Self::CurrentState { current, .. } => Some(current),
            Self::Missing => None,
        }
    }

    fn detail(&self) -> Option<&str> {
        match self {
            Self::Failure { diagnostic, .. } => Some(diagnostic),
            Self::CurrentState { reason, .. } => Some(reason),
            Self::Success(_) | Self::Missing => None,
        }
    }
}

impl Rebuild for Checked {
    fn rebuild(
        name: &str,
        detail: Option<String>,
        current: Option<BackfillRecord>,
    ) -> Result<Self> {
        let Some(current) = current else {
            return Ok(Self::Missing);
        };
        Ok(match name {
            "success" => Self::Success(current),
            "failure" => Self::Failure {
                current,
                diagnostic: detail.unwrap_or_default(),
            },
            "missing" => Self::Missing,
            other => {
                return Err(DbError::InvalidData(format!(
                    "backfill audit outcome {other:?} cannot settle validate"
                )))
            }
        })
    }
}

/// Where an operator request stands before it acts.
pub(super) enum Admission<T> {
    /// A new request: act on the transaction, then settle it.
    Proceed(Transaction<'static, Postgres>),
    /// Already answered: replayed, or refused as reused.
    Done(Box<Audited<T>>),
}

/// The row for `id`, read on `conn`.
pub(super) async fn read_row(
    conn: &mut PgConnection,
    id: &BackfillId,
) -> Result<Option<BackfillRecord>> {
    // scope-lint: manual: operator-global backfills table; macros add only columns and predicates
    let row = sqlx::query(concat!(
        "SELECT ",
        columns!(),
        " FROM backfills WHERE id = $1"
    ))
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(record).transpose()
}

/// One audit row's content.
struct Entry<'a> {
    action: OperatorAction,
    id: &'a BackfillId,
    outcome: &'static str,
    prior: Option<BackfillState>,
    current: Option<&'a BackfillRecord>,
    detail: Option<&'a str>,
}

/// Append the audit row for `entry`. `false` when the request ID settled
/// concurrently elsewhere; the transaction is then aborted.
async fn append(
    conn: &mut PgConnection,
    request: &OperatorRequest,
    entry: Entry<'_>,
) -> Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO backfill_audit (request_id, backfill_id, action, actor_pubkey, outcome, \
             prior_state, resulting_state, generation, detail) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(request.request_id)
    .bind(entry.id.as_str())
    .bind(entry.action.as_str())
    .bind(&request.actor[..])
    .bind(entry.outcome)
    .bind(entry.prior.map(BackfillState::as_str))
    .bind(entry.current.map(|record| record.state.as_str()))
    .bind(entry.current.map(|record| record.generation))
    .bind(entry.detail.map(|detail| bounded(detail.to_owned())))
    .execute(&mut *conn)
    .await;
    match inserted {
        Ok(_) => Ok(true),
        Err(error) => match DbError::from(error) {
            DbError::Conflict(_) => Ok(false),
            error => Err(error),
        },
    }
}

/// Stage the audit row for `outcome` on `conn`, refusing a request ID that
/// settled concurrently (the transaction is then aborted).
pub(super) async fn append_outcome<T: Outcome>(
    conn: &mut PgConnection,
    request: &OperatorRequest,
    action: OperatorAction,
    id: &BackfillId,
    prior: Option<BackfillState>,
    outcome: &T,
) -> Result<()> {
    let entry = Entry {
        action,
        id,
        outcome: outcome.name(),
        prior,
        current: outcome.row(),
        detail: outcome.detail(),
    };
    if append(conn, request, entry).await? {
        Ok(())
    } else {
        Err(DbError::InvalidData(
            "backfill request ID settled concurrently".to_owned(),
        ))
    }
}

/// Whether `request`'s ID has any audit row yet.
async fn request_used(conn: &mut PgConnection, request: &OperatorRequest) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM backfill_audit WHERE request_id = $1)")
            .bind(request.request_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Take the advisory lock for `request`'s ID until the current transaction
/// ends.
pub(super) async fn lock_request(conn: &mut PgConnection, request: &OperatorRequest) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("buzz.backfill.request:{}", request.request_id))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The `current_state` detail that binds a validation's request ID before its
/// callback runs (see `BackfillStore::reserve`).
pub(super) const VALIDATION_STARTED: &str = "validation started";

/// Why a validation has no result while another validation of the backfill
/// holds its lock.
pub(super) const VALIDATION_BUSY: &str = "another validation of this backfill is running";

/// Why a validation of a backfill that never started has no result.
pub(super) const NOT_STARTED: &str = "not started: no bound to validate";

/// The advisory lock key that serializes validation of one backfill.
fn validation_lock_key(id: &BackfillId) -> String {
    format!("buzz.backfill.validation:{}", id.as_str())
}

/// Take the validation lock for `id` until the current transaction ends,
/// without waiting. `false` when another validation holds it.
pub(super) async fn try_validation_lock(conn: &mut PgConnection, id: &BackfillId) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(validation_lock_key(id))
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Run `definition`'s validation read-only in a savepoint of `tx`. The
/// transaction keeps its locks and is writable again afterwards; a SQL error
/// in the callback rolls back only the savepoint.
pub(super) async fn validate_read_only<B: Backfill>(
    tx: &mut BackfillTx,
    definition: &B,
    bound: Option<&B::Position>,
) -> Result<StepResult<Validation>> {
    sqlx::query("SAVEPOINT backfill_validation")
        .execute(&mut *tx.tx)
        .await?;
    sqlx::query("SET TRANSACTION READ ONLY")
        .execute(&mut *tx.tx)
        .await?;
    let verdict = definition.validate(tx, bound).await;
    sqlx::query("ROLLBACK TO SAVEPOINT backfill_validation")
        .execute(&mut *tx.tx)
        .await?;
    Ok(verdict)
}

impl BackfillStore {
    /// Begin a transaction for `request`, or a plain one without. An operator
    /// request first takes the advisory lock for its request ID until the
    /// transaction ends. Uses of one ID are then serial: the first commits its
    /// audit row before any other reads the ID's owner. Every operator
    /// transaction takes this lock before any row lock and holds it only
    /// briefly; a validation takes it after its callback (see `check`).
    pub(super) async fn begin(
        &self,
        request: Option<&OperatorRequest>,
    ) -> Result<Transaction<'static, Postgres>> {
        let mut tx = self.pool.begin().await?;
        if let Some(request) = request {
            lock_request(&mut tx, request).await?;
        }
        Ok(tx)
    }

    /// Admit `request` for `action` on `id` in `tx`. A settled request
    /// replays its outcome over the current row. A request ID that another
    /// actor, action or backfill settled, or else first used, is refused:
    /// the attempt is audited as `reused` and committed.
    pub(super) async fn admit<T: Rebuild>(
        &self,
        mut tx: Transaction<'static, Postgres>,
        request: &OperatorRequest,
        action: OperatorAction,
        id: &BackfillId,
    ) -> Result<Admission<T>> {
        Ok(match self.admit_open(&mut tx, request, action, id).await? {
            None => Admission::Proceed(tx),
            Some(done) => {
                if matches!(done, Audited::RequestReused(_)) {
                    tx.commit().await?;
                }
                Admission::Done(Box::new(done))
            }
        })
    }

    /// [`Self::admit`] without committing: `None` to proceed, else the
    /// answer. A refused reuse has its audit row staged on `tx`.
    pub(super) async fn admit_open<T: Rebuild>(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        request: &OperatorRequest,
        action: OperatorAction,
        id: &BackfillId,
    ) -> Result<Option<Audited<T>>> {
        // The settled row first, then the earliest.
        let owner = sqlx::query(
            "SELECT action, backfill_id, actor_pubkey, outcome, detail FROM backfill_audit \
             WHERE request_id = $1 AND outcome <> 'reused' \
             ORDER BY outcome = 'current_state', seq LIMIT 1",
        )
        .bind(request.request_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        let same = owner.try_get::<String, _>("action")? == action.as_str()
            && owner.try_get::<String, _>("backfill_id")? == id.as_str()
            && owner.try_get::<Vec<u8>, _>("actor_pubkey")?.as_slice() == request.actor;
        let current = read_row(tx, id).await?;
        if !same {
            let entry = Entry {
                action,
                id,
                outcome: "reused",
                prior: current.as_ref().map(|record| record.state),
                current: current.as_ref(),
                detail: None,
            };
            append(tx, request, entry).await?;
            return Ok(Some(Audited::RequestReused(current.map(Box::new))));
        }
        let outcome: String = owner.try_get("outcome")?;
        if outcome == "current_state" {
            return Ok(None);
        }
        let detail = owner.try_get("detail")?;
        Ok(Some(Audited::Replayed(T::rebuild(
            &outcome, detail, current,
        )?)))
    }

    /// Audit `outcome` for `request` in `tx` and commit. Without a request (an
    /// automatic start) it only commits. When the same request ID settled
    /// concurrently, answers as that one did.
    pub(super) async fn settle<T: Rebuild>(
        &self,
        mut tx: Transaction<'static, Postgres>,
        request: Option<&OperatorRequest>,
        action: OperatorAction,
        id: &BackfillId,
        prior: Option<BackfillState>,
        outcome: T,
    ) -> Result<Audited<T>> {
        if let Some(request) = request {
            let entry = Entry {
                action,
                id,
                outcome: outcome.name(),
                prior,
                current: outcome.row(),
                detail: outcome.detail(),
            };
            if !append(&mut tx, request, entry).await? {
                drop(tx);
                return self.answered(request, action, id).await;
            }
        }
        tx.commit().await?;
        Ok(Audited::Fresh(outcome))
    }

    /// The answer for a request ID that has settled: its replay, or a
    /// refused reuse.
    async fn answered<T: Rebuild>(
        &self,
        request: &OperatorRequest,
        action: OperatorAction,
        id: &BackfillId,
    ) -> Result<Audited<T>> {
        let tx = self.begin(Some(request)).await?;
        match self.admit(tx, request, action, id).await? {
            Admission::Done(done) => Ok(*done),
            Admission::Proceed(_) => Err(DbError::InvalidData(
                "backfill audit refused a request ID that has not settled".to_owned(),
            )),
        }
    }

    /// Refuse `start` on `id` because this build cannot run it, auditing the
    /// refusal with `reason`. Returns [`Control::Refused`] with the row, or
    /// [`Control::Missing`]. A settled request replays its outcome.
    pub async fn refuse_start(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
        reason: &str,
    ) -> Result<Audited<Control>> {
        let action = OperatorAction::Start;
        let mut tx = self.begin(Some(request)).await?;
        lock_row(&mut tx, id).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(*done),
        };
        let control = match read_row(&mut tx, id).await? {
            Some(current) => Control::Refused {
                current,
                reason: bounded(reason.to_owned()),
            },
            None => Control::Missing,
        };
        let prior = control.record().map(|record| record.state);
        self.settle(tx, Some(request), action, id, prior, control)
            .await
    }

    /// `validate` on `id` when this build cannot run its validation: audit
    /// and return [`Checked::CurrentState`] with `reason`, or
    /// [`Checked::Missing`]. A settled request replays its outcome.
    pub async fn check_unavailable(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
        reason: &str,
    ) -> Result<Audited<Checked>> {
        let action = OperatorAction::Validate;
        let tx = self.begin(Some(request)).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(*done),
        };
        let checked = match read_row(&mut tx, id).await? {
            Some(current) => Checked::CurrentState {
                current,
                reason: bounded(reason.to_owned()),
            },
            None => Checked::Missing,
        };
        let prior = checked.row().map(|record| record.state);
        self.settle(tx, Some(request), action, id, prior, checked)
            .await
    }

    /// `validate`: run the definition's validation read-only against
    /// PostgreSQL and audit its bounded outcome.
    ///
    /// The backfill's validation lock is held from before the callback until
    /// the audit row commits, so no two validations of one backfill overlap,
    /// diagnostic or the worker's. The callback runs without the request
    /// lock: a retry of a running validation fails the validation lock and
    /// answers at once. The request lock is taken briefly to bind the
    /// request before the callback (see `reserve`) and again to audit the
    /// outcome.
    /// It never claims the row and writes nothing but the audit row. A row
    /// that never started, another validation in progress, a step error or
    /// a timeout returns [`Checked::CurrentState`],
    /// which does not settle the request. A settled request replays its
    /// outcome. The audit records the state and generation the callback
    /// evaluated; the answer shows the row as it is now.
    pub async fn check<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
        request: &OperatorRequest,
    ) -> Result<Audited<Checked>> {
        let id = definition.id();
        let action = OperatorAction::Validate;
        // The request lock is held only to reserve the ID and to audit the
        // outcome, so a retry of this request answers while the callback
        // runs. Admission comes again after the validation lock: an outcome
        // that an earlier holder committed replays instead of running the
        // callback again.
        if let Some(done) = self.reserve(request, id).await? {
            return Ok(done);
        }
        let mut tx = self.pool.begin().await?;
        set_statement_timeout(&mut tx, limits.validation_timeout).await?;
        let locked = try_validation_lock(&mut tx, id).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(*done),
        };
        let Some(current) = read_row(&mut tx, id).await? else {
            return self
                .record_check(tx, request, id, None, Checked::Missing)
                .await;
        };
        let prior = Some(current.state);
        let no_result = |current: BackfillRecord, reason: &str| Checked::CurrentState {
            current,
            reason: bounded(reason.to_owned()),
        };
        if !locked {
            let checked = no_result(current, VALIDATION_BUSY);
            return self.record_check(tx, request, id, prior, checked).await;
        }
        // `reserve` answered for a row that never started, and a start is
        // never undone, so the row has its bound.
        let bound: Option<B::Position> = match decode(current.upper_bound.as_ref(), "bound") {
            Ok(bound) => bound,
            Err(error) => {
                let reason = format!("validation did not finish: {}", error.diagnostic);
                let checked = no_result(current, &reason);
                return self.record_check(tx, request, id, prior, checked).await;
            }
        };
        let mut tx = BackfillTx { tx };
        let verdict = tokio::time::timeout(
            limits.validation_timeout,
            validate_read_only(&mut tx, definition, bound.as_ref()),
        )
        .await;
        let (tx, checked) = match verdict {
            Ok(verdict) => {
                let checked = match verdict? {
                    Ok(Validation::Holds) => Checked::Success(current),
                    Ok(Validation::Violated(why)) => Checked::Failure {
                        current,
                        diagnostic: bounded(why),
                    },
                    Err(error) => no_result(
                        current,
                        &format!("validation did not finish: {}", error.diagnostic),
                    ),
                };
                (tx.tx, checked)
            }
            Err(_) => {
                // The interrupted transaction cannot continue. Record the
                // timeout on a new one: it settles nothing, so it needs no
                // validation lock.
                drop(tx);
                let checked = no_result(current, "validation exceeded its time bound");
                (self.pool.begin().await?, checked)
            }
        };
        self.record_check(tx, request, id, prior, checked).await
    }

    /// Bind `request` to a validation before its callback can run, under the
    /// request lock. A missing row or a row that never started runs no
    /// callback, so its outcome is audited here and returned as `Some`. For a
    /// started row, the ID's first use commits a `current_state` row, so a
    /// control that reuses the ID while the callback runs is refused. The
    /// lock is released before the validation begins, so a retry still
    /// answers at once, and the two transactions never hold two pool
    /// connections at once. Also `Some` when the ID is already settled or
    /// bound to another use.
    async fn reserve(
        &self,
        request: &OperatorRequest,
        id: &BackfillId,
    ) -> Result<Option<Audited<Checked>>> {
        let action = OperatorAction::Validate;
        let tx = self.begin(Some(request)).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(Some(*done)),
        };
        let checked = match read_row(&mut tx, id).await? {
            None => Checked::Missing,
            Some(current) if current.started_at.is_none() => Checked::CurrentState {
                current,
                reason: NOT_STARTED.to_owned(),
            },
            Some(current) => {
                if !request_used(&mut tx, request).await? {
                    let entry = Entry {
                        action,
                        id,
                        outcome: "current_state",
                        prior: Some(current.state),
                        current: Some(&current),
                        detail: Some(VALIDATION_STARTED),
                    };
                    append(&mut tx, request, entry).await?;
                }
                tx.commit().await?;
                return Ok(None);
            }
        };
        let prior = checked.row().map(|record| record.state);
        self.settle(tx, Some(request), action, id, prior, checked)
            .await
            .map(Some)
    }

    /// Audit a validation's outcome for `request` and commit. It takes the
    /// request lock now, after the validation lock; nothing waits for a
    /// validation lock, so the order cannot deadlock. The audit row records
    /// the row the callback evaluated; the answer shows the row as it is now,
    /// after any control that ran meanwhile.
    async fn record_check(
        &self,
        mut tx: Transaction<'static, Postgres>,
        request: &OperatorRequest,
        id: &BackfillId,
        prior: Option<BackfillState>,
        checked: Checked,
    ) -> Result<Audited<Checked>> {
        let action = OperatorAction::Validate;
        lock_request(&mut tx, request).await?;
        let mut tx = match self.admit(tx, request, action, id).await? {
            Admission::Proceed(tx) => tx,
            Admission::Done(done) => return Ok(*done),
        };
        let latest = read_row(&mut tx, id).await?;
        let audited = self
            .settle(tx, Some(request), action, id, prior, checked)
            .await?;
        Ok(match (audited, latest) {
            (Audited::Fresh(checked), Some(latest)) => Audited::Fresh(checked.with_row(latest)),
            (audited, _) => audited,
        })
    }

    /// The latest diagnostic validation result for each of `ids` that has
    /// one: `success`, `failure`, or an inconclusive `current_state` with its
    /// reason. Two `current_state` notices are not results and are skipped:
    /// the row that binds a request before its callback, and the answer to a
    /// validation that found another one running. Either can commit after
    /// the running validation's result.
    pub async fn latest_checks(
        &self,
        ids: &[BackfillId],
    ) -> Result<HashMap<BackfillId, LatestCheck>> {
        let ids: Vec<&str> = ids.iter().map(BackfillId::as_str).collect();
        let rows = sqlx::query(
            "SELECT DISTINCT ON (backfill_id) backfill_id, outcome, detail, created_at, request_id \
             FROM backfill_audit \
             WHERE backfill_id = ANY($1) AND action = 'validate' \
               AND outcome IN ('success', 'failure', 'current_state') \
               AND NOT (outcome = 'current_state' AND coalesce(detail = ANY($2), false)) \
             ORDER BY backfill_id, seq DESC",
        )
        .bind(&ids)
        .bind(&[VALIDATION_STARTED, VALIDATION_BUSY][..])
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let id = BackfillId::new(row.try_get::<String, _>("backfill_id")?)
                    .map_err(|error| DbError::InvalidData(error.to_string()))?;
                let check = LatestCheck {
                    outcome: row.try_get("outcome")?,
                    detail: row.try_get("detail")?,
                    at: row.try_get("created_at")?,
                    request_id: row.try_get("request_id")?,
                };
                Ok((id, check))
            })
            .collect()
    }
}
