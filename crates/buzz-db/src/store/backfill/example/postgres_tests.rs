//! PostgreSQL tests for the example definition, through the production
//! store transactions: batches stay bounded, rows past the bound are left
//! alone, nothing changes, a rerun reads the same rows, and validation fails
//! on a row that breaks its invariant.

use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::*;
use super::{EventPosition, EventsWalk};
use crate::test_support::database_url;
use crate::DbConfig;

fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(30),
        batch_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(2),
        validation_timeout: Duration::from_secs(5),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

fn walk(limit: u32) -> EventsWalk {
    EventsWalk::with_batch_limit(NonZeroU32::new(limit).expect("non-zero limit"))
        .expect("valid example id")
}

async fn setup() -> (BackfillStore, PgPool) {
    let db = Db::new(&DbConfig {
        database_url: database_url(),
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database");
    let pool = db.pool.clone();
    (db.backfill_store(), pool)
}

async fn community(pool: &PgPool) -> Uuid {
    community_with(pool, Uuid::new_v4()).await
}

/// A community with a chosen ID, so a test controls how it sorts.
async fn community_with(pool: &PgPool, id: Uuid) -> Uuid {
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("example-{id}.example"))
        .execute(pool)
        .await
        .expect("seed community");
    id
}

/// Insert an event with `id` in `community`, `minutes_ago` before now.
async fn event(pool: &PgPool, community: Uuid, minutes_ago: i64, id: &[u8]) -> EventPosition {
    let at = Utc::now() - chrono::Duration::minutes(minutes_ago);
    event_at(pool, community, at, id).await
}

/// Insert an event with `id` in `community` at `at`.
async fn event_at(pool: &PgPool, community: Uuid, at: DateTime<Utc>, id: &[u8]) -> EventPosition {
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         VALUES ($1, $2, $3, $4, 1, '[]'::jsonb, '', $3) \
         RETURNING created_at",
    )
    .bind(community)
    .bind(id)
    .bind([7u8; 32].as_slice())
    .bind(at)
    .fetch_one(pool)
    .await
    .expect("insert event");
    EventPosition {
        community_id: community,
        created_at,
        id: hex::encode(id),
    }
}

fn random_id() -> Vec<u8> {
    Uuid::new_v4().as_bytes().repeat(2)
}

/// Every column of every event, in key order, so a test can show nothing
/// changed.
async fn snapshot(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar(
        "SELECT md5(string_agg(e::text, ',' ORDER BY community_id, created_at, id)) FROM events e",
    )
    .fetch_one(pool)
    .await
    .expect("snapshot events")
}

async fn started(store: &BackfillStore, definition: &EventsWalk) -> Claim {
    let id = Backfill::id(definition);
    store
        .register(id, Backfill::description(definition))
        .await
        .expect("register");
    let started = store
        .start(definition, &limits(), &op())
        .await
        .expect("start");
    assert!(
        matches!(started, Audited::Fresh(Control::Applied(_))),
        "{started:?}"
    );
    store
        .claim(std::slice::from_ref(id), "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable")
}

/// The committed checkpoint.
async fn checkpoint(store: &BackfillStore, definition: &EventsWalk) -> Option<serde_json::Value> {
    store
        .get(Backfill::id(definition))
        .await
        .expect("read row")
        .expect("row exists")
        .checkpoint
}

async fn batch(store: &BackfillStore, definition: &EventsWalk, claim: &Claim) -> BatchOutcome {
    store
        .run_batch(definition, claim, &limits())
        .await
        .expect("batch")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn walks_every_event_through_the_bound_in_bounded_batches_and_changes_nothing() {
    let (store, pool) = setup().await;
    // `a` sorts before `b`, so the bound is in `b`.
    let a = community_with(&pool, Uuid::from_u128(1)).await;
    let b = community_with(&pool, Uuid::from_u128(2)).await;
    let mut positions = Vec::new();
    for minutes_ago in [50, 40, 30, 20] {
        positions.push(event(&pool, a, minutes_ago, &random_id()).await);
    }
    for minutes_ago in [45, 35, 25] {
        positions.push(event(&pool, b, minutes_ago, &random_id()).await);
    }
    positions.sort();
    let greatest = positions.last().cloned().expect("seeded events");
    assert_eq!(greatest.community_id, b);

    let definition = walk(3);
    let claim = started(&store, &definition).await;
    let record = store
        .get(Backfill::id(&definition))
        .await
        .expect("read row")
        .expect("row exists");
    assert_eq!(
        record.upper_bound,
        Some(serde_json::to_value(&greatest).expect("encode bound")),
        "the bound is the greatest primary key at start"
    );

    // The bound is a key fence, not a snapshot. An event written after
    // start in the lower-sorting community is inside it and gets walked; one
    // in the bound's community is past it and does not. The event past the
    // fence has a 16-byte ID, so validation fails if it scans past the bound.
    event(&pool, a, 0, &random_id()).await;
    event(&pool, b, 0, Uuid::new_v4().as_bytes()).await;
    let before = snapshot(&pool).await;

    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::Advanced { items: 3 }
    );
    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::Advanced { items: 3 }
    );
    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::ReachedBound { items: 2 },
        "the new event inside the fence is walked; the one past it is not"
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    let done = store
        .get(Backfill::id(&definition))
        .await
        .expect("read row")
        .expect("row exists");
    assert_eq!(done.state, BackfillState::Completed);
    assert_eq!((done.batches, done.items), (3, 8));
    assert_eq!(done.checkpoint, done.upper_bound);
    assert_eq!(snapshot(&pool).await, before, "the walk changes no rows");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rerun_batch_reads_the_same_events() {
    let (_store, pool) = setup().await;
    let community = community(&pool).await;
    let mut positions = Vec::new();
    for minutes_ago in [30, 20, 10] {
        positions.push(event(&pool, community, minutes_ago, &random_id()).await);
    }
    positions.sort();
    let definition = walk(2);
    let after = positions[0].clone();
    let through = positions[2].clone();

    let mut runs = Vec::new();
    for _ in 0..2 {
        // A batch that rolls back runs again on a fresh transaction.
        let mut tx = BackfillTx::new(pool.begin().await.expect("begin"), pool.clone());
        let progress = Backfill::run_batch(
            &definition,
            &mut tx,
            Batch {
                after: Some(&after),
                through: &through,
                limit: definition.batch_limit(),
            },
        )
        .await
        .expect("run batch");
        tx.into_txn()
            .expect("transaction")
            .rollback()
            .await
            .expect("roll back");
        runs.push((progress.last, progress.items));
    }
    assert_eq!(runs[0], (Some(through.clone()), 2));
    assert_eq!(runs[0], runs[1], "a rerun covers the same events");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_walk_crosses_monthly_partitions_and_splits_tied_timestamps_by_id() {
    let (store, pool) = setup().await;
    let community = community(&pool).await;
    let march = "2026-03-15T00:00:00Z".parse().expect("timestamp");
    let april = "2026-04-15T00:00:00Z".parse().expect("timestamp");
    // The March event has the greatest ID but sorts first by time. The three
    // April events share a timestamp, so only the ID orders them.
    let first = event_at(&pool, community, march, &[0xaa; 32]).await;
    let tied = [
        event_at(&pool, community, april, &[0x01; 32]).await,
        event_at(&pool, community, april, &[0x02; 32]).await,
        event_at(&pool, community, april, &[0x03; 32]).await,
    ];
    assert!(first < tied[0] && tied[0] < tied[1] && tied[1] < tied[2]);

    let definition = walk(2);
    let claim = started(&store, &definition).await;
    let encode =
        |position: &EventPosition| Some(serde_json::to_value(position).expect("encode position"));

    // The first batch ends between two events with the same timestamp.
    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::Advanced { items: 2 }
    );
    assert_eq!(checkpoint(&store, &definition).await, encode(&tied[0]));
    // The next one resumes at the following ID, not the following timestamp.
    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::ReachedBound { items: 2 }
    );
    assert_eq!(checkpoint(&store, &definition).await, encode(&tied[2]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn validation_fails_on_an_event_id_that_is_not_32_bytes() {
    let (store, pool) = setup().await;
    let community = community(&pool).await;
    event(&pool, community, 20, &random_id()).await;
    event(&pool, community, 10, &[1; 16]).await;

    let definition = walk(10);
    let claim = started(&store, &definition).await;
    assert_eq!(
        batch(&store, &definition, &claim).await,
        BatchOutcome::ReachedBound { items: 2 }
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let failed = store
        .get(Backfill::id(&definition))
        .await
        .expect("read row")
        .expect("row exists");
    assert_eq!(failed.state, BackfillState::Failed);
    assert_eq!(
        failed.validation_detail.as_deref(),
        Some("1 events have an ID that is not 32 bytes")
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_empty_events_table_goes_straight_to_validation_and_completes() {
    let (store, _pool) = setup().await;
    let definition = walk(10);
    let claim = started(&store, &definition).await;
    assert_eq!(claim.state, BackfillState::Validating);
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}
