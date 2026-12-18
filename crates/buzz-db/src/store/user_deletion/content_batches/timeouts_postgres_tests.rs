//! Time limits for content cleanup: unlocked planning may wait, work under
//! the exclusive community deletion lock may not.
//!
//! Each test runs in its own scratch database, because it holds an
//! `ACCESS EXCLUSIVE` table lock to make a statement wait.
use super::scrub_postgres_tests::{message, setup_on};
use super::*;
use crate::store::user_deletion::within_hold_budget;
use crate::test_support::ScratchDb;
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

/// A transaction cut off by the hold budget rolls back and releases the
/// community lock, so a waiting writer gets in.
///
/// Mutation: drop the `tokio::time::timeout` from `within_hold_budget` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn hold_budget_rolls_back_and_releases_the_lock() {
    let scratch = ScratchDb::create(&crate::test_support::database_url(), "hold_budget").await;
    let pool = sqlx::PgPool::connect(scratch.url()).await.unwrap();
    let key = "buzz-community-deletion:hold-budget";
    let table = "hold_budget";
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE {table} (n int)")))
        .execute(&pool)
        .await
        .unwrap();

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(key)
        .execute(&mut *tx)
        .await
        .unwrap();
    // Start the budget almost spent so the test does not wait it out.
    let locked_at = Instant::now()
        - (crate::store::user_deletion::LOCKED_HOLD_BUDGET - Duration::from_millis(200));
    let result = within_hold_budget(locked_at, async {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} VALUES (1)"
        )))
        .execute(&mut *tx)
        .await?;
        sqlx::query("SELECT pg_sleep(1)").execute(&mut *tx).await?;
        Ok(())
    })
    .await;
    let error = result.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("held the community deletion lock"),
        "{error}"
    );
    drop(tx);

    // The cut-off statement ends on the server; then the lock is free.
    let mut waiter = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='5s'")
        .execute(&mut *waiter)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(key)
        .execute(&mut *waiter)
        .await
        .unwrap();
    let rows: i64 =
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&mut *waiter)
            .await
            .unwrap();
    assert_eq!(rows, 0, "the cut-off transaction must not commit");
    waiter.rollback().await.unwrap();
}
