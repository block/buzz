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

fn requirement(check: &str, context: CheckContext) -> CheckRequirement {
    CheckRequirement {
        check: check.into(),
        producer: Some(ActorLabel("ci".into())),
        context,
    }
}

fn statement(seq: u64, run: u64, status: CheckStatus, rule: &CheckRequirement) -> CheckStatement {
    CheckStatement {
        seq,
        producer: rule.producer.clone().expect("statement needs a producer"),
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
            new_tip: id("merge"),
            actor: ActorLabel("alice".into()),
            read_version: version,
            verdict,
            valid_until: None,
            evidence: BTreeSet::new(),
            checks: checks.clone(),
            check_snapshot: Some(CheckSnapshot {
                community: id("community"),
                head: id("head"),
                base: id("base"),
                requirements: requirements.to_vec(),
                statements: statements.to_vec(),
            }),
        }),
        LandStep::new(LandAction::Receipt {
            push: id("push"),
            git_ref: MAIN.into(),
            verdict,
            evidence: BTreeSet::new(),
            checks,
        }),
    ]
}

fn snapshot(trace: &mut [LandStep]) -> &mut CheckSnapshot {
    trace
        .iter_mut()
        .find_map(|step| match &mut step.action {
            LandAction::Decide { check_snapshot, .. } => check_snapshot.as_mut(),
            _ => None,
        })
        .expect("test has a decision snapshot")
}

fn set_counted(trace: &mut [LandStep], counted: &[&str]) {
    for step in trace {
        match &mut step.action {
            LandAction::Decide { checks, .. } | LandAction::Receipt { checks, .. } => {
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
        &statements,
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
        &statements,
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
fn terminal_is_final_and_duplicate_results_do_not_move_credit() {
    let rule = requirement("integration", CheckContext::Commit);
    let passed = statement(24, 1, CheckStatus::Passed, &rule);
    let pending = statement(25, 1, CheckStatus::Pending, &rule);
    let duplicate = statement(26, 1, CheckStatus::Passed, &rule);
    let statements = [passed.clone(), pending.clone(), duplicate.clone()];
    let mut trace = vec![
        admitted(5, &passed),
        admitted(7, &pending),
        admitted(8, &duplicate),
    ];
    trace.extend(decision(
        8,
        LandVerdict::Allow,
        &[rule],
        &statements,
        &["24"],
    ));
    fixture("terminal_control", &trace, REQUIRED).unwrap();

    let mut repeated = trace.clone();
    repeated.insert(1, admitted(6, &passed));
    rejects("bad_replay_admitted", &repeated, "check 24 admitted twice");

    let mut conflicting = duplicate;
    conflicting.status = CheckStatus::Failed;
    let mut undo = trace.clone();
    undo[2] = admitted(8, &conflicting);
    rejects(
        "bad_terminal_undone",
        &undo,
        "conflicting terminal check status",
    );

    set_counted(&mut trace, &["26"]);
    rejects(
        "bad_duplicate_moves_credit",
        &trace,
        "counted checks differ from current passing runs",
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

        if context == CheckContext::Target {
            snapshot(&mut trace).base = id("advanced");
        } else if let LandAction::Decide { new_tip, .. } = &mut trace[1].action {
            *new_tip = id("different-merge");
        }
        rejects(
            fault,
            &trace,
            "counted checks differ from current passing runs",
        );
    }
}

#[test]
fn legacy_checks_use_the_newest_audit_sequence_until_signed_history_exists() {
    let rule = requirement("integration", CheckContext::Commit);
    let mut pass = statement(24, 1, CheckStatus::Passed, &rule);
    let mut fail = statement(25, 1, CheckStatus::Failed, &rule);
    pass.run = CheckRun::Legacy;
    fail.run = CheckRun::Legacy;
    let statements = [pass.clone(), fail.clone()];
    let mut trace = vec![admitted(6, &pass), admitted(7, &fail)];
    trace.extend(decision(
        7,
        LandVerdict::Deny,
        std::slice::from_ref(&rule),
        &statements,
        &[],
    ));
    fixture("legacy_control", &trace, REQUIRED).unwrap();

    set_counted(&mut trace, &["24"]);
    rejects(
        "bad_first_pass_wins",
        &trace,
        "counted checks differ from current passing runs",
    );

    let mut history = statements.to_vec();
    history.push(statement(1, 0, CheckStatus::Passed, &rule));
    // This snapshot bootstraps pre-capture audit history.
    let signed = decision(8, LandVerdict::Allow, &[rule], &history, &["1"]);
    fixture(
        "signed_over_legacy_control",
        &signed,
        &["decide", "receipt"],
    )
    .unwrap();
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

    rule.producer = None;
    let required = &["decide", "receipt"];
    let mut trace = decision(7, LandVerdict::Deny, &[rule], &[pending], &[]);
    fixture("untrusted_requirement_control", &trace, required).unwrap();
    let mut missing_producer = serde_json::to_value(&trace[0]).unwrap();
    let wire_rule = &mut missing_producer["action"]["check_snapshot"]["requirements"][0];
    assert!(wire_rule
        .as_object_mut()
        .unwrap()
        .remove("producer")
        .unwrap()
        .is_null());
    assert!(serde_json::from_value::<LandStep>(missing_producer).is_err());

    if let LandAction::Decide { verdict, .. } = &mut trace[0].action {
        *verdict = LandVerdict::Allow;
    }
    assert!(matches!(
        fixture("bad_allow_without_trusted_producer", &trace, required),
        Err(TransitionError::IllegalTransition { step_index: 0, detail })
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
        &[pass.clone(), pending.clone()],
        &[],
    ));
    trace.push(admitted(7, &pending));
    fixture("out_of_order_emit_control", &trace, REQUIRED).unwrap();

    if let LandAction::EvidenceAdmitted { repo_version, .. } = &mut trace[3].action {
        *repo_version = 8;
    }
    assert!(matches!(
        fixture("bad_future_admission", &trace, REQUIRED),
        Err(TransitionError::StateMismatch { step_index: 1, detail })
            if detail.contains("check 25 admitted after decision snapshot")
    ));

    let mut omitted = vec![admitted(6, &pass)];
    omitted.extend(decision(7, LandVerdict::Allow, &[rule], &[pass], &["24"]));
    omitted.push(admitted(7, &pending));
    assert!(matches!(
        fixture("bad_snapshot_omits_pending", &omitted, REQUIRED),
        Err(TransitionError::StateMismatch { step_index: 1, detail })
            if detail.contains("visible admitted check 25 missing from snapshot")
    ));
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
fn missing_snapshot_is_explicit_and_only_for_a_denial() {
    let mut trace = decision(7, LandVerdict::Deny, &[], &[], &[]);
    let LandAction::Decide { check_snapshot, .. } = &mut trace[0].action else {
        unreachable!();
    };
    *check_snapshot = None;
    let required = &["decide", "receipt"];
    fixture("early_deny_control", &trace, required).unwrap();

    let mut without_field = serde_json::to_value(&trace[0]).unwrap();
    without_field["action"]
        .as_object_mut()
        .unwrap()
        .remove("check_snapshot");
    assert!(serde_json::from_value::<LandStep>(without_field).is_err());

    if let LandAction::Decide { verdict, .. } = &mut trace[0].action {
        *verdict = LandVerdict::Allow;
    }
    assert!(matches!(
        fixture("bad_allow_without_snapshot", &trace, required),
        Err(TransitionError::IllegalTransition { step_index: 0, detail })
            if detail.contains("has no check snapshot")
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
