//! The `user_mentions.index.v1` backfill queues the per-user mentions index
//! items for mentions stored before activation, through the production store
//! (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`) and
//! next to the production worker, which writes the rows.
//!
//! Every test runs on a database of its own, because the backfill reads every
//! community's `event_mentions`. A database starts inactive, as a deployment
//! does before a relay turns the index on.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Keys, Kind, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

use super::{inactive_fixture, mention, now, Fixture};
use crate::backfill::{
    Audited, Backfill, BackfillRecord, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    Disposition, ExecutionLimits, OperatorRequest, RetryPolicy, ValidationOutcome,
};
use crate::user_mentions::{activate, OUTBOX_KIND};
use crate::user_mentions_backfill::UserMentionsIndex;
use crate::Scope;

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(120),
        batch_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(10),
        validation_timeout: Duration::from_secs(30),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

fn fresh<T: std::fmt::Debug>(audited: Audited<T>) -> T {
    match audited {
        Audited::Fresh(outcome) => outcome,
        other => panic!("expected a fresh outcome, got {other:?}"),
    }
}

/// The backfill on one fixture's database, driven as the relay worker does.
struct Run {
    store: BackfillStore,
    definition: UserMentionsIndex,
}

impl Run {
    async fn new(f: &Fixture) -> Self {
        let run = Self {
            store: f.db.backfill_store(),
            definition: UserMentionsIndex::new().expect("definition"),
        };
        run.store
            .register(Backfill::id(&run.definition), "test")
            .await
            .expect("register");
        run
    }

    /// An operator's start.
    async fn start(&self) -> Control {
        fresh(
            self.store
                .start(&self.definition, &limits(), &op())
                .await
                .expect("start"),
        )
    }

    async fn started(&self) -> Claim {
        let control = self.start().await;
        assert!(matches!(control, Control::Applied(_)), "{control:?}");
        self.claim().await
    }

    async fn claim(&self) -> Claim {
        self.store
            .claim(
                &[Backfill::id(&self.definition).clone()],
                "worker",
                limits().lease,
            )
            .await
            .expect("claim")
            .expect("claimable")
    }

    async fn batch(&self, claim: &Claim) -> BatchOutcome {
        self.store
            .run_batch(&self.definition, claim, &limits())
            .await
            .expect("run a batch")
    }

    /// Batches until one does not advance. Returns the rows each covered.
    async fn batches(&self, claim: &Claim) -> Vec<u32> {
        let mut items = Vec::new();
        loop {
            match self.batch(claim).await {
                BatchOutcome::Advanced { items: n } => items.push(n),
                BatchOutcome::ReachedBound { items: n } => {
                    items.push(n);
                    return items;
                }
                other => panic!("unexpected batch outcome {other:?}"),
            }
        }
    }

    async fn validate(&self, claim: &Claim) -> ValidationOutcome {
        self.store
            .validate_and_complete(&self.definition, claim, &limits())
            .await
            .expect("validate")
    }

    async fn row(&self) -> BackfillRecord {
        self.store
            .get(Backfill::id(&self.definition))
            .await
            .expect("read the row")
            .expect("registered")
    }

    /// Validate until it completes. The rows are the worker's, so a first
    /// validation may wait for it: it does, then the worker drains the queue
    /// and the next one completes.
    async fn settle(&self, f: &Fixture, claim: &Claim) {
        let first = self.validate(claim).await;
        if first == ValidationOutcome::Completed {
            return;
        }
        assert_eq!(
            first,
            ValidationOutcome::Failed(Disposition::RetryScheduled),
            "{:?}",
            self.row().await
        );
        drain_worker(f).await;
        let claim = self.claim().await;
        assert_eq!(self.validate(&claim).await, ValidationOutcome::Completed);
        assert_eq!(self.row().await.state, BackfillState::Completed);
    }

    /// Start, run to the bound, let the worker drain and validate.
    async fn complete(&self, f: &Fixture) -> Vec<u32> {
        let claim = self.started().await;
        let items = self.batches(&claim).await;
        self.settle(f, &claim).await;
        items
    }
}

fn by(author: &Keys, mentioned: &[&Keys], secs: u64) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9), "hi")
        .tags(mentioned.iter().map(|keys| mention(keys)))
        .custom_created_at(Timestamp::from(secs))
        .sign_with_keys(author)
        .expect("signed event")
}

/// Run the production worker over every queued item until none is due.
async fn drain_worker(f: &Fixture) {
    for scope in [
        Scope::Channel(f.community, f.channel),
        Scope::Home(f.community),
    ] {
        loop {
            let items = f.claim(&scope).await;
            if items.is_empty() {
                break;
            }
            for item in &items {
                f.indexer().apply(item).await.expect("apply");
                f.done(item).await;
            }
        }
    }
}

async fn rows_of(f: &Fixture, keys: &Keys) -> Vec<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT event_id FROM user_mentions WHERE community_id = $1 AND pubkey_hex = $2 \
         ORDER BY event_id",
    )
    .bind(f.community.as_uuid())
    .bind(keys.public_key().to_hex())
    .fetch_all(&f.db.pool)
    .await
    .expect("rows of a user")
}

fn ids(events: &[&nostr::Event]) -> Vec<Vec<u8>> {
    let mut ids: Vec<Vec<u8>> = events
        .iter()
        .map(|event| event.id.as_bytes().to_vec())
        .collect();
    ids.sort();
    ids
}

/// The index holds exactly the mentions of live events.
async fn assert_index_matches_truth(f: &Fixture) {
    let truth: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT mention.pubkey_hex, mention.event_id FROM event_mentions mention \
         JOIN events ev ON ev.community_id = mention.community_id AND ev.id = mention.event_id \
          AND ev.created_at = mention.event_created_at \
         WHERE mention.community_id = $1 AND ev.deleted_at IS NULL ORDER BY 1, 2",
    )
    .bind(f.community.as_uuid())
    .fetch_all(&f.db.pool)
    .await
    .expect("truth");
    let index: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT pubkey_hex, event_id FROM user_mentions WHERE community_id = $1 ORDER BY 1, 2",
    )
    .bind(f.community.as_uuid())
    .fetch_all(&f.db.pool)
    .await
    .expect("index");
    assert_eq!(index, truth);
}

/// Wait, for a bounded time, until some backend is blocked on backend `pid`.
async fn wait_until_blocked_on(pool: &PgPool, pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE pid <> $1 AND $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(pool)
        .await
        .expect("blocking pids");
        if blocked > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no backend became blocked on backend {pid}");
}

async fn backend(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .expect("pid")
}

/// Queue a pending `user_mentions` item by hand, with `payload`.
async fn queue_item(f: &Fixture, payload: serde_json::Value) {
    sqlx::query(
        "INSERT INTO outbox (community_id, channel_id, id, kind, payload, state, attempts, \
                             max_attempts, next_attempt_at, created_at) \
         VALUES ($1, $2, gen_random_uuid(), $3, $4, 'pending', 0, 1, now(), now())",
    )
    .bind(f.community.as_uuid())
    .bind(Uuid::nil())
    .bind(OUTBOX_KIND)
    .bind(payload)
    .execute(&f.db.pool)
    .await
    .expect("queue an item");
}

/// Copy the `event_mentions` rows of `who` into `user_mentions`, as the worker
/// would have written them.
async fn write_index_rows(f: &Fixture, who: &Keys) {
    sqlx::query(
        "INSERT INTO user_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                    channel_id, event_kind) \
         SELECT community_id, pubkey_hex, event_id, event_created_at, \
                COALESCE(channel_id, '00000000-0000-0000-0000-000000000000'), event_kind \
         FROM event_mentions WHERE community_id = $1 AND pubkey_hex = $2",
    )
    .bind(f.community.as_uuid())
    .bind(who.public_key().to_hex())
    .execute(&f.db.pool)
    .await
    .expect("write index rows");
}

/// Keys whose hex pubkey sorts after (`above`) or before `other`.
fn keys_ordered(other: &Keys, above: bool) -> Keys {
    loop {
        let keys = Keys::generate();
        if (keys.public_key().to_hex() > other.public_key().to_hex()) == above {
            return keys;
        }
    }
}

/// A start before activation waits and uses no attempt, so nothing is missed
/// by a bound captured too early. After activation the same start runs.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_start_before_activation_waits_and_one_after_it_runs() {
    let f = inactive_fixture().await;
    let run = Run::new(&f).await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;

    let Control::StartFailed {
        current,
        diagnostic,
    } = run.start().await
    else {
        panic!("a start before activation must not run");
    };
    assert!(diagnostic.contains("not activated"), "{diagnostic}");
    assert_eq!(current.state, BackfillState::Pending);
    assert_eq!(current.attempts, 0, "waiting uses no retry attempt");
    assert_eq!(current.upper_bound, None, "no bound was captured");
    assert!(f.outbox_items().await.is_empty());

    activate(&f.db.pool).await.expect("activate");
    let claim = run.started().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    run.settle(&f, &claim).await;
    assert_eq!(rows_of(&f, &a).await.len(), 1);
}

/// The batch checks the marker itself, so a definition started from an older
/// state queues nothing before activation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_batch_waits_when_the_marker_is_missing() {
    let f = inactive_fixture().await;
    let run = Run::new(&f).await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;
    activate(&f.db.pool).await.expect("activate");
    let claim = run.started().await;
    sqlx::query("DELETE FROM user_mentions_activation")
        .execute(&f.db.pool)
        .await
        .expect("drop the marker");

    assert_eq!(
        run.batch(&claim).await,
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    let waiting = run.row().await;
    assert_eq!(waiting.state, BackfillState::Running);
    assert_eq!(waiting.attempts, 0, "waiting uses no retry attempt");
    assert!(waiting
        .last_error
        .is_some_and(|error| error.contains("not activated")));
    assert!(f.outbox_items().await.is_empty());

    activate(&f.db.pool).await.expect("activate again");
    let claim = run.claim().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    run.settle(&f, &claim).await;
    assert_index_matches_truth(&f).await;
}

/// Mentions stored before activation come from the backfill, those after it
/// from the live path, and a mention both queue ends up as one row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn mentions_before_and_after_activation_are_indexed_once() {
    let f = inactive_fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let before_1 = by(&Keys::generate(), &[&a, &b], now() - 30);
    let before_2 = by(&Keys::generate(), &[&a], now() - 20);
    f.write_message(&before_1, true).await;
    f.write_message(&before_2, true).await;
    assert!(
        f.outbox_items().await.is_empty(),
        "nothing is queued before activation"
    );

    activate(&f.db.pool).await.expect("activate");
    let after = by(&Keys::generate(), &[&a], now() - 10);
    f.write_message(&after, true).await;
    assert_eq!(
        f.outbox_items().await.len(),
        1,
        "the live item is queued after activation"
    );

    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(run.batches(&claim).await, vec![4], "four mention rows");
    assert_eq!(f.all_user_rows().await, 0, "the batch writes no row");
    let queued = f.outbox_items().await;
    let mut sizes: Vec<usize> = queued.iter().map(|(_, who)| who.len()).collect();
    sizes.sort();
    assert_eq!(
        sizes,
        vec![1, 1, 1, 2],
        "one live item, then one item per event with its recipients"
    );
    assert!(queued.iter().all(|(channel, _)| *channel == f.channel));

    run.settle(&f, &claim).await;
    assert_eq!(
        rows_of(&f, &a).await,
        ids(&[&before_1, &before_2, &after]),
        "the event the live path also queued has one row"
    );
    assert_eq!(rows_of(&f, &b).await, ids(&[&before_1]));
    assert_eq!(f.all_user_rows().await, 4);
    let (channel, kind): (Uuid, i32) = sqlx::query_as(
        "SELECT channel_id, event_kind FROM user_mentions \
         WHERE community_id = $1 AND event_id = $2 AND pubkey_hex = $3",
    )
    .bind(f.community.as_uuid())
    .bind(before_1.id.as_bytes().as_slice())
    .bind(b.public_key().to_hex())
    .fetch_one(&f.db.pool)
    .await
    .expect("row");
    assert_eq!((channel, kind), (f.channel, 9));
    assert_index_matches_truth(&f).await;
    assert!(f.outbox_items().await.is_empty());

    // Completion is terminal: starting again changes nothing.
    assert!(matches!(run.start().await, Control::Unchanged(_)));
}

/// The worker runs while the backfill does: writes and removals that land
/// between and during batches leave exactly the live mentions.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_worker_running_beside_the_backfill_agrees_with_it() {
    let f = Arc::new(inactive_fixture().await);
    let users: Vec<Keys> = (0..4).map(|_| Keys::generate()).collect();
    let refs: Vec<&Keys> = users.iter().collect();
    for n in 0..6 {
        f.write_message(&by(&Keys::generate(), &refs, now() - 100 + n), true)
            .await;
    }
    let lister = Keys::generate();
    f.replace_contact_list(&lister, &[&users[0]], now() - 50)
        .await;
    // Enough rows for a second batch.
    seed_mentions(&f, &users[0], &Keys::generate(), 600, "bulk").await;

    activate(&f.db.pool).await.expect("activate");
    // After activation: a replacement that removes a mention, and new writes.
    f.replace_contact_list(&lister, &[&users[1]], now() - 40)
        .await;
    for n in 0..4 {
        f.write_message(&by(&Keys::generate(), &refs[..2], now() - 30 + n), true)
            .await;
    }

    let run = Run::new(&f).await;
    let claim = run.started().await;
    let worker = {
        let f = Arc::clone(&f);
        tokio::spawn(async move {
            for _ in 0..5 {
                drain_worker(&f).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let items = run.batches(&claim).await;
    worker.await.expect("worker");
    assert!(items.len() >= 2, "{items:?}");
    run.settle(&f, &claim).await;
    drain_worker(&f).await;
    assert_index_matches_truth(&f).await;
    assert!(f.outbox_items().await.is_empty(), "every item was applied");
}

/// An event removed after its item was queued, before the worker runs, gets no
/// row: the worker reads the truth when it runs, so the backfill needs no lock
/// on the event.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_event_removed_after_its_item_was_queued_gets_no_row() {
    let f = inactive_fixture().await;
    let a = Keys::generate();
    let gone = by(&Keys::generate(), &[&a], now() - 20);
    let kept = by(&Keys::generate(), &[&a], now() - 10);
    f.write_message(&gone, true).await;
    f.write_message(&kept, true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(run.batches(&claim).await, vec![2]);

    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone.id.as_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .expect("soft delete");
    run.settle(&f, &claim).await;
    assert_eq!(rows_of(&f, &a).await, ids(&[&kept]));
}

/// Soft-deleted events and mentions a removal path deleted get no row, and
/// the backfill still completes: validation counts live mentions only.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleted_and_removed_events_get_no_row() {
    let f = inactive_fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let deleted = by(&Keys::generate(), &[&a], now() - 30);
    let live = by(&Keys::generate(), &[&a], now() - 20);
    f.write_message(&deleted, true).await;
    f.write_message(&live, true).await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(deleted.id.as_bytes().as_slice())
        .execute(&f.db.pool)
        .await
        .expect("soft delete");
    // A replaced contact list: its old mention rows are gone.
    let lister = Keys::generate();
    f.replace_contact_list(&lister, &[&a], now() - 10).await;
    f.replace_contact_list(&lister, &[&b], now()).await;
    activate(&f.db.pool).await.expect("activate");

    Run::new(&f).await.complete(&f).await;
    assert_eq!(
        rows_of(&f, &a).await,
        ids(&[&live]),
        "neither the deleted message nor the replaced list's mention"
    );
    assert_index_matches_truth(&f).await;
}

/// A recipient or an author under an erasure fence gets no row, and the
/// backfill completes: validation does not count what the fence refuses. The
/// worker, not the backfill, applies the fence.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_erased_user_gets_no_row() {
    let f = inactive_fixture().await;
    let (a, erased, erased_author, author) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let both = by(&author, &[&a, &erased], now() - 30);
    let by_erased = by(&erased_author, &[&a], now() - 20);
    let plain = by(&author, &[&a], now() - 10);
    for event in [&both, &by_erased, &plain] {
        f.write_message(event, true).await;
    }
    for who in [&erased, &erased_author] {
        sqlx::query("INSERT INTO user_deletion_fences (pubkey, request_id) VALUES ($1, $2)")
            .bind(who.public_key().to_hex())
            .bind(Uuid::new_v4())
            .execute(&f.db.pool)
            .await
            .expect("fence");
    }
    activate(&f.db.pool).await.expect("activate");

    Run::new(&f).await.complete(&f).await;
    assert_eq!(rows_of(&f, &erased).await.len(), 0);
    assert_eq!(rows_of(&f, &a).await, ids(&[&both, &plain]));
}

/// A recipient the index cannot hold is left out of its item, so it does not
/// make the worker refuse the item's other recipients, and validation does not
/// count it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_recipient_that_is_not_a_key_does_not_spoil_the_item() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    let message = by(&author, &[&a], now());
    f.write_message(&message, true).await;
    sqlx::query(
        "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                     channel_id, event_kind) \
         SELECT community_id, $2, event_id, event_created_at, channel_id, event_kind \
         FROM event_mentions WHERE community_id = $1 AND pubkey_hex = $3",
    )
    .bind(f.community.as_uuid())
    .bind("not-a-key")
    .bind(a.public_key().to_hex())
    .execute(&f.db.pool)
    .await
    .expect("a malformed recipient");
    activate(&f.db.pool).await.expect("activate");

    let run = Run::new(&f).await;
    assert_eq!(run.complete(&f).await, vec![2]);
    assert_eq!(rows_of(&f, &a).await, ids(&[&message]));
    assert_eq!(f.all_user_rows().await, 1);
}

/// A community that is being deleted defers the batch: nothing is queued, no
/// attempt is used, and the backfill runs once the deletion is aborted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_deleting_community_defers_the_batch() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(&f.db.pool)
        .await
        .expect("start deleting the community");

    assert_eq!(
        run.batch(&claim).await,
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    let waiting = run.row().await;
    assert_eq!(waiting.attempts, 0, "a deferral uses no retry attempt");
    assert_eq!(waiting.checkpoint, None);
    assert!(f.outbox_items().await.is_empty());

    sqlx::query("UPDATE communities SET deletion_state = 'active' WHERE id = $1")
        .bind(f.community.as_uuid())
        .execute(&f.db.pool)
        .await
        .expect("abort the deletion");
    let claim = run.claim().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    run.settle(&f, &claim).await;
    assert_index_matches_truth(&f).await;
}

/// The batch does not grow the worker's queue past a limit: it waits, using no
/// attempt, until the worker has drained it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_full_queue_defers_the_batch_until_the_worker_drains_it() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    sqlx::query(
        "INSERT INTO outbox (community_id, channel_id, id, kind, payload, state, attempts, \
                             max_attempts, next_attempt_at, created_at) \
         SELECT $1, $2, gen_random_uuid(), $3, '{}'::jsonb, 'pending', 0, 1, now(), now() \
         FROM generate_series(1, 10000)",
    )
    .bind(f.community.as_uuid())
    .bind(Uuid::nil())
    .bind(OUTBOX_KIND)
    .execute(&f.db.pool)
    .await
    .expect("fill the queue");

    assert_eq!(
        run.batch(&claim).await,
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    let waiting = run.row().await;
    assert_eq!(waiting.attempts, 0, "waiting uses no retry attempt");
    assert!(waiting
        .last_error
        .is_some_and(|error| error.contains("waiting for the index worker")));
    assert_eq!(waiting.checkpoint, None);

    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND kind = $2")
        .bind(f.community.as_uuid())
        .bind(OUTBOX_KIND)
        .execute(&f.db.pool)
        .await
        .expect("drain the queue");
    let claim = run.claim().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    run.settle(&f, &claim).await;
}

/// Seed `count` live mentions of `who` by one author, in bulk.
async fn seed_mentions(f: &Fixture, who: &Keys, author: &Keys, count: i32, label: &str) {
    // Whole seconds, as an event's `created_at` is: the worker finds the event
    // by that exact time.
    let created: DateTime<Utc> =
        DateTime::from_timestamp(Utc::now().timestamp() - 3600, 0).expect("a valid time");
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             channel_id) \
         SELECT $1, sha256(($5 || n::text)::bytea), $2, $3, 9, '[]'::jsonb, 'x', \
                sha256('s1'::bytea) || sha256('s2'::bytea), $4 \
         FROM generate_series(1, $6) n",
    )
    .bind(f.community.as_uuid())
    .bind(author.public_key().to_bytes().as_slice())
    .bind(created)
    .bind(f.channel)
    .bind(label)
    .bind(count)
    .execute(&f.db.pool)
    .await
    .expect("seed events");
    sqlx::query(
        "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                     channel_id, event_kind) \
         SELECT $1, $2, sha256(($5 || n::text)::bytea), $3, $4, 9 FROM generate_series(1, $6) n",
    )
    .bind(f.community.as_uuid())
    .bind(who.public_key().to_hex())
    .bind(created)
    .bind(f.channel)
    .bind(label)
    .bind(count)
    .execute(&f.db.pool)
    .await
    .expect("seed mentions");
}

/// A worker that stops between batches, or a new one that takes the claim,
/// continues after the checkpoint, inside a user's rows, and the whole run
/// queues each row once.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_restart_resumes_from_the_checkpoint() {
    let f = inactive_fixture().await;
    let (first, second) = {
        let first = Keys::generate();
        (first.clone(), keys_ordered(&first, true))
    };
    let author = Keys::generate();
    seed_mentions(&f, &first, &author, 1100, "a").await;
    seed_mentions(&f, &second, &author, 3, "b").await;
    activate(&f.db.pool).await.expect("activate");

    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(
        run.batch(&claim).await,
        BatchOutcome::Advanced { items: 500 }
    );
    let paused = run.row().await;
    assert!(paused.checkpoint.is_some());
    assert_eq!(f.outbox_items().await.len(), 500);

    // The worker dies: its claim lapses and another process takes over.
    run.store.release(&claim).await.expect("release");
    let again = Run::new(&f).await;
    let claim = again.claim().await;
    assert_eq!(again.batches(&claim).await, vec![500, 103]);
    assert_eq!(
        f.outbox_items().await.len(),
        1103,
        "each row was queued once"
    );
    again.settle(&f, &claim).await;
    assert_eq!(f.all_user_rows().await, 1103);
    assert_eq!(rows_of(&f, &first).await.len(), 1100);
    assert_eq!(again.row().await.items, 1103);
    assert_index_matches_truth(&f).await;
}

/// Validation waits while the worker still has items queued and a live mention
/// is not indexed yet, and finishes once the worker catches up. The batch only
/// queued the items, so this is the usual state right after the last batch.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn validation_waits_for_the_worker_that_has_not_caught_up() {
    let f = inactive_fixture().await;
    let a = Keys::generate();
    f.write_message(&by(&Keys::generate(), &[&a], now() - 20), true)
        .await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    run.batches(&claim).await;
    assert_eq!(
        run.validate(&claim).await,
        ValidationOutcome::Failed(Disposition::RetryScheduled)
    );
    let waiting = run.row().await;
    assert_eq!(waiting.state, BackfillState::Validating);
    assert_eq!(waiting.attempts, 0, "waiting uses no retry attempt");
    assert!(waiting
        .last_error
        .is_some_and(|error| error.contains("not indexed yet")));

    drain_worker(&f).await;
    let claim = run.claim().await;
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
    assert_index_matches_truth(&f).await;
}

/// A live mention with no index row and no item that names it is a violation,
/// with its count and no row data, however much unrelated work is queued. A
/// recipient the index cannot hold does not count, nor does an item the worker
/// refuses whole (a bad recipient beside the valid one), and repairing the
/// hole lets validation succeed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_missing_row_that_no_item_names_fails_validation_among_unrelated_work() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    let message = by(&author, &[&a], now());
    f.write_message(&message, true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    run.batches(&claim).await;
    drain_worker(&f).await;
    sqlx::query("DELETE FROM user_mentions WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .execute(&f.db.pool)
        .await
        .expect("lose the row");
    // Pending work that does not name the lost row: another event, another
    // time, another recipient, and another community.
    let id = hex::encode(message.id.as_bytes());
    let secs = message.created_at.as_secs();
    let other = Keys::generate().public_key().to_hex();
    for payload in [
        serde_json::json!({"id": hex::encode([9u8; 32]), "created_at": secs, "recipients": [a.public_key().to_hex()]}),
        serde_json::json!({"id": id, "created_at": secs + 1, "recipients": [a.public_key().to_hex()]}),
        serde_json::json!({"id": id, "created_at": secs, "recipients": [other]}),
        serde_json::json!({"id": id, "created_at": "soon", "recipients": "everyone"}),
        // Items the worker refuses whole: one bad recipient spoils the item,
        // even for the valid recipient it names beside it.
        serde_json::json!({"id": id, "created_at": secs, "recipients": [a.public_key().to_hex(), "bad"]}),
        serde_json::json!({"id": id, "created_at": secs, "recipients": [a.public_key().to_hex(), 7]}),
        serde_json::json!({"id": id, "created_at": secs, "recipients": [a.public_key().to_hex(), "z".repeat(64)]}),
    ] {
        queue_item(&f, payload).await;
    }
    sqlx::query(
        "INSERT INTO outbox (community_id, channel_id, id, kind, payload, state, attempts, \
                             max_attempts, next_attempt_at, created_at) \
         SELECT gen_random_uuid(), $1, gen_random_uuid(), $2, $3, 'pending', 0, 1, now(), now()",
    )
    .bind(Uuid::nil())
    .bind(OUTBOX_KIND)
    .bind(
        serde_json::json!({"id": id, "created_at": secs, "recipients": [a.public_key().to_hex()]}),
    )
    .execute(&f.db.pool)
    .await
    .expect("another community's item");

    assert_eq!(
        run.validate(&claim).await,
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let record = run.row().await;
    assert_eq!(record.state, BackfillState::Failed);
    let detail = record.validation_detail.expect("detail");
    assert!(detail.starts_with("1 live mentions"), "{detail}");

    // An item the worker can run that names the row makes validation wait
    // instead. The worker lowercases recipients, so upper case counts.
    queue_item(
        &f,
        serde_json::json!({"id": id, "created_at": secs, "recipients": [a.public_key().to_hex().to_uppercase()]}),
    )
    .await;
    fresh(
        run.store
            .retry(Backfill::id(&run.definition), &op())
            .await
            .expect("retry"),
    );
    let claim = run.claim().await;
    assert_eq!(
        run.validate(&claim).await,
        ValidationOutcome::Failed(Disposition::RetryScheduled)
    );
    assert_eq!(run.row().await.attempts, 0, "waiting uses no attempt");

    // Repair the hole: the item goes with it.
    write_index_rows(&f, &a).await;
    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND kind = $2")
        .bind(f.community.as_uuid())
        .bind(OUTBOX_KIND)
        .execute(&f.db.pool)
        .await
        .expect("drop the items");
    let claim = run.claim().await;
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
}

/// The filter that drops recipients the index cannot hold applies to every row: a thousand malformed recipients do not hide one valid hole.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_hole_behind_a_thousand_malformed_recipients_is_found() {
    let f = inactive_fixture().await;
    let (a, b, author) = (Keys::generate(), Keys::generate(), Keys::generate());
    let first = by(&author, &[&b], now() - 20);
    f.write_message(&first, true).await;
    // 64 characters that are not hex digits, so the worker cannot write them.
    let malformed: Vec<String> = (0..1000)
        .map(|n| format!("{}{n:04}", "z".repeat(60)))
        .collect();
    sqlx::query(
        "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                     channel_id, event_kind) \
         SELECT m.community_id, k, m.event_id, m.event_created_at, m.channel_id, m.event_kind \
         FROM event_mentions m, unnest($2::text[]) k \
         WHERE m.community_id = $1 AND m.pubkey_hex = $3",
    )
    .bind(f.community.as_uuid())
    .bind(&malformed)
    .bind(b.public_key().to_hex())
    .execute(&f.db.pool)
    .await
    .expect("malformed recipients");
    // The hole's mention is stored after all of them.
    f.write_message(&by(&author, &[&a], now() - 10), true).await;
    activate(&f.db.pool).await.expect("activate");

    let run = Run::new(&f).await;
    let claim = run.started().await;
    run.batches(&claim).await;
    drain_worker(&f).await;
    assert_eq!(f.all_user_rows().await, 2, "the malformed ones get no row");
    sqlx::query("DELETE FROM user_mentions WHERE community_id = $1 AND pubkey_hex = $2")
        .bind(f.community.as_uuid())
        .bind(a.public_key().to_hex())
        .execute(&f.db.pool)
        .await
        .expect("lose the row");
    assert_eq!(
        run.validate(&claim).await,
        ValidationOutcome::Failed(Disposition::Failed)
    );

    write_index_rows(&f, &a).await;
    fresh(
        run.store
            .retry(Backfill::id(&run.definition), &op())
            .await
            .expect("retry"),
    );
    let claim = run.claim().await;
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
}

/// A worker that commits the last row and finishes its item while validation
/// runs cannot turn a healthy drain into a failure. The worker's transaction
/// holds the queue table until it commits, so validation sees the row missing
/// before the commit and would read the queue after it, if it read them in two
/// statements.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_worker_committing_the_last_row_during_validation_does_not_fail_it() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(run.batches(&claim).await, vec![1]);

    let mut worker = f.db.pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE outbox IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *worker)
        .await
        .expect("hold the queue");
    sqlx::query(
        "INSERT INTO user_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                    channel_id, event_kind) \
         SELECT community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind \
         FROM event_mentions WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(&mut *worker)
    .await
    .expect("write the row, not yet committed");
    sqlx::query(
        "UPDATE outbox SET state = 'done', next_attempt_at = NULL, finished_at = now() \
         WHERE community_id = $1 AND kind = $2",
    )
    .bind(f.community.as_uuid())
    .bind(OUTBOX_KIND)
    .execute(&mut *worker)
    .await
    .expect("finish the item, not yet committed");
    let worker_backend = backend(&mut worker).await;

    let validation = tokio::spawn({
        let run = Run {
            store: run.store.clone(),
            definition: UserMentionsIndex::new().expect("definition"),
        };
        let claim = claim.clone();
        async move { run.validate(&claim).await }
    });
    wait_until_blocked_on(&f.db.pool, worker_backend).await;
    worker.commit().await.expect("commit the worker");
    let outcome = validation.await.expect("validation");
    assert!(
        matches!(
            outcome,
            ValidationOutcome::Completed | ValidationOutcome::Failed(Disposition::RetryScheduled)
        ),
        "{outcome:?}"
    );
    if outcome != ValidationOutcome::Completed {
        let waiting = run.row().await;
        assert_eq!(waiting.attempts, 0, "waiting uses no retry attempt");
        let claim = run.claim().await;
        assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
    }
}

/// Seed one event that mentions every key in `roster`, in bulk.
async fn seed_roster(f: &Fixture, author: &Keys, roster: &[String]) {
    let created: DateTime<Utc> =
        DateTime::from_timestamp(Utc::now().timestamp() - 3600, 0).expect("a valid time");
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             channel_id) \
         VALUES ($1, sha256('roster'::bytea), $2, $3, 9, '[]'::jsonb, 'x', \
                 sha256('s1'::bytea) || sha256('s2'::bytea), $4)",
    )
    .bind(f.community.as_uuid())
    .bind(author.public_key().to_bytes().as_slice())
    .bind(created)
    .bind(f.channel)
    .execute(&f.db.pool)
    .await
    .expect("seed the event");
    sqlx::query(
        "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                                     channel_id, event_kind) \
         SELECT $1, k, sha256('roster'::bytea), $2, $3, 9 FROM unnest($4::text[]) k",
    )
    .bind(f.community.as_uuid())
    .bind(created)
    .bind(f.channel)
    .bind(roster)
    .execute(&f.db.pool)
    .await
    .expect("seed the roster");
}

/// Positions compare as bytes whatever the database collation: under a numeric
/// collation, SQL and Rust would order the recipients of one event
/// differently, and a page could run past the bound or repeat after a resume.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn paging_and_resume_do_not_depend_on_the_collation() {
    let f = inactive_fixture().await;
    sqlx::query("CREATE COLLATION numeric_order (provider = icu, locale = 'en-u-kn-true')")
        .execute(&f.db.pool)
        .await
        .expect("a numeric collation (the test database needs ICU)");
    sqlx::query(
        "ALTER TABLE event_mentions ALTER COLUMN pubkey_hex TYPE VARCHAR(64) COLLATE numeric_order",
    )
    .execute(&f.db.pool)
    .await
    .expect("use it for the recipient");
    let author = Keys::generate();
    // Decimal prefixes: a numeric collation puts "9a..." before "10a...", bytes
    // put it after, so each page's last key and the bound order differently.
    let roster: Vec<String> = (0..1100).map(|n| format!("{n:a<64}")).collect();
    let (bytewise, numeric): (Vec<String>, Vec<String>) = {
        let mut sorted = roster.clone();
        sorted.sort();
        let numeric: Vec<String> = sqlx::query_scalar(
            "SELECT k FROM unnest($1::text[]) k ORDER BY k COLLATE numeric_order",
        )
        .bind(&roster)
        .fetch_all(&f.db.pool)
        .await
        .expect("numeric order");
        (sorted, numeric)
    };
    assert_ne!(bytewise, numeric, "the collation must differ from bytes");
    seed_roster(&f, &author, &roster).await;
    activate(&f.db.pool).await.expect("activate");

    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(
        run.batch(&claim).await,
        BatchOutcome::Advanced { items: 500 }
    );
    run.store.release(&claim).await.expect("release");
    let again = Run::new(&f).await;
    let claim = again.claim().await;
    assert_eq!(again.batches(&claim).await, vec![500, 100]);
    let queued: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(jsonb_array_length(payload->'recipients')), 0) FROM outbox \
         WHERE community_id = $1 AND kind = $2",
    )
    .bind(f.community.as_uuid())
    .bind(OUTBOX_KIND)
    .fetch_one(&f.db.pool)
    .await
    .expect("queued recipients");
    assert_eq!(queued, 1100, "every recipient once");
    again.settle(&f, &claim).await;
    assert_eq!(f.all_user_rows().await, 1100);
}

/// With no mention at all the bound is empty and validation holds.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_empty_source_completes() {
    let f = inactive_fixture().await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    assert_eq!(run.row().await.state, BackfillState::Validating);
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
}
