//! PostgreSQL contract for the generic outbox: enqueue, scope scans, claim,
//! finish and prune. The community-deletion fence and purge are covered in
//! `deletion::postgres_tests::outbox_is_fenced_and_purged`.
use std::collections::HashSet;
use std::time::Duration;

use buzz_core::CommunityId;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::observability::WriterOperation;
use crate::outbox::{
    self, AbandonReason, Claim, ClaimedItem, Finish, Finished, NewOutboxItem, MAX_ERROR_LEN,
};
use crate::{Db, DbConfig, DbError, Scope, WriteScope};

const LEASE: Duration = Duration::from_secs(300);
const HOUR: Duration = Duration::from_secs(3600);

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

/// A kind no other test uses, so tests sharing one database never see each
/// other's items.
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

/// Queue `items` in `community` in one transaction.
async fn enqueue_all(
    pool: &PgPool,
    community: CommunityId,
    items: &[NewOutboxItem<'_>],
) -> Vec<bool> {
    let mut tx =
        crate::begin_community_write_transaction(pool, community, WriterOperation::EventWrite)
            .await
            .expect("admit enqueue");
    let mut inserted = Vec::new();
    for item in items {
        inserted.push(
            outbox::enqueue_in_transaction(&mut tx, item)
                .await
                .expect("enqueue"),
        );
    }
    tx.commit().await.expect("commit enqueue");
    inserted
}

async fn enqueue(pool: &PgPool, community: CommunityId, item: &NewOutboxItem<'_>) -> bool {
    enqueue_all(pool, community, std::slice::from_ref(item)).await[0]
}

async fn claim(pool: &PgPool, scope: &Scope, kind: &str, lease: Duration) -> Claim {
    let (community, channel) = scope.channel_or_home_key().expect("channel or home scope");
    outbox::claim_due(pool, community, channel, &[kind], 10, lease)
        .await
        .expect("claim")
}

async fn scopes(pool: &PgPool, kind: &str, skip: &[CommunityId], limit: i64) -> Vec<Scope> {
    outbox::due_scopes(pool, &[kind], skip, limit)
        .await
        .expect("due scopes")
}

async fn make_due(pool: &PgPool, kind: &str) {
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE kind = $1 AND state = 'pending'")
        .bind(kind)
        .execute(pool)
        .await
        .expect("make due");
}

/// `(state, attempts, claim_id, last_error)` of the item `id`.
async fn row(pool: &PgPool, id: Uuid) -> (String, i32, Option<Uuid>, Option<String>) {
    sqlx::query_as("SELECT state, attempts, claim_id, last_error FROM outbox WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read outbox row")
}

/// `(state, attempts, last_error)` of every row of `kind`, oldest first.
async fn rows(pool: &PgPool, kind: &str) -> Vec<(String, i32, Option<String>)> {
    sqlx::query_as(
        "SELECT state, attempts, last_error FROM outbox WHERE kind = $1 \
         ORDER BY created_at, id",
    )
    .bind(kind)
    .fetch_all(pool)
    .await
    .expect("read outbox rows")
}

/// One item through its whole life: queued, deduplicated per channel,
/// found by the scope scan, leased once, fenced against a stale claim,
/// then done with and without a record.
async fn assert_lifecycle() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let (channel_a, channel_b) = (Uuid::new_v4(), Uuid::new_v4());
    let payload = json!({"n": 1});

    let keyed = NewOutboxItem {
        channel_id: Some(channel_a),
        dedup_key: Some("key-1"),
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &keyed).await);
    assert!(
        !enqueue(pool, community, &keyed).await,
        "a held dedup key queues nothing in its channel"
    );
    let other_channel = NewOutboxItem {
        channel_id: Some(channel_b),
        ..keyed.clone()
    };
    assert!(
        enqueue(pool, community, &other_channel).await,
        "a dedup key is local to its channel"
    );
    let other_kind = NewOutboxItem {
        kind: "test.other",
        ..keyed.clone()
    };
    assert!(
        enqueue(pool, community, &other_kind).await,
        "a dedup key is local to its kind"
    );
    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);

    let found: HashSet<Scope> = scopes(pool, &kind, &[], 10).await.into_iter().collect();
    let expected: HashSet<Scope> = [
        Scope::Channel(community, channel_a),
        Scope::Channel(community, channel_b),
        Scope::Home(community),
    ]
    .into_iter()
    .collect();
    assert_eq!(found, expected);

    let first = claim(pool, &Scope::Channel(community, channel_a), &kind, LEASE).await;
    assert!(first.abandoned.is_empty());
    assert_eq!(first.items.len(), 1, "only this scope and kind are claimed");
    let keyed_item = first.items[0].clone();
    assert_eq!(keyed_item.community, community);
    assert_eq!(keyed_item.channel_id, Some(channel_a));
    assert_eq!(keyed_item.kind, kind);
    assert_eq!(keyed_item.payload, payload);
    assert_eq!((keyed_item.attempt, keyed_item.max_attempts), (1, 3));
    assert_eq!(keyed_item.id.get_version_num(), 7);
    assert_eq!(
        claim(pool, &Scope::Channel(community, channel_a), &kind, LEASE).await,
        Claim::default(),
        "leased items wait"
    );
    let plain_item = claim(pool, &Scope::Home(community), &kind, LEASE)
        .await
        .items
        .remove(0);
    assert_eq!(plain_item.channel_id, None);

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
    assert_eq!(
        row(pool, keyed_item.id).await,
        ("done".to_owned(), 1, None, None)
    );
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

/// Releases and deferrals keep the attempt, retries count it and store
/// their error without NUL, a retry on the last attempt fails the item,
/// and an ended last lease exhausts it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn retries_releases_and_defers_count_attempts() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let scope = Scope::Home(community);
    let payload = json!({});
    let two_attempts = NewOutboxItem {
        max_attempts: 2,
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &two_attempts).await);

    let first = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    let release = Finish::Release {
        after: Duration::ZERO,
    };
    assert_eq!(
        outbox::finish(pool, &first, release)
            .await
            .expect("release"),
        Finished::Released
    );
    let again = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    assert_eq!(again.attempt, 1, "a release does not count the attempt");
    let defer = Finish::Release { after: HOUR };
    assert_eq!(
        outbox::finish(pool, &again, defer).await.expect("defer"),
        Finished::Released
    );
    assert_eq!(
        claim(pool, &scope, &kind, LEASE).await,
        Claim::default(),
        "a deferral waits its delay"
    );
    make_due(pool, &kind).await;
    let deferred = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    assert_eq!(deferred.attempt, 1, "a deferral does not count the attempt");

    let retry = Finish::Retry {
        after: HOUR,
        error: "busy\0now".into(),
    };
    assert_eq!(
        outbox::finish(pool, &deferred, retry)
            .await
            .expect("retry later"),
        Finished::Retrying
    );
    assert_eq!(
        row(pool, deferred.id).await,
        (
            "pending".to_owned(),
            1,
            None,
            Some("busy\u{FFFD}now".to_owned())
        )
    );
    assert_eq!(
        claim(pool, &scope, &kind, LEASE).await,
        Claim::default(),
        "a retry waits its delay"
    );
    make_due(pool, &kind).await;

    // A zero lease ends at once: the next claim exhausts the item, and the
    // first claim can no longer finish it.
    let lapsed = claim(pool, &scope, &kind, Duration::ZERO)
        .await
        .items
        .remove(0);
    assert_eq!(lapsed.attempt, 2);
    let taken = claim(pool, &scope, &kind, Duration::ZERO).await;
    assert_eq!(taken.abandoned.len(), 1, "{taken:?}");
    assert_eq!(taken.abandoned[0].reason, AbandonReason::Exhausted);
    assert_eq!(
        outbox::finish(pool, &lapsed, Finish::Done { keep: false })
            .await
            .expect("finish lapsed"),
        Finished::Lost
    );
    assert_eq!(
        rows(pool, &kind).await,
        vec![("failed".to_owned(), 2, Some("exhausted".to_owned()))]
    );

    // A retry on the last attempt fails the item, with a bounded error that
    // holds no NUL.
    let one_attempt = NewOutboxItem {
        max_attempts: 1,
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &one_attempt).await);
    let last = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    let long = Finish::Retry {
        after: Duration::ZERO,
        error: "x\0".repeat(MAX_ERROR_LEN),
    };
    assert_eq!(
        outbox::finish(pool, &last, long)
            .await
            .expect("retry on last attempt"),
        Finished::Exhausted
    );
    let (state, attempts, _, error) = row(pool, last.id).await;
    assert_eq!((state.as_str(), attempts), ("failed", 1));
    let error = error.expect("stored error");
    assert_eq!(error.chars().count(), MAX_ERROR_LEN);
    assert!(!error.contains('\0') && error.contains('\u{FFFD}'));
}

/// A finish that reports work after its lease has ended changes nothing
/// even when no other claim took the item. A release after the lease ended
/// still hands the item back with its attempt, unless another claim took
/// it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn after_the_lease_only_an_untaken_release_lands() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let scope = Scope::Home(community);
    let payload = json!({});
    let last_attempt = NewOutboxItem {
        max_attempts: 1,
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &last_attempt).await);
    let expired = claim(pool, &scope, &kind, Duration::ZERO)
        .await
        .items
        .remove(0);
    let before = row(pool, expired.id).await;
    assert_eq!(
        before,
        ("pending".to_owned(), 1, Some(expired.claim_id), None)
    );
    for finish in [
        Finish::Done { keep: false },
        Finish::Fail {
            error: "late".into(),
        },
        Finish::Retry {
            after: Duration::ZERO,
            error: "late".into(),
        },
    ] {
        assert_eq!(
            outbox::finish(pool, &expired, finish)
                .await
                .expect("late finish"),
            Finished::Lost
        );
    }
    assert_eq!(row(pool, expired.id).await, before);

    let release = Finish::Release {
        after: Duration::ZERO,
    };
    assert_eq!(
        outbox::finish(pool, &expired, release.clone())
            .await
            .expect("late release"),
        Finished::Released
    );
    assert_eq!(
        row(pool, expired.id).await,
        ("pending".to_owned(), 0, None, None),
        "the release restores the attempt"
    );
    let again = claim(pool, &scope, &kind, Duration::ZERO).await;
    assert!(again.abandoned.is_empty(), "{again:?}");
    let again = again.items[0].clone();
    assert_eq!((again.id, again.attempt), (expired.id, 1));

    // The lease ended and another claim took the item: the release is lost.
    sqlx::query("UPDATE outbox SET attempts = 0 WHERE id = $1")
        .bind(again.id)
        .execute(pool)
        .await
        .expect("leave an attempt for the takeover");
    let taker = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    assert_eq!(taker.id, again.id);
    assert_eq!(
        outbox::finish(pool, &again, release)
            .await
            .expect("release after takeover"),
        Finished::Lost
    );
    assert_eq!(
        row(pool, taker.id).await,
        ("pending".to_owned(), 1, Some(taker.claim_id), None)
    );

    // The lease of a last attempt ended and another claim exhausted the
    // item: the release is lost and the item stays failed.
    assert!(enqueue(pool, community, &last_attempt).await);
    let stalled = claim(pool, &scope, &kind, Duration::ZERO)
        .await
        .items
        .remove(0);
    let exhausted = claim(pool, &scope, &kind, LEASE).await;
    assert!(exhausted.items.is_empty(), "{exhausted:?}");
    assert_eq!(exhausted.abandoned.len(), 1);
    assert_eq!(exhausted.abandoned[0].reason, AbandonReason::Exhausted);
    assert_eq!(
        outbox::finish(
            pool,
            &stalled,
            Finish::Release {
                after: Duration::ZERO
            }
        )
        .await
        .expect("release after exhaustion"),
        Finished::Lost
    );
    assert_eq!(
        row(pool, stalled.id).await,
        ("failed".to_owned(), 1, None, Some("exhausted".to_owned()))
    );
}

/// A finish checks the lease after it locks the row, by the clock at that
/// moment: one that waited for the lock past the end of the lease changes
/// nothing, though its transaction began while the lease held.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_finish_that_waits_for_the_row_past_the_lease_is_lost() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let payload = json!({});
    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
    let item = claim(pool, &Scope::Home(community), &kind, Duration::from_secs(2))
        .await
        .items
        .remove(0);
    let before = row(pool, item.id).await;

    let mut holder = pool.begin().await.expect("begin holder");
    sqlx::query("SELECT id FROM outbox WHERE id = $1 FOR UPDATE")
        .bind(item.id)
        .execute(&mut *holder)
        .await
        .expect("hold the row");
    let finish = tokio::spawn({
        let pool = pool.clone();
        let item = item.clone();
        async move { outbox::finish(&pool, &item, Finish::Done { keep: false }).await }
    });
    // Wait, bounded, until the finish is blocked on the row lock, and check
    // that the lease still held then.
    let blocked = async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock' \
                   AND query LIKE 'SELECT claim_id FROM outbox%FOR UPDATE'",
            )
            .fetch_one(pool)
            .await
            .expect("read waiters");
            if waiting > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), blocked)
        .await
        .expect("the finish blocks on the row lock");
    let live: bool =
        sqlx::query_scalar("SELECT next_attempt_at > clock_timestamp() FROM outbox WHERE id = $1")
            .bind(item.id)
            .fetch_one(pool)
            .await
            .expect("read lease");
    assert!(live, "the finish began while the lease held");
    let lapsed = async {
        loop {
            let ended: bool = sqlx::query_scalar(
                "SELECT next_attempt_at < clock_timestamp() FROM outbox WHERE id = $1",
            )
            .bind(item.id)
            .fetch_one(pool)
            .await
            .expect("read lease");
            if ended {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), lapsed)
        .await
        .expect("the lease ends");
    holder.commit().await.expect("release the row");

    assert_eq!(
        finish.await.expect("finish task").expect("finish"),
        Finished::Lost
    );
    assert_eq!(row(pool, item.id).await, before);
}

/// A claim passes over a due row another transaction has locked, and takes
/// it once the lock is gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claim_passes_over_a_locked_row() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let payload = json!({});
    for _ in 0..2 {
        assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
    }
    let scope = Scope::Home(community);
    let mut holder = pool.begin().await.expect("begin holder");
    let oldest: Uuid = sqlx::query_scalar(
        "SELECT id FROM outbox WHERE kind = $1 ORDER BY next_attempt_at, id LIMIT 1 FOR UPDATE",
    )
    .bind(&kind)
    .fetch_one(&mut *holder)
    .await
    .expect("lock the oldest row");
    let claim_one = || async {
        outbox::claim_due(pool, community, None, &[kind.as_str()], 1, LEASE)
            .await
            .expect("claim")
    };
    let next = claim_one().await.items;
    assert_eq!(next.len(), 1);
    assert_ne!(next[0].id, oldest, "the locked row is passed over");
    assert_eq!(claim_one().await, Claim::default());
    holder.rollback().await.expect("release the lock");
    let freed = claim(pool, &scope, &kind, LEASE).await.items;
    assert_eq!(freed.len(), 1);
    assert_eq!(freed[0].id, oldest);
}

/// The scope scan returns each scope with due items once, oldest first, and
/// passes over skipped communities. A claim and a prune touch only their
/// own scope, even beside a channel with the same kind and due time.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn scans_find_scopes_and_claims_and_prunes_keep_to_theirs() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let payload = json!({});
    let older = create_community(pool).await;
    assert!(enqueue(pool, older, &new_item(&kind, &payload)).await);
    let community = create_community(pool).await;
    let (channel_a, channel_b) = (Uuid::new_v4(), Uuid::new_v4());
    let in_channel = |channel| NewOutboxItem {
        channel_id: Some(channel),
        ..new_item(&kind, &payload)
    };
    // One transaction, so both items have the same due time.
    assert_eq!(
        enqueue_all(
            pool,
            community,
            &[in_channel(channel_a), in_channel(channel_b)]
        )
        .await,
        vec![true, true]
    );
    let (a, b) = (
        Scope::Channel(community, channel_a),
        Scope::Channel(community, channel_b),
    );

    let found = scopes(pool, &kind, &[], 10).await;
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!(
        found[0],
        Scope::Home(older),
        "the oldest due item comes first"
    );
    assert_eq!(
        found[1..].iter().cloned().collect::<HashSet<_>>(),
        [a.clone(), b.clone()].into_iter().collect()
    );
    assert_eq!(scopes(pool, &kind, &[], 1).await, vec![Scope::Home(older)]);
    assert_eq!(scopes(pool, &kind, &[older], 1).await.len(), 1);
    assert_eq!(scopes(pool, &kind, &[older, community], 10).await, vec![]);

    let claimed = claim(pool, &a, &kind, LEASE).await.items;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].channel_id, Some(channel_a));
    let b_rows: Vec<(i32, Option<Uuid>)> =
        sqlx::query_as("SELECT attempts, claim_id FROM outbox WHERE kind = $1 AND channel_id = $2")
            .bind(&kind)
            .bind(channel_b)
            .fetch_all(pool)
            .await
            .expect("read channel b");
    assert_eq!(b_rows, vec![(0, None)], "a claim keeps to its scope");
    outbox::finish(pool, &claimed[0], Finish::Done { keep: true })
        .await
        .expect("finish a");
    let other = claim(pool, &b, &kind, LEASE).await.items.remove(0);
    outbox::finish(pool, &other, Finish::Done { keep: true })
        .await
        .expect("finish b");

    let finished = |skip: Vec<CommunityId>| {
        let kind = kind.clone();
        async move {
            outbox::finished_scopes(pool, &kind, Duration::ZERO, Duration::ZERO, &skip, 10)
                .await
                .expect("finished scopes")
                .into_iter()
                .collect::<HashSet<_>>()
        }
    };
    assert_eq!(
        finished(Vec::new()).await,
        [a.clone(), b.clone()].into_iter().collect()
    );
    assert_eq!(finished(vec![community]).await, HashSet::new());
    let (community_a, channel) = a.channel_or_home_key().expect("channel scope");
    assert_eq!(
        outbox::prune(
            pool,
            community_a,
            channel,
            &kind,
            Duration::ZERO,
            Duration::ZERO,
            10
        )
        .await
        .expect("prune a"),
        1
    );
    assert_eq!(
        finished(Vec::new()).await,
        [b].into_iter().collect(),
        "a prune keeps to its scope"
    );
}

/// A delayed item is not due yet, an expired one fails at its next claim,
/// and an explicit failure is kept as a record with its error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn delays_expiry_and_failure_records() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let scope = Scope::Home(community);
    let payload = json!({});
    let delayed = NewOutboxItem {
        run_after: HOUR,
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &delayed).await);
    assert_eq!(claim(pool, &scope, &kind, LEASE).await, Claim::default());
    assert_eq!(scopes(pool, &kind, &[], 10).await, vec![]);
    let expiring = NewOutboxItem {
        expires_after: Some(Duration::ZERO),
        ..new_item(&kind, &payload)
    };
    assert!(enqueue(pool, community, &expiring).await);
    let expired = claim(pool, &scope, &kind, LEASE).await;
    assert!(expired.items.is_empty());
    assert_eq!(expired.abandoned.len(), 1);
    assert_eq!(expired.abandoned[0].reason, AbandonReason::Expired);
    assert_eq!(expired.abandoned[0].kind, kind);

    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);
    let item = claim(pool, &scope, &kind, LEASE).await.items.remove(0);
    let fail = Finish::Fail {
        error: "bad\0payload".into(),
    };
    assert_eq!(
        outbox::finish(pool, &item, fail).await.expect("fail"),
        Finished::Failed
    );
    let mut states: Vec<_> = rows(pool, &kind)
        .await
        .into_iter()
        .map(|(state, _, error)| (state, error))
        .collect();
    states.sort();
    assert_eq!(
        states,
        vec![
            ("failed".to_owned(), Some("bad\u{FFFD}payload".to_owned())),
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
    let claimed = claim(pool, &Scope::Home(community), &kind, LEASE)
        .await
        .items;
    assert_eq!(claimed.len(), 2);
    outbox::finish(pool, &claimed[0], Finish::Done { keep: true })
        .await
        .expect("done");
    outbox::finish(pool, &claimed[1], Finish::Fail { error: "no".into() })
        .await
        .expect("fail");
    assert!(enqueue(pool, community, &new_item(&kind, &payload)).await);

    let prune = |kind: &str, done_age, failed_age| {
        let kind = kind.to_owned();
        async move {
            outbox::prune(pool, community, None, &kind, done_age, failed_age, 10)
                .await
                .expect("prune")
        }
    };
    assert_eq!(prune(&kind, HOUR, HOUR).await, 0);
    assert_eq!(prune("test.other", Duration::ZERO, Duration::ZERO).await, 0);
    assert_eq!(
        prune(&kind, Duration::ZERO, HOUR).await,
        1,
        "only the done record is old enough"
    );
    assert_eq!(prune(&kind, Duration::ZERO, Duration::ZERO).await, 1);
    assert_eq!(
        rows(pool, &kind).await,
        vec![("pending".to_owned(), 0, None)]
    );
}

/// Claims of one scope running at once never lease the same item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_lease_disjoint_items() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let payload = json!({});
    let community = create_community(pool).await;
    let items: Vec<_> = (0..40).map(|_| new_item(&kind, &payload)).collect();
    assert!(enqueue_all(pool, community, &items)
        .await
        .into_iter()
        .all(|ok| ok));
    let kinds = [kind.as_str()];
    let claims = futures_util::future::join_all(
        (0..8).map(|_| outbox::claim_due(pool, community, None, &kinds, 5, LEASE)),
    )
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
    assert_eq!(leased, 40, "eight claims of five drain the scope");
}

/// An item is queued only inside its writer's scope: a channel write may
/// queue for its own channel, a home write for no channel, and a write
/// outside the item's scope is refused and queues nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn enqueue_keeps_to_the_transaction_scope() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let payload = json!({});
    let community = create_community(pool).await;
    let (channel, other) = (Uuid::new_v4(), Uuid::new_v4());
    let in_channel = |channel| NewOutboxItem {
        channel_id: Some(channel),
        ..new_item(&kind, &payload)
    };
    let cases = [
        (
            WriteScope::Channel(community, channel),
            in_channel(channel),
            true,
        ),
        (
            WriteScope::Channel(community, channel),
            in_channel(other),
            false,
        ),
        (
            WriteScope::Channel(community, channel),
            new_item(&kind, &payload),
            false,
        ),
        (WriteScope::Home(community), new_item(&kind, &payload), true),
        (WriteScope::Home(community), in_channel(other), false),
    ];
    for (scope, item, ok) in cases {
        let mut tx = db
            .begin_event_write_transaction(scope)
            .await
            .expect("admit enqueue");
        let queued = outbox::enqueue_in_transaction(&mut tx, &item).await;
        match queued {
            Ok(inserted) => {
                assert!(ok, "{scope:?} queued {:?}", item.channel_id);
                assert!(inserted);
                tx.commit().await.expect("commit enqueue");
            }
            Err(DbError::InvalidData(_)) => {
                assert!(!ok, "{scope:?} refused {:?}", item.channel_id);
                tx.rollback().await.expect("roll back enqueue");
            }
            Err(error) => panic!("enqueue: {error}"),
        }
    }
    assert_eq!(
        scopes(pool, &kind, &[], 10)
            .await
            .into_iter()
            .collect::<HashSet<_>>(),
        [Scope::Channel(community, channel), Scope::Home(community)]
            .into_iter()
            .collect(),
        "only the items inside their scope were queued"
    );
}

/// Queue `items` in `community` in one batch statement.
async fn enqueue_batch(
    db: &Db,
    scope: WriteScope,
    items: &[NewOutboxItem<'_>],
) -> Result<u64, DbError> {
    let mut tx = db
        .begin_event_write_transaction(scope)
        .await
        .expect("admit enqueue");
    match outbox::enqueue_batch_in_transaction(&mut tx, items).await {
        Ok(queued) => {
            tx.commit().await.expect("commit enqueue");
            Ok(queued)
        }
        Err(error) => {
            // Commit, not roll back: whatever the refused call left behind
            // must show up in the table, so a prefix insert is caught.
            tx.commit().await.expect("commit refused enqueue");
            Err(error)
        }
    }
}

fn keyed_item<'a>(
    payload: &'a serde_json::Value,
    channel: Uuid,
    kind: &'a str,
    key: &'a str,
) -> NewOutboxItem<'a> {
    NewOutboxItem {
        channel_id: Some(channel),
        dedup_key: Some(key),
        ..new_item(kind, payload)
    }
}

/// A batch queues every item in its own channel with one statement, counts
/// only the items it queued, and keeps the single enqueue's dedup rules: a key
/// is per channel and kind, and held by an item already queued or earlier in
/// the batch. Items with no key are never deduplicated.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_enqueue_queues_per_channel_and_dedups_like_a_single_enqueue() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let other_kind = unique_kind();
    let community = create_community(pool).await;
    let (c1, c2) = (Uuid::new_v4(), Uuid::new_v4());
    let payload = json!({"n": 1});
    let keyed = |channel: Uuid, kind| keyed_item(&payload, channel, kind, "a");
    let batch = [
        keyed(c1, &kind),
        keyed(c1, &kind),
        keyed(c2, &kind),
        keyed(c1, &other_kind),
        NewOutboxItem {
            max_attempts: 7,
            run_after: HOUR,
            expires_after: Some(HOUR),
            ..keyed_item(&payload, c1, &kind, "late")
        },
        new_item(&kind, &payload),
        new_item(&kind, &payload),
    ];
    let scope = WriteScope::Community(community);
    assert_eq!(enqueue_batch(&db, scope, &batch).await.unwrap(), 6);
    assert_eq!(
        enqueue_batch(&db, scope, &batch).await.unwrap(),
        2,
        "only the items with no key queue again"
    );
    assert_eq!(rows(pool, &kind).await.len(), 5 + 2);
    assert_eq!(rows(pool, &other_kind).await.len(), 1);

    // The delayed item carries its own attempts, delay and expiry.
    let (attempts, delayed, expiring): (i32, bool, bool) = sqlx::query_as(
        "SELECT max_attempts, next_attempt_at > now() + interval '50 minutes', \
                expires_at > now() + interval '50 minutes' \
         FROM outbox WHERE community_id = $1 AND kind = $2 AND dedup_key = 'late'",
    )
    .bind(community.as_uuid())
    .bind(&kind)
    .fetch_one(pool)
    .await
    .expect("read the delayed item");
    assert_eq!((attempts, delayed, expiring), (7, true, true));

    // Each item is claimed in its own scope with its payload.
    let claimed = claim(pool, &Scope::Channel(community, c2), &kind, LEASE).await;
    assert_eq!(claimed.items.len(), 1);
    assert_eq!(claimed.items[0].payload, payload);
    assert_eq!(claimed.items[0].max_attempts, 3);
    assert_eq!(claimed.items[0].channel_id, Some(c2));
    let home = claim(pool, &Scope::Home(community), &kind, LEASE).await;
    assert_eq!(home.items.len(), 4);
    assert!(home.items.iter().all(|item| item.channel_id.is_none()));
}

/// A batch is checked as a whole: one item outside the transaction's scope,
/// or one that fails validation, queues nothing; an empty batch queues
/// nothing; a batch over the bound is refused.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_enqueue_refuses_a_bad_batch_whole() {
    let db = connect().await;
    let pool = db.pool();
    let kind = unique_kind();
    let community = create_community(pool).await;
    let channel = Uuid::new_v4();
    let payload = json!({});
    let nul = json!({"a": "x\u{0}y"});
    let in_channel = NewOutboxItem {
        channel_id: Some(channel),
        ..new_item(&kind, &payload)
    };
    let outside = new_item(&kind, &payload);
    let channel_scope = WriteScope::Channel(community, channel);
    let refused = enqueue_batch(&db, channel_scope, &[in_channel.clone(), outside.clone()]).await;
    assert!(
        matches!(refused, Err(DbError::InvalidData(_))),
        "{refused:?}"
    );
    let bad = enqueue_batch(
        &db,
        WriteScope::Community(community),
        &[in_channel.clone(), new_item(&kind, &nul)],
    )
    .await;
    assert!(matches!(bad, Err(DbError::InvalidData(_))), "{bad:?}");
    assert_eq!(enqueue_batch(&db, channel_scope, &[]).await.unwrap(), 0);
    let many = vec![outside; outbox::MAX_BATCH as usize + 1];
    let over = enqueue_batch(&db, WriteScope::Community(community), &many).await;
    assert!(matches!(over, Err(DbError::InvalidData(_))), "{over:?}");
    assert!(
        rows(pool, &kind).await.is_empty(),
        "a refused batch queues nothing"
    );

    assert_eq!(
        enqueue_batch(&db, channel_scope, &[in_channel])
            .await
            .unwrap(),
        1
    );
}
