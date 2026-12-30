//! The search evaluation on real engines, through the entry points that
//! `buzz-admin search-eval` calls.
//!
//! Needs Postgres (run through `scripts/postgres-test-run.sh -p buzz-search
//! --tests`) and an OpenSearch cluster at `BUZZ_TEST_OPENSEARCH_URL`
//! (default `http://localhost:9200`).

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use buzz_core::channel::{ChannelType, ChannelVisibility};
use buzz_core::CommunityId;
use buzz_db::channel::ChannelUpdate;
use buzz_db::search_index::{IndexGeneration, IndexState};
use buzz_db::{Db, Scope, SearchStore};
use buzz_search::eval::{
    canary_messages, CanaryAuthor, Engine, EvalError, Evaluator, Invariant, InvariantOptions,
    InvariantReport, Judgments, Monitor, MonitorSettings, Outcome, Pick, Probe, ProbeOptions,
    ProbeReport, ProbeSource, Selector, Shape, SideBySide, SkipReason, Skipped, Source,
    FOLDED_LETTERS, MIN_LIVE_CHECKS, RUN_SECONDS_HISTOGRAM, STEM_PAIRS,
};
use buzz_search::indexer::Indexer;
use buzz_search::opensearch::{SearchIndex, MAPPING_VERSION};
use buzz_search::SearchService;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const DAY: i64 = 86_400;
const BOTH: [Engine; 2] = [Engine::Postgres, Engine::OpenSearch];

struct World {
    pool: PgPool,
    db: Db,
    index: SearchIndex,
    indexer: Indexer,
    service: SearchService,
    community: CommunityId,
    channel: Uuid,
    person: Keys,
    agent: Keys,
    now: i64,
}

impl World {
    async fn new() -> Self {
        let pool = search_suite::setup().await;
        let db = Db::from_pool(pool.clone());
        let (base, index) = search_suite::test_index(&db).await;
        let host = format!("{}.eval.example", Uuid::new_v4().simple());
        let community = search_suite::mk_community(&pool, &host).await;
        let (person, agent) = (Keys::generate(), Keys::generate());
        for (keys, owner) in [(&person, None), (&agent, Some(person.public_key()))] {
            sqlx::query(
                "INSERT INTO users(community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
            )
            .bind(community.as_uuid())
            .bind(keys.public_key().to_bytes().to_vec())
            .bind(owner.map(|key| key.to_bytes().to_vec()))
            .execute(&pool)
            .await
            .expect("insert user");
        }
        let mut world = Self {
            indexer: Indexer::new(db.clone(), base),
            service: SearchService::with_opensearch(
                SearchStore::from_pool(pool.clone()),
                index.clone(),
            ),
            pool,
            db,
            index,
            community,
            channel: Uuid::nil(),
            person,
            agent,
            now: chrono::Utc::now().timestamp(),
        };
        world.channel = world.open_channel("general").await;
        world
    }

    async fn host(&self) -> String {
        sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
            .bind(self.community.as_uuid())
            .fetch_one(&self.pool)
            .await
            .expect("host")
    }

    async fn open_channel(&self, name: &str) -> Uuid {
        self.db
            .create_channel(
                Scope::Home(self.community),
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &self.person.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id
    }

    /// Store a message `age` seconds old. Admission refuses old messages,
    /// so this writes the row itself, as the migration of an old one would.
    async fn post(&self, keys: &Keys, channel: Uuid, text: &str, age: i64) -> [u8; 32] {
        self.event(keys, channel, 9, text, age, Vec::new()).await
    }

    async fn event(
        &self,
        keys: &Keys,
        channel: Uuid,
        kind: u16,
        text: &str,
        age: i64,
        tags: Vec<Tag>,
    ) -> [u8; 32] {
        let event = EventBuilder::new(Kind::Custom(kind), text)
            .tags(tags)
            .custom_created_at(Timestamp::from((self.now - age) as u64))
            .sign_with_keys(keys)
            .expect("sign");
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
             channel_id) VALUES ($1, $2, $3, to_timestamp($4), $5, $6, $7, $8, $9)",
        )
        .bind(self.community.as_uuid())
        .bind(event.id.to_bytes().to_vec())
        .bind(event.pubkey.to_bytes().to_vec())
        .bind(self.now - age)
        .bind(i32::from(kind))
        .bind(serde_json::to_value(&event.tags).expect("tags"))
        .bind(text)
        .bind(event.sig.serialize().to_vec())
        .bind(channel)
        .execute(&self.pool)
        .await
        .expect("insert event");
        event.id.to_bytes()
    }

    /// Edit a message of `person` in `channel` to a text no probe matches.
    async fn edit(&self, message: [u8; 32]) {
        let target = Tag::parse(["e", &hex::encode(message)]).expect("e tag");
        self.event(
            &self.person,
            self.channel,
            40003,
            "rewritten",
            60,
            vec![target],
        )
        .await;
    }

    async fn unlist(&self, channel: Uuid) {
        self.db
            .update_channel(
                Scope::Channel(self.community, channel),
                ChannelUpdate {
                    unlisted: Some(true),
                    ..Default::default()
                },
                &self.person.public_key().to_bytes(),
            )
            .await
            .expect("unlist");
    }

    /// Index every message stored so far.
    async fn index_all(&self) {
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
             SELECT community_id, id, created_at FROM events WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("queue every event");
        self.indexer.drain().await.expect("drain the search outbox");
        self.index.refresh().await.expect("refresh the index");
    }

    /// Messages of every shape and age, each with words of its own.
    async fn seed(&self) {
        // The nth made-up word of a kind: letters only, eight of them.
        let word = |kind: &str, n: usize| {
            let letter = |n: usize| (b'a' + (n % 26) as u8) as char;
            format!("{kind}{}{}{}qu", letter(n / 26), letter(n), letter(n * 7))
        };
        let plurals = ["servers", "policies", "invoices", "databases"];
        for n in 0..60 {
            let (one, two) = (word("bra", n), word("tol", n));
            let text = match n % 4 {
                0 => format!("the deploy of {one} waits for {two} again"),
                1 => format!("the {} of {one} moved to {two} today", plurals[n / 4 % 4]),
                2 => format!("the deploy of {one} é{two} is over"),
                _ => format!("release notes on {one} are at https://{two}.example/docs/{two}ide"),
            };
            let keys = if n % 2 == 0 {
                &self.person
            } else {
                &self.agent
            };
            let age = [2 * DAY, 30 * DAY, 200 * DAY][n % 3] + n as i64 * 3_000;
            self.post(keys, self.channel, &text, age).await;
        }
    }

    fn evaluator(&self) -> Evaluator<'_> {
        Evaluator {
            service: &self.service,
            db: &self.db,
            community: self.community,
            relay: [9; 32],
        }
    }

    async fn probe(&self, source: ProbeSource) -> ProbeReport {
        self.evaluator()
            .probe(&BOTH, source, &self.options())
            .await
            .expect("probe run")
    }

    /// A search service with `index` in place of the real OpenSearch.
    fn service_with(&self, index: SearchIndex) -> SearchService {
        SearchService::with_opensearch(SearchStore::from_pool(self.pool.clone()), index)
    }

    /// A probe run with `index` in place of the real OpenSearch.
    async fn probe_with(&self, index: SearchIndex, source: ProbeSource) -> ProbeReport {
        let service = self.service_with(index);
        let evaluator = Evaluator {
            service: &service,
            ..self.evaluator()
        };
        evaluator
            .probe(&BOTH, source, &self.options())
            .await
            .expect("probe run")
    }

    /// The next side-by-side of `session`, with `index` in place of the real
    /// OpenSearch.
    async fn compare_with(
        &self,
        index: SearchIndex,
        report: &ProbeReport,
        session: &mut Judgments,
    ) -> Result<Option<(Probe, SideBySide)>, EvalError> {
        let service =
            SearchService::with_opensearch(SearchStore::from_pool(self.pool.clone()), index);
        let evaluator = Evaluator {
            service: &service,
            ..self.evaluator()
        };
        evaluator.next_side_by_side(report, session).await
    }

    fn options(&self) -> ProbeOptions {
        ProbeOptions {
            // More than there are messages, so all that were drawn are used.
            probes: 700,
            corpus: 600,
            ..ProbeOptions::new(7, self.now)
        }
    }

    async fn post_canary(&self) {
        self.post_canary_as(str::to_owned).await;
    }

    /// Post the canary with each text as `write` changes it.
    async fn post_canary_as(&self, write: impl Fn(&str) -> String) {
        for (n, message) in canary_messages().expect("fixture").iter().enumerate() {
            let keys = match message.author {
                CanaryAuthor::Person => &self.person,
                CanaryAuthor::Agent => &self.agent,
            };
            let text = write(&message.text);
            self.post(keys, self.channel, &text, DAY + n as i64 * 60)
                .await;
        }
    }

    async fn invariants(&self) -> InvariantReport {
        self.invariants_with(self.index.clone()).await
    }

    /// An invariants run with `index` in place of the real OpenSearch.
    async fn invariants_with(&self, index: SearchIndex) -> InvariantReport {
        let options = InvariantOptions {
            messages: 20,
            ..InvariantOptions::new(7, self.now)
        };
        let evaluator = Evaluator {
            service: &self.service_with(index),
            ..self.evaluator()
        };
        evaluator
            .invariants(&BOTH, &options)
            .await
            .expect("invariants run")
    }

    async fn close(self) {
        self.index.delete().await.expect("delete test index");
        self.pool.close().await;
    }
}

/// Recall and MRR of each shape on `engine`.
fn scores(report: &ProbeReport, engine: Engine) -> BTreeMap<Shape, (f64, f64)> {
    report
        .shapes
        .iter()
        .filter_map(|shape| {
            let scores = shape.engines.get(&engine)?;
            Some((shape.shape, (scores.recall60, scores.mrr)))
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn each_shape_ranks_as_its_engine_can() {
    let world = World::new().await;
    world.seed().await;
    world.index_all().await;

    let report = world.probe(ProbeSource::Sample).await;
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.dropped, Default::default());
    let index = report.index.as_ref().expect("the index searched");
    assert_eq!(index.name, world.index.index_name());
    assert_eq!(index.mapping_version, Some(MAPPING_VERSION as i32));
    for shape in &report.shapes {
        assert!(shape.probes >= 5, "{:?}: {}", shape.shape, shape.probes);
        assert!(shape.paired.is_some());
    }
    let (postgres, opensearch) = (
        scores(&report, Engine::Postgres),
        scores(&report, Engine::OpenSearch),
    );
    for shape in [Shape::Rare2, Shape::Rare3, Shape::Prefix2, Shape::Prefix3] {
        assert_eq!(postgres[&shape], (1.0, 1.0), "postgres {shape:?}");
        assert_eq!(opensearch[&shape], (1.0, 1.0), "opensearch {shape:?}");
    }
    // Postgres stores a link's path as one word, so it finds one segment
    // only in a message that also holds it outside the link.
    for shape in [Shape::Accent, Shape::Stem, Shape::Url] {
        assert_eq!(postgres[&shape].0, 0.0, "postgres {shape:?}");
        assert_eq!(opensearch[&shape].0, 1.0, "opensearch {shape:?}");
    }
    assert_eq!(postgres[&Shape::Partial1].0, 1.0);
    assert_eq!(opensearch[&Shape::Partial1].0, 0.0);
    assert_eq!(postgres[&Shape::Partial].0, 1.0);

    // Nothing in the report can be read as message or query text.
    let saved = serde_json::to_string(&report).expect("serialize");
    for text in ["bra", "tol", "deploy", "server", "polic", "example", "docs"] {
        assert!(!saved.contains(text), "the report holds {text:?}");
    }

    world.close().await;
}

/// The other message ends in a longer word than the target. Only a search in
/// prefix mode returns it: Postgres takes the last word as the start of a
/// longer one, and OpenSearch makes it optional.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn whole_words_are_searched_in_prefix_mode_too() {
    let world = World::new().await;
    let target = "tamsin marlowbrook quarryfield";
    let target = world.post(&world.person, world.channel, target, DAY).await;
    let longer = "tamsin marlowbrook quarryfieldworks";
    world
        .post(&world.person, world.channel, longer, 2 * DAY)
        .await;
    world.index_all().await;

    let report = world.probe(ProbeSource::Sample).await;
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    for (shape, hits) in [
        (Shape::Rare2, 1),
        (Shape::Rare3, 1),
        (Shape::Prefix2, 2),
        (Shape::Prefix3, 2),
    ] {
        let mut results = report.results.iter();
        let result = results
            .find(|result| result.probe.shape == shape && result.probe.event_id.0 == target)
            .expect("a probe of the target");
        for engine in BOTH {
            let rank = &result.ranks[&engine];
            assert!(rank.rank.is_some(), "{engine:?} misses {shape:?}");
            assert_eq!(rank.top10.hits, hits, "{engine:?} {shape:?}");
        }
    }
    world.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_saved_report_runs_again_without_changed_targets() {
    let world = World::new().await;
    world.seed().await;
    let hidden = world.open_channel("hidden-later").await;
    for n in 0..12 {
        let text = format!("the quarry of marlow{n}x sits beside the brook");
        world.post(&world.person, hidden, &text, DAY + n * 60).await;
    }
    world.index_all().await;

    let first = world.probe(ProbeSource::Sample).await;
    let json = serde_json::to_string(&first).expect("serialize");
    let saved = || ProbeSource::Saved(Box::new(ProbeReport::from_json(&json).expect("read")));
    let again = world.probe(saved()).await;
    assert_eq!(first.results, again.results);

    let in_hidden: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT id FROM events WHERE community_id = $1 AND channel_id = $2")
            .bind(world.community.as_uuid())
            .bind(hidden)
            .fetch_all(&world.pool)
            .await
            .expect("hidden messages");
    let probes_of = |id: &[u8]| {
        let of = |result: &&buzz_search::eval::ProbeResult| result.probe.event_id.0 == id;
        first.results.iter().filter(of).count() as u32
    };
    let unlisted: u32 = in_hidden.iter().map(|id| probes_of(id)).sum();
    assert!(unlisted > 0, "the sample reaches the second channel");
    let mut others = first
        .results
        .iter()
        .map(|result| result.probe.event_id.0)
        .filter(|id| !in_hidden.iter().any(|hidden| hidden == id));
    let edited = others.next().expect("a target");
    let deleted = others.find(|id| *id != edited).expect("another target");

    world.unlist(hidden).await;
    world.edit(edited).await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(world.community.as_uuid())
        .bind(&deleted[..])
        .execute(&world.pool)
        .await
        .expect("delete");

    let after = world.probe(saved()).await;
    assert_eq!(after.dropped.edited, probes_of(&edited));
    assert_eq!(after.dropped.unreadable, unlisted + probes_of(&deleted));
    assert_eq!(
        after.results.len() as u32 + after.dropped.edited + after.dropped.unreadable,
        first.results.len() as u32
    );

    let mut foreign = first;
    foreign.community = Uuid::new_v4();
    assert!(world
        .evaluator()
        .probe(
            &BOTH,
            ProbeSource::Saved(Box::new(foreign)),
            &world.options()
        )
        .await
        .is_err());
    world.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn postgres_alone_needs_no_opensearch_and_the_other_engine_is_never_guessed() {
    let world = World::new().await;
    world.seed().await;
    let alone = SearchService::new(SearchStore::from_pool(world.pool.clone()));
    let evaluator = Evaluator {
        service: &alone,
        ..world.evaluator()
    };
    let report = evaluator
        .probe(&[Engine::Postgres], ProbeSource::Sample, &world.options())
        .await
        .expect("postgres run");
    assert_eq!(report.engines, [Engine::Postgres]);
    assert_eq!(report.index, None);
    assert!(report.gated_mean.engines.contains_key(&Engine::Postgres));
    assert!(report.gated_mean.paired.is_none());
    assert!(!report.results.is_empty());
    assert!(evaluator
        .probe(&BOTH, ProbeSource::Sample, &world.options())
        .await
        .is_err());

    // Nothing was indexed, so OpenSearch finds nothing: were its searches
    // answered by Postgres, it would score the same.
    let report = world.probe(ProbeSource::Sample).await;
    assert!(report
        .results
        .iter()
        .all(|result| { result.ranks[&Engine::OpenSearch].rank.is_none() }));
    assert_eq!(scores(&report, Engine::Postgres)[&Shape::Rare2].0, 1.0);
    world.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn both_engines_follow_every_rule_on_the_canary_and_live_messages() {
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;

    let report = world.invariants().await;
    let index = report.index.as_ref().expect("the index searched");
    assert_eq!(index.name, world.index.index_name());
    // Postgres reads the `https:` of a link apart from the rest in a query,
    // but not in a message, so it can't find a message by a text that holds
    // a link.
    let links: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND content LIKE '%https:%'",
    )
    .bind(world.community.as_uuid())
    .fetch_all(&world.pool)
    .await
    .expect("messages with links");
    for problem in &report.problems {
        assert_eq!(
            (problem.engine, problem.invariant, problem.source),
            (Engine::Postgres, Invariant::ExactTextFirst, Source::Live),
            "{problem:?}"
        );
        assert!(links.iter().any(|id| id[..] == problem.events[0].0));
    }
    for engine in BOTH {
        assert_eq!(report.canary[&engine], Outcome::Pass);
        for invariant in Invariant::ALL {
            let checked = |source| {
                report.counts.iter().any(|counts| {
                    (counts.invariant, counts.source, counts.engine) == (invariant, source, engine)
                        && counts.pass > 0
                })
            };
            assert!(checked(Source::Canary), "{invariant:?} on {engine:?}");
            // The long and the short message exist only on the canary.
            assert_eq!(
                checked(Source::Live),
                invariant != Invariant::ShortBeatsScattered,
                "{invariant:?} on {engine:?}"
            );
        }
    }
    world.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_canary_opensearch_lacks_fails_and_one_never_posted_is_inconclusive() {
    let world = World::new().await;
    world.seed().await;
    world.index_all().await;
    let missing = world.invariants().await;
    for engine in BOTH {
        assert_eq!(missing.canary[&engine], Outcome::Inconclusive);
    }

    // Posted, and never indexed.
    world.post_canary().await;
    let unindexed = world.invariants().await;
    assert_eq!(unindexed.canary[&Engine::Postgres], Outcome::Pass);
    assert_eq!(unindexed.canary[&Engine::OpenSearch], Outcome::Fail);
    world.close().await;
}

/// Every message of a canary-only community is a fixture text, so nothing
/// there says how well search works on what people write.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_canary_alone_is_checked_and_makes_no_probe_or_live_check() {
    let world = World::new().await;
    world.post_canary().await;
    world.index_all().await;

    let report = world.probe(ProbeSource::Sample).await;
    assert_eq!(report.corpus, 0);
    assert!(report.results.is_empty(), "{} probes", report.results.len());
    assert!(report.failed.is_empty());
    // No score at all, not a perfect one.
    for mean in [
        &report.gated_mean,
        &report.gated_mean_with_url,
        &report.full_mean,
    ] {
        assert!(mean.engines.is_empty() && mean.paired.is_none());
    }
    assert!(report
        .shapes
        .iter()
        .all(|shape| shape.probes == 0 && shape.engines.is_empty() && shape.paired.is_none()));

    let report = world.invariants().await;
    for engine in BOTH {
        assert_eq!(report.canary[&engine], Outcome::Pass);
    }
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    let live = report.counts.iter().filter(|c| c.source == Source::Live);
    assert_eq!(live.count(), 0);
    world.close().await;
}

/// The only other messages were written in the seconds before the canary,
/// which was posted four times. Nearly every random time is after it.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_canary_hides_no_other_message_from_the_sample() {
    let world = World::new().await;
    let mut written = Vec::new();
    for keys in [&world.person, &world.agent] {
        for text in ["the quarry of marlowx floods", "the brook by tamsinx froze"] {
            let age = DAY + 7 * 60 + 1 + written.len() as i64;
            written.push(world.post(keys, world.channel, text, age).await);
        }
    }
    for spaces in 1..=4 {
        world
            .post_canary_as(|text| text.replace(' ', &" ".repeat(spaces)))
            .await;
    }
    world.index_all().await;

    let report = world.probe(ProbeSource::Sample).await;
    assert_eq!(report.corpus, written.len());
    let mut targets: Vec<_> = report.results.iter().map(|r| r.probe.event_id.0).collect();
    targets.sort();
    targets.dedup();
    written.sort();
    assert_eq!(targets, written);
    world.close().await;
}

/// A build that still sampled the canary may have written the report.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_saved_report_runs_no_probe_of_the_canary() {
    let world = World::new().await;
    world.seed().await;
    let text = &canary_messages().expect("fixture")[0].text;
    let canary = world.post(&world.person, world.channel, text, DAY).await;
    world.index_all().await;

    let mut saved = world.probe(ProbeSource::Sample).await;
    let others = saved.results.len();
    let mut of_canary = saved
        .results
        .iter()
        .find(|result| result.probe.shape == Shape::Rare2)
        .expect("a rare2 probe")
        .clone();
    of_canary.probe.event_id.0 = canary;
    of_canary.probe.created_at = world.now - DAY;
    of_canary.probe.selector = Selector::Words(vec![1, 2]);
    saved.results.push(of_canary);

    let again = world.probe(ProbeSource::Saved(Box::new(saved))).await;
    assert_eq!(again.dropped.unfit, 1);
    assert_eq!(again.results.len(), others);
    assert!(again.results.iter().all(|r| r.probe.event_id.0 != canary));
    world.close().await;
}

/// Finding the canary ignores case and spacing, so its checks must too.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_canary_posted_in_other_case_and_spacing_passes() {
    let world = World::new().await;
    world
        .post_canary_as(|text| {
            let (first, rest) = text.split_at(1);
            format!("{}{}", first.to_uppercase(), rest.replace(' ', "  "))
        })
        .await;
    world.index_all().await;

    let report = world.invariants().await;
    for engine in BOTH {
        assert_eq!(
            report.canary[&engine],
            Outcome::Pass,
            "{:?}",
            report.problems
        );
    }
    world.close().await;
}

/// A stand-in for OpenSearch that calls `before` with the number of each
/// search, counted from 0, and then answers it with every message of `hits`.
async fn fake_opensearch<F, Fut>(hits: &[([u8; 32], i64)], before: F) -> SearchIndex
where
    F: Fn(usize) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    let hits: Vec<Value> = hits
        .iter()
        .map(|(id, at)| {
            let (id, author) = (hex::encode(id), hex::encode([0; 32]));
            let source = json!({ "event_id": id, "created_at": at, "kind": 9, "author": author });
            json!({ "_score": 1.0, "_source": source })
        })
        .collect();
    let answer = json!({ "timed_out": false, "hits": { "hits": hits } });
    let searches = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().fallback(move || {
        let (before, answer) = (before.clone(), answer.clone());
        let search = searches.fetch_add(1, Ordering::SeqCst);
        async move {
            before(search).await;
            axum::Json(answer)
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    opensearch_at(&url)
}

/// A client of the cluster at `url`, aimed at an index as at a recorded
/// generation, so a search of it reaches `url`.
fn opensearch_at(url: &str) -> SearchIndex {
    opensearch_index_at(url, "eval-messages-v1")
}

/// The same, aimed at the index `name`.
fn opensearch_index_at(url: &str, name: &str) -> SearchIndex {
    let base = search_suite::opensearch_client_at(url, "eval-");
    let names = base.generation_names(1);
    base.at(&IndexGeneration {
        generation: 1,
        index_name: name.into(),
        write_alias: names.write_alias,
        mapping_version: MAPPING_VERSION as i32,
        state: IndexState::Active,
        created_age: None,
        promoted_age: None,
    })
}

/// The real OpenSearch, except that it refuses each search whose number,
/// counted from 0, `fails`. Also gives how many searches it was asked.
async fn failing_opensearch(
    index: &SearchIndex,
    fails: impl Fn(usize) -> bool + Clone + Send + Sync + 'static,
) -> (SearchIndex, Arc<AtomicUsize>) {
    proxied_opensearch(index, move |search| std::future::ready(fails(search))).await
}

/// The same, where `fails` can take its time before the search is made.
async fn proxied_opensearch<F, Fut>(
    index: &SearchIndex,
    fails: F,
) -> (SearchIndex, Arc<AtomicUsize>)
where
    F: Fn(usize) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = bool> + Send,
{
    let real = search_suite::opensearch_url();
    let searches = Arc::new(AtomicUsize::new(0));
    let asked = searches.clone();
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let search = searches.fetch_add(1, Ordering::SeqCst);
        let (refused, client) = (fails.clone(), client.clone());
        let url = format!("{}{}", real.trim_end_matches('/'), request.uri());
        async move {
            if refused(search).await {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            let body = axum::body::to_bytes(request.into_body(), usize::MAX);
            let answer = client
                .post(url)
                .header("content-type", "application/json")
                .body(body.await.expect("search"))
                .send()
                .await
                .expect("OpenSearch");
            (
                answer.status(),
                answer.bytes().await.expect("answer").into(),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (opensearch_index_at(&url, index.index_name()), asked)
}

/// A search that fails twice says nothing about its rule, and nothing about
/// the checks before and after it.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_failed_search_leaves_its_check_inconclusive_and_the_run_goes_on() {
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    let (index, asked) = failing_opensearch(&world.index, |_| false).await;
    let sound = world.invariants_with(index).await;
    assert_eq!(sound.canary[&Engine::OpenSearch], Outcome::Pass);
    let all = asked.load(Ordering::SeqCst);
    let live_checks = |report: &buzz_search::eval::InvariantReport| -> Vec<_> {
        let live = report.counts.iter().filter(|c| c.source == Source::Live);
        live.map(|c| (c.invariant, c.engine, c.pass + c.fail + c.inconclusive))
            .collect()
    };

    // Every search of the canary, and one of each kind on live messages.
    let canary: u32 = sound
        .counts
        .iter()
        .filter(|c| (c.source, c.engine) == (Source::Canary, Engine::OpenSearch))
        .map(|c| c.pass)
        .sum();
    // One search has no filter, and is no check of its own.
    let canary = canary as usize + 1;
    for failing in (0..canary).chain([canary, all - 6, all - 5, all - 1]) {
        let (index, _) =
            failing_opensearch(&world.index, move |n| n == failing || n == failing + 1).await;
        let report = world.invariants_with(index).await;
        assert_eq!(report.stopped, None);
        assert_eq!(report.canary[&Engine::Postgres], Outcome::Pass);
        let opensearch = report.canary[&Engine::OpenSearch];
        let expected = if failing < canary {
            Outcome::Inconclusive
        } else {
            Outcome::Pass
        };
        assert_eq!(opensearch, expected, "search {failing}");
        let failed: Vec<_> = report
            .problems
            .iter()
            .filter(|problem| problem.engine == Engine::OpenSearch)
            .collect();
        assert!(!failed.is_empty(), "search {failing}");
        for problem in failed {
            assert_eq!(problem.outcome, Outcome::Inconclusive, "{problem:?}");
            let reason = problem.reason.as_deref().unwrap_or_default();
            assert!(
                reason.starts_with("the opensearch search failed"),
                "{reason}"
            );
        }
        // A failed search counts against every check that needed it.
        assert_eq!(
            live_checks(&report),
            live_checks(&sound),
            "search {failing}"
        );
        // The rules are still checked on live messages.
        let live = report.counts.iter().filter(|c| c.source == Source::Live);
        assert_eq!(live.filter(|c| c.pass > 0).count(), 6, "search {failing}");
    }
    world.close().await;
}

/// An engine that stays down ends the run, and what was checked is kept.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_invariants_run_that_gives_up_keeps_what_it_checked() {
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    for (from, opensearch) in [(0, Outcome::Inconclusive), (40, Outcome::Pass)] {
        let (index, asked) = failing_opensearch(&world.index, move |n| n >= from).await;
        let report = world.invariants_with(index).await;
        let stopped = report.stopped.as_deref().unwrap_or_default();
        assert!(stopped.starts_with("opensearch search failed"), "{stopped}");
        // Five searches in a row, each tried twice.
        assert_eq!(asked.load(Ordering::SeqCst), from + 10);
        assert_eq!(report.canary[&Engine::Postgres], Outcome::Pass);
        assert_eq!(report.canary[&Engine::OpenSearch], opensearch);
    }
    world.close().await;
}

/// Without the canary the run goes on too, and says why it has none.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_canary_that_cannot_be_looked_up_is_inconclusive() {
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    // Connections that can read messages but not search them.
    let schema = format!("broken_{}", Uuid::new_v4().simple());
    let down = format!(
        "CREATE SCHEMA {schema}; \
         CREATE FUNCTION {schema}.websearch_to_tsquery(regconfig, text) RETURNS tsquery \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'down'; END $$"
    );
    let run = |sql| sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(&world.pool);
    run(down).await.expect("break search");
    let path = format!("{schema},pg_catalog,public");
    let options = world.pool.connect_options().as_ref().clone();
    let pool = PgPool::connect_with(options.options([("search_path", path)]))
        .await
        .expect("connect");
    let service = SearchService::with_opensearch(SearchStore::from_pool(pool), world.index.clone());
    let evaluator = Evaluator {
        service: &service,
        ..world.evaluator()
    };
    let options = InvariantOptions::new(7, world.now);
    let report = evaluator.invariants(&BOTH, &options).await;
    run(format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .expect("drop schema");
    let report = report.expect("a report");
    assert!(report.stopped.is_some());
    for engine in BOTH {
        assert_eq!(report.canary[&engine], Outcome::Inconclusive);
    }
    let reason = report.problems[0].reason.as_deref().unwrap_or_default();
    assert!(
        reason.starts_with("canary not usable: the postgres search for it failed"),
        "{reason}"
    );
    let live = |c: &&buzz_search::eval::CheckCounts| {
        (c.source, c.engine) == (Source::Live, Engine::OpenSearch) && c.pass > 0
    };
    assert_eq!(report.counts.iter().filter(live).count(), 1);
    world.close().await;
}

/// The verdict needs so many live checks of every rule, which the usual run
/// has to be able to give.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_usual_run_decides_enough_live_checks_of_every_rule() {
    let world = World::new().await;
    for n in 0..60 {
        let text = format!("the deploy of bramble{n}qa waits for tolber{n}qa and wexford{n}qa");
        world
            .post(&world.person, world.channel, &text, DAY + n * 60)
            .await;
    }
    world.index_all().await;
    let options = InvariantOptions::new(7, world.now);
    let report = world.evaluator().invariants(&BOTH, &options).await;
    let report = report.expect("invariants run");
    for rule in Invariant::LIVE {
        let mut counts = report.counts.iter();
        let counts = counts.find(|c| {
            (c.invariant, c.source, c.engine) == (rule, Source::Live, Engine::OpenSearch)
        });
        let counts = counts.expect("live checks");
        assert!(counts.pass >= MIN_LIVE_CHECKS, "{counts:?}");
    }
    world.close().await;
}

/// An engine that finds nothing breaks no filter and no order, and finds no
/// message of ours either.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_engine_that_finds_nothing_passes_no_live_check() {
    let world = World::new().await;
    world.seed().await;
    let empty = fake_opensearch(&[], |_| async {}).await;
    let report = world.invariants_with(empty).await;
    for invariant in Invariant::ALL {
        if invariant == Invariant::ShortBeatsScattered {
            continue;
        }
        let counts = report.counts.iter().find(|c| {
            (c.invariant, c.source, c.engine) == (invariant, Source::Live, Engine::OpenSearch)
        });
        let counts = counts.expect("live checks");
        assert!(counts.pass == 0 && counts.fail > 0, "{counts:?}");
    }
    world.close().await;
}

/// A message deleted or edited between two searches is in one page and not
/// in the other, which is no engine's fault.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_message_changed_during_a_live_check_is_no_failure() {
    let world = Arc::new(World::new().await);
    let text = "the deploy of brambleqa waits for tolberqa";
    let changed = world.post(&world.person, world.channel, text, DAY).await;
    world
        .post(&world.person, world.channel, text, 2 * DAY)
        .await;
    world.index_all().await;
    let sql = |sql: &'static str| {
        let world = world.clone();
        async move {
            sqlx::query(sql)
                .bind(world.community.as_uuid())
                .bind(changed.to_vec())
                .execute(&world.pool)
                .await
                .expect("change the message");
        }
    };
    let undo = "DELETE FROM events WHERE community_id = $1 AND kind = 40003 AND $2 IS NOT NULL";
    let undelete = "UPDATE events SET deleted_at = NULL WHERE community_id = $1 AND id = $2";

    let (index, asked) = failing_opensearch(&world.index, |_| false).await;
    let failed = |report: &InvariantReport| -> Vec<_> {
        let problems = report.problems.iter();
        problems
            .filter(|problem| problem.outcome == Outcome::Fail)
            .cloned()
            .collect()
    };
    assert_eq!(failed(&world.invariants_with(index).await), []);
    for delete in [true, false] {
        for at in 0..asked.load(Ordering::SeqCst) {
            let of = world.clone();
            let (index, _) = proxied_opensearch(&world.index, move |search| {
                let world = of.clone();
                async move {
                    if search == at && delete {
                        sqlx::query("UPDATE events SET deleted_at = now() WHERE id = $1")
                            .bind(changed.to_vec())
                            .execute(&world.pool)
                            .await
                            .expect("delete");
                    } else if search == at {
                        world.edit(changed).await;
                    }
                    false
                }
            })
            .await;
            let report = world.invariants_with(index).await;
            assert_eq!(failed(&report), [], "delete {delete} at search {at}");
            assert_eq!(report.stopped, None);
            sql(undo).await;
            sql(undelete).await;
        }
    }
    world.index.delete().await.expect("delete test index");
}

/// Half the results would be of one index and half of another.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_run_over_two_indexes_gives_no_report() {
    let world = Arc::new(World::new().await);
    let text = "the deploy of brambleqa waits for tolberqa";
    let target = world.post(&world.person, world.channel, text, DAY).await;
    // Under the prefix of the stand-in's client.
    let activate = "UPDATE search_index_generations SET index_name = $1";
    let activated = |name| sqlx::query(activate).bind(name).execute(&world.pool);
    for invariants in [false, true] {
        activated("eval-messages-v1").await.expect("name the index");
        let changed = world.clone();
        let index = fake_opensearch(&[(target, world.now - DAY)], move |search| {
            let world = changed.clone();
            async move {
                if search == 0 {
                    sqlx::query(activate)
                        .bind("eval-messages-v2")
                        .execute(&world.pool)
                        .await
                        .expect("change the active index");
                    tokio::time::sleep(buzz_search::target::CACHE_AGE).await;
                }
            }
        })
        .await;
        let service = world
            .service_with(index)
            .with_index_registry(world.db.search_index_store());
        let evaluator = Evaluator {
            service: &service,
            ..world.evaluator()
        };
        let options = world.options();
        let ran = if invariants {
            let options = InvariantOptions::new(7, world.now);
            evaluator.invariants(&BOTH, &options).await.map(drop)
        } else {
            let probed = evaluator.probe(&BOTH, ProbeSource::Sample, &options);
            probed.await.map(drop)
        };
        let error = ran.expect_err("two indexes").to_string();
        assert!(error.contains("another search index"), "{error}");
    }
    world.index.delete().await.expect("delete test index");
}

/// Postgres splits some words, and a search in prefix mode finds nothing
/// when the last part is short. No probe may end in one, however rare it is.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn postgres_finds_every_word_a_probe_ends_with_in_prefix_mode() {
    let world = World::new().await;
    let words = ["7e3fa", "3e2b", "9e81cafe12", "km²", "x²yz", "ⓐⓑⓒ"];
    for (n, word) in words.iter().enumerate() {
        let text = format!("restart osprey during migration {word}");
        let age = DAY + n as i64 * 20 * DAY;
        world.post(&world.person, world.channel, &text, age).await;
    }
    let report = world
        .evaluator()
        .probe(&[Engine::Postgres], ProbeSource::Sample, &world.options())
        .await
        .expect("postgres run");
    for shape in [Shape::Prefix2, Shape::Prefix3, Shape::Partial] {
        let of_shape = report.results.iter().filter(|r| r.probe.shape == shape);
        assert_eq!(of_shape.count(), words.len(), "{shape:?}");
    }
    for result in &report.results {
        let rank = result.ranks[&Engine::Postgres].rank;
        assert!(rank.is_some(), "{:?}", result.probe);
    }
    world.close().await;
}

/// While OpenSearch answers the first search, that search's message is
/// edited and another channel is unlisted.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_change_between_the_two_searches_drops_the_probe_and_hides_the_hit() {
    let world = Arc::new(World::new().await);
    let hidden = world.open_channel("hidden-later").await;
    let in_hidden = world
        .post(&world.person, hidden, "the quarry of marlowqu", 2 * DAY)
        .await;
    let mut hits = vec![(in_hidden, world.now - 2 * DAY)];
    for (n, text) in [
        "the deploy of brambleqa waits for tolberqa",
        "the deploy of wexfordqa waits for sundryqa",
        "the deploy of pellamqa waits for orvilleqa",
    ]
    .iter()
    .enumerate()
    {
        let age = 3 * DAY + n as i64 * 3_000;
        let id = world.post(&world.person, world.channel, text, age).await;
        hits.push((id, world.now - age));
    }
    let mut saved = world
        .probe_with(
            fake_opensearch(&hits, |_| async {}).await,
            ProbeSource::Sample,
        )
        .await;
    saved
        .results
        .retain(|r| r.probe.shape == Shape::Rare2 && r.probe.event_id.0 != in_hidden);
    assert_eq!(saved.results.len(), 3);
    assert!(saved
        .results
        .iter()
        .all(|r| r.ranks[&Engine::OpenSearch].top10.hits == 4));

    let first = saved.results[0].probe.event_id.0;
    let changed = world.clone();
    let index = fake_opensearch(&hits, move |search| {
        let world = changed.clone();
        async move {
            if search == 0 {
                world.edit(first).await;
                world.unlist(hidden).await;
            }
        }
    })
    .await;
    let report = world
        .probe_with(index, ProbeSource::Saved(Box::new(saved)))
        .await;
    assert_eq!((report.dropped.edited, report.results.len()), (1, 2));
    for result in &report.results {
        assert_ne!(result.probe.event_id.0, first);
        let opensearch = result.ranks[&Engine::OpenSearch];
        assert_eq!(opensearch.top10.hits, 3, "the unlisted hit is left out");
        let place = hits
            .iter()
            .position(|(id, _)| *id == result.probe.event_id.0);
        assert_eq!(opensearch.rank, place.map(|place| place as u32));
    }
    world.index.delete().await.expect("delete test index");
}

/// Postgres ranks two copies of a message above it. While OpenSearch
/// searches, one is edited and the other's channel is unlisted, so by the
/// time the ranks are scored neither may count for either engine.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_copy_changed_between_the_two_searches_counts_for_neither_engine() {
    let world = Arc::new(World::new().await);
    let hidden = world.open_channel("hidden-later").await;
    let text = "the deploy of brambleqa waits for tolberqa";
    let mut hits = Vec::new();
    for (channel, age) in [
        (hidden, 2 * DAY),
        (world.channel, 3 * DAY),
        (world.channel, 4 * DAY),
    ] {
        let id = world.post(&world.person, channel, text, age).await;
        hits.push((id, world.now - age));
    }
    let (copy, target) = (hits[1].0, hits[2].0);
    let index = fake_opensearch(&hits, |_| async {}).await;
    let mut saved = world.probe_with(index, ProbeSource::Sample).await;
    saved
        .results
        .retain(|r| r.probe.shape == Shape::Rare2 && r.probe.event_id.0 == target);
    assert_eq!(saved.results.len(), 1);
    for engine in BOTH {
        let ranks = saved.results[0].ranks[&engine];
        assert_eq!((ranks.rank, ranks.top10.hits), (Some(1), 3));
    }

    let changed = world.clone();
    let index = fake_opensearch(&hits, move |_| {
        let world = changed.clone();
        async move {
            world.edit(copy).await;
            world.unlist(hidden).await;
        }
    })
    .await;
    let report = world
        .probe_with(index, ProbeSource::Saved(Box::new(saved)))
        .await;
    assert_eq!(report.results.len(), 1);
    for engine in BOTH {
        let ranks = report.results[0].ranks[&engine];
        assert_eq!((ranks.rank, ranks.top10.hits), (Some(2), 2), "{engine:?}");
    }
    world.index.delete().await.expect("delete test index");
}

/// The shapes a judging session needs.
const COUNTED: [Shape; 5] = [
    Shape::Rare2,
    Shape::Rare3,
    Shape::Prefix2,
    Shape::Prefix3,
    Shape::Url,
];

/// Give `report` a probe of each counted shape it lacks. No query can be made
/// from it, so it is skipped without a search.
fn fill_up(report: &mut ProbeReport) {
    for shape in COUNTED {
        if !report.results.iter().any(|r| r.probe.shape == shape) {
            let mut filler = report.results[0].clone();
            filler.probe.shape = shape;
            filler.probe.selector = Selector::Words(Vec::new());
            report.results.push(filler);
        }
    }
}

/// The judge sees text as it is after both searches, and never a message
/// hidden by then.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_side_by_side_shows_edits_and_hides_what_was_hidden_meanwhile() {
    let world = Arc::new(World::new().await);
    let hidden = world.open_channel("hidden-later").await;
    let text = "the deploy of brambleqa waits for tolberqa";
    let mut posted = Vec::new();
    for (channel, text, age) in [
        (world.channel, text, 4 * DAY),
        (
            world.channel,
            "tolberqa waits for the deploy of brambleqa",
            3 * DAY,
        ),
        (hidden, text, 2 * DAY),
    ] {
        let id = world.post(&world.person, channel, text, age).await;
        posted.push((id, world.now - age));
    }
    let [target, other, copy] = [posted[0].0, posted[1].0, posted[2].0];
    let hits = [posted[0], posted[1]];
    let index = fake_opensearch(&hits, |_| async {}).await;
    let mut report = world.probe_with(index, ProbeSource::Sample).await;
    report
        .results
        .retain(|r| r.probe.shape == Shape::Rare2 && r.probe.event_id.0 == target);
    fill_up(&mut report);
    let session = || Judgments::new(&report, &COUNTED, 5, 1).expect("session");

    let changed = world.clone();
    let index = fake_opensearch(&hits, move |_| {
        let world = changed.clone();
        async move { world.edit(other).await }
    })
    .await;
    let mut judged = session();
    let (_, shown) = world
        .compare_with(index, &report, &mut judged)
        .await
        .expect("side by side")
        .expect("a comparison");
    let of = |engine: Engine| {
        let hits = shown.lists[&engine].iter();
        hits.map(|hit| (hit.event_id.0, hit.text.as_str()))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(
        of(Engine::Postgres),
        BTreeMap::from([(target, text), (other, "rewritten"), (copy, text)])
    );
    assert_eq!(
        of(Engine::OpenSearch),
        BTreeMap::from([(target, text), (other, "rewritten")])
    );
    assert!(judged.judged.is_empty() && judged.skipped.is_empty());

    // Postgres found the copy before its channel was unlisted.
    let changed = world.clone();
    let index = fake_opensearch(&hits, move |_| {
        let world = changed.clone();
        async move { world.unlist(hidden).await }
    })
    .await;
    let mut judged = session();
    let next = world.compare_with(index, &report, &mut judged).await;
    assert!(next.expect("side by side").is_none());
    assert_eq!(judged.skipped[0].reason, SkipReason::HiddenHit);

    // OpenSearch returns a message that nobody may read any more. Without it
    // the lists would be the same.
    let index = fake_opensearch(&posted, |_| async {}).await;
    let mut judged = session();
    let next = world.compare_with(index, &report, &mut judged).await;
    assert!(next.expect("side by side").is_none());
    assert_eq!(judged.skipped[0].reason, SkipReason::HiddenHit);

    world.edit(target).await;
    let mut judged = session();
    let index = fake_opensearch(&hits, |_| async {}).await;
    let next = world.compare_with(index, &report, &mut judged).await;
    assert!(next.expect("side by side").is_none());
    assert_eq!(judged.skipped[0].reason, SkipReason::TargetChanged);
    world.index.delete().await.expect("delete test index");
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn equal_lists_are_ties_and_an_outage_uses_up_no_probe() {
    let world = World::new().await;
    for n in 0..3 {
        let text = format!("the deploy of bramble{n}qa waits for tolber{n}qa and wexford{n}qa");
        world
            .post(&world.person, world.channel, &text, (2 + n) * DAY)
            .await;
    }
    world.index_all().await;
    let mut report = world.probe(ProbeSource::Sample).await;
    fill_up(&mut report);
    let session = || {
        let mut session = Judgments::new(&report, &COUNTED, 6, 1).expect("session");
        // Nothing to search for, so nothing to fail.
        let links = report.results.iter().map(|result| &result.probe);
        for probe in links.filter(|probe| probe.shape == Shape::Url) {
            session.skipped.push(Skipped {
                probe: probe.clone(),
                reason: SkipReason::TargetChanged,
                engine: None,
            });
        }
        session
    };

    let mut judged = session();
    let next = world
        .compare_with(world.index.clone(), &report, &mut judged)
        .await;
    assert!(next.expect("side by side").is_none());
    assert_eq!(judged.judged.len(), 6);
    assert!(judged
        .judged
        .iter()
        .all(|judgment| judgment.identical && judgment.pick == Pick::Tie));

    // One search fails twice. The verdict has to know, and whose it was.
    let (failing, _) = failing_opensearch(&world.index, |n| n < 2).await;
    let mut judged = session();
    let next = world.compare_with(failing, &report, &mut judged).await;
    assert!(next.expect("side by side").is_none());
    assert_eq!((judged.judged.len(), judged.skipped.len()), (6, 2));
    let skipped = &judged.skipped[1];
    assert_eq!(skipped.reason, SkipReason::SearchFailed);
    assert_eq!(skipped.engine, Some(Engine::OpenSearch));

    // The index changed after the report was made.
    let mut older = report.clone();
    older.index.as_mut().expect("index").name.push_str("-older");
    let mut judged = Judgments::new(&older, &COUNTED, 6, 1).expect("session");
    let next = world
        .compare_with(world.index.clone(), &older, &mut judged)
        .await;
    let error = next.err().expect("another index").to_string();
    assert!(error.contains("another search index"), "{error}");
    assert!(judged.judged.is_empty() && judged.skipped.is_empty());

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind")
        .local_addr()
        .expect("address");
    let down = opensearch_at(&format!("http://{closed}"));
    let mut judged = session();
    let next = world.compare_with(down, &report, &mut judged).await;
    assert!(matches!(
        next,
        Err(EvalError::Search {
            engine: Engine::OpenSearch,
            ..
        })
    ));
    assert_eq!(judged, session());
    world.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn no_message_younger_than_the_minimum_age_is_drawn() {
    let world = World::new().await;
    world.seed().await;
    for days in [30, 100] {
        let options = ProbeOptions {
            min_age: std::time::Duration::from_secs(days * DAY as u64),
            ..world.options()
        };
        let report = world
            .evaluator()
            .probe(&[Engine::Postgres], ProbeSource::Sample, &options)
            .await
            .expect("probe run");
        assert!(!report.results.is_empty());
        for result in &report.results {
            let age = world.now - result.probe.created_at;
            assert!(age >= days as i64 * DAY, "{age} seconds old at {days} days");
        }
    }
    world.close().await;
}

/// The words `analyzer` of the message index makes from `text`.
async fn analyzed(index: &str, analyzer: &str, text: &str) -> Vec<String> {
    let url = std::env::var("BUZZ_TEST_OPENSEARCH_URL")
        .unwrap_or_else(|_| "http://localhost:9200".to_string());
    let response: Value = reqwest::Client::new()
        .post(format!("{}/{index}/_analyze", url.trim_end_matches('/')))
        .json(&json!({ "analyzer": analyzer, "text": text }))
        .send()
        .await
        .expect("analyze")
        .json()
        .await
        .expect("analyze response");
    response["tokens"]
        .as_array()
        .unwrap_or_else(|| panic!("no tokens: {response}"))
        .iter()
        .map(|token| token["token"].as_str().expect("token").to_string())
        .collect()
}

#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_index_folds_and_stems_as_the_probes_assume() {
    let pool = search_suite::setup().await;
    let (_, index) = search_suite::test_index(&Db::from_pool(pool.clone())).await;
    let names = index.message_indexes().await.expect("list indexes");
    let [name] = names.as_slice() else {
        panic!("one test index: {names:?}");
    };

    let join = |words: Vec<&str>| words.join(" ");
    let plurals = join(STEM_PAIRS.iter().map(|(plural, _)| *plural).collect());
    let singulars = join(STEM_PAIRS.iter().map(|(_, singular)| *singular).collect());
    let plurals = analyzed(name, "message_stem", &plurals).await;
    let singulars = analyzed(name, "message_stem", &singulars).await;
    assert_eq!(plurals.len(), STEM_PAIRS.len());
    assert_eq!(singulars.len(), STEM_PAIRS.len());
    for (pair, (plural, singular)) in STEM_PAIRS.iter().zip(plurals.iter().zip(&singulars)) {
        assert_eq!(plural, singular, "{pair:?}");
    }

    let (mut accented, mut expected) = (Vec::new(), Vec::new());
    for (ascii, letters) in FOLDED_LETTERS {
        for letter in letters.chars() {
            accented.push(format!("mo{letter}ka"));
            expected.push(format!("mo{ascii}ka"));
        }
    }
    let folded = analyzed(name, "message", &accented.join(" ")).await;
    assert_eq!(folded, expected);
    index.delete().await.expect("delete test index");
    search_suite::teardown(pool).await;
}

/// Every search series of `scrape`, by name and labels, with its value.
type Series = BTreeMap<String, f64>;

fn series(scrape: &metrics_exporter_prometheus::PrometheusHandle) -> Series {
    scrape
        .render()
        .lines()
        .filter(|line| line.starts_with("buzz_search_"))
        // Without buckets, a histogram also has quantiles.
        .filter(|line| !line.contains("quantile="))
        .map(|line| {
            let (name, value) = line.rsplit_once(' ').expect("a sample");
            (name.to_owned(), value.parse().expect("a number"))
        })
        .collect()
}

/// The sum of the series called `name` whose labels include all of `labels`.
fn total(series: &Series, name: &str, labels: &[(&str, &str)]) -> f64 {
    series
        .iter()
        .filter(|(key, _)| key.split('{').next() == Some(name))
        .filter(|(key, _)| {
            labels
                .iter()
                .all(|(label, value)| key.contains(&format!("{label}=\"{value}\"")))
        })
        .map(|(_, value)| value)
        .sum()
}

const FAILED_SEARCHES: &str = "buzz_search_probe_failed_searches_total";

fn runs(series: &Series, outcome: &str) -> f64 {
    total(
        series,
        "buzz_search_probe_runs_total",
        &[("outcome", outcome)],
    )
}

/// Wait until `scrape` shows what `ready` looks for, and return it.
async fn scraped(
    scrape: &metrics_exporter_prometheus::PrometheusHandle,
    ready: impl Fn(&Series) -> bool,
) -> Series {
    // Only for a monitor that hangs: a busy computer can take a minute. Not
    // tokio's clock, which a test can move.
    let started = std::time::Instant::now();
    loop {
        let series = series(scrape);
        if ready(&series) {
            return series;
        }
        let waited = started.elapsed();
        assert!(waited < Duration::from_secs(240), "the monitor gets there");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl World {
    /// A monitor of `service`, for this world's community only while `on`,
    /// that runs several times a second.
    fn monitor(&self, service: &SearchService, on: &Arc<AtomicBool>) -> Monitor {
        let (community, on) = (self.community, Arc::clone(on));
        let settings = MonitorSettings {
            enabled: Arc::new(move |asked| asked == community && on.load(Ordering::Relaxed)),
            interval: Arc::new(|| Duration::from_millis(200)),
        };
        Monitor::new(service.clone(), self.db.clone(), [9; 32], settings)
            .with_scrape_wait(Duration::from_millis(300))
    }
}

/// The monitor counts what a report would show, starting every series it can
/// count at zero, and counts nothing as serving traffic.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_counts_an_enabled_communitys_scores_from_zero() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    // Never enabled.
    search_suite::mk_community(&world.pool, "quiet.eval.example").await;

    // The test runtime has one thread, so the spawned monitor records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let on = Arc::new(AtomicBool::new(false));
    let monitor = tokio::spawn(world.monitor(&world.service, &on).lease_task()());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(series(&scrape), Series::new(), "off by default");

    on.store(true, Ordering::Relaxed);
    let zeros = scraped(&scrape, |series| !series.is_empty()).await;
    assert!(zeros.values().all(|value| *value == 0.0), "{zeros:?}");
    let done = scraped(&scrape, |series| runs(series, "ok") >= 1.0).await;
    on.store(false, Ordering::Relaxed);
    monitor.abort();

    // No series started at a count, which `increase()` would not see, and
    // there is none of serving traffic or shadow searches.
    assert_eq!(
        zeros.keys().collect::<Vec<_>>(),
        done.keys().collect::<Vec<_>>()
    );
    let host = format!("community=\"{}\"", world.host().await);
    assert!(done.keys().all(|key| key.contains(&host)), "{done:?}");
    for outcome in ["failed", "timed_out", "skipped"] {
        assert_eq!(runs(&done, outcome), 0.0, "{outcome}");
    }
    assert_eq!(total(&done, FAILED_SEARCHES, &[]), 0.0);
    let seconds = |of| total(&done, &format!("{RUN_SECONDS_HISTOGRAM}_{of}"), &[]);
    assert_eq!(seconds("count"), runs(&done, "ok"));
    assert!(seconds("sum") > 0.0);

    let results = "buzz_search_probe_results_total";
    let rank = "buzz_search_probe_reciprocal_rank";
    let (sum, count) = (format!("{rank}_sum"), format!("{rank}_count"));
    for (backend, shape, band, mrr) in [
        ("opensearch", "rare2", "1", 1.0),
        ("opensearch", "prefix2", "1", 1.0),
        ("opensearch", "prefix3", "1", 1.0),
        ("opensearch", "accent", "1", 1.0),
        ("postgres", "rare2", "1", 1.0),
        ("postgres", "prefix2", "1", 1.0),
        ("postgres", "prefix3", "1", 1.0),
        ("postgres", "accent", "missed", 0.0),
    ] {
        let of = [("backend", backend), ("shape", shape)];
        let probes = total(&done, &count, &of);
        assert!(probes > 0.0, "{backend} {shape}");
        assert_eq!(total(&done, results, &of), probes, "{backend} {shape}");
        let in_band = [of[0], of[1], ("rank", band)];
        assert_eq!(total(&done, results, &in_band), probes);
        assert_eq!(total(&done, &sum, &of) / probes, mrr, "{backend} {shape}");
    }
    for author in ["person", "agent"] {
        let hits = total(
            &done,
            "buzz_search_probe_top10_hits_total",
            &[("author_kind", author)],
        );
        assert!(hits > 0.0, "{author}");
    }
    let checks = |outcome| {
        total(
            &done,
            "buzz_search_invariant_checks_total",
            &[("backend", "opensearch"), ("outcome", outcome)],
        )
    };
    assert!(checks("pass") > 0.0);
    assert_eq!(checks("fail"), 0.0);
    // A check on live messages is no check on the canary.
    let report = world.invariants().await;
    for (source, label) in [(Source::Canary, "canary"), (Source::Live, "live")] {
        let of = [("backend", "opensearch"), ("source", label)];
        let counted = total(&done, "buzz_search_invariant_checks_total", &of);
        assert!(counted > 0.0, "{label}");
        for rule in Invariant::ALL {
            let checked = report.counts.iter().any(|counts| {
                (counts.source, counts.engine) == (source, Engine::OpenSearch)
                    && counts.invariant == rule
            });
            let of = [of[0], of[1], ("invariant", rule.label())];
            let series = zeros.keys().filter(|key| {
                key.starts_with("buzz_search_invariant_checks_total")
                    && of
                        .iter()
                        .all(|(k, v)| key.contains(&format!("{k}=\"{v}\"")))
            });
            // One for each outcome, if the rule is ever checked there.
            let expected = if checked { Outcome::ALL.len() } else { 0 };
            assert_eq!(series.count(), expected, "{label} {rule:?}");
        }
    }
    world.close().await;
}

/// The canary alone counts no probe, and only the canary's own checks.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_counts_no_probe_of_the_canary() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let world = World::new().await;
    world.post_canary().await;
    world.index_all().await;
    let report = world.invariants().await;
    let canary = report.counts.iter().filter(|c| c.source == Source::Canary);
    let canary: u32 = canary.map(|counts| counts.pass).sum();

    let _recorder = metrics::set_default_local_recorder(&recorder);
    let on = Arc::new(AtomicBool::new(true));
    let monitor = tokio::spawn(world.monitor(&world.service, &on).lease_task()());
    let done = scraped(&scrape, |series| runs(series, "ok") >= 1.0).await;
    monitor.abort();

    for name in [
        "buzz_search_probe_results_total",
        "buzz_search_probe_reciprocal_rank_count",
    ] {
        assert_eq!(total(&done, name, &[]), 0.0, "{name}");
    }
    let checks = "buzz_search_invariant_checks_total";
    let passed = total(&done, checks, &[("outcome", "pass")]);
    assert_eq!(passed, f64::from(canary) * runs(&done, "ok"));
    assert_eq!(total(&done, checks, &[]), passed);
    assert_eq!(total(&done, checks, &[("source", "canary")]), passed);
    world.close().await;
}

/// A community that is turned off gets no more runs, though the monitor goes
/// on, and a run that can't finish says how it ended.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_stops_when_turned_off_and_says_how_a_run_ended() {
    let world = World::new().await;
    world.seed().await;
    world.index_all().await;
    let nowhere = opensearch_at("http://127.0.0.1:1");
    let no_opensearch =
        SearchService::with_opensearch(SearchStore::from_pool(world.pool.clone()), nowhere);
    let on = Arc::new(AtomicBool::new(true));
    let late = world
        .monitor(&world.service, &on)
        .with_deadline(Duration::from_millis(1));
    for (monitor, outcome) in [
        (late, "timed_out"),
        (world.monitor(&no_opensearch, &on), "failed"),
    ] {
        on.store(true, Ordering::Relaxed);
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let monitor = tokio::spawn(monitor.lease_task()());
        // Off again before the run its zeros announce.
        scraped(&scrape, |series| !series.is_empty()).await;
        on.store(false, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(runs(&series(&scrape), outcome), 0.0);

        on.store(true, Ordering::Relaxed);
        let done = scraped(&scrape, |series| runs(series, outcome) >= 2.0).await;
        assert_eq!(runs(&done, "ok"), 0.0, "{outcome}");

        on.store(false, Ordering::Relaxed);
        // Longer than the wait before a run and the one between two.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let stopped = runs(&series(&scrape), outcome);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(runs(&series(&scrape), outcome), stopped);
        monitor.abort();
    }
    world.close().await;
}

/// A failed search leaves its probe out of the scores, so it is counted on its
/// own, however the run ends.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_counts_failed_searches() {
    // More than any run takes, so only the jump below gets there.
    const DEADLINE: Duration = Duration::from_secs(600);
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    // Each search is tried twice.
    for (refused, slow, outcome, failed) in [
        (2, false, "ok", 1.0),
        (2, true, "timed_out", 1.0),
        (usize::MAX, false, "failed", 5.0),
    ] {
        let scored = if refused == 2 { 1.0 } else { 0.0 };
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let (index, _) = proxied_opensearch(&world.index, move |search| async move {
            if slow && search == refused + 5 {
                tokio::time::pause();
                tokio::time::advance(DEADLINE).await;
                tokio::time::resume();
            }
            search < refused
        })
        .await;
        let service =
            SearchService::with_opensearch(SearchStore::from_pool(world.pool.clone()), index);
        let on = Arc::new(AtomicBool::new(true));
        let mut monitor = world.monitor(&service, &on);
        if slow {
            monitor = monitor.with_deadline(DEADLINE);
        }
        let monitor = tokio::spawn(monitor.lease_task()());
        let zeros = scraped(&scrape, |series| !series.is_empty()).await;
        assert!(zeros.keys().any(|key| key.starts_with(FAILED_SEARCHES)));
        let done = scraped(&scrape, |series| runs(series, outcome) >= 1.0).await;
        monitor.abort();
        assert_eq!(runs(&done, outcome), 1.0);
        let on_opensearch = [("backend", "opensearch")];
        assert_eq!(total(&done, FAILED_SEARCHES, &on_opensearch), failed);
        assert_eq!(total(&done, FAILED_SEARCHES, &[]), failed);
        // Without the probes that did well, one failure would look like all.
        let results = total(&done, "buzz_search_probe_results_total", &on_opensearch);
        assert_eq!(results.min(1.0), scored, "{outcome}");
        assert_eq!(zeros.len(), done.len(), "{outcome}");
    }
    world.close().await;
}

/// The checks made before an engine went down still count, in a run that
/// counts as `failed`.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_counts_the_checks_of_a_run_that_gave_up() {
    let world = World::new().await;
    world.seed().await;
    world.post_canary().await;
    world.index_all().await;
    // Down from half-way through the invariants. Every run draws other
    // messages, but about as many.
    let (index, asked) = failing_opensearch(&world.index, |_| false).await;
    world.probe_with(index.clone(), ProbeSource::Sample).await;
    let probes = asked.load(Ordering::SeqCst);
    world.invariants_with(index).await;
    let from = probes.midpoint(asked.load(Ordering::SeqCst));
    let (index, _) = failing_opensearch(&world.index, move |search| search >= from).await;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let service = SearchService::with_opensearch(SearchStore::from_pool(world.pool.clone()), index);
    let on = Arc::new(AtomicBool::new(true));
    let monitor = tokio::spawn(world.monitor(&service, &on).lease_task()());
    let done = scraped(&scrape, |series| runs(series, "failed") >= 1.0).await;
    monitor.abort();
    assert_eq!(runs(&done, "ok"), 0.0);
    let checks = |backend, outcome| {
        total(
            &done,
            "buzz_search_invariant_checks_total",
            &[("backend", backend), ("outcome", outcome)],
        )
    };
    assert!(checks("postgres", "pass") > 0.0);
    assert!(checks("opensearch", "inconclusive") > 0.0);
    assert_eq!(total(&done, FAILED_SEARCHES, &[]), 0.0);
    world.close().await;
}

/// Turned on for every community, the monitor meets some with nothing it may
/// search. That is no failure.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_skips_a_community_with_no_listed_public_channel() {
    let world = World::new().await;
    sqlx::query("UPDATE channels SET visibility = 'private' WHERE community_id = $1")
        .bind(world.community.as_uuid())
        .execute(&world.pool)
        .await
        .expect("make the channel private");
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let on = Arc::new(AtomicBool::new(true));
    let monitor = tokio::spawn(world.monitor(&world.service, &on).lease_task()());
    let done = scraped(&scrape, |series| {
        runs(series, "skipped") + runs(series, "failed") >= 1.0
    })
    .await;
    monitor.abort();
    let counted: Vec<_> = done.iter().filter(|(_, count)| **count > 0.0).collect();
    assert_eq!(counted.len(), 1, "{counted:?}");
    assert!(runs(&done, "skipped") > 0.0);
    world.close().await;
}

/// A round that panics is the only one lost, and stopping the monitor stops the
/// round it is in.
/// Mutation: run the round in the monitor's own task → RED (no round follows);
/// detach the round → RED (it goes on after the stop).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitor_goes_on_after_a_panic() {
    let world = World::new().await;
    world.seed().await;
    world.index_all().await;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let (community, reads) = (world.community, Arc::new(AtomicUsize::new(0)));
    let settings = MonitorSettings {
        enabled: Arc::new({
            let reads = Arc::clone(&reads);
            move |asked| {
                let earlier = reads.fetch_add(1, Ordering::Relaxed);
                assert!(earlier > 0, "the first read");
                asked == community
            }
        }),
        interval: Arc::new(|| Duration::from_millis(200)),
    };
    let monitor = Monitor::new(world.service.clone(), world.db.clone(), [9; 32], settings)
        .with_scrape_wait(Duration::from_secs(1));
    let monitor = tokio::spawn(monitor.lease_task()());
    scraped(&scrape, |series| !series.is_empty()).await;
    // Before this round reads the setting again, to start its run.
    monitor.abort();
    let _ = monitor.await;
    let stopped = reads.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(reads.load(Ordering::Relaxed), stopped);
    world.close().await;
}

/// The lease moves from one relay to another part-way through a soak. The
/// second counts from its own zeros, so ratios of increases summed over both
/// are what one relay would show.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_monitors_ratios_survive_a_lease_move() {
    let world = World::new().await;
    world.seed().await;
    world.index_all().await;
    let on = Arc::new(AtomicBool::new(true));
    let mut increases: Vec<Series> = Vec::new();
    for _relay in 0..2 {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let indexer = Indexer::new(world.db.clone(), world.index.clone())
            .with_lease_task(world.monitor(&world.service, &on).lease_task());
        let relay = tokio::spawn(indexer.run());
        let is_probe = |key: &String| key.starts_with("buzz_search_probe_");
        let before = scraped(&scrape, |series| series.keys().any(is_probe)).await;
        let mut after = scraped(&scrape, |series| runs(series, "ok") >= 1.0).await;
        // The relay goes away, and its lease and monitor with it.
        relay.abort();
        let _ = relay.await;
        after.retain(|key, _| is_probe(key));
        for (key, value) in &mut after {
            *value -= before.get(key).unwrap_or_else(|| panic!("no zero: {key}"));
        }
        increases.push(after);
    }
    let rank = "buzz_search_probe_reciprocal_rank";
    let summed = |name: &str, labels: &[(&str, &str)]| {
        let of_each: Vec<f64> = increases.iter().map(|s| total(s, name, labels)).collect();
        assert!(
            of_each.iter().all(|value| *value > 0.0),
            "{name} {labels:?}"
        );
        of_each.iter().sum::<f64>()
    };
    let rare = [("backend", "opensearch"), ("shape", "rare2")];
    let mrr = summed(&format!("{rank}_sum"), &rare) / summed(&format!("{rank}_count"), &rare);
    assert_eq!(mrr, 1.0);
    let accent = [("backend", "postgres"), ("shape", "accent")];
    let missed = [accent[0], accent[1], ("rank", "missed")];
    let results = "buzz_search_probe_results_total";
    assert_eq!(summed(results, &missed) / summed(results, &accent), 1.0);
    world.close().await;
}
