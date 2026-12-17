//! Suppression after matching: what a lease author's own state (the
//! agents-only rule, `/buzz/v1` read state) does to the wakes their filters
//! matched, and how the batch loads that state and settles its jobs.

use super::*;
use nostr::{EventBuilder, Kind, Tag};

/// One job's match against the read state already in `context`: its filter
/// matches, then suppression, as [`match_batch`] runs them.
fn job_match(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
) -> anyhow::Result<JobMatch> {
    let facts = context.message_facts(&job.event.event);
    Ok(context.suppress(&facts, job, match_job(job, context)?))
}

/// The probes [`match_batch`] would load for `batch` with `context`.
fn probes_for(
    context: &MatchContext,
    batch: &buzz_db::push::ClaimedMatchBatch,
) -> Vec<buzz_db::push::ReadStateProbe> {
    let matches: Vec<_> = batch
        .jobs
        .iter()
        .map(|job| match_job(job, context))
        .collect();
    let facts: Vec<_> = batch
        .jobs
        .iter()
        .map(|job| context.message_facts(&job.event.event))
        .collect();
    context.read_state_probes(batch, &facts, &matches)
}

/// With `skip_agents_only`, an agents-only message wakes only a lease
/// author it tags; every other message, and every message with the rule
/// off, wakes as before. Mutations: drop the rule → RED (plain
/// agents-only wakes); drop its mention exemption → RED (tagged
/// agents-only stays quiet); apply it to every message → RED (plain
/// message stays quiet); count workflow owner attribution as a mention →
/// RED (the owner's agents-only workflow message wakes).
#[test]
fn agents_only_messages_wake_only_whom_they_tag() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let me = reader.public_key().to_hex();
    let wakes = |skip: bool, tags: &[&[&str]]| {
        let context = member_context(&author, channel, Some(Default::default()), skip);
        !job_match(&channel_job(channel, tags), &context)
            .unwrap()
            .wakes
            .is_empty()
    };
    let agents: &[&str] = &["audience", "agents"];
    let mention: &[&str] = &["p", &me];
    let owner: &[&str] = &["p", &me, "", "owner"];
    let workflow: &[&str] = &["buzz:workflow", "true"];
    // (label, tags, wakes with the rule on)
    let cases: [(&str, &[&[&str]], bool); 5] = [
        ("plain", &[], true),
        ("for everyone", &[&["audience", "details"]], true),
        ("agents-only", &[agents], false),
        ("agents-only, tags me", &[agents, mention], true),
        (
            "agents-only workflow, I own it",
            &[agents, workflow, owner],
            false,
        ),
    ];
    for skip in [true, false] {
        let woken: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, tags, _)| (*label, wakes(skip, tags)))
            .collect();
        let expected: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, _, on)| (*label, *on || !skip))
            .collect();
        assert_eq!(woken, expected, "skip_agents_only={skip}");
    }
}

/// One member's skip-aware lease in one channel, with `read_state` as loaded
/// (None = the read-state query failed) and the agents-only rule as given.
fn member_context(
    author: &[u8],
    channel: uuid::Uuid,
    read_state: Option<buzz_db::push::PushReadState>,
    skip_agents_only: bool,
) -> MatchContext {
    let leases = vec![buzz_db::push::MatchLease {
        author: author.to_vec(),
        installation_id: "phone".into(),
        generation: 1,
        subscriptions: serde_json::json!([{"filter": {"kinds": [9]}, "class": "default"}]),
        skip_aware: true,
        expires_at: Utc::now().timestamp() + 3600,
    }];
    MatchContext {
        skip_aware: skip_aware_leases(&leases),
        leases,
        memberships: [(channel, author.to_vec())].into_iter().collect(),
        named_only: NamedOnlyChannels::default(),
        listed: Default::default(),
        read_state,
        skip_agents_only,
    }
}

/// A kind 9 in `channel` from a fresh sender, with `tags`.
fn channel_job(channel: uuid::Uuid, tags: &[&[&str]]) -> buzz_db::push::BatchedMatch {
    let event = EventBuilder::new(Kind::Custom(9), "hi")
        .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
        .tags(
            tags.iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        )
        .sign_with_keys(&nostr::Keys::generate())
        .unwrap();
    buzz_db::push::BatchedMatch {
        event: buzz_core::StoredEvent::new(event, Some(channel)),
        attempt: 1,
    }
}

/// Whether `tags` wake the reader of `context`, and whether its verdict
/// was deferred, for a message in `channel`.
fn outcome(context: &MatchContext, channel: uuid::Uuid, tags: &[&[&str]]) -> (bool, bool) {
    let matched = job_match(&channel_job(channel, tags), context).unwrap();
    (!matched.wakes.is_empty(), matched.deferred)
}

/// The skips apply only to a lease that says it can take them (NIP-PL
/// `skip_aware`). One author's phone carries the capability and the same
/// author's tablet does not: a muted message and an agents-only one wake only
/// the tablet, a failed read-state load defers only the phone, and only the
/// phone's match is probed. With no skip-aware lease at all, everything wakes
/// and nothing defers, as with an older phone today.
/// Mutations: drop the match gate → RED (the tablet stops waking); gate on the
/// author alone → RED (the tablet follows the phone); drop the probe gate →
/// RED (a match with no skip-aware lease is probed); drop the no-skip-aware
/// bypass →
/// still GREEN, as the per-wake gate gives the same verdicts.
#[test]
fn skips_apply_only_to_leases_that_say_they_can_take_them() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let muted = || buzz_db::push::PushReadState {
        muted: [(channel, author.clone(), Vec::new())].into(),
        ..Default::default()
    };
    let with_tablet = |read_state, phone_aware: bool| {
        let mut context = member_context(&author, channel, read_state, true);
        context.leases[0].skip_aware = phone_aware;
        let mut tablet = context.leases[0].clone();
        tablet.installation_id = "tablet".into();
        tablet.skip_aware = false;
        context.leases.push(tablet);
        context.skip_aware = skip_aware_leases(&context.leases);
        context
    };
    let woken = |context: &MatchContext, tags: &[&[&str]]| {
        let matched = job_match(&channel_job(channel, tags), context).unwrap();
        let mut installations: Vec<String> = matched
            .wakes
            .into_iter()
            .map(|wake| wake.installation_id)
            .collect();
        installations.sort();
        (installations, matched.deferred)
    };
    let agents: &[&str] = &["audience", "agents"];
    let both = || vec!["phone".to_string(), "tablet".to_string()];
    let tablet = || vec!["tablet".to_string()];
    let mixed = with_tablet(Some(muted()), true);
    let failed = with_tablet(None, true);
    let older = with_tablet(Some(muted()), false);
    assert_eq!(
        [
            woken(&mixed, &[]),
            woken(&mixed, &[agents]),
            woken(&failed, &[]),
            woken(&older, &[]),
            woken(&older, &[agents]),
        ],
        [
            (tablet(), false),
            (tablet(), false),
            (tablet(), true),
            (both(), false),
            (both(), false),
        ],
        "muted, agents-only, read state failed, then muted and agents-only with no skip-aware lease"
    );

    let job = channel_job(channel, &[]);
    let batch = buzz_db::push::ClaimedMatchBatch {
        community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
        claim_id: uuid::Uuid::nil(),
        jobs: vec![job.clone()],
    };
    let probes = |context: &MatchContext| probes_for(context, &batch).len();
    assert_eq!(
        [probes(&failed), probes(&with_tablet(None, false))],
        [1, 0],
        "one probe for the phone's match; none with no skip-aware lease"
    );
}

/// A message that tags the reader gets through their mute in any letter
/// case, as the mention index lowercases. Mutation: compare
/// case-sensitively → RED (the uppercase mention stays quiet).
#[test]
fn mentions_in_any_case_wake_through_mutes() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let lower = reader.public_key().to_hex();
    let upper = lower.to_uppercase();
    let muted = buzz_db::push::PushReadState {
        muted: [(channel, author.clone(), Vec::new())].into(),
        ..Default::default()
    };
    let context = member_context(&author, channel, Some(muted), false);
    let open = member_context(&author, channel, Some(Default::default()), false);
    assert_eq!(
        [
            outcome(&context, channel, &[]),
            outcome(&context, channel, &[&["p", &lower]]),
            outcome(&context, channel, &[&["p", &upper]]),
            outcome(&open, channel, &[]),
        ],
        [(false, false), (true, false), (true, false), (true, false)],
        "muted plain, muted tags me, muted tags me uppercase, open plain"
    );
}

/// With the agents-only rule off and no mutes in the loaded read state (as
/// when both settings are off), suppression passes every match through
/// without looking at the message; the bypass stops there. Mutations: take
/// the bypass with the agents-only rule on → RED (the agents-only message
/// wakes); with mutes loaded → RED (the muted message wakes); with no read
/// state loaded → RED (the plain match wakes instead of deferring).
/// Dropping the bypass changes no verdict; it only skips the tag scan.
#[test]
fn suppression_is_bypassed_only_when_nothing_can_be_held_back() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let muted = buzz_db::push::PushReadState {
        muted: [(channel, author.clone(), Vec::new())].into(),
        ..Default::default()
    };
    let agents: &[&str] = &["audience", "agents"];
    let context = |read_state, skip| member_context(&author, channel, read_state, skip);
    assert_eq!(
        [
            outcome(&context(Some(Default::default()), false), channel, &[]),
            outcome(
                &context(Some(Default::default()), false),
                channel,
                &[agents]
            ),
            outcome(&context(Some(Default::default()), true), channel, &[agents]),
            outcome(&context(Some(muted), false), channel, &[]),
            outcome(&context(None, false), channel, &[]),
        ],
        [
            (true, false),
            (true, false),
            (false, false),
            (false, false),
            (false, true),
        ],
        "both off plain, both off agents-only, agents-only rule on, muted, read state failed"
    );
}

/// When the read state fails to load, a mention still wakes, an agents-only
/// message the rule settles stays quiet and a message outside any channel
/// wakes; only an untagged channel match defers. Mutations: check the read
/// state before mentions → RED (the mention defers); treat a missing read
/// state as awake → RED (the plain match wakes); as quiet → RED (it is
/// dropped, not deferred); defer outside a channel → RED. On the job's last
/// attempt the plain match wakes instead of deferring. Mutation: keep
/// deferring on the last attempt → RED (the last try drops it).
#[test]
fn without_read_state_only_untagged_matches_defer() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let upper = reader.public_key().to_hex().to_uppercase();
    let context = member_context(&author, channel, None, true);
    assert_eq!(
        [
            outcome(&context, channel, &[]),
            outcome(&context, channel, &[&["p", &upper]]),
            outcome(&context, channel, &[&["audience", "agents"]]),
        ],
        [(false, true), (true, false), (false, false)],
        "plain, tags me uppercase, agents-only"
    );
    let mut outside = channel_job(channel, &[]);
    outside.event.channel_id = None;
    let matched = job_match(&outside, &context).unwrap();
    assert_eq!(
        (!matched.wakes.is_empty(), matched.deferred),
        (true, false),
        "outside a channel"
    );
    let mut last_try = channel_job(channel, &[]);
    last_try.attempt = buzz_db::push::MAX_MATCH_ATTEMPTS;
    let matched = job_match(&last_try, &context).unwrap();
    assert_eq!(
        (!matched.wakes.is_empty(), matched.deferred),
        (true, false),
        "plain, on the last attempt"
    );
}

/// With the agents-only rule on, an agents-only thread title (NIP-TT)
/// stays quiet even for someone it tags; a title for everyone, an
/// agents-only message that is not a title (a reply carrying the tag, a
/// malformed claim) and every message with the rule off wake whom they
/// tag. Mutations: drop the title rule → RED (the tagged agents-only
/// title wakes); drop its agents-only check → RED (the title for
/// everyone goes quiet); drop the reply exclusion → RED.
#[test]
fn agents_only_thread_titles_stay_quiet_even_for_whom_they_tag() {
    let reader = nostr::Keys::generate();
    let channel = uuid::Uuid::new_v4();
    let author = reader.public_key().to_bytes().to_vec();
    let me = reader.public_key().to_hex();
    let root = "a".repeat(64);
    let mention: &[&str] = &["p", &me];
    let agents: &[&str] = &["audience", "agents"];
    let title: &[&str] = &["thread-title", "1"];
    let reply: &[&str] = &["e", &root, "", "reply"];
    // (label, tags, wakes with the rule on)
    let cases: [(&str, &[&[&str]], bool); 5] = [
        ("agents-only title", &[agents, title, mention], false),
        ("title for everyone", &[title, mention], true),
        ("agents-only, not a title", &[agents, mention], true),
        (
            "agents-only reply with the tag",
            &[agents, title, reply, mention],
            true,
        ),
        (
            "agents-only, malformed claim",
            &[agents, &["thread-title", "0"], mention],
            true,
        ),
    ];
    for skip in [true, false] {
        let context = member_context(&author, channel, Some(Default::default()), skip);
        let woken: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, tags, _)| {
                let matched = job_match(&channel_job(channel, tags), &context).unwrap();
                (*label, !matched.wakes.is_empty())
            })
            .collect();
        let expected: Vec<(&str, bool)> = cases
            .iter()
            .map(|(label, _, on)| (*label, *on || !skip))
            .collect();
        assert_eq!(woken, expected, "skip_agents_only={skip}");
    }
}

/// Filters first: read state is read only for a lease author whose
/// filters matched and whose verdict waits on it, one probe per message.
/// A lease whose filters miss, a message that tags its reader and one the
/// agents-only rule settles add no probe. Mutations: probe every member
/// lease → RED (carol, whose filter misses, is probed); probe every match
/// → RED (the mention and the agents-only message are probed).
#[test]
fn read_state_is_probed_only_for_matches_that_wait_on_it() {
    let (alice, carol) = (nostr::Keys::generate(), nostr::Keys::generate());
    let channel = uuid::Uuid::new_v4();
    let alice_key = alice.public_key().to_bytes().to_vec();
    let carol_key = carol.public_key().to_bytes().to_vec();
    let mut context = member_context(&alice_key, channel, None, true);
    context.leases.push(buzz_db::push::MatchLease {
        author: carol_key.clone(),
        installation_id: "carol".into(),
        generation: 1,
        subscriptions: serde_json::json!([{"filter": {"kinds": [7]}, "class": "default"}]),
        skip_aware: true,
        expires_at: Utc::now().timestamp() + 3600,
    });
    context.skip_aware = skip_aware_leases(&context.leases);
    context.memberships.insert((channel, carol_key));
    let alice_hex = alice.public_key().to_hex();
    let plain = channel_job(channel, &[]);
    let batch = buzz_db::push::ClaimedMatchBatch {
        community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
        claim_id: uuid::Uuid::nil(),
        jobs: vec![
            plain.clone(),
            channel_job(channel, &[&["p", &alice_hex]]),
            channel_job(channel, &[&["audience", "agents"]]),
        ],
    };
    assert_eq!(
        probes_for(&context, &batch),
        [buzz_db::push::ReadStateProbe {
            channel_id: channel,
            event_id: plain.event.event.id.as_bytes().to_vec(),
            actor: alice_key,
        }]
    );
}

/// A failed or deferred match goes back for another try, even when its
/// other wakes are queued, until its last attempt; a settled match is
/// done. Mutations: complete deferred jobs → RED; retry past the last
/// attempt → RED.
#[test]
fn deferred_and_failed_jobs_retry_until_their_last_attempt() {
    let wake = || buzz_db::push::WakeRequest {
        author: vec![3],
        installation_id: "phone".into(),
        lease_generation: 1,
        event_id: vec![2],
        class: "default".into(),
        expires_at: 0,
    };
    let outcome = |matched: anyhow::Result<JobMatch>| {
        let outcome = JobOutcome::of(matched);
        (outcome.result, outcome.wakes.len(), outcome.again)
    };
    let job = |wakes: usize, deferred: bool| {
        Ok(JobMatch {
            wakes: (0..wakes).map(|_| wake()).collect(),
            deferred,
        })
    };
    assert_eq!(
        [
            outcome(job(0, false)),
            outcome(job(0, true)),
            outcome(job(1, true)),
            outcome(job(1, false)),
            outcome(Err(anyhow::anyhow!("boom"))),
        ],
        [
            ("unmatched", 0, false),
            ("deferred", 0, true),
            ("matched", 1, true),
            ("matched", 1, false),
            ("error", 0, true),
        ]
    );
    let last = buzz_db::push::MAX_MATCH_ATTEMPTS;
    let settled = |attempt: i32, again: bool| {
        let mut settled = Settled::default();
        settled.settle(vec![1], attempt, again);
        (settled.completed.len(), settled.retry.len())
    };
    assert_eq!(
        [
            settled(1, true),
            settled(last - 1, true),
            settled(last, true),
            settled(1, false)
        ],
        [(0, 1), (0, 1), (1, 0), (1, 0)]
    );
}
