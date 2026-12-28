//! PostgreSQL contract for the search outbox: what admission queues and what
//! a claim reads back. The community-deletion fence and purge are covered in
//! `deletion::postgres_tests::search_outbox_is_fenced_and_purged`.
//!
//! nextest runs each test in its own process, so [`search_outbox::enable`]
//! does not leak between tests.
use crate::{event, search_outbox, Db, DbConfig, Scope};
use buzz_core::CommunityId;
use chrono::DateTime;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

async fn connect() -> Db {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    Db::new(&DbConfig {
        database_url,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database")
}

async fn create_community(pool: &PgPool) -> CommunityId {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("search-outbox-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("create community");
    CommunityId::from_uuid(id)
}

async fn create_dm(pool: &PgPool, community: CommunityId, author: &Keys) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, channel_type, created_by) \
         VALUES ($1, $2, $3, 'dm', $4)",
    )
    .bind(id)
    .bind(community.as_uuid())
    .bind(format!("dm-{}", id.simple()))
    .bind(author.public_key().to_bytes().as_slice())
    .execute(pool)
    .await
    .expect("create channel");
    id
}

fn signed(keys: &Keys, kind: u16, content: &str, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign event")
}

async fn queued(pool: &PgPool, community: CommunityId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM search_outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .fetch_one(pool)
        .await
        .expect("count outbox rows")
}

/// An admitted message queues one row; a claim reads back its current state,
/// including fields from other tables, and completing it empties the queue.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_reads_the_current_state_of_queued_events() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let agent = Keys::generate();
    let owner = Keys::generate();
    let mentioned = Keys::generate();
    let channel = create_dm(pool, community, &agent).await;
    sqlx::query("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)")
        .bind(community.as_uuid())
        .bind(agent.public_key().to_bytes().as_slice())
        .bind(owner.public_key().to_bytes().as_slice())
        .execute(pool)
        .await
        .expect("register agent");

    let root = signed(&agent, 9, "root message", vec![]);
    db.insert_event(Scope::Channel(community, channel), &root)
        .await
        .expect("insert root");
    let reply = signed(
        &agent,
        9,
        "reply mentioning someone",
        vec![Tag::public_key(mentioned.public_key())],
    );
    let root_created = DateTime::from_timestamp(root.created_at.as_secs() as i64, 0).unwrap();
    let reply_created = DateTime::from_timestamp(reply.created_at.as_secs() as i64, 0).unwrap();
    db.insert_event_with_thread_metadata(
        Scope::Channel(community, channel),
        &reply,
        Some(event::ThreadMetadataParams {
            event_id: reply.id.as_bytes(),
            event_created_at: reply_created,
            channel_id: channel,
            parent_event_id: Some(root.id.as_bytes()),
            parent_event_created_at: Some(root_created),
            root_event_id: Some(root.id.as_bytes()),
            root_event_created_at: Some(root_created),
            depth: 1,
            broadcast: false,
        }),
    )
    .await
    .expect("insert reply");
    assert_eq!(queued(pool, community).await, 2);

    let batch = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    assert_eq!(batch.community(), community);
    assert!(batch.removed.is_empty());
    let doc = batch
        .documents
        .iter()
        .find(|doc| doc.event_id == *reply.id.as_bytes())
        .expect("reply document");
    assert_eq!(doc.kind, 9);
    assert_eq!(doc.pubkey, agent.public_key().to_bytes());
    assert_eq!(doc.channel_id, Some(channel));
    assert_eq!(doc.created_at, reply_created);
    assert_eq!(doc.content, "reply mentioning someone");
    assert_eq!(doc.channel_type.as_deref(), Some("dm"));
    assert_eq!(doc.author_owner, Some(owner.public_key().to_bytes()));
    assert_eq!(doc.thread_root, Some(*root.id.as_bytes()));
    assert_eq!(doc.mentions, vec![mentioned.public_key().to_hex()]);
    batch.complete().await.expect("complete");
    assert_eq!(queued(pool, community).await, 0);
    assert!(search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .is_none());
}

/// A claimed event that was deleted after it was queued comes back as
/// removed, not as a document.
/// Linking an owner queues the author's live messages again, so their
/// documents gain the owner; a second link queues nothing. Each row is one
/// writer that links owners.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn linking_an_owner_queues_the_authors_messages() {
    type Link = for<'a> fn(
        &'a Db,
        CommunityId,
        &'a Keys,
        &'a Keys,
    ) -> futures_util::future::BoxFuture<'a, ()>;
    let links: [(&str, Link); 2] = [
        ("authentication", |db, community, agent, owner| {
            Box::pin(async move {
                db.set_agent_owner_for_authorization(
                    Scope::Home(community),
                    &agent.public_key().to_bytes(),
                    &owner.public_key().to_bytes(),
                )
                .await
                .expect("link owner");
            })
        }),
        ("invite claim", |db, community, agent, owner| {
            Box::pin(async move {
                // The membership snapshot it returns is not under test.
                drop(
                    db.claim_relay_membership_with_owner(
                        Scope::Home(community),
                        &agent.public_key().to_hex(),
                        "member",
                        None,
                        Some(&owner.public_key().to_hex()),
                        &Keys::generate(),
                    )
                    .await
                    .expect("claim with owner"),
                );
            })
        }),
    ];
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    for (path, link) in links {
        let community = create_community(pool).await;
        let agent = Keys::generate();
        let owner = Keys::generate();
        for keys in [&agent, &owner] {
            db.ensure_user(Scope::Home(community), &keys.public_key().to_bytes())
                .await
                .expect("ensure user");
        }
        let channel = create_dm(pool, community, &agent).await;
        let live = signed(&agent, 9, "before the link", vec![]);
        let deleted = signed(&agent, 9, "deleted before the link", vec![]);
        let reaction = signed(&agent, 7, "+", vec![]);
        for event in [&live, &deleted, &reaction] {
            db.insert_event(Scope::Channel(community, channel), event)
                .await
                .expect("insert event");
        }
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(deleted.id.as_bytes().as_slice())
            .execute(pool)
            .await
            .expect("delete event");
        let batch = search_outbox::claim_batch(pool, 10, &[])
            .await
            .expect("claim")
            .expect("a batch");
        assert_eq!(batch.documents[0].author_owner, None, "{path}");
        batch.complete().await.expect("complete");

        link(&db, community, &agent, &owner).await;
        assert_eq!(queued(pool, community).await, 1, "{path}");
        let batch = search_outbox::claim_batch(pool, 10, &[])
            .await
            .expect("claim")
            .expect("a batch");
        let [doc] = batch.documents.as_slice() else {
            panic!("{path}: one document, got {:?}", batch.documents);
        };
        assert_eq!(doc.event_id, *live.id.as_bytes(), "{path}");
        assert_eq!(
            doc.author_owner,
            Some(owner.public_key().to_bytes()),
            "{path}"
        );
        batch.complete().await.expect("complete");

        link(&db, community, &agent, &owner).await;
        assert_eq!(queued(pool, community).await, 0, "{path}: already linked");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_reports_deleted_events_as_removed() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let message = signed(&Keys::generate(), 9, "soon deleted", vec![]);
    db.insert_event(Scope::Home(community), &message)
        .await
        .expect("insert");
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .execute(pool)
        .await
        .expect("delete");

    let batch = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    assert!(batch.documents.is_empty());
    assert_eq!(batch.removed, vec![*message.id.as_bytes()]);
    batch.complete().await.expect("complete");
}

/// Only searchable kinds queue, a rolled-back insert queues nothing, and a
/// batch dropped without completing leaves its rows queued.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_committed_searchable_events_queue() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let keys = Keys::generate();
    db.insert_event(Scope::Home(community), &signed(&keys, 7, "+", vec![]))
        .await
        .expect("insert reaction");
    assert_eq!(queued(pool, community).await, 0, "kind 7 is not searchable");

    let mut tx = db
        .begin_event_write_transaction(crate::WriteScope::Community(community))
        .await
        .expect("begin");
    event::insert_event_in_transaction(&mut tx, &signed(&keys, 9, "rolled back", vec![]), None)
        .await
        .expect("insert");
    tx.rollback().await.expect("rollback");
    assert_eq!(
        queued(pool, community).await,
        0,
        "a rollback queues nothing"
    );

    db.insert_event(Scope::Home(community), &signed(&keys, 9, "kept", vec![]))
        .await
        .expect("insert message");
    let batch = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    drop(batch);
    assert_eq!(
        queued(pool, community).await,
        1,
        "an abandoned batch keeps its row"
    );
}

/// Without [`search_outbox::enable`], admission writes no outbox rows.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn disabled_outbox_queues_nothing() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    db.insert_event(
        Scope::Home(community),
        &signed(&Keys::generate(), 9, "hello", vec![]),
    )
    .await
    .expect("insert");
    assert_eq!(queued(pool, community).await, 0);
}

/// Account deletion queues index changes once an indexing relay has started,
/// even while the outbox and the backfill are both empty.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_index_counts_as_maintained_once_a_relay_enabled_it() {
    let db = connect().await;
    let pool = db.pool();
    let mut conn = pool.acquire().await.expect("connect");
    assert!(!search_outbox::index_maintained(&mut conn)
        .await
        .expect("read before enabling"));
    // Mutation: drop the sequence check from index_maintained → RED.
    search_outbox::enable(pool).await.expect("enable outbox");
    assert!(search_outbox::index_maintained(&mut conn)
        .await
        .expect("read after enabling"));
}

/// Enabling fails, and leaves admission unchanged, while the version
/// sequence or the table is missing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn enable_requires_the_table() {
    let db = connect().await;
    let pool = db.pool();
    sqlx::query("DROP SEQUENCE search_index_version")
        .execute(pool)
        .await
        .expect("drop sequence");
    search_outbox::enable(pool)
        .await
        .expect_err("enable refuses a database without the version sequence");
    sqlx::query("DROP TABLE search_outbox")
        .execute(pool)
        .await
        .expect("drop table");
    search_outbox::enable(pool)
        .await
        .expect_err("enable refuses a database without the table");
    let community = create_community(pool).await;
    db.insert_event(
        Scope::Home(community),
        &signed(&Keys::generate(), 9, "still stored", vec![]),
    )
    .await
    .expect("admission works with the outbox off");
}

/// A claim passes over communities it is told to skip and communities whose
/// rows another worker holds.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_passes_over_skipped_and_held_communities() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let first = create_community(pool).await;
    let second = create_community(pool).await;
    let keys = Keys::generate();
    for community in [first, second] {
        db.insert_event(Scope::Home(community), &signed(&keys, 9, "queued", vec![]))
            .await
            .expect("insert");
    }

    let held = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    assert_eq!(held.community(), first, "the oldest row's community");
    let other = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("another worker's batch");
    assert_eq!(other.community(), second);
    drop(other);
    drop(held);

    let skipping = search_outbox::claim_batch(pool, 10, &[first])
        .await
        .expect("claim")
        .expect("a batch");
    assert_eq!(skipping.community(), second);
    drop(skipping);
    assert!(search_outbox::claim_batch(pool, 10, &[first, second])
        .await
        .expect("claim")
        .is_none());
}

/// Two workers can claim one community at once, but never rows of the same
/// event. A message changed or deleted while a batch holds its earlier row
/// gets a new row that no concurrent batch can claim; it is claimed, with the
/// newer state, only once the holding batch completes. So a stale state
/// never overwrites a newer one, and a delete is never followed by a stale
/// write.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_of_one_community_never_share_an_event() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let keys = Keys::generate();
    for n in 0..200 {
        db.insert_event(
            Scope::Home(community),
            &signed(&keys, 9, &format!("message {n}"), vec![]),
        )
        .await
        .expect("insert");
    }

    let first = search_outbox::claim_batch_share(pool, 1000, &[], 2)
        .await
        .expect("claim")
        .expect("a batch");
    let changed = first.documents[0].event_id;
    let deleted = first.documents[1].event_id;
    // What an edit and a deletion queue while the first batch is in flight.
    for event in [changed, deleted] {
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
             SELECT community_id, id, created_at FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(event.as_slice())
        .execute(pool)
        .await
        .expect("queue a change");
    }
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted.as_slice())
        .execute(pool)
        .await
        .expect("delete");

    let second = search_outbox::claim_batch_share(pool, 1000, &[], 2)
        .await
        .expect("claim")
        .expect("a concurrent batch of the same community");
    assert_eq!(second.community(), community);
    let events =
        |batch: &search_outbox::SearchOutboxBatch| -> std::collections::BTreeSet<[u8; 32]> {
            batch
                .documents
                .iter()
                .map(|document| document.event_id)
                .chain(batch.removed.iter().copied())
                .collect()
        };
    let (held, concurrent) = (events(&first), events(&second));
    assert!(!concurrent.is_empty());
    assert!(
        held.is_disjoint(&concurrent),
        "two batches in flight hold the same event"
    );
    drop(second);
    first.complete().await.expect("complete");

    // Only now are the changes claimed, with their current state.
    let after = search_outbox::claim_batch(pool, 1000, &[])
        .await
        .expect("claim")
        .expect("a batch");
    assert!(after
        .documents
        .iter()
        .any(|document| document.event_id == changed));
    assert!(after.removed.contains(&deleted));
    assert!(after
        .documents
        .iter()
        .all(|document| document.event_id != deleted));
    after.complete().await.expect("complete");
    assert_eq!(queued(pool, community).await, 0);
}

/// A worker whose share of the queue head is held by another batch still
/// claims rows from the other partitions, instead of coming back empty and
/// leaving the drain while rows remain.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claim_looks_past_a_held_queue_head() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let keys = Keys::generate();
    let partition =
        |event: &Event| i32::from(event.id.as_bytes()[0]) % search_outbox::CLAIM_PARTITIONS;
    // With batches of 1 among 2 workers, the head is the oldest 4 rows.
    let mut head = std::collections::BTreeSet::new();
    for n in 0..4 {
        let event = signed(&keys, 9, &format!("head {n}"), vec![]);
        head.insert(partition(&event));
        db.insert_event(Scope::Home(community), &event)
            .await
            .expect("insert");
    }
    let behind = (0..)
        .map(|n| signed(&keys, 9, &format!("behind {n}"), vec![]))
        .find(|event| !head.contains(&partition(event)))
        .expect("an event outside the head's partitions");
    db.insert_event(Scope::Home(community), &behind)
        .await
        .expect("insert");

    let first = search_outbox::claim_batch_share(pool, 1, &[], 2)
        .await
        .expect("claim")
        .expect("a batch");
    let second = search_outbox::claim_batch_share(pool, 1, &[], 2)
        .await
        .expect("claim")
        .expect("a batch from past the held head");
    assert_eq!(second.documents.len(), 1);
    assert_eq!(second.documents[0].event_id, *behind.id.as_bytes());
    drop(second);
    drop(first);
}

/// A claim reports the session's idle-transaction limit, which the indexer
/// keeps its index write inside, and no limit when the session sets none.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claim_reports_the_session_idle_limit() {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    for (idle_txn_timeout_ms, expected) in [
        (0, None),
        (90_000, Some(std::time::Duration::from_secs(90))),
    ] {
        let db = Db::new(&DbConfig {
            database_url: database_url.clone(),
            idle_txn_timeout_ms,
            ..DbConfig::default()
        })
        .await
        .expect("connect to isolated database");
        let pool = db.pool();
        search_outbox::enable(pool).await.expect("enable outbox");
        let community = create_community(pool).await;
        db.insert_event(
            Scope::Home(community),
            &signed(&Keys::generate(), 9, "hello", vec![]),
        )
        .await
        .expect("insert");

        let batch = search_outbox::claim_batch_share(pool, 1000, &[], 1)
            .await
            .expect("claim")
            .expect("a batch");
        // Mutation: report the raw setting without the zero filter → RED.
        assert_eq!(batch.idle_limit, expected, "{idle_txn_timeout_ms}");
        batch.complete().await.expect("complete");
    }
}

/// The indexer's own pool opens nothing until used, allows its workers plus
/// two, and installs the writer's idle-transaction limit, which sizes the
/// indexer's bulk requests. Its connection setup and its claim's checkout are
/// counted under `pool_role="search_indexer"`, not as the serving writer's.
/// Mutation: connect the pool without the writer session hook → RED (no
/// idle limit). Mutation: count either under the writer's role → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_indexer_pool_claims_under_the_writer_idle_limit() {
    let db = connect().await;
    let config = DbConfig {
        database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
            .expect("Postgres wrapper must provide an isolated database URL"),
        idle_txn_timeout_ms: 90_000,
        ..DbConfig::default()
    };
    let indexer_pool = crate::SearchIndexerPool::connect(&config, 4).expect("indexer pool");
    let stats = indexer_pool.pool_stats();
    assert_eq!((stats.size, stats.max), (0, 6));

    search_outbox::enable(db.pool())
        .await
        .expect("enable outbox");
    let community = create_community(db.pool()).await;
    db.insert_event(
        Scope::Home(community),
        &signed(&Keys::generate(), 9, "hello", vec![]),
    )
    .await
    .expect("insert");
    // The test runtime has one thread, so the pool's connect hook records
    // here too.
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let recording = metrics::set_default_local_recorder(&recorder);
    let batch = indexer_pool
        .search_outbox_store()
        .claim_batch_share(1000, &[], 1)
        .await
        .expect("claim")
        .expect("a batch");
    assert_eq!(batch.idle_limit, Some(std::time::Duration::from_secs(90)));
    batch.complete().await.expect("complete");
    drop(recording);

    let roles_of = |metric: &str, label: (&str, &str)| -> std::collections::BTreeSet<String> {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == metric)
            .filter(|(key, ..)| key.key().labels().any(|l| (l.key(), l.value()) == label))
            .filter_map(|(key, ..)| {
                key.key()
                    .labels()
                    .find(|l| l.key() == "pool_role")
                    .map(|l| l.value().to_owned())
            })
            .collect()
    };
    let indexer = std::collections::BTreeSet::from(["search_indexer".to_owned()]);
    assert_eq!(
        roles_of(
            "buzz_db_pool_acquire_started_total",
            ("operation", "maintenance")
        ),
        indexer,
        "the claim's checkout is the indexer pool's"
    );
    assert!(
        roles_of("buzz_db_connection_step_attempts_total", ("step", "ready"))
            .contains("search_indexer"),
        "the pool's connection setup is its own"
    );
}

async fn seed_generation(pool: &PgPool, generation: i64, state: &str) {
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         VALUES ($1, $2, $3, 3, $4, now())",
    )
    .bind(generation)
    .bind(format!("test-messages-v3-g{generation}"))
    .bind(format!("test-messages-v3-g{generation}-write"))
    .bind(state)
    .execute(pool)
    .await
    .expect("seed generation");
}

async fn outbox_rows_for(
    pool: &PgPool,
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

/// Every divergence case in `complete_for_generations` leaves the exact
/// expected surviving rows: narrow in place when one generation is unfinished,
/// insert a second row only when two generations end in different unfinished
/// states, and keep one `NULL` row when both end in the same unfinished state.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn complete_for_generations_splits_on_every_divergence_case() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    seed_generation(pool, 1, "active").await;
    seed_generation(pool, 2, "building").await;
    let community = create_community(pool).await;
    let keys = Keys::generate();

    let both_ok = signed(&keys, 9, "both ok", vec![]);
    let active_ok_building_retry = signed(&keys, 9, "building retry", vec![]);
    let active_ok_building_park = signed(&keys, 9, "building park", vec![]);
    let active_park_building_retry = signed(&keys, 9, "diverged park and retry", vec![]);
    let both_park = signed(&keys, 9, "both park", vec![]);
    let both_retry = signed(&keys, 9, "both retry", vec![]);

    for event in [
        &both_ok,
        &active_ok_building_retry,
        &active_ok_building_park,
        &active_park_building_retry,
        &both_park,
        &both_retry,
    ] {
        db.insert_event(Scope::Home(community), event)
            .await
            .expect("insert");
    }

    let batch = search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[1, 2])
        .await
        .expect("claim")
        .expect("batch");
    assert_eq!(batch.documents.len(), 6);

    batch
        .complete_for_generations(&[
            search_outbox::GenerationOutcome {
                generation: 1,
                retry: vec![*both_retry.id.as_bytes()],
                park: vec![
                    *active_park_building_retry.id.as_bytes(),
                    *both_park.id.as_bytes(),
                ],
            },
            search_outbox::GenerationOutcome {
                generation: 2,
                retry: vec![
                    *active_ok_building_retry.id.as_bytes(),
                    *active_park_building_retry.id.as_bytes(),
                    *both_retry.id.as_bytes(),
                ],
                park: vec![
                    *active_ok_building_park.id.as_bytes(),
                    *both_park.id.as_bytes(),
                ],
            },
        ])
        .await
        .expect("complete_for_generations");

    assert_eq!(
        outbox_rows_for(pool, community, both_ok.id.as_bytes()).await,
        vec![]
    );
    assert_eq!(
        outbox_rows_for(pool, community, active_ok_building_retry.id.as_bytes()).await,
        vec![(Some(2), false)]
    );
    assert_eq!(
        outbox_rows_for(pool, community, active_ok_building_park.id.as_bytes()).await,
        vec![(Some(2), true)]
    );
    assert_eq!(
        outbox_rows_for(pool, community, active_park_building_retry.id.as_bytes()).await,
        vec![(Some(1), true), (Some(2), false)]
    );
    assert_eq!(
        outbox_rows_for(pool, community, both_park.id.as_bytes()).await,
        vec![(None, true)]
    );
    assert_eq!(
        outbox_rows_for(pool, community, both_retry.id.as_bytes()).await,
        vec![(None, false)]
    );
}

/// If a new generation becomes writable (`building`) between claim and
/// completion, a `NULL` row is narrowed to that generation instead of deleted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn generation_becoming_writable_between_claim_and_completion_narrows_row() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    seed_generation(pool, 1, "active").await;
    let community = create_community(pool).await;
    let event = signed(&Keys::generate(), 9, "mid-flight building", vec![]);
    db.insert_event(Scope::Home(community), &event)
        .await
        .expect("insert");

    let batch = search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[1])
        .await
        .expect("claim")
        .expect("batch");

    // Generation 2 becomes writable before completion commits.
    seed_generation(pool, 2, "building").await;

    batch
        .complete_for_generations(&[search_outbox::GenerationOutcome {
            generation: 1,
            retry: vec![],
            park: vec![],
        }])
        .await
        .expect("complete");

    assert_eq!(
        outbox_rows_for(pool, community, event.id.as_bytes()).await,
        vec![(Some(2), false)]
    );
}

/// Rows tagged with a `retiring` or `retired` generation are deleted at claim;
/// rows tagged with a generation the leader does not know are left alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retired_and_retiring_tagged_rows_dropped_at_claim_unknown_left_alone() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    seed_generation(pool, 1, "retired").await;
    seed_generation(pool, 2, "retiring").await;
    seed_generation(pool, 3, "active").await;
    let community = create_community(pool).await;
    let keys = Keys::generate();

    let retired_ev = signed(&keys, 9, "retired", vec![]);
    let retiring_ev = signed(&keys, 9, "retiring", vec![]);
    let unknown_ev = signed(&keys, 9, "unknown", vec![]);
    let live_ev = signed(&keys, 9, "live", vec![]);

    for (ev, gen_tag) in [
        (&retired_ev, Some(1i64)),
        (&retiring_ev, Some(2i64)),
        (&unknown_ev, Some(99i64)),
    ] {
        sqlx::query(
            "INSERT INTO search_outbox \
                 (community_id, event_id, event_created_at, generation) \
             VALUES ($1, $2, now(), $3)",
        )
        .bind(community.as_uuid())
        .bind(ev.id.as_bytes().as_slice())
        .bind(gen_tag)
        .execute(pool)
        .await
        .expect("insert tagged row");
    }

    // With only retired, retiring, and unknown rows, claim drops retired and
    // retiring rows without returning a batch and leaves the unknown row alone.
    assert!(
        search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[3])
            .await
            .expect("claim")
            .is_none()
    );
    assert_eq!(
        outbox_rows_for(pool, community, retired_ev.id.as_bytes()).await,
        vec![]
    );
    assert_eq!(
        outbox_rows_for(pool, community, retiring_ev.id.as_bytes()).await,
        vec![]
    );
    assert_eq!(
        outbox_rows_for(pool, community, unknown_ev.id.as_bytes()).await,
        vec![(Some(99), false)]
    );

    // Adding a live NULL row alongside the unknown row claims only the live row.
    db.insert_event(Scope::Home(community), &live_ev)
        .await
        .expect("insert live");
    let batch = search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[3])
        .await
        .expect("claim")
        .expect("live batch");
    assert_eq!(batch.documents.len(), 1);
    assert_eq!(batch.documents[0].event_id, *live_ev.id.as_bytes());
    batch
        .complete_for_generations(&[search_outbox::GenerationOutcome {
            generation: 3,
            retry: vec![],
            park: vec![],
        }])
        .await
        .expect("complete");
    assert_eq!(
        outbox_rows_for(pool, community, live_ev.id.as_bytes()).await,
        vec![]
    );
    assert_eq!(
        outbox_rows_for(pool, community, unknown_ev.id.as_bytes()).await,
        vec![(Some(99), false)]
    );
}

/// Generation-aware parked cleanup: success in one generation clears only
/// parked rows for that generation; `NULL` parked rows are cleared only when
/// every writable generation succeeds.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn parked_cleanup_is_generation_aware() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    seed_generation(pool, 1, "active").await;
    seed_generation(pool, 2, "building").await;
    let community = create_community(pool).await;
    let event = signed(&Keys::generate(), 9, "parked cleanup", vec![]);
    db.insert_event(Scope::Home(community), &event)
        .await
        .expect("insert");

    // Pre-seed parked rows for gen 1, gen 2, and NULL.
    for gen_tag in [Some(1i64), Some(2i64), None] {
        sqlx::query(
            "INSERT INTO search_outbox \
                 (community_id, event_id, event_created_at, parked_at, generation) \
             VALUES ($1, $2, now(), now() - interval '10 minutes', $3)",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(gen_tag)
        .execute(pool)
        .await
        .expect("insert parked row");
    }

    // Active batch: gen 1 succeeds, gen 2 transiently fails.
    let batch = search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[1, 2])
        .await
        .expect("claim")
        .expect("batch");
    batch
        .complete_for_generations(&[
            search_outbox::GenerationOutcome {
                generation: 1,
                retry: vec![],
                park: vec![],
            },
            search_outbox::GenerationOutcome {
                generation: 2,
                retry: vec![*event.id.as_bytes()],
                park: vec![],
            },
        ])
        .await
        .expect("complete");

    // Gen 1's parked row is gone; NULL parked row and gen 2's parked row
    // remain, alongside the narrowed unparked row for gen 2.
    assert_eq!(
        outbox_rows_for(pool, community, event.id.as_bytes()).await,
        vec![(None, true), (Some(2), false), (Some(2), true)]
    );

    // Next: a fresh NULL row succeeds in both gen 1 and gen 2, clearing both
    // gen 2's parked row and the NULL parked row.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
         VALUES ($1, $2, now())",
    )
    .bind(community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert fresh NULL row");

    let batch = search_outbox::claim_batch_share_for(pool, 100, &[], 1, &[1, 2])
        .await
        .expect("claim")
        .expect("batch");
    batch
        .complete_for_generations(&[
            search_outbox::GenerationOutcome {
                generation: 1,
                retry: vec![],
                park: vec![],
            },
            search_outbox::GenerationOutcome {
                generation: 2,
                retry: vec![],
                park: vec![],
            },
        ])
        .await
        .expect("complete");

    assert_eq!(
        outbox_rows_for(pool, community, event.id.as_bytes()).await,
        vec![]
    );
}

/// A backfill that walks a community in small steps queues every searchable
/// event once, newest first, including events that share one `created_at`
/// across a step boundary (the cursor is `(created_at, id)`, not a time).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_steps_walk_every_event_once_across_equal_timestamps() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let keys = Keys::generate();

    // Five events: three share one second, so a step of two ends inside it.
    let base = nostr::Timestamp::now().as_secs() - 1_000;
    let mut expected = Vec::new();
    for (i, offset) in [0u64, 10, 10, 10, 20].into_iter().enumerate() {
        let event = EventBuilder::new(Kind::Custom(9), format!("walked message {i}"))
            .custom_created_at(nostr::Timestamp::from_secs(base + offset))
            .sign_with_keys(&keys)
            .expect("sign event");
        db.insert_event(Scope::Home(community), &event)
            .await
            .expect("insert");
        expected.push(event.id.as_bytes().to_vec());
    }
    sqlx::query("DELETE FROM search_outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("clear outbox");
    crate::search_index::register_first(
        pool,
        crate::search_index::GenerationNames {
            index_name: "test-walk-g1".into(),
            write_alias: "test-walk-g1-write".into(),
        },
        4,
        true,
    )
    .await
    .expect("register gen 1");

    let mut steps = Vec::new();
    loop {
        let step = crate::search_backfill::step(pool, 2, &[], 1)
            .await
            .expect("backfill step")
            .expect("a community to backfill");
        let done = step.completed;
        steps.push(step.queued);
        assert!(steps.len() <= 4, "the walk must end: {steps:?}");
        if done {
            break;
        }
    }
    assert_eq!(steps, [2, 2, 1]);

    let mut queued: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT event_id FROM search_outbox WHERE community_id = $1 ORDER BY event_id",
    )
    .bind(community.as_uuid())
    .fetch_all(pool)
    .await
    .expect("read outbox");
    expected.sort();
    queued.sort();
    assert_eq!(queued, expected, "each event is queued once");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_step_is_fenced_by_current_backfill_generation() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let keys = Keys::generate();

    // Seed two searchable messages before recording generations.
    for i in 0..2 {
        let event = signed(&keys, 9, &format!("fenced message {i}"), vec![]);
        db.insert_event(Scope::Home(community), &event)
            .await
            .expect("insert");
    }
    sqlx::query("DELETE FROM search_outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("clear outbox");

    // Register gen 1 active and complete its backfill.
    let gen1 = crate::search_index::register_first(
        pool,
        crate::search_index::GenerationNames {
            index_name: "test-v4-g1".into(),
            write_alias: "test-v4-g1-write".into(),
        },
        4,
        true,
    )
    .await
    .expect("register gen 1");
    assert_eq!(gen1.generation, 1);

    let step1 = crate::search_backfill::step(pool, 100, &[], 1)
        .await
        .expect("backfill gen 1")
        .expect("step");
    assert_eq!(step1.queued, 2);
    assert!(step1.completed);
    assert_eq!(
        crate::search_backfill::remaining(pool, 1)
            .await
            .expect("remaining"),
        0
    );
    // Gen 1's backfill tagged its outbox rows with generation = 1.
    let tagged_gen1: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND generation = 1",
    )
    .bind(community.as_uuid())
    .fetch_one(pool)
    .await
    .expect("count gen 1 rows");
    assert_eq!(tagged_gen1, 2);
    sqlx::query("DELETE FROM search_outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("clear outbox");

    // Start gen 2 as building.
    let gen2 = crate::search_index::start(
        pool,
        &|n| crate::search_index::GenerationNames {
            index_name: format!("test-v4-g{n}"),
            write_alias: format!("test-v4-g{n}-write"),
        },
        4,
        &[4],
    )
    .await
    .expect("start")
    .expect("building gen 2");
    assert_eq!(gen2.generation, 2);

    // A stale backfill step for gen 1 while gen 2 is building must do nothing.
    assert_eq!(
        crate::search_backfill::step(pool, 100, &[], 1)
            .await
            .expect("stale gen 1 step"),
        None
    );

    // Backfill 1 of 2 events for gen 2 (leaving search_backfill on gen 2, incomplete).
    let step2 = crate::search_backfill::step(pool, 1, &[], 2)
        .await
        .expect("backfill gen 2")
        .expect("step");
    assert_eq!(step2.queued, 1);
    assert!(!step2.completed);
    let tagged_gen2: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND generation = 2",
    )
    .bind(community.as_uuid())
    .fetch_one(pool)
    .await
    .expect("count gen 2 rows");
    assert_eq!(tagged_gen2, 1);

    // Abort gen 2: marks gen 2 retiring and restores search_backfill to gen 1 complete.
    let active_after_abort = crate::search_index::abort_building(pool, 2)
        .await
        .expect("abort")
        .expect("active gen 1");
    assert_eq!(active_after_abort, 1);
    assert_eq!(
        crate::search_backfill::remaining(pool, 1)
            .await
            .expect("remaining after abort"),
        0
    );

    // A stale backfill step for aborted gen 2 must change nothing (no reset of
    // search_backfill, no new outbox rows).
    assert_eq!(
        crate::search_backfill::step(pool, 100, &[], 2)
            .await
            .expect("stale gen 2 step after abort"),
        None
    );
    assert_eq!(
        crate::search_backfill::remaining(pool, 1)
            .await
            .expect("remaining still 0 after stale step"),
        0
    );
    let tagged_gen2_after: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND generation = 2",
    )
    .bind(community.as_uuid())
    .fetch_one(pool)
    .await
    .expect("count gen 2 rows after stale step");
    assert_eq!(tagged_gen2_after, 1);

    // Now start gen 3, complete its backfill, promote gen 3, and verify a
    // stale step for retiring gen 1 changes nothing.
    let gen3 = crate::search_index::start(
        pool,
        &|n| crate::search_index::GenerationNames {
            index_name: format!("test-v4-g{n}"),
            write_alias: format!("test-v4-g{n}-write"),
        },
        4,
        &[4],
    )
    .await
    .expect("start gen 3")
    .expect("building gen 3");
    assert_eq!(gen3.generation, 3);
    let step3 = crate::search_backfill::step(pool, 100, &[], 3)
        .await
        .expect("backfill gen 3")
        .expect("step");
    assert!(step3.completed);

    let (demoted, promoted) = crate::search_index::promote(pool, 3)
        .await
        .expect("promote")
        .expect("promoted");
    assert_eq!(demoted, 1);
    assert_eq!(promoted.generation, 3);
    assert!(promoted.promoted_age.is_some());

    // Stale step for now-retiring gen 1 must do nothing and preserve gen 3's
    // completed backfill progress.
    assert_eq!(
        crate::search_backfill::step(pool, 100, &[], 1)
            .await
            .expect("stale gen 1 step after promote"),
        None
    );
    assert_eq!(
        crate::search_backfill::remaining(pool, 3)
            .await
            .expect("gen 3 backfill still complete"),
        0
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn promote_readiness_counts_tagged_rows_and_ignores_null_parked() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let keys = Keys::generate();

    let e1 = signed(&keys, 9, "one", vec![]);
    let e2 = signed(&keys, 9, "two", vec![]);
    let e3 = signed(&keys, 9, "three", vec![]);
    let e4 = signed(&keys, 9, "four", vec![]);

    // 1. Unparked row tagged for building gen 2.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
         VALUES ($1, $2, now(), 2)",
    )
    .bind(community.as_uuid())
    .bind(e1.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert building queued");

    // 2. Parked row tagged for building gen 2.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, parked_at) \
         VALUES ($1, $2, now(), 2, now() - interval '5 minutes')",
    )
    .bind(community.as_uuid())
    .bind(e2.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert building parked");

    // 3. Parked NULL row from before start — must NOT count as building_parked
    //    and must NOT affect oldest_null_lag.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, created_at, parked_at) \
         VALUES ($1, $2, now(), NULL, now() - interval '1 hour', now() - interval '1 hour')",
    )
    .bind(community.as_uuid())
    .bind(e3.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert null parked");

    // 4. Unparked NULL row that is 120 seconds old.
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, created_at) \
         VALUES ($1, $2, now(), NULL, now() - interval '120 seconds')",
    )
    .bind(community.as_uuid())
    .bind(e4.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("insert old null queued");

    let status = db
        .search_outbox_store()
        .promote_readiness(2)
        .await
        .expect("promote_readiness");
    assert_eq!(status.building_queued, 1);
    assert_eq!(status.building_parked, 1);
    let lag = status.oldest_null_lag.expect("oldest_null_lag");
    assert!(
        lag >= std::time::Duration::from_secs(115) && lag <= std::time::Duration::from_secs(180),
        "expected ~120s lag (not 1h from parked NULL row), got {lag:?}"
    );
}

/// Pending generic `search.index` items hold a promotion like legacy rows: one
/// tagged with `building` counts as queued, and an untagged one sets the live
/// lag. Finished items, items for another generation and items of another
/// kind count for nothing.
///
/// Mutation: drop either generic subquery from `promote_readiness`, or match
/// only an explicit `null` tag -> RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn promote_readiness_counts_pending_generic_index_items() {
    let db = connect().await;
    let pool = db.pool();
    let community = create_community(pool).await;
    let item = |kind: &'static str, payload: serde_json::Value, state: &'static str, age: i32| {
        sqlx::query(
            "INSERT INTO outbox (community_id, channel_id, id, kind, payload, state, attempts, \
               max_attempts, next_attempt_at, created_at, finished_at) \
             VALUES ($1, $2, gen_random_uuid(), $3, $4, $5, 0, 50, \
               CASE WHEN $5 = 'pending' THEN now() END, now() - make_interval(secs => $6), \
               CASE WHEN $5 = 'pending' THEN NULL ELSE now() END)",
        )
        .bind(community.as_uuid())
        .bind(crate::HOME_CHANNEL_ID)
        .bind(kind)
        .bind(payload)
        .bind(state)
        .bind(f64::from(age))
        .execute(pool)
    };
    let kind = search_outbox::INDEX_ITEM_KIND;
    let readiness = || async {
        db.search_outbox_store()
            .promote_readiness(2)
            .await
            .expect("promote_readiness")
    };

    item(kind, serde_json::json!({"generation": 2}), "done", 600)
        .await
        .expect("done tagged item");
    item(kind, serde_json::json!({"generation": 5}), "pending", 600)
        .await
        .expect("other generation");
    item(kind, serde_json::json!({}), "failed", 600)
        .await
        .expect("failed untagged item");
    item("push.wake", serde_json::json!({}), "pending", 600)
        .await
        .expect("other kind");
    let status = readiness().await;
    assert_eq!(status.building_queued, 0);
    assert_eq!(status.oldest_null_lag, None);

    item(kind, serde_json::json!({"generation": 2}), "pending", 0)
        .await
        .expect("tagged item");
    item(
        kind,
        serde_json::json!({"generation": null}),
        "pending",
        120,
    )
    .await
    .expect("untagged item");
    let status = readiness().await;
    assert_eq!(status.building_queued, 1);
    let lag = status.oldest_null_lag.expect("oldest_null_lag");
    assert!(
        lag >= Duration::from_secs(115) && lag <= Duration::from_secs(180),
        "expected ~120s lag from the untagged item, got {lag:?}"
    );

    // The writer leaves the key out of an untagged payload; that item is
    // older, so its age wins.
    let written = search_outbox::IndexRequest {
        event_id: [7; 32],
        event_created_at: DateTime::UNIX_EPOCH,
        generation: None,
    }
    .payload();
    assert!(written.get("generation").is_none());
    item(kind, written, "pending", 300)
        .await
        .expect("writer's untagged item");
    let lag = readiness().await.oldest_null_lag.expect("oldest_null_lag");
    assert!(
        lag >= Duration::from_secs(295) && lag <= Duration::from_secs(360),
        "expected ~300s lag from the writer's untagged item, got {lag:?}"
    );
}

/// A claimed channel-less document with the home id has no channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn claim_reads_home_documents_as_channel_less() {
    let db = connect().await;
    let pool = db.pool();
    search_outbox::enable(pool).await.expect("enable outbox");
    let community = create_community(pool).await;
    let author = Keys::generate();
    let message = signed(&author, 9, "home message", vec![]);
    event::insert_event(pool, community, &message, None)
        .await
        .expect("insert home message");
    sqlx::query("UPDATE events SET channel_id = $3 WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .bind(crate::HOME_CHANNEL_ID)
        .execute(pool)
        .await
        .expect("store the home id");

    let batch = search_outbox::claim_batch(pool, 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    let doc = batch
        .documents
        .iter()
        .find(|doc| doc.event_id == *message.id.as_bytes())
        .expect("home document");
    assert_eq!(doc.channel_id, None);
}

/// A message stored in a new community, and the request that indexes it.
async fn stored_request(db: &Db) -> (CommunityId, Event, search_outbox::IndexRequest) {
    let community = create_community(db.pool()).await;
    let author = Keys::generate();
    let message = signed(&author, 9, "index me", vec![]);
    event::insert_event(db.pool(), community, &message, None)
        .await
        .expect("insert message");
    let request = search_outbox::IndexRequest {
        event_id: *message.id.as_bytes(),
        event_created_at: DateTime::from_timestamp(message.created_at.as_secs() as i64, 0).unwrap(),
        generation: None,
    };
    (community, message, request)
}

/// An index write reads the current state of its events, reports a deleted one
/// as removed, and takes a larger version each time.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn index_write_reads_current_state_and_versions() {
    let db = connect().await;
    let (community, message, request) = stored_request(&db).await;
    let store = db.search_outbox_store();

    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    assert_eq!(write.documents.len(), 1);
    assert_eq!(write.documents[0].content, "index me");
    assert!(write.removed.is_empty() && write.busy.is_empty());
    let first = write.version;
    write.finish(&[], &[], &[]).await.expect("finish");

    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(message.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .expect("delete message");
    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    assert!(write.documents.is_empty());
    assert_eq!(write.removed, vec![request.event_id]);
    assert!(write.version > first);
}

/// An index write and a legacy claim never hold one event's partition at once,
/// in either order; the loser is told, not made to wait.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn index_write_and_legacy_claim_exclude_each_other() {
    let db = connect().await;
    search_outbox::enable(db.pool()).await.expect("enable");
    let (community, _, request) = stored_request(&db).await;
    event::insert_event(
        db.pool(),
        community,
        &signed(&Keys::generate(), 9, "other", vec![]),
        None,
    )
    .await
    .expect("insert second message");
    let store = db.search_outbox_store();

    let claim = search_outbox::claim_batch(db.pool(), 10, &[])
        .await
        .expect("claim")
        .expect("a batch");
    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    assert_eq!(write.busy, vec![request.event_id]);
    assert!(write.documents.is_empty());
    write.finish(&[], &[], &[]).await.expect("finish");
    drop(claim);

    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    assert!(write.busy.is_empty());
    // The legacy claim finds the partition held and passes over its rows.
    let claim = search_outbox::claim_batch(db.pool(), 10, &[])
        .await
        .expect("claim");
    assert!(claim.as_ref().is_none_or(|batch| batch
        .documents
        .iter()
        .all(|doc| doc.event_id != request.event_id)));
    drop(claim);
    write.finish(&[], &[], &[]).await.expect("finish");
}

/// Follow-ups are queued by the commit, as pending generic items of the item's
/// channel, and by nothing else.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn index_write_queues_follow_ups_only_when_it_finishes() {
    let db = connect().await;
    let (community, _, request) = stored_request(&db).await;
    let store = db.search_outbox_store();
    let tagged = search_outbox::IndexRequest {
        generation: Some(7),
        ..request
    };
    let follow_up = search_outbox::FollowUp {
        channel_id: None,
        request: tagged,
    };
    let items = || async {
        sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT payload FROM outbox WHERE community_id = $1 AND kind = $2 \
               AND state = 'pending' AND channel_id = $3",
        )
        .bind(community.as_uuid())
        .bind(search_outbox::INDEX_ITEM_KIND)
        .bind(crate::HOME_CHANNEL_ID)
        .fetch_all(db.pool())
        .await
        .expect("items")
    };

    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    drop(write);
    assert!(items().await.is_empty());

    let write = store
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .expect("admitted");
    write.finish(&[follow_up], &[], &[]).await.expect("finish");
    let queued = items().await;
    assert_eq!(queued.len(), 1);
    assert_eq!(
        search_outbox::IndexRequest::from_payload(&queued[0]),
        Some(tagged)
    );
}

/// A community whose deletion has started is not written.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn index_write_refuses_a_community_being_deleted() {
    let db = connect().await;
    let (community, _, request) = stored_request(&db).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("quiesce");
    assert!(db
        .search_outbox_store()
        .begin_index_write(community, &[request])
        .await
        .expect("begin")
        .is_none());
}

/// Whether `pool` ends up with `size` connections, all idle, within `within`.
/// SQLx returns released connections to the pool asynchronously, so a read
/// right after a drop can still see them checked out.
async fn settles_idle(pool: &crate::SearchIndexerPool, size: u32, within: Duration) -> bool {
    tokio::time::timeout(within, async {
        loop {
            let stats = pool.pool_stats();
            if stats.size == size && stats.idle == size {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

/// One connection still checked out keeps a pool from settling idle, so the
/// wait in the handoff test below fails for an old leader that holds one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_held_checkout_keeps_an_indexer_pool_from_settling_idle() {
    let config = DbConfig {
        database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
            .expect("Postgres wrapper must provide an isolated database URL"),
        ..DbConfig::default()
    };
    let pool = crate::SearchIndexerPool::connect(&config, 1).expect("indexer pool");
    let first = pool.pool.acquire().await.expect("a connection");
    let second = pool.pool.acquire().await.expect("a second connection");
    drop(first);
    assert!(!settles_idle(&pool, 2, Duration::from_millis(300)).await);
    drop(second);
    assert!(settles_idle(&pool, 2, Duration::from_secs(10)).await);
}

/// Every search indexer pool, whatever its relay's main pool, opens no
/// connection until used and then holds at most workers + 2. A relay that stops
/// leading keeps its idle ones until the reaper closes them, so while a
/// handoff overlaps the writer demand beyond the main pools is
/// (relays + former leaders) x (workers + 2): each relay's handler pool, and
/// the legacy pool of every current or former leader.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn indexer_pools_cap_at_workers_plus_two_each_through_a_handoff() {
    const WORKERS: usize = 3;
    const CAP: u32 = WORKERS as u32 + 2;
    let config = DbConfig {
        database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
            .expect("Postgres wrapper must provide an isolated database URL"),
        max_connections: 2,
        acquire_timeout_secs: 1,
        ..DbConfig::default()
    };
    let main = Db::new(&config).await.expect("small main pool");
    let pool = || crate::SearchIndexerPool::connect(&config, WORKERS).expect("indexer pool");
    // Two relays, each with a legacy pool and a handler pool.
    let (leader_legacy, leader_handler) = (pool(), pool());
    let (follower_legacy, follower_handler) = (pool(), pool());
    for pool in [
        &leader_legacy,
        &leader_handler,
        &follower_legacy,
        &follower_handler,
    ] {
        let stats = pool.pool_stats();
        assert_eq!(
            (stats.size, stats.max),
            (0, CAP),
            "lazy, and sized from the workers alone"
        );
    }

    // The leader's legacy workers and both relays' handlers write at once.
    let mut held = Vec::new();
    for pool in [&leader_legacy, &leader_handler, &follower_handler] {
        for _ in 0..CAP {
            held.push(
                pool.pool
                    .acquire()
                    .await
                    .expect("a connection up to the cap"),
            );
        }
        assert!(pool.pool.try_acquire().is_none(), "no more than the cap");
        assert_eq!(pool.pool_stats().size, CAP);
    }
    assert_eq!(
        follower_legacy.pool_stats().size,
        0,
        "a follower opens none"
    );
    // Claims and finishes keep using the main pool, which these do not touch.
    assert!(main.pool().size() <= 2);
    sqlx::query("SELECT 1")
        .execute(main.pool())
        .await
        .expect("the main pool still serves");

    // Handoff: the old leader stops, its idle connections stay open, and the
    // follower leads: two legacy pools hold up to the cap each.
    held.clear();
    assert!(
        settles_idle(&leader_legacy, CAP, Duration::from_secs(10)).await,
        "the old leader keeps its idle connections: {:?}",
        leader_legacy.pool_stats()
    );
    for _ in 0..CAP {
        held.push(
            follower_legacy
                .pool
                .acquire()
                .await
                .expect("the new leader's connection"),
        );
    }
    assert_eq!(follower_legacy.pool_stats().size, CAP);
    assert_eq!(leader_legacy.pool_stats().size, CAP);
}
