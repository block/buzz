//! A probe run: draw messages, build probes, search each engine, and find
//! where the targets rank.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use buzz_db::search::AuthorKind;
use buzz_db::search_eval::{
    EvalMessage, SampleHolds, SampleStratum, SAMPLE_OFFSETS_MAX, SAMPLE_ROWS_PER_OFFSET,
};
use rand::{rngs::StdRng, RngExt, SeedableRng};

use super::canary::canary_texts;
use super::probes::{self, Probe, Rarity, Shape};
use super::report::{
    Age, AgentShare, Dropped, EngineRank, FailedSearch, Measured, ProbeReport, ProbeResult,
};
use super::score::RANK_LIMIT;
use super::stems::STEM_PAIRS;
use super::{
    text, Changed, Engine, EvalError, EvalSearch, Evaluator, Page, DEFAULT_MIN_AGE,
    MAX_FAILURES_IN_A_ROW,
};

/// Failed searches in a row on each engine.
#[derive(Debug, Default)]
pub(super) struct Failures(BTreeMap<Engine, usize>);

impl Failures {
    /// Count `searched`, a search on `engine`. A failure is the inner error,
    /// as its kind, until there are too many in a row: then it ends the run.
    pub(super) fn count(
        &mut self,
        engine: Engine,
        searched: Result<Page, EvalError>,
    ) -> Result<Result<Page, String>, EvalError> {
        let in_a_row = self.0.entry(engine).or_default();
        match searched {
            Ok(page) => {
                *in_a_row = 0;
                Ok(Ok(page))
            }
            Err(EvalError::Search { engine, kind }) => {
                *in_a_row += 1;
                if *in_a_row >= MAX_FAILURES_IN_A_ROW {
                    return Err(EvalError::Search { engine, kind });
                }
                Ok(Err(kind))
            }
            Err(error) => Err(error),
        }
    }
}

/// How a probe run draws its messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOptions {
    /// Most probes to build, shared evenly between the shapes.
    pub probes: usize,
    /// Messages to count the rarity of words over.
    pub corpus: usize,
    /// Decides which messages are drawn, for the same stored messages and
    /// the same `now`.
    pub seed: u64,
    /// The time to measure ages from, in Unix seconds.
    pub now: i64,
    /// Age of the youngest message drawn.
    pub min_age: Duration,
}

impl ProbeOptions {
    /// The usual run: up to 450 probes over a corpus of 5,000 messages.
    pub fn new(seed: u64, now: i64) -> Self {
        Self {
            probes: 450,
            corpus: 5_000,
            seed,
            now,
            min_age: DEFAULT_MIN_AGE,
        }
    }
}

/// Where a run's probes come from.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeSource {
    /// Messages drawn at random.
    Sample,
    /// The probes of an earlier run of the same community, to compare two
    /// configurations on equal terms.
    Saved(Box<ProbeReport>),
}

impl Evaluator<'_> {
    /// Run probes on `engines` and score them. An engine not named is never
    /// contacted.
    pub async fn probe(
        &self,
        engines: &[Engine],
        source: ProbeSource,
        options: &ProbeOptions,
    ) -> Result<ProbeReport, EvalError> {
        let mut measured = Measured::default();
        self.measure(engines, source, options, &mut measured)
            .await?;
        Ok(ProbeReport::new(
            *self.community.as_uuid(),
            options.now,
            options.seed,
            engines,
            measured,
        ))
    }

    /// Run probes on `engines` without scoring them. `measured`, empty at
    /// first, holds what was gathered even if the run doesn't finish.
    pub(super) async fn measure(
        &self,
        engines: &[Engine],
        source: ProbeSource,
        options: &ProbeOptions,
        measured: &mut Measured,
    ) -> Result<(), EvalError> {
        self.check_engines(engines)?;
        let channels = self.channels().await?;
        measured.index = self.searched_index(engines).await?;
        let probes = match source {
            ProbeSource::Sample => {
                let sample = self.sample(options).await?;
                measured.corpus = sample.corpus;
                sample.probes(options)
            }
            ProbeSource::Saved(report) => {
                if report.community != *self.community.as_uuid() {
                    return Err(EvalError::Invalid(
                        "the saved report is of another community".into(),
                    ));
                }
                report.probes()
            }
        };
        let canary = canary_texts()?;
        let mut failures = Failures::default();
        for probe in probes {
            let key = (probe.event_id.0, probe.created_at);
            let Some(target) = measured.dropped.or_count(self.current(key).await?) else {
                continue;
            };
            let q = probes::query(probe.shape, &probe.selector, &target.text)
                // A report of a build that sampled the canary can hold it.
                .filter(|_| !canary.contains(&text::normalized(&target.text)));
            let Some(q) = q else {
                measured.dropped.unfit += 1;
                continue;
            };
            let search = EvalSearch::new(q, probe.shape.mode(), RANK_LIMIT, &channels);
            let mut pages = Vec::with_capacity(engines.len());
            for &engine in engines {
                let searched = self.page_with_retry(engine, &search).await;
                if let Err(EvalError::Search { engine, kind }) = &searched {
                    measured.failed.push(FailedSearch {
                        probe: probe.clone(),
                        engine: *engine,
                        kind: kind.clone(),
                    });
                }
                if let Ok(page) = failures.count(engine, searched)? {
                    pages.push((engine, page));
                }
            }
            // Scoring one engine alone would unpair the shape's means.
            if pages.len() < engines.len() {
                continue;
            }
            let recheck = self.recheck(key, pages.iter_mut().map(|(_, page)| page));
            let Some(target) = measured.dropped.or_count(recheck.await?) else {
                continue;
            };
            measured.results.push(ProbeResult {
                author: target.author.into(),
                age: Age::of(target.created_at, options.now),
                ranks: pages
                    .iter()
                    .map(|(engine, page)| (*engine, rank(page, &target)))
                    .collect::<BTreeMap<_, _>>(),
                probe,
            });
        }
        self.check_same_index(engines, &measured.index).await?;
        Ok(())
    }

    /// The message of `key` as it is now, if it can still be searched for.
    pub(super) async fn current(
        &self,
        key: ([u8; 32], i64),
    ) -> Result<Result<EvalMessage, Changed>, EvalError> {
        self.recheck(key, []).await
    }

    /// Draw the corpus, and the messages for the shapes that few messages
    /// fit, from each stratum of age and kind of author. Never the canary's:
    /// its made-up words say nothing about the messages people search for.
    pub(super) async fn sample(&self, options: &ProbeOptions) -> Result<Sample, EvalError> {
        let mut rng = StdRng::seed_from_u64(options.seed);
        let newest = options.now - i64::try_from(options.min_age.as_secs()).unwrap_or(i64::MAX);
        let mut sample = Sample::default();
        let Some(oldest) = self
            .service
            .store
            .oldest_searchable_message(self.community)
            .await?
        else {
            return Ok(sample);
        };
        let plurals = STEM_PAIRS.iter().map(|(plural, _)| plural.to_string());
        let plurals = SampleHolds::AnyWord(plurals.collect());
        let strata = Age::ALL.len() * 2;
        let per_shape = options.probes.div_ceil(Shape::ALL.len());
        let canary = canary_texts()?;
        let mut until = newest;
        for age in Age::ALL {
            let since = age.limit().map_or(oldest, |limit| options.now - limit);
            for author in [AuthorKind::Person, AuthorKind::Agent] {
                let mut stratum = Stratum::default();
                let mut draw = Draw {
                    since: since.max(oldest),
                    until,
                    author,
                    canary: &canary,
                    rng: &mut rng,
                };
                stratum.corpus = self
                    .draw(&mut draw, SampleHolds::Any, options.corpus.div_ceil(strata))
                    .await?;
                // Twice a stratum's share, as not every message fits.
                let wanted = 2 * per_shape.div_ceil(strata);
                for (shape, holds) in [
                    (Shape::Accent, SampleHolds::AccentedLetter),
                    (Shape::Stem, plurals.clone()),
                    (Shape::Url, SampleHolds::Link),
                ] {
                    let messages = self.draw(&mut draw, holds, wanted).await?;
                    stratum.for_shape.insert(shape, messages);
                }
                sample.corpus += stratum.corpus.len();
                sample.strata.push(stratum);
            }
            // A bucket newer than `min_age` allows is empty, and its end is no
            // limit.
            until = until.min(since - 1);
        }
        Ok(sample)
    }

    /// Up to `wanted` different messages around random times. Ends early
    /// when random times keep finding nothing new.
    async fn draw(
        &self,
        draw: &mut Draw<'_>,
        holds: SampleHolds,
        wanted: usize,
    ) -> Result<Vec<EvalMessage>, EvalError> {
        let mut stratum = SampleStratum {
            since: draw.since,
            author: draw.author,
            holds,
            skip: Vec::new(),
        };
        let mut found: BTreeMap<[u8; 32], EvalMessage> = BTreeMap::new();
        if draw.since > draw.until {
            return Ok(Vec::new());
        }
        let per_call = SAMPLE_OFFSETS_MAX * SAMPLE_ROWS_PER_OFFSET as usize;
        // The canary may be the newest messages for most random times, and
        // each call passes over at least one more of it.
        let calls = 3 * wanted.div_ceil(per_call) + 2 + draw.canary.len();
        for _ in 0..calls {
            let missing = wanted.saturating_sub(found.len());
            if missing == 0 {
                break;
            }
            let offsets: Vec<i64> = (0..SAMPLE_OFFSETS_MAX)
                .map(|_| draw.rng.random_range(draw.since..=draw.until))
                .collect();
            let keys = self
                .service
                .store
                .sample_messages(self.community, &stratum, &offsets, self.relay)
                .await?;
            let before = (found.len(), stratum.skip.len());
            for (id, message) in self.listed(&keys).await? {
                if draw.canary.contains(&text::normalized(&message.text)) {
                    // Or it would hide the messages just before it.
                    stratum.skip.push(id);
                } else if !message.edited {
                    found.insert(id, message);
                }
            }
            if (found.len(), stratum.skip.len()) == before {
                break;
            }
        }
        // The last call can bring more than were missing. Ids are hashes, so
        // the first ones are as random as any.
        Ok(found.into_values().take(wanted).collect())
    }
}

impl Dropped {
    /// The message, or `None` with its loss counted.
    fn or_count(&mut self, message: Result<EvalMessage, Changed>) -> Option<EvalMessage> {
        match message {
            Ok(message) => return Some(message),
            Err(Changed::Unreadable) => self.unreadable += 1,
            Err(Changed::Edited) => self.edited += 1,
        }
        None
    }
}

/// Which stratum to draw from, and the randomness to draw with.
struct Draw<'r> {
    since: i64,
    until: i64,
    author: AuthorKind,
    /// Normalized texts to leave out.
    canary: &'r HashSet<String>,
    rng: &'r mut StdRng,
}

/// The messages drawn for one run.
#[derive(Debug, Default)]
pub(super) struct Sample {
    pub(super) corpus: usize,
    strata: Vec<Stratum>,
}

/// One age bucket and kind of author.
#[derive(Debug, Default)]
struct Stratum {
    corpus: Vec<EvalMessage>,
    for_shape: BTreeMap<Shape, Vec<EvalMessage>>,
}

impl Sample {
    /// Every message of the corpus.
    pub(super) fn messages(&self) -> impl Iterator<Item = &EvalMessage> {
        self.strata.iter().flat_map(|stratum| &stratum.corpus)
    }

    fn probes(&self, options: &ProbeOptions) -> Vec<Probe> {
        let rarity = Rarity::of(self.messages());
        let per_shape = options.probes.div_ceil(Shape::ALL.len());
        let mut probes = Vec::new();
        for shape in Shape::ALL {
            let strata: Vec<Vec<&EvalMessage>> = self
                .strata
                .iter()
                .map(|stratum| {
                    let drawn = stratum.for_shape.get(&shape).into_iter().flatten();
                    stratum.corpus.iter().chain(drawn).collect()
                })
                .collect();
            let count = per_shape.min(options.probes - probes.len());
            probes.extend(probes::build(shape, &strata, &rarity, count, options.seed));
        }
        probes
    }
}

/// Where `target` is on `page`, and how many of the first ten hits agents
/// wrote. A hit with the target's text counts as the target.
fn rank(page: &Page, target: &EvalMessage) -> EngineRank {
    let wanted = text::normalized(&target.text);
    let position = page
        .hits
        .iter()
        .position(|hit| hit.event_id == target.event_id || text::normalized(&hit.text) == wanted);
    let mut share = AgentShare::default();
    for hit in page.hits.iter().take(10) {
        share.hits += 1;
        share.agents += u32::from(hit.author == AuthorKind::Agent);
    }
    EngineRank {
        rank: position.map(|index| index as u32 + 1),
        top10: share,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{message, page};
    use super::*;

    #[test]
    fn a_duplicate_counts_as_the_target() {
        let target = message(9, "Ship it now", AuthorKind::Person);
        let copy = message(2, "ship  it NOW", AuthorKind::Agent);
        let other = message(1, "ship it later", AuthorKind::Person);
        let found = rank(&page(vec![other.clone(), copy, target.clone()]), &target);
        assert_eq!(found.rank, Some(2));
        assert_eq!((found.top10.hits, found.top10.agents), (3, 1));

        let found = rank(&page(vec![other.clone(), target.clone()]), &target);
        assert_eq!((found.rank, found.top10.hits), (Some(2), 2));
        assert_eq!(rank(&page(vec![other]), &target).rank, None);
    }

    #[test]
    fn agent_share_covers_the_first_ten_hits() {
        let hits = (1..=12).map(|id| message(id, "hit", AuthorKind::Agent));
        let target = message(1, "target", AuthorKind::Person);
        assert_eq!(rank(&page(hits.collect()), &target).top10.hits, 10);
    }
}
