//! The guards `buzz-admin backup` relies on before it copies or restores:
//! the lock, other sessions, an empty database and unfinished purges.

use sqlx::postgres::PgPoolOptions;
use sqlx::Connection as _;

use crate::backup::BackupLockMode;
use crate::test_support::ScratchDb;
use crate::{Db, Scope};

/// A `Db` whose only connection becomes the lock's, so the lock's session is
/// the only one this pool keeps.
async fn single(url: &str) -> Db {
    Db::from_pool(
        PgPoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .connect(url)
            .await
            .expect("connect scratch db"),
    )
}

/// Postgres ends a session only once it notices its closed connection, so
/// what a closed session held is released a moment later.
fn soon() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(5)
}

async fn wait_until(deadline: tokio::time::Instant, what: &str) {
    assert!(tokio::time::Instant::now() < deadline, "{what}");
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backup_guards_refuse_unsafe_databases() {
    let scratch = ScratchDb::create(&crate::test_support::database_url(), "backup_guards").await;
    let mut lock = single(scratch.url())
        .await
        .try_lock_backup(BackupLockMode::Exclusive)
        .await
        .expect("lock")
        .expect("free lock");
    assert_eq!(lock.other_sessions().await.unwrap(), 0);
    assert!(lock.database_is_empty().await.unwrap());

    let mut session = sqlx::PgConnection::connect(scratch.url()).await.unwrap();
    sqlx::query("SELECT 1").execute(&mut session).await.unwrap();
    assert_eq!(lock.other_sessions().await.unwrap(), 1);
    session.close().await.unwrap();
    // The server notices the closed connection a moment later.
    let deadline = soon();
    while lock.other_sessions().await.unwrap() != 0 {
        wait_until(deadline, "the closed session still counts").await;
    }

    // A deletion, or a second backup, can't take the lock while it's held.
    let other = single(scratch.url()).await;
    for mode in [BackupLockMode::Shared, BackupLockMode::Exclusive] {
        assert!(other.try_lock_backup(mode).await.unwrap().is_none());
    }

    let pool = scratch.connect().await;
    crate::migration::run_migrations(&pool).await.unwrap();
    assert!(!lock.database_is_empty().await.unwrap());
    assert!(lock.unfinished_purges().await.unwrap().is_empty());

    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community(Scope::Fleet, "purging.example")
        .await
        .unwrap()
        .id;
    sqlx::query(
        "INSERT INTO community_deletion_requests (community_id, community_host, stage, requested_by) \
         VALUES ($1, 'purging.example', 'drained', 'test')",
    )
    .bind(community.as_uuid())
    .execute(db.pool())
    .await
    .unwrap();
    let unfinished = lock.unfinished_purges().await.unwrap();
    assert_eq!(unfinished.len(), 1);
    assert!(
        unfinished[0].ends_with("at stage drained"),
        "{unfinished:?}"
    );

    // Releasing the lock lets a deletion take it shared, once the server has
    // ended the lock's session, which happens after the client drops it.
    drop(lock);
    let deadline = soon();
    while other
        .try_lock_backup(BackupLockMode::Shared)
        .await
        .unwrap()
        .is_none()
    {
        wait_until(deadline, "the dropped lock is still held").await;
    }
}
