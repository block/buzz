//! The consistency check: once an hour the indexer lease holder compares a
//! sample of messages in Postgres with the active generation's index, and
//! queues a repair for each document that is missing or left behind.
//!
//! Lag and outbox metrics stay healthy when the index drifts from Postgres:
//! a deleted message's document brought back by a write that landed late, or
//! a new message or a deletion that a bulk batch carried only to an index
//! being replaced. Nothing else notices, because a missing document is
//! simply never found.
//!
//! Each run picks up to [`CHECK_COMMUNITIES`] communities from a random
//! place and, for each, samples events at random and among its recent
//! deletions (see [`buzz_db::search_consistency`], which also says what
//! Postgres cannot show). Whether the index should hold an event is the
//! indexer's own read of it. One `_mget` per community looks the sample up
//! in the active generation's index. Each disagreement is read again from
//! Postgres, and only one that still holds is counted, logged and given a
//! `search_outbox` row for the active generation, which the next drain
//! applies like any other change.
//! A run that cannot queue that row fails.
//!
//! The lookup relies on OpenSearch's realtime get by id, and has been
//! exercised against self-hosted OpenSearch only.
//!
//! A run is skipped while indexing is paused or after a pass that failed,
//! never overlaps a drain (both run on the lease holder's loop), stops when
//! the lease is lost or the active generation changes, and ends after
//! [`CHECK_DEADLINE`].

use std::time::Duration;

use buzz_db::search_consistency::{
    Repair, Sample, SampleLimits, SamplePoint, SampleSkip, SampledEvent,
};
use tracing::{info, warn};

use super::{Indexer, IndexerError, LeaseGuard};

/// How often the lease holder checks the index, before jitter. The first
/// check follows a jittered interval after the lease is taken.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Communities sampled per run.
const CHECK_COMMUNITIES: i64 = 50;

/// What each sampled community contributes: at most
/// `CHECK_COMMUNITIES * (events + deleted)` documents per run.
const CHECK_LIMITS: SampleLimits = SampleLimits {
    events: 10,
    deleted: 10,
    scan_factor: 4,
    // Far above normal index lag (seconds) and the refresh interval (30
    // seconds), so a change still being indexed is never counted.
    grace: Duration::from_secs(15 * 60),
    deleted_window: Duration::from_secs(7 * 24 * 60 * 60),
    outbox_cap: 2_000,
};

/// Longest a run may take. Drains wait for it, so it stays short.
const CHECK_DEADLINE: Duration = Duration::from_secs(20);

/// Bound on one community's `_mget`.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Counter of check runs by `outcome`: `completed`, `skipped` (indexing
/// paused, the pass before it failed, the lease was lost or the active
/// generation changed) or `failed` (an error, the deadline, or a repair
/// that could not be queued). Alert when no run completes for a few
/// intervals: zero mismatches means nothing then.
pub const CONSISTENCY_RUNS_COUNTER: &str = "buzz_search_consistency_runs_total";

/// Counter of documents the check compared with Postgres.
pub const CONSISTENCY_CHECKED_COUNTER: &str = "buzz_search_consistency_checked_documents_total";

/// Counter of confirmed mismatches by `direction`: `missing` (the index
/// lacks a message it should hold) or `left_behind` (it holds one it should
/// not). No community label.
pub const CONSISTENCY_MISMATCHES_COUNTER: &str = "buzz_search_consistency_mismatches_total";

/// Counter of confirmed mismatches whose repair row could not be queued.
/// Their run ends as `failed`, and each is logged with its event, since
/// later runs sample other events and may not find it again.
pub const CONSISTENCY_REPAIR_FAILURES_COUNTER: &str =
    "buzz_search_consistency_repair_failures_total";

/// The wait before the next check: `interval` scaled by a random factor
/// between three quarters and five quarters, so relays that took the lease
/// at the same time do not check in step.
pub(super) fn check_delay(interval: Duration) -> Duration {
    interval.mul_f64(0.75 + rand::random::<f64>() / 2.0)
}

/// The `direction` label of a mismatch, which is a document held exactly
/// when it is not `indexable`: `missing` if the index lacks a message it
/// should hold, `left_behind` if it holds one it should not.
fn direction(indexable: bool) -> &'static str {
    if indexable {
        "missing"
    } else {
        "left_behind"
    }
}

/// How a run ended.
enum Outcome {
    Completed,
    Skipped(&'static str),
    Failed(IndexerError),
}

/// What a completed run looked at.
#[derive(Default)]
struct Report {
    communities: u64,
    skipped_communities: u64,
    checked: u64,
    mismatches: u64,
}

impl Indexer {
    /// Run one check on the lease holder, unless `skip` says why not, and
    /// count its outcome.
    pub(super) async fn check_consistency(&self, lease: &LeaseGuard, skip: Option<&'static str>) {
        let mut report = Report::default();
        let outcome = match skip {
            Some(reason) => Outcome::Skipped(reason),
            None => match tokio::time::timeout(
                CHECK_DEADLINE,
                self.check_communities(lease, &mut report),
            )
            .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(error)) => Outcome::Failed(error),
                Err(_) => Outcome::Failed(IndexerError::Index(crate::SearchError::Timeout(
                    "the consistency check ran out of time",
                ))),
            },
        };
        let label = match &outcome {
            Outcome::Completed => "completed",
            Outcome::Skipped(_) => "skipped",
            Outcome::Failed(_) => "failed",
        };
        metrics::counter!(CONSISTENCY_RUNS_COUNTER, "outcome" => label).increment(1);
        match outcome {
            Outcome::Completed => info!(
                communities = report.communities,
                skipped_communities = report.skipped_communities,
                checked = report.checked,
                mismatches = report.mismatches,
                "search index consistency check completed"
            ),
            Outcome::Skipped(reason) => {
                info!(reason, "search index consistency check skipped")
            }
            Outcome::Failed(error) => warn!(
                %error,
                checked = report.checked,
                mismatches = report.mismatches,
                "search index consistency check failed"
            ),
        }
    }

    async fn check_communities(
        &self,
        lease: &LeaseGuard,
        report: &mut Report,
    ) -> Result<Outcome, IndexerError> {
        let Some(active) = self.generations.active().await? else {
            return Ok(Outcome::Skipped("no active generation"));
        };
        let generation = active.generation;
        let index = self.checked(active)?.index;
        let communities = self
            .outbox
            .consistency_communities(uuid::Uuid::new_v4(), CHECK_COMMUNITIES)
            .await?;
        for community in communities {
            if !lease.is_live().await {
                return Ok(Outcome::Skipped("lease lost"));
            }
            let point = SamplePoint {
                event_id: rand::random(),
                deleted_at: rand::random(),
            };
            let events = match self
                .outbox
                .consistency_sample(community, generation, &CHECK_LIMITS, point)
                .await?
            {
                Sample::Events(events) => events,
                Sample::Skipped(SampleSkip::Fenced) => continue,
                Sample::Skipped(SampleSkip::BackfillIncomplete | SampleSkip::QueueBusy) => {
                    report.skipped_communities += 1;
                    continue;
                }
            };
            report.communities += 1;
            if events.is_empty() {
                continue;
            }
            let ids: Vec<[u8; 32]> = events.iter().map(|event| event.event_id).collect();
            let held = index.holds(community, &ids, LOOKUP_TIMEOUT).await?;
            report.checked += events.len() as u64;
            metrics::counter!(CONSISTENCY_CHECKED_COUNTER).increment(events.len() as u64);
            let candidates: Vec<SampledEvent> = events
                .iter()
                .zip(held)
                .filter(|(event, held)| event.indexable != *held)
                .map(|(event, _)| *event)
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let (mismatches, queued) = match self
                .outbox
                .consistency_repair(community, generation, &candidates, CHECK_LIMITS.outbox_cap)
                .await?
            {
                Repair::GenerationChanged => {
                    return Ok(Outcome::Skipped("the active generation changed"))
                }
                Repair::Fenced => continue,
                Repair::Confirmed { mismatches, queued } => (mismatches, queued),
            };
            report.mismatches += mismatches.len() as u64;
            for event in &mismatches {
                let direction = direction(event.indexable);
                metrics::counter!(CONSISTENCY_MISMATCHES_COUNTER, "direction" => direction)
                    .increment(1);
                let event_id = hex::encode(event.event_id);
                match &queued {
                    Ok(()) => warn!(
                        %community,
                        event_id,
                        generation,
                        direction,
                        "search index disagrees with Postgres; queued its repair"
                    ),
                    Err(_) => warn!(
                        %community,
                        event_id,
                        generation,
                        direction,
                        "search index disagrees with Postgres; its repair was not queued"
                    ),
                }
            }
            // The repair row is the only record of a mismatch, so a run that
            // could not write it fails: later runs sample other events.
            if let Err(error) = queued {
                metrics::counter!(CONSISTENCY_REPAIR_FAILURES_COUNTER)
                    .increment(mismatches.len() as u64);
                return Err(error.into());
            }
        }
        Ok(Outcome::Completed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The labels are the metric's contract with dashboards and alerts.
    #[test]
    fn a_mismatch_direction_names_what_the_index_got_wrong() {
        assert_eq!(direction(true), "missing");
        assert_eq!(direction(false), "left_behind");
    }
}
