use super::*;
use buzz_conformance::git_land::CommitVerification;

/// Bob pushes a commit signed by Alice's registered agent. Only Dana's
/// approval counts. Keep Alice's approval candidate so omission of the
/// signer exclusion is observable.
fn signed_push() -> Vec<LandStep> {
    let agent = ActorLabel("alice-agent".into());
    let owner = ActorLabel("alice-owner-agent".into());
    let alice = ActorLabel("alice".into());
    let dana = ActorLabel("dana".into());
    let mut decision = decide("p1", 7, 9_000, LandVerdict::Allow);
    let LandAction::Decide {
        actor, signatures, ..
    } = &mut decision.action
    else {
        unreachable!()
    };
    *actor = ActorLabel("bob".into());
    *signatures = SignatureDecision::Read {
        introduced: ids(&["t1"]),
        walk_complete: true,
        requires_signed: true,
        status: SignatureStatus::AllSigned,
        signers: BTreeSet::from([agent.clone(), owner.clone(), alice.clone()]),
        approval_actors: BTreeMap::from([
            (id("approval-a"), alice.clone()),
            (id("approval-d"), dana.clone()),
        ]),
        owners: BTreeMap::from([
            (
                agent.clone(),
                RecordedOwner::Owned {
                    owner: owner.clone(),
                },
            ),
            (
                owner,
                RecordedOwner::Owned {
                    owner: alice.clone(),
                },
            ),
            (alice, RecordedOwner::Unowned),
            (dana, RecordedOwner::Unowned),
        ]),
    };
    let mut recorded = receipt("p1", LandVerdict::Allow);
    let LandAction::Receipt { signers, .. } = &mut recorded.action else {
        unreachable!()
    };
    signers.insert(agent.clone());
    vec![
        LandStep::new(LandAction::CommitsVerified {
            push: id("p1"),
            git_ref: MAIN.into(),
            commits: BTreeMap::from([(id("t1"), CommitVerification::Verified { signer: agent })]),
        }),
        decision,
        land("p1", 7, 5_000, CasOutcome::Won),
        recorded,
    ]
}

fn replace_verification(trace: &mut [LandStep], verification: CommitVerification, complete: bool) {
    let LandAction::CommitsVerified { commits, .. } = &mut trace[0].action else {
        unreachable!()
    };
    commits.insert(id("t1"), verification);
    let LandAction::Decide {
        signatures: SignatureDecision::Read {
            status, signers, ..
        },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    *status = if complete {
        SignatureStatus::Unsigned
    } else {
        SignatureStatus::Incomplete
    };
    signers.clear();
    let LandAction::Receipt {
        signers,
        signatures_complete,
        ..
    } = &mut trace[3].action
    else {
        unreachable!()
    };
    *signatures_complete = complete;
    signers.clear();
}

fn without_signed_rule(trace: &mut [LandStep]) {
    let LandAction::Decide {
        signatures: SignatureDecision::Read {
            requires_signed, ..
        },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    *requires_signed = false;
}

fn rejects_signature_fixture(name: &str, trace: &[LandStep], expected: TransitionError) {
    let checked = committed_exact(name, trace);
    assert_eq!(check_land_trace(&checked, &[]), Err(expected), "{name}");
}

#[test]
fn signed_commit_accepts_an_independent_approval() {
    let trace = committed_exact("git_land_signed_commit.jsonl", &signed_push());
    check_land_trace(&trace, &["commits_verified", "decide", "land", "receipt"]).unwrap();
}

#[test]
fn unsigned_commit_keeps_existing_review_policy_without_signed_rule() {
    let mut trace = signed_push();
    replace_verification(&mut trace, CommitVerification::Unverified, true);
    without_signed_rule(&mut trace);
    let trace = committed_exact("git_land_unsigned_without_rule.jsonl", &trace);
    check_land_trace(&trace, &["commits_verified", "decide", "land", "receipt"]).unwrap();
}

#[test]
fn signer_not_author_fails_even_without_signed_rule() {
    let mut trace = signed_push();
    without_signed_rule(&mut trace);
    let LandAction::Decide {
        evidence,
        signatures: SignatureDecision::Read { signers, .. },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    signers.clear();
    evidence.insert(id("approval-a"));
    let LandAction::Receipt { evidence, .. } = &mut trace[3].action else {
        unreachable!()
    };
    evidence.insert(id("approval-a"));
    rejects_signature_fixture(
        "git_land_bad_signer_not_author.jsonl",
        &trace,
        TransitionError::IllegalTransition {
            step_index: 1,
            detail: format!("{MAIN} counted approval by a verified signer principal"),
        },
    );
}

#[test]
fn unsigned_lands_under_signed_rule_fails() {
    let mut trace = signed_push();
    replace_verification(&mut trace, CommitVerification::Unverified, true);
    rejects_signature_fixture(
        "git_land_bad_unsigned_lands_under_signed_rule.jsonl",
        &trace,
        TransitionError::IllegalTransition {
            step_index: 1,
            detail: format!("{MAIN} allowed without satisfying SignedCommits"),
        },
    );
}

#[test]
fn missing_commit_fact_fails_coverage() {
    let mut trace = signed_push();
    let LandAction::CommitsVerified { commits, .. } = &mut trace[0].action else {
        unreachable!()
    };
    commits.clear();
    rejects_signature_fixture(
        "git_land_bad_missing_commit_verification.jsonl",
        &trace,
        TransitionError::CoverageBreach {
            detail: format!("{MAIN}: verification does not cover the gained commits"),
        },
    );
    assert!(matches!(
        check_land_trace(&trace[1..], &[]),
        Err(TransitionError::CoverageBreach { detail })
            if detail.contains("missing commit verification")
    ));
}

#[test]
fn unreadable_commit_withholds_approval_credit_without_signed_rule() {
    let mut trace = signed_push();
    replace_verification(&mut trace, CommitVerification::Unreadable, false);
    without_signed_rule(&mut trace);
    rejects_signature_fixture(
        "git_land_bad_unreadable_commit_counts_approval.jsonl",
        &trace,
        TransitionError::IllegalTransition {
            step_index: 1,
            detail: format!("{MAIN} counted approval with incomplete signature coverage"),
        },
    );
}

#[test]
fn gate_cannot_drop_recorded_signer_principals() {
    let mut trace = signed_push();
    let LandAction::Decide {
        signatures: SignatureDecision::Read { signers, .. },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    signers.remove(&ActorLabel("alice".into()));
    rejects_signature_fixture(
        "git_land_bad_signer_principal_mismatch.jsonl",
        &trace,
        TransitionError::StateMismatch {
            step_index: 1,
            detail: format!("{MAIN}: gate signer exclusions disagree with recorded principals"),
        },
    );
}

#[test]
fn verification_for_a_different_ref_does_not_cover_the_decision() {
    let mut trace = signed_push();
    let LandAction::CommitsVerified { git_ref, .. } = &mut trace[0].action else {
        unreachable!()
    };
    *git_ref = "refs/heads/feature".into();
    assert!(matches!(
        check_land_trace(&trace, &[]),
        Err(TransitionError::CoverageBreach { detail })
            if detail.contains("missing commit verification")
    ));
}

#[test]
fn missing_owner_edge_cannot_default_to_unowned() {
    let mut trace = signed_push();
    let LandAction::Decide {
        signatures: SignatureDecision::Read { owners, .. },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    owners.remove(&ActorLabel("alice-owner-agent".into()));
    assert!(matches!(
        check_land_trace(&trace, &[]),
        Err(TransitionError::CoverageBreach { detail })
            if detail.contains("missing recorded owner edge")
    ));
}

#[test]
fn incomplete_walk_is_not_an_empty_walk() {
    let mut trace = signed_push();
    let LandAction::CommitsVerified { commits, .. } = &mut trace[0].action else {
        unreachable!()
    };
    commits.clear();
    let LandAction::Decide {
        signatures:
            SignatureDecision::Read {
                introduced,
                walk_complete,
                status,
                signers,
                ..
            },
        ..
    } = &mut trace[1].action
    else {
        unreachable!()
    };
    introduced.clear();
    *walk_complete = false;
    *status = SignatureStatus::Incomplete;
    signers.clear();
    assert!(matches!(
        check_land_trace(&trace, &[]),
        Err(TransitionError::IllegalTransition { detail, .. })
            if detail.contains("allowed without satisfying SignedCommits")
    ));
}

#[test]
fn signatures_must_be_recorded_in_the_receipt() {
    let mut trace = signed_push();
    let LandAction::Receipt { signers, .. } = &mut trace[3].action else {
        unreachable!()
    };
    signers.clear();
    assert!(matches!(
        check_land_trace(&trace, &[]),
        Err(TransitionError::IllegalTransition { detail, .. })
            if detail.contains("records the wrong signature facts")
    ));
}

#[test]
fn unavailable_signature_facts_cannot_allow() {
    let mut trace = signed_push();
    trace.remove(0);
    let LandAction::Decide {
        signatures,
        evidence,
        counted_checks,
        ..
    } = &mut trace[0].action
    else {
        unreachable!()
    };
    *signatures = SignatureDecision::Unavailable;
    evidence.clear();
    counted_checks.clear();
    rejects_signature_fixture(
        "git_land_bad_allow_without_signature_facts.jsonl",
        &trace,
        TransitionError::IllegalTransition {
            step_index: 0,
            detail: format!("{MAIN} decided or credited evidence with unavailable signature facts"),
        },
    );
}

#[test]
fn missing_signature_fields_do_not_parse() {
    let trace = signed_push();
    let value = serde_json::to_value(&trace[1]).unwrap();
    let mut no_signatures = value.clone();
    no_signatures["action"]
        .as_object_mut()
        .unwrap()
        .remove("signatures");
    assert!(serde_json::from_value::<LandStep>(no_signatures).is_err());
    for field in ["introduced", "walk_complete", "status", "owners"] {
        let mut missing = value.clone();
        missing["action"]["signatures"]
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert!(
            serde_json::from_value::<LandStep>(missing).is_err(),
            "{field}"
        );
    }
}

fn two_ref_signed_push() -> Vec<LandStep> {
    let mut trace = signed_push();
    let [mut fact, mut decision, _, mut receipt]: [LandStep; 4] = signed_push().try_into().unwrap();
    let feature = "refs/heads/feature";
    let eve = ActorLabel("eve".into());
    let LandAction::CommitsVerified {
        git_ref, commits, ..
    } = &mut fact.action
    else {
        unreachable!()
    };
    *git_ref = feature.into();
    *commits = BTreeMap::from([(
        id("t2"),
        CommitVerification::Verified {
            signer: eve.clone(),
        },
    )]);
    let LandAction::Decide {
        git_ref,
        new_tip,
        signatures:
            SignatureDecision::Read {
                introduced,
                signers,
                owners,
                ..
            },
        ..
    } = &mut decision.action
    else {
        unreachable!()
    };
    *git_ref = feature.into();
    *new_tip = id("t2");
    *introduced = ids(&["t2"]);
    *signers = BTreeSet::from([eve.clone()]);
    owners.insert(eve.clone(), RecordedOwner::Unowned);
    let LandAction::Receipt {
        git_ref, signers, ..
    } = &mut receipt.action
    else {
        unreachable!()
    };
    *git_ref = feature.into();
    *signers = BTreeSet::from([eve]);
    let LandAction::Land { refs, .. } = &mut trace[2].action else {
        unreachable!()
    };
    refs.insert(feature.into(), id("t2"));
    trace.splice(2..2, [fact, decision]);
    trace.push(receipt);

    trace
}

#[test]
fn swapping_receipt_signers_between_refs_fails() {
    let mut trace = two_ref_signed_push();
    let good = committed_exact("git_land_two_ref_signers.jsonl", &trace);
    check_land_trace(&good, &["commits_verified", "decide", "land", "receipt"]).unwrap();

    let (left, right) = trace.split_at_mut(6);
    let LandAction::Receipt { signers: main, .. } = &mut left[5].action else {
        unreachable!()
    };
    let LandAction::Receipt {
        signers: feature, ..
    } = &mut right[0].action
    else {
        unreachable!()
    };
    std::mem::swap(main, feature);
    rejects_signature_fixture(
        "git_land_bad_swapped_receipt_signers.jsonl",
        &trace,
        TransitionError::IllegalTransition {
            step_index: 5,
            detail: format!("receipt for {MAIN} records the wrong signature facts"),
        },
    );
}

#[test]
fn incomplete_walk_is_scoped_to_its_ref() {
    let mut trace = two_ref_signed_push();
    let LandAction::CommitsVerified { commits, .. } = &mut trace[2].action else {
        unreachable!()
    };
    commits.clear();
    let LandAction::Decide {
        evidence,
        signatures:
            SignatureDecision::Read {
                introduced,
                walk_complete,
                requires_signed,
                status,
                signers,
                ..
            },
        ..
    } = &mut trace[3].action
    else {
        unreachable!()
    };
    introduced.clear();
    *walk_complete = false;
    *requires_signed = false;
    *status = SignatureStatus::Incomplete;
    signers.clear();
    evidence.clear();

    let LandAction::Receipt {
        evidence,
        signers,
        signatures_complete,
        ..
    } = &mut trace[6].action
    else {
        unreachable!()
    };
    evidence.clear();
    signers.clear();
    *signatures_complete = false;

    let trace = committed_exact("git_land_incomplete_walk_other_ref.jsonl", &trace);
    check_land_trace(&trace, &["commits_verified", "decide", "land", "receipt"]).unwrap();
}
