//! NIP-FI allowlist fixtures for the `nip_fi` checker.
//!
//! `docs/spec/NipFi.tla` seeds one `Fault` per way the relay could break an
//! invariant; `docs/spec/check.sh` runs each as an `fi-*` check. Every fault
//! the runtime can exhibit has a trace here that must fail for the reason
//! named for it, and every reachability witness has an honest trace that
//! must pass. The traces are compared byte for byte with the committed
//! JSONL under `tests/fixtures/` (`BUZZ_CONFORMANCE_UPDATE=1` re-commits).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use buzz_conformance::nip_fi::{
    check_fi_trace, Expect, FiAccess, FiAction, FiEvidence, FiStep, FiTransport, FiUse, FiVerdict,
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

fn policy(community: &str, keys: &[&str]) -> FiStep {
    FiStep::new(FiAction::Policy {
        community: id(community),
        keys: keys.iter().map(|k| key(k)).collect::<BTreeSet<_>>(),
    })
}

fn remove(community: &str) -> FiStep {
    FiStep::new(FiAction::Remove {
        community: id(community),
        principal: key(P),
    })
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
    FiStep::new(FiAction::Admit {
        session: id(a.session),
        transport: FiTransport::Ws,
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
    FiStep::new(FiAction::Verified {
        session: id(session),
        transport: FiTransport::Ws,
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
    vec![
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
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `fi-agent-ok`: an unlisted agent of a listed owner queues work that
/// executes.
fn agent_ok() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `fi-after-expiry`: work accepted before the deadline executes after it.
fn after_expiry() -> Vec<FiStep> {
    vec![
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
    vec![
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
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        live("s1", 1_500, FiAccess::Allowed, Deny),
        policy(A, &[P]),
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
    vec![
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

fn selfagent(session: &'static str, community: &'static str) -> Adm {
    Adm {
        signer: AGENT,
        ..client(session, community)
    }
}

/// One key listed in A and B: removing it in B leaves A's session and work
/// alone.
fn removal_is_per_community() -> Vec<FiStep> {
    vec![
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

// ---- One trace per model fault -----------------------------------------

/// `client`: a self Client admitted with its own key unlisted.
fn fault_client() -> Vec<FiStep> {
    vec![policy(A, &[AGENT]), admit(client("s1", A), Allow)]
}

/// `owner`: an agent admitted on its own listing, with its owner unlisted.
fn fault_owner() -> Vec<FiStep> {
    vec![policy(A, &[AGENT]), admit(agent("s1", A), Allow)]
}

/// `oa`: a failing `auth` tag admitted.
fn fault_oa() -> Vec<FiStep> {
    let bad = Adm {
        evidence: FiEvidence::BadOa,
        ..agent("s1", A)
    };
    vec![policy(A, &[P]), admit(bad, Allow)]
}

/// `audience`: an event signed for B admitted on A's host.
fn fault_audience() -> Vec<FiStep> {
    let replay = Adm {
        aud: B,
        ..client("s1", A)
    };
    vec![policy(A, &[P]), policy(B, &[P]), admit(replay, Allow)]
}

/// `borrow`: an unconfigured community admits on B's list.
fn fault_borrow() -> Vec<FiStep> {
    vec![policy(B, &[P]), admit(client("s1", A), Allow)]
}

/// `grant`: listing taken as access.
fn fault_grant() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", 1_000, FiAccess::Nonmember, Allow),
    ]
}

/// `cached`: a live session served after its key was removed.
fn fault_cached() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        remove(A),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `live-regrant`: a regrant revives a live session the removal fenced.
fn fault_live_regrant() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        remove(A),
        policy(A, &[P]),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// `expired`: a live use at the admission's deadline.
fn fault_expired() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        live("s1", DEADLINE, FiAccess::Allowed, Allow),
    ]
}

/// `snapshot`: execution trusted the enqueue-time snapshot after removal.
fn fault_snapshot() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `regrant`: execution after removal and regrant.
fn fault_regrant() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(agent("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        remove(A),
        policy(A, &[P]),
        execute("w1", 2_000, FiAccess::Allowed, Allow),
    ]
}

/// `permissions`: execution after access loss.
fn fault_permissions() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        enqueue("s1", "w1", 1_000, Allow),
        execute("w1", 2_000, FiAccess::Banned, Allow),
    ]
}

/// A new admission after a removal, with no regrant.
fn fault_after_removal() -> Vec<FiStep> {
    vec![policy(A, &[P]), remove(A), admit(client("s1", A), Allow)]
}

/// A live session served after the shared policy stopped listing its key.
fn fault_unlisted_live() -> Vec<FiStep> {
    vec![
        policy(A, &[P]),
        admit(client("s1", A), Allow),
        policy(A, &[]),
        live("s1", 1_000, FiAccess::Allowed, Allow),
    ]
}

/// A listed key admitted as its own agent.
fn fault_self_owner() -> Vec<FiStep> {
    let own = Adm {
        signer: P,
        ..agent("s1", A)
    };
    vec![policy(A, &[P]), admit(own, Allow)]
}

// ---- Fixture round-trip ------------------------------------------------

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

fn fails_at(name: &str, trace: &[FiStep], at: usize, reason: &str) {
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
    fails_at("nip_fi_bad_client.jsonl", &fault_client(), 1, "SelfTrusted");
    fails_at(
        "nip_fi_bad_owner.jsonl",
        &fault_owner(),
        1,
        "DelegationTrusted",
    );
    fails_at("nip_fi_bad_oa.jsonl", &fault_oa(), 1, "BadOa");
    fails_at(
        "nip_fi_bad_audience.jsonl",
        &fault_audience(),
        2,
        "CommunityBound",
    );
    fails_at(
        "nip_fi_bad_borrow.jsonl",
        &fault_borrow(),
        1,
        "CommunityBound",
    );
    fails_at(
        "nip_fi_bad_grant.jsonl",
        &fault_grant(),
        2,
        "MembershipIndependent",
    );
    fails_at(
        "nip_fi_bad_cached.jsonl",
        &fault_cached(),
        3,
        "LiveTrustCurrent",
    );
    fails_at(
        "nip_fi_bad_live_regrant.jsonl",
        &fault_live_regrant(),
        4,
        "fenced",
    );
    fails_at("nip_fi_bad_expired.jsonl", &fault_expired(), 2, "lapsed");
    fails_at(
        "nip_fi_bad_snapshot.jsonl",
        &fault_snapshot(),
        4,
        "DeferredTrustCurrent",
    );
    fails_at("nip_fi_bad_regrant.jsonl", &fault_regrant(), 5, "fenced");
    fails_at(
        "nip_fi_bad_permissions.jsonl",
        &fault_permissions(),
        3,
        "MembershipIndependent",
    );
    fails_at(
        "nip_fi_bad_after_removal.jsonl",
        &fault_after_removal(),
        2,
        "SelfTrusted",
    );
    fails_at(
        "nip_fi_bad_unlisted_live.jsonl",
        &fault_unlisted_live(),
        3,
        "no longer listed",
    );
    fails_at(
        "nip_fi_bad_self_owner.jsonl",
        &fault_self_owner(),
        1,
        "own owner",
    );
}

/// A scenario that required a refusal fails when the relay never decided:
/// silence is not a denial.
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
        &[policy(A, &[P]), verified("s1", A)],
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
        &[
            policy(A, &[P]),
            verified("s1", A),
            live("s1", 1_000, FiAccess::Allowed, Allow),
        ],
        2,
        "never admitted",
    );
    fails_at(
        "nip_fi_bad_verify_moved.jsonl",
        &[
            policy(A, &[P]),
            policy(B, &[P]),
            verified("s1", A),
            admit(client("s1", B), Allow),
        ],
        3,
        "another community",
    );
}

#[test]
fn a_recorded_owner_fences_and_refuses_self_sessions() {
    passes(
        "nip_fi_owner_link.jsonl",
        &owner_link_fences_self(),
        &[Expect::at("admit", Deny, A), Expect::at("live", Allow, B)],
    );
    let base = || owner_link_fences_self()[..5].to_vec();
    let mut served = base();
    served.push(live("s1", 1_000, FiAccess::Allowed, Allow));
    fails_at("nip_fi_bad_owner_link_served.jsonl", &served, 5, "fenced");
    let mut readmit = base();
    readmit.push(admit(selfagent("s3", A), Allow));
    fails_at(
        "nip_fi_bad_owner_link_self.jsonl",
        &readmit,
        5,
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
        5,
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
    let line = to_jsonl(&agent_ok()[1..2]);
    let mut v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert!(
        serde_json::from_value::<FiStep>(v.clone()).is_ok(),
        "control must parse"
    );
    v["action"].as_object_mut().unwrap().remove("owner");
    assert!(serde_json::from_value::<FiStep>(v).is_err());
}
