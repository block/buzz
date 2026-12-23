//! Operator changes of the search index generation (see
//! `buzz_db::search_index`): `buzz-admin search-index start`, `abort`,
//! `promote`, `replace`, and `retire`. A core developer runs them by hand,
//! rarely, following `docs/opensearch-search-deployment.md`; relays never
//! replace or promote an index on their own.

use std::time::Duration;

use buzz_db::search_index::{IndexGeneration, IndexState, Refused};
use buzz_db::{Db, DbError};

use crate::opensearch::{
    supported_versions_text, supports_mapping_version, SearchIndex, MAPPING_VERSION,
    REQUEST_TIMEOUT, SUPPORTED_MAPPING_VERSIONS,
};
use crate::target::CACHE_AGE;
use crate::SearchError;

/// Minimum time on the Postgres clock after `promote` before `retire` deletes
/// the demoted (`retiring`) index: `CACHE_AGE` (5s) + `REQUEST_TIMEOUT` (30s)
/// + 30s safety buffer = 65s.
pub const RETIRE_DRAIN_WINDOW: Duration =
    Duration::from_secs(CACHE_AGE.as_secs() + REQUEST_TIMEOUT.as_secs() + 30);

/// Default maximum age of an unparked `NULL`-generation outbox row allowed by
/// [`promote`].
pub const DEFAULT_PROMOTE_MAX_LAG: Duration = Duration::from_secs(60);

/// Default maximum relative document deficit (`(active - building) / active`)
/// allowed by [`promote`]'s one-sided parity guard (1%).
pub const DEFAULT_PARITY_MAX_DEFICIT_RATIO: f64 = 0.01;

/// Default minimum absolute document tolerance for [`promote`]'s one-sided
/// parity guard, so small indexes are not blocked by normal refresh lag.
pub const DEFAULT_PARITY_MIN_TOLERANCE: u64 = 10;

/// Why a `buzz-admin search-index` command was not carried out.
#[derive(Debug, thiserror::Error)]
pub enum GenerationError {
    /// Reading or writing the recorded generations failed.
    #[error("search index generations: {0}")]
    Db(#[from] DbError),
    /// The cluster failed or refused a request.
    #[error("search cluster: {0}")]
    Search(#[from] SearchError),
    /// The request or the recorded state does not allow it; nothing changed.
    #[error("{0}")]
    Refused(String),
}

/// Start a blue/green rebuild: record `max(generation) + 1` as `building` at
/// this build's newest mapping version ([`MAPPING_VERSION`]) while the
/// `active` generation keeps serving. The active generation may be of any
/// version this build supports, so a rebuild can also change the mapping.
/// Refuses unless an `active` generation exists at a supported version, its
/// backfill is complete, and no `building` generation exists.
pub async fn start(db: &Db, index: &SearchIndex) -> Result<IndexGeneration, GenerationError> {
    let started = db
        .search_index_store()
        .start(
            &|number| index.generation_names(number),
            MAPPING_VERSION as i32,
            SUPPORTED_MAPPING_VERSIONS,
        )
        .await?;
    started.map_err(|refused| match refused {
        Refused::NoActive => GenerationError::Refused(
            "no active generation is recorded; wait for a relay to initialize the search index"
                .into(),
        ),
        Refused::AlreadyBuilding { building } => GenerationError::Refused(format!(
            "generation {building} is already building; promote or abort it first"
        )),
        Refused::ActiveBackfillIncomplete { active, remaining } => {
            GenerationError::Refused(format!(
                "active generation {active} still has {remaining} communities left to backfill; \
                 wait for backfill to complete before starting a blue/green rebuild"
            ))
        }
        Refused::UnsupportedActiveVersion {
            active,
            active_version,
        } => GenerationError::Refused(format!(
            "active generation {active} has mapping version {active_version}, \
             and this build supports {}; run the `buzz-admin` of a release that supports \
             it, or rebuild it with `buzz-admin search-index replace`",
            supported_versions_text()
        )),
        other => GenerationError::Refused(format!("cannot start build: {other:?}")),
    })
}

/// Abort a `building` generation: first transition it from `building` to
/// `retiring` in a serialized Postgres transaction (fencing it against a
/// concurrent [`promote`] and restoring `search_backfill` rows to `active` as
/// complete so `active` is not re-backfilled), then delete its OpenSearch
/// index, verify it is gone, and mark it `retired`. Returns the `active`
/// generation number.
pub async fn abort(db: &Db, index: &SearchIndex, generation: i64) -> Result<i64, GenerationError> {
    let Some(recorded) = db.search_index_store().get(generation).await? else {
        return Err(GenerationError::Refused(format!(
            "no generation {generation} is recorded"
        )));
    };
    if recorded.state != IndexState::Building {
        return Err(GenerationError::Refused(format!(
            "generation {generation} is {:?}; only a building generation can be aborted",
            recorded.state
        )));
    }
    index.check_prefix(&recorded.index_name)?;
    // Fence `generation` (`building -> retiring`) under the registry table lock
    // BEFORE deleting anything in OpenSearch: if a concurrent `promote` won,
    // `abort_building` refuses and the newly active index is untouched. While
    // `retiring`, community deletion still includes it in `live()` and the
    // indexer stops targeting it.
    let active = match db.search_index_store().abort_building(generation).await? {
        Ok(active) => active,
        Err(refused) => {
            return Err(GenerationError::Refused(format!(
                "generation {generation} changed while it was aborted: {refused:?}"
            )));
        }
    };
    let building = index.at(&recorded);
    building.delete().await.map_err(|err| {
        GenerationError::Search(SearchError::Engine(format!(
            "generation {generation} is now retiring (no longer building), but deleting index {} \
             failed ({err}); run `buzz-admin search-index retire --generation {generation}` to \
             finish cleanup",
            recorded.index_name
        )))
    })?;
    if building.index_exists().await? {
        return Err(GenerationError::Refused(format!(
            "generation {generation} is now retiring, but index {} still answers after its delete; \
             run `buzz-admin search-index retire --generation {generation}` to finish cleanup",
            recorded.index_name
        )));
    }
    match db.search_index_store().mark_retired(generation).await? {
        Ok(()) => Ok(active),
        Err(refused) => Err(GenerationError::Refused(format!(
            "generation {generation} changed while it was retired after abort: {refused:?}"
        ))),
    }
}

/// Guard overrides and thresholds for [`promote`].
#[derive(Debug, Clone, Copy)]
pub struct PromoteOptions {
    /// Skip checking `backfill_remaining == 0`.
    pub skip_backfill_check: bool,
    /// Skip checking that no unparked `building`-tagged outbox rows remain and
    /// that `NULL`-generation lag is within `max_lag`.
    pub skip_outbox_check: bool,
    /// Skip checking that no parked `building`-tagged outbox rows remain.
    pub skip_parked_check: bool,
    /// Skip the one-sided OpenSearch document-count parity check.
    pub skip_parity_check: bool,
    /// Maximum age of the oldest unparked `NULL`-generation outbox row.
    pub max_lag: Duration,
}

impl Default for PromoteOptions {
    fn default() -> Self {
        Self {
            skip_backfill_check: false,
            skip_outbox_check: false,
            skip_parked_check: false,
            skip_parity_check: false,
            max_lag: DEFAULT_PROMOTE_MAX_LAG,
        }
    }
}

/// Document counts observed by [`promote`]'s parity check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParityCounts {
    /// Document count in the previously `active` index.
    pub active_docs: u64,
    /// Document count in the `building` index being promoted.
    pub building_docs: u64,
}

/// What [`promote`] switched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteReport {
    /// The previously `active` generation, now `retiring`.
    pub demoted: i64,
    /// The newly `active` generation.
    pub active: IndexGeneration,
    /// Document counts checked by the parity guard, or `None` if skipped.
    pub parity: Option<ParityCounts>,
}

/// One-sided document-count parity check: returns `Ok(())` when `building_docs`
/// is at least `active_docs` or within the allowed deficit (`max(ceil(active *
/// ratio), min_tolerance)`), and `Err(allowed)` when the deficit exceeds it.
/// An empty `building` index when `active_docs > 0` always fails.
pub(crate) fn check_parity(
    active_docs: u64,
    building_docs: u64,
    max_deficit_ratio: f64,
    min_tolerance: u64,
) -> Result<(), u64> {
    if building_docs >= active_docs {
        return Ok(());
    }
    if building_docs == 0 {
        return Err(0);
    }
    let deficit = active_docs - building_docs;
    let ratio_margin = (active_docs as f64 * max_deficit_ratio).ceil() as u64;
    let allowed = ratio_margin.max(min_tolerance);
    if deficit > allowed {
        Err(allowed)
    } else {
        Ok(())
    }
}

/// Promote a `building` generation to `active` (demoting the current `active`
/// generation to `retiring` and recording `promoted_at`) in one Postgres
/// transaction, after verifying every enabled guard.
pub async fn promote(
    db: &Db,
    index: &SearchIndex,
    building: i64,
    options: PromoteOptions,
) -> Result<PromoteReport, GenerationError> {
    let store = db.search_index_store();
    let Some(recorded) = store.get(building).await? else {
        return Err(GenerationError::Refused(format!(
            "no generation {building} is recorded"
        )));
    };
    if recorded.state != IndexState::Building {
        return Err(GenerationError::Refused(format!(
            "generation {building} is {:?}; only a building generation can be promoted",
            recorded.state
        )));
    }
    let Some(active) = store.active().await? else {
        return Err(GenerationError::Refused(
            "no active generation is recorded; cannot promote".into(),
        ));
    };
    index.check_prefix(&recorded.index_name)?;
    if !supports_mapping_version(recorded.mapping_version) {
        return Err(GenerationError::Refused(format!(
            "building generation {building} has mapping version {}, this build writes {}",
            recorded.mapping_version,
            supported_versions_text()
        )));
    }

    // Guard 1: index created and backfill complete.
    if recorded.created_age.is_none() {
        return Err(GenerationError::Refused(format!(
            "building generation {building} has not been created yet; \
             wait for the indexer lease holder to create and backfill it"
        )));
    }
    let outbox_store = db.search_outbox_store();
    if !options.skip_backfill_check {
        let remaining = outbox_store.backfill_remaining(building).await?;
        if remaining > 0 {
            return Err(GenerationError::Refused(format!(
                "building generation {building} still has {remaining} communities left to backfill; \
                 wait for backfill to finish or pass --skip-backfill-check"
            )));
        }
    }

    // Guards 2 & 3: outbox drained, live lag bounded, no parked rows for building.
    if !options.skip_outbox_check || !options.skip_parked_check {
        let status = outbox_store.promote_readiness(building).await?;
        if !options.skip_outbox_check {
            if status.building_queued > 0 {
                return Err(GenerationError::Refused(format!(
                    "building generation {building} still has {} unparked outbox rows; \
                     wait for them to drain or pass --skip-outbox-check",
                    status.building_queued
                )));
            }
            if let Some(lag) = status.oldest_null_lag {
                if lag > options.max_lag {
                    return Err(GenerationError::Refused(format!(
                        "live outbox lag is {}s (limit {}s); \
                         wait for the outbox to catch up or pass --skip-outbox-check",
                        lag.as_secs(),
                        options.max_lag.as_secs()
                    )));
                }
            }
        }
        if !options.skip_parked_check && status.building_parked > 0 {
            return Err(GenerationError::Refused(format!(
                "building generation {building} has {} parked outbox rows; \
                 investigate and clear them or pass --skip-parked-check",
                status.building_parked
            )));
        }
    }

    // Guard 4: one-sided document-count parity with tolerance.
    let parity = if options.skip_parity_check {
        None
    } else {
        index.check_prefix(&active.index_name)?;
        let active_index = index.at(&active);
        let building_index = index.at(&recorded);
        if !index.is_serverless() {
            active_index.refresh().await?;
            building_index.refresh().await?;
        }
        let active_docs = active_index.count_documents().await?;
        let building_docs = building_index.count_documents().await?;
        if let Err(allowed) = check_parity(
            active_docs,
            building_docs,
            DEFAULT_PARITY_MAX_DEFICIT_RATIO,
            DEFAULT_PARITY_MIN_TOLERANCE,
        ) {
            let reason = if building_docs == 0 && active_docs > 0 {
                format!(
                    "building generation {building} is empty while active generation {} has \
                     {active_docs} documents; pass --skip-parity-check to override",
                    active.generation
                )
            } else {
                let deficit = active_docs.saturating_sub(building_docs);
                format!(
                    "building generation {building} has {building_docs} documents vs active \
                     generation {}'s {active_docs} (deficit {deficit}, allowed at most {allowed}); \
                     pass --skip-parity-check to override",
                    active.generation
                )
            };
            return Err(GenerationError::Refused(reason));
        }
        Some(ParityCounts {
            active_docs,
            building_docs,
        })
    };

    match store.promote(building).await? {
        Ok((demoted, promoted)) => Ok(PromoteReport {
            demoted,
            active: promoted,
            parity,
        }),
        Err(refused) => Err(GenerationError::Refused(format!(
            "generation {building} changed while it was promoted: {refused:?}"
        ))),
    }
}

/// Record a new generation at this build's mapping version, under new
/// names, as the active one in place of `active`, which becomes `retiring`.
/// The indexer lease holder then creates the new index and backfills every
/// community into it. Refuses unless `active` is the active generation and no
/// `building` generation exists, so running the command twice replaces once.
pub async fn replace(
    db: &Db,
    index: &SearchIndex,
    active: i64,
) -> Result<IndexGeneration, GenerationError> {
    let replaced = db
        .search_index_store()
        .replace(
            active,
            &|number| index.generation_names(number),
            MAPPING_VERSION as i32,
        )
        .await?;
    replaced.map_err(|refused| match refused {
        Refused::AlreadyBuilding { building } => GenerationError::Refused(format!(
            "generation {building} is currently building; abort it before replacing the active generation"
        )),
        Refused::NotActive {
            active: Some(current),
        } => GenerationError::Refused(format!(
            "generation {active} is not active (generation {current} is); nothing changed"
        )),
        _ => GenerationError::Refused(format!(
            "generation {active} is not active (none is recorded); nothing changed"
        )),
    })
}

/// Options for [`retire_with`].
#[derive(Debug, Clone, Copy)]
pub struct RetireOptions {
    /// Skip waiting for [`Self::drain_window`] after `promote`.
    pub skip_drain_window: bool,
    /// How long after `promote` (on the Postgres clock) `retire` refuses to
    /// delete the demoted index.
    pub drain_window: Duration,
}

impl Default for RetireOptions {
    fn default() -> Self {
        Self {
            skip_drain_window: false,
            drain_window: RETIRE_DRAIN_WINDOW,
        }
    }
}

/// What [`retire`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retired {
    /// The index is gone and the generation is now marked retired.
    Now,
    /// The generation was already retired.
    Already,
}

/// Delete `retiring` generation `generation`'s index, and mark it retired
/// once the cluster answers that the index is gone. Refuses the active
/// generation, any generation not replaced/demoted first, or a promoted-out
/// generation whose [`RETIRE_DRAIN_WINDOW`] has not yet elapsed.
pub async fn retire(
    db: &Db,
    index: &SearchIndex,
    generation: i64,
) -> Result<Retired, GenerationError> {
    retire_with(db, index, generation, RetireOptions::default()).await
}

/// [`retire`] with explicit [`RetireOptions`].
pub async fn retire_with(
    db: &Db,
    index: &SearchIndex,
    generation: i64,
    options: RetireOptions,
) -> Result<Retired, GenerationError> {
    let store = db.search_index_store();
    let Some(recorded) = store.get(generation).await? else {
        return Err(GenerationError::Refused(format!(
            "no generation {generation} is recorded"
        )));
    };
    match recorded.state {
        IndexState::Retired => return Ok(Retired::Already),
        IndexState::Retiring => {}
        state => {
            return Err(GenerationError::Refused(format!(
                "generation {generation} is {state:?}; only a replaced (retiring) generation \
                 can be retired"
            )))
        }
    }
    if !options.skip_drain_window {
        if let Some(elapsed) = store.retiring_promoted_age(generation).await? {
            if elapsed < options.drain_window {
                let remaining = options.drain_window.saturating_sub(elapsed);
                return Err(GenerationError::Refused(format!(
                    "generation {generation} was demoted {}s ago; wait {}s more for the {}s \
                     drain window to elapse, or pass --skip-drain-window",
                    elapsed.as_secs(),
                    remaining.as_secs().max(1),
                    options.drain_window.as_secs()
                )));
            }
        }
    }
    index.check_prefix(&recorded.index_name)?;
    let old = index.at(&recorded);
    old.delete().await?;
    // The index itself, not its write alias: an alias moved to another
    // index must not keep a deleted generation from being retired.
    if old.index_exists().await? {
        return Err(GenerationError::Refused(format!(
            "index {} still answers after its delete; run the command again",
            recorded.index_name
        )));
    }
    match store.mark_retired(generation).await? {
        Ok(()) => Ok(Retired::Now),
        Err(refused) => Err(GenerationError::Refused(format!(
            "generation {generation} changed while it was retired: {refused:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_drain_window_matches_cache_plus_timeout_plus_buffer() {
        assert_eq!(RETIRE_DRAIN_WINDOW, Duration::from_secs(65));
    }

    #[test]
    fn parity_allows_equal_or_larger_building() {
        assert_eq!(check_parity(0, 0, 0.01, 10), Ok(()));
        assert_eq!(check_parity(100, 100, 0.01, 10), Ok(()));
        assert_eq!(check_parity(100, 150, 0.01, 10), Ok(()));
        assert_eq!(check_parity(0, 5, 0.01, 10), Ok(()));
    }

    #[test]
    fn parity_allows_small_deficit_within_floor_or_ratio() {
        // Within absolute floor (10) on a small index.
        assert_eq!(check_parity(50, 42, 0.01, 10), Ok(()));
        assert_eq!(check_parity(50, 40, 0.01, 10), Ok(()));
        // Exceeds floor (10) on a small index.
        assert_eq!(check_parity(50, 39, 0.01, 10), Err(10));
        // Within 1% ratio on a large index (10,000 -> 100 allowed).
        assert_eq!(check_parity(10_000, 9_900, 0.01, 10), Ok(()));
        // Exceeds 1% ratio on a large index.
        assert_eq!(check_parity(10_000, 9_899, 0.01, 10), Err(100));
    }

    #[test]
    fn parity_rejects_empty_building_when_active_has_docs() {
        assert_eq!(check_parity(5, 0, 0.01, 10), Err(0));
        assert_eq!(check_parity(1, 0, 0.01, 10), Err(0));
    }
}
