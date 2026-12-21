//! The shadow line and its check of missed hits, driven through
//! [`OpenSearchBackend::route`] against a scripted cluster. The same check on
//! a real OpenSearch is in `tests/postgres_opensearch_shadow.rs`.

use std::sync::Mutex;

use serde_json::{json, Value};

use super::*;

const NOW: i64 = 1_800_000_000;
const DEADLINE: Duration = Duration::from_secs(5);

fn id(n: u8) -> [u8; 32] {
    [n; 32]
}

fn hex_ids(ids: &[u8]) -> Value {
    let ids: Vec<String> = ids.iter().map(|&n| hex::encode(id(n))).collect();
    ids.join(",").into()
}

/// What the cluster answers one request with, after `delay`.
#[derive(Clone)]
struct Answer {
    status: u16,
    body: Value,
    delay: Duration,
}

impl Answer {
    fn body(body: Value) -> Self {
        Self {
            status: 200,
            body,
            delay: Duration::ZERO,
        }
    }

    fn after(self, delay: Duration) -> Self {
        Self { delay, ..self }
    }

    /// A page holding `hits`, in order.
    fn page(hits: &[HitKey]) -> Self {
        let hits: Vec<Value> = hits
            .iter()
            .map(|(id, created_at)| {
                json!({ "_score": 1.0, "_source": {
                    "event_id": hex::encode(id),
                    "kind": 9,
                    "author": hex::encode([7; 32]),
                    "channel": null,
                    "created_at": created_at,
                } })
            })
            .collect();
        Self::body(json!({ "timed_out": false, "hits": { "hits": hits } }))
    }

    /// A check that found `found`, each with the clauses it matches.
    fn found(found: &[(u8, &[&str])]) -> Self {
        let hits: Vec<Value> = found
            .iter()
            .map(|(n, names)| {
                let mut named = vec!["checked"];
                named.extend(*names);
                json!({
                    "_id": format!("{}:{}", uuid::Uuid::nil(), hex::encode(id(*n))),
                    "matched_queries": named,
                })
            })
            .collect();
        Self::body(whole(hits.into()))
    }
}

/// A search that every shard answered in time.
fn whole(hits: Value) -> Value {
    json!({ "timed_out": false, "_shards": { "failed": 0 }, "hits": { "hits": hits } })
}

const STALE: &[&str] = &[];
const UNMATCHED: &[&str] = &["filters"];
const MATCHED: &[&str] = &["filters", "matched"];

/// A cluster that answers the shadow search and the check as told, and keeps
/// the bodies of the checks it got.
struct Cluster {
    backend: OpenSearchBackend,
    checks: Arc<Mutex<Vec<(String, Value)>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Cluster {
    async fn start(search: Answer, check: Answer) -> Self {
        Self::start_preparing(search, check, Duration::ZERO).await
    }

    /// A cluster whose client takes `preparation` to prepare a check.
    async fn start_preparing(search: Answer, check: Answer, preparation: Duration) -> Self {
        let checks = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&checks);
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, axum::Json(body): axum::Json<Value>| {
                let answer = if body["_source"] == false {
                    let path = uri.path().to_string();
                    seen.lock().expect("checks").push((path, body));
                    check.clone()
                } else {
                    search.clone()
                };
                async move {
                    tokio::time::sleep(answer.delay).await;
                    let status =
                        axum::http::StatusCode::from_u16(answer.status).expect("valid status");
                    (status, axum::Json(answer.body))
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind cluster");
        let url = format!("http://{}", listener.local_addr().expect("cluster address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve cluster");
        });
        let mut index = SearchIndex::new(&crate::opensearch::OpenSearchConfig {
            url,
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        })
        .expect("index client");
        index.check_preparation = preparation;
        let mut backend = OpenSearchBackend::new(index, Selection::Fixed(BackendSetting::Shadow));
        backend.set_shadow_deadline(DEADLINE);
        Self {
            backend,
            checks,
            server,
        }
    }

    fn checks(&self) -> Vec<(String, Value)> {
        self.checks.lock().expect("checks").clone()
    }

    fn free_slots(&self) -> usize {
        self.backend.shadow_slots.available_permits()
    }

    /// Start the shadow of `query`, as a search served by Postgres does.
    fn start_shadow(&self, query: &SearchQuery) -> oneshot::Sender<PostgresObservation> {
        match self.backend.route(query) {
            Ok(Route::Shadow(postgres)) => postgres,
            _ => panic!("the search is not shadowed"),
        }
    }

    /// The line of `query`'s shadow when Postgres returned `postgres`.
    async fn line(&self, logs: &Logs, query: &SearchQuery, postgres: &[HitKey]) -> Value {
        let answer = self.start_shadow(query);
        observe(answer, postgres);
        logs.next_line().await
    }
}

fn observe(postgres: oneshot::Sender<PostgresObservation>, hits: &[HitKey]) {
    let sent = postgres.send(PostgresObservation {
        hits: Some(hits.to_vec()),
        elapsed: Duration::from_millis(5),
    });
    assert!(sent.is_ok(), "the shadow waits for Postgres");
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Everything logged on this thread, as JSON lines.
#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Logs {
    written: Written,
    read: std::cell::Cell<usize>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logs {
    fn capture() -> Self {
        let written = Written::default();
        let writer = written.clone();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .json()
                .flatten_event(true)
                .with_writer(move || writer.clone())
                .finish(),
        );
        // Another test's thread may have cached the callsite as disabled.
        tracing::callsite::rebuild_interest_cache();
        Self {
            written,
            read: std::cell::Cell::new(0),
            _guard: guard,
        }
    }

    fn raw(&self) -> String {
        String::from_utf8(self.written.0.lock().expect("log").clone()).expect("UTF-8 log")
    }

    fn lines(&self) -> Vec<Value> {
        self.raw()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON log line"))
            .filter(|line| line["message"] == "search shadow comparison")
            .collect()
    }

    async fn next_line(&self) -> Value {
        let read = self.read.get();
        until("the comparison is logged", || self.lines().len() > read).await;
        self.read.set(read + 1);
        self.lines()[read].clone()
    }
}

fn query(mode: SearchMode, sort: SearchSort, per_page: u32) -> SearchQuery {
    SearchQuery {
        community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
        q: "secretword".into(),
        channel_scope: ChannelScope::Any,
        kinds: Some(vec![9]),
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page,
        mode,
        sort,
        from: None,
        has: Vec::new(),
    }
}

fn relevance() -> SearchQuery {
    query(SearchMode::FullText, SearchSort::Relevance, 20)
}

/// Assert `line` holds exactly these id lists; `check` is `pg_only_check`.
fn assert_ids(line: &Value, check: Value, lists: &[(&str, Value)]) {
    assert_eq!(line["pg_only_check"], check, "{line}");
    for name in [
        "pg_unindexed_ids",
        "pg_filter_mismatch_ids",
        "pg_unmatched_ids",
        "pg_late_ids",
        "pg_only_ids",
    ] {
        let expected = lists
            .iter()
            .find(|(list, _)| *list == name)
            .map_or(&Value::Null, |(_, ids)| ids);
        assert_eq!(&line[name], expected, "{name}: {line}");
    }
}

/// A `fulltext/relevance` search with hits on both sides names every
/// Postgres hit missing from the page under its cause, in Postgres' rank
/// order, the fourth and later ones too, from one `_search` of the same index.
/// Mutations: log on `pg_only` outcomes only → RED; cap the ids at 3 → RED;
/// read a hit without `filters` as unmatched → RED.
#[tokio::test]
async fn every_missed_id_is_logged_under_its_cause() {
    let logs = Logs::capture();
    let page: Vec<HitKey> = (100..120).map(|n| (id(n), NOW)).collect();
    let cluster = Cluster::start(
        Answer::page(&page),
        Answer::found(&[
            (1, UNMATCHED),
            (2, UNMATCHED),
            (3, UNMATCHED),
            (5, STALE),
            (6, MATCHED),
            (7, UNMATCHED),
        ]),
    )
    .await;
    let mut postgres: Vec<HitKey> = (1..=7).map(|n| (id(n), NOW)).collect();
    postgres.push((id(100), NOW));

    let line = cluster.line(&logs, &relevance(), &postgres).await;

    assert_eq!(line["outcome"], "both_hits");
    assert_eq!(line["recall_at_page"], 0.125);
    assert_ids(
        &line,
        "ok".into(),
        &[
            ("pg_unindexed_ids", hex_ids(&[4])),
            ("pg_filter_mismatch_ids", hex_ids(&[5])),
            ("pg_unmatched_ids", hex_ids(&[1, 2, 3, 7])),
            ("pg_only_ids", hex_ids(&[6])),
        ],
    );
    let checks = cluster.checks();
    assert_eq!(checks.len(), 1, "one request for every id");
    assert_eq!(checks[0].0, "/test-messages-v4/_search");
    assert_eq!(checks[0].1["size"], 7);
}

/// `min_pg_only_age_secs` is the age of the newest missed hit, whatever list
/// it is in, and ignores hits the page holds.
/// Mutation: take the oldest missed hit, or every hit → RED.
#[tokio::test]
async fn the_age_is_the_newest_missed_hits() {
    let logs = Logs::capture();
    let now = chrono::Utc::now().timestamp();
    let postgres = [(id(1), now - 500), (id(2), now - 15), (id(3), now - 100)];
    let cluster = Cluster::start(
        Answer::page(&postgres[1..2]),
        Answer::found(&[(3, UNMATCHED)]),
    )
    .await;
    let line = cluster.line(&logs, &relevance(), &postgres).await;
    let age = line["min_pg_only_age_secs"].as_i64().expect("age");
    assert!((100..200).contains(&age), "{line}");
}

/// A prefix relevance search names no ids when both engines found hits, since
/// they differ there by design, and sends no check. When OpenSearch found
/// nothing it names them.
/// Mutation: log prefix relevance recall misses → RED.
#[tokio::test]
async fn a_prefix_relevance_search_names_ids_only_when_opensearch_found_nothing() {
    let logs = Logs::capture();
    let prefix = query(SearchMode::Prefix, SearchSort::Relevance, 20);
    let both = Cluster::start(Answer::page(&[(id(9), NOW)]), Answer::found(&[])).await;
    let line = both.line(&logs, &prefix, &[(id(1), NOW)]).await;
    assert_eq!(line["outcome"], "both_hits");
    assert_ids(&line, Value::Null, &[]);
    assert!(line["min_pg_only_age_secs"].is_null());
    assert!(both.checks().is_empty());

    let none = Cluster::start(Answer::page(&[]), Answer::found(&[(1, UNMATCHED)])).await;
    let line = none.line(&logs, &prefix, &[(id(1), NOW)]).await;
    assert_eq!(line["outcome"], "pg_only");
    assert_ids(&line, "ok".into(), &[("pg_unmatched_ids", hex_ids(&[1]))]);
}

/// A match missing from a page that was empty or not full became searchable
/// after the search: such a page held every match.
/// Mutation: file matches as `pg_only_ids` whatever the page → RED.
#[tokio::test]
async fn a_match_missing_from_a_page_that_is_not_full_is_late() {
    let logs = Logs::capture();
    let postgres: Vec<HitKey> = (1..=4).map(|n| (id(n), NOW)).collect();
    let all_match = Answer::found(&[(1, MATCHED), (2, MATCHED), (3, MATCHED), (4, MATCHED)]);
    for sort in [SearchSort::Relevance, SearchSort::Newest] {
        for page in [vec![], vec![(id(8), NOW), (id(9), NOW)]] {
            let cluster = Cluster::start(Answer::page(&page), all_match.clone()).await;
            let query = query(SearchMode::FullText, sort, 20);
            let line = cluster.line(&logs, &query, &postgres).await;
            assert_ids(
                &line,
                "ok".into(),
                &[("pg_late_ids", hex_ids(&[1, 2, 3, 4]))],
            );
        }
    }
}

/// On a full page, a newest-first match is late when it sorts before the last
/// hit (newer, or as old with a smaller id) and past the page otherwise. A
/// relevance page cannot tell, so its matches are never late.
/// Mutations: compare times alone → RED; order ids the other way → RED;
/// ignore the sort → RED.
#[tokio::test]
async fn a_match_missing_from_a_full_page_is_late_only_if_newest_order_puts_it_there() {
    let logs = Logs::capture();
    // Twenty hits, the last one with id 50 at `NOW`.
    let mut page: Vec<HitKey> = (100..119).map(|n| (id(n), NOW + 10)).collect();
    page.push((id(50), NOW));
    let postgres = [
        (id(60), NOW + 1),
        (id(49), NOW),
        (id(51), NOW),
        (id(40), NOW - 1),
    ];
    let check = Answer::found(&[(60, MATCHED), (49, MATCHED), (51, MATCHED), (40, MATCHED)]);
    let cluster = Cluster::start(Answer::page(&page), check).await;

    let newest = query(SearchMode::FullText, SearchSort::Newest, 20);
    let line = cluster.line(&logs, &newest, &postgres).await;
    assert_ids(
        &line,
        "ok".into(),
        &[
            ("pg_late_ids", hex_ids(&[60, 49])),
            ("pg_only_ids", hex_ids(&[51, 40])),
        ],
    );

    let line = cluster.line(&logs, &relevance(), &postgres).await;
    assert_ids(
        &line,
        "ok".into(),
        &[("pg_only_ids", hex_ids(&[60, 49, 51, 40]))],
    );
}

/// The shadow search's slot is free again while the shadow waits for
/// Postgres, and the check takes one of its own while it runs.
/// Mutations: hold the first permit until the line → RED; run the check
/// without a permit → RED.
#[tokio::test]
async fn the_check_takes_its_own_slot_after_the_search_released_its() {
    let logs = Logs::capture();
    let check = Answer::found(&[(1, UNMATCHED)]).after(Duration::from_millis(500));
    let cluster = Cluster::start(Answer::page(&[]), check).await;

    let postgres = cluster.start_shadow(&relevance());
    assert_eq!(cluster.free_slots(), SHADOW_MAX_IN_FLIGHT - 1);
    until("the slot is released before Postgres answers", || {
        cluster.free_slots() == SHADOW_MAX_IN_FLIGHT
    })
    .await;
    observe(postgres, &[(id(1), NOW)]);
    until("the check is sent", || !cluster.checks().is_empty()).await;
    assert_eq!(cluster.free_slots(), SHADOW_MAX_IN_FLIGHT - 1);

    let line = logs.next_line().await;
    assert_ids(&line, "ok".into(), &[("pg_unmatched_ids", hex_ids(&[1]))]);
    assert_eq!(cluster.free_slots(), SHADOW_MAX_IN_FLIGHT);
}

/// With no slot free the check is skipped, not queued, and every missed id is
/// logged in Postgres' rank order.
/// Mutation: wait for a slot, or go without one → RED.
#[tokio::test]
async fn the_check_is_skipped_when_no_slot_is_free() {
    let logs = Logs::capture();
    let cluster = Cluster::start(Answer::page(&[]), Answer::found(&[(1, MATCHED)])).await;
    let postgres = cluster.start_shadow(&relevance());
    until("the search ends", || {
        cluster.free_slots() == SHADOW_MAX_IN_FLIGHT
    })
    .await;
    let all = u32::try_from(SHADOW_MAX_IN_FLIGHT).expect("slot count fits u32");
    let _held = cluster
        .backend
        .shadow_slots
        .try_acquire_many(all)
        .expect("every slot is free");

    observe(postgres, &[(id(3), NOW), (id(1), NOW), (id(2), NOW)]);
    let line = logs.next_line().await;
    assert_ids(
        &line,
        "skipped".into(),
        &[("pg_only_ids", hex_ids(&[3, 1, 2]))],
    );
    assert!(cluster.checks().is_empty());
}

/// The check runs only on the time OpenSearch has left of its deadline.
/// Mutation: give the check a whole deadline of its own → RED.
#[tokio::test]
async fn the_check_is_skipped_when_the_search_used_its_deadline() {
    let logs = Logs::capture();
    let deadline = Duration::from_millis(1_000);
    let search = Answer::page(&[]).after(deadline - Duration::from_millis(60));
    let mut cluster = Cluster::start(search, Answer::found(&[(1, MATCHED)])).await;
    cluster.backend.set_shadow_deadline(deadline);
    // On a busy machine the search itself may run past the deadline.
    for _ in 0..10 {
        let line = cluster.line(&logs, &relevance(), &[(id(1), NOW)]).await;
        if line["outcome"] == "os_timeout" {
            continue;
        }
        assert_ids(&line, "skipped".into(), &[("pg_only_ids", hex_ids(&[1]))]);
        assert!(cluster.checks().is_empty());
        return;
    }
    panic!("every search ran past its deadline");
}

/// Preparing the check's request counts against the deadline too: the check
/// gets what is left after it, and is skipped when that is too little.
/// Mutations: take the time left before the request is ready → RED; keep the
/// slot of a skipped check → RED.
#[tokio::test]
async fn preparing_the_check_counts_against_the_deadline() {
    let logs = Logs::capture();
    let deadline = Duration::from_millis(2_000);
    let start = |preparation| async move {
        let found = Answer::found(&[(1, UNMATCHED)]);
        let mut cluster = Cluster::start_preparing(Answer::page(&[]), found, preparation).await;
        cluster.backend.set_shadow_deadline(deadline);
        cluster
    };

    let slow = start(deadline - Duration::from_millis(50)).await;
    let line = slow
        .line(&logs, &relevance(), &[(id(2), NOW), (id(1), NOW)])
        .await;
    assert_ids(
        &line,
        "skipped".into(),
        &[("pg_only_ids", hex_ids(&[2, 1]))],
    );
    assert_eq!(line["pg_only_check_error"], Value::Null);
    assert!(slow.checks().is_empty());
    assert_eq!(slow.free_slots(), SHADOW_MAX_IN_FLIGHT);

    let preparation = Duration::from_millis(500);
    let quick = start(preparation).await;
    let line = quick.line(&logs, &relevance(), &[(id(1), NOW)]).await;
    assert_ids(&line, "ok".into(), &[("pg_unmatched_ids", hex_ids(&[1]))]);
    let timeout: u128 = quick.checks()[0].1["timeout"]
        .as_str()
        .and_then(|timeout| timeout.strip_suffix("ms")?.parse().ok())
        .expect("a timeout in ms");
    assert!(timeout <= (deadline - preparation).as_millis(), "{timeout}");
}

/// Time spent waiting for Postgres counts neither against the check nor in
/// the age of what it missed.
/// Mutations: take the budget from the wall clock since the shadow started
/// → RED; take the age after the wait → RED.
#[tokio::test]
async fn a_slow_postgres_does_not_skip_the_check() {
    let logs = Logs::capture();
    let deadline = Duration::from_millis(1_000);
    let mut cluster = Cluster::start(Answer::page(&[]), Answer::found(&[(1, UNMATCHED)])).await;
    cluster.backend.set_shadow_deadline(deadline);
    let postgres = cluster.start_shadow(&relevance());
    tokio::time::sleep(deadline + Duration::from_millis(200)).await;
    let sent = chrono::Utc::now().timestamp() - 3_600;
    observe(postgres, &[(id(1), sent)]);
    let line = logs.next_line().await;
    assert_ids(&line, "ok".into(), &[("pg_unmatched_ids", hex_ids(&[1]))]);
    let searched_at = line["searched_at"].as_str().expect("searched_at");
    let searched_at = chrono::DateTime::parse_from_rfc3339(searched_at).expect("RFC 3339 time");
    assert_eq!(
        line["min_pg_only_age_secs"],
        searched_at.timestamp() - sent,
        "{line}"
    );
}

/// Anything but a complete answer fails the check, and says nothing about any
/// id: every one is logged in rank order and none as unindexed.
/// Mutations: read a failed request, a timed-out search, failed shards or a
/// body without hits as "not found" → RED; read one that does not say it is
/// complete as complete → RED; trust a cluster that reports no
/// named queries → RED.
#[tokio::test]
async fn a_failed_check_never_calls_an_id_missing() {
    let logs = Logs::capture();
    let doc = format!("{}:{}", uuid::Uuid::nil(), hex::encode(id(1)));
    let error = |status| Answer {
        status,
        ..Answer::body(json!({ "error": { "type": "some_exception" }, "status": status }))
    };
    // A whole answer that found nothing, but for one value.
    let without = |path: &str, value: Value| {
        let mut body = whole(json!([]));
        *body.pointer_mut(path).expect("a value of the answer") = value;
        Answer::body(body)
    };
    let answers = [
        ("an error", error(500), "HTTP 500"),
        ("no index", error(404), "HTTP 404"),
        (
            "timed out",
            without("/timed_out", json!(true)),
            "search timed out",
        ),
        (
            "failed shards",
            without("/_shards/failed", json!(1)),
            "shards failed",
        ),
        (
            "no timed_out",
            without("/timed_out", Value::Null),
            "unexpected",
        ),
        ("no shards", without("/_shards", Value::Null), "unexpected"),
        ("no hits", without("/hits", Value::Null), "unexpected"),
        (
            "no named queries",
            Answer::body(whole(json!([{ "_id": doc }]))),
            "unexpected",
        ),
        (
            "unnamed hit",
            Answer::body(whole(json!([{ "_id": doc, "matched_queries": [] }]))),
            "unexpected",
        ),
    ];
    for (what, answer, kind) in answers {
        let cluster = Cluster::start(Answer::page(&[]), answer).await;
        let line = cluster
            .line(&logs, &relevance(), &[(id(2), NOW), (id(1), NOW)])
            .await;
        assert_eq!(cluster.checks().len(), 1, "{what}");
        assert_ids(&line, "failed".into(), &[("pg_only_ids", hex_ids(&[2, 1]))]);
        let error = line["pg_only_check_error"].as_str().unwrap_or_default();
        assert!(error.contains(kind), "{what}: {error}");
    }
}

/// A check that hangs ends at the deadline and frees its slot.
/// Mutation: send the check with no timeout → RED.
#[tokio::test]
async fn a_hanging_check_ends_at_the_deadline() {
    let logs = Logs::capture();
    let hang = Answer::found(&[]).after(Duration::from_secs(60));
    let mut cluster = Cluster::start(Answer::page(&[]), hang).await;
    cluster
        .backend
        .set_shadow_deadline(Duration::from_millis(500));
    let started = Instant::now();
    let line = cluster.line(&logs, &relevance(), &[(id(1), NOW)]).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_ids(&line, "failed".into(), &[("pg_only_ids", hex_ids(&[1]))]);
    let error = line["pg_only_check_error"].as_str().unwrap_or_default();
    assert!(error.contains("timed out"), "{error}");
    assert_eq!(cluster.free_slots(), SHADOW_MAX_IN_FLIGHT);
}

/// Only the shadow search counts as an OpenSearch search, never its check.
/// Mutation: record the check → RED.
#[tokio::test]
async fn the_check_is_not_counted_as_a_search() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let logs = Logs::capture();
    let cluster = Cluster::start(Answer::page(&[]), Answer::found(&[(1, UNMATCHED)])).await;
    let line = cluster.line(&logs, &relevance(), &[(id(1), NOW)]).await;
    assert_eq!(line["pg_only_check"], "ok");
    let total = |series: &str| -> f64 {
        scrape
            .render()
            .lines()
            .filter(|line| line.starts_with(series) && line.contains("opensearch"))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
            .sum()
    };
    assert_eq!(total("buzz_search_duration_seconds_count"), 1.0);
    assert_eq!(total("buzz_search_requests_total"), 1.0);
}

/// The line carries the clamped page size, the names of the filters set, the
/// index searched and when, and no query text, author or searcher, also when
/// the search failed.
/// Mutations: log `query.per_page` → RED; log a filter's value → RED; log the
/// index only on success → RED.
#[tokio::test]
async fn the_line_describes_the_search_without_its_text_or_people() {
    let logs = Logs::capture();
    let author = [0xab; 32];
    let relay = [0xcd; 32];
    let from = crate::AuthorFilter {
        kind: crate::AuthorKind::Person,
        relay,
    };
    let answered = Cluster::start(Answer::page(&[]), Answer::found(&[])).await;
    let failing = Cluster::start(
        Answer {
            status: 500,
            ..Answer::body(json!({}))
        },
        Answer::found(&[]),
    )
    .await;
    let plain = relevance();
    let cases = [
        (SearchQuery { ..plain.clone() }, 20, "none"),
        (
            SearchQuery {
                per_page: 9_999,
                authors: Some(vec![author.to_vec()]),
                ..plain.clone()
            },
            500,
            "authors",
        ),
        (
            SearchQuery {
                authors: Some(Vec::new()),
                since: Some(NOW),
                ..plain.clone()
            },
            20,
            "date_range",
        ),
        (
            SearchQuery {
                authors: Some(vec![author.to_vec()]),
                from: Some(from),
                until: Some(NOW),
                ..plain
            },
            20,
            "authors,from,date_range",
        ),
    ];
    for (query, per_page, filters) in cases {
        for cluster in [&answered, &failing] {
            let before = chrono::Utc::now().timestamp_millis();
            let line = cluster.line(&logs, &query, &[(id(1), NOW)]).await;
            assert_eq!(line["per_page"], per_page, "{line}");
            assert_eq!(line["filters"], filters, "{line}");
            assert_eq!(line["index_name"], "test-messages-v4", "{line}");
            let searched_at = line["searched_at"].as_str().expect("searched_at");
            let searched_at =
                chrono::DateTime::parse_from_rfc3339(searched_at).expect("RFC 3339 time");
            assert!(
                (before..=chrono::Utc::now().timestamp_millis())
                    .contains(&searched_at.timestamp_millis()),
                "{line}"
            );
        }
    }
    let raw = logs.raw();
    for private in ["secretword", &hex::encode(author), &hex::encode(relay)] {
        assert!(!raw.contains(private), "logged {private}: {raw}");
    }
}
