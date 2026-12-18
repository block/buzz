//! Migrations 20261215160634, 20261215160635, and 20261215160636 split the
//! NIP-FI virtual allowlist additive schema from the partial index builds on
//! populated `scheduled_sends` and `agent_grant_admissions` tables. Each index
//! migration bounds both `lock_timeout` and `statement_timeout` (docs/database.md
//! Rule 6), accepts a valid concurrent prebuild without waiting for table
//! writers, and rejects an invalid or differently defined index.

use std::path::PathBuf;

use super::*;

/// The additive schema migration that adds columns and new tables without
/// building indexes on populated tables.
const SCHEMA_MIGRATION: i64 = 20261215160634;

/// Bounded index migration for `scheduled_sends`.
const SCHEDULED_SENDS_INDEX_MIGRATION: i64 = 20261215160635;

/// Bounded index migration for `agent_grant_admissions`.
const AGENT_ADMISSIONS_INDEX_MIGRATION: i64 = 20261215160636;

const SCHEDULED_SENDS_INDEX: &str = "idx_scheduled_sends_pending_virtual_grant";
const AGENT_ADMISSIONS_INDEX: &str = "idx_agent_grant_admissions_active_virtual_grant";

const PREBUILD_SCHEDULED_SENDS: &str =
    "CREATE INDEX CONCURRENTLY idx_scheduled_sends_pending_virtual_grant \
     ON public.scheduled_sends (community_id, author, schedule_id) \
     WHERE state = 'pending' AND virtual_grant_generation IS NOT NULL";

const PREBUILD_AGENT_ADMISSIONS: &str =
    "CREATE INDEX CONCURRENTLY idx_agent_grant_admissions_active_virtual_grant \
     ON public.agent_grant_admissions (community_id, event_id) \
     WHERE NOT disabled AND virtual_grant_generation IS NOT NULL";

fn migration_sql_path(filename: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../migrations")
        .join(filename)
}

async fn index_oid(pool: &PgPool, index_name: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT to_regclass($1)::oid::bigint")
        .bind(format!("public.{index_name}"))
        .fetch_one(pool)
        .await
        .expect("look up index oid")
}

async fn migration_recorded(pool: &PgPool, version: i64) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1 AND success)",
    )
    .bind(version)
    .fetch_one(pool)
    .await
    .expect("check _sqlx_migrations")
}

async fn index_flags(pool: &PgPool, index_name: &str) -> Option<(bool, bool, bool)> {
    sqlx::query_as(
        "SELECT i.indisvalid, i.indisready, i.indislive \
         FROM pg_index i \
         JOIN pg_class c ON c.oid = i.indexrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relname = $1",
    )
    .bind(index_name)
    .fetch_optional(pool)
    .await
    .expect("query pg_index flags")
}

/// 20261215160634 adds the schema columns and new tables without building the
/// populated-table indexes in the same transaction.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_allowlist_schema_migration_splits_populated_table_indexes() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "vallow_schema_split", SCHEMA_MIGRATION)
            .await;

    assert!(
        index_oid(&pool, SCHEDULED_SENDS_INDEX).await.is_none(),
        "{SCHEDULED_SENDS_INDEX} must be built in a separate migration after {SCHEMA_MIGRATION}"
    );
    assert!(
        index_oid(&pool, AGENT_ADMISSIONS_INDEX).await.is_none(),
        "{AGENT_ADMISSIONS_INDEX} must be built in a separate migration after {SCHEMA_MIGRATION}"
    );

    for (table, column) in [
        ("communities", "nip_fi_allowlist_enabled"),
        ("scheduled_sends", "virtual_grant_generation"),
        ("agent_grant_admissions", "virtual_grant_generation"),
    ] {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                 SELECT 1 FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2 \
             )",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&pool)
        .await
        .expect("query information_schema.columns");
        assert!(
            present,
            "expected column {table}.{column} after {SCHEMA_MIGRATION}"
        );
    }
}

/// Over an operator's concurrent prebuild, each index migration only checks the
/// catalog: it neither takes ShareLock (which would wait behind writers) nor
/// replaces the prebuilt index.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_allowlist_index_migrations_accept_prebuilds_without_waiting_for_writers() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "vallow_prebuild", SCHEMA_MIGRATION).await;

    sqlx::query(PREBUILD_SCHEDULED_SENDS)
        .execute(&pool)
        .await
        .expect("prebuild idx_scheduled_sends_pending_virtual_grant");
    let scheduled_oid = index_oid(&pool, SCHEDULED_SENDS_INDEX).await;
    assert!(scheduled_oid.is_some(), "scheduled_sends prebuild exists");

    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE scheduled_sends IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    migration::run_migrations_through(&pool, SCHEDULED_SENDS_INDEX_MIGRATION)
        .await
        .expect("accept scheduled_sends prebuild without waiting for writers");
    writer.rollback().await.unwrap();
    assert!(
        migration_recorded(&pool, SCHEDULED_SENDS_INDEX_MIGRATION).await,
        "migration {SCHEDULED_SENDS_INDEX_MIGRATION} must be recorded"
    );
    assert_eq!(
        index_oid(&pool, SCHEDULED_SENDS_INDEX).await,
        scheduled_oid,
        "scheduled_sends prebuild must not be replaced"
    );

    sqlx::query(PREBUILD_AGENT_ADMISSIONS)
        .execute(&pool)
        .await
        .expect("prebuild idx_agent_grant_admissions_active_virtual_grant");
    let admissions_oid = index_oid(&pool, AGENT_ADMISSIONS_INDEX).await;
    assert!(
        admissions_oid.is_some(),
        "agent_grant_admissions prebuild exists"
    );

    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE agent_grant_admissions IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    migration::run_migrations_through(&pool, AGENT_ADMISSIONS_INDEX_MIGRATION)
        .await
        .expect("accept agent_grant_admissions prebuild without waiting for writers");
    writer.rollback().await.unwrap();
    assert!(
        migration_recorded(&pool, AGENT_ADMISSIONS_INDEX_MIGRATION).await,
        "migration {AGENT_ADMISSIONS_INDEX_MIGRATION} must be recorded"
    );
    assert_eq!(
        index_oid(&pool, AGENT_ADMISSIONS_INDEX).await,
        admissions_oid,
        "agent_grant_admissions prebuild must not be replaced"
    );
}

/// Prebuilds with a different predicate are refused by each index migration.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_allowlist_index_migrations_reject_different_prebuilds() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "vallow_wrong_ss", SCHEMA_MIGRATION).await;
    sqlx::query(
        "CREATE INDEX CONCURRENTLY idx_scheduled_sends_pending_virtual_grant \
         ON public.scheduled_sends (community_id, author, schedule_id) \
         WHERE state = 'pending'",
    )
    .execute(&pool)
    .await
    .expect("prebuild wrong scheduled_sends index");
    let error = migration::run_migrations_through(&pool, SCHEDULED_SENDS_INDEX_MIGRATION)
        .await
        .expect_err("wrong scheduled_sends index definition must be refused");
    assert!(
        error
            .to_string()
            .contains("is invalid or has a different definition"),
        "must reject wrong scheduled_sends catalog shape: {error}"
    );

    let (pool, _scratch) = ScratchDb::migrated_through(
        &admin_url().await,
        "vallow_wrong_aga",
        SCHEDULED_SENDS_INDEX_MIGRATION,
    )
    .await;
    sqlx::query(
        "CREATE INDEX CONCURRENTLY idx_agent_grant_admissions_active_virtual_grant \
         ON public.agent_grant_admissions (community_id, event_id) \
         WHERE NOT disabled",
    )
    .execute(&pool)
    .await
    .expect("prebuild wrong agent_grant_admissions index");
    let error = migration::run_migrations_through(&pool, AGENT_ADMISSIONS_INDEX_MIGRATION)
        .await
        .expect_err("wrong agent_grant_admissions index definition must be refused");
    assert!(
        error
            .to_string()
            .contains("is invalid or has a different definition"),
        "must reject wrong agent_grant_admissions catalog shape: {error}"
    );
}

/// Both index migrations override the migration runner's disabled session
/// timeouts with bounded local `lock_timeout` and `statement_timeout`, fail
/// fast when a writer holds a conflicting lock without a prebuild, and build
/// valid indexes inline once writers clear.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_allowlist_index_migrations_bound_timeouts_and_build_inline() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "vallow_bounds", SCHEMA_MIGRATION).await;

    for filename in [
        "20261215160635_index_scheduled_sends_virtual_grant.sql",
        "20261215160636_index_agent_grant_admissions_virtual_grant.sql",
    ] {
        let sql = std::fs::read_to_string(migration_sql_path(filename))
            .unwrap_or_else(|e| panic!("read {filename}: {e}"));
        let mut conn = pool.acquire().await.unwrap();
        // Mirror `with_exclusive_schema_destruction_lock`, which clears
        // session timeouts before invoking sqlx's migrator.
        sqlx::raw_sql("SET lock_timeout = 0; SET statement_timeout = 0")
            .execute(&mut *conn)
            .await
            .unwrap();
        let mut tx = conn.begin().await.unwrap();
        // scope-lint: manual: runs the checked-in migration SQL verbatim on a scratch database
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("execute {filename} in test transaction: {e}"));
        let lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        let statement_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(lock_timeout, "1s", "{filename} must set local lock_timeout");
        assert_eq!(
            statement_timeout, "5s",
            "{filename} must set local statement_timeout"
        );
    }

    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE scheduled_sends IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let error = migration::run_migrations_through(&pool, SCHEDULED_SENDS_INDEX_MIGRATION)
        .await
        .expect_err("unprebuilt scheduled_sends index must time out behind writer");
    assert!(
        error.to_string().contains("lock timeout"),
        "expected lock_timeout error for scheduled_sends: {error}"
    );
    writer.rollback().await.unwrap();

    migration::run_migrations_through(&pool, SCHEDULED_SENDS_INDEX_MIGRATION)
        .await
        .expect("inline scheduled_sends index build succeeds once clear");
    assert_eq!(
        index_flags(&pool, SCHEDULED_SENDS_INDEX).await,
        Some((true, true, true)),
        "inline scheduled_sends index must be valid, ready, and live"
    );

    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE agent_grant_admissions IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let error = migration::run_migrations_through(&pool, AGENT_ADMISSIONS_INDEX_MIGRATION)
        .await
        .expect_err("unprebuilt agent_grant_admissions index must time out behind writer");
    assert!(
        error.to_string().contains("lock timeout"),
        "expected lock_timeout error for agent_grant_admissions: {error}"
    );
    writer.rollback().await.unwrap();

    migration::run_migrations_through(&pool, AGENT_ADMISSIONS_INDEX_MIGRATION)
        .await
        .expect("inline agent_grant_admissions index build succeeds once clear");
    assert_eq!(
        index_flags(&pool, AGENT_ADMISSIONS_INDEX).await,
        Some((true, true, true)),
        "inline agent_grant_admissions index must be valid, ready, and live"
    );
}
