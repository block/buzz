//! Operator controls: audit, request correlation and diagnostic validation.
//!
//! See "Admin and client contract" in `docs/data-backfills.md`. Every
//! operator action writes one `backfill_audit` row in the transaction that
//! applies it, so an unaudited change never commits. A request ID settles at
//! most once: repeating it replays the recorded outcome with the current row,
//! and reusing it for another action or backfill is refused. Diagnostic
//! validation reads under a per-ID validation lock in a read-only
//! transaction and persists only its outcome and audit row.

use sqlx::{PgConnection, Postgres, Row, Transaction};
use uuid::Uuid;

use super::{
    bounded, decode, lock_row, record, set_statement_timeout, Backfill, BackfillId, BackfillRecord,
    BackfillState, BackfillStore, BackfillTx, Control, ExecutionLimits, Validation,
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
    /// The request ID already settled a different action or backfill.
    RequestReused,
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

impl Checked {
    fn outcome(&self) -> &'static str {
        match self {
            Self::Success(_) => "success",
            Self::Failure { .. } => "failure",
            Self::CurrentState { .. } => "current_state",
            Self::Missing => "missing",
        }
    }

    fn replace_record(&mut self, record: BackfillRecord) {
        match self {
            Self::Success(current)
            | Self::Failure { current, .. }
            | Self::CurrentState { current, .. } => *current = record,
            Self::Missing => {}
        }
    }

    fn parts(&self) -> (Option<&BackfillRecord>, Option<&str>) {
        match self {
            Self::Success(current) => (Some(current), None),
            Self::Failure {
                current,
                diagnostic,
            } => (Some(current), Some(diagnostic)),
            Self::CurrentState { current, reason } => (Some(current), Some(reason)),
            Self::Missing => (None, None),
        }
    }
}

/// A request's settled audit row.
pub(super) struct Settled {
    action: String,
    backfill_id: String,
    outcome: String,
    detail: Option<String>,
}

/// The settled row for `request`, if any. `current_state` rows only
/// correlate a request; they never settle it.
pub(super) async fn settled(
    conn: &mut PgConnection,
    request: &OperatorRequest,
) -> Result<Option<Settled>> {
    let row = sqlx::query(
        "SELECT action, backfill_id, outcome, detail FROM backfill_audit \
         WHERE request_id = $1 AND outcome <> 'current_state'",
    )
    .bind(request.request_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(Settled {
            action: row.try_get("action")?,
            backfill_id: row.try_get("backfill_id")?,
            outcome: row.try_get("outcome")?,
            detail: row.try_get("detail")?,
        })
    })
    .transpose()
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

/// Rebuild a lifecycle control's recorded outcome over the current row.
pub(super) async fn replay(
    conn: &mut PgConnection,
    settled: Settled,
    action: OperatorAction,
    id: &BackfillId,
) -> Result<Audited<Control>> {
    if settled.action != action.as_str() || settled.backfill_id != id.as_str() {
        return Ok(Audited::RequestReused);
    }
    let Some(current) = read_row(conn, id).await? else {
        return Ok(Audited::Replayed(Control::Missing));
    };
    Ok(Audited::Replayed(match settled.outcome.as_str() {
        "applied" => Control::Applied(current),
        "unchanged" => Control::Unchanged(current),
        "conflict" => Control::Conflict(current),
        "failed" => Control::StartFailed {
            current,
            diagnostic: settled.detail.unwrap_or_default(),
        },
        "missing" => Control::Missing,
        other => {
            return Err(DbError::InvalidData(format!(
                "backfill audit outcome {other:?} cannot settle {}",
                action.as_str()
            )))
        }
    }))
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

/// Audit `control` for `request` in `tx` and commit. Without a request (an
/// automatic start) it only commits.
pub(super) async fn settle(
    mut tx: Transaction<'static, Postgres>,
    request: Option<&OperatorRequest>,
    action: OperatorAction,
    id: &BackfillId,
    prior: Option<BackfillState>,
    control: Control,
) -> Result<Audited<Control>> {
    if let Some(request) = request {
        let detail = match &control {
            Control::StartFailed { diagnostic, .. } => Some(diagnostic.as_str()),
            _ => None,
        };
        let entry = Entry {
            action,
            id,
            outcome: control.outcome(),
            prior,
            current: control.record(),
            detail,
        };
        let appended = append(&mut tx, request, entry).await?;
        if !appended {
            return Ok(Audited::RequestReused);
        }
    }
    tx.commit().await?;
    Ok(Audited::Fresh(control))
}

/// The advisory lock key that serializes validation of one backfill.
fn validation_lock_key(id: &BackfillId) -> String {
    format!("buzz.backfill.validation:{}", id.as_str())
}

/// Take the validation lock for `id` in the current transaction without
/// waiting. `false` when another validation holds it.
pub(super) async fn try_validation_lock(conn: &mut PgConnection, id: &BackfillId) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(validation_lock_key(id))
            .fetch_one(&mut *conn)
            .await?,
    )
}

impl BackfillStore {
    /// Refuse `start` on `id` because this build cannot run it, auditing the
    /// refusal with `reason`. Returns [`Control::Conflict`] with the row, or
    /// [`Control::Missing`]. A settled request replays its outcome.
    pub async fn refuse_start(
        &self,
        id: &BackfillId,
        request: &OperatorRequest,
        reason: &str,
    ) -> Result<Audited<Control>> {
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, id).await?;
        if let Some(settled) = settled(&mut tx, request).await? {
            return replay(&mut tx, settled, OperatorAction::Start, id).await;
        }
        let control = match read_row(&mut tx, id).await? {
            Some(current) => Control::Conflict(current),
            None => Control::Missing,
        };
        let entry = Entry {
            action: OperatorAction::Start,
            id,
            outcome: control.outcome(),
            prior: control.record().map(|record| record.state),
            current: control.record(),
            detail: Some(reason),
        };
        if !append(&mut tx, request, entry).await? {
            return Ok(Audited::RequestReused);
        }
        tx.commit().await?;
        Ok(Audited::Fresh(control))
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
        let mut tx = self.pool.begin().await?;
        if let Some(settled) = settled(&mut tx, request).await? {
            return replay_check(&mut tx, settled, id).await;
        }
        let checked = match read_row(&mut tx, id).await? {
            Some(current) => Checked::CurrentState {
                current,
                reason: bounded(reason.to_owned()),
            },
            None => Checked::Missing,
        };
        let (current, detail) = checked.parts();
        let entry = Entry {
            action: OperatorAction::Validate,
            id,
            outcome: checked.outcome(),
            prior: current.map(|record| record.state),
            current,
            detail,
        };
        if !append(&mut tx, request, entry).await? {
            return Ok(Audited::RequestReused);
        }
        tx.commit().await?;
        Ok(Audited::Fresh(checked))
    }

    /// `validate`: run the definition's validation read-only against
    /// PostgreSQL, record its bounded outcome on the row and audit it.
    ///
    /// It never claims the row and never changes the lifecycle, bound,
    /// checkpoint, generation, completion or target data. A `pending` row,
    /// another validation in progress, a step error or a timeout returns
    /// [`Checked::CurrentState`] and records only the audit row. A settled
    /// request replays its outcome.
    pub async fn check<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
        request: &OperatorRequest,
    ) -> Result<Audited<Checked>> {
        let id = definition.id();
        {
            let mut conn = self.pool.acquire().await?;
            if let Some(settled) = settled(&mut conn, request).await? {
                return replay_check(&mut conn, settled, id).await;
            }
        }
        let mut checked = self.run_check(definition, limits).await?;
        // The lifecycle validation evaluated, for the audit row.
        let evaluated = checked.parts().0.map(|record| record.state);
        let mut tx = self.pool.begin().await?;
        lock_row(&mut tx, id).await?;
        let result = match &checked {
            Checked::Success(current) => Some((current.generation, "success", None)),
            Checked::Failure {
                current,
                diagnostic,
            } => Some((current.generation, "failure", Some(diagnostic.clone()))),
            _ => None,
        };
        if let Some((generation, result, detail)) = result {
            // Only the generation validated: a later transition makes this
            // result history, kept in the audit row alone.
            sqlx::query(
                "UPDATE backfills SET validation_outcome = $3, validation_detail = $4, \
                     validated_at = clock_timestamp() WHERE id = $1 AND generation = $2",
            )
            .bind(id.as_str())
            .bind(generation)
            .bind(result)
            .bind(detail)
            .execute(&mut *tx)
            .await?;
            // Answer with the row as recorded, not as validation read it.
            if let Some(recorded) = read_row(&mut tx, id).await? {
                checked.replace_record(recorded);
            }
        }
        let (current, detail) = checked.parts();
        let entry = Entry {
            action: OperatorAction::Validate,
            id,
            outcome: checked.outcome(),
            prior: evaluated,
            current,
            detail,
        };
        let appended = append(&mut tx, request, entry).await?;
        if !appended {
            // The same request settled concurrently: report what it recorded.
            drop(tx);
            let mut conn = self.pool.acquire().await?;
            return match settled(&mut conn, request).await? {
                Some(settled) => replay_check(&mut conn, settled, id).await,
                None => Ok(Audited::RequestReused),
            };
        }
        tx.commit().await?;
        Ok(Audited::Fresh(checked))
    }

    /// Validate `definition` in a read-only transaction under its validation
    /// lock, within `validation_timeout`.
    async fn run_check<B: Backfill>(
        &self,
        definition: &B,
        limits: &ExecutionLimits,
    ) -> Result<Checked> {
        let id = definition.id();
        let mut tx = BackfillTx {
            tx: self.pool.begin().await?,
        };
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx.tx)
            .await?;
        set_statement_timeout(&mut tx.tx, limits.validation_timeout).await?;
        let locked = try_validation_lock(&mut tx.tx, id).await?;
        let Some(current) = read_row(&mut tx.tx, id).await? else {
            return Ok(Checked::Missing);
        };
        let reason = |reason: &str| Checked::CurrentState {
            current: current.clone(),
            reason: bounded(reason.to_owned()),
        };
        if !locked {
            return Ok(reason("another validation of this backfill is running"));
        }
        if current.state == BackfillState::Pending {
            return Ok(reason("not started: no bound to validate"));
        }
        let bound: Option<B::Position> = match decode(current.upper_bound.as_ref(), "bound") {
            Ok(bound) => bound,
            Err(error) => {
                return Ok(reason(&format!(
                    "validation did not finish: {}",
                    error.diagnostic
                )))
            }
        };
        let verdict = tokio::time::timeout(
            limits.validation_timeout,
            definition.validate(&mut tx, bound.as_ref()),
        )
        .await;
        Ok(match verdict {
            Ok(Ok(Validation::Holds)) => Checked::Success(current),
            Ok(Ok(Validation::Violated(why))) => Checked::Failure {
                current,
                diagnostic: bounded(why),
            },
            Ok(Err(error)) => reason(&format!("validation did not finish: {}", error.diagnostic)),
            Err(_) => reason("validation exceeded its time bound"),
        })
    }
}

/// Rebuild a validation's recorded outcome over the current row.
async fn replay_check(
    conn: &mut PgConnection,
    settled: Settled,
    id: &BackfillId,
) -> Result<Audited<Checked>> {
    if settled.action != OperatorAction::Validate.as_str() || settled.backfill_id != id.as_str() {
        return Ok(Audited::RequestReused);
    }
    let Some(current) = read_row(conn, id).await? else {
        return Ok(Audited::Replayed(Checked::Missing));
    };
    let detail = settled.detail.unwrap_or_default();
    Ok(Audited::Replayed(match settled.outcome.as_str() {
        "success" => Checked::Success(current),
        "failure" => Checked::Failure {
            current,
            diagnostic: detail,
        },
        "missing" => Checked::Missing,
        other => {
            return Err(DbError::InvalidData(format!(
                "backfill audit outcome {other:?} cannot settle validate"
            )))
        }
    }))
}
