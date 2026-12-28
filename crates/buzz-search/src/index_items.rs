//! The handler for `search.index` items of the generic outbox: it writes the
//! item's event to the search index, or removes it when it is gone.
//!
//! The generic worker calls a handler once per item, but the index wants bulk
//! requests. [`SearchItemHandler`] therefore sends each call to a flush task
//! that gathers items for a moment, groups them by community, and writes one
//! request per community and generation. A call the worker abandons at its
//! lease deadline only loses its answer: the write is idempotent (external
//! versions) and the item is claimed again.
//!
//! Ordering is the legacy indexer's, shared with it (see
//! `buzz_db::search_outbox::IndexWrite`): partition locks, then the event is
//! read, then a version is taken from `search_index_version`. Outcomes:
//!
//! - **Done**: every target the item asks for holds the event.
//! - **Fail**: some index refused this document for good (a per-item 400 or
//!   413), or the payload is malformed. Each refusal also parks a legacy
//!   `search_outbox` row tagged with the generation that refused, in the
//!   write's transaction, as the legacy indexer does: its parked retry tries
//!   the document again, and `promote` will not promote a `building`
//!   generation with parked rows unless the operator skips that check.
//! - **Defer**: everything else, so nothing that can heal ever fails an item:
//!   an engine outage, throttling, a conflict, a request refused as a whole, an
//!   index that is missing or of a mapping this build cannot write, a busy
//!   partition, a fenced community, a database error. A deferral keeps the
//!   attempt, and its delay grows with how long the item has waited.
//!
//! An untagged item writes every writable generation, and each generation
//! settles on its own. While the `active` one is not written the item defers
//! whole. Once it is, the item ends (done, or failed if any generation refused
//! the document), and every other generation that missed the event for a
//! transient reason (failed, still settling, or not writable by this build)
//! gets an item tagged with it, queued in the transaction that holds the locks.
//! A failing `building` index never holds up `active`, a refusal is never
//! hidden behind another generation's success, and no write is lost. Items of
//! one flush share one follow-up per generation and event. An item that no
//! generation this build can write decides (its tag, or `active` for an
//! untagged one) defers before the write takes locks or reads events.
//!
//! The handler answers inside its worker's deadline: a call waits for its
//! flush for at most [`Config::with_lease`]'s share of the lease and defers
//! instead, and a flush skips calls whose handler has already given up. The
//! worker's own deadline starts before its claim, so [`policy`] also makes a
//! handler it abandons defer, not retry. The
//! indexing flags of the legacy indexer apply too: no engine call is made
//! while indexing is paused or the flag provider has not initialized, and
//! `buzz.relay.search.indexer-workers` caps the communities written at once.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::search_index::{IndexGeneration, IndexState, SearchIndexStore};
use buzz_db::search_outbox::{
    generation_states, FollowUp, IndexRequest, IndexWrite, SearchDocument, SearchOutboxStore,
    INDEX_ITEM_KIND, INDEX_ITEM_MAX_ATTEMPTS,
};
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::Instant;
use tracing::{debug, error, warn};

use crate::indexer::{
    flag_workers, write_budget, IndexerFlagsGetter, BUILDING_INDEXED_DOCUMENTS_COUNTER,
    NEW_INDEX_SETTLE,
};
use crate::opensearch::{BulkOutcome, SearchIndex};
use crate::SearchError;

/// Items one flush writes at most.
const MAX_FLUSH_ITEMS: usize = 500;

/// How long a flush waits for more items after the first.
const LINGER: Duration = Duration::from_millis(50);

/// Shortest and longest wait before a deferred item is claimed again.
const MIN_DEFER: Duration = Duration::from_secs(5);
const MAX_DEFER: Duration = Duration::from_secs(60);

/// Wait before an item is claimed again after its worker abandoned the call at
/// the batch deadline. See [`policy`].
const TIMEOUT_DEFER: Duration = Duration::from_secs(15);

/// Wait before an item whose partition another batch held is claimed again.
/// Like every deferral it waits at least the worker's poll interval.
const BUSY_DEFER: Duration = Duration::from_secs(1);

/// A write is not started with less time than this left before its calls give
/// up: it could not finish.
const MIN_WRITE_BUDGET: Duration = Duration::from_millis(50);

/// The worker policy for [`INDEX_ITEM_KIND`]: batches of 500 (also the most
/// handler calls at once), a lease that outlasts a flush of several
/// communities, and no done records.
///
/// A handler the worker abandons at its deadline defers its item instead of
/// retrying it. The deadline starts before the claim, so under load (a slow
/// claim, a long queue of communities) the worker can reach it before the
/// handler's own, later deadline; a retry would use up attempts while the
/// system is only busy.
pub fn policy() -> Policy {
    Policy {
        batch: MAX_FLUSH_ITEMS as i64,
        lease: Duration::from_secs(180),
        // No writer queues `search.index` items yet, so an idle pod checks
        // rarely instead of reading the shared pool every two seconds. The
        // change that switches writers shortens this; items queued in the
        // meantime still drain, a poll later.
        poll_interval: Duration::from_secs(30),
        timeout_defer: Some(TIMEOUT_DEFER),
        ..Policy::new(INDEX_ITEM_KIND)
    }
}

/// The `max_attempts` writers give a `search.index` item.
pub const MAX_ATTEMPTS: i32 = INDEX_ITEM_MAX_ATTEMPTS;

/// One index a write can target.
pub trait WriteTarget: Send + Sync + 'static {
    /// Upsert `documents` and delete `removed` for one community and report each
    /// event's result. Ends within `budget`.
    fn write(
        &self,
        community: CommunityId,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
        budget: Duration,
    ) -> impl Future<Output = Result<BulkOutcome, SearchError>> + Send;
}

/// Turns a recorded generation into the index client that writes it. The seam
/// between the handler and the search engine.
pub trait IndexBackend: Send + Sync + 'static {
    /// The client of one generation.
    type Target: WriteTarget;

    /// The client for `generation`, or why this build cannot write it.
    fn target(&self, generation: &IndexGeneration) -> Result<Self::Target, SearchError>;
}

impl WriteTarget for SearchIndex {
    async fn write(
        &self,
        community: CommunityId,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
        budget: Duration,
    ) -> Result<BulkOutcome, SearchError> {
        self.write_within(community, documents, removed, version, budget)
            .await
    }
}

impl IndexBackend for SearchIndex {
    type Target = SearchIndex;

    fn target(&self, generation: &IndexGeneration) -> Result<SearchIndex, SearchError> {
        self.check_prefix(&generation.index_name)?;
        if !crate::opensearch::supports_mapping_version(generation.mapping_version) {
            return Err(SearchError::Engine(format!(
                "search index {} has mapping version {}, which this build cannot write",
                generation.index_name, generation.mapping_version
            )));
        }
        Ok(self.at(generation))
    }
}

/// A call waiting for its flush.
struct Call {
    item: ClaimedItem,
    reply: oneshot::Sender<Outcome>,
    /// When the handler stops waiting and defers the item. Every wait and every
    /// write for this call ends by then.
    deadline: Instant,
}

impl Call {
    /// The handler gave up: nobody reads the reply, so writing for it is waste.
    fn abandoned(&self) -> bool {
        self.reply.is_closed()
    }
}

/// How a [`SearchItemHandler`] runs.
#[derive(Clone)]
pub struct Config {
    communities: usize,
    lease: Duration,
    flags: Option<IndexerFlagsGetter>,
}

impl Config {
    /// At most `communities` communities (at least one) are written at once.
    /// Size the indexer pool for it. The worker lease is [`policy`]'s.
    pub fn new(communities: usize) -> Self {
        Self {
            communities: communities.max(1),
            lease: policy().lease,
            flags: None,
        }
    }

    /// The lease of the worker running the handler. A call waits for its flush
    /// for 85% of it, which leaves the worker's own margin and time to finish
    /// the item; past that the item is deferred, never abandoned to a retry.
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// Read the indexing flags at the start of every flush, as the legacy
    /// indexer does at the start of every pass. Without it indexing is always
    /// on, at the full community count.
    pub fn with_flags(mut self, flags: IndexerFlagsGetter) -> Self {
        self.flags = Some(flags);
        self
    }

    fn wait(&self) -> Duration {
        self.lease.mul_f64(0.85)
    }
}

/// The `search.index` handler. Cheap to share by reference: it only holds the
/// way to its flush task, which ends when the handler is dropped.
pub struct SearchItemHandler {
    calls: mpsc::Sender<Call>,
    wait: Duration,
}

impl SearchItemHandler {
    /// Start the flush task. `writes` is the outbox over the indexer's own
    /// pool (its transactions stay open for a whole bulk request) and
    /// `generations` the registry; `config` says how many communities one flush
    /// writes at once, which flags apply and which lease the calls fit in.
    pub fn spawn<B: IndexBackend>(
        backend: B,
        writes: SearchOutboxStore,
        generations: SearchIndexStore,
        config: Config,
    ) -> Self {
        let (calls, received) = mpsc::channel(MAX_FLUSH_ITEMS * 2);
        let wait = config.wait();
        let core = Arc::new(Core {
            backend,
            writes,
            generations,
            communities: config.communities,
            flags: config.flags,
        });
        tokio::spawn(flush_loop(core, received));
        Self { calls, wait }
    }
}

impl Handler for SearchItemHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        // One deadline for admission, the flush and its writes, inside the
        // worker's: a handler still waiting at the worker's deadline would turn
        // slow-but-healthy writes into retries that use up the item's attempts.
        let deadline = Instant::now() + self.wait;
        let (reply, answer) = oneshot::channel();
        let call = Call {
            item: item.clone(),
            reply,
            deadline,
        };
        match tokio::time::timeout_at(deadline, self.calls.send(call)).await {
            Ok(Ok(())) => {}
            _ => return defer(item),
        }
        match tokio::time::timeout_at(deadline, answer).await {
            Ok(Ok(outcome)) => outcome,
            _ => defer(item),
        }
    }
}

/// Wait before the item is claimed again: a fraction of how long it has been
/// queued, between [`MIN_DEFER`] and [`MAX_DEFER`], spread by up to a fifth.
fn defer_after(item: &ClaimedItem) -> Duration {
    let age = (chrono::Utc::now() - item.created_at)
        .to_std()
        .unwrap_or(Duration::ZERO);
    let base = (age / 8).clamp(MIN_DEFER, MAX_DEFER);
    base + base.mul_f64(0.2 * rand::random::<f64>())
}

fn defer(item: &ClaimedItem) -> Outcome {
    Outcome::Defer {
        after: defer_after(item),
    }
}

struct Core<B: IndexBackend> {
    backend: B,
    writes: SearchOutboxStore,
    generations: SearchIndexStore,
    /// The most communities one flush writes at once.
    communities: usize,
    flags: Option<IndexerFlagsGetter>,
}

impl<B: IndexBackend> Core<B> {
    /// The communities the next flush may write at once, or `None` while
    /// indexing is paused or the flag provider has not initialized (until then
    /// it answers with declared defaults, not the operator's values). A flag
    /// reader that panics pauses the flush too: its items wait and are tried
    /// again.
    fn allowed_communities(&self) -> Option<usize> {
        let Some(flags) = &self.flags else {
            return Some(self.communities);
        };
        match std::panic::catch_unwind(AssertUnwindSafe(|| flags())) {
            Ok(Some(read)) if read.indexing => Some(flag_workers(read.workers, self.communities)),
            Ok(_) => None,
            Err(_) => {
                error!("search index flag evaluation panicked; search.index items wait");
                None
            }
        }
    }
}

async fn flush_loop<B: IndexBackend>(core: Arc<Core<B>>, mut received: mpsc::Receiver<Call>) {
    while let Some(first) = received.recv().await {
        let mut calls = vec![first];
        let until = Instant::now() + LINGER;
        while calls.len() < MAX_FLUSH_ITEMS {
            match tokio::time::timeout_at(until, received.recv()).await {
                Ok(Some(call)) => calls.push(call),
                _ => break,
            }
        }
        flush(&core, calls).await;
    }
}

/// One item of a flush, ready to write.
struct Entry {
    call: Call,
    request: IndexRequest,
}

/// A writable generation and, when this build can write it now, its client.
struct GenerationTarget<T> {
    generation: IndexGeneration,
    target: Option<T>,
}

async fn flush<B: IndexBackend>(core: &Arc<Core<B>>, calls: Vec<Call>) {
    let Some(communities) = core.allowed_communities() else {
        debug!("search indexing is paused; deferring search.index items");
        for call in calls {
            let _ = call.reply.send(defer(&call.item));
        }
        return;
    };
    let mut entries = Vec::with_capacity(calls.len());
    for call in calls.into_iter().filter(|call| !call.abandoned()) {
        match IndexRequest::from_payload(&call.item.payload) {
            Some(request) => entries.push(Entry { call, request }),
            None => {
                let _ = call.reply.send(Outcome::Fail {
                    error: "malformed search.index payload".to_owned(),
                });
            }
        }
    }
    if entries.is_empty() {
        return;
    }
    let writable = match core.generations.writable().await {
        Ok(writable) => writable,
        Err(error) => {
            warn!(error = %error.kind(), "search index generations unreadable; deferring items");
            return reply_all(entries, |entry| defer(&entry.call.item));
        }
    };
    let targets: Arc<Vec<GenerationTarget<B::Target>>> = Arc::new(
        writable
            .into_iter()
            .map(|generation| {
                let ready = generation
                    .created_age
                    .is_some_and(|age| age >= NEW_INDEX_SETTLE);
                let target = if ready {
                    match core.backend.target(&generation) {
                        Ok(target) => Some(target),
                        Err(error) => {
                            warn!(
                                generation = generation.generation,
                                error = %error.kind(),
                                "search index generation cannot be written"
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                GenerationTarget { generation, target }
            })
            .collect(),
    );

    // A tagged item for a generation that is no longer writable is dropped if
    // the generation is retired, and left for later if this build does not know
    // it.
    let unwritable: Vec<i64> = entries
        .iter()
        .filter_map(|entry| entry.request.generation)
        .filter(|tag| !targets.iter().any(|t| t.generation.generation == *tag))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let states = match generation_states(&core.writes, &unwritable).await {
        Ok(states) => states,
        Err(error) => {
            warn!(error = %error.kind(), "search index generations unreadable; deferring items");
            return reply_all(entries, |entry| defer(&entry.call.item));
        }
    };
    let mut by_community: BTreeMap<CommunityId, Vec<Entry>> = BTreeMap::new();
    for entry in entries {
        match entry.request.generation {
            Some(tag) if !targets.iter().any(|t| t.generation.generation == tag) => {
                let retired = matches!(
                    states.get(&tag).map(String::as_str),
                    Some("retiring" | "retired")
                );
                let _ = entry.call.reply.send(if retired {
                    Outcome::Done
                } else {
                    defer(&entry.call.item)
                });
            }
            // Nothing could decide this item: defer it before any lock or read.
            _ if !decidable(&targets, &entry.request) => {
                let _ = entry.call.reply.send(defer(&entry.call.item));
            }
            _ => by_community
                .entry(entry.call.item.community)
                .or_default()
                .push(entry),
        }
    }

    // Flushes run one after another, so permits made per flush cap the writes
    // at the limit in force when it started.
    let permits = Arc::new(Semaphore::new(communities));
    let mut writes = tokio::task::JoinSet::new();
    for (community, entries) in by_community {
        let core = Arc::clone(core);
        let targets = Arc::clone(&targets);
        let permits = Arc::clone(&permits);
        writes.spawn(async move {
            let Ok(_permit) = permits.acquire().await else {
                return reply_all(entries, |entry| defer(&entry.call.item));
            };
            write_community(&core, &targets, community, entries).await;
        });
    }
    while let Some(joined) = writes.join_next().await {
        if let Err(error) = joined {
            // The entries it held dropped their replies, so their calls defer.
            error!(%error, "search index write task ended");
        }
    }
}

fn reply_all(entries: Vec<Entry>, outcome: impl Fn(&Entry) -> Outcome) {
    for entry in entries {
        let outcome = outcome(&entry);
        let _ = entry.call.reply.send(outcome);
    }
}

/// Whether a target this build can write decides `request`: its tagged
/// generation, or `active` for an untagged one. An item no target decides
/// can only defer, so it defers before the write takes locks and reads events.
fn decidable<T>(targets: &[GenerationTarget<T>], request: &IndexRequest) -> bool {
    targets.iter().any(|target| {
        target.target.is_some()
            && match request.generation {
                Some(tag) => target.generation.generation == tag,
                None => target.generation.state == IndexState::Active,
            }
    })
}

/// How one target ended for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    /// The index holds the event's state (or its removal).
    Yes,
    /// The index refused this document for good.
    Refused,
    /// Not written: try again.
    No,
}

async fn write_community<B: IndexBackend>(
    core: &Core<B>,
    targets: &[GenerationTarget<B::Target>],
    community: CommunityId,
    entries: Vec<Entry>,
) {
    // Calls whose handler gave up while this community waited for its turn are
    // not written: their items are claimed again.
    let entries: Vec<Entry> = entries
        .into_iter()
        .filter(|entry| !entry.call.abandoned())
        .collect();
    let Some(latest) = entries.iter().map(|entry| entry.call.deadline).max() else {
        return;
    };
    let requests: Vec<IndexRequest> = entries.iter().map(|entry| entry.request).collect();
    let write = match core.writes.begin_index_write(community, &requests).await {
        Ok(Some(write)) => write,
        Ok(None) => return reply_all(entries, |entry| defer(&entry.call.item)),
        Err(error) => {
            warn!(%community, error = %error.kind(), "search index write could not start; deferring items");
            return reply_all(entries, |entry| defer(&entry.call.item));
        }
    };
    let busy: BTreeSet<[u8; 32]> = write.busy.iter().copied().collect();
    let (entries, deferred): (Vec<Entry>, Vec<Entry>) = entries
        .into_iter()
        .partition(|entry| !busy.contains(&entry.request.event_id));
    reply_all(deferred, |_| Outcome::Defer { after: BUSY_DEFER });

    // The write budget, cut short where no call would still be listening.
    let deadline = (Instant::now() + write_budget(write.idle_limit)).min(latest);
    let results = write_targets(targets, community, &write, &entries, deadline).await;
    let (outcomes, follow_ups, refused) = settle(targets, &entries, &results);

    let written: Vec<(i64, [u8; 32])> = results
        .iter()
        .filter(|(_, written)| **written == Written::Yes)
        .map(|(key, _)| *key)
        .collect();

    let any_follow_up = !follow_ups.is_empty();
    if let Err(error) = write.finish(&follow_ups, &refused, &written).await {
        // Rolled back: no follow-up or parked row exists, so nothing may end.
        warn!(%community, error = %error.kind(), "search index write could not finish; deferring items");
        return reply_all(entries, |entry| defer(&entry.call.item));
    }
    if any_follow_up {
        debug!(%community, follow_ups = follow_ups.len(), "queued follow-up search items");
    }
    for (entry, outcome) in entries.into_iter().zip(outcomes) {
        let _ = entry.call.reply.send(outcome);
    }
}

/// What each target wrote for each event it was asked for.
type Results = HashMap<(i64, [u8; 32]), Written>;

async fn write_targets<T: WriteTarget>(
    targets: &[GenerationTarget<T>],
    community: CommunityId,
    write: &IndexWrite,
    entries: &[Entry],
    deadline: Instant,
) -> Results {
    let mut results = Results::new();
    for target in targets {
        let generation = target.generation.generation;
        let asked: BTreeSet<[u8; 32]> = entries
            .iter()
            .filter(|entry| entry.request.generation.is_none_or(|tag| tag == generation))
            .map(|entry| entry.request.event_id)
            .collect();
        if asked.is_empty() {
            continue;
        }
        let Some(client) = &target.target else {
            continue;
        };
        let documents: Vec<SearchDocument> = write
            .documents
            .iter()
            .filter(|document| asked.contains(&document.event_id))
            .cloned()
            .collect();
        let removed: Vec<[u8; 32]> = write
            .removed
            .iter()
            .copied()
            .filter(|event| asked.contains(event))
            .collect();
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget < MIN_WRITE_BUDGET {
            // Too late for any call to hear the answer: the item defers.
            for event in &asked {
                results.insert((generation, *event), Written::No);
            }
            continue;
        }
        let outcome = client
            .write(community, &documents, &removed, write.version, budget)
            .await;
        let is_active = target.generation.state == IndexState::Active;
        match outcome {
            Ok(outcome) => {
                record(&mut results, generation, &asked, &outcome);
                count_written(is_active, &documents, &removed, &outcome);
                if outcome.conflicts > 0 {
                    error!(
                        %community, generation, items = outcome.conflicts,
                        "search index holds a newer version than the write; the version sequence went back"
                    );
                    metrics::counter!("buzz_search_index_version_conflicts_total")
                        .increment(outcome.conflicts as u64);
                }
                if !outcome.rejected.is_empty() {
                    warn!(
                        %community, generation, items = outcome.rejected.len(),
                        reason = outcome.rejected_reason.as_deref().unwrap_or("unknown"),
                        "search index rejected documents"
                    );
                    metrics::counter!("buzz_search_index_rejected_total")
                        .increment(outcome.rejected.len() as u64);
                }
            }
            Err(error) => {
                warn!(
                    %community, generation, error = %error.kind(),
                    "search index write failed; its items are deferred"
                );
                for event in &asked {
                    results.insert((generation, *event), Written::No);
                }
            }
        }
    }
    results
}

/// Record each asked event's result from `outcome`.
fn record(
    results: &mut Results,
    generation: i64,
    asked: &BTreeSet<[u8; 32]>,
    outcome: &BulkOutcome,
) {
    for event in asked {
        let result = if outcome.rejected.contains(event) {
            Written::Refused
        } else if outcome.failed.contains(event) {
            Written::No
        } else {
            Written::Yes
        };
        results.insert((generation, *event), result);
    }
}

fn count_written(
    is_active: bool,
    documents: &[SearchDocument],
    removed: &[[u8; 32]],
    outcome: &BulkOutcome,
) {
    let ok =
        |event: &[u8; 32]| !outcome.failed.contains(event) && !outcome.rejected.contains(event);
    let wrote = documents.iter().filter(|doc| ok(&doc.event_id)).count() as u64;
    let removes = removed.iter().filter(|event| ok(event)).count() as u64;
    if is_active {
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "write").increment(wrote);
        metrics::counter!("buzz_search_indexed_documents_total", "op" => "remove")
            .increment(removes);
    } else {
        metrics::counter!(BUILDING_INDEXED_DOCUMENTS_COUNTER, "op" => "write").increment(wrote);
        metrics::counter!(BUILDING_INDEXED_DOCUMENTS_COUNTER, "op" => "remove").increment(removes);
    }
}

/// The outcome of each entry, the follow-up items the outcomes rely on, and
/// the refusals to park.
///
/// Each generation settles on its own. A tagged item is its generation's
/// result. An untagged item defers whole while `active` is not written: the
/// retry rewrites everything, so a transient miss needs no follow-up, but a
/// refusal by another generation is still returned for parking, so `promote`
/// sees it before `active` is written. Once `active` has an answer the item
/// ends, failed if any generation refused the document, and each other
/// generation that missed it for a transient reason gets a tagged follow-up
/// first, so that no ending hides a write that can still happen.
///
/// Every refusal, whether it ends the item or not, gets a request tagged with
/// the generation that refused, which [`IndexWrite::finish`] parks as the
/// legacy indexer does, so `promote` sees which generation lacks the document.
fn settle<T>(
    targets: &[GenerationTarget<T>],
    entries: &[Entry],
    results: &Results,
) -> (Vec<Outcome>, Vec<FollowUp>, Vec<IndexRequest>) {
    let active = targets
        .iter()
        .find(|target| target.generation.state == IndexState::Active)
        .map(|target| target.generation.generation);
    let result_of = |generation: i64, event: &[u8; 32]| {
        results
            .get(&(generation, *event))
            .copied()
            .unwrap_or(Written::No)
    };
    let mut outcomes = Vec::with_capacity(entries.len());
    let mut follow_ups: Vec<FollowUp> = Vec::new();
    // One follow-up per generation and event in this flush: two items for one
    // event would queue the same write twice. Later edits queue their own.
    let mut followed: BTreeSet<(Option<i64>, [u8; 32])> = BTreeSet::new();
    let mut refusals = Vec::new();
    for entry in entries {
        let event = &entry.request.event_id;
        let tagged = |generation: i64| IndexRequest {
            generation: Some(generation),
            ..entry.request
        };
        let outcome = match (entry.request.generation, active) {
            (Some(tag), _) => match result_of(tag, event) {
                Written::Yes => Outcome::Done,
                Written::Refused => {
                    refusals.push(tagged(tag));
                    refused()
                }
                Written::No => defer(&entry.call.item),
            },
            (None, None) => defer(&entry.call.item),
            (None, Some(active)) => {
                let active_result = result_of(active, event);
                let before = refusals.len();
                if active_result == Written::Refused {
                    refusals.push(tagged(active));
                }
                let mut missed = Vec::new();
                for target in targets {
                    let generation = target.generation.generation;
                    if generation == active {
                        continue;
                    }
                    match result_of(generation, event) {
                        Written::Yes => {}
                        Written::Refused => refusals.push(tagged(generation)),
                        Written::No => missed.push(tagged(generation)),
                    }
                }
                if active_result == Written::No {
                    // Another generation's refusal is parked now, though the
                    // item defers: `promote` must see it before `active` is
                    // written. A retry that is refused again parks nothing
                    // new (`IndexWrite::finish` skips a parked duplicate).
                    defer(&entry.call.item)
                } else {
                    for request in missed {
                        if followed.insert((request.generation, request.event_id)) {
                            follow_ups.push(FollowUp {
                                channel_id: entry.call.item.channel_id,
                                request,
                            });
                        }
                    }
                    if refusals.len() > before {
                        refused()
                    } else {
                        Outcome::Done
                    }
                }
            }
        };
        outcomes.push(outcome);
    }
    (outcomes, follow_ups, refusals)
}

fn refused() -> Outcome {
    Outcome::Fail {
        error: "the search index refused this document".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(age: Duration) -> ClaimedItem {
        ClaimedItem {
            community: CommunityId::from_uuid(uuid::Uuid::nil()),
            channel_id: None,
            id: uuid::Uuid::nil(),
            kind: INDEX_ITEM_KIND.to_owned(),
            payload: serde_json::Value::Null,
            attempt: 1,
            max_attempts: MAX_ATTEMPTS,
            created_at: chrono::Utc::now() - age,
            claim_id: uuid::Uuid::nil(),
        }
    }

    #[test]
    fn defer_grows_with_the_item_age_within_bounds() {
        for (age, low, high) in [
            (Duration::ZERO, 5.0, 6.0),
            (Duration::from_secs(120), 15.0, 18.0),
            (Duration::from_secs(86_400), 60.0, 72.0),
        ] {
            let delay = defer_after(&item(age)).as_secs_f64();
            assert!(delay >= low && delay <= high, "{age:?}: {delay}");
        }
    }

    fn target(generation: i64, state: IndexState, writable: bool) -> GenerationTarget<()> {
        GenerationTarget {
            generation: IndexGeneration {
                generation,
                index_name: format!("messages-{generation}"),
                write_alias: format!("messages-{generation}-write"),
                mapping_version: 1,
                state,
                created_age: None,
                promoted_age: None,
            },
            target: writable.then_some(()),
        }
    }

    fn request(generation: Option<i64>) -> IndexRequest {
        IndexRequest {
            event_id: [1; 32],
            event_created_at: chrono::DateTime::UNIX_EPOCH,
            generation,
        }
    }

    /// Mutation: let an item through whose deciding generation has no client
    /// (it would take locks and read events only to defer) -> RED.
    #[test]
    fn only_an_item_a_writable_target_decides_reaches_the_write() {
        let active_unwritable = [
            target(2, IndexState::Active, false),
            target(3, IndexState::Building, true),
        ];
        assert!(!decidable(&active_unwritable, &request(None)));
        assert!(!decidable(&active_unwritable, &request(Some(2))));
        assert!(decidable(&active_unwritable, &request(Some(3))));
        assert!(!decidable(&active_unwritable, &request(Some(4))));
        let building_unwritable = [
            target(2, IndexState::Active, true),
            target(3, IndexState::Building, false),
        ];
        assert!(decidable(&building_unwritable, &request(None)));
        assert!(!decidable(&building_unwritable, &request(Some(3))));
        assert!(!decidable::<()>(&[], &request(None)));
    }

    /// Two items for one event in one flush, `active` written and `building`
    /// missed: one follow-up tagged with `building`, not one per item.
    ///
    /// Mutation: queue a follow-up per item -> RED.
    #[test]
    fn items_for_one_event_share_one_follow_up_per_generation() {
        let targets = [
            target(2, IndexState::Active, true),
            target(3, IndexState::Building, true),
        ];
        let entry = || Entry {
            call: Call {
                item: item(Duration::ZERO),
                reply: oneshot::channel().0,
                deadline: Instant::now(),
            },
            request: request(None),
        };
        let entries = [entry(), entry()];
        let results = Results::from([((2, [1; 32]), Written::Yes), ((3, [1; 32]), Written::No)]);

        let (outcomes, follow_ups, refused) = settle(&targets, &entries, &results);

        assert_eq!(outcomes, vec![Outcome::Done, Outcome::Done]);
        assert_eq!(follow_ups.len(), 1);
        assert_eq!(follow_ups[0].request, request(Some(3)));
        assert!(refused.is_empty());
    }

    #[test]
    fn policy_keeps_the_kind_and_never_keeps_done_records() {
        let policy = policy();
        assert_eq!(policy.kind, INDEX_ITEM_KIND);
        assert!(!policy.keep_done);
        assert_eq!(policy.clone().normalized(), policy);
    }
}
