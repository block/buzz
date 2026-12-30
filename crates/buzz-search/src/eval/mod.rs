//! Measuring search quality: known-answer searches and rules any sound
//! engine follows, run on Postgres and OpenSearch.
//!
//! A **probe** is a query made by rule from one message, scored by where
//! that message ranks ([`Evaluator::probe`]). An **invariant** is a rule
//! such as "every filtered hit satisfies the filter", checked on a seeded
//! canary channel and on live messages ([`Evaluator::invariants`]).
//!
//! - **It reads listed public channels only**, and checks that again each
//!   time it reads a message's text. See [`buzz_db::search_eval`].
//! - **It stores no text.** Reports hold ids, shapes, word positions, ranks
//!   and kinds of author. A query is rebuilt from its message when needed.
//! - **It never changes what search serves.** Searches name their engine,
//!   take no shadow slot, and record no search metrics.
//!
//! The relay can also run probes and invariants on a schedule, for the trend
//! between reports: see [`Monitor`].
//!
//! `docs/search-eval.md` says how to run it and read the results.

mod canary;
mod compare;
mod gate;
mod invariants;
mod judge;
mod monitor;
mod probes;
mod report;
mod run;
mod score;
mod stems;
mod text;

use std::collections::{HashMap, HashSet};

use buzz_core::CommunityId;
use buzz_db::search_eval::{EvalMessage, LISTED_MESSAGES_MAX};
use buzz_db::search_outbox::SEARCHABLE_KINDS;
use uuid::Uuid;

pub use crate::backend::Engine;
pub use canary::{canary_messages, CanaryAuthor, CanaryMessage};
pub use compare::{Comparison, RankChange, ShapeChange};
pub use gate::{
    too_few_for_a_baseline, Gate, GateInput, GateReport, GateVerdict, MergedScores, Thresholds,
    CEILING, MAX_SKIPPED_SHARE, MIN_DECISIVE_PICKS, MIN_LIVE_CHECKS, MIN_REPORT_DAYS,
    MIN_SHAPE_MESSAGES, NOT_CHECKED,
};
pub use invariants::{
    Check, CheckCounts, Invariant, InvariantOptions, InvariantReport, Outcome, Source,
};
pub use judge::{
    Graded, JudgingSummary, Judgment, Judgments, Pick, Picks, ShownHit, SideBySide, SkipReason,
    Skipped, WinRate, JUDGED_HITS, TOP_GRADE,
};
pub use monitor::{
    Monitor, MonitorSettings, MONITOR_INTERVAL, RECIPROCAL_RANK_HISTOGRAM, RUN_SECONDS_HISTOGRAM,
};
pub use probes::{EventId, Probe, Selector, Shape};
pub use report::{
    Age, AgentShare, Author, Difference, Dropped, EngineRank, FailedSearch, MeanReport, Paired,
    ProbeReport, ProbeResult, Scores, SearchedIndex, ShapeReport, Splits, REPORT_VERSION,
};
pub use run::{ProbeOptions, ProbeSource};
pub use score::{RANK_LIMIT, RESAMPLES};
#[doc(hidden)]
pub use {stems::STEM_PAIRS, text::FOLDED_LETTERS};

use crate::{
    AuthorFilter, ChannelScope, SearchError, SearchHit, SearchMode, SearchQuery, SearchResult,
    SearchService, SearchSort,
};

/// Path label of the evaluation's hydration reads in database metrics.
const HYDRATE_PATH: &str = "search_eval_hydrate";

/// Youngest message an evaluation uses, unless told otherwise. An hour is
/// far past the time OpenSearch takes to index a message.
pub const DEFAULT_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Why an evaluation could not run. Never holds query or message text.
#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    /// Reading messages failed.
    #[error(transparent)]
    Db(#[from] buzz_db::DbError),
    /// An engine kept failing, or can't run these searches at all.
    #[error("{} search failed: {kind}", engine.label())]
    Search {
        /// The engine that failed.
        engine: Engine,
        /// [`SearchError::kind`] of the failure.
        kind: String,
    },
    /// There is no message to search for.
    #[error("the community has no listed public channel to search")]
    NoListedChannel,
    /// The run can't be done as asked.
    #[error("{0}")]
    Invalid(String),
}

/// Runs evaluations of one community's search. The command-line tool and the
/// relay both use it.
#[derive(Debug, Clone, Copy)]
pub struct Evaluator<'a> {
    /// The search service whose engines are compared. Its backend setting is
    /// ignored: every search names its engine.
    pub service: &'a SearchService,
    /// The database hits are hydrated from.
    pub db: &'a buzz_db::Db,
    /// The community to search.
    pub community: CommunityId,
    /// The relay's own public key, whose messages count as an agent's.
    pub relay: [u8; 32],
}

/// One page of an engine's hits, with those that not everyone may read now
/// taken out. The relay also replaces such hits with later ones; a page here
/// stays short, so it holds only what the engine ranked on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Page {
    /// How many hits the engine returned, before any was dropped.
    raw: usize,
    /// The hits as they are now, best first.
    hits: Vec<EvalMessage>,
}

impl Page {
    /// Whether these are all the matches, given the page size asked for. A
    /// full page may be cut from thousands, and hydration can shorten a full
    /// page, so only the raw count can tell.
    fn complete(&self, per_page: u32) -> bool {
        self.raw < per_page as usize
    }

    fn ids(&self) -> HashSet<[u8; 32]> {
        self.hits.iter().map(|hit| hit.event_id).collect()
    }
}

/// The engines a comparison is between.
const BOTH_ENGINES: [Engine; 2] = [Engine::Postgres, Engine::OpenSearch];

/// Failed searches in a row, retries included, after which a run gives up:
/// the engine is down, and each search can take its whole timeout to fail.
const MAX_FAILURES_IN_A_ROW: usize = 5;

/// Why a message can't be searched for any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Changed {
    /// It was deleted, or its channel is no longer a listed public one.
    Unreadable,
    /// It was edited.
    Edited,
}

/// A search of the evaluation: page 1, over `channels`. Holds a query, so it
/// has no `Debug`.
#[derive(Clone)]
struct EvalSearch<'a> {
    q: String,
    mode: SearchMode,
    sort: SearchSort,
    per_page: u32,
    channels: &'a [Uuid],
    authors: Option<Vec<[u8; 32]>>,
    from: Option<AuthorFilter>,
    since: Option<i64>,
    until: Option<i64>,
}

impl<'a> EvalSearch<'a> {
    fn new(q: String, mode: SearchMode, per_page: u32, channels: &'a [Uuid]) -> Self {
        Self {
            q,
            mode,
            sort: SearchSort::Relevance,
            per_page,
            channels,
            authors: None,
            from: None,
            since: None,
            until: None,
        }
    }
}

impl Evaluator<'_> {
    /// Search on `engine`, hydrate the hits as a relay does, and put them
    /// back in rank order. `search.channels` can be out of date by now, so
    /// only hits that [`Evaluator::listed`] returns are hydrated at all.
    async fn page(&self, engine: Engine, search: &EvalSearch<'_>) -> Result<Page, SearchError> {
        let query = SearchQuery {
            community: self.community,
            q: search.q.clone(),
            channel_scope: ChannelScope::Channels(search.channels.to_vec()),
            kinds: Some(SEARCHABLE_KINDS.to_vec()),
            authors: search
                .authors
                .as_ref()
                .map(|authors| authors.iter().map(|author| author.to_vec()).collect()),
            since: search.since,
            until: search.until,
            page: 1,
            per_page: search.per_page,
            mode: search.mode,
            sort: search.sort,
            from: search.from,
            has: Vec::new(),
        };
        let scored = self.service.search_scored_on(engine, &query).await?;
        let result = SearchResult {
            hits: scored.hits.into_iter().map(|hit| hit.hit).collect(),
            page: scored.page,
        };
        let ranked: Vec<_> = result.hits.iter().map(hit_key).collect();
        let mut messages = self.listed(&ranked).await?;
        let keys: Vec<_> = ranked
            .iter()
            .filter(|(id, _)| messages.contains_key(id))
            .copied()
            .collect();
        let events = self
            .service
            .hydrate_hits(
                self.db,
                buzz_db::Scope::Community(self.community),
                HYDRATE_PATH,
                &keys,
                None,
                &result,
            )
            .await?;
        let hydrated: HashSet<_> = events
            .iter()
            .map(|event| event.event.id.to_bytes())
            .collect();
        messages.retain(|id, _| hydrated.contains(id));
        Ok(Page {
            raw: ranked.len(),
            hits: in_rank_order(&ranked, messages),
        })
    }

    /// [`Evaluator::page`], tried once more if it fails. A second failure is
    /// the answer, as its [`SearchError::kind`].
    async fn page_with_retry(
        &self,
        engine: Engine,
        search: &EvalSearch<'_>,
    ) -> Result<Page, EvalError> {
        let failed = |error: SearchError| EvalError::Search {
            engine,
            kind: error.kind(),
        };
        match self.page(engine, search).await {
            Err(error @ SearchError::Unsupported(_)) => Err(failed(error)),
            Err(_) => self.page(engine, search).await.map_err(failed),
            Ok(page) => Ok(page),
        }
    }

    /// The messages of `keys` whose text may be read now, by id.
    async fn listed(
        &self,
        keys: &[([u8; 32], i64)],
    ) -> Result<HashMap<[u8; 32], EvalMessage>, buzz_db::DbError> {
        let mut found = HashMap::new();
        for keys in keys.chunks(LISTED_MESSAGES_MAX) {
            let messages = self
                .service
                .store
                .listed_messages(self.community, keys, self.relay)
                .await?;
            found.extend(messages.into_iter().map(|m| (m.event_id, m)));
        }
        Ok(found)
    }

    /// The message of `key`, if it can still be searched for, and every hit of
    /// `pages`, all as they are at one moment. Scoring calls this after the
    /// last search: a page read before a change and one read after it can't
    /// be compared.
    async fn recheck<'p>(
        &self,
        key: ([u8; 32], i64),
        pages: impl IntoIterator<Item = &'p mut Page>,
    ) -> Result<Result<EvalMessage, Changed>, EvalError> {
        let mut pages: Vec<_> = pages.into_iter().collect();
        let hits = pages.iter().flat_map(|page| &page.hits);
        let mut keys: Vec<_> = hits.map(EvalMessage::key).collect();
        keys.push(key);
        keys.sort_unstable();
        keys.dedup();
        let now = self.listed(&keys).await?;
        for page in &mut pages {
            page.hits.retain_mut(|hit| match now.get(&hit.event_id) {
                Some(message) => {
                    hit.clone_from(message);
                    true
                }
                None => false,
            });
        }
        Ok(match now.get(&key.0) {
            None => Err(Changed::Unreadable),
            Some(message) if message.edited => Err(Changed::Edited),
            Some(message) => Ok(message.clone()),
        })
    }

    /// The index OpenSearch searches read now, if it is among `engines`.
    async fn searched_index(&self, engines: &[Engine]) -> Result<Option<SearchedIndex>, EvalError> {
        let Some(opensearch) = &self.service.opensearch else {
            return Ok(None);
        };
        if !engines.contains(&Engine::OpenSearch) {
            return Ok(None);
        }
        let target = opensearch.target();
        let index = match target.resolve().await {
            Err(_) => target.resolve().await,
            resolved => resolved,
        };
        let index = index.map_err(|error| EvalError::Search {
            engine: Engine::OpenSearch,
            kind: error.kind(),
        })?;
        Ok(Some(SearchedIndex {
            name: index.index_name().to_owned(),
            mapping_version: index.mapping_version(),
        }))
    }

    /// Fail if searches stopped reading `index` since the run began: its
    /// results would be of no one index.
    async fn check_same_index(
        &self,
        engines: &[Engine],
        index: &Option<SearchedIndex>,
    ) -> Result<(), EvalError> {
        if self.searched_index(engines).await? == *index {
            return Ok(());
        }
        Err(EvalError::Invalid(
            "another search index became active during the run, so run it again".into(),
        ))
    }

    /// Every listed public channel, which is where the evaluation searches.
    async fn channels(&self) -> Result<Vec<Uuid>, EvalError> {
        let channels = self
            .service
            .store
            .listed_channel_ids(self.community)
            .await?;
        if channels.is_empty() {
            return Err(EvalError::NoListedChannel);
        }
        Ok(channels)
    }

    /// Fail before any work if one of `engines` isn't set up.
    fn check_engines(&self, engines: &[Engine]) -> Result<(), EvalError> {
        if engines.is_empty() {
            return Err(EvalError::Invalid("name at least one engine".into()));
        }
        if engines.contains(&Engine::OpenSearch) && self.service.opensearch.is_none() {
            return Err(EvalError::Invalid("OpenSearch is not configured".into()));
        }
        Ok(())
    }
}

fn hit_key(hit: &SearchHit) -> ([u8; 32], i64) {
    (hit.event_id, hit.created_at)
}

/// `messages` in the order the engine ranked them.
fn in_rank_order(
    ranked: &[([u8; 32], i64)],
    mut messages: HashMap<[u8; 32], EvalMessage>,
) -> Vec<EvalMessage> {
    ranked
        .iter()
        .filter_map(|(id, _)| messages.remove(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_db::search::AuthorKind;

    /// A message whose id is `id` repeated, created at `id`.
    pub(super) fn message(id: u8, text: &str, author: AuthorKind) -> EvalMessage {
        EvalMessage {
            event_id: [id; 32],
            created_at: i64::from(id),
            pubkey: [id; 32],
            author,
            channel_id: Uuid::nil(),
            text: text.into(),
            edited: false,
        }
    }

    /// A page of `hits`, best first.
    pub(super) fn page(hits: Vec<EvalMessage>) -> Page {
        Page {
            raw: hits.len(),
            hits,
        }
    }

    #[test]
    fn hydrated_hits_keep_rank_order() {
        let ranked = [([3; 32], 3), ([1; 32], 1), ([2; 32], 2)];
        let of = |id| message(id, "hit", AuthorKind::Person);
        let hydrated = [1, 3].map(|id| ([id; 32], of(id))).into_iter().collect();
        assert_eq!(in_rank_order(&ranked, hydrated), [of(3), of(1)]);
    }

    #[test]
    fn a_full_page_that_hydrates_short_is_not_complete() {
        let hits = vec![message(1, "hit", AuthorKind::Person); 499];
        assert!(!Page {
            raw: 500,
            hits: hits.clone()
        }
        .complete(500));
        assert!(Page { raw: 499, hits }.complete(500));
    }
}
