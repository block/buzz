//! The `reminder.due_items.v1` backfill queues a due item for each pending
//! reminder that has none, in batches, through the production store
//! (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`), and
//! leaves every other reminder alone. Reminders are stored through the
//! writers the relay uses; an old relay's reminder is one whose item the test
//! then removes.

use std::time::Duration;

use buzz_core::kind::KIND_EVENT_REMINDER;
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use uuid::Uuid;

use super::backfill::{
    Audited, Backfill, BackfillRecord, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    Disposition, ExecutionLimits, OperatorRequest, RetryPolicy, ValidationOutcome,
};
use super::reminder::{REMINDER_DUE_KIND, REMINDER_MAX_ATTEMPTS};
use super::reminder_due_backfill::ReminderDueItems;
use crate::{Db, DbConfig, Scope, HOME_CHANNEL_ID};

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(120),
        batch_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(5),
        validation_timeout: Duration::from_secs(30),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

/// A migrated scratch database, a connection to it, and its backfill store.
async fn scratch(prefix: &str) -> (PgPool, crate::test_support::ScratchDb, Db) {
    let (pool, scratch) =
        crate::test_support::ScratchDb::migrated(&crate::test_support::database_url(), prefix)
            .await;
    let db = Db::new(&DbConfig {
        database_url: scratch.url().to_owned(),
        ..DbConfig::default()
    })
    .await
    .expect("connect to the scratch database");
    (pool, scratch, db)
}

async fn row(store: &BackfillStore, definition: &ReminderDueItems) -> BackfillRecord {
    store
        .get(Backfill::id(definition))
        .await
        .expect("read the backfill row")
        .expect("registered")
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

/// Register and start `definition` as an operator would, then claim it.
async fn started(store: &BackfillStore, definition: &ReminderDueItems) -> Claim {
    store
        .register(Backfill::id(definition), "test")
        .await
        .expect("register");
    let control = fresh(
        store
            .start(definition, &limits(), &op())
            .await
            .expect("start"),
    );
    assert!(matches!(control, Control::Applied(_)), "{control:?}");
    claim_row(store, definition).await
}

async fn claim_row(store: &BackfillStore, definition: &ReminderDueItems) -> Claim {
    store
        .claim(
            &[Backfill::id(definition).clone()],
            "worker",
            limits().lease,
        )
        .await
        .expect("claim")
        .expect("claimable")
}

/// Run batches the way the relay worker does, until one does not advance.
async fn run_batches(
    store: &BackfillStore,
    definition: &ReminderDueItems,
    claim: &Claim,
) -> Vec<BatchOutcome> {
    let mut outcomes = Vec::new();
    loop {
        let outcome = store
            .run_batch(definition, claim, &limits())
            .await
            .expect("run a batch");
        outcomes.push(outcome);
        if !matches!(outcome, BatchOutcome::Advanced { .. }) {
            return outcomes;
        }
    }
}

async fn complete(store: &BackfillStore, definition: &ReminderDueItems, claim: &Claim) {
    assert_eq!(
        store
            .validate_and_complete(definition, claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}

/// Run the whole backfill to completion.
async fn backfill(store: &BackfillStore) {
    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(store, &definition).await;
    let outcomes = run_batches(store, &definition, &claim).await;
    // An empty source set starts in `validating`: there is no batch to run.
    assert!(
        matches!(
            outcomes.last(),
            Some(BatchOutcome::ReachedBound { .. } | BatchOutcome::NeedsValidation)
        ),
        "{outcomes:?}"
    );
    complete(store, &definition, &claim).await;
}

async fn community(pool: &PgPool) -> CommunityId {
    community_with_id(pool, Uuid::new_v4()).await
}

async fn community_with_id(pool: &PgPool, id: Uuid) -> CommunityId {
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("reminder-backfill-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    CommunityId::from_uuid(id)
}

fn reminder(keys: &Keys, d: &str, not_before: Option<i64>, created_at: i64) -> nostr::Event {
    let mut tags = vec![Tag::parse(["d", d]).expect("d tag")];
    if let Some(not_before) = not_before {
        tags.push(Tag::parse(["not_before", &not_before.to_string()]).expect("not_before tag"));
    }
    EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "due")
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from_secs(created_at as u64))
        .sign_with_keys(keys)
        .expect("sign reminder")
}

/// Store a reminder the way the relay does and return its event.
async fn store(
    db: &Db,
    community: CommunityId,
    channel: Option<Uuid>,
    d: &str,
    not_before: Option<i64>,
) -> nostr::Event {
    let now = Utc::now().timestamp();
    let event = reminder(&Keys::generate(), d, not_before, now - 5);
    let scope = match channel {
        Some(channel) => Scope::Channel(community, channel),
        None => Scope::Home(community),
    };
    let (_, inserted) = db
        .replace_parameterized_event(scope, &event, d)
        .await
        .expect("store the reminder");
    assert!(inserted);
    event
}

/// Remove every due item of `community`, as if an old relay stored its
/// reminders.
async fn drop_items(pool: &PgPool, community: CommunityId) {
    sqlx::query("DELETE FROM outbox WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(pool)
        .await
        .expect("drop items");
}

/// One queued item: `(channel_id, dedup_key, state, seconds until due (0 for a
/// finished item), attempts allowed, payload)`.
type Item = (Uuid, String, String, f64, i32, serde_json::Value);

async fn items(pool: &PgPool, community: CommunityId) -> Vec<Item> {
    sqlx::query_as(
        "SELECT channel_id, dedup_key, state, \
                COALESCE(EXTRACT(EPOCH FROM (next_attempt_at - now())), 0)::float8, max_attempts, payload \
         FROM outbox WHERE community_id = $1 AND kind = $2 ORDER BY dedup_key",
    )
    .bind(community.as_uuid())
    .bind(REMINDER_DUE_KIND)
    .fetch_all(pool)
    .await
    .expect("read items")
}

async fn item_ids(pool: &PgPool, community: CommunityId) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT id FROM outbox WHERE community_id = $1 ORDER BY id")
        .bind(community.as_uuid())
        .fetch_all(pool)
        .await
        .expect("read item ids")
}

fn keys_of(items: &[Item]) -> Vec<String> {
    sorted(items.iter().map(|item| item.1.clone()))
}

fn sorted(ids: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut ids: Vec<String> = ids.into_iter().collect();
    ids.sort();
    ids
}

/// Each pending reminder without an item gets one, in its channel (the home
/// for none, whether stored as NULL or the nil id), due at `not_before` or at
/// once when that is past, with the dedup key and payload the writer uses.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_queues_an_item_for_each_pending_reminder_without_one() {
    let (pool, _scratch, db) = scratch("reminder_backfill_basic").await;
    let community = community(&pool).await;
    let channel = Uuid::new_v4();
    let now = Utc::now().timestamp();
    let future = store(&db, community, None, "future", Some(now + 3600)).await;
    let past = store(&db, community, None, "past", Some(now - 500)).await;
    let in_channel = store(&db, community, Some(channel), "channel", Some(now + 60)).await;
    let legacy = store(&db, community, None, "legacy", Some(now + 120)).await;
    // An old relay stored a channel-less reminder with a NULL channel.
    sqlx::query("UPDATE events SET channel_id = NULL WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(legacy.id.as_bytes().as_slice())
        .execute(&pool)
        .await
        .expect("store NULL as an old relay did");
    drop_items(&pool, community).await;

    let store_ = db.backfill_store();
    backfill(&store_).await;

    let queued = items(&pool, community).await;
    assert_eq!(
        sorted(queued.iter().map(|item| item.1.clone())),
        sorted(
            [&future, &past, &in_channel, &legacy]
                .iter()
                .map(|e| e.id.to_hex())
        )
    );
    let by_key = |event: &nostr::Event| -> &Item {
        queued
            .iter()
            .find(|item| item.1 == event.id.to_hex())
            .expect("queued")
    };
    for (event, channel_id, due_in) in [
        (&future, HOME_CHANNEL_ID, 3600.0),
        (&past, HOME_CHANNEL_ID, 0.0),
        (&in_channel, channel, 60.0),
        (&legacy, HOME_CHANNEL_ID, 120.0),
    ] {
        let item = by_key(event);
        assert_eq!(item.0, channel_id, "channel of {}", item.1);
        assert_eq!(item.2, "pending");
        // Due at `not_before`, or at once when that is past.
        let window = if due_in == 0.0 {
            f64::MIN..=1.0
        } else {
            due_in - 10.0..=due_in + 1.0
        };
        assert!(window.contains(&item.3), "due in {} for {due_in}", item.3);
        assert_eq!(item.4, REMINDER_MAX_ATTEMPTS);
        assert_eq!(item.5["id"], event.id.to_hex());
        assert_eq!(item.5["created_at"], event.created_at.as_secs());
    }
}

/// A reminder the writer already queued gets no second item, whatever the
/// item's state, and its item is not touched.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_does_not_queue_a_reminder_that_already_has_an_item() {
    let (pool, _scratch, db) = scratch("reminder_backfill_queued").await;
    let community = community(&pool).await;
    let now = Utc::now().timestamp();
    let queued = store(&db, community, None, "queued", Some(now + 600)).await;
    let finished = store(&db, community, None, "finished", Some(now + 600)).await;
    let missing = store(&db, community, None, "missing", Some(now + 600)).await;
    // `finished` has an item that ended without delivering; it holds its key.
    sqlx::query(
        "UPDATE outbox SET state = 'failed', finished_at = now(), next_attempt_at = NULL \
         WHERE community_id = $1 AND dedup_key = $2",
    )
    .bind(community.as_uuid())
    .bind(finished.id.to_hex())
    .execute(&pool)
    .await
    .expect("finish the item");
    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND dedup_key = $2")
        .bind(community.as_uuid())
        .bind(missing.id.to_hex())
        .execute(&pool)
        .await
        .expect("drop one item");
    let before = items(&pool, community).await;
    let before_ids = item_ids(&pool, community).await;
    assert_eq!(before.len(), 2);

    backfill(&db.backfill_store()).await;

    let after = items(&pool, community).await;
    assert_eq!(
        keys_of(&after),
        sorted([&queued, &finished, &missing].map(|e| e.id.to_hex()))
    );
    let after_ids = item_ids(&pool, community).await;
    assert!(
        before_ids.iter().all(|id| after_ids.contains(id)),
        "the writer's items are the same rows"
    );
    assert_eq!(after_ids.len(), 3);
    let finished_state: String =
        sqlx::query_scalar("SELECT state FROM outbox WHERE community_id = $1 AND dedup_key = $2")
            .bind(community.as_uuid())
            .bind(finished.id.to_hex())
            .fetch_one(&pool)
            .await
            .expect("read state");
    assert_eq!(finished_state, "failed");
}

/// An undelivered reminder whose only item ended, `failed` or `done`, can never
/// be claimed again, so readiness must not count it as covered. A finished row
/// has `finished_at` and no `next_attempt_at` (schema `outbox.sql`).
async fn readiness_with_a_finished_item(state: &str) {
    let (pool, _scratch, db) = scratch(&format!("reminder_backfill_ready_{state}")).await;
    let community = community(&pool).await;
    let now = Utc::now().timestamp();
    let finished = store(&db, community, None, "finished", Some(now + 600)).await;
    sqlx::query(
        "UPDATE outbox SET state = $3, finished_at = now(), next_attempt_at = NULL \
         WHERE community_id = $1 AND dedup_key = $2",
    )
    .bind(community.as_uuid())
    .bind(finished.id.to_hex())
    .bind(state)
    .execute(&pool)
    .await
    .expect("finish the item");

    backfill(&db.backfill_store()).await;

    // The backfill completed, but the finished item can never be claimed again:
    // readiness sees a reminder only a finished item covers.
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.completed);
    assert_eq!(readiness.pending_without_item, 0);
    assert_eq!(readiness.pending_with_only_finished_items, 1);
    assert!(!readiness.is_ready());

    // Pruning removes the finished row, and the reminder now has no item at all.
    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND dedup_key = $2")
        .bind(community.as_uuid())
        .bind(finished.id.to_hex())
        .execute(&pool)
        .await
        .expect("prune the finished item");
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert_eq!(readiness.pending_without_item, 1);
    assert_eq!(readiness.pending_with_only_finished_items, 0);
    assert!(!readiness.is_ready());

    // A requeued item a worker can claim makes the deployment ready.
    let mut conn = pool.acquire().await.expect("connection");
    let created =
        DateTime::from_timestamp(finished.created_at.as_secs() as i64, 0).expect("created_at");
    let queued = super::outbox::enqueue_many_in_backfill(
        &mut conn,
        REMINDER_DUE_KIND,
        REMINDER_MAX_ATTEMPTS,
        &[super::outbox::BackfillItem {
            community,
            channel_id: None,
            dedup_key: finished.id.to_hex(),
            payload: super::reminder::due_payload(&finished.id.to_hex(), created),
            run_after_secs: 0,
        }],
    )
    .await
    .expect("requeue");
    assert_eq!(queued, 1);
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.is_ready(), "{readiness:?}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_is_false_for_a_reminder_only_a_failed_item_covers() {
    readiness_with_a_finished_item("failed").await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_is_false_for_a_reminder_only_a_done_item_covers() {
    readiness_with_a_finished_item("done").await;
}

/// A delivered reminder (a delivery time or a claim in flight), a deleted
/// one, a replaced version and a reminder without `not_before` are not pending:
/// they get no item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_skips_reminders_that_are_not_pending() {
    let (pool, _scratch, db) = scratch("reminder_backfill_skipped").await;
    let community = community(&pool).await;
    let now = Utc::now().timestamp();
    let pending = store(&db, community, None, "pending", Some(now + 600)).await;
    let delivered = store(&db, community, None, "delivered", Some(now - 10)).await;
    let claimed = store(&db, community, None, "claimed", Some(now - 10)).await;
    let deleted = store(&db, community, None, "deleted", Some(now + 600)).await;
    let bookmark = store(&db, community, None, "bookmark", None).await;
    // A replaced version: the old row is soft-deleted by the writer.
    let keys = Keys::generate();
    let old = reminder(&keys, "replaced", Some(now + 600), now - 20);
    let head = reminder(&keys, "replaced", Some(now + 900), now - 10);
    for event in [&old, &head] {
        db.replace_parameterized_event(Scope::Home(community), event, "replaced")
            .await
            .expect("replace");
    }
    for (event, delivered_at) in [(&delivered, 1_700_000_000_i64), (&claimed, -42)] {
        sqlx::query("UPDATE events SET delivered_at = $3 WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .bind(delivered_at)
            .execute(&pool)
            .await
            .expect("stamp");
    }
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(deleted.id.as_bytes().as_slice())
        .execute(&pool)
        .await
        .expect("delete");
    drop_items(&pool, community).await;

    backfill(&db.backfill_store()).await;

    let queued = items(&pool, community).await;
    assert_eq!(
        keys_of(&queued),
        sorted([pending.id.to_hex(), head.id.to_hex()])
    );
    for skipped in [&delivered, &claimed, &deleted, &bookmark, &old] {
        assert!(
            queued.iter().all(|item| item.1 != skipped.id.to_hex()),
            "queued an item for {}",
            skipped.id
        );
    }
}

/// An archived community is covered: its items wait until it is unarchived.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_queues_reminders_of_an_archived_community() {
    let (pool, _scratch, db) = scratch("reminder_backfill_archived").await;
    let community = community(&pool).await;
    let event = store(
        &db,
        community,
        None,
        "archived",
        Some(Utc::now().timestamp() + 60),
    )
    .await;
    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
        .bind(community.as_uuid())
        .execute(&pool)
        .await
        .expect("archive");
    drop_items(&pool, community).await;

    backfill(&db.backfill_store()).await;

    assert_eq!(keys_of(&items(&pool, community).await), [event.id.to_hex()]);
}

/// Insert `count` pending reminders without items, the rows an old relay
/// left, straight into `events`.
async fn seed_old_reminders(pool: &PgPool, community: CommunityId, count: i32) {
    let now = Utc::now().timestamp();
    sqlx::query(
        "INSERT INTO events \
         (community_id, id, pubkey, created_at, kind, tags, content, sig, d_tag, not_before) \
         SELECT $1, sha256(('seed' || n::text)::bytea), sha256('p'::bytea), \
                to_timestamp($2::bigint), $3, '[]'::jsonb, 'x', decode(repeat('00', 64), 'hex'), \
                'seed-' || n::text, $2::bigint + n \
         FROM generate_series(1, $4) n",
    )
    .bind(community.as_uuid())
    .bind(now - 5)
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed old reminders");
}

async fn item_count(pool: &PgPool, community: CommunityId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = $2")
        .bind(community.as_uuid())
        .bind(REMINDER_DUE_KIND)
        .fetch_one(pool)
        .await
        .expect("count items")
}

/// More reminders than one batch, a second community, and a resume: the
/// first batch queues only its page, a new claim continues after the
/// checkpoint, and a rerun queues nothing more.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_resumes_from_its_checkpoint_in_bounded_batches() {
    let (pool, _scratch, db) = scratch("reminder_backfill_resume").await;
    let store_ = db.backfill_store();
    let first = community(&pool).await;
    let second = community(&pool).await;
    seed_old_reminders(&pool, first, 700).await;
    seed_old_reminders(&pool, second, 400).await;
    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;

    // One batch, then the worker stops: its claim is released.
    let outcome = store_
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("first batch");
    assert_eq!(outcome, BatchOutcome::Advanced { items: 500 });
    assert_eq!(
        item_count(&pool, first).await + item_count(&pool, second).await,
        500
    );
    let record = row(&store_, &definition).await;
    assert!(record.checkpoint.is_some());
    store_.release(&claim).await.expect("release");

    // Another worker resumes after the checkpoint.
    let claim = claim_row(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert_eq!(
        outcomes,
        vec![
            BatchOutcome::Advanced { items: 500 },
            BatchOutcome::ReachedBound { items: 100 }
        ]
    );
    complete(&store_, &definition, &claim).await;
    assert_eq!(item_count(&pool, first).await, 700);
    assert_eq!(item_count(&pool, second).await, 400);
    assert_eq!(row(&store_, &definition).await.items, 1100);

    // Completion is terminal: starting again changes nothing.
    let again = fresh(
        store_
            .start(&definition, &limits(), &op())
            .await
            .expect("restart"),
    );
    assert!(matches!(again, Control::Unchanged(_)), "{again:?}");
    assert_eq!(item_count(&pool, first).await, 700);
}

/// Insert `count` pending reminders that share one community, due time and
/// `created_at`, so only the event id tells them apart, straight into `events`.
async fn seed_tied_reminders(
    pool: &PgPool,
    community: CommunityId,
    count: i32,
    not_before: i64,
    created_at: i64,
) {
    sqlx::query(
        "INSERT INTO events \
         (community_id, id, pubkey, created_at, kind, tags, content, sig, d_tag, not_before) \
         SELECT $1, sha256(('tie' || n::text)::bytea), sha256('p'::bytea), \
                to_timestamp($2::bigint), $3, '[]'::jsonb, 'x', decode(repeat('00', 64), 'hex'), \
                'tie-' || n::text, $4::bigint \
         FROM generate_series(1, $5) n",
    )
    .bind(community.as_uuid())
    .bind(created_at)
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(not_before)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed tied reminders");
}

/// More reminders than one batch that all share a community, due time and
/// `created_at`: the event id is the only tiebreaker. The batch stops after
/// the first page and a new claim resumes it, and every reminder is queued
/// exactly once.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_pages_through_reminders_that_share_every_key_but_the_id() {
    let (pool, _scratch, db) = scratch("reminder_backfill_ties").await;
    let store_ = db.backfill_store();
    let community = community(&pool).await;
    let now = Utc::now().timestamp();
    seed_tied_reminders(&pool, community, 1300, now + 600, now - 5).await;
    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;

    let outcome = store_
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("first batch");
    assert_eq!(outcome, BatchOutcome::Advanced { items: 500 });
    assert_eq!(item_count(&pool, community).await, 500);
    store_.release(&claim).await.expect("release");

    let claim = claim_row(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert_eq!(
        outcomes,
        vec![
            BatchOutcome::Advanced { items: 500 },
            BatchOutcome::ReachedBound { items: 300 }
        ]
    );
    complete(&store_, &definition, &claim).await;

    // Every reminder has exactly one item: no key is skipped or repeated.
    let (rows, distinct, reminders): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT dedup_key), \
                (SELECT count(*) FROM events WHERE community_id = $1 AND kind = $2) \
         FROM outbox WHERE community_id = $1 AND kind = $3",
    )
    .bind(community.as_uuid())
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(REMINDER_DUE_KIND)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!((rows, distinct, reminders), (1300, 1300, 1300));
    assert_eq!(row(&store_, &definition).await.items, 1300);
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.is_ready(), "{readiness:?}");
}

/// A community being deleted whose reminders all have items changes nothing,
/// so it is not admitted and holds up nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_does_not_wait_for_a_deleting_community_with_nothing_to_queue() {
    let (pool, _scratch, db) = scratch("reminder_backfill_deferral").await;
    let store_ = db.backfill_store();
    let active = community(&pool).await;
    let deleting = community(&pool).await;
    let now = Utc::now().timestamp();
    store(&db, active, None, "active", Some(now + 60)).await;
    store(&db, deleting, None, "deleting", Some(now + 60)).await;
    drop_items(&pool, active).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting.as_uuid())
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let definition = ReminderDueItems::new().expect("definition");

    // The deleting community's item exists: it is not admitted.
    let claim = started(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert!(
        matches!(outcomes.last(), Some(BatchOutcome::ReachedBound { .. })),
        "{outcomes:?}"
    );
    complete(&store_, &definition, &claim).await;
    assert_eq!(item_count(&pool, active).await, 1);
    assert_eq!(item_count(&pool, deleting).await, 1);
}

/// A community being deleted may still be aborted, so the batch that reaches
/// one of its reminders without an item waits, rolls back whole and counts no
/// attempt.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_waits_for_a_deleting_community_with_a_reminder_to_queue() {
    let (pool, _scratch, db) = scratch("reminder_backfill_deferral2").await;
    let store_ = db.backfill_store();
    let active = community(&pool).await;
    let deleting = community(&pool).await;
    let now = Utc::now().timestamp();
    store(&db, active, None, "active", Some(now + 60)).await;
    store(&db, deleting, None, "deleting", Some(now + 60)).await;
    drop_items(&pool, active).await;
    drop_items(&pool, deleting).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting.as_uuid())
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;
    // Both communities are on the first page, so the whole batch rolls back.
    assert_eq!(
        run_batches(&store_, &definition, &claim).await,
        vec![BatchOutcome::Failed(Disposition::RetryScheduled)]
    );
    let waiting = row(&store_, &definition).await;
    assert_eq!(waiting.state, BackfillState::Running);
    assert_eq!(waiting.attempts, 0, "a deferral uses no retry attempt");
    assert_eq!(waiting.checkpoint, None, "no checkpoint passed the rows");
    assert_eq!(item_count(&pool, active).await, 0);
    assert_eq!(item_count(&pool, deleting).await, 0);

    // The deletion is aborted: the backfill finishes.
    sqlx::query("UPDATE communities SET deletion_state = 'active' WHERE id = $1")
        .bind(deleting.as_uuid())
        .execute(&pool)
        .await
        .expect("abort the deletion");
    let claim = claim_row(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store_, &definition, &claim).await;
    assert_eq!(item_count(&pool, active).await, 1);
    assert_eq!(item_count(&pool, deleting).await, 1);
}

/// A tombstoned community's reminders are skipped, because its deletion
/// removes them, and validation names them until they are gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_skips_a_gone_community_and_validation_names_its_reminders() {
    let (pool, _scratch, db) = scratch("reminder_backfill_gone").await;
    let store_ = db.backfill_store();
    let active = community(&pool).await;
    let gone = community(&pool).await;
    let now = Utc::now().timestamp();
    store(&db, active, None, "active", Some(now + 60)).await;
    store(&db, gone, None, "gone", Some(now + 60)).await;
    drop_items(&pool, active).await;
    drop_items(&pool, gone).await;
    sqlx::query("UPDATE communities SET deleted_at = now() WHERE id = $1")
        .bind(gone.as_uuid())
        .execute(&pool)
        .await
        .expect("tombstone the community");

    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    assert_eq!(item_count(&pool, active).await, 1);
    assert_eq!(item_count(&pool, gone).await, 0);
    assert_eq!(
        store_
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let record = row(&store_, &definition).await;
    assert_eq!(record.state, BackfillState::Failed);
    assert!(
        record
            .validation_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("1 pending reminders")),
        "{:?}",
        record.validation_detail
    );
}

/// A reminder stored without an item at a position the walk already passed
/// is not repaired, and validation fails instead of completing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn validation_fails_for_a_reminder_the_walk_missed() {
    let (pool, _scratch, db) = scratch("reminder_backfill_missed").await;
    let store_ = db.backfill_store();
    // Communities are walked in id order; the late one sorts first.
    let high = community_with_id(
        &pool,
        Uuid::from_u128(0x8000_0000_0000_0000_0000_0000_0000_0000),
    )
    .await;
    let low = community_with_id(&pool, Uuid::from_u128(1)).await;
    let now = Utc::now().timestamp();
    store(&db, high, None, "high", Some(now + 60)).await;
    drop_items(&pool, high).await;

    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    // An old relay stores one after the walk passed that position.
    store(&db, low, None, "late", Some(now + 60)).await;
    drop_items(&pool, low).await;
    assert_eq!(
        store_
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );
    assert_eq!(row(&store_, &definition).await.state, BackfillState::Failed);
    assert_eq!(item_count(&pool, low).await, 0);
}

/// A reminder stored without an item above the bound is neither visited nor
/// validated: the backfill completes, and only readiness sees it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn completion_can_be_green_while_readiness_is_false_for_a_row_above_the_bound() {
    let (pool, _scratch, db) = scratch("reminder_backfill_above").await;
    let store_ = db.backfill_store();
    let low = community_with_id(&pool, Uuid::from_u128(1)).await;
    let high = community_with_id(
        &pool,
        Uuid::from_u128(0x8000_0000_0000_0000_0000_0000_0000_0000),
    )
    .await;
    let now = Utc::now().timestamp();
    store(&db, low, None, "low", Some(now + 60)).await;
    drop_items(&pool, low).await;

    let definition = ReminderDueItems::new().expect("definition");
    let claim = started(&store_, &definition).await;
    // An old relay stores one after the bound was captured, above it.
    store(&db, high, None, "late", Some(now + 60)).await;
    drop_items(&pool, high).await;
    let outcomes = run_batches(&store_, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store_, &definition, &claim).await;
    assert_eq!(item_count(&pool, low).await, 1);
    assert_eq!(item_count(&pool, high).await, 0);

    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.completed);
    assert_eq!(readiness.pending_without_item, 1);
    assert!(!readiness.is_ready());
}

/// With no reminders there is nothing to cover, and the backfill completes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_over_no_reminders_completes() {
    let (_pool, _scratch, db) = scratch("reminder_backfill_empty").await;
    backfill(&db.backfill_store()).await;
}

/// The removal check needs the backfill completed and no pending reminder
/// without an item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_needs_a_completed_backfill_and_no_unqueued_reminder() {
    let (pool, _scratch, db) = scratch("reminder_backfill_ready").await;
    let community = community(&pool).await;
    let now = Utc::now().timestamp();
    store(&db, community, None, "ready", Some(now + 60)).await;
    drop_items(&pool, community).await;

    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(!readiness.completed);
    assert_eq!(readiness.pending_without_item, 1);
    assert!(!readiness.is_ready());

    backfill(&db.backfill_store()).await;
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.completed);
    assert_eq!(readiness.pending_without_item, 0);
    assert!(readiness.is_ready());

    // An old relay stores another after completion: not ready again.
    let late = self::community(&pool).await;
    store(&db, late, None, "after", Some(now + 60)).await;
    drop_items(&pool, late).await;
    let readiness = db
        .reminder_due_backfill_readiness(Scope::Fleet)
        .await
        .expect("readiness");
    assert!(readiness.completed);
    assert_eq!(readiness.pending_without_item, 1);
    assert!(!readiness.is_ready());
}
