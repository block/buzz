//! Runtime trace schema and independent replay checker for NIP-FI key
//! allowlists (`docs/spec/NipFi.tla`).
//!
//! A community lists ordinary Nostr keys. A listed key signs in for itself
//! as a Client; an agent signs in as an Agent with a NIP-OA tag from a
//! listed owner. Either way the *principal* is the listed key, and both
//! admissions consult the same list. The relay decides at admission, at
//! every live use, at enqueue of deferred work and at its execution.
//!
//! Each trace action is one of those decisions, or a change to what is
//! trusted. The checker keeps its own trust state, built only from
//! allowed [`FiAction::Enable`], [`FiAction::Disable`],
//! [`FiAction::Grant`] and [`FiAction::Remove`] steps, and judges every
//! allow against it, never against what the deciding process believed.
//! That is what makes a stale pod visible: a pod still serving a removed
//! key emits an allow the checker's current state forbids.
//!
//! The seven invariants visible in the trace (`StateAvailable` requires a relay test):
//!
//! | Invariant | Rule |
//! |-----------|------|
//! | `AuthoritySeparated` | operator switches, community owners/admins edit once per signed command while enabled |
//! | `SelfTrusted` | an allowed Client admission's signer is listed and has no recorded owner |
//! | `DelegationTrusted` | an allowed Agent admission's owner is listed, its OA verified and owner ≠ agent and consistent with any recorded owner |
//! | `CommunityBound` | an allowed admission's signed audience is the bound community, which is configured |
//! | `MembershipIndependent` | an allowed use or execution had access; listing never grants it |
//! | `LiveTrustCurrent` | an allowed live use or enqueue is fresh, currently trusted and unfenced |
//! | `DeferredTrustCurrent` | an allowed execution is currently trusted and unfenced; freshness is not required |
//!
//! [`FiAction::Verified`] is an intermediate observation: the event's own
//! checks passed. It decides nothing. Every verified session must reach a
//! terminal [`FiAction::Admit`] in the same community, so a trace holding
//! only verifier success is a coverage breach, and a use of such a session
//! is a use of a session never admitted.
//!
//! Trust has two independent sources. The relay operator only switches a
//! community's allowlist on or off ([`FiAction::Enable`],
//! [`FiAction::Disable`]); the community alone adds and removes keys
//! ([`FiAction::Grant`], [`FiAction::Remove`]) while it is on. An allowed
//! decision needs both: enabled, and the principal listed. An allowed list
//! edit needs the editor to be the community's owner or admin and the
//! allowlist to be on, and consumes its signed command once; an allowed
//! switch needs deployment operator authentication (`AuthoritySeparated`); operator status confers no
//! role, so operator-configured keys fail replay. Refused edits change
//! nothing and, like every denial, are covered by scenario [`Expect`]s.
//!
//! A removal fences every admission of that principal in that community
//! made before it; disabling fences every admission in the community. A
//! later regrant or re-enable lets new admissions in but never revives a
//! fenced one or the work it queued. Disabling keeps the community's
//! entries, so re-enabling serves them again to new admissions only.
//!
//! Denials are always legal here: the relay may refuse for reasons outside
//! the model. Whether a scenario's refusals actually happened is coverage,
//! declared by the scenario as [`Expect`] entries outside the emitter.
//!
//! The same independence rule as the rest of this crate applies: nothing
//! here calls production decision code.
//!
//! Limits: like the rest of this crate, this checks the executions that
//! ran. Signature and OA verification are trusted as [`FiEvidence`]; the
//! checker judges only what the relay did with that result. Time is the
//! deciding process's clock, so a use within skew of its deadline is judged
//! as that process saw it.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::transitions::TransitionError;
use crate::{ActorLabel, OpaqueId};

/// NIP-FI seam schema version. Bump on any backwards-incompatible change.
pub const FI_SCHEMA_VERSION: u32 = 1;

/// A relay decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiVerdict {
    /// The request proceeds.
    Allow,
    /// The request is refused.
    Deny,
}

/// The transport an admission arrived on. All three share one admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiTransport {
    /// An HTTP request.
    Http,
    /// The root WebSocket.
    Ws,
    /// The audio WebSocket.
    Audio,
}

/// What the sign-in event's checks found, apart from trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiEvidence {
    /// Signature, signer pairing, lifetime and any OA tag verified.
    Valid,
    /// The event or its signer pairing failed.
    Invalid,
    /// An `auth` tag is present and fails. Never falls back to self.
    BadOa,
}

/// Channel and membership access at a use, read by the deciding process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiAccess {
    /// Member with access to the target.
    Allowed,
    /// Not a member.
    Nonmember,
    /// Banned.
    Banned,
    /// No access to the channel.
    NoChannel,
}

/// The editor's role on the bound community's roster, read in the
/// mutation transaction. Relay operator status is not a role here: an
/// operator with no roster role is [`FiRole::Nonmember`], so operator
/// config or admin paths can never write entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiRole {
    /// Community owner.
    Owner,
    /// Community admin.
    Admin,
    /// An ordinary member.
    Member,
    /// Not on the roster.
    Nonmember,
}

/// The kind of use of an admitted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiUse {
    /// A live request on the session (HTTP request body, WS frame).
    Live,
    /// Acceptance of deferred work, such as a Send Later instruction.
    Enqueue,
}

/// One action at the NIP-FI seam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FiAction {
    /// A request to switch the community's allowlist on. Every community
    /// starts off with an empty list. Only deployment operator
    /// authentication may switch; a roster role confers nothing here.
    Enable {
        /// The community's canonical URI, opaque.
        community: OpaqueId,
        /// The request carried deployment operator authentication.
        operator: bool,
        /// The decision.
        verdict: FiVerdict,
    },
    /// A request to switch it off. `allow` fences every admission in the
    /// community and the work it queued, on every pod. Entries are kept.
    Disable {
        /// The community, opaque.
        community: OpaqueId,
        /// The request carried deployment operator authentication.
        operator: bool,
        /// The decision.
        verdict: FiVerdict,
    },
    /// A request to add a key to the community's list. `allow` commits it
    /// to the shared store; `deny` changes nothing. Adding a key back after
    /// a removal is a regrant.
    Grant {
        /// The community, opaque.
        community: OpaqueId,
        /// The added key.
        principal: ActorLabel,
        /// The editor's roster role in `community`.
        role: FiRole,
        /// The signed command's event id, opaque. An allowed edit consumes
        /// it; a second allowed edit on the same command is a replay.
        command: OpaqueId,
        /// The decision.
        verdict: FiVerdict,
    },
    /// A request to remove `principal` from `community`'s list. `allow`
    /// unlists the key and fences every earlier admission of that
    /// principal there, on every pod; `deny` changes nothing. A later
    /// grant is a regrant: it admits anew and revives nothing.
    Remove {
        /// The community, opaque.
        community: OpaqueId,
        /// The removed key.
        principal: ActorLabel,
        /// The editor's roster role in `community`.
        role: FiRole,
        /// The signed command's event id, opaque.
        command: OpaqueId,
        /// The decision.
        verdict: FiVerdict,
    },
    /// The relay recorded `owner` as the stored owner of `agent` in
    /// `community`. From here on `agent` may only be admitted on delegated
    /// evidence from that owner, and its earlier self (Client) sessions there
    /// are fenced.
    OwnerLink {
        /// The community, opaque.
        community: OpaqueId,
        /// The owned key.
        agent: ActorLabel,
        /// Its recorded owner.
        owner: ActorLabel,
    },
    /// The event verifier accepted the carrier. An intermediate observation,
    /// not a decision: the session still owes a terminal [`FiAction::Admit`]
    /// after proof pairing, the grant read and the stored-owner check.
    Verified {
        /// Opaque session id, the one its terminal admission will carry.
        session: OpaqueId,
        /// The transport.
        transport: FiTransport,
        /// The community the request's Host bound to.
        community: OpaqueId,
    },
    /// The terminal admission decision.
    Admit {
        /// Opaque session id, shared by every use of this admission.
        session: OpaqueId,
        /// The transport.
        transport: FiTransport,
        /// The community the request's Host bound to.
        community: OpaqueId,
        /// The signed event's `aud`, opaque on the same labelling.
        aud: OpaqueId,
        /// The event's signer.
        signer: ActorLabel,
        /// The NIP-OA owner, `null` for a self Client. Required on the wire:
        /// an emitter that forgets it must not read as a Client.
        #[serde(deserialize_with = "Option::deserialize")]
        owner: Option<ActorLabel>,
        /// What the event's own checks found.
        evidence: FiEvidence,
        /// Earliest authority deadline in milliseconds: `exp`, `iat`+max age
        /// and any OA `created_at<T`.
        deadline: u64,
        /// The decision.
        verdict: FiVerdict,
    },
    /// A use of an admitted session.
    Use {
        /// The session used.
        session: OpaqueId,
        /// Live request or enqueue.
        kind: FiUse,
        /// The work an enqueue creates, `null` for live.
        #[serde(deserialize_with = "Option::deserialize")]
        work: Option<OpaqueId>,
        /// Decision time in milliseconds.
        at: u64,
        /// Access read for this use.
        access: FiAccess,
        /// The decision.
        verdict: FiVerdict,
    },
    /// Execution of deferred work.
    Execute {
        /// The work, as named by its enqueue.
        work: OpaqueId,
        /// Decision time in milliseconds.
        at: u64,
        /// Access read inside the execution transaction.
        access: FiAccess,
        /// The decision: `allow` publishes, `deny` ends it unsent.
        verdict: FiVerdict,
    },
    /// The seam exited without recording anything.
    ImplBug {
        /// The seam that exited silently.
        seam: String,
    },
}

impl FiAction {
    /// A short stable name for the action kind.
    pub fn kind(&self) -> &'static str {
        match self {
            FiAction::Enable { .. } => "enable",
            FiAction::Disable { .. } => "disable",
            FiAction::Grant { .. } => "grant",
            FiAction::Remove { .. } => "remove",
            FiAction::OwnerLink { .. } => "owner_link",
            FiAction::Verified { .. } => "verified",
            FiAction::Admit { .. } => "admit",
            FiAction::Use {
                kind: FiUse::Live, ..
            } => "live",
            FiAction::Use {
                kind: FiUse::Enqueue,
                ..
            } => "enqueue",
            FiAction::Execute { .. } => "execute",
            FiAction::ImplBug { .. } => "impl_bug",
        }
    }
}

/// One step in a NIP-FI trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiStep {
    /// Schema version; must equal [`FI_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// The action at the seam.
    pub action: FiAction,
}

impl FiStep {
    /// A step at the current schema version.
    pub fn new(action: FiAction) -> Self {
        Self {
            schema_version: FI_SCHEMA_VERSION,
            action,
        }
    }
}

/// The emit trait the relay calls at the NIP-FI seam.
pub trait FiTracer: Send + Sync {
    /// Record one step.
    fn record(&self, step: FiStep);

    /// Whether recorded steps are observed. Callers may skip building emit
    /// inputs when this is false, never skip an emit when it is true.
    fn enabled(&self) -> bool {
        true
    }
}

/// The production tracer: records nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopFiTracer;

impl FiTracer for NoopFiTracer {
    fn record(&self, _step: FiStep) {}

    fn enabled(&self) -> bool {
        false
    }
}

/// A decision a scenario requires, declared by the scenario and never by
/// the emitter. `community` narrows it to one community and `transport` to
/// one transport; for `live`, `enqueue` and `execute`, both are those of the
/// admission the use rides on. Each requirement needs its own observation:
/// one decision never satisfies two of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expect {
    /// Action kind, as [`FiAction::kind`] names it.
    pub kind: &'static str,
    /// Required verdict, if the kind has one.
    pub verdict: Option<FiVerdict>,
    /// Required community, if any.
    pub community: Option<OpaqueId>,
    /// Required transport, if any.
    pub transport: Option<FiTransport>,
}

impl Expect {
    /// Require a `kind` decision with `verdict` in `community`.
    pub fn at(kind: &'static str, verdict: FiVerdict, community: &str) -> Self {
        Self {
            kind,
            verdict: Some(verdict),
            community: Some(OpaqueId(community.to_string())),
            transport: None,
        }
    }

    /// Narrow the requirement to decisions on `transport`.
    pub fn on(self, transport: FiTransport) -> Self {
        Self {
            transport: Some(transport),
            ..self
        }
    }

    fn matches(&self, o: &Seen<'_>) -> bool {
        self.kind == o.kind
            && (self.verdict.is_none() || self.verdict == o.verdict)
            && self.community.as_ref().is_none_or(|c| c == o.community)
            && (self.transport.is_none() || self.transport == o.transport)
    }
}

/// One recorded decision, as [`Expect`] matches it.
struct Seen<'a> {
    kind: &'static str,
    verdict: Option<FiVerdict>,
    community: &'a OpaqueId,
    transport: Option<FiTransport>,
}

impl<'a> Seen<'a> {
    fn at(
        kind: &'static str,
        verdict: Option<FiVerdict>,
        community: &'a OpaqueId,
        transport: Option<FiTransport>,
    ) -> Self {
        Self {
            kind,
            verdict,
            community,
            transport,
        }
    }
}

struct Session<'a> {
    community: &'a OpaqueId,
    principal: &'a ActorLabel,
    /// Admitted on an owner's delegation, so `principal` is that owner.
    delegated: bool,
    transport: FiTransport,
    deadline: u64,
    fenced: bool,
}

/// Check a NIP-FI trace against the model, then check that every decision
/// in `required` appeared.
pub fn check_fi_trace(trace: &[FiStep], required: &[Expect]) -> Result<(), TransitionError> {
    if trace.is_empty() {
        return Err(breach("empty nip-fi trace"));
    }
    let mut enabled: BTreeSet<&OpaqueId> = BTreeSet::new();
    let mut lists: BTreeMap<&OpaqueId, BTreeSet<&ActorLabel>> = BTreeMap::new();
    // (community, command) pairs an allowed edit consumed.
    let mut consumed: BTreeSet<(&OpaqueId, &OpaqueId)> = BTreeSet::new();
    // A refusal is terminal too, even though it creates no usable session.
    let mut decided = BTreeSet::new();
    let mut sessions: BTreeMap<&OpaqueId, Session<'_>> = BTreeMap::new();
    // work -> the session that enqueued it.
    let mut work: BTreeMap<&OpaqueId, &OpaqueId> = BTreeMap::new();
    let mut seen: Vec<Seen<'_>> = Vec::new();
    // Verified sessions still owing a terminal admission -> their community and transport.
    let mut pending: BTreeMap<&OpaqueId, (&OpaqueId, FiTransport)> = BTreeMap::new();
    // (community, agent) -> recorded owner.
    let mut owners: BTreeMap<(&OpaqueId, &ActorLabel), &ActorLabel> = BTreeMap::new();

    for (i, step) in trace.iter().enumerate() {
        if step.schema_version != FI_SCHEMA_VERSION {
            return Err(illegal(
                i,
                format!(
                    "schema version {} is not {FI_SCHEMA_VERSION}",
                    step.schema_version
                ),
            ));
        }
        let kind = step.action.kind();
        match &step.action {
            FiAction::Enable {
                community,
                operator,
                verdict,
            } => {
                seen.push(Seen::at(kind, Some(*verdict), community, None));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                may_switch(i, kind, *operator)?;
                enabled.insert(community);
            }
            FiAction::Disable {
                community,
                operator,
                verdict,
            } => {
                seen.push(Seen::at(kind, Some(*verdict), community, None));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                may_switch(i, kind, *operator)?;
                enabled.remove(community);
                for s in sessions.values_mut() {
                    if s.community == community {
                        s.fenced = true;
                    }
                }
            }
            FiAction::Grant {
                community,
                principal,
                role,
                command,
                verdict,
            } => {
                seen.push(Seen::at(kind, Some(*verdict), community, None));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                may_edit(i, kind, *role, enabled.contains(community))?;
                if !consumed.insert((community, command)) {
                    return Err(illegal(
                        i,
                        format!("AuthoritySeparated: {kind} applied a consumed command"),
                    ));
                }
                lists.entry(community).or_default().insert(principal);
            }
            FiAction::Remove {
                community,
                principal,
                role,
                command,
                verdict,
            } => {
                seen.push(Seen::at(kind, Some(*verdict), community, None));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                may_edit(i, kind, *role, enabled.contains(community))?;
                if !consumed.insert((community, command)) {
                    return Err(illegal(
                        i,
                        format!("AuthoritySeparated: {kind} applied a consumed command"),
                    ));
                }
                if let Some(keys) = lists.get_mut(community) {
                    keys.remove(principal);
                }
                for s in sessions.values_mut() {
                    if s.community == community && s.principal == principal {
                        s.fenced = true;
                    }
                }
            }
            FiAction::OwnerLink {
                community,
                agent,
                owner,
            } => {
                if owners.get(&(community, agent)).is_some_and(|o| *o != owner) {
                    return Err(illegal(i, "owner link replaced a recorded owner".into()));
                }
                owners.insert((community, agent), owner);
                seen.push(Seen::at(kind, None, community, None));
            }
            FiAction::Verified {
                session,
                transport,
                community,
            } => {
                if decided.contains(session)
                    || pending.insert(session, (community, *transport)).is_some()
                {
                    return Err(illegal(
                        i,
                        "session verified twice or after admission".into(),
                    ));
                }
                seen.push(Seen::at(kind, None, community, Some(*transport)));
            }
            FiAction::Admit {
                session,
                transport,
                community,
                aud,
                signer,
                owner,
                evidence,
                deadline,
                verdict,
            } => {
                if !decided.insert(session) {
                    return Err(illegal(i, "session decided twice".into()));
                }
                if let Some((bound, via)) = pending.remove(session) {
                    if bound != community {
                        return Err(illegal(i, "admission decided in another community".into()));
                    }
                    if via != *transport {
                        return Err(illegal(i, "admission decided on another transport".into()));
                    }
                }
                seen.push(Seen::at(kind, Some(*verdict), community, Some(*transport)));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                let role = if owner.is_some() { "Agent" } else { "Client" };
                let principal = owner.as_ref().unwrap_or(signer);
                if aud != community {
                    return Err(illegal(
                        i,
                        "CommunityBound: admitted an event signed for another community".into(),
                    ));
                }
                if !enabled.contains(community) {
                    return Err(illegal(
                        i,
                        "CommunityBound: admitted where the allowlist is off".into(),
                    ));
                }
                if *evidence != FiEvidence::Valid {
                    return Err(illegal(
                        i,
                        format!("{role} admitted on {evidence:?} evidence"),
                    ));
                }
                if owner.as_ref() == Some(signer) {
                    return Err(illegal(
                        i,
                        "DelegationTrusted: agent is its own owner".into(),
                    ));
                }
                match (owners.get(&(community, signer)), owner) {
                    (Some(_), None) => {
                        return Err(illegal(
                            i,
                            "SelfTrusted: self admission of a key with a recorded owner".into(),
                        ));
                    }
                    (Some(o), Some(claimed)) if *o != claimed => {
                        return Err(illegal(
                            i,
                            "DelegationTrusted: owner conflicts with the recorded owner".into(),
                        ));
                    }
                    _ => {}
                }
                if !lists
                    .get(community)
                    .is_some_and(|keys| keys.contains(principal))
                {
                    let inv = if owner.is_some() {
                        "DelegationTrusted: owner"
                    } else {
                        "SelfTrusted: signer"
                    };
                    return Err(illegal(i, format!("{inv} is not listed in this community")));
                }
                sessions.insert(
                    session,
                    Session {
                        community,
                        principal,
                        delegated: owner.is_some(),
                        transport: *transport,
                        deadline: *deadline,
                        fenced: false,
                    },
                );
            }
            FiAction::Use {
                session,
                kind: use_kind,
                work: queued,
                at,
                access,
                verdict,
            } => {
                let s = sessions.get(session);
                let Some(s) = s else {
                    if *verdict == FiVerdict::Allow {
                        return Err(illegal(
                            i,
                            format!("{kind} allowed on a session never admitted"),
                        ));
                    }
                    continue;
                };
                seen.push(Seen::at(
                    kind,
                    Some(*verdict),
                    s.community,
                    Some(s.transport),
                ));
                match (use_kind, queued) {
                    (FiUse::Enqueue, None) => {
                        return Err(illegal(i, "enqueue names no work".into()))
                    }
                    (FiUse::Live, Some(_)) => return Err(illegal(i, "live use names work".into())),
                    _ => {}
                }
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                if *access != FiAccess::Allowed {
                    return Err(illegal(
                        i,
                        format!("MembershipIndependent: {kind} allowed with {access:?}"),
                    ));
                }
                if *at >= s.deadline {
                    return Err(TransitionError::StateMismatch {
                        step_index: i,
                        detail: format!(
                            "LiveTrustCurrent: {kind} at {at} on admission that lapsed at {}",
                            s.deadline
                        ),
                    });
                }
                // Ownership changes end self sessions without retiring the
                // grant captured by work that was already accepted.
                if !s.delegated && owners.contains_key(&(s.community, s.principal)) {
                    return Err(TransitionError::StateMismatch {
                        step_index: i,
                        detail: format!("LiveTrustCurrent: {kind} allowed after self trust ended"),
                    });
                }
                trusted(i, kind, "LiveTrustCurrent", s)?;
                if let Some(w) = queued {
                    if work.insert(w, session).is_some() {
                        return Err(illegal(i, "work enqueued twice".into()));
                    }
                }
            }
            FiAction::Execute {
                work: w,
                access,
                verdict,
                ..
            } => {
                let Some(s) = work.get(w).and_then(|sid| sessions.get(sid)) else {
                    if *verdict == FiVerdict::Allow {
                        return Err(illegal(i, "executed work that was never accepted".into()));
                    }
                    continue;
                };
                seen.push(Seen::at(
                    kind,
                    Some(*verdict),
                    s.community,
                    Some(s.transport),
                ));
                if *verdict == FiVerdict::Deny {
                    continue;
                }
                if *access != FiAccess::Allowed {
                    return Err(illegal(
                        i,
                        format!("MembershipIndependent: execute allowed with {access:?}"),
                    ));
                }
                trusted(i, kind, "DeferredTrustCurrent", s)?;
            }
            FiAction::ImplBug { seam } => {
                return Err(breach(&format!("{seam} exited without recording a step")));
            }
        }
    }

    if let Some((session, _)) = pending.first_key_value() {
        return Err(breach(&format!(
            "verifier success for session {} never reached a terminal admission",
            session.0
        )));
    }
    // Match requirements to distinct observations (Kuhn's augmenting paths),
    // so one decision never covers two requirements, even with wildcards.
    let mut owner_of: Vec<Option<usize>> = vec![None; seen.len()];
    for (ei, e) in required.iter().enumerate() {
        let mut visited = vec![false; seen.len()];
        if !augment(ei, required, &seen, &mut owner_of, &mut visited) {
            let n = required.iter().filter(|r| *r == e).count();
            return Err(breach(&format!(
                "required decision {e:?} never appeared ({n} required, too few distinct observations)"
            )));
        }
    }
    Ok(())
}

/// Find requirement `ei` an observation, re-seating earlier requirements
/// along an augmenting path when every match is taken.
fn augment(
    ei: usize,
    required: &[Expect],
    seen: &[Seen<'_>],
    owner_of: &mut [Option<usize>],
    visited: &mut [bool],
) -> bool {
    for (oi, o) in seen.iter().enumerate() {
        if visited[oi] || !required[ei].matches(o) {
            continue;
        }
        visited[oi] = true;
        if owner_of[oi].is_none_or(|prev| augment(prev, required, seen, owner_of, visited)) {
            owner_of[oi] = Some(ei);
            return true;
        }
    }
    false
}

/// Removal or disablement permanently fences the captured grant generation.
fn trusted(i: usize, kind: &str, inv: &str, s: &Session<'_>) -> Result<(), TransitionError> {
    if s.fenced {
        return Err(TransitionError::StateMismatch {
            step_index: i,
            detail: format!("{inv}: {kind} allowed on an admission whose trust ended"),
        });
    }
    Ok(())
}

/// `AuthoritySeparated`: only deployment operator authentication switches a
/// community's allowlist; a roster owner cannot.
fn may_switch(i: usize, kind: &str, operator: bool) -> Result<(), TransitionError> {
    if !operator {
        return Err(illegal(
            i,
            format!("AuthoritySeparated: {kind} allowed without operator authentication"),
        ));
    }
    Ok(())
}

/// `AuthoritySeparated`: only the bound community's owner or admin edits
/// its list, and only while the operator has it switched on.
fn may_edit(i: usize, kind: &str, role: FiRole, on: bool) -> Result<(), TransitionError> {
    if !matches!(role, FiRole::Owner | FiRole::Admin) {
        return Err(illegal(
            i,
            format!("AuthoritySeparated: {kind} allowed for a {role:?} editor"),
        ));
    }
    if !on {
        return Err(illegal(
            i,
            format!("AuthoritySeparated: {kind} allowed while the allowlist is off"),
        ));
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
