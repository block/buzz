//! The `user_mentions.index.v1` backfill fills the per-user mentions index for
//! mentions stored before activation, through the production store
//! (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`) and
//! next to the production worker.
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
use crate::user_deletion_fences::{self as fences, FenceIdentity};
use crate::user_mentions::activate;
use crate::user_mentions_backfill::UserMentionsIndex;
use crate::Scope;

const BOUND: Duration = Duration::from_secs(20);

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

    /// Start, run to the bound and validate.
    async fn complete(&self) -> Vec<u32> {
        let claim = self.started().await;
        let items = self.batches(&claim).await;
        assert_eq!(self.validate(&claim).await, ValidationOutcome::Completed);
        assert_eq!(self.row().await.state, BackfillState::Completed);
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
    let deadline = Instant::now() + BOUND;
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

    activate(&f.db.pool).await.expect("activate");
    let claim = run.started().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
    assert_eq!(rows_of(&f, &a).await.len(), 1);
}

/// The batch checks the marker itself, so a definition started from an older
/// state cannot write before activation.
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
    assert_eq!(f.all_user_rows().await, 0);

    activate(&f.db.pool).await.expect("activate again");
    let claim = run.claim().await;
    assert_eq!(run.batches(&claim).await, vec![1]);
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
    assert_index_matches_truth(&f).await;
}

/// Mentions stored before activation come from the backfill, those after it
/// from the worker, and a mention both see ends up as one row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn mentions_before_and_after_activation_are_indexed_once() {
    let f = inactive_fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let before_1 = by(&Keys::generate(), &[&a, &b], now() - 30);
    let before_2 = by(&Keys::generate(), &[&a], now() - 20);
    f.write_message(&before_1, true).await;
    f.write_message(&before_2, true).await;
    assert_eq!(
        f.all_user_rows().await,
        0,
        "nothing indexes before activation"
    );

    activate(&f.db.pool).await.expect("activate");
    let after = by(&Keys::generate(), &[&a], now() - 10);
    f.write_message(&after, true).await;
    assert_eq!(
        f.outbox_items().await.len(),
        1,
        "the worker's item is queued after activation"
    );

    let run = Run::new(&f).await;
    let mut items = run.complete().await;
    items.sort();
    assert_eq!(items, vec![1, 3], "a batch covers one user's rows");
    assert_eq!(
        rows_of(&f, &a).await,
        ids(&[&before_1, &before_2, &after]),
        "the backfill also indexes a mention that is already queued"
    );
    assert_eq!(rows_of(&f, &b).await, ids(&[&before_1]));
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

    // The worker then applies the queued item: the same row, no second one.
    drain_worker(&f).await;
    assert_eq!(f.all_user_rows().await, 4);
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
    assert_eq!(items.len(), 4, "one batch for each user");
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
    drain_worker(&f).await;
    assert_index_matches_truth(&f).await;
    assert!(f.outbox_items().await.is_empty(), "every item was applied");
}

/// A removal that is in flight when the batch reads the event blocks the
/// batch's share lock; once it commits, the batch sees the event as gone and
/// writes nothing for it. Without the lock the batch would read the live event,
/// the removal and its cleanup could finish, and the batch would then write a
/// row for a removed event.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_in_flight_is_seen_by_the_batch_that_waits_for_it() {
    let f = inactive_fixture().await;
    let a = Keys::generate();
    let gone = by(&Keys::generate(), &[&a], now() - 20);
    let kept = by(&Keys::generate(), &[&a], now() - 10);
    f.write_message(&gone, true).await;
    f.write_message(&kept, true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;

    let mut removal = f.db.pool.begin().await.expect("begin");
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone.id.as_bytes().as_slice())
        .execute(&mut *removal)
        .await
        .expect("soft delete, not yet committed");
    let removal_backend = backend(&mut removal).await;

    let batches = tokio::spawn({
        let run = Run {
            store: run.store.clone(),
            definition: UserMentionsIndex::new().expect("definition"),
        };
        let claim = claim.clone();
        async move { run.batches(&claim).await }
    });
    wait_until_blocked_on(&f.db.pool, removal_backend).await;
    removal.commit().await.expect("commit the removal");
    assert_eq!(batches.await.expect("batches"), vec![2]);

    assert_eq!(rows_of(&f, &a).await, ids(&[&kept]));
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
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

    Run::new(&f).await.complete().await;
    assert_eq!(
        rows_of(&f, &a).await,
        ids(&[&live]),
        "neither the deleted message nor the replaced list's mention"
    );
    assert_index_matches_truth(&f).await;
}

/// A recipient or an author under an erasure fence gets no row, and the
/// backfill completes: validation does not count what the fence refuses.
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

    Run::new(&f).await.complete().await;
    assert_eq!(rows_of(&f, &erased).await.len(), 0);
    assert_eq!(rows_of(&f, &a).await, ids(&[&both, &plain]));
}

/// An erasure that installs its fence while a batch waits for the identity
/// lock is honored: the batch takes the shared locks before it reads the fence,
/// so it queues behind the installer and then sees the fence.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fence_installed_while_a_batch_waits_is_honored() {
    let f = inactive_fixture().await;
    let (a, author) = (Keys::generate(), Keys::generate());
    f.write_message(&by(&author, &[&a], now()), true).await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;

    let mut erasure = f.db.pool.begin().await.expect("begin");
    fences::lock_exclusive(&mut erasure, &[FenceIdentity::user(a.public_key())])
        .await
        .expect("exclusive identity lock");
    sqlx::query("INSERT INTO user_deletion_fences (pubkey, request_id) VALUES ($1, $2)")
        .bind(a.public_key().to_hex())
        .bind(Uuid::new_v4())
        .execute(&mut *erasure)
        .await
        .expect("fence, not yet committed");
    let erasure_backend = backend(&mut erasure).await;

    let batches = tokio::spawn({
        let run = Run {
            store: run.store.clone(),
            definition: UserMentionsIndex::new().expect("definition"),
        };
        let claim = claim.clone();
        async move { run.batches(&claim).await }
    });
    wait_until_blocked_on(&f.db.pool, erasure_backend).await;
    erasure.commit().await.expect("commit the fence");
    assert_eq!(batches.await.expect("batches"), vec![1]);

    assert_eq!(rows_of(&f, &a).await.len(), 0, "the fence won");
    assert_eq!(run.validate(&claim).await, ValidationOutcome::Completed);
}

/// Seed `count` live mentions of `who` by one author, in bulk.
async fn seed_mentions(f: &Fixture, who: &Keys, author: &Keys, count: i32, label: &str) {
    let created: DateTime<Utc> = Utc::now() - chrono::Duration::hours(1);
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
/// writes each row once.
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
    assert_eq!(f.all_user_rows().await, 500);

    // The worker dies: its claim lapses and another process takes over.
    run.store.release(&claim).await.expect("release");
    let again = Run::new(&f).await;
    let claim = again.claim().await;
    assert_eq!(again.batches(&claim).await, vec![500, 100, 3]);
    assert_eq!(again.validate(&claim).await, ValidationOutcome::Completed);
    assert_eq!(f.all_user_rows().await, 1103);
    assert_eq!(rows_of(&f, &first).await.len(), 1100);
    assert_eq!(again.row().await.items, 1103);
    assert_index_matches_truth(&f).await;
}

/// Validation waits while the worker still has items queued and a live mention
/// is not indexed yet, and finishes once the worker catches up.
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

    // A mention stored after the bound was captured, at a key below it.
    let late = keys_ordered(&a, false);
    f.write_message(&by(&Keys::generate(), &[&late], now()), true)
        .await;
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

/// A live mention with no index row and nothing queued is a violation, with
/// its count and no row data.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_missing_row_with_nothing_queued_fails_validation() {
    let f = inactive_fixture().await;
    let a = Keys::generate();
    f.write_message(&by(&Keys::generate(), &[&a], now()), true)
        .await;
    activate(&f.db.pool).await.expect("activate");
    let run = Run::new(&f).await;
    let claim = run.started().await;
    run.batches(&claim).await;
    sqlx::query("DELETE FROM user_mentions WHERE community_id = $1")
        .bind(f.community.as_uuid())
        .execute(&f.db.pool)
        .await
        .expect("lose the row");

    assert_eq!(
        run.validate(&claim).await,
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let record = run.row().await;
    assert_eq!(record.state, BackfillState::Failed);
    let detail = record.validation_detail.expect("detail");
    assert!(detail.starts_with("1 live mentions"), "{detail}");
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
