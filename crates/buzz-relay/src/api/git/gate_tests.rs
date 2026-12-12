//! The mapping from governance documents and evidence to the gate's input.
//! Every case names the seed it rules out.

use super::*;
use buzz_core::governance::Evidence;
use buzz_db::git_land::Facts;

const PUSHER: &str = "11111111111111111111111111111111111111111111111111111111111111aa";
const OWNER: &str = "22222222222222222222222222222222222222222222222222222222222222bb";
const ALICE: &str = "33333333333333333333333333333333333333333333333333333333333333cc";
const BOB: &str = "44444444444444444444444444444444444444444444444444444444444444dd";
const CI: &str = "55555555555555555555555555555555555555555555555555555555555555ee";
const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MAIN: &str = "refs/heads/main";

fn repo() -> RepoCoordinate {
    format!("30617:{}:widget", "ab".repeat(32)).parse().unwrap()
}

fn facts(role: &str) -> Facts {
    Facts {
        banned: false,
        community_member: true,
        channel_role: Some(role.into()),
    }
}

fn person(role: &str) -> git_land::KeyFacts {
    git_land::KeyFacts {
        key: facts(role),
        owner: None,
    }
}

fn agent(role: &str, owner_role: &str) -> git_land::KeyFacts {
    git_land::KeyFacts {
        key: facts(role),
        owner: Some((hex::decode(OWNER).unwrap(), facts(owner_role))),
    }
}

fn rule(refs: &[&str], require: Vec<Requirement>) -> DocRule {
    DocRule {
        id: "r".into(),
        refs: refs.iter().map(|r| r.to_string()).collect(),
        labels: BTreeMap::new(),
        require,
    }
}

fn sourced<T>(value: T) -> Sourced<T> {
    Sourced { value, head: None }
}

fn policy(floor: Vec<DocRule>, rules: Vec<DocRule>) -> Policy {
    Policy {
        floor: sourced((floor, BTreeMap::new())),
        trusted: sourced(BTreeMap::from([(
            "ci".to_string(),
            BTreeSet::from([CI.to_string()]),
        )])),
        labels: sourced(BTreeMap::new()),
        rules: sourced(rules),
    }
}

fn ff() -> RefUpdate {
    RefUpdate {
        ref_name: MAIN.into(),
        kind: UpdateKind::FastForward,
        old_oid: OLD.into(),
        new_oid: NEW.into(),
    }
}

#[test]
fn evidence_reads_follow_matching_review_and_check_rules() {
    let mut labeled = rule(&[MAIN], vec![review(1)]);
    labeled.labels.insert("env".into(), "prod".into());
    let mut p = policy(
        vec![labeled],
        vec![
            rule(&[MAIN], vec![Requirement::NoForce]),
            rule(&["refs/heads/other"], vec![ci_rule()]),
        ],
    );
    assert!(evidence_subject(&p, &ff()).is_none());
    p.labels.value.insert("env".into(), "prod".into());
    assert!(evidence_subject(&p, &ff()).unwrap().reviews);
    let other = RefUpdate {
        ref_name: "refs/heads/other".into(),
        ..ff()
    };
    p.floor.value.0.clear();
    assert!(evidence_subject(&p, &other)
        .unwrap()
        .checks
        .iter()
        .any(|c| c.name == "ci"));
}

fn ci_rule() -> Requirement {
    Requirement::Check {
        name: "ci".into(),
        context: CheckContext::Commit,
        producer: None,
    }
}

/// A required check keeps its producers, narrowed by a pin; one with none
/// stays required, so it denies instead of being dropped.
#[test]
fn required_checks_name_their_producers() {
    let pinned = |producer: &str, context| Requirement::Check {
        name: "ci".into(),
        context,
        producer: Some(producer.into()),
    };
    let mut p = policy(
        vec![],
        vec![rule(
            &[MAIN],
            vec![
                ci_rule(),
                pinned(ALICE, CheckContext::Target),
                pinned(CI, CheckContext::Merge),
            ],
        )],
    );
    p.trusted
        .value
        .insert("ci".into(), BTreeSet::from([CI.into(), BOB.into()]));
    let update = ff();
    let wanted = required_checks(&p, &update);
    let got: Vec<_> = wanted
        .iter()
        .map(|c| (c.context, c.producers.iter().copied().collect::<Vec<_>>()))
        .collect();
    let (b, ci): (&str, &str) = (BOB, CI);
    assert_eq!(
        got,
        vec![
            (CheckContext::Commit, vec![b.min(ci), b.max(ci)]),
            (CheckContext::Target, vec![]),
            (CheckContext::Merge, vec![ci]),
        ]
    );
    let subject = evidence_subject(&p, &update).unwrap();
    assert_eq!(subject.checks.len(), 2, "nothing to read for an empty set");
    drop(subject);
    let mut c = Case::new(p);
    c.rows = vec![check(1, CI, "ci", true)];
    assert!(!c.lands(), "the target check has no producer");
}

fn row(seq: i64, actor: &str, git_ref: &str, head: &str, body: EvidenceBody) -> EvidenceRow {
    EvidenceRow {
        seq,
        actor: actor.into(),
        evidence: Evidence {
            community: uuid::Uuid::nil(),
            repo: repo().to_string(),
            git_ref: git_ref.into(),
            head: head.into(),
            base: OLD.into(),
            context: CheckContext::Commit,
            merge: None,
            body,
        },
        issuer: None,
    }
}

fn run(seq: i64, by: &str, run: u64, status: CheckStatus) -> EvidenceRow {
    row(
        seq,
        by,
        MAIN,
        NEW,
        EvidenceBody::CheckRun {
            name: "ci".into(),
            run,
            status,
        },
    )
}

fn approve(seq: i64, by: &str) -> EvidenceRow {
    row(
        seq,
        by,
        MAIN,
        NEW,
        EvidenceBody::Approval { approved: true },
    )
}

/// A stored version 1 result.
fn check(seq: i64, by: &str, name: &str, passed: bool) -> EvidenceRow {
    row(
        seq,
        by,
        MAIN,
        NEW,
        EvidenceBody::Check {
            name: name.into(),
            passed,
        },
    )
}

fn review(n: u32) -> Requirement {
    Requirement::Review {
        count: n,
        group: None,
    }
}

struct Case {
    policy: Policy,
    pusher: git_land::KeyFacts,
    controller: Vec<u8>,
    grant: Option<buzz_core::channel::MemberRole>,
    updates: Vec<RefUpdate>,
    scan: gate::Scan,
    rows: Vec<EvidenceRow>,
    approvers: HashMap<String, git_land::KeyFacts>,
    attested: bool,
}

impl Case {
    fn new(policy: Policy) -> Self {
        Self {
            policy,
            pusher: person("member"),
            controller: hex::decode(OWNER).unwrap(),
            grant: None,
            updates: vec![ff()],
            scan: gate::Scan::Clean,
            rows: Vec::new(),
            approvers: [ALICE, BOB, CI, PUSHER]
                .into_iter()
                .map(|k| (k.to_string(), person("member")))
                .collect(),
            attested: false,
        }
    }
    fn decide(&self) -> Decision {
        let pusher = Principal {
            controller: &self.controller,
            key: PUSHER.into(),
            facts: &self.pusher,
            grant: self.grant,
            ceiling: buzz_core::governance::delegation_ceiling(
                &self.policy.floor.value.1,
                &self.policy.labels.value,
            ),
        };
        assemble(
            &self.policy,
            &repo(),
            &pusher,
            &self.updates,
            &vec![Vec::new(); self.updates.len()],
            self.scan,
            &self.rows,
            &self.approvers,
            false,
            self.attested,
        )
        .unwrap()
    }
    fn lands(&self) -> bool {
        self.decide().verdict.is_ok()
    }
}

#[test]
fn no_governance_leaves_the_baseline() {
    assert!(Case::new(policy(vec![], vec![])).lands());
    let mut c = Case::new(policy(vec![], vec![]));
    c.updates[0].kind = UpdateKind::NonFastForward;
    assert!(!c.lands(), "baseline: a member may not force-push");
}

/// Direct membership and capped delegation are independent, including on
/// branches that require admin authority.
#[test]
fn agents_use_membership_or_capped_grants() {
    use buzz_core::channel::MemberRole;
    let mut c = Case::new(policy(
        vec![rule(&[MAIN], vec![Requirement::AdminPush])],
        vec![],
    ));
    c.pusher = agent("admin", "member");
    assert!(c.lands(), "direct admin needs no grant or owner admin role");
    c.grant = Some(MemberRole::Guest);
    assert!(c.lands(), "read grant cannot reduce direct admin");
    c.pusher = agent("guest", "admin");
    assert!(!c.lands(), "read grant cannot delegate admin");
    c.grant = Some(MemberRole::Member);
    assert!(!c.lands(), "push grant cannot delegate admin");
    c.grant = Some(MemberRole::Admin);
    assert!(c.lands(), "manage grant raises guest to admin");
    c.pusher.key.channel_role = None;
    assert!(c.lands(), "grant-only admin");
    c.pusher.owner.as_mut().unwrap().1.channel_role = Some("member".into());
    assert!(!c.lands(), "delegation cannot exceed owner");
    c.pusher.owner.as_mut().unwrap().1.channel_role = Some("admin".into());
    c.grant = None;
    assert!(!c.lands(), "neither route");
}

/// Under NIP-FI a human slot needs a signer a verified assertion called a
/// person when the approval was admitted. An agent token, an approval with
/// no class (admitted in Off or Shadow, or before the switch) and an
/// unknown class never count, even with no recorded owner; outside NIP-FI
/// the class is ignored, as before.
#[test]
fn attested_review_counts_only_verified_people() {
    use buzz_db::git_evidence::Issuer;
    let classed = |issuer| EvidenceRow {
        issuer,
        ..approve(1, ALICE)
    };
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(1)])]));
    for issuer in [
        None,
        Some(Issuer::Agent),
        Some(Issuer::Client),
        Some(Issuer::Person),
    ] {
        c.rows = vec![classed(issuer)];
        assert!(c.lands(), "outside NIP-FI, {issuer:?} counts as before");
    }
    c.attested = true;
    for issuer in [None, Some(Issuer::Agent), Some(Issuer::Client)] {
        c.rows = vec![classed(issuer)];
        assert!(!c.lands(), "{issuer:?} never fills a human slot");
    }
    c.rows = vec![classed(Some(Issuer::Person))];
    assert!(c.lands(), "a verified person counts");
    assert_eq!(
        c.decide().counted[MAIN].evidence,
        BTreeSet::from(["1".to_string()])
    );
    // Withdrawals fold first: an unattested withdrawal still withdraws.
    c.rows = vec![
        classed(Some(Issuer::Person)),
        row(
            2,
            ALICE,
            MAIN,
            NEW,
            EvidenceBody::Approval { approved: false },
        ),
    ];
    assert!(!c.lands(), "a later withdrawal leaves no approval");
}

/// Seeds stale-approval, self-approval, duplicate-reviewer-counts,
/// withdrawal folding.
#[test]
fn review_counts_distinct_live_approvals_of_the_exact_tip() {
    let p = || policy(vec![], vec![rule(&[MAIN], vec![review(1)])]);
    let mut c = Case::new(p());
    assert!(!c.lands(), "no approval");
    c.rows = vec![approve(1, ALICE)];
    assert!(c.lands());
    let d = c.decide();
    assert_eq!(d.counted[MAIN].evidence, BTreeSet::from(["1".to_string()]));

    c.rows = vec![row(
        1,
        ALICE,
        MAIN,
        OLD,
        EvidenceBody::Approval { approved: true },
    )];
    assert!(!c.lands(), "stale-approval: another tip");
    c.rows = vec![row(
        1,
        ALICE,
        "refs/heads/dev",
        NEW,
        EvidenceBody::Approval { approved: true },
    )];
    assert!(!c.lands(), "evidence-any-ref: another ref");
    c.rows = vec![approve(1, PUSHER)];
    assert!(!c.lands(), "self-approval");

    c.rows = vec![
        approve(1, ALICE),
        row(
            2,
            ALICE,
            MAIN,
            NEW,
            EvidenceBody::Approval { approved: false },
        ),
    ];
    assert!(!c.lands(), "a later withdrawal leaves no approval");
    c.rows = vec![
        row(
            1,
            ALICE,
            MAIN,
            NEW,
            EvidenceBody::Approval { approved: false },
        ),
        approve(2, ALICE),
    ];
    assert!(c.lands(), "a later approval stands");

    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(2)])]));
    c.rows = vec![approve(1, ALICE), approve(2, ALICE)];
    assert!(!c.lands(), "duplicate-reviewer-counts");
    c.rows = vec![approve(1, ALICE), approve(2, BOB)];
    assert!(c.lands());
}

/// Seeds agent-approves, ci-as-human, eligibility-at-approve.
#[test]
fn approvers_are_judged_by_their_standing_now() {
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(1)])]));
    c.rows = vec![approve(1, ALICE)];
    c.approvers.insert(ALICE.into(), agent("admin", "admin"));
    assert!(!c.lands(), "agent-approves");
    c.rows = vec![approve(1, CI)];
    assert!(!c.lands(), "ci-as-human: a trusted check key");
    c.rows = vec![approve(1, BOB)];
    c.approvers.insert(BOB.into(), person("guest"));
    assert!(!c.lands(), "eligibility-at-approve: demoted to guest");
    let mut banned = person("member");
    banned.key.banned = true;
    c.approvers.insert(BOB.into(), banned);
    assert!(!c.lands(), "eligibility-at-approve: banned");
}

/// Who fills a human slot: any key with no recorded owner that is not a
/// trusted check key, by its own standing. The relay does not enroll people;
/// a key whose owner was never recorded counts as a person (PR limit:
/// human enrollment).
#[test]
fn an_unrecorded_key_counts_as_a_person() {
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(1)])]));
    c.rows = vec![approve(1, ALICE)];
    assert!(c.lands(), "no owner recorded: a person");
    c.approvers.insert(ALICE.into(), agent("member", "member"));
    assert!(!c.lands(), "an owner recorded: an agent");
}

/// Seeds untrusted-check, trusted-for-any-check, first-pass-wins.
#[test]
fn checks_take_the_latest_trusted_result() {
    let req = || vec![ci_rule()];
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], req())]));
    assert!(!c.lands());
    c.rows = vec![check(1, ALICE, "ci", true)];
    assert!(!c.lands(), "untrusted-check");
    c.policy
        .trusted
        .value
        .insert("lint".into(), BTreeSet::from([ALICE.into()]));
    assert!(!c.lands(), "trusted-for-any-check");
    c.rows = vec![check(1, CI, "ci", true)];
    assert!(c.lands());
    assert_eq!(
        c.decide().counted[MAIN].checks,
        BTreeSet::from(["1".to_string()])
    );
    c.rows = vec![check(1, CI, "ci", true), check(2, CI, "ci", false)];
    assert!(!c.lands(), "first-pass-wins");
    c.rows = vec![check(1, CI, "ci", false), check(2, CI, "ci", true)];
    assert!(c.lands());
}

/// The relay's half of the laps: run 2 starts after run 1 passed, run 1's
/// pass is repeated late, and only run 2's own result counts. Seeds
/// late-run-counts, arrival-picks-run and rerun-supersedes-other-check.
#[test]
fn checks_take_the_current_run() {
    use CheckStatus::*;
    let lint = Requirement::Check {
        name: "lint".into(),
        context: CheckContext::Commit,
        producer: None,
    };
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![ci_rule(), lint])]));
    c.policy
        .trusted
        .value
        .insert("lint".into(), BTreeSet::from([CI.into()]));
    let lint_pass = row(
        2,
        CI,
        MAIN,
        NEW,
        EvidenceBody::CheckRun {
            name: "lint".into(),
            run: 1,
            status: Passed,
        },
    );
    c.rows = vec![
        run(1, CI, 1, Passed),
        lint_pass.clone(),
        run(3, CI, 2, Pending),
    ];
    assert!(!c.lands(), "ci's current run is pending");
    c.rows.push(run(4, CI, 1, Passed));
    assert!(!c.lands(), "late-run-counts / arrival-picks-run");
    c.rows.push(run(5, CI, 2, Passed));
    let d = c.decide();
    assert!(
        d.verdict.is_ok(),
        "rerun-supersedes-other-check: lint keeps run 1"
    );
    let seqs = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(d.counted[MAIN].checks, seqs(&["2", "5"]));
    // Any signed run is newer than a stored version 1 result.
    c.rows = vec![lint_pass, check(9, CI, "ci", true), run(1, CI, 1, Failed)];
    assert!(!c.lands());
}

/// A merge result binds the merge it publishes, at the ref and target tip;
/// its head is provenance (seeds merge-oid-ignored and check-any-target).
#[test]
fn check_contexts_bind_the_fields_land_can_verify() {
    let merge = Requirement::Check {
        name: "ci".into(),
        context: CheckContext::Merge,
        producer: None,
    };
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![merge])]));
    let mut m = run(1, CI, 1, CheckStatus::Passed);
    m.evidence.context = CheckContext::Merge;
    m.evidence.head = "cccccccccccccccccccccccccccccccccccccccc".into();
    m.evidence.merge = Some(NEW.into());
    c.rows = vec![m.clone()];
    assert!(c.lands());
    let mut other = m.clone();
    other.evidence.base = "dddddddddddddddddddddddddddddddddddddddd".into();
    c.rows = vec![other];
    assert!(!c.lands(), "check-any-target");
    let mut other = m.clone();
    other.evidence.merge = Some("dddddddddddddddddddddddddddddddddddddddd".into());
    c.rows = vec![other];
    assert!(!c.lands(), "merge-oid-ignored");
    c.rows = vec![run(1, CI, 1, CheckStatus::Passed)];
    assert!(!c.lands(), "a commit result does not satisfy a merge rule");
}

/// An unpinned rule needs every trusted key's current run to agree; a pin
/// means no other key can satisfy or veto (seeds other-producer-satisfies-pin).
#[test]
fn a_pinned_producer_alone_decides_its_check() {
    use CheckStatus::*;
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![ci_rule()])]));
    c.policy
        .trusted
        .value
        .insert("ci".into(), BTreeSet::from([CI.into(), BOB.into()]));
    c.rows = vec![run(1, CI, 1, Passed)];
    assert!(
        c.lands(),
        "a trusted key that has not reported does not block"
    );
    c.rows.push(run(2, BOB, 1, Failed));
    let d = c.decide();
    assert!(d.verdict.is_err(), "another trusted key's failure blocks");
    let one = BTreeSet::from(["1".to_string()]);
    assert_eq!(d.counted[MAIN].checks, one, "the pass is still credited");
    let pin = |k: &str| Requirement::Check {
        name: "ci".into(),
        context: CheckContext::Commit,
        producer: Some(k.into()),
    };
    c.policy.rules.value = vec![rule(&[MAIN], vec![pin(CI)])];
    let d = c.decide();
    assert!(
        d.verdict.is_ok(),
        "BOB can neither satisfy nor veto CI's pin"
    );
    assert_eq!(d.counted[MAIN].checks, one);
    c.policy.rules.value = vec![rule(&[MAIN], vec![pin(BOB)])];
    assert!(!c.lands(), "other-producer-satisfies-pin");
    assert!(c.decide().counted[MAIN].checks.is_empty());
    c.policy.rules.value = vec![rule(&[MAIN], vec![pin(ALICE)])];
    c.rows.push(run(3, ALICE, 1, Passed));
    assert!(!c.lands(), "a pin to an untrusted key is unmet");
}

/// Seed skip-unknown: what the gate has no input for denies.
#[test]
fn requirements_without_input_deny() {
    for req in [
        Requirement::Codeowners,
        Requirement::Review {
            count: 1,
            group: Some(uuid::Uuid::nil()),
        },
    ] {
        let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![req.clone()])]));
        c.rows = vec![approve(1, ALICE), approve(2, BOB)];
        assert!(!c.lands(), "{req:?}");
    }
    let c = Case::new(policy(vec![], vec![rule(&["not-a-ref", MAIN], vec![])]));
    assert!(!c.lands(), "an unparseable pattern governs every ref");
}

/// Approvals must have seen the target tip unless the rule relaxes it.
#[test]
fn fresh_target_is_the_default() {
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(1)])]));
    let mut a = approve(1, ALICE);
    a.evidence.base = "cccccccccccccccccccccccccccccccccccccccc".into();
    c.rows = vec![a];
    assert!(!c.lands(), "target-tip-ignored");
    c.policy.rules.value[0]
        .require
        .push(Requirement::FreshTarget { required: false });
    assert!(c.lands());
}

/// Seed repo-overrides-floor: a repo cannot loosen the floor.
#[test]
fn the_floor_binds_whatever_the_repo_says() {
    let mut c = Case::new(policy(
        vec![rule(&[MAIN], vec![Requirement::NoForce])],
        vec![],
    ));
    c.updates[0].kind = UpdateKind::NonFastForward;
    c.pusher = person("admin");
    assert!(!c.lands());
    c.policy.floor.value.0.clear();
    assert!(c.lands(), "control: an admin may force without the floor");
}

/// A floor rule scoped by a label binds by the floor's default when the
/// repo has no labels head; without that it would fail open.
#[test]
fn label_scoped_floor_rules_follow_the_labels() {
    let mut scoped = rule(&[MAIN], vec![review(1)]);
    scoped.labels = BTreeMap::from([("tier".to_string(), "prod".to_string())]);
    let mut c = Case::new(policy(vec![scoped], vec![]));
    assert!(c.lands(), "unlabelled: the rule does not apply");
    c.policy.labels.value.insert("tier".into(), "prod".into());
    assert!(!c.lands());
    c.policy.labels.value.insert("tier".into(), "dev".into());
    assert!(c.lands());
}

/// Seed any-ref-decides: one denied ref refuses the push and is named.
#[test]
fn one_denied_ref_refuses_the_push() {
    let mut c = Case::new(policy(
        vec![],
        vec![rule(&["refs/heads/release"], vec![review(1)])],
    ));
    c.updates.push(RefUpdate {
        ref_name: "refs/heads/release".into(),
        ..ff()
    });
    let denied = c.decide().verdict.unwrap_err();
    assert_eq!(
        denied
            .iter()
            .map(|d| d.ref_name.as_str())
            .collect::<Vec<_>>(),
        ["refs/heads/release"]
    );
}

/// Seeds scan-governed-only and visible-before-scan: a scan that is not
/// clean refuses every ref of the push, governed or not, and says why.
#[test]
fn a_scan_that_is_not_clean_refuses_every_ref() {
    for (scan, reason) in [
        (gate::Scan::Dirty, SECRET_DETECTED),
        (gate::Scan::Unknown, SCAN_INCOMPLETE),
    ] {
        let mut c = Case::new(policy(vec![], vec![]));
        c.updates.push(RefUpdate {
            ref_name: "refs/heads/scratch".into(),
            ..ff()
        });
        assert!(c.lands(), "ungoverned and clean");
        c.scan = scan;
        let denied = c.decide().verdict.unwrap_err();
        assert_eq!(
            denied
                .iter()
                .map(|d| (d.ref_name.as_str(), d.reason.as_str()))
                .collect::<Vec<_>>(),
            [(MAIN, reason), ("refs/heads/scratch", reason)]
        );
    }
}

#[test]
fn stored_roles_rank_fail_closed() {
    assert_eq!(role(Some("owner")), gate::Role::Admin);
    assert_eq!(role(Some("bot")), gate::Role::Member);
    assert_eq!(role(Some("moderator")), gate::Role::None);
    assert_eq!(role(None), gate::Role::None);
}

#[test]
fn a_restricted_relay_admits_an_agent_through_its_owner() {
    let mut ids = Interner::default();
    let outsider = Facts {
        community_member: false,
        ..facts("admin")
    };
    let mut admitted = |read: &git_land::KeyFacts| {
        key_facts(
            &mut ids,
            PUSHER,
            read,
            None,
            (Some(buzz_core::channel::MemberRole::Member), None),
            false,
            &BTreeSet::new(),
        )
        .admitted
    };
    let via_owner = git_land::KeyFacts {
        key: outsider.clone(),
        ..agent("admin", "admin")
    };
    assert!(admitted(&via_owner), "its owner's membership admits it");
    let banned = git_land::KeyFacts {
        key: Facts {
            banned: true,
            ..outsider.clone()
        },
        ..via_owner.clone()
    };
    assert!(!admitted(&banned), "a ban is never vouched away");
    let stray = git_land::KeyFacts {
        owner: Some((hex::decode(OWNER).unwrap(), outsider.clone())),
        ..via_owner
    };
    assert!(!admitted(&stray), "an outside owner admits nothing");
    let person = git_land::KeyFacts {
        key: outsider,
        owner: None,
    };
    assert!(!admitted(&person), "a person needs its own membership");
}

/// The receipt records what the gate credited, not every submission that
/// names the tip (ReceiptsMatchDecisions).
#[test]
fn counted_is_what_the_gate_credited() {
    let req = vec![review(1), ci_rule()];
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], req)]));
    let mut stale = approve(3, BOB);
    stale.evidence.base = "cccccccccccccccccccccccccccccccccccccccc".into();
    c.approvers.insert(CI.into(), person("guest"));
    c.rows = vec![
        approve(1, ALICE),
        approve(2, PUSHER),
        stale,
        approve(4, CI),
        check(5, CI, "ci", false),
        check(6, CI, "ci", true),
        check(7, ALICE, "ci", true),
        check(8, CI, "lint", true),
    ];
    let d = c.decide();
    assert!(d.verdict.is_ok());
    let seqs = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    assert_eq!(
        d.counted[MAIN].evidence,
        seqs(&["1"]),
        "self, stale, check key"
    );
    assert_eq!(
        d.counted[MAIN].checks,
        seqs(&["6"]),
        "failed, untrusted, unrequired"
    );

    c.rows.push(check(9, CI, "ci", false));
    let d = c.decide();
    assert!(d.verdict.is_err(), "the newest result failed");
    assert!(
        d.counted[MAIN].checks.is_empty(),
        "a superseded pass is not relied on"
    );
}

#[test]
fn unrelated_floor_rule_preserves_relaxed_review() {
    let mut c = Case::new(policy(
        vec![rule(&[MAIN], vec![Requirement::NoForce])],
        vec![rule(
            &[MAIN],
            vec![review(1), Requirement::FreshTarget { required: false }],
        )],
    ));
    let mut a = approve(1, ALICE);
    a.evidence.base = "cccccccccccccccccccccccccccccccccccccccc".into();
    c.rows = vec![a];
    assert!(c.lands());
}

#[test]
fn receipt_credits_each_required_reviewer_once() {
    let mut c = Case::new(policy(vec![], vec![]));
    c.rows = vec![approve(1, ALICE)];
    assert!(c.decide().counted[MAIN].evidence.is_empty());

    c.policy.rules.value.push(rule(
        &[MAIN],
        vec![review(1), Requirement::FreshTarget { required: false }],
    ));
    let mut second = approve(2, ALICE);
    second.evidence.base = "cccccccccccccccccccccccccccccccccccccccc".into();
    c.rows.push(second);
    assert_eq!(c.decide().counted[MAIN].evidence.len(), 1);
}

#[test]
fn codeowners_defaults_to_fresh_approvals() {
    let expanded = expand(
        &mut Interner::default(),
        &rule(&[MAIN], vec![Requirement::Codeowners]),
        gate::Scope::All,
        &[ff()],
    );
    assert!(expanded.iter().any(|r| r.req == gate::Req::FreshTarget));
    assert!(expanded.iter().any(|r| r.req == gate::Req::Unknown));
}

#[test]
fn git_controller_is_independent_of_the_grant_issuer() {
    let mut c = Case::new(policy(vec![], vec![rule(&[MAIN], vec![review(1)])]));
    c.pusher = agent("member", "member");
    c.controller = hex::decode(ALICE).unwrap();
    c.rows = vec![approve(1, ALICE)];
    assert!(!c.lands());
    c.rows = vec![approve(2, BOB)];
    assert!(c.lands());
}

#[test]
fn floor_label_max_grant_caps_delegated_pushes_only() {
    let mut p = policy(vec![], vec![]);
    p.floor.value.1.insert(
        "tier".into(),
        LabelDefinition {
            values: BTreeSet::from(["prod".into(), "core".into()]),
            default: Some("prod".into()),
            max_grant: BTreeMap::from([
                ("prod".into(), GrantAction::Read),
                ("core".into(), GrantAction::Push),
            ]),
        },
    );
    p.labels.value.insert("tier".into(), "prod".into());

    // Agent acting via push grant (no direct role) is refused when ceiling is read.
    let mut capped = Case::new(p.clone());
    capped.pusher = git_land::KeyFacts {
        key: Facts {
            channel_role: None,
            ..facts("member")
        },
        owner: Some((hex::decode(OWNER).unwrap(), facts("admin"))),
    };
    capped.grant = Some(buzz_core::channel::MemberRole::Member);
    assert!(!capped.lands(), "read ceiling must block push grant");

    // Direct channel member without a grant is unaffected by the delegation cap.
    let mut direct = Case::new(p.clone());
    direct.pusher = person("member");
    direct.grant = None;
    assert!(direct.lands(), "direct member must ignore delegation cap");

    // Agent with manage grant capped at push can fast-forward but cannot delete.
    p.labels.value.insert("tier".into(), "core".into());
    let mut ff_case = Case::new(p.clone());
    ff_case.pusher = capped.pusher.clone();
    ff_case.grant = Some(buzz_core::channel::MemberRole::Admin);
    assert!(ff_case.lands(), "push ceiling allows fast-forward");

    let mut del_case = Case::new(p);
    del_case.pusher = capped.pusher;
    del_case.grant = Some(buzz_core::channel::MemberRole::Admin);
    del_case.updates = vec![RefUpdate {
        ref_name: MAIN.into(),
        kind: UpdateKind::Delete,
        old_oid: OLD.into(),
        new_oid: ZERO_OID.into(),
    }];
    assert!(
        !del_case.lands(),
        "push ceiling must block ref deletion even with a manage grant"
    );

    // `assemble` consumes the ceiling passed on `Principal` directly rather than
    // recomputing from `policy`: an empty policy with a read ceiling still blocks.
    let pusher_facts = git_land::KeyFacts {
        key: Facts {
            channel_role: None,
            ..facts("member")
        },
        owner: Some((hex::decode(OWNER).unwrap(), facts("admin"))),
    };
    let controller = hex::decode(OWNER).unwrap();
    let empty = policy(vec![], vec![]);
    let principal = Principal {
        controller: &controller,
        key: PUSHER.into(),
        facts: &pusher_facts,
        grant: Some(buzz_core::channel::MemberRole::Member),
        ceiling: Some(GrantAction::Read),
    };
    let decision = assemble(
        &empty,
        &repo(),
        &principal,
        &[ff()],
        &[Vec::new()],
        gate::Scan::Clean,
        &[],
        &HashMap::new(),
        false,
        false,
    )
    .unwrap();
    assert!(
        decision.verdict.is_err(),
        "Principal.ceiling must bind the gate even when policy carries no labels"
    );
}
