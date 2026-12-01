//! The worker loop for one outbox kind.

use std::sync::Arc;
use std::time::Duration;

use buzz_db::outbox::MAX_BATCH;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{AbandonReason, DbError, Finished, Handler, Outcome, Policy, Queue};

/// Prune calls one prune pass makes at most, so a large backlog of old
/// records is removed over several passes instead of blocking the worker.
const PRUNE_CALLS_PER_PASS: usize = 10;

/// Counts of how the claims of one [`Worker::tick`] ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Items the claim leased.
    pub claimed: usize,
    /// Items done.
    pub done: usize,
    /// Items set to retry later.
    pub retried: usize,
    /// Items released unattempted because the worker is stopping.
    pub released: usize,
    /// Items failed by the handler or because their attempts ran out.
    pub failed: usize,
    /// Due items the claim failed as expired or exhausted.
    pub abandoned: usize,
    /// Items whose claim was lost before they finished.
    pub lost: usize,
}

/// Claims and handles the due items of one kind until it is cancelled.
pub struct Worker<Q, H> {
    queue: Q,
    handler: H,
    policy: Policy,
    wake: Arc<Notify>,
}

impl<Q: Queue, H: Handler> Worker<Q, H> {
    /// A worker for `policy.kind`.
    pub fn new(queue: Q, handler: H, policy: Policy) -> Self {
        Self {
            queue,
            handler,
            policy,
            wake: Arc::new(Notify::new()),
        }
    }

    /// A handle that ends the worker's idle wait early, for writers that
    /// have just queued an item. A wake does not cut short the wait after a
    /// database error.
    pub fn waker(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Run until `shutdown` is cancelled. A batch in progress when it is
    /// cancelled releases its unattempted items, and the item being handled
    /// finishes first.
    pub async fn run(self, shutdown: CancellationToken) {
        let mut db_failures: u32 = 0;
        let mut next_prune = Instant::now();
        while !shutdown.is_cancelled() {
            if Instant::now() >= next_prune {
                self.prune().await;
                next_prune = Instant::now() + self.policy.prune_interval;
            }
            match self.tick(&shutdown).await {
                Ok(report) => {
                    db_failures = 0;
                    // A full batch may have more due items behind it.
                    if report.claimed + report.abandoned
                        >= usize::try_from(self.batch()).unwrap_or(usize::MAX)
                    {
                        continue;
                    }
                    self.idle(self.policy.poll_interval, &shutdown, true).await;
                }
                Err(error) => {
                    db_failures = db_failures.saturating_add(1);
                    let delay = self.db_backoff(db_failures);
                    tracing::warn!(kind = self.policy.kind, error = %error, ?delay,
                        "Outbox worker hit a database error; backing off");
                    self.idle(delay, &shutdown, false).await;
                }
            }
        }
    }

    /// Claim one batch, handle each item and record its outcome. Fails on
    /// the first database error; items not yet finished then wait out their
    /// lease and are claimed again.
    pub async fn tick(&self, shutdown: &CancellationToken) -> Result<TickReport, DbError> {
        let kind = self.policy.kind;
        let claim = self
            .queue
            .claim(kind, self.batch(), self.policy.lease)
            .await?;
        let mut report = TickReport {
            claimed: claim.items.len(),
            abandoned: claim.abandoned.len(),
            ..TickReport::default()
        };
        for abandoned in &claim.abandoned {
            let outcome = match abandoned.reason {
                AbandonReason::Expired => "expired",
                AbandonReason::Exhausted => "exhausted",
            };
            count(kind, outcome);
        }
        let now = chrono::Utc::now();
        for item in &claim.items {
            let age = (now - item.created_at).to_std().unwrap_or(Duration::ZERO);
            metrics::histogram!("buzz_outbox_age_seconds", "kind" => kind)
                .record(age.as_secs_f64());
        }
        for item in &claim.items {
            let finish = if shutdown.is_cancelled() {
                crate::Finish::Release
            } else {
                let outcome = match tokio::time::timeout(
                    self.policy.lease,
                    self.handler.handle(item),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => Outcome::Retry {
                        error: format!("handler ran past its {:?} lease", self.policy.lease),
                        after: None,
                    },
                };
                self.policy.finish_for(item, outcome)
            };
            let finished = self.queue.finish(item, finish).await?;
            let (outcome, slot) = match finished {
                Finished::Done => ("done", &mut report.done),
                Finished::Retrying => ("retry", &mut report.retried),
                Finished::Released => ("released", &mut report.released),
                Finished::Failed => ("failed", &mut report.failed),
                Finished::Exhausted => ("exhausted", &mut report.failed),
                Finished::Lost => ("lost", &mut report.lost),
            };
            *slot += 1;
            count(kind, outcome);
        }
        Ok(report)
    }

    fn batch(&self) -> i64 {
        self.policy.batch.clamp(1, MAX_BATCH)
    }

    /// `poll_interval` doubled per consecutive failure, at most
    /// `db_backoff_max`.
    fn db_backoff(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.policy
            .poll_interval
            .max(Duration::from_millis(100))
            .saturating_mul(1u32 << doublings)
            .min(self.policy.db_backoff_max)
    }

    /// Wait `delay`, or less if cancelled, or woken when `wakeable`.
    async fn idle(&self, delay: Duration, shutdown: &CancellationToken, wakeable: bool) {
        let wake = async {
            if wakeable {
                self.wake.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = wake => {}
            () = shutdown.cancelled() => {}
        }
    }

    /// Delete records past their retention, a bounded amount per pass.
    async fn prune(&self) {
        for _ in 0..PRUNE_CALLS_PER_PASS {
            match self
                .queue
                .prune(
                    self.policy.kind,
                    self.policy.done_retention,
                    self.policy.failed_retention,
                    MAX_BATCH,
                )
                .await
            {
                Ok(0) => return,
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(kind = self.policy.kind, error = %error,
                        "Outbox prune failed; retrying next interval");
                    return;
                }
            }
        }
    }
}

fn count(kind: &'static str, outcome: &'static str) {
    metrics::counter!("buzz_outbox_items_total", "kind" => kind, "outcome" => outcome).increment(1);
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
