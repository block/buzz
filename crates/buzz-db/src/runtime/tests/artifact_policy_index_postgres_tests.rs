//! Migration 20261210220016 adds `idx_channels_artifact_policy`, the partial index behind the
//! per-request artifact-sync boundary read. It builds the index inline under its lock
//! budget, and accepts a valid concurrent prebuild without replacing it or
//! waiting for channel writers.

use super::*;

/// The migration that adds the column, the last one before 20261210220016.
const BEFORE_INDEX: i64 = 20261210220015;

/// The migration that adds the index.
const INDEX_MIGRATION: i64 = 20261210220016;

const PREBUILD: &str = "CREATE INDEX CONCURRENTLY idx_channels_artifact_policy \
     ON public.channels (community_id, artifact_policy_modified_at) \
     WHERE artifact_policy_modified_at IS NOT NULL";

async fn index_oid(pool: &PgPool) -> Option<i64> {
    sqlx::query_scalar("SELECT to_regclass('public.idx_channels_artifact_policy')::oid::bigint")
        .fetch_one(pool)
        .await
        .expect("look up idx_channels_artifact_policy")
}

/// Over an operator's concurrent prebuild, 20261210220016 only checks the catalog: it
/// neither takes the ShareLock a CREATE INDEX needs (which would wait behind
/// channel writers) nor replaces the prebuild. Drop the `to_regclass` guard
/// and the migration blocks on the held writer lock (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn policy_marker_index_migration_accepts_a_prebuild_without_waiting_for_writers() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "policy_marker_prebuild", BEFORE_INDEX)
            .await;
    sqlx::query(PREBUILD)
        .execute(&pool)
        .await
        .expect("prebuild idx_channels_artifact_policy");
    let prebuilt = index_oid(&pool).await;
    assert!(prebuilt.is_some(), "the prebuild exists");

    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE channels IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    migration::run_migrations_through(&pool, INDEX_MIGRATION)
        .await
        .expect("accept the prebuild without waiting for channel writers");
    writer.rollback().await.unwrap();
    assert_eq!(
        index_oid(&pool).await,
        prebuilt,
        "the prebuild is not replaced"
    );
}

/// A prebuild with a different predicate is refused, so the read never runs
/// without the index it was planned for. Drop the `pg_get_indexdef` compare
/// and the wrong index is accepted (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn policy_marker_index_migration_rejects_a_different_prebuild() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "policy_marker_wrong", BEFORE_INDEX).await;
    sqlx::query(
        "CREATE INDEX CONCURRENTLY idx_channels_artifact_policy ON public.channels (community_id) \
         WHERE artifact_policy_modified_at IS NOT NULL",
    )
    .execute(&pool)
    .await
    .expect("prebuild a different idx_channels_artifact_policy");

    let error = migration::run_migrations_through(&pool, INDEX_MIGRATION)
        .await
        .expect_err("a different definition is refused");
    assert!(
        error
            .to_string()
            .contains("is invalid or has a different definition"),
        "must reject the catalog shape: {error}"
    );
}
