//! Rules any sound engine follows. Breaking one is a defect to explain, not
//! a matter of taste.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use buzz_db::search::{AuthorFilter, AuthorKind};
use buzz_db::search_eval::EvalMessage;
use rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::canary::{Canary, FILTER_WORD, PAIR_QUERY};
use super::probes::{EventId, Rarity, MIN_CANDIDATES};
use super::run::ProbeOptions;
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
    /// Filtered hits satisfy the filter and are among the unfiltered hits.
    /// On the canary they are exactly the expected ones.
    FilterSubset,
    /// Sorted by newest, both engines return the same messages, newest
    /// first. On live messages, OpenSearch returns at least Postgres's: it
    /// also matches other forms of a word.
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
    /// Whether each engine follows every rule on the canary: the gated part.
    pub canary: BTreeMap<Engine, Outcome>,
    /// Checks per rule, source and engine.
    pub counts: Vec<CheckCounts>,
    /// Every check that didn't pass.
    pub problems: Vec<Check>,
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
    reason: Option<&'static str>,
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
            reason: Some(reason),
            events,
        }
    }

    fn unknown(reason: &'static str) -> Self {
        Self {
            outcome: Outcome::Inconclusive,
            reason: Some(reason),
            events: Vec::new(),
        }
    }
}

/// The checks of a run so far.
#[derive(Default)]
struct Checks(Vec<Check>);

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
        self.0.push(Check {
            invariant,
            source,
            engine,
            outcome: finding.outcome,
            reason: finding.reason.map(str::to_owned),
            events,
        });
    }
}

const CUT_PAGE: &str = "too many matches to see them all";

impl Evaluator<'_> {
    /// Check every rule on `engines`, on the canary and on live messages.
    /// An engine not named is never contacted, except that the canary is
    /// always found through Postgres.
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
        let mut checks = Checks::default();
        self.check_canary(engines, &channels, until, &mut checks)
            .await?;
        self.check_live(engines, &channels, until, options, &mut checks)
            .await?;
        Ok(InvariantReport::new(
            *self.community.as_uuid(),
            options,
            engines,
            checks.0,
        ))
    }

    async fn check_canary(
        &self,
        engines: &[Engine],
        channels: &[Uuid],
        until: i64,
        checks: &mut Checks,
    ) -> Result<(), EvalError> {
        let seeded = match self.canary(channels, until).await? {
            Canary::Seeded(seeded) => seeded,
            Canary::Unusable(why) => {
                for (&engine, invariant) in engines
                    .iter()
                    .flat_map(|engine| Invariant::ALL.map(|invariant| (engine, invariant)))
                {
                    checks.0.push(Check {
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
        let filter_messages: Vec<&EvalMessage> = seeded
            .values()
            .flatten()
            .filter(|message| message.text.contains(FILTER_WORD))
            .collect();
        for &engine in engines {
            let mut add = |invariant, about, finding| {
                checks.add(invariant, Source::Canary, engine, about, finding);
            };
            // No date limit here, so OpenSearch ranks as it does for people,
            // with its age factor.
            for messages in seeded.values() {
                let message = &messages[0];
                if message.text.split_whitespace().count() > EXACT_TEXT_WORDS {
                    continue;
                }
                let search = first_hits(message.text.clone(), channels);
                let page = self.page_with_retry(engine, &search).await?;
                let first = self.listed(&page.hits).await?;
                add(
                    Invariant::ExactTextFirst,
                    Some(message.event_id),
                    exact_text_first(&page, message, &first),
                );
            }

            let search = first_hits(PAIR_QUERY.into(), channels);
            let page = self.page_with_retry(engine, &search).await?;
            let ids = |key: &str| -> HashSet<[u8; 32]> {
                let messages = seeded.get(key).into_iter().flatten();
                messages.map(|message| message.event_id).collect()
            };
            add(
                Invariant::ShortBeatsScattered,
                None,
                short_first(&page, &ids("short"), &ids("long")),
            );

            let everything = all_hits(FILTER_WORD.into(), channels, until);
            let unfiltered = self.page_with_retry(engine, &everything).await?;
            for filter in Filter::for_messages(&filter_messages) {
                let filtered = self
                    .page_with_retry(engine, &filter.apply(&everything, self.relay))
                    .await?;
                let expected = filter_messages
                    .iter()
                    .filter(|message| filter.keeps(message))
                    .map(|message| message.event_id)
                    .collect();
                add(
                    Invariant::FilterSubset,
                    None,
                    exact_filter(&unfiltered, &filtered, &expected),
                );
            }

            let mut newest = everything;
            newest.sort = SearchSort::Newest;
            let page = self.page_with_retry(engine, &newest).await?;
            let expected = filter_messages.iter().map(|m| m.event_id).collect();
            add(
                Invariant::NewestSameSet,
                None,
                exact_newest(&page, &expected),
            );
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
            let Some(target) = self.unchanged(message).await? else {
                continue;
            };
            for &engine in engines {
                let mut search = first_hits(target.text.clone(), channels);
                // A newer message that quotes this one may rank above it.
                search.until = Some(target.created_at);
                let page = self.page_with_retry(engine, &search).await?;
                let first = self.listed(&page.hits).await?;
                checks.add(
                    Invariant::ExactTextFirst,
                    Source::Live,
                    engine,
                    Some(target.event_id),
                    exact_text_first(&page, &target, &first),
                );
            }
        }

        for message in messages.iter().take(options.messages) {
            let Some(target) = self.unchanged(message).await? else {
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
            let mut add = |finding| {
                checks.add(
                    Invariant::FilterSubset,
                    Source::Live,
                    engine,
                    Some(target.event_id),
                    finding,
                );
            };
            let unfiltered = self.page_with_retry(engine, everything).await?;
            if !unfiltered.complete(FULL_PAGE) {
                add(Finding::unknown(CUT_PAGE));
                continue;
            }
            for filter in Filter::around(target) {
                let filtered = self
                    .page_with_retry(engine, &filter.apply(everything, self.relay))
                    .await?;
                let hits = self.listed(&filtered.hits).await?;
                add(filter_subset(&unfiltered, &filtered, &hits, &filter));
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
            pages.insert(engine, self.page_with_retry(engine, &newest).await?);
        }
        let postgres = match pages.get(&Engine::Postgres) {
            Some(page) => Some((page, self.listed(&page.hits).await?)),
            None => None,
        };
        for (&engine, page) in &pages {
            let finding = match &postgres {
                Some((postgres, readable)) if engine == Engine::OpenSearch => {
                    newest_holds(page, postgres, readable)
                }
                _ => newest_first(page),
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

    /// `message` as it is now, unless it was edited, deleted or unlisted
    /// since it was drawn.
    async fn unchanged(&self, message: &EvalMessage) -> Result<Option<EvalMessage>, EvalError> {
        let key = (message.event_id, message.created_at);
        let now = self.listed(&[key]).await?.remove(&key.0);
        Ok(now.filter(|message| !message.edited))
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
        let mut filters = vec![
            Self::From(AuthorKind::Person),
            Self::From(AuthorKind::Agent),
        ];
        if let Some(message) = messages.first() {
            filters.push(Self::Author(message.pubkey));
            filters.push(Self::Between(
                times[times.len() / 2],
                times[times.len() - 1],
            ));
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

fn exact_text_first(
    page: &Page,
    target: &EvalMessage,
    readable: &HashMap<[u8; 32], EvalMessage>,
) -> Finding {
    let Some((first, _)) = page.hits.first() else {
        return Finding::fail("not found", Vec::new());
    };
    if *first == target.event_id {
        return Finding::PASS;
    }
    match readable.get(first) {
        Some(hit) if text::normalized(&hit.text) == text::normalized(&target.text) => Finding::PASS,
        Some(_) => Finding::fail("another message ranks first", vec![*first]),
        None => Finding::unknown("the first hit can't be read any more"),
    }
}

fn short_first(page: &Page, short: &HashSet<[u8; 32]>, long: &HashSet<[u8; 32]>) -> Finding {
    let position = |ids: &HashSet<_>| page.hits.iter().position(|(id, _)| ids.contains(id));
    match (position(short), position(long)) {
        (Some(short), Some(long)) if short < long => Finding::PASS,
        (Some(_), Some(long)) => {
            Finding::fail("the long message ranks above", vec![page.hits[long].0])
        }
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
    if extra.is_empty() {
        Finding::PASS
    } else {
        Finding::fail("found only with the filter", extra)
    }
}

/// `readable` holds the filtered hits whose text may be read now.
fn filter_subset(
    unfiltered: &Page,
    filtered: &Page,
    readable: &HashMap<[u8; 32], EvalMessage>,
    filter: &Filter,
) -> Finding {
    if !filtered.complete(FULL_PAGE) {
        return Finding::unknown(CUT_PAGE);
    }
    let all = unfiltered.ids();
    let mut wrong = Vec::new();
    let mut extra = Vec::new();
    for (id, _) in &filtered.hits {
        let Some(hit) = readable.get(id) else {
            continue;
        };
        if !filter.keeps(hit) {
            wrong.push(*id);
        // An edit between the two searches can add a match.
        } else if !all.contains(id) && !hit.edited {
            extra.push(*id);
        }
    }
    if !wrong.is_empty() {
        Finding::fail("a hit doesn't satisfy the filter", wrong)
    } else if !extra.is_empty() {
        Finding::fail("found only with the filter", extra)
    } else {
        Finding::PASS
    }
}

fn newest_first(page: &Page) -> Finding {
    let late = page
        .hits
        .windows(2)
        .find(|pair| pair[0].1 < pair[1].1)
        .map(|pair| pair[1].0);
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

/// Every Postgres hit that was never edited is an OpenSearch hit. Edits
/// differ rightly: Postgres searches a message's first text and OpenSearch
/// its latest.
fn newest_holds(
    opensearch: &Page,
    postgres: &Page,
    readable: &HashMap<[u8; 32], EvalMessage>,
) -> Finding {
    if !opensearch.complete(FULL_PAGE) || !postgres.complete(FULL_PAGE) {
        return Finding::unknown(CUT_PAGE);
    }
    let found = opensearch.ids();
    let missing: Vec<_> = postgres
        .hits
        .iter()
        .map(|(id, _)| *id)
        .filter(|id| !found.contains(id) && readable.get(id).is_some_and(|hit| !hit.edited))
        .collect();
    if missing.is_empty() {
        newest_first(opensearch)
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
    use super::*;

    fn message(id: u8, author: AuthorKind) -> EvalMessage {
        EvalMessage {
            event_id: [id; 32],
            created_at: i64::from(id),
            pubkey: [id; 32],
            author,
            channel_id: Uuid::nil(),
            text: format!("message {id}"),
            edited: false,
        }
    }

    fn readable(messages: Vec<EvalMessage>) -> HashMap<[u8; 32], EvalMessage> {
        messages.into_iter().map(|m| (m.event_id, m)).collect()
    }

    fn page(ids: &[u8]) -> Page {
        Page {
            raw: ids.len(),
            hits: ids.iter().map(|id| ([*id; 32], i64::from(*id))).collect(),
        }
    }

    fn ids(ids: &[u8]) -> HashSet<[u8; 32]> {
        ids.iter().map(|id| [*id; 32]).collect()
    }

    #[test]
    fn exact_text_must_be_first_and_a_copy_counts() {
        let target = message(1, AuthorKind::Person);
        let copy = EvalMessage {
            text: "Message  1".into(),
            ..message(2, AuthorKind::Person)
        };
        let all = readable(vec![target.clone(), copy, message(3, AuthorKind::Person)]);
        let outcome = |hits: &[u8]| exact_text_first(&page(hits), &target, &all).outcome;
        assert_eq!(outcome(&[1, 3]), Outcome::Pass);
        assert_eq!(outcome(&[2, 1]), Outcome::Pass);
        assert_eq!(outcome(&[3, 1]), Outcome::Fail);
        assert_eq!(outcome(&[]), Outcome::Fail);
        assert_eq!(outcome(&[9, 1]), Outcome::Inconclusive);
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
    }

    #[test]
    fn a_live_filter_must_hold_for_every_hit_and_add_none() {
        let mut edited = message(4, AuthorKind::Person);
        edited.edited = true;
        let all = readable(vec![
            message(1, AuthorKind::Person),
            message(2, AuthorKind::Agent),
            message(3, AuthorKind::Person),
            edited,
        ]);
        let filter = Filter::From(AuthorKind::Person);
        let outcome =
            |filtered: &[u8]| filter_subset(&page(&[1, 2]), &page(filtered), &all, &filter).outcome;
        assert_eq!(outcome(&[1]), Outcome::Pass);
        assert_eq!(outcome(&[1, 2]), Outcome::Fail, "an agent's message");
        assert_eq!(outcome(&[1, 3]), Outcome::Fail, "not found unfiltered");
        assert_eq!(outcome(&[1, 4]), Outcome::Pass, "edited meanwhile");
        assert_eq!(outcome(&[1, 9]), Outcome::Pass, "gone meanwhile");
    }

    #[test]
    fn newest_needs_complete_pages_every_postgres_hit_and_the_order() {
        let mut edited = message(4, AuthorKind::Person);
        edited.edited = true;
        let all = readable(vec![
            message(1, AuthorKind::Person),
            message(2, AuthorKind::Person),
            edited,
        ]);
        let outcome =
            |opensearch: &Page, postgres: &Page| newest_holds(opensearch, postgres, &all).outcome;
        assert_eq!(outcome(&page(&[3, 2, 1]), &page(&[2, 1])), Outcome::Pass);
        assert_eq!(outcome(&page(&[2]), &page(&[4, 2])), Outcome::Pass);
        assert_eq!(outcome(&page(&[2]), &page(&[2, 1])), Outcome::Fail);
        assert_eq!(outcome(&page(&[1, 2]), &page(&[2, 1])), Outcome::Fail);
        let mut cut = page(&[2, 1]);
        cut.raw = 500;
        assert_eq!(outcome(&cut, &page(&[2, 1])), Outcome::Inconclusive);
        assert_eq!(outcome(&page(&[2]), &cut), Outcome::Inconclusive);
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
