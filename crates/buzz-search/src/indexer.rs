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
//! The indexes it writes are the writable generations recorded in Postgres
//! (`state IN ('active', 'building')`, see `buzz_db::search_index`), read at
//! the start of every pass. With no active generation recorded, the lease
//! holder adopts the index from before generations or records and creates the
//! first one, and it creates any recorded writable generation that does not
//! exist yet, as one an operator records with `buzz-admin search-index
//! replace`. An `active` index that is gone, or was created again without its
//! write alias, is never recreated or replaced automatically: the indexer
//! reports it (see [`UNAVAILABLE_GAUGE`]) and keeps the rows queued until an
//! operator replaces it. An unready or broken `building` generation is logged
//! and skipped for that pass so live indexing into `active` is never paused
//! or stopped.
//!
//! With [`Indexer::with_flags`], the lease holder reads three process-wide
//! flags at the start of every pass, so a change applies at the next pass
//! with no restart, and never to a pass already running. That is usually
//! within about 15 seconds (`PASS_DRAIN_BUDGET` plus `POLL_INTERVAL`), but
//! up to about 2 minutes when bulk requests in flight run to their write
//! budget (`BULK_TIMEOUT`) and the indexer then backs off from failures or
//! throttling (up to `MAX_BACKOFF`):
//!
//! | Flag | Default | Effect |
//! |------|---------|--------|
//! | `buzz.relay.search.indexer-workers` | `0` | A positive value lowers the drain workers, clamped to `1..=` the startup count; `0`, a negative value or no value means the startup count. |
//! | `buzz.relay.search.backfill-enabled` | `true` | `false` queues no backfill (into `active` or a `building` generation); queued rows, live changes and parked retries still drain. |
//! | `buzz.relay.search.indexer-enabled` | `true` | `false` sends nothing to the cluster: no index checks or creation, backfill, drain or parked retries. The lease is kept and the queue gauges keep reporting. |
//!
//! Until the flag provider has initialized (LaunchDarkly before its first
//! data arrives), the lease holder treats indexing as paused, since the
//! provider would answer with the defaults rather than the operator's
//! values; it starts on the first read that allows indexing. A provider that
//! panics leaves the settings last read in force for that pass, and a
//! panic before any read leaves indexing paused.
//!
//! The lease holder also measures how long a sample of new messages takes to
//! become searchable, refresh included (see the `visibility` module), and
//! runs the task of [`Indexer::with_lease_task`], which `indexer-enabled` does
//! not pause.

mod prepare;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use buzz_db::search_index::{IndexGeneration, IndexState, SearchIndexStore};
use buzz_db::search_outbox::{self, GenerationOutcome, SearchOutboxStore};
use buzz_db::{Db, DbError, SearchIndexerPool};
use tracing::{debug, error, info, warn};

use crate::opensearch::{SearchIndex, BULK_TIMEOUT};
use crate::SearchError;
use buzz_core::CommunityId;

mod visibility;

pub use visibility::{
    PROBE_DEADLINE, PROBE_SPACING, VISIBILITY_HISTOGRAM, VISIBILITY_PROBES_COUNTER,
};

/// Deployment-global advisory lock electing the indexing instance.
const INDEXER_LOCK_KEY: i64 = 0x4255_5A5A_5345_4152;

/// Default outbox rows per batch, and so documents per bulk request.
pub const DEFAULT_BATCH_SIZE: i64 = 2_000;

/// Maximum outbox rows per batch accepted from configuration.
pub const MAX_BATCH_SIZE: i64 = 10_000;

/// Parked rows retried per rate-limited retry pass, smaller than a normal
/// batch so parked retries never starve live writes.
const PARKED_BATCH_SIZE: i64 = 50;

/// Minimum wait before retrying parked rows, and between parked retry passes.
const PARKED_RETRY_INTERVAL: Duration = Duration::from_secs(60);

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

/// Gauge the indexer lease holder sets each pass to the count of unparked
/// `search_outbox` rows tagged for the `building` generation (`0` when no
/// build is running). Surfaces backlog accumulating while a `building`
/// generation is skipped (settling, backing off, or broken).
pub const BUILDING_OUTBOX_DEPTH_GAUGE: &str = "buzz_search_building_outbox_depth";

/// Counter of documents the indexer wrote (`op="write"`) to or removed
/// (`op="remove"`) from the `building` generation's index. It is apart from
/// `buzz_search_indexed_documents_total`, which counts the `active` generation
/// only, so summing that counter by `op` does not count a dual-written
/// document twice. It shows a blue/green build's write throughput.
pub const BUILDING_INDEXED_DOCUMENTS_COUNTER: &str = "buzz_search_building_indexed_documents_total";

/// The indexer flags' values for one pass, as the relay reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexerFlags {
    /// `buzz.relay.search.indexer-enabled`: `false` pauses all indexing.
    pub indexing: bool,
    /// `buzz.relay.search.backfill-enabled`: `false` pauses backfill.
    pub backfill: bool,
    /// `buzz.relay.search.indexer-workers`: a positive value lowers the
    /// drain workers below the startup count.
    pub workers: i64,
}

/// Reads [`IndexerFlags`] for the next pass, or `None` while the flag
/// provider has not initialized.
pub type IndexerFlagsGetter = Arc<dyn Fn() -> Option<IndexerFlags> + Send + Sync>;

/// Gauge the indexer lease holder sets every pass to the drain workers in
/// effect, after `buzz.relay.search.indexer-workers`. A relay that loses the lease sets
/// it to 0.
pub const WORKERS_GAUGE: &str = "buzz_search_indexer_workers";

/// Gauge the indexer lease holder sets every pass to 1 while
/// `buzz.relay.search.indexer-enabled` allows indexing and 0 while it pauses it. A
/// relay that loses the lease sets it to 0.
pub const INDEXER_ENABLED_GAUGE: &str = "buzz_search_indexer_enabled";

/// Gauge the indexer lease holder sets every pass to 1 while
/// `buzz.relay.search.backfill-enabled` allows backfill and 0 while it pauses it. A
/// relay that loses the lease sets it to 0.
pub const BACKFILL_ENABLED_GAUGE: &str = "buzz_search_backfill_enabled";

/// Gauge the indexer lease holder sets after every backfill step to the
/// backfill cursor, in Unix seconds: the creation time of the oldest message
/// queued so far in the community being backfilled. It falls toward that
/// community's oldest message, so its slope gives an ETA. It reads 0 once
/// the community's backfill completes, and on a relay that loses the lease.
pub const BACKFILL_CURSOR_GAUGE: &str = "buzz_search_backfill_cursor_timestamp";

/// Longest wait after repeated failures.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// Why a batch was not indexed. Its rows stay queued.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// Claiming, reading or completing the batch failed.
    #[error("outbox: {0}")]
    Outbox(#[from] DbError),
    /// A search index call failed: a write, or a lookup or change of the
    /// index or its aliases. Its kind names which.
    #[error("search index: {}", .0.kind())]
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

/// A generation a pass writes, and the client aimed at it.
#[derive(Clone)]
struct Target {
    generation: IndexGeneration,
    index: SearchIndex,
}

/// Per-generation backoff for `building` generations whose writes failed.
/// Deferring a failing `building` generation removes it from the active target
/// list and from `claim_batch_share_for`'s generation filter until its backoff
/// expires, so its generation-tagged retry rows cannot monopolize the queue
/// head or stall `active` indexing.
#[derive(Clone, Default)]
struct BuildingBackoff {
    inner: Arc<Mutex<HashMap<i64, BuildingBackoffEntry>>>,
}

#[derive(Debug, Clone, Copy)]
struct BuildingBackoffEntry {
    failures: u32,
    next_try: Instant,
}

impl BuildingBackoff {
    fn is_deferred(&self, generation: i64) -> bool {
        let now = Instant::now();
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&generation)
            .is_some_and(|entry| entry.next_try > now)
    }

    fn record_failure(&self, generation: i64) -> Duration {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let failures = map
            .get(&generation)
            .map_or(0, |entry| entry.failures)
            .saturating_add(1);
        let wait = backoff(failures);
        map.insert(
            generation,
            BuildingBackoffEntry {
                failures,
                next_try: Instant::now() + wait,
            },
        );
        wait
    }

    fn record_success(&self, generation: i64) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&generation);
    }

    fn retain_generations(&self, writable: &[IndexGeneration]) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|generation, _| {
            writable
                .iter()
                .any(|g| g.generation == *generation && g.state == IndexState::Building)
        });
    }

    fn clear(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn filter_targets(&self, targets: &[Target]) -> Vec<Target> {
        let now = Instant::now();
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        targets
            .iter()
            .filter(|t| {
                t.generation.state != IndexState::Building
                    || map
                        .get(&t.generation.generation)
                        .is_none_or(|entry| entry.next_try <= now)
            })
            .cloned()
            .collect()
    }
}

/// What one leader pass ended with.
enum PassOutcome {
    Idle,
    MoreWork,
    LeaseLost,
}

/// Shared handle to the leader's session advisory lock so `pass()` and
/// concurrent `drain_worker()` tasks can re-check liveness mid-pass. It also
/// owns the lease holder's visibility probe and task, which stop with the
/// lease.
#[derive(Clone)]
struct LeaseGuard {
    leader: Arc<tokio::sync::Mutex<buzz_db::SessionLeader>>,
    lost: Arc<AtomicBool>,
    probe: Arc<visibility::ProbeSlot>,
    task: Option<Arc<RunningTask>>,
}

/// Work that only the lease holder does, started anew each time a relay
/// acquires the lease, for [`Indexer::with_lease_task`].
pub type LeaseTask = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// A [`LeaseTask`] that is running, stopped when this is dropped.
struct RunningTask(tokio::task::AbortHandle);

impl Drop for RunningTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl LeaseGuard {
    /// The lease `leader` holds, which owns `probe` and starts `task`.
    fn new(
        leader: buzz_db::SessionLeader,
        probe: visibility::ProbeSlot,
        task: Option<&LeaseTask>,
    ) -> Self {
        Self {
            leader: Arc::new(tokio::sync::Mutex::new(leader)),
            lost: Arc::new(AtomicBool::new(false)),
            probe: Arc::new(probe),
            task: task.map(|task| Arc::new(RunningTask(tokio::spawn(task()).abort_handle()))),
        }
    }

    async fn is_live(&self) -> bool {
        if self.lost.load(Ordering::Relaxed) {
            return false;
        }
        let live = self.leader.lock().await.is_live().await;
        if !live {
            self.lost.store(true, Ordering::Relaxed);
            // The probe and the task stop now, not when the pass ends, and no
            // worker still running offers another probe.
            self.probe.close();
            if let Some(task) = &self.task {
                task.0.abort();
            }
        }
        live
    }

    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

/// The flags one leader pass runs under, read once at its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PassSettings {
    indexing: bool,
    backfill: bool,
    workers: usize,
}

impl PassSettings {
    /// Every flag at its default: indexing and backfill on, `workers` workers.
    fn defaults(workers: usize) -> Self {
        Self {
            indexing: true,
            backfill: true,
            workers,
        }
    }

    fn publish(self) {
        metrics::gauge!(WORKERS_GAUGE).set(self.workers as f64);
        metrics::gauge!(INDEXER_ENABLED_GAUGE).set(f64::from(u8::from(self.indexing)));
        metrics::gauge!(BACKFILL_ENABLED_GAUGE).set(f64::from(u8::from(self.backfill)));
    }
}

/// The drain workers a `buzz.relay.search.indexer-workers` value asks for under
/// `ceiling`: a positive value clamped to `1..=ceiling`, otherwise `ceiling`.
fn flag_workers(value: i64, ceiling: usize) -> usize {
    if value <= 0 {
        return ceiling;
    }
    usize::try_from(value).map_or(ceiling, |value| value.min(ceiling))
}

/// The relay's flag reader, for [`Indexer::with_flags`].
#[derive(Clone)]
struct FlagsReader(IndexerFlagsGetter);

impl std::fmt::Debug for FlagsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("IndexerFlags")
    }
}

/// The task for [`Indexer::with_lease_task`].
#[derive(Clone)]
struct LeaseTaskStarter(LeaseTask);

impl std::fmt::Debug for LeaseTaskStarter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LeaseTask")
    }
}

/// Moves queued events from `search_outbox` into a [`SearchIndex`].
#[derive(Debug, Clone)]
pub struct Indexer {
    db: Db,
    outbox: SearchOutboxStore,
    generations: SearchIndexStore,
    index: SearchIndex,
    batch_size: i64,
    parked_batch_size: i64,
    parked_retry_interval: Duration,
    backfill_bound: Option<i64>,
    workers: usize,
    new_index_settle: Duration,
    pass_drain_budget: Duration,
    probe_deadline: Duration,
    probe_spacing: Duration,
    published_parked: Arc<Mutex<HashSet<CommunityId>>>,
    leading: Arc<AtomicBool>,
    queue_gauges: crate::outbox_metrics::QueueGauges,
    flags: Option<FlagsReader>,
    lease_task: Option<LeaseTaskStarter>,
}

impl Indexer {
    /// An indexer reading the outbox from `db` and writing `index`. It takes
    /// the indexer lease on `db`'s writer pool, and runs every other query
    /// there too unless [`Indexer::with_pool`] gives it a pool of its own.
    pub fn new(db: Db, index: SearchIndex) -> Self {
        Self {
            outbox: db.search_outbox_store(),
            generations: db.search_index_store(),
            db,
            index,
            batch_size: DEFAULT_BATCH_SIZE,
            parked_batch_size: PARKED_BATCH_SIZE,
            parked_retry_interval: PARKED_RETRY_INTERVAL,
            backfill_bound: None,
            workers: 1,
            new_index_settle: NEW_INDEX_SETTLE,
            pass_drain_budget: PASS_DRAIN_BUDGET,
            probe_deadline: PROBE_DEADLINE,
            probe_spacing: PROBE_SPACING,
            published_parked: Arc::new(Mutex::new(HashSet::new())),
            leading: Arc::new(AtomicBool::new(false)),
            queue_gauges: Default::default(),
            flags: None,
            lease_task: None,
        }
    }

    /// Whether [`Indexer::run`] holds the indexer lease right now. The flag
    /// lags a lost lease by at most one pass.
    pub fn leading(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.leading)
    }

    /// The queue gauges, which publish only while [`Indexer::run`] holds the
    /// indexer lease: the relay samples the queue through them.
    pub fn queue_gauges(&self) -> crate::outbox_metrics::QueueGauges {
        self.queue_gauges.clone()
    }

    /// Leave a new index alone for `settle` after its creation, and wait as
    /// long before replacing one found missing, instead of
    /// [`NEW_INDEX_SETTLE`]. For tests on a cluster that needs no wait.
    pub fn with_new_index_settle(mut self, settle: Duration) -> Self {
        self.new_index_settle = settle;
        self
    }

    /// Run every query but the lease attempt on `pool`: claims, backfill,
    /// parked retries, generation reads and gauges. The lease attempt stays
    /// on the serving pool, since every relay retries it, and the connection
    /// that wins it leaves its pool, so only the lease holder connects here.
    /// Also runs the [`SearchIndexerPool::workers`] the pool was sized for,
    /// replacing any earlier [`Indexer::with_workers`].
    pub fn with_pool(mut self, pool: &SearchIndexerPool) -> Self {
        self.outbox = pool.search_outbox_store();
        self.generations = pool.search_index_store();
        self.workers = pool.workers();
        self
    }

    /// Run `workers` (at least one) batches at once when draining, of one
    /// community or several. This also bounds the bulk requests in flight.
    /// For an indexer without its own pool; [`Indexer::with_pool`] sets the
    /// workers from the pool. Under [`Indexer::with_flags`] it is the ceiling
    /// `buzz.relay.search.indexer-workers` can lower.
    pub fn with_workers(mut self, workers: usize) -> Self {
        self.workers = workers.max(1);
        self
    }

    /// Read the [`IndexerFlags`] from `flags` at the start of every pass of [`Indexer::run`]. Without it every flag keeps
    /// its default. The tool entry points ([`Indexer::backfill`],
    /// [`Indexer::drain`] and [`Indexer::retry_parked`]) never read them.
    pub fn with_flags(mut self, flags: IndexerFlagsGetter) -> Self {
        self.flags = Some(FlagsReader(flags));
        self
    }

    /// Start `task` each time [`Indexer::run`] acquires the lease, and stop it
    /// when the lease is lost or the indexer stops. It runs beside the indexer
    /// and keeps running while indexing is paused.
    pub fn with_lease_task(mut self, task: LeaseTask) -> Self {
        self.lease_task = Some(LeaseTaskStarter(task));
        self
    }

    /// The settings in force before any flag read: the defaults, but with
    /// [`Indexer::with_flags`] paused, so a provider that has never answered
    /// starts nothing.
    fn unread_settings(&self) -> PassSettings {
        PassSettings {
            indexing: self.flags.is_none(),
            ..PassSettings::defaults(self.workers)
        }
    }

    /// Read the flags for the next pass, log a change from `applied` and
    /// record it there, and publish the result's gauges.
    fn apply_settings(&self, applied: &mut PassSettings) -> PassSettings {
        let settings = self.pass_settings(*applied);
        if settings != *applied {
            info!(
                indexing = settings.indexing,
                backfill = settings.backfill,
                workers = settings.workers,
                previous_workers = applied.workers,
                ceiling = self.workers,
                "search indexer settings changed"
            );
            *applied = settings;
        }
        settings.publish();
        settings
    }

    /// The flags for the next pass. Indexing is paused while the provider
    /// has not initialized, because until then it answers with the declared
    /// defaults, not the operator's values. A panicking evaluator leaves
    /// `last`, the settings in force, unchanged.
    fn pass_settings(&self, last: PassSettings) -> PassSettings {
        let defaults = PassSettings::defaults(self.workers);
        let Some(FlagsReader(flags)) = &self.flags else {
            return defaults;
        };
        let read = std::panic::AssertUnwindSafe(|| {
            let Some(read) = flags() else {
                debug!("flag provider not initialized; search indexing stays paused");
                return PassSettings {
                    indexing: false,
                    ..defaults
                };
            };
            PassSettings {
                indexing: read.indexing,
                backfill: read.backfill,
                workers: flag_workers(read.workers, self.workers),
            }
        });
        std::panic::catch_unwind(read).unwrap_or_else(|_| {
            error!(
                indexing = last.indexing,
                "search indexer flag evaluation panicked; this pass keeps the settings in force"
            );
            last
        })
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
        self.backfill_bound = Some(rows);
        self
    }

    /// Stop claiming outbox batches `budget` into a leader pass, instead of
    /// after [`PASS_DRAIN_BUDGET`], and start the next pass.
    pub fn with_pass_drain_budget(mut self, budget: Duration) -> Self {
        self.pass_drain_budget = budget;
        self
    }

    /// Give up a visibility probe after `deadline`, instead of after
    /// [`PROBE_DEADLINE`]. For tests.
    pub fn with_visibility_probe_deadline(mut self, deadline: Duration) -> Self {
        self.probe_deadline = deadline;
        self
    }

    /// Start visibility probes at least `spacing`, plus jitter, apart,
    /// instead of [`PROBE_SPACING`]; zero lets a probe start as soon as the
    /// last one ends. For tests.
    pub fn with_visibility_probe_spacing(mut self, spacing: Duration) -> Self {
        self.probe_spacing = spacing;
        self
    }

    /// Queue backfill batches, one community at a time in turn, while the
    /// outbox holds fewer rows than the backfill bound. Returns the number of
    /// event keys queued: zero when every community's backfill is complete
    /// or the outbox is full.
    ///
    /// Call it only on the lease holder, as [`Indexer::run`] does, so a
    /// fleet queues each stored event once. Fills the recorded `building`
    /// generation if one exists, otherwise the `active` generation (adopting
    /// the index from before generations if none is recorded).
    pub async fn backfill(&self) -> Result<u64, IndexerError> {
        let targets = self.tool_targets().await?;
        let generation = targets
            .iter()
            .find(|t| t.generation.state == IndexState::Building)
            .or_else(|| {
                targets
                    .iter()
                    .find(|t| t.generation.state == IndexState::Active)
            })
            .map(|t| t.generation.generation)
            .ok_or_else(|| {
                SearchError::Engine("no writable search index generation is recorded".into())
            })?;
        self.backfill_into(generation, self.workers).await
    }

    /// Queue ceiling below which backfill adds more rows for `workers`.
    /// Defaults to four batches for one worker, or two batches per worker
    /// (whichever is larger) when multiple workers drain concurrently.
    fn effective_backfill_bound(&self, workers: usize) -> i64 {
        let base = self.backfill_bound.unwrap_or(4 * self.batch_size);
        if workers > 1 {
            base.max(2 * workers as i64 * self.batch_size)
        } else {
            base
        }
    }

    /// Backfill for a drain of `workers` workers.
    async fn backfill_into(&self, generation: i64, workers: usize) -> Result<u64, IndexerError> {
        let outbox = &self.outbox;
        let mut queued = 0u64;
        // With several workers, queue two batches per worker, so each has
        // full batches and the serial backfill runs less often.
        let bound = self.effective_backfill_bound(workers);
        while outbox.backfill_outbox_below(bound).await? {
            let Some(step) = outbox
                .backfill_step(self.batch_size, &[], generation)
                .await?
            else {
                break;
            };
            metrics::counter!("buzz_search_backfill_queued_total").increment(step.queued);
            let cursor = step.cursor.filter(|_| !step.completed);
            metrics::gauge!(BACKFILL_CURSOR_GAUGE)
                .set(cursor.map_or(0.0, |cursor| cursor.timestamp() as f64));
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
        let targets = self.tool_targets().await?;
        let building_backoff = BuildingBackoff::default();
        let (report, _) = self
            .drain_with_lease(None, &targets, &building_backoff, self.workers)
            .await?;
        Ok(report)
    }

    /// Drain the outbox into `targets` with `workers` workers. Under a lease,
    /// stop claiming once the pass drain budget is spent; the flag returned
    /// says so.
    async fn drain_with_lease(
        &self,
        lease: Option<&LeaseGuard>,
        targets: &[Target],
        building_backoff: &BuildingBackoff,
        workers: usize,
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
        if workers == 1 {
            let mut worker_report = DrainReport::default();
            let outcome = self
                .drain_worker(
                    &mut worker_report,
                    &stop,
                    lease,
                    targets,
                    building_backoff,
                    deadline,
                    &cut_short,
                    workers,
                )
                .await;
            keep(worker_report, outcome);
        } else {
            let mut running = tokio::task::JoinSet::new();
            for _ in 0..workers {
                let (indexer, stop, lease, targets, building_backoff, cut_short) = (
                    self.clone(),
                    Arc::clone(&stop),
                    lease.cloned(),
                    targets.to_vec(),
                    building_backoff.clone(),
                    Arc::clone(&cut_short),
                );
                running.spawn(async move {
                    let mut worker_report = DrainReport::default();
                    let outcome = indexer
                        .drain_worker(
                            &mut worker_report,
                            &stop,
                            lease.as_ref(),
                            &targets,
                            &building_backoff,
                            deadline,
                            &cut_short,
                            workers,
                        )
                        .await;
                    (worker_report, outcome)
                });
            }
            while let Some(joined) = running.join_next().await {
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
                    workers,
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
                    workers,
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
        let targets = self.tool_targets().await?;
        let building_backoff = BuildingBackoff::default();
        self.retry_parked_limit(self.parked_batch_size, &targets, &building_backoff)
            .await
    }

    async fn retry_parked_limit(
        &self,
        limit: i64,
        targets: &[Target],
        building_backoff: &BuildingBackoff,
    ) -> Result<DrainReport, IndexerError> {
        let active_targets = building_backoff.filter_targets(targets);
        let writable_gens: Vec<i64> = active_targets
            .iter()
            .map(|t| t.generation.generation)
            .collect();
        let Some(batch) = self
            .outbox
            .claim_parked_batch_for(limit, self.parked_retry_interval, &[], &writable_gens)
            .await?
        else {
            return Ok(DrainReport::default());
        };
        let mut report = DrainReport::default();
        let outcome = self
            .apply_batch(
                batch,
                &mut report,
                None,
                &active_targets,
                building_backoff,
                None,
            )
            .await;
        self.publish_parked_counts().await;
        match outcome? {
            BatchOutcome::Continue | BatchOutcome::SkipCommunity => Ok(report),
            BatchOutcome::Failed(error) => Err(error.into()),
        }
    }

    /// One of `workers` workers' share of a drain. It claims no batch after
    /// `deadline`, setting `cut_short` instead.
    #[allow(clippy::too_many_arguments)]
    async fn drain_worker(
        &self,
        report: &mut DrainReport,
        stop: &AtomicBool,
        lease: Option<&LeaseGuard>,
        targets: &[Target],
        building_backoff: &BuildingBackoff,
        deadline: Option<Instant>,
        cut_short: &AtomicBool,
        workers: usize,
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
            let active_targets = building_backoff.filter_targets(targets);
            let writable_gens: Vec<i64> = active_targets
                .iter()
                .map(|t| t.generation.generation)
                .collect();
            let Some(batch) = self
                .outbox
                .claim_batch_share_for(self.batch_size, &skipped, workers, &writable_gens)
                .await?
            else {
                break;
            };
            let community = batch.community();
            match self
                .apply_batch(
                    batch,
                    report,
                    Some(stop),
                    &active_targets,
                    building_backoff,
                    lease,
                )
                .await?
            {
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

    /// Write one claimed batch to every target generation concurrently (each
    /// within the batch's write budget), settle its outbox rows per
    /// generation (splitting on divergence, narrowing to newly writable
    /// generations, and clearing parked rows per generation), and update
    /// metrics. Under a `lease`, once the batch has committed, offer its
    /// visibility probe the batch's first new message if the active
    /// generation took it.
    async fn apply_batch(
        &self,
        batch: search_outbox::SearchOutboxBatch,
        report: &mut DrainReport,
        stop: Option<&AtomicBool>,
        targets: &[Target],
        building_backoff: &BuildingBackoff,
        lease: Option<&LeaseGuard>,
    ) -> Result<BatchOutcome, IndexerError> {
        let community = batch.community();
        if batch.is_empty() {
            batch.complete_for_generations(&[]).await?;
            return Ok(BatchOutcome::Continue);
        }
        let budget = write_budget(batch.idle_limit);
        let probe = lease.map(|lease| &lease.probe);
        let candidate = probe.and_then(|_| batch.new_messages().first().copied());
        let mut sample = None;

        // One target's planned write and its result.
        struct TargetWriteResult {
            generation: i64,
            is_active: bool,
            index_name: String,
            doc_ids: Vec<[u8; 32]>,
            removed_ids: Vec<[u8; 32]>,
            result: Result<crate::opensearch::BulkOutcome, SearchError>,
        }

        let results: Vec<TargetWriteResult> =
            if targets.len() == 1 && batch.all_target(targets[0].generation.generation) {
                // Fast path: single writable generation and every row targets it.
                let target = &targets[0];
                let result = target
                    .index
                    .write_within(
                        community,
                        &batch.documents,
                        &batch.removed,
                        batch.version,
                        budget,
                    )
                    .await;
                vec![TargetWriteResult {
                    generation: target.generation.generation,
                    is_active: target.generation.state == IndexState::Active,
                    index_name: target.index.index_name().to_owned(),
                    doc_ids: batch.documents.iter().map(|doc| doc.event_id).collect(),
                    removed_ids: batch.removed.clone(),
                    result,
                }]
            } else {
                let mut planned = Vec::with_capacity(targets.len());
                for target in targets {
                    let (docs, removed) = batch.targets_for(target.generation.generation);
                    if docs.is_empty() && removed.is_empty() {
                        continue;
                    }
                    planned.push((target, docs, removed));
                }
                if planned.len() <= 1 {
                    let mut out = Vec::with_capacity(planned.len());
                    for (target, docs, removed) in planned {
                        let result = target
                            .index
                            .write_within(community, &docs, &removed, batch.version, budget)
                            .await;
                        out.push(TargetWriteResult {
                            generation: target.generation.generation,
                            is_active: target.generation.state == IndexState::Active,
                            index_name: target.index.index_name().to_owned(),
                            doc_ids: docs.iter().map(|doc| doc.event_id).collect(),
                            removed_ids: removed,
                            result,
                        });
                    }
                    out
                } else {
                    // Fan out concurrently to every target generation, each within
                    // the batch's write budget.
                    let mut writes = tokio::task::JoinSet::new();
                    let version = batch.version;
                    for (order, (target, docs, removed)) in planned.into_iter().enumerate() {
                        let index = target.index.clone();
                        let generation = target.generation.generation;
                        let is_active = target.generation.state == IndexState::Active;
                        let index_name = target.index.index_name().to_owned();
                        writes.spawn(async move {
                            let result = index
                                .write_within(community, &docs, &removed, version, budget)
                                .await;
                            (
                                order,
                                TargetWriteResult {
                                    generation,
                                    is_active,
                                    index_name,
                                    doc_ids: docs.iter().map(|doc| doc.event_id).collect(),
                                    removed_ids: removed,
                                    result,
                                },
                            )
                        });
                    }
                    let mut ordered = Vec::new();
                    while let Some(joined) = writes.join_next().await {
                        match joined {
                            Ok(item) => ordered.push(item),
                            Err(error) => {
                                return Err(SearchError::Engine(format!(
                                    "indexer fan-out write task ended: {error}"
                                ))
                                .into());
                            }
                        }
                    }
                    ordered.sort_by_key(|(order, _)| *order);
                    ordered.into_iter().map(|(_, item)| item).collect()
                }
            };

        let any_ok = results.iter().any(|r| r.result.is_ok());
        if !any_ok {
            // Every target in this batch failed with a whole-request error.
            let any_active = results.iter().any(|r| r.is_active);
            let any_rejected = results
                .iter()
                .any(|r| matches!(r.result, Err(SearchError::Rejected(_))));
            if !any_active {
                // Only `building` target(s) were in this batch: back them off
                // independently and keep draining `active` without failing the
                // pass or skipping the community.
                let mut gen_outcomes = Vec::with_capacity(results.len());
                for item in results {
                    let total_items = item.doc_ids.len() + item.removed_ids.len();
                    report.failed += total_items as u64;
                    let wait = building_backoff.record_failure(item.generation);
                    if let Err(error) = item.result {
                        if matches!(error, SearchError::Rejected(_)) {
                            metrics::counter!("buzz_search_index_rejected_total")
                                .increment(total_items as u64);
                        }
                        warn!(
                            %community,
                            generation = item.generation,
                            index = %item.index_name,
                            items = total_items,
                            backoff_ms = wait.as_millis() as u64,
                            error = %error.kind(),
                            "building search index write failed; deferring it so active indexing continues"
                        );
                    }
                    let mut all = item.doc_ids;
                    all.extend(item.removed_ids);
                    gen_outcomes.push(GenerationOutcome {
                        generation: item.generation,
                        retry: all,
                        park: Vec::new(),
                    });
                }
                if batch.is_parked() && any_rejected {
                    batch.complete_for_generations(&gen_outcomes).await?;
                }
                return Ok(BatchOutcome::Continue);
            }
            let mut active_non_rejected_error: Option<SearchError> = None;
            if any_rejected {
                let mut gen_outcomes = Vec::with_capacity(results.len());
                for item in results {
                    let total_items = item.doc_ids.len() + item.removed_ids.len();
                    if let Err(error) = item.result {
                        match error {
                            SearchError::Rejected(_) => {
                                warn!(
                                    %community,
                                    generation = item.generation,
                                    index = %item.index_name,
                                    items = total_items,
                                    error = %error.kind(),
                                    "search index rejected a batch; its rows stay queued"
                                );
                                metrics::counter!("buzz_search_index_rejected_total")
                                    .increment(total_items as u64);
                                if !item.is_active {
                                    building_backoff.record_failure(item.generation);
                                }
                            }
                            other if !item.is_active => {
                                // Isolate building failures from active: back
                                // off building independently so active's
                                // whole-request rejection only skips this
                                // community instead of backing off the whole
                                // drain.
                                report.failed += total_items as u64;
                                let wait = building_backoff.record_failure(item.generation);
                                warn!(
                                    %community,
                                    generation = item.generation,
                                    index = %item.index_name,
                                    items = total_items,
                                    backoff_ms = wait.as_millis() as u64,
                                    error = %other.kind(),
                                    "building search index write failed; deferring it so active indexing continues"
                                );
                            }
                            other => {
                                // Preserve an active non-rejected failure (e.g.
                                // transport/503) so the worker backs off rather
                                // than treating mixed errors as a pure
                                // rejection.
                                active_non_rejected_error.get_or_insert(other);
                            }
                        }
                    }
                    let mut all = item.doc_ids;
                    all.extend(item.removed_ids);
                    gen_outcomes.push(GenerationOutcome {
                        generation: item.generation,
                        retry: all,
                        park: Vec::new(),
                    });
                }
                if let Some(error) = active_non_rejected_error {
                    return Err(error.into());
                }
                if batch.is_parked() {
                    batch.complete_for_generations(&gen_outcomes).await?;
                }
                return Ok(BatchOutcome::SkipCommunity);
            }
            // Non-rejected whole-request error on every target (including
            // active): roll back and return the first error so the worker backs
            // off.
            for item in results {
                if let Err(error) = item.result {
                    return Err(error.into());
                }
            }
            // Unreachable when results is non-empty, safe when empty.
            batch.complete_for_generations(&[]).await?;
            return Ok(BatchOutcome::Continue);
        }

        // At least one target returned a BulkOutcome: settle per generation so
        // succeeded generations are not rewritten on retry.
        let mut gen_outcomes = Vec::with_capacity(results.len());
        let mut total_written = 0u64;
        let mut total_removed = 0u64;
        let mut active_written = 0u64;
        let mut active_removed = 0u64;
        let mut building_written = 0u64;
        let mut building_removed = 0u64;
        let mut total_failed = 0u64;
        let mut total_parked = 0u64;
        let mut any_throttled = false;
        let mut active_rejected_request = false;
        let mut first_active_failure: Option<SearchError> = None;
        let mut failed_building: Vec<(i64, String, String)> = Vec::new();
        let mut succeeded_building: Vec<i64> = Vec::new();

        for item in results {
            match item.result {
                Ok(outcome) => {
                    let written = item
                        .doc_ids
                        .iter()
                        .filter(|id| !outcome.failed.contains(id) && !outcome.rejected.contains(id))
                        .count() as u64;
                    let removed = item
                        .removed_ids
                        .iter()
                        .filter(|id| !outcome.failed.contains(id) && !outcome.rejected.contains(id))
                        .count() as u64;
                    total_written += written;
                    total_removed += removed;
                    if item.is_active {
                        active_written += written;
                        active_removed += removed;
                    } else {
                        building_written += written;
                        building_removed += removed;
                    }
                    total_failed += outcome.failed.len() as u64;
                    total_parked += outcome.rejected.len() as u64;

                    let reason = outcome.reason.as_deref().unwrap_or("unknown");
                    if !outcome.rejected.is_empty() {
                        let rejected_reason = outcome.rejected_reason.as_deref().unwrap_or(reason);
                        let sample_event_id = hex::encode(outcome.rejected[0]);
                        warn!(
                            %community,
                            generation = item.generation,
                            index = %item.index_name,
                            items = outcome.rejected.len(),
                            reason = rejected_reason,
                            sample_event_id,
                            "search index rejected documents; their rows were parked"
                        );
                        metrics::counter!("buzz_search_index_rejected_total")
                            .increment(outcome.rejected.len() as u64);
                    }
                    if outcome.misrouted > 0 {
                        warn!(
                            %community,
                            generation = item.generation,
                            items = outcome.misrouted,
                            index = %item.index_name,
                            "search index acknowledged writes in another index; their rows stay queued"
                        );
                        metrics::counter!("buzz_search_index_misrouted_total")
                            .increment(outcome.misrouted as u64);
                    }
                    if outcome.conflicts > 0 {
                        error!(
                            %community,
                            generation = item.generation,
                            index = %item.index_name,
                            items = outcome.conflicts,
                            "search index holds a newer version than the batch writing it; the version sequence went back; its rows stay queued"
                        );
                        metrics::counter!("buzz_search_index_version_conflicts_total")
                            .increment(outcome.conflicts as u64);
                    }
                    if let Some(message) = candidate.filter(|message| {
                        item.is_active
                            && item.doc_ids.contains(&message.event_id)
                            && !outcome.failed.contains(&message.event_id)
                            && !outcome.rejected.contains(&message.event_id)
                    }) {
                        sample = targets
                            .iter()
                            .find(|t| t.generation.generation == item.generation)
                            .map(|t| (t.index.clone(), item.generation, message));
                    }
                    if outcome.throttled {
                        any_throttled = true;
                    } else if !outcome.failed.is_empty() {
                        let msg = format!("{} bulk items failed ({reason})", outcome.failed.len());
                        if item.is_active {
                            first_active_failure.get_or_insert_with(|| SearchError::Engine(msg));
                        } else {
                            failed_building.push((item.generation, item.index_name.clone(), msg));
                        }
                    } else if !item.is_active {
                        succeeded_building.push(item.generation);
                    }
                    gen_outcomes.push(GenerationOutcome {
                        generation: item.generation,
                        retry: outcome.failed,
                        park: outcome.rejected,
                    });
                }
                Err(error @ SearchError::Rejected(_)) => {
                    let total_items = item.doc_ids.len() + item.removed_ids.len();
                    warn!(
                        %community,
                        generation = item.generation,
                        index = %item.index_name,
                        items = total_items,
                        error = %error.kind(),
                        "search index rejected a batch; its rows stay queued for this generation"
                    );
                    metrics::counter!("buzz_search_index_rejected_total")
                        .increment(total_items as u64);
                    if item.is_active {
                        active_rejected_request = true;
                    } else {
                        failed_building.push((
                            item.generation,
                            item.index_name.clone(),
                            error.kind().to_owned(),
                        ));
                    }
                    total_failed += total_items as u64;
                    let mut all = item.doc_ids;
                    all.extend(item.removed_ids);
                    gen_outcomes.push(GenerationOutcome {
                        generation: item.generation,
                        retry: all,
                        park: Vec::new(),
                    });
                }
                Err(error) => {
                    let total_items = item.doc_ids.len() + item.removed_ids.len();
                    total_failed += total_items as u64;
                    if item.is_active {
                        first_active_failure.get_or_insert(error);
                    } else {
                        failed_building.push((
                            item.generation,
                            item.index_name.clone(),
                            error.kind().to_owned(),
                        ));
                    }
                    let mut all = item.doc_ids;
                    all.extend(item.removed_ids);
                    gen_outcomes.push(GenerationOutcome {
                        generation: item.generation,
                        retry: all,
                        park: Vec::new(),
                    });
                }
            }
        }

        batch.complete_for_generations(&gen_outcomes).await?;
        if let (Some(probe), Some((index, generation, message))) = (probe, sample) {
            probe.offer(index, generation, community, message);
        }
        // Count each generation on its own counter so throughput metrics do not
        // double while a building generation is dual-written.
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "write")
            .increment(active_written);
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "remove")
            .increment(active_removed);
        metrics::counter!(BUILDING_INDEXED_DOCUMENTS_COUNTER, "op" => "write")
            .increment(building_written);
        metrics::counter!(BUILDING_INDEXED_DOCUMENTS_COUNTER, "op" => "remove")
            .increment(building_removed);
        report.batches += 1;
        report.written += total_written;
        report.removed += total_removed;
        report.failed += total_failed;
        report.parked += total_parked;

        for generation in succeeded_building {
            building_backoff.record_success(generation);
        }
        if !any_throttled {
            for (generation, index_name, reason) in failed_building {
                let wait = building_backoff.record_failure(generation);
                warn!(
                    %community,
                    generation,
                    index = %index_name,
                    backoff_ms = wait.as_millis() as u64,
                    reason,
                    "building search index write failed; deferring it so active indexing continues"
                );
            }
        }

        if any_throttled {
            // Intentional: both active and building share one OpenSearch
            // cluster, so a throttle from either pauses all workers to let the
            // cluster recover rather than piling more load onto it.
            if let Some(stop) = stop {
                stop.store(true, Ordering::Relaxed);
            }
            return Err(IndexerError::Throttled);
        }
        if let Some(error) = first_active_failure {
            return Ok(BatchOutcome::Failed(error));
        }
        if active_rejected_request {
            return Ok(BatchOutcome::SkipCommunity);
        }
        Ok(BatchOutcome::Continue)
    }

    /// Set `buzz_search_outbox_parked` for communities with parked rows and
    /// reset to 0 any community whose parked rows have cleared (including
    /// deleted communities).
    async fn publish_parked_counts(&self) {
        match self.outbox.parked_counts().await {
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
        metrics::gauge!(BUILDING_OUTBOX_DEPTH_GAUGE).set(0.0);
        metrics::gauge!(WORKERS_GAUGE).set(0.0);
        metrics::gauge!(INDEXER_ENABLED_GAUGE).set(0.0);
        metrics::gauge!(BACKFILL_ENABLED_GAUGE).set(0.0);
        metrics::gauge!(BACKFILL_CURSOR_GAUGE).set(0.0);
        self.queue_gauges.stand_down();
    }

    /// Keep the lease holder's gauges over the queue reporting while
    /// `buzz.relay.search.indexer-enabled` pauses indexing, from Postgres alone. The
    /// index is not checked, so [`UNAVAILABLE_GAUGE`] reads 0, as on a relay
    /// without the lease.
    async fn publish_paused_gauges(&self) {
        metrics::gauge!(UNAVAILABLE_GAUGE).set(0.0);
        self.publish_backfill_progress().await;
        self.publish_building_outbox_depth().await;
        self.publish_parked_counts().await;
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
    /// progress of the `building` generation while one exists, otherwise the
    /// `active` generation (every community when none is recorded): on taking
    /// the lease, after clearing progress, and after every backfill.
    async fn publish_backfill_progress(&self) {
        let remaining = match self.generations.writable().await {
            // Generation numbers start at 1, so no progress counts for 0.
            Ok(writable) => {
                let target_generation = writable
                    .iter()
                    .find(|g| g.state == IndexState::Building)
                    .or_else(|| writable.iter().find(|g| g.state == IndexState::Active))
                    .map_or(0, |g| g.generation);
                self.outbox.backfill_remaining(target_generation).await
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

    /// Set [`BUILDING_OUTBOX_DEPTH_GAUGE`] from the count of unparked outbox
    /// rows tagged for the `building` generation, or `0` when no build exists.
    async fn publish_building_outbox_depth(&self) {
        let depth = match self.generations.writable().await {
            Ok(writable) => {
                if let Some(building) = writable.iter().find(|g| g.state == IndexState::Building) {
                    self.outbox
                        .generation_queued_count(building.generation)
                        .await
                } else {
                    Ok(0)
                }
            }
            Err(error) => Err(error),
        };
        match depth {
            Ok(depth) => metrics::gauge!(BUILDING_OUTBOX_DEPTH_GAUGE).set(depth as f64),
            Err(error) => warn!(%error, "could not read building search outbox depth"),
        }
    }

    /// One leader pass: make sure every writable recorded index exists, top
    /// the outbox up with backfill, then drain. Checking the indexes every
    /// pass (one request per writable index when its write alias is in place)
    /// notices an index that went away, and creating them here rather than at
    /// startup means an unreachable cluster never delays serving. Backfilling
    /// before draining keeps it going while a rejected batch's rows stay
    /// queued. Returns whether backfill queued anything, parked rows cleared
    /// or the drain ran out of budget, in which case the next pass should
    /// follow at once.
    ///
    /// `settled` names the generations this lease holder has made sure are at
    /// least the settle time old. `settings` fixes the workers and whether to
    /// backfill for the whole pass.
    async fn pass(
        &self,
        lease: &LeaseGuard,
        settled: &mut HashSet<i64>,
        building_backoff: &BuildingBackoff,
        last_parked_retry: &mut Option<Instant>,
        parked_recovering: &mut bool,
        settings: PassSettings,
    ) -> Result<PassOutcome, IndexerError> {
        let targets = match self.prepare(lease, settled, building_backoff).await? {
            Ok(targets) => targets,
            Err(outcome) => return Ok(outcome),
        };
        let active_generation = targets
            .iter()
            .find(|t| t.generation.state == IndexState::Active)
            .map(|t| t.generation.generation)
            .ok_or_else(|| {
                SearchError::Engine("no active search index generation prepared".into())
            })?;
        // After a promote or replace, a probe of the old index measures an
        // index searches no longer read.
        lease.probe.keep_generation(active_generation);
        // Backfill the settled `building` generation when present; otherwise
        // `active`. If a `building` generation exists in Postgres but is still
        // settling (omitted from `targets`), `search_backfill::step`'s
        // transaction fence sees `building != active` and does nothing.
        let backfill_generation = targets
            .iter()
            .find(|t| t.generation.state == IndexState::Building)
            .map(|t| t.generation.generation)
            .unwrap_or(active_generation);
        let backfilled = if settings.backfill {
            self.backfill_into(backfill_generation, settings.workers)
                .await?
        } else {
            // Paused: the stored progress, which no step advances, keeps
            // reporting what is left.
            self.publish_backfill_progress().await;
            0
        };
        let drained = self
            .drain_with_lease(Some(lease), &targets, building_backoff, settings.workers)
            .await;
        if lease.is_lost() {
            return Ok(PassOutcome::LeaseLost);
        }
        self.publish_building_outbox_depth().await;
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
            match self
                .retry_parked_limit(limit, &targets, building_backoff)
                .await
            {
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
    ///
    /// While `buzz.relay.search.indexer-enabled` pauses indexing, or the flag provider
    /// has not initialized, the lease holder keeps the lease, checks it and
    /// the flags every poll interval, and only publishes its queue gauges.
    pub async fn run(self) {
        tokio::time::sleep(POLL_INTERVAL.mul_f64(rand::random::<f64>())).await;
        let mut applied = self.unread_settings();
        let mut leader: Option<LeaseGuard> = None;
        let mut settled: HashSet<i64> = HashSet::new();
        let building_backoff = BuildingBackoff::default();
        let mut last_parked_retry: Option<Instant> = None;
        let mut parked_recovering = false;
        let mut failures = 0u32;
        let mut throttled = 0u32;
        loop {
            if let Some(guard) = leader.as_ref() {
                if !guard.is_live().await {
                    warn!("search indexer lease session lost; re-electing");
                    leader = None;
                    settled.clear();
                    building_backoff.clear();
                    parked_recovering = false;
                    self.clear_lease_gauges();
                    self.leading.store(false, Ordering::Relaxed);
                }
            }
            if leader.is_none() {
                // On the serving pool, not the indexer's: see `with_pool`.
                match self.db.try_lock_session_leader(INDEXER_LOCK_KEY).await {
                    Ok(Some(acquired)) => {
                        info!("acquired the search indexer lease");
                        leader = Some(LeaseGuard::new(
                            acquired,
                            visibility::ProbeSlot::new(self.probe_deadline, self.probe_spacing),
                            self.lease_task.as_ref().map(|LeaseTaskStarter(task)| task),
                        ));
                        self.queue_gauges.lead();
                        self.leading.store(true, Ordering::Relaxed);
                        settled.clear();
                        building_backoff.clear();
                        last_parked_retry = None;
                        parked_recovering = false;
                        failures = 0;
                        self.publish_backfill_progress().await;
                        self.publish_building_outbox_depth().await;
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
                let settings = self.apply_settings(&mut applied);
                let outcome = if settings.indexing {
                    self.pass(
                        guard,
                        &mut settled,
                        &building_backoff,
                        &mut last_parked_retry,
                        &mut parked_recovering,
                        settings,
                    )
                    .await
                } else {
                    // A probe would record a sample the pause is not part of.
                    guard.probe.abort();
                    self.publish_paused_gauges().await;
                    Ok(PassOutcome::Idle)
                };
                match outcome {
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
                        settled.clear();
                        building_backoff.clear();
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

    /// The relay sizes the pool and the workers from one number.
    /// Mutation: drop the workers line in `with_pool` → RED.
    #[tokio::test]
    async fn an_indexer_runs_the_workers_its_pool_was_sized_for() {
        let url = "postgres://u@127.0.0.1:1/db";
        let db = Db::from_pool(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy(url)
                .expect("lazy pool"),
        );
        let index = SearchIndex::new(&crate::opensearch::OpenSearchConfig {
            url: "http://127.0.0.1:1".into(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        })
        .expect("client");
        let pool = SearchIndexerPool::connect(
            &buzz_db::DbConfig {
                database_url: url.into(),
                ..buzz_db::DbConfig::default()
            },
            5,
        )
        .expect("indexer pool");
        let indexer = Indexer::new(db, index).with_workers(1).with_pool(&pool);
        assert_eq!((indexer.workers, pool.pool_stats().max), (5, 7));
    }

    #[tokio::test]
    async fn backfill_bound_scales_with_batch_size_and_workers() {
        let url = "postgres://u@127.0.0.1:1/db";
        let db = Db::from_pool(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy(url)
                .expect("lazy pool"),
        );
        let index = SearchIndex::new(&crate::opensearch::OpenSearchConfig {
            url: "http://127.0.0.1:1".into(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "test-".into(),
            index_settings: Default::default(),
        })
        .expect("client");
        let default_indexer = Indexer::new(db.clone(), index.clone());
        assert_eq!(default_indexer.batch_size, DEFAULT_BATCH_SIZE);
        assert_eq!(default_indexer.effective_backfill_bound(1), 8_000);
        assert_eq!(default_indexer.effective_backfill_bound(4), 16_000);

        let smaller_batch = Indexer::new(db.clone(), index.clone()).with_batch_size(500);
        assert_eq!(smaller_batch.effective_backfill_bound(1), 2_000);
        assert_eq!(smaller_batch.effective_backfill_bound(4), 4_000);

        let explicit = Indexer::new(db, index)
            .with_batch_size(2_000)
            .with_backfill_bound(500);
        assert_eq!(explicit.effective_backfill_bound(1), 500);
        assert_eq!(explicit.effective_backfill_bound(4), 16_000);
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

    #[test]
    fn the_workers_flag_only_lowers_the_startup_count() {
        // (flag value, startup count, workers in effect)
        let rows = [
            (0, 8, 8),
            (-3, 8, 8),
            (1, 8, 1),
            (3, 8, 3),
            (8, 8, 8),
            (500, 8, 8),
            (i64::MAX, 8, 8),
            (2, 1, 1),
        ];
        for (value, ceiling, workers) in rows {
            assert_eq!(
                flag_workers(value, ceiling),
                workers,
                "{value} under {ceiling}"
            );
        }
    }

    /// Flags that pause everything and ask for one worker, or panic.
    fn flags(panics: bool) -> IndexerFlagsGetter {
        Arc::new(move || {
            assert!(!panics, "injected evaluation panic");
            Some(IndexerFlags {
                indexing: false,
                backfill: false,
                workers: 1,
            })
        })
    }

    #[tokio::test]
    async fn pass_settings_follow_the_flags_and_a_panic_keeps_the_last() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .expect("lazy pool");
        let index = SearchIndex::new(&crate::opensearch::OpenSearchConfig {
            url: "http://localhost:9200".into(),
            basic_auth: None,
            aws_sigv4: None,
            index_prefix: "unused-".into(),
            index_settings: Default::default(),
        })
        .expect("client");
        let indexer = Indexer::new(Db::from_pool(pool), index).with_workers(4);
        let defaults = PassSettings::defaults(4);
        assert_eq!(indexer.pass_settings(defaults), defaults, "no flags");
        let flagged = indexer.clone().with_flags(flags(false));
        assert_eq!(
            flagged.pass_settings(defaults),
            PassSettings {
                indexing: false,
                backfill: false,
                workers: 1
            }
        );
        let panicking = indexer.with_flags(flags(true));
        assert_eq!(panicking.pass_settings(defaults), defaults, "a panic");
        // A panic on the first read, before any value was read, starts
        // nothing.
        let unread = panicking.unread_settings();
        assert!(!unread.indexing);
        assert_eq!(panicking.pass_settings(unread), unread, "a first panic");
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    /// The lease task stops as soon as one worker finds the lease lost, while
    /// another still holds the lease guard for a slow write.
    /// Mutation: drop the abort in `LeaseGuard::is_live` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_lease_task_stops_while_a_worker_still_holds_the_lease() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL").expect("BUZZ_TEST_DATABASE_URL");
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        // A key of its own, so that ending its session ends no other.
        let key: i64 = rand::random();
        let leader = Db::from_pool(pool.clone())
            .try_lock_session_leader(key)
            .await
            .expect("lock")
            .expect("the lease is free");
        // Dropped with the task's future, which closes the channel.
        let (running, stopped) = tokio::sync::oneshot::channel::<()>();
        let running = Mutex::new(Some(running));
        let task: LeaseTask = Arc::new(move || {
            let running = running.lock().expect("lock").take();
            Box::pin(async move {
                let _running = running;
                std::future::pending::<()>().await
            })
        });
        let probe = visibility::ProbeSlot::new(Duration::from_secs(1), Duration::from_secs(1));
        let lease = LeaseGuard::new(leader, probe, Some(&task));
        let busy_worker = lease.clone();
        assert!(lease.is_live().await);

        // pg_locks shows a bigint key as its high and low halves. This waits
        // up to five seconds for the session to end.
        let ended: i64 = sqlx::query_scalar(
            "SELECT count(*) FILTER (WHERE pg_terminate_backend(pid, 5000)) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
               AND ((classid::bigint << 32) | objid::bigint) = $1",
        )
        .bind(key)
        .fetch_one(&pool)
        .await
        .expect("end the lease session");
        assert_eq!(ended, 1);
        assert!(!lease.is_live().await);
        tokio::time::timeout(Duration::from_secs(5), stopped)
            .await
            .expect("the task stops while a worker holds the lease")
            .expect_err("nothing is sent");
        drop(busy_worker);
    }
}
