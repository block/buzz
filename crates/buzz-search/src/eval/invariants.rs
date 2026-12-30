//! Rules any sound engine follows. Breaking one is a defect to explain, not
//! a matter of taste.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use buzz_db::search::{AuthorFilter, AuthorKind};
use buzz_db::search_eval::EvalMessage;
use rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::canary::{filter_messages, Canary, FILTER_WORD, PAIR_QUERY};
use super::probes::{EventId, Rarity, MIN_CANDIDATES};
use super::report::SearchedIndex;
use super::run::{Failures, ProbeOptions};
use super::{text, Engine, EvalError, EvalSearch, Evaluator, Page, DEFAULT_MIN_AGE};
use crate::backend::uses_search_syntax;
use crate::{SearchMode, SearchSort};

/// Page size for checks over every match: the most either engine returns.
/// A page this full may be cut short.
pub(super) const FULL_PAGE: u32 = 500;

/// Longest message searched for by its whole text, in words.
const EXACT_TEXT_WORDS: usize = 12;

/// Hits fetched to see which one is first.
const FIRST_HITS: u32 = 10;

/// A rule both engines must follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Invariant {
    /// Searching a message's whole text finds it, or a copy of it, first.
    ExactTextFirst,
    /// The filtered hits are those unfiltered hits that satisfy the filter.
    /// On the canary they are exactly the expected ones.
    FilterSubset,
    /// Sorted by newest, both engines return the same messages, newest
    /// first. On live messages, each returns the one the search came from,
    /// and OpenSearch at least Postgres's: it also matches other forms of a
    /// word.
    NewestSameSet,
    /// A short message with both words ranks above a long one with the same
    /// words far apart. Canary only.
    ShortBeatsScattered,
}

impl Invariant {
    /// Every rule.
    pub const ALL: [Self; 4] = [
        Self::ExactTextFirst,
        Self::FilterSubset,
        Self::NewestSameSet,
        Self::ShortBeatsScattered,
    ];

    /// The rules checked on live messages too.
    pub const LIVE: [Self; 3] = [
        Self::ExactTextFirst,
        Self::FilterSubset,
        Self::NewestSameSet,
    ];

    /// The name metrics use.
    pub fn label(self) -> &'static str {
        match self {
            Self::ExactTextFirst => "exact_text_first",
            Self::FilterSubset => "filter_subset",
            Self::NewestSameSet => "newest_same_set",
            Self::ShortBeatsScattered => "short_beats_scattered",
        }
    }
}

/// Which messages a rule was checked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The seeded canary messages.
    Canary,
    /// Messages drawn at random.
    Live,
}

impl Source {
    /// The name metrics use.
    pub fn label(self) -> &'static str {
        match self {
            Self::Canary => "canary",
            Self::Live => "live",
        }
    }
}

/// What a check found. Only [`Outcome::Pass`] passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// The rule holds.
    Pass,
    /// The rule is broken.
    Fail,
    /// The check could not tell.
    Inconclusive,
}

impl Outcome {
    /// Every outcome.
    pub const ALL: [Self; 3] = [Self::Pass, Self::Fail, Self::Inconclusive];

    /// The name metrics use.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Inconclusive => "inconclusive",
        }
    }
}

/// One check of one rule on one engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// The rule.
    pub invariant: Invariant,
    /// Where it was checked.
    pub source: Source,
    /// The engine checked.
    pub engine: Engine,
    /// What was found.
    pub outcome: Outcome,
    /// Why it didn't pass, without any message or query text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The message the search came from, then the messages that broke the
    /// rule, up to ten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<EventId>,
}

/// What the reason of a check says when its search failed.
const SEARCH_FAILED: &str = " search failed: ";

impl Check {
    /// Whether a search failed, so the rule was not checked.
    pub(super) fn search_failed(&self) -> bool {
        let reason = self.reason.as_deref();
        reason.is_some_and(|reason| reason.contains(SEARCH_FAILED))
    }
}

/// How many checks of a rule had each outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCounts {
    /// The rule.
    pub invariant: Invariant,
    /// Where it was checked.
    pub source: Source,
    /// The engine checked.
    pub engine: Engine,
    /// Checks that passed.
    pub pass: u32,
    /// Checks that failed.
    pub fail: u32,
    /// Checks that could not tell.
    pub inconclusive: u32,
}

/// The result of one invariants run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantReport {
    /// [`super::REPORT_VERSION`].
    pub version: u32,
    /// The community searched.
    pub community: Uuid,
    /// When the run started, in Unix seconds.
    pub started_at: i64,
    /// The seed live messages were drawn with.
    pub seed: u64,
    /// The engines that ran.
    pub engines: Vec<Engine>,
    /// The index OpenSearch searched, if it ran.
    pub index: Option<SearchedIndex>,
    /// Why the run ended early, if it did. The report holds the checks made
    /// until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// Whether each engine follows every rule on the canary: the gated part.
    pub canary: BTreeMap<Engine, Outcome>,
    /// Checks per rule, source and engine.
    pub counts: Vec<CheckCounts>,
    /// Every check that didn't pass.
    pub problems: Vec<Check>,
}

impl InvariantReport {
    /// Read a saved report.
    pub fn from_json(json: &str) -> Result<Self, EvalError> {
        super::report::read_report(json)
    }
}

/// How an invariants run draws its live messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvariantOptions {
    /// Live messages to check each rule on.
    pub messages: usize,
    /// Decides which messages are drawn.
    pub seed: u64,
    /// The time to measure ages from, in Unix seconds.
    pub now: i64,
    /// Age of the youngest message searched, canary included.
    pub min_age: Duration,
}

impl InvariantOptions {
    /// The usual run: 50 live messages per rule.
    pub fn new(seed: u64, now: i64) -> Self {
        Self {
            messages: 50,
            seed,
            now,
            min_age: DEFAULT_MIN_AGE,
        }
    }
}

/// What a check found, before it is tied to a rule and an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    outcome: Outcome,
    reason: Option<String>,
    events: Vec<[u8; 32]>,
}

impl Finding {
    const PASS: Self = Self {
        outcome: Outcome::Pass,
        reason: None,
        events: Vec::new(),
    };

    fn fail(reason: &'static str, events: Vec<[u8; 32]>) -> Self {
        Self {
            outcome: Outcome::Fail,
            reason: Some(reason.into()),
            events,
        }
    }

    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Inconclusive,
            reason: Some(reason.into()),
            events: Vec::new(),
        }
    }
}

/// The checks of a run so far.
#[derive(Default)]
struct Checks {
    done: Vec<Check>,
    failures: Failures,
}

impl Checks {
    fn add(
        &mut self,
        invariant: Invariant,
        source: Source,
        engine: Engine,
        about: Option<[u8; 32]>,
        finding: Finding,
    ) {
        let broke = finding.events.into_iter().take(10);
        let events = if finding.outcome == Outcome::Pass {
            Vec::new()
        } else {
            about.into_iter().chain(broke).map(EventId).collect()
        };
        self.done.push(Check {
            invariant,
            source,
            engine,
            outcome: finding.outcome,
            reason: finding.reason,
            events,
        });
    }
}

const CUT_PAGE: &str = "too many matches to see them all";
const CHANGED: &str = "the message changed during the check";

impl Evaluator<'_> {
    /// Check every rule on `engines`, on the canary and on live messages.
    /// An engine not named is never contacted, except that the canary is
    /// always found through Postgres.
    ///
    /// A check whose search fails, retry included, is inconclusive. When an
    /// engine keeps failing, or a message can't be read, the run ends and the
    /// report holds the checks made until then.
    pub async fn invariants(
        &self,
        engines: &[Engine],
        options: &InvariantOptions,
    ) -> Result<InvariantReport, EvalError> {
        self.check_engines(engines)?;
        let channels = self.channels().await?;
        // Every search stops here, so a message posted or indexed during the
        // run can't make two searches disagree.
        let until = options.now - i64::try_from(options.min_age.as_secs()).unwrap_or(i64::MAX);
        let index = self.searched_index(engines).await?;
        let mut checks = Checks::default();
        let checked = async {
            self.check_canary(engines, &channels, until, &mut checks)
                .await?;
            self.check_live(engines, &channels, until, options, &mut checks)
                .await
        };
        let stopped = match checked.await {
            Ok(()) => {
                self.check_same_index(engines, &index).await?;
                None
            }
            Err(error) if checks.done.is_empty() => return Err(error),
            Err(error) => Some(error.to_string()),
        };
        Ok(InvariantReport {
            index,
            stopped,
            ..InvariantReport::new(*self.community.as_uuid(), options, engines, checks.done)
        })
    }

    /// Search `engine` for a check. A failed search is the finding of the
    /// check, unless the engine has failed too often in a row.
    async fn search(
        &self,
        engine: Engine,
        search: &EvalSearch<'_>,
        checks: &mut Checks,
    ) -> Result<Result<Page, Finding>, EvalError> {
        let searched = self.page_with_retry(engine, search).await;
        let failed =
            |kind| Finding::unknown(format!("the {}{SEARCH_FAILED}{kind}", engine.label()));
        Ok(checks.failures.count(engine, searched)?.map_err(failed))
    }

    async fn check_canary(
        &self,
        engines: &[Engine],
        channels: &[Uuid],
        until: i64,
        checks: &mut Checks,
    ) -> Result<(), EvalError> {
        let canary = match self.canary(channels, until).await {
            Err(EvalError::Search { engine, kind }) => Canary::Unusable(format!(
                "the {} search for it failed: {kind}",
                engine.label()
            )),
            canary => canary?,
        };
        let seeded = match canary {
            Canary::Seeded(seeded) => seeded,
            Canary::Unusable(why) => {
                for (&engine, invariant) in engines
                    .iter()
                    .flat_map(|engine| Invariant::ALL.map(|invariant| (engine, invariant)))
                {
                    checks.done.push(Check {
                        invariant,
                        source: Source::Canary,
                        engine,
                        outcome: Outcome::Inconclusive,
                        reason: Some(format!("canary not usable: {why}")),
                        events: Vec::new(),
                    });
                }
                return Ok(());
            }
        };
        let filter_messages = filter_messages(&seeded)?;
        for &engine in engines {
            // No date limit here, so OpenSearch ranks as it does for people,
            // with its age factor.
            for messages in seeded.values() {
                let message = &messages[0];
                if message.text.split_whitespace().count() > EXACT_TEXT_WORDS {
                    continue;
                }
                let search = first_hits(message.text.clone(), channels);
                let finding = self.exact_text(engine, &search, message, checks).await?;
                checks.add(
                    Invariant::ExactTextFirst,
                    Source::Canary,
                    engine,
                    Some(message.event_id),
                    finding,
                );
            }

            let search = first_hits(PAIR_QUERY.into(), channels);
            let ids = |key: &str| -> HashSet<[u8; 32]> {
                let messages = seeded.get(key).into_iter().flatten();
                messages.map(|message| message.event_id).collect()
            };
            let finding = match self.search(engine, &search, checks).await? {
                Ok(page) => short_first(&page, &ids("short"), &ids("long")),
                Err(failed) => failed,
            };
            let rule = Invariant::ShortBeatsScattered;
            checks.add(rule, Source::Canary, engine, None, finding);

            let everything = all_hits(FILTER_WORD.into(), channels, until);
            let unfiltered = self.search(engine, &everything, checks).await?;
            for filter in Filter::for_messages(&filter_messages) {
                let finding = match &unfiltered {
                    Ok(unfiltered) => {
                        let search = filter.apply(&everything, self.relay);
                        let expected = filter_messages
                            .iter()
                            .filter(|message| filter.keeps(message))
                            .map(|message| message.event_id)
                            .collect();
                        match self.search(engine, &search, checks).await? {
                            Ok(filtered) => exact_filter(unfiltered, &filtered, &expected),
                            Err(failed) => failed,
                        }
                    }
                    Err(failed) => failed.clone(),
                };
                let rule = Invariant::FilterSubset;
                checks.add(rule, Source::Canary, engine, None, finding);
            }

            let mut newest = everything;
            newest.sort = SearchSort::Newest;
            let expected = filter_messages.iter().map(|m| m.event_id).collect();
            let finding = match self.search(engine, &newest, checks).await? {
                Ok(page) => exact_newest(&page, &expected),
                Err(failed) => failed,
            };
            let rule = Invariant::NewestSameSet;
            checks.add(rule, Source::Canary, engine, None, finding);
        }
        Ok(())
    }

    async fn check_live(
        &self,
        engines: &[Engine],
        channels: &[Uuid],
        until: i64,
        options: &InvariantOptions,
        checks: &mut Checks,
    ) -> Result<(), EvalError> {
        let sample = self
            .sample(&ProbeOptions {
                probes: 0,
                corpus: (options.messages * 10).max(1_000),
                seed: options.seed,
                now: options.now,
                min_age: options.min_age,
            })
            .await?;
        let rarity = Rarity::of(sample.messages());
        let mut messages: Vec<&EvalMessage> = sample.messages().collect();
        messages.sort_by_key(|message| message.event_id);
        messages.shuffle(&mut StdRng::seed_from_u64(options.seed));

        let exact = messages
            .iter()
            .filter(|message| searchable_whole(&message.text))
            .take(options.messages);
        for message in exact {
            let Ok(target) = self.current(message.key()).await? else {
                continue;
            };
            for &engine in engines {
                let mut search = first_hits(target.text.clone(), channels);
                // A newer message that quotes this one may rank above it.
                search.until = Some(target.created_at);
                let finding = self.exact_text(engine, &search, &target, checks).await?;
                checks.add(
                    Invariant::ExactTextFirst,
                    Source::Live,
                    engine,
                    Some(target.event_id),
                    finding,
                );
            }
        }

        let with_a_word = messages
            .iter()
            .filter(|message| !rarity.rarest(&text::words(&message.text)).is_empty())
            .take(options.messages);
        for message in with_a_word {
            let Ok(target) = self.current(message.key()).await? else {
                continue;
            };
            // One word matches enough messages to filter, and the rarest is
            // the likeliest to have few enough matches to see them all.
            let words = text::words(&target.text);
            let Some(word) = rarity.rarest(&words).first().map(|word| word.text.clone()) else {
                continue;
            };
            let everything = all_hits(word, channels, until);
            self.check_live_filters(engines, &everything, &target, checks)
                .await?;
            self.check_live_newest(engines, everything, &target, checks)
                .await?;
        }
        Ok(())
    }

    async fn check_live_filters(
        &self,
        engines: &[Engine],
        everything: &EvalSearch<'_>,
        target: &EvalMessage,
        checks: &mut Checks,
    ) -> Result<(), EvalError> {
        for &engine in engines {
            let add = |checks: &mut Checks, finding| {
                let about = Some(target.event_id);
                checks.add(
                    Invariant::FilterSubset,
                    Source::Live,
                    engine,
                    about,
                    finding,
                );
            };
            let unfiltered = match self.search(engine, everything, checks).await? {
                Ok(page) if page.complete(FULL_PAGE) => page,
                Ok(_) => {
                    add(checks, Finding::unknown(CUT_PAGE));
                    continue;
                }
                Err(failed) => {
                    // None of its filters can be checked.
                    for _ in Filter::around(target) {
                        add(checks, failed.clone());
                    }
                    continue;
                }
            };
            let mut unfiltered = unfiltered;
            let mut filtered = Vec::new();
            for filter in Filter::around(target) {
                let search = filter.apply(everything, self.relay);
                filtered.push((filter, self.search(engine, &search, checks).await?));
            }
            // Read after every search, so a message changed between two of
            // them isn't one the filter lost or added.
            let pages = filtered
                .iter_mut()
                .filter_map(|(_, page)| page.as_mut().ok());
            let target = self
                .recheck(target.key(), pages.chain([&mut unfiltered]))
                .await?;
            for (filter, page) in filtered {
                let finding = match (page, &target) {
                    (Err(failed), _) => failed,
                    (Ok(_), Err(_)) => Finding::unknown(CHANGED),
                    (Ok(page), Ok(target)) => filter_subset(&unfiltered, &page, &filter, target),
                };
                add(checks, finding);
            }
        }
        Ok(())
    }

    async fn check_live_newest(
        &self,
        engines: &[Engine],
        mut newest: EvalSearch<'_>,
        target: &EvalMessage,
        checks: &mut Checks,
    ) -> Result<(), EvalError> {
        newest.sort = SearchSort::Newest;
        let mut pages = BTreeMap::new();
        for &engine in engines {
            pages.insert(engine, self.search(engine, &newest, checks).await?);
        }
        // Read after every engine has searched, so a message deleted between
        // two searches isn't one the later engine missed.
        let found = pages.values_mut().filter_map(|page| page.as_mut().ok());
        let now = self.recheck(target.key(), found).await?;
        for (&engine, page) in &pages {
            let finding = match (page, &now, pages.get(&Engine::Postgres)) {
                (Err(failed), _, _) => failed.clone(),
                (Ok(_), Err(_), _) => Finding::unknown(CHANGED),
                (Ok(page), Ok(target), None) => newest_holds(page, None, target),
                (Ok(page), Ok(target), Some(Ok(postgres))) => {
                    newest_holds(page, Some(postgres), target)
                }
                // There is nothing to compare OpenSearch's hits with.
                (Ok(_), _, Some(Err(failed))) => failed.clone(),
            };
            checks.add(
                Invariant::NewestSameSet,
                Source::Live,
                engine,
                Some(target.event_id),
                finding,
            );
        }
        Ok(())
    }

    /// Check that `search`, for the text of `target`, finds it first.
    async fn exact_text(
        &self,
        engine: Engine,
        search: &EvalSearch<'_>,
        target: &EvalMessage,
        checks: &mut Checks,
    ) -> Result<Finding, EvalError> {
        let mut page = match self.search(engine, search, checks).await? {
            Ok(page) => page,
            Err(failed) => return Ok(failed),
        };
        Ok(match self.recheck(target.key(), [&mut page]).await? {
            Ok(target) => exact_text_first(&page, &target),
            Err(_) => Finding::unknown(CHANGED),
        })
    }
}

/// Whether a live message can be searched for by its whole text.
fn searchable_whole(text: &str) -> bool {
    text.split_whitespace().count() <= EXACT_TEXT_WORDS
        && text::candidates(&text::words(text)).len() >= MIN_CANDIDATES
        && !uses_search_syntax(text)
}

/// A relevance search that only needs its first hits.
fn first_hits(q: String, channels: &[Uuid]) -> EvalSearch<'_> {
    EvalSearch::new(q, SearchMode::FullText, FIRST_HITS, channels)
}

/// A search for every match. Never in prefix mode, where OpenSearch needs
/// the whole last word and the engines rightly differ.
fn all_hits(q: String, channels: &[Uuid], until: i64) -> EvalSearch<'_> {
    let mut search = EvalSearch::new(q, SearchMode::FullText, FULL_PAGE, channels);
    search.until = Some(until);
    search
}

/// A filter to add to a search.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Filter {
    From(AuthorKind),
    Author([u8; 32]),
    Between(i64, i64),
}

impl Filter {
    /// Filters that each keep some of `messages`.
    fn for_messages(messages: &[&EvalMessage]) -> Vec<Self> {
        let mut times: Vec<_> = messages.iter().map(|message| message.created_at).collect();
        times.sort_unstable();
        times.dedup();
        let mut filters = vec![
            Self::From(AuthorKind::Person),
            Self::From(AuthorKind::Agent),
        ];
        if let Some(message) = messages.first() {
            filters.push(Self::Author(message.pubkey));
            // Leaves a message out on each side when three were posted at
            // different times, so an ignored bound shows.
            let inside = match times.len() {
                0..=2 => &times[..],
                len => &times[1..len - 1],
            };
            filters.push(Self::Between(inside[0], inside[inside.len() - 1]));
        }
        filters
    }

    /// Filters that keep or could keep `target`.
    fn around(target: &EvalMessage) -> [Self; 4] {
        const DAY: i64 = 86_400;
        [
            Self::From(AuthorKind::Person),
            Self::From(AuthorKind::Agent),
            Self::Author(target.pubkey),
            Self::Between(target.created_at - DAY, target.created_at + DAY),
        ]
    }

    fn apply<'a>(&self, search: &EvalSearch<'a>, relay: [u8; 32]) -> EvalSearch<'a> {
        let mut search = search.clone();
        match *self {
            Self::From(kind) => search.from = Some(AuthorFilter { kind, relay }),
            Self::Author(author) => search.authors = Some(vec![author]),
            Self::Between(since, until) => {
                search.since = Some(since);
                search.until = Some(search.until.map_or(until, |limit| limit.min(until)));
            }
        }
        search
    }

    fn keeps(&self, message: &EvalMessage) -> bool {
        match self {
            Self::From(kind) => message.author == *kind,
            Self::Author(author) => message.pubkey == *author,
            Self::Between(since, until) => (since..=until).contains(&&message.created_at),
        }
    }
}

fn exact_text_first(page: &Page, target: &EvalMessage) -> Finding {
    match page.hits.first() {
        None => Finding::fail("not found", Vec::new()),
        Some(first)
            if first.event_id == target.event_id
                || text::normalized(&first.text) == text::normalized(&target.text) =>
        {
            Finding::PASS
        }
        Some(first) => Finding::fail("another message ranks first", vec![first.event_id]),
    }
}

fn short_first(page: &Page, short: &HashSet<[u8; 32]>, long: &HashSet<[u8; 32]>) -> Finding {
    let position = |ids: &HashSet<_>| page.hits.iter().position(|hit| ids.contains(&hit.event_id));
    match (position(short), position(long)) {
        (Some(short), Some(long)) if short < long => Finding::PASS,
        (Some(_), Some(long)) => Finding::fail(
            "the long message ranks above",
            vec![page.hits[long].event_id],
        ),
        _ => Finding::fail(
            "a canary message is not found",
            short.union(long).copied().collect(),
        ),
    }
}

/// On the canary the filtered hits must be exactly the expected ones: an
/// engine that returns nothing would pass a subset check.
fn exact_filter(unfiltered: &Page, filtered: &Page, expected: &HashSet<[u8; 32]>) -> Finding {
    let ids = filtered.ids();
    if ids != *expected {
        let wrong = ids.symmetric_difference(expected).copied().collect();
        return Finding::fail("the filter keeps the wrong messages", wrong);
    }
    let all = unfiltered.ids();
    let extra: Vec<_> = ids.difference(&all).copied().collect();
    if !extra.is_empty() {
        Finding::fail("found only with the filter", extra)
    } else if ids == all {
        // An ignored filter would look the same.
        Finding::unknown("the filter leaves no message out")
    } else {
        Finding::PASS
    }
}

/// On live messages the filtered hits are the unfiltered ones that satisfy
/// the filter, `target`, which both searches came from, among them. An edit
/// between two searches can add or remove a match, so an edited message
/// breaks neither.
fn filter_subset(
    unfiltered: &Page,
    filtered: &Page,
    filter: &Filter,
    target: &EvalMessage,
) -> Finding {
    if !filtered.complete(FULL_PAGE) {
        return Finding::unknown(CUT_PAGE);
    }
    let (all, kept) = (unfiltered.ids(), filtered.ids());
    let mut wrong = Vec::new();
    let mut extra = Vec::new();
    for hit in &filtered.hits {
        if !filter.keeps(hit) {
            wrong.push(hit.event_id);
        // An edit between the two searches can add a match.
        } else if !all.contains(&hit.event_id) && !hit.edited {
            extra.push(hit.event_id);
        }
    }
    if !wrong.is_empty() {
        Finding::fail("a hit doesn't satisfy the filter", wrong)
    } else if !extra.is_empty() {
        Finding::fail("found only with the filter", extra)
    } else {
        let missing: Vec<_> = unfiltered
            .hits
            .iter()
            .chain([target])
            .filter(|hit| filter.keeps(hit) && !hit.edited && !kept.contains(&hit.event_id))
            .map(|hit| hit.event_id)
            .collect();
        if !missing.is_empty() {
            Finding::fail("the filter loses a message it should keep", missing)
        } else if !all.contains(&target.event_id) {
            // An engine that finds nothing satisfies any filter.
            Finding::unknown("the message is not found without the filter")
        } else {
            Finding::PASS
        }
    }
}

fn newest_first(page: &Page) -> Finding {
    let late = page
        .hits
        .windows(2)
        .find(|pair| pair[0].created_at < pair[1].created_at)
        .map(|pair| pair[1].event_id);
    match late {
        Some(id) => Finding::fail("not sorted newest first", vec![id]),
        None => Finding::PASS,
    }
}

fn exact_newest(page: &Page, expected: &HashSet<[u8; 32]>) -> Finding {
    let ids = page.ids();
    if ids != *expected {
        let wrong = ids.symmetric_difference(expected).copied().collect();
        return Finding::fail("not the expected messages", wrong);
    }
    newest_first(page)
}

/// `page` holds `target`, which the search came from, and every hit of
/// `postgres` that was never edited. Edits differ rightly: Postgres searches
/// a message's first text and OpenSearch its latest.
fn newest_holds(page: &Page, postgres: Option<&Page>, target: &EvalMessage) -> Finding {
    if !page.complete(FULL_PAGE) || postgres.is_some_and(|page| !page.complete(FULL_PAGE)) {
        return Finding::unknown(CUT_PAGE);
    }
    let found = page.ids();
    if !found.contains(&target.event_id) {
        return Finding::fail("not found", Vec::new());
    }
    let missing: Vec<_> = postgres
        .into_iter()
        .flat_map(|page| &page.hits)
        .filter(|hit| !hit.edited && !found.contains(&hit.event_id))
        .map(|hit| hit.event_id)
        .collect();
    if missing.is_empty() {
        newest_first(page)
    } else {
        Finding::fail("messages Postgres finds are missing", missing)
    }
}

impl InvariantReport {
    fn new(
        community: Uuid,
        options: &InvariantOptions,
        engines: &[Engine],
        checks: Vec<Check>,
    ) -> Self {
        let canary = engines
            .iter()
            .map(|&engine| (engine, canary_verdict(&checks, engine)))
            .collect();
        let mut counts: BTreeMap<_, [u32; 3]> = BTreeMap::new();
        for check in &checks {
            let key = (check.invariant, check.source, check.engine);
            counts.entry(key).or_default()[check.outcome as usize] += 1;
        }
        Self {
            version: super::REPORT_VERSION,
            community,
            started_at: options.now,
            seed: options.seed,
            engines: engines.to_vec(),
            index: None,
            stopped: None,
            canary,
            counts: counts
                .into_iter()
                .map(
                    |((invariant, source, engine), [pass, fail, inconclusive])| CheckCounts {
                        invariant,
                        source,
                        engine,
                        pass,
                        fail,
                        inconclusive,
                    },
                )
                .collect(),
            problems: checks
                .into_iter()
                .filter(|check| check.outcome != Outcome::Pass)
                .collect(),
        }
    }
}

/// Pass only when `engine` was checked on every rule and passed each check.
fn canary_verdict(checks: &[Check], engine: Engine) -> Outcome {
    let of_engine: Vec<_> = checks
        .iter()
        .filter(|check| check.engine == engine && check.source == Source::Canary)
        .collect();
    if of_engine.iter().any(|c| c.outcome == Outcome::Fail) {
        return Outcome::Fail;
    }
    let passed = |invariant| {
        let mut of_rule = of_engine
            .iter()
            .filter(|check| check.invariant == invariant)
            .peekable();
        of_rule.peek().is_some() && of_rule.all(|check| check.outcome == Outcome::Pass)
    };
    if Invariant::ALL.into_iter().all(passed) {
        Outcome::Pass
    } else {
        Outcome::Inconclusive
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::message;
    use super::*;

    fn person(id: u8) -> EvalMessage {
        message(id, &format!("message {id}"), AuthorKind::Person)
    }

    fn page(ids: &[u8]) -> Page {
        super::super::tests::page(ids.iter().map(|id| person(*id)).collect())
    }

    fn ids(ids: &[u8]) -> HashSet<[u8; 32]> {
        ids.iter().map(|id| [*id; 32]).collect()
    }

    #[test]
    fn exact_text_must_be_first_and_a_copy_counts() {
        let mut copied = page(&[2, 1]);
        copied.hits[0].text = "Message  1".into();
        let outcome = |page: &Page| exact_text_first(page, &person(1)).outcome;
        assert_eq!(outcome(&page(&[1, 3])), Outcome::Pass);
        assert_eq!(outcome(&copied), Outcome::Pass);
        assert_eq!(outcome(&page(&[3, 1])), Outcome::Fail);
        assert_eq!(outcome(&page(&[])), Outcome::Fail);
    }

    #[test]
    fn a_reordered_ranking_fails_short_against_long() {
        let outcome = |hits: &[u8]| short_first(&page(hits), &ids(&[1]), &ids(&[2])).outcome;
        assert_eq!(outcome(&[1, 2]), Outcome::Pass);
        assert_eq!(outcome(&[2, 1]), Outcome::Fail);
        assert_eq!(outcome(&[1]), Outcome::Fail);
    }

    #[test]
    fn an_empty_filtered_page_fails_on_the_canary() {
        let outcome =
            |filtered: &[u8]| exact_filter(&page(&[3, 2]), &page(filtered), &ids(&[2])).outcome;
        assert_eq!(outcome(&[2]), Outcome::Pass);
        assert_eq!(outcome(&[]), Outcome::Fail);
        assert_eq!(outcome(&[3, 2]), Outcome::Fail);
        let missing = exact_filter(&page(&[3]), &page(&[2]), &ids(&[2]));
        assert_eq!(missing.outcome, Outcome::Fail);
        // A filter that keeps everything looks the same when it is ignored.
        let keeps_all = exact_filter(&page(&[2]), &page(&[2]), &ids(&[2]));
        assert_eq!(keeps_all.outcome, Outcome::Inconclusive);
    }

    #[test]
    fn a_live_filter_must_hold_for_every_hit_and_add_none() {
        let filter = Filter::From(AuthorKind::Person);
        let outcome =
            |filtered: &Page| filter_subset(&page(&[1, 2]), filtered, &filter, &person(1)).outcome;
        assert_eq!(outcome(&page(&[2, 1])), Outcome::Pass);
        let mut agent = page(&[1, 2]);
        agent.hits[1].author = AuthorKind::Agent;
        assert_eq!(outcome(&agent), Outcome::Fail);
        let mut found_late = page(&[1, 2, 3]);
        assert_eq!(outcome(&found_late), Outcome::Fail, "not found unfiltered");
        found_late.hits[2].edited = true;
        assert_eq!(outcome(&found_late), Outcome::Pass, "edited meanwhile");
    }

    #[test]
    fn a_live_filter_must_keep_every_hit_it_fits() {
        let filter = Filter::From(AuthorKind::Person);
        let outcome = |unfiltered: &Page, filtered: &[u8], filter: &Filter| {
            filter_subset(unfiltered, &page(filtered), filter, &person(1)).outcome
        };
        let mut both = page(&[1, 2]);
        assert_eq!(outcome(&both, &[], &filter), Outcome::Fail);
        assert_eq!(outcome(&both, &[2], &filter), Outcome::Fail);
        assert_eq!(outcome(&both, &[1], &filter), Outcome::Fail);
        both.hits[1].edited = true;
        assert_eq!(outcome(&both, &[1], &filter), Outcome::Pass, "edited");
        // An engine that finds nothing at all.
        assert_eq!(outcome(&page(&[]), &[], &filter), Outcome::Fail);
        // This filter rightly leaves the message out, if it was ever in.
        let agents = Filter::From(AuthorKind::Agent);
        assert_eq!(outcome(&both, &[], &agents), Outcome::Pass);
        assert_eq!(outcome(&page(&[]), &[], &agents), Outcome::Inconclusive);
    }

    #[test]
    fn the_canary_date_filter_leaves_a_message_out_on_each_side() {
        let between = |times: &[u8]| {
            let messages: Vec<_> = times.iter().map(|time| person(*time)).collect();
            Filter::for_messages(&messages.iter().collect::<Vec<_>>()).pop()
        };
        assert_eq!(between(&[4, 1, 3, 2]), Some(Filter::Between(2, 3)));
        assert_eq!(between(&[1, 3, 2, 3]), Some(Filter::Between(2, 2)));
        // Posted too fast for that, the filter still keeps some.
        assert_eq!(between(&[1, 2]), Some(Filter::Between(1, 2)));
        assert_eq!(between(&[1, 1]), Some(Filter::Between(1, 1)));
    }

    #[test]
    fn newest_needs_complete_pages_every_postgres_hit_and_the_order() {
        let outcome = |opensearch: &Page, postgres: &Page| {
            newest_holds(opensearch, Some(postgres), &person(2)).outcome
        };
        assert_eq!(outcome(&page(&[3, 2, 1]), &page(&[2, 1])), Outcome::Pass);
        let mut edited = page(&[4, 2]);
        assert_eq!(outcome(&page(&[2]), &edited), Outcome::Fail);
        edited.hits[0].edited = true;
        assert_eq!(outcome(&page(&[2]), &edited), Outcome::Pass);
        assert_eq!(outcome(&page(&[2]), &page(&[2, 1])), Outcome::Fail);
        assert_eq!(outcome(&page(&[1, 2]), &page(&[2, 1])), Outcome::Fail);
        let mut cut = page(&[2, 1]);
        cut.raw = 500;
        assert_eq!(outcome(&cut, &page(&[2, 1])), Outcome::Inconclusive);
        assert_eq!(outcome(&page(&[2]), &cut), Outcome::Inconclusive);
        // Neither engine may lose the message the search came from.
        assert_eq!(outcome(&page(&[]), &page(&[])), Outcome::Fail);
        let alone = |page: &Page| newest_holds(page, None, &person(2)).outcome;
        assert_eq!(alone(&page(&[2, 1])), Outcome::Pass);
        assert_eq!(alone(&page(&[1, 2])), Outcome::Fail);
        assert_eq!(alone(&page(&[1])), Outcome::Fail);
        assert_eq!(alone(&page(&[])), Outcome::Fail);
        assert_eq!(alone(&cut), Outcome::Inconclusive);
        assert_eq!(
            exact_newest(&page(&[2]), &ids(&[1, 2])).outcome,
            Outcome::Fail
        );
    }

    #[test]
    fn searches_for_every_match_are_never_in_prefix_mode() {
        assert_eq!(all_hits("word".into(), &[], 0).mode, SearchMode::FullText);
    }

    #[test]
    fn whole_text_searches_skip_long_and_quoted_messages() {
        assert!(searchable_whole("restart osprey during migration"));
        assert!(!searchable_whole("restart \"osprey\" during migration"));
        assert!(!searchable_whole("restart osprey or migration tonight"));
        assert!(!searchable_whole("ok then"));
        assert!(!searchable_whole(&"osprey migration tonight ".repeat(5)));
    }

    #[test]
    fn the_canary_verdict_never_passes_by_skipping_a_rule() {
        let check = |invariant, outcome| Check {
            invariant,
            source: Source::Canary,
            engine: Engine::OpenSearch,
            outcome,
            reason: None,
            events: Vec::new(),
        };
        let mut checks: Vec<_> = Invariant::ALL
            .into_iter()
            .map(|invariant| check(invariant, Outcome::Pass))
            .collect();
        let verdict = |checks: &[Check]| canary_verdict(checks, Engine::OpenSearch);
        assert_eq!(verdict(&checks), Outcome::Pass);
        assert_eq!(verdict(&checks[1..]), Outcome::Inconclusive);
        assert_eq!(verdict(&[]), Outcome::Inconclusive);
        checks.push(check(Invariant::FilterSubset, Outcome::Inconclusive));
        assert_eq!(verdict(&checks), Outcome::Inconclusive);
        checks.push(check(Invariant::FilterSubset, Outcome::Fail));
        assert_eq!(verdict(&checks), Outcome::Fail);
        // A failure on live messages is explained, not gated.
        let live = Check {
            source: Source::Live,
            ..check(Invariant::FilterSubset, Outcome::Fail)
        };
        checks.truncate(4);
        checks.push(live);
        assert_eq!(verdict(&checks), Outcome::Pass);
    }
}
