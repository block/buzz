//! Message-to-search visibility: how long after Postgres stored a message a
//! search can return it, refresh included.
//!
//! [`crate::outbox_metrics`]'s index lag stops when the bulk write is
//! acknowledged, but a written document is found by a search only after the
//! index refreshes, which on a managed or serverless engine can take seconds
//! more. So the indexer lease holder samples: when a batch it completed
//! wrote a new message to the active generation, and no probe is running, it
//! starts one task that searches for that message (a non-real-time `_search`
//! filtering on its id) until a search returns it, then records the
//! message's age in [`VISIBILITY_HISTOGRAM`].
//!
//! The age starts when the transaction that stored the message started, on
//! the Postgres clock (see [`buzz_db::search_outbox::NewMessage`]), so a
//! message stored while indexing was paused reports the pause. Only a
//! message's first write is sampled: never backfill, consistency repairs,
//! retries, edits or deletions, which would report ages that are not
//! message-to-search time.
//!
//! The probe runs off the drain: the batch has committed before it starts,
//! it holds no Postgres connection, and its outcome never fails a pass. At
//! most one runs at a time; a sample offered meanwhile is dropped, not
//! queued, so the cost is at most one search request in flight. It polls
//! at [`FIRST_POLL`], doubling to [`MAX_POLL`], gives up after the probe
//! deadline ([`PROBE_DEADLINE`] by default), and stops with the lease: the
//! slot belongs to the lease, and dropping it aborts the probe.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use buzz_db::search_outbox::NewMessage;
use tracing::{debug, warn};

use crate::opensearch::SearchIndex;

/// Histogram of the seconds from a sampled message's storage in Postgres
/// until a search of the active index returned it, refresh included. A probe
/// that gives up records the message's age then too, so a p95 alert sees
/// visibility that is broken, not only slow. No labels.
pub const VISIBILITY_HISTOGRAM: &str = "buzz_search_visibility_seconds";

/// Counter of finished visibility probes by `outcome`: `visible` (a search
/// returned the message) or `timed_out` (none did within the probe deadline;
/// its age is still recorded in [`VISIBILITY_HISTOGRAM`]). A probe stopped by
/// a lost lease is not counted.
pub const VISIBILITY_PROBES_COUNTER: &str = "buzz_search_visibility_probes_total";

/// How long a probe searches before it gives up: above the two minutes
/// operators alert on, so a probe that gives up is always over the target.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// The first wait between searches; it doubles up to [`MAX_POLL`].
const FIRST_POLL: Duration = Duration::from_millis(250);

/// The longest wait between searches.
const MAX_POLL: Duration = Duration::from_secs(2);

/// Bound on one search.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How a probe ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Visible,
    TimedOut,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Visible => "visible",
            Outcome::TimedOut => "timed_out",
        }
    }
}

/// The lease holder's one visibility probe. Owned by the lease: dropping the
/// last handle to it, as the indexer does once it finds the lease lost or
/// stops, aborts a probe still running.
pub(super) struct ProbeSlot {
    running: Mutex<Option<tokio::task::AbortHandle>>,
    deadline: Duration,
}

impl ProbeSlot {
    /// A slot whose probes give up after `deadline`.
    pub(super) fn new(deadline: Duration) -> Self {
        Self {
            running: Mutex::new(None),
            deadline,
        }
    }

    /// Start a probe for `message`, which `index` holds for `community`,
    /// unless one is running: then drop it.
    pub(super) fn offer(&self, index: SearchIndex, community: CommunityId, message: NewMessage) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if running.as_ref().is_some_and(|probe| !probe.is_finished()) {
            return;
        }
        let probe = tokio::spawn(probe(index, community, message, self.deadline));
        *running = Some(probe.abort_handle());
    }
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        if let Some(probe) = self
            .running
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            probe.abort();
        }
    }
}

/// Search for `message` until a search returns it or `deadline` passes,
/// then count the outcome and record the message's age.
async fn probe(
    index: SearchIndex,
    community: CommunityId,
    message: NewMessage,
    deadline: Duration,
) {
    let started = Instant::now();
    let mut wait = FIRST_POLL;
    let mut last_error = None;
    let outcome = loop {
        match index
            .searchable(community, &message.event_id, SEARCH_TIMEOUT)
            .await
        {
            Ok(true) => break Outcome::Visible,
            Ok(false) => {}
            Err(error) => {
                debug!(error = %error.kind(), "search visibility probe failed; retrying");
                last_error = Some(error.kind());
            }
        }
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break Outcome::TimedOut;
        }
        tokio::time::sleep(wait.min(remaining)).await;
        wait = wait.saturating_mul(2).min(MAX_POLL);
    };
    let age = message.age();
    metrics::counter!(VISIBILITY_PROBES_COUNTER, "outcome" => outcome.label()).increment(1);
    metrics::histogram!(VISIBILITY_HISTOGRAM).record(age.as_secs_f64());
    match outcome {
        Outcome::Visible => debug!(
            age_ms = age.as_millis() as u64,
            "a sampled message became searchable"
        ),
        Outcome::TimedOut => warn!(
            %community,
            event_id = %hex::encode(message.event_id),
            index = %index.index_name(),
            age_ms = age.as_millis() as u64,
            last_error,
            "a sampled message did not become searchable before the probe gave up"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The labels are the counter's contract with dashboards and alerts.
    #[test]
    fn probe_outcomes_have_fixed_labels() {
        assert_eq!(Outcome::Visible.label(), "visible");
        assert_eq!(Outcome::TimedOut.label(), "timed_out");
    }
}
