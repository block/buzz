//! Comparing two probe reports on the probes they share, to judge a change
//! of mapping, analyzer or ranking, or one engine over time.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::probes::{EventId, Selector, Shape};
use super::report::{difference, Difference, ProbeReport, SearchedIndex, REPORT_VERSION};
use super::score::{ByMessage, Measure};
use super::{Engine, EvalError};

/// What changed between an earlier report and a later one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The community of both reports.
    pub community: Uuid,
    /// When the earlier run started, in Unix seconds.
    pub before: i64,
    /// When the later run started.
    pub after: i64,
    /// The index the earlier run searched. It may be another than the later
    /// run's: to compare two is what this is for.
    pub index_before: Option<SearchedIndex>,
    /// The index the later run searched.
    pub index_after: Option<SearchedIndex>,
    /// Searches that failed in the earlier run, on each of its engines. Their
    /// probes are not compared.
    pub failed_before: BTreeMap<Engine, usize>,
    /// Searches that failed in the later run.
    pub failed_after: BTreeMap<Engine, usize>,
    /// Probes only the earlier report scored.
    pub only_before: usize,
    /// Probes only the later report scored.
    pub only_after: usize,
    /// The change per engine and shape, for the engines in both reports.
    pub changes: Vec<ShapeChange>,
}

/// How one engine's ranks of one shape changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShapeChange {
    /// The engine.
    pub engine: Engine,
    /// The shape.
    pub shape: Shape,
    /// Probes both reports scored.
    pub probes: usize,
    /// Later minus earlier mean reciprocal rank. `None` without probes.
    pub mrr: Option<Difference>,
    /// Probes that rank higher now.
    pub better: Vec<RankChange>,
    /// Probes that rank lower now, or are no longer found.
    pub worse: Vec<RankChange>,
}

/// One probe whose rank changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RankChange {
    /// The message the probe came from.
    pub event_id: EventId,
    /// Which of its words, or which link.
    pub selector: Selector,
    /// The earlier rank. `None` is a miss.
    pub before: Option<u32>,
    /// The later rank.
    pub after: Option<u32>,
}

impl Comparison {
    /// Compare the probes that `before` and `after` both scored.
    pub fn new(before: &ProbeReport, after: &ProbeReport) -> Result<Self, EvalError> {
        if before.community != after.community {
            return Err(EvalError::Invalid(
                "the reports are of different communities".into(),
            ));
        }
        // The words are part of what makes two probes the same search: a new
        // sample can find other words of a message the rarest.
        let by_key = |report: &ProbeReport| -> BTreeMap<_, _> {
            let results = report.results.iter();
            results
                .map(|result| {
                    let probe = &result.probe;
                    let key = (probe.event_id, probe.shape, probe.selector.clone());
                    (key, result.ranks.clone())
                })
                .collect()
        };
        let (old, new) = (by_key(before), by_key(after));
        let shared: Vec<_> = old
            .iter()
            .filter_map(|(key, ranks)| Some((key, ranks, new.get(key)?)))
            .collect();
        let engines: BTreeSet<Engine> = before
            .engines
            .iter()
            .filter(|engine| after.engines.contains(engine))
            .copied()
            .collect();
        let failed = |report: &ProbeReport| -> BTreeMap<Engine, usize> {
            let of = |engine| report.failed.iter().filter(move |f| f.engine == engine);
            let engines = report.engines.iter();
            engines
                .map(|engine| (*engine, of(*engine).count()))
                .collect()
        };
        let mut changes = Vec::new();
        for engine in engines {
            for shape in Shape::ALL {
                let mut values = ByMessage::default();
                let mut change = ShapeChange {
                    engine,
                    shape,
                    probes: 0,
                    mrr: None,
                    better: Vec::new(),
                    worse: Vec::new(),
                };
                for ((event_id, of, selector), old, new) in &shared {
                    let (Some(old), Some(new)) = (old.get(&engine), new.get(&engine)) else {
                        continue;
                    };
                    if *of != shape {
                        continue;
                    }
                    let score = |rank| Measure::ReciprocalRank.of(rank);
                    let moved = score(new.rank) - score(old.rank);
                    values.add(*event_id, shape, moved);
                    change.probes += 1;
                    let list = if moved > 0.0 {
                        &mut change.better
                    } else if moved < 0.0 {
                        &mut change.worse
                    } else {
                        continue;
                    };
                    list.push(RankChange {
                        event_id: *event_id,
                        selector: selector.clone(),
                        before: old.rank,
                        after: new.rank,
                    });
                }
                change.mrr = difference(&values, &[shape], after.seed);
                changes.push(change);
            }
        }
        Ok(Self {
            version: REPORT_VERSION,
            community: before.community,
            before: before.started_at,
            after: after.started_at,
            index_before: before.index.clone(),
            index_after: after.index.clone(),
            failed_before: failed(before),
            failed_after: failed(after),
            only_before: old.len() - shared.len(),
            only_after: new.len() - shared.len(),
            changes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::tests::{report, result};
    use super::super::report::FailedSearch;
    use super::*;

    #[test]
    fn only_the_same_search_is_compared() {
        let before = report(vec![
            result(1, Shape::Rare2, Some(4), Some(1)),
            result(2, Shape::Rare2, Some(1), Some(1)),
            result(3, Shape::Rare2, Some(1), None),
        ]);
        let mut after = report(vec![
            result(1, Shape::Rare2, Some(4), Some(2)),
            result(2, Shape::Rare2, Some(9), Some(9)),
            result(3, Shape::Rare2, Some(1), Some(1)),
            result(4, Shape::Rare2, Some(1), Some(1)),
        ]);
        after.index.as_mut().unwrap().mapping_version = Some(100);
        // The same message and shape, from other words.
        after.results[1].probe.selector = Selector::Words(vec![4, 7]);
        let comparison = Comparison::new(&before, &after).unwrap();
        assert_eq!((comparison.only_before, comparison.only_after), (1, 2));
        assert_eq!(comparison.index_before, before.index);
        assert_eq!(comparison.index_after, after.index);
        let change = |engine| {
            let mut changes = comparison.changes.iter();
            changes
                .find(|change| (change.engine, change.shape) == (engine, Shape::Rare2))
                .unwrap()
        };
        let postgres = change(Engine::Postgres);
        assert_eq!(postgres.probes, 2);
        assert!(postgres.better.is_empty() && postgres.worse.is_empty());
        let opensearch = change(Engine::OpenSearch);
        assert_eq!(opensearch.mrr.unwrap().mean, (-0.5 + 1.0) / 2.0);
        let ids = |list: &[RankChange]| list.iter().map(|c| c.event_id.0[0]).collect::<Vec<_>>();
        assert_eq!(ids(&opensearch.better), [3]);
        assert_eq!(ids(&opensearch.worse), [1]);
        assert_eq!(opensearch.better[0].before, None);

        after.community = Uuid::max();
        assert!(Comparison::new(&before, &after).is_err());
    }

    #[test]
    fn failed_searches_are_counted_by_engine() {
        let before = report(vec![result(1, Shape::Url, Some(1), Some(1))]);
        let mut after = before.clone();
        for (n, engine) in [
            (2, Engine::OpenSearch),
            (3, Engine::OpenSearch),
            (4, Engine::Postgres),
        ] {
            after.failed.push(FailedSearch {
                probe: result(n, Shape::Url, None, None).probe,
                engine,
                kind: "timeout".into(),
            });
        }
        let comparison = Comparison::new(&before, &after).unwrap();
        let none = [(Engine::Postgres, 0), (Engine::OpenSearch, 0)];
        assert_eq!(comparison.failed_before, BTreeMap::from(none));
        let some = [(Engine::Postgres, 1), (Engine::OpenSearch, 2)];
        assert_eq!(comparison.failed_after, BTreeMap::from(some));
    }

    #[test]
    fn an_engine_in_one_report_only_is_left_out() {
        let before = report(vec![result(1, Shape::Url, Some(1), Some(1))]);
        let mut after = before.clone();
        after.engines = vec![Engine::Postgres];
        let comparison = Comparison::new(&before, &after).unwrap();
        let engines: BTreeSet<_> = comparison.changes.iter().map(|c| c.engine).collect();
        assert_eq!(engines, BTreeSet::from([Engine::Postgres]));
    }
}
