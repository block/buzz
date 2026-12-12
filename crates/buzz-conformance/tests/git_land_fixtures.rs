//! Land-race fixtures for the Git land seam.
//!
//! `docs/spec/GitGovernanceLand.tla` shows which commit protocols make the
//! judgment of a push and the move of its pointer one step. These traces are
//! the runtime shape of its row protocol: one honest trace that must pass,
//! one trace per seeded error of that protocol (`unlocked-read`,
//! `expiry-at-read`) that must fail for the reason named for it, and two
//! guards on what the trace itself must show: a pointer that moved with no
//! won land, and a land with no receipt.
//!
//! The traces are built here and compared byte for byte with the committed
//! JSONL under `tests/fixtures/`, so a schema change is a deliberate
//! re-commit (`BUZZ_CONFORMANCE_UPDATE=1`), never a silent break.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use buzz_conformance::git_land::{
    check_land_trace, Authority, CasOutcome, ChannelRole, Checks, Command, LandAction, LandStep,
    LandVerdict, ReadDoor, ReadOutcome, RecordedOwner, Role, SignatureDecision, SignatureStatus,
};
use buzz_conformance::transitions::TransitionError;
use buzz_conformance::{ActorLabel, OpaqueId};

const MAIN: &str = "refs/heads/main";
const ALL: &[&str] = &["decide", "land", "receipt", "pointer_observed"];

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn ids(xs: &[&str]) -> BTreeSet<OpaqueId> {
    xs.iter().map(|x| id(x)).collect()
}

fn main_at(tip: &str) -> BTreeMap<String, OpaqueId> {
    BTreeMap::from([(MAIN.to_string(), id(tip))])
}

fn observed(tip: &str) -> LandStep {
    LandStep::new(LandAction::PointerObserved {
        repo: id("r1"),
        refs: main_at(tip),
    })
}

/// A push by the agent `g`, which acts under a grant that lapses at
/// `valid_until`.
fn decide(push: &str, read_version: u64, valid_until: u64, verdict: LandVerdict) -> LandStep {
    LandStep::new(LandAction::Decide {
        push: id(push),
        repo: id("r1"),
        git_ref: MAIN.to_string(),
        new_tip: id("t1"),
        actor: ActorLabel("g".to_string()),
        read_version,
        verdict,
        valid_until: Some(valid_until),
        evidence: ids(&["approval-d"]),
        counted_checks: BTreeSet::new(),
        checks: Checks::Read {
            community: id("community"),
            base: id("t0"),
            requirements: vec![],
            statements: vec![],
        },
        signatures: SignatureDecision::Read {
            introduced: BTreeSet::new(),
            walk_complete: true,
            requires_signed: false,
            status: SignatureStatus::AllSigned,
            signers: BTreeSet::new(),
            approval_actors: BTreeMap::from([(id("approval-d"), ActorLabel("reviewer".into()))]),
            owners: BTreeMap::from([(ActorLabel("reviewer".into()), RecordedOwner::Unowned)]),
        },
        authority: agent(Role::Member),
        command: FF,
    })
}

/// The agent `g`: no channel role of its own, owner `d` is an admin, and a
/// live push grant, under the ceiling `cap`.
fn agent(cap: Role) -> Authority {
    Authority::Read {
        admitted: true,
        own_role: ChannelRole::Ranked(Role::None),
        owner_role: Some(ChannelRole::Ranked(Role::Admin)),
        grant_level: Role::Member,
        cap,
    }
}

const FF: Command = Command::Push {
    create: false,
    delete: false,
    fast_forward: true,
    is_branch: true,
    admin_push: false,
};

const DELETE: Command = Command::Push {
    create: false,
    delete: true,
    fast_forward: false,
    is_branch: true,
    admin_push: false,
};

fn with(mut step: LandStep, authority: Authority, command: Command) -> LandStep {
    if let LandAction::Decide {
        authority: a,
        command: c,
        ..
    } = &mut step.action
    {
        *a = authority;
        *c = command;
    }
    step
}

fn read(cap: Role, outcome: ReadOutcome) -> LandStep {
    LandStep::new(LandAction::Read {
        repo: id("r1"),
        actor: ActorLabel("g".to_string()),
        door: ReadDoor::Fetch,
        read_version: Some(7),
        authority: agent(cap),
        outcome,
    })
}

fn cap_set(cap: Role) -> LandStep {
    LandStep::new(LandAction::CapSet {
        repo: id("r1"),
        cap,
    })
}

fn land(push: &str, cas_version: u64, swapped_at: u64, cas: CasOutcome) -> LandStep {
    LandStep::new(LandAction::Land {
        push: id(push),
        refs: main_at("t1"),
        cas_version,
        swapped_at,
        cas,
    })
}

fn receipt(push: &str, verdict: LandVerdict) -> LandStep {
    LandStep::new(LandAction::Receipt {
        push: id(push),
        git_ref: MAIN.to_string(),
        verdict,
        evidence: ids(&["approval-d"]),
        checks: BTreeSet::new(),
        signers: BTreeSet::new(),
        signatures_complete: true,
    })
}

/// The row protocol, honestly traced. One transaction locks the repo's
/// authority version for share, judges at version 7, swaps the pointer row,
/// re-reads version 7 and records the receipt; the swap statement ran at
/// 5000, before the grant lapses at 9000. A revoke then bumps the version to
/// 8, and a second push by the same agent is judged at 8 and refused.
fn land_row() -> Vec<LandStep> {
    vec![
        observed("t0"),
        decide("p1", 7, 9_000, LandVerdict::Allow),
        land("p1", 7, 5_000, CasOutcome::Won),
        receipt("p1", LandVerdict::Allow),
        observed("t1"),
        decide("p2", 8, 9_000, LandVerdict::Deny),
        receipt("p2", LandVerdict::Deny),
        observed("t1"),
    ]
}

/// The stored pointer moved, and no won land in the trace moved it: a write
/// outside the land transaction. Only the pointer, read from storage, shows
/// it.
fn pointer_out_of_band() -> Vec<LandStep> {
    vec![
        observed("t0"),
        decide("p1", 7, 9_000, LandVerdict::Allow),
        observed("t1"),
    ]
}

/// The pointer moved by a won land that never recorded its receipt.
fn land_without_receipt() -> Vec<LandStep> {
    vec![
        observed("t0"),
        decide("p1", 7, 9_000, LandVerdict::Allow),
        land("p1", 7, 5_000, CasOutcome::Won),
        observed("t1"),
    ]
}

/// expiry-at-read: no authority write happened, so both versions are 7, but
/// the swap trusted the clock from the read: the agent's grant lapsed at
/// 5000 and the swap ran at 5000. Authority holds while the clock is
/// before the expiry, so the boundary itself is late.
fn expiry_at_read() -> Vec<LandStep> {
    vec![
        observed("t0"),
        decide("p1", 7, 5_000, LandVerdict::Allow),
        land("p1", 7, 5_000, CasOutcome::Won),
        receipt("p1", LandVerdict::Allow),
        observed("t1"),
    ]
}

/// unlocked-read: the read at version 7 took no lock, so a revoke committed
/// and moved the version to 8 before the swap.
fn unlocked_read() -> Vec<LandStep> {
    vec![
        observed("t0"),
        decide("p1", 7, 9_000, LandVerdict::Allow),
        land("p1", 8, 5_000, CasOutcome::Won),
        receipt("p1", LandVerdict::Allow),
        observed("t1"),
    ]
}

/// The cap-lowering lap, honestly traced: the agent pushes on its push
/// grant under an uncapped floor, the floor lowers the repo's ceiling to
/// read (no repo version bump), and the next push on the same grant is
/// refused on the new ceiling while a read on it is still shown.
fn cap_lowered() -> Vec<LandStep> {
    vec![
        observed("t0"),
        with(
            decide("p1", 7, 9_000, LandVerdict::Allow),
            agent(Role::Admin),
            FF,
        ),
        land("p1", 7, 5_000, CasOutcome::Won),
        receipt("p1", LandVerdict::Allow),
        observed("t1"),
        cap_set(Role::Guest),
        with(
            decide("p2", 7, 9_000, LandVerdict::Deny),
            agent(Role::Guest),
            FF,
        ),
        receipt("p2", LandVerdict::Deny),
        read(Role::Guest, ReadOutcome::Shown),
        observed("t1"),
    ]
}

/// grant-cap-ignored: after the ceiling drops to read, the relay decides
/// on the ceiling it had before. Its own arithmetic is consistent, so only
/// the cap witness shows the stale ceiling.
fn bad_stale_cap() -> Vec<LandStep> {
    let mut t = cap_lowered();
    t[6] = with(
        decide("p2", 7, 9_000, LandVerdict::Allow),
        agent(Role::Admin),
        FF,
    );
    t[7] = receipt("p2", LandVerdict::Allow);
    t
}

/// grant-uncapped: the relay read the lowered ceiling and allowed the push
/// through the grant anyway.
fn bad_over_cap_allow() -> Vec<LandStep> {
    let mut t = cap_lowered();
    t[6] = with(
        decide("p2", 7, 9_000, LandVerdict::Allow),
        agent(Role::Guest),
        FF,
    );
    t[7] = receipt("p2", LandVerdict::Allow);
    t
}

/// A push grant from an admin owner, capped at push, deletes a branch:
/// a delete needs admin, whatever the grant.
fn bad_member_capped_delete() -> Vec<LandStep> {
    let mut a = agent(Role::Member);
    if let Authority::Read { grant_level, .. } = &mut a {
        *grant_level = Role::Admin;
    }
    vec![
        observed("t0"),
        with(decide("p1", 7, 9_000, LandVerdict::Allow), a, DELETE),
        land("p1", 7, 5_000, CasOutcome::Won),
        receipt("p1", LandVerdict::Allow),
    ]
}

/// A read of r1 at version 7 by `actor`, an agent of the reading owner `d`
/// (admin) holding a live push grant under the admitting ceiling `admin`,
/// whose own role in the channel is `own`.
fn read_by(actor: &str, own: ChannelRole, outcome: ReadOutcome) -> LandStep {
    LandStep::new(LandAction::Read {
        repo: id("r1"),
        actor: ActorLabel(actor.to_string()),
        door: ReadDoor::Fetch,
        read_version: Some(7),
        authority: Authority::Read {
            admitted: true,
            own_role: own,
            owner_role: Some(ChannelRole::Ranked(Role::Admin)),
            grant_level: Role::Member,
            cap: Role::Admin,
        },
        outcome,
    })
}

/// Two agents of the same reading owner, each admitted, with the same live
/// grant under the same admitting ceiling. `w` is a writer of the channel,
/// which may post but not read: no grant lifts that, so its read is refused.
/// `u` has no role of its own, so the grant credits it and its read is shown.
fn writer_refused() -> Vec<LandStep> {
    vec![
        read_by("w", ChannelRole::Writer, ReadOutcome::Refused),
        read_by("u", ChannelRole::Ranked(Role::None), ReadOutcome::Shown),
    ]
}

/// writer-reads: the same inputs, and the writer is shown the repository.
fn bad_writer_shown() -> Vec<LandStep> {
    let mut t = writer_refused();
    t[0] = read_by("w", ChannelRole::Writer, ReadOutcome::Shown);
    t
}

// ---- Fixture round-trip ------------------------------------------------

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn to_jsonl(trace: &[LandStep]) -> String {
    trace
        .iter()
        .map(|s| serde_json::to_string(s).expect("step serializes") + "\n")
        .collect()
}

/// The committed fixture, parsed, after checking it is byte for byte the
/// trace built above.
fn committed(name: &str, trace: &[LandStep]) -> Vec<LandStep> {
    let mut projected = Vec::new();
    for step in trace {
        if let LandAction::Decide { push, git_ref, .. } = &step.action {
            projected.push(LandStep::new(LandAction::CommitsVerified {
                push: push.clone(),
                git_ref: git_ref.clone(),
                commits: BTreeMap::new(),
            }));
        }
        projected.push(step.clone());
    }
    committed_exact(name, &projected)
}

fn committed_exact(name: &str, trace: &[LandStep]) -> Vec<LandStep> {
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

fn fails_with(name: &str, trace: &[LandStep], at: Option<usize>, reason: &str) {
    match check_land_trace(&committed(name, trace), ALL) {
        Err(TransitionError::IllegalTransition { step_index, detail })
            if reason.starts_with("illegal: ") =>
        {
            assert_eq!(Some(step_index), at, "{name}: {detail}");
            assert!(
                detail.contains(&reason["illegal: ".len()..]),
                "{name} failed for another reason: {detail}"
            );
        }
        Err(TransitionError::StateMismatch { step_index, detail }) if at.is_some() => {
            assert_eq!(Some(step_index), at, "{name}: {detail}");
            assert!(
                detail.contains(reason),
                "{name} failed for another reason: {detail}"
            );
        }
        Err(TransitionError::CoverageBreach { detail }) if at.is_none() => {
            assert!(
                detail.contains(reason),
                "{name} failed for another reason: {detail}"
            );
        }
        other => panic!("{name}: expected the failure named for it, got {other:?}"),
    }
}

#[test]
fn land_row_passes() {
    check_land_trace(&committed("git_land_row.jsonl", &land_row()), ALL).unwrap();
}

#[test]
fn a_pointer_moved_out_of_band_fails() {
    fails_with(
        "git_land_bad_pointer_out_of_band.jsonl",
        &pointer_out_of_band(),
        Some(3),
        "pointer moved with no won land",
    );
}

#[test]
fn a_land_without_receipt_fails() {
    fails_with(
        "git_land_bad_land_without_receipt.jsonl",
        &land_without_receipt(),
        None,
        "has no receipt",
    );
}

#[test]
fn expiry_at_read_fails() {
    fails_with(
        "git_land_bad_expiry_at_read.jsonl",
        &expiry_at_read(),
        Some(3),
        "lapsed at 5000",
    );
}

#[test]
fn unlocked_read_fails() {
    fails_with(
        "git_land_bad_unlocked_read.jsonl",
        &unlocked_read(),
        Some(3),
        "authority version 7 but landed at 8",
    );
}

/// An emitter that leaves out the expiry, or the swap time, must not
/// read as "nothing lapses".
#[test]
fn a_decision_without_valid_until_does_not_parse() {
    let mut v: serde_json::Value =
        serde_json::from_str(to_jsonl(&land_row()[1..2]).trim()).unwrap();
    assert!(
        serde_json::from_value::<LandStep>(v.clone()).is_ok(),
        "control must parse"
    );
    v["action"].as_object_mut().unwrap().remove("valid_until");
    assert!(serde_json::from_value::<LandStep>(v).is_err());
    let mut v: serde_json::Value =
        serde_json::from_str(to_jsonl(&land_row()[2..3]).trim()).unwrap();
    v["action"].as_object_mut().unwrap().remove("swapped_at");
    assert!(serde_json::from_value::<LandStep>(v).is_err());
}

#[path = "git_land_fixtures/checks.rs"]
mod checks;

#[test]
fn cap_lowered_passes() {
    check_land_trace(
        &committed("git_land_cap_lowered.jsonl", &cap_lowered()),
        &[
            "decide",
            "land",
            "receipt",
            "pointer_observed",
            "read",
            "cap_set",
        ],
    )
    .unwrap();
}

#[test]
fn a_stale_cap_fails() {
    fails_with(
        "git_land_bad_stale_cap.jsonl",
        &bad_stale_cap(),
        Some(6),
        "decided on cap Admin after a write set it to Guest",
    );
}

#[test]
fn an_allow_over_the_cap_fails() {
    fails_with(
        "git_land_bad_over_cap_allow.jsonl",
        &bad_over_cap_allow(),
        Some(6),
        "illegal: allowed on authority crediting Guest",
    );
}

#[test]
fn a_member_capped_delete_fails() {
    fails_with(
        "git_land_bad_member_capped_delete.jsonl",
        &bad_member_capped_delete(),
        Some(1),
        "illegal: needs Some(Admin)",
    );
}

#[test]
fn a_writer_refused_beside_a_shown_grantee_passes() {
    check_land_trace(
        &committed("git_land_writer_refused.jsonl", &writer_refused()),
        &["read"],
    )
    .unwrap();
}

#[test]
fn a_writer_shown_fails() {
    match check_land_trace(
        &committed("git_land_bad_writer_shown.jsonl", &bad_writer_shown()),
        &["read"],
    ) {
        Err(TransitionError::IllegalTransition { step_index, detail }) => {
            assert_eq!(step_index, 0, "{detail}");
            assert!(
                detail.contains("read shown on authority crediting None"),
                "failed for another reason: {detail}"
            );
        }
        other => panic!("expected the writer's shown read to fail, got {other:?}"),
    }
}

#[path = "git_land_fixtures/signatures.rs"]
mod signatures;
