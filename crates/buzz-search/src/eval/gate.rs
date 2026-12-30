//! The verdict on whether OpenSearch's results are good enough to move
//! searches from Postgres to it, from saved reports and judgments. A gate
//! without enough to go on is inconclusive, which doesn't pass.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::invariants::{InvariantReport, Outcome, Source};
use super::judge::{Judgments, Picks, SkipReason};
use super::probes::{Probe, Shape};
use super::report::{
    paired, scores, Difference, Paired, ProbeReport, ProbeResult, Scores, SearchedIndex,
    CLEAR_WIN_SHAPES, FULL_SHAPES, REPORT_VERSION, SIDE_BY_SIDE_SHAPES,
};
use super::{Engine, EvalError, BOTH_ENGINES};

/// Days with a probe report the gate needs.
pub const MIN_REPORT_DAYS: usize = 7;

/// Messages a shape needs, over every report of the trial, and in the
/// baseline if it is a clear-win shape.
pub const MIN_SHAPE_MESSAGES: usize = 100;

/// Picks that weren't ties the side-by-side needs.
pub const MIN_DECISIVE_PICKS: u32 = 30;

/// Largest share of searches that may go unjudged. In the side-by-side, those
/// that failed or returned a message that is gone, and in the invariants, each
/// rule's live checks whose search failed. They could be an engine's worst.
pub const MAX_SKIPPED_SHARE: f64 = 0.05;

/// What a switch needs and no gate looks at.
pub const NOT_CHECKED: [&str; 4] = [
    "how fast each engine answers",
    "how often searches fail or time out in use",
    "whether messages are missing from the index",
    "how often only Postgres finds something",
];

/// A Postgres baseline this good leaves too little room to show a clear win.
pub const CEILING: f64 = 0.95;

/// Means of equal scores can differ by this much in floating point, which
/// must not decide which side of a limit they are on.
const ROUNDING: f64 = 1e-9;

/// The seed of the gate's intervals. Fixed, so the verdict depends on the
/// reports alone.
const SEED: u64 = 1;

/// What the owner of the decision fixes from the Postgres baseline, before
/// any report shows OpenSearch's scores. None has a default: without one, the
/// gates that need it are inconclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Least improvement in mean reciprocal rank that is a clear win.
    pub margin_mrr: Option<f64>,
    /// Least improvement in the share ranked in the first three.
    pub margin_top3: Option<f64>,
    /// Least improvement in the share returned.
    pub margin_recall60: Option<f64>,
    /// How far below zero the lower end of an interval may be and still count
    /// as "not worse".
    pub tolerance: Option<f64>,
}

/// What the verdict is reached from.
#[derive(Debug, Clone)]
pub struct GateInput<'a> {
    /// The Postgres run the thresholds were fixed from.
    pub baseline: Option<&'a ProbeReport>,
    /// The probe reports of the trial, one a day.
    pub probes: &'a [ProbeReport],
    /// Its invariants reports.
    pub invariants: &'a [InvariantReport],
    /// The side-by-side a person judged.
    pub judgments: Option<&'a Judgments>,
    /// The thresholds.
    pub thresholds: Thresholds,
    /// The shapes OpenSearch must win on, fixed with the thresholds.
    pub clear_win_shapes: &'a [Shape],
    /// Whether someone has explained every live failure of a rule on
    /// OpenSearch.
    pub live_failures_explained: bool,
}

impl GateInput<'_> {
    /// The usual shapes OpenSearch must win on: `rare2`, `rare3`, `prefix2`
    /// and `prefix3`.
    pub fn default_clear_win_shapes() -> &'static [Shape] {
        &CLEAR_WIN_SHAPES
    }
}

/// One condition for the switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// The reports cover the trial, and came after the baseline.
    Source,
    /// OpenSearch follows every rule.
    Invariants,
    /// OpenSearch beats Postgres by the margins.
    ClearWin,
    /// OpenSearch is worse on no shape.
    NoShapeWorse,
    /// People prefer OpenSearch's results.
    SideBySide,
}

/// The verdict of one gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateVerdict {
    /// The gate.
    pub gate: Gate,
    /// Its verdict.
    pub verdict: Outcome,
    /// What kept it from passing.
    pub reasons: Vec<String>,
}

/// Merged scores of a group of shapes, each with the same weight. A message
/// drawn in several reports counts once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergedScores {
    /// The shapes.
    pub shapes: Vec<Shape>,
    /// Different messages searched for.
    pub messages: usize,
    /// Scores of each engine.
    pub engines: BTreeMap<Engine, Scores>,
    /// The comparison.
    pub paired: Option<Paired>,
}

/// The verdict and the numbers behind it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateReport {
    /// [`REPORT_VERSION`].
    pub version: u32,
    /// The community evaluated.
    pub community: Uuid,
    /// The index every report searched.
    pub index: Option<SearchedIndex>,
    /// Fails if a gate fails. Otherwise inconclusive if one is. A pass is
    /// about relevance only.
    pub verdict: Outcome,
    /// Every gate.
    pub gates: Vec<GateVerdict>,
    /// [`NOT_CHECKED`], whatever the verdict.
    pub not_checked: Vec<String>,
    /// The thresholds used.
    pub thresholds: Thresholds,
    /// Postgres's baseline scores over the clear-win shapes.
    pub baseline: Option<Scores>,
    /// Scores over the clear-win shapes.
    pub clear_win: MergedScores,
    /// Each shape's scores. `partial` and `partial1` are in no gate.
    pub shapes: Vec<MergedScores>,
    /// Scores over every shape but the half-typed words. In no gate.
    pub full_mean: MergedScores,
    /// Scores over `rare2`, `rare3`, `prefix2`, `prefix3` and `url`. In no
    /// gate.
    pub gated_mean_with_url: MergedScores,
    /// The picks the side-by-side gate counts: those of `rare2`, `rare3`,
    /// `prefix2`, `prefix3` and `url`.
    pub picks: Option<Picks>,
}

/// A verdict being reached: it starts as a pass, and reasons lower it.
struct Verdict(Outcome, Vec<String>);

impl Verdict {
    fn new() -> Self {
        Self(Outcome::Pass, Vec::new())
    }

    fn fail(&mut self, reason: impl Into<String>) {
        self.0 = Outcome::Fail;
        self.1.push(reason.into());
    }

    fn unknown(&mut self, reason: impl Into<String>) {
        if self.0 == Outcome::Pass {
            self.0 = Outcome::Inconclusive;
        }
        self.1.push(reason.into());
    }

    fn of(self, gate: Gate) -> GateVerdict {
        GateVerdict {
            gate,
            verdict: self.0,
            reasons: self.1,
        }
    }
}

/// The three measures a gate reads.
#[derive(Debug, Clone, Copy)]
enum Gated {
    Mrr,
    Top3,
    Recall60,
}

impl Gated {
    const ALL: [Self; 3] = [Self::Mrr, Self::Top3, Self::Recall60];

    fn name(self) -> &'static str {
        match self {
            Self::Mrr => "MRR",
            Self::Top3 => "top-3",
            Self::Recall60 => "recall@60",
        }
    }

    fn score(self, scores: &Scores) -> f64 {
        match self {
            Self::Mrr => scores.mrr,
            Self::Top3 => scores.top3,
            Self::Recall60 => scores.recall60,
        }
    }

    fn difference(self, paired: &Paired) -> Difference {
        match self {
            Self::Mrr => paired.mrr,
            Self::Top3 => paired.top3,
            Self::Recall60 => paired.recall60,
        }
    }

    fn margin(self, thresholds: &Thresholds) -> Option<f64> {
        match self {
            Self::Mrr => thresholds.margin_mrr,
            Self::Top3 => thresholds.margin_top3,
            Self::Recall60 => thresholds.margin_recall60,
        }
    }
}

impl GateReport {
    /// Reach the verdict. Fails when the input can't belong together, such
    /// as reports of two communities.
    pub fn new(input: &GateInput<'_>) -> Result<Self, EvalError> {
        let community = check(input)?;
        let index = one_index(input)?;
        let results: Vec<&ProbeResult> = input.probes.iter().flat_map(|r| &r.results).collect();
        let merged = |shapes: &[Shape]| merge(&results, shapes);
        let clear_win = merged(input.clear_win_shapes);
        let shapes: Vec<_> = Shape::ALL.iter().map(|shape| merged(&[*shape])).collect();
        let baseline = input.baseline.and_then(|report| {
            let results: Vec<_> = report.results.iter().collect();
            scores(&results, input.clear_win_shapes, &[Engine::Postgres]).remove(&Engine::Postgres)
        });
        // A judge who knows who leads may lean one way in the rest.
        let judged = input.judgments.filter(|judged| judged.complete());
        let picks = judged.map(|judged| judged.picks(&SIDE_BY_SIDE_SHAPES));
        let gates = vec![
            source(input).of(Gate::Source),
            invariants(input).of(Gate::Invariants),
            clear_win_verdict(input, &clear_win, &shapes, baseline.as_ref()).of(Gate::ClearWin),
            no_shape_worse(&shapes, input.thresholds.tolerance).of(Gate::NoShapeWorse),
            side_by_side(input, picks.as_ref()).of(Gate::SideBySide),
        ];
        let any = |outcome| gates.iter().any(|gate| gate.verdict == outcome);
        let verdict = [Outcome::Fail, Outcome::Inconclusive]
            .into_iter()
            .find(|outcome| any(*outcome))
            .unwrap_or(Outcome::Pass);
        Ok(Self {
            version: REPORT_VERSION,
            community,
            index,
            verdict,
            gates,
            not_checked: NOT_CHECKED.map(String::from).to_vec(),
            thresholds: input.thresholds,
            baseline,
            clear_win,
            shapes,
            full_mean: merged(&FULL_SHAPES),
            gated_mean_with_url: merged(&SIDE_BY_SIDE_SHAPES),
            picks,
        })
    }
}

/// The community of every input.
fn check(input: &GateInput<'_>) -> Result<Uuid, EvalError> {
    let invalid = |why: &str| Err(EvalError::Invalid(why.into()));
    let probes = input.baseline.into_iter().chain(input.probes);
    let communities: BTreeSet<Uuid> = probes
        .map(|report| report.community)
        .chain(input.invariants.iter().map(|report| report.community))
        .chain(input.judgments.map(|judgments| judgments.community))
        .collect();
    let mut communities = communities.into_iter();
    let (Some(community), None) = (communities.next(), communities.next()) else {
        return invalid("give at least one report, all of one community");
    };
    let on_both = |report: &ProbeReport| BOTH_ENGINES.iter().all(|e| report.engines.contains(e));
    if !input.probes.iter().all(on_both) {
        return invalid("a probe report did not run on both engines");
    }
    // The margins are fixed from the baseline before anyone sees OpenSearch's
    // scores, so it can't hold them.
    if input
        .baseline
        .is_some_and(|report| report.engines != [Engine::Postgres])
    {
        return invalid("the baseline did not run on Postgres alone");
    }
    let days: BTreeSet<_> = input.probes.iter().map(day).collect();
    if days.len() < input.probes.len() {
        return invalid("give one probe report a day: two started on the same UTC day");
    }
    let thresholds = &input.thresholds;
    let mut given = [
        thresholds.margin_mrr,
        thresholds.margin_top3,
        thresholds.margin_recall60,
        thresholds.tolerance,
    ]
    .into_iter()
    .flatten();
    if !given.all(|value| (0.0..=1.0).contains(&value)) {
        return invalid("margins and the tolerance are between 0 and 1");
    }
    let shapes: BTreeSet<_> = input.clear_win_shapes.iter().collect();
    if shapes.is_empty()
        || shapes.len() < input.clear_win_shapes.len()
        || !input
            .clear_win_shapes
            .iter()
            .all(|shape| SIDE_BY_SIDE_SHAPES.contains(shape))
    {
        let names = SIDE_BY_SIDE_SHAPES.map(Shape::label).join(", ");
        return invalid(&format!("a clear win counts only {names}, each once"));
    }
    if input.clear_win_shapes == [Shape::Url] {
        // Postgres misses nearly every link by the way it stores them.
        return invalid("a win on url alone says little about ranking: add another shape");
    }
    Ok(community)
}

/// The index that every report and judgment on OpenSearch is of. Results of
/// two indexes, or of two mapping versions, are not of one engine.
fn one_index(input: &GateInput<'_>) -> Result<Option<SearchedIndex>, EvalError> {
    let invariants = input.invariants.iter();
    let invariants = invariants.filter(|report| report.engines.contains(&Engine::OpenSearch));
    let mut indexes = (input.probes.iter().map(|report| &report.index))
        .chain(invariants.map(|report| &report.index))
        .chain(input.judgments.map(|judgments| &judgments.index));
    let Some(first) = indexes.next() else {
        return Ok(None);
    };
    let name = |index: &Option<SearchedIndex>| match index {
        Some(index) => match index.mapping_version {
            Some(version) => format!("{} (mapping {version})", index.name),
            None => index.name.clone(),
        },
        None => "an unnamed index".into(),
    };
    match indexes.find(|index| *index != first || index.is_none()) {
        Some(other) => Err(EvalError::Invalid(format!(
            "the reports are of different search indexes: {} and {}",
            name(first),
            name(other)
        ))),
        None => Ok(first.clone()),
    }
}

/// Different messages that `results` searched for with `shapes`.
fn messages<'a>(results: impl IntoIterator<Item = &'a ProbeResult>, shapes: &[Shape]) -> usize {
    let messages: BTreeSet<_> = results
        .into_iter()
        .filter(|result| shapes.contains(&result.probe.shape))
        .map(|result| result.probe.event_id)
        .collect();
    messages.len()
}

fn merge(results: &[&ProbeResult], shapes: &[Shape]) -> MergedScores {
    MergedScores {
        shapes: shapes.to_vec(),
        messages: messages(results.iter().copied(), shapes),
        engines: scores(results, shapes, &BOTH_ENGINES),
        paired: paired(results, shapes, SEED),
    }
}

/// The UTC day `report` started on.
fn day(report: &ProbeReport) -> i64 {
    report.started_at.div_euclid(86_400)
}

/// The days with a report that scored a judged shape. An empty report is no
/// evidence.
fn scored_days(input: &GateInput<'_>) -> BTreeSet<i64> {
    let scored = |report: &&ProbeReport| {
        let mut results = report.results.iter();
        results.any(|result| FULL_SHAPES.contains(&result.probe.shape))
    };
    input.probes.iter().filter(scored).map(day).collect()
}

fn source(input: &GateInput<'_>) -> Verdict {
    let mut verdict = Verdict::new();
    let days = scored_days(input).len();
    if days < MIN_REPORT_DAYS {
        verdict.unknown(format!(
            "days with a probe report: {days} of the {MIN_REPORT_DAYS} needed"
        ));
    }
    // Left out of the scores, they could hide an engine's worst queries. The
    // baseline's could also lift a measure over the ceiling.
    let failed: usize = input
        .baseline
        .into_iter()
        .chain(input.probes)
        .map(ProbeReport::judged_shape_failures)
        .sum();
    if failed > 0 {
        verdict.unknown(format!("{failed} searches failed: run those reports again"));
    }
    match input.baseline {
        None => verdict.unknown("no Postgres baseline"),
        Some(baseline) => {
            let earliest = input.probes.iter().map(|report| report.started_at).min();
            if earliest.is_some_and(|earliest| earliest <= baseline.started_at) {
                verdict.unknown("a probe report is older than the baseline");
            }
        }
    }
    verdict
}

fn invariants(input: &GateInput<'_>) -> Verdict {
    let mut verdict = Verdict::new();
    if input.invariants.is_empty() {
        verdict.unknown("no invariants report");
    }
    let first_day = scored_days(input).first().copied();
    let baseline = input.baseline.map(|report| report.started_at);
    let mut live = 0;
    for report in input.invariants {
        let at = report.started_at;
        if first_day.is_some_and(|first| at.div_euclid(86_400) < first)
            || baseline.is_some_and(|baseline| at <= baseline)
        {
            verdict.unknown(format!("the run at {at} is older than the trial"));
        }
        if let Some(stopped) = &report.stopped {
            verdict.unknown(format!("the run at {at} stopped early: {stopped}"));
        }
        match report.canary.get(&Engine::OpenSearch) {
            Some(Outcome::Pass) => {}
            Some(Outcome::Fail) => verdict.fail(format!("a canary rule fails in the run at {at}")),
            Some(Outcome::Inconclusive) => {
                verdict.unknown(format!("the canary is inconclusive in the run at {at}"));
            }
            None => verdict.unknown(format!("the run at {at} left OpenSearch out")),
        }
        for counts in &report.counts {
            if (counts.engine, counts.source) != (Engine::OpenSearch, Source::Live) {
                continue;
            }
            live += counts.fail;
            let failed = report.problems.iter().filter(|check| {
                (check.invariant, check.source, check.engine)
                    == (counts.invariant, counts.source, counts.engine)
                    && check.search_failed()
            });
            let failed = failed.count();
            let checks = (counts.pass + counts.fail + counts.inconclusive) as usize;
            if too_large_a_share(failed, checks) {
                verdict.unknown(format!(
                    "searches failed in {failed} of {checks} live checks of {} in the run at {at}",
                    counts.invariant.label()
                ));
            }
        }
    }
    if live > 0 && !input.live_failures_explained {
        verdict.unknown(format!("{live} live checks fail and are not explained"));
    }
    verdict
}

fn clear_win_verdict(
    input: &GateInput<'_>,
    merged: &MergedScores,
    shapes: &[MergedScores],
    baseline: Option<&Scores>,
) -> Verdict {
    let thresholds = &input.thresholds;
    let mut verdict = Verdict::new();
    let (Some(report), Some(baseline)) = (input.baseline, baseline) else {
        verdict.unknown("no baseline scores for these shapes");
        return verdict;
    };
    let Some(paired) = &merged.paired else {
        verdict.unknown("a shape has no probes");
        return verdict;
    };
    // Few messages give a wide interval, which would read as a loss. In the
    // baseline they can put a measure at the ceiling, where OpenSearch only
    // has to be no worse.
    let in_trial = shapes
        .iter()
        .filter(|shape| merged.shapes.contains(&shape.shapes[0]))
        .filter_map(|merged| thin(merged.shapes[0], merged.messages));
    let in_baseline = merged.shapes.iter().filter_map(|shape| {
        let reason = thin(*shape, messages(&report.results, &[*shape]))?;
        Some(format!("in the baseline, {reason}"))
    });
    let thin: Vec<_> = in_trial.chain(in_baseline).collect();
    if !thin.is_empty() {
        for reason in thin {
            verdict.unknown(reason);
        }
        return verdict;
    }
    let at_ceiling = |measure: &Gated| measure.score(baseline) >= CEILING - ROUNDING;
    if Gated::ALL.iter().all(at_ceiling) {
        verdict.unknown("the baseline is at the ceiling on every measure");
        return verdict;
    }
    for measure in Gated::ALL {
        let name = measure.name();
        let difference = measure.difference(paired);
        if at_ceiling(&measure) {
            not_worse(&mut verdict, name, difference, thresholds.tolerance);
            continue;
        }
        let Some(margin) = measure.margin(thresholds) else {
            verdict.unknown(format!("no margin for {name}"));
            continue;
        };
        if difference.mean < margin - ROUNDING || difference.low <= ROUNDING {
            verdict.fail(format!(
                "{name} changes by {:+.3} (at least {:+.3}), short of {margin:.3} or not clear \
                 of zero",
                difference.mean, difference.low
            ));
        }
    }
    verdict
}

/// Why `messages` are too few to judge `shape`. `None` when they are enough.
fn thin(shape: Shape, messages: usize) -> Option<String> {
    (messages < MIN_SHAPE_MESSAGES).then(|| {
        format!(
            "messages with {}: {messages} of the {MIN_SHAPE_MESSAGES} needed",
            shape.label()
        )
    })
}

fn no_shape_worse(shapes: &[MergedScores], tolerance: Option<f64>) -> Verdict {
    let mut verdict = Verdict::new();
    for merged in shapes {
        let shape = merged.shapes[0];
        if !FULL_SHAPES.contains(&shape) {
            continue;
        }
        let label = shape.label();
        if let Some(reason) = thin(shape, merged.messages) {
            verdict.unknown(reason);
            continue;
        }
        let Some(paired) = &merged.paired else {
            verdict.unknown(format!("{label} has no comparison"));
            continue;
        };
        for measure in Gated::ALL {
            let name = format!("{label} {}", measure.name());
            not_worse(&mut verdict, &name, measure.difference(paired), tolerance);
        }
    }
    verdict
}

fn not_worse(verdict: &mut Verdict, name: &str, difference: Difference, tolerance: Option<f64>) {
    match tolerance {
        None => verdict.unknown(format!("no tolerance for {name}")),
        Some(tolerance) if difference.low < -tolerance - ROUNDING => verdict.fail(format!(
            "{name} may be worse by {:.3}, past the tolerance of {tolerance:.3}",
            -difference.low
        )),
        Some(_) => {}
    }
}

fn side_by_side(input: &GateInput<'_>, picks: Option<&Picks>) -> Verdict {
    let mut verdict = Verdict::new();
    let Some(judgments) = input.judgments else {
        verdict.unknown("no judgments");
        return verdict;
    };
    // A pilot from before the baseline doesn't count.
    let mut reports = input.probes.iter();
    let Some(report) = reports.find(|report| judgments.is_of(report)) else {
        verdict.unknown("the judgments are of none of the probe reports");
        return verdict;
    };
    if !judgments.probes_are_in(report) {
        verdict.unknown("a judged search is not in its probe report");
        return verdict;
    }
    let Some(picks) = picks else {
        // Stopping at a good moment would make a win likelier than it is.
        verdict.unknown(format!(
            "{} of {} comparisons are judged",
            judgments.judged.len(),
            judgments.comparisons
        ));
        return verdict;
    };
    if let Some(reason) = too_many_skipped(judgments) {
        verdict.unknown(reason);
        return verdict;
    }
    // Those judged, not those asked for: a shape's searches can all be missing
    // from the report or skipped.
    let judged: BTreeSet<_> = judgments.judged.iter().map(|j| j.probe.shape).collect();
    let missing: Vec<_> = SIDE_BY_SIDE_SHAPES
        .iter()
        .filter(|shape| !judged.contains(shape))
        .map(|shape| shape.label())
        .collect();
    if !missing.is_empty() {
        verdict.unknown(format!("nobody judged {}", missing.join(", ")));
        return verdict;
    }
    if picks.decisive() < MIN_DECISIVE_PICKS {
        verdict.unknown(format!(
            "picks that weren't ties: {} of the {MIN_DECISIVE_PICKS} needed",
            picks.decisive()
        ));
        return verdict;
    }
    match picks.win_rate {
        Some(rate) if rate.low > 0.5 => {}
        rate => verdict.fail(format!(
            "OpenSearch wins {} of {}, and its win rate may be as low as {:.2}",
            picks.opensearch,
            picks.decisive(),
            rate.map_or(0.0, |rate| rate.low)
        )),
    }
    verdict
}

/// Why too many searches of the counted shapes were skipped for a reason that
/// may be an engine's doing. `None` when few were.
fn too_many_skipped(judgments: &Judgments) -> Option<String> {
    let counts = |probe: &Probe| SIDE_BY_SIDE_SHAPES.contains(&probe.shape);
    let skipped = |reason| {
        let skipped = judgments.skipped.iter();
        skipped
            .filter(|skipped| skipped.reason == reason && counts(&skipped.probe))
            .count()
    };
    let judged = judgments.judged.iter();
    let judged = judged.filter(|judgment| counts(&judgment.probe)).count();
    let failed = skipped(SkipReason::SearchFailed);
    let hidden = skipped(SkipReason::HiddenHit);
    let searches = judged + failed + hidden;
    too_large_a_share(failed + hidden, searches).then(|| {
        format!(
            "of {searches} searches, {failed} failed and {hidden} returned a message that is \
             gone: more than {:.0}% were not judged",
            MAX_SKIPPED_SHARE * 100.0
        )
    })
}

fn too_large_a_share(skipped: usize, searches: usize) -> bool {
    skipped as f64 > MAX_SKIPPED_SHARE * searches as f64 + ROUNDING
}

#[cfg(test)]
mod tests {
    use super::super::invariants::{Check, CheckCounts, Invariant};
    use super::super::judge::{Judgment, Pick, Skipped};
    use super::super::report::tests::{report, result};
    use super::super::report::FailedSearch;
    use super::*;

    const DAY: i64 = 86_400;

    /// The ranks of the target on Postgres and on OpenSearch.
    type Ranks = (Option<u32>, Option<u32>);

    /// Evidence that passes, for each test to spoil.
    #[derive(Clone)]
    struct Trial {
        baseline: ProbeReport,
        probes: Vec<ProbeReport>,
        invariants: Vec<InvariantReport>,
        judgments: Judgments,
        thresholds: Thresholds,
        clear_win_shapes: &'static [Shape],
    }

    /// A report with 100 messages of each shape, message `n` of which has
    /// the ranks `ranks(shape, n)`.
    fn probe_report(day: i64, ranks: impl Fn(Shape, u8) -> Ranks) -> ProbeReport {
        let mut results = Vec::new();
        for shape in Shape::ALL {
            for n in 0..100 {
                let (postgres, opensearch) = ranks(shape, n);
                results.push(result(n, shape, postgres, opensearch));
            }
        }
        let mut report = report(results);
        report.started_at += day * DAY;
        report
    }

    fn baseline(ranks: impl Fn(Shape, u8) -> Ranks) -> ProbeReport {
        let mut report = probe_report(0, ranks);
        report.engines = vec![Engine::Postgres];
        report.index = None;
        for result in &mut report.results {
            result.ranks.remove(&Engine::OpenSearch);
        }
        report
    }

    /// A session over the shapes that count, with these picks.
    fn picks(opensearch: usize, postgres: usize, ties: usize) -> Judgments {
        let report = probe_report(1, |_, _| (Some(1), Some(1)));
        let picked = [
            (Pick::OpenSearch, opensearch),
            (Pick::Postgres, postgres),
            (Pick::Tie, ties),
        ];
        let picked = picked.map(|(pick, count)| vec![pick; count]).concat();
        let mut session = Judgments::new(&report, &SIDE_BY_SIDE_SHAPES, picked.len(), 1).unwrap();
        for pick in picked {
            let probe = session.next(&report).unwrap().unwrap();
            session.judged.push(Judgment {
                probe,
                pick,
                identical: false,
                hits: BTreeMap::new(),
                grades: BTreeMap::new(),
            });
        }
        session
    }

    /// Judge `count` more searches of `shape`, all with the same pick.
    fn judge_more(session: &mut Judgments, shape: Shape, pick: Pick, count: u8) {
        for n in 0..count {
            session.judged.push(Judgment {
                probe: result(n, shape, None, None).probe,
                pick,
                identical: false,
                hits: BTreeMap::new(),
                grades: BTreeMap::new(),
            });
        }
        session.comparisons = session.judged.len();
    }

    impl Trial {
        fn new(ranks: impl Fn(Shape, u8) -> Ranks) -> Self {
            let canary = [(Engine::OpenSearch, Outcome::Pass)];
            Self {
                baseline: baseline(&ranks),
                probes: (1..=7).map(|day| probe_report(day, &ranks)).collect(),
                invariants: vec![InvariantReport {
                    version: REPORT_VERSION,
                    community: Uuid::nil(),
                    started_at: probe_report(1, &ranks).started_at,
                    seed: 1,
                    engines: BOTH_ENGINES.to_vec(),
                    index: probe_report(1, &ranks).index,
                    stopped: None,
                    canary: BTreeMap::from(canary),
                    counts: Vec::new(),
                    problems: Vec::new(),
                }],
                judgments: picks(21, 9, 5),
                thresholds: Thresholds {
                    margin_mrr: Some(0.05),
                    margin_top3: Some(0.05),
                    margin_recall60: Some(0.05),
                    tolerance: Some(0.02),
                },
                clear_win_shapes: GateInput::default_clear_win_shapes(),
            }
        }

        fn report(&self) -> GateReport {
            GateReport::new(&GateInput {
                baseline: Some(&self.baseline),
                probes: &self.probes,
                invariants: &self.invariants,
                judgments: Some(&self.judgments),
                thresholds: self.thresholds,
                clear_win_shapes: self.clear_win_shapes,
                live_failures_explained: false,
            })
            .unwrap()
        }

        fn verdict(&self, gate: Gate) -> Outcome {
            let report = self.report();
            let gates: BTreeMap<_, _> = report.gates.iter().map(|g| (g.gate, g.verdict)).collect();
            gates[&gate]
        }
    }

    /// OpenSearch wins on every measure but recall@60, where both are
    /// perfect.
    fn clear_win(_: Shape, _: u8) -> Ranks {
        (Some(10), Some(1))
    }

    #[test]
    fn a_clear_win_with_equal_recall_at_the_ceiling_passes() {
        let report = Trial::new(clear_win).report();
        assert_eq!(report.verdict, Outcome::Pass, "{:?}", report.gates);
        assert_eq!(report.gates.len(), 5);
        assert_eq!(report.not_checked, NOT_CHECKED, "a pass is not everything");
        assert_eq!(report.index, probe_report(1, clear_win).index);
        assert_eq!(report.baseline.unwrap().recall60, 1.0);
    }

    #[test]
    fn worse_recall_at_the_ceiling_fails() {
        // Four in a hundred are lost, which keeps the other two wins clear.
        let trial = Trial::new(|_, n| (Some(10), (n >= 4).then_some(1)));
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        assert_eq!(trial.report().verdict, Outcome::Fail);
    }

    #[test]
    fn a_baseline_at_the_ceiling_on_every_measure_is_inconclusive() {
        let trial = Trial::new(|_, _| (Some(1), Some(1)));
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Inconclusive);
    }

    #[test]
    fn equal_scores_are_no_clear_win() {
        let trial = Trial::new(|_, _| (Some(10), Some(10)));
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Pass);
    }

    #[test]
    fn a_win_below_a_margin_is_no_clear_win() {
        let mut trial = Trial::new(clear_win);
        trial.thresholds.margin_mrr = Some(0.95);
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
    }

    #[test]
    fn a_win_from_links_accents_and_stems_alone_is_no_clear_win() {
        let trial = Trial::new(|shape, _| match shape {
            Shape::Url | Shape::Accent | Shape::Stem => (None, Some(1)),
            _ => (Some(10), Some(10)),
        });
        let report = trial.report();
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        assert_eq!(report.clear_win.shapes, CLEAR_WIN_SHAPES);
        // They are reported beside it.
        assert!(report.gated_mean_with_url.paired.unwrap().mrr.low > 0.0);
        assert!(report.full_mean.paired.unwrap().mrr.low > 0.0);
    }

    #[test]
    fn a_loss_in_prefix_mode_undoes_a_win_in_full_text_mode() {
        let mut trial = Trial::new(|shape, n| match shape {
            Shape::Prefix2 | Shape::Prefix3 => (Some(1), Some(10)),
            _ => clear_win(shape, n),
        });
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Fail);
        trial.clear_win_shapes = &[Shape::Rare2, Shape::Rare3];
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Pass);

        // Nor do reports without the prefix shapes say anything of them.
        let mut trial = Trial::new(clear_win);
        for report in &mut trial.probes {
            let prefix = [Shape::Prefix2, Shape::Prefix3];
            report.results.retain(|r| !prefix.contains(&r.probe.shape));
        }
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Inconclusive);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Inconclusive);
    }

    #[test]
    fn worse_links_still_fail_no_shape_worse() {
        let trial = Trial::new(|shape, n| match shape {
            Shape::Url => (Some(1), Some(10)),
            _ => clear_win(shape, n),
        });
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Pass);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Fail);
    }

    #[test]
    fn links_and_prefix_mode_change_the_side_by_side_and_accents_and_stems_do_not() {
        // The verdict on some picks for OpenSearch and for Postgres, after one
        // of them takes 60 more of one shape.
        let after = |shape, counted: (usize, usize), pick| {
            let mut trial = Trial::new(clear_win);
            trial.judgments = picks(counted.0, counted.1, 0);
            judge_more(&mut trial.judgments, shape, pick, 60);
            trial.verdict(Gate::SideBySide)
        };
        for shape in [Shape::Accent, Shape::Stem] {
            assert_eq!(after(shape, (21, 9), Pick::Postgres), Outcome::Pass);
            assert_eq!(after(shape, (9, 21), Pick::OpenSearch), Outcome::Fail);
            // Nor do they make up for too few picks.
            let few = after(shape, (20, 0), Pick::OpenSearch);
            assert_eq!(few, Outcome::Inconclusive);
        }
        for shape in [Shape::Url, Shape::Prefix2, Shape::Prefix3] {
            assert_eq!(after(shape, (21, 9), Pick::Postgres), Outcome::Fail);
            assert_eq!(after(shape, (9, 21), Pick::OpenSearch), Outcome::Pass);
        }
    }

    #[test]
    fn a_shape_with_better_mrr_and_worse_top_3_fails() {
        let trial = Trial::new(|shape, n| match shape {
            // MRR goes from 0.33 to 0.4, and top-3 from 100% to 20%.
            Shape::Stem => (Some(3), Some(if n < 20 { 1 } else { 4 })),
            _ => clear_win(shape, n),
        });
        let stem = trial.report().shapes.into_iter();
        let stem = stem.filter(|scores| scores.shapes == [Shape::Stem]);
        assert!(stem.map(|s| s.paired.unwrap().mrr.mean).sum::<f64>() > 0.0);
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Pass);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Fail);
    }

    #[test]
    fn half_typed_words_change_no_verdict() {
        let mut trial = Trial::new(|shape, n| match shape {
            Shape::Partial | Shape::Partial1 => (Some(1), None),
            _ => clear_win(shape, n),
        });
        assert_eq!(trial.report().verdict, Outcome::Pass);
        for judgment in &mut trial.judgments.judged {
            if judgment.pick == Pick::OpenSearch {
                judgment.probe.shape = Shape::Partial;
            }
        }
        // The picks are gone, not lost.
        let picks = trial.report().picks.unwrap();
        assert_eq!((picks.opensearch, picks.postgres), (0, 9));
    }

    #[test]
    fn the_side_by_side_needs_a_clear_majority_of_enough_picks() {
        let mut trial = Trial::new(clear_win);
        let mut verdict = |judgments| {
            trial.judgments = judgments;
            trial.verdict(Gate::SideBySide)
        };
        assert_eq!(verdict(picks(21, 9, 0)), Outcome::Pass);
        assert_eq!(verdict(picks(20, 10, 0)), Outcome::Fail);
        assert_eq!(verdict(picks(10, 20, 0)), Outcome::Fail);
        assert_eq!(verdict(picks(20, 0, 40)), Outcome::Inconclusive);
        let mut stopped_early = picks(31, 0, 9);
        stopped_early.judged.pop();
        assert_eq!(verdict(stopped_early), Outcome::Inconclusive);
        assert_eq!(trial.report().picks, None, "the judge isn't done");
    }

    #[test]
    fn a_side_by_side_that_skipped_many_searches_is_inconclusive() {
        let mut trial = Trial::new(clear_win);
        trial.judgments = picks(29, 9, 0);
        let mut skipping = |reason, shape, count: u8| {
            trial.judgments.skipped.clear();
            for n in 0..count {
                trial.judgments.skipped.push(Skipped {
                    probe: result(n, shape, None, None).probe,
                    reason,
                    engine: None,
                });
            }
            let gates = trial.report().gates;
            let gate = gates.into_iter().find(|g| g.gate == Gate::SideBySide);
            gate.unwrap()
        };
        use SkipReason::{HiddenHit, SearchFailed, TargetChanged};
        for reason in [SearchFailed, HiddenHit] {
            // 2 of 40 are 5%.
            let few = skipping(reason, Shape::Rare2, 2);
            assert_eq!(few.verdict, Outcome::Pass, "{few:?}");
            let many = skipping(reason, Shape::Rare2, 3);
            assert_eq!(many.verdict, Outcome::Inconclusive);
            // In no gate, or neither engine's doing.
            let partial = skipping(reason, Shape::Partial, 200);
            assert_eq!(partial.verdict, Outcome::Pass, "{partial:?}");
        }
        let changed = skipping(TargetChanged, Shape::Rare2, 200);
        assert_eq!(changed.verdict, Outcome::Pass, "{changed:?}");
        let many = skipping(SearchFailed, Shape::Url, 200);
        assert_eq!(many.verdict, Outcome::Inconclusive);
        assert!(many.reasons[0].contains("of 238 searches, 200 failed and 0"));
    }

    #[test]
    fn a_small_baseline_is_inconclusive() {
        // Top-3 doesn't improve.
        let ranks = |_, n: u8| {
            if n < 90 {
                (Some(2), Some(1))
            } else {
                (None, None)
            }
        };
        let mut trial = Trial::new(ranks);
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        // One message puts it at the ceiling, where no better is enough.
        trial
            .baseline
            .results
            .retain(|r| r.probe.event_id.0[0] == 0 || r.probe.shape == Shape::Url);
        assert_eq!(trial.report().baseline.unwrap().top3, 1.0);
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Inconclusive);

        // One shape short of one message. The shapes that need no win may be
        // missing.
        let mut trial = Trial::new(clear_win);
        let mut short = |shape, messages| {
            let results = &mut trial.baseline.results;
            results.retain(|r| r.probe.shape != shape || r.probe.event_id.0[0] < messages);
            trial.verdict(Gate::ClearWin)
        };
        assert_eq!(short(Shape::Url, 0), Outcome::Pass);
        assert_eq!(short(Shape::Prefix3, 99), Outcome::Inconclusive);
    }

    #[test]
    fn a_failed_or_missing_canary_does_not_pass() {
        let mut trial = Trial::new(clear_win);
        let engine = Engine::OpenSearch;
        trial.invariants[0]
            .canary
            .insert(engine, Outcome::Inconclusive);
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);
        trial.invariants[0].canary.insert(engine, Outcome::Fail);
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Fail);
        trial.invariants[0].canary.remove(&engine);
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);
        trial.invariants.clear();
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);

        let mut trial = Trial::new(clear_win);
        trial.invariants[0].stopped = Some("the engine is down".into());
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);
    }

    #[test]
    fn a_rule_whose_live_searches_failed_is_inconclusive() {
        let trial = Trial::new(clear_win);
        let verdict = |engine, failed: u32, reason: &str| {
            let mut trial = trial.clone();
            let (invariant, source) = (Invariant::FilterSubset, Source::Live);
            let check = Check {
                invariant,
                source,
                engine,
                outcome: Outcome::Inconclusive,
                reason: Some(reason.into()),
                events: Vec::new(),
            };
            // Another rule's many checks don't make up for these.
            let others = CheckCounts {
                invariant: Invariant::ExactTextFirst,
                source,
                engine,
                pass: 1_000,
                fail: 0,
                inconclusive: 0,
            };
            trial.invariants[0].problems = vec![check; failed as usize];
            trial.invariants[0].counts = vec![
                CheckCounts {
                    invariant,
                    pass: 40 - failed,
                    inconclusive: failed,
                    ..others.clone()
                },
                others,
            ];
            trial.verdict(Gate::Invariants)
        };
        let failed = "the opensearch search failed: opensearch: timed out";
        assert_eq!(verdict(Engine::OpenSearch, 2, failed), Outcome::Pass);
        assert_eq!(
            verdict(Engine::OpenSearch, 3, failed),
            Outcome::Inconclusive
        );
        assert_eq!(verdict(Engine::Postgres, 3, failed), Outcome::Pass);
        let cut = "too many matches to see them all";
        assert_eq!(verdict(Engine::OpenSearch, 40, cut), Outcome::Pass);
    }

    #[test]
    fn missing_thresholds_and_too_little_evidence_are_inconclusive() {
        let mut trial = Trial::new(clear_win);
        trial.thresholds = Thresholds::default();
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Inconclusive);
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Inconclusive);

        let mut trial = Trial::new(clear_win);
        trial.probes.pop();
        assert_eq!(trial.verdict(Gate::Source), Outcome::Inconclusive);

        let mut trial = Trial::new(clear_win);
        trial.baseline.started_at = trial.probes[0].started_at;
        assert_eq!(trial.verdict(Gate::Source), Outcome::Inconclusive);

        let mut trial = Trial::new(clear_win);
        for report in &mut trial.probes {
            report.results.retain(|r| r.probe.event_id.0[0] != 0);
        }
        assert_eq!(trial.verdict(Gate::NoShapeWorse), Outcome::Inconclusive);

        // Early in the trial, a lead that isn't clear yet is no loss.
        let mut trial = Trial::new(|_, n| (Some(10), Some(if n % 2 == 0 { 1 } else { 60 })));
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Pass);
        for report in &mut trial.probes {
            report.results.retain(|r| r.probe.event_id.0[0] < 5);
        }
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Inconclusive);
        assert_eq!(trial.report().verdict, Outcome::Inconclusive);
    }

    #[test]
    fn a_failed_search_or_an_empty_report_is_no_source() {
        let spoiled = |spoil: fn(&mut Trial, FailedSearch), shape| {
            let mut trial = Trial::new(clear_win);
            let failed = FailedSearch {
                probe: result(1, shape, None, None).probe,
                engine: Engine::Postgres,
                kind: "timeout".into(),
            };
            spoil(&mut trial, failed);
            trial.verdict(Gate::Source)
        };
        let of_trial = |trial: &mut Trial, failed| trial.probes[2].failed.push(failed);
        let of_baseline = |trial: &mut Trial, failed| trial.baseline.failed.push(failed);
        assert_eq!(spoiled(of_trial, Shape::Url), Outcome::Inconclusive);
        assert_eq!(spoiled(of_trial, Shape::Prefix2), Outcome::Inconclusive);
        assert_eq!(spoiled(of_baseline, Shape::Url), Outcome::Inconclusive);
        // In no gate, so it is missing from none.
        assert_eq!(spoiled(of_trial, Shape::Partial1), Outcome::Pass);
        let empty = |trial: &mut Trial, _| trial.probes[2].results.clear();
        assert_eq!(spoiled(empty, Shape::Url), Outcome::Inconclusive);
    }

    #[test]
    fn evidence_from_outside_the_trial_does_not_count() {
        let mut trial = Trial::new(clear_win);
        trial.invariants[0].started_at -= DAY;
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);
        // An empty report doesn't start the trial earlier.
        let mut empty = probe_report(-1, clear_win);
        empty.results.clear();
        trial.baseline.started_at -= 5 * DAY;
        trial.probes.push(empty);
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);

        // On the first day, but before the baseline.
        let mut trial = Trial::new(clear_win);
        trial.baseline.started_at = trial.probes[0].started_at - 60;
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Pass);
        trial.invariants[0].started_at = trial.baseline.started_at - 60;
        assert_eq!(trial.verdict(Gate::Invariants), Outcome::Inconclusive);

        let side_by_side = |spoil: fn(&mut Judgments)| {
            let mut trial = Trial::new(clear_win);
            trial.judgments = picks(42, 18, 0);
            spoil(&mut trial.judgments);
            trial.verdict(Gate::SideBySide)
        };
        assert_eq!(side_by_side(|_| ()), Outcome::Pass);
        // A pilot, judged before the trial.
        let pilot = side_by_side(|judgments| judgments.report_started_at -= DAY);
        assert_eq!(pilot, Outcome::Inconclusive);
        let other = side_by_side(|judgments| judgments.judged[0].probe.event_id.0 = [255; 32]);
        assert_eq!(other, Outcome::Inconclusive);
        // Asked for, but every search of one shape was skipped.
        let no_links = side_by_side(|judgments| {
            judgments.judged.retain(|j| j.probe.shape != Shape::Url);
            judgments.comparisons = judgments.judged.len();
        });
        assert_eq!(no_links, Outcome::Inconclusive);
        let no_prefix = side_by_side(|judgments| {
            judgments.judged.retain(|j| j.probe.shape != Shape::Prefix3);
            judgments.comparisons = judgments.judged.len();
        });
        assert_eq!(no_prefix, Outcome::Inconclusive);
    }

    #[test]
    fn a_half_typed_search_that_failed_that_day_can_be_judged() {
        let mut trial = Trial::new(clear_win);
        let mut late = trial.judgments.judged[0].clone();
        late.probe = result(200, Shape::Partial1, None, None).probe;
        trial.probes[0].failed.push(FailedSearch {
            probe: late.probe.clone(),
            engine: Engine::Postgres,
            kind: "timeout".into(),
        });
        trial.judgments.judged.push(late);
        assert_eq!(trial.report().verdict, Outcome::Pass);
    }

    #[test]
    fn scores_on_a_limit_are_on_its_right_side() {
        // 95 of 100 on each of three shapes, whose mean is just below 0.95 in
        // floating point.
        const THREE: &[Shape] = &[Shape::Rare2, Shape::Rare3, Shape::Url];
        let found = |n: u8, of: u8, rank| (n < of).then_some(rank);
        let mut trial = Trial::new(|_, n| (found(n, 95, 10), found(n, 95, 1)));
        trial.clear_win_shapes = THREE;
        assert_eq!(trial.report().verdict, Outcome::Pass);
        // One shape gains 15 points, so the three gain 5 on average.
        let mut trial = Trial::new(|shape, n| match shape {
            Shape::Url => (found(n, 40, 1), found(n, 55, 1)),
            _ => (found(n, 40, 1), found(n, 40, 1)),
        });
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
        trial.clear_win_shapes = THREE;
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Pass);
        trial.thresholds.margin_top3 = Some(0.051);
        assert_eq!(trial.verdict(Gate::ClearWin), Outcome::Fail);
    }

    #[test]
    fn a_message_in_every_report_counts_once() {
        let mut trial = Trial::new(|_, n| (Some(10), Some(if n < 60 { 1 } else { 20 })));
        let every_day = trial.report().clear_win;
        assert_eq!(every_day.messages, 100);
        trial.probes.truncate(1);
        let one_day = trial.report().clear_win;
        assert_eq!(every_day.messages, one_day.messages);
        let width = |scores: MergedScores| {
            let mrr = scores.paired.unwrap().mrr;
            mrr.high - mrr.low
        };
        assert!((width(every_day) - width(one_day)).abs() < 1e-9);
    }

    #[test]
    fn evidence_that_does_not_belong_together_is_refused() {
        let sound = Trial::new(clear_win);
        let refused_with = |shapes: &[Shape], spoil: fn(&mut Trial)| {
            let mut trial = sound.clone();
            spoil(&mut trial);
            GateReport::new(&GateInput {
                baseline: Some(&trial.baseline),
                probes: &trial.probes,
                invariants: &trial.invariants,
                judgments: Some(&trial.judgments),
                thresholds: trial.thresholds,
                clear_win_shapes: shapes,
                live_failures_explained: false,
            })
            .is_err()
        };
        let refused = |spoil| refused_with(&CLEAR_WIN_SHAPES, spoil);
        assert!(!refused(|_| ()));
        assert!(refused(|trial| trial.judgments.community = Uuid::max()));
        assert!(refused(
            |trial| trial.probes[3].engines = vec![Engine::Postgres]
        ));
        assert!(refused(|trial| trial.thresholds.tolerance = Some(-0.1)));
        assert!(refused(|trial| trial.thresholds.margin_mrr = Some(5.0)));
        assert!(refused(
            |trial| trial.baseline.engines = BOTH_ENGINES.to_vec()
        ));
        // Two runs of one day would weigh that day twice.
        assert!(refused(|trial| trial.probes.push(trial.probes[0].clone())));
        // Reports of two indexes, or of one before and after a new mapping.
        fn other(index: &mut Option<SearchedIndex>) {
            index.as_mut().unwrap().name.push('2');
        }
        fn remapped(index: &mut Option<SearchedIndex>) {
            index.as_mut().unwrap().mapping_version = Some(100);
        }
        assert!(refused(|trial| other(&mut trial.probes[6].index)));
        assert!(refused(|trial| remapped(&mut trial.probes[6].index)));
        assert!(refused(|trial| trial.probes[6].index = None));
        assert!(refused(|trial| other(&mut trial.invariants[0].index)));
        assert!(refused(|trial| remapped(&mut trial.judgments.index)));
        assert!(!refused(|trial| {
            trial.invariants[0].engines = vec![Engine::Postgres];
            trial.invariants[0].index = None;
        }));
        assert!(refused_with(&[Shape::Url], |_| ()));
        assert!(!refused_with(&[Shape::Url, Shape::Rare2], |_| ()));
        assert!(refused_with(&[Shape::Stem], |_| ()));
        assert!(refused_with(
            &[Shape::Url, Shape::Url, Shape::Rare2],
            |_| ()
        ));
    }
}
