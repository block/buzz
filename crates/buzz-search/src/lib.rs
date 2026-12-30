#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Buzz search — community-scoped message search over Buzz events.
//!
//! [`SearchService`] answers from one of two backends: Postgres full-text
//! search, described below, or the [`opensearch`] index, which
//! [`indexer::Indexer`] keeps in sync from the `search_outbox` queue. With
//! OpenSearch configured, the `buzz.relay.search.backend` flag picks for the whole relay
//! between them, or runs OpenSearch as a shadow of Postgres ([`backend`]).
//!
//! ## Postgres full-text search
//!
//! The index lives in the `events` table: `search_tsv TSVECTOR GENERATED
//! ALWAYS AS (to_tsvector('simple', content)) STORED`, with `GIN
//! (search_tsv)` as the access path. Because the column is `GENERATED ALWAYS`,
//! every row write *is* the index update — there is no separate indexer, no
//! mpsc queue, no reindex job, no consistency window to reason about. A
//! client cannot forge the tsvector out of sync with the content it signed.
//!
//! This crate is the **query** side. Its SQL lives in [`buzz_db::search`],
//! which owns the search pool; this crate chooses the backend. Indexing is
//! the SQL row insert — owned by `buzz-db`. The relay refetches canonical events through `buzz-db`'s
//! scoped fetcher and runs access checks per hit; search is never the access
//! boundary (conformance row 50).
//!
//! ## Multi-tenant fence
//!
//! Every [`SearchQuery`] carries a [`CommunityId`]. There is no construction
//! path through this crate that omits it, and every SQL execution binds
//! `community_id = $ctx` as the first predicate; every OpenSearch query
//! filters on the community first. A query bound to community
//! A cannot return events stored under community B, by construction.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

mod aws_credentials;
/// Choosing the relay's search backend, and shadow comparisons.
pub mod backend;
/// Search error types.
pub mod error;
/// Measuring search quality on both engines with known-answer searches.
pub mod eval;
/// Operator changes of the search index generation.
pub mod generations;
/// The OpenSearch indexer worker.
pub mod indexer;
/// The OpenSearch message index.
pub mod opensearch;
/// Gauges over the indexer's queue.
pub mod outbox_metrics;
/// Which physical index searches read.
pub mod target;

pub use backend::{validate_search_has_filter, BackendGetter, BackendSetting};
pub use buzz_core::CommunityId;
/// Cancelling abandoned Postgres searches; see [`buzz_db::search::cancel`].
#[doc(hidden)]
pub use buzz_db::search::cancel;
pub use buzz_db::search::{
    AuthorFilter, AuthorKind, ChannelScope, ScoreParts, ScoredHit, ScoredResult, SearchHas,
    SearchHit, SearchMode, SearchQuery, SearchResult, SearchSort, PROFILE_NAMES_PER_PAGE_MAX,
};
pub use error::SearchError;

use buzz_db::SearchStore;

/// The single entry point for community-scoped message search: a
/// [`SearchQuery`] in, a [`SearchResult`] of hit keys out.
///
/// Which engine answers [`SearchService::search`] is internal to this type,
/// so callers and their tests don't depend on it: Postgres, unless the
/// service has an OpenSearch index, in which case [`backend`] chooses per
/// search. Profile name search always runs on Postgres.
#[derive(Debug, Clone)]
pub struct SearchService {
    store: SearchStore,
    opensearch: Option<backend::OpenSearchBackend>,
}

impl SearchService {
    /// Build a search service over the Postgres search store, searching with
    /// Postgres full-text search only.
    pub fn new(store: SearchStore) -> Self {
        Self {
            store,
            opensearch: None,
        }
    }

    /// Build a search service that answers word-mode message searches from
    /// the OpenSearch `index`, whatever any flag says. For tests and tools.
    pub fn with_opensearch(store: SearchStore, index: opensearch::SearchIndex) -> Self {
        Self::with_selection(
            store,
            index,
            backend::Selection::Fixed(BackendSetting::OpenSearch),
        )
    }

    /// Build a search service that chooses Postgres, shadow or OpenSearch
    /// for the whole relay from `get`, read on every search, which also gives
    /// the shadow sample percent; see [`backend`]. Exports the counter of
    /// searches that name their engine at zero.
    pub fn with_opensearch_switch(
        store: SearchStore,
        index: opensearch::SearchIndex,
        get: BackendGetter,
    ) -> Self {
        backend::export_named_zeros();
        Self::with_selection(store, index, backend::Selection::Live(get))
    }

    fn with_selection(
        store: SearchStore,
        index: opensearch::SearchIndex,
        selection: backend::Selection,
    ) -> Self {
        Self {
            store,
            opensearch: Some(backend::OpenSearchBackend::new(index, selection)),
        }
    }

    /// Give shadow OpenSearch searches `deadline` instead of
    /// [`backend::SHADOW_DEADLINE`]. No effect without OpenSearch.
    pub fn with_shadow_deadline(mut self, deadline: std::time::Duration) -> Self {
        if let Some(opensearch) = &mut self.opensearch {
            opensearch.set_shadow_deadline(deadline);
        }
        self
    }

    /// Search the index of the active generation recorded in Postgres
    /// ([`buzz_db::search_index`]) rather than the configured one, reading
    /// the registry from the primary through `registry`. No effect without
    /// OpenSearch.
    pub fn with_index_registry(
        mut self,
        registry: buzz_db::search_index::SearchIndexStore,
    ) -> Self {
        if let Some(opensearch) = &mut self.opensearch {
            opensearch.use_index_registry(registry);
        }
        self
    }

    /// Verify that this relay can currently answer `search_has` queries:
    /// OpenSearch is the active serving backend and the active index
    /// generation supports the `has` field (mapping version 6+).
    ///
    /// Returns [`SearchError::Unsupported`] when Postgres/shadow or an older
    /// mapping is serving, and propagates a failed read of the index registry
    /// as it is, so callers can answer an unsupported query apart from a
    /// failed read.
    pub async fn ensure_search_has_supported(&self) -> Result<(), SearchError> {
        let Some(opensearch) = &self.opensearch else {
            return Err(SearchError::Unsupported(backend::HAS_REQUIRES_OPENSEARCH));
        };
        if !opensearch.is_opensearch_serving() {
            return Err(SearchError::Unsupported(backend::HAS_REQUIRES_OPENSEARCH));
        }
        let index = opensearch.target().resolve().await?;
        if !index.supports_has() {
            return Err(SearchError::Unsupported(
                opensearch::HAS_REQUIRES_NEWER_MAPPING,
            ));
        }
        Ok(())
    }

    /// Whether this relay can currently answer `search_has` queries (for
    /// conservative NIP-11 advertisement; transient registry errors yield
    /// `false`).
    pub async fn supports_search_has(&self) -> bool {
        self.ensure_search_has_supported().await.is_ok()
    }

    /// Execute a community-scoped message search.
    pub async fn search(&self, query: &SearchQuery) -> Result<SearchResult, SearchError> {
        self.search_inner(query, None).await
    }

    /// Apply current repository visibility before Postgres ranks or pages
    /// results. OpenSearch keeps its existing set of indexed kinds.
    pub async fn search_with_git_reader(
        &self,
        query: &SearchQuery,
        reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        self.search_inner(query, reader).await
    }

    /// Search on the named `engine`, whatever the relay's setting says: for
    /// comparing the two engines. Fails with [`SearchError::Unsupported`] when
    /// that engine can't serve the search; it never answers from the other
    /// one. It starts no shadow search and is counted apart, so comparisons
    /// don't show up as serving traffic.
    pub async fn search_on(
        &self,
        engine: backend::Engine,
        query: &SearchQuery,
        reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        let result = match self.named_index(engine, query).await {
            Ok(Some(index)) => index.search(query, opensearch::SEARCH_TIMEOUT).await,
            Ok(None) => self.search_postgres(query, reader).await,
            Err(error) => Err(error),
        };
        backend::count_named(engine, query, result.as_ref());
        result
    }

    /// Fail as [`SearchService::search_on`] would if `engine` can't serve
    /// `query`, without searching. Only a failure is counted: the caller
    /// searches next.
    pub async fn ensure_engine_serves(
        &self,
        engine: backend::Engine,
        query: &SearchQuery,
    ) -> Result<(), SearchError> {
        let served = self.named_index(engine, query).await;
        if let Err(error) = &served {
            backend::count_named(engine, query, Err(error));
        }
        served.map(drop)
    }

    /// Whether this service has an OpenSearch index, serving or not.
    pub fn has_opensearch(&self) -> bool {
        self.opensearch.is_some()
    }

    /// Hydrate event hits on their serving path, with a fresh Git visibility
    /// check on the dedicated primary search pool when applicable.
    pub async fn hydrate_hits(
        &self,
        db: &buzz_db::Db,
        scope: buzz_db::Scope,
        path: &'static str,
        hits: &[([u8; 32], i64)],
        reader: Option<buzz_db::git_visibility::Reader>,
        search_result: &SearchResult,
    ) -> buzz_db::Result<Vec<buzz_core::StoredEvent>> {
        if search_result.includes_git_metadata() {
            if let Some(reader) = reader {
                return self.store.hydrate_git_visible(scope, hits, reader).await;
            }
        }
        let mut events = db
            .get_events_by_ids_at_routed(scope.clone(), path, hits)
            .await?;
        // Hit metadata is an optimization hint. Only the canonical event can
        // establish that this page has no Git results to authorize.
        let is_git_metadata = |event: &buzz_core::StoredEvent| {
            buzz_db::git_visibility::KINDS.contains(&i32::from(event.event.kind.as_u16()))
        };
        if events.iter().any(is_git_metadata) {
            if let Some(reader) = reader {
                return self.store.hydrate_git_visible(scope, hits, reader).await;
            }
            events.retain(|event| !is_git_metadata(event));
        }
        Ok(events)
    }

    async fn search_inner(
        &self,
        query: &SearchQuery,
        git_reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        use backend::{primary, Engine, Route};
        let route = match &self.opensearch {
            None => {
                backend::admit_has_search(query, None)?;
                Route::Postgres
            }
            Some(opensearch) => opensearch.route(query)?,
        };
        let postgres = || {
            primary(
                Engine::Postgres,
                query,
                self.search_postgres(query, git_reader),
            )
        };
        match route {
            Route::Postgres => postgres().await,
            Route::OpenSearch(target) => {
                primary(Engine::OpenSearch, query, async {
                    target
                        .resolve()
                        .await?
                        .search(query, opensearch::SEARCH_TIMEOUT)
                        .await
                })
                .await
            }
            Route::Shadow(compare) => {
                let started = std::time::Instant::now();
                let result = postgres().await;
                let observation = backend::PostgresObservation {
                    hits: result.as_ref().ok().map(backend::top_hits),
                    elapsed: started.elapsed(),
                };
                // Fails only if the shadow task finished early or panicked; the result stands.
                let _ = compare.send(observation);
                result
            }
        }
    }

    async fn search_postgres(
        &self,
        query: &SearchQuery,
        git_reader: Option<buzz_db::git_visibility::Reader>,
    ) -> Result<SearchResult, SearchError> {
        Ok(match git_reader {
            Some(reader) => self.store.search_git_visible(query, reader).await?,
            None => self.store.search(query).await?,
        })
    }

    /// The index to run `query` on for the named `engine`, or `None` for
    /// Postgres. Fails when that engine can't serve the search.
    async fn named_index(
        &self,
        engine: backend::Engine,
        query: &SearchQuery,
    ) -> Result<Option<opensearch::SearchIndex>, SearchError> {
        match (engine, &self.opensearch) {
            (backend::Engine::Postgres, _) if !query.has.is_empty() => {
                Err(SearchError::Unsupported(backend::HAS_REQUIRES_OPENSEARCH))
            }
            (backend::Engine::Postgres, _) => Ok(None),
            (backend::Engine::OpenSearch, None) => {
                Err(SearchError::Unsupported("OpenSearch is not configured"))
            }
            (backend::Engine::OpenSearch, Some(opensearch)) => {
                Ok(Some(opensearch.named(query).await?))
            }
        }
    }

    /// [`SearchService::search`] with each hit's score parts, for tests and
    /// ranking evaluation. It asks the backend that would serve the search,
    /// Postgres while the relay shadows, and records no metrics.
    pub async fn search_scored(&self, query: &SearchQuery) -> Result<ScoredResult, SearchError> {
        let target = match &self.opensearch {
            None => {
                backend::admit_has_search(query, None)?;
                None
            }
            Some(opensearch) => opensearch.serving(query)?,
        };
        match target {
            Some(target) => {
                target
                    .resolve()
                    .await?
                    .search_scored(query, opensearch::SEARCH_TIMEOUT)
                    .await
            }
            None => Ok(self.store.search(query).await?.into()),
        }
    }

    /// [`SearchService::search_on`] with each hit's score parts, and counted
    /// nowhere.
    pub(crate) async fn search_scored_on(
        &self,
        engine: backend::Engine,
        query: &SearchQuery,
    ) -> Result<ScoredResult, SearchError> {
        match self.named_index(engine, query).await? {
            Some(index) => index.search_scored(query, opensearch::SEARCH_TIMEOUT).await,
            None => Ok(self.store.search(query).await?.into()),
        }
    }

    /// Find people by profile name, and by verified profile names signed by
    /// `verified_by`; see [`buzz_db::SearchStore::search_profile_names`].
    pub async fn search_profile_names(
        &self,
        community: CommunityId,
        q: &str,
        verified_by: Option<[u8; 32]>,
        page: u32,
        per_page: u32,
    ) -> Result<SearchResult, SearchError> {
        Ok(self
            .store
            .search_profile_names(community, q, verified_by, page, per_page)
            .await?)
    }
}
