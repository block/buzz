use std::sync::Mutex;

use super::*;

const ALL: &[&str] = &["decide", "land", "receipt"];

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn ids(xs: &[&str]) -> BTreeSet<OpaqueId> {
    xs.iter().map(|x| id(x)).collect()
}

fn decide(git_ref: &str, tip: &str, read_version: u64, verdict: LandVerdict) -> LandStep {
    LandStep::new(LandAction::Decide {
        push: id("p1"),
        repo: id("r1"),
        git_ref: git_ref.to_string(),
        new_tip: id(tip),
        actor: ActorLabel("alice".to_string()),
        read_version,
        verdict,
        valid_until: None,
        evidence: ids(&["a1"]),
        counted_checks: BTreeSet::new(),
        checks: Checks::Read {
            community: id("community"),
            base: id("t0"),
            requirements: vec![],
            statements: vec![],
        },
        authority: MEMBER,
        command: FF,
        signatures: SignatureDecision::Read {
            introduced: BTreeSet::new(),
            walk_complete: true,
            requires_signed: false,
            status: SignatureStatus::AllSigned,
            signers: BTreeSet::new(),
            approval_actors: BTreeMap::from([(id("a1"), ActorLabel("reviewer".into()))]),
            owners: BTreeMap::from([(ActorLabel("reviewer".into()), RecordedOwner::Unowned)]),
        },
    })
}

fn land(refs: &[(&str, &str)], cas_version: u64, cas: CasOutcome) -> LandStep {
    LandStep::new(LandAction::Land {
        push: id("p1"),
        refs: refs.iter().map(|(r, t)| (r.to_string(), id(t))).collect(),
        cas_version,
        swapped_at: 5_000,
        cas,
    })
}

fn receipt(git_ref: &str, verdict: LandVerdict) -> LandStep {
    LandStep::new(LandAction::Receipt {
        push: id("p1"),
        git_ref: git_ref.to_string(),
        verdict,
        evidence: ids(&["a1"]),
        checks: BTreeSet::new(),
        signers: BTreeSet::new(),
        signatures_complete: true,
    })
}

/// A fast-forward of a branch: members may.
const FF: Command = Command::Push {
    create: false,
    delete: false,
    fast_forward: true,
    is_branch: true,
    admin_push: false,
};

fn decide_cmd(authority: Authority, command: Command, verdict: LandVerdict) -> LandStep {
    let mut s = decide_on(authority, verdict);
    if let LandAction::Decide { command: c, .. } = &mut s.action {
        *c = command;
    }
    s
}

/// A direct member: own role member, no owner.
const MEMBER: Authority = Authority::Read {
    admitted: true,
    own_role: ChannelRole::Ranked(Role::Member),
    owner_role: None,
    grant_level: Role::None,
    cap: Role::Admin,
};

/// An owned agent with no channel role of its own, acting on a grant.
fn agent(owner: Role, grant: Role, cap: Role) -> Authority {
    Authority::Read {
        admitted: true,
        own_role: ChannelRole::Ranked(Role::None),
        owner_role: Some(ChannelRole::Ranked(owner)),
        grant_level: grant,
        cap,
    }
}

fn decide_on(authority: Authority, verdict: LandVerdict) -> LandStep {
    let mut s = decide(MAIN, "t1", 7, verdict);
    if let LandAction::Decide { authority: a, .. } = &mut s.action {
        *a = authority;
    }
    s
}

fn read(authority: Authority, outcome: ReadOutcome) -> LandStep {
    LandStep::new(LandAction::Read {
        repo: id("r1"),
        actor: ActorLabel("g".to_string()),
        door: ReadDoor::Fetch,
        read_version: Some(7),
        authority,
        outcome,
    })
}

fn cap_set(cap: Role) -> LandStep {
    LandStep::new(LandAction::CapSet {
        repo: id("r1"),
        cap,
    })
}

fn mismatch_at(r: Result<(), TransitionError>, at: usize) {
    match r {
        Err(TransitionError::StateMismatch { step_index, .. }) => assert_eq!(step_index, at),
        other => panic!("expected StateMismatch at {at}, got {other:?}"),
    }
}

const MAIN: &str = "refs/heads/main";
const TAG: &str = "refs/tags/v1";

fn good() -> Vec<LandStep> {
    vec![
        decide(MAIN, "t1", 7, LandVerdict::Allow),
        land(&[(MAIN, "t1")], 7, CasOutcome::Won),
        receipt(MAIN, LandVerdict::Allow),
    ]
}

// These cases exercise the original land transitions. Give each decision an
// empty, complete verification record and translate failure indices back
// to the steps the test authored.
fn replay(trace: &[LandStep], required: &[&str]) -> Result<(), TransitionError> {
    let mut seen = BTreeSet::new();
    let mut projected = Vec::new();
    let mut source_indices = Vec::new();
    for (index, step) in trace.iter().enumerate() {
        if let LandAction::Decide { push, git_ref, .. } = &step.action {
            if seen.insert((push, git_ref)) {
                projected.push(LandStep::new(LandAction::CommitsVerified {
                    push: push.clone(),
                    git_ref: git_ref.clone(),
                    commits: BTreeMap::new(),
                }));
                source_indices.push(index);
            }
        }
        projected.push(step.clone());
        source_indices.push(index);
    }
    check_land_trace(&projected, required).map_err(|mut error| {
        match &mut error {
            TransitionError::IllegalTransition { step_index, .. }
            | TransitionError::StateMismatch { step_index, .. } => {
                *step_index = source_indices[*step_index];
            }
            _ => {}
        }
        error
    })
}

fn illegal_at(r: Result<(), TransitionError>, at: usize) {
    match r {
        Err(TransitionError::IllegalTransition { step_index, .. }) => assert_eq!(step_index, at),
        other => panic!("expected IllegalTransition at {at}, got {other:?}"),
    }
}

fn is_breach(r: Result<(), TransitionError>) {
    assert!(
        matches!(r, Err(TransitionError::CoverageBreach { .. })),
        "expected CoverageBreach, got {r:?}"
    );
}

#[test]
fn good_land_passes() {
    replay(&good(), ALL).unwrap();
}

#[test]
fn good_deny_with_receipt_passes() {
    let t = vec![
        decide(MAIN, "t1", 7, LandVerdict::Deny),
        receipt(MAIN, LandVerdict::Deny),
    ];
    replay(&t, &["decide", "receipt"]).unwrap();
}

#[test]
fn good_lost_cas_is_not_a_land() {
    // A lost swap published nothing, so neither its version nor a deny matters.
    let t = vec![
        decide(MAIN, "t1", 7, LandVerdict::Deny),
        land(&[(MAIN, "t1")], 9, CasOutcome::Lost),
        receipt(MAIN, LandVerdict::Deny),
    ];
    replay(&t, ALL).unwrap();
}

#[test]
fn authority_change_between_decide_and_cas_is_a_state_mismatch() {
    let mut t = good();
    t[1] = land(&[(MAIN, "t1")], 8, CasOutcome::Won);
    match replay(&t, ALL) {
        Err(TransitionError::StateMismatch { step_index, detail }) => {
            assert_eq!(step_index, 1);
            assert!(
                detail.contains("version 7") && detail.contains("at 8"),
                "{detail}"
            );
        }
        other => panic!("expected StateMismatch, got {other:?}"),
    }
}

#[test]
fn land_without_decision_is_illegal() {
    let t = vec![land(&[(MAIN, "t1")], 7, CasOutcome::Won)];
    illegal_at(replay(&t, ALL), 0);
}

#[test]
fn land_after_deny_is_illegal() {
    let t = vec![
        decide(MAIN, "t1", 7, LandVerdict::Deny),
        land(&[(MAIN, "t1")], 7, CasOutcome::Won),
        receipt(MAIN, LandVerdict::Deny),
    ];
    illegal_at(replay(&t, ALL), 1);
}

#[test]
fn landing_an_undecided_tip_is_illegal() {
    let mut t = good();
    t[1] = land(&[(MAIN, "t2")], 7, CasOutcome::Won);
    illegal_at(replay(&t, ALL), 1);
}

#[test]
fn multi_ref_land_needs_every_ref_allowed() {
    let t = vec![
        decide(MAIN, "t1", 7, LandVerdict::Allow),
        decide(TAG, "t1", 7, LandVerdict::Deny),
        land(&[(MAIN, "t1"), (TAG, "t1")], 7, CasOutcome::Won),
        receipt(MAIN, LandVerdict::Allow),
        receipt(TAG, LandVerdict::Deny),
    ];
    illegal_at(replay(&t, ALL), 2);
}

#[test]
fn empty_won_land_is_illegal() {
    let mut t = good();
    t[1] = land(&[], 7, CasOutcome::Won);
    illegal_at(replay(&t, ALL), 1);
}

#[test]
fn duplicate_decision_is_illegal() {
    let mut t = good();
    t.insert(1, decide(MAIN, "t1", 7, LandVerdict::Allow));
    illegal_at(replay(&t, ALL), 1);
}

#[test]
fn receipt_must_match_its_decision() {
    let mut t = good();
    t[2] = receipt(MAIN, LandVerdict::Deny);
    illegal_at(replay(&t, ALL), 2);

    let mut t = good();
    t.push(receipt(MAIN, LandVerdict::Allow));
    illegal_at(replay(&t, ALL), 3);

    let mut t = good();
    t[2] = receipt(TAG, LandVerdict::Allow);
    illegal_at(replay(&t, ALL), 2);
}

/// receipt-omits-evidence, receipt-omits-checks: the record must carry
/// what the decision counted, not merely a matching verdict.
#[test]
fn receipt_must_record_the_evidence_and_checks_counted() {
    for omit_evidence in [true, false] {
        let mut t = good();
        let LandAction::Receipt {
            evidence, checks, ..
        } = &mut t[2].action
        else {
            unreachable!()
        };
        if omit_evidence {
            evidence.clear();
        } else {
            checks.insert(id("unexpected-check"));
        }
        illegal_at(replay(&t, ALL), 2);
    }
}

#[test]
fn a_receipt_without_evidence_fields_does_not_parse() {
    let line = r#"{"schema_version":1,"action":{"type":"receipt","push":"p1","git_ref":"refs/heads/main","verdict":"allow"}}"#;
    assert!(serde_json::from_str::<LandStep>(line).is_err());
}

#[test]
fn deny_without_receipt_is_a_coverage_breach() {
    let t = vec![decide(MAIN, "t1", 7, LandVerdict::Deny)];
    is_breach(replay(&t, &["decide"]));
}

#[test]
fn wrong_schema_version_is_illegal() {
    let mut t = good();
    t[0].schema_version = LAND_SCHEMA_VERSION + 1;
    illegal_at(replay(&t, ALL), 0);
}

#[test]
fn missing_required_kind_and_empty_trace_are_breaches() {
    let t = vec![
        decide(MAIN, "t1", 7, LandVerdict::Deny),
        receipt(MAIN, LandVerdict::Deny),
    ];
    is_breach(replay(&t, ALL));
    is_breach(replay(&[], &[]));
}

#[test]
fn unknown_action_fails_to_parse() {
    let line = r#"{"schema_version":1,"action":{"type":"teleport","push":"p1"}}"#;
    assert!(serde_json::from_str::<LandStep>(line).is_err());
}

#[test]
fn steps_round_trip_through_json() {
    for step in good() {
        let line = serde_json::to_string(&step).unwrap();
        assert_eq!(serde_json::from_str::<LandStep>(&line).unwrap(), step);
    }
}

#[derive(Default)]
struct Collect(Mutex<Vec<LandStep>>);

impl LandTracer for Collect {
    fn record(&self, step: LandStep) {
        self.0.lock().unwrap().push(step);
    }
}

#[test]
fn guard_records_impl_bug_when_the_seam_is_silent() {
    let sink = Arc::new(Collect::default());
    {
        let (_guard, _tracer) = LandGuard::arm(sink.clone(), "land");
    }
    let trace = sink.0.lock().unwrap().clone();
    assert_eq!(
        trace,
        vec![LandStep::new(LandAction::ImplBug {
            seam: "land".to_string()
        })]
    );
    is_breach(replay(&trace, &[]));
}

#[test]
fn guard_is_silent_when_the_seam_records() {
    let sink = Arc::new(Collect::default());
    {
        let (_guard, tracer) = LandGuard::arm(sink.clone(), "land");
        for step in good() {
            tracer.record(step);
        }
    }
    let trace = sink.0.lock().unwrap().clone();
    assert_eq!(trace, good());
    replay(&trace, ALL).unwrap();
}

#[test]
fn guard_reports_the_inner_tracer_enabled_bit() {
    let (_g, on) = LandGuard::arm(Arc::new(Collect::default()), "land");
    assert!(on.enabled());
    let (_g, off) = LandGuard::arm(Arc::new(NoopLandTracer), "land");
    assert!(!off.enabled());
}

// ---- v2: authority inputs -------------------------------------------------

#[test]
fn credited_restates_the_spec_for_every_input() {
    use Role::*;
    let roles = [None, Guest, Member, Admin];
    let channel = || {
        roles
            .into_iter()
            .map(ChannelRole::Ranked)
            .chain([ChannelRole::Writer])
    };
    for admitted in [false, true] {
        for own in channel() {
            for owner in std::iter::once(Option::None).chain(channel().map(Some)) {
                for grant in roles {
                    for cap in roles {
                        let a = Authority::Read {
                            admitted,
                            own_role: own,
                            owner_role: owner,
                            grant_level: grant,
                            cap,
                        };
                        // A writer holds no Git authority: none as the key, and none
                        // as an owner capping a grant. Otherwise
                        // MaxRole(own, MinRole(MinRole(grant, owner), Ceiling)) by rank.
                        let rank = |r: ChannelRole| match r {
                            ChannelRole::Writer => 0,
                            ChannelRole::Ranked(r) => r as u8,
                        };
                        let via = owner.map_or(0, |o| (grant as u8).min(rank(o)).min(cap as u8));
                        let want = if !admitted || own == ChannelRole::Writer {
                            0
                        } else {
                            rank(own).max(via)
                        };
                        assert_eq!(a.credited() as u8, want, "{a:?}");
                    }
                }
            }
        }
    }
    assert_eq!(Authority::Unavailable.credited(), None);
}

#[test]
fn an_allow_through_a_grant_over_the_cap_is_illegal() {
    let control = vec![
        decide_on(
            agent(Role::Admin, Role::Member, Role::Member),
            LandVerdict::Allow,
        ),
        land(&[(MAIN, "t1")], 7, CasOutcome::Won),
        receipt(MAIN, LandVerdict::Allow),
    ];
    replay(&control, ALL).unwrap();
    for over in [
        agent(Role::Admin, Role::Member, Role::Guest), // cap
        agent(Role::Guest, Role::Member, Role::Admin), // owner
        agent(Role::Admin, Role::Guest, Role::Admin),  // grant
        Authority::Unavailable,
    ] {
        let mut t = control.clone();
        t[0] = decide_on(over, LandVerdict::Allow);
        illegal_at(replay(&t, ALL), 0);
    }
}

#[test]
fn own_role_carries_a_land_whatever_the_cap() {
    let a = Authority::Read {
        admitted: true,
        own_role: ChannelRole::Ranked(Role::Member),
        owner_role: Some(ChannelRole::Ranked(Role::Admin)),
        grant_level: Role::Admin,
        cap: Role::None,
    };
    let t = vec![
        decide_on(a, LandVerdict::Allow),
        land(&[(MAIN, "t1")], 7, CasOutcome::Won),
        receipt(MAIN, LandVerdict::Allow),
    ];
    replay(&t, ALL).unwrap();
}

#[test]
fn an_unadmitted_key_or_owner_credits_nothing() {
    let t = vec![
        decide_on(
            Authority::Read {
                admitted: false,
                own_role: ChannelRole::Ranked(Role::Admin),
                owner_role: None,
                grant_level: Role::None,
                cap: Role::Admin,
            },
            LandVerdict::Allow,
        ),
        receipt(MAIN, LandVerdict::Allow),
    ];
    illegal_at(replay(&t, &["decide"]), 0);
}

#[test]
fn a_decision_after_a_cap_write_must_read_that_cap() {
    let fresh = vec![
        cap_set(Role::Guest),
        decide_on(
            agent(Role::Admin, Role::Member, Role::Guest),
            LandVerdict::Deny,
        ),
        receipt(MAIN, LandVerdict::Deny),
        read(
            agent(Role::Admin, Role::Member, Role::Guest),
            ReadOutcome::Shown,
        ),
    ];
    replay(&fresh, &["decide", "read", "cap_set"]).unwrap();
    // A stale ceiling, even on a deny or a read, is a mismatch.
    let mut stale = fresh.clone();
    stale[1] = decide_on(
        agent(Role::Admin, Role::Member, Role::Admin),
        LandVerdict::Deny,
    );
    mismatch_at(replay(&stale, &["decide"]), 1);
    let mut stale = fresh;
    stale[3] = read(
        agent(Role::Admin, Role::Member, Role::Member),
        ReadOutcome::Shown,
    );
    mismatch_at(replay(&stale, &["read"]), 3);
}

#[test]
fn a_read_is_shown_only_to_a_reader_and_refused_only_to_a_non_reader() {
    let guest = agent(Role::Admin, Role::Guest, Role::Guest);
    let nobody = agent(Role::None, Role::Guest, Role::Admin);
    replay(&[read(guest, ReadOutcome::Shown)], &["read"]).unwrap();
    replay(&[read(nobody, ReadOutcome::Refused)], &["read"]).unwrap();
    replay(
        &[read(Authority::Unavailable, ReadOutcome::Refused)],
        &["read"],
    )
    .unwrap();
    replay(&[read(guest, ReadOutcome::Moved)], &["read"]).unwrap();
    illegal_at(replay(&[read(nobody, ReadOutcome::Shown)], &["read"]), 0);
    illegal_at(
        replay(
            &[read(Authority::Unavailable, ReadOutcome::Shown)],
            &["read"],
        ),
        0,
    );
    mismatch_at(replay(&[read(guest, ReadOutcome::Refused)], &["read"]), 0);
    let mut unheld = read(guest, ReadOutcome::Shown);
    if let LandAction::Read { read_version, .. } = &mut unheld.action {
        *read_version = Option::None;
    }
    illegal_at(replay(&[unheld], &["read"]), 0);
}

#[test]
fn a_missing_read_is_a_coverage_breach() {
    is_breach(replay(&good(), &["decide", "read"]));
    is_breach(replay(
        &[LandStep::new(LandAction::ImplBug {
            seam: "git_read".into(),
        })],
        &[],
    ));
}

#[test]
fn authority_fields_are_required_on_the_wire() {
    let step = decide_on(
        agent(Role::Admin, Role::Member, Role::Admin),
        LandVerdict::Deny,
    );
    let v = serde_json::to_value(&step).unwrap();
    assert!(
        serde_json::from_value::<LandStep>(v.clone()).is_ok(),
        "control must parse"
    );
    let mut gone = v.clone();
    gone["action"].as_object_mut().unwrap().remove("authority");
    assert!(
        serde_json::from_value::<LandStep>(gone).is_err(),
        "authority"
    );
    let mut gone = v.clone();
    gone["action"].as_object_mut().unwrap().remove("command");
    assert!(serde_json::from_value::<LandStep>(gone).is_err(), "command");
    // `writer` is a channel role: it parses as the key's or owner's role,
    // never as a grant level or a ceiling, which are ranked.
    for field in ["own_role", "owner_role"] {
        let mut w = v.clone();
        w["action"]["authority"][field] = "writer".into();
        let parsed: LandStep = serde_json::from_value(w).expect(field);
        assert_eq!(
            serde_json::to_value(&parsed).unwrap()["action"]["authority"][field],
            "writer"
        );
    }
    for field in ["grant_level", "cap"] {
        let mut w = v.clone();
        w["action"]["authority"][field] = "writer".into();
        assert!(serde_json::from_value::<LandStep>(w).is_err(), "{field}");
    }
    for field in ["admitted", "own_role", "owner_role", "grant_level", "cap"] {
        let mut gone = v.clone();
        gone["action"]["authority"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(serde_json::from_value::<LandStep>(gone).is_err(), "{field}");
    }
    let r = serde_json::to_value(read(Authority::Unavailable, ReadOutcome::Refused)).unwrap();
    assert!(
        serde_json::from_value::<LandStep>(r.clone()).is_ok(),
        "read control must parse"
    );
    let mut gone = r;
    gone["action"]
        .as_object_mut()
        .unwrap()
        .remove("read_version");
    assert!(
        serde_json::from_value::<LandStep>(gone).is_err(),
        "read_version"
    );
}

#[test]
fn an_admin_operation_through_a_member_capped_grant_is_illegal() {
    use Role::*;
    let push = |create, delete, fast_forward, is_branch, admin_push| Command::Push {
        create,
        delete,
        fast_forward,
        is_branch,
        admin_push,
    };
    let capped = agent(Admin, Admin, Member);
    let full = agent(Admin, Admin, Admin);
    for (name, cmd) in [
        ("delete", push(false, true, false, true, false)),
        // A delete is admin-only whatever the emitter says of its ancestry.
        (
            "delete marked fast-forward",
            push(false, true, true, true, false),
        ),
        ("force", push(false, false, false, true, false)),
        ("tag move", push(false, false, true, false, false)),
        ("admin-push rule", push(false, false, true, true, true)),
        ("settings", Command::Settings),
    ] {
        let t = |a| {
            vec![
                decide_cmd(a, cmd, LandVerdict::Allow),
                land(&[(MAIN, "t1")], 7, CasOutcome::Won),
                receipt(MAIN, LandVerdict::Allow),
            ]
        };
        replay(&t(full), ALL).unwrap_or_else(|e| panic!("{name} control: {e:?}"));
        illegal_at(replay(&t(capped), ALL), 0);
    }
    // The same capped grant may still create a ref or fast-forward a branch.
    for cmd in [FF, push(true, false, false, false, false)] {
        let t = vec![
            decide_cmd(capped, cmd, LandVerdict::Allow),
            land(&[(MAIN, "t1")], 7, CasOutcome::Won),
            receipt(MAIN, LandVerdict::Allow),
        ];
        replay(&t, ALL).unwrap();
    }
    // A decision whose command was never read allows nothing, even to an admin.
    let t = vec![
        decide_cmd(full, Command::Unavailable, LandVerdict::Allow),
        receipt(MAIN, LandVerdict::Allow),
    ];
    illegal_at(replay(&t, &["decide"]), 0);
}
