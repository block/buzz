//! Discussion-audience fixtures (`docs/spec/GitDiscussionAudience.tla`).
//!
//! One honest trace runs the shapes of PR 1's five acceptance laps across
//! every delivery path and must pass. Each bad trace is that trace with one
//! fault seeded, named for the model fault it mirrors, and must fail for the
//! reason named for it. The traces are built here and compared byte for
//! byte with the committed JSONL under `tests/fixtures/`, so a schema change
//! is a deliberate re-commit (`BUZZ_CONFORMANCE_UPDATE=1`).

use std::fs;
use std::path::{Path, PathBuf};

use buzz_conformance::discussion::{
    check_discussion_trace, Coord, Coverage, DeliverVerdict, DeliveryPath, DiscussionAction as A,
    DiscussionStep as S, Phase, Required,
};
use buzz_conformance::transitions::TransitionError;
use buzz_conformance::{ActorLabel, ChannelLabel, OpaqueId};
use uuid::Uuid;

const KINDS: &[&str] = &[
    "stamp",
    "bind",
    "visibility",
    "member",
    "grant",
    "evict",
    "deliver",
    "pass",
];
const SEAMS: &[&str] = &[
    "fanout",
    "req_history",
    "search",
    "count",
    "http_query",
    "http_count",
    "feed_mentions",
];
const ALL: Coverage<'static> = Coverage {
    kinds: KINDS,
    seams: SEAMS,
};

fn id(s: &str) -> OpaqueId {
    OpaqueId(s.to_string())
}

fn who(s: &str) -> ActorLabel {
    ActorLabel(s.to_string())
}

/// The repository's channel.
fn ch() -> ChannelLabel {
    ChannelLabel(Uuid::from_u128(1))
}

fn repo() -> Coord {
    Coord::Resolved { repo: id("r1") }
}

fn stamp(event: &str, coord: Coord, phase: Phase, root: Option<&str>) -> S {
    S::new(A::Stamp {
        event: id(event),
        coord,
        phase,
        root: root.map(id),
    })
}

fn member(reader: &str, present: bool) -> S {
    S::new(A::Member {
        reader: who(reader),
        channel: ch(),
        present,
    })
}

fn visibility(private: bool) -> S {
    S::new(A::Visibility {
        channel: ch(),
        private,
    })
}

/// What a decision read of the repository's channel for this reader.
fn req(private: bool, member: bool) -> Vec<Required> {
    vec![Required {
        channel: Some(ch()),
        private,
        member,
        in_scope: true,
    }]
}

fn deliver(
    pass: &str,
    event: &str,
    reader: &str,
    coord: Coord,
    required: Vec<Required>,
    v: DeliverVerdict,
) -> S {
    S::new(A::Deliver {
        pass: id(pass),
        event: id(event),
        conn: id(&format!("conn-{reader}")),
        reader: who(reader),
        coord,
        required,
        verdict: v,
    })
}

fn pass(pass: &str, path: DeliveryPath, seam: &str, candidates: u32) -> S {
    S::new(A::Pass {
        pass: id(pass),
        path,
        seam: seam.to_string(),
        candidates,
    })
}

use DeliverVerdict::{Delivered as D, Withheld as W};
use DeliveryPath::{Count, History, Live, Search};

/// The honest trace. `o` owns the repository and is a member of its
/// channel; `x` is an outsider who later joins and is removed; `g` holds a
/// Git-only grant. Laps, in order: a reply before its root; the repo goes
/// private; removal mid-subscription; the Git-only grantee.
fn good() -> Vec<S> {
    vec![
        S::new(A::Bind {
            repo: id("r1"),
            channel: Some(ch()),
        }),
        visibility(false),
        member("o", true),
        // Lap 1: the reply arrives first and waits; nobody gets it.
        stamp("reply", Coord::Unresolved, Phase::Ingest, Some("issue")),
        deliver("p1", "reply", "x", Coord::Unresolved, vec![], W),
        deliver("p1", "reply", "o", Coord::Unresolved, vec![], W),
        pass("p1", Live, "fanout", 2),
        stamp("issue", repo(), Phase::Ingest, None),
        stamp("note", Coord::NotRepo, Phase::Ingest, None),
        // Read back through the root, before and after the restamp.
        deliver("p2", "reply", "x", repo(), req(false, false), D),
        deliver("p2", "note", "x", Coord::NotRepo, vec![], D),
        pass("p2", History, "req_history", 2),
        stamp("reply", repo(), Phase::Restamp, Some("issue")),
        deliver("p3", "reply", "x", repo(), req(false, false), D),
        pass("p3", Search, "search", 1),
        // Lap 3: the repo goes private; the outsider loses it on every path.
        visibility(true),
        deliver("p4", "reply", "x", repo(), req(true, false), W),
        deliver("p4", "reply", "o", repo(), req(true, true), D),
        pass("p4", Count, "count", 2),
        deliver("p5", "issue", "x", repo(), req(true, false), W),
        deliver("p5", "note", "x", Coord::NotRepo, vec![], D),
        pass("p5", History, "http_query", 2),
        // Lap 4: x joins, then is removed while subscribed.
        member("x", true),
        stamp("c1", repo(), Phase::Ingest, Some("issue")),
        deliver("p6", "c1", "x", repo(), req(true, true), D),
        pass("p6", Live, "fanout", 1),
        member("x", false),
        S::new(A::Evict {
            reader: who("x"),
            channel: ch(),
        }),
        stamp("c2", repo(), Phase::Ingest, Some("issue")),
        deliver("p7", "c2", "x", repo(), req(true, false), W),
        deliver("p7", "c2", "o", repo(), req(true, true), D),
        pass("p7", Live, "fanout", 2),
        // Lap 5: a Git-only grant gives no discussion.
        S::new(A::Grant {
            reader: who("g"),
            repo: id("r1"),
        }),
        deliver("p8", "c2", "g", repo(), req(true, false), W),
        pass("p8", Count, "http_count", 1),
        // The mentions feed is a history read: the outsider tagged in the
        // private reply still does not get it.
        deliver("p10", "c2", "x", repo(), req(true, false), W),
        pass("p10", History, "feed_mentions", 1),
    ]
}

/// The rolling-upgrade first read: rows an old relay stored with no stamp,
/// and the state it set up, are the scenario's prelude.
fn legacy_first_read() -> Vec<S> {
    let mut trace = vec![
        S::fixture(A::Bind {
            repo: id("r1"),
            channel: Some(ch()),
        }),
        S::fixture(A::Visibility {
            channel: ch(),
            private: true,
        }),
        S::fixture(A::Member {
            reader: who("o"),
            channel: ch(),
            present: true,
        }),
        S::fixture(A::Legacy {
            event: id("old-root"),
            root: None,
            own: repo(),
        }),
        S::fixture(A::Legacy {
            event: id("old-reply"),
            root: Some(id("old-root")),
            own: Coord::Unresolved,
        }),
    ];
    trace.extend([
        deliver("q1", "old-reply", "x", repo(), req(true, false), W),
        deliver("q1", "old-reply", "o", repo(), req(true, true), D),
        pass("q1", History, "req_history", 2),
    ]);
    trace
}

/// The good trace with step `at` replaced.
fn with(at: usize, step: S) -> Vec<S> {
    let mut t = good();
    t[at] = step;
    t
}

/// Index of the first step equal to `step` in the good trace.
fn at(step: &S) -> usize {
    good()
        .iter()
        .position(|s| s == step)
        .expect("step is in the good trace")
}

// fault unresolved-is-chat: the waiting reply goes out as chat.
fn unresolved_is_chat() -> Vec<S> {
    with(4, deliver("p1", "reply", "x", Coord::Unresolved, vec![], D))
}

// fault audience-at-stamp: the private repo's reply is counted for the
// outsider, from audience read when the event was stored.
fn audience_at_stamp() -> Vec<S> {
    let i = at(&deliver("p4", "reply", "x", repo(), req(true, false), W));
    with(i, deliver("p4", "reply", "x", repo(), req(false, false), D))
}

// fault count-search-skips-audience: a COUNT contribution to a non-member.
fn count_skips_audience() -> Vec<S> {
    let i = at(&deliver("p4", "reply", "x", repo(), req(true, false), W));
    with(i, deliver("p4", "reply", "x", repo(), req(true, false), D))
}

// fault count-search-skips-audience, search arm: the repo is private when
// the search runs and the outsider still gets the reply.
fn search_skips_audience() -> Vec<S> {
    let mut t = good();
    let i = at(&pass("p3", Search, "search", 1));
    t.insert(i - 1, visibility(true));
    t[i] = deliver("p3", "reply", "x", repo(), req(true, false), D);
    t
}

// fault skip-evict-on-live: the reader was evicted, and fanout still
// trusts the open subscription. The membership write is left out so that
// only the eviction stands between the reader and the event.
fn skip_evict_on_live() -> Vec<S> {
    let mut t = good();
    let i = at(&deliver("p7", "c2", "x", repo(), req(true, false), W));
    t[i] = deliver("p7", "c2", "x", repo(), req(true, true), D);
    t.remove(at(&member("x", false)));
    t
}

// fault grant-is-audience: the Git grantee is read as a member.
fn grant_is_audience() -> Vec<S> {
    let i = at(&deliver("p8", "c2", "g", repo(), req(true, false), W));
    with(i, deliver("p8", "c2", "g", repo(), req(true, true), D))
}

// fault orphan-uses-own-a-tag: the reply is stamped from its own `a` tag
// before its root exists.
fn orphan_uses_own_a_tag() -> Vec<S> {
    with(3, stamp("reply", repo(), Phase::Ingest, Some("issue")))
}

// Coverage: a history page over the relay's 1,024-row observation budget.
// It traces every delivered candidate and the first 1,024 withheld ones, and
// closes with its full candidate count, so replay cannot certify it.
fn over_budget_page() -> Vec<S> {
    let mut t = good();
    t.push(deliver("p9", "note", "x", Coord::NotRepo, vec![], D));
    t.extend((0..1024).map(|_| deliver("p9", "issue", "x", repo(), req(true, false), W)));
    t.push(pass("p9", History, "req_history", 5000));
    t
}

// Coverage: a fanout that judged two candidates and traced one.
fn pass_short() -> Vec<S> {
    let mut t = good();
    t.remove(5);
    t
}

// Coverage: a delivery of an event the trace never stored.
fn deliver_unstamped() -> Vec<S> {
    let mut t = good();
    t.remove(3);
    t
}

// Coverage: a seam entered and left without recording.
fn guard_dropped() -> Vec<S> {
    let mut t = good();
    t.push(S::new(A::ImplBug {
        seam: "search".to_string(),
    }));
    t
}

// ---- Fixture round-trip ------------------------------------------------

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn to_jsonl(trace: &[S]) -> String {
    trace
        .iter()
        .map(|s| serde_json::to_string(s).expect("step serializes") + "\n")
        .collect()
}

fn committed(name: &str, trace: &[S]) -> Vec<S> {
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

enum Want {
    Illegal(&'static str),
    Mismatch(&'static str),
    Breach(&'static str),
}

fn fails(name: &str, trace: &[S], want: Want) {
    let got = check_discussion_trace(&committed(name, trace), ALL);
    let ok = match (&got, &want) {
        (Err(TransitionError::IllegalTransition { detail, .. }), Want::Illegal(r))
        | (Err(TransitionError::StateMismatch { detail, .. }), Want::Mismatch(r))
        | (Err(TransitionError::CoverageBreach { detail }), Want::Breach(r)) => detail.contains(r),
        _ => false,
    };
    assert!(ok, "{name}: expected the failure named for it, got {got:?}");
}

#[test]
fn the_five_laps_pass() {
    check_discussion_trace(&committed("discussion_good.jsonl", &good()), ALL).unwrap();
}

#[test]
fn the_rolling_upgrade_first_read_passes() {
    let scenario = Coverage {
        kinds: &["legacy", "deliver", "pass"],
        seams: &["req_history"],
    };
    check_discussion_trace(
        &committed("discussion_legacy_first_read.jsonl", &legacy_first_read()),
        scenario,
    )
    .unwrap();
}

#[test]
fn unresolved_is_chat_fails() {
    fails(
        "discussion_bad_unresolved_is_chat.jsonl",
        &unresolved_is_chat(),
        Want::Illegal("NeverDeliversUnresolved"),
    );
}

#[test]
fn audience_at_stamp_fails() {
    fails(
        "discussion_bad_audience_at_stamp.jsonl",
        &audience_at_stamp(),
        Want::Mismatch("wrong channel visibility"),
    );
}

#[test]
fn a_count_for_a_non_member_fails() {
    fails(
        "discussion_bad_count_skips_audience.jsonl",
        &count_skips_audience(),
        Want::Illegal("DeliversOnlyToAudience"),
    );
}

#[test]
fn a_search_hit_for_a_non_member_fails() {
    fails(
        "discussion_bad_search_skips_audience.jsonl",
        &search_skips_audience(),
        Want::Illegal("DeliversOnlyToAudience"),
    );
}

#[test]
fn skip_evict_on_live_fails() {
    fails(
        "discussion_bad_skip_evict_on_live.jsonl",
        &skip_evict_on_live(),
        Want::Illegal("NothingAfterEvict"),
    );
}

#[test]
fn grant_is_audience_fails() {
    fails(
        "discussion_bad_grant_is_audience.jsonl",
        &grant_is_audience(),
        Want::Mismatch("GitGrantGivesNoAudience"),
    );
}

#[test]
fn orphan_uses_own_a_tag_fails() {
    fails(
        "discussion_bad_orphan_uses_own_a_tag.jsonl",
        &orphan_uses_own_a_tag(),
        Want::Illegal("ReplyWaitsForRoot"),
    );
}

#[test]
fn a_short_pass_fails() {
    fails(
        "discussion_bad_pass_short.jsonl",
        &pass_short(),
        Want::Breach("judged 2 candidates but traced 1"),
    );
}

#[test]
fn a_delivery_of_an_unstored_event_fails() {
    fails(
        "discussion_bad_deliver_unstamped.jsonl",
        &deliver_unstamped(),
        Want::Breach("no stamp or legacy row"),
    );
}

#[test]
fn a_silent_seam_fails() {
    fails(
        "discussion_bad_guard_dropped.jsonl",
        &guard_dropped(),
        Want::Breach("search exited without recording"),
    );
}

#[test]
fn an_over_budget_page_fails() {
    fails(
        "discussion_bad_over_budget_page.jsonl",
        &over_budget_page(),
        Want::Breach("req_history judged 5000 candidates but traced 1025"),
    );
}

/// The checker restates the relay's 128-event ancestry budget: a reply
/// chain of 128 events including the candidate resolves through its root,
/// and one more link leaves the candidate unresolved. A 20-deep thread, past
/// the old 16-link bound, is the common case the budget must admit.
#[test]
fn a_reply_chain_resolves_within_the_ancestry_budget_only() {
    let chain = |events: usize| {
        let mut t = vec![
            S::fixture(A::Bind {
                repo: id("r1"),
                channel: Some(ch()),
            }),
            S::fixture(A::Visibility {
                channel: ch(),
                private: false,
            }),
            S::fixture(A::Legacy {
                event: id("n0"),
                root: None,
                own: repo(),
            }),
        ];
        t.extend((1..events).map(|k| {
            S::fixture(A::Legacy {
                event: id(&format!("n{k}")),
                root: Some(id(&format!("n{}", k - 1))),
                own: Coord::Unresolved,
            })
        }));
        let last = format!("n{}", events - 1);
        t.push(deliver("a1", &last, "x", repo(), req(false, false), W));
        t.push(pass("a1", History, "req_history", 1));
        check_discussion_trace(&t, Coverage::default())
    };
    chain(20).unwrap();
    chain(128).unwrap();
    assert!(matches!(
        chain(129),
        Err(TransitionError::StateMismatch { detail, .. }) if detail.contains("Unresolved")
    ));
}

/// A fixture step once the relay has started is not setup.
#[test]
fn a_fixture_step_after_the_relay_starts_fails() {
    let mut t = legacy_first_read();
    t.push(S::fixture(A::Member {
        reader: who("x"),
        channel: ch(),
        present: true,
    }));
    assert!(matches!(
        check_discussion_trace(&t, Coverage::default()),
        Err(TransitionError::IllegalTransition { detail, .. }) if detail.contains("fixture step after")
    ));
}

/// Each required seam is load-bearing: dropping any one breaches coverage.
#[test]
fn every_seam_is_required() {
    for seam in SEAMS {
        let t: Vec<S> = good()
            .into_iter()
            .filter(|s| !matches!(&s.action, A::Pass { seam: x, .. } if x == seam))
            .filter(|s| !matches!(&s.action, A::Deliver { pass, .. } if good().iter().any(|p| matches!(&p.action, A::Pass { pass: q, seam: x, .. } if q == pass && x == seam))))
            .collect();
        assert!(
            matches!(
                check_discussion_trace(&t, ALL),
                Err(TransitionError::CoverageBreach { .. })
            ),
            "dropping {seam} still passed"
        );
    }
}

/// A read may resolve a pending reply through its stored root without a
/// restamp (the good trace's `p2`), but only to the root's repository and
/// only once the root is stored.
#[test]
fn a_read_resolves_a_pending_reply_only_through_its_root() {
    let early = deliver("p1", "reply", "x", repo(), req(false, false), W);
    let t = with(4, early);
    assert!(
        matches!(
            check_discussion_trace(&t, ALL),
            Err(TransitionError::StateMismatch { step_index: 4, .. })
        ),
        "a read resolved the reply before its root was stored"
    );
    let i = at(&deliver("p2", "reply", "x", repo(), req(false, false), D));
    let elsewhere = Coord::Resolved { repo: id("r2") };
    let t = with(i, deliver("p2", "reply", "x", elsewhere, vec![], D));
    assert!(
        matches!(
            check_discussion_trace(&t, ALL),
            Err(TransitionError::StateMismatch { .. })
        ),
        "a read resolved the reply away from its root's repository"
    );
}

#[test]
fn ordinary_reply_cannot_bypass_a_missing_parent() {
    reject_ordinary_reply("absent");
}

#[test]
fn ordinary_reply_cannot_bypass_a_private_parent() {
    reject_ordinary_reply("issue");
}

fn reject_ordinary_reply(parent: &str) {
    let mut t = good();
    t.push(stamp("bad", Coord::NotRepo, Phase::Ingest, Some(parent)));
    assert!(matches!(check_discussion_trace(&t, ALL),
        Err(TransitionError::IllegalTransition { detail, .. }) if detail.contains("ReplyWaitsForRoot")));
}

#[test]
fn leaving_an_open_channel_does_not_revoke_public_reads() {
    let mut t = good();
    t.extend([
        visibility(false),
        member("x", true),
        member("x", false),
        S::new(A::Evict {
            reader: who("x"),
            channel: ch(),
        }),
        deliver("open", "issue", "x", repo(), req(false, false), D),
        pass("open", History, "req_history", 1),
    ]);
    check_discussion_trace(&t, ALL).unwrap();
}

#[test]
fn count_over_the_total_observation_budget_is_a_short_pass() {
    let mut t = good();
    t.extend((0..1024).map(|_| deliver("large", "note", "x", Coord::NotRepo, vec![], D)));
    t.push(pass("large", Count, "count", 1025));
    assert!(matches!(check_discussion_trace(&t, ALL),
        Err(TransitionError::CoverageBreach { detail }) if detail.contains("judged 1025 candidates but traced 1024")));
}
