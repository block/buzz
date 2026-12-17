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
//! ([`check_active_mapping_at_startup`]): a release that dropped its mapping
//! version refuses to start, which halts a rolling update on its first new
//! pod.

use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_db::search_index::{IndexGeneration, SearchIndexStore};
use tokio::sync::Mutex;

use crate::opensearch::{
    supported_versions_text, supports_mapping_version, SearchIndex, SUPPORTED_MAPPING_VERSIONS,
};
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
    /// The active generation has a mapping version older than any this build
    /// supports; the text names the index and the way out.
    #[error("{0}")]
    DroppedActive(String),
}

/// Refuse to start a relay whose release dropped the active generation's
/// mapping version, read from `store` (the primary).
///
/// That is the one case a deploy introduces, and the version is always older
/// than the oldest this build supports. An active version newer than this
/// build supports comes from promoting before every relay is upgraded, or
/// from rolling relays back after a promote: the relay logs a warning and
/// starts, with its searches through OpenSearch and its indexing failing, so
/// a search index never costs the relay its capacity or blocks a rollback.
///
/// Passes when no generation is recorded yet, and looks only at `active`:
/// a relay never searches a `building`, `retiring` or `retired` generation,
/// and skips a `building` one it cannot write.
pub async fn check_active_mapping_at_startup(
    store: &SearchIndexStore,
) -> Result<(), StartupCheckError> {
    let active = tokio::time::timeout(STARTUP_READ_TIMEOUT, store.active())
        .await
        .map_err(|_| StartupCheckError::ReadTimedOut)??;
    if let Some(warning) = startup_verdict(active.as_ref())? {
        tracing::warn!("{warning}");
    }
    Ok(())
}

/// Whether a relay may start with `active` as the active generation: `Ok`
/// with a warning to log when it starts on a version it does not support.
fn startup_verdict(active: Option<&IndexGeneration>) -> Result<Option<String>, StartupCheckError> {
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
    let dropped = SUPPORTED_MAPPING_VERSIONS
        .iter()
        .all(|supported| active.mapping_version < *supported);
    if !dropped {
        return Ok(Some(format!(
            "{problem}. Starting anyway: searches through OpenSearch and indexing fail \
             until this relay runs a release that supports that version or the index is \
             replaced"
        )));
    }
    Err(StartupCheckError::DroppedActive(format!(
        "{problem}, so it refuses to start. Deploy the previous release and finish \
         `buzz-admin search-index promote` and `retire` of a generation at a supported \
         version before deploying this one, or replace the index in place: set \
         `buzz.relay.search.backend` to 0 and run \
         `buzz-admin search-index replace --active {}`",
        active.generation
    )))
}

/// Why a relay startup check on `idx_events_search_tsv` failed.
#[derive(Debug, thiserror::Error)]
pub enum PostgresFtsStartupError {
    /// Querying the catalog for `idx_events_search_tsv` failed.
    #[error("Postgres FTS index status check: {0}")]
    Read(#[from] buzz_db::DbError),
    /// Querying the catalog took longer than the startup bound.
    #[error(
        "Postgres FTS index status check timed out after {}s",
        STARTUP_READ_TIMEOUT.as_secs()
    )]
    ReadTimedOut,
    /// Postgres is the only configured search backend and `idx_events_search_tsv`
    /// is missing or invalid.
    #[error("{0}")]
    MissingIndex(String),
}

/// Outcome of checking `idx_events_search_tsv` against the configured search backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresFtsStartupVerdict {
    /// Startup may proceed quietly (`retired` is true when OpenSearch serves without the FTS index).
    Ok {
        /// Whether `idx_events_search_tsv` is currently retired/absent.
        retired: bool,
    },
    /// OpenSearch is configured, but the initial backend mode reads Postgres FTS
    /// while `idx_events_search_tsv` is missing or invalid.
    Warn(String),
    /// No external search backend is configured and `idx_events_search_tsv` is
    /// missing or invalid; refuse startup so Postgres FTS does not degrade to
    /// unindexed sequential scans.
    Refuse(String),
}

/// Decide whether a relay may start given OpenSearch configuration, the initial
/// backend mode, and the live catalog status of `idx_events_search_tsv`.
pub fn postgres_fts_startup_verdict(
    opensearch_configured: bool,
    startup_mode: crate::BackendSetting,
    status: &buzz_db::partition::PostgresFtsIndexStatus,
) -> PostgresFtsStartupVerdict {
    if status.is_ready() {
        return PostgresFtsStartupVerdict::Ok { retired: false };
    }
    let state = if status.parent_present {
        "present but invalid or missing valid partition leaves"
    } else {
        "absent (retired)"
    };
    if !opensearch_configured {
        return PostgresFtsStartupVerdict::Refuse(format!(
            "Postgres FTS index {} is {state}, and no OpenSearch backend is configured. \
             Restore it with `buzz-admin search-index restore-postgres-fts --apply` \
             or configure BUZZ_OPENSEARCH_URL before starting the relay.",
            buzz_db::partition::EVENTS_FTS_INDEX_NAME
        ));
    }
    match startup_mode {
        crate::BackendSetting::OpenSearch => PostgresFtsStartupVerdict::Ok { retired: true },
        crate::BackendSetting::Postgres | crate::BackendSetting::Shadow => {
            PostgresFtsStartupVerdict::Warn(format!(
                "Postgres FTS index {} is {state} while BUZZ_SEARCH_BACKEND starts in {:?} mode; \
                 Postgres message searches will fall back to sequential scans until \
                 BUZZ_SEARCH_BACKEND=opensearch is active or `buzz-admin search-index \
                 restore-postgres-fts --apply` is run.",
                buzz_db::partition::EVENTS_FTS_INDEX_NAME,
                startup_mode
            ))
        }
    }
}

/// Verify at relay startup that `idx_events_search_tsv` is compatible with the
/// configured search backend.
///
/// - When OpenSearch is not configured (`opensearch_configured == false`), a
///   missing or invalid `idx_events_search_tsv` fails startup cleanly.
/// - When OpenSearch is configured and `startup_mode == OpenSearch`, a retired
///   `idx_events_search_tsv` is expected and starts smoothly.
/// - When OpenSearch is configured and `startup_mode` is `Postgres` or `Shadow`,
///   a retired `idx_events_search_tsv` logs a warning without blocking boot
///   (e.g. while live feature flags finish delivering `opensearch`).
pub async fn check_postgres_fts_at_startup(
    db: &buzz_db::Db,
    opensearch_configured: bool,
    startup_mode: crate::BackendSetting,
) -> Result<(), PostgresFtsStartupError> {
    let status = tokio::time::timeout(STARTUP_READ_TIMEOUT, db.postgres_fts_index_status())
        .await
        .map_err(|_| PostgresFtsStartupError::ReadTimedOut)??;
    match postgres_fts_startup_verdict(opensearch_configured, startup_mode, &status) {
        PostgresFtsStartupVerdict::Ok { retired: true } => {
            tracing::info!(
                index = buzz_db::partition::EVENTS_FTS_INDEX_NAME,
                "Postgres FTS index is retired; OpenSearch serves message search"
            );
            Ok(())
        }
        PostgresFtsStartupVerdict::Ok { retired: false } => Ok(()),
        PostgresFtsStartupVerdict::Warn(warning) => {
            tracing::warn!("{warning}");
            Ok(())
        }
        PostgresFtsStartupVerdict::Refuse(reason) => {
            Err(PostgresFtsStartupError::MissingIndex(reason))
        }
    }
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

    /// A relay refuses to start only on an active version older than every
    /// version it supports; on a newer one it starts with a warning.
    #[test]
    fn startup_refuses_only_an_active_version_older_than_every_supported_one() {
        let oldest = *SUPPORTED_MAPPING_VERSIONS.iter().min().expect("versions");
        assert!(matches!(startup_verdict(None), Ok(None)));
        for version in [oldest, MAPPING_VERSION as i32] {
            assert!(
                matches!(startup_verdict(Some(&active_at(version))), Ok(None)),
                "{version}"
            );
        }

        let dropped = active_at(oldest - 1);
        let refused = startup_verdict(Some(&dropped)).expect_err("refused");
        let StartupCheckError::DroppedActive(message) = &refused else {
            panic!("{refused}");
        };
        for named in [
            dropped.index_name.as_str(),
            &format!("mapping version {}", dropped.mapping_version),
            &supported_versions_text(),
            "replace --active 7",
        ] {
            assert!(message.contains(named), "{named}: {message}");
        }

        let newer = active_at(MAPPING_VERSION as i32 + 1);
        let warning = startup_verdict(Some(&newer))
            .expect("a newer active version starts the relay")
            .expect("and warns");
        assert!(warning.contains(&newer.index_name), "{warning}");
        assert!(warning.contains("indexing fail"), "{warning}");
    }

    #[test]
    fn postgres_fts_startup_verdict_enforces_index_only_when_postgres_is_primary() {
        use buzz_db::partition::PostgresFtsIndexStatus;

        let ready = PostgresFtsIndexStatus {
            schema_name: "public".into(),
            parent_present: true,
            parent_valid: true,
            parent_kind: Some("partitioned".into()),
            leaf_count: 1,
            total_size_bytes: 16384,
            leaves: Vec::new(),
        };
        let retired = PostgresFtsIndexStatus {
            parent_present: false,
            parent_valid: false,
            parent_kind: None,
            leaf_count: 0,
            total_size_bytes: 0,
            ..ready.clone()
        };

        // Ready index is always Ok.
        assert_eq!(
            postgres_fts_startup_verdict(false, crate::BackendSetting::Postgres, &ready),
            PostgresFtsStartupVerdict::Ok { retired: false }
        );
        assert_eq!(
            postgres_fts_startup_verdict(true, crate::BackendSetting::OpenSearch, &ready),
            PostgresFtsStartupVerdict::Ok { retired: false }
        );

        // Retired index with OpenSearch active is Ok.
        assert_eq!(
            postgres_fts_startup_verdict(true, crate::BackendSetting::OpenSearch, &retired),
            PostgresFtsStartupVerdict::Ok { retired: true }
        );

        // Retired index with OpenSearch configured but initial mode Postgres/Shadow warns.
        for mode in [
            crate::BackendSetting::Postgres,
            crate::BackendSetting::Shadow,
        ] {
            match postgres_fts_startup_verdict(true, mode, &retired) {
                PostgresFtsStartupVerdict::Warn(msg) => {
                    assert!(msg.contains("restore-postgres-fts"), "{msg}");
                }
                other => panic!("expected Warn for {mode:?}, got {other:?}"),
            }
        }

        // Retired index without OpenSearch refuses startup clearly.
        match postgres_fts_startup_verdict(false, crate::BackendSetting::Postgres, &retired) {
            PostgresFtsStartupVerdict::Refuse(msg) => {
                assert!(msg.contains("restore-postgres-fts"), "{msg}");
                assert!(msg.contains("BUZZ_OPENSEARCH_URL"), "{msg}");
            }
            other => panic!("expected Refuse without OpenSearch, got {other:?}"),
        }
    }
}
