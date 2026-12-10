//! Message-to-search visibility: how long after Postgres stored a message a
//! search can return it, refresh included.
//!
//! [`crate::outbox_metrics`]'s index lag stops when the bulk write is
//! acknowledged, but a written document is found by a search only after the
//! index refreshes, which on a managed or serverless engine can take seconds
//! more. So the indexer lease holder samples: when a batch it completed
//! wrote a new message to the active generation, no probe is running and
//! the last one started long enough ago, it starts one task that searches
//! for that message (a non-real-time `_search` filtering on its id) until a
//! search returns it, then records the message's age in
//! [`VISIBILITY_HISTOGRAM`].
//!
//! The age starts when the relay began storing the message, on the Postgres
//! clock (see [`buzz_db::search_outbox::NewMessage`]), so a message stored
//! while indexing was paused reports the pause. Only a message's first write
//! is sampled: never backfill, consistency repairs, edits or deletions, which
//! would report ages that are not message-to-search time. A first write
//! retried after a failed bulk write is still sampled, and its age covers
//! the retry.
//!
//! The probe runs off the drain: the batch has committed before it starts,
//! it holds no Postgres connection, and its outcome never fails a pass. At
//! most one runs at a time, and probes start at least the probe spacing
//! ([`PROBE_SPACING`] by default) plus a random extra of up to as much again
//! apart. A sample offered while a probe runs or inside that spacing is
//! dropped, not queued, so the cost is at most one search request in flight,
//! and samples arrive at a steadier rate rather than as fast as messages
//! become searchable. It polls at [`FIRST_POLL`], doubling to
//! [`MAX_POLL`], gives up after the probe deadline ([`PROBE_DEADLINE`] by
//! default), ends unrecorded if the index is gone, and stops with the lease:
//! the slot belongs to the lease, and dropping it aborts the probe.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use buzz_db::search_outbox::NewMessage;
use tracing::{debug, warn};

use crate::opensearch::SearchIndex;

/// Histogram of the seconds from when the relay began storing a sampled
/// message until a search of the active index returned it, refresh
/// included. A probe that gives up records the message's age then too, so a
/// p95 alert sees visibility that is broken, not only slow. No labels.
pub const VISIBILITY_HISTOGRAM: &str = "buzz_search_visibility_seconds";

/// Counter of finished visibility probes by `outcome`: `visible` (a search
/// returned the message) or `timed_out` (none did within the probe deadline;
/// its age is still recorded in [`VISIBILITY_HISTOGRAM`]). A probe stopped by
/// a lost lease or a missing index is not counted.
pub const VISIBILITY_PROBES_COUNTER: &str = "buzz_search_visibility_probes_total";

/// How long a probe searches before it gives up: above the two minutes
/// operators alert on, so a probe that gives up is always over the target.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// The least time between the starts of two probes, before jitter: each gap
/// adds a random extra of up to the same again, so consecutive probes start
/// at least 15 to 30 seconds apart and do not fall in step with a periodic
/// refresh.
pub const PROBE_SPACING: Duration = Duration::from_secs(15);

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
    state: Mutex<SlotState>,
    deadline: Duration,
    spacing: Duration,
}

#[derive(Default)]
struct SlotState {
    /// The last probe started.
    running: Option<tokio::task::AbortHandle>,
    /// The earliest the next probe may start.
    next_start: Option<Instant>,
}

impl ProbeSlot {
    /// A slot whose probes give up after `deadline` and start at least
    /// `spacing`, plus jitter, apart.
    pub(super) fn new(deadline: Duration, spacing: Duration) -> Self {
        Self {
            state: Mutex::default(),
            deadline,
            spacing,
        }
    }

    /// Start a probe for `message`, which `index` holds for `community`,
    /// unless one is running or the last one started within the spacing:
    /// then drop it.
    pub(super) fn offer(&self, index: SearchIndex, community: CommunityId, message: NewMessage) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if state
            .running
            .as_ref()
            .is_some_and(|probe| !probe.is_finished())
            || state.next_start.is_some_and(|next| now < next)
        {
            return;
        }
        state.next_start = Some(now + self.spacing.mul_f64(1.0 + rand::random::<f64>()));
        let probe = tokio::spawn(probe(index, community, message, self.deadline));
        state.running = Some(probe.abort_handle());
    }
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        if let Some(probe) = self
            .state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .running
            .take()
        {
            probe.abort();
        }
    }
}

/// Search for `message` until a search returns it or `deadline` passes,
/// then count the outcome and record the message's age. If the index is
/// gone (its generation was aborted or retired), end without either.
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
            Ok(Some(true)) => break Outcome::Visible,
            Ok(Some(false)) => {}
            Ok(None) => {
                debug!("search visibility probe's index is gone; not recording");
                return;
            }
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
