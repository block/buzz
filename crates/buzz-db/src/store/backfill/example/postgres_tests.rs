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
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    let db = Db::new(&DbConfig {
        database_url,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database");
    let pool = db.pool.clone();
    (db.backfill_store(), pool)
}

async fn community(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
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
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         VALUES ($1, $2, $3, now() - make_interval(mins => $4), \
                 1, '[]'::jsonb, '', $3) \
         RETURNING created_at",
    )
    .bind(community)
    .bind(id)
    .bind([7u8; 32].as_slice())
    .bind(i32::try_from(minutes_ago).expect("minutes fit i32"))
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
    let (a, b) = (community(&pool).await, community(&pool).await);
    let mut positions = Vec::new();
    for minutes_ago in [50, 40, 30, 20] {
        positions.push(event(&pool, a, minutes_ago, &random_id()).await);
    }
    for minutes_ago in [45, 35, 25] {
        positions.push(event(&pool, b, minutes_ago, &random_id()).await);
    }
    positions.sort();
    let greatest = positions.last().cloned().expect("seeded events");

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

    // An event written after start, past the bound, is outside the backfill.
    event(&pool, greatest.community_id, 0, &random_id()).await;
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
        BatchOutcome::ReachedBound { items: 1 },
        "the event past the bound is not walked"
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
    assert_eq!((done.batches, done.items), (3, 7));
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
        let mut tx = BackfillTx {
            tx: pool.begin().await.expect("begin"),
        };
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
        tx.tx.rollback().await.expect("roll back");
        runs.push((progress.last, progress.items));
    }
    assert_eq!(runs[0], (Some(through.clone()), 2));
    assert_eq!(runs[0], runs[1], "a rerun covers the same events");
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
