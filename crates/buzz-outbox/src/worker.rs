//! The worker loop for one outbox kind.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::outbox::MAX_BATCH;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::{
    AbandonReason, ClaimedItem, DbError, Finish, Finished, Handler, Outcome, Policy, Queue, Scope,
};

/// Scope scans one prune pass makes at most, so a large backlog of old
/// records is removed over several passes instead of blocking the worker.
const PRUNE_ROUNDS_PER_PASS: usize = 10;

/// Scopes one scan of a tick, or one prune round, reads at most.
const SCOPES_PER_TICK: i64 = 16;

/// Scans one tick makes at most, when full pages of scopes yield nothing.
const SCANS_PER_TICK: usize = 4;

/// Communities a worker skips at once.
const MAX_SKIPPED: usize = 256;

/// Counts of how the claims of one [`Worker::tick`] ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Items the claims leased.
    pub claimed: usize,
    /// Items done.
    pub done: usize,
    /// Items set to retry later.
    pub retried: usize,
    /// Items the handler deferred.
    pub deferred: usize,
    /// Items released unattempted because the worker is stopping or their
    /// claim's deadline passed before their handler started.
    pub released: usize,
    /// Items failed by the handler or because their attempts ran out.
    pub failed: usize,
    /// Due items the claims failed as expired or exhausted.
    pub abandoned: usize,
    /// Items whose claim was lost before they finished.
    pub lost: usize,
    /// Whether more due items may be waiting: the tick did work on items
    /// (not only deferred or released them), and the batch ran out or a
    /// scope or the scan filled its limit.
    pub more: bool,
}

/// Claims and handles the due items of one kind until it is cancelled.
pub struct Worker<Q, H> {
    queue: Q,
    handler: H,
    policy: Policy,
    wake: Arc<Notify>,
    /// Communities whose claims admission refused, left out of scans until
    /// the instant beside each, so a fenced community's rows cannot hide
    /// other scopes.
    skipped: Vec<(CommunityId, Instant)>,
}

impl<Q: Queue, H: Handler> Worker<Q, H> {
    /// A worker for `policy.kind`, running `policy.normalized()`.
    pub fn new(queue: Q, handler: H, policy: Policy) -> Self {
        Self {
            queue,
            handler,
            policy: policy.normalized(),
            wake: Arc::new(Notify::new()),
            skipped: Vec::new(),
        }
    }

    /// A handle that ends the worker's idle wait early, for writers that
    /// have just queued an item. A wake does not cut short the wait after a
    /// database error.
    pub fn waker(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    /// Run until `shutdown` is cancelled. Items of a batch not yet started
    /// when it is cancelled are released; started ones finish, at the latest
    /// shortly before their lease ends.
    pub async fn run(mut self, shutdown: CancellationToken) {
        let mut db_failures: u32 = 0;
        let mut next_prune = Instant::now();
        while !shutdown.is_cancelled() {
            if Instant::now() >= next_prune {
                self.prune(&shutdown).await;
                next_prune = Instant::now() + self.policy.prune_interval;
                if shutdown.is_cancelled() {
                    break;
                }
            }
            match self.tick(&shutdown).await {
                Ok(report) => {
                    db_failures = 0;
                    if !report.more {
                        self.idle(self.policy.poll_interval, &shutdown, true).await;
                    }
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

    /// Find scopes with due items, claim up to one batch across them in
    /// turn, run the handler on each claimed item, and record each outcome.
    /// A scope's items start as soon as its claim returns, and run while
    /// later scopes are claimed, so slow claims cannot use up the leases of
    /// items claimed early.
    ///
    /// Each claim's deadline is its lease, less a margin, from just before
    /// the claim. A handler still running at its deadline is abandoned and
    /// its item retried; an item whose deadline passed before its handler
    /// started, such as one from a claim that came back late, is released
    /// with its attempt. A community whose claim admission refuses is left
    /// out of scans for `refused_skip`, and after a scan with such a refusal
    /// the tick scans again at once without those communities, a few times
    /// at most, while batch is left. A scope whose claim comes
    /// back empty without a refusal is left out only for the rest of the
    /// tick, since another worker most likely took its items.
    ///
    /// Once `shutdown` is cancelled the tick starts no new claim; the items
    /// already claimed are released or finished as [`Self::run`] says.
    ///
    /// On a database error the items already claimed are still run and
    /// finished, then the first error is returned; items a failed finish
    /// left behind wait out their lease and are claimed again.
    pub async fn tick(&mut self, shutdown: &CancellationToken) -> Result<TickReport, DbError> {
        let kind = self.policy.kind;
        let lease = self.policy.lease;
        let margin = self.policy.lease_margin();
        let now = Instant::now();
        self.skipped.retain(|(_, until)| *until > now);
        let Self {
            queue,
            handler,
            policy,
            skipped,
            ..
        } = self;
        let (queue, handler, policy) = (&*queue, &*handler, &*policy);

        let mut report = TickReport::default();
        let mut error = None;
        let mut in_flight = FuturesUnordered::new();
        let mut results = Vec::new();
        let mut empty: Vec<Scope> = Vec::new();
        let mut budget = policy.batch;
        let mut filled = false;
        for _ in 0..SCANS_PER_TICK {
            if shutdown.is_cancelled() || budget == 0 {
                break;
            }
            let skip: Vec<CommunityId> = skipped.iter().map(|(community, _)| *community).collect();
            let scan = match queue.due_scopes(kind, &skip, SCOPES_PER_TICK).await {
                Ok(scan) => scan,
                Err(failure) => {
                    error = Some(failure);
                    break;
                }
            };
            filled |= i64::try_from(scan.len()).unwrap_or(i64::MAX) >= SCOPES_PER_TICK;
            let scopes: Vec<Scope> = scan.into_iter().filter(|s| !empty.contains(s)).collect();
            let scope_count = i64::try_from(scopes.len()).unwrap_or(i64::MAX);
            let share = (policy.batch / scope_count.max(1)).max(1);
            let mut refused = false;
            for scope in scopes {
                if shutdown.is_cancelled() {
                    break;
                }
                if budget == 0 {
                    filled = true;
                    break;
                }
                let limit = share.min(budget);
                let deadline = Instant::now() + lease - margin;
                // Run the items already claimed while this claim is pending.
                // The claim future is never dropped before it completes, so
                // rows it has leased are always returned.
                let claim = {
                    let pending = queue.claim(&scope, kind, limit, lease);
                    tokio::pin!(pending);
                    loop {
                        tokio::select! {
                            biased;
                            claim = &mut pending => break claim,
                            Some(result) = in_flight.next(), if !in_flight.is_empty() => {
                                results.push(result);
                            }
                        }
                    }
                };
                let claim = match claim {
                    Ok(claim) => claim,
                    Err(failure) => {
                        error = Some(failure);
                        break;
                    }
                };
                let taken = claim.items.len() + claim.abandoned.len();
                let taken_i64 = i64::try_from(taken).unwrap_or(i64::MAX);
                budget = budget.saturating_sub(taken_i64);
                filled |= taken_i64 >= limit;
                if claim.refused {
                    refused = true;
                    if let Some(community) = scope.community() {
                        skip_community(skipped, community, Instant::now() + policy.refused_skip);
                    }
                } else if taken == 0 {
                    empty.push(scope);
                }
                for abandoned in &claim.abandoned {
                    let outcome = match abandoned.reason {
                        AbandonReason::Expired => "expired",
                        AbandonReason::Exhausted => "exhausted",
                    };
                    count(kind, outcome);
                }
                report.abandoned += claim.abandoned.len();
                report.claimed += claim.items.len();
                let now = chrono::Utc::now();
                for item in claim.items {
                    let age = (now - item.created_at).to_std().unwrap_or(Duration::ZERO);
                    metrics::histogram!("buzz_outbox_age_seconds", "kind" => kind)
                        .record(age.as_secs_f64());
                    in_flight.push(run_item(queue, handler, policy, item, deadline, shutdown));
                }
            }
            // Scan again only when a claim was refused: the scan reads a
            // bounded number of rows before it groups them, so a refused
            // community's rows may have hidden other scopes even on a short
            // page.
            if error.is_some() || !refused {
                break;
            }
        }
        while let Some(result) = in_flight.next().await {
            results.push(result);
        }

        for result in results {
            let (finished, deferred) = match result {
                Ok(finished) => finished,
                Err(failure) => {
                    error.get_or_insert(failure);
                    continue;
                }
            };
            let (outcome, slot) = match finished {
                Finished::Done => ("done", &mut report.done),
                Finished::Retrying => ("retry", &mut report.retried),
                Finished::Released if deferred => ("deferred", &mut report.deferred),
                Finished::Released => ("released", &mut report.released),
                Finished::Failed => ("failed", &mut report.failed),
                Finished::Exhausted => ("exhausted", &mut report.failed),
                Finished::Lost => ("lost", &mut report.lost),
            };
            *slot += 1;
            count(kind, outcome);
        }
        // Deferred and released items are not due now, so they are no sign
        // of more due work.
        let progressed =
            (report.claimed + report.abandoned).saturating_sub(report.deferred + report.released);
        report.more = filled && progressed > 0;
        match error {
            Some(error) => Err(error),
            None => Ok(report),
        }
    }

    /// `poll_interval` doubled per consecutive failure, at most
    /// `db_backoff_max`.
    fn db_backoff(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(31);
        self.policy
            .poll_interval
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

    /// Delete records past their retention, a bounded amount per pass. A
    /// community whose prune deletes nothing is skipped for the rest of the
    /// pass. Stops early once `shutdown` is cancelled.
    async fn prune(&self, shutdown: &CancellationToken) {
        let (kind, done_age, failed_age) = (
            self.policy.kind,
            self.policy.done_retention,
            self.policy.failed_retention,
        );
        let mut skip: Vec<CommunityId> = Vec::new();
        for _ in 0..PRUNE_ROUNDS_PER_PASS {
            if shutdown.is_cancelled() {
                return;
            }
            let scopes = match self
                .queue
                .finished_scopes(kind, done_age, failed_age, &skip, SCOPES_PER_TICK)
                .await
            {
                Ok(scopes) if scopes.is_empty() => return,
                Ok(scopes) => scopes,
                Err(error) => {
                    tracing::warn!(kind, error = %error,
                        "Outbox prune failed; retrying next interval");
                    return;
                }
            };
            for scope in scopes {
                if shutdown.is_cancelled() {
                    return;
                }
                match self
                    .queue
                    .prune(&scope, kind, done_age, failed_age, MAX_BATCH)
                    .await
                {
                    Ok(0) => {
                        if let Some(community) = scope.community() {
                            if skip.len() < MAX_SKIPPED && !skip.contains(&community) {
                                skip.push(community);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(kind, error = %error,
                            "Outbox prune failed; retrying next interval");
                        return;
                    }
                }
            }
        }
    }
}

/// Run the handler on `item` until `deadline` and finish the claim. An item
/// whose deadline has passed, or whose worker is stopping, is released
/// without calling the handler. Returns what the finish did and whether the
/// handler deferred the item.
async fn run_item<Q: Queue, H: Handler>(
    queue: &Q,
    handler: &H,
    policy: &Policy,
    item: ClaimedItem,
    deadline: Instant,
    shutdown: &CancellationToken,
) -> Result<(Finished, bool), DbError> {
    let (finish, deferred) = if shutdown.is_cancelled() || Instant::now() >= deadline {
        let release = Finish::Release {
            after: Duration::ZERO,
        };
        (release, false)
    } else {
        let outcome = tokio::time::timeout_at(deadline, handler.handle(&item))
            .await
            .unwrap_or_else(|_| match policy.timeout_defer {
                Some(after) => Outcome::Defer { after },
                None => Outcome::Retry {
                    error: "handler ran past its lease".to_owned(),
                    after: None,
                },
            });
        let deferred = matches!(outcome, Outcome::Defer { .. });
        (policy.finish_for(&item, outcome), deferred)
    };
    Ok((queue.finish(&item, finish).await?, deferred))
}

/// Skip `community` in scans until `until`.
fn skip_community(
    skipped: &mut Vec<(CommunityId, Instant)>,
    community: CommunityId,
    until: Instant,
) {
    if skipped.iter().any(|(skipped, _)| *skipped == community) {
        return;
    }
    if skipped.len() >= MAX_SKIPPED {
        skipped.remove(0);
    }
    skipped.push((community, until));
}

fn count(kind: &'static str, outcome: &'static str) {
    metrics::counter!("buzz_outbox_items_total", "kind" => kind, "outcome" => outcome).increment(1);
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
