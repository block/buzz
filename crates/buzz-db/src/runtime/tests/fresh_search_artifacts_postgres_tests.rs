//! Migration 20261231235000 adds kinds 30180 (custom emoji entries) and 45010
//! (NIP-AR channel artifacts) to the full-text search allowlist of an empty,
//! freshly migrated database. A database that already holds events keeps its
//! current search policy.

use super::*;

/// The last migration before the artifact and emoji search migration.
const BEFORE_SEARCH_MIGRATION: i64 = 20261230171210;
/// The migration that indexes artifacts and custom emoji on fresh installs.
const SEARCH_MIGRATION: i64 = 20261231235000;

async fn seed_events(pool: &PgPool) -> Uuid {
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("search-{}.example", community.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig)          SELECT $1, sha256(convert_to(k::text, 'UTF8')), sha256('p'::bytea), now(), k,                 '[]'::jsonb, 'quarterly artifact emoji probe', sha256('s'::bytea)          FROM unnest(ARRAY[1, 9, 30179, 30180, 30350, 45010]) AS k",
    )
    .bind(community)
    .execute(pool)
    .await
    .expect("insert events");
    community
}

/// Each stored kind, whether it has a search vector, and whether that vector
/// matches a full-text query for the seeded content.
async fn search_rows(pool: &PgPool, community: Uuid) -> Vec<(i32, bool, Option<bool>)> {
    sqlx::query_as(
        "SELECT kind, search_tsv IS NOT NULL,                 search_tsv @@ plainto_tsquery('simple', 'artifact')          FROM events WHERE community_id = $1 ORDER BY kind",
    )
    .bind(community)
    .fetch_all(pool)
    .await
    .expect("read search vectors")
}

/// The generated expression, the column definition id, and the search index
/// id. Dropping and re-adding `search_tsv` replaces the definition and the
/// index.
async fn search_schema(pool: &PgPool) -> (String, i64, Option<i64>) {
    sqlx::query_as(
        "SELECT pg_get_expr(d.adbin, d.adrelid), d.oid::bigint,                 to_regclass('public.idx_events_search_tsv')::oid::bigint          FROM pg_attrdef d          JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum          WHERE d.adrelid = 'public.events'::regclass AND a.attname = 'search_tsv'",
    )
    .fetch_one(pool)
    .await
    .expect("read events.search_tsv definition")
}

fn expected_rows(artifacts_and_emoji: bool) -> Vec<(i32, bool, Option<bool>)> {
    [1, 9, 30179, 30180, 30350, 45010]
        .into_iter()
        .map(|kind| {
            let indexed = kind == 9 || (artifacts_and_emoji && (kind == 30180 || kind == 45010));
            (kind, indexed, indexed.then_some(true))
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn fresh_migrated_database_indexes_artifacts_and_custom_emoji() {
    let (pool, _scratch) =
        ScratchDb::migrated(&crate::test_support::database_url(), "search_fresh").await;
    let community = seed_events(&pool).await;

    assert_eq!(
        search_rows(&pool, community).await,
        expected_rows(true),
        "artifacts and custom emoji are searchable; private and unlisted kinds are not"
    );
    assert!(
        search_schema(&pool).await.2.is_some(),
        "the search index is recreated"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn populated_database_keeps_its_search_index_through_artifact_migration() {
    let (pool, _scratch) = ScratchDb::migrated_through(
        &crate::test_support::database_url(),
        "search_populated",
        BEFORE_SEARCH_MIGRATION,
    )
    .await;
    let community = seed_events(&pool).await;

    let schema_before = search_schema(&pool).await;
    let rows_before = search_rows(&pool, community).await;
    assert_eq!(rows_before, expected_rows(false));

    migration::run_migrations_through(&pool, SEARCH_MIGRATION)
        .await
        .expect("apply the artifact and emoji search migration to a populated database");

    let applied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1 AND success)",
    )
    .bind(SEARCH_MIGRATION)
    .fetch_one(&pool)
    .await
    .expect("read applied migrations");
    assert!(applied, "the migration is recorded as applied");

    assert_eq!(
        search_schema(&pool).await,
        schema_before,
        "a populated database keeps its search expression and index"
    );
    assert_eq!(
        search_rows(&pool, community).await,
        rows_before,
        "a populated database keeps its stored search vectors"
    );

    let later = seed_events(&pool).await;
    assert_eq!(
        search_rows(&pool, later).await,
        expected_rows(false),
        "new events keep the previous search policy"
    );
}
