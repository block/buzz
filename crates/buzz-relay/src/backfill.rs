//! Data backfill discovery, automatic start, execution, and readiness.
//!
//! See `docs/data-backfills.md`. PostgreSQL is the only authority: the
//! durable lifecycle, claims, fencing, and checkpoints live in
//! [`buzz_db::backfill`]. This module composes them with relay startup:
//!
//! 1. [`Backfills::prepare`] registers every definition this build knows. In
//!    automatic mode it also starts the automatic ones and closes the serving
//!    gate until PostgreSQL shows they are all `completed`.
//! 2. [`Backfills::run`] is one worker per process. It claims one runnable
//!    backfill at a time, runs fenced batches, validates, and gives the claim
//!    back. It also runs work an operator started, in either mode.
//!
//! Completion is terminal, so the gate opens at most once per process.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use buzz_db::backfill::{
    AnyBackfill, BackfillId, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    ExecutionLimits, ValidationOutcome,
};
use buzz_db::Db;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[cfg(test)]
mod postgres_tests;

/// Mean wait between claim attempts when nothing is runnable or a store call
/// failed. Each wait is jittered to 50–150% of this so a fleet restart does
/// not poll in step.
const IDLE_INTERVAL: Duration = Duration::from_secs(10);

/// Longest time one claim runs before it is given back, so backfills and
/// workers take turns. Claims go to the least recently changed row first.
const CLAIM_SLICE: Duration = Duration::from_secs(30);

/// One definition this build runs.
pub struct Registration {
    /// The definition.
    pub definition: Arc<dyn AnyBackfill>,
    /// Start it at relay startup and keep the relay unready until it
    /// completes, when automatic backfills are on. A definition that ships in
    /// the same release as its prerequisite write path must be `false`: an
    /// operator starts it after the rollout finishes.
    pub automatic: bool,
}

/// Every backfill definition this build runs. Add new definitions here.
pub fn registrations() -> Vec<Registration> {
    Vec::new()
}

/// The relay's backfill worker.
pub struct Backfills {
    store: BackfillStore,
    definitions: Vec<Arc<dyn AnyBackfill>>,
    known: Vec<BackfillId>,
    required: Vec<BackfillId>,
    limits: ExecutionLimits,
    owner: String,
    incomplete: Arc<AtomicBool>,
    /// Automatic definitions whose `start` failed. The worker retries them.
    unstarted: Vec<Arc<dyn AnyBackfill>>,
}

impl Backfills {
    /// Register every definition and, in automatic mode, start the automatic
    /// ones and evaluate the serving gate from PostgreSQL.
    ///
    /// `incomplete` is the serving gate the readiness probe reads. It is set
    /// before this returns, so the probe never sees a ready interval while a
    /// required backfill is unfinished. Duplicate stable IDs are a build
    /// defect, and a registration failure is a schema-compatibility failure;
    /// both fail startup. A definition whose automatic `start` fails does not:
    /// its row stays `pending` with the diagnostic, the gate stays closed, and
    /// the worker retries the start, so operators can recover a serving
    /// relay.
    pub async fn prepare(
        db: &Db,
        registrations: Vec<Registration>,
        automatic_mode: bool,
        incomplete: Arc<AtomicBool>,
    ) -> Result<Self> {
        let limits = ExecutionLimits::default()
            .validated()
            .context("backfill execution limits")?;
        let store = db.backfill_store();
        let mut seen = HashSet::new();
        for registration in &registrations {
            let id = registration.definition.id();
            if !seen.insert(id.clone()) {
                bail!("backfill {id} is registered twice");
            }
        }
        for registration in &registrations {
            let definition = &registration.definition;
            store
                .register(definition.id(), definition.description())
                .await
                .with_context(|| format!("register backfill {}", definition.id()))?;
        }
        let mut required = Vec::new();
        let mut unstarted = Vec::new();
        if automatic_mode {
            for registration in registrations.iter().filter(|r| r.automatic) {
                required.push(registration.definition.id().clone());
                if !start(&store, &limits, registration.definition.as_ref()).await {
                    unstarted.push(Arc::clone(&registration.definition));
                }
            }
        }
        let backfills = Self {
            store,
            known: registrations
                .iter()
                .map(|r| r.definition.id().clone())
                .collect(),
            definitions: registrations.into_iter().map(|r| r.definition).collect(),
            required,
            limits,
            owner: format!("relay-{}", uuid::Uuid::new_v4()),
            incomplete,
            unstarted,
        };
        if !backfills.required.is_empty() {
            backfills.incomplete.store(true, Ordering::Release);
            backfills
                .refresh_gate()
                .await
                .context("evaluate backfill readiness")?;
        }
        Ok(backfills)
    }

    /// Run until `cancel` fires. Store errors are logged and retried after
    /// the idle wait; every durable outcome is already recorded by the store.
    pub async fn run(mut self, cancel: CancellationToken) {
        if self.known.is_empty() {
            return;
        }
        while !cancel.is_cancelled() {
            let mut idle = self.retry_starts().await;
            match self
                .store
                .claim(&self.known, &self.owner, self.limits.lease)
                .await
            {
                Ok(Some(claim)) => {
                    tokio::select! {
                        clean = self.drive(&claim, &cancel) => idle |= !clean,
                        () = cancel.cancelled() => {}
                    }
                    if let Err(error) = self.store.release(&claim).await {
                        warn!(backfill = %claim.id, %error, "backfill release failed");
                    }
                }
                Ok(None) => idle = true,
                Err(error) => {
                    warn!(%error, "backfill claim failed");
                    idle = true;
                }
            }
            if let Err(error) = self.refresh_gate().await {
                warn!(%error, "backfill readiness refresh failed");
            }
            if idle {
                let wait = IDLE_INTERVAL.mul_f64(0.5 + rand::random::<f64>());
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = cancel.cancelled() => {}
                }
            }
        }
    }

    /// Retry the automatic starts that failed. Returns `true` when one still
    /// fails, so the worker waits before trying again.
    async fn retry_starts(&mut self) -> bool {
        let mut still = Vec::new();
        for definition in std::mem::take(&mut self.unstarted) {
            if !start(&self.store, &self.limits, definition.as_ref()).await {
                still.push(definition);
            }
        }
        self.unstarted = still;
        !self.unstarted.is_empty()
    }

    /// Run `claim` until it ends, goes stale, uses its slice, or `cancel`
    /// fires. Returns `false` when a step returned a store error, so the
    /// worker backs off instead of reclaiming at once.
    async fn drive(&self, claim: &Claim, cancel: &CancellationToken) -> bool {
        let Some(definition) = self.definitions.iter().find(|d| d.id() == &claim.id) else {
            return true;
        };
        let deadline = Instant::now() + CLAIM_SLICE;
        let mut state = claim.state;
        while state == BackfillState::Running && Instant::now() < deadline {
            if cancel.is_cancelled() {
                return true;
            }
            let outcome = definition.run_batch(&self.store, claim, &self.limits).await;
            record_batch(&claim.id, &outcome);
            state = match outcome {
                Ok(BatchOutcome::Advanced { .. }) => BackfillState::Running,
                Ok(BatchOutcome::ReachedBound { .. } | BatchOutcome::NeedsValidation) => {
                    BackfillState::Validating
                }
                Ok(BatchOutcome::Stale | BatchOutcome::Failed(_)) => return true,
                Err(_) => return false,
            };
        }
        if state == BackfillState::Validating && !cancel.is_cancelled() {
            let outcome = definition
                .validate_and_complete(&self.store, claim, &self.limits)
                .await;
            record_validation(&claim.id, &outcome);
            return outcome.is_ok();
        }
        true
    }

    /// Open the gate once no required backfill is incomplete.
    async fn refresh_gate(&self) -> Result<()> {
        if !self.incomplete.load(Ordering::Acquire) {
            return Ok(());
        }
        let pending = self.store.incomplete(&self.required).await?;
        if pending.is_empty() {
            self.incomplete.store(false, Ordering::Release);
            info!("required backfills completed; backfill readiness gate open");
        }
        Ok(())
    }
}

/// Start `definition` if it is still `pending`. Returns `false` when the
/// start failed; the store keeps the diagnostic on the row.
async fn start(
    store: &BackfillStore,
    limits: &ExecutionLimits,
    definition: &dyn AnyBackfill,
) -> bool {
    match definition.start(store, limits).await {
        Ok(control) => {
            if matches!(control, Control::Applied(_)) {
                info!(backfill = %definition.id(), "backfill started automatically");
            }
            true
        }
        Err(error) => {
            warn!(backfill = %definition.id(), %error, "automatic backfill start failed");
            false
        }
    }
}

fn record_batch(id: &BackfillId, outcome: &Result<BatchOutcome, buzz_db::DbError>) {
    let label = match outcome {
        Ok(BatchOutcome::Advanced { .. }) => "advanced",
        Ok(BatchOutcome::ReachedBound { .. }) => "reached_bound",
        Ok(BatchOutcome::NeedsValidation) => "needs_validation",
        Ok(BatchOutcome::Stale) => "stale",
        Ok(BatchOutcome::Failed(disposition)) => {
            warn!(backfill = %id, ?disposition, "backfill batch failed");
            "failed"
        }
        Err(error) => {
            warn!(backfill = %id, %error, "backfill batch could not be recorded");
            "error"
        }
    };
    metrics::counter!(
        "buzz_backfill_steps_total",
        "step" => "batch",
        "outcome" => label,
    )
    .increment(1);
}

fn record_validation(id: &BackfillId, outcome: &Result<ValidationOutcome, buzz_db::DbError>) {
    let label = match outcome {
        Ok(ValidationOutcome::Completed) => {
            info!(backfill = %id, "backfill completed");
            "completed"
        }
        Ok(ValidationOutcome::Stale) => "stale",
        Ok(ValidationOutcome::Failed(disposition)) => {
            warn!(backfill = %id, ?disposition, "backfill validation failed");
            "failed"
        }
        Err(error) => {
            warn!(backfill = %id, %error, "backfill validation could not be recorded");
            "error"
        }
    };
    metrics::counter!(
        "buzz_backfill_steps_total",
        "step" => "validation",
        "outcome" => label,
    )
    .increment(1);
}
