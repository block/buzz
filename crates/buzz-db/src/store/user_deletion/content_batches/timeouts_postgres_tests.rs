//! Time limits for content cleanup: unlocked planning may wait, work under
//! the exclusive community deletion lock may not.
//!
//! Each test runs in its own scratch database, because it holds an
//! `ACCESS EXCLUSIVE` table lock to make a statement wait.
use super::scrub_postgres_tests::{message, options, row, setup_on, PauseAfterPlan};
use super::*;
use crate::store::user_deletion::{within_hold_budget, HeldLock, TEST_HOLD_BUDGET};
use crate::test_support::ScratchDb;
use crate::user_deletion::ExecutionMode;
use std::time::{Duration, Instant};

/// How long another session keeps `events` locked: past the locked reply
/// lookup budget (1s), well inside the lock wait limit (3s).
const HOLD: Duration = Duration::from_millis(1500);

/// Lock `events` from another connection and release it after [`HOLD`].
/// Returns once the lock is held.
async fn lock_events_briefly(pool: &sqlx::PgPool) -> tokio::task::JoinHandle<()> {
    let mut locker = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(HOLD).await;
        locker.rollback().await.unwrap();
    })
}

/// Mutation: make `needed` ignore its `timeout` argument (keep the
/// connection's limit, or always use one constant) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reply_lookup_uses_the_callers_budget_and_restores_the_limit() {
    let (pool, _scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "reply_budget").await;
    let (db, c, ch, alice, _bob) = setup_on(pool.clone()).await;
    let e = message(&db, c, ch, &alice, "delete me", None).await;
    let selected = [(
        e.id.as_bytes().to_vec(),
        DateTime::<Utc>::from_timestamp(e.created_at.as_secs() as i64, 0).unwrap(),
    )];

    let lookup = |budget: &'static str| {
        let pool = pool.clone();
        let selected = selected.clone();
        async move {
            let mut tx = pool.begin().await.unwrap();
            sqlx::query(
                "SELECT set_config('statement_timeout','7s',true),
                    set_config('lock_timeout','3s',true)",
            )
            .execute(&mut *tx)
            .await
            .unwrap();
            let held = lock_events_briefly(&pool).await;
            let started = Instant::now();
            let result = legacy_replies::needed(&mut tx, *c.as_uuid(), &selected, budget).await;
            let waited = started.elapsed();
            held.await.unwrap();
            let after = match &result {
                Ok(_) => Some(
                    sqlx::query_scalar::<_, String>("SELECT current_setting('statement_timeout')")
                        .fetch_one(&mut *tx)
                        .await
                        .unwrap(),
                ),
                Err(_) => None,
            };
            (result, waited, after)
        }
    };

    // Inside a batch the lookup gives up at its 1s budget, before the 3s
    // lock wait limit, and the error aborts the batch.
    let (result, waited, _) = lookup(legacy_replies::LOCKED).await;
    let error = result.unwrap_err();
    assert!(error.is_statement_cancelled(), "want 57014, got {error}");
    assert!(waited < HOLD, "gave up after {waited:?}");

    // Planning waits the lock out and finds no replies, then puts back the
    // limit the transaction had.
    let (result, waited, after) = lookup(legacy_replies::PLANNING).await;
    assert!(result.unwrap().is_empty());
    assert!(waited >= HOLD - Duration::from_millis(100), "{waited:?}");
    assert_eq!(after.as_deref(), Some("7s"));
}

/// Work cut off by the hold budget rolls back, and the community lock is
/// free at once, not when the cut-off statement would have ended.
///
/// Mutation: drop the `pg_terminate_backend` call from `within_hold_budget`
/// → RED (the waiter waits out the 5s sleep).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn hold_budget_ends_the_session_and_frees_the_lock_at_once() {
    let scratch = ScratchDb::create(&crate::test_support::database_url(), "hold_budget").await;
    let pool = sqlx::PgPool::connect(scratch.url()).await.unwrap();
    sqlx::query("CREATE TABLE hold_budget (n int)")
        .execute(&pool)
        .await
        .unwrap();
    let community = Uuid::new_v4();
    let key =
        crate::deletion::community_deletion_lock_key(crate::CommunityId::from_uuid(community));

    let mut tx = pool.begin().await.unwrap();
    let held = HeldLock::take(&mut tx, community).await.unwrap();
    let result = TEST_HOLD_BUDGET
        .scope(
            Duration::from_millis(200),
            within_hold_budget(held, &pool, "test hint", async {
                sqlx::query("INSERT INTO hold_budget VALUES (1)")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("SELECT pg_sleep(5)").execute(&mut *tx).await?;
                Ok(())
            }),
        )
        .await;
    let error = result.unwrap_err();
    assert!(
        crate::store::user_deletion::exceeded_hold_budget(&error),
        "{error}"
    );
    assert!(error.to_string().contains("session was ended"), "{error}");
    assert!(error.to_string().ends_with("test hint"), "{error}");
    drop(tx);

    let mut waiter = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='10s'")
        .execute(&mut *waiter)
        .await
        .unwrap();
    let started = Instant::now();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(&key)
        .execute(&mut *waiter)
        .await
        .unwrap();
    let waited = started.elapsed();
    assert!(waited < Duration::from_millis(500), "waited {waited:?}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM hold_budget")
        .fetch_one(&mut *waiter)
        .await
        .unwrap();
    assert_eq!(rows, 0, "the cut-off transaction must not commit");
    waiter.rollback().await.unwrap();
}

/// Through the real batch path: a batch stuck under the community lock is
/// cut off at the hold budget, a concurrent writer gets the shared lock
/// right after, nothing is deleted, and a rerun finishes.
///
/// Mutation: drop the `pg_terminate_backend` call from `within_hold_budget`
/// → RED (the stuck statement keeps the lock until its 3s lock wait ends).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn stuck_batch_releases_the_community_lock_at_the_hold_budget() {
    let (pool, _scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "stuck_batch").await;
    let (db, c, ch, alice, _bob) = setup_on(pool.clone()).await;
    let doomed = message(&db, c, ch, &alice, "delete me", None).await;
    let before = row(&db, c, &doomed).await;
    let key = crate::deletion::community_deletion_lock_key(c);

    let (planned, ready) = tokio::sync::oneshot::channel();
    let (resume, receive) = std::sync::mpsc::channel();
    let opts = options(c, &alice);
    let store = db.user_deletion_store();
    let task = tokio::spawn(
        TEST_HOLD_BUDGET.scope(Duration::from_millis(500), async move {
            let mut writer = PauseAfterPlan {
                record: "delete_start",
                line: Vec::new(),
                planned: Some(planned),
                resume: receive,
            };
            store
                .run_message_batches(&opts, ExecutionMode::Delete, None, &mut writer)
                .await
        }),
    );
    ready.await.unwrap();
    // The batch's first read under the lock is the community's state, so
    // locking `communities` stalls it after it takes the lock.
    let mut locker = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE communities IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .unwrap();
    resume.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let held: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory'
                AND mode='ExclusiveLock' AND granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))",
        )
        .fetch_one(&mut *locker)
        .await
        .unwrap();
        if held {
            break;
        }
        assert!(Instant::now() < deadline, "the batch never took the lock");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A writer in the community waits for the shared form.
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='10s'")
        .execute(&mut *writer)
        .await
        .unwrap();
    let started = Instant::now();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))")
        .bind(&key)
        .execute(&mut *writer)
        .await
        .unwrap();
    let waited = started.elapsed();
    writer.rollback().await.unwrap();
    assert!(
        waited < Duration::from_millis(1500),
        "writer waited {waited:?}"
    );

    let error = task.await.unwrap().unwrap_err();
    assert!(
        crate::store::user_deletion::exceeded_hold_budget(&error),
        "{error}"
    );
    locker.rollback().await.unwrap();
    assert_eq!(
        row(&db, c, &doomed).await,
        before,
        "the cut-off batch must not commit"
    );

    db.user_deletion_store()
        .run_message_batches(
            &options(c, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("a rerun finishes");
    let remains: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)")
            .bind(c.as_uuid())
            .bind(doomed.id.as_bytes().as_slice())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!remains, "the rerun deletes the message");
}
