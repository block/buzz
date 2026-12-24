//! Migration 20261221184612 replaces `idx_channels_dm_hash` with
//! `idx_channels_dm_hash_live`, unique over live channels only, so a
//! soft-deleted DM no longer blocks reopening the same participant set. It
//! builds the new index first, accepts a valid concurrent prebuild, and drops
//! the old index only after the new one is verified.

use super::*;

/// The last migration before 20261221184612.
const BEFORE_INDEX: i64 = 20261217200000;

/// The migration that swaps the index.
const INDEX_MIGRATION: i64 = 20261221184612;

const PREBUILD: &str = "CREATE UNIQUE INDEX CONCURRENTLY idx_channels_dm_hash_live \
     ON public.channels (community_id, participant_hash) \
     WHERE participant_hash IS NOT NULL AND deleted_at IS NULL";

async fn index_oid(pool: &PgPool, name: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT to_regclass('public.' || $1)::oid::bigint")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("look up index")
}

async fn insert_dm(
    pool: &PgPool,
    community: Uuid,
    hash: &[u8],
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO channels \
             (id, community_id, name, channel_type, visibility, created_by, participant_hash) \
         VALUES ($1, $2, 'DM', 'dm', 'private', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(community)
    .bind([7u8; 32].as_slice())
    .bind(hash)
    .execute(pool)
    .await
    .map(|_| ())
}

/// After the migration, a deleted DM frees its hash, and a second live row
/// with the same `(community_id, participant_hash)` still fails on the new
/// index with SQLSTATE 23505. On the old index the deleted row blocks the
/// reinsert (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn dm_hash_index_migration_scopes_uniqueness_to_live_channels() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "dm_hash_swap", INDEX_MIGRATION).await;
    assert!(index_oid(&pool, "idx_channels_dm_hash_live")
        .await
        .is_some());
    assert!(
        index_oid(&pool, "idx_channels_dm_hash").await.is_none(),
        "the old index is dropped"
    );

    let community = Uuid::new_v4();
    let hash = [9u8; 32];
    insert_dm(&pool, community, &hash).await.expect("first DM");
    let duplicate = insert_dm(&pool, community, &hash)
        .await
        .expect_err("a second live DM with the same hash is refused");
    let violation = duplicate.as_database_error().expect("database error");
    assert_eq!(violation.code().as_deref(), Some("23505"));
    assert_eq!(violation.constraint(), Some("idx_channels_dm_hash_live"));

    sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE community_id = $1")
        .bind(community)
        .execute(&pool)
        .await
        .expect("soft delete");
    insert_dm(&pool, community, &hash)
        .await
        .expect("a deleted DM no longer blocks the same pair");
}

/// A valid concurrent prebuild is accepted as is: the migration neither
/// rebuilds it nor leaves the old index behind.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn dm_hash_index_migration_accepts_a_prebuild_without_replacing_it() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "dm_hash_prebuild", BEFORE_INDEX).await;
    assert!(index_oid(&pool, "idx_channels_dm_hash").await.is_some());
    sqlx::query(PREBUILD)
        .execute(&pool)
        .await
        .expect("prebuild idx_channels_dm_hash_live");
    let prebuilt = index_oid(&pool, "idx_channels_dm_hash_live").await;
    assert!(prebuilt.is_some(), "the prebuild exists");

    migration::run_migrations_through(&pool, INDEX_MIGRATION)
        .await
        .expect("accept the prebuild");
    assert_eq!(
        index_oid(&pool, "idx_channels_dm_hash_live").await,
        prebuilt,
        "the prebuild is not replaced"
    );
    assert!(
        index_oid(&pool, "idx_channels_dm_hash").await.is_none(),
        "the old index is dropped once the new one is verified"
    );
}

/// An index with a different predicate under the new name is refused, and the
/// old index, the only uniqueness guarantee left, survives the failed run.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn dm_hash_index_migration_rejects_a_different_prebuild_and_keeps_the_old_index() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "dm_hash_wrong", BEFORE_INDEX).await;
    let old = index_oid(&pool, "idx_channels_dm_hash").await;
    assert!(old.is_some());
    sqlx::query(
        "CREATE UNIQUE INDEX CONCURRENTLY idx_channels_dm_hash_live \
         ON public.channels (community_id, participant_hash) \
         WHERE participant_hash IS NOT NULL",
    )
    .execute(&pool)
    .await
    .expect("prebuild a different idx_channels_dm_hash_live");

    let error = migration::run_migrations_through(&pool, INDEX_MIGRATION)
        .await
        .expect_err("a different definition is refused");
    assert!(
        error
            .to_string()
            .contains("is invalid or has a different definition"),
        "must reject the catalog shape: {error}"
    );
    assert_eq!(
        index_oid(&pool, "idx_channels_dm_hash").await,
        old,
        "the old index survives the refusal"
    );
}
