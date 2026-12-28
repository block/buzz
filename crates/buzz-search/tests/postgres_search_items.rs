//! The `search.index` handler against Postgres and a recording stand-in for
//! the search engine.
//!
//! Items are seeded with SQL (nothing queues them yet) and run through the
//! production [`SearchItemHandler`] inside a [`buzz_outbox::Worker`] over
//! [`buzz_db::outbox::OutboxStore`]; only the OpenSearch client is replaced, at
//! the [`IndexBackend`] seam. The client's own behavior is covered by the
//! OpenSearch integration tests.
//!
//! Run through `scripts/postgres-test-run.sh -p buzz-search --tests`: each test
//! seeds the global generation registry, so it needs its own database.

// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

mod opensearch_support;
#[allow(unused_macros, unused_imports)]
mod search_suite;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use buzz_core::CommunityId;
use buzz_db::search_index::IndexGeneration;
use buzz_db::search_outbox::{IndexRequest, SearchDocument, INDEX_ITEM_KIND};
use buzz_db::{Db, Scope};
use buzz_outbox::{Claim, ClaimedItem, DbError, Finish, Finished, Queue, Worker};
use buzz_search::index_items::{
    policy, Config, IndexBackend, SearchItemHandler, WriteTarget, MAX_ATTEMPTS,
};
use buzz_search::indexer::IndexerFlags;
use buzz_search::opensearch::BulkOutcome;
use buzz_search::SearchError;
use nostr::{Event, Keys};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use opensearch_support::{message, signed_at, sync_db};

/// What the stand-in index answers for one generation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Behavior {
    Healthy,
    /// The cluster is unreachable.
    Down,
    /// The engine refuses the whole request.
    RequestRefused,
    /// The engine refuses every document for good.
    RefuseDocuments,
    /// Every item fails transiently.
    FailItems,
}

/// One bulk request the stand-in received.
#[derive(Clone, Debug)]
struct Request {
    generation: i64,
    documents: Vec<[u8; 32]>,
    removed: Vec<[u8; 32]>,
    version: i64,
}

#[derive(Clone, Default)]
struct Engine {
    behavior: Arc<Mutex<std::collections::HashMap<i64, Behavior>>>,
    requests: Arc<Mutex<Vec<Request>>>,
    unwritable: Arc<Mutex<HashSet<i64>>>,
    /// How long each request takes; it ends early, as an error, at its budget.
    delay: Arc<Mutex<Duration>>,
    in_flight: Arc<AtomicUsize>,
    /// The most requests that were in flight at once.
    peak: Arc<AtomicUsize>,
}

impl Engine {
    fn set(&self, generation: i64, behavior: Behavior) {
        self.behavior.lock().unwrap().insert(generation, behavior);
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.requests.lock().unwrap().clear();
    }

    fn set_delay(&self, delay: Duration) {
        *self.delay.lock().unwrap() = delay;
    }

    fn take_peak(&self) -> usize {
        self.peak.swap(0, Ordering::SeqCst)
    }
}

struct Target {
    generation: i64,
    engine: Engine,
}

impl WriteTarget for Target {
    async fn write(
        &self,
        _community: CommunityId,
        documents: &[SearchDocument],
        removed: &[[u8; 32]],
        version: i64,
        budget: Duration,
    ) -> Result<BulkOutcome, SearchError> {
        let delay = *self.engine.delay.lock().unwrap();
        let now = self.engine.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.engine.peak.fetch_max(now, Ordering::SeqCst);
        let slept = tokio::time::timeout(budget, tokio::time::sleep(delay)).await;
        self.engine.in_flight.fetch_sub(1, Ordering::SeqCst);
        if slept.is_err() {
            return Err(SearchError::Engine("request timed out".into()));
        }
        let behavior = self
            .engine
            .behavior
            .lock()
            .unwrap()
            .get(&self.generation)
            .copied()
            .unwrap_or(Behavior::Healthy);
        let documents: Vec<[u8; 32]> = documents.iter().map(|doc| doc.event_id).collect();
        self.engine.requests.lock().unwrap().push(Request {
            generation: self.generation,
            documents: documents.clone(),
            removed: removed.to_vec(),
            version,
        });
        let all: Vec<[u8; 32]> = documents
            .into_iter()
            .chain(removed.iter().copied())
            .collect();
        match behavior {
            Behavior::Healthy => Ok(BulkOutcome::default()),
            Behavior::Down => Err(SearchError::Engine("connection refused".into())),
            Behavior::RequestRefused => Err(SearchError::Rejected("bad request".into())),
            Behavior::RefuseDocuments => Ok(BulkOutcome {
                rejected: all,
                ..BulkOutcome::default()
            }),
            Behavior::FailItems => Ok(BulkOutcome {
                failed: all,
                ..BulkOutcome::default()
            }),
        }
    }
}

impl IndexBackend for Engine {
    type Target = Target;

    fn target(&self, generation: &IndexGeneration) -> Result<Target, SearchError> {
        if self
            .unwritable
            .lock()
            .unwrap()
            .contains(&generation.generation)
        {
            return Err(SearchError::Engine("unsupported mapping".into()));
        }
        Ok(Target {
            generation: generation.generation,
            engine: self.clone(),
        })
    }
}

/// The production outbox store with a claim that takes a set time, as a busy
/// database makes it. The worker's deadline starts before the claim.
struct SlowClaim {
    store: buzz_db::outbox::OutboxStore,
    delay: Duration,
}

impl Queue for SlowClaim {
    async fn due_scopes(
        &self,
        kind: &'static str,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        Queue::due_scopes(&self.store, kind, skip, limit).await
    }

    async fn claim(
        &self,
        scope: &Scope,
        kind: &'static str,
        limit: i64,
        lease: Duration,
    ) -> Result<Claim, DbError> {
        tokio::time::sleep(self.delay).await;
        Queue::claim(&self.store, scope, kind, limit, lease).await
    }

    async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished, DbError> {
        Queue::finish(&self.store, item, finish).await
    }

    async fn finished_scopes(
        &self,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        Queue::finished_scopes(&self.store, kind, done_age, failed_age, skip, limit).await
    }

    async fn prune(
        &self,
        scope: &Scope,
        kind: &'static str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> Result<u64, DbError> {
        Queue::prune(&self.store, scope, kind, done_age, failed_age, limit).await
    }
}

struct Fixture {
    db: Db,
    community: CommunityId,
    engine: Engine,
    /// What the relay's flag reader answers; `None` is an uninitialized provider.
    flags: Arc<Mutex<Option<IndexerFlags>>>,
    worker: Worker<SlowClaim, SearchItemHandler>,
}

/// Indexing on, workers at the startup count.
const FLAGS_ON: IndexerFlags = IndexerFlags {
    indexing: true,
    backfill: true,
    workers: 0,
};

/// How a fixture's handler and worker are set up.
struct Setup {
    /// Communities the handler writes at once, before any flag lowers it.
    communities: usize,
    /// The worker's lease, which the handler's own deadline is a share of.
    lease: Duration,
    /// How long each claim takes.
    claim_delay: Duration,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            communities: 2,
            lease: policy().lease,
            claim_delay: Duration::ZERO,
        }
    }
}

/// A database with generation 1 retired, 2 active and 3 building, both of the
/// last two old enough to write, and a worker over a stand-in engine.
async fn fixture() -> Fixture {
    fixture_with(Setup::default()).await
}

async fn fixture_with(setup: Setup) -> Fixture {
    let db = sync_db().await;
    let community = search_suite::mk_community(db.pool(), "items.example").await;
    for (generation, state) in [(1, "retired"), (2, "active"), (3, "building")] {
        sqlx::query(
            "INSERT INTO search_index_generations \
                 (generation, index_name, write_alias, mapping_version, state, index_created_at, \
              retired_at) \
             VALUES ($1, $2, $3, $4, $5, now() - interval '1 hour', \
                     CASE WHEN $5 = 'retired' THEN now() END)",
        )
        .bind(generation as i64)
        .bind(format!(
            "messages-v{}-g{generation}",
            buzz_search::opensearch::MAPPING_VERSION
        ))
        .bind(format!("messages-write-g{generation}"))
        .bind(buzz_search::opensearch::MAPPING_VERSION as i32)
        .bind(state)
        .execute(db.pool())
        .await
        .expect("seed generation");
    }
    let engine = Engine::default();
    let pool = buzz_db::SearchIndexerPool::connect(
        &buzz_db::DbConfig {
            database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
                .unwrap_or_else(|_| search_suite::TEST_DB_URL.into()),
            ..buzz_db::DbConfig::default()
        },
        setup.communities,
    )
    .expect("indexer pool");
    let flags = Arc::new(Mutex::new(Some(FLAGS_ON)));
    let reader = Arc::clone(&flags);
    let handler = SearchItemHandler::spawn(
        engine.clone(),
        pool.search_outbox_store(),
        pool.search_index_store(),
        Config::new(setup.communities)
            .with_lease(setup.lease)
            .with_flags(Arc::new(move || *reader.lock().unwrap())),
    );
    let worker = Worker::new(
        SlowClaim {
            store: db.outbox_store(),
            delay: setup.claim_delay,
        },
        handler,
        buzz_outbox::Policy {
            lease: setup.lease,
            ..policy()
        },
    );
    Fixture {
        db,
        community,
        engine,
        flags,
        worker,
    }
}

impl Fixture {
    async fn stored(&self, content: &str) -> Event {
        self.stored_in(self.community, content).await
    }

    async fn stored_in(&self, community: CommunityId, content: &str) -> Event {
        let event = message(&Keys::generate(), content);
        self.db
            .insert_event(Scope::Home(community), &event)
            .await
            .expect("insert event");
        event
    }

    async fn add_community(&self, host: &str) -> CommunityId {
        search_suite::mk_community(self.db.pool(), host).await
    }

    fn request(event: &Event, generation: Option<i64>) -> IndexRequest {
        IndexRequest {
            event_id: event.id.to_bytes(),
            event_created_at: signed_at(event),
            generation,
        }
    }

    async fn queue(&self, request: IndexRequest) -> Uuid {
        self.queue_payload(request.payload()).await
    }

    async fn queue_payload(&self, payload: serde_json::Value) -> Uuid {
        self.queue_payload_in(self.community, payload).await
    }

    async fn queue_in(&self, community: CommunityId, request: IndexRequest) -> Uuid {
        self.queue_payload_in(community, request.payload()).await
    }

    async fn queue_payload_in(&self, community: CommunityId, payload: serde_json::Value) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO outbox (community_id, channel_id, id, kind, payload, state, attempts, \
                                 max_attempts, next_attempt_at, created_at) \
             VALUES ($1, $2, $3, $4, $5, 'pending', 0, $6, now(), now())",
        )
        .bind(community.as_uuid())
        .bind(Uuid::nil())
        .bind(id)
        .bind(INDEX_ITEM_KIND)
        .bind(payload)
        .bind(MAX_ATTEMPTS)
        .execute(self.db.pool())
        .await
        .expect("queue item");
        id
    }

    async fn tick(&mut self) {
        self.worker
            .tick(&CancellationToken::new())
            .await
            .expect("tick");
    }

    /// `(state, attempts)` of an item, `None` once it is deleted.
    async fn item(&self, id: Uuid) -> Option<(String, i32)> {
        item(self.db.pool(), id).await
    }

    async fn state(&self, id: Uuid) -> Option<String> {
        self.item(id).await.map(|(state, _)| state)
    }

    async fn make_due(&self) {
        sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE state = 'pending'")
            .execute(self.db.pool())
            .await
            .expect("make due");
    }

    /// `(event_id, generation)` of every parked legacy row, oldest first.
    async fn parked(&self) -> Vec<(Vec<u8>, Option<i64>)> {
        sqlx::query_as(
            "SELECT event_id, generation FROM search_outbox \
             WHERE parked_at IS NOT NULL ORDER BY created_at, generation",
        )
        .fetch_all(self.db.pool())
        .await
        .expect("parked rows")
    }

    /// Parked rows `promote` counts against the `building` generation, 3.
    async fn building_parked(&self) -> i64 {
        self.db
            .search_outbox_store()
            .promote_readiness(3)
            .await
            .expect("promote readiness")
            .building_parked
    }

    async fn pending_followups(&self) -> Vec<IndexRequest> {
        let payloads: Vec<serde_json::Value> = sqlx::query_scalar(
            "SELECT payload FROM outbox WHERE kind = $1 AND state = 'pending' ORDER BY created_at",
        )
        .bind(INDEX_ITEM_KIND)
        .fetch_all(self.db.pool())
        .await
        .expect("followups");
        payloads
            .iter()
            .filter_map(IndexRequest::from_payload)
            .collect()
    }
}

async fn item(pool: &PgPool, id: Uuid) -> Option<(String, i32)> {
    sqlx::query_as("SELECT state, attempts FROM outbox WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .expect("read item")
}

/// An untagged item writes the event to every writable generation with one
/// version, and a done item is deleted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_untagged_item_writes_every_writable_generation() {
    let mut f = fixture().await;
    let event = f.stored("hello items").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.item(id).await, None);
    let requests = f.engine.requests();
    let mut generations: Vec<i64> = requests.iter().map(|r| r.generation).collect();
    generations.sort_unstable();
    assert_eq!(generations, vec![2, 3]);
    for request in &requests {
        assert_eq!(request.documents, vec![event.id.to_bytes()]);
        assert!(request.removed.is_empty());
        assert_eq!(request.version, requests[0].version);
    }
}

/// An item for an event that was deleted removes its document.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_item_for_a_deleted_event_removes_the_document() {
    let mut f = fixture().await;
    let event = f.stored("to be deleted").await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE id = $1")
        .bind(event.id.as_bytes().as_slice())
        .execute(f.db.pool())
        .await
        .expect("delete event");
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.item(id).await, None);
    let requests = f.engine.requests();
    assert!(!requests.is_empty());
    for request in requests {
        assert!(request.documents.is_empty());
        assert_eq!(request.removed, vec![event.id.to_bytes()]);
    }
}

/// Items of one community that arrive together go out as one request per
/// generation, and versions rise between flushes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn items_arriving_together_share_one_request_per_generation() {
    let mut f = fixture().await;
    let mut events = Vec::new();
    for n in 0..5 {
        let event = f.stored(&format!("batch {n}")).await;
        f.queue(Fixture::request(&event, None)).await;
        events.push(event.id.to_bytes());
    }

    f.tick().await;

    let requests = f.engine.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for request in &requests {
        let mut written = request.documents.clone();
        written.sort_unstable();
        events.sort_unstable();
        assert_eq!(written, events);
    }
    let first = requests[0].version;

    let event = f.stored("later").await;
    f.queue(Fixture::request(&event, None)).await;
    f.engine.clear();
    f.tick().await;
    assert!(f.engine.requests().iter().all(|r| r.version > first));
}

/// An outage never fails an item or uses its attempt: it is deferred, due
/// again later, and done once the engine is back.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_outage_defers_the_item_and_keeps_its_attempts() {
    let mut f = fixture().await;
    f.engine.set(2, Behavior::Down);
    let event = f.stored("during an outage").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    for _ in 0..3 {
        f.tick().await;
        assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
        f.make_due().await;
    }

    f.engine.set(2, Behavior::Healthy);
    f.tick().await;
    assert_eq!(f.item(id).await, None);
}

/// A transient engine answer defers its item and keeps its attempts.
async fn a_transient_answer_defers(behavior: Behavior) {
    let mut f = fixture().await;
    f.engine.set(2, behavior);
    let event = f.stored("transient").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
}

/// Items the engine reports as failed defer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_items_defer() {
    a_transient_answer_defers(Behavior::FailItems).await;
}

/// A request the engine refuses whole defers.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_request_defers() {
    a_transient_answer_defers(Behavior::RequestRefused).await;
}

/// A document the engine refuses for good fails its item, and only that item,
/// and parks a legacy row tagged with the generation that refused it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_document_fails_its_item() {
    let mut f = fixture().await;
    f.engine.set(2, Behavior::RefuseDocuments);
    let event = f.stored("refused").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.state(id).await.as_deref(), Some("failed"));
    assert_eq!(
        f.parked().await,
        vec![(event.id.to_bytes().to_vec(), Some(2))]
    );
}

/// A failing `building` generation does not hold up `active`: the item is
/// done and a follow-up tagged with the generation takes over.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failing_building_generation_gets_a_tagged_follow_up() {
    let mut f = fixture().await;
    f.engine.set(3, Behavior::Down);
    let event = f.stored("building is down").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.item(id).await, None);
    assert_eq!(
        f.pending_followups().await,
        vec![Fixture::request(&event, Some(3))]
    );

    // The follow-up writes only its generation, and finishes once it holds.
    f.engine.set(3, Behavior::Healthy);
    f.engine.clear();
    f.make_due().await;
    f.tick().await;
    let requests = f.engine.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].generation, 3);
    assert!(f.pending_followups().await.is_empty());
}

/// A `building` generation this build cannot write is treated the same.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unwritable_building_generation_gets_a_tagged_follow_up() {
    let mut f = fixture().await;
    f.engine.unwritable.lock().unwrap().insert(3);
    let event = f.stored("cannot write building").await;
    f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.engine.requests().len(), 1);
    assert_eq!(
        f.pending_followups().await,
        vec![Fixture::request(&event, Some(3))]
    );
}

/// An `active` failure defers the whole item and queues nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_active_failure_defers_without_follow_ups() {
    let mut f = fixture().await;
    f.engine.set(2, Behavior::Down);
    let event = f.stored("active is down").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
    let pending = f.pending_followups().await;
    assert_eq!(pending, vec![Fixture::request(&event, None)]);
}

/// A tagged item for a retired generation is dropped; for an unknown one it
/// waits. Neither calls the engine.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn tagged_items_follow_their_generations_state() {
    let mut f = fixture().await;
    let event = f.stored("tagged").await;
    let retired = f.queue(Fixture::request(&event, Some(1))).await;
    let unknown = f.queue(Fixture::request(&event, Some(99))).await;

    f.tick().await;

    assert_eq!(f.item(retired).await, None);
    assert_eq!(f.item(unknown).await, Some(("pending".to_owned(), 0)));
    assert!(f.engine.requests().is_empty());
}

/// A partition a legacy batch holds is not written: the item waits, and is
/// done once the legacy batch ends.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_partition_held_by_a_legacy_batch_defers_the_item() {
    let mut f = fixture().await;
    let event = f.stored("contended").await;
    let id = f.queue(Fixture::request(&event, None)).await;
    // Admission queued a legacy row; claiming it holds the event's partition.
    let batch = buzz_db::search_outbox::claim_batch(f.db.pool(), 10, &[])
        .await
        .expect("claim")
        .expect("legacy row");

    f.tick().await;
    assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
    assert!(f.engine.requests().is_empty());

    drop(batch);
    f.make_due().await;
    f.tick().await;
    assert_eq!(f.item(id).await, None);
}

/// A payload that is not a request can never succeed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_malformed_payload_fails() {
    let mut f = fixture().await;
    let id = f
        .queue_payload(serde_json::json!({"event_id": "nope"}))
        .await;

    f.tick().await;

    assert_eq!(f.state(id).await.as_deref(), Some("failed"));
    assert!(f.engine.requests().is_empty());
}

/// The `active` index holds the event and `building` refuses it for good: the
/// refusal is not hidden behind the success, the item fails. No follow-up is
/// queued, since retrying at once cannot help; a parked legacy row tagged with
/// `building` records the refusal, so `promote` refuses to promote it. A later
/// item that `building` writes clears that row, as the legacy indexer does.
///
/// Mutation: park nothing for a refusal, tag the row with `active` or no
/// generation, or keep the parked row after a successful write -> RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refusal_by_building_fails_the_item_though_active_holds() {
    let mut f = fixture().await;
    f.engine.set(3, Behavior::RefuseDocuments);
    let event = f.stored("building refuses").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.state(id).await.as_deref(), Some("failed"));
    assert!(f.pending_followups().await.is_empty());
    let mut generations: Vec<i64> = f.engine.requests().iter().map(|r| r.generation).collect();
    generations.sort_unstable();
    assert_eq!(generations, vec![2, 3]);
    assert_eq!(
        f.parked().await,
        vec![(event.id.to_bytes().to_vec(), Some(3))]
    );
    assert_eq!(f.building_parked().await, 1);

    f.engine.set(3, Behavior::Healthy);
    let again = f.queue(Fixture::request(&event, None)).await;
    f.tick().await;
    assert_eq!(f.state(again).await, None);
    assert!(f.parked().await.is_empty());
    assert_eq!(f.building_parked().await, 0);
}

/// `active` refuses the document for good while `building` is down: the item
/// fails, and the `building` write that can still happen is queued first and
/// goes through once `building` is back.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refusal_by_active_still_queues_the_building_write() {
    let mut f = fixture().await;
    f.engine.set(2, Behavior::RefuseDocuments);
    f.engine.set(3, Behavior::Down);
    let event = f.stored("active refuses, building is down").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    f.tick().await;

    assert_eq!(f.state(id).await.as_deref(), Some("failed"));
    assert_eq!(
        f.pending_followups().await,
        vec![Fixture::request(&event, Some(3))]
    );

    f.engine.set(3, Behavior::Healthy);
    f.engine.clear();
    f.make_due().await;
    f.tick().await;
    let requests = f.engine.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].generation, 3);
    assert_eq!(requests[0].documents, vec![event.id.to_bytes()]);
    assert!(f.pending_followups().await.is_empty());
}

/// While `active` is transiently down nothing ends: the whole item defers.
/// A refusal by `building` is parked on the first tick, so `promote` sees it
/// before `active` is written, and a retry refused again parks nothing new.
/// The item fails once the retry reaches `active`.
///
/// Mutation: defer before collecting the `building` refusal, or insert a
/// parked row on every refusal -> RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_transient_active_miss_defers_the_item_whatever_building_says() {
    let mut f = fixture().await;
    f.engine.set(2, Behavior::Down);
    f.engine.set(3, Behavior::RefuseDocuments);
    let event = f.stored("active is down, building refuses").await;
    let id = f.queue(Fixture::request(&event, None)).await;
    let parked_once = vec![(event.id.to_bytes().to_vec(), Some(3))];

    f.tick().await;

    assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
    assert_eq!(
        f.pending_followups().await,
        vec![Fixture::request(&event, None)]
    );
    assert_eq!(f.parked().await, parked_once);
    assert_eq!(f.building_parked().await, 1);

    f.make_due().await;
    f.tick().await;
    assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
    assert_eq!(f.parked().await, parked_once);
    assert_eq!(f.building_parked().await, 1);

    f.engine.set(2, Behavior::Healthy);
    f.make_due().await;
    f.tick().await;
    assert_eq!(f.state(id).await.as_deref(), Some("failed"));
    assert_eq!(f.parked().await, parked_once);
}

/// One worker, four slow communities, a short lease and a slow claim: the
/// worker's deadline starts before the claim, so it can be reached before the
/// handler's own. The items it abandons are deferred, not retried, so no item
/// spends an attempt, and what could be written is done.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn slow_communities_defer_inside_the_lease() {
    // The shortest lease a worker takes: its deadline is 4.5 s after the claim
    // starts, the handler's 4.25 s after the claim ends, 0.5 s later.
    let mut f = fixture_with(Setup {
        communities: 1,
        lease: Duration::from_secs(5),
        claim_delay: Duration::from_millis(500),
    })
    .await;
    f.engine.set_delay(Duration::from_millis(800));
    let mut ids = Vec::new();
    for n in 0..4 {
        let community = if n == 0 {
            f.community
        } else {
            f.add_community(&format!("slow{n}.example")).await
        };
        let event = f.stored_in(community, &format!("slow {n}")).await;
        ids.push(f.queue_in(community, Fixture::request(&event, None)).await);
    }

    f.tick().await;

    let (mut done, mut pending) = (0, 0);
    for id in ids {
        match f.item(id).await {
            None => done += 1,
            Some((state, attempts)) => {
                assert_eq!((state.as_str(), attempts), ("pending", 0));
                pending += 1;
            }
        }
    }
    assert!(done >= 1, "nothing was written");
    assert!(pending >= 1, "the test did not run out of time");
}

/// While indexing is paused, or the flag provider has not initialized, items
/// defer before any engine call; once it is enabled the same item drains.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn paused_indexing_defers_before_the_engine() {
    let mut f = fixture().await;
    let event = f.stored("while paused").await;
    let id = f.queue(Fixture::request(&event, None)).await;

    let paused = IndexerFlags {
        indexing: false,
        ..FLAGS_ON
    };
    for flags in [Some(paused), None] {
        *f.flags.lock().unwrap() = flags;
        f.tick().await;
        assert_eq!(f.item(id).await, Some(("pending".to_owned(), 0)));
        assert!(f.engine.requests().is_empty());
        f.make_due().await;
    }

    *f.flags.lock().unwrap() = Some(FLAGS_ON);
    f.tick().await;
    assert_eq!(f.item(id).await, None);
    assert!(!f.engine.requests().is_empty());
}

/// The live `indexer-workers` flag caps the communities written at once on the
/// next flush.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_live_worker_limit_caps_concurrent_writes() {
    let mut f = fixture_with(Setup {
        communities: 3,
        ..Setup::default()
    })
    .await;
    f.engine.set_delay(Duration::from_millis(150));
    let mut communities = vec![f.community];
    for n in 1..4 {
        communities.push(f.add_community(&format!("limit{n}.example")).await);
    }

    for (workers, expected) in [(0, None), (1, Some(1))] {
        *f.flags.lock().unwrap() = Some(IndexerFlags {
            workers,
            ..FLAGS_ON
        });
        for community in &communities {
            let event = f.stored_in(*community, "limited").await;
            f.queue_in(*community, Fixture::request(&event, None)).await;
        }
        f.engine.take_peak();

        f.tick().await;

        let peak = f.engine.take_peak();
        match expected {
            Some(limit) => assert_eq!(peak, limit),
            None => assert!(peak > 1 && peak <= 3, "peak {peak}"),
        }
    }
}
