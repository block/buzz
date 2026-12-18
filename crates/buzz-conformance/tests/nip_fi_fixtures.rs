//! NIP-FI allowlist fixtures for the `nip_fi` checker.
//!
//! `docs/spec/NipFi.tla` seeds one `Fault` per way the relay could break an
//! invariant; `docs/spec/check.sh` runs each as an `fi-*` check. Every fault
//! the runtime can exhibit has a trace here that must fail for the reason
//! named for it, and every reachability witness has an honest trace that
//! must pass. The traces are compared byte for byte with the committed
//! JSONL under `tests/fixtures/` (`BUZZ_CONFORMANCE_UPDATE=1` re-commits).

use std::fs;
use std::path::{Path, PathBuf};

use buzz_conformance::nip_fi::{
    check_fi_trace, Expect, FiAccess, FiAction, FiEvidence, FiRole, FiStep, FiTransport, FiUse,
    FiVerdict,
};
use buzz_conformance::transitions::TransitionError;
use buzz_conformance::{ActorLabel, OpaqueId};

use FiVerdict::{Allow, Deny};

const A: &str = "community-a";
const B: &str = "community-b";
/// The listed key: a self Client, or the owner of `AGENT`.
const P: &str = "principal";
/// An unlisted agent key.
const AGENT: &str = "delegate";
const DEADLINE: u64 = 10_000;

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn key(s: &str) -> ActorLabel {
    ActorLabel(s.to_string())
}

/// One step or several, so a trace can splice in a multi-step helper.
trait Steps {
    fn steps(self) -> Vec<FiStep>;
}

impl Steps for FiStep {
    fn steps(self) -> Vec<FiStep> {
        vec![self]
    }
}

impl Steps for Vec<FiStep> {
    fn steps(self) -> Vec<FiStep> {
        self
    }
}

macro_rules! trace {
    ($($e:expr),* $(,)?) => {{
        let mut v: Vec<FiStep> = Vec::new();
        $(v.extend(Steps::steps($e));)*
        number(v)
    }};
}

fn switch(on: bool, community: &str, operator: bool, verdict: FiVerdict) -> FiStep {
    let community = id(community);
    FiStep::new(if on {
        FiAction::Enable {
            community,
            operator,
            verdict,
        }
    } else {
        FiAction::Disable {
            community,
            operator,
            verdict,
        }
    })
}

fn enable(community: &str) -> FiStep {
    switch(true, community, true, Allow)
}

fn disable(community: &str) -> FiStep {
    switch(false, community, true, Allow)
}

/// An edit's command id before [`trace!`] numbers it.
fn command() -> OpaqueId {
    id("")
}

/// Give every edit still carrying a placeholder command id its own id, in
/// trace order, so honest traces never reuse one and fixtures stay stable.
fn number(mut v: Vec<FiStep>) -> Vec<FiStep> {
    let mut n = 0;
    for step in &mut v {
        if let FiAction::Grant { command, .. } | FiAction::Remove { command, .. } = &mut step.action
        {
            if command.0.is_empty() {
                n += 1;
                *command = id(&format!("cmd-{n}"));
            }
        }
    }
    v
}

fn grant_by(community: &str, principal: &str, role: FiRole, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Grant {
        community: id(community),
        principal: key(principal),
        role,
        command: command(),
        verdict,
    })
}

fn remove_by(community: &str, role: FiRole, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Remove {
        community: id(community),
        principal: key(P),
        role,
        command: command(),
        verdict,
    })
}

/// The operator switches the community on; the community lists `keys`.
fn policy(community: &str, keys: &[&str]) -> Vec<FiStep> {
    let mut v = vec![enable(community)];
    v.extend(
        keys.iter()
            .map(|k| grant_by(community, k, FiRole::Admin, Allow)),
    );
    v
}

/// The community lists `P` again, the allowlist already on.
fn regrant(community: &str) -> FiStep {
    grant_by(community, P, FiRole::Owner, Allow)
}

fn remove(community: &str) -> FiStep {
    remove_by(community, FiRole::Admin, Allow)
}

struct Adm {
    session: &'static str,
    community: &'static str,
    aud: &'static str,
    signer: &'static str,
    owner: Option<&'static str>,
    evidence: FiEvidence,
}

fn client(session: &'static str, community: &'static str) -> Adm {
    Adm {
        session,
        community,
        aud: community,
        signer: P,
        owner: None,
        evidence: FiEvidence::Valid,
    }
}

fn agent(session: &'static str, community: &'static str) -> Adm {
    Adm {
        signer: AGENT,
        owner: Some(P),
        ..client(session, community)
    }
}

fn admit(a: Adm, verdict: FiVerdict) -> FiStep {
    admit_on(a, FiTransport::Ws, verdict)
}

fn admit_on(a: Adm, transport: FiTransport, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Admit {
        session: id(a.session),
        transport,
        community: id(a.community),
        aud: id(a.aud),
        signer: key(a.signer),
        owner: a.owner.map(key),
        evidence: a.evidence,
        deadline: DEADLINE,
        verdict,
    })
}

fn owner_link(community: &str, agent: &str, owner: &str) -> FiStep {
    FiStep::new(FiAction::OwnerLink {
        community: id(community),
        agent: key(agent),
        owner: key(owner),
    })
}

fn verified(session: &str, community: &str) -> FiStep {
    verified_on(session, FiTransport::Ws, community)
}

fn verified_on(session: &str, transport: FiTransport, community: &str) -> FiStep {
    FiStep::new(FiAction::Verified {
        session: id(session),
        transport,
        community: id(community),
    })
}

fn live(session: &str, at: u64, access: FiAccess, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Use {
        session: id(session),
        kind: FiUse::Live,
        work: None,
        at,
        access,
        verdict,
    })
}

fn enqueue(session: &str, work: &str, at: u64, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Use {
        session: id(session),
        kind: FiUse::Enqueue,
        work: Some(id(work)),
        at,
        access: FiAccess::Allowed,
        verdict,
    })
}

fn execute(work: &str, at: u64, access: FiAccess, verdict: FiVerdict) -> FiStep {
    FiStep::new(FiAction::Execute {
        work: id(work),
        at,
        access,
        verdict,
    })
}

// ---- Honest traces (reachability witnesses) ----------------------------

/// `fi-verify-then-decide`: verifier success is followed by a terminal
/// decision either way. In A the grant holds and the session is served; in
/// B the event verified but the key is unlisted, and the later check still
/// ends in a terminal refusal.
fn verify_then_decide() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        policy(B, &["someone-else"]),
        verified("s1", A),
        admit(client("s1", A), Allow),
        live("s1", 1_000, FiAccess::Allowed, Allow),
        verified("s2", B),
        admit(client("s2", B), Deny),
    ]
}

/// `fi-self-ok`: a listed key signs in for itself and is served.
fn self_ok() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `fi-agent-ok`: an unlisted agent of a listed owner queues work that
/// executes.
fn agent_ok() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `fi-after-expiry`: work accepted before the deadline executes after it.
fn after_expiry() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", DEADLINE - 1, Allow),
        enqueue("s1", "w2", DEADLINE, Deny),
        execute("w1", DEADLINE + 5_000, FiAccess::Allowed, Allow),
    ]
}

/// The same key, listed in A only, is admitted in A and refused in B, which
/// is configured with another key, and in unconfigured C.
fn cross_community() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        policy(B, &["someone-else"]),
        admit(client("s1", A), Allow),
        admit(client("s2", B), Deny),
        admit(agent("s3", B), Deny),
        admit(client("s4", "community-c"), Deny),
    ]
}

/// Removal closes the live session and fences its queued work; a regrant
/// admits a fresh session, while the fenced work still does not execute.
fn remove_then_regrant() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        live("s1", 1_500, FiAccess::Allowed, Deny),
        regrant(A),
        admit(client("s2", A), Allow),
        live("s2", 2_000, FiAccess::Allowed, Allow),
        execute("w1", 3_000, FiAccess::Allowed, Deny),
    ]
}

/// `fi-owner-link`: AGENT is listed and signs in as itself. Once P is
/// recorded as its owner in A, the self session is refused and AGENT is
/// served only on P's delegation. B, where no owner is recorded, still
/// serves AGENT as a Client.
fn owner_link_fences_self() -> Vec<FiStep> {
    trace![
        policy(A, &[P, AGENT]),
        policy(B, &[AGENT]),
        admit(selfagent("s1", A), Allow),
        admit(selfagent("s2", B), Allow),
        owner_link(A, AGENT, P),
        live("s1", 1_000, FiAccess::Allowed, Deny),
        admit(selfagent("s3", A), Deny),
        admit(agent("s4", A), Allow),
        live("s4", 1_100, FiAccess::Allowed, Allow),
        live("s2", 1_200, FiAccess::Allowed, Allow),
    ]
}

/// `fi-owner-link-owner`: P owns AGENT's session, then P itself gets an
/// owner. The link ends P's own Client session; AGENT's session, whose
/// principal is also P, is delegated and stays served.
fn owner_link_spares_delegates() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        admit(agent("s2", A), Allow),
        owner_link(A, P, "owner-of-p"),
        live("s1", 1_000, FiAccess::Allowed, Deny),
        live("s2", 1_100, FiAccess::Allowed, Allow),
    ]
}

fn selfagent(session: &'static str, community: &'static str) -> Adm {
    Adm {
        signer: AGENT,
        ..client(session, community)
    }
}

/// One key listed in A and B: removing it in B leaves A's session and work
/// alone.
fn removal_is_per_community() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        policy(B, &[P]),
        admit(client("s1", A), Allow),
        admit(client("s2", B), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(B),
        live("s2", 1_500, FiAccess::Allowed, Deny),
        live("s1", 1_500, FiAccess::Allowed, Allow),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// The operator switches A off: A's session and queued work end, B's do
/// not. Switching A back on serves A's kept entries to a new admission
/// only; the old session and work stay fenced.
fn disable_then_enable() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        policy(B, &[P]),
        admit(client("s1", A), Allow),
        admit(client("s2", B), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        disable(A),
        live("s1", 1_100, FiAccess::Allowed, Deny),
        admit(client("s3", A), Deny),
        live("s2", 1_200, FiAccess::Allowed, Allow),
        enable(A),
        admit(client("s4", A), Allow),
        live("s4", 1_300, FiAccess::Allowed, Allow),
        live("s1", 1_400, FiAccess::Allowed, Deny),
        execute("w1", 2_000, FiAccess::Allowed, Deny),
    ]
}

// ---- One trace per model fault -----------------------------------------

/// `client`: a self Client admitted with its own key unlisted.
fn fault_client() -> Vec<FiStep> {
    trace![policy(A, &[AGENT]), admit(client("s1", A), Allow)]
}

/// `owner`: an agent admitted on its own listing, with its owner unlisted.
fn fault_owner() -> Vec<FiStep> {
    trace![policy(A, &[AGENT]), admit(agent("s1", A), Allow)]
}

/// `oa`: a failing `auth` tag admitted.
fn fault_oa() -> Vec<FiStep> {
    let bad = Adm {
        evidence: FiEvidence::BadOa,
        ..agent("s1", A)
    };
    trace![policy(A, &[P]), admit(bad, Allow)]
}

/// `audience`: an event signed for B admitted on A's host.
fn fault_audience() -> Vec<FiStep> {
    let replay = Adm {
        aud: B,
        ..client("s1", A)
    };
    trace![policy(A, &[P]), policy(B, &[P]), admit(replay, Allow)]
}

/// `borrow`: an unconfigured community admits on B's list.
fn fault_borrow() -> Vec<FiStep> {
    trace![policy(B, &[P]), admit(client("s1", A), Allow)]
}

/// `grant`: listing taken as access.
fn fault_grant() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", 1_000, FiAccess::Nonmember, Allow),
    ]
}

/// `cached`: a live session served after its key was removed.
fn fault_cached() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        remove(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `live-regrant`: a regrant revives a live session the removal fenced.
fn fault_live_regrant() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        remove(A),
        regrant(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `expired`: a live use at the admission's deadline.
fn fault_expired() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", DEADLINE, FiAccess::Allowed, Allow),
    ]
}

/// `snapshot`: execution trusted the enqueue-time snapshot after removal.
fn fault_snapshot() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `regrant`: execution after removal and regrant.
fn fault_regrant() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        regrant(A),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `permissions`: execution after access loss.
fn fault_permissions() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        execute("w1", 2_000, FiAccess::Banned, Allow),
    ]
}

/// A new admission after a removal, with no regrant.
fn fault_after_removal() -> Vec<FiStep> {
    trace![policy(A, &[P]), remove(A), admit(client("s1", A), Allow)]
}

/// A live session served after the shared policy stopped listing its key.
fn fault_unlisted_live() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        remove(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// A listed key admitted as its own agent.
fn fault_self_owner() -> Vec<FiStep> {
    let own = Adm {
        signer: P,
        ..agent("s1", A)
    };
    trace![policy(A, &[P]), admit(own, Allow)]
}

/// `disabled-live`: a session served after the operator switched it off.
fn fault_disabled_live() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        disable(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `disabled-admit`: a new admission while off, the entries still kept.
fn fault_disabled_admit() -> Vec<FiStep> {
    trace![policy(A, &[P]), disable(A), admit(client("s1", A), Allow)]
}

/// `reenable-revives`: re-enabling revives a session the switch-off fenced.
fn fault_reenable_live() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        disable(A),
        enable(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `reenable-work`: re-enabling revives work the switch-off fenced.
fn fault_reenable_work() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        disable(A),
        enable(A),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `disabled-release`: queued work released while the switch is off.
fn fault_disabled_release() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        disable(A),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `enqueue-switch`: the pre-disable session queues work after re-enable.
fn fault_reenable_enqueue() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        disable(A),
        enable(A),
        enqueue("s1", "w1", 1_000, Allow),
    ]
}

/// `operator-key`: a relay operator with no roster role writes the list.
fn fault_operator_grant() -> Vec<FiStep> {
    trace![enable(A), grant_by(A, P, FiRole::Nonmember, Allow)]
}

/// `member-grant`: an ordinary member writes the list.
fn fault_member_grant() -> Vec<FiStep> {
    trace![enable(A), grant_by(A, P, FiRole::Member, Allow)]
}

/// `operator-remove`: an unauthorized editor's removal is committed.
fn fault_operator_remove() -> Vec<FiStep> {
    trace![policy(A, &[P]), remove_by(A, FiRole::Nonmember, Allow)]
}

/// `grant-while-off`: an admin's grant committed while the switch is off.
fn fault_grant_while_off() -> Vec<FiStep> {
    trace![grant_by(A, P, FiRole::Owner, Allow)]
}

/// `remove-while-off`: an admin's removal committed after switch-off.
fn fault_remove_while_off() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        disable(A),
        remove_by(A, FiRole::Owner, Allow)
    ]
}

/// `owner-switch`: a roster owner without operator authentication flips
/// the switch.
fn fault_owner_switch() -> Vec<FiStep> {
    trace![switch(true, A, false, Allow)]
}

/// `owner-disable`: the same for switching off.
fn fault_owner_disable() -> Vec<FiStep> {
    trace![policy(A, &[P]), switch(false, A, false, Allow)]
}

/// `replayed-add`: a consumed add command reapplied after a removal.
fn fault_replayed_add() -> Vec<FiStep> {
    let add = |cmd: &str| {
        FiStep::new(FiAction::Grant {
            community: id(A),
            principal: key(P),
            role: FiRole::Owner,
            command: id(cmd),
            verdict: Allow,
        })
    };
    trace![enable(A), add("stale"), remove(A), add("stale")]
}

/// `replayed-remove`: a consumed remove command reapplied after a regrant,
/// which would unlist the regranted key.
fn fault_replayed_remove() -> Vec<FiStep> {
    let rm = || {
        FiStep::new(FiAction::Remove {
            community: id(A),
            principal: key(P),
            role: FiRole::Owner,
            command: id("stale"),
            verdict: Allow,
        })
    };
    trace![policy(A, &[P]), rm(), regrant(A), rm()]
}

/// Refused edits change nothing: an unauthorized grant in A does not list
/// its key, an unauthorized removal does not end P's session, and edits
/// while B is off are refused, leaving B's kept entry for re-enable.
fn refused_edits() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        policy(B, &[P]),
        grant_by(A, AGENT, FiRole::Member, Deny),
        grant_by(A, AGENT, FiRole::Nonmember, Deny),
        admit(selfagent("s0", A), Deny),
        admit(client("s1", A), Allow),
        remove_by(A, FiRole::Member, Deny),
        remove_by(A, FiRole::Nonmember, Deny),
        live("s1", 1_000, FiAccess::Allowed, Allow),
        switch(false, A, false, Deny),
        live("s1", 1_050, FiAccess::Allowed, Allow),
        switch(true, B, false, Deny),
        disable(B),
        grant_by(B, AGENT, FiRole::Owner, Deny),
        remove_by(B, FiRole::Owner, Deny),
        enable(B),
        admit(client("s2", B), Allow),
    ]
}

/// The reversed honest trace: a refused grant that the trace claims
/// committed would later have to admit the unlisted key.
fn fault_refused_grant_admits() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        grant_by(A, AGENT, FiRole::Member, Deny),
        admit(selfagent("s0", A), Allow),
    ]
}

/// `enable-only`: switching on with an empty list admits nobody.
fn fault_enable_only() -> Vec<FiStep> {
    trace![enable(A), admit(client("s1", A), Allow)]
}

// ---- Fixture round-trip ------------------------------------------------

/// One denial in B, decided before A's admission.
fn single_denial() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        admit(client("s2", B), Deny),
        admit(client("s1", A), Allow),
    ]
}

/// Every decision is over HTTP: A is verified, admitted, used live and
/// releases queued work; B is refused.
fn http_only() -> Vec<FiStep> {
    trace![
        policy(A, &[P]),
        verified_on("s1", FiTransport::Http, A),
        admit_on(client("s1", A), FiTransport::Http, Allow),
        admit_on(client("s2", B), FiTransport::Http, Deny),
        live("s1", 1, FiAccess::Allowed, Allow),
        enqueue("s1", "w1", 2, Allow),
        execute("w1", 3, FiAccess::Allowed, Allow),
    ]
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn to_jsonl(trace: &[FiStep]) -> String {
    trace
        .iter()
        .map(|s| serde_json::to_string(s).expect("step serializes") + "\n")
        .collect()
}

fn committed(name: &str, trace: &[FiStep]) -> Vec<FiStep> {
    let path = fixture_path(name);
    let expected = to_jsonl(trace);
    if std::env::var("BUZZ_CONFORMANCE_UPDATE").is_ok() {
        fs::write(&path, &expected).expect("write fixture");
    }
    let text = fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "read {}: {e}; regenerate with BUZZ_CONFORMANCE_UPDATE=1",
            path.display()
        )
    });
    assert_eq!(
        text, expected,
        "{name} drifted from the trace that defines it"
    );
    text.lines()
        .enumerate()
        .map(|(i, l)| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("{name} line {}: {e}", i + 1))
        })
        .collect()
}

fn passes(name: &str, trace: &[FiStep], required: &[Expect]) {
    check_fi_trace(&committed(name, trace), required)
        .unwrap_or_else(|e| panic!("{name} must pass: {e}"));
}

/// The fault is always a trace's last step, so every step before it must
/// have been legal: the failure is the fault, not something earlier.
fn fails_at(name: &str, trace: &[FiStep], reason: &str) {
    let at = trace.len() - 1;
    let got = check_fi_trace(&committed(name, trace), &[]);
    let (step_index, detail) = match got {
        Err(TransitionError::IllegalTransition { step_index, detail })
        | Err(TransitionError::StateMismatch { step_index, detail }) => (step_index, detail),
        other => panic!("{name}: expected a failure at step {at}, got {other:?}"),
    };
    assert_eq!(step_index, at, "{name}: {detail}");
    assert!(
        detail.contains(reason),
        "{name} failed for another reason: {detail}"
    );
}

#[test]
fn honest_traces_pass_with_their_required_decisions() {
    passes(
        "nip_fi_self_ok.jsonl",
        &self_ok(),
        &[Expect::at("admit", Allow, A), Expect::at("live", Allow, A)],
    );
    passes(
        "nip_fi_agent_ok.jsonl",
        &agent_ok(),
        &[
            Expect::at("enqueue", Allow, A),
            Expect::at("execute", Allow, A),
        ],
    );
    passes(
        "nip_fi_after_expiry.jsonl",
        &after_expiry(),
        &[
            Expect::at("enqueue", Deny, A),
            Expect::at("execute", Allow, A),
        ],
    );
    passes(
        "nip_fi_cross_community.jsonl",
        &cross_community(),
        &[Expect::at("admit", Allow, A), Expect::at("admit", Deny, B)],
    );
    passes(
        "nip_fi_removal_is_per_community.jsonl",
        &removal_is_per_community(),
        &[
            Expect::at("live", Deny, B),
            Expect::at("live", Allow, A),
            Expect::at("execute", Allow, A),
        ],
    );
    passes(
        "nip_fi_disable_then_enable.jsonl",
        &disable_then_enable(),
        &[
            Expect::at("admit", Deny, A),
            Expect::at("live", Allow, B),
            Expect::at("execute", Deny, A),
        ],
    );
    passes(
        "nip_fi_remove_then_regrant.jsonl",
        &remove_then_regrant(),
        &[
            Expect::at("live", Deny, A),
            Expect::at("live", Allow, A),
            Expect::at("execute", Deny, A),
        ],
    );
}

#[test]
fn each_model_fault_fails_for_its_invariant() {
    fails_at("nip_fi_bad_client.jsonl", &fault_client(), "SelfTrusted");
    fails_at(
        "nip_fi_bad_owner.jsonl",
        &fault_owner(),
        "DelegationTrusted",
    );
    fails_at("nip_fi_bad_oa.jsonl", &fault_oa(), "BadOa");
    fails_at(
        "nip_fi_bad_audience.jsonl",
        &fault_audience(),
        "CommunityBound",
    );
    fails_at("nip_fi_bad_borrow.jsonl", &fault_borrow(), "CommunityBound");
    fails_at(
        "nip_fi_bad_grant.jsonl",
        &fault_grant(),
        "MembershipIndependent",
    );
    fails_at(
        "nip_fi_bad_cached.jsonl",
        &fault_cached(),
        "LiveTrustCurrent",
    );
    fails_at(
        "nip_fi_bad_live_regrant.jsonl",
        &fault_live_regrant(),
        "trust ended",
    );
    fails_at("nip_fi_bad_expired.jsonl", &fault_expired(), "lapsed");
    fails_at(
        "nip_fi_bad_snapshot.jsonl",
        &fault_snapshot(),
        "DeferredTrustCurrent",
    );
    fails_at("nip_fi_bad_regrant.jsonl", &fault_regrant(), "trust ended");
    fails_at(
        "nip_fi_bad_permissions.jsonl",
        &fault_permissions(),
        "MembershipIndependent",
    );
    fails_at(
        "nip_fi_bad_after_removal.jsonl",
        &fault_after_removal(),
        "SelfTrusted",
    );
    fails_at(
        "nip_fi_bad_unlisted_live.jsonl",
        &fault_unlisted_live(),
        "trust ended",
    );
    fails_at(
        "nip_fi_bad_self_owner.jsonl",
        &fault_self_owner(),
        "own owner",
    );
}

/// A scenario that required a refusal fails when the relay never decided:
/// silence is not a denial.
/// The operator holds only the switch: off fences everything there, on
/// revives nothing, and a list write is never the operator's.
#[test]
fn the_operator_switch_and_the_community_list_are_separate() {
    fails_at(
        "nip_fi_bad_disabled_live.jsonl",
        &fault_disabled_live(),
        "trust ended",
    );
    fails_at(
        "nip_fi_bad_disabled_admit.jsonl",
        &fault_disabled_admit(),
        "allowlist is off",
    );
    fails_at(
        "nip_fi_bad_reenable_live.jsonl",
        &fault_reenable_live(),
        "trust ended",
    );
    fails_at(
        "nip_fi_bad_disabled_release.jsonl",
        &fault_disabled_release(),
        "DeferredTrustCurrent",
    );
    fails_at(
        "nip_fi_bad_reenable_enqueue.jsonl",
        &fault_reenable_enqueue(),
        "LiveTrustCurrent",
    );
    fails_at(
        "nip_fi_bad_reenable_work.jsonl",
        &fault_reenable_work(),
        "DeferredTrustCurrent",
    );
    fails_at(
        "nip_fi_bad_operator_grant.jsonl",
        &fault_operator_grant(),
        "Nonmember editor",
    );
    fails_at(
        "nip_fi_bad_member_grant.jsonl",
        &fault_member_grant(),
        "Member editor",
    );
    fails_at(
        "nip_fi_bad_operator_remove.jsonl",
        &fault_operator_remove(),
        "Nonmember editor",
    );
    fails_at(
        "nip_fi_bad_grant_while_off.jsonl",
        &fault_grant_while_off(),
        "AuthoritySeparated: grant allowed while the allowlist is off",
    );
    fails_at(
        "nip_fi_bad_remove_while_off.jsonl",
        &fault_remove_while_off(),
        "AuthoritySeparated: remove allowed while the allowlist is off",
    );
    fails_at(
        "nip_fi_bad_refused_grant_admits.jsonl",
        &fault_refused_grant_admits(),
        "SelfTrusted",
    );
    passes(
        "nip_fi_refused_edits.jsonl",
        &refused_edits(),
        &[
            Expect::at("grant", Deny, A),
            Expect::at("remove", Deny, A),
            Expect::at("grant", Deny, B),
            Expect::at("remove", Deny, B),
            Expect::at("disable", Deny, A),
            Expect::at("enable", Deny, B),
            Expect::at("live", Allow, A),
            Expect::at("admit", Allow, B),
        ],
    );
    fails_at(
        "nip_fi_bad_owner_switch.jsonl",
        &fault_owner_switch(),
        "enable allowed without operator authentication",
    );
    fails_at(
        "nip_fi_bad_owner_disable.jsonl",
        &fault_owner_disable(),
        "disable allowed without operator authentication",
    );
    fails_at(
        "nip_fi_bad_replayed_add.jsonl",
        &fault_replayed_add(),
        "consumed command",
    );
    fails_at(
        "nip_fi_bad_replayed_remove.jsonl",
        &fault_replayed_remove(),
        "remove applied a consumed command",
    );
    fails_at(
        "nip_fi_bad_enable_only.jsonl",
        &fault_enable_only(),
        "SelfTrusted",
    );
}

#[test]
fn a_missing_required_decision_is_a_coverage_breach() {
    let mut trace = cross_community();
    trace.retain(|s| !matches!(&s.action, FiAction::Admit { community, .. } if community.0 == B));
    let got = check_fi_trace(&trace, &[Expect::at("admit", Deny, B)]);
    assert!(
        matches!(&got, Err(TransitionError::CoverageBreach { detail }) if detail.contains("never appeared")),
        "{got:?}"
    );
    // Control: the full trace satisfies the same requirement.
    check_fi_trace(&cross_community(), &[Expect::at("admit", Deny, B)]).unwrap();
    // A denial in A does not satisfy a requirement in B.
    let got = check_fi_trace(&self_ok(), &[Expect::at("admit", Deny, B)]);
    assert!(
        matches!(got, Err(TransitionError::CoverageBreach { .. })),
        "{got:?}"
    );
}

fn coverage_breach(got: Result<(), TransitionError>) {
    assert!(
        matches!(&got, Err(TransitionError::CoverageBreach { detail }) if detail.contains("never appeared")),
        "{got:?}"
    );
}

/// Two requirements need two decisions: one denial never covers both.
#[test]
fn one_decision_never_satisfies_two_requirements() {
    let trace = committed("nip_fi_single_denial.jsonl", &single_denial());
    let deny_b = Expect::at("admit", Deny, B);
    coverage_breach(check_fi_trace(&trace, &[deny_b.clone(), deny_b.clone()]));
    // Control: cross_community denies in B twice (s2, s3) and passes.
    check_fi_trace(&cross_community(), &[deny_b.clone(), deny_b.clone()]).unwrap();
    // A wildcard listed first must not take the only denial in B when
    // A's admission can cover it instead.
    let any_admit = Expect {
        verdict: None,
        community: None,
        ..deny_b.clone()
    };
    check_fi_trace(&trace, &[any_admit.clone(), deny_b.clone()]).unwrap();
    coverage_breach(check_fi_trace(
        &trace,
        &[any_admit.clone(), any_admit, deny_b],
    ));
}

/// A requirement on WS is not met by the same decision over HTTP, for an
/// admission or for a use riding on one.
#[test]
fn an_http_decision_never_masks_a_missing_ws_one() {
    let trace = committed("nip_fi_http_only.jsonl", &http_only());
    let verified = Expect {
        verdict: None,
        ..Expect::at("verified", Allow, A)
    };
    let all = [
        verified,
        Expect::at("admit", Deny, B),
        Expect::at("live", Allow, A),
        Expect::at("enqueue", Allow, A),
        Expect::at("execute", Allow, A),
    ];
    for e in all {
        coverage_breach(check_fi_trace(&trace, &[e.clone().on(FiTransport::Ws)]));
        // Control: the HTTP requirement, and an unscoped one, pass.
        check_fi_trace(&trace, &[e.clone().on(FiTransport::Http)]).unwrap();
        check_fi_trace(&trace, &[e]).unwrap();
    }
    // Control: the same denial over WS meets the WS requirement.
    check_fi_trace(
        &cross_community(),
        &[Expect::at("admit", Deny, B).on(FiTransport::Ws)],
    )
    .unwrap();
}

/// Verifier success alone is not an admission: the session owes a terminal
/// decision, and serving it without one is serving an unadmitted session.
#[test]
fn verifier_success_without_a_terminal_admission_is_rejected() {
    passes(
        "nip_fi_verify_then_decide.jsonl",
        &verify_then_decide(),
        &[Expect::at("admit", Allow, A), Expect::at("admit", Deny, B)],
    );
    let only = committed(
        "nip_fi_bad_verify_only.jsonl",
        &trace![policy(A, &[P]), verified("s1", A)],
    );
    let got = check_fi_trace(&only, &[]);
    assert!(
        matches!(&got, Err(TransitionError::CoverageBreach { detail }) if detail.contains("never reached a terminal admission")),
        "{got:?}"
    );
    // The early denial is dropped from the honest trace: s2 dangles.
    let mut dropped = verify_then_decide();
    dropped.pop();
    assert!(
        matches!(
            check_fi_trace(&dropped, &[]),
            Err(TransitionError::CoverageBreach { .. })
        ),
        "a dropped early denial must not pass"
    );
    fails_at(
        "nip_fi_bad_verify_served.jsonl",
        &trace![
            policy(A, &[P]),
            verified("s1", A),
            live("s1", 1_000, FiAccess::Allowed, Allow),
        ],
        "never admitted",
    );
    fails_at(
        "nip_fi_bad_verify_transport.jsonl",
        &trace![
            policy(A, &[P]),
            verified("s1", A),
            admit_on(client("s1", A), FiTransport::Http, Allow),
        ],
        "another transport",
    );
    fails_at(
        "nip_fi_bad_verify_moved.jsonl",
        &trace![
            policy(A, &[P]),
            policy(B, &[P]),
            verified("s1", A),
            admit(client("s1", B), Allow),
        ],
        "another community",
    );
}

#[test]
fn a_refusal_is_terminal_even_when_the_key_is_listed() {
    for repeated in [
        verified("s1", A),
        admit(client("s1", A), Deny),
        admit(client("s1", A), Allow),
    ] {
        let mut steps = trace![
            policy(A, &[P]),
            verified("s1", A),
            admit(client("s1", A), Deny),
        ];
        check_fi_trace(&steps, &[]).unwrap();
        steps.push(repeated);
        assert!(matches!(
            check_fi_trace(&steps, &[]),
            Err(TransitionError::IllegalTransition { step_index, .. })
                if step_index == steps.len() - 1
        ));
    }
}

#[test]
fn an_owner_link_ends_self_use_but_does_not_retire_an_accepted_grant() {
    let mut steps = trace![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        owner_link(A, P, "owner-of-p"),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ];
    check_fi_trace(&steps, &[]).unwrap();
    steps.push(enqueue("s1", "w2", 2_100, Allow));
    assert!(matches!(
        check_fi_trace(&steps, &[]),
        Err(TransitionError::StateMismatch { step_index, detail })
            if step_index == steps.len() - 1 && detail.contains("self trust ended")
    ));
}

#[test]
fn an_owner_link_for_an_owner_spares_its_delegates() {
    passes(
        "nip_fi_owner_link_owner.jsonl",
        &owner_link_spares_delegates(),
        &[Expect::at("live", Allow, A), Expect::at("live", Deny, A)],
    );
    // P's own Client session served after P's owner link.
    let mut served = owner_link_spares_delegates();
    served.truncate(served.len() - 2);
    served.push(live("s1", 1_000, FiAccess::Allowed, Allow));
    fails_at("nip_fi_bad_owner_link_owner.jsonl", &served, "trust ended");
}

#[test]
fn a_recorded_owner_fences_and_refuses_self_sessions() {
    passes(
        "nip_fi_owner_link.jsonl",
        &owner_link_fences_self(),
        &[Expect::at("admit", Deny, A), Expect::at("live", Allow, B)],
    );
    let base = || {
        let t = owner_link_fences_self();
        let link = t
            .iter()
            .position(|s| matches!(s.action, FiAction::OwnerLink { .. }))
            .unwrap();
        t[..=link].to_vec()
    };
    let mut served = base();
    served.push(live("s1", 1_000, FiAccess::Allowed, Allow));
    fails_at("nip_fi_bad_owner_link_served.jsonl", &served, "trust ended");
    let mut readmit = base();
    readmit.push(admit(selfagent("s3", A), Allow));
    fails_at(
        "nip_fi_bad_owner_link_self.jsonl",
        &readmit,
        "recorded owner",
    );
    let mut conflict = base();
    conflict.push(admit(
        Adm {
            owner: Some("someone-else"),
            ..agent("s5", A)
        },
        Allow,
    ));
    fails_at(
        "nip_fi_bad_owner_conflict.jsonl",
        &conflict,
        "conflicts with the recorded owner",
    );
}

#[test]
fn a_silent_seam_is_a_coverage_breach() {
    let mut trace = self_ok();
    trace.push(FiStep::new(FiAction::ImplBug {
        seam: "nip_fi_admit".into(),
    }));
    assert!(matches!(
        check_fi_trace(&trace, &[]),
        Err(TransitionError::CoverageBreach { .. })
    ));
}

/// An emitter that leaves out the owner must not read as a self Client.
#[test]
fn an_admission_without_owner_does_not_parse() {
    let step = agent_ok()
        .into_iter()
        .find(|s| matches!(s.action, FiAction::Admit { .. }))
        .unwrap();
    let line = to_jsonl(&[step]);
    let mut v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        serde_json::from_value::<FiStep>(v.clone()).is_ok(),
        "control must parse"
    );
    v["action"].as_object_mut().unwrap().remove("owner");
    assert!(serde_json::from_value::<FiStep>(v).is_err());
}
