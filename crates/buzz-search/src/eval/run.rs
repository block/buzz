//! A probe run: draw messages, build probes, search each engine, and find
//! where the targets rank.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use buzz_db::search::AuthorKind;
use buzz_db::search_eval::{
    EvalMessage, SampleHolds, SampleStratum, SAMPLE_OFFSETS_MAX, SAMPLE_ROWS_PER_OFFSET,
};
use rand::{rngs::StdRng, RngExt, SeedableRng};

use super::probes::{self, Probe, Rarity, Shape};
use super::report::{
    Age, AgentShare, EngineRank, FailedSearch, Measured, ProbeReport, ProbeResult,
};
use super::score::RANK_LIMIT;
use super::stems::STEM_PAIRS;
use super::{text, Engine, EvalError, EvalSearch, Evaluator, Page, DEFAULT_MIN_AGE};

/// Failed searches in a row, retries included, after which a run gives up:
/// the engine is down, and each search can take its whole timeout to fail.
const MAX_FAILURES_IN_A_ROW: u32 = 5;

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
    /// The usual run: up to 350 probes over a corpus of 5,000 messages.
    pub fn new(seed: u64, now: i64) -> Self {
        Self {
            probes: 350,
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
        self.check_engines(engines)?;
        let channels = self.channels().await?;
        let mut measured = Measured::default();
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
        let mut failures: BTreeMap<Engine, u32> = BTreeMap::new();
        for probe in probes {
            // Read again just before each search: the message may have been
            // edited, deleted or unlisted since it was drawn.
            let key = (probe.event_id.0, probe.created_at);
            let Some(target) = self.listed(&[key]).await?.remove(&key.0) else {
                measured.dropped.unreadable += 1;
                continue;
            };
            if target.edited {
                measured.dropped.edited += 1;
                continue;
            }
            let Some(q) = probes::query(probe.shape, &probe.selector, &target.text) else {
                measured.dropped.unfit += 1;
                continue;
            };
            let search = EvalSearch::new(q, probe.shape.mode(), RANK_LIMIT, &channels);
            let mut pages = Vec::with_capacity(engines.len());
            for &engine in engines {
                match self.page_with_retry(engine, &search).await {
                    Ok(page) => {
                        failures.insert(engine, 0);
                        pages.push((engine, page));
                    }
                    Err(EvalError::Search { engine, kind }) => {
                        let in_a_row = failures.entry(engine).or_insert(0);
                        *in_a_row += 1;
                        if *in_a_row >= MAX_FAILURES_IN_A_ROW {
                            return Err(EvalError::Search { engine, kind });
                        }
                        measured.failed.push(FailedSearch {
                            probe: probe.clone(),
                            engine,
                            kind,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            // Scoring one engine alone would unpair the shape's means.
            if pages.len() < engines.len() {
                continue;
            }
            let keys: Vec<_> = pages
                .iter()
                .flat_map(|(_, page)| page.hits.iter().copied())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let hits = self.listed(&keys).await?;
            measured.results.push(ProbeResult {
                author: target.author.into(),
                age: Age::of(target.created_at, options.now),
                ranks: pages
                    .iter()
                    .map(|(engine, page)| (*engine, rank(page, &target, &hits)))
                    .collect::<BTreeMap<_, _>>(),
                probe,
            });
        }
        Ok(ProbeReport::new(
            *self.community.as_uuid(),
            options.now,
            options.seed,
            engines,
            measured,
        ))
    }

    /// Draw the corpus, and the messages for the shapes that few messages
    /// fit, from each stratum of age and kind of author.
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
        let mut until = newest;
        for age in Age::ALL {
            let since = age.limit().map_or(oldest, |limit| options.now - limit);
            for author in [AuthorKind::Person, AuthorKind::Agent] {
                let mut stratum = Stratum::default();
                let mut draw = Draw {
                    since: since.max(oldest),
                    until,
                    author,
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
            until = since - 1;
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
        let stratum = SampleStratum {
            since: draw.since,
            author: draw.author,
            holds,
        };
        let mut found: BTreeMap<[u8; 32], EvalMessage> = BTreeMap::new();
        if draw.since > draw.until {
            return Ok(Vec::new());
        }
        let per_call = SAMPLE_OFFSETS_MAX * SAMPLE_ROWS_PER_OFFSET as usize;
        let calls = 3 * wanted.div_ceil(per_call) + 2;
        for _ in 0..calls {
            let missing = wanted.saturating_sub(found.len());
            if missing == 0 {
                break;
            }
            let offsets: Vec<i64> = (0..SAMPLE_OFFSETS_MAX)
                .map(|_| draw.rng.random_range(draw.since..=draw.until))
                .collect();
            let messages = self
                .service
                .store
                .sample_messages(self.community, &stratum, &offsets, self.relay)
                .await?;
            let before = found.len();
            found.extend(messages.into_iter().map(|m| (m.event_id, m)));
            if found.len() == before {
                break;
            }
        }
        // The last call can bring more than were missing. Ids are hashes, so
        // the first ones are as random as any.
        Ok(found.into_values().take(wanted).collect())
    }
}

/// Which stratum to draw from, and the randomness to draw with.
struct Draw<'r> {
    since: i64,
    until: i64,
    author: AuthorKind,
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
/// wrote. A hit with the target's text counts as the target. `hits` holds
/// the hits whose text may be read now.
fn rank(page: &Page, target: &EvalMessage, hits: &HashMap<[u8; 32], EvalMessage>) -> EngineRank {
    let wanted = text::normalized(&target.text);
    let position = page.hits.iter().position(|(id, _)| {
        *id == target.event_id
            || hits
                .get(id)
                .is_some_and(|hit| text::normalized(&hit.text) == wanted)
    });
    let top10 = page.hits.iter().take(10).filter_map(|(id, _)| hits.get(id));
    let mut share = AgentShare::default();
    for hit in top10 {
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
    use super::*;
    use uuid::Uuid;

    fn message(id: u8, text: &str, author: AuthorKind) -> EvalMessage {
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

    fn page(ids: &[u8]) -> Page {
        Page {
            raw: ids.len(),
            hits: ids.iter().map(|id| ([*id; 32], i64::from(*id))).collect(),
        }
    }

    #[test]
    fn a_duplicate_counts_as_the_target_only_while_it_may_be_read() {
        let target = message(9, "Ship it now", AuthorKind::Person);
        let copy = message(2, "ship  it NOW", AuthorKind::Agent);
        let other = message(1, "ship it later", AuthorKind::Person);
        let mut hits: HashMap<_, _> = [target.clone(), copy, other]
            .into_iter()
            .map(|m| (m.event_id, m))
            .collect();
        let found = rank(&page(&[1, 2, 9]), &target, &hits);
        assert_eq!(found.rank, Some(2));
        assert_eq!((found.top10.hits, found.top10.agents), (3, 1));

        hits.remove(&[2; 32]);
        let found = rank(&page(&[1, 2, 9]), &target, &hits);
        assert_eq!((found.rank, found.top10.hits), (Some(3), 2));
        assert_eq!(rank(&page(&[1]), &target, &hits).rank, None);
    }

    #[test]
    fn agent_share_covers_the_first_ten_hits() {
        let target = message(1, "target", AuthorKind::Person);
        let hits: HashMap<_, _> = (1..=12)
            .map(|id| ([id; 32], message(id, "hit", AuthorKind::Agent)))
            .collect();
        let ids: Vec<u8> = (1..=12).collect();
        assert_eq!(rank(&page(&ids), &target, &hits).top10.hits, 10);
    }
}
