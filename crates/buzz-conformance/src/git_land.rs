//! Runtime trace schema and independent replay checker for the Git land seam.
//!
//! A push is decided once and published once. The relay reads the authority
//! state (rules, roles, grants, evidence), decides each ref update, then
//! moves the repository pointer with a compare-and-swap. If authority
//! changes between the read and the swap, the land happened under authority
//! that no longer held.
//!
//! The trace makes that gap observable. Every decision records the
//! `read_version` of the per-repo authority row it read under a shared lock,
//! and the `valid_until` of the authority it relied on; every pointer swap
//! records the `cas_version`, re-read from the database after the swap, and
//! `swapped_at`, the swap statement's own clock. Authority is judged at that
//! statement, which takes the pointer row; a revoke cannot fall between it
//! and the commit, because it waits on the shared lock. The checker fails a
//! won land whose two versions differ or whose swap is not before
//! `valid_until`. `swapped_at` is read after the statement's own expiry
//! check, so near the boundary the rule can fail an honest land but never
//! pass a late one.
//!
//! `PointerObserved` is the stored pointer read from the database. The
//! checker fails a trace in which it moved with no won land to move it, and
//! every decision must end in a receipt that records the evidence and checks
//! it counted.
//!
//! The same independence rule as the rest of this crate applies: nothing
//! here calls production decision code. The land protocol these rules check
//! is the row protocol in `docs/spec/GitGovernanceLand.tla`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::transitions::TransitionError;
use crate::{ActorLabel, OpaqueId};

mod checks;

pub use checks::{
    CheckContext, CheckRequirement, CheckRun, CheckStatement, CheckStatus, CheckSubject, Checks,
};
use checks::{CheckDecision, CheckReplay};

/// Land-seam schema version. Bump on any backwards-incompatible change.
pub const LAND_SCHEMA_VERSION: u32 = 4;

mod signatures;
pub use signatures::{CommitVerification, RecordedOwner, SignatureDecision, SignatureStatus};

/// The decision for one ref update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandVerdict {
    /// The update may land.
    Allow,
    /// The update is refused.
    Deny,
}

/// A role as the spec ranks it (`Rank` in `docs/spec/GitGovernance.tla`):
/// a channel role, a grant's level, or the floor's ceiling. Declared
/// weakest first, so the derived order is the spec's rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// No role.
    None,
    /// May read.
    Guest,
    /// May push where the rules let a member push.
    Member,
    /// May do anything the rules let an admin do.
    Admin,
}

/// A key's stored role in a channel, as the trace carries it: a ranked
/// role, or `writer`, which may post in the channel but not read it. A
/// writer has no rank, so it can be a channel role only, never a grant level
/// or a ceiling, which stay [`Role`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelRole {
    /// Write-only: it earns no Git authority.
    Writer,
    /// A role in the rank order.
    #[serde(untagged)]
    Ranked(Role),
}

/// The authority inputs a decision read, from the snapshot it decided on.
/// They are the raw inputs, never the role the relay credited, so the
/// checker can compute the credited role itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Authority {
    /// The decision was made before any authority was read (no repo row,
    /// no channel pin, a moved repository, a refusal before the judge
    /// loaded authority). Nothing may be allowed or shown on it.
    Unavailable,
    /// The authority the decision read.
    Read {
        /// The key and, for an agent, its recorded owner are admitted.
        admitted: bool,
        /// The key's own role in the repo's bound channel.
        own_role: ChannelRole,
        /// The recorded owner's role in that channel, or `null` if the key
        /// is not an owned agent. Required on the wire.
        #[serde(deserialize_with = "Option::deserialize")]
        owner_role: Option<ChannelRole>,
        /// The level of the live grant on the route decided, before any
        /// cap; `none` if there is none.
        grant_level: Role,
        /// The floor's ceiling on delegated authority in this repo;
        /// `admin` where it sets none.
        cap: Role,
    },
}

impl Authority {
    /// The role these inputs credit, restated from `CreditedRole` and
    /// `ViaGrant`: nothing unless admitted or to a writer, else the greater of
    /// the own role and the grant capped by the owner's role and the ceiling,
    /// where a writer owner caps the grant to nothing.
    pub fn credited(&self) -> Role {
        match *self {
            Authority::Unavailable => Role::None,
            Authority::Read {
                admitted: false, ..
            } => Role::None,
            // A writer may not read the channel, and no grant lifts that.
            Authority::Read {
                own_role: ChannelRole::Writer,
                ..
            } => Role::None,
            Authority::Read {
                own_role,
                owner_role,
                grant_level,
                cap,
                ..
            } => {
                let rank = |r: ChannelRole| match r {
                    ChannelRole::Writer => Role::None,
                    ChannelRole::Ranked(r) => r,
                };
                let delegated =
                    owner_role.map_or(Role::None, |o| rank(o).min(grant_level).min(cap));
                rank(own_role).max(delegated)
            }
        }
    }

    fn cap(&self) -> Option<Role> {
        match self {
            Authority::Unavailable => None,
            Authority::Read { cap, .. } => Some(*cap),
        }
    }
}

/// What a decision was asked to permit, as the gate's command facts, so
/// the checker recovers the role it needs without the relay's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    /// The decision was made before the command was read. Nothing may be
    /// allowed on it.
    Unavailable,
    /// One ref update of a push (`Cmd` in `buzz-git-gate`).
    Push {
        /// The ref did not exist (`is_create`).
        create: bool,
        /// The update removes the ref (`is_delete`).
        delete: bool,
        /// The new tip descends from the old.
        fast_forward: bool,
        /// The ref is a branch.
        is_branch: bool,
        /// A floor or repository rule in force for the ref requires an
        /// admin push (`Req::AdminPush`).
        admin_push: bool,
    },
    /// A settings land (the default branch, synthetic `HEAD`), which needs
    /// admin even when it changes nothing.
    Settings,
}

impl Command {
    /// The least role the command needs, restated from `baseline` and
    /// `Req::AdminPush`; `None` when nothing may be allowed.
    pub fn needs(&self) -> Option<Role> {
        match *self {
            Command::Unavailable => None,
            Command::Settings => Some(Role::Admin),
            Command::Push {
                create,
                delete,
                fast_forward,
                is_branch,
                admin_push,
            } => {
                let member = create || (!delete && fast_forward && is_branch);
                Some(if member && !admin_push {
                    Role::Member
                } else {
                    Role::Admin
                })
            }
        }
    }
}

/// A read door (`reads::Door`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadDoor {
    /// The repository's refs and objects.
    Fetch,
    /// Its governance state.
    State,
}

/// What a read door did with its decision (`reads::Decision`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadOutcome {
    /// The reader was shown what the door picked.
    Shown,
    /// The reader was shown nothing.
    Refused,
    /// A land moved the repository after the pick; the door picks again.
    Moved,
}

/// Outcome of the pointer compare-and-swap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CasOutcome {
    /// The pointer moved to the new state.
    Won,
    /// Another writer moved the pointer first; nothing was published.
    Lost,
}

/// One action at the land seam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LandAction {
    /// Object-level verification outcomes for one ref's gained commits.
    CommitsVerified {
        /// The push that is being decided.
        push: OpaqueId,
        /// The ref whose gained commits were checked.
        git_ref: String,
        /// One outcome per commit observed by the verifier.
        commits: BTreeMap<OpaqueId, CommitVerification>,
    },
    /// The relay decided one ref update of a push.
    Decide {
        /// Opaque id of the push, shared by every action it causes.
        push: OpaqueId,
        /// Opaque repository label.
        repo: OpaqueId,
        /// The ref being updated.
        git_ref: String,
        /// The tip the update would publish, opaque.
        new_tip: OpaqueId,
        /// The key that pushed.
        actor: ActorLabel,
        /// Version of the authority state the decision's inputs were read
        /// from. Taken from the same snapshot as the inputs, never re-read
        /// at emit time.
        read_version: u64,
        /// The decision.
        verdict: LandVerdict,
        /// The earliest moment, in database milliseconds, at which any
        /// authority the decision relied on lapses with no write (a grant's
        /// expiry), or `null` if none does. Required on the wire: an emitter
        /// that forgets it must not read as "nothing expires".
        #[serde(deserialize_with = "Option::deserialize")]
        valid_until: Option<u64>,
        /// The approvals the decision counted, opaque.
        evidence: BTreeSet<OpaqueId>,
        /// Audit identities of the check results that the decision counted.
        counted_checks: BTreeSet<OpaqueId>,
        /// Inputs to check evaluation, or unavailable for an early refusal.
        checks: Checks,
        /// Signature inputs and gate projection for this ref.
        signatures: SignatureDecision,
        /// The authority inputs the decision read at `read_version`.
        authority: Authority,
        /// What the decision was asked to permit.
        command: Command,
    },
    /// A check statement committed to the evidence log.
    EvidenceAdmitted {
        /// The statement actually admitted.
        statement: CheckStatement,
        /// Authority version returned by the admission's exclusive repo fence.
        repo_version: u64,
    },
    /// A read door decided whether to show a repository.
    Read {
        /// Opaque repository label.
        repo: OpaqueId,
        /// The key reading.
        actor: ActorLabel,
        /// The door.
        door: ReadDoor,
        /// Version of the authority state the decision read, or `null` if it
        /// held no repository row. Required on the wire.
        #[serde(deserialize_with = "Option::deserialize")]
        read_version: Option<u64>,
        /// The authority inputs the decision read.
        authority: Authority,
        /// What the door did.
        outcome: ReadOutcome,
    },
    /// A committed write set the repository's ceiling on delegated
    /// authority. A repository's labels write bumps its `authority_version`,
    /// but a floor write bumps no repository's, so versions alone cannot
    /// show a stale ceiling; this step does. Recorded by whoever made the
    /// write, after it committed.
    CapSet {
        /// Opaque repository label.
        repo: OpaqueId,
        /// The ceiling now in force.
        cap: Role,
    },
    /// The relay attempted to publish a push by swapping the pointer.
    Land {
        /// The push being published.
        push: OpaqueId,
        /// Every ref the swap publishes, with the tip it publishes.
        refs: BTreeMap<String, OpaqueId>,
        /// Version of the authority state in force when the swap took effect.
        cas_version: u64,
        /// Database time, in milliseconds, returned by the pointer swap
        /// statement itself (`RETURNING clock_timestamp()`). It is read
        /// after the statement's own expiry check, so a land judged against
        /// it can be refused wrongly near an expiry but never accepted
        /// wrongly.
        swapped_at: u64,
        /// Whether the swap took effect.
        cas: CasOutcome,
    },
    /// What the repository's pointer names, read from storage rather than
    /// reported by the process that moved it. A pointer that moved with no
    /// won land in between was moved by something the seam never saw, such
    /// as a swap that completed after its sender died.
    PointerObserved {
        /// Opaque repository label.
        repo: OpaqueId,
        /// Every ref the pointer names, with its tip.
        refs: BTreeMap<String, OpaqueId>,
    },
    /// The durable record of one decision.
    Receipt {
        /// The push the decision belongs to.
        push: OpaqueId,
        /// The ref the decision was about.
        git_ref: String,
        /// The verdict recorded; must equal the decision's.
        verdict: LandVerdict,
        /// The approvals recorded; must equal the ones the decision counted.
        evidence: BTreeSet<OpaqueId>,
        /// The check results recorded; must equal the ones it relied on.
        checks: BTreeSet<OpaqueId>,
        /// Verified signer labels before recorded ownership resolution.
        signers: BTreeSet<ActorLabel>,
        /// Whether the evaluated walk and object reads were complete.
        signatures_complete: bool,
    },
    /// The seam exited without recording anything. Emitted by [`LandGuard`].
    ImplBug {
        /// The seam that exited silently.
        seam: String,
    },
}

impl LandAction {
    /// A short stable name for the action kind.
    pub fn kind(&self) -> &'static str {
        match self {
            LandAction::CommitsVerified { .. } => "commits_verified",
            LandAction::Decide { .. } => "decide",
            LandAction::EvidenceAdmitted { .. } => "evidence_admitted",
            LandAction::Read { .. } => "read",
            LandAction::CapSet { .. } => "cap_set",
            LandAction::Land { .. } => "land",
            LandAction::Receipt { .. } => "receipt",
            LandAction::PointerObserved { .. } => "pointer_observed",
            LandAction::ImplBug { .. } => "impl_bug",
        }
    }
}

/// One step in a land-seam trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandStep {
    /// Schema version; must equal [`LAND_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The action at the seam.
    pub action: LandAction,
}

impl LandStep {
    /// A step at the current schema version.
    pub fn new(action: LandAction) -> Self {
        Self {
            schema_version: LAND_SCHEMA_VERSION,
            action,
        }
    }
}

/// The emit trait the relay calls at the land seam.
pub trait LandTracer: Send + Sync {
    /// Record one step.
    fn record(&self, step: LandStep);

    /// Whether recorded steps are observed. Callers may skip building emit
    /// inputs when this is false, never skip an emit when it is true.
    fn enabled(&self) -> bool {
        true
    }
}

/// The production tracer: records nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopLandTracer;

impl LandTracer for NoopLandTracer {
    fn record(&self, _step: LandStep) {}

    fn enabled(&self) -> bool {
        false
    }
}

/// Coverage guard for one entry into the land seam.
///
/// Arm it where the seam is entered and pass the returned tracer down the
/// request path. If the request records nothing before the guard drops, the
/// guard records [`LandAction::ImplBug`], which the checker fails.
pub struct LandGuard {
    inner: Arc<dyn LandTracer>,
    count: Arc<AtomicUsize>,
    seam: &'static str,
}

struct CountingLandTracer {
    inner: Arc<dyn LandTracer>,
    count: Arc<AtomicUsize>,
}

impl LandTracer for CountingLandTracer {
    fn record(&self, step: LandStep) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.inner.record(step);
    }

    // Delegate: whether steps are observed belongs to the tracer underneath.
    fn enabled(&self) -> bool {
        self.inner.enabled()
    }
}

impl LandGuard {
    /// Arm a guard for `seam`. Returns the guard and the counting tracer the
    /// request must record through.
    pub fn arm(tracer: Arc<dyn LandTracer>, seam: &'static str) -> (Self, Arc<dyn LandTracer>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counting: Arc<dyn LandTracer> = Arc::new(CountingLandTracer {
            inner: tracer.clone(),
            count: count.clone(),
        });
        let guard = Self {
            inner: tracer,
            count,
            seam,
        };
        (guard, counting)
    }
}

impl Drop for LandGuard {
    fn drop(&mut self) {
        if self.count.load(Ordering::Relaxed) == 0 {
            self.inner.record(LandStep::new(LandAction::ImplBug {
                seam: self.seam.to_string(),
            }));
        }
    }
}

/// Check a land-seam trace.
///
/// `required` names action kinds the scenario must contain; a missing one is
/// a coverage breach, so a seam that was never armed cannot pass silently.
pub fn check_land_trace(trace: &[LandStep], required: &[&str]) -> Result<(), TransitionError> {
    if trace.is_empty() {
        return Err(breach("empty land trace"));
    }
    // (push, ref) -> the decision seen for it.
    let mut decided: BTreeMap<(&OpaqueId, &str), Decided<'_>> = BTreeMap::new();
    // (push, ref) -> recorded verdict.
    let mut receipts: BTreeMap<(&OpaqueId, &str), LandVerdict> = BTreeMap::new();
    let mut verification = BTreeMap::new();
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    // push -> repo, from its decisions.
    let mut repo_of: BTreeMap<&OpaqueId, &OpaqueId> = BTreeMap::new();
    // repo -> what its pointer must name, once observed.
    let mut pointer: BTreeMap<&OpaqueId, BTreeMap<String, OpaqueId>> = BTreeMap::new();
    // repo -> the ceiling the last committed cap write set.
    let mut caps: BTreeMap<&OpaqueId, Role> = BTreeMap::new();

    let mut check_replay = CheckReplay::default();
    let mut check_decisions = Vec::new();

    for (i, step) in trace.iter().enumerate() {
        if step.schema_version != LAND_SCHEMA_VERSION {
            return Err(illegal(
                i,
                format!(
                    "schema version {} is not {LAND_SCHEMA_VERSION}",
                    step.schema_version
                ),
            ));
        }
        seen.insert(step.action.kind());
        match &step.action {
            LandAction::CommitsVerified {
                push,
                git_ref,
                commits,
            } => {
                let key = (push, git_ref.as_str());
                if decided.contains_key(&key) || verification.insert(key, commits).is_some() {
                    return Err(illegal(
                        i,
                        format!("unexpected commit verification for {git_ref}"),
                    ));
                }
            }
            LandAction::Decide {
                push,
                repo,
                git_ref,
                new_tip,
                read_version,
                verdict,
                valid_until,
                evidence,
                counted_checks,
                checks,
                signatures,
                authority,
                command,
                ..
            } => {
                honours_cap(i, &caps, repo, authority)?;
                if *verdict == LandVerdict::Allow
                    && command
                        .needs()
                        .is_none_or(|need| authority.credited() < need)
                {
                    return Err(illegal(
                        i,
                        format!(
                            "{git_ref} allowed on authority crediting {:?}; {command:?} needs {:?}",
                            authority.credited(),
                            command.needs()
                        ),
                    ));
                }
                if let Checks::Read {
                    community,
                    base,
                    requirements,
                    statements,
                } = checks
                {
                    for statement in statements {
                        check_replay.observe(i, statement)?;
                    }
                    let decision = CheckDecision {
                        repo,
                        git_ref,
                        new_tip,
                        read_version: *read_version,
                        community,
                        base,
                        requirements,
                        statements,
                    };
                    decision.verify(i, *verdict, counted_checks)?;
                    check_decisions.push((i, decision));
                } else if *verdict == LandVerdict::Allow || !counted_checks.is_empty() {
                    return Err(illegal(
                        i,
                        format!("{git_ref} has unavailable check inputs"),
                    ));
                }
                if *repo_of.entry(push).or_insert(repo) != repo {
                    return Err(illegal(
                        i,
                        format!("push decided for two repos at {git_ref}"),
                    ));
                }
                let key = (push, git_ref.as_str());
                if decided.contains_key(&key) {
                    return Err(illegal(i, format!("{git_ref} decided twice in one push")));
                }
                let signature_receipt = signatures.check(
                    i,
                    git_ref,
                    *verdict,
                    evidence,
                    counted_checks,
                    verification.remove(&key),
                )?;
                let d = Decided {
                    tip: new_tip,
                    read_version: *read_version,
                    valid_until: *valid_until,
                    verdict: *verdict,
                    evidence,
                    checks: counted_checks,
                    signature_receipt,
                };
                decided.insert(key, d);
            }
            LandAction::EvidenceAdmitted {
                statement,
                repo_version,
            } => check_replay.admit(i, *repo_version, statement)?,
            LandAction::Land {
                push,
                refs,
                cas_version,
                swapped_at,
                cas,
            } => {
                if *cas == CasOutcome::Lost {
                    continue;
                }
                if refs.is_empty() {
                    return Err(illegal(i, "won land publishes no ref".into()));
                }
                for (git_ref, tip) in refs {
                    let Some(d) = decided.get(&(push, git_ref.as_str())) else {
                        return Err(illegal(i, format!("{git_ref} landed without a decision")));
                    };
                    if d.verdict != LandVerdict::Allow {
                        return Err(illegal(i, format!("{git_ref} landed after a deny")));
                    }
                    if d.tip != tip {
                        return Err(illegal(
                            i,
                            format!("{git_ref} landed a tip it did not decide"),
                        ));
                    }
                    if d.read_version != *cas_version {
                        return Err(TransitionError::StateMismatch {
                            step_index: i,
                            detail: format!(
                                "{git_ref} decided at authority version {} \
                                 but landed at {cas_version}",
                                d.read_version
                            ),
                        });
                    }
                    if let Some(until) = d.valid_until {
                        if *swapped_at >= until {
                            return Err(TransitionError::StateMismatch {
                                step_index: i,
                                detail: format!(
                                    "{git_ref} landed at {swapped_at} on authority that \
                                     lapsed at {until}"
                                ),
                            });
                        }
                    }
                }
                if let Some(state) = repo_of.get(push).and_then(|r| pointer.get_mut(r)) {
                    state.extend(refs.iter().map(|(r, t)| (r.clone(), t.clone())));
                }
            }
            LandAction::PointerObserved { repo, refs } => match pointer.get(repo) {
                None => {
                    pointer.insert(repo, refs.clone());
                }
                Some(expected) if expected != refs => {
                    return Err(TransitionError::StateMismatch {
                        step_index: i,
                        detail: "the pointer moved with no won land to move it".into(),
                    });
                }
                Some(_) => {}
            },
            LandAction::Receipt {
                push,
                git_ref,
                verdict,
                evidence,
                checks,
                signers,
                signatures_complete,
            } => {
                let Some(d) = decided.get(&(push, git_ref.as_str())) else {
                    return Err(illegal(
                        i,
                        format!("receipt for {git_ref} with no decision"),
                    ));
                };
                if d.verdict != *verdict {
                    return Err(illegal(
                        i,
                        format!("receipt for {git_ref} records the wrong verdict"),
                    ));
                }
                if d.evidence != evidence {
                    return Err(illegal(
                        i,
                        format!("receipt for {git_ref} does not record the approvals counted"),
                    ));
                }
                if d.checks != checks {
                    return Err(illegal(
                        i,
                        format!("receipt for {git_ref} does not record the checks relied on"),
                    ));
                }
                if d.signature_receipt.signers != *signers
                    || d.signature_receipt.complete != *signatures_complete
                {
                    return Err(illegal(
                        i,
                        format!("receipt for {git_ref} records the wrong signature facts"),
                    ));
                }
                if receipts
                    .insert((push, git_ref.as_str()), *verdict)
                    .is_some()
                {
                    return Err(illegal(i, format!("{git_ref} has two receipts")));
                }
            }
            LandAction::Read {
                repo,
                read_version,
                authority,
                outcome,
                ..
            } => {
                honours_cap(i, &caps, repo, authority)?;
                let may_read = authority.credited() >= Role::Guest;
                match outcome {
                    ReadOutcome::Shown if !may_read || read_version.is_none() => {
                        return Err(illegal(
                            i,
                            format!(
                                "read shown on authority crediting {:?} at version {read_version:?}",
                                authority.credited()
                            ),
                        ));
                    }
                    ReadOutcome::Refused
                        if may_read && matches!(authority, Authority::Read { .. }) =>
                    {
                        return Err(TransitionError::StateMismatch {
                            step_index: i,
                            detail: format!(
                                "read refused on authority crediting {:?}",
                                authority.credited()
                            ),
                        });
                    }
                    _ => {}
                }
            }
            LandAction::CapSet { repo, cap } => {
                caps.insert(repo, *cap);
            }
            LandAction::ImplBug { seam } => {
                return Err(breach(&format!("{seam} exited without recording a step")));
            }
        }
    }

    if let Some((_, git_ref)) = verification.keys().next() {
        return Err(breach(&format!(
            "commit verification for {git_ref} has no decision"
        )));
    }
    // Post-commit emitters can flush out of order. Compare fenced versions
    // once every admission in the trace is known.
    for (i, decision) in check_decisions {
        check_replay.verify_visible_admissions(i, &decision)?;
    }

    if let Some(((_, git_ref), _)) = decided.iter().find(|(k, _)| !receipts.contains_key(*k)) {
        return Err(breach(&format!("decision for {git_ref} has no receipt")));
    }
    if let Some(missing) = required.iter().find(|k| !seen.contains(**k)) {
        return Err(breach(&format!("required action {missing} never appeared")));
    }
    Ok(())
}

/// A decision after a cap write must have read the ceiling that write set.
fn honours_cap(
    i: usize,
    caps: &BTreeMap<&OpaqueId, Role>,
    repo: &OpaqueId,
    authority: &Authority,
) -> Result<(), TransitionError> {
    match (caps.get(repo), authority.cap()) {
        (Some(set), Some(read)) if *set != read => Err(TransitionError::StateMismatch {
            step_index: i,
            detail: format!("decided on cap {read:?} after a write set it to {set:?}"),
        }),
        _ => Ok(()),
    }
}

struct Decided<'a> {
    tip: &'a OpaqueId,
    read_version: u64,
    valid_until: Option<u64>,
    verdict: LandVerdict,
    evidence: &'a BTreeSet<OpaqueId>,
    checks: &'a BTreeSet<OpaqueId>,
    signature_receipt: signatures::SignatureReceipt,
}

fn illegal(step_index: usize, detail: String) -> TransitionError {
    TransitionError::IllegalTransition { step_index, detail }
}

fn breach(detail: &str) -> TransitionError {
    TransitionError::CoverageBreach {
        detail: detail.to_string(),
    }
}

#[cfg(test)]
mod tests;
