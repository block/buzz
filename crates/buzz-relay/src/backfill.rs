//! Data backfill discovery, automatic start, execution, and readiness.
//!
//! See `docs/data-backfills.md`. PostgreSQL is the only authority: the
//! durable lifecycle, claims, fencing, and checkpoints live in
//! [`buzz_db::backfill`]. This module composes them with relay startup.
//! [`Catalog`] holds this build's definitions; the worker and the admin API
//! (`api/admin/backfills.rs`) share it.
//!
//! 1. [`Backfills::prepare`] registers every definition this build knows. In
//!    automatic mode it also closes the serving gate until PostgreSQL shows
//!    every automatic definition `completed`. It starts nothing, so a slow or
//!    failing definition cannot hold up startup.
//! 2. [`Backfills::run`] is one worker per process. In automatic mode it
//!    starts automatic definitions that are due, then claims one runnable
//!    backfill at a time, runs fenced batches, validates, and gives the claim
//!    back. It also runs work an operator started, in either mode.
//!
//! Completion is terminal, so the gate opens at most once per process.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use buzz_db::backfill::{
    AnyBackfill, BackfillId, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    EventsWalk, ExecutionLimits, ValidationOutcome,
};
use buzz_db::moderation_home_backfill::ModerationHomeChannel;
use buzz_db::reaction_channel_backfill::ReactionChannel;
use buzz_db::reminder_due_backfill::ReminderDueItems;
use buzz_db::user_mentions_backfill::UserMentionsIndex;
use buzz_db::workflow_home_backfill::WorkflowHomeChannel;
use buzz_db::Db;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[cfg(test)]
mod postgres_tests;

#[cfg(test)]
mod tests;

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
///
/// A definition that ships in the same release as the write path it depends
/// on is not `automatic`: an operator starts it once that release is on every
/// relay and the old writers are gone.
///
/// `example` adds [`EventsWalk`], a read-only template definition, for
/// operators who want to exercise the lifecycle (`BUZZ_EXAMPLE_BACKFILL`). It
/// is never automatic.
pub fn registrations(example: bool) -> Result<Vec<Registration>> {
    let mut registrations = vec![
        Registration {
            definition: Arc::new(
                ModerationHomeChannel::new().context("moderation home channel backfill")?,
            ),
            automatic: false,
        },
        // Queues a due item for each pending reminder that has none, so the
        // reminder catch-up scan can go. An operator starts it once every relay
        // queues items for new reminders.
        Registration {
            definition: Arc::new(ReminderDueItems::new().context("reminder due items backfill")?),
            automatic: false,
        },
        // Waits for the index activation marker, so an operator may start it
        // before any relay activates the index.
        Registration {
            definition: Arc::new(UserMentionsIndex::new().context("user mentions backfill")?),
            automatic: false,
        },
    ];
    registrations.push(Registration {
        definition: Arc::new(ReactionChannel::new().context("reaction channel backfill")?),
        automatic: false,
    });
    registrations.push(Registration {
        definition: Arc::new(WorkflowHomeChannel::new().context("workflow home channel backfill")?),
        automatic: false,
    });
    if example {
        registrations.push(Registration {
            definition: Arc::new(EventsWalk::new()?),
            automatic: false,
        });
    }
    Ok(registrations)
}

/// Every definition this build runs and the startup mode: the registry the
/// worker and the admin API share.
pub struct Catalog {
    registrations: Vec<Registration>,
    automatic_mode: bool,
    limits: ExecutionLimits,
}

impl Catalog {
    /// Build the catalog. Duplicate stable IDs are a build defect and fail.
    pub fn new(registrations: Vec<Registration>, automatic_mode: bool) -> Result<Self> {
        let mut seen = HashSet::new();
        for registration in &registrations {
            let id = registration.definition.id();
            if !seen.insert(id.clone()) {
                bail!("backfill {id} is registered twice");
            }
        }
        Ok(Self {
            registrations,
            automatic_mode,
            limits: ExecutionLimits::default()
                .validated()
                .context("backfill execution limits")?,
        })
    }

    /// A catalog with no definitions.
    pub fn empty() -> Self {
        Self {
            registrations: Vec::new(),
            automatic_mode: false,
            limits: ExecutionLimits::default(),
        }
    }

    /// The definition for `id`, if this build has it.
    pub fn definition(&self, id: &BackfillId) -> Option<&Arc<dyn AnyBackfill>> {
        self.registrations
            .iter()
            .map(|r| &r.definition)
            .find(|d| d.id() == id)
    }

    /// Whether `id` keeps this relay unready until it completes.
    pub fn gates_readiness(&self, id: &BackfillId) -> bool {
        self.automatic_mode
            && self
                .registrations
                .iter()
                .any(|r| r.automatic && r.definition.id() == id)
    }

    /// The execution limits every step runs under.
    pub fn limits(&self) -> &ExecutionLimits {
        &self.limits
    }

    fn ids(&self, required: bool) -> Vec<BackfillId> {
        self.registrations
            .iter()
            .filter(|r| !required || self.gates_readiness(r.definition.id()))
            .map(|r| r.definition.id().clone())
            .collect()
    }
}

/// The relay's backfill worker.
pub struct Backfills {
    store: BackfillStore,
    catalog: Arc<Catalog>,
    known: Vec<BackfillId>,
    required: Vec<BackfillId>,
    owner: String,
    incomplete: Arc<AtomicBool>,
}

impl Backfills {
    /// Register every definition in `catalog` and, in automatic mode,
    /// evaluate the serving gate from PostgreSQL.
    ///
    /// `incomplete` is the serving gate the readiness probe reads. It is set
    /// before this returns, so the probe never sees a ready interval while a
    /// required backfill is unfinished. A registration failure is a
    /// schema-compatibility failure and fails startup. Starting is the
    /// worker's job, so a definition whose start fails leaves a serving relay
    /// behind a closed gate.
    pub async fn prepare(
        db: &Db,
        catalog: Arc<Catalog>,
        incomplete: Arc<AtomicBool>,
    ) -> Result<Self> {
        let store = db.backfill_store();
        for registration in &catalog.registrations {
            let definition = &registration.definition;
            store
                .register(definition.id(), definition.description())
                .await
                .with_context(|| format!("register backfill {}", definition.id()))?;
        }
        let backfills = Self {
            store,
            known: catalog.ids(false),
            required: catalog.ids(true),
            catalog,
            owner: format!("relay-{}", uuid::Uuid::new_v4()),
            incomplete,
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
    pub async fn run(self, cancel: CancellationToken) {
        if self.known.is_empty() {
            return;
        }
        // IDs whose validation waits for an operator's, until when.
        let mut deferred: HashMap<BackfillId, Instant> = HashMap::new();
        while !cancel.is_cancelled() {
            tokio::select! {
                () = self.start_due() => {}
                () = cancel.cancelled() => break,
            }
            let now = Instant::now();
            deferred.retain(|_, until| *until > now);
            let claimable: Vec<BackfillId> = self
                .known
                .iter()
                .filter(|id| !deferred.contains_key(*id))
                .cloned()
                .collect();
            let mut idle = false;
            match self
                .store
                .claim(&claimable, &self.owner, self.catalog.limits.lease)
                .await
            {
                Ok(Some(claim)) => {
                    tokio::select! {
                        driven = self.drive(&claim, &cancel) => match driven {
                            Driven::Done => {}
                            Driven::Errored => idle = true,
                            Driven::Busy => {
                                deferred.insert(claim.id.clone(), Instant::now() + IDLE_INTERVAL);
                            }
                        },
                        () = cancel.cancelled() => {}
                    }
                    if let Err(error) = self.store.release(&claim).await {
                        warn!(backfill = %claim.id, error = %error.kind(), "backfill release failed");
                    }
                }
                Ok(None) => idle = true,
                Err(error) => {
                    warn!(error = %error.kind(), "backfill claim failed");
                    idle = true;
                }
            }
            if let Err(error) = self.refresh_gate().await {
                warn!(error = %error.kind(), "backfill readiness refresh failed");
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

    /// Start every required definition that is `pending` and past any failed
    /// start's backoff. PostgreSQL holds that backoff, so replicas share it.
    async fn start_due(&self) {
        if self.required.is_empty() {
            return;
        }
        let due = match self.store.due_starts(&self.required).await {
            Ok(due) => due,
            Err(error) => {
                warn!(error = %error.kind(), "backfill start check failed");
                return;
            }
        };
        for id in due {
            if let Some(definition) = self.catalog.definition(&id) {
                start(&self.store, &self.catalog.limits, definition.as_ref()).await;
            }
        }
    }

    /// Run `claim` until it ends, goes stale, uses its slice, or `cancel`
    /// fires.
    async fn drive(&self, claim: &Claim, cancel: &CancellationToken) -> Driven {
        let Some(definition) = self.catalog.definition(&claim.id) else {
            return Driven::Done;
        };
        let deadline = Instant::now() + CLAIM_SLICE;
        let mut state = claim.state;
        while state == BackfillState::Running && Instant::now() < deadline {
            if cancel.is_cancelled() {
                return Driven::Done;
            }
            let outcome = definition
                .run_batch(&self.store, claim, &self.catalog.limits)
                .await;
            record_batch(&claim.id, &outcome);
            state = match outcome {
                Ok(BatchOutcome::Advanced { .. }) => BackfillState::Running,
                Ok(BatchOutcome::ReachedBound { .. } | BatchOutcome::NeedsValidation) => {
                    BackfillState::Validating
                }
                Ok(BatchOutcome::Stale | BatchOutcome::Failed(_)) => return Driven::Done,
                Err(_) => return Driven::Errored,
            };
        }
        if state == BackfillState::Validating && !cancel.is_cancelled() {
            let outcome = definition
                .validate_and_complete(&self.store, claim, &self.catalog.limits)
                .await;
            record_validation(&claim.id, &outcome);
            return match outcome {
                Ok(ValidationOutcome::Busy) => Driven::Busy,
                Ok(_) => Driven::Done,
                Err(_) => Driven::Errored,
            };
        }
        Driven::Done
    }

    /// Open the gate once no required backfill is incomplete.
    async fn refresh_gate(&self) -> buzz_db::Result<()> {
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

/// How driving one claim ended.
#[derive(Debug, PartialEq, Eq)]
enum Driven {
    /// The claim ended, went stale or used its slice.
    Done,
    /// A step returned a store error: back off instead of reclaiming at once.
    Errored,
    /// An operator's validation of this backfill is running: leave it for
    /// [`IDLE_INTERVAL`] and keep working on the others.
    Busy,
}

/// Start `definition` if it is still due. A failed start is already
/// recorded on its row, with its backoff.
async fn start(store: &BackfillStore, limits: &ExecutionLimits, definition: &dyn AnyBackfill) {
    match definition.start_when_due(store, limits).await {
        Ok(Control::Applied(_)) => {
            info!(backfill = %definition.id(), "backfill started automatically");
        }
        Ok(Control::StartFailed { .. }) => {
            warn!(backfill = %definition.id(), "automatic backfill start failed");
        }
        Ok(_) => {}
        Err(error) => {
            warn!(backfill = %definition.id(), error = %error.kind(), "automatic backfill start failed");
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
            warn!(backfill = %id, error = %error.kind(), "backfill batch could not be recorded");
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
        Ok(ValidationOutcome::Busy) => "busy",
        Ok(ValidationOutcome::Failed(disposition)) => {
            warn!(backfill = %id, ?disposition, "backfill validation failed");
            "failed"
        }
        Err(error) => {
            warn!(backfill = %id, error = %error.kind(), "backfill validation could not be recorded");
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
