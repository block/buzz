//! PostgreSQL contract for the generic outbox: enqueue, claim, finish and
//! prune. The community-deletion fence and purge are covered in
//! `deletion::postgres_tests::outbox_is_fenced_and_purged`.
use std::time::Duration;

use buzz_core::CommunityId;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::observability::WriterOperation;
use crate::outbox::{
    self, AbandonReason, Claim, ClaimedItem, Finish, Finished, NewOutboxItem, MAX_ERROR_LEN,
};
use crate::{Db, DbConfig};

const LEASE: Duration = Duration::from_secs(300);

async fn connect() -> Db {
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        max_connections: 5,
        min_connections: 0,
        ..DbConfig::default()
    })
    .await
    .expect("connect outbox test DB");
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
        db.migrate().await.expect("migrate outbox test DB");
    }
    db
}

async fn create_community(pool: &PgPool) -> CommunityId {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("outbox-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("create community");
    CommunityId::from_uuid(id)
}

/// A kind no other test uses, so tests sharing one database never claim
/// each other's items.
fn unique_kind() -> String {
    format!("test.{}", Uuid::new_v4().simple())
}

fn new_item<'a>(kind: &'a str, payload: &'a serde_json::Value) -> NewOutboxItem<'a> {
    NewOutboxItem {
        channel_id: None,
        kind,
        dedup_key: None,
        payload,
        max_attempts: 3,
        run_after: Duration::ZERO,
        expires_after: None,
    }
}

async fn enqueue(pool: &PgPool, community: CommunityId, item: &NewOutboxItem<'_>) -> bool {
    let mut tx =
        crate::begin_community_write_transaction(pool, community, WriterOperation::EventWrite)
            .await
            .expect("admit enqueue");
    let inserted = outbox::enqueue_in_transaction(&mut tx, item)
        .await
        .expect("enqueue");
    tx.commit().await.expect("commit enqueue");
    inserted
}

async fn claim(pool: &PgPool, kind: &str, lease: Duration) -> Claim {
    outbox::claim_due(pool, &[kind], 10, lease)
        .await
        .expect("claim")
}

/// `(state, attempts, last_error)` of every row in `community`, oldest first.
async fn rows(pool: &PgPool, community: CommunityId) -> Vec<(String, i32, Option<String>)> {
    sqlx::query_as(
        "SELECT state, attempts, last_error FROM outbox WHERE community_id = $1 \
         ORDER BY created_at, id",
    )
    .bind(community.as_uuid())
    .fetch_all(pool)
    .await
    .expect("read outbox rows")
}

/// One item through its whole life: queued, deduplicated, leased once,
/// fenced against a stale claim, then done with and without a record.
async fn assert_lifecycle() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let channel = Uuid::new_v4();
    let payload = json!({"n": 1});

    let keyed = NewOutboxItem {
        channel_id: Some(channel),
        dedup_key: Some("key-1"),
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &keyed).await);
    assert!(
        !enqueue(pool, community, &keyed).await,
        "a held dedup key queues nothing"
    );
    let other_kind = NewOutboxItem {
        kind: "test.other",
        ..keyed.clone()
    };
    assert!(
        enqueue(pool, community, &other_kind).await,
        "a dedup key is scoped to its kind"
    );
    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);

    let first = claim(pool, &kind, LEASE).await;
    assert!(first.abandoned.is_empty());
    assert_eq!(first.items.len(), 2, "only this kind is claimed");
    let keyed_item = first
        .items
        .iter()
        .find(|item| item.channel_id == Some(channel))
        .expect("the channel item")
        .clone();
    let plain_item = first
        .items
        .iter()
        .find(|item| item.channel_id.is_none())
        .expect("the channel-less item")
        .clone();
    for item in &first.items {
        assert_eq!(item.community, community);
        assert_eq!(item.kind, kind);
        assert_eq!(item.payload, payload);
        assert_eq!((item.attempt, item.max_attempts), (1, 3));
        assert_eq!(item.id.get_version_num(), 7);
    }
    assert_eq!(
        claim(pool, &kind, LEASE).await,
        Claim::default(),
        "leased items wait"
    );

    let stale = ClaimedItem {
        claim_id: Uuid::now_v7(),
        ..plain_item.clone()
    };
    assert_eq!(
        outbox::finish(pool, &stale, Finish::Done { keep: false })
            .await
            .expect("stale finish"),
        Finished::Lost
    );
    assert_eq!(
        outbox::finish(pool, &plain_item, Finish::Done { keep: false })
            .await
            .expect("finish"),
        Finished::Done
    );
    assert_eq!(
        outbox::finish(pool, &plain_item, Finish::Done { keep: false })
            .await
            .expect("second finish"),
        Finished::Lost,
        "a claim finishes once"
    );
    assert_eq!(
        outbox::finish(pool, &keyed_item, Finish::Done { keep: true })
            .await
            .expect("finish keep"),
        Finished::Done
    );
    let kept: Vec<_> = rows(pool, community)
        .await
        .into_iter()
        .filter(|(state, _, _)| state == "done")
        .collect();
    assert_eq!(kept, vec![("done".to_owned(), 1, None)]);
    assert!(
        !enqueue(pool, community, &keyed).await,
        "a done record keeps its dedup key"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lifecycle_dedups_leases_and_fences_stale_claims() {
    assert_lifecycle().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_lifecycle_dedups_leases_and_fences_stale_claims() {
    assert_lifecycle().await;
}

/// Retries count attempts, a retry on the last attempt fails the item, a
/// release does not count, and an ended lease is taken over.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retries_releases_and_lease_takeover_count_attempts() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let payload = json!({});
    assert!(
        enqueue(
            pool,
            community,
            &NewOutboxItem {
                max_attempts: 2,
                ..new_item(&kind, &payload)
            }
        )
        .await
    );

    let first = claim(pool, &kind, LEASE).await.items.remove(0);
    assert_eq!(
        outbox::finish(pool, &first, Finish::Release)
            .await
            .expect("release"),
        Finished::Released
    );
    let again = claim(pool, &kind, LEASE).await.items.remove(0);
    assert_eq!(again.attempt, 1, "a release does not count the attempt");

    assert_eq!(
        outbox::finish(
            pool,
            &again,
            Finish::Retry {
                after: Duration::from_secs(3600),
                error: "busy".into(),
            }
        )
        .await
        .expect("retry later"),
        Finished::Retrying
    );
    assert_eq!(
        claim(pool, &kind, LEASE).await,
        Claim::default(),
        "a retry waits its delay"
    );
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("make due");

    // A zero lease ends at once: the next claim takes the item over and the
    // first claim can no longer finish it.
    let lapsed = claim(pool, &kind, Duration::ZERO).await.items.remove(0);
    assert_eq!(lapsed.attempt, 2);
    let taken = claim(pool, &kind, Duration::ZERO).await;
    assert_eq!(
        taken.abandoned.len(),
        1,
        "an ended last lease exhausts the item: {taken:?}"
    );
    assert_eq!(taken.abandoned[0].reason, AbandonReason::Exhausted);
    assert_eq!(
        outbox::finish(pool, &lapsed, Finish::Done { keep: false })
            .await
            .expect("finish lapsed"),
        Finished::Lost
    );
    assert_eq!(
        rows(pool, community).await,
        vec![("failed".to_owned(), 2, Some("exhausted".to_owned()))]
    );

    // A retry on the last attempt fails the item, with a bounded error.
    let payload = json!({"second": true});
    assert!(
        enqueue(
            pool,
            community,
            &NewOutboxItem {
                max_attempts: 1,
                ..new_item(&kind, &payload)
            }
        )
        .await
    );
    let last = claim(pool, &kind, LEASE).await.items.remove(0);
    assert_eq!(
        outbox::finish(
            pool,
            &last,
            Finish::Retry {
                after: Duration::ZERO,
                error: "x".repeat(MAX_ERROR_LEN * 2),
            }
        )
        .await
        .expect("retry on last attempt"),
        Finished::Exhausted
    );
    let (state, attempts, error) = rows(pool, community).await.remove(1);
    assert_eq!((state.as_str(), attempts), ("failed", 1));
    assert_eq!(error.expect("stored error").len(), MAX_ERROR_LEN);
}

/// A delayed item is not due yet, an expired one fails at its next claim,
/// and an explicit failure is kept as a record.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn delays_expiry_and_failure_records() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let payload = json!({});
    assert!(
        enqueue(
            pool,
            community,
            &NewOutboxItem {
                run_after: Duration::from_secs(3600),
                ..new_item(&kind, &payload)
            }
        )
        .await
    );
    assert_eq!(claim(pool, &kind, LEASE).await, Claim::default());
    assert!(
        enqueue(
            pool,
            community,
            &NewOutboxItem {
                expires_after: Some(Duration::ZERO),
                ..new_item(&kind, &payload)
            }
        )
        .await
    );
    let expired = claim(pool, &kind, LEASE).await;
    assert!(expired.items.is_empty());
    assert_eq!(expired.abandoned.len(), 1);
    assert_eq!(expired.abandoned[0].reason, AbandonReason::Expired);
    assert_eq!(expired.abandoned[0].kind, kind);

    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
    let item = claim(pool, &kind, LEASE).await.items.remove(0);
    assert_eq!(
        outbox::finish(
            pool,
            &item,
            Finish::Fail {
                error: "bad payload".into()
            }
        )
        .await
        .expect("fail"),
        Finished::Failed
    );
    let mut states: Vec<_> = rows(pool, community)
        .await
        .into_iter()
        .map(|(state, _, error)| (state, error))
        .collect();
    states.sort();
    assert_eq!(
        states,
        vec![
            ("failed".to_owned(), Some("bad payload".to_owned())),
            ("failed".to_owned(), Some("expired".to_owned())),
            ("pending".to_owned(), None),
        ]
    );
}

/// Prune removes finished records past their age, by kind, and never a
/// pending item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn prune_removes_old_finished_records_of_its_kind() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let payload = json!({});
    for _ in 0..2 {
        assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
    }
    let claimed = claim(pool, &kind, LEASE).await.items;
    assert_eq!(claimed.len(), 2);
    outbox::finish(pool, &claimed[0], Finish::Done { keep: true })
        .await
        .expect("done");
    outbox::finish(pool, &claimed[1], Finish::Fail { error: "no".into() })
        .await
        .expect("fail");
    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);

    let hour = Duration::from_secs(3600);
    assert_eq!(
        outbox::prune(pool, &kind, hour, hour, 10)
            .await
            .expect("prune young"),
        0
    );
    assert_eq!(
        outbox::prune(pool, "test.other", Duration::ZERO, Duration::ZERO, 10)
            .await
            .expect("prune other kind"),
        0
    );
    assert_eq!(
        outbox::prune(pool, &kind, Duration::ZERO, hour, 10)
            .await
            .expect("prune done"),
        1,
        "only the done record is old enough"
    );
    assert_eq!(
        outbox::prune(pool, &kind, Duration::ZERO, Duration::ZERO, 10)
            .await
            .expect("prune failed"),
        1
    );
    assert_eq!(
        rows(pool, community).await,
        vec![("pending".to_owned(), 0, None)]
    );
}

/// Two claims running at once never lease the same item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_lease_disjoint_items() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let payload = json!({});
    for _ in 0..2 {
        let community = create_community(pool).await;
        for _ in 0..20 {
            assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
        }
    }
    let kinds = [kind.as_str()];
    let claims =
        futures_util::future::join_all((0..8).map(|_| outbox::claim_due(pool, &kinds, 5, LEASE)))
            .await;
    let mut ids: Vec<Uuid> = claims
        .into_iter()
        .flat_map(|claim| claim.expect("claim").items)
        .map(|item| item.id)
        .collect();
    let leased = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), leased, "an item was leased twice");
    assert_eq!(leased, 40, "eight claims of five drain both communities");
}
