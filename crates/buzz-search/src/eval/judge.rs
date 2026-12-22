//! Blind side-by-sides: a person sees both engines' first hits for a probe's
//! query without knowing which list is whose, grades them and picks one.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use buzz_db::search_eval::EvalMessage;
use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::probes::{self, EventId, Probe, Shape};
use super::report::{
    difference, read_report, Author, Difference, ProbeReport, SearchedIndex, FULL_SHAPES,
    REPORT_VERSION, SIDE_BY_SIDE_SHAPES,
};
use super::score::ByMessage;
use super::{Engine, EvalError, EvalSearch, Evaluator, Page, BOTH_ENGINES, MAX_FAILURES_IN_A_ROW};

/// Hits of each engine a judge sees: about what a client shows before
/// scrolling.
pub const JUDGED_HITS: usize = 5;

/// Highest grade: what the searcher wanted. 1 is related, 0 not relevant.
pub const TOP_GRADE: u8 = 2;

/// Which list a judge found better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pick {
    /// The Postgres list.
    Postgres,
    /// The OpenSearch list.
    OpenSearch,
    /// Neither.
    Tie,
}

/// One judged comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Judgment {
    /// The probe whose query was searched.
    #[serde(flatten)]
    pub probe: Probe,
    /// The better list.
    pub pick: Pick,
    /// Whether both lists held the same messages in the same order. Such a
    /// comparison is a tie, and nobody is asked about it.
    pub identical: bool,
    /// The messages of each list, best first.
    pub hits: BTreeMap<Engine, Vec<EventId>>,
    /// The grade of each message, 0 to [`TOP_GRADE`].
    pub grades: BTreeMap<EventId, u8>,
}

/// Why a comparison was not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// The message the query comes from was edited or deleted, or its channel
    /// is no longer a listed public one.
    TargetChanged,
    /// A hit can no longer be read by everyone.
    HiddenHit,
    /// A search failed, and failed again when retried.
    SearchFailed,
}

/// A probe that was not shown. Another takes its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    /// The probe.
    #[serde(flatten)]
    pub probe: Probe,
    /// Why.
    pub reason: SkipReason,
    /// The engine whose search failed, if one did.
    pub engine: Option<Engine>,
}

/// A judging session's file: ids, grades and picks, and no text. How many
/// comparisons it holds in the end is fixed when it is made, because judging
/// until the result pleases would make a win likelier than it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Judgments {
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The community searched.
    pub community: Uuid,
    /// When the probe run behind it started, in Unix seconds.
    pub report_started_at: i64,
    /// The index that run searched. The comparisons are of the same one.
    pub index: Option<SearchedIndex>,
    /// Decides the order of the probes and which list is shown first.
    pub seed: u64,
    /// Comparisons to judge.
    pub comparisons: usize,
    /// Shapes the probes are drawn from, in equal parts.
    pub shapes: Vec<Shape>,
    /// Those judged so far.
    pub judged: Vec<Judgment>,
    /// Those that could not be shown.
    pub skipped: Vec<Skipped>,
}

impl Judgments {
    /// Start a session of `comparisons` over the probes of `report`. Fails if
    /// the verdict could not use it, which would waste the judging: `report`
    /// has to be run again, or a shape the verdict counts would have no
    /// comparison.
    pub fn new(
        report: &ProbeReport,
        shapes: &[Shape],
        comparisons: usize,
        seed: u64,
    ) -> Result<Self, EvalError> {
        let failed = report.judged_shape_failures();
        if failed > 0 {
            return Err(EvalError::Invalid(format!(
                "{failed} searches of the report failed: run it again, and judge the new one"
            )));
        }
        let shapes: BTreeSet<Shape> = shapes.iter().copied().collect();
        let session = Self {
            version: REPORT_VERSION,
            community: report.community,
            report_started_at: report.started_at,
            index: report.index.clone(),
            seed,
            comparisons,
            shapes: shapes.into_iter().collect(),
            judged: Vec::new(),
            skipped: Vec::new(),
        };
        let planned = session.order(report);
        let available = planned.len();
        if comparisons == 0 || available < comparisons {
            return Err(EvalError::Invalid(format!(
                "the report has {available} probes of these shapes, so it can't give \
                 {comparisons} comparisons"
            )));
        }
        let planned: BTreeSet<_> = planned[..comparisons].iter().map(|p| p.shape).collect();
        let missing: Vec<_> = SIDE_BY_SIDE_SHAPES
            .iter()
            .filter(|shape| !planned.contains(shape))
            .map(|shape| shape.label())
            .collect();
        if !missing.is_empty() {
            return Err(EvalError::Invalid(format!(
                "no comparison would be of {}, which the verdict needs: judge that shape too, \
                 ask for more comparisons, or use a report that has probes of it",
                missing.join(", ")
            )));
        }
        Ok(session)
    }

    /// The shapes to judge unless told otherwise: all but the half-typed
    /// words. The switch decision leaves out the picks of `accent` and `stem`.
    pub fn default_shapes() -> &'static [Shape] {
        &FULL_SHAPES
    }

    /// Read a saved session.
    pub fn from_json(json: &str) -> Result<Self, EvalError> {
        read_report(json)
    }

    /// Whether every comparison is judged.
    pub fn complete(&self) -> bool {
        self.judged.len() >= self.comparisons
    }

    /// Whether the session judges `report`.
    pub(super) fn is_of(&self, report: &ProbeReport) -> bool {
        (self.community, self.report_started_at) == (report.community, report.started_at)
    }

    /// Whether `report` holds every judged probe.
    pub(super) fn probes_are_in(&self, report: &ProbeReport) -> bool {
        let probes = report.probes();
        let probes: HashSet<_> = probes.iter().map(key).collect();
        let mut judged = self.judged.iter();
        judged.all(|judgment| probes.contains(&key(&judgment.probe)))
    }

    /// The next probe to show, or `None` when the session is complete or
    /// `report` has no more. Fails if the session is of another report.
    pub fn next(&self, report: &ProbeReport) -> Result<Option<Probe>, EvalError> {
        if !self.is_of(report) {
            return Err(EvalError::Invalid(
                "the judgments are of another probe report".into(),
            ));
        }
        if self.complete() {
            return Ok(None);
        }
        let judged = self.judged.iter().map(|judgment| &judgment.probe);
        let skipped = self.skipped.iter().map(|skipped| &skipped.probe);
        let seen: HashSet<_> = judged.chain(skipped).map(key).collect();
        let mut order = self.order(report).into_iter();
        Ok(order.find(|probe| !seen.contains(&key(probe))))
    }

    /// The engine whose list is shown first for `probe`.
    pub fn first_engine(&self, probe: &Probe) -> Engine {
        let mut id = [0; 8];
        id.copy_from_slice(&probe.event_id.0[..8]);
        let seed = self.seed ^ u64::from_be_bytes(id) ^ (probe.shape as u64);
        if StdRng::seed_from_u64(seed).next_u32() & 1 == 0 {
            Engine::Postgres
        } else {
            Engine::OpenSearch
        }
    }

    /// Every probe of the session's shapes, one shape after another so each
    /// gets its share however many are judged.
    fn order(&self, report: &ProbeReport) -> Vec<Probe> {
        let mut rng = StdRng::seed_from_u64(self.seed);
        let mut by_shape: Vec<Vec<Probe>> = self
            .shapes
            .iter()
            .map(|shape| {
                let mut probes = report.probes();
                probes.retain(|probe| probe.shape == *shape);
                probes.sort_by(|a, b| key(a).cmp(&key(b)));
                probes.shuffle(&mut rng);
                probes
            })
            .collect();
        let mut order = Vec::new();
        while by_shape.iter().any(|probes| !probes.is_empty()) {
            order.extend(by_shape.iter_mut().filter_map(Vec::pop));
        }
        order
    }
}

fn key(probe: &Probe) -> (EventId, Shape, &probes::Selector) {
    (probe.event_id, probe.shape, &probe.selector)
}

/// A comparison to show a judge. Holds message text, so it is never saved.
#[derive(Clone, PartialEq, Eq)]
pub struct SideBySide {
    /// The query.
    pub query: String,
    /// Each engine's first hits, best first.
    pub lists: BTreeMap<Engine, Vec<ShownHit>>,
}

/// One hit as a judge sees it.
#[derive(Clone, PartialEq, Eq)]
pub struct ShownHit {
    /// The message.
    pub event_id: EventId,
    /// When it was posted, in Unix seconds.
    pub created_at: i64,
    /// Who wrote it.
    pub author: Author,
    /// Its text now.
    pub text: String,
}

impl SideBySide {
    /// Whether both lists hold the same messages in the same order.
    pub fn identical(&self) -> bool {
        let mut lists = self.lists.values().map(|hits| {
            let ids = hits.iter().map(|hit| hit.event_id);
            ids.collect::<Vec<_>>()
        });
        match (lists.next(), lists.next()) {
            (Some(one), Some(other)) => one == other,
            _ => false,
        }
    }

    /// The judgment of this comparison.
    pub fn judged(&self, probe: Probe, pick: Pick, grades: BTreeMap<EventId, u8>) -> Judgment {
        let ids = |hits: &Vec<ShownHit>| hits.iter().map(|hit| hit.event_id).collect();
        Judgment {
            probe,
            pick,
            identical: self.identical(),
            hits: self
                .lists
                .iter()
                .map(|(engine, hits)| (*engine, ids(hits)))
                .collect(),
            grades,
        }
    }
}

impl From<EvalMessage> for ShownHit {
    fn from(message: EvalMessage) -> Self {
        Self {
            event_id: EventId(message.event_id),
            created_at: message.created_at,
            author: message.author.into(),
            text: message.text,
        }
    }
}

impl Evaluator<'_> {
    /// The next comparison that needs a judge, or `None` when there is none
    /// left. What needs no judge is recorded in `session`: identical lists as
    /// ties, and probes that can't be shown as skipped. The caller saves
    /// `session` afterwards, also after an error.
    pub async fn next_side_by_side(
        &self,
        report: &ProbeReport,
        session: &mut Judgments,
    ) -> Result<Option<(Probe, SideBySide)>, EvalError> {
        self.check_engines(&BOTH_ENGINES)?;
        if report.community != *self.community.as_uuid() {
            return Err(EvalError::Invalid(
                "the probe report is of another community".into(),
            ));
        }
        let mut failures = 0;
        while let Some(probe) = session.next(report)? {
            let (reason, engine) = match self.side_by_side(&probe, &session.index).await {
                Ok(Ok(shown)) if shown.identical() => {
                    let judgment = shown.judged(probe, Pick::Tie, BTreeMap::new());
                    session.judged.push(judgment);
                    failures = 0;
                    continue;
                }
                Ok(Ok(shown)) => return Ok(Some((probe, shown))),
                Ok(Err(reason)) => {
                    failures = 0;
                    (reason, None)
                }
                Err(EvalError::Search { engine, kind }) => {
                    failures += 1;
                    if failures >= MAX_FAILURES_IN_A_ROW {
                        // The engine is down, which says nothing about these
                        // probes: leave them for the next session.
                        let kept = session.skipped.len() + 1 - failures;
                        session.skipped.truncate(kept);
                        return Err(EvalError::Search { engine, kind });
                    }
                    (SkipReason::SearchFailed, Some(engine))
                }
                Err(error) => return Err(error),
            };
            session.skipped.push(Skipped {
                probe,
                reason,
                engine,
            });
        }
        Ok(None)
    }

    /// Search for `probe` on both engines, OpenSearch's being `index`. Every
    /// message returned may be read by everyone now, and has the text it has
    /// now.
    async fn side_by_side(
        &self,
        probe: &Probe,
        index: &Option<SearchedIndex>,
    ) -> Result<Result<SideBySide, SkipReason>, EvalError> {
        let channels = self.channels().await?;
        let key = (probe.event_id.0, probe.created_at);
        let query = self
            .current(key)
            .await?
            .ok()
            .and_then(|target| probes::query(probe.shape, &probe.selector, &target.text));
        let Some(query) = query else {
            return Ok(Err(SkipReason::TargetChanged));
        };
        let search = EvalSearch::new(query, probe.shape.mode(), JUDGED_HITS as u32, &channels);
        let mut pages = BTreeMap::new();
        for engine in BOTH_ENGINES {
            pages.insert(engine, self.page_with_retry(engine, &search).await?);
        }
        if self.searched_index(&BOTH_ENGINES).await? != *index {
            return Err(EvalError::Invalid(
                "the probe report is of another search index than the one searched now: make a \
                 new report, and judge that one"
                    .into(),
            ));
        }
        if self.recheck(key, pages.values_mut()).await?.is_err() {
            return Ok(Err(SkipReason::TargetChanged));
        }
        // A list without a hit its engine returned isn't that engine's list.
        if pages.values().any(|page| page.hits.len() < page.raw) {
            return Ok(Err(SkipReason::HiddenHit));
        }
        let shown = |page: Page| page.hits.into_iter().map(ShownHit::from).collect();
        Ok(Ok(SideBySide {
            query: search.q,
            lists: pages
                .into_iter()
                .map(|(engine, page)| (engine, shown(page)))
                .collect(),
        }))
    }
}

/// How often each list was picked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Picks {
    /// Picks of OpenSearch.
    pub opensearch: u32,
    /// Picks of Postgres.
    pub postgres: u32,
    /// Ties, those of identical lists included.
    pub ties: u32,
    /// Ties because the lists were identical.
    pub identical: u32,
    /// OpenSearch's share of the picks that weren't ties. `None` without
    /// one.
    pub win_rate: Option<WinRate>,
}

/// A share and its 95% Wilson interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WinRate {
    /// The share.
    pub rate: f64,
    /// Lower end.
    pub low: f64,
    /// Upper end.
    pub high: f64,
}

impl Picks {
    pub(super) fn of<'a>(judged: impl IntoIterator<Item = &'a Judgment>) -> Self {
        let mut picks = Self::default();
        for judgment in judged {
            match judgment.pick {
                Pick::Postgres => picks.postgres += 1,
                Pick::OpenSearch => picks.opensearch += 1,
                Pick::Tie => picks.ties += 1,
            }
            picks.identical += u32::from(judgment.identical);
        }
        picks.win_rate = buzz_core::side_by_side::wilson(picks.opensearch, picks.decisive())
            .map(|(rate, [low, high])| WinRate { rate, low, high });
        picks
    }

    /// Picks that weren't ties.
    pub fn decisive(&self) -> u32 {
        self.opensearch + self.postgres
    }
}

/// How one engine's lists were graded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Graded {
    /// Mean nDCG@5. Both engines are measured against the best order of all
    /// the messages shown.
    pub ndcg5: f64,
    /// Mean share of the five places that hold a related message.
    pub precision5: f64,
    /// Share of lists whose first message is what the searcher wanted.
    pub top1_relevant: f64,
}

/// The result of a judging session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgingSummary {
    /// Comparisons to judge.
    pub comparisons: usize,
    /// Those judged.
    pub judged: usize,
    /// Those not shown, by reason.
    pub skipped: BTreeMap<SkipReason, usize>,
    /// The picks the switch decision counts: over `rare2`, `rare3`,
    /// `prefix2`, `prefix3` and `url`.
    pub gated: Picks,
    /// The same with `accent` and `stem`, which Postgres can't answer by
    /// design.
    pub gated_with_folding: Picks,
    /// Picks per shape.
    pub shapes: BTreeMap<Shape, Picks>,
    /// Comparisons with grades, over every shape. Identical lists have none.
    pub graded: usize,
    /// How each engine's lists were graded, each shape weighted the same.
    pub grades: BTreeMap<Engine, Graded>,
    /// OpenSearch minus Postgres in nDCG@5, each shape weighted the same.
    pub ndcg5: Option<Difference>,
}

impl Judgments {
    /// The picks of `shapes`.
    pub(super) fn picks(&self, shapes: &[Shape]) -> Picks {
        Picks::of(
            self.judged
                .iter()
                .filter(|judgment| shapes.contains(&judgment.probe.shape)),
        )
    }

    /// Count the picks and score the grades so far.
    pub fn summary(&self) -> JudgingSummary {
        let mut skipped = BTreeMap::new();
        for skip in &self.skipped {
            *skipped.entry(skip.reason).or_insert(0) += 1;
        }
        let graded: Vec<_> = self
            .judged
            .iter()
            .filter(|judgment| !judgment.grades.is_empty())
            .collect();
        let shapes: BTreeSet<_> = graded.iter().map(|judged| judged.probe.shape).collect();
        let shapes: Vec<_> = shapes.into_iter().collect();
        let values = |of: &dyn Fn(&Judgment) -> f64| {
            let mut values = ByMessage::default();
            for judgment in &graded {
                values.add(judgment.probe.event_id, judgment.probe.shape, of(judgment));
            }
            values
        };
        let mean = |engine, of: fn(&Graded) -> f64| {
            values(&|judgment| of(&graded_list(judgment, engine))).mean(&shapes)
        };
        let grades = BOTH_ENGINES.into_iter().filter_map(|engine| {
            let graded = Graded {
                ndcg5: mean(engine, |graded| graded.ndcg5)?,
                precision5: mean(engine, |graded| graded.precision5)?,
                top1_relevant: mean(engine, |graded| graded.top1_relevant)?,
            };
            Some((engine, graded))
        });
        let grades = grades.collect();
        let differences = values(&|judgment| {
            let of = |engine| graded_list(judgment, engine).ndcg5;
            of(Engine::OpenSearch) - of(Engine::Postgres)
        });
        JudgingSummary {
            comparisons: self.comparisons,
            judged: self.judged.len(),
            skipped,
            gated: self.picks(&SIDE_BY_SIDE_SHAPES),
            gated_with_folding: self.picks(&FULL_SHAPES),
            shapes: self
                .shapes
                .iter()
                .map(|shape| (*shape, self.picks(&[*shape])))
                .collect(),
            graded: graded.len(),
            grades,
            ndcg5: difference(&differences, &shapes, self.seed),
        }
    }
}

/// How `engine`'s list of `judgment` was graded.
fn graded_list(judgment: &Judgment, engine: Engine) -> Graded {
    let grade = |id: &EventId| judgment.grades.get(id).copied().unwrap_or(0);
    let list: Vec<u8> = judgment
        .hits
        .get(&engine)
        .into_iter()
        .flatten()
        .map(grade)
        .collect();
    let gain = |grades: &[u8]| -> f64 {
        let places = grades.iter().take(JUDGED_HITS).enumerate();
        // An empty `sum` is -0.0.
        places.fold(0.0, |total, (place, grade)| {
            let gain = f64::from(1u32 << grade.min(&TOP_GRADE)) - 1.0;
            total + gain / (place as f64 + 2.0).log2()
        })
    };
    let mut best: Vec<u8> = judgment.grades.values().copied().collect();
    best.sort_unstable_by(|a, b| b.cmp(a));
    let ideal = gain(&best);
    let related = list.iter().filter(|grade| **grade > 0).count();
    Graded {
        // Nothing worth finding: neither list is better.
        ndcg5: if ideal > 0.0 {
            gain(&list) / ideal
        } else {
            0.0
        },
        precision5: related as f64 / JUDGED_HITS as f64,
        top1_relevant: f64::from(u8::from(list.first() == Some(&TOP_GRADE))),
    }
}

#[cfg(test)]
mod tests {
    use super::super::probes::Selector;
    use super::super::report::tests::{report, result};
    use super::super::report::{FailedSearch, CLEAR_WIN_SHAPES};
    use super::*;

    fn probe(n: u8, shape: Shape) -> Probe {
        result(n, shape, Some(1), Some(1)).probe
    }

    fn judgment(n: u8, shape: Shape, pick: Pick) -> Judgment {
        Judgment {
            probe: probe(n, shape),
            pick,
            identical: false,
            hits: BTreeMap::new(),
            grades: BTreeMap::new(),
        }
    }

    fn session(shapes: &[Shape], comparisons: usize) -> (ProbeReport, Judgments) {
        let mut results = Vec::new();
        for (n, shape) in Shape::ALL.into_iter().cycle().take(90).enumerate() {
            results.push(result(n as u8, shape, Some(1), Some(1)));
        }
        let report = report(results);
        let session = Judgments::new(&report, shapes, comparisons, 5).unwrap();
        (report, session)
    }

    #[test]
    fn a_session_shows_each_probe_once_and_stops_at_its_size() {
        let (report, mut session) = session(Judgments::default_shapes(), 10);
        let mut seen = HashSet::new();
        let mut first = BTreeMap::new();
        while let Some(probe) = session.next(&report).unwrap() {
            assert!(seen.insert((probe.event_id, probe.shape)));
            assert_eq!(session.first_engine(&probe), session.first_engine(&probe));
            *first.entry(session.first_engine(&probe)).or_insert(0) += 1;
            // One in three can't be shown, and another takes its place.
            if seen.len() % 3 == 0 {
                session.skipped.push(Skipped {
                    probe,
                    reason: SkipReason::HiddenHit,
                    engine: None,
                });
            } else {
                session
                    .judged
                    .push(judgment(probe.event_id.0[0], probe.shape, Pick::Tie));
            }
            let json = serde_json::to_string(&session).unwrap();
            session = Judgments::from_json(&json).unwrap();
        }
        assert_eq!((session.judged.len(), session.skipped.len()), (10, 4));
        assert_eq!(first.len(), 2, "both engines come first at times");
        let counts = session.summary().shapes;
        assert!(counts.values().all(|picks| picks.ties >= 1), "{counts:?}");
        assert!(!counts.contains_key(&Shape::Partial));

        let mut other = report;
        other.started_at += 1;
        assert!(session.next(&other).is_err());
    }

    #[test]
    fn a_session_larger_than_its_report_is_refused() {
        let counted = &SIDE_BY_SIDE_SHAPES;
        let (report, _) = session(counted, 50);
        assert!(Judgments::new(&report, counted, 51, 1).is_err());
        assert!(Judgments::new(&report, counted, 0, 1).is_err());
    }

    #[test]
    fn a_session_without_a_shape_the_verdict_needs_is_refused() {
        let (mut report, _) = session(&FULL_SHAPES, 14);
        let error = |report: &ProbeReport, shapes: &[Shape], comparisons| {
            let session = Judgments::new(report, shapes, comparisons, 1);
            session.err().map(|error| error.to_string())
        };
        assert_eq!(error(&report, &SIDE_BY_SIDE_SHAPES, 5), None);
        // Too few to reach every shape, and a shape left out.
        for (shapes, comparisons) in [(&SIDE_BY_SIDE_SHAPES[..], 4), (&CLEAR_WIN_SHAPES[..], 20)] {
            let error = error(&report, shapes, comparisons).unwrap();
            assert!(error.contains("which the verdict needs"), "{error}");
        }
        // A shape that the report has no probe of.
        report.results.retain(|r| r.probe.shape != Shape::Prefix3);
        let missing = error(&report, &FULL_SHAPES, 40).unwrap();
        assert!(missing.contains("no comparison would be of prefix3"));
    }

    #[test]
    fn a_report_that_has_to_run_again_is_not_judged() {
        let counted = &SIDE_BY_SIDE_SHAPES;
        let (mut report, _) = session(counted, 10);
        let failed = |shape| FailedSearch {
            probe: probe(200, shape),
            engine: Engine::Postgres,
            kind: "timeout".into(),
        };
        report.failed.push(failed(Shape::Partial1));
        assert!(Judgments::new(&report, counted, 10, 1).is_ok());
        report.failed.push(failed(Shape::Rare2));
        assert!(Judgments::new(&report, counted, 10, 1).is_err());
    }

    #[test]
    fn shapes_postgres_cannot_answer_and_ties_stay_out_of_the_win_rate() {
        let (_, mut session) = session(&Shape::ALL, 10);
        session.judged = vec![
            judgment(1, Shape::Rare2, Pick::OpenSearch),
            judgment(2, Shape::Rare2, Pick::Postgres),
            judgment(3, Shape::Url, Pick::Tie),
            judgment(4, Shape::Stem, Pick::OpenSearch),
            judgment(5, Shape::Accent, Pick::OpenSearch),
            judgment(6, Shape::Partial1, Pick::Postgres),
            judgment(7, Shape::Prefix2, Pick::OpenSearch),
            judgment(8, Shape::Prefix3, Pick::Postgres),
        ];
        let summary = session.summary();
        assert_eq!(summary.gated.decisive(), 4);
        assert_eq!((summary.gated.opensearch, summary.gated.ties), (2, 1));
        assert_eq!(summary.gated.win_rate.unwrap().rate, 0.5);
        let with_folding = summary.gated_with_folding;
        assert_eq!((with_folding.opensearch, with_folding.postgres), (4, 2));
        assert_eq!(summary.shapes[&Shape::Partial1].postgres, 1);
        assert_eq!(summary.graded, 0);
    }

    #[test]
    fn grades_are_measured_against_everything_shown() {
        let id = |n: u8| EventId([n; 32]);
        let mut judged = judgment(1, Shape::Rare2, Pick::OpenSearch);
        judged.hits = BTreeMap::from([
            (Engine::Postgres, vec![id(3), id(2)]),
            (Engine::OpenSearch, vec![id(1), id(2)]),
        ]);
        judged.grades = BTreeMap::from([(id(1), 2), (id(2), 1), (id(3), 0)]);
        let postgres = graded_list(&judged, Engine::Postgres);
        let opensearch = graded_list(&judged, Engine::OpenSearch);
        assert_eq!(opensearch.ndcg5, 1.0);
        let third = 1.0 / 3f64.log2();
        assert!((postgres.ndcg5 - third / (3.0 + third)).abs() < 1e-9);
        assert_eq!((postgres.precision5, opensearch.precision5), (0.2, 0.4));
        assert_eq!(
            (postgres.top1_relevant, opensearch.top1_relevant),
            (0.0, 1.0)
        );
        judged.hits.insert(Engine::Postgres, Vec::new());
        let empty = graded_list(&judged, Engine::Postgres).ndcg5;
        assert!(empty == 0.0 && empty.is_sign_positive());
    }

    #[test]
    fn a_saved_session_holds_no_text() {
        let hit = |n: u8, text: &str| ShownHit {
            event_id: EventId([n; 32]),
            created_at: 1,
            author: Author::Person,
            text: text.into(),
        };
        let shown = SideBySide {
            query: "marmalade".into(),
            lists: BTreeMap::from([
                (Engine::Postgres, vec![hit(1, "marmalade jar")]),
                (Engine::OpenSearch, vec![hit(1, "marmalade jar")]),
            ]),
        };
        assert!(shown.identical());
        let judged = shown.judged(probe(1, Shape::Rare2), Pick::Tie, BTreeMap::new());
        assert!(judged.identical);
        assert_eq!(judged.probe.selector, Selector::Words(vec![0, 1]));
        assert!(!serde_json::to_string(&judged)
            .unwrap()
            .contains("marmalade"));
    }
}
