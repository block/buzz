//! Concrete cases, written from the model's scenarios rather than from
//! `lands_ok`, so a defect shared by the evaluator and its spec still fails.
use super::*;

const REPO: u64 = 1;
const MAIN: u64 = 10;
const C0: u64 = 100;
const C1: u64 = 101;
const C2: u64 = 102;
const CI: u64 = 7;

fn person(key: u64, role: Role) -> KeyFacts {
    KeyFacts {
        key,
        admitted: true,
        role,
        who: Who::Person,
        grant: Role::None,
        ceiling: Role::Admin,
        check_key: false,
    }
}

fn agent(key: u64, role: Role, owner: u64, owner_role: Role) -> KeyFacts {
    KeyFacts {
        key,
        admitted: true,
        role,
        who: Who::Agent(Owner {
            key: owner,
            admitted: true,
            role: owner_role,
        }),
        grant: Role::None,
        ceiling: Role::Admin,
        check_key: false,
    }
}

fn rule(req: Req) -> Rule {
    Rule {
        req,
        git_ref: MAIN,
        scope: Scope::All,
        n: 1,
        check: CI,
        context: Context::Commit,
        pin: NO_PIN,
    }
}

/// A signed run's statement about C1 at main over C0.
fn post(by: u64, run: u64, status: Status) -> Post {
    Post {
        by,
        check: CI,
        context: Context::Commit,
        git_ref: MAIN,
        head: C1,
        base: C0,
        merge: NO_COMMIT,
        signed: true,
        run,
        status,
    }
}

/// A stored version 1 result: a legacy run ordered by its audit sequence.
fn legacy(by: u64, seq: u64, pass: bool) -> Post {
    Post {
        signed: false,
        run: seq,
        status: if pass { Status::Passed } else { Status::Failed },
        ..post(by, 0, Status::Pending)
    }
}

fn credited_posts(i: &Input) -> Vec<usize> {
    (0..i.posts.len())
        .filter(|&j| credits_post(i, &i.cmds[0], j))
        .collect()
}

fn ff() -> Cmd {
    Cmd {
        git_ref: MAIN,
        is_branch: true,
        old: C0,
        current: C0,
        new: C1,
        fast_forward: true,
        brings: true,
        authors: vec![],
        signatures: Signatures::SomeUnsigned,
        signers: vec![],
        owners: vec![],
    }
}

fn approval(by: KeyFacts) -> Approval {
    Approval {
        by,
        repo: REPO,
        git_ref: MAIN,
        head: C1,
        base: C0,
    }
}

fn push(pusher: KeyFacts, floor: Vec<Rule>) -> Input {
    Input {
        repo: REPO,
        pusher,
        scan: Scan::Clean,
        cmds: vec![ff()],
        floor,
        labels: vec![],
        repo_rules: vec![],
        trusted: vec![Reporter { check: CI, key: 50 }],
        approvals: vec![],
        posts: vec![],
    }
}

fn reviewed(pusher: KeyFacts, reviewer: KeyFacts) -> Input {
    let mut i = push(pusher, vec![rule(Req::Review)]);
    i.approvals.push(approval(reviewer));
    i
}

#[test]
fn member_fast_forwards_without_rules() {
    assert!(decide(&push(person(2, Role::Member), vec![])));
    assert!(!decide(&push(person(2, Role::Guest), vec![])));
}

#[test]
fn a_moved_ref_or_a_dirty_scan_denies() {
    let mut i = push(person(2, Role::Member), vec![]);
    i.cmds[0].current = C2;
    assert!(!decide(&i));
    for scan in [Scan::Dirty, Scan::Unknown] {
        let mut i = push(person(2, Role::Member), vec![]);
        i.scan = scan;
        assert!(!decide(&i));
    }
}

#[test]
fn an_agent_acts_on_its_own_role_or_on_a_grant_capped_by_its_owner() {
    // Its own channel role, uncapped by its owner's, with no grant at all.
    assert!(decide(&push(agent(3, Role::Member, 2, Role::None), vec![])));
    assert!(decide(&push(
        agent(3, Role::Admin, 2, Role::Guest),
        vec![rule(Req::AdminPush)]
    )));
    assert!(!decide(&push(
        agent(3, Role::Guest, 2, Role::Admin),
        vec![]
    )));
    // Not in the channel: a grant, at its level and within its owner's role.
    let granted = |grant, owner_role| KeyFacts {
        grant,
        ..agent(3, Role::None, 2, owner_role)
    };
    assert!(decide(&push(granted(Role::Member, Role::Member), vec![])));
    assert!(!decide(&push(granted(Role::Guest, Role::Admin), vec![])));
    assert!(!decide(&push(granted(Role::Admin, Role::Guest), vec![])));
    assert!(!decide(&push(granted(Role::Admin, Role::None), vec![])));
    assert!(!decide(&push(
        granted(Role::Member, Role::Admin),
        vec![rule(Req::AdminPush)]
    )));
    // A narrower grant takes nothing from its own role.
    assert!(decide(&push(
        KeyFacts {
            grant: Role::Guest,
            ..agent(3, Role::Member, 2, Role::Member)
        },
        vec![]
    )));
    // Neither: nothing.
    assert!(!decide(&push(agent(3, Role::None, 2, Role::Admin), vec![])));
    // An owner who is not admitted takes both routes away.
    let banned_owner = KeyFacts {
        who: Who::Agent(Owner {
            key: 2,
            admitted: false,
            role: Role::Admin,
        }),
        grant: Role::Admin,
        ..agent(3, Role::Admin, 2, Role::Admin)
    };
    assert!(!decide(&push(banned_owner, vec![])));
    // And an agent not admitted itself.
    assert!(!decide(&push(
        KeyFacts {
            admitted: false,
            ..agent(3, Role::Admin, 2, Role::Admin)
        },
        vec![]
    )));
}

#[test]
fn the_floor_ceiling_caps_the_grant_route_only() {
    let capped = |own, grant, ceiling| KeyFacts {
        grant,
        ceiling,
        ..agent(3, own, 2, Role::Admin)
    };
    // A grant above the ceiling credits only up to it.
    assert!(decide(&push(
        capped(Role::None, Role::Member, Role::Member),
        vec![]
    )));
    assert!(!decide(&push(
        capped(Role::None, Role::Member, Role::Guest),
        vec![]
    )));
    assert!(!decide(&push(
        capped(Role::None, Role::Admin, Role::Member),
        vec![rule(Req::AdminPush)]
    )));
    // The agent's own role is never capped.
    assert!(decide(&push(
        capped(Role::Member, Role::Admin, Role::None),
        vec![]
    )));
    assert!(decide(&push(
        capped(Role::Admin, Role::None, Role::Guest),
        vec![rule(Req::AdminPush)]
    )));
    // Nor is a person's.
    assert!(decide(&push(
        KeyFacts {
            ceiling: Role::None,
            ..person(3, Role::Member)
        },
        vec![]
    )));
}

#[test]
fn review_counts_only_an_eligible_independent_person() {
    let b = person(2, Role::Member);
    assert!(decide(&reviewed(b, person(4, Role::Member))));
    // self, the agent's owner, an agent, a check key, a guest
    assert!(!decide(&reviewed(b, b)));
    assert!(!decide(&reviewed(
        agent(3, Role::Member, 2, Role::Member),
        b
    )));
    assert!(!decide(&reviewed(
        b,
        agent(5, Role::Member, 4, Role::Member)
    )));
    assert!(!decide(&reviewed(
        b,
        KeyFacts {
            check_key: true,
            ..person(4, Role::Member)
        }
    )));
    assert!(!decide(&reviewed(b, person(4, Role::Guest))));
}

#[test]
fn review_is_bound_to_repo_ref_and_head() {
    let b = person(2, Role::Member);
    let d = person(4, Role::Member);
    for bad in [
        Approval {
            repo: 9,
            ..approval(d)
        },
        Approval {
            git_ref: 11,
            ..approval(d)
        },
        Approval {
            head: C0,
            ..approval(d)
        },
    ] {
        let mut i = push(b, vec![rule(Req::Review)]);
        i.approvals.push(bad);
        assert!(!decide(&i));
    }
}

#[test]
fn fresh_target_decides_whether_an_old_base_counts() {
    let b = person(2, Role::Member);
    let stale = Approval {
        base: C2,
        ..approval(person(4, Role::Member))
    };
    let mut i = push(b, vec![rule(Req::Review)]);
    i.approvals.push(stale);
    assert!(decide(&i), "without fresh-target an old base still counts");
    i.floor.push(rule(Req::FreshTarget));
    assert!(!decide(&i));
}

#[test]
fn two_approvals_by_one_key_are_one_reviewer() {
    let b = person(2, Role::Member);
    let d = person(4, Role::Member);
    let mut i = push(
        b,
        vec![Rule {
            n: 2,
            ..rule(Req::Review)
        }],
    );
    i.approvals = vec![approval(d), approval(d)];
    assert!(!decide(&i));
    i.approvals.push(approval(person(5, Role::Member)));
    assert!(decide(&i));
}

#[test]
fn legacy_results_keep_newest_wins_per_producer() {
    let mut i = push(person(2, Role::Member), vec![rule(Req::Check)]);
    assert!(!decide(&i));
    i.posts = vec![legacy(60, 0, true)];
    assert!(!decide(&i), "an untrusted pass does not count");
    i.posts = vec![legacy(50, 0, true), legacy(50, 1, false)];
    assert!(!decide(&i), "a later failure supersedes a pass");
    i.posts = vec![legacy(50, 0, false), legacy(50, 1, true)];
    assert!(decide(&i));
    assert_eq!(credited_posts(&i), vec![1]);
    i.posts.push(post(50, 1, Status::Pending));
    assert!(!decide(&i), "any signed run is newer than a legacy one");
    i.trusted = vec![Reporter { check: 8, key: 50 }];
    i.posts.truncate(2);
    assert!(!decide(&i), "trusted for another check");
}

#[test]
fn the_current_run_decides_whatever_order_it_arrived_in() {
    let mut i = push(person(2, Role::Member), vec![rule(Req::Check)]);
    // Run 2 started after run 1 passed; run 1's pass arrives again late.
    i.posts = vec![post(50, 1, Status::Passed), post(50, 2, Status::Pending)];
    assert!(!decide(&i), "a pending current run blocks");
    i.posts.push(post(50, 1, Status::Passed));
    assert!(!decide(&i), "a late result for an older run never counts");
    i.posts.push(post(50, 2, Status::Passed));
    assert!(decide(&i));
    assert_eq!(credited_posts(&i), vec![3]);
    i.posts = vec![post(50, 2, Status::Passed), post(50, 1, Status::Failed)];
    assert!(decide(&i), "an older run finishing late changes nothing");
    i.posts = vec![post(50, 2, Status::Passed), post(50, 2, Status::Failed)];
    assert!(!decide(&i), "a run that failed is not a pass");
    assert!(credited_posts(&i).is_empty());
}

#[test]
fn a_rerun_supersedes_only_its_own_check_and_subject() {
    let lint = Rule {
        check: 8,
        ..rule(Req::Check)
    };
    let mut i = push(person(2, Role::Member), vec![rule(Req::Check), lint]);
    i.trusted.push(Reporter { check: 8, key: 50 });
    let lint_pass = Post {
        check: 8,
        ..post(50, 1, Status::Passed)
    };
    i.posts = vec![
        post(50, 1, Status::Passed),
        lint_pass,
        post(50, 2, Status::Pending),
    ];
    assert!(!decide(&i), "ci's rerun is pending");
    i.posts.push(post(50, 2, Status::Passed));
    assert!(decide(&i), "lint's run 1 is still lint's current run");
    assert_eq!(credited_posts(&i), vec![1, 3]);
    // A rerun about another commit is another subject.
    i.posts = vec![
        post(50, 1, Status::Passed),
        Post {
            head: C2,
            ..post(50, 2, Status::Failed)
        },
        lint_pass,
    ];
    assert!(decide(&i));
}

#[test]
fn a_context_binds_exactly_the_fields_it_names() {
    let target = Rule {
        context: Context::Target,
        ..rule(Req::Check)
    };
    let mut i = push(person(2, Role::Member), vec![target]);
    let pass = Post {
        context: Context::Target,
        ..post(50, 1, Status::Passed)
    };
    i.posts = vec![Post { base: C2, ..pass }];
    assert!(!decide(&i), "a target result for another base");
    i.posts = vec![Post {
        git_ref: 11,
        ..pass
    }];
    assert!(!decide(&i), "a target result for another ref");
    i.posts = vec![post(50, 1, Status::Passed)];
    assert!(
        !decide(&i),
        "a commit result does not satisfy a target rule"
    );
    i.posts = vec![pass];
    assert!(decide(&i));
    // A commit rule ignores the signed ref and base.
    let mut i = push(person(2, Role::Member), vec![rule(Req::Check)]);
    i.posts = vec![Post {
        base: C2,
        git_ref: 11,
        ..post(50, 1, Status::Passed)
    }];
    assert!(decide(&i));
    // A merge result binds the published merge; its head is provenance.
    let merge = Rule {
        context: Context::Merge,
        ..rule(Req::Check)
    };
    let mut i = push(person(2, Role::Member), vec![merge]);
    i.cmds[0].new = 103;
    let m = Post {
        context: Context::Merge,
        head: C2,
        merge: 103,
        ..post(50, 1, Status::Passed)
    };
    i.posts = vec![Post { merge: 104, ..m }];
    assert!(!decide(&i), "a result about another merge");
    i.posts = vec![m];
    assert!(decide(&i));
    i.posts = vec![
        m,
        Post {
            head: C1,
            run: 2,
            status: Status::Failed,
            ..m
        },
    ];
    assert!(
        !decide(&i),
        "a rerun with another head supersedes on the same merge"
    );
}

#[test]
fn every_trusted_producer_must_agree_unless_the_rule_pins_one() {
    let mut i = push(person(2, Role::Member), vec![rule(Req::Check)]);
    i.trusted.push(Reporter { check: CI, key: 51 });
    i.posts = vec![post(50, 1, Status::Passed)];
    assert!(
        decide(&i),
        "a trusted key that has not reported does not block"
    );
    i.posts.push(post(51, 1, Status::Pending));
    assert!(!decide(&i), "another trusted key's pending run blocks");
    i.posts[1].status = Status::Failed;
    assert!(!decide(&i), "another trusted key's failure blocks");
    assert_eq!(credited_posts(&i), vec![0], "the pass is still credited");
    i.floor[0].pin = 51;
    assert!(!decide(&i), "the pinned key failed");
    assert!(credited_posts(&i).is_empty());
    i.floor[0].pin = 50;
    assert!(decide(&i), "another key can neither satisfy nor veto a pin");
    assert_eq!(credited_posts(&i), vec![0]);
    i.floor[0].pin = 60;
    i.posts.push(post(60, 1, Status::Passed));
    assert!(!decide(&i), "a pin to an untrusted key is unmet");
    i.trusted.clear();
    i.floor[0].pin = NO_PIN;
    assert!(!decide(&i), "a check with no trusted producer is unmet");
}

#[test]
fn code_owners_come_from_the_input_old_tip() {
    let b = person(2, Role::Member);
    let mut i = reviewed(b, person(4, Role::Member));
    i.floor = vec![rule(Req::CodeOwners)];
    i.cmds[0].owners = vec![6];
    assert!(!decide(&i));
    i.cmds[0].owners = vec![4];
    assert!(decide(&i));
}

#[test]
fn unknown_rules_deny_and_repo_rules_only_add() {
    let b = person(2, Role::Member);
    assert!(!decide(&push(b, vec![rule(Req::Unknown)])));
    let mut i = push(b, vec![rule(Req::Review)]);
    i.repo_rules = vec![rule(Req::NoForce)];
    assert!(
        !decide(&i),
        "a repo rule does not replace the floor's review"
    );
}

#[test]
fn floor_applies_to_tags_and_to_labelled_repos() {
    let a = person(1, Role::Admin);
    let mut i = push(
        a,
        vec![Rule {
            scope: Scope::Label(3),
            ..rule(Req::NoDelete)
        }],
    );
    i.cmds[0] = Cmd {
        is_branch: false,
        new: NO_COMMIT,
        ..ff()
    };
    assert!(decide(&i), "the label is not on this repo");
    i.labels = vec![3];
    assert!(!decide(&i), "a tag is governed like a branch");
}

#[test]
fn a_push_lands_whole_or_not_at_all() {
    let mut i = push(person(2, Role::Member), vec![]);
    i.cmds.push(Cmd {
        git_ref: 11,
        fast_forward: false,
        ..ff()
    });
    assert!(!decide(&i), "the non-fast-forward ref needs an admin");
    i.cmds.clear();
    assert!(!decide(&i), "an empty push is not a land");
}

#[test]
fn moving_a_ref_to_an_already_shown_commit_makes_the_pusher_an_author() {
    // b moved feat to a shown commit; that push is in `authors` for main.
    let b = person(2, Role::Member);
    let mut i = reviewed(person(4, Role::Member), b);
    i.cmds[0].authors = vec![2];
    assert!(
        !decide(&i),
        "b brought the commit, so b's approval is not independent"
    );
    // and the pusher of a change that brings anything is its author
    let mut i = reviewed(b, b);
    i.cmds[0].authors = vec![];
    assert!(!decide(&i));
}

#[test]
fn a_signer_is_an_author_whoever_pushes() {
    // A (4) signed what B (2) pushes: A's approval is not independent.
    let mut i = reviewed(person(2, Role::Member), person(4, Role::Member));
    i.cmds[0].signers = vec![4];
    assert!(!decide(&i), "the signer approved their own commit");
    // Someone else's signature leaves A independent.
    i.cmds[0].signers = vec![6];
    assert!(decide(&i));
}

#[test]
fn signed_commits_needs_every_brought_commit_verified() {
    let mut i = push(person(2, Role::Member), vec![rule(Req::SignedCommits)]);
    assert!(!decide(&i), "unsigned, or unknown, denies");
    i.cmds[0].signatures = Signatures::AllSigned;
    assert!(decide(&i));
    // Without the rule, signing changes nothing.
    let i = push(person(2, Role::Member), vec![]);
    assert!(decide(&i));
}

#[test]
fn an_incomplete_signer_walk_counts_no_approval_and_proves_no_signing() {
    // The walk stopped short: an independent-looking reviewer may have
    // signed a commit it never read, so the approval does not count.
    let mut i = reviewed(person(2, Role::Member), person(4, Role::Member));
    i.cmds[0].signatures = Signatures::Incomplete;
    assert!(!decide(&i));
    // Without a review rule, an incomplete walk changes nothing ...
    let mut i = push(person(2, Role::Member), vec![]);
    i.cmds[0].signatures = Signatures::Incomplete;
    assert!(decide(&i));
    // ... and under signed-commits it denies.
    let mut i = push(person(2, Role::Member), vec![rule(Req::SignedCommits)]);
    i.cmds[0].signatures = Signatures::Incomplete;
    assert!(!decide(&i));
}
