//! Which physical index a search reads.
//!
//! A relay searches the index of the active generation recorded in
//! Postgres ([`buzz_db::search_index`]), by name, never through an alias that
//! may once have meant another index. The answer is cached for
//! [`CACHE_AGE`] from when its read checked out a connection, and concurrent
//! searches that find it stale share one read. A search waits at most
//! [`READ_TIMEOUT`] in all: for a read in flight, and then for its own read
//! if that one failed. A failed read fails the search rather than guessing an
//! index.

use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_db::search_index;
use sqlx::PgPool;
use tokio::sync::Mutex;

use crate::opensearch::{SearchIndex, MAPPING_VERSION};
use crate::SearchError;

/// How long a relay keeps searching the generation it last read after
/// another becomes active. Deleting a replaced index must wait at least
/// this long, plus the longest search, after the switch.
pub const CACHE_AGE: Duration = Duration::from_secs(5);

/// How long a search may wait for the active generation, counting the wait
/// for a read another search started.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Where searches find their index.
#[derive(Debug, Clone)]
pub(crate) enum IndexTarget {
    /// Always this index (tests and tools).
    Fixed(Box<SearchIndex>),
    /// The active generation recorded in Postgres.
    Recorded(Arc<Recorded>),
}

/// The recorded active generation, cached.
#[derive(Debug)]
pub(crate) struct Recorded {
    /// The configured client; with no generation recorded yet, its index
    /// (the one from before generations) is searched.
    base: SearchIndex,
    pool: PgPool,
    cached: Mutex<Option<(Instant, SearchIndex)>>,
}

impl IndexTarget {
    /// Read the active generation from `pool`, which must be the primary:
    /// a replica's lag would outlast the cache age deletion waits for.
    pub(crate) fn recorded(base: SearchIndex, pool: PgPool) -> Self {
        Self::Recorded(Arc::new(Recorded {
            base,
            pool,
            cached: Mutex::new(None),
        }))
    }

    /// The configured client, whatever generation is active.
    pub(crate) fn base(&self) -> &SearchIndex {
        match self {
            Self::Fixed(index) => index,
            Self::Recorded(recorded) => &recorded.base,
        }
    }

    /// The index to search now.
    pub(crate) async fn resolve(&self) -> Result<SearchIndex, SearchError> {
        match self {
            Self::Fixed(index) => Ok((**index).clone()),
            Self::Recorded(recorded) => recorded.resolve().await,
        }
    }
}

impl Recorded {
    async fn resolve(&self) -> Result<SearchIndex, SearchError> {
        tokio::time::timeout(READ_TIMEOUT, self.resolve_unbounded())
            .await
            .map_err(|_| SearchError::Engine("search index registry read timed out".into()))?
    }

    async fn resolve_unbounded(&self) -> Result<SearchIndex, SearchError> {
        // Holding the lock across the read makes concurrent searches that
        // find the cache stale wait for one read instead of each reading. A
        // waiter whose leader failed finds the cache stale and reads itself.
        let mut cached = self.cached.lock().await;
        if let Some((read_at, index)) = cached.as_ref() {
            if read_at.elapsed() < CACHE_AGE {
                return Ok(index.clone());
            }
        }
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|err| SearchError::Engine(format!("search index registry: {err}")))?;
        // The answer can be no older than this: stamping after the read
        // would let a slow read stretch the cache age deletion waits out.
        let read_at = Instant::now();
        let read = search_index::active(&mut *conn)
            .await
            .map_err(|err| SearchError::Engine(format!("search index registry: {err}")))?;
        let index = match read {
            None => self.base.clone(),
            Some(generation) => {
                self.base.check_prefix(&generation.index_name)?;
                if u32::try_from(generation.mapping_version) != Ok(MAPPING_VERSION) {
                    return Err(SearchError::Engine(format!(
                        "search index {} has mapping version {}, this relay reads {MAPPING_VERSION}",
                        generation.index_name, generation.mapping_version
                    )));
                }
                self.base.at(&generation)
            }
        };
        *cached = Some((read_at, index.clone()));
        Ok(index)
    }
}
