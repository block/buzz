//! Operator changes of the search index generation (see
//! `buzz_db::search_index`): `buzz-admin search-index replace` and
//! `retire`. A core developer runs them by hand, rarely, following
//! `docs/opensearch-search-deployment.md`; relays never replace an index on
//! their own.

use buzz_db::search_index::{IndexGeneration, IndexState, Refused};
use buzz_db::{Db, DbError};

use crate::opensearch::{SearchIndex, MAPPING_VERSION};
use crate::SearchError;

/// Why a generation change was not made.
#[derive(Debug, thiserror::Error)]
pub enum GenerationError {
    /// Reading or writing the recorded generations failed.
    #[error("search index generations: {0}")]
    Db(#[from] DbError),
    /// The cluster failed or refused a request.
    #[error("search cluster: {0}")]
    Search(#[from] SearchError),
    /// The recorded state does not allow the change; nothing changed.
    #[error("{0}")]
    Refused(String),
}

/// Record a new generation at this build's mapping version, under new
/// names, as the active one in place of `active`, which becomes `retiring`.
/// The indexer lease holder then creates the new index and backfills every
/// community into it. Refuses unless `active` is the active generation, so
/// running the command twice replaces once.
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
/// generation, or any other not replaced first, before touching the
/// cluster. Until it is retired, community deletion keeps purging it.
pub async fn retire(
    db: &Db,
    index: &SearchIndex,
    generation: i64,
) -> Result<Retired, GenerationError> {
    let Some(recorded) = db.search_index_store().get(generation).await? else {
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
    match db.search_index_store().mark_retired(generation).await? {
        Ok(()) => Ok(Retired::Now),
        Err(refused) => Err(GenerationError::Refused(format!(
            "generation {generation} changed while it was retired: {refused:?}"
        ))),
    }
}
