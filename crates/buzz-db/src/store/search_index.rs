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
    /// Its index is gone: the cluster answered so before it was marked.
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
    // scope-lint: manual: search_index_generations is not a tenant table; one global registry
    let sql = format!("SELECT {COLUMNS} FROM search_index_generations WHERE state = 'active'");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(executor)
        .await?
        .as_ref()
        .map(parse)
        .transpose()
}

/// Every generation the indexer writes (`active` and `building`), oldest first.
pub async fn writable<'e>(executor: impl PgExecutor<'e>) -> Result<Vec<IndexGeneration>> {
    let sql = format!(
        // scope-lint: manual: search_index_generations is not a tenant table; one global registry
        "SELECT {COLUMNS} FROM search_index_generations \
         WHERE state IN ('active', 'building') ORDER BY generation"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_all(executor)
        .await?
        .iter()
        .map(parse)
        .collect()
}

/// Every generation whose index may still exist (all but `retired`), oldest
/// first. Community deletion purges each.
pub async fn live(pool: &PgPool) -> Result<Vec<IndexGeneration>> {
    let sql = format!(
        // scope-lint: manual: search_index_generations is not a tenant table; one global registry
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

/// Every recorded generation, oldest first.
pub async fn all(pool: &PgPool) -> Result<Vec<IndexGeneration>> {
    // scope-lint: manual: search_index_generations is not a tenant table; one global registry
    let sql = format!("SELECT {COLUMNS} FROM search_index_generations ORDER BY generation");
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

/// Why [`replace`] or [`mark_retired`] changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The active generation is not the one the operator named.
    NotActive {
        /// The active generation, if any.
        active: Option<i64>,
    },
    /// The generation is not `retiring`: only a replaced generation can be
    /// retired, never the active one.
    NotRetiring(IndexState),
    /// No such generation is recorded.
    Unknown,
}

/// Take a lock that serializes every change of generations, so two
/// operators never number one twice or change one twice.
async fn lock(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut **tx)
        .await?;
    // scope-lint: manual: locks search_index_generations, which is not a tenant table
    sqlx::query("LOCK TABLE search_index_generations IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Record a new active generation in place of `current`, which becomes
/// `retiring`, named by `names` from its number and created by the indexer
/// lease holder, which then backfills it. Refuses unless `current` is the
/// active generation, so a repeated command never replaces twice. Numbers
/// are never reused.
pub async fn replace(
    pool: &PgPool,
    current: i64,
    names: &(dyn Fn(i64) -> GenerationNames + Sync),
    mapping_version: i32,
) -> Result<std::result::Result<IndexGeneration, Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let active: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if active != Some(current) {
        return Ok(Err(Refused::NotActive { active }));
    }
    let next: i64 = sqlx::query_scalar("SELECT max(generation) + 1 FROM search_index_generations")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE search_index_generations SET state = 'retiring' WHERE generation = $1")
        .bind(current)
        .execute(&mut *tx)
        .await?;
    let names = names(next);
    let sql = format!(
        // scope-lint: manual: search_index_generations is not a tenant table; one global registry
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
    Ok(Ok(replacement))
}

/// A recorded generation by number.
pub async fn get(pool: &PgPool, generation: i64) -> Result<Option<IndexGeneration>> {
    // scope-lint: manual: search_index_generations is not a tenant table; one global registry
    let sql = format!("SELECT {COLUMNS} FROM search_index_generations WHERE generation = $1");
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(generation)
        .fetch_optional(pool)
        .await?
        .as_ref()
        .map(parse)
        .transpose()
}

/// Mark `retiring` generation `generation` retired. Call only once the
/// cluster has answered that its index is gone: community deletion no
/// longer purges a retired generation. Already retired is success.
pub async fn mark_retired(
    pool: &PgPool,
    generation: i64,
) -> Result<std::result::Result<(), Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM search_index_generations WHERE generation = $1")
            .bind(generation)
            .fetch_optional(&mut *tx)
            .await?;
    match state.as_deref().map(IndexState::parse).transpose()? {
        None => return Ok(Err(Refused::Unknown)),
        Some(IndexState::Retired) => return Ok(Ok(())),
        Some(IndexState::Retiring) => {}
        Some(other) => return Ok(Err(Refused::NotRetiring(other))),
    }
    sqlx::query(
        "UPDATE search_index_generations SET state = 'retired', retired_at = now() \
         WHERE generation = $1",
    )
    .bind(generation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(()))
}

/// The search index generations, over the writer pool: the primary, so a
/// read is never behind a replica. Clone is cheap.
#[derive(Debug, Clone)]
pub struct SearchIndexStore {
    pool: PgPool,
}

impl crate::Db {
    /// The search index generations, for the indexer, searches and
    /// `buzz-admin search-index`.
    pub fn search_index_store(&self) -> SearchIndexStore {
        SearchIndexStore {
            pool: self.pool.clone(),
        }
    }
}

impl SearchIndexStore {
    /// Create a handle over an existing pool. For tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// See [`active`].
    pub async fn active(&self) -> Result<Option<IndexGeneration>> {
        active(&self.pool).await
    }

    /// See [`writable`].
    pub async fn writable(&self) -> Result<Vec<IndexGeneration>> {
        writable(&self.pool).await
    }

    /// [`active`], with the moment its read checked out a connection: the
    /// answer is no older than that, however long the pool wait was.
    pub async fn active_checked_out(
        &self,
    ) -> Result<(std::time::Instant, Option<IndexGeneration>)> {
        let mut conn = self.pool.acquire().await?;
        let read_at = std::time::Instant::now();
        Ok((read_at, active(&mut *conn).await?))
    }

    /// See [`all`].
    pub async fn all(&self) -> Result<Vec<IndexGeneration>> {
        all(&self.pool).await
    }

    /// See [`get`].
    pub async fn get(&self, generation: i64) -> Result<Option<IndexGeneration>> {
        get(&self.pool, generation).await
    }

    /// See [`register_first`].
    pub async fn register_first(
        &self,
        names: GenerationNames,
        mapping_version: i32,
        adopted: bool,
    ) -> Result<IndexGeneration> {
        register_first(&self.pool, names, mapping_version, adopted).await
    }

    /// See [`mark_created`].
    pub async fn mark_created(&self, generation: i64) -> Result<()> {
        mark_created(&self.pool, generation).await
    }

    /// See [`replace`].
    pub async fn replace(
        &self,
        current: i64,
        names: &(dyn Fn(i64) -> GenerationNames + Sync),
        mapping_version: i32,
    ) -> Result<std::result::Result<IndexGeneration, Refused>> {
        replace(&self.pool, current, names, mapping_version).await
    }

    /// See [`mark_retired`].
    pub async fn mark_retired(&self, generation: i64) -> Result<std::result::Result<(), Refused>> {
        mark_retired(&self.pool, generation).await
    }
}
