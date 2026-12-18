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
    /// How long ago this generation was promoted from `building` to `active`,
    /// on the Postgres clock; `None` if it was not promoted.
    pub promoted_age: Option<Duration>,
}

/// The names a new generation gets, given its number.
pub struct GenerationNames {
    /// The physical index.
    pub index_name: String,
    /// Its write alias.
    pub write_alias: String,
}

fn parse(row: &sqlx::postgres::PgRow) -> Result<IndexGeneration> {
    let created_age_ms: Option<i64> = row.try_get("created_age_ms")?;
    let promoted_age_ms: Option<i64> = row.try_get("promoted_age_ms")?;
    Ok(IndexGeneration {
        generation: row.try_get("generation")?,
        index_name: row.try_get("index_name")?,
        write_alias: row.try_get("write_alias")?,
        mapping_version: row.try_get("mapping_version")?,
        state: IndexState::parse(row.try_get::<&str, _>("state")?)?,
        created_age: created_age_ms
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or_default())),
        promoted_age: promoted_age_ms
            .map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or_default())),
    })
}

/// The generation searches read, if one is recorded.
pub async fn active<'e>(executor: impl PgExecutor<'e>) -> Result<Option<IndexGeneration>> {
    sqlx::query(
        "SELECT generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms \
         FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(executor)
    .await?
    .as_ref()
    .map(parse)
    .transpose()
}

/// Every generation the indexer writes (`active` and `building`), oldest first.
pub async fn writable<'e>(executor: impl PgExecutor<'e>) -> Result<Vec<IndexGeneration>> {
    sqlx::query(
        "SELECT generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms \
         FROM search_index_generations \
         WHERE state IN ('active', 'building') ORDER BY generation",
    )
    .fetch_all(executor)
    .await?
    .iter()
    .map(parse)
    .collect()
}

/// Every generation whose index may still exist (all but `retired`), oldest
/// first. Community deletion purges each.
pub async fn live(pool: &PgPool) -> Result<Vec<IndexGeneration>> {
    sqlx::query(
        "SELECT generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms \
         FROM search_index_generations \
         WHERE state <> 'retired' ORDER BY generation",
    )
    .fetch_all(pool)
    .await?
    .iter()
    .map(parse)
    .collect()
}

/// Every recorded generation, oldest first.
pub async fn all(pool: &PgPool) -> Result<Vec<IndexGeneration>> {
    sqlx::query(
        "SELECT generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms \
         FROM search_index_generations ORDER BY generation",
    )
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
/// Keeps an earlier time. Returns `false` if the generation is no longer
/// writable (`active` or `building`), e.g. because `abort` retired it while
/// the index was being created.
pub async fn mark_created(pool: &PgPool, generation: i64) -> Result<bool> {
    let result = sqlx::query(
        "UPDATE search_index_generations \
         SET index_created_at = COALESCE(index_created_at, now()) \
         WHERE generation = $1 AND state IN ('active', 'building')",
    )
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Why a generation state transition changed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The active generation is not the one the operator named.
    NotActive {
        /// The active generation, if any.
        active: Option<i64>,
    },
    /// No active generation is recorded.
    NoActive,
    /// A `building` generation already exists.
    AlreadyBuilding {
        /// The existing `building` generation.
        building: i64,
    },
    /// The active generation's backfill is not yet complete.
    ActiveBackfillIncomplete {
        /// The active generation.
        active: i64,
        /// How many active communities still have backfill work left.
        remaining: u64,
    },
    /// The active generation's mapping version is not one the caller
    /// supports, so the caller could not keep it serving during the build.
    UnsupportedActiveVersion {
        /// The active generation.
        active: i64,
        /// Mapping version of the active generation.
        active_version: i32,
    },
    /// The generation is not `building`.
    NotBuilding(IndexState),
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

/// Record a new `building` generation (`max(generation) + 1`) at
/// `mapping_version` while the `active` generation keeps serving. Refuses
/// unless an `active` generation exists at one of `supported_versions` (the
/// versions the caller reads and writes, so it can serve the active one
/// while it builds the new one), its backfill is complete, and no `building`
/// generation exists. The check runs in the transaction that records the new
/// generation.
pub async fn start(
    pool: &PgPool,
    names: &(dyn Fn(i64) -> GenerationNames + Sync),
    mapping_version: i32,
    supported_versions: &[i32],
) -> Result<std::result::Result<IndexGeneration, Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    if let Some(building) = sqlx::query_scalar::<_, i64>(
        "SELECT generation FROM search_index_generations WHERE state = 'building'",
    )
    .fetch_optional(&mut *tx)
    .await?
    {
        return Ok(Err(Refused::AlreadyBuilding { building }));
    }
    let active_row: Option<(i64, i32)> = sqlx::query_as(
        "SELECT generation, mapping_version FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some((active, active_version)) = active_row else {
        return Ok(Err(Refused::NoActive));
    };
    if !supported_versions.contains(&active_version) {
        return Ok(Err(Refused::UnsupportedActiveVersion {
            active,
            active_version,
        }));
    }
    let remaining = crate::search_backfill::remaining_with(&mut *tx, active).await?;
    if remaining > 0 {
        return Ok(Err(Refused::ActiveBackfillIncomplete { active, remaining }));
    }
    let next: i64 = sqlx::query_scalar("SELECT max(generation) + 1 FROM search_index_generations")
        .fetch_one(&mut *tx)
        .await?;
    let names = names(next);
    let row = sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state) \
         VALUES ($1, $2, $3, $4, 'building') RETURNING generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms",
    )
        .bind(next)
        .bind(&names.index_name)
        .bind(&names.write_alias)
        .bind(mapping_version)
        .fetch_one(&mut *tx)
        .await?;
    let building = parse(&row)?;
    tx.commit().await?;
    Ok(Ok(building))
}

/// Fence a `building` generation before deleting its OpenSearch index: in one
/// serialized transaction, transition it from `building` to `retiring` (so a
/// concurrent `promote` cannot make it `active` and the indexer stops targeting
/// it, while community deletion still sees it in [`live`] until its index is
/// gone) and rewrite `search_backfill` rows that belonged to it back to the
/// `active` generation as complete so `active` is never re-backfilled.
///
/// Call [`mark_retired`] once the OpenSearch index is verified gone. Returns
/// the `active` generation number.
pub async fn abort_building(
    pool: &PgPool,
    generation: i64,
) -> Result<std::result::Result<i64, Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM search_index_generations WHERE generation = $1")
            .bind(generation)
            .fetch_optional(&mut *tx)
            .await?;
    match state.as_deref().map(IndexState::parse).transpose()? {
        None => return Ok(Err(Refused::Unknown)),
        Some(IndexState::Building) => {}
        Some(other) => return Ok(Err(Refused::NotBuilding(other))),
    }
    let Some(active): Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Err(Refused::NoActive));
    };
    sqlx::query("UPDATE search_index_generations SET state = 'retiring' WHERE generation = $1")
        .bind(generation)
        .execute(&mut *tx)
        .await?;
    // scope-lint: fleet: aborting a building generation restores backfill progress to the active generation across all communities
    sqlx::query(
        "UPDATE search_backfill \
         SET generation = $1, \
             completed_at = COALESCE(completed_at, now()), \
             updated_at = now() \
         WHERE generation = $2",
    )
    .bind(active)
    .bind(generation)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok(active))
}

/// Atomically promote `building` to `active` (recording `promoted_at = now()`)
/// and demote the current `active` generation to `retiring`. Returns
/// `(demoted_generation, promoted_generation)`.
pub async fn promote(
    pool: &PgPool,
    building: i64,
) -> Result<std::result::Result<(i64, IndexGeneration), Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM search_index_generations WHERE generation = $1")
            .bind(building)
            .fetch_optional(&mut *tx)
            .await?;
    match state.as_deref().map(IndexState::parse).transpose()? {
        None => return Ok(Err(Refused::Unknown)),
        Some(IndexState::Building) => {}
        Some(other) => return Ok(Err(Refused::NotBuilding(other))),
    }
    let Some(old_active): Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM search_index_generations WHERE state = 'active'",
    )
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Err(Refused::NoActive));
    };
    sqlx::query("UPDATE search_index_generations SET state = 'retiring' WHERE generation = $1")
        .bind(old_active)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query(
        "UPDATE search_index_generations \
         SET state = 'active', promoted_at = now() \
         WHERE generation = $1 RETURNING generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms",
    )
        .bind(building)
        .fetch_one(&mut *tx)
        .await?;
    let promoted = parse(&row)?;
    tx.commit().await?;
    Ok(Ok((old_active, promoted)))
}

/// How long ago (on the Postgres clock) `retiring_generation` was demoted by
/// a `promote`, measured from the earliest later generation with a recorded
/// `promoted_at`. Returns `None` when no later generation was promoted (for
/// example, when `retiring_generation` was replaced via `replace`).
pub async fn retiring_promoted_age(
    pool: &PgPool,
    retiring_generation: i64,
) -> Result<Option<Duration>> {
    let age_ms: Option<i64> = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint \
         FROM search_index_generations \
         WHERE generation > $1 AND promoted_at IS NOT NULL \
         ORDER BY generation ASC \
         LIMIT 1",
    )
    .bind(retiring_generation)
    .fetch_optional(pool)
    .await?;
    Ok(age_ms.map(|ms| Duration::from_millis(u64::try_from(ms).unwrap_or_default())))
}

/// Record a new active generation in place of `current`, which becomes
/// `retiring`, named by `names` from its number and created by the indexer
/// lease holder, which then backfills it. Refuses unless `current` is the
/// active generation and no `building` generation exists, so a repeated
/// command never replaces twice. Numbers are never reused.
pub async fn replace(
    pool: &PgPool,
    current: i64,
    names: &(dyn Fn(i64) -> GenerationNames + Sync),
    mapping_version: i32,
) -> Result<std::result::Result<IndexGeneration, Refused>> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    if let Some(building) = sqlx::query_scalar::<_, i64>(
        "SELECT generation FROM search_index_generations WHERE state = 'building'",
    )
    .fetch_optional(&mut *tx)
    .await?
    {
        return Ok(Err(Refused::AlreadyBuilding { building }));
    }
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
    let row = sqlx::query(
        "INSERT INTO search_index_generations \
             (generation, index_name, write_alias, mapping_version, state) \
         VALUES ($1, $2, $3, $4, 'active') RETURNING generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms",
    )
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
    sqlx::query(
        "SELECT generation, index_name, write_alias, mapping_version, state, \
         (EXTRACT(EPOCH FROM now() - index_created_at) * 1000)::bigint AS created_age_ms, \
         (EXTRACT(EPOCH FROM now() - promoted_at) * 1000)::bigint AS promoted_age_ms \
         FROM search_index_generations WHERE generation = $1",
    )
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

impl crate::SearchIndexerPool {
    /// The search index generations over the indexer's own pool.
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
    pub async fn mark_created(&self, generation: i64) -> Result<bool> {
        mark_created(&self.pool, generation).await
    }

    /// See [`start`].
    pub async fn start(
        &self,
        names: &(dyn Fn(i64) -> GenerationNames + Sync),
        mapping_version: i32,
        supported_versions: &[i32],
    ) -> Result<std::result::Result<IndexGeneration, Refused>> {
        start(&self.pool, names, mapping_version, supported_versions).await
    }

    /// See [`abort_building`].
    pub async fn abort_building(
        &self,
        generation: i64,
    ) -> Result<std::result::Result<i64, Refused>> {
        abort_building(&self.pool, generation).await
    }

    /// See [`promote`].
    pub async fn promote(
        &self,
        building: i64,
    ) -> Result<std::result::Result<(i64, IndexGeneration), Refused>> {
        promote(&self.pool, building).await
    }

    /// See [`retiring_promoted_age`].
    pub async fn retiring_promoted_age(
        &self,
        retiring_generation: i64,
    ) -> Result<Option<Duration>> {
        retiring_promoted_age(&self.pool, retiring_generation).await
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
