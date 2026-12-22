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
use buzz_db::{Db, Scope, SearchStore};
use buzz_search::eval::{
    canary_messages, CanaryAuthor, Engine, EvalError, Evaluator, Invariant, InvariantOptions,
    InvariantReport, Judgments, Monitor, MonitorSettings, Outcome, Pick, Probe, ProbeOptions,
    ProbeReport, ProbeSource, Shape, SideBySide, SkipReason, Source, FOLDED_LETTERS, STEM_PAIRS,
};
use buzz_search::indexer::Indexer;
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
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
        let (pool, _) = search_suite::setup().await;
        let index = search_suite::test_index().await;
        let db = Db::from_pool(pool.clone());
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
            indexer: Indexer::new(db.clone(), index.clone()),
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

    /// A probe run with `index` in place of the real OpenSearch.
    async fn probe_with(&self, index: SearchIndex, source: ProbeSource) -> ProbeReport {
        let service =
            SearchService::with_opensearch(SearchStore::from_pool(self.pool.clone()), index);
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
        for (n, message) in canary_messages().expect("fixture").iter().enumerate() {
            let keys = match message.author {
                CanaryAuthor::Person => &self.person,
                CanaryAuthor::Agent => &self.agent,
            };
            self.post(keys, self.channel, &message.text, DAY + n as i64 * 60)
                .await;
        }
    }

    async fn invariants(&self) -> InvariantReport {
        let options = InvariantOptions {
            messages: 20,
            ..InvariantOptions::new(7, self.now)
        };
        self.evaluator()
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
    for shape in &report.shapes {
        assert!(shape.probes >= 5, "{:?}: {}", shape.shape, shape.probes);
        assert!(shape.paired.is_some());
    }
    let (postgres, opensearch) = (
        scores(&report, Engine::Postgres),
        scores(&report, Engine::OpenSearch),
    );
    for shape in [Shape::Rare2, Shape::Rare3] {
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
    let searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = axum::Router::new().fallback(move || {
        let (before, answer) = (before.clone(), answer.clone());
        let search = searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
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
    SearchIndex::new(&OpenSearchConfig {
        url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: "fake-".into(),
        index_settings: Default::default(),
    })
    .expect("client")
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
    let session = || Judgments::new(&report, &[Shape::Rare2], 1, 1).expect("session");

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
    let report = world.probe(ProbeSource::Sample).await;
    let shapes = [Shape::Rare2, Shape::Rare3];
    let session = || Judgments::new(&report, &shapes, 6, 1).expect("session");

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

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind")
        .local_addr()
        .expect("address");
    let down = SearchIndex::new(&OpenSearchConfig {
        url: format!("http://{closed}"),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: "down-".into(),
        index_settings: Default::default(),
    })
    .expect("client");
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
    let index = search_suite::test_index().await;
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
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let series = series(scrape);
            if ready(&series) {
                return series;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the monitor gets there")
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
    assert_eq!(runs(&done, "failed") + runs(&done, "timed_out"), 0.0);

    let results = "buzz_search_probe_results_total";
    let rank = "buzz_search_probe_reciprocal_rank";
    let (sum, count) = (format!("{rank}_sum"), format!("{rank}_count"));
    for (backend, shape, band, mrr) in [
        ("opensearch", "rare2", "1", 1.0),
        ("opensearch", "accent", "1", 1.0),
        ("postgres", "rare2", "1", 1.0),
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
    let nowhere = SearchIndex::new(&OpenSearchConfig {
        url: "http://127.0.0.1:1".into(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: "nowhere-".into(),
        index_settings: Default::default(),
    })
    .expect("client");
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
