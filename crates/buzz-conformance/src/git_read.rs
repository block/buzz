//! Runtime trace schema and independent replay checker for the Git read
//! record.
//!
//! Every Git door that shows a governed repository records whom it showed
//! which manifest to, before it shows it (`ReadsAreGovernedAndRecorded`,
//! docs/spec/GitGovernance.tla). Partial clone multiplies those doors: a
//! filtered clone is followed, possibly much later, by fetches of the blobs
//! it left out, each its own HTTP request through the same door.
//!
//! The trace keeps the two halves of the rule apart so that neither can
//! vouch for the other. The relay emits one [`ReadAction::Read`] per HTTP
//! request, at the door's decision, with the manifest it decided to show. The
//! durable record is not reported by the relay: the harness reads the
//! committed `git_read` audit rows from storage and appends one
//! [`ReadAction::Receipt`] per row, and reads the repository's governance
//! from storage as [`ReadAction::Governed`]. A relay that serves a governed
//! read without recording it therefore leaves a served read with no receipt,
//! and the checker fails the trace; it cannot hide this by emitting less,
//! because the guard turns a silent request into [`ReadAction::ImplBug`].
//!
//! The same independence rule as the rest of this crate applies: nothing
//! here calls production decision or recording code.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::transitions::TransitionError;
use crate::{ActorLabel, OpaqueId};

/// Read-record schema version. Bump on any backwards-incompatible change.
pub const READ_SCHEMA_VERSION: u32 = 1;

/// The HTTP door a Git read came through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadDoor {
    /// `GET info/refs?service=git-upload-pack`.
    InfoRefs,
    /// `POST git-upload-pack`: protocol v2 `ls-refs` and `fetch`, and v0
    /// negotiation.
    UploadPack,
}

/// What the door did with the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOutcome {
    /// The read was decided shown: the door serves what it picked.
    Served,
    /// The read was refused, or ended before a decision: nothing is shown.
    Refused,
}

/// One action at the read seam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReadAction {
    /// One HTTP request at a Git read door, emitted by the relay from the
    /// decision it acted on, never re-read.
    Read {
        /// Opaque repository label.
        repo: OpaqueId,
        /// The authenticated reader.
        actor: ActorLabel,
        /// The door.
        door: ReadDoor,
        /// The object filter the client asked for (`blob:none`, `tree:0`), or
        /// `null` for none. Required on the wire: an emitter that forgets it
        /// must not read as an unfiltered fetch.
        #[serde(deserialize_with = "Option::deserialize")]
        filter: Option<String>,
        /// The outcome.
        outcome: ReadOutcome,
        /// The manifest digest the decision showed; `null` when refused.
        #[serde(deserialize_with = "Option::deserialize")]
        manifest: Option<OpaqueId>,
    },
    /// The repository is governed, read from storage. Reads served after
    /// this step must be recorded; governance only grows.
    Governed {
        /// Opaque repository label.
        repo: OpaqueId,
    },
    /// One committed `git_read` audit row of the fetch door, read from
    /// storage rather than reported by the relay.
    Receipt {
        /// The row's object: the repository.
        repo: OpaqueId,
        /// The row's actor.
        actor: ActorLabel,
        /// The manifest the row records.
        manifest: OpaqueId,
    },
    /// A read door exited without recording a step. Emitted by [`ReadGuard`].
    ImplBug {
        /// The door that exited silently.
        seam: String,
    },
}

impl ReadAction {
    /// A short stable name for the action kind.
    pub fn kind(&self) -> &'static str {
        match self {
            ReadAction::Read { .. } => "read",
            ReadAction::Governed { .. } => "governed",
            ReadAction::Receipt { .. } => "receipt",
            ReadAction::ImplBug { .. } => "impl_bug",
        }
    }
}

/// One step in a read-seam trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadStep {
    /// Schema version; must equal [`READ_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The action at the seam.
    pub action: ReadAction,
}

impl ReadStep {
    /// A step at the current schema version.
    pub fn new(action: ReadAction) -> Self {
        Self {
            schema_version: READ_SCHEMA_VERSION,
            action,
        }
    }
}

/// The emit trait the relay calls at the read seam.
pub trait ReadTracer: Send + Sync {
    /// Record one step.
    fn record(&self, step: ReadStep);

    /// Whether recorded steps are observed. Callers may skip building emit
    /// inputs when this is false, never skip an emit when it is true.
    fn enabled(&self) -> bool {
        true
    }
}

/// The production tracer: records nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopReadTracer;

impl ReadTracer for NoopReadTracer {
    fn record(&self, _step: ReadStep) {}

    fn enabled(&self) -> bool {
        false
    }
}

/// Coverage guard for one request at a read door.
///
/// Arm it at the handler's entry and record through the returned tracer. If
/// the request records nothing before the guard drops, the guard records
/// [`ReadAction::ImplBug`], which the checker fails.
pub struct ReadGuard {
    inner: Arc<dyn ReadTracer>,
    count: Arc<AtomicUsize>,
    seam: &'static str,
}

struct CountingReadTracer {
    inner: Arc<dyn ReadTracer>,
    count: Arc<AtomicUsize>,
}

impl ReadTracer for CountingReadTracer {
    fn record(&self, step: ReadStep) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.inner.record(step);
    }

    fn enabled(&self) -> bool {
        self.inner.enabled()
    }
}

impl ReadGuard {
    /// Arm a guard for `seam`. Returns the guard and the counting tracer the
    /// request must record through.
    pub fn arm(tracer: Arc<dyn ReadTracer>, seam: &'static str) -> (Self, Arc<dyn ReadTracer>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counting: Arc<dyn ReadTracer> = Arc::new(CountingReadTracer {
            inner: tracer.clone(),
            count: count.clone(),
        });
        (
            Self {
                inner: tracer,
                count,
                seam,
            },
            counting,
        )
    }
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        if self.count.load(Ordering::Relaxed) == 0 {
            self.inner.record(ReadStep::new(ReadAction::ImplBug {
                seam: self.seam.to_string(),
            }));
        }
    }
}

/// Check a read-seam trace.
///
/// Every read served while its repository is governed is owed exactly one
/// receipt, later in the trace, for the same reader and the manifest it was
/// shown. A receipt nothing is owed is an illegal transition (a refused or
/// ungoverned read was recorded); one owed under another manifest is a state
/// mismatch; an owed receipt that never comes is a coverage breach.
/// `required` names action kinds the scenario must contain.
pub fn check_read_trace(trace: &[ReadStep], required: &[&str]) -> Result<(), TransitionError> {
    if trace.is_empty() {
        return Err(breach("empty read trace"));
    }
    let mut governed: BTreeSet<&OpaqueId> = BTreeSet::new();
    // (repo, actor) -> manifests shown and not yet receipted, as counts.
    let mut owed: BTreeMap<(&OpaqueId, &ActorLabel), BTreeMap<&OpaqueId, usize>> = BTreeMap::new();
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();

    for (i, step) in trace.iter().enumerate() {
        if step.schema_version != READ_SCHEMA_VERSION {
            return Err(illegal(
                i,
                format!(
                    "schema version {} is not {READ_SCHEMA_VERSION}",
                    step.schema_version
                ),
            ));
        }
        seen.insert(step.action.kind());
        match &step.action {
            ReadAction::Read {
                repo,
                actor,
                outcome,
                manifest,
                ..
            } => match (outcome, manifest) {
                (ReadOutcome::Served, None) => {
                    return Err(illegal(i, "served read shows no manifest".into()));
                }
                (ReadOutcome::Refused, Some(_)) => {
                    return Err(illegal(i, "refused read shows a manifest".into()));
                }
                (ReadOutcome::Served, Some(m)) if governed.contains(repo) => {
                    *owed.entry((repo, actor)).or_default().entry(m).or_default() += 1;
                }
                _ => {}
            },
            ReadAction::Governed { repo } => {
                governed.insert(repo);
            }
            ReadAction::Receipt {
                repo,
                actor,
                manifest,
            } => {
                let Some(shown) = owed.get_mut(&(repo, actor)) else {
                    return Err(illegal(
                        i,
                        format!("receipt for {repo:?} with no served read"),
                    ));
                };
                let Some(n) = shown.get_mut(manifest) else {
                    return Err(TransitionError::StateMismatch {
                        step_index: i,
                        detail: format!("receipt for {repo:?} records a manifest it was not shown"),
                    });
                };
                *n -= 1;
                if *n == 0 {
                    shown.remove(manifest);
                }
                if shown.is_empty() {
                    owed.remove(&(repo, actor));
                }
            }
            ReadAction::ImplBug { seam } => {
                return Err(breach(&format!("{seam} exited without recording a step")));
            }
        }
    }

    if let Some(((repo, _), _)) = owed.iter().next() {
        return Err(breach(&format!("governed read of {repo:?} has no receipt")));
    }
    if let Some(missing) = required.iter().find(|k| !seen.contains(**k)) {
        return Err(breach(&format!("required action {missing} never appeared")));
    }
    Ok(())
}

fn illegal(step_index: usize, detail: String) -> TransitionError {
    TransitionError::IllegalTransition { step_index, detail }
}

fn breach(detail: &str) -> TransitionError {
    TransitionError::CoverageBreach {
        detail: detail.to_string(),
    }
}
