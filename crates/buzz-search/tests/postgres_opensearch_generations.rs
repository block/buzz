//! OpenSearch index generations: the indexer never writes a recorded index
//! it cannot use (one of a mapping version this build does not support, or
//! one that was lost) and reports it, and an operator's `replace` and
//! `retire` move indexing to a new generation.
//!
//! Run locally with `just test-search`, or through `scripts/postgres-test-run.sh
//! -p buzz-search --tests` with OpenSearch at `BUZZ_TEST_OPENSEARCH_URL`
//! (default `http://localhost:9200`; `docker compose --profile search up -d opensearch`).

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::time::Duration;

use buzz_db::{search_outbox, Db, Scope};
use buzz_search::generations::{self, GenerationError, Retired};
use buzz_search::indexer::{Indexer, UNAVAILABLE_GAUGE};
use buzz_search::opensearch::{IndexSettings, OpenSearchConfig, SearchIndex, MAPPING_VERSION};
use buzz_search::target::{check_active_mapping_at_startup, StartupCheckError};
use buzz_search::SearchService;
use nostr::Keys;
use opensearch::indices::{IndicesCreateParts, IndicesGetSettingsParts};
use uuid::Uuid;

use opensearch_support::{
    active_index, find, generation_states, message, message_at, opensearch_url, raw_client,
    raw_exists, search, sync_db, sync_index, unsupported_version, wait_until_backfilled,
    wait_until_found, Bulk, Proxy,
};

/// A relay neither adopts, writes into nor searches the index behind the
/// alias when it has a mapping version the relay does not support: `ensure`,
/// which the indexer runs before every pass, refuses it and names the fix,
/// and a search fails. Once that index is deleted, `ensure` creates the
/// configured one and indexing resumes.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_unsupported_mapping_version_behind_the_alias_is_refused() {
    let db = sync_db().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let unsupported_index = format!("{prefix}messages-v{}", unsupported_version());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&unsupported_index))
        .body(serde_json::json!({
            // Fields a search reads, in another version's shape.
            "mappings": { "properties": {
                "content": { "type": "text" },
                "community": { "type": "keyword" },
                "event_id": { "type": "keyword" },
                "kind": { "type": "integer" },
                "created_at": { "type": "date", "format": "epoch_second" }
            } },
            "aliases": { format!("{prefix}messages"): {} }
        }))
        .send()
        .await
        .expect("create unsupported index");
    assert!(response.status_code().is_success());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    })
    .expect("client");

    let refused = index
        .ensure()
        .await
        .expect_err("an unsupported index is refused");
    assert!(
        refused.to_string().contains(&unsupported_index),
        "{refused}"
    );
    let community = search_suite::mk_community(db.pool(), "versioned.example").await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    search(&service, community, "versioned")
        .await
        .expect_err("a search does not read an unsupported index");

    raw_client()
        .indices()
        .delete(opensearch::indices::IndicesDeleteParts::Index(&[
            &unsupported_index,
        ]))
        .send()
        .await
        .expect("delete unsupported index");
    index.ensure().await.expect("create the configured index");
    db.insert_event(
        Scope::Home(community),
        &message(&Keys::generate(), "versioned"),
    )
    .await
    .expect("insert");
    Indexer::new(db.clone(), index.clone())
        .drain()
        .await
        .expect("drain");
    index.refresh().await.expect("refresh");
    assert_eq!(find(&service, community, "versioned").await.len(), 1);
    index.delete().await.expect("delete index");
}

/// Wait until the recorded active generation satisfies `done`.
async fn wait_for_generation(
    db: &Db,
    done: impl Fn(&buzz_db::search_index::IndexGeneration) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(generation) = buzz_db::search_index::active(db.pool())
                .await
                .expect("read generations")
            {
                if done(&generation) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the expected generation is recorded");
}

/// An unsupported active index: the indexer adopts an index of a mapping
/// version it does not support but never writes it, searches refuse it, it
/// reports the index unavailable, a blue/green `start` refuses it, and a
/// relay refuses to start on it unless the override is set. The
/// operator replaces it with a generation of this version, which the indexer
/// creates and backfills, then retires the old one; only a replaced
/// generation can be retired.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_unsupported_mapping_version_is_rebuilt_by_replace_and_retire() {
    let db = sync_db().await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let unsupported_index = format!("{prefix}messages-v{}", unsupported_version());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&unsupported_index))
        .body(serde_json::json!({
            "mappings": { "properties": {
                "content": { "type": "text" },
                "community": { "type": "keyword" },
                "event_id": { "type": "keyword" },
                "kind": { "type": "integer" },
                "created_at": { "type": "date", "format": "epoch_second" }
            } },
            "aliases": { format!("{prefix}messages"): {} }
        }))
        .send()
        .await
        .expect("create unsupported index");
    assert!(response.status_code().is_success());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        // Each generation the indexer creates gets the configured settings.
        index_settings: IndexSettings {
            shards: Some(2),
            replicas: Some(0),
            refresh_interval: "1s".into(),
        },
    })
    .expect("client");
    let community = search_suite::mk_community(db.pool(), "remapped.example").await;
    let keys = Keys::generate();
    for n in 0..3 {
        db.insert_event(
            Scope::Home(community),
            &message_at(&keys, &format!("remapword {n}"), -n),
        )
        .await
        .expect("insert");
    }
    // A relay starts while no generation is recorded.
    check_active_mapping_at_startup(&db.search_index_store(), false)
        .await
        .expect("no generation recorded");
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
    .with_index_registry(db.search_index_store());

    // Adopted, never written, refused by searches, and no blue/green build
    // can start from it.
    let unsupported = i32::try_from(unsupported_version()).expect("version");
    wait_for_generation(&db, |generation| generation.mapping_version == unsupported).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(search_outbox::depth(db.pool()).await.expect("depth") > 0);
    let refused = search(&service, community, "remapword")
        .await
        .expect_err("a search does not read an unsupported index");
    assert!(refused.to_string().contains("mapping version"), "{refused}");
    let refused = generations::start(&db, &index)
        .await
        .expect_err("a build cannot start beside an unsupported active index");
    assert!(
        matches!(&refused, GenerationError::Refused(message) if message.contains("mapping version")),
        "{refused}"
    );
    // A relay refuses to start on it, unless the override is set.
    let refused = check_active_mapping_at_startup(&db.search_index_store(), false)
        .await
        .expect_err("a relay does not start on an unsupported active index");
    assert!(
        matches!(&refused, StartupCheckError::UnsupportedActive(message) if message.contains(&unsupported_index)),
        "{refused}"
    );
    check_active_mapping_at_startup(&db.search_index_store(), true)
        .await
        .expect("the override starts the relay");

    // The active generation cannot be retired.
    let refused = generations::retire(&db, &index, 1)
        .await
        .expect_err("the active generation is never retired");
    assert!(matches!(refused, GenerationError::Refused(_)), "{refused}");
    assert_eq!(generation_states(&db).await, vec![(1, "active".into())]);

    // The operator replaces it: a generation of this version, created and
    // backfilled by the indexer. A repeated command changes nothing.
    let replacement = generations::replace(&db, &index, 1).await.expect("replace");
    assert_eq!(replacement.generation, 2);
    assert!(matches!(
        generations::replace(&db, &index, 1).await,
        Err(GenerationError::Refused(_))
    ));
    wait_until_found(&db, &index, &service, community, "remapword", 3).await;
    let rewound = active_index(&db, &index).await;
    assert!(rewound
        .index_name()
        .starts_with(&format!("{prefix}messages-v{MAPPING_VERSION}-g2-")));
    let settings: serde_json::Value = raw_client()
        .indices()
        .get_settings(IndicesGetSettingsParts::Index(&[rewound.index_name()]))
        .send()
        .await
        .expect("get settings")
        .json()
        .await
        .expect("settings body");
    let settings = &settings[rewound.index_name()]["settings"]["index"];
    assert_eq!(
        (
            &settings["number_of_shards"],
            &settings["number_of_replicas"],
            &settings["refresh_interval"],
        ),
        (
            &serde_json::json!("2"),
            &serde_json::json!("0"),
            &serde_json::json!("1s")
        ),
        "{settings}"
    );

    // Postgres is restored from before generation 2 was recorded, while the
    // cluster keeps generation 2's index, holding a message the restored
    // database never had. Replacing again hands out the number 2 again, but
    // new names: the index is built afresh, without that message.
    let stale = message(&keys, "remapword stale");
    db.insert_event(Scope::Home(community), &stale)
        .await
        .expect("insert");
    wait_until_found(&db, &index, &service, community, "remapword", 4).await;
    for sql in [
        "DELETE FROM events WHERE community_id = $1 AND id = $2",
        "DELETE FROM search_outbox WHERE community_id = $1 AND event_id = $2",
    ] {
        sqlx::query(sql)
            .bind(community.as_uuid())
            .bind(stale.id.to_bytes().as_slice())
            .execute(db.pool())
            .await
            .expect("rewind the message");
    }
    sqlx::query("DELETE FROM search_backfill WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("rewind backfill progress");
    for sql in [
        "DELETE FROM search_index_generations WHERE generation = 2",
        "UPDATE search_index_generations SET state = 'active' WHERE generation = 1",
    ] {
        sqlx::query(sql)
            .execute(db.pool())
            .await
            .expect("rewind the registry");
    }
    let replacement = generations::replace(&db, &index, 1).await.expect("replace");
    assert_eq!(replacement.generation, 2);
    assert_ne!(replacement.index_name, rewound.index_name());
    wait_until_found(&db, &index, &service, community, "remapword", 3).await;
    rewound.delete().await.expect("delete index");
    let active = active_index(&db, &index).await;
    assert_eq!(active.index_name(), replacement.index_name);
    assert_eq!(
        generation_states(&db).await,
        vec![(1, "retiring".into()), (2, "active".into())]
    );
    // Only the active generation decides whether a relay starts.
    check_active_mapping_at_startup(&db.search_index_store(), false)
        .await
        .expect("a retiring unsupported generation does not block startup");

    // Retiring the old one deletes its index, then marks it, even with its
    // write alias moved to another index. Community deletion then checks
    // only the indexes that remain, and every check passes.
    let decoy = format!("{prefix}decoy-{}", Uuid::new_v4().simple());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&decoy))
        .send()
        .await
        .expect("create decoy");
    assert!(response.status_code().is_success());
    let response = raw_client()
        .indices()
        .update_aliases()
        .body(serde_json::json!({ "actions": [
            { "remove": { "index": unsupported_index, "alias": format!("{unsupported_index}-write") } },
            { "add": { "index": decoy, "alias": format!("{unsupported_index}-write") } }
        ] }))
        .send()
        .await
        .expect("move alias");
    assert!(response.status_code().is_success());
    assert_eq!(
        generations::retire(&db, &index, 1).await.expect("retire"),
        Retired::Now
    );
    assert!(!raw_exists(&unsupported_index).await);
    assert_eq!(
        generation_states(&db).await,
        vec![(1, "retired".into()), (2, "active".into())]
    );
    let live = buzz_db::search_index::live(db.pool())
        .await
        .expect("live generations");
    assert_eq!(live.len(), 1);
    for generation in &live {
        index.at(generation).preflight().await.expect("preflight");
    }
    let response = raw_client()
        .indices()
        .delete(opensearch::indices::IndicesDeleteParts::Index(&[&decoy]))
        .send()
        .await
        .expect("delete decoy");
    assert!(response.status_code().is_success());
    assert_eq!(
        generations::retire(&db, &index, 1)
            .await
            .expect("retire again"),
        Retired::Already
    );
    indexer.abort();
    active.delete().await.expect("delete index");
}

/// The index from before generations, `{prefix}messages-v4`, is searched
/// until the indexer records it, and then kept as generation 1 at version 4.
/// A recorded index that is lost, whether gone or created again under its
/// old name by a relay from before generations (with only the alias
/// `{prefix}messages`), is never recreated or replaced by the indexer: it
/// reports the index unavailable and keeps the rows queued. Once the
/// operator replaces it, the new generation is created at the newest
/// version and backfilled, the gauge clears, and the old relay's own check
/// (the alias pointing only at its index) fails, so it stops writing.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_lost_index_is_reported_until_an_operator_replaces_it() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    // The test runtime has one thread, so the spawned indexer records here.
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let unavailable = || {
        scrape.render().lines().find_map(|line| {
            line.strip_prefix(&format!("{UNAVAILABLE_GAUGE} "))
                .map(str::to_owned)
        })
    };
    let gauge_reads = |expected: &'static str| {
        let unavailable = &unavailable;
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while unavailable().as_deref() != Some(expected) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{UNAVAILABLE_GAUGE} reads {expected}"));
        }
    };

    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let community = search_suite::mk_community(db.pool(), "takeover.example").await;
    let keys = Keys::generate();
    for n in 0..3 {
        db.insert_event(
            Scope::Home(community),
            &message_at(&keys, &format!("takeword {n}"), -n),
        )
        .await
        .expect("insert");
    }
    let start = || {
        tokio::spawn(
            Indexer::new(db.clone(), index.clone())
                .with_new_index_settle(Duration::ZERO)
                .run(),
        )
    };
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    )
    .with_index_registry(db.search_index_store());
    // The name relays from before generations gave the index, whatever
    // this build's newest mapping version.
    let legacy = format!("{prefix}messages-v4");
    assert_eq!(index.index_name(), legacy);
    // Until the indexer records it, searches read it by that name.
    assert!(search(&service, community, "takeword")
        .await
        .expect("a search before the index is recorded")
        .hits
        .is_empty());
    let indexer = start();
    wait_until_found(&db, &index, &service, community, "takeword", 3).await;
    gauge_reads("0").await;
    let adopted = buzz_db::search_index::active(db.pool())
        .await
        .expect("read generations")
        .expect("the indexer recorded the index");
    assert_eq!(
        (adopted.index_name.as_str(), adopted.mapping_version),
        (legacy.as_str(), 4)
    );

    // Its write alias moved to another index: reported, and new writes stay
    // queued until it points back.
    let write_alias = format!("{legacy}-write");
    let decoy = format!("{prefix}decoy-{}", Uuid::new_v4().simple());
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&decoy))
        .send()
        .await
        .expect("create decoy");
    assert!(response.status_code().is_success());
    let move_alias = |from: String, to: String| {
        let write_alias = write_alias.clone();
        async move {
            let response = raw_client()
                .indices()
                .update_aliases()
                .body(serde_json::json!({ "actions": [
                    { "remove": { "index": from, "alias": write_alias } },
                    { "add": { "index": to, "alias": write_alias } }
                ] }))
                .send()
                .await
                .expect("move alias");
            assert!(response.status_code().is_success());
        }
    };
    move_alias(legacy.clone(), decoy.clone()).await;
    db.insert_event(Scope::Home(community), &message(&keys, "takeword moved"))
        .await
        .expect("insert");
    gauge_reads("1").await;
    assert!(search_outbox::depth(db.pool()).await.expect("depth") > 0);
    move_alias(decoy.clone(), legacy.clone()).await;
    wait_until_found(&db, &index, &service, community, "takeword", 4).await;
    gauge_reads("0").await;
    let response = raw_client()
        .indices()
        .delete(opensearch::indices::IndicesDeleteParts::Index(&[&decoy]))
        .send()
        .await
        .expect("delete decoy");
    assert!(response.status_code().is_success());

    // Gone: reported, never recreated, and new writes stay queued.
    index.delete().await.expect("delete index");
    db.insert_event(Scope::Home(community), &message(&keys, "takeword late"))
        .await
        .expect("insert");
    gauge_reads("1").await;
    assert!(!raw_exists(&legacy).await);
    assert!(search_outbox::depth(db.pool()).await.expect("depth") > 0);
    assert_eq!(generation_states(&db).await, vec![(1, "active".into())]);
    indexer.abort();
    let _ = indexer.await;

    // What a relay from before generations does with a missing index: the
    // indexer still never takes it back.
    assert!(index.ensure().await.expect("create as an old relay would"));
    assert_eq!(
        index.legacy_target().await.expect("alias"),
        Some(legacy.clone())
    );
    let indexer = start();
    tokio::time::sleep(Duration::from_secs(1)).await;
    gauge_reads("1").await;
    assert!(search_outbox::depth(db.pool()).await.expect("depth") > 0);
    assert_eq!(generation_states(&db).await, vec![(1, "active".into())]);

    // The operator replaces it.
    generations::replace(&db, &index, 1).await.expect("replace");
    wait_until_found(&db, &index, &service, community, "takeword", 5).await;
    gauge_reads("0").await;
    let active = active_index(&db, &index).await;
    assert!(active
        .index_name()
        .starts_with(&format!("{prefix}messages-v{MAPPING_VERSION}-g2-")));
    // `{prefix}messages` now points at both indexes, which a relay from
    // before generations refuses.
    let refused = index
        .legacy_target()
        .await
        .expect_err("the alias points at more than the old index");
    assert!(
        refused
            .to_string()
            .contains(&active.index_name().to_string()),
        "{refused}"
    );
    assert_eq!(
        generations::retire(&db, &index, 1).await.expect("retire"),
        Retired::Now
    );
    assert!(!raw_exists(&legacy).await);
    assert_eq!(
        generation_states(&db).await,
        vec![(1, "retired".into()), (2, "active".into())]
    );
    indexer.abort();
    active.delete().await.expect("delete index");
}

/// A busy queue cannot keep the lease holder writing a generation an
/// operator has replaced: a pass stops claiming batches once its drain
/// budget is spent, and the next pass creates the new generation. The proxy
/// holds the first bulk request while the operator replaces generation 1,
/// with more rows queued behind it.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn a_busy_drain_yields_to_a_replaced_generation() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
    let proxy = Proxy::start().await;
    let community = search_suite::mk_community(db.pool(), "busy.example").await;
    let keys = Keys::generate();
    db.insert_event(Scope::Home(community), &message_at(&keys, "busyword 0", 0))
        .await
        .expect("insert");
    let indexer = tokio::spawn(
        Indexer::new(db.clone(), proxy.index(&prefix))
            .with_new_index_settle(Duration::ZERO)
            .with_batch_size(1)
            .with_pass_drain_budget(Duration::from_millis(100))
            .run(),
    );
    wait_until_backfilled(&db, &index, community, 1).await;
    let first = active_index(&db, &index).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while search_outbox::depth(db.pool()).await.expect("depth") > 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the backfill drains");

    let (arrived_tx, arrived) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    proxy
        .set(Bulk::Hold {
            arrived: arrived_tx,
            release: release_rx,
        })
        .await;
    for n in 1..=5 {
        db.insert_event(
            Scope::Home(community),
            &message_at(&keys, &format!("busyword {n}"), -n),
        )
        .await
        .expect("insert");
    }
    tokio::time::timeout(Duration::from_secs(30), arrived)
        .await
        .expect("the first queued batch reaches the cluster")
        .expect("held");
    generations::replace(&db, &index, 1).await.expect("replace");
    // A slow bulk request: the pass's drain budget runs out while it is held.
    tokio::time::sleep(Duration::from_millis(300)).await;
    release.send(()).expect("release the batch");

    // Generation 2 gets every message; generation 1 only the one it had
    // and the batch already in flight.
    wait_until_backfilled(&db, &index, community, 6).await;
    first.refresh().await.expect("refresh generation 1");
    assert_eq!(
        first
            .count_community_documents(community)
            .await
            .expect("count generation 1"),
        2
    );
    indexer.abort();
    let _ = indexer.await;
    active_index(&db, &index)
        .await
        .delete()
        .await
        .expect("delete generation 2");
    first.delete().await.expect("delete generation 1");
}
