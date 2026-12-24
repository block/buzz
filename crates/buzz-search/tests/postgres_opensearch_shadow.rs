//! The shadow line's check of missed hits on a real OpenSearch, in every
//! supported mapping version: which clauses a document matches, and what a
//! search can see at check time. Slots, time budgets and failed checks are
//! unit tests beside `buzz_search::backend`.
//! Run locally with `just test-search`.

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::search_index::{GenerationNames, IndexGeneration, IndexState};
use buzz_db::search_outbox::SearchDocument;
use buzz_db::{Db, Scope};
use buzz_search::opensearch::{
    OpenSearchConfig, SearchIndex, MAPPING_VERSION, SUPPORTED_MAPPING_VERSIONS,
};
use buzz_search::{
    BackendSetting, ChannelScope, SearchMode, SearchQuery, SearchService, SearchSort,
};
use nostr::{Event, Keys};
use serde_json::Value;
use uuid::Uuid;

use opensearch_support::{
    document_of, fixed_backend, message_at, next_version, opensearch_url, raw_client, unsynced_db,
};

/// Longer than any wait here, so a slow machine never cuts off the check.
const DEADLINE: Duration = Duration::from_secs(15);

/// How long a relay keeps searching the index it last read as active.
const CACHE_AGE: Duration = Duration::from_secs(5);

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

/// The shadow lines logged on this thread, and the shadow searches counted
/// on it. Each test's runtime has one thread, so spawned shadows report here.
struct Observed {
    written: Written,
    scrape: metrics_exporter_prometheus::PrometheusHandle,
    _log: tracing::subscriber::DefaultGuard,
}

impl Observed {
    fn lines(&self) -> Vec<Value> {
        String::from_utf8(self.written.0.lock().expect("log").clone())
            .expect("UTF-8 log")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("JSON log line"))
            .filter(|line| line["message"] == "search shadow comparison")
            .collect()
    }

    /// Shadow searches that have ended.
    fn searches(&self) -> usize {
        self.scrape
            .render()
            .lines()
            .filter(|line| line.starts_with("buzz_search_requests_total{"))
            .filter(|line| line.contains("role=\"shadow\""))
            .filter_map(|line| line.rsplit(' ').next()?.parse::<usize>().ok())
            .sum()
    }

    async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !done(self) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// Run `query` and return its shadow line.
    async fn line(&self, service: &SearchService, query: &SearchQuery) -> Value {
        let logged = self.lines().len();
        service.search(query).await.expect("Postgres serves");
        self.until("the comparison is logged", |seen| {
            seen.lines().len() > logged
        })
        .await;
        self.lines()[logged].clone()
    }

    /// [`Observed::line`], running `between` after the shadow search ended
    /// and before Postgres answers, so before the check.
    async fn line_after<F: std::future::Future<Output = ()>>(
        &self,
        db: &Db,
        service: &SearchService,
        query: &SearchQuery,
        between: impl FnOnce() -> F,
    ) -> Value {
        let ended = self.searches();
        let mut events = db.pool().begin().await.expect("begin");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *events)
            .await
            .expect("hold Postgres searches");
        let release = async {
            self.until("the shadow search ends", |seen| seen.searches() > ended)
                .await;
            between().await;
            events.rollback().await.expect("release Postgres searches");
        };
        let (line, ()) = tokio::join!(self.line(service, query), release);
        line
    }
}

fn observe() -> (Observed, metrics_exporter_prometheus::PrometheusRecorder) {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let written = Written::default();
    let writer = written.clone();
    let log = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .with_writer(move || writer.clone())
            .finish(),
    );
    // Another test's thread may have cached the callsite as disabled.
    tracing::callsite::rebuild_interest_cache();
    let observed = Observed {
        written,
        scrape: recorder.handle(),
        _log: log,
    };
    (observed, recorder)
}

fn hex_ids(events: &[&Event]) -> Value {
    let ids: Vec<String> = events.iter().map(|event| event.id.to_hex()).collect();
    ids.join(",").into()
}

/// Assert the check ran and `line` holds exactly these id lists.
fn assert_ids(line: &Value, lists: &[(&str, Value)], what: &str) {
    assert_eq!(line["pg_only_check"], "ok", "{what}: {line}");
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
        assert_eq!(&line[name], expected, "{what}: {name}: {line}");
    }
}

/// A client of the test's own, and its index-name prefix.
fn client() -> (SearchIndex, String) {
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let client = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    });
    (client.expect("OpenSearch client"), prefix)
}

/// A new index of mapping `version` that refreshes only when told to.
async fn index_at(version: i32) -> SearchIndex {
    new_index(&client(), version).await
}

async fn new_index((base, prefix): &(SearchIndex, String), version: i32) -> SearchIndex {
    let index_name = format!("{prefix}messages-v{version}-g1-{}", Uuid::new_v4().simple());
    let index = base.at(&IndexGeneration {
        generation: 1,
        write_alias: format!("{index_name}-write"),
        index_name,
        mapping_version: version,
        state: IndexState::Active,
        created_age: None,
        promoted_age: None,
    });
    index.ensure().await.expect("create index");
    let response = raw_client()
        .indices()
        .put_settings(opensearch::indices::IndicesPutSettingsParts::Index(&[
            index.index_name(),
        ]))
        .body(serde_json::json!({ "index": { "refresh_interval": "-1" } }))
        .send()
        .await
        .expect("update index settings");
    assert!(response.status_code().is_success());
    index
}

fn shadowing(db: &Db, index: &SearchIndex) -> SearchService {
    SearchService::with_opensearch_switch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
        fixed_backend(BackendSetting::Shadow),
    )
    .with_shadow_deadline(DEADLINE)
}

fn query(community: CommunityId, q: &str, mode: SearchMode, sort: SearchSort) -> SearchQuery {
    SearchQuery {
        community,
        q: q.into(),
        channel_scope: ChannelScope::Any,
        kinds: Some(vec![9]),
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page: 20,
        mode,
        sort,
        from: None,
        has: Vec::new(),
    }
}

async fn store(db: &Db, community: CommunityId, events: &[&Event]) {
    for event in events {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }
}

/// `event`'s document as indexed, holding `content`.
fn document(event: &Event, content: &str) -> SearchDocument {
    SearchDocument {
        channel_id: None,
        channel_type: None,
        ..document_of(event, Uuid::nil(), content)
    }
}

async fn write(db: &Db, index: &SearchIndex, community: CommunityId, documents: &[SearchDocument]) {
    let outcome = index
        .write(community, documents, &[], next_version(db).await)
        .await
        .expect("write documents");
    assert!(outcome.failed.is_empty() && outcome.rejected.is_empty());
}

/// In every mapping version, each cause is told apart: another text, a stale
/// author, never written, and written but not yet refreshed, which a search
/// cannot see either.
/// Mutations: read documents in real time (`_mget`) → RED (the unrefreshed
/// one is found); drop the filters clause → RED; build the check's text query
/// differently from the search's → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn each_cause_of_a_miss_is_told_apart_in_every_mapping_version() {
    let (seen, recorder) = observe();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = unsynced_db().await;
    let keys = Keys::generate();
    for (n, version) in SUPPORTED_MAPPING_VERSIONS.iter().enumerate() {
        let community = search_suite::mk_community(db.pool(), &format!("causes{n}.example")).await;
        let index = index_at(*version).await;
        let word = "causeword report";
        // Newest first, so this is Postgres' order too.
        let events: Vec<Event> = (0..6).map(|n| message_at(&keys, word, -10 * n)).collect();
        let [held, edited, other_edited, unwritten, stale, unrefreshed] = &events[..] else {
            panic!("six messages");
        };
        store(&db, community, &events.iter().collect::<Vec<_>>()).await;
        let mut stale_document = document(stale, word);
        stale_document.pubkey = Keys::generate().public_key().to_bytes();
        write(
            &db,
            &index,
            community,
            &[
                document(held, word),
                document(edited, "another text"),
                document(other_edited, "causeword alone"),
                stale_document,
            ],
        )
        .await;
        index.refresh().await.expect("refresh");
        write(&db, &index, community, &[document(unrefreshed, word)]).await;

        let service = shadowing(&db, &index);
        for sort in [SearchSort::Relevance, SearchSort::Newest] {
            let mut query = query(community, word, SearchMode::FullText, sort);
            query.authors = Some(vec![keys.public_key().to_bytes().to_vec()]);
            let line = seen.line(&service, &query).await;
            let what = format!("mapping {version}, {sort:?}");
            assert_eq!(line["outcome"], "both_hits", "{what}: {line}");
            assert_eq!(line["index_name"], index.index_name(), "{what}");
            assert_ids(
                &line,
                &[
                    ("pg_unindexed_ids", hex_ids(&[unwritten, unrefreshed])),
                    ("pg_filter_mismatch_ids", hex_ids(&[stale])),
                    ("pg_unmatched_ids", hex_ids(&[edited, other_edited])),
                ],
                &what,
            );
        }
        index.delete().await.expect("delete index");
    }
}

/// The check matches what its own search would: a ranked prefix search leaves
/// the last word optional, and a newest-first one requires it.
/// Mutation: build the check's text query for one sort whatever the search's
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_check_matches_text_as_its_search_does() {
    let (seen, recorder) = observe();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = unsynced_db().await;
    let community = search_suite::mk_community(db.pool(), "text.example").await;
    let index = index_at(MAPPING_VERSION as i32).await;
    let service = shadowing(&db, &index);
    let event = message_at(&Keys::generate(), "budget reviewing", 0);
    store(&db, community, &[&event]).await;
    let index_it = || async {
        write(&db, &index, community, &[document(&event, "budget plans")]).await;
        index.refresh().await.expect("refresh");
    };

    let ranked = query(
        community,
        "budget revi",
        SearchMode::Prefix,
        SearchSort::Relevance,
    );
    let line = seen.line_after(&db, &service, &ranked, index_it).await;
    assert_eq!(line["outcome"], "pg_only", "{line}");
    assert_ids(&line, &[("pg_late_ids", hex_ids(&[&event]))], "ranked");

    let newest = query(
        community,
        "budget revi",
        SearchMode::Prefix,
        SearchSort::Newest,
    );
    let line = seen.line(&service, &newest).await;
    assert_ids(&line, &[("pg_unmatched_ids", hex_ids(&[&event]))], "newest");
    index.delete().await.expect("delete index");
}

/// Messages that become searchable between the search and its check are all
/// logged as late, whether OpenSearch found nothing or a short page.
/// Mutation: file a match as past the page whatever the page → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn messages_that_become_searchable_before_the_check_are_late() {
    let (seen, recorder) = observe();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = unsynced_db().await;
    let index = index_at(MAPPING_VERSION as i32).await;
    let service = shadowing(&db, &index);
    let keys = Keys::generate();
    for (n, held) in [0, 2].into_iter().enumerate() {
        let community = search_suite::mk_community(db.pool(), &format!("late{n}.example")).await;
        let events: Vec<Event> = (0..4 + held)
            .map(|n| message_at(&keys, "lateword", -10 * n))
            .collect();
        let events: Vec<&Event> = events.iter().collect();
        store(&db, community, &events).await;
        let (late, held) = events.split_at(4);
        let documents = |events: &[&Event]| -> Vec<SearchDocument> {
            events
                .iter()
                .map(|event| document(event, "lateword"))
                .collect()
        };
        if !held.is_empty() {
            write(&db, &index, community, &documents(held)).await;
            index.refresh().await.expect("refresh");
        }
        let newest = query(
            community,
            "lateword",
            SearchMode::FullText,
            SearchSort::Newest,
        );
        let line = seen
            .line_after(&db, &service, &newest, || async {
                write(&db, &index, community, &documents(late)).await;
                index.refresh().await.expect("refresh");
            })
            .await;
        assert_eq!(line["opensearch_hits"], held.len(), "{line}");
        assert_ids(&line, &[("pg_late_ids", hex_ids(late))], "late");
    }
    index.delete().await.expect("delete index");
}

/// When another index becomes active between the search and its check, the
/// check still asks the one the search read, and the line names it.
/// Mutation: resolve the index again for the check → RED (the new index holds
/// the message, so it reads as late).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_promotion_before_the_check_does_not_move_it_to_the_new_index() {
    let (seen, recorder) = observe();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = unsynced_db().await;
    let community = search_suite::mk_community(db.pool(), "promoted.example").await;
    let registry = db.search_index_store();
    sqlx::query("DELETE FROM search_index_generations")
        .execute(db.pool())
        .await
        .expect("clear generations");
    let base = client();
    let searched = new_index(&base, MAPPING_VERSION as i32).await;
    let promoted = new_index(&base, MAPPING_VERSION as i32).await;
    let names = |index: &SearchIndex| GenerationNames {
        index_name: index.index_name().to_string(),
        write_alias: format!("{}-write", index.index_name()),
    };
    registry
        .register_first(names(&searched), MAPPING_VERSION as i32, true)
        .await
        .expect("record the first index");
    let event = message_at(&Keys::generate(), "promotedword", 0);
    store(&db, community, &[&event]).await;
    write(
        &db,
        &promoted,
        community,
        &[document(&event, "promotedword")],
    )
    .await;
    promoted.refresh().await.expect("refresh");

    let service = shadowing(&db, &base.0).with_index_registry(registry.clone());
    let search = query(
        community,
        "promotedword",
        SearchMode::FullText,
        SearchSort::Relevance,
    );
    // Postgres gives up on the lock below before the cache age ends, so read
    // the active index well before taking it.
    seen.line(&service, &search).await;
    tokio::time::sleep(CACHE_AGE / 2).await;
    let line = seen
        .line_after(&db, &service, &search, || async {
            let replaced = registry
                .replace(1, &|_| names(&promoted), MAPPING_VERSION as i32)
                .await
                .expect("record the new index");
            assert!(replaced.is_ok());
            tokio::time::sleep(CACHE_AGE / 2 + Duration::from_millis(500)).await;
        })
        .await;
    assert_eq!(line["index_name"], searched.index_name());
    assert_ids(
        &line,
        &[("pg_unindexed_ids", hex_ids(&[&event]))],
        "promoted",
    );

    // The next search reads the new index.
    let line = seen.line(&service, &search).await;
    assert_eq!(line["index_name"], promoted.index_name());
    assert_eq!(line["outcome"], "both_hits");
    for index in [searched, promoted] {
        index.delete().await.expect("delete index");
    }
}
