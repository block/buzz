//! The reply lookup's time limit: planning holds no community lock and may
//! wait, a batch holds the exclusive community deletion lock and may not.
//!
//! Each test runs in its own scratch database, because it holds an
//! `ACCESS EXCLUSIVE` table lock to make a statement wait.
use super::scrub_postgres_tests::{message, setup_on};
use super::*;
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

/// Planning's own caller, `retention::needed`, gives the lookup the planning
/// budget, so a lookup slower than the old 1s limit still plans.
///
/// Mutation: pass `legacy_replies::LOCKED` from `retention::needed` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn planning_reply_lookup_outlasts_the_batch_budget() {
    let (pool, _scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "planning_budget").await;
    let (db, c, ch, alice, _bob) = setup_on(pool.clone()).await;
    let e = message(&db, c, ch, &alice, "delete me", None).await;
    let selected = [Event {
        id: e.id.as_bytes().to_vec(),
        created_at: DateTime::<Utc>::from_timestamp(e.created_at.as_secs() as i64, 0).unwrap(),
        channel_id: Some(ch),
        kind: i32::from(e.kind.as_u16()),
        tags: json!([]),
        pubkey: e.pubkey.to_bytes().to_vec(),
    }];
    let authors = [alice.public_key().to_bytes().to_vec()];

    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "SELECT set_config('statement_timeout','30s',true), set_config('lock_timeout','3s',true)",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let held = lock_events_briefly(&pool).await;
    let started = Instant::now();
    let result = retention::needed(&mut tx, *c.as_uuid(), &selected, &authors, None).await;
    let waited = started.elapsed();
    held.await.unwrap();
    result.unwrap();
    assert!(waited >= HOLD - Duration::from_millis(100), "{waited:?}");
}
