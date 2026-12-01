//! Per-kind worker settings and retry backoff.

use std::time::Duration;

use uuid::Uuid;

use crate::{ClaimedItem, Finish, Outcome};

/// How a [`crate::Worker`] runs one outbox kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// The kind this worker claims.
    pub kind: &'static str,
    /// Items per claim, 1 to `buzz_db::outbox::MAX_BATCH`.
    pub batch: i64,
    /// How long a claim holds an item, and so the longest a handler may run
    /// on one item before the worker abandons it and retries it.
    pub lease: Duration,
    /// How long an idle worker waits before it checks for due items again,
    /// unless woken first.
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
    /// How often the worker deletes records past their retention.
    pub prune_interval: Duration,
    /// Longest wait after repeated database errors.
    pub db_backoff_max: Duration,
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
        }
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
    fn jitter_spreads_items_that_failed_together() {
        let policy = policy();
        let delays: std::collections::BTreeSet<_> = (0..32)
            .map(|_| policy.retry_delay(Uuid::now_v7(), 4))
            .collect();
        assert!(delays.len() > 16, "{delays:?}");
    }
}
