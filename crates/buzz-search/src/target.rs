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
//!
//! A relay checks the active generation once at startup too
//! ([`check_active_mapping_at_startup`]): one that cannot read or write it
//! refuses to start, which halts a rolling update on its first new pod.

use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_db::search_index::{IndexGeneration, SearchIndexStore};
use tokio::sync::Mutex;

use crate::opensearch::{supported_versions_text, supports_mapping_version, SearchIndex};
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
    store: SearchIndexStore,
    cached: Mutex<Option<(Instant, SearchIndex)>>,
}

impl IndexTarget {
    /// Read the active generation from `store`, which reads the primary: a
    /// replica's lag would outlast the cache age deletion waits for.
    pub(crate) fn recorded(base: SearchIndex, store: SearchIndexStore) -> Self {
        Self::Recorded(Arc::new(Recorded {
            base,
            store,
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
        // The answer is dated from when its read checked out a connection:
        // stamping after the read would let a slow read stretch the cache age
        // deletion waits out.
        let (read_at, read) = self
            .store
            .active_checked_out()
            .await
            .map_err(|err| SearchError::Engine(format!("search index registry: {err}")))?;
        let index = match read {
            None => self.base.clone(),
            Some(generation) => {
                self.base.check_prefix(&generation.index_name)?;
                if !supports_mapping_version(generation.mapping_version) {
                    return Err(SearchError::Engine(format!(
                        "search index {} has mapping version {}, this relay reads {}",
                        generation.index_name,
                        generation.mapping_version,
                        supported_versions_text()
                    )));
                }
                self.base.at(&generation)
            }
        };
        *cached = Some((read_at, index.clone()));
        Ok(index)
    }
}

/// How long a starting relay waits to read the active generation.
const STARTUP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a relay must not start with OpenSearch configured.
#[derive(Debug, thiserror::Error)]
pub enum StartupCheckError {
    /// Reading the active generation from Postgres failed.
    #[error("search index registry: {0}")]
    Read(#[from] buzz_db::DbError),
    /// Reading the active generation took longer than the startup bound.
    #[error("search index registry read timed out after {}s", STARTUP_READ_TIMEOUT.as_secs())]
    ReadTimedOut,
    /// The active generation has a mapping version this build does not
    /// support; the text names the index and the way out.
    #[error("{0}")]
    UnsupportedActive(String),
}

/// Refuse to start a relay that cannot search or index the active
/// generation, read from `store` (the primary).
///
/// Passes when no generation is recorded yet, and looks only at `active`:
/// a relay never searches a `building`, `retiring` or `retired` generation,
/// and skips a `building` one it cannot write. With `allow_unsupported`
/// (`BUZZ_OPENSEARCH_ALLOW_UNSUPPORTED_ACTIVE_MAPPING`) an unsupported active
/// version is logged as a warning and the relay starts anyway, so an
/// emergency rollback is not blocked.
pub async fn check_active_mapping_at_startup(
    store: &SearchIndexStore,
    allow_unsupported: bool,
) -> Result<(), StartupCheckError> {
    let active = tokio::time::timeout(STARTUP_READ_TIMEOUT, store.active())
        .await
        .map_err(|_| StartupCheckError::ReadTimedOut)??;
    if let Some(warning) = startup_verdict(active.as_ref(), allow_unsupported)? {
        tracing::warn!("{warning}");
    }
    Ok(())
}

/// Whether a relay may start with `active` as the active generation: `Ok`
/// with a warning to log when it starts only because of `allow_unsupported`.
fn startup_verdict(
    active: Option<&IndexGeneration>,
    allow_unsupported: bool,
) -> Result<Option<String>, StartupCheckError> {
    let Some(active) = active else {
        return Ok(None);
    };
    if supports_mapping_version(active.mapping_version) {
        return Ok(None);
    }
    let problem = format!(
        "active search index {} (generation {}) has mapping version {}, which this relay \
         does not support (it supports {})",
        active.index_name,
        active.generation,
        active.mapping_version,
        supported_versions_text()
    );
    if allow_unsupported {
        return Ok(Some(format!(
            "{problem}. Starting anyway because \
             BUZZ_OPENSEARCH_ALLOW_UNSUPPORTED_ACTIVE_MAPPING is set: searches through \
             OpenSearch and indexing fail until the index is replaced"
        )));
    }
    Err(StartupCheckError::UnsupportedActive(format!(
        "{problem}, so it refuses to start. Deploy the previous release and finish \
         `buzz-admin search-index promote` and `retire` of a generation at a supported \
         version before deploying this one, or replace the index in place: set \
         `buzz.relay.search.backend` to 0 and run \
         `buzz-admin search-index replace --active {}`. To start anyway, set \
         BUZZ_OPENSEARCH_ALLOW_UNSUPPORTED_ACTIVE_MAPPING=true",
        active.generation
    )))
}

#[cfg(test)]
mod tests {
    use buzz_db::search_index::IndexState;

    use super::*;
    use crate::opensearch::MAPPING_VERSION;

    fn active_at(mapping_version: i32) -> IndexGeneration {
        IndexGeneration {
            generation: 7,
            index_name: format!("buzz-messages-v{mapping_version}-g7-abc"),
            write_alias: format!("buzz-messages-v{mapping_version}-g7-abc-write"),
            mapping_version,
            state: IndexState::Active,
            created_age: None,
            promoted_age: None,
        }
    }

    /// A relay starts unless the active generation's version is unsupported
    /// and the override is off; the override starts it with a warning.
    #[test]
    fn startup_refuses_only_an_unsupported_active_version_without_the_override() {
        let supported = active_at(MAPPING_VERSION as i32);
        let unsupported = active_at(MAPPING_VERSION as i32 + 1);
        for allow in [false, true] {
            assert!(matches!(startup_verdict(None, allow), Ok(None)), "{allow}");
            assert!(
                matches!(startup_verdict(Some(&supported), allow), Ok(None)),
                "{allow}"
            );
        }

        let refused = startup_verdict(Some(&unsupported), false).expect_err("refused");
        let StartupCheckError::UnsupportedActive(message) = &refused else {
            panic!("{refused}");
        };
        for named in [
            unsupported.index_name.as_str(),
            &format!("mapping version {}", unsupported.mapping_version),
            &supported_versions_text(),
            "replace --active 7",
            "BUZZ_OPENSEARCH_ALLOW_UNSUPPORTED_ACTIVE_MAPPING=true",
        ] {
            assert!(message.contains(named), "{named}: {message}");
        }

        let warning = startup_verdict(Some(&unsupported), true)
            .expect("the override starts the relay")
            .expect("and warns");
        assert!(warning.contains(&unsupported.index_name), "{warning}");
        assert!(warning.contains("indexing fail"), "{warning}");
    }
}
