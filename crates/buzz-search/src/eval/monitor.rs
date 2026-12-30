//! The search monitor: probes and invariants on a schedule, as metrics.
//!
//! It shows the trend between reports, and nothing is decided from it. Every
//! metric is a counter or a histogram, never a gauge, so a ratio of rates
//! summed over all relays stays right when the lease moves to another one.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::storage_accounting::StorageUsageCommunity;
use buzz_db::{Db, DbError, Scope};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{info, warn};

use super::report::{self, Measured, ProbeResult};
use super::score::Measure;
use super::{
    Author, Engine, EvalError, Evaluator, Invariant, InvariantOptions, InvariantReport, Outcome,
    ProbeOptions, ProbeSource, Shape, Source, BOTH_ENGINES,
};
use crate::indexer::LeaseTask;
use crate::SearchService;

/// How long the monitor waits between runs, unless the operator changes it.
pub const MONITOR_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How often a waiting monitor reads the interval again, so a change applies
/// without a restart.
const INTERVAL_CHECK: Duration = Duration::from_secs(60);

/// How long one community's run may take.
const DEADLINE: Duration = Duration::from_secs(10 * 60);

/// The wait after writing a run's metrics at zero and before counting. It is
/// long enough for a scrape to see the zeros.
const SCRAPE_WAIT: Duration = Duration::from_secs(60);

const RESULTS_COUNTER: &str = "buzz_search_probe_results_total";
/// Reciprocal rank of each probe's message, per engine and query shape: its
/// sum over its count is the mean reciprocal rank. The relay sets its buckets.
pub const RECIPROCAL_RANK_HISTOGRAM: &str = "buzz_search_probe_reciprocal_rank";
const TOP10_COUNTER: &str = "buzz_search_probe_top10_hits_total";
const INVARIANTS_COUNTER: &str = "buzz_search_invariant_checks_total";
const FAILED_COUNTER: &str = "buzz_search_probe_failed_searches_total";
const RUNS_COUNTER: &str = "buzz_search_probe_runs_total";
/// How long each run took, skipped ones apart. The relay sets its buckets.
pub const RUN_SECONDS_HISTOGRAM: &str = "buzz_search_probe_run_seconds";

/// What an operator controls while the relay runs. Both are read again before
/// each use.
#[derive(Clone)]
pub struct MonitorSettings {
    /// Whether to run on a community.
    pub enabled: Arc<dyn Fn(CommunityId) -> bool + Send + Sync>,
    /// The wait between runs. Must not be zero.
    pub interval: Arc<dyn Fn() -> Duration + Send + Sync>,
}

/// Runs probes and invariants on each enabled community, one after another,
/// again and again.
///
/// Run it on the lease holder only, with
/// [`Indexer::with_lease_task`](crate::indexer::Indexer::with_lease_task):
/// two monitors would count everything twice.
#[derive(Clone)]
pub struct Monitor {
    service: SearchService,
    db: Db,
    relay: [u8; 32],
    settings: MonitorSettings,
    scrape_wait: Duration,
    deadline: Duration,
}

/// Where a target ranked, as the `rank` label says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RankBand {
    First,
    TopThree,
    Found,
    Missed,
}

impl RankBand {
    const ALL: [Self; 4] = [Self::First, Self::TopThree, Self::Found, Self::Missed];

    fn of(rank: Option<u32>) -> Self {
        match rank {
            Some(1) => Self::First,
            Some(2..=3) => Self::TopThree,
            Some(_) => Self::Found,
            None => Self::Missed,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::First => "1",
            Self::TopThree => "2_3",
            Self::Found => "4_60",
            Self::Missed => "missed",
        }
    }
}

/// How one community's run ended. A run stopped with the lease counts as
/// none of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunOutcome {
    Ok,
    Failed,
    TimedOut,
    /// The community has no listed public channel, so no message to search
    /// for.
    Skipped,
}

impl RunOutcome {
    const ALL: [Self; 4] = [Self::Ok, Self::Failed, Self::TimedOut, Self::Skipped];

    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Skipped => "skipped",
        }
    }
}

impl Monitor {
    /// A monitor of `service`'s two engines. `relay` is the relay's own
    /// public key, whose messages count as an agent's.
    pub fn new(service: SearchService, db: Db, relay: [u8; 32], settings: MonitorSettings) -> Self {
        Self {
            service,
            db,
            relay,
            settings,
            scrape_wait: SCRAPE_WAIT,
            deadline: DEADLINE,
        }
    }

    /// Start counting `wait` after writing the zeros, instead of a minute.
    /// For tests.
    pub fn with_scrape_wait(mut self, wait: Duration) -> Self {
        self.scrape_wait = wait;
        self
    }

    /// Give up on a community after `deadline`, instead of ten minutes. For
    /// tests.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// The task to give the indexer, which starts it with the lease.
    pub fn lease_task(self) -> LeaseTask {
        Arc::new(move || Box::pin(self.clone().run()))
    }

    /// Run on the schedule, forever.
    async fn run(self) {
        // Anywhere in the first interval, so the average rate stays the same
        // however often the lease moves, and a deploy starts no run at once.
        let mut share = rand::random::<f64>();
        loop {
            wait(&*self.settings.interval, share).await;
            // A task of its own, so a panic ends this round and not the
            // monitor. Dropping the set stops it.
            let mut round = JoinSet::new();
            let monitor = self.clone();
            round.spawn(async move { monitor.round().await });
            match round.join_next().await {
                Some(Ok(Err(error))) => {
                    warn!(target: "buzz_search::eval", %error, "search monitor could not list communities");
                }
                Some(Err(error)) => {
                    warn!(target: "buzz_search::eval", %error, "search monitor round ended early");
                }
                Some(Ok(Ok(()))) | None => {}
            }
            share = 0.9 + 0.2 * rand::random::<f64>();
        }
    }

    /// Run once on each enabled community, in turn.
    async fn round(&self) -> Result<(), DbError> {
        let mut communities = self.db.storage_usage_communities(Scope::Fleet).await?;
        communities.retain(|community| community.active && self.is_enabled(community));
        if communities.is_empty() {
            return Ok(());
        }
        // `increase()` can't see a series' first sample, so without these a
        // relay's first `missed` would not count.
        for community in &communities {
            publish_zeros(&community.host);
        }
        tokio::time::sleep(self.scrape_wait).await;
        for community in &communities {
            // An earlier community can take minutes.
            if self.is_enabled(community) {
                self.check(community).await;
            }
        }
        Ok(())
    }

    fn is_enabled(&self, community: &StorageUsageCommunity) -> bool {
        (self.settings.enabled)(CommunityId::from_uuid(community.id))
    }

    /// Run on `community` and count how it ended.
    async fn check(&self, community: &StorageUsageCommunity) {
        let host = community.host.as_str();
        let started = Instant::now();
        // Out here, so a run that doesn't finish still counts the probes it
        // made. Its failures alone would look like every search failing.
        let mut measured = Measured::default();
        let run = self.measure(community, &mut measured);
        let outcome = match tokio::time::timeout(self.deadline, run).await {
            Ok(Ok(())) => RunOutcome::Ok,
            Ok(Err(EvalError::NoListedChannel)) => RunOutcome::Skipped,
            Ok(Err(error)) => {
                warn!(target: "buzz_search::eval", community = host, %error, "search monitor run failed");
                RunOutcome::Failed
            }
            Err(_) => {
                warn!(target: "buzz_search::eval", community = host, "search monitor run timed out");
                RunOutcome::TimedOut
            }
        };
        if outcome != RunOutcome::Skipped {
            record_probes(host, &measured);
            run_seconds(host).record(started.elapsed().as_secs_f64());
        }
        count_run(host, outcome, 1);
    }

    /// Search on one engine at a time, so the monitor never has more than one
    /// search in flight. Each search has the serving timeout, takes no shadow
    /// slot and records no serving metric.
    async fn measure(
        &self,
        community: &StorageUsageCommunity,
        measured: &mut Measured,
    ) -> Result<(), EvalError> {
        let evaluator = Evaluator {
            service: &self.service,
            db: &self.db,
            community: CommunityId::from_uuid(community.id),
            relay: self.relay,
        };
        let (seed, now) = (rand::random(), chrono::Utc::now().timestamp());
        let options = ProbeOptions::new(seed, now);
        evaluator
            .measure(&BOTH_ENGINES, ProbeSource::Sample, &options, measured)
            .await?;
        let invariants = evaluator
            .invariants(&BOTH_ENGINES, &InvariantOptions::new(seed, now))
            .await?;
        record_invariants(&community.host, &invariants);
        match invariants.stopped {
            Some(stopped) => Err(EvalError::Invalid(stopped)),
            None => Ok(()),
        }
    }
}

/// Wait for `share` of `interval`, as it is set by then.
async fn wait(interval: &(dyn Fn() -> Duration + Send + Sync), share: f64) {
    let started = Instant::now();
    loop {
        let left = interval().mul_f64(share).saturating_sub(started.elapsed());
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(left.min(INTERVAL_CHECK)).await;
    }
}

/// Write every series a run can count, without counting.
fn publish_zeros(host: &str) {
    for engine in BOTH_ENGINES {
        for shape in Shape::ALL {
            for rank in RankBand::ALL {
                count_result(host, engine, shape, rank, 0);
            }
            // Registering it is enough for it to be exported.
            let _ = reciprocal_rank(host, engine, shape);
            count_failed(host, engine, shape, 0);
        }
        for author in [Author::Person, Author::Agent] {
            count_top10(host, engine, author, 0);
        }
        let canary = Invariant::ALL.map(|invariant| (Source::Canary, invariant));
        let live = Invariant::LIVE.map(|invariant| (Source::Live, invariant));
        for (source, invariant) in canary.into_iter().chain(live) {
            for outcome in Outcome::ALL {
                count_checks(host, engine, source, invariant, outcome, 0);
            }
        }
    }
    for outcome in RunOutcome::ALL {
        count_run(host, outcome, 0);
    }
    let _ = run_seconds(host);
}

fn record_probes(host: &str, measured: &Measured) {
    for result in &measured.results {
        for (&engine, rank) in &result.ranks {
            let shape = result.probe.shape;
            count_result(host, engine, shape, RankBand::of(rank.rank), 1);
            reciprocal_rank(host, engine, shape).record(Measure::ReciprocalRank.of(rank.rank));
            let agents = rank.top10.agents;
            count_top10(host, engine, Author::Agent, agents);
            count_top10(host, engine, Author::Person, rank.top10.hits - agents);
        }
    }
    for failed in &measured.failed {
        count_failed(host, failed.engine, failed.probe.shape, 1);
    }
    let results: Vec<&ProbeResult> = measured.results.iter().collect();
    for shape in Shape::ALL {
        log_shape(host, shape, &results);
    }
    let dropped = measured.dropped;
    info!(
        target: "buzz_search::eval",
        community = host,
        probes = measured.results.len(),
        corpus = measured.corpus,
        dropped = dropped.unreadable + dropped.edited + dropped.unfit,
        failed_searches = measured.failed.len(),
        "search monitor probes"
    );
}

/// One line per shape. One per probe would pass the length limit of many log
/// pipelines, and `buzz-admin search-eval probe` has them.
fn log_shape(host: &str, shape: Shape, results: &[&ProbeResult]) {
    let of_shape = results
        .iter()
        .filter(|result| result.probe.shape == shape)
        .count();
    let scores = report::scores(results, &[shape], &BOTH_ENGINES);
    let (postgres, opensearch) = (
        scores.get(&Engine::Postgres),
        scores.get(&Engine::OpenSearch),
    );
    info!(
        target: "buzz_search::eval",
        community = host,
        shape = shape.label(),
        probes = of_shape,
        postgres_mrr = postgres.map(|scores| scores.mrr),
        postgres_top3 = postgres.map(|scores| scores.top3),
        postgres_recall60 = postgres.map(|scores| scores.recall60),
        opensearch_mrr = opensearch.map(|scores| scores.mrr),
        opensearch_top3 = opensearch.map(|scores| scores.top3),
        opensearch_recall60 = opensearch.map(|scores| scores.recall60),
        "search monitor scores"
    );
}

fn record_invariants(host: &str, report: &InvariantReport) {
    for counts in &report.counts {
        for (outcome, checks) in [
            (Outcome::Pass, counts.pass),
            (Outcome::Fail, counts.fail),
            (Outcome::Inconclusive, counts.inconclusive),
        ] {
            count_checks(
                host,
                counts.engine,
                counts.source,
                counts.invariant,
                outcome,
                checks,
            );
        }
    }
    let canary = |engine| report.canary.get(&engine).map(|outcome| outcome.label());
    info!(
        target: "buzz_search::eval",
        community = host,
        postgres_canary = canary(Engine::Postgres),
        opensearch_canary = canary(Engine::OpenSearch),
        problems = report.problems.len(),
        "search monitor invariants"
    );
}

fn count_result(host: &str, engine: Engine, shape: Shape, rank: RankBand, count: u64) {
    metrics::counter!(
        RESULTS_COUNTER,
        "community" => host.to_owned(),
        "backend" => engine.label(),
        "shape" => shape.label(),
        "rank" => rank.label(),
    )
    .increment(count);
}

fn reciprocal_rank(host: &str, engine: Engine, shape: Shape) -> metrics::Histogram {
    metrics::histogram!(
        RECIPROCAL_RANK_HISTOGRAM,
        "community" => host.to_owned(),
        "backend" => engine.label(),
        "shape" => shape.label(),
    )
}

fn count_top10(host: &str, engine: Engine, author: Author, hits: u32) {
    let author_kind = match author {
        Author::Person => "person",
        Author::Agent => "agent",
    };
    metrics::counter!(
        TOP10_COUNTER,
        "community" => host.to_owned(),
        "backend" => engine.label(),
        "author_kind" => author_kind,
    )
    .increment(hits.into());
}

fn count_checks(
    host: &str,
    engine: Engine,
    source: Source,
    invariant: Invariant,
    outcome: Outcome,
    checks: u32,
) {
    metrics::counter!(
        INVARIANTS_COUNTER,
        "community" => host.to_owned(),
        "backend" => engine.label(),
        "source" => source.label(),
        "invariant" => invariant.label(),
        "outcome" => outcome.label(),
    )
    .increment(checks.into());
}

/// Count failed searches: a probe's search that failed, and again when it was
/// retried.
fn count_failed(host: &str, engine: Engine, shape: Shape, searches: u64) {
    metrics::counter!(
        FAILED_COUNTER,
        "community" => host.to_owned(),
        "backend" => engine.label(),
        "shape" => shape.label(),
    )
    .increment(searches);
}

fn run_seconds(host: &str) -> metrics::Histogram {
    metrics::histogram!(RUN_SECONDS_HISTOGRAM, "community" => host.to_owned())
}

fn count_run(host: &str, outcome: RunOutcome, count: u64) {
    metrics::counter!(
        RUNS_COUNTER,
        "community" => host.to_owned(),
        "outcome" => outcome.label(),
    )
    .increment(count);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    #[test]
    fn each_rank_falls_in_the_band_its_label_names() {
        let band = |rank| RankBand::of(rank).label();
        assert_eq!(
            [Some(1), Some(2), Some(3), Some(4), Some(60), None].map(band),
            ["1", "2_3", "2_3", "4_60", "4_60", "missed"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_follows_the_interval_as_it_changes() {
        let seconds = AtomicU64::new(6 * 3_600);
        let interval = || Duration::from_secs(seconds.load(Ordering::Relaxed));
        let started = Instant::now();
        wait(&interval, 0.5).await;
        assert_eq!(started.elapsed(), Duration::from_secs(3 * 3_600));

        let started = Instant::now();
        let shorten = async {
            tokio::time::sleep(Duration::from_secs(90)).await;
            seconds.store(100, Ordering::Relaxed);
        };
        tokio::join!(wait(&interval, 1.0), shorten);
        assert_eq!(started.elapsed(), Duration::from_secs(120));
    }
}
