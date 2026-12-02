//! Search index generations: which physical OpenSearch index holds the
//! message index, recorded in Postgres so every relay agrees on it.
//!
//! Each generation is one physical index with its own write alias, both
//! named once and never reused. Relays search the `active` generation's index
//! by name and write through its write alias; the indexer completes an outbox
//! row only when the cluster says the item landed in that index. The cluster
//! may resolve a reused name from a stale view for a while after an index is
//! deleted and replaced, so nothing here relies on a name that ever meant
//! another index.
//!
//! The table is deployment-global, not community-scoped: one search cluster
//! serves every community.

use std::time::Duration;

use sqlx::{PgExecutor, PgPool, Row};

use crate::Result;

/// The generation backfill progress from before generations existed (a NULL
/// `search_backfill.generation`) belongs to: the index the relay adopted as
/// its first generation.
pub const FIRST_GENERATION: i64 = 1;

/// Where a generation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    /// A replacement being filled while another generation serves.
    Building,
    /// The generation searches read.
    Active,
    /// Replaced, and possibly still searched by a relay's cached view.
    Retiring,
    /// Its index is gone.
    Retired,
}

impl IndexState {
    fn parse(value: &str) -> Result<Self> {
        Ok(match value {
            "building" => Self::Building,
            "active" => Self::Active,
            "retiring" => Self::Retiring,
            "retired" => Self::Retired,
            other => {
                return Err(crate::DbError::InvalidData(format!(
                    "unknown search index state {other:?}"
                )))
            }
        })
    }
}

/// One recorded generation of the message index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexGeneration {
    /// Generation number, never reused.
    pub generation: i64,
    /// The physical index.
    pub index_name: String,
    /// The alias the indexer writes through, attached only to this index.
    pub write_alias: String,
    /// Mapping version the index was created with.
    pub mapping_version: i32,
    /// Where it stands.
    pub state: IndexState,
    /// How long ago the index was created or adopted, on the Postgres clock;
    /// `None` until then.
    pub created_age: Option<Duration>,
}

/// The names a new generation gets, given its number.
pub struct GenerationNames {
    /// The physical index.
    pub index_name: String,
    /// Its write alias.
    pub write_alias: String,
}

const COLUMNS: &str = "generation, index_name, write_alias, mapping_version, state, \
     (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms";

fn parse(row: &sqlx::postgres::PgRow) -> Result<IndexGeneration> {
    let created_age_ms: Option<i64> = row.try_get("created_age_ms")?;
    Ok(IndexGeneration {
        generation: row.try_get("generation")?,
        index_name: row.try_get("index_name")?,
        write_alias: row.try_get("write_alias")?,
        mapping_version: row.try_get("mapping_version")?,
        state: IndexState::parse(row.try_get::<&str, _>("state")?)?,
        created_age: created_age_ms
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or_default())),
    })
}

/// The generation searches read, if one is recorded.
pub async fn active<'e>(executor: impl PgExecutor<'e>) -> Result<Option<IndexGeneration>> {
    let sql = format!("SELECT {COLUMNS} FROM search_index_generations WHERE state = 'active'");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(executor)
        .await?
        .as_ref()
        .map(parse)
        .transpose()
}

/// Every generation whose index may still exist (all but `retired`), oldest
/// first. Community deletion purges each.
pub async fn live(pool: &PgPool) -> Result<Vec<IndexGeneration>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM search_index_generations \
         WHERE state <> 'retired' ORDER BY generation"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await?
        .iter()
        .map(parse)
        .collect()
}

/// Record the first generation as active, unless one is recorded already,
/// and return the active generation. `adopted` says the index exists (it
/// was created before generations were recorded), so its creation time is
/// now; otherwise the caller creates the index and then calls
/// [`mark_created`].
pub async fn register_first(
    pool: &PgPool,
    names: GenerationNames,
    mapping_version: i32,
    adopted: bool,
) -> Result<IndexGeneration> {
    sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state, index_created_at) \
         SELECT $1, $2, $3, $4, 'active', CASE WHEN $5 THEN now() END \
         WHERE NOT EXISTS (SELECT 1 FROM search_index_generations) \
         ON CONFLICT DO NOTHING",
    )
    .bind(FIRST_GENERATION)
    .bind(&names.index_name)
    .bind(&names.write_alias)
    .bind(mapping_version)
    .bind(adopted)
    .execute(pool)
    .await?;
    active(pool).await?.ok_or_else(|| {
        crate::DbError::InvalidData(
            "search index generations are recorded but none is active".into(),
        )
    })
}

/// Record that `generation`'s index now exists, starting its settle time.
/// Keeps an earlier time.
pub async fn mark_created(pool: &PgPool, generation: i64) -> Result<()> {
    sqlx::query(
        "UPDATE search_index_generations SET index_created_at = now() \
         WHERE generation = $1 AND index_created_at IS NULL",
    )
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(())
}

/// Retire the active generation `lost`, whose index is gone, and record a
/// new active generation in its place, named by `names` from its number.
/// Returns the new generation, or `None` if `lost` is no longer the active
/// one (another relay replaced it first). Numbers are never reused.
pub async fn replace_lost(
    pool: &PgPool,
    lost: i64,
    names: &(dyn Fn(i64) -> GenerationNames + Sync),
    mapping_version: i32,
) -> Result<Option<IndexGeneration>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    // Serializes every change of generations, so two relays never number
    // one twice or replace one twice.
    sqlx::query("LOCK TABLE search_index_generations IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await?;
    let current: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if current != Some(lost) {
        return Ok(None);
    }
    let next: i64 = sqlx::query_scalar("SELECT max(generation) + 1 FROM search_index_generations")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE search_index_generations SET state = 'retired', retired_at = now() \
         WHERE generation = $1",
    )
    .bind(lost)
    .execute(&mut *tx)
    .await?;
    let names = names(next);
    let sql = format!(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state) \
         VALUES ($1, $2, $3, $4, 'active') RETURNING {COLUMNS}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(next)
        .bind(&names.index_name)
        .bind(&names.write_alias)
        .bind(mapping_version)
        .fetch_one(&mut *tx)
        .await?;
    let replacement = parse(&row)?;
    tx.commit().await?;
    Ok(Some(replacement))
}
