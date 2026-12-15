//! The blue/green rebuild commands end to end: `start`, live writes to both
//! generations, `promote`, `retire` and `abort`, at one mapping version and
//! across a mapping change, through the indexer and real searches.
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

use buzz_core::CommunityId;
use buzz_db::{search_outbox, Db, Scope};
use buzz_search::generations::{self, GenerationError, Retired};
use buzz_search::indexer::Indexer;
use buzz_search::opensearch::{
    supports_mapping_version, OpenSearchConfig, SearchIndex, MAPPING_VERSION,
    PRE_GENERATIONS_MAPPING_VERSION, TEST_MAPPING_VERSION,
};
use buzz_search::SearchService;
use nostr::{Event, Keys};
use opensearch::indices::IndicesCreateParts;
use opensearch::GetParts;
use uuid::Uuid;

use opensearch_support::{
    channel, channel_message, delete, document_of, find, fixed_backend, message, message_at,
    next_version, opensearch_url, raw_client, raw_exists, search, sync_db, unsupported_version,
    Create, Proxy,
};

/// Helper: bootstrap a clean active generation 1 with a completed backfill,
/// returning `(base, gen1, indexer)`.
async fn bootstrap_bluegreen_active(
    db: &Db,
) -> (SearchIndex, buzz_db::search_index::IndexGeneration, Indexer) {
    bootstrap_bluegreen_active_at(db, MAPPING_VERSION as i32).await
}

/// [`bootstrap_bluegreen_active`] with generation 1 at mapping `version`.
async fn bootstrap_bluegreen_active_at(
    db: &Db,
    version: i32,
) -> (SearchIndex, buzz_db::search_index::IndexGeneration, Indexer) {
    sqlx::query("DELETE FROM search_index_generations")
        .execute(db.pool())
        .await
        .expect("clear generations");
    sqlx::query("DELETE FROM search_backfill")
        .execute(db.pool())
        .await
        .expect("clear backfill");
    sqlx::query("DELETE FROM search_outbox")
        .execute(db.pool())
        .await
        .expect("clear outbox");

    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
        index_settings: Default::default(),
    })
    .expect("OpenSearch client");
    let names1 = if version == MAPPING_VERSION as i32 {
        base.generation_names(1)
    } else {
        // `generation_names` names only the newest version's generations.
        let index_name = format!("{prefix}messages-v{version}-g1-{}", Uuid::new_v4().simple());
        buzz_db::search_index::GenerationNames {
            write_alias: format!("{index_name}-write"),
            index_name,
        }
    };
    let gen1 = db
        .search_index_store()
        .register_first(names1, version, false)
        .await
        .expect("register gen 1");
    let idx1 = base.at(&gen1);
    idx1.ensure().await.expect("create gen 1 index");
    db.search_index_store()
        .mark_created(1)
        .await
        .expect("mark gen 1 created");

    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    // Complete backfill & drain for gen 1 across all active communities.
    while db
        .search_outbox_store()
        .backfill_remaining(1)
        .await
        .expect("remaining")
        > 0
    {
        indexer.backfill().await.expect("backfill gen 1");
        indexer.drain().await.expect("drain gen 1");
    }
    (base, gen1, indexer)
}

/// Full zero-downtime blue/green lifecycle at one mapping version.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_start_live_dual_write_promote_and_retire_drain_window() {
    bluegreen_lifecycle(MAPPING_VERSION as i32).await;
}

/// The same lifecycle changing the mapping: the active generation has the
/// test-only mapping (the `N-1` version), and the build is at the newest. Each
/// generation gets every write in its own document shape, and searches
/// succeed on either side of `promote`.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_mapping_change_writes_each_generation_in_its_own_shape() {
    bluegreen_lifecycle(TEST_MAPPING_VERSION).await;
}

/// The move a deployment at mapping version 4 makes to version 5: the
/// version 4 generation keeps message text out of `_source`, the version 5
/// one stores it, and searches return the same hits before and after
/// `promote`.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_moves_a_version_4_deployment_to_version_5() {
    assert!(supports_mapping_version(4));
    bluegreen_lifecycle(4).await;
}

/// The stored source of `event`'s document in `index`.
async fn stored_source(
    index: &SearchIndex,
    community: CommunityId,
    event: &Event,
) -> serde_json::Value {
    let response = raw_client()
        .get(GetParts::IndexId(
            index.index_name(),
            &format!("{}:{}", community.as_uuid(), event.id.to_hex()),
        ))
        .send()
        .await
        .expect("get document");
    let document: serde_json::Value = response.json().await.expect("document body");
    assert_eq!(document["found"], true, "{document}");
    document["_source"].clone()
}

/// Whether a document of mapping `version` keeps its message text
/// (`content`) in `_source`: from version 5 on. Version 4 and the test-only
/// mapping leave it out.
fn keeps_content(version: i32) -> bool {
    version >= 5 && version != TEST_MAPPING_VERSION
}

/// The time field a document of mapping `version` carries, and one only the
/// other mapping carries.
fn shape_fields(version: i32) -> (&'static str, &'static str) {
    if version == TEST_MAPPING_VERSION {
        ("sent_at", "created_at")
    } else {
        ("created_at", "sent_at")
    }
}

/// Zero-downtime blue/green lifecycle from an active generation at mapping
/// `active_version` to a build at the newest version:
/// - `start` refuses while active backfill is incomplete, then succeeds once complete.
/// - `start` refuses a second time and `replace` refuses while building exists.
/// - Live searches on `active` succeed with zero errors throughout the build.
/// - Live inserts, edits, and deletes during the build reach BOTH `active` and `building`.
/// - Each generation stores its documents in its own shape, with or without the message text.
/// - `promote` atomically switches `active -> retiring`, `building -> active` with `promoted_at`.
/// - `SearchService` switches reads to the promoted generation within `CACHE_AGE` (5s), and
///   returns the same hits from it as from the demoted one.
/// - `retire` refuses during the 65s drain window, then succeeds once the window has elapsed.
async fn bluegreen_lifecycle(active_version: i32) {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let indexed = |series: &str| -> u64 {
        scrape
            .render()
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .map_or(0, |value| {
                value.parse::<f64>().expect("metric value") as u64
            })
    };
    let indexed_counts = || {
        [
            "buzz_search_indexed_documents_total{op=\"write\"}",
            "buzz_search_indexed_documents_total{op=\"remove\"}",
            "buzz_search_building_indexed_documents_total{op=\"write\"}",
            "buzz_search_building_indexed_documents_total{op=\"remove\"}",
        ]
        .map(indexed)
    };

    let db = sync_db().await;
    let community = search_suite::mk_community(
        db.pool(),
        &format!("bluegreen-lifecycle-v{active_version}.example"),
    )
    .await;
    let keys = Keys::generate();
    let ch = channel(&db, community, &keys).await;

    // Seed initial messages before gen 1 is created.
    let pre1 = channel_message(&keys, ch, 9, "bluegreenpreexisting alpha", &[], -30);
    let pre2 = channel_message(&keys, ch, 9, "bluegreenpreexisting beta", &[], -20);
    db.insert_event(Scope::Channel(community, ch), &pre1)
        .await
        .expect("insert pre1");
    db.insert_event(Scope::Channel(community, ch), &pre2)
        .await
        .expect("insert pre2");

    let (base, gen1, indexer) = bootstrap_bluegreen_active_at(&db, active_version).await;
    let idx1 = base.at(&gen1);
    idx1.refresh().await.expect("refresh gen 1");

    // Verify `start` refuses if active's backfill is incomplete.
    sqlx::query("DELETE FROM search_backfill WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("clear community backfill");
    let err = generations::start(&db, &base)
        .await
        .expect_err("start must refuse when active backfill is incomplete");
    assert!(matches!(err, GenerationError::Refused(_)));

    // Restore gen 1 backfill to complete.
    indexer.backfill().await.expect("backfill gen 1");
    indexer.drain().await.expect("drain gen 1");
    assert_eq!(
        db.search_outbox_store()
            .backfill_remaining(1)
            .await
            .expect("remaining"),
        0
    );

    // Start blue/green rebuild -> gen 2 `building`.
    let gen2 = generations::start(&db, &base)
        .await
        .expect("start building gen 2");
    assert_eq!(gen2.generation, 2);
    assert_eq!(gen2.state, buzz_db::search_index::IndexState::Building);
    assert_eq!(gen2.mapping_version, MAPPING_VERSION as i32);

    // Second `start` and `replace` while building exists both refuse.
    assert!(matches!(
        generations::start(&db, &base).await,
        Err(GenerationError::Refused(_))
    ));
    assert!(matches!(
        generations::replace(&db, &base, 1).await,
        Err(GenerationError::Refused(_))
    ));

    // Create a SearchService using the recorded active generation (gen 1).
    let svc = SearchService::with_opensearch_switch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        base.clone(),
        fixed_backend(buzz_search::BackendSetting::OpenSearch),
    )
    .with_index_registry(db.search_index_store());
    assert_eq!(
        find(&svc, community, "bluegreenpreexisting").await.len(),
        2,
        "active gen 1 keeps serving searches while gen 2 is building"
    );

    // Run the indexer task so it creates gen 2, backfills it, and dual-writes live events.
    let before_backfill = indexed_counts();
    let task = tokio::spawn(indexer.clone().run());

    // Wait for gen 2 to be created and backfilled.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let g2 = db.search_index_store().get(2).await.expect("get gen 2");
            let rem = db
                .search_outbox_store()
                .backfill_remaining(2)
                .await
                .expect("remaining");
            let ready = db
                .search_outbox_store()
                .promote_readiness(2)
                .await
                .expect("readiness");
            if g2.is_some_and(|g| g.created_age.is_some()) && rem == 0 && ready.building_queued == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("indexer created and backfilled gen 2");

    // The backfill counts every document it put in gen 2 on the building
    // counter alone. The indexer task counts a batch after its commit, so wait
    // for the counts to settle; on a timeout the assertions report them.
    let idx2 = base.at(&gen2);
    idx2.refresh().await.expect("refresh gen 2");
    let backfilled = idx2.count_documents().await.expect("count gen 2");
    let backfill_deltas = || {
        let now = indexed_counts();
        [0, 1, 2, 3].map(|i| now[i] - before_backfill[i])
    };
    let _ = tokio::time::timeout(Duration::from_secs(15), async {
        while backfill_deltas() != [0, 0, backfilled, 0] {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(backfilled >= 2, "gen 2 holds the stored messages");
    assert_eq!(
        backfill_deltas(),
        [0, 0, backfilled, 0],
        "the backfill counts gen 2's documents on the building counter only"
    );
    let before = indexed_counts();

    // Live insert, edit, and delete during the build.
    let live_insert = channel_message(&keys, ch, 9, "liveinsertduringbuild", &[], -5);
    let live_to_edit = channel_message(&keys, ch, 9, "beforeeditduringbuild", &[], -4);
    let live_to_delete = channel_message(&keys, ch, 9, "livedeleteduringbuild", &[], -3);
    for ev in [&live_insert, &live_to_edit, &live_to_delete] {
        db.insert_event(Scope::Channel(community, ch), ev)
            .await
            .expect("insert live event");
    }
    // Edit `live_to_edit` via kind 40003.
    let target = live_to_edit.id.to_hex();
    let edit_ev = channel_message(
        &keys,
        ch,
        40003,
        "aftereditduringbuild",
        &[&["e", &target]],
        -2,
    );
    db.insert_event(Scope::Channel(community, ch), &edit_ev)
        .await
        .expect("apply live edit");
    // Delete `live_to_delete`.
    delete(&db, community, &keys, ch, &live_to_delete).await;

    // Wait for outbox to drain to both gen 1 and gen 2.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let depth = search_outbox::depth(db.pool()).await.expect("depth");
            if depth == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("live insert/edit/delete drained to both generations");
    // Each dual-written document is counted once for `active` and once for
    // `building`, never twice on the `active` series. The indexer task counts
    // a batch after its commit, so wait for the counts to settle; on a timeout
    // the assertions below report what was counted.
    let deltas = || {
        let after = indexed_counts();
        [0, 1, 2, 3].map(|i| after[i] - before[i])
    };
    let _ = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let [active_written, active_removed, building_written, building_removed] = deltas();
            if active_written > 0
                && active_removed > 0
                && (building_written, building_removed) == (active_written, active_removed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    task.abort();
    let after = indexed_counts();
    let [active_written, active_removed, building_written, building_removed] = deltas();
    assert!(
        active_written > 0 && active_removed > 0,
        "the live writes and delete reach active: {after:?} after {before:?}"
    );
    assert_eq!(
        (building_written, building_removed),
        (active_written, active_removed),
        "building counts the same live writes and delete as active"
    );

    // Verify BOTH gen 1 and gen 2 have the exact same state for pre-existing,
    // live insert, live edit (new text, not old), and live delete (absent).
    idx1.refresh().await.expect("refresh gen 1");
    idx2.refresh().await.expect("refresh gen 2");
    for (label, idx, version) in [
        ("gen 1 (active)", &idx1, gen1.mapping_version),
        ("gen 2 (building)", &idx2, gen2.mapping_version),
    ] {
        // Under `dynamic: strict`, each index accepts only its own shape.
        let (own, other) = shape_fields(version);
        for (event, text) in [
            (&pre1, pre1.content.as_str()),
            (&live_insert, live_insert.content.as_str()),
            (&live_to_edit, "aftereditduringbuild"),
        ] {
            let source = stored_source(idx, community, event).await;
            assert!(source.get(own).is_some(), "{label}: {source}");
            assert!(source.get(other).is_none(), "{label}: {source}");
            if keeps_content(version) {
                assert_eq!(source["content"], text, "{label}: {source}");
            } else {
                assert!(source.get("content").is_none(), "{label}: {source}");
            }
        }
        let s = SearchService::with_opensearch(
            buzz_db::SearchStore::from_pool(db.pool().clone()),
            idx.clone(),
        );
        assert_eq!(
            find(&s, community, "bluegreenpreexisting").await.len(),
            2,
            "{label}: pre-existing docs"
        );
        assert_eq!(
            find(&s, community, "liveinsertduringbuild").await,
            vec![*live_insert.id.as_bytes()],
            "{label}: live insert"
        );
        assert_eq!(
            find(&s, community, "aftereditduringbuild").await,
            vec![*live_to_edit.id.as_bytes()],
            "{label}: live edit new text"
        );
        assert_eq!(
            find(&s, community, "beforeeditduringbuild").await,
            Vec::<[u8; 32]>::new(),
            "{label}: live edit old text gone"
        );
        assert_eq!(
            find(&s, community, "livedeleteduringbuild").await,
            Vec::<[u8; 32]>::new(),
            "{label}: live delete absent"
        );
    }

    // What searches return from gen 1, to compare with gen 2 after promote.
    let queries = [
        "bluegreenpreexisting",
        "liveinsertduringbuild",
        "aftereditduringbuild",
    ];
    let mut before_promote = Vec::new();
    for q in queries {
        before_promote.push(find(&svc, community, q).await);
    }
    assert!(before_promote.iter().all(|hits| !hits.is_empty()));

    // Promote gen 2 with all guards enabled.
    let report = generations::promote(&db, &base, 2, generations::PromoteOptions::default())
        .await
        .expect("promote gen 2");
    assert_eq!(report.demoted, 1);
    assert_eq!(report.active.generation, 2);
    assert_eq!(
        report.active.state,
        buzz_db::search_index::IndexState::Active
    );
    assert!(report.active.promoted_age.is_some());
    let parity = report.parity.expect("parity counts");
    assert_eq!(parity.active_docs, parity.building_docs);
    assert!(parity.building_docs >= 4);

    // Verify SearchService converges to gen 2 within CACHE_AGE (5s) with no failed searches.
    // Delete a sentinel only from gen 1? No — insert a doc directly into gen 2?
    // Even simpler: live write after promote goes only to gen 2 (gen 1 is retiring),
    // and SearchService finds it once its 5s cache refreshes.
    let post_promote = message_at(&keys, "postpromotesentinel", 0);
    db.insert_event(Scope::Home(community), &post_promote)
        .await
        .expect("insert post_promote");
    indexer.drain().await.expect("drain post_promote");
    idx2.refresh().await.expect("refresh gen 2");

    tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let hits = find(&svc, community, "postpromotesentinel").await;
            if hits == vec![*post_promote.id.as_bytes()] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("SearchService switched reads to promoted gen 2 within CACHE_AGE");
    for (q, before) in queries.into_iter().zip(&before_promote) {
        assert_eq!(
            &find(&svc, community, q).await,
            before,
            "{q}: gen 2 returns what gen 1 did"
        );
    }

    // `retire` must refuse gen 1 immediately because the 65s drain window has not elapsed.
    let err = generations::retire(&db, &base, 1, false)
        .await
        .expect_err("retire must refuse before 65s drain window");
    assert!(
        matches!(&err, GenerationError::Refused(msg) if msg.contains("drain window")),
        "expected drain window refusal, got: {err}"
    );
    assert!(
        raw_exists(idx1.index_name()).await,
        "refused retire must not delete gen 1"
    );

    // Backdate gen 2's promoted_at past the 65s drain window on the Postgres clock,
    // then confirm `retire` deletes gen 1 and marks it retired.
    sqlx::query(
        "UPDATE search_index_generations SET promoted_at = now() - interval '66 seconds' \
         WHERE generation = 2",
    )
    .execute(db.pool())
    .await
    .expect("backdate promoted_at");

    assert_eq!(
        generations::retire(&db, &base, 1, false)
            .await
            .expect("retire after drain window"),
        Retired::Now
    );
    assert!(!raw_exists(idx1.index_name()).await);
    assert_eq!(
        db.search_index_store()
            .get(1)
            .await
            .expect("get gen 1")
            .expect("row")
            .state,
        buzz_db::search_index::IndexState::Retired
    );

    idx2.delete().await.expect("cleanup gen 2");
}

/// Record generation `generation` in `state` at mapping `version`, with an
/// index of its own on the cluster under `prefix` that holds `event`'s
/// document in a shape of its own: only `community` and `event_id`, which
/// every mapping keeps, are the same.
async fn record_foreign_generation(
    db: &Db,
    prefix: &str,
    generation: i64,
    state: &str,
    version: i32,
    community: CommunityId,
    event: &Event,
) -> buzz_db::search_index::IndexGeneration {
    let index_name = format!(
        "{prefix}messages-v{version}-g{generation}-{}",
        Uuid::new_v4().simple()
    );
    let write_alias = format!("{index_name}-write");
    let response = raw_client()
        .indices()
        .create(IndicesCreateParts::Index(&index_name))
        .body(serde_json::json!({
            "mappings": { "dynamic": "strict", "properties": {
                "community": { "type": "keyword" },
                "event_id": { "type": "keyword" },
                "words": { "type": "text" }
            } },
            "aliases": { write_alias.clone(): {} }
        }))
        .send()
        .await
        .expect("create foreign index");
    assert!(response.status_code().is_success());
    let response = raw_client()
        .index(opensearch::IndexParts::IndexId(
            &index_name,
            &format!("{}:{}", community.as_uuid(), event.id.to_hex()),
        ))
        .refresh(opensearch::params::Refresh::True)
        .body(serde_json::json!({
            "community": community.as_uuid().to_string(),
            "event_id": event.id.to_hex(),
            "words": event.content,
        }))
        .send()
        .await
        .expect("index foreign document");
    assert!(response.status_code().is_success());
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES ($1, $2, $3, $4, $5, now())",
    )
    .bind(generation)
    .bind(&index_name)
    .bind(&write_alias)
    .bind(version)
    .bind(state)
    .execute(db.pool())
    .await
    .expect("record foreign generation");
    db.search_index_store()
        .get(generation)
        .await
        .expect("read generation")
        .expect("recorded")
}

/// A generation of a mapping version this build does not support, as a
/// newer release records, is never searched or written with documents, and
/// `promote` refuses it. Counting, deleting by id, `abort` and `retire` need
/// no document shape and work on it, so an operator can always clear it.
/// (Community purge on such a generation is checked in `buzz-deletion`.)
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn an_unsupported_generation_is_aborted_and_retired_but_never_searched_or_written() {
    let db = sync_db().await;
    let (base, gen1, _indexer) = bootstrap_bluegreen_active(&db).await;
    let prefix = base
        .index_name()
        .strip_suffix(&format!("messages-v{PRE_GENERATIONS_MAPPING_VERSION}"))
        .expect("configured index name")
        .to_string();
    let community = search_suite::mk_community(
        db.pool(),
        &format!("unsupported-{}.example", Uuid::new_v4().simple()),
    )
    .await;
    let version = i32::try_from(unsupported_version()).expect("version");
    let event = message(&Keys::generate(), "unsupportedword");
    let building =
        record_foreign_generation(&db, &prefix, 2, "building", version, community, &event).await;
    let foreign = base.at(&building);

    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        foreign.clone(),
    );
    let refused = search(&service, community, "unsupportedword")
        .await
        .expect_err("an unsupported index is never searched");
    assert!(refused.to_string().contains("mapping version"), "{refused}");
    let document = document_of(&event, Uuid::new_v4(), "unsupportedword");
    let refused = foreign
        .write(community, &[document], &[], next_version(&db).await)
        .await
        .expect_err("documents are never written to an unsupported index");
    assert!(refused.to_string().contains("mapping version"), "{refused}");
    let refused = generations::promote(&db, &base, 2, generations::PromoteOptions::default())
        .await
        .expect_err("an unsupported generation is never promoted");
    assert!(
        matches!(&refused, GenerationError::Refused(message) if message.contains("mapping version")),
        "{refused}"
    );

    assert_eq!(foreign.count_documents().await.expect("count"), 1);
    let outcome = foreign
        .write(
            community,
            &[],
            &[*event.id.as_bytes()],
            next_version(&db).await,
        )
        .await
        .expect("delete by id");
    assert!(
        outcome.failed.is_empty() && outcome.rejected.is_empty(),
        "{outcome:?}"
    );
    foreign.refresh().await.expect("refresh");
    assert_eq!(
        foreign
            .count_community_documents(community)
            .await
            .expect("count community"),
        0
    );

    generations::abort(&db, &base, 2).await.expect("abort");
    assert!(!raw_exists(&building.index_name).await);

    let retiring =
        record_foreign_generation(&db, &prefix, 3, "retiring", version, community, &event).await;
    assert_eq!(
        generations::retire(&db, &base, 3, false)
            .await
            .expect("retire"),
        Retired::Now
    );
    assert!(!raw_exists(&retiring.index_name).await);
    base.at(&gen1).delete().await.expect("cleanup gen 1");
}

/// `abort` deletes the building index, marks it retired, restores
/// `search_backfill` to `active` as complete so `active` is NOT re-backfilled,
/// and leaves `active` untouched.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_abort_deletes_building_without_rebackfilling_active() {
    let db = sync_db().await;
    let community = search_suite::mk_community(db.pool(), "bluegreen-abort.example").await;
    let keys = Keys::generate();
    let msg = message_at(&keys, "abortkeepsactiveintact", -20);
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert msg");

    let (base, gen1, indexer) = bootstrap_bluegreen_active(&db).await;
    let idx1 = base.at(&gen1);
    idx1.refresh().await.expect("refresh gen 1");

    let gen2 = generations::start(&db, &base).await.expect("start gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");
    db.search_index_store()
        .mark_created(2)
        .await
        .expect("mark gen 2 created");

    // Backfill gen 2 (leaving search_backfill pointing at gen 2 and outbox
    // rows tagged with gen 2).
    let queued = indexer.backfill().await.expect("backfill gen 2");
    assert!(queued >= 1);

    // Abort gen 2 without draining its tagged outbox rows first.
    let active = generations::abort(&db, &base, 2)
        .await
        .expect("abort gen 2");
    assert_eq!(active, 1);
    assert!(!raw_exists(idx2.index_name()).await);
    assert_eq!(
        db.search_index_store()
            .get(2)
            .await
            .expect("get gen 2")
            .expect("row")
            .state,
        buzz_db::search_index::IndexState::Retired
    );

    // `active` backfill must still be complete (0 remaining) and running
    // `indexer.backfill()` must queue 0 rows.
    assert_eq!(
        db.search_outbox_store()
            .backfill_remaining(1)
            .await
            .expect("remaining gen 1"),
        0
    );
    assert_eq!(
        indexer.backfill().await.expect("backfill after abort"),
        0,
        "abort must not trigger a re-backfill of active"
    );

    // Draining drops the leftover gen-2-tagged outbox rows cleanly without
    // writing to gen 1 or failing.
    indexer
        .drain()
        .await
        .expect("drain drops retired gen 2 rows");
    assert_eq!(search_outbox::depth(db.pool()).await.expect("depth"), 0);

    // Active gen 1 still serves the original message.
    let svc = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    assert_eq!(
        find(&svc, community, "abortkeepsactiveintact").await,
        vec![*msg.id.as_bytes()]
    );

    idx1.delete().await.expect("cleanup gen 1");
}

/// Every `promote` guard refuses when violated and honors its explicit
/// override; parked `NULL` rows from before `start` do not block; parity
/// passes under small refresh lag and fails when a seeded share is missing.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_promote_guards_and_overrides() {
    let db = sync_db().await;
    let community = search_suite::mk_community(db.pool(), "bluegreen-guards.example").await;
    let keys = Keys::generate();

    // Seed 25 messages so parity tolerance (max(1%, 10) = 10) is meaningful.
    let mut events = Vec::new();
    for i in 0..25 {
        let ev = message_at(&keys, &format!("parityguarddoc number{i}"), -(30 + i));
        db.insert_event(Scope::Home(community), &ev)
            .await
            .expect("insert");
        events.push(ev);
    }

    let (base, gen1, indexer) = bootstrap_bluegreen_active(&db).await;
    let idx1 = base.at(&gen1);
    idx1.refresh().await.expect("refresh gen 1");

    // Start gen 2 (not yet created).
    let gen2 = generations::start(&db, &base).await.expect("start gen 2");
    let idx2 = base.at(&gen2);

    // Guard 1a: uncreated building index -> refused.
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("not been created")
    ));

    // Create gen 2, mark created, but do NOT backfill yet -> Guard 1b refuses.
    idx2.ensure().await.expect("create gen 2");
    db.search_index_store()
        .mark_created(2)
        .await
        .expect("mark created");
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("left to backfill")
    ));
    // Override `--skip-backfill-check` bypasses Guard 1b and reaches Guard 4
    // (empty building index while active has 25 docs).
    assert!(matches!(
        generations::promote(
            &db,
            &base,
            2,
            generations::PromoteOptions {
                skip_backfill_check: true,
                ..generations::PromoteOptions::default()
            },
        )
        .await,
        Err(GenerationError::Refused(ref m)) if m.contains("is empty while active generation 1 has 25 documents")
    ));

    // Backfill gen 2 (queues tagged rows) without draining -> Guard 2a refuses.
    indexer.backfill().await.expect("backfill gen 2");
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("unparked outbox rows")
    ));
    // Override `--skip-outbox-check` bypasses Guard 2a and reaches Guard 4.
    assert!(matches!(
        generations::promote(
            &db,
            &base,
            2,
            generations::PromoteOptions {
                skip_outbox_check: true,
                ..generations::PromoteOptions::default()
            },
        )
        .await,
        Err(GenerationError::Refused(ref m)) if m.contains("is empty while active generation 1 has 25 documents")
    ));

    // Drain gen 2 so all 25 docs are in gen 2, then delete 15 docs from gen 2
    // (deficit 15 > allowed 10) so Guard 4 holds off promotion while we verify
    // Guards 2b & 3 and their overrides.
    indexer.drain().await.expect("drain gen 2");
    let removed_ids: Vec<[u8; 32]> = events[..15].iter().map(|e| *e.id.as_bytes()).collect();
    let v = search_outbox::next_index_version(db.pool())
        .await
        .expect("version");
    idx2.write(community, &[], &removed_ids, v)
        .await
        .expect("delete 15 docs from gen 2");
    idx2.refresh().await.expect("refresh gen 2");

    // Guard 2b: old NULL-generation row (> max_lag) -> refuses; `--skip-outbox-check` bypasses it.
    let sentinel = message_at(&keys, "oldnulllagsentinel", -1);
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, created_at) \
         VALUES ($1, $2, now(), NULL, now() - interval '120 seconds')",
    )
    .bind(community.as_uuid())
    .bind(sentinel.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("insert old null row");
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("live outbox lag")
    ));
    assert!(matches!(
        generations::promote(
            &db,
            &base,
            2,
            generations::PromoteOptions {
                skip_outbox_check: true,
                ..generations::PromoteOptions::default()
            },
        )
        .await,
        Err(GenerationError::Refused(ref m)) if m.contains("deficit 15")
    ));
    sqlx::query("DELETE FROM search_outbox WHERE event_id = $1")
        .bind(sentinel.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .expect("remove old null row");

    // Guard 3: parked building-tagged row -> refuses; `--skip-parked-check` bypasses it.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, parked_at) \
         VALUES ($1, $2, now(), 2, now())",
    )
    .bind(community.as_uuid())
    .bind(sentinel.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("insert building parked row");
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("parked outbox rows")
    ));
    assert!(matches!(
        generations::promote(
            &db,
            &base,
            2,
            generations::PromoteOptions {
                skip_parked_check: true,
                ..generations::PromoteOptions::default()
            },
        )
        .await,
        Err(GenerationError::Refused(ref m)) if m.contains("deficit 15")
    ));
    sqlx::query("DELETE FROM search_outbox WHERE event_id = $1")
        .bind(sentinel.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .expect("remove building parked row");

    // Seed a parked NULL row (from before start) — must NOT block promote.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, created_at, parked_at) \
         VALUES ($1, $2, now(), NULL, now() - interval '1 hour', now() - interval '1 hour')",
    )
    .bind(community.as_uuid())
    .bind(sentinel.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("insert null parked row");

    // Guard 4 (parity): deficit 15 > allowed 10 -> refuses!
    assert!(matches!(
        generations::promote(&db, &base, 2, generations::PromoteOptions::default()).await,
        Err(GenerationError::Refused(ref m)) if m.contains("deficit 15")
    ));

    // Explicit override `--skip-parity-check` allows promote even with the deficit
    // (and proves the parked NULL row did not block).
    let report = generations::promote(
        &db,
        &base,
        2,
        generations::PromoteOptions {
            skip_parity_check: true,
            ..generations::PromoteOptions::default()
        },
    )
    .await
    .expect("promote with skip_parity_check");
    assert_eq!(report.active.generation, 2);
    assert!(report.parity.is_none());

    // Cleanup.
    sqlx::query("DELETE FROM search_outbox WHERE event_id = $1")
        .bind(sentinel.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .expect("cleanup null parked row");
    idx1.delete().await.expect("cleanup gen 1");
    idx2.delete().await.expect("cleanup gen 2");
}

/// If `abort_building` retires a `building` generation while the lease holder
/// is in the middle of creating its OpenSearch index, `prepare_generation`
/// sees `mark_created` return `false` and deletes the orphan index rather than
/// leaving it behind.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_prepare_generation_deletes_orphan_index_when_aborted_mid_create() {
    let db = sync_db().await;
    let (base, gen1, _) = bootstrap_bluegreen_active(&db).await;
    let prefix = gen1
        .index_name
        .split_once("messages-")
        .expect("gen 1 prefix")
        .0;
    let gen2 = generations::start(&db, &base).await.expect("start gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);

    let proxy = Proxy::start().await;
    let (created_tx, created_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    proxy
        .set_create(Create::HoldAfter {
            created: created_tx,
            release: release_rx,
        })
        .await;

    let task = tokio::spawn(
        Indexer::new(db.clone(), proxy.index(prefix))
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );

    // Wait until the indexer's PUT created gen 2 in OpenSearch, while the
    // proxy holds the response before `prepare_generation` calls `mark_created`.
    tokio::time::timeout(Duration::from_secs(15), created_rx)
        .await
        .expect("indexer must create building index")
        .expect("created signal");
    assert!(
        raw_exists(idx2.index_name()).await,
        "gen 2 index must exist in OpenSearch before abort_building"
    );

    // Retire gen 2 directly in Postgres (without deleting the index) to
    // simulate the race where `abort` verified the index was absent and
    // committed while `index.create()` was in flight.
    let active = db
        .search_index_store()
        .abort_building(2)
        .await
        .expect("abort_building query")
        .expect("abort_building must succeed");
    assert_eq!(active, 1);
    assert!(
        raw_exists(idx2.index_name()).await,
        "gen 2 index is now an orphan in OpenSearch"
    );

    // Release the create response: `mark_created(2)` returns `false` and
    // `prepare_generation` must delete the orphan index.
    let _ = release_tx.send(());

    tokio::time::timeout(Duration::from_secs(15), async {
        while raw_exists(idx2.index_name()).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("prepare_generation must delete the orphan index when mark_created returns false");

    let recorded = db
        .search_index_store()
        .get(2)
        .await
        .expect("get gen 2")
        .expect("gen 2 row exists");
    assert_eq!(recorded.state, buzz_db::search_index::IndexState::Retiring);
    assert!(
        recorded.created_age.is_none(),
        "aborted generation must not be marked created"
    );

    task.abort();
    idx1.delete().await.expect("cleanup gen 1");
}

/// While a `building` generation is skipped (here, its index was deleted after
/// creation), live writes still index into `active`, tagged rows accumulate
/// for `building` even past the backfill bound, the lease holder reports their
/// count on `buzz_search_building_outbox_depth`, and `abort` lets a drain
/// drop every tagged row and reset the gauge to `0`.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn bluegreen_stalled_build_surfaces_backlog_gauge_and_abort_drains_it() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let scrape = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let building_depth = || {
        scrape.render().lines().find_map(|line| {
            line.strip_prefix("buzz_search_building_outbox_depth ")
                .map(str::to_owned)
        })
    };

    let db = sync_db().await;
    let community = search_suite::mk_community(db.pool(), "bluegreen-stalled.example").await;
    let keys = Keys::generate();

    let (base, gen1, _) = bootstrap_bluegreen_active(&db).await;
    let idx1 = base.at(&gen1);
    idx1.refresh().await.expect("refresh gen 1");

    // Start gen 2 (`building`), mark it created, then delete its OpenSearch
    // index so `prepare_generation` skips it as missing on every pass.
    let gen2 = generations::start(&db, &base).await.expect("start gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");
    db.search_index_store()
        .mark_created(2)
        .await
        .expect("mark gen 2 created");
    idx2.delete().await.expect("delete gen 2 to stall build");

    // Insert 5 live events — more than the small backfill bound (2).
    let mut events = Vec::new();
    for i in 0..5 {
        let ev = message_at(&keys, &format!("stalledbuildliveevent token{i}"), -(10 + i));
        db.insert_event(Scope::Home(community), &ev)
            .await
            .expect("insert live event");
        events.push(ev);
    }

    // Run the real lease-holding indexer loop with a small backfill bound.
    let task = tokio::spawn(
        Indexer::new(db.clone(), base.clone())
            .with_new_index_settle(Duration::ZERO)
            .with_backfill_bound(2)
            .run(),
    );

    // Wait until all 5 live events are narrowed to gen 2 (meaning active has
    // indexed them) and the lease holder has published the gauge as "5".
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let tagged: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM search_outbox WHERE generation = 2 AND parked_at IS NULL",
            )
            .fetch_one(db.pool())
            .await
            .expect("count tagged");
            let untagged: i64 =
                sqlx::query_scalar("SELECT count(*) FROM search_outbox WHERE generation IS NULL")
                    .fetch_one(db.pool())
                    .await
                    .expect("count untagged");
            if tagged == 5 && untagged == 0 && building_depth().as_deref() == Some("5") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active must index all 5 events and gauge must report 5 tagged rows");

    // 1. Every live event is searchable in `active`.
    idx1.refresh().await.expect("refresh gen 1");
    let svc = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let hits = find(&svc, community, "stalledbuildliveevent").await;
    assert_eq!(
        hits.len(),
        5,
        "all 5 live events must be searchable in active despite stalled building generation"
    );

    // 2. Gauge equals the exact number of tagged rows left.
    assert_eq!(building_depth().as_deref(), Some("5"));

    // 3. After `abort`, the next drain empties the outbox and resets the gauge to 0.
    generations::abort(&db, &base, 2)
        .await
        .expect("abort stalled gen 2");

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let total: i64 = sqlx::query_scalar("SELECT count(*) FROM search_outbox")
                .fetch_one(db.pool())
                .await
                .expect("count total outbox");
            if total == 0 && building_depth().as_deref() == Some("0") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("abort + drain must empty search_outbox and reset building depth gauge to 0");

    task.abort();
    idx1.delete().await.expect("cleanup gen 1");
}
