//! Runtime trace schema and independent replay checker for repository
//! discussion audience (`docs/spec/GitDiscussionAudience.tla`).
//!
//! Every stored event is in one of three states: resolved to a repository,
//! unresolved (withheld), or confirmed not repository-scoped. The relay
//! stamps that state at ingest and checks the repository's audience at every
//! delivery: live fanout, history, search and counts.
//!
//! The checker does not believe the relay's verdict, nor the inputs it says
//! it read. It builds its own state from facts emitted where that state is
//! written (`stamp`, `bind`, `member`, `grant`, `evict`) and, at every
//! `deliver`, compares the inputs the decision read with that state and
//! recomputes the verdict. A relay that counts a Git grant as membership
//! reports `member: true` for a reader the checker knows is not a member,
//! and fails. Inputs the checker has no write-site fact for are listed in
//! `LIMITS.md`.
//!
//! The same independence rule as the rest of this crate applies: nothing
//! here calls production code.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::transitions::TransitionError;
use crate::{ActorLabel, ChannelLabel, OpaqueId};

/// Discussion-seam schema version. Bump on any backwards-incompatible change.
pub const DISCUSSION_SCHEMA_VERSION: u32 = 1;

/// The repository state of one stored event (spec `coord[e]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Coord {
    /// Part of this repository's metadata or discussion.
    Resolved {
        /// Opaque repository coordinate.
        repo: OpaqueId,
    },
    /// Not yet resolvable, or ambiguous. Withheld from everyone.
    Unresolved,
    /// Confirmed not repository-scoped.
    NotRepo,
}

/// When a stamp was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// In the ingest transaction.
    Ingest,
    /// An unresolved row written back once it resolved.
    Restamp,
}

/// Where a step came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Emitted by the traced relay.
    Relay,
    /// State that existed before the traced relay started (an old relay
    /// wrote it), supplied by the scenario. Only before any relay step.
    Fixture,
}

/// The delivery path a decision belongs to (spec `Deliver`'s `path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPath {
    /// Live fanout to an open subscription.
    Live,
    /// Stored-event reads (REQ history, HTTP `/query`).
    History,
    /// Full-text search.
    Search,
    /// COUNT (WebSocket and HTTP `/count`); delivered means counted.
    Count,
}

/// Whether one candidate reached the reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverVerdict {
    /// Sent, or counted.
    Delivered,
    /// Not sent and not counted.
    Withheld,
}

/// One channel the decision required the reader to be in the audience of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Required {
    /// The bound channel; `null` for a binding to a missing or deleted
    /// channel, which no one is in the audience of.
    #[serde(deserialize_with = "Option::deserialize")]
    pub channel: Option<ChannelLabel>,
    /// Whether the decision read the channel as private.
    pub private: bool,
    /// Whether the decision read the reader as a current member.
    pub member: bool,
    /// Whether the reader's credential scope admits the channel.
    pub in_scope: bool,
}

/// One action at the discussion seam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DiscussionAction {
    /// A row an old relay stored with no stamp. Fixture only. A reader
    /// classifies it from its signed tags: through its root when it has one,
    /// otherwise from its own tags.
    Legacy {
        /// Opaque event id.
        event: OpaqueId,
        /// The signed root or parent it links to, if any.
        #[serde(deserialize_with = "Option::deserialize")]
        root: Option<OpaqueId>,
        /// What its own tags name when it has no root, as the scenario
        /// wrote them.
        own: Coord,
    },
    /// The relay wrote an event's repository state.
    Stamp {
        /// Opaque event id.
        event: OpaqueId,
        /// The state written, from the write's own `RETURNING`.
        coord: Coord,
        /// Ingest or restamp.
        phase: Phase,
        /// The signed root or parent the classifier followed, if any.
        #[serde(deserialize_with = "Option::deserialize")]
        root: Option<OpaqueId>,
    },
    /// A repository's current channel binding, as written.
    Bind {
        /// Opaque repository coordinate.
        repo: OpaqueId,
        /// Bound channel; `null` if it is missing or deleted.
        #[serde(deserialize_with = "Option::deserialize")]
        channel: Option<ChannelLabel>,
    },
    /// A channel's visibility, as written.
    Visibility {
        /// The channel.
        channel: ChannelLabel,
        /// Whether it is private.
        private: bool,
    },
    /// A channel membership was written.
    Member {
        /// The member.
        reader: ActorLabel,
        /// The channel.
        channel: ChannelLabel,
        /// Added (`true`) or removed (`false`).
        present: bool,
    },
    /// A Git-only grant was written. Never an audience input.
    Grant {
        /// The grantee.
        reader: ActorLabel,
        /// The repository.
        repo: OpaqueId,
    },
    /// A reader lost membership of a channel (removal, or the channel went
    /// private). Applies to every connection the reader holds.
    Evict {
        /// The reader.
        reader: ActorLabel,
        /// The channel.
        channel: ChannelLabel,
    },
    /// One candidate of one decision, delivered or withheld.
    Deliver {
        /// The decision this candidate belongs to.
        pass: OpaqueId,
        /// Opaque event id.
        event: OpaqueId,
        /// Opaque connection id.
        conn: OpaqueId,
        /// The reader.
        reader: ActorLabel,
        /// The repository state the decision read.
        coord: Coord,
        /// The channels the decision required, with what it read of each.
        required: Vec<Required>,
        /// The outcome.
        verdict: DeliverVerdict,
    },
    /// Closes one decision.
    Pass {
        /// The decision.
        pass: OpaqueId,
        /// Its delivery path.
        path: DeliveryPath,
        /// The entry point (`fanout`, `req_history`, `http_query`, ...).
        seam: String,
        /// How many candidates the decision judged; one `deliver` each.
        candidates: u32,
    },
    /// The seam exited without recording anything. Emitted by
    /// [`DiscussionGuard`].
    ImplBug {
        /// The seam that exited silently.
        seam: String,
    },
}

impl DiscussionAction {
    /// A short stable name for the action kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Legacy { .. } => "legacy",
            Self::Stamp { .. } => "stamp",
            Self::Bind { .. } => "bind",
            Self::Visibility { .. } => "visibility",
            Self::Member { .. } => "member",
            Self::Grant { .. } => "grant",
            Self::Evict { .. } => "evict",
            Self::Deliver { .. } => "deliver",
            Self::Pass { .. } => "pass",
            Self::ImplBug { .. } => "impl_bug",
        }
    }
}

/// One step in a discussion-seam trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscussionStep {
    /// Schema version; must equal [`DISCUSSION_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Relay or fixture. Required on the wire, so a relay step can't be
    /// mistaken for setup.
    pub origin: Origin,
    /// The action at the seam.
    pub action: DiscussionAction,
}

impl DiscussionStep {
    /// A relay step at the current schema version.
    pub fn new(action: DiscussionAction) -> Self {
        Self {
            schema_version: DISCUSSION_SCHEMA_VERSION,
            origin: Origin::Relay,
            action,
        }
    }

    /// A fixture step at the current schema version.
    pub fn fixture(action: DiscussionAction) -> Self {
        Self {
            origin: Origin::Fixture,
            ..Self::new(action)
        }
    }
}

/// The emit trait the relay calls at the discussion seam.
pub trait DiscussionTracer: Send + Sync {
    /// Record one step.
    fn record(&self, step: DiscussionStep);

    /// Whether recorded steps are observed. Callers may skip building emit
    /// inputs when this is false, never skip an emit when it is true.
    fn enabled(&self) -> bool {
        true
    }
}

/// The production tracer: records nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDiscussionTracer;

impl DiscussionTracer for NoopDiscussionTracer {
    fn record(&self, _step: DiscussionStep) {}

    fn enabled(&self) -> bool {
        false
    }
}

/// Coverage guard for one entry into the discussion seam. If the request
/// records nothing before the guard drops, the guard records
/// [`DiscussionAction::ImplBug`], which the checker fails.
pub struct DiscussionGuard {
    inner: Arc<dyn DiscussionTracer>,
    count: Arc<AtomicUsize>,
    seam: &'static str,
}

struct Counting {
    inner: Arc<dyn DiscussionTracer>,
    count: Arc<AtomicUsize>,
}

impl DiscussionTracer for Counting {
    fn record(&self, step: DiscussionStep) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.inner.record(step);
    }

    fn enabled(&self) -> bool {
        self.inner.enabled()
    }
}

impl DiscussionGuard {
    /// Arm a guard for `seam`. Returns the guard and the counting tracer the
    /// request must record through.
    pub fn arm(
        tracer: Arc<dyn DiscussionTracer>,
        seam: &'static str,
    ) -> (Self, Arc<dyn DiscussionTracer>) {
        let count = Arc::new(AtomicUsize::new(0));
        let counting: Arc<dyn DiscussionTracer> = Arc::new(Counting {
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

impl Drop for DiscussionGuard {
    fn drop(&mut self) {
        if self.count.load(Ordering::Relaxed) == 0 {
            self.inner
                .record(DiscussionStep::new(DiscussionAction::ImplBug {
                    seam: self.seam.to_string(),
                }));
        }
    }
}

/// What a scenario must contain, so a seam that was never armed cannot pass
/// silently.
#[derive(Debug, Clone, Copy, Default)]
pub struct Coverage<'a> {
    /// Action kinds ([`DiscussionAction::kind`]) that must appear.
    pub kinds: &'a [&'a str],
    /// `Pass` seams that must appear.
    pub seams: &'a [&'a str],
}

#[derive(Default)]
struct Model<'a> {
    stamps: BTreeMap<&'a OpaqueId, (&'a Coord, Option<&'a OpaqueId>)>,
    legacy: BTreeMap<&'a OpaqueId, (Option<&'a OpaqueId>, &'a Coord)>,
    binding: BTreeMap<&'a OpaqueId, Option<&'a ChannelLabel>>,
    private: BTreeMap<&'a ChannelLabel, bool>,
    members: BTreeSet<(&'a ActorLabel, &'a ChannelLabel)>,
    grants: BTreeSet<(&'a ActorLabel, &'a OpaqueId)>,
    evicted: BTreeSet<(&'a ActorLabel, &'a ChannelLabel)>,
}

/// How the checker resolves an event from what it knows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Derived {
    /// The event is not stored.
    Absent,
    /// The checker derives exactly this state.
    Is(Coord),
    /// A reply to a non-repository root: its repository depends on tags the
    /// trace does not carry, so the decision's reading is accepted, then
    /// judged like any other.
    Open,
}

impl<'a> Model<'a> {
    // The spec's resolution. A stamp other than unresolved is final. An
    // unresolved event with a root follows its root: it waits while the
    // root is absent or unresolved, and takes the root's repository once
    // the root resolves. A legacy row without a root has what its own tags
    // say. A chain longer than the relay's node budget stays unresolved.
    // `depth` counts links from the candidate, so it is node `depth + 1`.
    fn derive(&self, event: &OpaqueId, depth: usize) -> Derived {
        let (coord, root, own) = match (self.stamps.get(event), self.legacy.get(event)) {
            (Some((coord, root)), _) => (*coord, *root, None),
            (None, Some((root, own))) => (&Coord::Unresolved, *root, Some(*own)),
            (None, None) => return Derived::Absent,
        };
        if *coord != Coord::Unresolved {
            return Derived::Is(coord.clone());
        }
        let Some(root) = root else {
            return Derived::Is(own.unwrap_or(&Coord::Unresolved).clone());
        };
        if depth + 1 == MAX_ANCESTRY_NODES {
            return Derived::Is(Coord::Unresolved);
        }
        match self.derive(root, depth + 1) {
            Derived::Absent | Derived::Is(Coord::Unresolved) => Derived::Is(Coord::Unresolved),
            Derived::Is(resolved @ Coord::Resolved { .. }) => Derived::Is(resolved),
            Derived::Is(Coord::NotRepo) | Derived::Open => Derived::Open,
        }
    }
}

// The relay's ancestry budget, restated for a single-root chain: 128
// distinct events including the candidate. A reply whose root would be the
// 129th stays unresolved.
const MAX_ANCESTRY_NODES: usize = 128;

/// Check a discussion-seam trace.
pub fn check_discussion_trace(
    trace: &[DiscussionStep],
    coverage: Coverage<'_>,
) -> Result<(), TransitionError> {
    if trace.is_empty() {
        return Err(breach("empty discussion trace"));
    }
    let mut m = Model::default();
    let mut relay_seen = false;
    let mut open: BTreeMap<&OpaqueId, u32> = BTreeMap::new();
    let mut closed: BTreeSet<&OpaqueId> = BTreeSet::new();
    let mut kinds: BTreeSet<&str> = BTreeSet::new();
    let mut seams: BTreeSet<&str> = BTreeSet::new();

    for (i, step) in trace.iter().enumerate() {
        if step.schema_version != DISCUSSION_SCHEMA_VERSION {
            return Err(illegal(
                i,
                format!("schema version {}", step.schema_version),
            ));
        }
        match step.origin {
            Origin::Relay => relay_seen = true,
            Origin::Fixture if relay_seen => {
                return Err(illegal(i, "fixture step after a relay step".into()))
            }
            Origin::Fixture => {}
        }
        let fixture_only = matches!(step.action, DiscussionAction::Legacy { .. });
        let fixture_allowed = matches!(
            step.action,
            DiscussionAction::Legacy { .. }
                | DiscussionAction::Bind { .. }
                | DiscussionAction::Visibility { .. }
                | DiscussionAction::Member { .. }
                | DiscussionAction::Grant { .. }
        );
        if (fixture_only && step.origin == Origin::Relay)
            || (!fixture_allowed && step.origin == Origin::Fixture)
        {
            return Err(illegal(
                i,
                format!("{} cannot come from {:?}", step.action.kind(), step.origin),
            ));
        }
        kinds.insert(step.action.kind());
        match &step.action {
            DiscussionAction::Legacy { event, root, own } => {
                if m.legacy.insert(event, (root.as_ref(), own)).is_some() {
                    return Err(illegal(i, "legacy row listed twice".into()));
                }
            }
            DiscussionAction::Stamp {
                event,
                coord,
                phase,
                root,
            } => stamp(&mut m, i, event, coord, *phase, root.as_ref())?,
            DiscussionAction::Bind { repo, channel } => {
                m.binding.insert(repo, channel.as_ref());
            }
            DiscussionAction::Visibility { channel, private } => {
                m.private.insert(channel, *private);
            }
            DiscussionAction::Member {
                reader,
                channel,
                present,
            } => {
                if *present {
                    m.members.insert((reader, channel));
                    m.evicted.remove(&(reader, channel));
                } else {
                    m.members.remove(&(reader, channel));
                }
            }
            DiscussionAction::Grant { reader, repo } => {
                m.grants.insert((reader, repo));
            }
            DiscussionAction::Evict { reader, channel } => {
                m.evicted.insert((reader, channel));
            }
            DiscussionAction::Deliver {
                pass,
                event,
                reader,
                coord,
                required,
                verdict,
                ..
            } => {
                if closed.contains(pass) {
                    return Err(illegal(i, "deliver after its pass closed".into()));
                }
                *open.entry(pass).or_default() += 1;
                deliver(&m, i, event, reader, coord, required, *verdict)?;
            }
            DiscussionAction::Pass {
                pass,
                seam,
                candidates,
                ..
            } => {
                let judged = open.remove(pass).unwrap_or(0);
                if judged != *candidates || !closed.insert(pass) {
                    return Err(breach(&format!(
                        "{seam} judged {candidates} candidates but traced {judged}"
                    )));
                }
                seams.insert(seam);
            }
            DiscussionAction::ImplBug { seam } => {
                return Err(breach(&format!("{seam} exited without recording a step")));
            }
        }
    }
    if !open.is_empty() {
        return Err(breach("a decision traced candidates and never closed"));
    }
    if let Some(k) = coverage.kinds.iter().find(|k| !kinds.contains(**k)) {
        return Err(breach(&format!("required action {k} never appeared")));
    }
    if let Some(s) = coverage.seams.iter().find(|s| !seams.contains(**s)) {
        return Err(breach(&format!("required seam {s} never appeared")));
    }
    Ok(())
}

fn stamp<'a>(
    m: &mut Model<'a>,
    i: usize,
    event: &'a OpaqueId,
    coord: &'a Coord,
    phase: Phase,
    root: Option<&'a OpaqueId>,
) -> Result<(), TransitionError> {
    let prior = m.stamps.get(event).map(|(c, _)| *c);
    match (phase, prior) {
        (Phase::Ingest, Some(_)) => return Err(illegal(i, "event stamped twice at ingest".into())),
        (Phase::Ingest, None) if m.legacy.contains_key(event) => {
            return Err(illegal(i, "legacy row stamped as a new ingest".into()))
        }
        (Phase::Restamp, None) if !m.legacy.contains_key(event) => {
            return Err(illegal(i, "restamp of an event never stored".into()))
        }
        (Phase::Restamp, Some(c)) if !matches!(c, Coord::Unresolved) => {
            return Err(illegal(i, "a resolved or not-repo stamp changed".into()))
        }
        _ => {}
    }
    // ReplyWaitsForRoot: a reply follows its root, never its own tags.
    if let (Some(root), Coord::Resolved { .. } | Coord::NotRepo) = (root, coord) {
        match m.derive(root, 1) {
            Derived::Absent | Derived::Is(Coord::Unresolved) => {
                return Err(illegal(
                    i,
                    "ReplyWaitsForRoot: reply resolved before its root".into(),
                ))
            }
            Derived::Is(ref root_coord @ Coord::Resolved { .. }) if root_coord != coord => {
                return Err(illegal(
                    i,
                    "ReplyWaitsForRoot: reply resolved away from its root's repo".into(),
                ))
            }
            _ => {}
        }
    }
    m.stamps.insert(event, (coord, root));
    Ok(())
}

fn deliver<'a>(
    m: &Model<'a>,
    i: usize,
    event: &'a OpaqueId,
    reader: &'a ActorLabel,
    coord: &Coord,
    required: &[Required],
    verdict: DeliverVerdict,
) -> Result<(), TransitionError> {
    match m.derive(event, 0) {
        Derived::Absent => {
            return Err(breach(&format!(
                "deliver of {} with no stamp or legacy row",
                event.0
            )))
        }
        Derived::Is(expected) if expected != *coord => {
            return Err(mismatch(
                i,
                format!("decision read {coord:?}, the event is {expected:?}"),
            ))
        }
        _ => {}
    }
    let repo = match coord {
        Coord::Resolved { repo } => Some(repo),
        _ => None,
    };
    // The channels the repository's audience requires, by the checker's state:
    // a deleted binding, or a private channel.
    let needed: Vec<Option<&ChannelLabel>> = repo
        .and_then(|r| m.binding.get(r).copied())
        .into_iter()
        .filter(|ch| ch.is_none_or(|ch| m.private.get(ch).copied().unwrap_or(false)))
        .collect();
    for ch in &needed {
        if !required.iter().any(|r| r.channel.as_ref() == *ch) {
            return Err(mismatch(
                i,
                "decision did not require the bound channel".into(),
            ));
        }
    }
    for r in required {
        let Some(ch) = &r.channel else { continue };
        match m.private.get(ch) {
            None => return Err(breach("required channel has no traced visibility")),
            Some(p) if *p != r.private => {
                return Err(mismatch(
                    i,
                    "decision read the wrong channel visibility".into(),
                ))
            }
            _ => {}
        }
        let member = m.members.contains(&(reader, ch));
        if member != r.member {
            let granted = repo.is_some_and(|repo| m.grants.contains(&(reader, repo)));
            let detail = if granted && r.member {
                "GitGrantGivesNoAudience: a Git grantee was read as a member".to_string()
            } else {
                format!(
                    "decision read membership {}, the reader's is {member}",
                    r.member
                )
            };
            return Err(mismatch(i, detail));
        }
    }
    if verdict == DeliverVerdict::Withheld {
        return Ok(());
    }
    let Some(repo) = repo else {
        return match coord {
            Coord::Unresolved => Err(illegal(
                i,
                "NeverDeliversUnresolved: an unresolved event was delivered".into(),
            )),
            _ => Ok(()),
        };
    };
    if let Some(Some(ch)) = m.binding.get(repo) {
        if m.private.get(ch) == Some(&true) && m.evicted.contains(&(reader, *ch)) {
            return Err(illegal(
                i,
                "NothingAfterEvict: delivered after the reader was evicted".into(),
            ));
        }
    }
    if let Some(r) = required
        .iter()
        .find(|r| r.channel.is_none() || (r.private && !r.member) || !r.in_scope)
    {
        return Err(illegal(
            i,
            format!("DeliversOnlyToAudience: delivered to a reader outside the audience ({r:?})"),
        ));
    }
    Ok(())
}

fn illegal(step_index: usize, detail: String) -> TransitionError {
    TransitionError::IllegalTransition { step_index, detail }
}

fn mismatch(step_index: usize, detail: String) -> TransitionError {
    TransitionError::StateMismatch { step_index, detail }
}

fn breach(detail: &str) -> TransitionError {
    TransitionError::CoverageBreach {
        detail: detail.to_string(),
    }
}
