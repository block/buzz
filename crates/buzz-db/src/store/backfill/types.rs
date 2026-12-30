//! Identity, lifecycle, records and definition-facing types for backfills.

use std::fmt;
use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::DbError;

/// Longest accepted stable ID, in bytes.
pub const MAX_ID_LEN: usize = 128;

/// Longest stored diagnostic, in characters. Longer text is truncated.
pub const MAX_DIAGNOSTIC_CHARS: usize = 512;

/// Largest serialized bound or checkpoint, in bytes. Positions are keys, not
/// rows: a definition whose position needs more is outside this contract.
pub const MAX_POSITION_BYTES: usize = 1024;

/// Longest accepted description, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 512;

/// The stable identity of one backfill.
///
/// It names exactly one durable row and at most one readiness obligation.
/// Lowercase ASCII letters and digits, plus `.`, `_` and `-` after the first
/// character, up to [`MAX_ID_LEN`] bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct BackfillId(String);

/// A string that is not a valid [`BackfillId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid backfill id {0:?}: use 1-128 of [a-z0-9._-], starting with [a-z0-9]")]
pub struct InvalidBackfillId(pub String);

impl BackfillId {
    /// Validate `id` as a stable ID.
    pub fn new(id: impl Into<String>) -> Result<Self, InvalidBackfillId> {
        let id = id.into();
        let mut bytes = id.bytes();
        let valid_first = bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        let valid_rest =
            bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
        if valid_first && valid_rest && id.len() <= MAX_ID_LEN {
            Ok(Self(id))
        } else {
            Err(InvalidBackfillId(id))
        }
    }

    /// The ID as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BackfillId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle state of a backfill (see `docs/data-backfills.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackfillState {
    /// Registered but not started; no bound exists.
    Pending,
    /// Started and eligible for a worker claim, subject to retry backoff.
    Running,
    /// Operator intent prevents claims.
    Paused,
    /// A prerequisite or data condition needs operator remediation.
    Blocked,
    /// Retries were exhausted, or validation failed.
    Failed,
    /// Mutation reached the bound; validation decides completion.
    Validating,
    /// Validation succeeded. Terminal.
    Completed,
}

impl BackfillState {
    /// Every state, in lifecycle order. Also the bounded metric label set.
    pub const ALL: [Self; 7] = [
        Self::Pending,
        Self::Running,
        Self::Paused,
        Self::Blocked,
        Self::Failed,
        Self::Validating,
        Self::Completed,
    ];

    /// The stored text.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Validating => "validating",
            Self::Completed => "completed",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, DbError> {
        Self::ALL
            .into_iter()
            .find(|state| state.as_str() == text)
            .ok_or_else(|| DbError::InvalidData(format!("unknown backfill state {text:?}")))
    }
}

impl fmt::Display for BackfillState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The durable row for one backfill, as PostgreSQL holds it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BackfillRecord {
    /// Stable ID.
    pub id: BackfillId,
    /// Informational description from the latest registration.
    pub description: String,
    /// Lifecycle state.
    pub state: BackfillState,
    /// Inclusive upper bound. `None` before start, and after start when the
    /// source set was empty.
    pub upper_bound: Option<Value>,
    /// Greatest committed source position. `None` before the first one.
    pub checkpoint: Option<Value>,
    /// Fencing generation. Every claim and operator transition advances it.
    pub generation: i64,
    /// Worker holding the current claim.
    pub claim_owner: Option<String>,
    /// When the current claim lapses unless renewed.
    pub claim_until: Option<DateTime<Utc>>,
    /// Consecutive retryable failures since the last progress or retry.
    pub attempts: i32,
    /// Earliest time a retry may claim the row.
    pub retry_at: Option<DateTime<Utc>>,
    /// Committed batches.
    pub batches: i64,
    /// Source items covered by committed batches.
    pub items: i64,
    /// Latest bounded execution diagnostic.
    pub last_error: Option<String>,
    /// Latest explicit validation result.
    pub validation_outcome: Option<ValidationResult>,
    /// Bounded diagnostic for a failed validation.
    pub validation_detail: Option<String>,
    /// When validation last ran to a result.
    pub validated_at: Option<DateTime<Utc>>,
    /// First registration.
    pub registered_at: DateTime<Utc>,
    /// When `start` captured the bound.
    pub started_at: Option<DateTime<Utc>>,
    /// When validation completed the backfill.
    pub completed_at: Option<DateTime<Utc>>,
    /// Last change to the row.
    pub updated_at: DateTime<Utc>,
}

/// Result of a validation that ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationResult {
    /// The postcondition held.
    Success,
    /// The postcondition did not hold.
    Failure,
}

impl ValidationResult {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self, DbError> {
        match text {
            "success" => Ok(Self::Success),
            "failure" => Ok(Self::Failure),
            other => Err(DbError::InvalidData(format!(
                "unknown backfill validation outcome {other:?}"
            ))),
        }
    }
}

/// The work one batch may do: source positions strictly after `after` and at
/// most `through`, no more than `limit` of them.
#[derive(Debug)]
pub struct Batch<'a, P> {
    /// Committed checkpoint. `None` means before all admitted work.
    pub after: Option<&'a P>,
    /// The captured upper bound.
    pub through: &'a P,
    /// Most source items this batch may cover.
    pub limit: NonZeroU32,
}

/// What a batch covered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchProgress<P> {
    /// Greatest source position the batch covered. `None` when no source
    /// position remained in the batch's range.
    pub last: Option<P>,
    /// Source items covered, at most the batch limit.
    pub items: u32,
}

/// A definition's verdict on its postcondition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validation {
    /// The postcondition holds through the bound.
    Holds,
    /// The postcondition does not hold; the text says why, without row data.
    Violated(String),
}

/// How the engine should treat a failed step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepErrorKind {
    /// Retry after backoff, up to the attempt limit.
    Retryable,
    /// Stop until an operator remediates and retries.
    Blocked,
    /// Wait for a condition that ends on its own, such as a community
    /// deletion. Retry after `max_backoff` without counting an attempt.
    Deferred,
}

impl StepErrorKind {
    /// The stable name the store records failure accounting by.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::Blocked => "blocked",
            Self::Deferred => "deferred",
        }
    }
}

/// A failed definition step, with a bounded diagnostic.
///
/// Diagnostics reach the API, audit and logs: never put row values,
/// credentials or query text in them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{diagnostic}")]
pub struct StepError {
    /// Retry or stop.
    pub kind: StepErrorKind,
    /// Bounded, redacted explanation.
    pub diagnostic: String,
}

impl StepError {
    /// A failure worth retrying after backoff.
    pub fn retryable(diagnostic: impl Into<String>) -> Self {
        Self {
            kind: StepErrorKind::Retryable,
            diagnostic: bounded(diagnostic.into()),
        }
    }

    /// An unmet prerequisite or data invariant that needs an operator.
    pub fn blocked(diagnostic: impl Into<String>) -> Self {
        Self {
            kind: StepErrorKind::Blocked,
            diagnostic: bounded(diagnostic.into()),
        }
    }

    /// A temporary refusal that ends on its own and must not use up the
    /// retry budget.
    pub fn deferred(diagnostic: impl Into<String>) -> Self {
        Self {
            kind: StepErrorKind::Deferred,
            diagnostic: bounded(diagnostic.into()),
        }
    }
}

impl From<DbError> for StepError {
    /// Database failures retry. Only the error kind is kept: driver messages
    /// can carry query text or values.
    fn from(error: DbError) -> Self {
        Self::retryable(format!("database error: {}", error.kind()))
    }
}

impl From<sqlx::Error> for StepError {
    fn from(error: sqlx::Error) -> Self {
        DbError::from(error).into()
    }
}

/// Truncate `text` to [`MAX_DIAGNOSTIC_CHARS`] characters.
pub(crate) fn bounded(text: String) -> String {
    // PostgreSQL text cannot hold NUL, and a diagnostic it rejects would
    // leave the failure unrecorded.
    let mut text = if text.contains('\0') {
        text.replace('\0', "\u{FFFD}")
    } else {
        text
    };
    if let Some((index, _)) = text.char_indices().nth(MAX_DIAGNOSTIC_CHARS) {
        text.truncate(index);
    }
    text
}

/// How retryable failures back off before the row fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Consecutive retryable failures that fail the row.
    pub max_attempts: u32,
    /// Delay after the first failure. Each further failure doubles it.
    pub initial_backoff: Duration,
    /// Longest delay.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 8,
            initial_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(600),
        }
    }
}

/// Time bounds for claims, batches and validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionLimits {
    /// How long a claim lasts without renewal.
    pub lease: Duration,
    /// Longest batch transaction, also its `statement_timeout`.
    pub batch_timeout: Duration,
    /// Longest wait for any one lock inside a batch.
    pub lock_timeout: Duration,
    /// Longest validation run. The claim is extended to cover it first.
    pub validation_timeout: Duration,
    /// Backoff and attempt limit for retryable failures.
    pub retry: RetryPolicy,
}

/// Limits that cannot be honored together.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid backfill execution limits: {0}")]
pub struct InvalidLimits(&'static str);

impl ExecutionLimits {
    /// Check that a batch always ends while its claim is still valid, so a
    /// healthy worker never loses its claim mid-batch.
    ///
    /// `lease >= 2 * batch_timeout` is what keeps every worker result inside
    /// its claim: a batch's work and its `COMMIT` each get `batch_timeout`
    /// after the last renewal, and a failed batch sends no `COMMIT`, so its
    /// failure write gets that second window. Weakening it would let failures
    /// land after expiry, unrecorded and uncounted.
    pub fn validated(self) -> Result<Self, InvalidLimits> {
        if self.batch_timeout.is_zero() || self.validation_timeout.is_zero() {
            return Err(InvalidLimits("timeouts must be positive"));
        }
        if self.lock_timeout > self.batch_timeout {
            return Err(InvalidLimits("lock_timeout must not exceed batch_timeout"));
        }
        if self.batch_timeout.saturating_mul(2) > self.lease {
            return Err(InvalidLimits("lease must be at least twice batch_timeout"));
        }
        if self.retry.max_attempts == 0 {
            return Err(InvalidLimits("max_attempts must be positive"));
        }
        Ok(self)
    }
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(60),
            batch_timeout: Duration::from_secs(10),
            lock_timeout: Duration::from_secs(2),
            validation_timeout: Duration::from_secs(300),
            retry: RetryPolicy::default(),
        }
    }
}

/// A worker's exclusive authority over one backfill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    /// The claimed backfill.
    pub id: BackfillId,
    /// The claiming worker.
    pub owner: String,
    /// The generation this claim created. Every write checks it.
    pub generation: i64,
    /// `running` or `validating` when claimed.
    pub state: BackfillState,
}

/// Result of an operator control.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// The transition committed.
    Applied(BackfillRecord),
    /// The row was already in the requested state; nothing changed.
    Unchanged(BackfillRecord),
    /// The current state does not allow the action.
    Conflict(BackfillRecord),
    /// The relay refused the action for `reason`; nothing changed. Reported
    /// as a conflict.
    Refused {
        /// The row as it is.
        current: BackfillRecord,
        /// Bounded reason.
        reason: String,
    },
    /// No backfill has this ID.
    Missing,
    /// `start` could not capture the bound. The failure is recorded on the
    /// row, which `current` shows after the write.
    StartFailed {
        /// The row after the failure was recorded.
        current: BackfillRecord,
        /// Bounded diagnostic of the failed capture.
        diagnostic: String,
    },
}

impl Control {
    /// The stable audit name of this outcome.
    pub(crate) fn outcome(&self) -> &'static str {
        match self {
            Self::Applied(_) => "applied",
            Self::Unchanged(_) => "unchanged",
            Self::Conflict(_) | Self::Refused { .. } => "conflict",
            Self::Missing => "missing",
            Self::StartFailed { .. } => "failed",
        }
    }

    /// The row this outcome reports, if any.
    pub fn record(&self) -> Option<&BackfillRecord> {
        match self {
            Self::Applied(record) | Self::Unchanged(record) | Self::Conflict(record) => {
                Some(record)
            }
            Self::StartFailed { current, .. } | Self::Refused { current, .. } => Some(current),
            Self::Missing => None,
        }
    }
}

/// What one batch attempt did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchOutcome {
    /// Work committed and more remains.
    Advanced {
        /// Source items covered.
        items: u32,
    },
    /// Work committed through the bound; the row is now `validating`.
    ReachedBound {
        /// Source items covered.
        items: u32,
    },
    /// The row is `validating`; run validation instead.
    NeedsValidation,
    /// The claim is no longer current. Nothing committed.
    Stale,
    /// The batch failed and rolled back; the failure is durably recorded.
    Failed(Disposition),
}

/// Where a recorded failure left the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// Still running; claimable again after backoff.
    RetryScheduled,
    /// Retries exhausted, or validation failed.
    Failed,
    /// Needs operator remediation.
    Blocked,
    /// The claim was already gone, so nothing was recorded.
    Stale,
}

/// Result of a bounded read-only worker validation page.
pub enum ValidationPage {
    /// A strictly advancing definition-owned cursor (bounded by [`MAX_POSITION_BYTES`]).
    Advance(serde_json::Value),
    /// The entire bounded source has been validated, or a violation found.
    Finish(Validation),
}

/// What one validation attempt did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationOutcome {
    /// One validation page committed progress; the backfill is still validating.
    Advanced,
    /// The postcondition held and the row is `completed`.
    Completed,
    /// The attempt failed; the failure is durably recorded.
    Failed(Disposition),
    /// The claim is no longer current. Nothing committed.
    Stale,
    /// An operator's diagnostic validation of the row is running. Nothing
    /// committed and the claim is kept: release it and try again later.
    Busy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_validated() {
        for valid in ["a", "search.index.g7", "fix_rosters-2026"] {
            assert!(BackfillId::new(valid).is_ok(), "{valid}");
        }
        for invalid in ["", ".a", "A", "a b", "a/b", &"a".repeat(MAX_ID_LEN + 1)] {
            assert!(BackfillId::new(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn limits_reject_a_lease_a_batch_can_outlive() {
        assert!(ExecutionLimits::default().validated().is_ok());
        let batch_timeout = ExecutionLimits::default().batch_timeout;
        let exact = ExecutionLimits {
            lease: batch_timeout * 2,
            ..ExecutionLimits::default()
        };
        assert!(exact.validated().is_ok());
        let tight = ExecutionLimits {
            lease: batch_timeout * 2 - Duration::from_millis(1),
            ..ExecutionLimits::default()
        };
        assert!(tight.validated().is_err());
    }
}
