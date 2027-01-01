//! Each seeded fault has a replay control and a committed trace that fails for
//! the named rule. The receipt always agrees with the decision except when
//! testing the receipt itself.

use std::sync::{Arc, Mutex};

use buzz_conformance::git_land::{
    CheckContext, CheckRequirement, CheckRun, CheckStatement, CheckStatus, CheckSubject, LandGuard,
    LandTracer,
};

use super::*;

const REQUIRED: &[&str] = &["evidence_admitted", "decide", "receipt"];

/// `alice` pushes as a direct member of the bound channel, so every allow
/// below is judged by its checks, not by its role.
const MEMBER: Authority = Authority::Read {
    admitted: true,
    own_role: ChannelRole::Ranked(Role::Member),
    owner_role: None,
    grant_level: Role::None,
    cap: Role::Admin,
};

fn requirement(check: &str, context: CheckContext) -> CheckRequirement {
    CheckRequirement {
        check: check.into(),
        producers: BTreeSet::from([ActorLabel("ci".into())]),
        context,
    }
}

fn statement(seq: u64, run: u64, status: CheckStatus, rule: &CheckRequirement) -> CheckStatement {
    CheckStatement {
        seq,
        producer: rule
            .producers
            .first()
            .expect("statement needs a producer")
            .clone(),
        check: rule.check.clone(),
        subject: CheckSubject {
            community: id("community"),
            repo: id("r1"),
            git_ref: MAIN.into(),
            head: id("head"),
            base: id("base"),
            context: rule.context,
            merge_oid: (rule.context == CheckContext::Merge).then(|| id("merge")),
        },
        run: CheckRun::Signed { run },
        status,
    }
}

fn admitted(repo_version: u64, statement: &CheckStatement) -> LandStep {
    LandStep::new(LandAction::EvidenceAdmitted {
        statement: statement.clone(),
        repo_version,
    })
}

fn decision(
    version: u64,
    verdict: LandVerdict,
    requirements: &[CheckRequirement],
    statements: &[CheckStatement],
    checks: &[&str],
) -> Vec<LandStep> {
    let checks = ids(checks);
    vec![
        LandStep::new(LandAction::Decide {
            push: id("push"),
            repo: id("r1"),
            git_ref: MAIN.into(),
            new_tip: id(
                if requirements
                    .iter()
                    .any(|r| r.context == CheckContext::Merge)
                {
                    "merge"
                } else {
                    "head"
                },
            ),
            actor: ActorLabel("alice".into()),
            read_version: version,
            verdict,
            valid_until: None,
            evidence: BTreeSet::new(),
            counted_checks: checks.clone(),
            checks: Checks::Read {
                community: id("community"),
                base: id("base"),
                requirements: requirements.to_vec(),
                statements: statements.to_vec(),
            },
            authority: MEMBER,
            command: FF,
            signatures: SignatureDecision::Read {
                introduced: BTreeSet::new(),
                walk_complete: true,
                requires_signed: false,
                status: SignatureStatus::AllSigned,
                signers: BTreeSet::new(),
                approval_actors: BTreeMap::new(),
                owners: BTreeMap::new(),
            },
        }),
        LandStep::new(LandAction::Receipt {
            push: id("push"),
            git_ref: MAIN.into(),
            verdict,
            evidence: BTreeSet::new(),
            checks,
            signers: BTreeSet::new(),
            signatures_complete: true,
        }),
    ]
}

fn set_counted(trace: &mut [LandStep], counted: &[&str]) {
    for step in trace {
        match &mut step.action {
            LandAction::Decide {
                counted_checks: checks,
                ..
            }
            | LandAction::Receipt { checks, .. } => {
                *checks = ids(counted);
            }
            _ => {}
        }
    }
}

fn fixture(name: &str, steps: &[LandStep], required: &[&str]) -> Result<(), TransitionError> {
    check_land_trace(
        &committed(&format!("git_checks_{name}.jsonl"), steps),
        required,
    )
}

fn rejects(name: &str, steps: &[LandStep], reason: &str) {
    let result = fixture(name, steps, REQUIRED);
    match result {
        Err(TransitionError::IllegalTransition { detail, .. }) => {
            assert!(detail.contains(reason), "{name}: {detail}");
        }
        other => panic!("{name}: expected illegal transition, got {other:?}"),
    }
}

#[test]
fn rerun_with_late_completion_does_not_change_lint() {
    let integration = requirement("integration", CheckContext::Target);
    let lint = requirement("lint", CheckContext::Commit);
    let statements = [
        statement(21, 1, CheckStatus::Passed, &lint),
        statement(22, 2, CheckStatus::Pending, &integration),
        statement(23, 1, CheckStatus::Passed, &integration),
    ];
    let mut trace = vec![
        admitted(5, &statements[0]),
        admitted(6, &statements[1]),
        admitted(7, &statements[2]),
    ];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        &[integration, lint],
        &statements[..2],
        &["21"],
    ));
    fixture("late_run_control", &trace, REQUIRED).unwrap();

    let mut stale = trace.clone();
    set_counted(&mut stale, &["21", "23"]);
    rejects(
        "bad_late_run_counts",
        &stale,
        "counted checks differ from current passing runs",
    );
    set_counted(&mut trace, &[]);
    rejects(
        "bad_rerun_supersedes_other_check",
        &trace,
        "counted checks differ from current passing runs",
    );
}

#[test]
fn signed_run_order_is_independent_of_admission_order() {
    let rule = requirement("integration", CheckContext::Commit);
    let statements = [
        statement(24, 3, CheckStatus::Passed, &rule),
        statement(25, 2, CheckStatus::Passed, &rule),
    ];
    let mut trace = vec![admitted(6, &statements[0]), admitted(7, &statements[1])];
    trace.extend(decision(
        7,
        LandVerdict::Allow,
        &[rule],
        &statements[..1],
        &["24"],
    ));
    fixture("signed_order_control", &trace, REQUIRED).unwrap();

    set_counted(&mut trace, &["25"]);
    rejects(
        "bad_arrival_picks_run",
        &trace,
        "counted checks differ from current passing runs",
    );
}

#[test]
fn terminal_is_final_and_replays_must_not_be_admitted() {
    let rule = requirement("integration", CheckContext::Commit);
    let pending = statement(24, 1, CheckStatus::Pending, &rule);
    let passed = statement(25, 1, CheckStatus::Passed, &rule);
    let mut trace = vec![admitted(5, &pending), admitted(7, &passed)];
    trace.extend(decision(
        7,
        LandVerdict::Allow,
        &[rule],
        &[pending.clone(), passed.clone()],
        &["25"],
    ));
    fixture("terminal_control", &trace, REQUIRED).unwrap();

    let mut repeated = trace.clone();
    repeated.insert(1, admitted(6, &pending));
    rejects("bad_replay_admitted", &repeated, "check 24 admitted twice");

    let mut duplicate = passed.clone();
    duplicate.seq = 26;
    let mut repeated = trace.clone();
    repeated.push(admitted(8, &duplicate));
    rejects(
        "bad_duplicate_admitted",
        &repeated,
        "duplicate terminal check status",
    );

    let mut conflicting = duplicate;
    conflicting.status = CheckStatus::Failed;
    let mut undo = trace.clone();
    undo.push(admitted(8, &conflicting));
    rejects(
        "bad_terminal_undone",
        &undo,
        "conflicting terminal check status",
    );

    let mut late_pending = pending;
    late_pending.seq = 26;
    // The late pending gets emitted first, but its audit sequence gives the
    // true order. Remove the original pending so this isolates terminal finality.
    let late = [admitted(8, &late_pending), admitted(7, &passed)];
    rejects(
        "bad_pending_after_terminal",
        &late,
        "pending admitted after terminal",
    );
}

#[test]
fn target_and_merge_bind_all_subject_fields() {
    for (context, control, fault) in [
        (
            CheckContext::Target,
            "target_control",
            "bad_check_any_target",
        ),
        (
            CheckContext::Merge,
            "merge_control",
            "bad_merge_oid_ignored",
        ),
    ] {
        let rule = requirement("integration", context);
        let passed = statement(24, 1, CheckStatus::Passed, &rule);
        let mut trace = vec![admitted(7, &passed)];
        trace.extend(decision(
            7,
            LandVerdict::Allow,
            &[rule],
            std::slice::from_ref(&passed),
            &["24"],
        ));
        fixture(control, &trace, REQUIRED).unwrap();

        if let LandAction::Decide {
            new_tip,
            checks: Checks::Read { base, .. },
            ..
        } = &mut trace[1].action
        {
            if context == CheckContext::Target {
                *base = id("advanced");
            } else {
                *new_tip = id("different-merge");
            }
        }
        rejects(
            fault,
            &trace,
            "counted checks differ from current passing runs",
        );
    }
}

#[test]
fn legacy_checks_follow_audit_order_until_a_signed_run() {
    let rule = requirement("integration", CheckContext::Commit);
    let mut pass = statement(24, 1, CheckStatus::Passed, &rule);
    let mut fail = statement(25, 1, CheckStatus::Failed, &rule);
    pass.run = CheckRun::Legacy;
    fail.run = CheckRun::Legacy;
    let mut trace = vec![admitted(6, &pass), admitted(7, &fail)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        &[fail],
        &[],
    ));
    fixture("legacy_control", &trace, REQUIRED).unwrap();

    set_counted(&mut trace, &["24"]);
    assert!(matches!(
        fixture("bad_first_pass_wins", &trace, REQUIRED),
        Err(TransitionError::IllegalTransition { detail, .. })
            if detail.contains("counted checks differ from current passing runs")
    ));

    let signed = statement(26, 1, CheckStatus::Passed, &rule);
    let mut trace = vec![admitted(8, &signed)];
    trace.extend(decision(8, LandVerdict::Allow, &[rule], &[signed], &["26"]));
    fixture("signed_over_legacy_control", &trace, REQUIRED).unwrap();
    pass.status = CheckStatus::Pending;
    trace.push(admitted(9, &pass));
    rejects(
        "bad_legacy_pending",
        &trace,
        "invalid legacy check statement",
    );
}

#[test]
fn an_allow_requires_the_named_producer() {
    let rule = requirement("integration", CheckContext::Commit);
    let mut passed = statement(24, 1, CheckStatus::Passed, &rule);
    passed.producer = ActorLabel("different-ci".into());
    let mut trace = vec![admitted(7, &passed)];
    trace.extend(decision(7, LandVerdict::Deny, &[rule], &[passed], &[]));
    fixture("wrong_producer_control", &trace, REQUIRED).unwrap();

    if let LandAction::Decide { verdict, .. } = &mut trace[1].action {
        *verdict = LandVerdict::Allow;
    }
    rejects(
        "bad_allow_wrong_producer",
        &trace,
        "allowed with unmet checks",
    );
}

#[test]
fn empty_counted_checks_cannot_hide_an_unmet_requirement() {
    let mut rule = requirement("integration", CheckContext::Target);
    let pending = statement(24, 1, CheckStatus::Pending, &rule);
    let mut trace = vec![admitted(7, &pending)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&pending),
        &[],
    ));
    fixture("pending_only_control", &trace, REQUIRED).unwrap();
    if let LandAction::Decide { verdict, .. } = &mut trace[1].action {
        *verdict = LandVerdict::Allow;
    }
    rejects(
        "bad_allow_pending_only",
        &trace,
        "allowed with unmet checks",
    );

    rule.producers.clear();
    let required = &["decide", "receipt"];
    let mut trace = decision(7, LandVerdict::Deny, &[rule], &[pending], &[]);
    fixture("untrusted_requirement_control", &trace, required).unwrap();
    let mut missing_producer = serde_json::to_value(&trace[0]).unwrap();
    let wire_rule = &mut missing_producer["action"]["checks"]["requirements"][0];
    assert_eq!(
        wire_rule
            .as_object_mut()
            .unwrap()
            .remove("producers")
            .unwrap(),
        serde_json::json!([])
    );
    assert!(serde_json::from_value::<LandStep>(missing_producer).is_err());

    if let LandAction::Decide { verdict, .. } = &mut trace[0].action {
        *verdict = LandVerdict::Allow;
    }
    assert!(matches!(
        fixture("bad_allow_without_trusted_producer", &trace, required),
        Err(TransitionError::IllegalTransition { step_index: 1, detail })
            if detail.contains("allowed with unmet checks")
    ));
}

#[test]
fn admission_version_fences_snapshot_despite_emit_order() {
    let rule = requirement("integration", CheckContext::Commit);
    let pass = statement(24, 1, CheckStatus::Passed, &rule);
    let pending = statement(25, 2, CheckStatus::Pending, &rule);
    let mut trace = vec![admitted(6, &pass)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&pending),
        &[],
    ));
    trace.push(admitted(7, &pending));
    fixture("out_of_order_emit_control", &trace, REQUIRED).unwrap();

    if let LandAction::EvidenceAdmitted { repo_version, .. } = &mut trace[3].action {
        *repo_version = 8;
    }
    assert!(matches!(
        fixture("bad_future_admission", &trace, REQUIRED),
        Err(TransitionError::StateMismatch { step_index: 2, detail })
            if detail.contains("check 25 admitted after decision snapshot")
    ));

    let mut omitted = vec![admitted(6, &pass)];
    omitted.extend(decision(7, LandVerdict::Allow, &[rule], &[pass], &["24"]));
    omitted.push(admitted(7, &pending));
    assert!(matches!(
        fixture("bad_snapshot_omits_pending", &omitted, REQUIRED),
        Err(TransitionError::StateMismatch { step_index: 2, detail })
            if detail.contains("visible admitted check 25 missing from snapshot")
    ));
}

#[test]
fn merge_reruns_ignore_the_signed_pr_head() {
    let rule = requirement("integration", CheckContext::Merge);
    let pass = statement(24, 1, CheckStatus::Passed, &rule);
    let mut pending = statement(25, 2, CheckStatus::Pending, &rule);
    pending.subject.head = id("another-pr-head");

    let mut trace = vec![admitted(6, &pass), admitted(7, &pending)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        &[pending.clone()],
        &[],
    ));
    fixture("merge_head_provenance_control", &trace, REQUIRED).unwrap();

    let mut omitted = vec![admitted(6, &pass), admitted(7, &pending)];
    omitted.extend(decision(7, LandVerdict::Allow, &[rule], &[pass], &["24"]));
    assert!(matches!(
        fixture("bad_merge_head_partitions_runs", &omitted, REQUIRED),
        Err(TransitionError::StateMismatch { step_index: 3, detail })
            if detail.contains("visible admitted check 25 missing from snapshot")
    ));
}

#[test]
fn only_reporting_producers_can_veto_a_required_check() {
    let mut rule = requirement("integration", CheckContext::Commit);
    let pass = statement(24, 1, CheckStatus::Passed, &rule);
    let new_key = ActorLabel("rotating-ci".into());
    rule.producers.insert(new_key.clone());

    let mut rotating = vec![admitted(6, &pass)];
    rotating.extend(decision(
        6,
        LandVerdict::Allow,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&pass),
        &["24"],
    ));
    fixture("rotating_producer_control", &rotating, REQUIRED).unwrap();

    for (status, control, fault) in [
        (
            CheckStatus::Pending,
            "producer_pending_control",
            "bad_ignore_producer_pending",
        ),
        (
            CheckStatus::Failed,
            "producer_failed_control",
            "bad_ignore_producer_failed",
        ),
    ] {
        let mut other = statement(25, 1, status, &rule);
        other.producer = new_key.clone();
        let mut both_reported = vec![admitted(6, &pass), admitted(7, &other)];
        both_reported.extend(decision(
            7,
            LandVerdict::Deny,
            std::slice::from_ref(&rule),
            &[pass.clone(), other],
            &["24"],
        ));
        fixture(control, &both_reported, REQUIRED).unwrap();

        if let LandAction::Decide { verdict, .. } = &mut both_reported[2].action {
            *verdict = LandVerdict::Allow;
        }
        rejects(fault, &both_reported, "allowed with unmet checks");
    }

    rule.producers.remove(&new_key);
    let mut failed = statement(25, 1, CheckStatus::Failed, &rule);
    failed.producer = new_key;
    let mut pinned = vec![admitted(6, &pass), admitted(7, &failed)];
    pinned.extend(decision(7, LandVerdict::Allow, &[rule], &[pass], &["24"]));
    fixture("pinned_producer_control", &pinned, REQUIRED).unwrap();
}

#[test]
fn receipt_must_record_actual_counted_checks() {
    let rule = requirement("integration", CheckContext::Commit);
    let pass = statement(24, 1, CheckStatus::Passed, &rule);
    let mut trace = vec![admitted(7, &pass)];
    trace.extend(decision(7, LandVerdict::Allow, &[rule], &[pass], &["24"]));
    fixture("receipt_control", &trace, REQUIRED).unwrap();

    if let LandAction::Receipt { checks, .. } = &mut trace[2].action {
        *checks = ids(&["25"]);
    }
    rejects(
        "bad_mismatched_receipt",
        &trace,
        "does not record the checks relied on",
    );
}

#[test]
fn unavailable_check_inputs_are_required_on_the_wire_and_only_for_a_denial() {
    let mut trace = decision(7, LandVerdict::Deny, &[], &[], &[]);
    let LandAction::Decide { checks, .. } = &mut trace[0].action else {
        unreachable!();
    };
    *checks = Checks::Unavailable;
    let required = &["decide", "receipt"];
    fixture("early_deny_control", &trace, required).unwrap();

    let mut without_field = serde_json::to_value(&trace[0]).unwrap();
    without_field["action"]
        .as_object_mut()
        .unwrap()
        .remove("checks");
    assert!(serde_json::from_value::<LandStep>(without_field).is_err());

    if let LandAction::Decide { verdict, .. } = &mut trace[0].action {
        *verdict = LandVerdict::Allow;
    }
    assert!(matches!(
        fixture("bad_allow_without_snapshot", &trace, required),
        Err(TransitionError::IllegalTransition { step_index: 1, detail })
            if detail.contains("has unavailable check inputs")
    ));
}

#[derive(Default)]
struct Capture(Mutex<Vec<LandStep>>);

impl LandTracer for Capture {
    fn record(&self, step: LandStep) {
        self.0.lock().unwrap().push(step);
    }
}

#[test]
fn an_armed_admission_seam_without_an_action_fails() {
    let capture = Arc::new(Capture::default());
    {
        let (_guard, _tracer) = LandGuard::arm(capture.clone(), "git_check_admission");
    }
    let trace = capture.0.lock().unwrap();
    assert!(matches!(
        fixture("bad_admission_coverage", &trace, &["evidence_admitted"]),
        Err(TransitionError::CoverageBreach { detail })
            if detail.contains("git_check_admission exited without recording a step")
    ));
}

#[test]
fn snapshot_shape_and_admission_bounds_are_checked() {
    let rule = requirement("integration", CheckContext::Commit);
    let pass = statement(24, 1, CheckStatus::Passed, &rule);
    let pending = statement(25, 2, CheckStatus::Pending, &rule);

    // One current run per producer: a snapshot can't carry run 1's pass
    // beside run 2's pending and count the pass.
    let mut trace = vec![admitted(6, &pass), admitted(7, &pending)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&pending),
        &[],
    ));
    fixture("current_run_only_control", &trace, REQUIRED).unwrap();
    let mut two_runs = vec![admitted(6, &pass), admitted(7, &pending)];
    two_runs.extend(decision(
        7,
        LandVerdict::Allow,
        std::slice::from_ref(&rule),
        &[pass.clone(), pending.clone()],
        &["24"],
    ));
    assert!(matches!(
        fixture("bad_snapshot_two_runs", &two_runs, REQUIRED),
        Err(TransitionError::StateMismatch { detail, .. })
            if detail.contains("more than one run for a producer")
    ));

    // Signed outranks legacy: a stored legacy pass can't stand in for a
    // visible signed failure.
    let failed = statement(26, 1, CheckStatus::Failed, &rule);
    let mut legacy = statement(30, 1, CheckStatus::Passed, &rule);
    legacy.run = CheckRun::Legacy;
    let mut trace = vec![admitted(8, &failed), admitted(9, &legacy)];
    trace.extend(decision(
        9,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&failed),
        &[],
    ));
    fixture("signed_failure_over_legacy_control", &trace, REQUIRED).unwrap();
    let mut trace = vec![admitted(8, &failed)];
    trace.extend(decision(
        8,
        LandVerdict::Allow,
        std::slice::from_ref(&rule),
        &[legacy],
        &["30"],
    ));
    assert!(matches!(
        fixture("bad_legacy_outranks_signed", &trace, REQUIRED),
        Err(TransitionError::StateMismatch { detail, .. })
            if detail.contains("visible admitted check 26 missing from snapshot")
    ));

    // The wire's run range, at both ends.
    for (name, run) in [("bad_run_zero", 0), ("bad_run_past_2_53", 1 << 53)] {
        let mut trace = vec![
            admitted(6, &pass),
            admitted(7, &statement(25, run, CheckStatus::Pending, &rule)),
        ];
        trace.extend(decision(
            7,
            LandVerdict::Allow,
            std::slice::from_ref(&rule),
            std::slice::from_ref(&pass),
            &["24"],
        ));
        rejects(name, &trace, "signed check run is out of range");
    }

    // One admission per repo version: the version is the snapshot cut.
    let lint = requirement("lint", CheckContext::Commit);
    let other = statement(27, 1, CheckStatus::Passed, &lint);
    let mut trace = vec![admitted(6, &pass), admitted(6, &other)];
    trace.extend(decision(
        7,
        LandVerdict::Allow,
        std::slice::from_ref(&rule),
        std::slice::from_ref(&pass),
        &["24"],
    ));
    rejects(
        "bad_shared_repo_version",
        &trace,
        "two check admissions at repo version 6",
    );
}
