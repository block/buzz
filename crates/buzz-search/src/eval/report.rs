//! The probe report: ids, ranks and scores, and no message or query text.

use std::collections::BTreeMap;

use buzz_db::search::AuthorKind;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::probes::{Probe, Shape};
use super::score::{ByMessage, Measure};
use super::{Engine, EvalError};

/// Version of the report format. A reader refuses another version.
pub const REPORT_VERSION: u32 = 1;

/// The shapes OpenSearch has to win on: whole words, in full-text mode and in
/// prefix mode, which the app uses. Links are not among them: Postgres
/// stores a link's path as one word and finds a segment of it only where the
/// message also holds it elsewhere, so a win on them says little of ranking.
pub(super) const CLEAR_WIN_SHAPES: [Shape; 4] =
    [Shape::Rare2, Shape::Rare3, Shape::Prefix2, Shape::Prefix3];

/// The shapes whose picks count in the side-by-side. Links are among them
/// because people search for them.
pub(super) const SIDE_BY_SIDE_SHAPES: [Shape; 5] = [
    Shape::Rare2,
    Shape::Rare3,
    Shape::Prefix2,
    Shape::Prefix3,
    Shape::Url,
];

/// Every shape but the half-typed words: links, and the two that need accents
/// or word endings folded, too.
pub(super) const FULL_SHAPES: [Shape; 7] = [
    Shape::Rare2,
    Shape::Rare3,
    Shape::Prefix2,
    Shape::Prefix3,
    Shape::Url,
    Shape::Accent,
    Shape::Stem,
];

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Author {
    /// A person.
    Person,
    /// An agent, or the relay itself.
    Agent,
}

impl From<AuthorKind> for Author {
    fn from(kind: AuthorKind) -> Self {
        match kind {
            AuthorKind::Person => Self::Person,
            AuthorKind::Agent => Self::Agent,
        }
    }
}

/// How old the target was when the probe ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Age {
    /// At most 7 days.
    Week,
    /// Over 7 and at most 90 days.
    Quarter,
    /// Over 90 days.
    Older,
}

impl Age {
    /// Every bucket, newest first.
    pub(super) const ALL: [Self; 3] = [Self::Week, Self::Quarter, Self::Older];

    /// The oldest age in the bucket, in seconds. `None` has no limit.
    pub(super) fn limit(self) -> Option<i64> {
        match self {
            Self::Week => Some(7 * 86_400),
            Self::Quarter => Some(90 * 86_400),
            Self::Older => None,
        }
    }

    pub(super) fn of(created_at: i64, now: i64) -> Self {
        let age = now - created_at;
        Self::ALL
            .into_iter()
            .find(|bucket| bucket.limit().is_none_or(|limit| age <= limit))
            .unwrap_or(Self::Older)
    }
}

/// Where one engine ranked a probe's target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineRank {
    /// The rank a client receives, counting from 1. `None` if the target is
    /// not among the 60 hits. An exact duplicate of the target counts as it.
    pub rank: Option<u32>,
    /// How many of the first ten hits agents wrote.
    pub top10: AgentShare,
}

/// Hits and how many of them agents wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentShare {
    /// Hits counted.
    pub hits: u32,
    /// Those written by agents.
    pub agents: u32,
}

/// One probe's outcome on every engine of the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// The probe.
    #[serde(flatten)]
    pub probe: Probe,
    /// Who wrote the target.
    pub author: Author,
    /// How old the target was.
    pub age: Age,
    /// Its rank on each engine.
    pub ranks: BTreeMap<Engine, EngineRank>,
}

/// Probes left out because their message changed since they were chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    /// Deleted, or its channel is no longer a listed public one.
    pub unreadable: u32,
    /// Edited.
    pub edited: u32,
    /// The saved word positions no longer make a query, which a change to
    /// the rules for words can cause, or the message is the canary's.
    pub unfit: u32,
}

/// A probe left out of the scores because an engine failed twice on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedSearch {
    /// The probe.
    #[serde(flatten)]
    pub probe: Probe,
    /// The engine that failed.
    pub engine: Engine,
    /// A fixed description of the failure.
    pub kind: String,
}

/// Mean scores of one engine.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Scores {
    /// Mean reciprocal rank.
    pub mrr: f64,
    /// Share of targets ranked first.
    pub top1: f64,
    /// Share of targets ranked in the first three.
    pub top3: f64,
    /// Share of targets returned at all.
    pub recall60: f64,
}

/// A mean difference: OpenSearch minus Postgres, or later minus earlier.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Difference {
    /// The mean difference.
    pub mean: f64,
    /// Lower end of its 95% bootstrap interval.
    pub low: f64,
    /// Upper end.
    pub high: f64,
}

/// How the engines compare on the same probes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    /// Difference in mean reciprocal rank.
    pub mrr: Difference,
    /// Difference in the share ranked in the first three.
    pub top3: Difference,
    /// Difference in the share returned.
    pub recall60: Difference,
    /// Probes OpenSearch ranks higher than Postgres.
    pub better: u32,
    /// Probes OpenSearch ranks lower than Postgres.
    pub worse: u32,
    /// Probes both rank the same, or both miss.
    pub same: u32,
}

/// Scores of the targets in one group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Splits {
    /// Probes in the group.
    pub probes: usize,
    /// Scores of each engine.
    pub engines: BTreeMap<Engine, Scores>,
}

/// Scores of one shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShapeReport {
    /// The shape.
    pub shape: Shape,
    /// Probes scored.
    pub probes: usize,
    /// Scores of each engine.
    pub engines: BTreeMap<Engine, Scores>,
    /// The comparison, when both engines ran and there are probes.
    pub paired: Option<Paired>,
    /// The scores split by who wrote the target.
    pub by_author: BTreeMap<Author, Splits>,
    /// The scores split by the target's age.
    pub by_age: BTreeMap<Age, Splits>,
}

/// A mean over several shapes, each with the same weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeanReport {
    /// The shapes in it. A shape with no probes leaves the mean empty.
    pub shapes: Vec<Shape>,
    /// Scores of each engine.
    pub engines: BTreeMap<Engine, Scores>,
    /// The comparison, when both engines ran.
    pub paired: Option<Paired>,
}

/// The index the OpenSearch searches of a run read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchedIndex {
    /// Its name on the cluster.
    pub name: String,
    /// The mapping version it was created with.
    pub mapping_version: Option<i32>,
}

/// The result of one probe run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeReport {
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The community searched.
    pub community: Uuid,
    /// When the run started, in Unix seconds.
    pub started_at: i64,
    /// The seed messages were drawn with, and the intervals resampled with.
    pub seed: u64,
    /// The engines that ran.
    pub engines: Vec<Engine>,
    /// The index OpenSearch searched, if it ran.
    pub index: Option<SearchedIndex>,
    /// Messages the rarity of words was counted over. Zero when the probes
    /// came from a saved report.
    pub corpus: usize,
    /// Probes left out because their message changed.
    pub dropped: Dropped,
    /// Probes left out because a search failed.
    pub failed: Vec<FailedSearch>,
    /// The mean the switch decision rests on: `rare2`, `rare3`, `prefix2` and
    /// `prefix3`.
    pub gated_mean: MeanReport,
    /// The same with `url`, which Postgres can seldom answer: a win here may
    /// be that alone.
    pub gated_mean_with_url: MeanReport,
    /// The same with `url`, `accent` and `stem`. Postgres can't answer the
    /// last two by design.
    pub full_mean: MeanReport,
    /// Scores of each shape.
    pub shapes: Vec<ShapeReport>,
    /// Share of each engine's top ten written by agents.
    pub agent_share: BTreeMap<Engine, AgentShare>,
    /// Every scored probe.
    pub results: Vec<ProbeResult>,
}

/// What a run measured, before scoring.
#[derive(Debug, Default)]
pub(super) struct Measured {
    pub(super) index: Option<SearchedIndex>,
    pub(super) corpus: usize,
    pub(super) dropped: Dropped,
    pub(super) failed: Vec<FailedSearch>,
    pub(super) results: Vec<ProbeResult>,
}

impl ProbeReport {
    /// Score `measured`.
    pub(super) fn new(
        community: Uuid,
        started_at: i64,
        seed: u64,
        engines: &[Engine],
        measured: Measured,
    ) -> Self {
        let results = measured.results;
        let mut agent_share: BTreeMap<Engine, AgentShare> = BTreeMap::new();
        for (engine, rank) in results.iter().flat_map(|result| &result.ranks) {
            let share = agent_share.entry(*engine).or_default();
            share.hits += rank.top10.hits;
            share.agents += rank.top10.agents;
        }
        let mean = |shapes: &[Shape]| mean_report(&results, shapes, engines, seed);
        Self {
            version: REPORT_VERSION,
            community,
            started_at,
            seed,
            engines: engines.to_vec(),
            index: measured.index,
            corpus: measured.corpus,
            dropped: measured.dropped,
            failed: measured.failed,
            gated_mean: mean(&CLEAR_WIN_SHAPES),
            gated_mean_with_url: mean(&SIDE_BY_SIDE_SHAPES),
            full_mean: mean(&FULL_SHAPES),
            shapes: Shape::ALL
                .into_iter()
                .map(|shape| shape_report(&results, shape, engines, seed))
                .collect(),
            agent_share,
            results,
        }
    }

    /// Read a saved report.
    pub fn from_json(json: &str) -> Result<Self, EvalError> {
        read_report(json)
    }

    /// Failed searches of the shapes the switch decision reads. Half-typed
    /// words are in no gate.
    pub(super) fn judged_shape_failures(&self) -> usize {
        let judged = |failed: &&FailedSearch| FULL_SHAPES.contains(&failed.probe.shape);
        self.failed.iter().filter(judged).count()
    }

    /// The probes of this run, to run again as they are.
    pub fn probes(&self) -> Vec<Probe> {
        let failed = self.failed.iter().map(|failed| &failed.probe);
        let mut probes: Vec<_> = self
            .results
            .iter()
            .map(|result| &result.probe)
            .chain(failed)
            .cloned()
            .collect();
        // A probe that failed on both engines is listed twice.
        let mut seen = std::collections::HashSet::new();
        probes.retain(|p| seen.insert((p.event_id, p.shape, p.selector.clone())));
        probes
    }
}

/// Read a saved report of either kind, if this build wrote its format.
pub(super) fn read_report<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, EvalError> {
    let malformed = |error| EvalError::Invalid(format!("not a report: {error}"));
    let report: serde_json::Value = serde_json::from_str(json).map_err(malformed)?;
    if report["version"] != REPORT_VERSION {
        return Err(EvalError::Invalid(format!(
            "the report has version {}, and this build reads version {REPORT_VERSION}",
            report["version"]
        )));
    }
    serde_json::from_value(report).map_err(malformed)
}

fn shape_report(
    results: &[ProbeResult],
    shape: Shape,
    engines: &[Engine],
    seed: u64,
) -> ShapeReport {
    let of_shape: Vec<_> = results.iter().filter(|r| r.probe.shape == shape).collect();
    fn split<K: Ord>(
        results: &[&ProbeResult],
        shape: Shape,
        engines: &[Engine],
        key: impl Fn(&ProbeResult) -> K,
    ) -> BTreeMap<K, Splits> {
        let mut groups: BTreeMap<K, Vec<&ProbeResult>> = BTreeMap::new();
        for result in results {
            groups.entry(key(result)).or_default().push(result);
        }
        groups
            .into_iter()
            .map(|(key, group)| {
                let splits = Splits {
                    probes: group.len(),
                    engines: scores(&group, &[shape], engines),
                };
                (key, splits)
            })
            .collect()
    }
    ShapeReport {
        shape,
        probes: of_shape.len(),
        engines: scores(&of_shape, &[shape], engines),
        paired: paired(&of_shape, &[shape], seed),
        by_author: split(&of_shape, shape, engines, |result| result.author),
        by_age: split(&of_shape, shape, engines, |result| result.age),
    }
}

fn mean_report(
    results: &[ProbeResult],
    shapes: &[Shape],
    engines: &[Engine],
    seed: u64,
) -> MeanReport {
    let results: Vec<_> = results.iter().collect();
    MeanReport {
        shapes: shapes.to_vec(),
        engines: scores(&results, shapes, engines),
        paired: paired(&results, shapes, seed),
    }
}

/// Each engine's scores over `shapes`, equally weighted. A message searched
/// for more than once counts once. Empty when a shape has no probes.
pub(super) fn scores(
    results: &[&ProbeResult],
    shapes: &[Shape],
    engines: &[Engine],
) -> BTreeMap<Engine, Scores> {
    let mean = |engine: Engine, measure: Measure| {
        let mut values = ByMessage::default();
        for result in results {
            if let Some(rank) = result.ranks.get(&engine) {
                let probe = &result.probe;
                values.add(probe.event_id, probe.shape, measure.of(rank.rank));
            }
        }
        values.mean(shapes)
    };
    engines
        .iter()
        .filter_map(|&engine| {
            Some((
                engine,
                Scores {
                    mrr: mean(engine, Measure::ReciprocalRank)?,
                    top1: mean(engine, Measure::Top1)?,
                    top3: mean(engine, Measure::Top3)?,
                    recall60: mean(engine, Measure::Recall60)?,
                },
            ))
        })
        .collect()
}

/// The mean of `values` over `shapes`, as a difference with its interval.
/// `None` when a shape has none.
pub(super) fn difference(values: &ByMessage, shapes: &[Shape], seed: u64) -> Option<Difference> {
    let (mean, [low, high]) = values.interval(shapes, seed)?;
    Some(Difference { mean, low, high })
}

/// OpenSearch against Postgres over the results that have both, or `None`
/// when a shape has none.
pub(super) fn paired(results: &[&ProbeResult], shapes: &[Shape], seed: u64) -> Option<Paired> {
    let pairs: Vec<_> = results
        .iter()
        .filter(|result| shapes.contains(&result.probe.shape))
        .filter_map(|result| {
            let postgres = result.ranks.get(&Engine::Postgres)?.rank;
            let opensearch = result.ranks.get(&Engine::OpenSearch)?.rank;
            Some((&result.probe, postgres, opensearch))
        })
        .collect();
    let of = |measure: Measure| {
        let mut values = ByMessage::default();
        for (probe, postgres, opensearch) in &pairs {
            let value = measure.of(*opensearch) - measure.of(*postgres);
            values.add(probe.event_id, probe.shape, value);
        }
        difference(&values, shapes, seed)
    };
    let count = |wanted: std::cmp::Ordering| {
        let order = |rank: Option<u32>| rank.unwrap_or(u32::MAX);
        pairs
            .iter()
            .filter(|(_, postgres, opensearch)| order(*postgres).cmp(&order(*opensearch)) == wanted)
            .count() as u32
    };
    Some(Paired {
        mrr: of(Measure::ReciprocalRank)?,
        top3: of(Measure::Top3)?,
        recall60: of(Measure::Recall60)?,
        better: count(std::cmp::Ordering::Greater),
        worse: count(std::cmp::Ordering::Less),
        same: count(std::cmp::Ordering::Equal),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::probes::{EventId, Selector};
    use super::*;

    pub fn result(
        n: u8,
        shape: Shape,
        postgres: Option<u32>,
        opensearch: Option<u32>,
    ) -> ProbeResult {
        let rank = |rank, agents| EngineRank {
            rank,
            top10: AgentShare { hits: 10, agents },
        };
        ProbeResult {
            probe: Probe {
                event_id: EventId([n; 32]),
                created_at: 1_700_000_000,
                shape,
                selector: Selector::Words(vec![0, 1]),
                seed: 1,
            },
            author: if n.is_multiple_of(2) {
                Author::Agent
            } else {
                Author::Person
            },
            age: Age::Week,
            ranks: BTreeMap::from([
                (Engine::Postgres, rank(postgres, 2)),
                (Engine::OpenSearch, rank(opensearch, 5)),
            ]),
        }
    }

    pub fn report(results: Vec<ProbeResult>) -> ProbeReport {
        ProbeReport::new(
            Uuid::nil(),
            1_700_000_000,
            1,
            &[Engine::Postgres, Engine::OpenSearch],
            Measured {
                index: Some(SearchedIndex {
                    name: "messages-v1".into(),
                    mapping_version: Some(1),
                }),
                results,
                ..Measured::default()
            },
        )
    }

    fn shape(report: &ProbeReport, shape: Shape) -> &ShapeReport {
        report.shapes.iter().find(|s| s.shape == shape).unwrap()
    }

    #[test]
    fn scores_pairs_and_agent_share_are_counted_per_engine() {
        let report = report(vec![
            result(1, Shape::Rare2, Some(1), Some(2)),
            result(2, Shape::Rare2, Some(4), Some(1)),
            result(3, Shape::Rare2, None, None),
            result(4, Shape::Rare2, None, Some(60)),
        ]);
        let rare2 = shape(&report, Shape::Rare2);
        let postgres = rare2.engines[&Engine::Postgres];
        assert_eq!(postgres.mrr, (1.0 + 0.25) / 4.0);
        assert_eq!(postgres.top1, 0.25);
        assert_eq!(postgres.top3, 0.25);
        assert_eq!(postgres.recall60, 0.5);
        let paired = rare2.paired.unwrap();
        assert_eq!((paired.better, paired.worse, paired.same), (2, 1, 1));
        assert_eq!(paired.recall60.mean, 0.25);
        assert_eq!(rare2.by_author[&Author::Person].probes, 2);
        assert_eq!(
            rare2.by_author[&Author::Person].engines[&Engine::Postgres].top1,
            0.5
        );
        assert_eq!(
            report.agent_share[&Engine::OpenSearch],
            AgentShare {
                hits: 40,
                agents: 20
            }
        );
    }

    #[test]
    fn the_gated_mean_leaves_out_shapes_an_engine_cannot_answer() {
        let mut results = vec![
            result(1, Shape::Rare2, Some(1), Some(1)),
            result(2, Shape::Rare3, Some(1), Some(1)),
            result(3, Shape::Url, None, Some(1)),
            result(4, Shape::Accent, None, Some(1)),
            result(5, Shape::Stem, None, Some(1)),
            result(6, Shape::Partial, Some(1), None),
            result(7, Shape::Partial1, Some(1), None),
            result(8, Shape::Prefix2, Some(1), Some(1)),
            result(9, Shape::Prefix3, Some(1), Some(1)),
        ];
        let all = report(results.clone());
        assert_eq!(all.gated_mean.paired.unwrap().mrr.mean, 0.0);
        let with_url = all.gated_mean_with_url.paired.unwrap().mrr.mean;
        assert!((with_url - 1.0 / 5.0).abs() < 1e-9);
        let full = all.full_mean.paired.unwrap();
        assert!((full.mrr.mean - 3.0 / 7.0).abs() < 1e-9);
        assert_eq!(full.worse, 0);

        // A shape without probes leaves its means empty rather than resting
        // them on the others.
        results.remove(2);
        let missing = report(results);
        assert!(missing.gated_mean_with_url.paired.is_none());
        assert!(missing.gated_mean_with_url.engines.is_empty());
        assert!(missing.gated_mean.paired.is_some());

        // Prefix mode, which the app uses, is in every mean.
        let mut lost = all.results;
        lost[7].ranks = result(8, Shape::Prefix2, Some(1), None).ranks;
        let lost = report(lost);
        assert_eq!(lost.gated_mean.paired.unwrap().mrr.mean, -0.25);
        assert_eq!(lost.gated_mean_with_url.paired.unwrap().mrr.mean, 0.0);
    }

    #[test]
    fn one_engine_scores_without_a_comparison() {
        let mut only = result(1, Shape::Rare2, Some(1), None);
        only.ranks.remove(&Engine::OpenSearch);
        let report = ProbeReport::new(
            Uuid::nil(),
            0,
            1,
            &[Engine::Postgres],
            Measured {
                results: vec![only],
                ..Measured::default()
            },
        );
        let rare2 = shape(&report, Shape::Rare2);
        assert_eq!(rare2.engines.len(), 1);
        assert!(rare2.paired.is_none());
        let json = serde_json::to_string(&report).unwrap();
        assert!(!json.contains("opensearch"), "{json}");
    }

    #[test]
    fn a_report_reads_back_and_gives_its_probes() {
        let mut written = report(vec![result(1, Shape::Rare2, Some(1), None)]);
        let failed = |engine| FailedSearch {
            probe: result(2, Shape::Url, None, None).probe,
            engine,
            kind: "timed out".into(),
        };
        written.failed = vec![failed(Engine::Postgres), failed(Engine::OpenSearch)];
        let json = serde_json::to_string(&written).unwrap();
        let read: ProbeReport = serde_json::from_str(&json).unwrap();
        assert_eq!(read, written);
        assert_eq!(read.probes().len(), 2);
    }

    #[test]
    fn ages_fall_in_one_bucket() {
        let day = 86_400;
        let of = |age| Age::of(1_000 * day - age, 1_000 * day);
        assert_eq!(of(7 * day), Age::Week);
        assert_eq!(of(7 * day + 1), Age::Quarter);
        assert_eq!(of(90 * day), Age::Quarter);
        assert_eq!(of(90 * day + 1), Age::Older);
    }
}
