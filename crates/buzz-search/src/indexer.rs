//! The indexer: drains `search_outbox` into the OpenSearch index.
//!
//! One relay at a time holds the indexer lease (a session advisory lock);
//! when it stops, its lock connection closes and another relay takes over.
//! Rows are deleted only once the index holds their events, so a failed
//! request leaves them queued.
//!
//! A batch holds its community's admission open for up to one request
//! timeout. Community deletion's quiesce step waits for that batch, and once
//! the community is quiescing no new batch for it can start.
//!
//! Only the lease holder backfills (see `buzz_db::search_backfill`), so a
//! fleet queues each stored event once, and only while the outbox has room,
//! so live rows wait behind a bounded number of backfill rows.
//!
//! The index it writes is the active generation recorded in Postgres (see
//! `buzz_db::search_index`), read at the start of every pass. With none
//! recorded, the lease holder adopts the index from before generations or
//! records and creates the first one, and it creates a recorded generation
//! that does not exist yet, as one an operator records with
//! `buzz-admin search-index replace`. A recorded index that is gone, or was
//! created again without its write alias, is never recreated or replaced
//! automatically: the indexer reports it (see [`UNAVAILABLE_GAUGE`]) and
//! keeps the rows queued until an operator replaces it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use buzz_db::search_index::{self, IndexGeneration};
use buzz_db::{search_outbox, Db, DbError};
use tracing::{debug, error, info, warn};

use crate::opensearch::{SearchIndex, WriteAlias, BULK_TIMEOUT, MAPPING_VERSION};
use crate::SearchError;
use buzz_core::CommunityId;

/// Deployment-global advisory lock electing the indexing instance.
const INDEXER_LOCK_KEY: i64 = 0x4255_5A5A_5345_4152;

/// Outbox rows per batch, and so documents per bulk request.
const BATCH_SIZE: i64 = 500;

/// Parked rows retried per rate-limited retry pass, smaller than a normal
/// batch so parked retries never starve live writes.
const PARKED_BATCH_SIZE: i64 = 50;

/// Minimum wait before retrying parked rows, and between parked retry passes.
const PARKED_RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Backfill queues keys only while the outbox holds fewer rows than this.
const BACKFILL_OUTBOX_BOUND: i64 = 4 * BATCH_SIZE;

/// How often an idle leader checks the queue, and a follower the lease.
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How long one leader pass keeps claiming outbox batches. The next pass
/// starts at once and first re-reads the active generation, so a busy queue
/// cannot keep the leader writing a generation an operator has replaced.
const PASS_DRAIN_BUDGET: Duration = Duration::from_secs(10);

/// How long after its creation (on the Postgres clock) a new index is left
/// alone before the first write, whichever relay holds the lease. On
/// OpenSearch Serverless a write sent within two seconds of creating an
/// index that replaces a deleted one can be acknowledged by the deleted
/// index, and requests can fail for ten seconds. Writes are confirmed by
/// index name, so the wait no longer guards against loss; it stays until
/// that is verified on Serverless.
const NEW_INDEX_SETTLE: Duration = Duration::from_secs(30);

/// Gauge the indexer lease holder sets to 1 while the active generation's
/// index cannot be written (gone, created again without its write alias, or
/// of another mapping version) and to 0 otherwise. Alert on it: rows stay
/// queued until an operator replaces the index.
pub const UNAVAILABLE_GAUGE: &str = "buzz_search_index_unavailable";

/// Longest wait after repeated failures.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Why a batch was not indexed. Its rows stay queued.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// Claiming, reading or completing the batch failed.
    #[error("outbox: {0}")]
    Outbox(#[from] DbError),
    /// The index write failed.
    #[error("index write: {}", .0.kind())]
    Index(#[from] SearchError),
    /// OpenSearch throttled a write (HTTP 429). Not a failure: back off.
    #[error("index write throttled")]
    Throttled,
}

/// What a drain indexed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainReport {
    /// Bulk requests whose rows were completed.
    pub batches: u64,
    /// Documents written.
    pub written: u64,
    /// Documents removed.
    pub removed: u64,
    /// Items that failed transiently; their rows stay queued.
    pub failed: u64,
    /// Items OpenSearch refused for good; their rows were parked.
    pub parked: u64,
}

impl DrainReport {
    fn add(&mut self, other: DrainReport) {
        self.batches += other.batches;
        self.written += other.written;
        self.removed += other.removed;
        self.failed += other.failed;
        self.parked += other.parked;
    }
}

/// How a worker should proceed after applying one batch.
enum BatchOutcome {
    Continue,
    SkipCommunity,
    Failed(SearchError),
}

/// The generation a pass writes, and the client aimed at it.
struct Target {
    generation: IndexGeneration,
    index: SearchIndex,
}

/// What one leader pass ended with.
enum PassOutcome {
    Idle,
    MoreWork,
    LeaseLost,
}

/// Shared handle to the leader's session advisory lock so `pass()` and
/// concurrent `drain_worker()` tasks can re-check liveness mid-pass.
#[derive(Clone)]
struct LeaseGuard {
    leader: Arc<tokio::sync::Mutex<buzz_db::SessionLeader>>,
    lost: Arc<AtomicBool>,
}

impl LeaseGuard {
    fn new(leader: buzz_db::SessionLeader) -> Self {
        Self {
            leader: Arc::new(tokio::sync::Mutex::new(leader)),
            lost: Arc::new(AtomicBool::new(false)),
        }
    }

    async fn is_live(&self) -> bool {
        if self.lost.load(Ordering::Relaxed) {
            return false;
        }
        let live = self.leader.lock().await.is_live().await;
        if !live {
            self.lost.store(true, Ordering::Relaxed);
        }
        live
    }

    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

/// Moves queued events from `search_outbox` into a [`SearchIndex`].
#[derive(Debug, Clone)]
pub struct Indexer {
    db: Db,
    index: SearchIndex,
    batch_size: i64,
    parked_batch_size: i64,
    parked_retry_interval: Duration,
    backfill_bound: i64,
    workers: usize,
    new_index_settle: Duration,
    pass_drain_budget: Duration,
    published_parked: Arc<Mutex<HashSet<CommunityId>>>,
    leading: Arc<AtomicBool>,
}

impl Indexer {
    /// An indexer reading the outbox from `db` and writing `index`.
    pub fn new(db: Db, index: SearchIndex) -> Self {
        Self {
            db,
            index,
            batch_size: BATCH_SIZE,
            parked_batch_size: PARKED_BATCH_SIZE,
            parked_retry_interval: PARKED_RETRY_INTERVAL,
            backfill_bound: BACKFILL_OUTBOX_BOUND,
            workers: 1,
            new_index_settle: NEW_INDEX_SETTLE,
            pass_drain_budget: PASS_DRAIN_BUDGET,
            published_parked: Arc::new(Mutex::new(HashSet::new())),
            leading: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Whether [`Indexer::run`] holds the indexer lease right now. The flag
    /// lags a lost lease by at most one pass.
    pub fn leading(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.leading)
    }

    /// Leave a new index alone for `settle` after its creation, and wait as
    /// long before replacing one found missing, instead of
    /// [`NEW_INDEX_SETTLE`]. For tests on a cluster that needs no wait.
    pub fn with_new_index_settle(mut self, settle: Duration) -> Self {
        self.new_index_settle = settle;
        self
    }

    /// Run `workers` (at least one) batches at once when draining, of one
    /// community or several. This also bounds the bulk requests in flight.
    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = workers.max(1);
        self
    }

    /// Claim at most `rows` outbox rows per bulk request, and backfill as
    /// many event keys per step (at least one).
    pub fn with_batch_size(mut self, rows: i64) -> Self {
        self.batch_size = rows.max(1);
        self
    }

    /// Wait at least `interval` before retrying parked rows, and between
    /// parked retry passes.
    pub fn with_parked_retry_interval(mut self, interval: Duration) -> Self {
        self.parked_retry_interval = interval;
        self
    }

    /// Backfill only while the outbox holds fewer than `rows` rows.
    pub fn with_backfill_bound(mut self, rows: i64) -> Self {
        self.backfill_bound = rows;
        self
    }

    /// Stop claiming outbox batches `budget` into a leader pass, instead of
    /// after [`PASS_DRAIN_BUDGET`], and start the next pass.
    pub fn with_pass_drain_budget(mut self, budget: Duration) -> Self {
        self.pass_drain_budget = budget;
        self
    }

    /// Queue backfill batches, one community at a time in turn, while the
    /// outbox holds fewer rows than the backfill bound. Returns the number of
    /// event keys queued: zero when every community's backfill is complete
    /// or the outbox is full.
    ///
    /// Call it only on the lease holder, as [`Indexer::run`] does, so a
    /// fleet queues each stored event once. Fills the recorded active
    /// generation (adopting the index from before generations if none is
    /// recorded).
    pub async fn backfill(&self) -> Result<u64, IndexerError> {
        let target = self.tool_target().await?;
        self.backfill_into(target.generation.generation).await
    }

    async fn backfill_into(&self, generation: i64) -> Result<u64, IndexerError> {
        let outbox = self.db.search_outbox_store();
        let mut queued = 0u64;
        // With several workers, queue two batches per worker, so each has
        // full batches and the serial backfill runs less often.
        let bound = if self.workers > 1 {
            self.backfill_bound
                .max(2 * self.workers as i64 * self.batch_size)
        } else {
            self.backfill_bound
        };
        while outbox.backfill_outbox_below(bound).await? {
            let Some(step) = outbox
                .backfill_step(self.batch_size, &[], generation)
                .await?
            else {
                break;
            };
            metrics::counter!("buzz_search_backfill_queued_total").increment(step.queued);
            if step.completed {
                info!(community = %step.community, queued = step.total_queued, "search backfill complete");
            } else {
                debug!(community = %step.community, queued = step.queued, cursor = ?step.cursor, "search backfill step");
            }
            queued += step.queued;
        }
        // Count every pass, so the exporter never drops the gauge as idle. A
        // step that found nothing is not proof every backfill is complete: it
        // also gives up after communities fenced while it chose them.
        self.publish_backfill_progress().await;
        Ok(queued)
    }

    /// Index batches with the configured number of workers until none is
    /// left to claim. A community whose batch had a failed item is skipped
    /// for the rest of the pass by that worker, unless every failure was a
    /// refused item and the rest of the batch succeeded. Throttling stops every worker
    /// and returns [`IndexerError::Throttled`]; another failure ends its
    /// worker's drain and is returned once the others are done. Items the
    /// cluster refuses for good are logged and counted, not returned.
    ///
    /// Ends with an info log of the documents written and removed and the
    /// elapsed time, for measuring throughput.
    ///
    /// Writes the recorded active generation, adopting the index from before
    /// generations if none is recorded; it never creates an index.
    pub async fn drain(&self) -> Result<DrainReport, IndexerError> {
        let target = self.tool_target().await?;
        let (report, _) = self.drain_with_lease(None, &target.index).await?;
        Ok(report)
    }

    /// Drain the outbox into `index`. Under a lease, stop claiming once the
    /// pass drain budget is spent; the flag returned says so.
    async fn drain_with_lease(
        &self,
        lease: Option<&LeaseGuard>,
        index: &SearchIndex,
    ) -> Result<(DrainReport, bool), IndexerError> {
        let started = Instant::now();
        let deadline = lease.map(|_| started + self.pass_drain_budget);
        let stop = Arc::new(AtomicBool::new(false));
        let cut_short = Arc::new(AtomicBool::new(false));
        let mut report = DrainReport::default();
        let mut result = Ok(());
        let mut keep = |worker_report: DrainReport, outcome: Result<(), IndexerError>| {
            report.add(worker_report);
            // Keep the first failure; it outranks throttling.
            if let Err(error) = outcome {
                if !matches!(
                    result,
                    Err(IndexerError::Outbox(_) | IndexerError::Index(_))
                ) {
                    result = Err(error);
                }
            }
        };
        if self.workers == 1 {
            let mut worker_report = DrainReport::default();
            let outcome = self
                .drain_worker(
                    &mut worker_report,
                    &stop,
                    lease,
                    index,
                    deadline,
                    &cut_short,
                )
                .await;
            keep(worker_report, outcome);
        } else {
            let mut workers = tokio::task::JoinSet::new();
            for _ in 0..self.workers {
                let (indexer, stop, lease, index, cut_short) = (
                    self.clone(),
                    Arc::clone(&stop),
                    lease.cloned(),
                    index.clone(),
                    Arc::clone(&cut_short),
                );
                workers.spawn(async move {
                    let mut worker_report = DrainReport::default();
                    let outcome = indexer
                        .drain_worker(
                            &mut worker_report,
                            &stop,
                            lease.as_ref(),
                            &index,
                            deadline,
                            &cut_short,
                        )
                        .await;
                    (worker_report, outcome)
                });
            }
            while let Some(joined) = workers.join_next().await {
                match joined {
                    Ok((worker_report, outcome)) => keep(worker_report, outcome),
                    Err(error) => keep(
                        DrainReport::default(),
                        Err(SearchError::Engine(format!("indexer worker ended: {error}")).into()),
                    ),
                }
            }
        }
        if report.batches > 0 {
            let elapsed = started.elapsed();
            let indexed = report.written + report.removed;
            let documents_per_second =
                (indexed as f64 / elapsed.as_secs_f64().max(1e-3)).round() as u64;
            // A single clean batch is the steady state; only bursts,
            // backfills and failures are worth an info line.
            if report.batches > 1 || report.failed > 0 || report.parked > 0 {
                info!(
                    workers = self.workers,
                    batches = report.batches,
                    written = report.written,
                    removed = report.removed,
                    failed = report.failed,
                    parked = report.parked,
                    elapsed_ms = elapsed.as_millis() as u64,
                    documents_per_second,
                    "search indexer drained the outbox"
                );
            } else {
                debug!(
                    workers = self.workers,
                    batches = report.batches,
                    written = report.written,
                    removed = report.removed,
                    elapsed_ms = elapsed.as_millis() as u64,
                    documents_per_second,
                    "search indexer drained the outbox"
                );
            }
            self.publish_parked_counts().await;
        }
        result.map(|()| (report, cut_short.load(Ordering::Relaxed)))
    }

    /// Retry at most one bounded batch of parked rows whose `parked_at` is
    /// older than the configured retry interval. Re-reads each message's
    /// current state from Postgres, so a cluster-side fix or a later edit or
    /// delete clears the row without operator action.
    pub async fn retry_parked(&self) -> Result<DrainReport, IndexerError> {
        let target = self.tool_target().await?;
        self.retry_parked_limit(self.parked_batch_size, &target.index)
            .await
    }

    async fn retry_parked_limit(
        &self,
        limit: i64,
        index: &SearchIndex,
    ) -> Result<DrainReport, IndexerError> {
        let Some(batch) = self
            .db
            .search_outbox_store()
            .claim_parked_batch(limit, self.parked_retry_interval, &[])
            .await?
        else {
            return Ok(DrainReport::default());
        };
        let mut report = DrainReport::default();
        let outcome = self.apply_batch(batch, &mut report, None, index).await;
        self.publish_parked_counts().await;
        match outcome? {
            BatchOutcome::Continue | BatchOutcome::SkipCommunity => Ok(report),
            BatchOutcome::Failed(error) => Err(error.into()),
        }
    }

    /// One worker's share of a drain. It claims no batch after `deadline`,
    /// setting `cut_short` instead.
    async fn drain_worker(
        &self,
        report: &mut DrainReport,
        stop: &AtomicBool,
        lease: Option<&LeaseGuard>,
        index: &SearchIndex,
        deadline: Option<Instant>,
        cut_short: &AtomicBool,
    ) -> Result<(), IndexerError> {
        let mut skipped: Vec<CommunityId> = Vec::new();
        let mut failure = None;
        while !stop.load(Ordering::Relaxed) {
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                cut_short.store(true, Ordering::Relaxed);
                break;
            }
            if let Some(lease) = lease {
                if !lease.is_live().await {
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            let Some(batch) = self
                .db
                .search_outbox_store()
                .claim_batch_share(self.batch_size, &skipped, self.workers)
                .await?
            else {
                break;
            };
            let community = batch.community();
            match self.apply_batch(batch, report, Some(stop), index).await? {
                BatchOutcome::Continue => {}
                BatchOutcome::SkipCommunity => skipped.push(community),
                BatchOutcome::Failed(error) => {
                    skipped.push(community);
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), |error| Err(error.into()))
    }

    /// Write one claimed batch to OpenSearch, settle its outbox rows
    /// (deleting succeeded ones, parking permanently rejected ones, keeping
    /// transiently failed ones), and update metrics.
    async fn apply_batch(
        &self,
        batch: search_outbox::SearchOutboxBatch,
        report: &mut DrainReport,
        stop: Option<&AtomicBool>,
        index: &SearchIndex,
    ) -> Result<BatchOutcome, IndexerError> {
        let community = batch.community();
        let total_items = batch.documents.len() + batch.removed.len();
        let outcome = match index
            .write_within(
                community,
                &batch.documents,
                &batch.removed,
                batch.version,
                write_budget(batch.idle_limit),
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(error @ SearchError::Rejected(_)) => {
                // A whole-request 400 usually reflects a cluster or request-level
                // problem rather than bad documents. Active rows stay queued;
                // parked rows rotate to the back of the parked queue so they
                // cannot starve other communities on retry.
                warn!(%community, items = total_items, error = %error.kind(), "search index rejected a batch; its rows stay queued");
                metrics::counter!("buzz_search_index_rejected_total").increment(total_items as u64);
                if batch.is_parked() {
                    let all: Vec<[u8; 32]> = batch
                        .documents
                        .iter()
                        .map(|doc| doc.event_id)
                        .chain(batch.removed.iter().copied())
                        .collect();
                    batch.complete_with(&all, &[]).await?;
                }
                return Ok(BatchOutcome::SkipCommunity);
            }
            Err(error) => return Err(error.into()),
        };
        let written = batch
            .documents
            .iter()
            .filter(|document| {
                !outcome.failed.contains(&document.event_id)
                    && !outcome.rejected.contains(&document.event_id)
            })
            .count() as u64;
        let removed = batch
            .removed
            .iter()
            .filter(|event| !outcome.failed.contains(event) && !outcome.rejected.contains(event))
            .count() as u64;
        batch
            .complete_with(&outcome.failed, &outcome.rejected)
            .await?;
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "write")
            .increment(written);
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "remove")
            .increment(removed);
        report.batches += 1;
        report.written += written;
        report.removed += removed;
        report.failed += outcome.failed.len() as u64;
        report.parked += outcome.rejected.len() as u64;

        let reason = outcome.reason.as_deref().unwrap_or("unknown");
        if !outcome.rejected.is_empty() {
            let rejected_reason = outcome.rejected_reason.as_deref().unwrap_or(reason);
            let sample_event_id = hex::encode(outcome.rejected[0]);
            warn!(
                %community,
                items = outcome.rejected.len(),
                reason = rejected_reason,
                sample_event_id,
                "search index rejected documents; their rows were parked"
            );
            metrics::counter!("buzz_search_index_rejected_total")
                .increment(outcome.rejected.len() as u64);
        }
        if outcome.misrouted > 0 {
            // The cluster resolved the write alias from a stale view, or
            // something else carries it. The rows stay queued; the retry
            // carries a later version.
            warn!(%community, items = outcome.misrouted, index = index.index_name(), "search index acknowledged writes in another index; their rows stay queued");
            metrics::counter!("buzz_search_index_misrouted_total")
                .increment(outcome.misrouted as u64);
        }
        if outcome.conflicts > 0 {
            // This batch is its events' newest writer, so the index can
            // hold a newer version only if the version sequence handed
            // out a value again, as after a Postgres crash or promoting
            // an asynchronous replica. Keep the rows: the retry carries a later version
            // once the sequence passes the one held.
            error!(%community, items = outcome.conflicts, "search index holds a newer version than the batch writing it; the version sequence went back; its rows stay queued");
            metrics::counter!("buzz_search_index_version_conflicts_total")
                .increment(outcome.conflicts as u64);
        }
        if outcome.throttled {
            if let Some(stop) = stop {
                stop.store(true, Ordering::Relaxed);
            }
            return Err(IndexerError::Throttled);
        }
        if !outcome.failed.is_empty() {
            return Ok(BatchOutcome::Failed(SearchError::Engine(format!(
                "{} bulk items failed ({reason})",
                outcome.failed.len()
            ))));
        }
        Ok(BatchOutcome::Continue)
    }

    /// Set `buzz_search_outbox_parked` for communities with parked rows and
    /// reset to 0 any community whose parked rows have cleared (including
    /// deleted communities).
    async fn publish_parked_counts(&self) {
        match self.db.search_outbox_store().parked_counts().await {
            Ok(counts) => {
                let mut current = HashSet::with_capacity(counts.len());
                for (community, count) in counts {
                    metrics::gauge!("buzz_search_outbox_parked", "community" => community.to_string())
                        .set(count as f64);
                    current.insert(community);
                }
                let mut prev = self
                    .published_parked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                for gone in prev.difference(&current) {
                    metrics::gauge!("buzz_search_outbox_parked", "community" => gone.to_string())
                        .set(0.0);
                }
                *prev = current;
            }
            Err(error) => warn!(%error, "could not read parked search outbox counts"),
        }
    }

    /// Reset the gauges only the lease holder publishes, when this relay
    /// loses the indexer lease.
    fn clear_lease_gauges(&self) {
        self.clear_published_parked();
        metrics::gauge!(UNAVAILABLE_GAUGE).set(0.0);
    }

    /// Reset previously published `buzz_search_outbox_parked` gauges to 0 when
    /// this relay loses the indexer lease so it does not keep exporting stale
    /// non-zero counts after handoff.
    fn clear_published_parked(&self) {
        let mut prev = self
            .published_parked
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for community in prev.drain() {
            metrics::gauge!("buzz_search_outbox_parked", "community" => community.to_string())
                .set(0.0);
        }
    }

    /// Set `buzz_search_backfill_remaining_communities` from the stored
    /// progress of the active generation (every community when none is
    /// recorded): on taking the lease, after clearing progress, and after
    /// every backfill.
    async fn publish_backfill_progress(&self) {
        let remaining = match self.db.search_index_store().active().await {
            // Generation numbers start at 1, so no progress counts for 0.
            Ok(active) => {
                self.db
                    .search_outbox_store()
                    .backfill_remaining(active.map_or(0, |active| active.generation))
                    .await
            }
            Err(error) => Err(error),
        };
        match remaining {
            Ok(remaining) => {
                metrics::gauge!("buzz_search_backfill_remaining_communities").set(remaining as f64)
            }
            Err(error) => warn!(%error, "could not read search backfill progress"),
        }
    }

    /// The recorded active generation, adopting the index from before
    /// generations if none is recorded, for the public tool entry points.
    /// Never creates an index or waits.
    async fn tool_target(&self) -> Result<Target, IndexerError> {
        let generation = match self.db.search_index_store().active().await? {
            Some(generation) => generation,
            None => self.adopt().await?.ok_or_else(|| {
                SearchError::Engine("no search index is recorded or found to adopt".into())
            })?,
        };
        let target = self.checked(generation)?;
        if target.index.write_alias().await? != WriteAlias::Attached {
            return Err(SearchError::Engine(format!(
                "search index {} is not in place; an operator replaces it with \
                 `buzz-admin search-index replace`",
                target.generation.index_name
            ))
            .into());
        }
        Ok(target)
    }

    /// Record the index the alias from before generations points at as the
    /// first generation, if there is one, and return the active generation.
    /// Backfill progress without a generation belongs to it.
    ///
    /// The write alias is attached before the generation is recorded, so a
    /// recorded index found without it was created again by something else,
    /// such as a relay from before generations, under the reused name.
    async fn adopt(&self) -> Result<Option<IndexGeneration>, IndexerError> {
        let Some(name) = self.index.legacy_target().await? else {
            return Ok(None);
        };
        let version = mapping_version_of(&name).ok_or_else(|| {
            SearchError::Engine(format!("cannot read the mapping version of index {name}"))
        })?;
        let names = SearchIndex::adopted_names(&name);
        let adopted = self.index.at_names(&names);
        if adopted.write_alias().await? == WriteAlias::Detached {
            adopted.attach_write_alias().await?;
        }
        let active = self
            .db
            .search_index_store()
            .register_first(names, version, true)
            .await?;
        info!(index = %active.index_name, generation = active.generation, "recorded the search index");
        Ok(Some(active))
    }

    /// `generation` with a client aimed at it, if this relay writes its
    /// mapping version.
    fn checked(&self, generation: IndexGeneration) -> Result<Target, IndexerError> {
        self.index.check_prefix(&generation.index_name)?;
        if u32::try_from(generation.mapping_version) != Ok(MAPPING_VERSION) {
            return Err(SearchError::Engine(format!(
                "search index {} has mapping version {}, this relay writes {MAPPING_VERSION}: \
                 run `buzz-admin search-index replace --active {}` at this version to rebuild it",
                generation.index_name, generation.mapping_version, generation.generation
            ))
            .into());
        }
        Ok(Target {
            index: self.index.at(&generation),
            generation,
        })
    }

    /// The generation this pass writes, made ready: recorded (adopting the
    /// index from before generations, or recording the first one), created
    /// with its write alias, and at least the settle time old unless
    /// `settled` already names it. An index this relay cannot write is an
    /// error that sets [`UNAVAILABLE_GAUGE`]; a ready one clears it.
    async fn prepare(
        &self,
        lease: &LeaseGuard,
        settled: &mut Option<i64>,
    ) -> Result<Result<Target, PassOutcome>, IndexerError> {
        let generations = self.db.search_index_store();
        let mut generation = match generations.active().await? {
            Some(generation) => generation,
            None => {
                if !lease.is_live().await {
                    return Ok(Err(PassOutcome::LeaseLost));
                }
                match self.adopt().await? {
                    Some(generation) => generation,
                    None => {
                        // First setup: no index to adopt. Any progress left
                        // from an index that went away described that one.
                        let reset = self.db.search_outbox_store().backfill_reset().await?;
                        info!(
                            communities = reset,
                            "no search index recorded; creating the first and backfilling every community"
                        );
                        self.publish_backfill_progress().await;
                        if !lease.is_live().await {
                            return Ok(Err(PassOutcome::LeaseLost));
                        }
                        generations
                            .register_first(
                                self.index.generation_names(search_index::FIRST_GENERATION),
                                MAPPING_VERSION as i32,
                                false,
                            )
                            .await?
                    }
                }
            }
        };
        self.index.check_prefix(&generation.index_name)?;
        let index = match self.checked(generation.clone()) {
            Ok(target) => target.index,
            // An index of another mapping version is never written.
            Err(error) => return Err(unavailable(error)),
        };
        let alias = index.write_alias_state().await?.map_err(|targets| {
            unavailable(SearchError::Engine(format!(
                "the write alias of search index {} points at {targets:?}; rows stay queued \
                 until an operator points it back or runs \
                 `buzz-admin search-index replace --active {}`",
                generation.index_name, generation.generation
            )))
        })?;
        match alias {
            WriteAlias::Attached => {}
            WriteAlias::Missing if generation.created_age.is_none() => {
                // Recorded, not yet created (or the create's answer was
                // lost, which `create` tells apart). Nothing is backfilled
                // into it yet.
                self.publish_backfill_progress().await;
                if !lease.is_live().await {
                    return Ok(Err(PassOutcome::LeaseLost));
                }
                if index.create().await? {
                    info!(index = %generation.index_name, generation = generation.generation, "created the search index");
                }
            }
            WriteAlias::Missing => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} is gone; rows stay queued until an operator runs \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
            WriteAlias::Detached if generation.created_age.is_none() => {
                // Recorded, not yet created, and something else holds the
                // name: never adopt an index this relay did not create.
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} exists without its write alias before it was created",
                    generation.index_name
                ))));
            }
            WriteAlias::Detached => {
                return Err(unavailable(SearchError::Engine(format!(
                    "search index {} was created again without its write alias, as by a relay \
                     from before index generations; upgrade every relay, then run \
                     `buzz-admin search-index replace --active {}`",
                    generation.index_name, generation.generation
                ))));
            }
        }
        if generation.created_age.is_none() {
            // The index exists now: its settle time starts here.
            generations.mark_created(generation.generation).await?;
            generation.created_age = Some(Duration::ZERO);
        }
        if *settled != Some(generation.generation) {
            // Another relay may have created the index and lost the lease
            // before its wait ended.
            let age = generation.created_age.unwrap_or_default();
            tokio::time::sleep(self.new_index_settle.saturating_sub(age)).await;
            *settled = Some(generation.generation);
        }
        if !lease.is_live().await {
            return Ok(Err(PassOutcome::LeaseLost));
        }
        metrics::gauge!(UNAVAILABLE_GAUGE).set(0.0);
        Ok(Ok(Target { generation, index }))
    }

    /// One leader pass: make sure the recorded index exists, top the outbox
    /// up with backfill, then drain. Checking the index every pass (one
    /// request when its write alias is in place) notices an index that went
    /// away, and creating it here rather than at startup means an
    /// unreachable cluster never delays serving. Backfilling before draining
    /// keeps it going while a rejected batch's rows stay queued. Returns
    /// whether backfill queued anything, parked rows cleared or the drain
    /// ran out of budget, in which case the next pass should follow at once.
    ///
    /// `settled` names the generation this lease holder has made sure is at
    /// least the settle time old.
    async fn pass(
        &self,
        lease: &LeaseGuard,
        settled: &mut Option<i64>,
        last_parked_retry: &mut Option<Instant>,
        parked_recovering: &mut bool,
    ) -> Result<PassOutcome, IndexerError> {
        let target = match self.prepare(lease, settled).await? {
            Ok(target) => target,
            Err(outcome) => return Ok(outcome),
        };
        let backfilled = self.backfill_into(target.generation.generation).await?;
        let drained = self.drain_with_lease(Some(lease), &target.index).await;
        if lease.is_lost() {
            return Ok(PassOutcome::LeaseLost);
        }
        if matches!(drained, Err(IndexerError::Throttled)) {
            return Err(IndexerError::Throttled);
        }
        let mut parked_cleared = false;
        if last_parked_retry.is_none_or(|last| last.elapsed() >= self.parked_retry_interval) {
            if !lease.is_live().await {
                return Ok(PassOutcome::LeaseLost);
            }
            *last_parked_retry = Some(Instant::now());
            let limit = if *parked_recovering {
                self.batch_size
            } else {
                self.parked_batch_size
            };
            match self.retry_parked_limit(limit, &target.index).await {
                Ok(report) if report.written > 0 || report.removed > 0 => {
                    // A cluster fix or message change cleared parked rows;
                    // continue draining parked rows in full batches on the
                    // next pass instead of waiting a full retry interval.
                    *last_parked_retry = None;
                    *parked_recovering = true;
                    parked_cleared = true;
                }
                Ok(_) => {
                    *parked_recovering = false;
                }
                Err(IndexerError::Throttled) => {
                    *parked_recovering = false;
                    return Err(IndexerError::Throttled);
                }
                Err(error) => {
                    *parked_recovering = false;
                    warn!(%error, "parked search outbox retry failed; rows stay parked");
                }
            }
        }
        let (_, cut_short) = drained?;
        Ok(if backfilled > 0 || parked_cleared || cut_short {
            PassOutcome::MoreWork
        } else {
            PassOutcome::Idle
        })
    }

    /// Hold the indexer lease and keep the index up to date, forever. Abort
    /// the task to stop; that closes the lease connection and lets another
    /// instance take over.
    ///
    /// Every wait is jittered, so instances restarted together spread their
    /// lease attempts instead of polling Postgres in step. Failed lease
    /// attempts and failed passes back off up to [`MAX_BACKOFF`]; so does
    /// throttling, which is counted and logged apart from failures.
    pub async fn run(self) {
        tokio::time::sleep(POLL_INTERVAL.mul_f64(rand::random::<f64>())).await;
        let mut leader: Option<LeaseGuard> = None;
        let mut settled: Option<i64> = None;
        let mut last_parked_retry: Option<Instant> = None;
        let mut parked_recovering = false;
        let mut failures = 0u32;
        let mut throttled = 0u32;
        loop {
            if let Some(guard) = leader.as_ref() {
                if !guard.is_live().await {
                    warn!("search indexer lease session lost; re-electing");
                    leader = None;
                    settled = None;
                    parked_recovering = false;
                    self.clear_lease_gauges();
                    self.leading.store(false, Ordering::Relaxed);
                }
            }
            if leader.is_none() {
                match self.db.try_lock_session_leader(INDEXER_LOCK_KEY).await {
                    Ok(Some(acquired)) => {
                        info!("acquired the search indexer lease");
                        leader = Some(LeaseGuard::new(acquired));
                        self.leading.store(true, Ordering::Relaxed);
                        settled = None;
                        last_parked_retry = None;
                        parked_recovering = false;
                        failures = 0;
                        self.publish_backfill_progress().await;
                        self.publish_parked_counts().await;
                    }
                    Ok(None) => failures = 0,
                    Err(error) => {
                        failures = failures.saturating_add(1);
                        warn!(%error, failures, "search indexer lease attempt failed");
                    }
                }
            }
            let mut backfilling = false;
            if let Some(guard) = leader.as_ref() {
                match self
                    .pass(
                        guard,
                        &mut settled,
                        &mut last_parked_retry,
                        &mut parked_recovering,
                    )
                    .await
                {
                    Ok(PassOutcome::Idle) => {
                        failures = 0;
                        throttled = 0;
                    }
                    Ok(PassOutcome::MoreWork) => {
                        failures = 0;
                        throttled = 0;
                        backfilling = true;
                    }
                    Ok(PassOutcome::LeaseLost) => {
                        warn!("search indexer lease session lost mid-pass; re-electing");
                        leader = None;
                        settled = None;
                        parked_recovering = false;
                        self.clear_lease_gauges();
                        self.leading.store(false, Ordering::Relaxed);
                    }
                    Err(IndexerError::Throttled) => {
                        throttled = throttled.saturating_add(1);
                        metrics::counter!("buzz_search_indexer_throttled_total").increment(1);
                        info!(throttled, "search index throttled the indexer; backing off");
                    }
                    Err(error) => {
                        failures = failures.saturating_add(1);
                        warn!(%error, failures, "search indexing failed; rows stay queued");
                    }
                }
            }
            if backfilling {
                // More backfill, parked rows or a drain cut short by its
                // budget: the next pass now, after re-checking the lease.
                tokio::task::yield_now().await;
                continue;
            }
            tokio::time::sleep(backoff(failures.max(throttled))).await;
        }
    }
}

/// `error`, after reporting that the active index cannot be written.
fn unavailable(error: impl Into<IndexerError>) -> IndexerError {
    let error = error.into();
    metrics::gauge!(UNAVAILABLE_GAUGE).set(1.0);
    error!(%error, "search index unavailable; rows stay queued");
    error
}

/// The mapping version an index name carries: `...messages-v{N}`, possibly
/// followed by `-g{generation}-{suffix}`.
fn mapping_version_of(index_name: &str) -> Option<i32> {
    let (_, rest) = index_name.rsplit_once("messages-v")?;
    let digits = rest.split('-').next()?;
    digits.parse().ok().filter(|version| *version > 0)
}

/// How long a batch's index write may take in all. The batch's transaction
/// is idle meanwhile, so the write must end well before Postgres would end
/// an idle transaction (`idle_limit`): past that the batch is lost with its
/// request still in flight, and every retry is lost the same way.
fn write_budget(idle_limit: Option<Duration>) -> Duration {
    idle_limit.map_or(BULK_TIMEOUT, |limit| BULK_TIMEOUT.min(limit.mul_f64(0.75)))
}

/// The wait before the next attempt: the poll interval, doubled per
/// consecutive failure up to [`MAX_BACKOFF`], scaled by a random factor
/// between one half and one.
fn backoff(failures: u32) -> Duration {
    let ceiling = POLL_INTERVAL
        .saturating_mul(1 << failures.min(4))
        .min(MAX_BACKOFF);
    ceiling.mul_f64(0.5 + rand::random::<f64>() / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_names_carry_their_mapping_version() {
        assert_eq!(mapping_version_of("buzz-messages-v3"), Some(3));
        assert_eq!(mapping_version_of("test-x-messages-v12-g4"), Some(12));
        assert_eq!(mapping_version_of("buzz-messages"), None);
        assert_eq!(mapping_version_of("buzz-messages-v0"), None);
    }

    #[test]
    fn write_budget_ends_well_before_the_idle_limit() {
        assert_eq!(write_budget(None), Duration::from_secs(60));
        assert_eq!(
            write_budget(Some(Duration::from_secs(60))),
            Duration::from_secs(45)
        );
        assert_eq!(
            write_budget(Some(Duration::from_secs(120))),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn backoff_grows_to_a_cap_with_jitter() {
        let idle: Vec<Duration> = (0..64).map(|_| backoff(0)).collect();
        assert!(idle
            .iter()
            .all(|wait| *wait >= POLL_INTERVAL / 2 && *wait <= POLL_INTERVAL));
        assert!(
            idle.iter().any(|wait| *wait != idle[0]),
            "idle waits are jittered: {idle:?}"
        );
        for failures in 1..10 {
            let wait = backoff(failures);
            assert!(wait <= MAX_BACKOFF, "{failures}: {wait:?}");
            assert!(wait >= POLL_INTERVAL, "{failures}: {wait:?}");
        }
        assert!(backoff(8) >= MAX_BACKOFF / 2);
    }
}
