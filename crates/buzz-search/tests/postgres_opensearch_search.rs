//! Message search through the OpenSearch backend.
//!
//! The shared [`search_suite`] cases run against OpenSearch, then sync tests
//! write through the database layer's normal paths and wait for the indexer.
//! Run locally with `just test-search`, or through `scripts/postgres-test-run.sh
//! -p buzz-search --tests` with OpenSearch at `BUZZ_TEST_OPENSEARCH_URL`
//! (default `http://localhost:9200`; `docker compose --profile search up -d opensearch`).

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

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

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::channel::{ChannelType, ChannelVisibility};
use buzz_db::event::ThreadMetadataParams;
use buzz_db::search_outbox::SearchDocument;
use buzz_db::user_deletion::content_batches::ContentBatchOptions;
use buzz_db::user_deletion::ExecutionMode;
use buzz_db::{search_outbox, Db, DbConfig, DeletionTarget, Scope};
use buzz_search::generations::{self, GenerationError, Retired};
use buzz_search::indexer::{Indexer, IndexerError, UNAVAILABLE_GAUGE};
use buzz_search::opensearch::{
    supports_mapping_version, OpenSearchConfig, SearchIndex, MAPPING_VERSION, TEST_MAPPING_VERSION,
};
use buzz_search::{ChannelScope, SearchMode, SearchQuery, SearchService, SearchSort};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use opensearch::http::transport::Transport;
use opensearch::indices::{IndicesCreateParts, IndicesExistsParts};
use opensearch::{GetParts, OpenSearch};
use uuid::Uuid;

const TEST_OPENSEARCH_URL: &str = "http://localhost:9200";

fn opensearch_url() -> String {
    std::env::var("BUZZ_TEST_OPENSEARCH_URL").unwrap_or_else(|_| TEST_OPENSEARCH_URL.into())
}

/// A database layer with the search outbox on, as the relay runs it when
/// OpenSearch is configured.
async fn sync_db() -> Db {
    let db = unsynced_db().await;
    db.enable_search_outbox().await.expect("enable outbox");
    db
}

/// A database layer as a relay without OpenSearch runs it: admission queues
/// nothing.
async fn unsynced_db() -> Db {
    let (pool, _) = search_suite::setup().await;
    pool.close().await;
    Db::new(&DbConfig {
        database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
            .unwrap_or_else(|_| search_suite::TEST_DB_URL.into()),
        ..DbConfig::default()
    })
    .await
    .expect("connect database layer")
}

/// A new index of the test's own, and its index-name prefix.
async fn sync_index() -> (SearchIndex, String) {
    let url = opensearch_url();
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let index = SearchIndex::new(&OpenSearchConfig {
        url: url.clone(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix.clone(),
    })
    .expect("OpenSearch client");
    index.ensure().await.unwrap_or_else(|err| {
        panic!(
            "create index on OpenSearch at {url}: {err}. \
             Is OpenSearch running? Run `just test-search` or \
             `docker compose --profile search up -d opensearch`."
        )
    });
    (index, prefix)
}

/// A message signed `offset` seconds from now.
fn message_at(keys: &Keys, content: &str, offset: i64) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .custom_created_at(Timestamp::from(
            (Timestamp::now().as_secs() as i64 + offset) as u64,
        ))
        .sign_with_keys(keys)
        .expect("sign")
}

fn message(keys: &Keys, content: &str) -> Event {
    EventBuilder::new(Kind::Custom(9), content)
        .sign_with_keys(keys)
        .expect("sign")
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

async fn find(service: &SearchService, community: CommunityId, q: &str) -> Vec<[u8; 32]> {
    search(service, community, q)
        .await
        .expect("search")
        .hits
        .into_iter()
        .map(|hit| hit.event_id)
        .collect()
}

async fn search(
    service: &SearchService,
    community: CommunityId,
    q: &str,
) -> Result<buzz_search::SearchResult, buzz_search::SearchError> {
    service
        .search(&SearchQuery {
            community,
            q: q.into(),
            channel_scope: ChannelScope::Any,
            // A search of every kind stays on Postgres.
            kinds: Some(search_outbox::SEARCHABLE_KINDS.to_vec()),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 10,
            mode: SearchMode::FullText,
            sort: SearchSort::Newest,
            from: None,
        })
        .await
}

/// An admitted message becomes searchable once the lease-holding indexer
/// catches up; a rolled-back one never does, and its text is not stored in
/// the document source.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn admitted_messages_become_searchable() {
    let db = sync_db().await;
    let (index, prefix) = sync_index().await;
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

    wait_until_indexed(&db, &index).await;
    let service = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        index.clone(),
    );
    assert_eq!(
        find(&service, community, "syncword").await,
        vec![*kept.id.as_bytes()]
    );

    let client = OpenSearch::new(Transport::single_node(&opensearch_url()).expect("transport"));
    let document: serde_json::Value = client
        .get(GetParts::IndexId(
            &format!("{prefix}messages"),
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
    assert!(
        document["_source"].get("content").is_none(),
        "message text must not be stored: {document}"
    );

    indexer.abort();
    index.delete().await.expect("delete index");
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

    let first = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );
    db.insert_event(Scope::Home(community), &before)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;

    // The first instance holds the lease, so the second only waits.
    let second = tokio::spawn(
        Indexer::new(db.clone(), index.clone())
            .with_new_index_settle(Duration::ZERO)
            .run(),
    );
    first.abort();
    let _ = first.await;
    db.insert_event(Scope::Home(community), &after)
        .await
        .expect("insert");
    wait_until_indexed(&db, &index).await;
    assert_eq!(
        find(&service, community, "leaseword").await,
        vec![*after.id.as_bytes(), *before.id.as_bytes()]
    );

    second.abort();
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

/// A mapping version this build does not support: a newer release's.
fn unsupported_version() -> u32 {
    let version = MAPPING_VERSION + 1;
    assert!(!supports_mapping_version(version as i32));
    version
}

fn raw_client() -> OpenSearch {
    OpenSearch::new(Transport::single_node(&opensearch_url()).expect("transport"))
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
            "{prefix}messages-v{MAPPING_VERSION}"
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
            "{prefix}messages-v{MAPPING_VERSION}"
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

/// A relay neither adopts, writes into nor searches the index behind the
/// alias when it has a mapping version the relay does not support: `ensure`,
/// which the indexer runs before every pass, refuses it and names the fix,
/// and a search fails. Once that index is deleted, `ensure` creates this
/// version's and indexing resumes.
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
    index.ensure().await.expect("create this version's index");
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

fn signed_at(event: &Event) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
}

/// A channel of `community` created by `owner`.
async fn channel(db: &Db, community: CommunityId, owner: &Keys) -> Uuid {
    db.ensure_user(Scope::Home(community), owner.public_key().as_bytes())
        .await
        .expect("ensure user");
    db.create_channel(
        Scope::Home(community),
        &format!("sync-{}", Uuid::new_v4().simple()),
        ChannelType::Stream,
        ChannelVisibility::Open,
        None,
        owner.public_key().as_bytes(),
        None,
    )
    .await
    .expect("create channel")
    .id
}

/// A message in `channel`, signed `offset` seconds from now.
fn channel_message(
    keys: &Keys,
    channel: Uuid,
    kind: u16,
    content: &str,
    tags: &[&[&str]],
    offset: i64,
) -> Event {
    let mut all = vec![Tag::parse(["h", &channel.to_string()]).expect("h tag")];
    all.extend(
        tags.iter()
            .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
    );
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(all)
        .custom_created_at(Timestamp::from(
            (Timestamp::now().as_secs() as i64 + offset) as u64,
        ))
        .sign_with_keys(keys)
        .expect("sign")
}

/// Delete `target` with a NIP-09 deletion, as the relay stores one.
async fn delete(db: &Db, community: CommunityId, keys: &Keys, channel: Uuid, target: &Event) {
    let deletion = channel_message(keys, channel, 5, "", &[&["e", &target.id.to_hex()]], 2);
    let (_, _, deleted, _) = db
        .insert_deletion_event(
            Scope::Channel(community, channel),
            &deletion,
            None,
            &[DeletionTarget {
                event_id: target.id.as_bytes(),
                created_at: signed_at(target),
                parent_event_id: None,
                root_event_id: None,
            }],
            &Keys::generate(),
        )
        .await
        .expect("insert deletion");
    assert_eq!(deleted, vec![true]);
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

/// `index` aimed at the recorded active generation, or as configured while
/// none is recorded.
async fn active_index(db: &Db, index: &SearchIndex) -> SearchIndex {
    match buzz_db::search_index::active(db.pool())
        .await
        .expect("read generations")
    {
        Some(generation) => index.at(&generation),
        None => index.clone(),
    }
}

/// Wait until `count` messages of `community` match `q`, while the index
/// may still be missing.
async fn wait_until_found(
    db: &Db,
    index: &SearchIndex,
    service: &SearchService,
    community: CommunityId,
    q: &str,
    count: usize,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            // Fails until the indexer has created the index, and searches
            // fail while the service still reads a replaced one (for up to
            // its cache age).
            if active_index(db, index).await.refresh().await.is_ok()
                && search(service, community, q)
                    .await
                    .is_ok_and(|result| result.hits.len() == count)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("every stored message becomes searchable");
}

/// Wait until the active generation's index holds `count` of `community`'s
/// documents: a replaced index still answers searches for a while.
async fn wait_until_backfilled(db: &Db, index: &SearchIndex, community: CommunityId, count: u64) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let active = active_index(db, index).await;
            if active.refresh().await.is_ok()
                && active.count_community_documents(community).await.ok() == Some(count)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the active index is backfilled");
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
    // How many communities a scrape reports with a backfill left, if any.
    let remaining = || {
        scrape.render().lines().find_map(|line| {
            line.strip_prefix("buzz_search_backfill_remaining_communities ")
                .map(str::to_owned)
        })
    };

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
    for n in 0..3 {
        db.insert_event(
            Scope::Home(late),
            &message_at(&keys, &format!("gaugeword {n}"), -n),
        )
        .await
        .expect("insert");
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
    proxy.set(Bulk::Pass).await;
    settled().await;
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

/// What the proxy does with the next bulk request.
enum Bulk {
    /// Forward it.
    Pass,
    /// Answer HTTP 429, as Serverless does while it scales.
    Throttle,
    /// Answer HTTP 400 for the whole request, as OpenSearch does for an
    /// invalid bulk parameter or cluster-level rejection.
    Reject,
    /// Answer HTTP 413 whenever a bulk request body exceeds this byte limit,
    /// as OpenSearch's `http.max_content_length` or a gateway limit does.
    LimitBytes(usize),
    /// Forward every bulk request after this long, as a slow cluster does.
    Delay(Duration),
    /// Signal `arrived`, wait for `release`, then forward it.
    Hold {
        arrived: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

/// What the proxy does with the next index creation, signalling the
/// sender once it is done.
enum Create {
    /// Answer HTTP 503 without creating the index, as when the relay stops
    /// before its create reaches the cluster.
    Refuse(tokio::sync::oneshot::Sender<()>),
    /// Create the index, then answer HTTP 503, as when the relay stops
    /// right after the cluster created it.
    Lose(tokio::sync::oneshot::Sender<()>),
    /// Create the index on OpenSearch, signal `created`, wait for `release`,
    /// then return the real response.
    HoldAfter {
        created: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

/// An HTTP proxy in front of the test cluster that can throttle or hold
/// bulk requests, and refuse or lose an index creation.
struct Proxy {
    url: String,
    bulk: std::sync::Arc<tokio::sync::Mutex<Bulk>>,
    create: std::sync::Arc<tokio::sync::Mutex<Option<Create>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn start() -> Self {
        let bulk = std::sync::Arc::new(tokio::sync::Mutex::new(Bulk::Pass));
        let create = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let state = (
            bulk.clone(),
            create.clone(),
            reqwest::Client::new(),
            opensearch_url(),
        );
        let app = axum::Router::new()
            .fallback(proxy_request)
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let url = format!("http://{}", listener.local_addr().expect("proxy address"));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve proxy");
        });
        Self {
            url,
            bulk,
            create,
            server,
        }
    }

    /// The index behind this proxy, using `prefix`.
    fn index(&self, prefix: &str) -> SearchIndex {
        SearchIndex::new(&OpenSearchConfig {
            url: self.url.clone(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: prefix.into(),
        })
        .expect("proxied client")
    }

    async fn set(&self, bulk: Bulk) {
        *self.bulk.lock().await = bulk;
    }

    async fn set_create(&self, create: Create) {
        *self.create.lock().await = Some(create);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.abort();
    }
}

type ProxyState = (
    std::sync::Arc<tokio::sync::Mutex<Bulk>>,
    std::sync::Arc<tokio::sync::Mutex<Option<Create>>>,
    reqwest::Client,
    String,
);

fn unavailable() -> axum::response::Response {
    axum::response::Response::builder()
        .status(503)
        .body(axum::body::Body::empty())
        .expect("unavailable response")
}

async fn proxy_request(
    axum::extract::State((bulk, create, client, upstream)): axum::extract::State<ProxyState>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("request body");
    // An index creation is a PUT of the index name alone.
    let creates =
        parts.method == axum::http::Method::PUT && parts.uri.path().matches('/').count() == 1;
    let mut lost = None;
    let mut hold_after = None;
    if creates {
        match create.lock().await.take() {
            None => {}
            Some(Create::Refuse(done)) => {
                let _ = done.send(());
                return unavailable();
            }
            Some(Create::Lose(done)) => lost = Some(done),
            Some(Create::HoldAfter { created, release }) => hold_after = Some((created, release)),
        }
    }
    if parts.uri.path().ends_with("/_bulk") {
        let action = std::mem::replace(&mut *bulk.lock().await, Bulk::Pass);
        match action {
            Bulk::Pass => {}
            Bulk::Throttle => {
                *bulk.lock().await = Bulk::Throttle;
                return axum::response::Response::builder()
                    .status(429)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"type":"too_many_requests"},"status":429}"#,
                    ))
                    .expect("throttled response");
            }
            Bulk::Reject => {
                *bulk.lock().await = Bulk::Reject;
                return axum::response::Response::builder()
                    .status(400)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"type":"illegal_argument_exception"},"status":400}"#,
                    ))
                    .expect("rejected response");
            }
            Bulk::LimitBytes(limit) => {
                *bulk.lock().await = Bulk::LimitBytes(limit);
                if body.len() > limit {
                    return axum::response::Response::builder()
                        .status(413)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            r#"{"error":{"type":"content_too_large"},"status":413}"#,
                        ))
                        .expect("413 response");
                }
            }
            Bulk::Delay(delay) => {
                *bulk.lock().await = Bulk::Delay(delay);
                tokio::time::sleep(delay).await;
            }
            Bulk::Hold { arrived, release } => {
                let _ = arrived.send(());
                let _ = release.await;
            }
        }
    }
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let mut forward = client
        .request(parts.method, format!("{upstream}{path}"))
        .body(body);
    if let Some(content_type) = parts.headers.get("content-type") {
        forward = forward.header("content-type", content_type);
    }
    let response = forward.send().await.expect("forward to OpenSearch");
    if let Some(done) = lost {
        assert!(response.status().is_success(), "the index is created");
        let _ = done.send(());
        return unavailable();
    }
    if let Some((created, release)) = hold_after {
        assert!(response.status().is_success(), "the index is created");
        let _ = created.send(());
        let _ = release.await;
    }
    let mut builder = axum::response::Response::builder().status(response.status().as_u16());
    if let Some(content_type) = response.headers().get("content-type") {
        builder = builder.header("content-type", content_type);
    }
    builder
        .body(axum::body::Body::from(
            response.bytes().await.expect("OpenSearch response"),
        ))
        .expect("proxied response")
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

/// A stored channel message's document with `content` as its text.
fn document_of(event: &Event, channel: Uuid, content: &str) -> SearchDocument {
    SearchDocument {
        event_id: event.id.to_bytes(),
        kind: 9,
        pubkey: event.pubkey.to_bytes(),
        channel_id: Some(channel),
        created_at: signed_at(event),
        content: content.into(),
        channel_type: Some("stream".into()),
        author_owner: None,
        thread_root: None,
        mentions: Vec::new(),
    }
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

/// The next value of the version sequence batches read.
async fn next_version(db: &Db) -> i64 {
    sqlx::query_scalar("SELECT nextval('search_index_version')")
        .fetch_one(db.pool())
        .await
        .expect("next version")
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
            "{prefix}messages-v{MAPPING_VERSION}"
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

/// Each generation's number and state, oldest first.
async fn generation_states(db: &Db) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT generation, state FROM search_index_generations ORDER BY generation")
        .fetch_all(db.pool())
        .await
        .expect("generations")
}

/// An unsupported active index: the indexer adopts an index of a mapping
/// version it does not support but never writes it, searches refuse it, it
/// reports the index unavailable, and a blue/green `start` refuses it. The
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

/// Whether the cluster holds an index or alias named `name`.
async fn raw_exists(name: &str) -> bool {
    let response = raw_client()
        .indices()
        .exists(IndicesExistsParts::Index(&[name]))
        .send()
        .await
        .expect("exists");
    match response.status_code().as_u16() {
        200 => true,
        404 => false,
        status => panic!("exists answered HTTP {status}"),
    }
}

/// A recorded index that is lost, whether gone or created again under its
/// old name by a relay from before generations (with only the alias
/// `{prefix}messages`), is never recreated or replaced by the indexer: it
/// reports the index unavailable and keeps the rows queued. Once the
/// operator replaces it, the new generation is created and backfilled, the
/// gauge clears, and the old relay's own check (the alias pointing only at
/// its index) fails, so it stops writing.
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
    let indexer = start();
    wait_until_found(&db, &index, &service, community, "takeword", 3).await;
    gauge_reads("0").await;
    let legacy = format!("{prefix}messages-v{MAPPING_VERSION}");
    assert_eq!(active_index(&db, &index).await.index_name(), legacy);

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

/// `buzz.relay.search.backend` fixed at one value, for every relay.
struct BackendFlag(i64);

impl buzz_feature_flags::FlagEvaluator for BackendFlag {
    fn evaluate_bool(
        &self,
        flag: buzz_feature_flags::BooleanFlag,
        _context: &buzz_feature_flags::EvaluationContext,
    ) -> bool {
        flag.default()
    }

    fn evaluate_int(
        &self,
        _flag: buzz_feature_flags::IntegerFlag,
        _context: &buzz_feature_flags::EvaluationContext,
    ) -> i64 {
        self.0
    }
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
    let service = |value: i64| {
        SearchService::with_opensearch_switch(
            buzz_db::SearchStore::from_pool(db.pool().clone()),
            index.clone(),
            std::sync::Arc::new(BackendFlag(value)),
        )
        .with_index_registry(buzz_db::search_index::SearchIndexStore::from_pool(
            unreachable.clone(),
        ))
    };
    for value in [0, 1] {
        assert_eq!(
            find(&service(value), community, "registryword").await,
            vec![*stored.id.as_bytes()],
            "buzz.relay.search.backend {value}"
        );
    }
    search(&service(2), community, "registryword")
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
        std::sync::Arc::new(BackendFlag(2)),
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

/// Per-alias fault injection for fan-out tests.
#[derive(Clone)]
enum AliasFault {
    Pass,
    /// Return a per-item 503 transient failure for every item in the bulk request.
    TransientItemFailure(String),
    /// Return a per-item 400 mapper_parsing_exception for every item in the bulk request.
    RejectItems(String),
    /// Return a whole-request HTTP error status (e.g. 400 or 503) for the bulk call.
    WholeRequestStatus(u16),
}

type BulkGate = std::sync::Arc<
    tokio::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

async fn start_alias_proxy(
    upstream: String,
    faults: std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, AliasFault>>>,
    on_bulk: Option<BulkGate>,
) -> (String, tokio::task::JoinHandle<()>) {
    let client = reqwest::Client::new();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let upstream = upstream.clone();
        let faults = std::sync::Arc::clone(&faults);
        let on_bulk = on_bulk.clone();
        let client = client.clone();
        async move {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("request body");
            let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
            if parts.uri.path().ends_with("/_bulk") {
                if let Some(gate) = on_bulk {
                    if let Some((arrived, release)) = gate.lock().await.take() {
                        let _ = arrived.send(());
                        let _ = release.await;
                    }
                }
                let text = std::str::from_utf8(&body).expect("utf8 bulk body");
                let alias = text
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .and_then(|v| {
                        v.get("index")
                            .or_else(|| v.get("delete"))
                            .and_then(|m| m.get("_index"))
                            .and_then(|s| s.as_str())
                            .map(str::to_owned)
                    })
                    .unwrap_or_default();
                let fault = faults
                    .lock()
                    .await
                    .get(&alias)
                    .cloned()
                    .unwrap_or(AliasFault::Pass);
                match fault {
                    AliasFault::Pass => {}
                    AliasFault::WholeRequestStatus(code) => {
                        let status = axum::http::StatusCode::from_u16(code)
                            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
                        return axum::response::Response::builder()
                            .status(status)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                serde_json::json!({
                                    "error": { "type": "injected_fault", "reason": "fault" },
                                    "status": code,
                                })
                                .to_string(),
                            ))
                            .expect("response");
                    }
                    AliasFault::TransientItemFailure(_) | AliasFault::RejectItems(_) => {
                        let (index_name, status, err_type) = match fault {
                            AliasFault::TransientItemFailure(idx) => {
                                (idx, 503, "service_unavailable")
                            }
                            AliasFault::RejectItems(idx) => (idx, 400, "mapper_parsing_exception"),
                            AliasFault::Pass | AliasFault::WholeRequestStatus(_) => unreachable!(),
                        };
                        // Parse NDJSON action lines to synthesize matching per-item errors.
                        let mut items = Vec::new();
                        let mut lines = text.lines();
                        while let Some(action_line) = lines.next() {
                            if action_line.trim().is_empty() {
                                continue;
                            }
                            let action: serde_json::Value =
                                serde_json::from_str(action_line).expect("bulk action");
                            let (op, meta) = if let Some(m) = action.get("index") {
                                let _doc_line = lines.next();
                                ("index", m)
                            } else if let Some(m) = action.get("delete") {
                                ("delete", m)
                            } else {
                                continue;
                            };
                            let id = meta["_id"].as_str().unwrap_or("");
                            items.push(serde_json::json!({
                                op: {
                                    "_index": index_name,
                                    "_id": id,
                                    "status": status,
                                    "error": {
                                        "type": err_type,
                                        "reason": "injected test fault"
                                    }
                                }
                            }));
                        }
                        let resp = serde_json::json!({
                            "took": 1,
                            "errors": true,
                            "items": items,
                        });
                        return axum::response::Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(resp.to_string()))
                            .expect("fault response");
                    }
                }
            }
            let mut forward = client
                .request(parts.method, format!("{upstream}{path}"))
                .body(body);
            if let Some(ct) = parts.headers.get("content-type") {
                forward = forward.header("content-type", ct);
            }
            let response = forward.send().await.expect("forward to OpenSearch");
            let status = response.status();
            let ct = response.headers().get("content-type").cloned();
            let bytes = response.bytes().await.expect("upstream bytes");
            let mut builder = axum::response::Response::builder().status(status);
            if let Some(ct) = ct {
                builder = builder.header("content-type", ct);
            }
            builder
                .body(axum::body::Body::from(bytes))
                .expect("forwarded response")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind alias proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve alias proxy");
    });
    (format!("http://{addr}"), handle)
}

async fn outbox_rows_for_event(
    pool: &sqlx::PgPool,
    community: CommunityId,
    event_id: &[u8; 32],
) -> Vec<(Option<i64>, bool)> {
    sqlx::query_as(
        "SELECT generation, parked_at IS NOT NULL \
         FROM search_outbox \
         WHERE community_id = $1 AND event_id = $2 \
         ORDER BY generation NULLS FIRST, parked_at IS NOT NULL",
    )
    .bind(community.as_uuid())
    .bind(event_id.as_slice())
    .fetch_all(pool)
    .await
    .expect("read outbox rows")
}

/// With an `active` and a `building` generation recorded, `Indexer::run`
/// creates the `building` index, fans out `NULL` live writes to both indexes,
/// writes generation-tagged rows only to their target, and drops rows tagged
/// with a retired generation without writing them.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn dual_write_fans_out_null_rows_to_active_and_building_and_drops_retired() {
    let db = sync_db().await;
    let url = opensearch_url();
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "dualwrite.example").await;
    let keys = Keys::generate();

    // Seed gen 1 (retired), gen 2 (active, created), gen 3 (building, not yet created).
    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    let g3 = base.generation_names(3);

    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at, retired_at) \
         VALUES \
             (1, $1, $2, $7, 'retired', now(), now()), \
             (2, $3, $4, $7, 'active', now(), NULL), \
             (3, $5, $6, $7, 'building', NULL, NULL)",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(&g3.index_name)
    .bind(&g3.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get gen 2")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");

    // Mark gen 2 backfill complete so the test focuses on outbox fan-out.
    sqlx::query(
        "INSERT INTO search_backfill (community_id, enqueued, completed_at, generation) \
         VALUES ($1, 0, now(), 2)",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .expect("mark backfill complete");

    let live_msg = message(&keys, "dualwritealpha");
    db.insert_event(Scope::Home(community), &live_msg)
        .await
        .expect("insert live message");

    // A row tagged with retired gen 1 (never written to OpenSearch).
    let retired_msg = message(&keys, "retiredonlyword");
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
         VALUES ($1, $2, now(), 1)",
    )
    .bind(community.as_uuid())
    .bind(retired_msg.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("insert retired outbox row");

    // Run the indexer loop briefly so `prepare()` creates gen 3 and drains the outbox.
    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let depth = search_outbox::depth(db.pool()).await.expect("depth");
            let gen3 = db
                .search_index_store()
                .get(3)
                .await
                .expect("get gen 3")
                .expect("gen 3");
            if depth == 0 && gen3.created_age.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("indexer created gen 3 and drained outbox");
    task.abort();

    let gen3 = db
        .search_index_store()
        .get(3)
        .await
        .expect("get gen 3")
        .expect("gen 3");
    let idx3 = base.at(&gen3);
    idx2.refresh().await.expect("refresh gen 2");
    idx3.refresh().await.expect("refresh gen 3");

    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    let svc3 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx3.clone(),
    );
    assert_eq!(
        find(&svc2, community, "dualwritealpha").await,
        vec![*live_msg.id.as_bytes()]
    );
    assert_eq!(
        find(&svc3, community, "dualwritealpha").await,
        vec![*live_msg.id.as_bytes()]
    );
    assert!(find(&svc2, community, "retiredonlyword").await.is_empty());
    assert!(find(&svc3, community, "retiredonlyword").await.is_empty());

    // Now insert a row tagged ONLY for gen 3 (building) and drain: only gen 3 gets it.
    let gen3_only = message(&keys, "buildingonlytoken");
    db.insert_event(Scope::Home(community), &gen3_only)
        .await
        .expect("insert gen3_only event");
    // Narrow its outbox row to generation 3 before draining.
    sqlx::query(
        "UPDATE search_outbox SET generation = 3 \
         WHERE community_id = $1 AND event_id = $2",
    )
    .bind(community.as_uuid())
    .bind(gen3_only.id.as_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("tag row for gen 3");

    Indexer::new(db.clone(), base.clone())
        .drain()
        .await
        .expect("drain gen3_only");
    idx2.refresh().await.expect("refresh gen 2");
    idx3.refresh().await.expect("refresh gen 3");
    assert!(find(&svc2, community, "buildingonlytoken").await.is_empty());
    assert_eq!(
        find(&svc3, community, "buildingonlytoken").await,
        vec![*gen3_only.id.as_bytes()]
    );

    idx2.delete().await.expect("delete gen 2");
    idx3.delete().await.expect("delete gen 3");
}

/// Every divergence case through the real `Indexer` + per-alias fault proxy:
/// 1. active ok + building transient failure -> narrowed to building (unparked), then recovers
/// 2. active ok + building rejected -> narrowed to building (parked)
/// 3. active rejected + building transient failure -> split into (active, parked) + (building, unparked)
/// 4. both rejected -> single (NULL, parked) row
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn fan_out_divergence_cases_split_and_recover_through_indexer() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "diverge.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    let indexer = Indexer::new(db.clone(), base.clone());
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );

    // Case 1: active ok + building transient failure.
    let m1 = message(&keys, "caseoneword");
    db.insert_event(Scope::Home(community), &m1)
        .await
        .expect("insert m1");
    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::TransientItemFailure(g2.index_name.clone()),
    );
    let report = indexer
        .drain()
        .await
        .expect("building transient failure must not fail active drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m1.id.as_bytes()).await,
        vec![(Some(2), false)]
    );
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc1, community, "caseoneword").await,
        vec![*m1.id.as_bytes()]
    );
    assert!(find(&svc2, community, "caseoneword").await.is_empty());

    // Clear fault: next drain writes only to building and completes the row.
    faults.lock().await.clear();
    indexer.drain().await.expect("recover case 1");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m1.id.as_bytes()).await,
        vec![]
    );
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc2, community, "caseoneword").await,
        vec![*m1.id.as_bytes()]
    );

    // Case 2: active ok + building rejected.
    let m2 = message(&keys, "casetwoword");
    db.insert_event(Scope::Home(community), &m2)
        .await
        .expect("insert m2");
    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::RejectItems(g2.index_name.clone()),
    );
    indexer.drain().await.expect("drain case 2");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m2.id.as_bytes()).await,
        vec![(Some(2), true)]
    );
    idx1.refresh().await.expect("refresh 1");
    assert_eq!(
        find(&svc1, community, "casetwoword").await,
        vec![*m2.id.as_bytes()]
    );

    // Case 3: active rejected + building transient failure.
    let m3 = message(&keys, "casethreeword");
    db.insert_event(Scope::Home(community), &m3)
        .await
        .expect("insert m3");
    {
        let mut f = faults.lock().await;
        f.clear();
        f.insert(
            g1.write_alias.clone(),
            AliasFault::RejectItems(g1.index_name.clone()),
        );
        f.insert(
            g2.write_alias.clone(),
            AliasFault::TransientItemFailure(g2.index_name.clone()),
        );
    }
    let report = indexer
        .drain()
        .await
        .expect("building transient failure must not fail active drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m3.id.as_bytes()).await,
        vec![(Some(1), true), (Some(2), false)]
    );

    // Clear faults: next drain delivers m3 to building while gen 1 stays parked.
    faults.lock().await.clear();
    indexer.drain().await.expect("recover building for case 3");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m3.id.as_bytes()).await,
        vec![(Some(1), true)]
    );
    idx2.refresh().await.expect("refresh 2");
    assert_eq!(
        find(&svc2, community, "casethreeword").await,
        vec![*m3.id.as_bytes()]
    );

    // Case 4: both rejected.
    let m4 = message(&keys, "casefourword");
    db.insert_event(Scope::Home(community), &m4)
        .await
        .expect("insert m4");
    {
        let mut f = faults.lock().await;
        f.insert(
            g1.write_alias.clone(),
            AliasFault::RejectItems(g1.index_name.clone()),
        );
        f.insert(
            g2.write_alias.clone(),
            AliasFault::RejectItems(g2.index_name.clone()),
        );
    }
    indexer.drain().await.expect("drain case 4");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, m4.id.as_bytes()).await,
        vec![(None, true)]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

/// When a `building` generation becomes writable between claim and completion,
/// `complete_for_generations` narrows the `NULL` row to it instead of deleting
/// it, and the next drain delivers the document to the new generation.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn generation_becoming_writable_mid_batch_receives_the_row_through_indexer() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let gate = std::sync::Arc::new(tokio::sync::Mutex::new(Some((arrived_tx, release_rx))));
    let (proxy_url, proxy_task) = start_alias_proxy(upstream, faults, Some(gate)).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "midflight.example").await;

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES (1, $1, $2, $3, 'active', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed gen 1");
    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let idx1 = base.at(&gen1);
    idx1.ensure().await.expect("create gen 1");

    let msg = message(&Keys::generate(), "midflighttoken");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert msg");

    let indexer = Indexer::new(db.clone(), base.clone());
    let drain_task = tokio::spawn({
        let indexer = indexer.clone();
        async move { indexer.drain().await }
    });

    // Wait until gen 1's bulk request is in flight (batch already claimed!).
    arrived_rx.await.expect("bulk request arrived");

    // Record gen 2 as `building` before gen 1's completion commits.
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES (2, $1, $2, $3, 'building', now())",
    )
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed gen 2 mid-flight");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");

    release_tx.send(()).expect("release bulk request");
    drain_task.await.expect("join drain").expect("first drain");

    // Because gen 2 became writable before completion, the row was narrowed to
    // gen 2 instead of deleted.
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(2), false)]
    );

    // Next drain picks up gen 2 as writable and delivers the document there.
    indexer.drain().await.expect("second drain");
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![]
    );
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc1, community, "midflighttoken").await,
        vec![*msg.id.as_bytes()]
    );
    assert_eq!(
        find(&svc2, community, "midflighttoken").await,
        vec![*msg.id.as_bytes()]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

async fn seed_active_and_building(
    db: &Db,
    base: &SearchIndex,
    building_created: bool,
) -> (SearchIndex, buzz_core::CommunityId, nostr::Event) {
    let community = search_suite::mk_community(db.pool(), "building-isolated.example").await;
    let keys = Keys::generate();
    let g2 = base.generation_names(2);
    let g3 = base.generation_names(3);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (2, $1, $2, $5, 'active', now() - interval '1 hour'), \
             (3, $3, $4, $5, 'building', CASE WHEN $6 THEN now() - interval '1 hour' END)",
    )
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(&g3.index_name)
    .bind(&g3.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .bind(building_created)
    .execute(db.pool())
    .await
    .expect("seed generations");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get")
        .expect("gen 2");
    let idx2 = base.at(&gen2);
    idx2.ensure().await.expect("create gen 2");
    sqlx::query(
        "INSERT INTO search_backfill (community_id, enqueued, completed_at, generation) \
         VALUES ($1, 0, now(), 2)",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .expect("mark backfill complete");
    let msg = message(&keys, "activeisolatedword");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert");
    (idx2, community, msg)
}

/// A `building` generation whose index is gone must not stop live writes
/// from reaching the `active` generation, and the outbox row is narrowed to
/// the `building` generation (no `NULL` row remains).
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn gone_building_index_does_not_stop_active_indexing() {
    let db = sync_db().await;
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: format!("test-{}-", Uuid::new_v4().simple()),
    })
    .expect("OpenSearch client");
    let (idx2, community, msg) = seed_active_and_building(&db, &base, true).await;
    let indexer = Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::ZERO);
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await
                == vec![(Some(3), false)]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active generation drained and narrowed outbox row to building gen 3");
    task.abort();
    idx2.refresh().await.expect("refresh");
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc2, community, "activeisolatedword").await,
        vec![*msg.id.as_bytes()],
        "active generation must keep receiving live writes"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(3), false)],
        "outbox must hold one row tagged with the building generation and none with NULL"
    );
    idx2.delete().await.expect("delete gen 2");
}

/// A new `building` generation's settle wait must not pause live writes to
/// an `active` generation that settled long ago.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn building_settle_does_not_pause_active_indexing() {
    let db = sync_db().await;
    let base = SearchIndex::new(&OpenSearchConfig {
        url: opensearch_url(),
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: format!("test-{}-", Uuid::new_v4().simple()),
    })
    .expect("OpenSearch client");
    let (idx2, community, msg) = seed_active_and_building(&db, &base, false).await;
    let indexer =
        Indexer::new(db.clone(), base.clone()).with_new_index_settle(Duration::from_secs(20));
    let task = tokio::spawn(indexer.run());
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await
                == vec![(Some(3), false)]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("active generation must drain well before building's 20s settle finishes");
    task.abort();
    idx2.refresh().await.expect("refresh");
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );
    assert_eq!(
        find(&svc2, community, "activeisolatedword").await,
        vec![*msg.id.as_bytes()],
        "active generation must not wait out the building generation's settle time"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(Some(3), false)],
        "outbox must narrow to building gen 3 while it settles"
    );
    idx2.delete().await.expect("delete gen 2");
    if let Ok(Some(gen3)) = db.search_index_store().get(3).await {
        let _ = base.at(&gen3).delete().await;
    }
}

/// Repeated transient failures on a `building` generation must back off and
/// defer that generation independently so its retry rows at the queue head
/// never starve newer live rows destined for the healthy `active` generation.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn building_transient_failures_do_not_starve_active_indexing() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "starve.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    // Batch size of 2 so 5 queued rows span multiple batches and leave more
    // than a full batch of gen-2 retry rows at the queue head.
    let indexer = Indexer::new(db.clone(), base.clone()).with_batch_size(2);
    let svc1 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx1.clone(),
    );
    let svc2 = SearchService::with_opensearch(
        buzz_db::SearchStore::from_pool(db.pool().clone()),
        idx2.clone(),
    );

    faults.lock().await.insert(
        g2.write_alias.clone(),
        AliasFault::TransientItemFailure(g2.index_name.clone()),
    );

    let mut first_wave = Vec::new();
    for i in 0..5 {
        let m = message(&keys, &format!("starvewaveone{i}"));
        db.insert_event(Scope::Home(community), &m)
            .await
            .expect("insert first wave");
        first_wave.push(m);
    }

    let report = indexer
        .drain()
        .await
        .expect("first drain must complete active despite building failures");
    assert!(report.failed > 0);
    idx1.refresh().await.expect("refresh 1");
    idx2.refresh().await.expect("refresh 2");
    for (i, m) in first_wave.iter().enumerate() {
        assert_eq!(
            find(&svc1, community, &format!("starvewaveone{i}")).await,
            vec![*m.id.as_bytes()],
            "active must index every batch in the first wave, not stop after batch 1"
        );
        assert!(find(&svc2, community, &format!("starvewaveone{i}"))
            .await
            .is_empty());
        assert_eq!(
            outbox_rows_for_event(db.pool(), community, m.id.as_bytes()).await,
            vec![(Some(2), false)]
        );
    }

    // Queue head now holds 5 gen-2 retry rows (> 2 full batches) while gen 2
    // is still failing. Insert newer live rows and drain again: gen 2's probe
    // fails, defers gen 2, and the worker must still reach and index the new
    // live rows into active.
    let mut second_wave = Vec::new();
    for i in 0..2 {
        let m = message(&keys, &format!("starvewavetwo{i}"));
        db.insert_event(Scope::Home(community), &m)
            .await
            .expect("insert second wave");
        second_wave.push(m);
    }
    let report = indexer
        .drain()
        .await
        .expect("second drain must still index new live rows into active");
    assert!(report.failed > 0);
    idx1.refresh().await.expect("refresh 1");
    for (i, m) in second_wave.iter().enumerate() {
        assert_eq!(
            find(&svc1, community, &format!("starvewavetwo{i}")).await,
            vec![*m.id.as_bytes()],
            "gen-2 retry rows at queue head must not starve newer active rows"
        );
        assert_eq!(
            outbox_rows_for_event(db.pool(), community, m.id.as_bytes()).await,
            vec![(Some(2), false)]
        );
    }

    // Once building recovers, every queued row catches up and the outbox empties.
    faults.lock().await.clear();
    indexer.drain().await.expect("building catches up");
    idx2.refresh().await.expect("refresh 2");
    for (i, m) in first_wave.iter().enumerate() {
        assert_eq!(
            find(&svc2, community, &format!("starvewaveone{i}")).await,
            vec![*m.id.as_bytes()]
        );
        assert!(outbox_rows_for_event(db.pool(), community, m.id.as_bytes())
            .await
            .is_empty());
    }
    for (i, m) in second_wave.iter().enumerate() {
        assert_eq!(
            find(&svc2, community, &format!("starvewavetwo{i}")).await,
            vec![*m.id.as_bytes()]
        );
        assert!(outbox_rows_for_event(db.pool(), community, m.id.as_bytes())
            .await
            .is_empty());
    }

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

/// When every target in a batch returns a whole-request error:
/// - active 400 + building 503 defers building and skips the community (`Ok`),
///   rather than failing the whole drain;
/// - active 503 + building 400 still returns `Err` so the worker backs off.
#[tokio::test]
#[ignore = "requires Postgres and OpenSearch"]
async fn mixed_whole_request_400_and_503_isolates_building_from_active() {
    let db = sync_db().await;
    let upstream = opensearch_url();
    let faults = std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
    let (proxy_url, proxy_task) =
        start_alias_proxy(upstream, std::sync::Arc::clone(&faults), None).await;
    let prefix = format!("test-{}-", Uuid::new_v4().simple());
    let base = SearchIndex::new(&OpenSearchConfig {
        url: proxy_url,
        basic_auth: None,
        aws_sigv4: None,
        index_prefix: prefix,
    })
    .expect("OpenSearch client");
    let community = search_suite::mk_community(db.pool(), "mixedwhole.example").await;
    let keys = Keys::generate();

    let g1 = base.generation_names(1);
    let g2 = base.generation_names(2);
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES \
             (1, $1, $2, $5, 'active', now()), \
             (2, $3, $4, $5, 'building', now())",
    )
    .bind(&g1.index_name)
    .bind(&g1.write_alias)
    .bind(&g2.index_name)
    .bind(&g2.write_alias)
    .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
    .execute(db.pool())
    .await
    .expect("seed generations");

    let gen1 = db
        .search_index_store()
        .get(1)
        .await
        .expect("get 1")
        .expect("gen 1");
    let gen2 = db
        .search_index_store()
        .get(2)
        .await
        .expect("get 2")
        .expect("gen 2");
    let idx1 = base.at(&gen1);
    let idx2 = base.at(&gen2);
    idx1.ensure().await.expect("create gen 1");
    idx2.ensure().await.expect("create gen 2");

    let msg = message(&keys, "mixedwholerequestword");
    db.insert_event(Scope::Home(community), &msg)
        .await
        .expect("insert msg");

    let indexer = Indexer::new(db.clone(), base.clone());

    // Active 400 + building 503: building is deferred and active's rejection
    // only skips this community, so drain succeeds without a pass-wide error.
    {
        let mut f = faults.lock().await;
        f.insert(g1.write_alias.clone(), AliasFault::WholeRequestStatus(400));
        f.insert(g2.write_alias.clone(), AliasFault::WholeRequestStatus(503));
    }
    let report = indexer
        .drain()
        .await
        .expect("active 400 + building 503 must skip community, not fail drain");
    assert_eq!(report.failed, 1);
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(None, false)]
    );

    // Active 503 + building 400: active's non-rejected error must still fail
    // the drain so the worker backs off.
    {
        let mut f = faults.lock().await;
        f.clear();
        f.insert(g1.write_alias.clone(), AliasFault::WholeRequestStatus(503));
        f.insert(g2.write_alias.clone(), AliasFault::WholeRequestStatus(400));
    }
    assert!(
        indexer.drain().await.is_err(),
        "active 503 + building 400 must fail the drain"
    );
    assert_eq!(
        outbox_rows_for_event(db.pool(), community, msg.id.as_bytes()).await,
        vec![(None, false)]
    );

    idx1.delete().await.expect("delete gen 1");
    idx2.delete().await.expect("delete gen 2");
    proxy_task.abort();
}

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
/// - `promote` atomically switches `active -> retiring`, `building -> active` with `promoted_at`.
/// - `SearchService` switches reads to the promoted generation within `CACHE_AGE` (5s).
/// - `retire` refuses during the 65s drain window, then succeeds once the window has elapsed.
async fn bluegreen_lifecycle(active_version: i32) {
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
        std::sync::Arc::new(BackendFlag(2)),
    )
    .with_index_registry(db.search_index_store());
    assert_eq!(
        find(&svc, community, "bluegreenpreexisting").await.len(),
        2,
        "active gen 1 keeps serving searches while gen 2 is building"
    );

    // Run the indexer task so it creates gen 2, backfills it, and dual-writes live events.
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
    task.abort();

    // Verify BOTH gen 1 and gen 2 have the exact same state for pre-existing,
    // live insert, live edit (new text, not old), and live delete (absent).
    let idx2 = base.at(&gen2);
    idx1.refresh().await.expect("refresh gen 1");
    idx2.refresh().await.expect("refresh gen 2");
    for (label, idx, version) in [
        ("gen 1 (active)", &idx1, gen1.mapping_version),
        ("gen 2 (building)", &idx2, gen2.mapping_version),
    ] {
        // Under `dynamic: strict`, each index accepts only its own shape.
        let (own, other) = shape_fields(version);
        for event in [&pre1, &live_insert, &live_to_edit] {
            let source = stored_source(idx, community, event).await;
            assert!(source.get(own).is_some(), "{label}: {source}");
            assert!(source.get(other).is_none(), "{label}: {source}");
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

    // `retire` must refuse gen 1 immediately because the 65s drain window has not elapsed.
    let err = generations::retire(&db, &base, 1)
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
        generations::retire(&db, &base, 1)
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
        .strip_suffix(&format!("messages-v{MAPPING_VERSION}"))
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
        generations::retire(&db, &base, 3).await.expect("retire"),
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
