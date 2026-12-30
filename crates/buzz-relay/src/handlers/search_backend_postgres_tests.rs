//! NIP-50 search through the `buzz.relay.search.backend` switch: Postgres (0), shadow
//! (1) and OpenSearch (2), against real Postgres, Redis and OpenSearch.
//!
//! Index documents are written straight into each test's own index, not
//! through the outbox and indexer, so a document can disagree with Postgres
//! the way a lagging or stale index does: indexed under another word, under
//! another channel, or still present after its message was deleted. Every
//! test runs on a current-thread runtime so the shadow task's metrics and log
//! line land in the test's recorder and log capture.

use buzz_db::Scope;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use buzz_core::TenantContext;
use buzz_db::search_outbox::SearchDocument;
use buzz_search::opensearch::{OpenSearchConfig, SearchIndex};
use buzz_search::{BackendGetter, BackendSetting, SearchService};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use uuid::Uuid;

use super::group_state_postgres_tests::{create_channel, edit_channel, http_auth, test_conn};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

fn opensearch_url() -> String {
    std::env::var("BUZZ_TEST_OPENSEARCH_URL").unwrap_or_else(|_| "http://localhost:9200".into())
}

/// A client for the unauthenticated cluster at `url` that names its
/// indexes with `prefix`.
fn opensearch_client(url: &str, prefix: &str) -> SearchIndex {
    SearchIndex::new(&OpenSearchConfig {
        url: url.into(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.into(),
        index_settings: Default::default(),
    })
    .expect("OpenSearch client")
}

/// A client for the cluster at `url` aimed at generation 1 under `prefix`
/// at the newest mapping version, as a fresh deployment records it. Nothing
/// is recorded or created here.
fn generation_one(url: &str, prefix: &str) -> SearchIndex {
    let version = buzz_search::opensearch::MAPPING_VERSION as i32;
    let index_name = format!("{prefix}messages-v{version}-g1");
    opensearch_client(url, prefix).at(&buzz_db::search_index::IndexGeneration {
        generation: 1,
        write_alias: format!("{index_name}-write"),
        index_name,
        mapping_version: version,
        state: buzz_db::search_index::IndexState::Active,
        created_age: None,
        promoted_age: None,
    })
}

/// [`generation_one`] on the test cluster, with a prefix of its own.
fn test_opensearch_client() -> SearchIndex {
    generation_one(
        &opensearch_url(),
        &format!("relay-test-{}-", Uuid::new_v4().simple()),
    )
}

/// The relay's `buzz.relay.search.backend` (0 Postgres, 1 shadow,
/// 2 OpenSearch) and `buzz.relay.search.shadow-sample-percent` values,
/// changeable while the relay runs, like a LaunchDarkly flag.
struct BackendFlags {
    backend: AtomicI64,
    shadow_sample_percent: AtomicI64,
}

impl Default for BackendFlags {
    fn default() -> Self {
        Self {
            backend: AtomicI64::new(0),
            shadow_sample_percent: AtomicI64::new(100),
        }
    }
}

impl BackendFlags {
    fn set(&self, value: i64) {
        self.backend.store(value, Ordering::SeqCst);
    }

    fn set_shadow_sample_percent(&self, value: i64) {
        self.shadow_sample_percent.store(value, Ordering::SeqCst);
    }

    fn getter(self: &Arc<Self>) -> BackendGetter {
        let flags = Arc::clone(self);
        Arc::new(move || {
            let mode = match flags.backend.load(Ordering::SeqCst) {
                1 => BackendSetting::Shadow,
                2 => BackendSetting::OpenSearch,
                _ => BackendSetting::Postgres,
            };
            (mode, flags.shadow_sample_percent.load(Ordering::SeqCst))
        })
    }
}

/// A relay whose search service switches on [`BackendFlags`] over `index`.
struct Fixture {
    state: Arc<AppState>,
    flags: Arc<BackendFlags>,
    index: SearchIndex,
}

/// One community on a [`Fixture`]'s relay, with a member-only channel its
/// owner writes in and an open channel anyone can read.
struct Community {
    tenant: TenantContext,
    owner: Keys,
    private: Uuid,
    open: Uuid,
}

impl Fixture {
    async fn new(index: SearchIndex, shadow_deadline: Duration) -> Self {
        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let mut state = Arc::into_inner(state).expect("no other state handle yet");
        let flags = Arc::new(BackendFlags::default());
        state.search = Arc::new(
            SearchService::with_opensearch_switch(
                buzz_db::SearchStore::from_pool(state.db.pool().clone()),
                index.clone(),
                flags.getter(),
            )
            .with_shadow_deadline(shadow_deadline),
        );
        Self {
            state: Arc::new(state),
            flags,
            index,
        }
    }

    /// A fixture on a fresh index of its own on the local cluster, at the
    /// newest [`buzz_search::opensearch::MAPPING_VERSION`].
    async fn on_opensearch() -> Self {
        let index = test_opensearch_client();
        index.ensure().await.expect("create index");
        Self::new(index, buzz_search::backend::SHADOW_DEADLINE).await
    }

    async fn community(&self) -> Community {
        let host = format!("search-backend-{}.local", Uuid::new_v4().simple());
        let id = self
            .state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = TenantContext::resolved(id, &host);
        let owner = Keys::generate();
        let private =
            create_channel(&self.state, &tenant, &owner, &[&["visibility", "private"]]).await;
        let open = create_channel(&self.state, &tenant, &owner, &[]).await;
        edit_channel(
            &self.state,
            &tenant,
            &owner,
            open,
            &[&["visibility", "open"]],
        )
        .await
        .expect("open the channel");
        Community {
            tenant,
            owner,
            private,
            open,
        }
    }

    fn set_backend(&self, value: i64) {
        self.flags.set(value);
    }

    /// Ingest a kind:9 message from the owner in `channel`; return its ID.
    async fn post(&self, community: &Community, channel: Uuid, content: &str) -> nostr::Event {
        self.publish(
            community,
            EventBuilder::new(Kind::Custom(9), content)
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap()),
        )
        .await
    }

    async fn publish(&self, community: &Community, builder: EventBuilder) -> nostr::Event {
        let event = builder.sign_with_keys(&community.owner).expect("sign");
        let result = ingest_event(
            &self.state,
            &community.tenant,
            event.clone(),
            http_auth(&community.owner),
        )
        .await
        .unwrap_or_else(|error| panic!("ingest: {error:?}"));
        assert!(result.accepted, "refused: {}", result.message);
        event
    }

    /// Index `event` under `content` and `channel`, whatever Postgres holds,
    /// and make it searchable.
    async fn index_as(
        &self,
        community: &Community,
        event: &nostr::Event,
        content: &str,
        channel: Uuid,
    ) {
        let document = SearchDocument {
            event_id: event.id.to_bytes(),
            kind: 9,
            pubkey: event.pubkey.to_bytes(),
            channel_id: Some(channel),
            created_at: chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
                .expect("timestamp"),
            content: content.into(),
            channel_type: Some("stream".into()),
            author_owner: None,
            thread_root: None,
            mentions: Vec::new(),
            has: Vec::new(),
        };
        self.index
            .write(
                community.tenant.community(),
                &[document],
                &[],
                chrono::Utc::now().timestamp_micros(),
            )
            .await
            .expect("index document");
        self.index.refresh().await.expect("refresh");
    }

    /// Run a NIP-50 REQ as `reader` and return the IDs sent before EOSE, or
    /// `Err` with the CLOSED reason.
    async fn search(
        &self,
        community: &Community,
        reader: &Keys,
        word: &str,
    ) -> Result<Vec<String>, String> {
        let (conn, mut rx) = test_conn(&community.tenant, reader);
        let filters: Vec<nostr::Filter> =
            serde_json::from_value(json!([{"kinds": [9], "search": word}])).expect("filters");
        crate::handlers::req::handle_req("s".into(), filters, vec![None], conn, self.state.clone())
            .await;
        let mut ids = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let axum::extract::ws::Message::Text(text) = frame else {
                continue;
            };
            let message: Value = serde_json::from_str(&text).expect("relay frame");
            match message[0].as_str() {
                Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
                Some("EOSE") => return Ok(ids),
                Some("CLOSED") => return Err(message[2].as_str().unwrap_or_default().to_owned()),
                other => panic!("unexpected frame {other:?}: {text}"),
            }
        }
        panic!("no EOSE or CLOSED; events so far: {ids:?}");
    }

    /// `POST /query` for `filter` as the community's owner, through the router.
    async fn http_query(
        &self,
        community: &Community,
        filter: Value,
    ) -> (StatusCode, axum::body::Bytes) {
        bridge_query(self.state.clone(), community, &community.owner, filter).await
    }

    /// The relay's state with `search_backend` allowed in every community.
    fn with_backend_choice(&self) -> AppState {
        let mut state = (*self.state).clone();
        state.feature_flags = Arc::new(crate::settings::provider::FeatureFlags::fixed([(
            crate::settings::SEARCH_BACKEND_CHOICE_ENABLED.key,
            crate::settings::flags::Value::Bool(true),
        )]));
        state
    }

    async fn delete(&self) {
        let _ = self.index.delete().await;
    }
}

fn word(prefix: &str) -> String {
    format!("{prefix}{}", Uuid::new_v4().simple())
}

/// Metrics recorded on this thread, accumulated across snapshots (a
/// snapshot drains what it reads).
struct Recorded {
    snapshotter: Snapshotter,
    counters: HashMap<String, u64>,
    histograms: HashMap<String, Vec<f64>>,
    gauges: HashMap<String, f64>,
}

impl Recorded {
    fn new(recorder: &DebuggingRecorder) -> Self {
        Self {
            snapshotter: recorder.snapshotter(),
            counters: HashMap::new(),
            histograms: HashMap::new(),
            gauges: HashMap::new(),
        }
    }

    /// `name{label=value,...}` with labels sorted, as keys are stored.
    fn key(name: &str, labels: &[(&str, &str)]) -> String {
        let mut labels: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
        labels.sort();
        format!("{name}{{{}}}", labels.join(","))
    }

    fn collect(&mut self) {
        for (key, _, _, value) in self.snapshotter.snapshot().into_vec() {
            let key = key.key();
            let labels: Vec<(&str, &str)> = key.labels().map(|l| (l.key(), l.value())).collect();
            let name = Self::key(key.name(), &labels);
            match value {
                DebugValue::Counter(n) => *self.counters.entry(name).or_default() += n,
                DebugValue::Histogram(samples) => self
                    .histograms
                    .entry(name)
                    .or_default()
                    .extend(samples.into_iter().map(|s| s.into_inner())),
                DebugValue::Gauge(value) => {
                    self.gauges.insert(name, value.into_inner());
                }
            }
        }
    }

    fn counter(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
        self.counters
            .get(&Self::key(name, labels))
            .copied()
            .unwrap_or(0)
    }

    fn samples(&self, name: &str, labels: &[(&str, &str)]) -> Vec<f64> {
        self.histograms
            .get(&Self::key(name, labels))
            .cloned()
            .unwrap_or_default()
    }

    fn gauge(&self, name: &str) -> Option<f64> {
        self.gauges.get(&Self::key(name, &[])).copied()
    }

    fn requests(&self, backend: &str, role: &str, outcome: &str) -> u64 {
        self.counter(
            "buzz_search_requests_total",
            &[("backend", backend), ("role", role), ("outcome", outcome)],
        )
    }

    fn shadow_searches(&self) -> u64 {
        ["hits", "zero_results", "empty_page", "error", "timeout"]
            .iter()
            .map(|outcome| self.requests("opensearch", "shadow", outcome))
            .sum()
    }

    /// Wait until `want` shadow searches have finished.
    async fn wait_for_shadows(&mut self, want: u64) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.collect();
            if self.shadow_searches() >= want {
                return;
            }
            assert!(Instant::now() < deadline, "shadow searches never finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn shadow_comparisons(&self) -> u64 {
        self.counters
            .iter()
            .filter(|(key, _)| key.starts_with("buzz_search_shadow_comparison_total"))
            .map(|(_, value)| *value)
            .sum()
    }

    /// Wait until `want` shadow comparisons have been recorded (both OpenSearch
    /// and Postgres observations received and logged).
    async fn wait_for_shadow_comparisons(&mut self, want: u64) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            self.collect();
            if self.shadow_comparisons() >= want {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "shadow comparisons never finished"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// How a [`FakeCluster`] answers every request.
#[derive(Clone, Copy, Debug)]
enum Answer {
    /// Never answers.
    Hang,
    /// HTTP 500.
    Error,
    /// A search OpenSearch ended at its own timeout (`timed_out: true`).
    TimedOut,
}

/// A stand-in for an OpenSearch cluster that accepts connections and
/// answers every request the same way.
struct FakeCluster {
    index: SearchIndex,
    connections: Arc<AtomicUsize>,
}

impl FakeCluster {
    async fn start(answer: Answer) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let connections = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0u8; 16 * 1024];
                    let _ = socket.read(&mut request).await;
                    let (status, body) = match answer {
                        Answer::Hang => {
                            tokio::time::sleep(Duration::from_secs(120)).await;
                            return;
                        }
                        Answer::Error => ("500 Internal Server Error", "{}"),
                        Answer::TimedOut => (
                            "200 OK",
                            r#"{"timed_out":true,"_shards":{"failed":0},"hits":{"hits":[]}}"#,
                        ),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let index = generation_one(&format!("http://{address}"), "fake-");
        Self { index, connections }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

/// At 0, Postgres serves and OpenSearch is never contacted; at 2, every
/// community's results come from OpenSearch, so the relay never mixes
/// backends; and changing the flag applies to the next search, with no
/// restart.
/// Mutation: route every setting to Postgres → RED (no OpenSearch-only hit
/// at 2). Evaluate the flag once at construction → RED (the switch back to 0
/// still serves OpenSearch). Evaluate it for the searched community → RED
/// (the evaluator answers only the process context).
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn the_flag_picks_the_backend_for_the_whole_relay_while_it_runs() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let f = Fixture::on_opensearch().await;
    let a = f.community().await;
    let b = f.community().await;

    // Postgres holds `pg_word`; the index holds the same messages under
    // `os_word`, so each word shows which backend answered.
    let pg_word = word("pgword");
    let os_word = word("osword");
    let mut expected = HashMap::new();
    for community in [&a, &b] {
        let message = f.post(community, community.private, &pg_word).await;
        f.index_as(community, &message, &os_word, community.private)
            .await;
        expected.insert(community.tenant.community(), vec![message.id.to_hex()]);
    }
    let expected = |community: &Community| Ok(expected[&community.tenant.community()].clone());

    // 0 everywhere: Postgres.
    assert_eq!(f.search(&a, &a.owner, &pg_word).await, expected(&a));
    assert_eq!(f.search(&a, &a.owner, &os_word).await, Ok(vec![]));
    recorded.collect();
    assert_eq!(recorded.requests("opensearch", "primary", "hits"), 0);
    assert_eq!(recorded.shadow_searches(), 0);
    assert_eq!(recorded.requests("postgres", "primary", "hits"), 1);
    assert_eq!(recorded.requests("postgres", "primary", "zero_results"), 1);

    // 2: both communities move together.
    f.set_backend(2);
    for community in [&a, &b] {
        assert_eq!(
            f.search(community, &community.owner, &os_word).await,
            expected(community)
        );
        assert_eq!(
            f.search(community, &community.owner, &pg_word).await,
            Ok(vec![])
        );
    }
    recorded.collect();
    assert_eq!(recorded.requests("opensearch", "primary", "hits"), 2);
    assert_eq!(
        recorded.requests("opensearch", "primary", "zero_results"),
        2
    );
    assert_eq!(
        recorded
            .samples(
                "buzz_search_duration_seconds",
                &[("backend", "opensearch"), ("role", "primary")]
            )
            .len(),
        4
    );

    // Back to 0, with no restart.
    f.set_backend(0);
    for community in [&a, &b] {
        assert_eq!(
            f.search(community, &community.owner, &pg_word).await,
            expected(community)
        );
        assert_eq!(
            f.search(community, &community.owner, &os_word).await,
            Ok(vec![])
        );
    }
    f.delete().await;
}

/// At 0, a cluster that would answer is never contacted.
/// Mutation: start the shadow search at every setting → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and Redis"]
async fn at_zero_opensearch_is_never_queried() {
    let cluster = FakeCluster::start(Answer::Error).await;
    let f = Fixture::new(cluster.index.clone(), Duration::from_secs(1)).await;
    let c = f.community().await;
    let needle = word("zero");
    let message = f.post(&c, c.private, &needle).await;

    assert_eq!(
        f.search(&c, &c.owner, &needle).await,
        Ok(vec![message.id.to_hex()])
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cluster.connections(), 0, "OpenSearch was contacted at 0");
}

/// At 1, Postgres serves; OpenSearch runs the same query, and overlap,
/// latency and zero-result metrics are recorded for both, with one log line
/// per comparison that never holds the query text.
/// Mutation: serve the shadow result → RED (the OpenSearch-only word finds
/// a message). Skip the overlap histogram → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn shadow_serves_postgres_and_records_both_backends() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let (_logs, logs) = crate::access::tests::capture_scoped();
    let mut recorded = Recorded::new(&recorder);
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;
    f.set_backend(1);

    let shared = word("shadowshared");
    let pg_only = word("shadowpg");
    let os_only = word("shadowos");
    let missing = word("shadownone");
    let both = f.post(&c, c.private, &shared).await;
    f.index_as(&c, &both, &shared, c.private).await;
    let pg_only_msg = f.post(&c, c.private, &pg_only).await;
    let indexed_only = f.post(&c, c.private, "unrelated words").await;
    f.index_as(&c, &indexed_only, &os_only, c.private).await;

    // Another test's thread may have registered the log callsites before
    // this capture existed, caching them as disabled.
    tracing::callsite::rebuild_interest_cache();
    assert_eq!(
        f.search(&c, &c.owner, &shared).await,
        Ok(vec![both.id.to_hex()])
    );
    assert_eq!(
        f.search(&c, &c.owner, &pg_only).await,
        Ok(vec![pg_only_msg.id.to_hex()])
    );
    assert_eq!(
        f.search(&c, &c.owner, &os_only).await,
        Ok(vec![]),
        "Postgres serves in shadow mode"
    );
    assert_eq!(f.search(&c, &c.owner, &missing).await, Ok(vec![]));
    recorded.wait_for_shadow_comparisons(4).await;

    for backend in ["postgres", "opensearch"] {
        let role = if backend == "postgres" {
            "primary"
        } else {
            "shadow"
        };
        assert_eq!(
            recorded
                .samples(
                    "buzz_search_duration_seconds",
                    &[("backend", backend), ("role", role)]
                )
                .len(),
            4,
            "{backend} latency"
        );
    }
    assert_eq!(recorded.requests("postgres", "primary", "hits"), 2);
    assert_eq!(recorded.requests("postgres", "primary", "zero_results"), 2);
    assert_eq!(recorded.requests("opensearch", "shadow", "hits"), 2);
    assert_eq!(recorded.requests("opensearch", "shadow", "zero_results"), 2);

    for outcome in ["both_hits", "pg_only", "os_only", "both_empty"] {
        assert_eq!(
            recorded.counter(
                "buzz_search_shadow_comparison_total",
                &[
                    ("outcome", outcome),
                    ("mode", "fulltext"),
                    ("sort", "relevance"),
                ],
            ),
            1,
            "comparison outcome {outcome}"
        );
    }
    let mut overlaps = recorded.samples(
        "buzz_search_shadow_overlap_ratio",
        &[("mode", "fulltext"), ("sort", "relevance")],
    );
    overlaps.sort_by(f64::total_cmp);
    assert_eq!(
        overlaps,
        vec![0.0, 0.0, 1.0],
        "pg_only, os_only, then shared word"
    );

    let raw = logs.raw();
    let comparisons: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("JSON log line"))
        .filter(|line| line["message"] == "search shadow comparison")
        .collect();
    assert_eq!(comparisons.len(), 4, "one line per comparison: {raw}");
    assert!(comparisons
        .iter()
        .all(|line| line["community"] == c.tenant.community().to_string()
            && line["mode"] == "fulltext"
            && line["sort"] == "relevance"
            && line["word_count"] == 1
            && line["postgres_ms"].is_u64()
            && line["channel_scope_count"].is_u64()));
    let pg_only_log = comparisons
        .iter()
        .find(|line| line["outcome"] == "pg_only")
        .expect("pg_only comparison log");
    assert_eq!(pg_only_log["pg_only_ids"], pg_only_msg.id.to_hex());
    assert!(pg_only_log["min_pg_only_age_secs"].is_i64());
    assert_eq!(pg_only_log["recall_at_page"], 0.0);
    let both_hits_log = comparisons
        .iter()
        .find(|line| line["outcome"] == "both_hits")
        .expect("both_hits comparison log");
    assert_eq!(both_hits_log["recall_at_page"], 1.0);
    assert!(both_hits_log["pg_only_ids"].is_null());
    for text in [&shared, &pg_only, &os_only, &missing] {
        assert!(!raw.contains(text.as_str()), "query text logged: {raw}");
    }
    f.delete().await;
}

/// At 1, an OpenSearch that hangs, times out or fails neither slows nor
/// fails the response; its searches count as a timeout or an error.
/// Mutation: await the shadow search before returning → RED (the hanging
/// cluster holds the REQ for the deadline). Count `timed_out: true` as an
/// error → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and Redis"]
async fn a_slow_or_failing_shadow_does_not_touch_the_response() {
    const DEADLINE: Duration = Duration::from_secs(3);
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    for (answer, outcome) in [
        (Answer::Hang, "timeout"),
        (Answer::TimedOut, "timeout"),
        (Answer::Error, "error"),
    ] {
        let cluster = FakeCluster::start(answer).await;
        let f = Fixture::new(cluster.index.clone(), DEADLINE).await;
        let c = f.community().await;
        f.set_backend(1);
        let needle = word("slow");
        let message = f.post(&c, c.private, &needle).await;

        let started = Instant::now();
        assert_eq!(
            f.search(&c, &c.owner, &needle).await,
            Ok(vec![message.id.to_hex()]),
            "{outcome}"
        );
        assert!(
            started.elapsed() < DEADLINE / 2,
            "{outcome}: the response waited on OpenSearch ({:?})",
            started.elapsed()
        );
        recorded.wait_for_shadows(1).await;
        assert_eq!(recorded.requests("opensearch", "shadow", outcome), 1);
        assert_eq!(cluster.connections(), 1, "{outcome}");
        recorded.counters.clear();
    }
}

/// At 1, `buzz.relay.search.shadow-sample-percent` 0 serves every search
/// from Postgres alone and counts each shadow-eligible one as
/// `shadow_sampled_out`, not `shadow_busy`; a search that could never be
/// shadowed keeps its own reason (or none, past page 1). Back at 100, the
/// next search is shadowed again, with no restart.
/// Mutation: drop the sampling check → RED (the cluster is contacted at 0%).
/// Count a sampled-out search as `shadow_busy` → RED. Sampling after taking
/// a slot passes here, where slots are free; the buzz-search unit test
/// `a_sampled_out_search_is_never_counted_busy` catches it.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and Redis"]
async fn the_shadow_sample_percent_ramps_shadow_searches() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let cluster = FakeCluster::start(Answer::Error).await;
    let f = Fixture::new(cluster.index.clone(), Duration::from_secs(1)).await;
    let c = f.community().await;
    let needle = word("sampled");
    let message = f.post(&c, c.private, &needle).await;
    f.set_backend(1);
    f.flags.set_shadow_sample_percent(0);

    assert_eq!(
        f.search(&c, &c.owner, &needle).await,
        Ok(vec![message.id.to_hex()])
    );
    let query = |kinds: Vec<i32>, page: u32| buzz_search::SearchQuery {
        community: c.tenant.community(),
        q: needle.clone(),
        channel_scope: buzz_search::ChannelScope::ChannelsOrChannelLess(vec![c.private]),
        kinds: Some(kinds),
        authors: None,
        since: None,
        until: None,
        page,
        per_page: 10,
        mode: buzz_search::SearchMode::FullText,
        sort: buzz_search::SearchSort::Relevance,
        from: None,
        has: Vec::new(),
    };
    for ineligible in [query(vec![0], 1), query(vec![9], 2)] {
        f.state
            .search
            .search(&ineligible)
            .await
            .expect("Postgres serves");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cluster.connections(), 0, "OpenSearch was contacted at 0%");
    recorded.collect();
    let skipped = |recorded: &Recorded, reason: &str| {
        recorded.counter(
            "buzz_search_opensearch_skipped_total",
            &[("setting", "shadow"), ("reason", reason)],
        )
    };
    assert_eq!(
        (
            skipped(&recorded, "shadow_sampled_out"),
            skipped(&recorded, "shadow_busy"),
            skipped(&recorded, "unindexed_kinds")
        ),
        (1, 0, 1)
    );

    f.flags.set_shadow_sample_percent(100);
    assert_eq!(
        f.search(&c, &c.owner, &needle).await,
        Ok(vec![message.id.to_hex()])
    );
    recorded.wait_for_shadows(1).await;
    assert_eq!(recorded.requests("opensearch", "shadow", "error"), 1);
    assert_eq!(cluster.connections(), 1);
    assert_eq!(skipped(&recorded, "shadow_sampled_out"), 1);
}

/// At 2, an OpenSearch failure or timeout fails the search: no silent
/// fallback to Postgres. A timeout closes with the stable timeout reason, as
/// a Postgres timeout does, and counts apart from other errors.
/// Mutation: answer from Postgres when OpenSearch fails → RED. Count a
/// timeout as an error → RED. Close a timeout as `search failed` → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and Redis"]
async fn at_two_an_opensearch_failure_fails_the_search() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    for (answer, outcome, closed) in [
        (Answer::Error, "error", super::req::SEARCH_FAILED_CLOSED),
        (
            Answer::TimedOut,
            "timeout",
            super::req::QUERY_TIMED_OUT_CLOSED,
        ),
    ] {
        let cluster = FakeCluster::start(answer).await;
        let f = Fixture::new(cluster.index.clone(), Duration::from_secs(1)).await;
        let c = f.community().await;
        f.set_backend(2);
        let needle = word("down");
        f.post(&c, c.private, &needle).await;

        assert_eq!(
            f.search(&c, &c.owner, &needle).await,
            Err(closed.to_owned()),
            "{outcome}"
        );
        recorded.collect();
        assert_eq!(
            recorded.requests("opensearch", "primary", outcome),
            1,
            "{outcome}"
        );
        assert_eq!(
            recorded.requests("postgres", "primary", "hits"),
            0,
            "{outcome}"
        );
        recorded.counters.clear();
    }
}

/// At every value, each hit is re-read from Postgres and re-checked: a
/// message the searcher cannot read is never returned, even when the index
/// files it under a channel the searcher can read.
/// Mutation: skip the hydrated channel check in `handle_search_req` → RED at
/// 2.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn every_value_rechecks_access_on_every_hit() {
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;
    let outsider = Keys::generate();
    let secret = word("secret");
    let message = f.post(&c, c.private, &secret).await;
    // Stale index: it says the private message is in the open channel.
    f.index_as(&c, &message, &secret, c.open).await;

    for value in [0, 1, 2] {
        f.set_backend(value);
        assert_eq!(
            f.search(&c, &outsider, &secret).await,
            Ok(vec![]),
            "an outsider found a private message at {value}"
        );
        assert_eq!(
            f.search(&c, &c.owner, &secret).await,
            Ok(vec![message.id.to_hex()]),
            "the member lost their message at {value}"
        );
    }
    f.delete().await;
}

/// At 2, with the indexer paused, a deleted message still in the index is
/// never returned: the relay's re-read drops it.
/// Mutation: emit hits without the Postgres re-read → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn at_two_a_deleted_message_left_in_the_index_is_dropped() {
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;
    f.set_backend(2);
    let gone = word("gone");
    let message = f.post(&c, c.private, &gone).await;
    f.index_as(&c, &message, &gone, c.private).await;
    assert_eq!(
        f.search(&c, &c.owner, &gone).await,
        Ok(vec![message.id.to_hex()])
    );

    f.publish(
        &c,
        EventBuilder::new(Kind::EventDeletion, "")
            .tag(Tag::event(message.id))
            .tag(Tag::parse(["h", &c.private.to_string()]).unwrap()),
    )
    .await;

    assert_eq!(f.search(&c, &c.owner, &gone).await, Ok(vec![]));
    f.delete().await;
}

/// At 2, deleted messages still in the index do not end an HTTP search early.
/// Clients read `page` after `page` and stop at the first one shorter than
/// `limit`, so the relay replaces the hits it drops with later ones. A page
/// that drops nothing still costs one search, and a slow search is not
/// followed by more: the page comes back short before clients give up.
/// Mutation: read only the requested page in `handle_bridge_search`, or
/// ignore `SEARCH_REFILL_WINDOW` → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn at_two_deleted_messages_do_not_end_an_http_search_early() {
    const LIMIT: usize = 2;
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;
    f.set_backend(2);
    let topic = word("topic");
    let h = Tag::parse(["h", &c.private.to_string()]).unwrap();
    let now = nostr::Timestamp::now().as_secs();
    let mut newest_first = Vec::new();
    for age in 1..=5 {
        let message = f
            .publish(
                &c,
                EventBuilder::new(Kind::Custom(9), &topic)
                    .tag(h.clone())
                    .custom_created_at(nostr::Timestamp::from(now - age)),
            )
            .await;
        f.index_as(&c, &message, &topic, c.private).await;
        newest_first.push(message.id);
    }
    let read_page = async |page: usize| {
        let (status, body) = f
            .http_query(
                &c,
                json!({"kinds": [9], "search": topic, "search_sort": "newest",
                       "limit": LIMIT, "page": page}),
            )
            .await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        let events: Vec<Value> = serde_json::from_slice(&body).expect("events");
        events
            .iter()
            .map(|event| event["id"].as_str().expect("id").to_owned())
            .collect::<Vec<_>>()
    };
    let hex = |ids: &[nostr::EventId]| ids.iter().map(|id| id.to_hex()).collect::<Vec<_>>();

    assert_eq!(read_page(1).await, hex(&newest_first[..2]));
    recorded.collect();
    assert_eq!(recorded.requests("opensearch", "primary", "hits"), 1);

    // The whole first page is deleted; the index still holds it.
    for id in &newest_first[..2] {
        f.publish(
            &c,
            EventBuilder::new(Kind::EventDeletion, "")
                .tag(Tag::event(*id))
                .tag(h.clone()),
        )
        .await;
    }

    let mut found = Vec::new();
    for page in 1.. {
        let ids = read_page(page).await;
        let last = ids.len() < LIMIT;
        for id in ids {
            if !found.contains(&id) {
                found.push(id);
            }
        }
        if last {
            break;
        }
    }
    assert_eq!(found, hex(&newest_first[2..]));

    // The same first page, with its one search taking ten seconds. Any longer
    // would also run out the pool's 30 second wait for a connection.
    recorded.collect();
    let before = recorded.requests("opensearch", "primary", "hits");
    let slow_search = async {
        while recorded.requests("opensearch", "primary", "hits") == before {
            tokio::task::yield_now().await;
            recorded.collect();
        }
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::time::resume();
    };
    let (ids, ()) = tokio::join!(read_page(1), slow_search);
    assert_eq!(ids, Vec::<String>::new());
    recorded.collect();
    assert_eq!(
        recorded.requests("opensearch", "primary", "hits"),
        before + 1
    );
    f.delete().await;
}

/// At 2, a member removed from a private channel no longer finds its
/// messages, though the index still files them under that channel.
/// Mutation: keep the reader's cached channel access after the removal →
/// RED. Skipping only the per-hit channel check stays green: the query is
/// already scoped to the reader's channels.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn at_two_a_removed_member_no_longer_finds_the_channel() {
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;
    f.set_backend(2);
    let reader = Keys::generate();
    let membership = |kind: u16| {
        EventBuilder::new(Kind::Custom(kind), "")
            .tag(Tag::parse(["h", &c.private.to_string()]).unwrap())
            .tag(Tag::public_key(reader.public_key()))
    };
    f.publish(&c, membership(9000)).await;
    let members = word("members");
    let message = f.post(&c, c.private, &members).await;
    f.index_as(&c, &message, &members, c.private).await;
    assert_eq!(
        f.search(&c, &reader, &members).await,
        Ok(vec![message.id.to_hex()])
    );

    f.publish(&c, membership(9001)).await;
    assert_eq!(f.search(&c, &reader, &members).await, Ok(vec![]));
    f.delete().await;
}

/// At 2, a document filed under one community for a message of another is
/// never returned: the relay re-reads each hit in the searching community.
/// Channel ids are unique only within a community, so the other community
/// holds a channel with the same id as one the reader belongs to, and the
/// channel check alone would let the hit through.
/// Mutation: re-read hits without the community → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn at_two_a_document_of_another_community_is_dropped() {
    let f = Fixture::on_opensearch().await;
    let here = f.community().await;
    let there = f.community().await;
    f.set_backend(2);
    let twin = EventBuilder::new(Kind::Custom(9007), "")
        .tag(Tag::parse(["h", &here.open.to_string()]).unwrap())
        .tag(Tag::parse(["name", "twin"]).unwrap());
    f.publish(&there, twin).await;
    let elsewhere = word("elsewhere");
    let message = f.post(&there, here.open, &elsewhere).await;
    // Misfiled: the index says the other community's message is here, in
    // the same-id channel this community's owner can read.
    f.index_as(&here, &message, &elsewhere, here.open).await;
    assert_eq!(f.search(&here, &here.owner, &elsewhere).await, Ok(vec![]));
    f.delete().await;
}

/// The outbox gauges follow the queue: with the indexer paused, depth counts
/// the queued rows and lag ages with the oldest; once the indexer drains the
/// queue, both read zero. Runs on a scratch database so the counts are this
/// test's alone.
/// Mutation: take lag from the newest row → RED.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and OpenSearch"]
async fn outbox_gauges_follow_a_paused_and_resumed_indexer() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let url = crate::test_support::database_url();
    let admin = sqlx::PgPool::connect(&url).await.expect("connect admin");
    let name = format!("search_outbox_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .expect("create scratch db");
    let scratch_url = format!("{}/{name}", &url[..url.rfind('/').expect("db url path")]);
    let pool = sqlx::PgPool::connect(&scratch_url)
        .await
        .expect("connect scratch db");
    buzz_db::migration::run_migrations(&pool)
        .await
        .expect("migrate scratch db");

    // As on the relay holding the indexer lease.
    let gauges = buzz_search::outbox_metrics::QueueGauges::default();
    gauges.lead();
    let read = |recorded: &mut Recorded| {
        recorded.collect();
        (
            recorded.gauge("buzz_search_outbox_depth"),
            recorded.gauge("buzz_search_index_lag_seconds"),
        )
    };
    gauges
        .sample(&buzz_db::Db::from_pool(pool.clone()).search_outbox_store())
        .await
        .expect("sample");
    assert_eq!(read(&mut recorded), (Some(0.0), Some(0.0)));

    // Paused indexer: two queued changes, the older from 90 s ago.
    let db = buzz_db::Db::from_pool(pool.clone());
    let community = *db
        .ensure_configured_community(Scope::Fleet, "outbox-gauges.local")
        .await
        .expect("community")
        .id
        .as_uuid();
    for age in [90, 5] {
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at, created_at) \
             VALUES ($1, $2, now(), now() - make_interval(secs => $3))",
        )
        .bind(community)
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind(f64::from(age))
        .execute(&pool)
        .await
        .expect("queue a change");
    }
    gauges
        .sample(&buzz_db::Db::from_pool(pool.clone()).search_outbox_store())
        .await
        .expect("sample");
    let (depth, lag) = read(&mut recorded);
    assert_eq!(depth, Some(2.0));
    let lag = lag.expect("lag");
    assert!((90.0..120.0).contains(&lag), "lag {lag}");

    // Resumed: the indexer drains the queue (the events are gone, so it
    // removes their documents).
    let index = test_opensearch_client();
    index.ensure().await.expect("create index");
    let store = db.search_index_store();
    let generation = store
        .register_first(
            buzz_db::search_index::GenerationNames {
                index_name: index.index_name().to_string(),
                write_alias: format!("{}-write", index.index_name()),
            },
            buzz_search::opensearch::MAPPING_VERSION as i32,
        )
        .await
        .expect("record generation 1");
    store
        .mark_created(generation.generation)
        .await
        .expect("mark generation 1 created");
    buzz_search::indexer::Indexer::new(db, index.clone())
        .drain()
        .await
        .expect("drain");
    gauges
        .sample(&buzz_db::Db::from_pool(pool.clone()).search_outbox_store())
        .await
        .expect("sample");
    assert_eq!(read(&mut recorded), (Some(0.0), Some(0.0)));

    let _ = index.delete().await;
    pool.close().await;
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
    )))
    .execute(&admin)
    .await;
}

/// Prefix mode follows the flag like word searches: at 1 Postgres serves
/// and OpenSearch shadows it, at 2 OpenSearch serves.
/// Mutation: keep prefix searches on Postgres → RED (no shadow search at 1,
/// and at 2 the OpenSearch-only word finds nothing).
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn prefix_searches_follow_the_flag() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let f = Fixture::on_opensearch().await;
    let c = f.community().await;

    // Postgres holds `pg_word`; the index holds the message under `os_word`.
    let pg_word = word("prefixpg")[..16].to_owned();
    let os_word = word("prefixos")[..16].to_owned();
    let message = f.post(&c, c.private, &pg_word).await;
    f.index_as(&c, &message, &os_word, c.private).await;
    let query = |q: &str| buzz_search::SearchQuery {
        community: c.tenant.community(),
        q: q.to_owned(),
        channel_scope: buzz_search::ChannelScope::Channels(vec![c.private]),
        kinds: Some(vec![9]),
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page: 10,
        mode: buzz_search::SearchMode::Prefix,
        sort: buzz_search::SearchSort::Relevance,
        from: None,
        has: Vec::new(),
    };
    let found = |hits: buzz_search::SearchResult| {
        hits.hits.iter().map(|hit| hit.event_id).collect::<Vec<_>>()
    };

    f.set_backend(1);
    let hits = f
        .state
        .search
        .search(&query(&pg_word[..12]))
        .await
        .expect("search");
    assert_eq!(found(hits), vec![message.id.to_bytes()], "Postgres serves");
    recorded.wait_for_shadows(1).await;
    assert_eq!(recorded.requests("opensearch", "shadow", "zero_results"), 1);

    f.set_backend(2);
    let hits = f
        .state
        .search
        .search(&query(&os_word))
        .await
        .expect("search");
    assert_eq!(
        found(hits),
        vec![message.id.to_bytes()],
        "OpenSearch serves"
    );
    recorded.collect();
    assert_eq!(recorded.requests("opensearch", "primary", "hits"), 1);
    f.delete().await;
}

/// The index holds only message kinds, so a search that names another kind
/// (a people search for kind 0, in prefix mode as clients send it), mixes
/// one in, or names no kinds stays on Postgres at 1 and 2, is not shadowed,
/// and counts as skipped. So does a full-text search with a phrase, an
/// exclusion or `or`, which only Postgres reads as such. A message-kind
/// search at 2 still reaches the cluster.
/// Mutation: drop the kind or syntax check from routing → RED (the cluster
/// is contacted and fails the searches at 2).
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres and Redis"]
async fn searches_of_unindexed_kinds_stay_on_postgres() {
    let recorder = DebuggingRecorder::new();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let mut recorded = Recorded::new(&recorder);
    let cluster = FakeCluster::start(Answer::Error).await;
    let f = Fixture::new(cluster.index.clone(), Duration::from_secs(1)).await;
    let c = f.community().await;
    let needle = word("unindexed")[..16].to_owned();
    let message = f.post(&c, c.private, &needle).await;
    let profile = EventBuilder::new(Kind::Metadata, json!({ "name": needle }).to_string())
        .sign_with_keys(&c.owner)
        .expect("sign");
    f.state
        .db
        .insert_event(Scope::Home(c.tenant.community()), &profile)
        .await
        .expect("store the profile");
    let query = |kinds: Option<Vec<i32>>, mode: buzz_search::SearchMode| buzz_search::SearchQuery {
        community: c.tenant.community(),
        q: needle[..12].to_owned(),
        channel_scope: buzz_search::ChannelScope::ChannelsOrChannelLess(vec![c.private]),
        kinds,
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page: 10,
        mode,
        sort: buzz_search::SearchSort::Relevance,
        from: None,
        has: Vec::new(),
    };
    let found = |query: buzz_search::SearchQuery| {
        let search = Arc::clone(&f.state.search);
        async move {
            let mut ids: Vec<[u8; 32]> = search
                .search(&query)
                .await
                .expect("Postgres serves")
                .hits
                .iter()
                .map(|hit| hit.event_id)
                .collect();
            ids.sort();
            ids
        }
    };
    let mut both = vec![message.id.to_bytes(), profile.id.to_bytes()];
    both.sort();
    let prefix = buzz_search::SearchMode::Prefix;

    f.set_backend(2);
    assert_eq!(
        found(query(Some(vec![0]), prefix)).await,
        vec![profile.id.to_bytes()]
    );
    assert_eq!(found(query(Some(vec![9, 0]), prefix)).await, both);
    assert_eq!(found(query(None, prefix)).await, both);
    f.set_backend(1);
    assert_eq!(found(query(Some(vec![9, 0]), prefix)).await, both);
    f.set_backend(2);
    for q in [
        format!("\"{needle}\""),
        format!("{needle} -absent"),
        format!("{needle} or absent"),
    ] {
        let syntax = buzz_search::SearchQuery {
            q,
            ..query(Some(vec![9]), buzz_search::SearchMode::FullText)
        };
        assert_eq!(found(syntax).await, vec![message.id.to_bytes()]);
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cluster.connections(), 0, "OpenSearch was contacted");
    recorded.collect();
    let skipped = |setting: &str| {
        recorded.counter(
            "buzz_search_opensearch_skipped_total",
            &[("setting", setting), ("reason", "unindexed_kinds")],
        )
    };
    assert_eq!((skipped("opensearch"), skipped("shadow")), (3, 1));
    assert_eq!(
        recorded.counter(
            "buzz_search_opensearch_skipped_total",
            &[("setting", "opensearch"), ("reason", "unsupported_syntax")],
        ),
        3
    );

    f.set_backend(2);
    f.state
        .search
        .search(&query(Some(vec![9]), prefix))
        .await
        .expect_err("a message search at 2 goes to the failing cluster");
}

/// `POST /query` with one filter, signed by `reader`: the status and body.
async fn bridge_query(
    state: Arc<AppState>,
    community: &Community,
    reader: &Keys,
    filters: Value,
) -> (StatusCode, axum::body::Bytes) {
    use tower::ServiceExt;

    let host = community.tenant.host();
    let filters = match filters {
        Value::Array(filters) => filters,
        filter => vec![filter],
    };
    let body = serde_json::to_vec(&filters).expect("json");
    let url = format!("https://{host}/query");
    let sha = <sha2::Sha256 as sha2::Digest>::digest(&body);
    let auth_event = EventBuilder::new(Kind::HttpAuth, "")
        .tags([
            Tag::parse(["u", &url]).expect("u"),
            Tag::parse(["method", "POST"]).expect("method"),
            Tag::parse(["payload", &hex::encode(sha)]).expect("payload"),
        ])
        .sign_with_keys(reader)
        .expect("sign nip98");
    let encoded = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        serde_json::to_string(&auth_event).expect("json"),
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/query")
        .header("host", host)
        .header("content-type", "application/json")
        .header("authorization", format!("Nostr {encoded}"))
        .body(axum::body::Body::from(body))
        .expect("request");
    let response = crate::router::build_router(state)
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, bytes)
}

/// Bridge `/query` `search_has` and NIP-11 `buzz-search-has` advertisement
/// follow the live `buzz.relay.search.backend` switch:
/// - Postgres (0) & Shadow (1): NIP-11 omits `buzz-search-has`, `/query` with
///   `search_has` returns 400 Bad Request.
/// - OpenSearch (2) with mapping v6: NIP-11 advertises `buzz-search-has`,
///   standalone textless `search_has`, multi-facet AND, and `has:media`
///   return 200 OK with the matching events; unknown facets and unindexed
///   kinds return 400 Bad Request.
#[tokio::test]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn bridge_search_has_and_nip11_gating_follow_backend_switch() {
    let f = Fixture::on_opensearch().await;
    let community = f.community().await;
    let host = community.tenant.host().to_string();

    let nip11_has_extension = || {
        let state = f.state.clone();
        let host = host.clone();
        async move {
            let doc = crate::nip11::nip11_document(&state, &host)
                .await
                .expect("nip11");
            doc.supported_extensions
                .unwrap_or_default()
                .contains(&"buzz-search-has".to_string())
        }
    };

    let post_bridge_query = |filter: Value| f.http_query(&community, filter);

    // 1. Postgres (0): NIP-11 does NOT advertise `buzz-search-has`; `/query` returns 400.
    f.set_backend(0);
    assert!(!nip11_has_extension().await);
    let (status, _) = post_bridge_query(json!({ "kinds": [9], "search_has": ["link"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 2. Shadow (1): still serves from Postgres, so NIP-11 omits it and `/query` returns 400.
    f.set_backend(1);
    assert!(!nip11_has_extension().await);
    let (status, _) = post_bridge_query(json!({ "kinds": [9], "search_has": ["link"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 3. OpenSearch (2): NIP-11 advertises `buzz-search-has` and `/query` serves `search_has`.
    f.set_backend(2);
    assert!(nip11_has_extension().await);

    let link_ev = f
        .post(&community, community.open, "see https://example.org/docs")
        .await;
    let link_code_ev = f
        .post(
            &community,
            community.open,
            "docs https://example.org/api\n```rust\nfn main() {}\n```",
        )
        .await;
    let img_ev = f
        .post(&community, community.open, "screenshot attached")
        .await;

    let write_doc = |ev: &nostr::Event, has: Vec<&str>| {
        let index = f.index.clone();
        let community_id = community.tenant.community();
        let channel = community.open;
        let doc = SearchDocument {
            event_id: ev.id.to_bytes(),
            kind: 9,
            pubkey: ev.pubkey.to_bytes(),
            channel_id: Some(channel),
            created_at: chrono::DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0)
                .expect("timestamp"),
            content: ev.content.clone(),
            channel_type: Some("stream".into()),
            author_owner: None,
            thread_root: None,
            mentions: Vec::new(),
            has: has.into_iter().map(String::from).collect(),
        };
        async move {
            index
                .write(
                    community_id,
                    &[doc],
                    &[],
                    chrono::Utc::now().timestamp_micros(),
                )
                .await
                .expect("index doc");
        }
    };
    write_doc(&link_ev, vec!["link"]).await;
    write_doc(&link_code_ev, vec!["code", "link"]).await;
    write_doc(&img_ev, vec!["image"]).await;
    f.index.refresh().await.expect("refresh");

    // Standalone textless `search_has: ["link"]`
    let (status, bytes) = post_bridge_query(json!({ "kinds": [9], "search_has": ["link"] })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let events: Vec<Value> = serde_json::from_slice(&bytes).expect("events");
    let mut ids: Vec<String> = events
        .iter()
        .map(|e| e["id"].as_str().expect("id").to_string())
        .collect();
    ids.sort();
    let mut expected = vec![link_ev.id.to_hex(), link_code_ev.id.to_hex()];
    expected.sort();
    assert_eq!(ids, expected);

    // Multi-filter AND `search_has: ["link", "code"]`
    let (status, bytes) =
        post_bridge_query(json!({ "kinds": [9], "search_has": ["link", "code"] })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let events: Vec<Value> = serde_json::from_slice(&bytes).expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0]["id"].as_str(),
        Some(link_code_ev.id.to_hex().as_str())
    );

    // Grouped `search_has: ["media"]` matches `image`
    let (status, bytes) = post_bridge_query(json!({ "kinds": [9], "search_has": ["media"] })).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let events: Vec<Value> = serde_json::from_slice(&bytes).expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["id"].as_str(), Some(img_ev.id.to_hex().as_str()));

    // Invalid facet -> 400
    let (status, _) = post_bridge_query(json!({ "kinds": [9], "search_has": ["bogus"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unindexed kind -> 400
    let (status, _) = post_bridge_query(json!({ "kinds": [0], "search_has": ["link"] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    f.delete().await;
}

/// `search_backend` names the engine of one search, whatever the relay
/// serves from. Every message here is indexed under another word than the one
/// Postgres holds, so a hit tells which engine answered.
#[tokio::test]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn a_bridge_search_can_name_its_engine_where_the_community_allows_it() {
    let f = Fixture::on_opensearch().await;
    let community = f.community().await;
    let (in_postgres, in_index) = (word("pg"), word("os"));
    // Before the first post, which caches the channels the owner is in.
    let friend = Keys::generate();
    let (dm, _) = f
        .state
        .db
        .open_dm(
            Scope::Home(community.tenant.community()),
            &[
                &community.owner.public_key().to_bytes(),
                &friend.public_key().to_bytes(),
            ],
            &community.owner.public_key().to_bytes(),
            false,
            &|_: &str, _: &[u8]| Ok(()),
        )
        .await
        .expect("open the direct message");
    let open = f.post(&community, community.open, &in_postgres).await;
    f.index_as(&community, &open, &in_index, community.open)
        .await;
    let private = f.post(&community, community.private, &in_postgres).await;
    f.index_as(&community, &private, &in_index, community.private)
        .await;
    let direct = f.post(&community, dm.id, &in_postgres).await;
    f.index_as(&community, &direct, &in_index, dm.id).await;

    let search =
        |engine: &str, word: &str| json!({"kinds": [9], "search": word, "search_backend": engine});
    let advertised = |state: Arc<AppState>| {
        let host = community.tenant.host().to_owned();
        async move {
            let document = crate::nip11::nip11_document(&state, &host)
                .await
                .expect("nip11");
            let extensions = document.supported_extensions.unwrap_or_default();
            extensions.contains(&"buzz-search-backend".to_owned())
        }
    };
    let refused = |state: Arc<AppState>, filter: Value| {
        let community = &community;
        async move {
            let (status, body) =
                bridge_query(state, community, &community.owner, filter.clone()).await;
            let body = String::from_utf8_lossy(&body).into_owned();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{filter}: {body}");
            body
        }
    };

    // Off by default, whatever the relay serves from.
    for backend in 0..=2 {
        f.set_backend(backend);
        assert!(!advertised(f.state.clone()).await);
        for engine in ["postgres", "opensearch"] {
            let body = refused(f.state.clone(), search(engine, &in_postgres)).await;
            assert!(body.contains("not enabled"), "{body}");
        }
    }

    let state = f.with_backend_choice();
    // On, but with one engine there is nothing to choose.
    let mut postgres_only = state.clone();
    postgres_only.search = Arc::new(SearchService::new(buzz_db::SearchStore::from_pool(
        state.db.pool().clone(),
    )));
    let postgres_only = Arc::new(postgres_only);
    assert!(!advertised(postgres_only.clone()).await);
    refused(postgres_only, search("postgres", &in_postgres)).await;

    let state = Arc::new(state);
    let hits = |reader: Keys, filter: Value| {
        let (state, community) = (state.clone(), &community);
        async move {
            let (status, body) = bridge_query(state, community, &reader, filter.clone()).await;
            let text = String::from_utf8_lossy(&body);
            assert_eq!(status, StatusCode::OK, "{filter}: {text}");
            // The answer says which engine it is from, even when it is empty.
            let answer: Value = serde_json::from_slice(&body).expect("answer");
            assert_eq!(answer["search_backend"], filter["search_backend"]);
            let events: Vec<nostr::Event> =
                serde_json::from_value(answer["events"].clone()).expect("events");
            let mut ids: Vec<_> = events.into_iter().map(|event| event.id).collect();
            ids.sort();
            ids
        }
    };
    let mut all = vec![open.id, private.id, direct.id];
    all.sort();
    let mut friends = vec![open.id, direct.id];
    friends.sort();
    let owner = &community.owner;
    let recorder = DebuggingRecorder::new();
    let mut recorded = Recorded::new(&recorder);
    let _guard = metrics::set_default_local_recorder(&recorder);
    for backend in 0..=2 {
        f.set_backend(backend);
        assert!(advertised(state.clone()).await);
        // The named engine answers, and only it.
        assert_eq!(
            hits(owner.clone(), search("postgres", &in_postgres)).await,
            all
        );
        assert_eq!(
            hits(owner.clone(), search("opensearch", &in_index)).await,
            all
        );
        assert!(hits(owner.clone(), search("postgres", &in_index))
            .await
            .is_empty());
        assert!(hits(owner.clone(), search("opensearch", &in_postgres))
            .await
            .is_empty());

        // The reader's own access holds on both, to direct messages too.
        let outsider = Keys::generate();
        for (engine, word) in [("postgres", &in_postgres), ("opensearch", &in_index)] {
            assert_eq!(
                hits(outsider.clone(), search(engine, word)).await,
                [open.id]
            );
            assert_eq!(hits(friend.clone(), search(engine, word)).await, friends);
        }

        // What OpenSearch can't serve is refused, not answered by Postgres.
        for text in [
            format!("\"{in_postgres}\""),
            format!("{in_postgres} -other"),
        ] {
            assert!(hits(owner.clone(), search("postgres", &text)).await == all);
            refused(state.clone(), search("opensearch", &text)).await;
        }
        let people = json!({"kinds": [0], "search": "ada", "search_backend": "opensearch"});
        refused(state.clone(), people).await;

        // `search_has` needs an index that holds it, serving or not.
        let has = |engine| json!({"kinds": [9], "search_has": ["link"], "search_backend": engine});
        assert!(hits(owner.clone(), has("opensearch")).await.is_empty());
        refused(state.clone(), has("postgres")).await;
        refused(state.clone(), search("elastic", &in_postgres)).await;
        let no_text = json!({"kinds": [9], "search_backend": "postgres"});
        refused(state.clone(), no_text).await;

        // So is a search that would find nothing without asking the engine.
        let unreadable = Uuid::new_v4().to_string();
        let phrase = format!("\"{in_postgres}\"");
        for nothing in [json!({"limit": 0}), json!({"#h": [unreadable]})] {
            let with = |mut filter: Value| {
                let fields = nothing.as_object().expect("an object").clone();
                filter.as_object_mut().expect("an object").extend(fields);
                filter
            };
            refused(state.clone(), with(has("postgres"))).await;
            refused(state.clone(), with(search("opensearch", &phrase))).await;
            let found = hits(owner.clone(), with(search("postgres", &phrase))).await;
            assert!(found.is_empty());
        }
    }
    // One answer can name only one engine.
    let filters = json!([search("postgres", &in_postgres), {"kinds": [9], "limit": 1}]);
    let body = refused(state.clone(), filters).await;
    assert!(body.contains("only filter"), "{body}");
    // Counted once each in all three rounds, and neither as serving traffic nor as a shadow
    // comparison.
    recorded.collect();
    let named = "buzz_search_named_requests_total";
    let counted: Vec<_> = recorded
        .counters
        .keys()
        .chain(recorded.histograms.keys())
        .filter(|name| name.starts_with("buzz_search_") && !name.starts_with(named))
        .collect();
    assert!(counted.is_empty(), "{counted:?}");
    let named =
        |backend, outcome| recorded.counter(named, &[("backend", backend), ("outcome", outcome)]);
    for (backend, hits, none, unsupported) in [("postgres", 15, 3, 9), ("opensearch", 9, 6, 15)] {
        assert_eq!(named(backend, "hits"), hits, "{backend}");
        assert_eq!(named(backend, "zero_results"), none, "{backend}");
        assert_eq!(named(backend, "unsupported"), unsupported, "{backend}");
    }
    f.delete().await;
}

/// A search that names its engine fills its page as any other does, and from
/// that engine: here the relay serves from Postgres, which holds the messages
/// under another word than the index does.
/// Mutation: read only the first page of a named search, or read the pages
/// after it from the serving engine → RED.
#[tokio::test]
#[ignore = "requires Postgres, Redis and OpenSearch"]
async fn deleted_messages_do_not_end_a_search_that_names_its_engine_early() {
    let f = Fixture::on_opensearch().await;
    let community = f.community().await;
    f.set_backend(0);
    let state = Arc::new(f.with_backend_choice());
    let (in_postgres, in_index) = (word("pg"), word("os"));
    let h = Tag::parse(["h", &community.private.to_string()]).unwrap();
    let now = nostr::Timestamp::now().as_secs();
    let mut newest_first = Vec::new();
    for age in 1..=5 {
        let message = f
            .publish(
                &community,
                EventBuilder::new(Kind::Custom(9), &in_postgres)
                    .tag(h.clone())
                    .custom_created_at(nostr::Timestamp::from(now - age)),
            )
            .await;
        f.index_as(&community, &message, &in_index, community.private)
            .await;
        newest_first.push(message.id);
    }
    // The whole first page is deleted; the index still holds it.
    for id in &newest_first[..2] {
        f.publish(
            &community,
            EventBuilder::new(Kind::EventDeletion, "")
                .tag(Tag::event(*id))
                .tag(h.clone()),
        )
        .await;
    }

    let filter = json!({"kinds": [9], "search": in_index, "search_sort": "newest", "limit": 2,
                        "search_backend": "opensearch"});
    let (status, body) = bridge_query(state, &community, &community.owner, filter).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let answer: Value = serde_json::from_slice(&body).expect("answer");
    assert_eq!(answer["search_backend"], "opensearch");
    let ids: Vec<_> = answer["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|event| event["id"].as_str().expect("id").to_owned())
        .collect();
    let live: Vec<_> = newest_first[2..4].iter().map(|id| id.to_hex()).collect();
    assert_eq!(ids, live);
    f.delete().await;
}
