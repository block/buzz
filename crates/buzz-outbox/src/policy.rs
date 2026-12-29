//! Per-kind worker settings and retry backoff.

use std::time::Duration;

use buzz_db::outbox::{MAX_BATCH, MAX_INTERVAL};
use uuid::Uuid;

use crate::{ClaimedItem, Finish, Outcome};

/// Shortest poll interval, prune interval and database backoff a worker
/// uses, so a zero setting cannot spin it against the database.
pub const MIN_INTERVAL: Duration = Duration::from_millis(100);

/// Shortest lease a worker takes.
pub const MIN_LEASE: Duration = Duration::from_secs(5);

/// Shortest delay of a deferral. A deferral also waits at least the poll
/// interval, so a handler that defers with no delay cannot spin the worker.
pub const MIN_DEFER: Duration = Duration::from_secs(1);

/// Longest gap a worker leaves between abandoning its handlers and the end
/// of their lease.
const MAX_LEASE_MARGIN: Duration = Duration::from_secs(5);

/// How a [`crate::Worker`] runs one outbox kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// The kind this worker claims.
    pub kind: &'static str,
    /// Items per batch, 1 to `buzz_db::outbox::MAX_BATCH`. The worker runs
    /// every item of a batch at once, so this is also how many handler calls
    /// run at the same time.
    pub batch: i64,
    /// How long a claim holds its items, at least [`MIN_LEASE`]. The worker
    /// abandons a batch's handler calls shortly before the lease ends, and
    /// retries their items unless [`Policy::timeout_defer`] is set.
    pub lease: Duration,
    /// How long an idle worker waits before it checks for due items again,
    /// unless woken first. At least [`MIN_INTERVAL`].
    pub poll_interval: Duration,
    /// Retry delay after the first failed attempt. Each later failure
    /// doubles it, up to `backoff_max`.
    pub backoff_base: Duration,
    /// Longest retry delay.
    pub backoff_max: Duration,
    /// Keep a done record of each item (its dedup key stays taken) until
    /// `done_retention` passes, instead of deleting it when it is done.
    pub keep_done: bool,
    /// How long done records are kept.
    pub done_retention: Duration,
    /// How long failed records are kept.
    pub failed_retention: Duration,
    /// How often the worker deletes records past their retention. At least
    /// [`MIN_INTERVAL`].
    pub prune_interval: Duration,
    /// Longest wait after repeated database errors. At least
    /// [`MIN_INTERVAL`].
    pub db_backoff_max: Duration,
    /// How long the worker leaves out a community whose claim admission
    /// refused because its deletion has started, so its due rows cannot hide
    /// other scopes from the scan. At least [`MIN_INTERVAL`] and twice the
    /// poll interval, so a skip outlasts the idle wait before the next tick.
    pub refused_skip: Duration,
    /// When set, a handler abandoned at its deadline defers its item for this
    /// long, keeping the attempt, instead of retrying it. For handlers whose
    /// slowness is transient load, not a fault of the item: the deadline starts
    /// before the claim, so a slow claim can reach it before the handler can
    /// answer, and a retry would use up attempts while the system is only busy.
    /// Waits at least the poll interval and [`MIN_DEFER`], like any deferral.
    pub timeout_defer: Option<Duration>,
}

impl Policy {
    /// Defaults for `kind`: batches of 100, a one-minute lease, a five-second
    /// poll, retries from one second up to ten minutes, no done records, and
    /// failed records kept for a week.
    pub fn new(kind: &'static str) -> Self {
        Self {
            kind,
            batch: 100,
            lease: Duration::from_secs(60),
            poll_interval: Duration::from_secs(5),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(600),
            keep_done: false,
            done_retention: Duration::from_secs(24 * 60 * 60),
            failed_retention: Duration::from_secs(7 * 24 * 60 * 60),
            prune_interval: Duration::from_secs(600),
            db_backoff_max: Duration::from_secs(60),
            refused_skip: Duration::from_secs(60),
            timeout_defer: None,
        }
    }

    /// This policy with its batch clamped to 1 to `MAX_BATCH`, its lease
    /// between [`MIN_LEASE`] and `MAX_INTERVAL`, and its poll interval,
    /// prune interval, database backoff and refused-community skip at least
    /// [`MIN_INTERVAL`], and its refused-community skip at least twice the
    /// poll interval. A [`crate::Worker`] runs the normalized policy.
    pub fn normalized(self) -> Self {
        let poll_interval = self.poll_interval.max(MIN_INTERVAL);
        Self {
            batch: self.batch.clamp(1, MAX_BATCH),
            lease: self.lease.clamp(MIN_LEASE, MAX_INTERVAL),
            poll_interval,
            prune_interval: self.prune_interval.max(MIN_INTERVAL),
            db_backoff_max: self.db_backoff_max.max(MIN_INTERVAL),
            refused_skip: self.refused_skip.max(poll_interval.saturating_mul(2)),
            ..self
        }
    }

    /// How long before the lease ends the worker abandons a batch's handler
    /// calls, so their finishes reach the store while the lease holds: a
    /// tenth of the lease, at most 5 seconds and at least 1 millisecond.
    pub(crate) fn lease_margin(&self) -> Duration {
        (self.lease / 10)
            .min(MAX_LEASE_MARGIN)
            .max(Duration::from_millis(1))
    }

    /// Delay before retrying `item` after its failed attempt `attempt`
    /// (1-based): `backoff_base * 2^(attempt - 1)`, capped at `backoff_max`,
    /// then scaled into its upper half by a fraction taken from the item's
    /// id. Items that failed together so retry spread out, and one item's
    /// delays never shrink as attempts grow.
    pub fn retry_delay(&self, id: Uuid, attempt: i32) -> Duration {
        let doublings = u32::try_from(attempt.saturating_sub(1))
            .unwrap_or(0)
            .min(31);
        let delay = self
            .backoff_base
            .saturating_mul(1u32 << doublings)
            .min(self.backoff_max);
        let half = delay / 2;
        half + half.mul_f64(jitter(id))
    }

    /// The finish that records `outcome` for `item`.
    pub(crate) fn finish_for(&self, item: &ClaimedItem, outcome: Outcome) -> Finish {
        match outcome {
            Outcome::Done => Finish::Done {
                keep: self.keep_done,
            },
            Outcome::Retry { error, after } => Finish::Retry {
                after: after.unwrap_or_else(|| self.retry_delay(item.id, item.attempt)),
                error,
            },
            Outcome::Defer { after } => Finish::Release {
                after: after.max(self.poll_interval).max(MIN_DEFER),
            },
            Outcome::Fail { error } => Finish::Fail { error },
        }
    }
}

/// A fraction in `[0, 1]` from the random low bits of `id`. UUIDv7 ids end
/// in random bits, so this spreads items evenly.
fn jitter(id: Uuid) -> f64 {
    let low = (id.as_u128() & u128::from(u32::MAX)) as u32;
    f64::from(low) / f64::from(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy {
            backoff_base: Duration::from_secs(2),
            backoff_max: Duration::from_secs(60),
            ..Policy::new("test.kind")
        }
    }

    #[test]
    fn retry_delay_doubles_within_its_upper_half_and_caps() {
        let low = Uuid::from_u128(0);
        let high = Uuid::from_u128(u128::from(u32::MAX));
        let cases = [
            // (attempt, full delay before jitter)
            (0, 2),
            (1, 2),
            (2, 4),
            (3, 8),
            (5, 32),
            (6, 60),
            (i32::MAX, 60),
        ];
        let policy = policy();
        for (attempt, full) in cases {
            let full = Duration::from_secs(full);
            assert_eq!(policy.retry_delay(low, attempt), full / 2, "{attempt}");
            assert_eq!(policy.retry_delay(high, attempt), full, "{attempt}");
            let id = Uuid::now_v7();
            let delay = policy.retry_delay(id, attempt);
            assert!(delay >= full / 2 && delay <= full, "{attempt}: {delay:?}");
        }
    }

    #[test]
    fn normalized_sets_floors_and_the_lease_margin() {
        let zero = Policy {
            batch: 0,
            lease: Duration::ZERO,
            poll_interval: Duration::ZERO,
            prune_interval: Duration::ZERO,
            db_backoff_max: Duration::ZERO,
            refused_skip: Duration::ZERO,
            ..Policy::new("test.kind")
        }
        .normalized();
        assert_eq!(zero.batch, 1);
        assert_eq!(zero.lease, MIN_LEASE);
        assert_eq!(zero.poll_interval, MIN_INTERVAL);
        assert_eq!(zero.prune_interval, MIN_INTERVAL);
        assert_eq!(zero.db_backoff_max, MIN_INTERVAL);
        assert_eq!(zero.refused_skip, MIN_INTERVAL * 2);
        assert_eq!(zero.lease_margin(), Duration::from_millis(500));

        let huge = Policy {
            batch: i64::MAX,
            lease: Duration::MAX,
            ..Policy::new("test.kind")
        }
        .normalized();
        assert_eq!((huge.batch, huge.lease), (MAX_BATCH, MAX_INTERVAL));
        assert_eq!(huge.lease_margin(), MAX_LEASE_MARGIN);
        assert_eq!(
            Policy::new("test.kind").normalized(),
            Policy::new("test.kind")
        );
    }

    #[test]
    fn jitter_spreads_items_that_failed_together() {
        let policy = policy();
        let delays: std::collections::BTreeSet<_> = (0..32)
            .map(|_| policy.retry_delay(Uuid::now_v7(), 4))
            .collect();
        assert!(delays.len() > 16, "{delays:?}");
    }
}
