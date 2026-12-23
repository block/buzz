//! Message search through the OpenSearch backend.
//!
//! The shared [`search_suite`] cases run against OpenSearch, then sync tests
//! write through the database layer's normal paths and wait for the indexer.
//! Index generations, live writes during a rebuild and the blue/green
//! commands have test binaries of their own.
//! Run locally with `just test-search`, or through `scripts/postgres-test-run.sh
//! -p buzz-search --tests` with OpenSearch at `BUZZ_TEST_OPENSEARCH_URL`
//! (default `http://localhost:9200`; `docker compose --profile search up -d opensearch`).

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
mod search_suite;

use search_suite::{search_suite_tests, Backend};

// Not run here, with the reason:
// - kind0_* and artifact_*: kinds 0 and 45010 are not searchable kinds;
// - prefix_mode_matches_final_token_prefix_without_changing_full_text and
//   prefix_relevance_ranks_only_the_newest_matches: Postgres' own prefix
//   rules (a three-character minimum, all words required, only the newest
//   1000 matches ranked). OpenSearch's word matching (without prefix
//   expansion) is checked in postgres_opensearch_relevance.
search_suite_tests! {
    Backend::OpenSearch;
    #[ignore = "requires Postgres and OpenSearch"]
    fn search_finds_event_in_same_community,
    fn search_does_not_return_other_community_events,
    fn authors_filter_restricts_results,
    fn author_kind_filter_keeps_people_or_agents,
    fn channel_scope_restricts_results,
    fn channel_scope_of_thousands_of_channels,
    fn empty_query_returns_empty_result_no_roundtrip,
    fn since_until_filters,
    fn pagination_works,
    fn newest_sort_pages_by_time_then_id_within_scope,
    fn channel_less_only_excludes_per_channel_events,
    fn nul_bytes_in_query_are_sanitized,
    fn enormous_page_number_is_clamped,
    fn very_long_query_is_bounded_before_pg_parse,
    fn excluded_kinds_are_storage_level_unsearchable,
    fn author_only_kinds_are_storage_level_unsearchable,
    fn p_gated_persistent_kinds_have_storage_null_tsvector,
    fn deleted_events_are_excluded,
    fn prefix_mode_handles_tsquery_boundary_punctuation,
    fn prefix_mode_preserves_storage_level_privacy_exclusions,
}

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::event::ThreadMetadataParams;
use buzz_db::search_outbox::SearchDocument;
use buzz_db::user_deletion::content_batches::ContentBatchOptions;
use buzz_db::user_deletion::ExecutionMode;
use buzz_db::{search_outbox, Db, DbConfig, Scope, SearchIndexerPool};
use buzz_search::generations::{self, Retired};
use buzz_search::indexer::{
    Indexer, IndexerError, IndexerFlags, IndexerFlagsGetter, INDEXER_ENABLED_GAUGE, WORKERS_GAUGE,
};
use buzz_search::opensearch::{
    OpenSearchConfig, SearchIndex, MAPPING_VERSION, PRE_GENERATIONS_MAPPING_VERSION,
};
use buzz_search::SearchService;
use nostr::{Event, Keys};
use opensearch::indices::{IndicesCreateParts, IndicesExistsParts};
use opensearch::GetParts;
use uuid::Uuid;

use buzz_search::BackendSetting;
use opensearch_support::{
    active_index, channel, channel_message, delete, document_of, find, fixed_backend,
    generation_states, message, message_at, next_version, opensearch_url, raw_client, search,
    signed_at, sync_db, sync_index, unsynced_db, wait_until_backfilled, wait_until_found, Bulk,
    Create, Proxy,
};

fn test_database_url() -> String {
    std::env::var("BUZZ_TEST_DATABASE_URL").unwrap_or_else(|_| search_suite::TEST_DB_URL.into())
}

/// The indexer's own pool, as the relay connects it.
fn indexer_pool() -> SearchIndexerPool {
    SearchIndexerPool::connect(
        &DbConfig {
            database_url: test_database_url(),
            ..DbConfig::default()
        },
        1,
    )
    .expect("indexer pool")
}

/// Wait until the indexer has drained the outbox, then make its writes
/// visible to search.
async fn wait_until_indexed(db: &Db, index: &SearchIndex) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while search_outbox::depth(db.pool()).await.expect("outbox depth") > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the indexer drains the outbox");
    index.refresh().await.expect("refresh");
}

/// On a fresh deployment the lease-holding indexer creates the first
/// generation at the newest mapping version, and an admitted message becomes
/// searchable once it catches up; a rolled-back one never does. The stored
/// document keeps the message text, and a search hit never returns it.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn admitted_messages_become_searchable() {
    let db = sync_db().await;
    let proxy = Proxy::start().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = proxy.index(&prefix);
    let community = search_suite::mk_community(db.pool(), "sync.example").await;
    let keys = Keys::generate();
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );

    let kept = message(&keys, "syncword kept");
    db.insert_event(Scope::Home(community), &kept)
        .await
        .expect("insert");
    let mut tx = db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(community))
        .await
        .expect("begin");
    buzz_db::event::insert_event_in_transaction(
        &mut tx,
        &message(&keys, "syncword rolled back"),
        None,
    )
    .await
    .expect("insert");
    tx.rollback().await.expect("rollback");

    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
    .with_index_registry(db.search_index_store());
    wait_until_found(&db, &index, &service, community, "syncword", 1).await;
    assert_eq!(
        find(&service, community, "syncword").await,
        vec![*kept.id.as_bytes()]
    );
    let generation = buzz_db::search_index::active(db.pool())
        .await
        .expect("read generations")
        .expect("the indexer recorded the first generation");
    assert_eq!(generation.mapping_version, MAPPING_VERSION as i32);
    assert!(generation
        .index_name
        .starts_with(&format!("{prefix}messages-v{MAPPING_VERSION}-g1-")));

    let hit = &proxy.last_search().await.expect("a search response")["hits"]["hits"][0];
    assert_eq!(hit["_source"]["event_id"], kept.id.to_hex(), "{hit}");
    assert!(
        hit["_source"].get("content").is_none(),
        "a hit never returns message text: {hit}"
    );
    let document: serde_json::Value = raw_client()
        .get(GetParts::IndexId(
            &generation.index_name,
            &format!("{}:{}", community.as_uuid(), kept.id.to_hex()),
        ))
        .send()
        .await
        .expect("get document")
        .json()
        .await
        .expect("document body");
    assert_eq!(document["found"], true);
    assert_eq!(document["_source"]["kind"], 9);
    assert_eq!(
        document["_source"]["content"], "syncword kept",
        "the stored document keeps the message text: {document}"
    );

    indexer.abort();
    index.at(&generation).delete().await.expect("delete index");
}

/// Stopping the instance holding the indexer lease lets another take over,
/// and rows queued meanwhile are indexed.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_indexer_lease_hands_over() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "lease.example").await;
    let keys = Keys::generate();
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );

    // Both are signed now, a second apart, so the newest-first order the
    // assertion expects does not depend on how long the handover takes.
    let before = message_at(&keys, "leaseword before", -1);
    let after = message_at(&keys, "leaseword after", 0);

    let (first_pool, second_pool) = (indexer_pool(), indexer_pool());
    let first = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_pool(&first_pool)
            .run(),
    );
    db.insert_event(Scope::Home(community), &before)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;

    // The first instance holds the lease, so the second only waits. It
    // tries for the lease on the serving pool within the first poll
    // interval, and never connects to its own pool. `Indexer::run` waits a
    // random part of its private `POLL_INTERVAL` (5 s) before the first
    // attempt and exposes no sign of a failed one, so the 6 s sleep is what
    // makes the follower assertion non-vacuous: keep it above that interval.
    let second = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_pool(&second_pool)
            .run(),
    );
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(second_pool.pool_stats().size, 0, "a follower used its pool");
    assert!(first_pool.pool_stats().size > 0, "the leader used its pool");
    first.abort();
    let _ = first.await;
    db.insert_event(Scope::Home(community), &after)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;
    assert!(
        second_pool.pool_stats().size > 0,
        "the new leader used its pool"
    );
    assert_eq!(
        find(&service, community, "leaseword").await,
        vec![*after.id.as_bytes(), *before.id.as_bytes()]
    );

    second.abort();
    index.delete().await.expect("delete index");
}

/// End the session that holds the indexer lease: a session advisory lock on
/// one bigint key, which pg_locks shows as its high and low halves.
async fn end_lease_session(db: &Db) {
    let ended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ( \
             SELECT pg_terminate_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
               AND classid = $1::bigint::oid AND objid = $2::bigint::oid \
         ) ended",
    )
    .bind(0x4255_5A5A_i64)
    .bind(0x5345_4152_i64)
    .fetch_one(db.pool())
    .await
    .expect("end the lease session");
    assert_eq!(ended, 1);
}

/// A relay that loses the indexer lease stops exporting the queue gauges it
/// sampled while it held it, so a `max` across relays never reads a stale
/// lag from a former lease holder, even from a sample whose read was still
/// running when the lease was lost.
/// Mutation: drop the lease term check after the read in
/// `QueueGauges::sample` → RED (the late sample republishes the queue);
/// drop `stand_down` from the indexer → RED (the gauges never reset).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn losing_the_indexer_lease_zeroes_the_queue_gauges() {
    use buzz_search::outbox_metrics::{INDEX_LAG_GAUGE, OUTBOX_DEPTH_GAUGE};

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    // Paused, so the queued rows stay queued.
    let indexer = Indexer::new(db.clone(), index.clone())
        .with_new_index_settle(Duration::ZERO)
        .with_flags(Arc::new(|| {
            Some(IndexerFlags {
                indexing: false,
                backfill: false,
                workers: 1,
            })
        }));
    let gauges = indexer.queue_gauges();
    let leading = indexer.leading();
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(30), async {
        while !leading.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the indexer takes the lease");

    let community = Uuid::new_v4();
    for n in 0..7u8 {
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at, created_at) \
             VALUES ($1, $2, now(), now() - interval '60 seconds')",
        )
        .bind(community)
        .bind([n; 32].as_slice())
        .execute(db.pool())
        .await
        .expect("queue a change");
    }
    gauges
        .sample(&db.search_outbox_store())
        .await
        .expect("sample")
        .expect("the lease holder publishes");
    assert!(series(&scrape, OUTBOX_DEPTH_GAUGE) >= 7);
    assert!(series(&scrape, INDEX_LAG_GAUGE) >= 60);

    // A second sample starts while this relay leads, then waits for a
    // connection, so its read is still running when the lease is lost.
    let busy = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&test_database_url())
        .await
        .expect("one-connection pool");
    let held = busy.acquire().await.expect("hold the only connection");
    let busy_outbox = Db::from_pool(busy.clone()).search_outbox_store();
    let late = gauges.sample(&busy_outbox);
    tokio::pin!(late);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut late)
            .await
            .is_err(),
        "the sample waits for the held connection"
    );

    end_lease_session(&db).await;
    wait_for_gauge(&scrape, OUTBOX_DEPTH_GAUGE, 0).await;
    wait_for_gauge(&scrape, INDEX_LAG_GAUGE, 0).await;

    // The late sample finishes after the reset and publishes nothing.
    drop(held);
    let published = late.await.expect("late sample");
    assert!(
        published.is_none(),
        "a sample read across a lost lease is dropped"
    );
    assert_eq!(series(&scrape, OUTBOX_DEPTH_GAUGE), 0);
    assert_eq!(series(&scrape, INDEX_LAG_GAUGE), 0);

    task.abort();
    let _ = task.await;
    busy.close().await;
    sqlx::query("DELETE FROM search_outbox WHERE community_id = $1")
        .bind(community)
        .execute(db.pool())
        .await
        .expect("clear the queued rows");
    index.delete().await.expect("delete index");
}

/// Only the lease holder runs the lease task, also while indexing is paused,
/// and it stops with the lease: a relay that takes the lease again runs one,
/// not two.
/// Mutation: drop `RunningTask`'s abort → RED (one runs after the indexer
/// stops).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_lease_task_runs_on_the_lease_holder_only() {
    /// Counts one more running task until it is dropped.
    struct Running(Arc<AtomicUsize>);
    impl Drop for Running {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let (started, running) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let relay = || {
        let (started, running) = (Arc::clone(&started), Arc::clone(&running));
        let indexer = Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_flags(Arc::new(|| {
                Some(IndexerFlags {
                    indexing: false,
                    backfill: false,
                    workers: 1,
                })
            }))
            .with_lease_task(Arc::new(move || {
                started.fetch_add(1, Ordering::SeqCst);
                running.fetch_add(1, Ordering::SeqCst);
                let running = Running(Arc::clone(&running));
                Box::pin(async move {
                    let _running = running;
                    std::future::pending::<()>().await
                })
            }));
        tokio::spawn(indexer.run())
    };
    let count = |of: &Arc<AtomicUsize>| of.load(Ordering::SeqCst);
    // The relays look at the lease every few seconds, each on its own clock:
    // the new holder can start its task before the old one stops its own.
    let settles = |expected: (usize, usize)| {
        let (started, running) = (&started, &running);
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while (count(started), count(running)) != expected {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("never {expected:?} started and running"))
        }
    };
    let relays = [relay(), relay()];
    settles((1, 1)).await;
    // Longer than the random wait before a relay first tries for the lease.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!((count(&started), count(&running)), (1, 1));

    end_lease_session(&db).await;
    settles((2, 1)).await;

    for relay in relays {
        relay.abort();
        let _ = relay.await;
    }
    settles((2, 0)).await;
    index.delete().await.expect("delete index");
}

/// The lease holder keeps indexing while every serving writer connection is
/// checked out: it runs its queries on its own pool, and the connection that
/// won the lease left the serving pool. Two messages, one after the other,
/// so a query at the end of a pass that waited on the serving pool would
/// hold up the next one.
/// Mutation: drop `with_pool`, so the indexer queries the serving pool → RED
/// (the outbox never drains).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_lease_holder_indexes_while_the_serving_pool_is_full() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "indexer-pool.example").await;
    let keys = Keys::generate();
    let serving = Db::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(60))
            .connect(&test_database_url())
            .await
            .expect("serving pool"),
    );
    let pool = indexer_pool();
    let indexer = Indexer::new(serving.clone(), index.clone())
        .with_new_index_settle(Duration::ZERO)
        .with_pool(&pool);
    let leading = indexer.leading();
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(30), async {
        while !leading.load(std::sync::atomic::Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the indexer takes the lease");

    let _held = serving
        .pool()
        .acquire()
        .await
        .expect("hold the serving pool");
    for content in ["poolword first", "poolword second"] {
        db.insert_event(Scope::Home(community), &message(&keys, content))
            .await
            .expect("insert");
        wait_until_indexed(&db, &index).await;
    }

    task.abort();
    index.delete().await.expect("delete index");
}

/// The relay's indexer flags, changeable while the indexer runs, like a
/// LaunchDarkly flag. Until `ready` they read as nothing, as LaunchDarkly
/// does before its first data arrives; with `panics`, every read panics.
struct LiveIndexerFlags {
    ready: AtomicBool,
    panics: AtomicBool,
    indexing: AtomicBool,
    backfill: AtomicBool,
    workers: AtomicI64,
}

impl LiveIndexerFlags {
    /// Every flag at its default.
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(true),
            panics: AtomicBool::new(false),
            indexing: AtomicBool::new(true),
            backfill: AtomicBool::new(true),
            workers: AtomicI64::new(0),
        })
    }
}

impl LiveIndexerFlags {
    /// A reader over these flags, for `Indexer::with_flags`.
    fn getter(self: &Arc<Self>) -> IndexerFlagsGetter {
        let flags = Arc::clone(self);
        Arc::new(move || {
            assert!(!flags.panics.load(Ordering::SeqCst), "injected flag panic");
            flags.ready.load(Ordering::SeqCst).then(|| IndexerFlags {
                indexing: flags.indexing.load(Ordering::SeqCst),
                backfill: flags.backfill.load(Ordering::SeqCst),
                workers: flags.workers.load(Ordering::SeqCst),
            })
        })
    }
}

async fn wait_until_leading(leading: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !leading.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the indexer takes the lease");
}

/// Insert a message, wait longer than a poll interval (an indexing lease
/// holder would drain it), and check the lease holder is paused: it kept the
/// lease, recorded no index, and `depth` rows wait in the queue.
async fn assert_stays_paused(
    db: &Db,
    community: CommunityId,
    leading: &AtomicBool,
    depth: i64,
    why: &str,
) -> Event {
    let queued = message(&Keys::generate(), "pauseword queued");
    db.insert_event(Scope::Home(community), &queued)
        .await
        .expect("insert");
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        search_outbox::depth(db.pool()).await.expect("depth"),
        depth,
        "{why}: the paused indexer indexed"
    );
    assert!(leading.load(Ordering::Relaxed), "{why}: the lease was kept");
    assert!(
        buzz_db::search_index::active(db.pool())
            .await
            .expect("read generations")
            .is_none(),
        "{why}: the paused indexer recorded an index"
    );
    queued
}

/// While `buzz.relay.search.indexer-enabled` is off, the lease holder keeps
/// the lease but neither records an index nor indexes: new rows stay queued.
/// That holds from a cold start, while the flag provider has not delivered
/// the `false` (it answers the default `true` meanwhile), and through a
/// provider panic after a paused pass. Turning the flag back on indexes the
/// rows, with no restart.
/// Mutations: ignore `settings.indexing` in `run` → RED (the row is indexed
/// while paused); drop the `initialized` check in `Indexer::pass_settings` →
/// RED (indexed before the provider initializes); return the defaults on a
/// panic → RED (indexed during the panic).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_paused_indexer_keeps_the_lease_and_the_queue() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "paused.example").await;
    let flags = LiveIndexerFlags::new();
    flags.ready.store(false, Ordering::SeqCst);
    flags.indexing.store(false, Ordering::SeqCst);
    let indexer = Indexer::new(db.clone(), index.clone())
        .with_new_index_settle(Duration::ZERO)
        .with_flags(flags.getter());
    let leading = indexer.leading();
    let task = tokio::spawn(indexer.run());
    wait_until_leading(&leading).await;

    let mut queued = vec![assert_stays_paused(&db, community, &leading, 1, "uninitialized").await];
    flags.ready.store(true, Ordering::SeqCst);
    queued.push(assert_stays_paused(&db, community, &leading, 2, "initialized off").await);
    // Were the panic to fall back to the defaults, it would index.
    flags.panics.store(true, Ordering::SeqCst);
    queued.push(assert_stays_paused(&db, community, &leading, 3, "panicking").await);

    flags.panics.store(false, Ordering::SeqCst);
    flags.indexing.store(true, Ordering::SeqCst);
    wait_until_indexed(&db, &index).await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let mut found = find(&service, community, "pauseword").await;
    found.sort_unstable();
    let mut expected: Vec<_> = queued.iter().map(|event| *event.id.as_bytes()).collect();
    expected.sort_unstable();
    assert_eq!(found, expected);

    task.abort();
    index.delete().await.expect("delete index");
}

/// While `buzz.relay.search.backfill-enabled` is off, stored messages are not
/// queued, and the backfill is not reported complete, but a new message is
/// indexed. Turning the flag back on backfills them, with no restart.
/// Mutation: backfill in `pass` whatever the flag says → RED (the stored
/// messages are found while paused).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_paused_backfill_still_indexes_new_messages() {
    let db = unsynced_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "backfill-paused.example").await;
    let keys = Keys::generate();
    for n in 0..3 {
        db.insert_event(
            Scope::Home(community),
            &message_at(&keys, &format!("histword {n}"), -10 - n),
        )
        .await
        .expect("insert");
    }
    db.enable_search_outbox().await.expect("enable outbox");
    let flags = LiveIndexerFlags::new();
    flags.backfill.store(false, Ordering::SeqCst);
    let indexer = Indexer::new(db.clone(), index.clone())
        .with_new_index_settle(Duration::ZERO)
        .with_flags(flags.getter());
    let leading = indexer.leading();
    let task = tokio::spawn(indexer.run());
    wait_until_leading(&leading).await;

    // A pass backfills before it drains, so once this row is indexed a
    // backfill would have queued the stored messages too.
    let live = message(&keys, "histword live");
    db.insert_event(Scope::Home(community), &live)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
    .with_index_registry(db.search_index_store());
    assert_eq!(
        find(&service, community, "histword").await,
        vec![*live.id.as_bytes()]
    );
    let remaining = buzz_db::search_backfill::remaining(db.pool(), active_generation(&db).await)
        .await
        .expect("remaining");
    assert_eq!(remaining, 1, "a paused backfill reads as incomplete");

    flags.backfill.store(true, Ordering::SeqCst);
    wait_until_found(&db, &index, &service, community, "histword", 4).await;
    let remaining = buzz_db::search_backfill::remaining(db.pool(), active_generation(&db).await)
        .await
        .expect("remaining");
    assert_eq!(remaining, 0);

    task.abort();
    index.delete().await.expect("delete index");
}

/// `buzz.relay.search.indexer-workers` lowers the drain workers below the
/// startup count, and `0` restores it; the gauge reports the count in
/// effect. With one worker in effect, nothing else is indexed while the
/// cluster holds one bulk request, though four communities have rows queued.
/// Mutation: drain with the startup count instead of the flag's → RED (other
/// workers index while the request is held).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_workers_flag_lowers_the_drain_workers() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let workers_gauge = || {
        scrape.render().lines().find_map(|line| {
            line.strip_prefix(&format!("{WORKERS_GAUGE} "))
                .map(str::to_owned)
        })
    };

    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let keys = Keys::generate();
    for n in 0..4 {
        let community =
            search_suite::mk_community(db.pool(), &format!("workers-{n}.example")).await;
        for m in 0..3 {
            db.insert_event(
                Scope::Home(community),
                &message(&keys, &format!("workerword {n} {m}")),
            )
            .await
            .expect("insert");
        }
    }
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    proxy
        .set(Bulk::Hold {
            arrived,
            release: released,
        })
        .await;
    let flags = LiveIndexerFlags::new();
    flags.workers.store(1, Ordering::SeqCst);
    let task = tokio::spawn(
        Indexer::new(db.clone(), proxy.index(&prefix))
            .with_workers(4)
            .with_batch_size(1)
            .with_new_index_settle(Duration::ZERO)
            .with_flags(flags.getter())
            .run(),
    );
    tokio::time::timeout(Duration::from_secs(30), held)
        .await
        .expect("a bulk request arrives")
        .expect("arrived signal");
    let queued = search_outbox::depth(db.pool()).await.expect("depth");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        search_outbox::depth(db.pool()).await.expect("depth"),
        queued,
        "another worker indexed while the only one in effect was held"
    );
    assert_eq!(workers_gauge().as_deref(), Some("1"));
    release.send(()).expect("release the held request");
    wait_until_indexed(&db, &index).await;

    flags.workers.store(0, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(30), async {
        while workers_gauge().as_deref() != Some("4") {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("0 restores the startup count");

    task.abort();
    index.delete().await.expect("delete index");
}

/// Admission never calls OpenSearch: with it unreachable, messages are
/// stored and their rows stay queued until indexing succeeds.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn admission_queues_while_opensearch_is_unreachable() {
    let db = sync_db().await;
    let community = search_suite::mk_community(db.pool(), "down.example").await;
    let unreachable = SearchIndex::new(&OpenSearchConfig {
        url: "http://127.0.0.1:9".into(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: "unreachable-".into(),
        index_settings: Default::default(),
    })
    .expect("client");
    db.insert_event(
        Scope::Home(community),
        &message(&Keys::generate(), "downword"),
    )
    .await
    .expect("a message is stored while OpenSearch is down");

    Indexer::new(db.clone(), unreachable)
        .drain()
        .await
        .expect_err("indexing fails while OpenSearch is down");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 1);

    let (index, _) = sync_index().await;
    Indexer::new(db.clone(), index.clone())
        .drain()
        .await
        .expect("indexing succeeds once OpenSearch is back");
    index.refresh().await.expect("refresh");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert_eq!(find(&service, community, "downword").await.len(), 1);
    index.delete().await.expect("delete index");
}

/// A bulk item the cluster rejects for good is parked: the other items of
/// the same request and newer rows of the same community are indexed without
/// delay, parked rows do not count toward the backfill threshold, and the
/// pass does not fail.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_rejected_bulk_item_is_parked_without_blocking_its_community() {
    let db = sync_db().await;
    // An index whose `content` is a keyword: a term longer than 32766 bytes
    // is rejected per document with HTTP 400.
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&format!(
            "{prefix}messages-v{PRE_GENERATIONS_MAPPING_VERSION}"
        )))
        .body(serde_json::json!({
            "mappings": { "properties": { "content": { "type": "keyword" } } },
            "aliases": { format!("{prefix}messages"): {} }
        }))
        .send()
        .await
        .expect("create index");
    assert!(response.status_code().is_success());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    })
    .expect("client");

    let poisoned = search_suite::mk_community(db.pool(), "poisoned.example").await;
    let healthy = search_suite::mk_community(db.pool(), "healthy.example").await;
    let keys = Keys::generate();
    let oversized = message_at(&keys, &"x".repeat(40_000), -20);
    let neighbour = message_at(&keys, "fine neighbour", -10);
    let elsewhere = message_at(&keys, "fine elsewhere", -5);
    for (community, event) in [
        (poisoned, &oversized),
        (poisoned, &neighbour),
        (healthy, &elsewhere),
    ] {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }

    // Batch size 1 proves the parked row is not re-claimed ahead of `neighbour`.
    let report = Indexer::new(db.clone(), index.clone())
        .with_batch_size(1)
        .drain()
        .await
        .expect("a rejected item does not fail the pass");
    assert_eq!((report.written, report.failed, report.parked), (2, 0, 1));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        1
    );
    assert_eq!(queued_events(&db).await, vec![*oversized.id.as_bytes()]);
    // Parked rows do not count toward the backfill threshold.
    assert!(
        buzz_db::search_backfill::outbox_below(db.pool(), 1)
            .await
            .expect("outbox_below"),
        "a parked row must not pause backfill"
    );
    let counts: std::collections::HashMap<_, _> = search_outbox::parked_counts(db.pool())
        .await
        .expect("parked counts")
        .into_iter()
        .collect();
    assert_eq!(counts.get(&poisoned), Some(&1));
    assert_eq!(counts.get(&healthy), None);
    for (community, event, found) in [
        (poisoned, &oversized, false),
        (poisoned, &neighbour, true),
        (healthy, &elsewhere, true),
    ] {
        assert_eq!(
            indexed(&prefix, community, event).await,
            found,
            "{}",
            event.content
        );
    }
    index.delete().await.expect("delete index");
}

/// Writes go through the alias and never create an index themselves, so a
/// deleted index cannot come back with a dynamic mapping; `ensure` restores
/// it with its alias.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn writes_never_create_an_index() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    index.delete().await.expect("delete index");
    let community = search_suite::mk_community(db.pool(), "gone.example").await;
    db.insert_event(
        Scope::Home(community),
        &message(&Keys::generate(), "orphan"),
    )
    .await
    .expect("insert");

    let indexer = Indexer::new(db.clone(), index.clone());
    indexer
        .drain()
        .await
        .expect_err("a write without the index fails");
    let exists = raw_client()
        .indices()
        .exists(IndicesExistsParts::Index(&[&format!(
            "{prefix}messages-v{PRE_GENERATIONS_MAPPING_VERSION}"
        )]))
        .send()
        .await
        .expect("exists");
    assert_eq!(exists.status_code().as_u16(), 404, "no index was created");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 1);

    index.ensure().await.expect("recreate index");
    indexer.drain().await.expect("indexing resumes");
    index.refresh().await.expect("refresh");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert_eq!(find(&service, community, "orphan").await.len(), 1);
    index.delete().await.expect("delete index");
}

/// A deleted message no longer matches once the indexer catches up.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_deleted_message_no_longer_matches() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "delete.example").await;
    let keys = Keys::generate();
    let channel = channel(&db, community, &keys).await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );

    let doomed = channel_message(&keys, channel, 9, "deleteword doomed", &[], 0);
    let kept = channel_message(&keys, channel, 9, "deleteword kept", &[], 0);
    for event in [&doomed, &kept] {
        db.insert_event(Scope::Channel(community, channel), event)
            .await
            .expect("insert");
    }
    wait_until_indexed(&db, &index).await;
    assert_eq!(find(&service, community, "deleteword").await.len(), 2);

    delete(&db, community, &keys, channel, &doomed).await;
    wait_until_indexed(&db, &index).await;
    assert_eq!(
        find(&service, community, "deleteword").await,
        vec![*kept.id.as_bytes()]
    );

    indexer.abort();
    index.delete().await.expect("delete index");
}

/// An edited message matches its new text and not its old text; deleting
/// the edit brings the old text back.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_edited_message_matches_its_current_text() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "edit.example").await;
    let keys = Keys::generate();
    let channel = channel(&db, community, &keys).await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );

    let original = channel_message(&keys, channel, 9, "oldword typo", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &original)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;
    assert_eq!(
        find(&service, community, "oldword").await,
        vec![*original.id.as_bytes()]
    );

    let target = original.id.to_hex();
    let first = channel_message(&keys, channel, 40003, "midword", &[&["e", &target]], 1);
    let latest = channel_message(
        &keys,
        channel,
        40003,
        "newword fixed",
        &[&["e", &target]],
        2,
    );
    for edit in [&latest, &first] {
        db.insert_event(Scope::Channel(community, channel), edit)
            .await
            .expect("insert edit");
    }
    wait_until_indexed(&db, &index).await;
    assert!(find(&service, community, "oldword").await.is_empty());
    assert!(find(&service, community, "midword").await.is_empty());
    assert_eq!(
        find(&service, community, "newword").await,
        vec![*original.id.as_bytes()]
    );

    delete(&db, community, &keys, channel, &latest).await;
    delete(&db, community, &keys, channel, &first).await;
    wait_until_indexed(&db, &index).await;
    assert!(find(&service, community, "newword").await.is_empty());
    assert_eq!(
        find(&service, community, "oldword").await,
        vec![*original.id.as_bytes()]
    );

    indexer.abort();
    index.delete().await.expect("delete index");
}

/// Account deletion scrubs a message another person replied to and erases
/// the rest; neither matches its text afterwards, and the reply still does.
/// It runs as `buzz-admin user-deletions` does, without the outbox enabled:
/// the messages reach the index through the backfill.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn scrubbed_and_erased_messages_no_longer_match() {
    let db = unsynced_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "scrub.example").await;
    let leaving = Keys::generate();
    let staying = Keys::generate();
    let channel = channel(&db, community, &leaving).await;
    db.ensure_user(Scope::Home(community), staying.public_key().as_bytes())
        .await
        .expect("ensure user");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let indexer = Indexer::new(db.clone(), index.clone());

    let root = channel_message(&leaving, channel, 9, "scrubword referenced", &[], -2);
    let erased = channel_message(&leaving, channel, 9, "scrubword alone", &[], -1);
    for event in [&root, &erased] {
        db.insert_event(Scope::Channel(community, channel), event)
            .await
            .expect("insert");
    }
    let root_hex = root.id.to_hex();
    let reply = channel_message(
        &staying,
        channel,
        9,
        "replyword",
        &[
            &["e", &root_hex, "", "root"],
            &["e", &root_hex, "", "reply"],
        ],
        0,
    );
    db.insert_event_with_thread_metadata(
        Scope::Channel(community, channel),
        &reply,
        Some(ThreadMetadataParams {
            event_id: reply.id.as_bytes(),
            event_created_at: signed_at(&reply),
            channel_id: channel,
            parent_event_id: Some(root.id.as_bytes()),
            parent_event_created_at: Some(signed_at(&root)),
            root_event_id: Some(root.id.as_bytes()),
            root_event_created_at: Some(signed_at(&root)),
            depth: 1,
            broadcast: false,
        }),
    )
    .await
    .expect("insert reply");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    indexer.backfill().await.expect("backfill");
    drain(&indexer, &index).await;
    assert_eq!(find(&service, community, "scrubword").await.len(), 2);

    let summary = db
        .user_deletion_store()
        .run_message_batches(
            &ContentBatchOptions {
                community: *community.as_uuid(),
                pubkey: leaving.public_key().to_hex(),
                relay_pubkey: None,
                batch_size: 100,
                max_items: 1000,
            },
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("delete the account's messages");
    assert_eq!(
        summary.scrubbed_events, 1,
        "the replied-to root is scrubbed"
    );
    drain(&indexer, &index).await;
    assert!(find(&service, community, "scrubword").await.is_empty());
    assert_eq!(
        find(&service, community, "replyword").await,
        vec![*reply.id.as_bytes()]
    );

    index.delete().await.expect("delete index");
}

/// Keys queued in the outbox, newest event first.
async fn queued_events(db: &Db) -> Vec<[u8; 32]> {
    sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT event_id FROM search_outbox ORDER BY event_created_at DESC, event_id DESC",
    )
    .fetch_all(db.pool())
    .await
    .expect("queued rows")
    .into_iter()
    .map(|id| id.try_into().expect("32-byte id"))
    .collect()
}

/// Index what is queued and make it visible to search.
async fn drain(indexer: &Indexer, index: &SearchIndex) {
    indexer.drain().await.expect("drain");
    index.refresh().await.expect("refresh");
}

/// Messages stored before OpenSearch was configured are backfilled newest
/// first, one bounded batch at a time. A restart resumes below the last
/// batch instead of starting over, live messages are indexed while the
/// backfill runs, and backfilling again creates no duplicate documents.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn stored_messages_are_backfilled_newest_first_and_resume() {
    let db = unsynced_db().await;
    let (index, prefix) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "backfill.example").await;
    // Another community, with nothing to backfill, takes its turns too.
    search_suite::mk_community(db.pool(), "bystander.example").await;
    let keys = Keys::generate();
    // Oldest first: stored[4] is the newest.
    let stored: Vec<Event> = (0..5)
        .map(|n| message_at(&keys, &format!("oldword {n}"), n - 10))
        .collect();
    for event in &stored {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }
    let id = |event: &Event| *event.id.as_bytes();
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);

    db.enable_search_outbox().await.expect("enable outbox");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    // Two keys per batch, and no more queued than one batch at a time.
    let indexer = || {
        Indexer::new(db.clone(), index.clone())
            .with_batch_size(2)
            .with_backfill_bound(2)
    };

    // The first batch is the two newest messages.
    let first = indexer();
    assert_eq!(first.backfill().await.expect("backfill"), 2);
    assert_eq!(
        queued_events(&db).await,
        vec![id(&stored[4]), id(&stored[3])]
    );
    assert_eq!(
        first.backfill().await.expect("backfill"),
        0,
        "nothing more is queued while the outbox is at its bound"
    );
    drain(&first, &index).await;
    assert_eq!(
        find(&service, community, "oldword").await,
        vec![id(&stored[4]), id(&stored[3])]
    );

    // Stop here. A new indexer, as after a restart, continues below the
    // first batch.
    drop(first);
    let restarted = indexer();
    assert_eq!(restarted.backfill().await.expect("backfill"), 2);
    assert_eq!(
        queued_events(&db).await,
        vec![id(&stored[2]), id(&stored[1])]
    );

    // A live message admitted mid-backfill is indexed by the next drain.
    let live = message(&keys, "oldword live");
    db.insert_event(Scope::Home(community), &live)
        .await
        .expect("insert live");
    drain(&restarted, &index).await;
    let completed: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT completed_at FROM search_backfill WHERE community_id = $1")
            .bind(community.as_uuid())
            .fetch_one(db.pool())
            .await
            .expect("marker");
    assert!(completed.is_none(), "the backfill is still running");
    let remaining = buzz_db::search_backfill::remaining(db.pool(), active_generation(&db).await)
        .await
        .expect("remaining");
    assert_eq!(remaining, 1);
    assert_eq!(
        find(&service, community, "oldword").await,
        vec![
            id(&live),
            id(&stored[4]),
            id(&stored[3]),
            id(&stored[2]),
            id(&stored[1])
        ]
    );

    // The last batch is short, which completes the community.
    assert_eq!(restarted.backfill().await.expect("backfill"), 1);
    drain(&restarted, &index).await;
    assert_eq!(restarted.backfill().await.expect("backfill"), 0);
    let remaining = buzz_db::search_backfill::remaining(db.pool(), active_generation(&db).await)
        .await
        .expect("remaining");
    assert_eq!(remaining, 0);
    let everything = vec![
        id(&live),
        id(&stored[4]),
        id(&stored[3]),
        id(&stored[2]),
        id(&stored[1]),
        id(&stored[0]),
    ];
    assert_eq!(find(&service, community, "oldword").await, everything);

    // Backfill everything again: the documents are rewritten, not doubled.
    sqlx::query("DELETE FROM search_backfill")
        .execute(db.pool())
        .await
        .expect("restart backfill");
    while restarted.backfill().await.expect("backfill") > 0 {
        drain(&restarted, &index).await;
    }
    drain(&restarted, &index).await;
    assert_eq!(find(&service, community, "oldword").await, everything);
    let count: serde_json::Value = raw_client()
        .count(opensearch::CountParts::Index(&[&format!(
            "{prefix}messages"
        )]))
        .send()
        .await
        .expect("count")
        .json()
        .await
        .expect("count body");
    assert_eq!(count["count"], 6, "{count}");
    index.delete().await.expect("delete index");
}

/// The recorded active generation's number.
async fn active_generation(db: &Db) -> i64 {
    buzz_db::search_index::active(db.pool())
        .await
        .expect("read generations")
        .expect("a generation is recorded")
        .generation
}

/// The lease holder starts backfilling on its own once OpenSearch is
/// configured, and again into a new generation an operator records with
/// `replace`, which it creates, also when the relay stopped just before or
/// just after creating it. Searches follow the recorded generation.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn the_indexer_backfills_on_its_own() {
    let db = unsynced_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let community = search_suite::mk_community(db.pool(), "auto.example").await;
    let keys = Keys::generate();
    for n in 0..5 {
        db.insert_event(
            Scope::Home(community),
            &message_at(&keys, &format!("autoword {n}"), -n),
        )
        .await
        .expect("insert");
    }
    db.enable_search_outbox().await.expect("enable outbox");
    let start = || {
        tokio::spawn(
            Indexer::new(db.clone(), proxy.index(&prefix))
                .with_batch_size(2)
                .with_backfill_bound(2)
                .with_new_index_settle(Duration::ZERO)
                .run(),
        )
    };
    let mut indexer = start();
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
    .with_index_registry(db.search_index_store());
    wait_until_found(&db, &index, &service, community, "autoword", 5).await;
    let remaining = buzz_db::search_backfill::remaining(db.pool(), active_generation(&db).await)
        .await
        .expect("remaining");
    assert_eq!(remaining, 0);

    // An operator replaces the adopted index from before generations while
    // the backfill is complete: the indexer creates the new generation,
    // under new names, and backfills it.
    assert_eq!(active_generation(&db).await, 1);
    generations::replace(&db, &index, 1).await.expect("replace");
    wait_until_backfilled(&db, &index, community, 5).await;
    wait_until_found(&db, &index, &service, community, "autoword", 5).await;

    // The relay stops once before its create reaches the cluster, and once
    // right after the cluster created the index. Each time the restarted
    // relay backfills every message into the new index.
    for create in [Create::Refuse, Create::Lose] {
        let (done, stopped) = tokio::sync::oneshot::channel();
        proxy.set_create(create(done)).await;
        generations::replace(&db, &index, active_generation(&db).await)
            .await
            .expect("replace");
        tokio::time::timeout(Duration::from_secs(30), stopped)
            .await
            .expect("the indexer creates the index")
            .expect("create signal");
        indexer.abort();
        let _ = indexer.await;
        indexer = start();
        wait_until_backfilled(&db, &index, community, 5).await;
        wait_until_found(&db, &index, &service, community, "autoword", 5).await;
    }
    assert_eq!(
        generation_states(&db).await,
        vec![
            (1, "retiring".into()),
            (2, "retiring".into()),
            (3, "retiring".into()),
            (4, "active".into())
        ]
    );
    assert!(active_index(&db, &index)
        .await
        .index_name()
        .starts_with(&format!("{prefix}messages-v{MAPPING_VERSION}-g4-")));
    for old in 1..=3 {
        assert_eq!(
            generations::retire(&db, &index, old).await.expect("retire"),
            Retired::Now
        );
    }
    indexer.abort();
    active_index(&db, &index)
        .await
        .delete()
        .await
        .expect("delete index");
}

/// While a backfill runs or is about to, the relay-wide gauge does not
/// report it complete: while a new generation an operator recorded waits to
/// be created and backfilled, and while a community created later is
/// backfilled.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn no_community_reports_a_complete_backfill_while_it_runs_again() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    // A gauge's value in a scrape, if it reports one.
    let gauge = |name: &str| {
        let prefix = format!("{name} ");
        scrape
            .render()
            .lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
    };
    // How many communities a scrape reports with a backfill left, if any.
    let remaining = || gauge("buzz_search_backfill_remaining_communities");
    let cursor = || gauge("buzz_search_backfill_cursor_timestamp");

    let db = unsynced_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let keys = Keys::generate();
    for host in ["first.example", "second.example"] {
        let community = search_suite::mk_community(db.pool(), host).await;
        for n in 0..3 {
            db.insert_event(
                Scope::Home(community),
                &message_at(&keys, &format!("gaugeword {n}"), -n),
            )
            .await
            .expect("insert");
        }
    }
    db.enable_search_outbox().await.expect("enable outbox");
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), proxy.index(&prefix))
            .with_batch_size(2)
            .with_backfill_bound(2)
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );
    // Every backfill completes and is indexed.
    let settled = || async {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !(remaining().as_deref() == Some("0")
                && search_outbox::depth(db.pool()).await.expect("depth") == 0)
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("every backfill completes and is indexed");
    };
    settled().await;

    // Rebuild, refusing the first create: the new generation has no
    // progress, its index is still missing, and nothing is queued yet.
    let (refused, stopped) = tokio::sync::oneshot::channel();
    proxy.set_create(Create::Refuse(refused)).await;
    let replaced = active_generation(&db).await;
    generations::replace(&db, &index, replaced)
        .await
        .expect("replace");
    tokio::time::timeout(Duration::from_secs(30), stopped)
        .await
        .expect("the indexer tries to create the index")
        .expect("refuse signal");
    assert_eq!(remaining().as_deref(), Some("2"));
    settled().await;

    // A community with stored messages not yet queued, as when it was
    // created after the backfills completed, counts while its backfill runs:
    // throttling holds the backfill at its first batch.
    proxy.set(Bulk::Throttle).await;
    let late = search_suite::mk_community(db.pool(), "third.example").await;
    let mut late_events = Vec::new();
    for n in 0..3 {
        let event = message_at(&keys, &format!("gaugeword {n}"), -n);
        db.insert_event(Scope::Home(late), &event)
            .await
            .expect("insert");
        late_events.push(event);
    }
    // Unqueue its writes and forget any backfill a pass already ran, which
    // may have completed while the community was still empty.
    sqlx::query(
        "WITH unqueued AS (DELETE FROM search_outbox WHERE community_id = $1) \
         DELETE FROM search_backfill WHERE community_id = $1",
    )
    .bind(late.as_uuid())
    .execute(db.pool())
    .await
    .expect("unqueue the community's messages");
    tokio::time::timeout(Duration::from_secs(30), async {
        while remaining().as_deref() != Some("1") {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the new community's backfill counts");
    // The first batch queued the two newest messages, so the cursor is the
    // older of them.
    assert_eq!(
        cursor(),
        Some(late_events[1].created_at.as_secs().to_string()),
        "the cursor names the oldest message queued so far"
    );
    proxy.set(Bulk::Pass).await;
    settled().await;
    assert_eq!(
        cursor().as_deref(),
        Some("0"),
        "a completed backfill has no cursor"
    );
    assert!(
        !scrape.render().contains("community="),
        "no series per community"
    );
    generations::retire(&db, &index, replaced)
        .await
        .expect("retire");
    indexer.abort();
    active_index(&db, &index)
        .await
        .delete()
        .await
        .expect("delete index");
}

/// A backfill that runs out of candidates, because each was fenced for
/// deletion between being chosen and admitted, does not report every
/// backfill complete while a later community still has messages to queue.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn backfill_out_of_candidates_still_counts_the_rest() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned backfill records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);

    let db = unsynced_db().await;
    let (index, _) = sync_index().await;
    let keys = Keys::generate();
    for n in 0..9 {
        let community = search_suite::mk_community(db.pool(), &format!("c{n}.example")).await;
        db.insert_event(Scope::Home(community), &message(&keys, "pending"))
            .await
            .expect("insert");
    }
    // The communities in the order the backfill chooses them.
    let order: Vec<Uuid> = sqlx::query_scalar(
        "SELECT c.id FROM communities c LEFT JOIN search_backfill b ON b.community_id = c.id \
         WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL AND b.completed_at IS NULL \
         ORDER BY b.updated_at NULLS FIRST, c.id",
    )
    .fetch_all(db.pool())
    .await
    .expect("candidates");
    assert_eq!(order.len(), 9, "only this test's communities are pending");
    let key = |id: Uuid| buzz_db::deletion::community_deletion_lock_key(CommunityId::from_uuid(id));
    // Hold a community's deletion lock, as a deletion fencing it does.
    let hold = |id: Uuid| {
        let pool = db.pool().clone();
        let key = key(id);
        async move {
            let mut tx = pool.begin().await.expect("begin");
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(key)
                .execute(&mut *tx)
                .await
                .expect("deletion lock");
            tx
        }
    };
    let waiting_on = |id: Uuid| {
        let pool = db.pool().clone();
        let key = key(id);
        async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                     AND NOT granted \
                     AND (classid::bigint << 32 | objid::bigint) = hashtextextended($1, 0))",
                )
                .bind(&key)
                .fetch_one(&pool)
                .await
                .expect("lock waiters")
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the backfill waits to admit the community");
        }
    };

    let mut held = hold(order[0]).await;
    let indexer = Indexer::new(db.clone(), index.clone());
    let backfill = tokio::spawn(async move { indexer.backfill().await });
    // Fence each of the first eight just after the backfill chose it.
    for n in 0..8 {
        waiting_on(order[n]).await;
        sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
            .bind(order[n])
            .execute(&mut *held)
            .await
            .expect("fence");
        let next = hold(order[n + 1]).await;
        held.commit().await.expect("commit fence");
        held = next;
    }
    held.rollback().await.expect("release the ninth");
    assert_eq!(backfill.await.expect("join").expect("backfill"), 0);
    let remaining = scrape.render().lines().find_map(|line| {
        line.strip_prefix("buzz_search_backfill_remaining_communities ")
            .map(str::to_owned)
    });
    assert_eq!(
        remaining.as_deref(),
        Some("1"),
        "the ninth still has messages"
    );
    index.delete().await.expect("delete index");
}

/// Whether the index holds `event`'s document.
async fn indexed(prefix: &str, community: CommunityId, event: &Event) -> bool {
    let response = raw_client()
        .get(GetParts::IndexId(
            &format!("{prefix}messages"),
            &format!("{}:{}", community.as_uuid(), event.id.to_hex()),
        ))
        .send()
        .await
        .expect("get document");
    let document: serde_json::Value = response.json().await.expect("document body");
    document["found"] == true
}

/// Throttling ends the pass as throttled, not failed, and keeps every row
/// queued; indexing completes once the cluster accepts writes again.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn throttling_keeps_rows_queued() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let community = search_suite::mk_community(db.pool(), "throttle.example").await;
    let keys = Keys::generate();
    let queued = [
        message(&keys, "slowword one"),
        message(&keys, "slowword two"),
    ];
    for event in &queued {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }
    let indexer = Indexer::new(db.clone(), proxy.index(&prefix)).with_workers(2);

    proxy.set(Bulk::Throttle).await;
    let error = indexer.drain().await.expect_err("throttled");
    assert!(matches!(error, IndexerError::Throttled), "{error}");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 2);

    proxy.set(Bulk::Pass).await;
    let report = indexer.drain().await.expect("drain");
    assert_eq!(report.written, 2);
    index.refresh().await.expect("refresh");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert_eq!(find(&service, community, "slowword").await.len(), 2);
    index.delete().await.expect("delete index");
}

/// A batch too large for one bulk request ends within its time budget on a
/// slow cluster: the batch's transaction is idle meanwhile, and Postgres
/// ends one that idles too long. The request that ran out fails, and the
/// one applied before it still counts.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_slow_batch_write_ends_within_its_budget() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let (community, keys, channel) = late_community(&db).await;
    // Two documents of five mebibytes: one bulk request each.
    let text = "word ".repeat(1024 * 1024);
    let events = [
        channel_message(&keys, channel, 9, "first", &[], 0),
        channel_message(&keys, channel, 9, "second", &[], 1),
    ];
    let documents: Vec<SearchDocument> = events
        .iter()
        .map(|event| document_of(event, channel, &text))
        .collect();

    // The first request goes through undelayed; the second is held past
    // whatever is left of the budget.
    let budget = Duration::from_secs(10);
    let (arrived_tx, arrived) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    proxy
        .set(Bulk::Hold {
            arrived: arrived_tx,
            release: release_rx,
        })
        .await;
    let started = std::time::Instant::now();
    let search_index = proxy.index(&prefix);
    let write = search_index.write_within(community, &documents, &[], 1, budget);
    tokio::pin!(write);
    tokio::select! {
        _ = &mut write => panic!("the write ended before its first request arrived"),
        _ = arrived => {}
    }
    proxy.set(Bulk::Delay(Duration::from_secs(60))).await;
    release.send(()).expect("release the first request");
    let outcome = write.await.expect("the first request was applied");
    let elapsed = started.elapsed();

    assert_eq!(outcome.failed, vec![events[1].id.to_bytes()]);
    assert_eq!(
        outcome.reason.as_deref(),
        Some("opensearch: request timed out")
    );
    assert!(
        elapsed >= budget && elapsed < budget + Duration::from_secs(2),
        "the write ends at its budget: {elapsed:?}"
    );
    index.delete().await.expect("delete index");
}

/// A change committed while an earlier row for the same message is being
/// indexed keeps its own row and is indexed afterwards. The proxy holds the
/// worker's bulk request, after its re-read and before its delete.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_change_during_indexing_is_indexed_afterwards() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let community = search_suite::mk_community(db.pool(), "gate.example").await;
    let keys = Keys::generate();
    let channel = channel(&db, community, &keys).await;
    let original = channel_message(&keys, channel, 9, "firstword", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &original)
        .await
        .expect("insert");

    let (arrived_tx, arrived) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    proxy
        .set(Bulk::Hold {
            arrived: arrived_tx,
            release: release_rx,
        })
        .await;
    let indexer = Indexer::new(db.clone(), proxy.index(&prefix));
    let drain = tokio::spawn(async move { indexer.drain().await });
    arrived.await.expect("the worker sent its batch");

    // The worker has read "firstword" and not yet deleted its row.
    let edit = channel_message(
        &keys,
        channel,
        40003,
        "secondword",
        &[&["e", &original.id.to_hex()]],
        1,
    );
    db.insert_event(Scope::Channel(community, channel), &edit)
        .await
        .expect("insert edit");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 2);
    release.send(()).expect("release the batch");

    let report = drain.await.expect("drain task").expect("drain");
    assert_eq!(report.batches, 2, "the edit's row is its own batch");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    index.refresh().await.expect("refresh");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert!(find(&service, community, "firstword").await.is_empty());
    assert_eq!(
        find(&service, community, "secondword").await,
        vec![*original.id.as_bytes()]
    );
    index.delete().await.expect("delete index");
}

/// A community of its own with one channel, and the channel owner's keys.
async fn late_community(db: &Db) -> (CommunityId, Keys, Uuid) {
    let community = search_suite::mk_community(
        db.pool(),
        &format!("late-{}.example", Uuid::new_v4().simple()),
    )
    .await;
    let keys = Keys::generate();
    let channel = channel(db, community, &keys).await;
    (community, keys, channel)
}

/// A database layer whose connections read `clock_timestamp()` ahead by
/// the microseconds [`set_clock_skew`] last set, through a function on
/// their own search path. Nothing else on these connections changes.
async fn skewed_clock_db() -> Db {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .unwrap_or_else(|_| search_suite::TEST_DB_URL.into());
    let setup = Db::new(&DbConfig {
        database_url: url.clone(),
        ..DbConfig::default()
    })
    .await
    .expect("connect database layer");
    for statement in [
        "CREATE SCHEMA IF NOT EXISTS buzz_test_clock",
        "CREATE TABLE IF NOT EXISTS buzz_test_clock.skew (micros BIGINT NOT NULL)",
        "CREATE OR REPLACE FUNCTION buzz_test_clock.clock_timestamp() RETURNS timestamptz \
         LANGUAGE sql AS $$ SELECT pg_catalog.clock_timestamp() + make_interval(secs => \
         (SELECT coalesce(max(micros), 0) FROM buzz_test_clock.skew) / 1000000.0) $$",
    ] {
        sqlx::query(statement)
            .execute(setup.pool())
            .await
            .expect("install the skewed clock");
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    Db::new(&DbConfig {
        database_url: format!(
            "{url}{separator}options=-c%20search_path%3Dbuzz_test_clock%2Cpg_catalog%2Cpublic"
        ),
        ..DbConfig::default()
    })
    .await
    .expect("connect skewed database layer")
}

/// Run every `clock_timestamp()` of a [`skewed_clock_db`] `micros` ahead.
async fn set_clock_skew(db: &Db, micros: i64) {
    sqlx::query(
        "WITH cleared AS (DELETE FROM buzz_test_clock.skew) \
         INSERT INTO buzz_test_clock.skew (micros) VALUES ($1)",
    )
    .bind(micros)
    .execute(db.pool())
    .await
    .expect("set the clock skew");
}

/// The index keeps each document's newest version: a bulk request the
/// cluster applies after a later one, as when its indexer timed out or
/// crashed with the request in flight, changes nothing. Its items come back
/// as conflicts, which nobody reads: its batch has ended.
/// Mutation: write without the external version → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_late_write_cannot_undo_a_newer_one() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let (community, keys, channel) = late_community(&db).await;
    let event = channel_message(&keys, channel, 9, "firstword", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &event)
        .await
        .expect("insert");
    let document = |content: &str| document_of(&event, channel, content);
    let write = |documents: Vec<SearchDocument>, removed: Vec<[u8; 32]>, version: i64| {
        let index = index.clone();
        async move {
            index
                .write(community, &documents, &removed, version)
                .await
                .expect("write")
                .conflicts
        }
    };
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );

    // The edit's write lands first, then the original's late one.
    assert_eq!(write(vec![document("secondword")], vec![], 2).await, 0);
    assert_eq!(write(vec![document("firstword")], vec![], 1).await, 1);
    index.refresh().await.expect("refresh");
    assert!(find(&service, community, "firstword").await.is_empty());
    assert_eq!(
        find(&service, community, "secondword").await,
        vec![event.id.to_bytes()]
    );

    // The removal lands first, then the edit's late write.
    assert_eq!(write(vec![], vec![event.id.to_bytes()], 3).await, 0);
    assert_eq!(write(vec![document("secondword")], vec![], 2).await, 1);
    index.refresh().await.expect("refresh");
    assert!(!indexed(&prefix, community, &event).await);
    index.delete().await.expect("delete index");
}

/// A live batch is its events' newest writer, so a conflict it meets means
/// the version sequence handed out a value again, as after a Postgres crash
/// or promoting an asynchronous replica: here the document was
/// written at a version the sequence has not reached. The newer state stays
/// queued and the pass fails, and once the sequence passes the version the
/// index holds, it is written.
/// Mutation: count a version conflict as written → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_newer_state_below_the_held_version_stays_queued() {
    let db = sync_db().await;
    let (index, _prefix) = sync_index().await;
    let (community, keys, channel) = late_community(&db).await;
    let original = channel_message(&keys, channel, 9, "firstword", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &original)
        .await
        .expect("insert");
    let ahead = next_version(&db).await + 1_000;
    let outcome = index
        .write(
            community,
            &[document_of(&original, channel, "firstword")],
            &[],
            ahead,
        )
        .await
        .expect("write ahead");
    assert!(outcome.failed.is_empty(), "{outcome:?}");
    let edit = channel_message(
        &keys,
        channel,
        40003,
        "secondword",
        &[&["e", &original.id.to_hex()]],
        1,
    );
    db.insert_event(Scope::Channel(community, channel), &edit)
        .await
        .expect("insert edit");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let indexer = Indexer::new(db.clone(), index.clone());

    assert!(indexer.drain().await.is_err(), "a conflict fails the pass");
    assert!(search_outbox::depth(db.pool()).await.expect("depth") > 0);
    index.refresh().await.expect("refresh");
    assert!(find(&service, community, "secondword").await.is_empty());

    sqlx::query("SELECT setval('search_index_version', $1)")
        .bind(ahead)
        .execute(db.pool())
        .await
        .expect("move the sequence to the held version");
    drain(&indexer, &index).await;
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    assert!(find(&service, community, "firstword").await.is_empty());
    assert_eq!(
        find(&service, community, "secondword").await,
        vec![original.id.to_bytes()]
    );
    index.delete().await.expect("delete index");
}

/// A batch's request can land after the batch has ended and a later batch
/// has written a newer state, as when its indexer timed out with the
/// request in flight. The later batch's version must be the larger one even
/// when the database clock stepped back in between; otherwise the late
/// request wins, the index keeps the older text, and no live batch ever
/// meets a conflict. Here the clock runs 10 s ahead for the first batch and
/// is put back before the second.
/// Mutation: read the version from `clock_timestamp()` → RED.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_late_request_from_before_a_clock_step_changes_nothing() {
    let db = sync_db().await;
    let (index, _prefix) = sync_index().await;
    let skewed = skewed_clock_db().await;
    let (community, keys, channel) = late_community(&db).await;
    let original = channel_message(&keys, channel, 9, "firstword", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &original)
        .await
        .expect("insert");

    // The first batch reads the original while the clock runs ahead; it
    // sends its request and ends without completing, so the request is in
    // flight and the row stays queued.
    set_clock_skew(&db, 10_000_000).await;
    let mut skip = Vec::new();
    let (documents, removed, version) = loop {
        let batch = search_outbox::claim_batch(skewed.pool(), 100, &skip)
            .await
            .expect("claim")
            .expect("a batch of the community");
        if batch.community() == community {
            break (
                batch.documents.clone(),
                batch.removed.clone(),
                batch.version,
            );
        }
        skip.push(batch.community());
    };
    assert_eq!(
        documents,
        vec![document_of(&original, channel, "firstword")]
    );

    // The clock steps back, the message is edited, and the next batch
    // writes the edit.
    set_clock_skew(&db, 0).await;
    let edit = channel_message(
        &keys,
        channel,
        40003,
        "secondword",
        &[&["e", &original.id.to_hex()]],
        1,
    );
    db.insert_event(Scope::Channel(community, channel), &edit)
        .await
        .expect("insert edit");
    let indexer = Indexer::new(skewed.clone(), index.clone());
    drain(&indexer, &index).await;
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);

    // The first batch's request lands now.
    let outcome = index
        .write(community, &documents, &removed, version)
        .await
        .expect("late write");
    index.refresh().await.expect("refresh");
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert!(
        find(&service, community, "firstword").await.is_empty(),
        "the late request put the original text back: {outcome:?}"
    );
    assert_eq!(
        find(&service, community, "secondword").await,
        vec![original.id.to_bytes()]
    );
    assert_eq!(outcome.conflicts, 1, "{outcome:?}");
    index.delete().await.expect("delete index");
}

/// Two workers drain the outbox together without losing a row or indexing
/// one twice, and afterwards the index holds exactly what Postgres does.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn two_workers_drain_without_loss() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let keys = Keys::generate();
    let mut stored = Vec::new();
    for n in 0..3 {
        let community = search_suite::mk_community(db.pool(), &format!("workers{n}.example")).await;
        let channel = channel(&db, community, &keys).await;
        for m in 0..30 {
            let event = channel_message(&keys, channel, 9, &format!("workword {n} {m}"), &[], -m);
            db.insert_event(Scope::Channel(community, channel), &event)
                .await
                .expect("insert");
            stored.push((community, channel, event));
        }
    }
    let indexer = Indexer::new(db.clone(), index.clone())
        .with_batch_size(7)
        .with_workers(2);
    let report = indexer.drain().await.expect("drain");
    assert_eq!(
        (report.written, report.removed, report.failed),
        (90, 0, 0),
        "every row indexed exactly once"
    );
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);

    // Delete every third message and edit every fifth live one.
    let mut deleted = Vec::new();
    for (i, (community, channel, event)) in stored.iter().enumerate() {
        if i % 3 == 0 {
            delete(&db, *community, &keys, *channel, event).await;
            deleted.push(event.id);
        } else if i % 5 == 0 {
            let edit = channel_message(
                &keys,
                *channel,
                40003,
                "rewritten",
                &[&["e", &event.id.to_hex()]],
                1,
            );
            db.insert_event(Scope::Channel(*community, *channel), &edit)
                .await
                .expect("insert edit");
        }
    }
    indexer.drain().await.expect("drain");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    index.refresh().await.expect("refresh");
    for (community, _, event) in &stored {
        assert_eq!(
            indexed(&prefix, *community, event).await,
            !deleted.contains(&event.id),
            "{}",
            event.content
        );
    }
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let mut rewritten = 0;
    for community in stored
        .iter()
        .map(|(community, _, _)| *community)
        .collect::<std::collections::BTreeSet<_>>()
    {
        rewritten += find(&service, community, "rewritten").await.len();
    }
    let expected = (0..stored.len())
        .filter(|i| i % 3 != 0 && i % 5 == 0)
        .count();
    assert_eq!(rewritten, expected);
    let count: serde_json::Value = raw_client()
        .count(opensearch::CountParts::Index(&[&format!(
            "{prefix}messages"
        )]))
        .send()
        .await
        .expect("count")
        .json()
        .await
        .expect("count body");
    assert_eq!(count["count"], 60, "{count}");
    index.delete().await.expect("delete index");
}

/// Several instances started at once end with exactly one lease holder, which
/// indexes what is queued.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn instances_started_together_elect_one_leader() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "fleet.example").await;
    let event = message(&Keys::generate(), "fleetword");
    db.insert_event(Scope::Home(community), &event)
        .await
        .expect("insert");
    let instances: Vec<_> = (0..4)
        .map(|_| {
            tokio::spawn(
                Indexer::new(db.clone(), index.clone())
                    .with_new_index_settle(Duration::ZERO)
                    .run(),
            )
        })
        .collect();
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            index.refresh().await.expect("refresh");
            if !find(&service, community, "fleetword").await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the leader indexes the queued message");
    // The indexer lease: a session advisory lock on one bigint key, which
    // pg_locks shows as its high and low halves.
    let holders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks \
         WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
           AND classid = $1::bigint::oid AND objid = $2::bigint::oid",
    )
    .bind(0x4255_5A5A_i64)
    .bind(0x5345_4152_i64)
    .fetch_one(db.pool())
    .await
    .expect("lease holders");
    assert_eq!(holders, 1);
    for instance in instances {
        instance.abort();
    }
    index.delete().await.expect("delete index");
}

/// Parked rows are retried at a limited rate and re-read from Postgres, so
/// they clear without operator action once either the cluster-side cause is
/// fixed or the message is edited or deleted.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn parked_rows_recover_after_cluster_fix_or_message_change() {
    let db = sync_db().await;
    // A `keyword` mapping rejects content over 32,766 bytes with HTTP 400.
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&format!(
            "{prefix}messages-v{PRE_GENERATIONS_MAPPING_VERSION}"
        )))
        .body(serde_json::json!({
            "mappings": { "properties": { "content": { "type": "keyword" } } },
            "aliases": { format!("{prefix}messages"): {} }
        }))
        .send()
        .await
        .expect("create index");
    assert!(response.status_code().is_success());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    })
    .expect("client");

    let community = search_suite::mk_community(db.pool(), "recover.example").await;
    let keys = Keys::generate();
    let chan = channel(&db, community, &keys).await;
    let valid = channel_message(&keys, chan, 9, "short valid text", &[], 0);
    let edited_target = channel_message(&keys, chan, 9, &"a".repeat(40_000), &[], 1);
    let deleted_target = channel_message(&keys, chan, 9, &"b".repeat(40_000), &[], 2);
    let cluster_fixed = channel_message(&keys, chan, 9, &"c".repeat(40_000), &[], 3);
    for event in [&valid, &edited_target, &deleted_target, &cluster_fixed] {
        db.insert_event(Scope::Channel(community, chan), event)
            .await
            .expect("insert");
    }

    let indexer = Indexer::new(db.clone(), index.clone());
    let report = indexer.drain().await.expect("drain parks rejected rows");
    assert_eq!((report.written, report.failed, report.parked), (1, 0, 3));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        3
    );

    // 1) Editing the message replaces what was rejected: the new row succeeds
    //    and clears the stale parked row as well.
    let edit = channel_message(
        &keys,
        chan,
        40003,
        "short edited text",
        &[&["e", &edited_target.id.to_hex()]],
        10,
    );
    db.insert_event(Scope::Channel(community, chan), &edit)
        .await
        .expect("insert edit");
    let after_edit = indexer.drain().await.expect("drain edit");
    assert_eq!((after_edit.written, after_edit.parked), (1, 0));
    assert!(indexed(&prefix, community, &edited_target).await);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        2
    );

    // 2) Deleting a parked message clears its parked row when the delete drains.
    delete(&db, community, &keys, chan, &deleted_target).await;
    let after_delete = indexer.drain().await.expect("drain delete");
    assert_eq!(
        (
            after_delete.written,
            after_delete.removed,
            after_delete.parked
        ),
        (0, 1, 0)
    );
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        1
    );

    // 3) Fixing the index mapping clears the remaining parked row on retry.
    //    The index is recreated under its old name, so start over without a
    //    recorded generation: the retry adopts the new index. (A recorded
    //    index recreated under its name is never taken back.)
    index.delete().await.expect("delete broken index");
    sqlx::query("DELETE FROM search_index_generations")
        .execute(db.pool())
        .await
        .expect("forget the broken index");
    index
        .ensure()
        .await
        .expect("recreate index with text mapping");
    let retry_now = indexer.clone().with_parked_retry_interval(Duration::ZERO);
    let after_fix = retry_now
        .retry_parked()
        .await
        .expect("retry_parked indexes after cluster fix");
    assert_eq!(
        (after_fix.written, after_fix.failed, after_fix.parked),
        (1, 0, 0)
    );
    assert!(indexed(&prefix, community, &cluster_fixed).await);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        0
    );

    index.delete().await.expect("delete index");
}

/// A whole-request HTTP 400 keeps rows queued (not parked), while a batch
/// holding only individually oversized documents behind a 413 limit parks all
/// of them instead of leaving them stuck in the active queue.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn whole_request_400_stays_queued_while_oversized_only_batch_parks() {
    let db = sync_db().await;
    let proxy = Proxy::start().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = proxy.index(&prefix);
    index.ensure().await.expect("create index");

    let community = search_suite::mk_community(db.pool(), "cluster-reject.example").await;
    let keys = Keys::generate();
    let first = message_at(&keys, "clusterreject one", -20);
    let second = message_at(&keys, "clusterreject two", -10);
    for event in [&first, &second] {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }

    // 1) Whole-request HTTP 400 keeps rows queued, not parked.
    proxy.set(Bulk::Reject).await;
    let indexer = Indexer::new(db.clone(), index.clone());
    let report = indexer
        .drain()
        .await
        .expect("whole-request 400 skips community");
    assert_eq!((report.written, report.parked), (0, 0));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 2);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        0
    );

    // Once the cluster stops rejecting, the queued rows index normally.
    proxy.set(Bulk::Pass).await;
    let report = indexer.drain().await.expect("drain after fix");
    assert_eq!((report.written, report.parked), (2, 0));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);

    // 2) Two oversized documents alone in a batch behind a 413 limit are both
    //    parked rather than remaining queued forever.
    let bad1 = message_at(&keys, &format!("giant1 {}", "x".repeat(3_000)), -5);
    let bad2 = message_at(&keys, &format!("giant2 {}", "y".repeat(3_000)), -4);
    for event in [&bad1, &bad2] {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }
    proxy.set(Bulk::LimitBytes(2_500)).await;
    let report = indexer
        .drain()
        .await
        .expect("oversized-only batch parks both rows");
    assert_eq!((report.written, report.failed, report.parked), (0, 0, 2));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        2
    );

    index.delete().await.expect("delete index");
}

/// An HTTP 413 bulk response splits the request and retries so neighbours are
/// indexed instead of parked; only a document too large on its own is parked,
/// and it recovers once the limit is lifted.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn oversized_bulk_request_is_split_and_only_an_oversized_document_is_parked() {
    let db = sync_db().await;
    let proxy = Proxy::start().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = proxy.index(&prefix);
    index.ensure().await.expect("create index");

    let community = search_suite::mk_community(db.pool(), "split413.example").await;
    let keys = Keys::generate();
    // Three ~900-byte messages exceed the 2,500-byte proxy limit together,
    // while each fits on its own; `too_large` exceeds 2,500 bytes alone.
    let first = message_at(&keys, &format!("alpha {}", "a".repeat(900)), -40);
    let too_large = message_at(&keys, &format!("giant {}", "z".repeat(3_000)), -30);
    let second = message_at(&keys, &format!("bravo {}", "b".repeat(900)), -20);
    let third = message_at(&keys, &format!("charlie {}", "c".repeat(900)), -10);
    for event in [&first, &too_large, &second, &third] {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }

    proxy.set(Bulk::LimitBytes(2_500)).await;
    let indexer = Indexer::new(db.clone(), index.clone());
    let report = indexer
        .drain()
        .await
        .expect("413 splits the batch instead of failing");
    assert_eq!((report.written, report.failed, report.parked), (3, 0, 1));
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        1
    );
    assert_eq!(queued_events(&db).await, vec![*too_large.id.as_bytes()]);
    for (event, expected) in [
        (&first, true),
        (&too_large, false),
        (&second, true),
        (&third, true),
    ] {
        assert_eq!(
            indexed(&prefix, community, event).await,
            expected,
            "event {:?}",
            event.id
        );
    }

    // Lift the size limit: the parked oversized document is now indexed on retry.
    proxy.set(Bulk::Pass).await;
    let recovered = indexer
        .with_parked_retry_interval(Duration::ZERO)
        .retry_parked()
        .await
        .expect("retry_parked");
    assert_eq!((recovered.written, recovered.parked), (1, 0));
    assert!(indexed(&prefix, community, &too_large).await);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        0
    );

    index.delete().await.expect("delete index");
}

/// A parked batch that hits a persistent transient failure (such as a 409
/// version conflict) rotates its `parked_at` to `now()` so it cannot starve
/// recoverable parked rows in other communities.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn transient_parked_retry_failure_rotates_behind_other_communities() {
    let db = sync_db().await;
    let proxy = Proxy::start().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = proxy.index(&prefix);
    index.ensure().await.expect("create index");

    let stuck = search_suite::mk_community(db.pool(), "stuck-parked.example").await;
    let recoverable = search_suite::mk_community(db.pool(), "recover-parked.example").await;
    let keys = Keys::generate();
    let stuck_msg = message_at(&keys, &format!("stuck {}", "s".repeat(3_000)), -20);
    let rec_msg = message_at(&keys, &format!("recover {}", "r".repeat(3_000)), -10);
    db.insert_event(Scope::Home(stuck), &stuck_msg)
        .await
        .expect("insert stuck");
    db.insert_event(Scope::Home(recoverable), &rec_msg)
        .await
        .expect("insert recoverable");

    // Park both rows behind a size limit, then backdate `parked_at` so both
    // are eligible for retry with `stuck` oldest.
    proxy.set(Bulk::LimitBytes(2_500)).await;
    let indexer = Indexer::new(db.clone(), index.clone());
    let parked = indexer.drain().await.expect("drain parks both");
    assert_eq!(parked.parked, 2);
    sqlx::query(
        "UPDATE search_outbox \
         SET parked_at = CASE WHEN community_id = $1 THEN now() - interval '10 minutes' \
                              ELSE now() - interval '5 minutes' END",
    )
    .bind(stuck.as_uuid())
    .execute(db.pool())
    .await
    .expect("backdate parked_at");

    // Plant a much higher external version for `stuck_msg` in OpenSearch so
    // retrying `stuck` fails transiently with HTTP 409.
    proxy.set(Bulk::Pass).await;
    let future_doc = buzz_db::search_outbox::SearchDocument {
        event_id: *stuck_msg.id.as_bytes(),
        kind: i32::from(stuck_msg.kind.as_u16()),
        pubkey: stuck_msg.pubkey.to_bytes(),
        channel_id: None,
        channel_type: None,
        thread_root: None,
        created_at: chrono::DateTime::from_timestamp(stuck_msg.created_at.as_secs() as i64, 0)
            .expect("timestamp"),
        content: stuck_msg.content.clone(),
        author_owner: None,
        mentions: Vec::new(),
        has: Vec::new(),
    };
    let ahead = next_version(&db).await + 1_000;
    let planted = index
        .write(stuck, &[future_doc], &[], ahead)
        .await
        .expect("plant higher version");
    assert!(planted.failed.is_empty() && planted.rejected.is_empty());

    // First parked retry claims `stuck`, hits 409, and rotates `stuck` behind
    // the cooldown.
    let first = indexer.retry_parked().await;
    assert!(first.is_err(), "409 conflict reports failure: {first:?}");

    // Second parked retry immediately claims `recoverable` instead of starving
    // on `stuck`, and indexes `rec_msg`.
    let second = indexer
        .retry_parked()
        .await
        .expect("recoverable community is not starved");
    assert_eq!((second.written, second.failed, second.parked), (1, 0, 0));
    assert!(indexed(&prefix, recoverable, &rec_msg).await);
    assert_eq!(
        search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth"),
        1
    );

    index.delete().await.expect("delete index");
}

/// A persistent non-throttled `drain()` error in one community must not
/// prevent `Indexer::pass` from retrying parked rows in another community.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn drain_failure_in_one_community_does_not_starve_parked_retry_in_another() {
    let db = sync_db().await;
    let proxy = Proxy::start().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = proxy.index(&prefix);
    index.ensure().await.expect("create index");

    let failing = search_suite::mk_community(db.pool(), "drain-fail.example").await;
    let recoverable = search_suite::mk_community(db.pool(), "parked-recover.example").await;
    let keys = Keys::generate();

    // Complete backfill on both empty communities so `Indexer::run` cannot
    // clear `rec_msg` via a backfill re-queue instead of `retry_parked`.
    let indexer = Indexer::new(db.clone(), index.clone());
    assert_eq!(
        indexer.backfill().await.expect("complete empty backfill"),
        0
    );

    // 1) Park a row in `recoverable` behind a size limit, then lift the limit.
    let rec_msg = message_at(&keys, &format!("recover {}", "r".repeat(3_000)), -20);
    db.insert_event(Scope::Home(recoverable), &rec_msg)
        .await
        .expect("insert recoverable");
    proxy.set(Bulk::LimitBytes(2_500)).await;
    let parked = indexer.drain().await.expect("park rec_msg");
    assert_eq!(parked.parked, 1);
    proxy.set(Bulk::Pass).await;

    // 2) Queue an active row in `failing` that will persistently fail `drain()`
    //    with HTTP 409 because OpenSearch already holds a higher version.
    let fail_msg = message_at(&keys, "failing active row", -10);
    db.insert_event(Scope::Home(failing), &fail_msg)
        .await
        .expect("insert failing");
    let future_doc = buzz_db::search_outbox::SearchDocument {
        event_id: *fail_msg.id.as_bytes(),
        kind: i32::from(fail_msg.kind.as_u16()),
        pubkey: fail_msg.pubkey.to_bytes(),
        channel_id: None,
        channel_type: None,
        thread_root: None,
        created_at: chrono::DateTime::from_timestamp(fail_msg.created_at.as_secs() as i64, 0)
            .expect("timestamp"),
        content: fail_msg.content.clone(),
        author_owner: None,
        mentions: Vec::new(),
        has: Vec::new(),
    };
    let ahead = next_version(&db).await + 1_000;
    let planted = index
        .write(failing, &[future_doc], &[], ahead)
        .await
        .expect("plant higher version");
    assert!(planted.failed.is_empty() && planted.rejected.is_empty());

    // 3) Run the indexer loop: even though `drain()` fails on `failing` on
    //    every pass, `recoverable`'s parked row is still retried and cleared.
    let runner = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_parked_retry_interval(Duration::ZERO)
            .run(),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if search_outbox::parked_depth(db.pool())
            .await
            .expect("parked depth")
            == 0
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "parked row was starved by failing drain"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    runner.abort();
    let _ = runner.await;

    assert!(indexed(&prefix, recoverable, &rec_msg).await);
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 1);

    index.delete().await.expect("delete index");
}

/// With the registry unreachable, searches at `buzz.relay.search.backend` 0 and 1
/// (shadow) are still served by Postgres; only 2, which serves from
/// OpenSearch, fails.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_unreachable_index_registry_fails_only_opensearch_served_searches() {
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "registry.example").await;
    let stored = message(&Keys::generate(), "registryword");
    db.insert_event(Scope::Home(community), &stored)
        .await
        .expect("insert");
    let unreachable = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(500))
        .connect_lazy("postgres://buzz@127.0.0.1:1/none")
        .expect("lazy pool");
    let service = |setting: BackendSetting| {
        SearchService::with_opensearch_switch(
            buzz_db::SearchStore::from_pool(db.pool().clone()),
            index.clone(),
            fixed_backend(setting),
        )
        .with_index_registry(buzz_db::search_index::SearchIndexStore::from_pool(
            unreachable.clone(),
        ))
    };
    for setting in [BackendSetting::Postgres, BackendSetting::Shadow] {
        assert_eq!(
            find(&service(setting), community, "registryword").await,
            vec![*stored.id.as_bytes()],
            "{setting:?}"
        );
    }
    search(
        &service(BackendSetting::OpenSearch),
        community,
        "registryword",
    )
    .await
    .expect_err("OpenSearch cannot be served without the registry");

    // A registry whose connections hang: concurrent searches share one wait
    // and all fail within the read timeout, not one timeout after another.
    let hanging = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(60))
        .connect_lazy("postgres://buzz@127.0.0.1:1/none")
        .expect("lazy pool");
    let shared = SearchService::with_opensearch_switch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
        fixed_backend(buzz_search::BackendSetting::OpenSearch),
    )
    .with_index_registry(buzz_db::search_index::SearchIndexStore::from_pool(hanging));
    let started = std::time::Instant::now();
    let mut searches = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let shared = shared.clone();
        searches.spawn(async move { search(&shared, community, "registryword").await.is_err() });
    }
    while let Some(failed) = searches.join_next().await {
        assert!(
            failed.expect("search task"),
            "a search succeeded without the registry"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "8 searches waited {:?} for a hanging registry",
        started.elapsed()
    );
    index.delete().await.expect("delete index");
}

/// A series' value in `scrape`, zero while it is unrecorded.
fn series(scrape: &metrics_exporter_prometheus::PrometheusHandle, series: &str) -> u64 {
    scrape
        .render()
        .lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
        .map_or(0, |value| {
            value.parse::<f64>().expect("metric value") as u64
        })
}

/// Wait until the gauge `name` reads exactly `value`.
async fn wait_for_gauge(
    scrape: &metrics_exporter_prometheus::PrometheusHandle,
    name: &str,
    value: u64,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while series(scrape, name) != value {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} reads {value}"));
}

/// Wait until `series` reaches `value`.
async fn wait_for_series(
    scrape: &metrics_exporter_prometheus::PrometheusHandle,
    name: &str,
    value: u64,
) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while series(scrape, name) < value {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} reaches {value}"));
}

/// Wait until every community's backfill of the active generation is
/// complete.
async fn wait_until_backfill_complete(db: &Db) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(active) = buzz_db::search_index::active(db.pool())
                .await
                .expect("read generations")
            {
                if buzz_db::search_backfill::remaining(db.pool(), active.generation)
                    .await
                    .expect("remaining")
                    == 0
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("every backfill completes");
}

/// Wait until whether the index holds `event`'s document is `held`.
async fn wait_until_held(prefix: &str, community: CommunityId, event: &Event, held: bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while indexed(prefix, community, event).await != held {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the index holds the document: {held}"));
}

const VISIBLE: &str = "buzz_search_visibility_probes_total{outcome=\"visible\"}";
const TIMED_OUT: &str = "buzz_search_visibility_probes_total{outcome=\"timed_out\"}";
/// Samples recorded; the test recorder renders the histogram as a summary.
const VISIBILITY_SAMPLES: &str = "buzz_search_visibility_seconds_count";
const VISIBILITY_SUM: &str = "buzz_search_visibility_seconds_sum";

/// A series' value in `scrape`, unrounded.
fn series_value(scrape: &metrics_exporter_prometheus::PrometheusHandle, series: &str) -> f64 {
    scrape
        .render()
        .lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
        .map_or(0.0, |value| value.parse().expect("metric value"))
}

/// Stop `index` refreshing on its own, so only an explicit refresh makes a
/// write visible to search.
async fn stop_refreshing(index: &SearchIndex) {
    let response = raw_client()
        .indices()
        .put_settings(opensearch::indices::IndicesPutSettingsParts::Index(&[
            index.index_name(),
        ]))
        .body(serde_json::json!({ "index": { "refresh_interval": "-1" } }))
        .send()
        .await
        .expect("update index settings");
    assert_eq!(response.status_code().as_u16(), 200);
}

/// The searches `index` has run so far, counted per shard.
async fn searches(index: &SearchIndex) -> u64 {
    let response = raw_client()
        .indices()
        .stats(opensearch::indices::IndicesStatsParts::IndexMetric(
            &[index.index_name()],
            &["search"],
        ))
        .send()
        .await
        .expect("index stats");
    let body: serde_json::Value = response.json().await.expect("index stats body");
    body["_all"]["total"]["search"]["query_total"]
        .as_u64()
        .expect("query total")
}

/// Wait until `index` has run more than `before` searches: a probe started.
async fn wait_until_searched(index: &SearchIndex, before: u64) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while searches(index).await <= before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("a probe searched the index");
}

/// A new message, stored the way the relay ingests one, counts as visible
/// only once a search returns it: written and held (real time) is not
/// enough while the index has not refreshed. A message written while that
/// probe runs is not sampled, and a probe still running when indexing is
/// paused or the indexer stops records nothing.
/// Mutations: probe with the real-time `holds` instead of `searchable` → RED
/// (counted before the refresh); drop the running check in
/// `ProbeSlot::offer` → RED (the second message is counted too); abort no
/// probe on a pause in `Indexer::run` → RED (the paused message is counted);
/// drop `impl Drop for ProbeSlot` → RED (the third message is counted after
/// the indexer stopped).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_new_message_counts_as_visible_only_once_a_search_returns_it() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    stop_refreshing(&index).await;
    let community = search_suite::mk_community(db.pool(), "visible.example").await;
    let keys = Keys::generate();
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    let flags = LiveIndexerFlags::new();
    let task = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_visibility_probe_spacing(Duration::ZERO)
            .with_flags(flags.getter())
            .run(),
    );

    let first = message(&keys, "visibleword first");
    db.insert_event_with_thread_metadata(Scope::Home(community), &first, None)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &first, true).await;
    let held = std::time::Instant::now();
    wait_until_searched(&index, 0).await;
    let second = message(&keys, "visibleword second");
    db.insert_event_with_thread_metadata(Scope::Home(community), &second, None)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &second, true).await;
    // The probe searches several times meanwhile.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(find(&service, community, "visibleword").await.is_empty());
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        0,
        "counted before a search could return it"
    );

    let waited = held.elapsed().as_secs_f64();
    index.refresh().await.expect("refresh");
    wait_for_series(&scrape, VISIBLE, 1).await;
    assert!(
        series_value(&scrape, VISIBILITY_SUM) >= waited,
        "the sample covers the wait for the refresh"
    );
    // Longer than the probe's longest wait between searches.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        1,
        "the second message was sampled while the first one's probe ran"
    );

    let before_paused = searches(&index).await;
    let paused = message(&keys, "visibleword paused");
    db.insert_event_with_thread_metadata(Scope::Home(community), &paused, None)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &paused, true).await;
    wait_until_searched(&index, before_paused).await;
    flags.indexing.store(false, Ordering::SeqCst);
    wait_for_gauge(&scrape, INDEXER_ENABLED_GAUGE, 0).await;
    index.refresh().await.expect("refresh");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        1,
        "a probe outlived a pause"
    );
    flags.indexing.store(true, Ordering::SeqCst);
    wait_for_gauge(&scrape, INDEXER_ENABLED_GAUGE, 1).await;

    let before_third = searches(&index).await;
    let third = message(&keys, "visibleword third");
    db.insert_event_with_thread_metadata(Scope::Home(community), &third, None)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &third, true).await;
    wait_until_searched(&index, before_third).await;
    task.abort();
    let _ = task.await;
    index.refresh().await.expect("refresh");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        1,
        "a probe outlived the indexer"
    );
    assert_eq!(series(&scrape, TIMED_OUT), 0);

    index.delete().await.expect("delete index");
}

/// A message stored while `buzz.relay.search.indexer-enabled` pauses the
/// indexer reports a visibility time that covers the pause: the time starts
/// when the relay began storing it, not when the indexer claimed it. A
/// message offered within the probe spacing is not sampled.
/// Mutations: start the age at the claim (`age_at_claim` zero in
/// `search_outbox::new_messages`) → RED; drop the spacing check in
/// `ProbeSlot::offer` → RED (the second message is counted too).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn visibility_covers_a_paused_indexer() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = sync_db().await;
    let (index, _) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "visible-paused.example").await;
    let keys = Keys::generate();
    let flags = LiveIndexerFlags::new();
    flags.indexing.store(false, Ordering::SeqCst);
    let indexer = Indexer::new(db.clone(), index.clone())
        .with_new_index_settle(Duration::ZERO)
        .with_visibility_probe_spacing(Duration::from_secs(60 * 60))
        .with_flags(flags.getter());
    let leading = indexer.leading();
    let task = tokio::spawn(indexer.run());
    wait_until_leading(&leading).await;

    db.insert_event(Scope::Home(community), &message(&keys, "pausedword"))
        .await
        .expect("insert");
    let stored = std::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(4)).await;
    flags.indexing.store(true, Ordering::SeqCst);
    let paused = stored.elapsed().as_secs_f64();
    wait_until_indexed(&db, &index).await;
    wait_for_series(&scrape, VISIBLE, 1).await;
    let recorded = series_value(&scrape, VISIBILITY_SUM);
    assert!(
        recorded >= paused,
        "recorded {recorded}s, paused for {paused}s"
    );
    assert_eq!(series(&scrape, VISIBILITY_SAMPLES), 1);

    db.insert_event(Scope::Home(community), &message(&keys, "spacedword"))
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;
    // Longer than the refresh and a probe's longest wait between searches.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        1,
        "a message offered within the probe spacing was sampled"
    );

    task.abort();
    index.delete().await.expect("delete index");
}

/// Only a message's first write is sampled: neither a backfilled message nor
/// an edit of an indexed one starts a probe. A new message that no search
/// returns before the probe gives up is counted as timed out, and its age is
/// still recorded. A probe whose index is deleted ends unrecorded.
/// Mutations: compare nothing in `search_outbox::new_messages` (every row
/// counts as new) → RED (the backfilled and edited messages are sampled);
/// record nothing for a probe that gave up → RED; treat a 404 in
/// `SearchIndex::searchable` as an error → RED (the last probe times out).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn only_new_messages_are_sampled_and_a_probe_that_gives_up_still_records() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = unsynced_db().await;
    let (index, prefix) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "visible-sampled.example").await;
    let keys = Keys::generate();
    let channel = channel(&db, community, &keys).await;
    let stored = channel_message(&keys, channel, 9, "sampleword stored", &[], -10);
    db.insert_event(Scope::Channel(community, channel), &stored)
        .await
        .expect("insert");
    db.enable_search_outbox().await.expect("enable outbox");
    // Long enough to delete the index while the last probe runs.
    let deadline = Duration::from_secs(3);
    let task = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_visibility_probe_deadline(deadline)
            .with_visibility_probe_spacing(Duration::ZERO)
            .run(),
    );
    wait_until_backfill_complete(&db).await;
    wait_until_indexed(&db, &index).await;
    let edit = channel_message(
        &keys,
        channel,
        40003,
        "sampleword edited",
        &[&["e", &stored.id.to_hex()]],
        1,
    );
    db.insert_event(Scope::Channel(community, channel), &edit)
        .await
        .expect("insert edit");
    wait_until_indexed(&db, &index).await;
    // Longer than a probe of either would take to end, found or not.
    tokio::time::sleep(deadline + Duration::from_secs(2)).await;
    assert_eq!(
        series(&scrape, VISIBLE) + series(&scrape, TIMED_OUT),
        0,
        "a backfilled or edited message was sampled"
    );

    stop_refreshing(&index).await;
    let fresh = channel_message(&keys, channel, 9, "sampleword fresh", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &fresh)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &fresh, true).await;
    wait_for_series(&scrape, TIMED_OUT, 1).await;
    assert_eq!(series(&scrape, VISIBLE), 0);
    assert_eq!(series(&scrape, VISIBILITY_SAMPLES), 1);
    assert!(series_value(&scrape, VISIBILITY_SUM) >= deadline.as_secs_f64());

    let before_last = searches(&index).await;
    let last = channel_message(&keys, channel, 9, "sampleword last", &[], 0);
    db.insert_event(Scope::Channel(community, channel), &last)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &last, true).await;
    wait_until_searched(&index, before_last).await;
    index.delete().await.expect("delete index");
    tokio::time::sleep(deadline + Duration::from_secs(2)).await;
    assert_eq!(
        series(&scrape, TIMED_OUT),
        1,
        "a probe whose index was deleted timed out"
    );
    assert_eq!(series(&scrape, VISIBILITY_SAMPLES), 1);

    task.abort();
}

/// After an operator replaces the index, a probe still searching the old
/// one, which the cluster keeps until it is retired, records nothing, even
/// once the old index returns the message.
/// Mutation: keep the probe in `Indexer::pass` whatever generation is
/// active → RED (the message is counted from the replaced index).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_probe_of_a_replaced_index_records_nothing() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    stop_refreshing(&index).await;
    let community = search_suite::mk_community(db.pool(), "visible-replaced.example").await;
    let task = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_visibility_probe_spacing(Duration::ZERO)
            .run(),
    );

    let probed = message(&Keys::generate(), "replacedword");
    db.insert_event_with_thread_metadata(Scope::Home(community), &probed, None)
        .await
        .expect("insert");
    wait_until_held(&prefix, community, &probed, true).await;
    wait_until_searched(&index, 0).await;
    generations::replace(&db, &index, active_generation(&db).await)
        .await
        .expect("replace");
    // Passes on the new generation have run once its backfill completes.
    wait_until_backfill_complete(&db).await;
    index.refresh().await.expect("refresh the replaced index");
    // Longer than a probe's longest wait between searches.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        series(&scrape, VISIBILITY_SAMPLES),
        0,
        "a probe recorded from the replaced index"
    );

    task.abort();
    active_index(&db, &index)
        .await
        .delete()
        .await
        .expect("delete index");
    index.delete().await.expect("delete index");
}

/// End-to-end verification of `has:` attachment and content filters in
/// OpenSearch (mapping v6):
/// - single `has:` filters (`image`, `video`, `file`, `link`, `code`)
/// - grouped `has:media` matching both `image` and `video`
/// - multi-filter AND (`has:link` + `has:code`)
/// - text + `has:` combined query
/// - standalone textless `has:link` sorted newest-first (`created_at DESC, event_id ASC`)
/// - message edit updating and clearing `has` facets via outbox re-index
/// - Postgres-only service refusing `has:` with `SearchError::Unsupported`
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn has_filters_index_query_and_follow_edits_in_opensearch() {
    use buzz_search::{ChannelScope, SearchError, SearchHas, SearchMode, SearchQuery, SearchSort};

    let db = sync_db().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "has-filters.example").await;
    let channel = Uuid::new_v4();
    let keys = Keys::generate();

    let hash = "a".repeat(64);
    let img_url = format!("https://relay.example.org/media/{hash}.png");
    let vid_url = format!("https://relay.example.org/media/{hash}.mp4");
    let pdf_url = format!("https://relay.example.org/media/{hash}.pdf");

    // 1. Plain message (no facets)
    let plain = channel_message(&keys, channel, 9, "release plain note", &[], -60);
    // 2. Image attachment (media URL must NOT count as `link`)
    let img_url_field = format!("url {img_url}");
    let img_msg = channel_message(
        &keys,
        channel,
        9,
        &format!("release screenshot {img_url}"),
        &[&["imeta", &img_url_field, "m image/png"]],
        -50,
    );
    // 3. Video attachment
    let vid_url_field = format!("url {vid_url}");
    let vid_msg = channel_message(
        &keys,
        channel,
        9,
        &format!("demo recording {vid_url}"),
        &[&["imeta", &vid_url_field, "m video/mp4"]],
        -40,
    );
    // 4. Generic file attachment (PDF)
    let pdf_url_field = format!("url {pdf_url}");
    let file_msg = channel_message(
        &keys,
        channel,
        9,
        "quarterly report attached",
        &[&["imeta", &pdf_url_field, "m application/pdf"]],
        -30,
    );
    // 5. External HTTP link + mention links (only external link counts)
    let link_old = channel_message(
        &keys,
        channel,
        9,
        "release notes at https://example.org/changelog",
        &[],
        -20,
    );
    // 6. Buzz message cross-link (counts as `link`) — newer than link_old
    let link_buzz = channel_message(
        &keys,
        channel,
        9,
        "see buzz://message?channel=11111111-1111-1111-1111-111111111111&id=abcd",
        &[],
        -10,
    );
    // 7. Only `#channel` and `@user` rich-composer mentions (must NOT count as `link`)
    let mention_only = channel_message(
        &keys,
        channel,
        9,
        "ping [@alice](buzz://profile/npub1abc) in [#general](buzz://channel/1111)",
        &[],
        -8,
    );
    // 8. Fenced code block containing a URL (counts as `code`, NOT `link`)
    let code_only = channel_message(
        &keys,
        channel,
        9,
        "run this:\n```bash\ncurl https://example.org/inside-code\n```",
        &[],
        -6,
    );
    // 9. Both external link AND fenced code block — newest link overall
    let link_and_code = channel_message(
        &keys,
        channel,
        9,
        "docs https://example.org/api\n```rust\nfn main() {}\n```",
        &[],
        -2,
    );

    for ev in [
        &plain,
        &img_msg,
        &vid_msg,
        &file_msg,
        &link_old,
        &link_buzz,
        &mention_only,
        &code_only,
        &link_and_code,
    ] {
        db.insert_event(Scope::Channel(community, channel), ev)
            .await
            .expect("insert");
    }

    let task = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );
    let wait_and_refresh = || async {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let active = buzz_db::search_index::active(db.pool())
                    .await
                    .expect("read active generation");
                let depth = search_outbox::depth(db.pool()).await.expect("outbox depth");
                if active.is_some() && depth == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the indexer drains the outbox");
        active_index(&db, &index)
            .await
            .refresh()
            .await
            .expect("refresh");
    };
    wait_and_refresh().await;

    let store = buzz_db::SearchStore::from_pool(db.pool().clone());
    let svc = SearchService::with_opensearch(store.clone(), index.clone())
        .with_index_registry(db.search_index_store());
    assert!(svc.supports_search_has().await);

    let run = |q: &str, has: Vec<SearchHas>| {
        let svc = svc.clone();
        let q = q.to_string();
        async move {
            let res = svc
                .search(&SearchQuery {
                    community,
                    q,
                    channel_scope: ChannelScope::Channels(vec![channel]),
                    kinds: Some(vec![9]),
                    authors: None,
                    since: None,
                    until: None,
                    page: 1,
                    per_page: 20,
                    mode: SearchMode::FullText,
                    sort: SearchSort::Relevance,
                    from: None,
                    has,
                })
                .await
                .expect("search");
            res.hits
                .into_iter()
                .map(|h| h.event_id)
                .collect::<Vec<[u8; 32]>>()
        }
    };

    // Single facet filters
    assert_eq!(
        run("", vec![SearchHas::Image]).await,
        vec![img_msg.id.to_bytes()]
    );
    assert_eq!(
        run("", vec![SearchHas::Video]).await,
        vec![vid_msg.id.to_bytes()]
    );
    assert_eq!(
        run("", vec![SearchHas::File]).await,
        vec![file_msg.id.to_bytes()]
    );

    // Grouped `has:media` matches both video (newer) and image (older), newest-first
    assert_eq!(
        run("", vec![SearchHas::Media]).await,
        vec![vid_msg.id.to_bytes(), img_msg.id.to_bytes()]
    );

    // Standalone textless `has:link` returns newest-first and excludes media URLs,
    // `#channel`/`@user` buzz:// mentions, and URLs inside fenced code blocks.
    assert_eq!(
        run("", vec![SearchHas::Link]).await,
        vec![
            link_and_code.id.to_bytes(),
            link_buzz.id.to_bytes(),
            link_old.id.to_bytes(),
        ]
    );

    // `has:code` matches both fenced code messages, newest-first
    assert_eq!(
        run("", vec![SearchHas::Code]).await,
        vec![link_and_code.id.to_bytes(), code_only.id.to_bytes()]
    );

    // Multi-filter AND: `has:link` + `has:code` matches only `link_and_code`
    assert_eq!(
        run("", vec![SearchHas::Link, SearchHas::Code]).await,
        vec![link_and_code.id.to_bytes()]
    );

    // Combined text + `has:` query: "release" matches plain, img_msg, link_old;
    // with `has:link` only `link_old` matches.
    assert_eq!(
        run("release", vec![SearchHas::Link]).await,
        vec![link_old.id.to_bytes()]
    );
    assert_eq!(
        run("release", vec![SearchHas::Media]).await,
        vec![img_msg.id.to_bytes()]
    );

    // Message edits update/clear `has` facets:
    // 1. Edit `img_msg` to remove its attachment (replace content & tags with plain text)
    let img_target_hex = img_msg.id.to_hex();
    let clear_img_edit = channel_message(
        &keys,
        channel,
        40003,
        "release screenshot removed",
        &[&["e", &img_target_hex]],
        -1,
    );
    db.insert_event(Scope::Channel(community, channel), &clear_img_edit)
        .await
        .expect("insert edit");
    // 2. Edit `plain` to add a fenced code block
    let plain_target_hex = plain.id.to_hex();
    let add_code_edit = channel_message(
        &keys,
        channel,
        40003,
        "updated with code:\n```rust\nprintln!(\"hi\");\n```",
        &[&["e", &plain_target_hex]],
        0,
    );
    db.insert_event(Scope::Channel(community, channel), &add_code_edit)
        .await
        .expect("insert edit");

    wait_and_refresh().await;

    // `img_msg` is no longer returned by `has:image`
    assert!(run("", vec![SearchHas::Image]).await.is_empty());
    // `plain` is now returned by `has:code` (oldest created_at, so last)
    assert_eq!(
        run("", vec![SearchHas::Code]).await,
        vec![
            link_and_code.id.to_bytes(),
            code_only.id.to_bytes(),
            plain.id.to_bytes(),
        ]
    );

    // Postgres-only SearchService refuses `has:` cleanly with Unsupported
    let pg_svc = SearchService::new(store);
    assert!(!pg_svc.supports_search_has().await);
    let err = pg_svc
        .search(&SearchQuery {
            community,
            q: String::new(),
            channel_scope: ChannelScope::Channels(vec![channel]),
            kinds: Some(vec![9]),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 20,
            mode: SearchMode::FullText,
            sort: SearchSort::Relevance,
            from: None,
            has: vec![SearchHas::Link],
        })
        .await
        .expect_err("Postgres must refuse search_has");
    assert!(
        matches!(err, SearchError::Unsupported(_)),
        "expected Unsupported, got {err:?}"
    );

    task.abort();
    index.delete().await.expect("delete index");
}
