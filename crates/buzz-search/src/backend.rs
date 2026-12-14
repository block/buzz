//! Which engine answers a message search, chosen for the whole relay by the
//! `buzz.relay.search.backend` flag, and the shadow comparison between the two.
//!
//! | Flag value | Setting | Who serves | OpenSearch |
//! |---|---|---|---|
//! | 0 (default, and unknown values) | [`BackendSetting::Postgres`] | Postgres | not queried |
//! | 1 | [`BackendSetting::Shadow`] | Postgres | queried off the response path and compared |
//! | 2 | [`BackendSetting::OpenSearch`] | OpenSearch | its failures fail the search |
//!
//! The flag is evaluated for the relay process, not the searched community,
//! so a relay never serves some communities from one engine and some from
//! the other. It is read on every search, so a provider that changes values
//! while the relay runs switches it without a restart.
//!
//! A search that names a kind outside
//! [`buzz_db::search_outbox::SEARCHABLE_KINDS`], or names no kinds, stays on
//! Postgres at every setting: the index would silently drop those results.
//! So does a full-text search using syntax the index does not parse (a
//! `"phrase"`, a `-word` exclusion or `or`). That is a routing rule known
//! before the search runs, not a fallback: an
//! OpenSearch failure at setting 2 still fails the search.
//!
//! At setting 1, [`SHADOW_SAMPLE_PERCENT_FLAG`] sets the share of
//! shadow-eligible searches that are shadowed, so shadow load can be ramped
//! without a deploy. It is read per search, for the relay process, like the backend
//! flag; a search sampled out runs on Postgres alone.
//!
//! Metrics and the shadow log line never carry query text.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_feature_flags::{EvaluationContext, FlagEvaluator, IntegerFlag};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tracing::info;

use buzz_db::search_outbox::SEARCHABLE_KINDS;

use crate::opensearch::SearchIndex;
use crate::target::IndexTarget;
use crate::{ChannelScope, SearchError, SearchMode, SearchQuery, SearchResult, SearchSort};

/// Integer flag choosing the search backend for the relay; see the module
/// docs. Environment form: `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND`.
pub const SEARCH_BACKEND_FLAG: IntegerFlag = IntegerFlag::new("buzz.relay.search.backend", 0);

/// Integer flag giving the percentage (`0..=100`, out-of-range values clamp)
/// of shadow-eligible searches that run the shadow OpenSearch query at
/// setting 1. The default, 100, shadows every eligible search, so a relay
/// without a flag provider shadows as it did before this flag existed.
/// The flag only changes off-path shadow work and never a response, so it
/// is not an operational limit under the feature-flag guardrails: 0 is a
/// valid value, not a stand-in for the ceiling.
/// Environment form: `BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_SHADOW_SAMPLE_PERCENT`.
pub const SHADOW_SAMPLE_PERCENT_FLAG: IntegerFlag =
    IntegerFlag::new("buzz.relay.search.shadow-sample-percent", 100);

/// Longest a shadow OpenSearch query may run before it is abandoned and
/// counted as a timeout.
pub const SHADOW_DEADLINE: Duration = Duration::from_secs(2);

/// Most shadow queries in flight at once, so a slow cluster cannot pile up
/// requests behind live traffic.
pub const SHADOW_MAX_IN_FLIGHT: usize = 32;

/// How many top hits the shadow overlap compares.
pub const OVERLAP_TOP: usize = 10;

/// What the relay's `buzz.relay.search.backend` value asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSetting {
    /// Postgres serves; OpenSearch is not queried (0, and unknown values).
    Postgres,
    /// Postgres serves; OpenSearch runs alongside and is compared (1).
    Shadow,
    /// OpenSearch serves (2).
    OpenSearch,
}

impl BackendSetting {
    /// The setting a flag value selects. Unknown values select Postgres.
    pub fn from_flag_value(value: i64) -> Self {
        match value {
            0 => Self::Postgres,
            1 => Self::Shadow,
            2 => Self::OpenSearch,
            _ => {
                metrics::counter!("buzz_search_backend_flag_invalid_total").increment(1);
                Self::Postgres
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Shadow => "shadow",
            Self::OpenSearch => "opensearch",
        }
    }
}

/// How the setting is chosen.
#[derive(Clone)]
pub(crate) enum Selection {
    /// Always this setting (tests and tools).
    Fixed(BackendSetting),
    /// [`SEARCH_BACKEND_FLAG`], evaluated for the relay process.
    Flag(Arc<dyn FlagEvaluator>),
}

impl std::fmt::Debug for Selection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(setting) => f.debug_tuple("Fixed").field(setting).finish(),
            Self::Flag(_) => f.write_str("Flag"),
        }
    }
}

impl Selection {
    /// The one place the switch is read.
    fn setting(&self) -> BackendSetting {
        match self {
            Self::Fixed(setting) => *setting,
            Self::Flag(flags) => BackendSetting::from_flag_value(
                flags.evaluate_int(SEARCH_BACKEND_FLAG, &EvaluationContext::for_process()),
            ),
        }
    }

    /// The percentage of shadow-eligible searches to shadow, in `0..=100`.
    /// A fixed selection names no flags, so it shadows every one.
    fn shadow_sample_percent(&self) -> u8 {
        match self {
            Self::Fixed(_) => 100,
            Self::Flag(flags) => {
                let value = flags.evaluate_int(
                    SHADOW_SAMPLE_PERCENT_FLAG,
                    &EvaluationContext::for_process(),
                );
                u8::try_from(value.clamp(0, 100)).unwrap_or(100)
            }
        }
    }
}

/// Whether a search with `draw`, uniform in `0..100`, falls inside
/// `percent`: 0 samples none in and 100 samples every one in.
fn sampled_in(percent: u8, draw: u8) -> bool {
    draw < percent
}

/// The OpenSearch side of a [`crate::SearchService`].
#[derive(Debug, Clone)]
pub(crate) struct OpenSearchBackend {
    index: IndexTarget,
    selection: Selection,
    shadow_deadline: Duration,
    shadow_slots: Arc<Semaphore>,
}

/// Which engine a search runs on, as reported in metrics.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Engine {
    Postgres,
    OpenSearch,
}

impl Engine {
    fn label(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::OpenSearch => "opensearch",
        }
    }
}

/// Most `pg_only` event IDs logged on a shadow anomaly.
const MAX_LOGGED_ANOMALY_IDS: usize = 3;

/// What Postgres returned to the shadow comparison, along with how long
/// Postgres took. `hits` is `None` when Postgres failed.
pub(crate) struct PostgresObservation {
    pub(crate) hits: Option<Vec<([u8; 32], i64)>>,
    pub(crate) elapsed: Duration,
}

/// What the routed search should do.
pub(crate) enum Route<'a> {
    /// Serve from Postgres.
    Postgres,
    /// Serve from the OpenSearch index this target resolves to.
    OpenSearch(&'a IndexTarget),
    /// Serve from Postgres and hand its result to the shadow comparison.
    Shadow(oneshot::Sender<PostgresObservation>),
}

impl OpenSearchBackend {
    pub(crate) fn new(index: SearchIndex, selection: Selection) -> Self {
        Self {
            index: IndexTarget::Fixed(Box::new(index)),
            selection,
            shadow_deadline: SHADOW_DEADLINE,
            shadow_slots: Arc::new(Semaphore::new(SHADOW_MAX_IN_FLIGHT)),
        }
    }

    pub(crate) fn set_shadow_deadline(&mut self, deadline: Duration) {
        self.shadow_deadline = deadline;
    }

    /// Search the active generation recorded in `store` instead of the
    /// configured index.
    pub(crate) fn use_index_registry(&mut self, store: buzz_db::search_index::SearchIndexStore) {
        self.index = IndexTarget::recorded(self.index.base().clone(), store);
    }

    /// Whether the relay's current setting routes message searches to OpenSearch.
    pub(crate) fn is_opensearch_serving(&self) -> bool {
        self.selection.setting() == BackendSetting::OpenSearch
    }

    /// The target index this backend searches.
    pub(crate) fn target(&self) -> &IndexTarget {
        &self.index
    }

    /// The index serving `query`, if the setting is OpenSearch and the
    /// index can serve it. Rejects `has:` queries in the same setting read so
    /// a concurrent flag flip can never route a `has:` query to Postgres.
    pub(crate) fn serving(&self, query: &SearchQuery) -> Result<Option<&IndexTarget>, SearchError> {
        let setting = self.selection.setting();
        if !query.has.is_empty() {
            if setting != BackendSetting::OpenSearch {
                return Err(SearchError::Unsupported("search_has requires OpenSearch"));
            }
            validate_search_has_filter(query.kinds.as_deref(), &query.q, query.mode)?;
            return Ok(Some(&self.index));
        }
        Ok(
            (setting == BackendSetting::OpenSearch && postgres_only(query).is_none())
                .then_some(&self.index),
        )
    }

    /// Decide where `query` runs, starting the shadow search if it gets one.
    /// Reads the backend setting once and rejects `has:` queries before any
    /// Postgres or shadow fallback.
    pub(crate) fn route(&self, query: &SearchQuery) -> Result<Route<'_>, SearchError> {
        let setting = self.selection.setting();
        if !query.has.is_empty() {
            if setting != BackendSetting::OpenSearch {
                return Err(SearchError::Unsupported("search_has requires OpenSearch"));
            }
            validate_search_has_filter(query.kinds.as_deref(), &query.q, query.mode)?;
            return Ok(Route::OpenSearch(&self.index));
        }
        if setting == BackendSetting::Postgres {
            return Ok(Route::Postgres);
        }
        if let Some(reason) = postgres_only(query) {
            skipped(setting, reason);
            return Ok(Route::Postgres);
        }
        if setting == BackendSetting::OpenSearch {
            return Ok(Route::OpenSearch(&self.index));
        }
        // One comparison per search: later pages of the same query would
        // multiply the shadow's load without saying much more.
        if query.page > 1 {
            return Ok(Route::Postgres);
        }
        // Sample before taking a slot, so a search sampled out never holds
        // one or counts as `shadow_busy`.
        if !sampled_in(
            self.selection.shadow_sample_percent(),
            rand::random_range(0..100),
        ) {
            skipped(setting, "shadow_sampled_out");
            return Ok(Route::Postgres);
        }
        let Ok(permit) = Arc::clone(&self.shadow_slots).try_acquire_owned() else {
            skipped(setting, "shadow_busy");
            return Ok(Route::Postgres);
        };
        let (postgres_tx, postgres_rx) = oneshot::channel();
        tokio::spawn(shadow(
            self.index.clone(),
            query.clone(),
            self.shadow_deadline,
            postgres_rx,
            permit,
        ));
        Ok(Route::Shadow(postgres_tx))
    }
}

/// Validate that a filter with `search_has` does not combine `has:` with
/// unindexed kinds or Postgres-only search syntax (`"`, `-word`, `OR`).
pub fn validate_search_has_filter(
    kinds: Option<&[i32]>,
    q: &str,
    mode: SearchMode,
) -> Result<(), SearchError> {
    match postgres_only_parts(kinds, q, mode) {
        Some("unindexed_kinds") => Err(SearchError::Unsupported(
            "search_has is only supported for searchable message kinds",
        )),
        Some("unsupported_syntax") => Err(SearchError::Unsupported(
            "search_has cannot be combined with phrase, exclusion, or OR syntax",
        )),
        Some(_) => Err(SearchError::Unsupported("search_has requires OpenSearch")),
        None => Ok(()),
    }
}

/// Why `query` must run on Postgres whatever the setting, if it must.
fn postgres_only(query: &SearchQuery) -> Option<&'static str> {
    postgres_only_parts(query.kinds.as_deref(), &query.q, query.mode)
}

fn postgres_only_parts(kinds: Option<&[i32]>, q: &str, mode: SearchMode) -> Option<&'static str> {
    if !index_holds_kinds_slice(kinds) {
        Some("unindexed_kinds")
    } else if mode == SearchMode::FullText && uses_search_syntax(q) {
        Some("unsupported_syntax")
    } else {
        None
    }
}

/// Whether `text` uses syntax that Postgres' `websearch_to_tsquery` reads
/// and the index's word match does not: a `"` (a phrase), a word that
/// starts with `-` (an exclusion), or a standalone `or`. The index would
/// match the words of a phrase anywhere and require an excluded word, so
/// these full-text searches stay on Postgres. It errs toward Postgres: a
/// `-` that Postgres reads as part of a word still counts. Prefix searches
/// read no syntax on either backend.
fn uses_search_syntax(text: &str) -> bool {
    text.contains('"')
        || text
            .split_whitespace()
            .any(|word| word.starts_with('-') || word.eq_ignore_ascii_case("or"))
}

#[cfg(test)]
fn index_holds_kinds(query: &SearchQuery) -> bool {
    index_holds_kinds_slice(query.kinds.as_deref())
}

/// Whether the index holds every kind `kinds` can return: it names kinds,
/// and all of them are indexed. No kinds means every kind.
fn index_holds_kinds_slice(kinds: Option<&[i32]>) -> bool {
    kinds.is_some_and(|kinds| {
        !kinds.is_empty() && kinds.iter().all(|kind| SEARCHABLE_KINDS.contains(kind))
    })
}

/// Run `search` on `engine` as the primary search, recording its metrics.
pub(crate) async fn primary(
    engine: Engine,
    query: &SearchQuery,
    search: impl std::future::Future<Output = Result<SearchResult, SearchError>>,
) -> Result<SearchResult, SearchError> {
    let started = Instant::now();
    let result = search.await;
    let outcome = match &result {
        Ok(result) => hits_outcome(query, result),
        Err(error) if error.is_timeout() => "timeout",
        Err(_) => "error",
    };
    record(engine, "primary", started.elapsed(), outcome);
    result
}

/// The shadow OpenSearch search: run it under its deadline, wait for
/// Postgres' observation, then record and log the comparison. If the caller
/// drops the primary search before Postgres finishes (for example, a
/// superseded typeahead request), the in-flight shadow search is cancelled
/// and its slot released immediately.
async fn shadow(
    index: IndexTarget,
    query: SearchQuery,
    deadline: Duration,
    mut postgres: oneshot::Receiver<PostgresObservation>,
    permit: OwnedSemaphorePermit,
) {
    enum ShadowStep {
        SearchDone {
            outcome: Result<Result<SearchResult, SearchError>, tokio::time::error::Elapsed>,
            elapsed: Duration,
        },
        BothDone {
            outcome: Result<Result<SearchResult, SearchError>, tokio::time::error::Elapsed>,
            elapsed: Duration,
            obs: PostgresObservation,
        },
        Cancelled,
    }

    let started = Instant::now();
    let step = {
        let mut search = std::pin::pin!(tokio::time::timeout(deadline, async {
            index.resolve().await?.search(&query, deadline).await
        }));
        tokio::select! {
            outcome = &mut search => ShadowStep::SearchDone {
                outcome,
                elapsed: started.elapsed(),
            },
            received = &mut postgres => match received {
                Ok(obs) => {
                    let outcome = search.await;
                    ShadowStep::BothDone {
                        outcome,
                        elapsed: started.elapsed(),
                        obs,
                    }
                }
                Err(_) => ShadowStep::Cancelled,
            },
        }
    };
    // Both `search` (including any timed-out inner OpenSearch request) and
    // `permit` are dropped before waiting for Postgres.
    drop(permit);

    let (outcome, elapsed, postgres_obs) = match step {
        ShadowStep::SearchDone { outcome, elapsed } => (outcome, elapsed, None),
        ShadowStep::BothDone {
            outcome,
            elapsed,
            obs,
        } => (outcome, elapsed, Some(obs)),
        ShadowStep::Cancelled => return,
    };

    let (opensearch_outcome, opensearch_page_ids, error_kind) = match outcome {
        Ok(Ok(result)) => (
            hits_outcome(&query, &result),
            Some(
                result
                    .hits
                    .iter()
                    .map(|hit| hit.event_id)
                    .collect::<Vec<_>>(),
            ),
            None,
        ),
        Ok(Err(error)) if error.is_timeout() => ("timeout", None, Some(error.kind())),
        Ok(Err(error)) => ("error", None, Some(error.kind())),
        Err(_) => ("timeout", None, None),
    };

    // Record the completed OpenSearch shadow request before waiting on
    // Postgres so a late primary cancellation does not drop a real OpenSearch
    // latency, error, or timeout sample.
    record(Engine::OpenSearch, "shadow", elapsed, opensearch_outcome);

    let Some(postgres_obs) = (match postgres_obs {
        Some(obs) => Some(obs),
        None => postgres.await.ok(),
    }) else {
        return;
    };

    let mode = mode_label(query.mode);
    let sort = sort_label(query.sort);
    let postgres_hits = postgres_obs.hits;
    let postgres_top_ids: Option<Vec<[u8; 32]>> = postgres_hits
        .as_ref()
        .map(|hits| hits.iter().map(|(id, _)| *id).collect());
    let opensearch_top_ids: Option<&[[u8; 32]]> = opensearch_page_ids
        .as_deref()
        .map(|ids| &ids[..ids.len().min(OVERLAP_TOP)]);

    let comparison_outcome =
        shadow_comparison_outcome(opensearch_outcome, &postgres_top_ids, opensearch_top_ids);
    metrics::counter!(
        "buzz_search_shadow_comparison_total",
        "outcome" => comparison_outcome,
        "mode" => mode,
        "sort" => sort,
    )
    .increment(1);

    let overlap = match (postgres_top_ids.as_deref(), opensearch_top_ids) {
        (Some(pg), Some(os)) => overlap(pg, os),
        _ => None,
    };
    if let Some(overlap) = overlap {
        metrics::histogram!(
            "buzz_search_shadow_overlap_ratio",
            "mode" => mode,
            "sort" => sort,
        )
        .record(overlap);
    }

    let recall_at_page = match (postgres_top_ids.as_deref(), opensearch_page_ids.as_deref()) {
        (Some(pg), Some(os)) => recall_at_page(pg, os),
        _ => None,
    };

    let log_anomaly = comparison_outcome == "pg_only"
        || (query.sort == SearchSort::Newest && overlap.is_some_and(|ratio| ratio < 1.0));
    let (pg_only_ids, min_pg_only_age_secs) = if log_anomaly {
        match (postgres_hits.as_deref(), opensearch_page_ids.as_deref()) {
            (Some(pg), Some(os)) => anomaly_details(pg, os, chrono::Utc::now().timestamp()),
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    let (word_count, last_word_len) = query_shape(&query.q);
    info!(
        community = %query.community,
        page = query.page,
        mode,
        sort,
        outcome = comparison_outcome,
        postgres_hits = postgres_top_ids.as_ref().map(Vec::len),
        opensearch_hits = opensearch_top_ids.map(<[[u8; 32]]>::len),
        overlap,
        recall_at_page,
        postgres_ms = postgres_obs.elapsed.as_millis() as u64,
        opensearch_ms = elapsed.as_millis() as u64,
        opensearch_outcome,
        error_kind,
        channel_scope_count = channel_scope_count(&query.channel_scope),
        word_count,
        last_word_len,
        pg_only_ids,
        min_pg_only_age_secs,
        "search shadow comparison"
    );
}

/// The ids and creation timestamps of a result's top [`OVERLAP_TOP`] hits, in order.
pub(crate) fn top_hits(result: &SearchResult) -> Vec<([u8; 32], i64)> {
    result
        .hits
        .iter()
        .take(OVERLAP_TOP)
        .map(|hit| (hit.event_id, hit.created_at))
        .collect()
}

fn mode_label(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::FullText => "fulltext",
        SearchMode::Prefix => "prefix",
    }
}

fn sort_label(sort: SearchSort) -> &'static str {
    match sort {
        SearchSort::Relevance => "relevance",
        SearchSort::Newest => "newest",
    }
}

fn channel_scope_count(scope: &ChannelScope) -> usize {
    match scope {
        ChannelScope::Any | ChannelScope::ChannelLessOnly => 0,
        ChannelScope::Channels(ids) | ChannelScope::ChannelsOrChannelLess(ids) => ids.len(),
    }
}

fn query_shape(q: &str) -> (usize, usize) {
    let mut words = q.split_whitespace();
    let mut count = 0usize;
    let mut last_len = 0usize;
    for word in &mut words {
        count += 1;
        last_len = word.chars().count();
    }
    (count, last_len)
}

fn shadow_comparison_outcome(
    opensearch_outcome: &str,
    postgres_hits: &Option<Vec<[u8; 32]>>,
    opensearch_hits: Option<&[[u8; 32]]>,
) -> &'static str {
    match (opensearch_outcome, postgres_hits, opensearch_hits) {
        ("timeout", _, _) => "os_timeout",
        ("error", _, _) => "os_failed",
        (_, None, _) => "pg_failed",
        (_, Some(pg), Some(os)) => match (pg.is_empty(), os.is_empty()) {
            (true, true) => "both_empty",
            (false, false) => "both_hits",
            (false, true) => "pg_only",
            (true, false) => "os_only",
        },
        _ => "os_failed",
    }
}

/// Share of Postgres' top hits found anywhere in OpenSearch's returned page;
/// `None` when Postgres returned no hits.
fn recall_at_page(postgres_top: &[[u8; 32]], opensearch_page: &[[u8; 32]]) -> Option<f64> {
    if postgres_top.is_empty() {
        return None;
    }
    let os: HashSet<_> = opensearch_page.iter().collect();
    let found = postgres_top.iter().filter(|id| os.contains(id)).count();
    Some(found as f64 / postgres_top.len() as f64)
}

/// Up to [`MAX_LOGGED_ANOMALY_IDS`] hex event IDs present in `postgres_top`
/// but absent from `opensearch_top`, plus the age in seconds of the newest
/// missed hit (to separate refresh lag from real missing docs).
fn anomaly_details(
    postgres_top: &[([u8; 32], i64)],
    opensearch_top: &[[u8; 32]],
    now: i64,
) -> (Option<String>, Option<i64>) {
    let os: HashSet<_> = opensearch_top.iter().collect();
    let mut missed_ids = Vec::with_capacity(MAX_LOGGED_ANOMALY_IDS);
    let mut newest_missed_created_at: Option<i64> = None;
    for &(id, created_at) in postgres_top {
        if !os.contains(&id) {
            if missed_ids.len() < MAX_LOGGED_ANOMALY_IDS {
                missed_ids.push(hex::encode(id));
            }
            newest_missed_created_at =
                Some(newest_missed_created_at.map_or(created_at, |prev| prev.max(created_at)));
        }
    }
    if missed_ids.is_empty() {
        return (None, None);
    }
    let min_age = newest_missed_created_at.map(|ts| now.saturating_sub(ts).max(0));
    (Some(missed_ids.join(",")), min_age)
}

/// Shared ids over the larger top list; `None` when both are empty.
fn overlap(a: &[[u8; 32]], b: &[[u8; 32]]) -> Option<f64> {
    let larger = a.len().max(b.len());
    if larger == 0 {
        return None;
    }
    let a: HashSet<_> = a.iter().collect();
    let shared = b.iter().filter(|id| a.contains(id)).count();
    Some(shared as f64 / larger as f64)
}

fn hits_outcome(query: &SearchQuery, result: &SearchResult) -> &'static str {
    match (result.hits.is_empty(), query.page <= 1) {
        (false, _) => "hits",
        (true, true) => "zero_results",
        (true, false) => "empty_page",
    }
}

fn record(engine: Engine, role: &'static str, elapsed: Duration, outcome: &'static str) {
    metrics::histogram!(
        "buzz_search_duration_seconds",
        "backend" => engine.label(),
        "role" => role,
    )
    .record(elapsed.as_secs_f64());
    metrics::counter!(
        "buzz_search_requests_total",
        "backend" => engine.label(),
        "role" => role,
        "outcome" => outcome,
    )
    .increment(1);
}

fn skipped(setting: BackendSetting, reason: &'static str) {
    metrics::counter!(
        "buzz_search_opensearch_skipped_total",
        "setting" => setting.label(),
        "reason" => reason,
    )
    .increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_values_select_settings_and_unknown_values_mean_postgres() {
        for (value, setting) in [
            (0, BackendSetting::Postgres),
            (1, BackendSetting::Shadow),
            (2, BackendSetting::OpenSearch),
            (3, BackendSetting::Postgres),
            (-1, BackendSetting::Postgres),
        ] {
            assert_eq!(BackendSetting::from_flag_value(value), setting, "{value}");
        }
    }

    #[test]
    fn sampled_in_admits_exactly_percent_of_the_draws() {
        for percent in 0..=100u8 {
            let admitted = (0..100u8).filter(|&draw| sampled_in(percent, draw)).count();
            assert_eq!(admitted, usize::from(percent), "{percent}%");
        }
    }

    /// Answers [`SHADOW_SAMPLE_PERCENT_FLAG`] with its value, and only for
    /// the process context.
    struct SamplePercent(i64);

    impl FlagEvaluator for SamplePercent {
        fn evaluate_bool(
            &self,
            flag: buzz_feature_flags::BooleanFlag,
            _: &EvaluationContext,
        ) -> bool {
            flag.default()
        }

        fn evaluate_int(&self, flag: IntegerFlag, context: &EvaluationContext) -> i64 {
            assert_eq!(*context, EvaluationContext::for_process());
            if flag == SHADOW_SAMPLE_PERCENT_FLAG {
                self.0
            } else {
                1
            }
        }
    }

    #[test]
    fn the_sample_percent_clamps_and_defaults_to_every_search() {
        let flagged = |value| Selection::Flag(Arc::new(SamplePercent(value)));
        for (value, percent) in [
            (i64::MIN, 0),
            (-1, 0),
            (0, 0),
            (37, 37),
            (100, 100),
            (101, 100),
            (i64::MAX, 100),
        ] {
            assert_eq!(flagged(value).shadow_sample_percent(), percent, "{value}");
        }
        let unprovided = Selection::Flag(Arc::new(buzz_feature_flags::StaticEvaluator));
        assert_eq!(unprovided.shadow_sample_percent(), 100);
        assert_eq!(
            Selection::Fixed(BackendSetting::Shadow).shadow_sample_percent(),
            100
        );
    }

    #[test]
    fn only_searches_of_indexed_kinds_reach_the_index() {
        let query = |kinds: Option<Vec<i32>>| SearchQuery {
            community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
            q: "word".into(),
            channel_scope: crate::ChannelScope::Any,
            kinds,
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 10,
            mode: crate::SearchMode::FullText,
            sort: crate::SearchSort::Relevance,
            from: None,
            has: Vec::new(),
        };
        for (kinds, indexed) in [
            (Some(vec![9]), true),
            (Some(vec![9, 40002, 40008, 45001, 45003]), true),
            (Some(vec![0]), false),
            (Some(vec![45010]), false),
            (Some(vec![9, 0]), false),
            (Some(vec![9, buzz_core::kind::KIND_GIT_ISSUE as i32]), false),
            (Some(vec![]), false),
            (None, false),
        ] {
            assert_eq!(
                index_holds_kinds(&query(kinds.clone())),
                indexed,
                "{kinds:?}"
            );
        }
    }

    #[test]
    fn overlap_compares_the_larger_top_list() {
        let id = |n: u8| [n; 32];
        assert_eq!(overlap(&[], &[]), None);
        assert_eq!(overlap(&[id(1)], &[]), Some(0.0));
        assert_eq!(overlap(&[id(1), id(2)], &[id(2), id(1)]), Some(1.0));
        assert_eq!(
            overlap(&[id(1), id(2), id(3), id(4)], &[id(4), id(9)]),
            Some(0.25)
        );
    }

    #[test]
    fn shadow_comparison_outcome_classifies_all_cases() {
        let id = |n: u8| [n; 32];
        let some_hit = Some(vec![id(1)]);
        let empty = Some(vec![]);
        let os_hit = [id(1)];
        let os_empty: [[u8; 32]; 0] = [];

        assert_eq!(
            shadow_comparison_outcome("timeout", &some_hit, None),
            "os_timeout"
        );
        assert_eq!(
            shadow_comparison_outcome("error", &some_hit, None),
            "os_failed"
        );
        assert_eq!(
            shadow_comparison_outcome("hits", &None, Some(&os_hit)),
            "pg_failed"
        );
        assert_eq!(
            shadow_comparison_outcome("zero_results", &empty, Some(&os_empty)),
            "both_empty"
        );
        assert_eq!(
            shadow_comparison_outcome("hits", &some_hit, Some(&os_hit)),
            "both_hits"
        );
        assert_eq!(
            shadow_comparison_outcome("zero_results", &some_hit, Some(&os_empty)),
            "pg_only"
        );
        assert_eq!(
            shadow_comparison_outcome("hits", &empty, Some(&os_hit)),
            "os_only"
        );
    }

    #[test]
    fn recall_at_page_finds_hits_ranked_past_top_ten() {
        let id = |n: u8| [n; 32];
        assert_eq!(recall_at_page(&[], &[id(1)]), None);
        assert_eq!(recall_at_page(&[id(1), id(2)], &[]), Some(0.0));
        // PG top-2 hits appear at positions 11 and 12 in OS's returned page.
        let mut os_page: Vec<[u8; 32]> = (10..20).map(id).collect();
        os_page.push(id(1));
        os_page.push(id(2));
        assert_eq!(overlap(&[id(1), id(2)], &os_page[..10]), Some(0.0));
        assert_eq!(recall_at_page(&[id(1), id(2)], &os_page), Some(1.0));
    }

    #[test]
    fn anomaly_details_caps_ids_and_reports_newest_missed_age() {
        let id = |n: u8| [n; 32];
        let now = 1_800_000_100;
        let pg = vec![
            (id(1), now - 500),
            (id(2), now - 15),
            (id(3), now - 300),
            (id(4), now - 400),
            (id(5), now - 50),
        ];
        // id(2) is present in OS; newest *missed* hit is id(5) at 50s ago.
        let (ids, min_age) = anomaly_details(&pg, &[id(2)], now);
        let ids = ids.expect("missed ids");
        let parts: Vec<&str> = ids.split(',').collect();
        assert_eq!(parts.len(), MAX_LOGGED_ANOMALY_IDS);
        assert_eq!(parts[0], hex::encode(id(1)));
        assert_eq!(parts[1], hex::encode(id(3)));
        assert_eq!(parts[2], hex::encode(id(4)));
        assert_eq!(min_age, Some(50));

        // When OS contains every PG hit, anomaly details are empty.
        let all: Vec<[u8; 32]> = pg.iter().map(|(id, _)| *id).collect();
        assert_eq!(anomaly_details(&pg, &all, now), (None, None));
    }

    #[test]
    fn query_shape_counts_words_and_last_word_chars() {
        assert_eq!(query_shape(""), (0, 0));
        assert_eq!(query_shape("   "), (0, 0));
        assert_eq!(query_shape("deploy"), (1, 6));
        assert_eq!(query_shape("  deploy   café "), (2, 4));
    }

    #[tokio::test]
    async fn dropping_primary_search_cancels_shadow_and_frees_slot() {
        // Bind a TCP listener that accepts connections and never replies.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });

        let config = crate::opensearch::OpenSearchConfig {
            url: format!("http://{addr}"),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        };
        let index = SearchIndex::new(&config).expect("index client");
        let mut backend = OpenSearchBackend::new(index, Selection::Fixed(BackendSetting::Shadow));
        backend.set_shadow_deadline(Duration::from_secs(30));

        let query = SearchQuery {
            community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
            q: "deploy".into(),
            channel_scope: ChannelScope::Any,
            kinds: Some(vec![9]),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 10,
            mode: SearchMode::FullText,
            sort: SearchSort::Relevance,
            from: None,
            has: Vec::new(),
        };

        let route = backend.route(&query);
        assert_eq!(
            backend.shadow_slots.available_permits(),
            SHADOW_MAX_IN_FLIGHT - 1
        );
        // Dropping the sender simulates a cancelled/superseded primary search.
        drop(route);

        let deadline = Instant::now() + Duration::from_secs(2);
        while backend.shadow_slots.available_permits() < SHADOW_MAX_IN_FLIGHT {
            assert!(
                Instant::now() < deadline,
                "shadow slot was not released after primary search dropped"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.abort();
    }

    /// With every shadow slot taken, a search sampled out at 0% is counted
    /// as `shadow_sampled_out`, never `shadow_busy`; at 100% the same search
    /// is `shadow_busy`.
    /// Mutation: sample after taking a slot → RED (the 0% search is busy).
    #[test]
    fn a_sampled_out_search_is_never_counted_busy() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let skipped = |reason: &str| -> u64 {
            let label = format!("reason=\"{reason}\"");
            scrape
                .render()
                .lines()
                .filter(|line| {
                    line.starts_with("buzz_search_opensearch_skipped_total{")
                        && line.contains(&label)
                })
                .filter_map(|line| line.rsplit(' ').next()?.parse::<u64>().ok())
                .sum()
        };
        let config = crate::opensearch::OpenSearchConfig {
            url: "http://127.0.0.1:1".into(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        };
        let index = SearchIndex::new(&config).expect("index client");
        let query = SearchQuery {
            community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
            q: "deploy".into(),
            channel_scope: ChannelScope::Any,
            kinds: Some(vec![9]),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 10,
            mode: SearchMode::FullText,
            sort: SearchSort::Relevance,
            from: None,
            has: Vec::new(),
        };

        let all_slots = u32::try_from(SHADOW_MAX_IN_FLIGHT).expect("slot count fits u32");
        let route_with_full_slots = |percent| {
            let backend = OpenSearchBackend::new(
                index.clone(),
                Selection::Flag(Arc::new(SamplePercent(percent))),
            );
            let _held = backend
                .shadow_slots
                .try_acquire_many(all_slots)
                .expect("every slot is free");
            matches!(backend.route(&query), Ok(Route::Postgres))
        };

        assert!(route_with_full_slots(0));
        assert_eq!(
            (skipped("shadow_sampled_out"), skipped("shadow_busy")),
            (1, 0)
        );

        assert!(route_with_full_slots(100));
        assert_eq!(
            (skipped("shadow_sampled_out"), skipped("shadow_busy")),
            (1, 1)
        );
    }

    #[test]
    fn has_query_reads_backend_setting_once_and_never_routes_to_postgres() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Returns OpenSearch (2) on the first read and Postgres (0) on every
        /// subsequent read, simulating an operator flipping the backend flag
        /// mid-request.
        struct FlippingBackend(AtomicUsize);
        impl FlagEvaluator for FlippingBackend {
            fn evaluate_bool(
                &self,
                flag: buzz_feature_flags::BooleanFlag,
                _: &EvaluationContext,
            ) -> bool {
                flag.default()
            }
            fn evaluate_int(&self, flag: IntegerFlag, _: &EvaluationContext) -> i64 {
                if flag == SEARCH_BACKEND_FLAG {
                    if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                        2
                    } else {
                        0
                    }
                } else {
                    flag.default()
                }
            }
        }

        let index = SearchIndex::new(&crate::opensearch::OpenSearchConfig {
            url: "http://127.0.0.1:9200".into(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        })
        .expect("client");

        let query = SearchQuery {
            community: buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
            q: "hello".into(),
            channel_scope: crate::ChannelScope::Any,
            kinds: Some(vec![9]),
            authors: None,
            since: None,
            until: None,
            page: 1,
            per_page: 20,
            mode: SearchMode::FullText,
            sort: crate::SearchSort::Relevance,
            from: None,
            has: vec![crate::SearchHas::Link],
        };

        let reads = Arc::new(FlippingBackend(AtomicUsize::new(0)));
        let backend = OpenSearchBackend::new(
            index.clone(),
            Selection::Flag(Arc::clone(&reads) as Arc<dyn FlagEvaluator>),
        );
        assert!(matches!(backend.route(&query), Ok(Route::OpenSearch(_))));
        assert_eq!(reads.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            backend.route(&query),
            Err(SearchError::Unsupported(_))
        ));

        let reads_scored = Arc::new(FlippingBackend(AtomicUsize::new(0)));
        let backend_scored = OpenSearchBackend::new(
            index,
            Selection::Flag(Arc::clone(&reads_scored) as Arc<dyn FlagEvaluator>),
        );
        assert!(matches!(backend_scored.serving(&query), Ok(Some(_))));
        assert_eq!(reads_scored.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            backend_scored.serving(&query),
            Err(SearchError::Unsupported(_))
        ));
    }
}
