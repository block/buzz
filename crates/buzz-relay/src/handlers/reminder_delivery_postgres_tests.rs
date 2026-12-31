//! Postgres-backed tests for NIP-ER due-time delivery through the outbox:
//! a reminder stored by ingest queues a due item, and the `reminder.due`
//! worker publishes it once, or nothing when its version is no longer live.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use buzz_core::kind::KIND_EVENT_REMINDER;
use buzz_core::CommunityId;
use buzz_db::reminder::{claim_token, DueReminderKey, REMINDER_DUE_KIND};
use buzz_db::Scope;
use buzz_outbox::{
    Claim, ClaimedItem, DbError, Finish, Finished, Handler, OutboxStore, Outcome, Policy, Queue,
    TickReport, Worker, MIN_LEASE,
};
use chrono::Utc;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::reminder_delivery::{deliver, deliver_with, scan_pass, DeliveryError, ReminderHandler};
use super::system_channel_postgres_tests::{fixture, Fixture};
use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth};
use crate::state::AppState;

fn reminder(keys: &Keys, d: &str, not_before: Option<i64>, created_at: i64) -> Event {
    let mut tags = vec![Tag::parse(["d", d]).unwrap()];
    if let Some(not_before) = not_before {
        tags.push(Tag::parse(["not_before", &not_before.to_string()]).unwrap());
    }
    EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "ciphertext")
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(created_at as u64))
        .sign_with_keys(keys)
        .expect("sign reminder")
}

/// Reminders are user-owned state, so the request needs `users:write`.
fn http_auth(keys: &Keys) -> IngestAuth {
    IngestAuth::Http {
        pubkey: keys.public_key(),
        scopes: vec![buzz_auth::Scope::UsersWrite],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    }
}

async fn store(f: &Fixture, keys: &Keys, event: Event) {
    let result = ingest_event(&f.state, &f.tenant, event, http_auth(keys))
        .await
        .unwrap_or_else(|error| panic!("ingest reminder: {error:?}"));
    assert!(result.accepted, "reminder refused: {}", result.message);
}

/// The outbox of one community. Tests share a database when run without
/// nextest's per-test databases, so a worker must not claim another test's items.
pub(super) struct OneCommunity {
    pub(super) store: OutboxStore,
    pub(super) community: CommunityId,
}

impl Queue for OneCommunity {
    async fn due_scopes(
        &self,
        kind: &'static str,
        skip: &[CommunityId],
        _limit: i64,
    ) -> Result<Vec<Scope>, DbError> {
        let scopes = OutboxStore::due_scopes(&self.store, &[kind], skip, 10_000).await?;
        Ok(scopes
            .into_iter()
            .filter(|scope| scope.community() == Some(self.community))
            .collect())
    }

    async fn claim(
        &self,
        scope: &Scope,
        kind: &'static str,
        limit: i64,
        lease: Duration,
    ) -> Result<Claim, DbError> {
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

/// Run one worker tick of the `reminder.due` kind over `f`'s community, with
/// `handler` and `policy`.
async fn tick_with<H: Handler>(f: &Fixture, handler: H, policy: Policy) -> TickReport {
    let queue = OneCommunity {
        store: f.state.db.outbox_store(),
        community: f.tenant.community(),
    };
    Worker::new(queue, handler, policy)
        .tick(&CancellationToken::new())
        .await
        .expect("worker tick")
}

/// Run one tick with the relay's own handler, publishing through `state`.
async fn tick(f: &Fixture, state: &Arc<AppState>) -> TickReport {
    tick_with(
        f,
        ReminderHandler::new(Arc::clone(state)),
        Policy::new(REMINDER_DUE_KIND),
    )
    .await
}

/// The relay's state with a Redis that refuses every publish.
async fn without_redis(f: &Fixture) -> Arc<AppState> {
    let mut broken = (*f.state).clone();
    let redis = buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("redis url");
    broken.pubsub = Arc::new(
        buzz_pubsub::PubSubManager::new("redis://127.0.0.1:1", redis)
            .await
            .expect("pubsub manager"),
    );
    Arc::new(broken)
}

/// The `created_at` a stored reminder was given.
fn created(event: &Event) -> chrono::DateTime<Utc> {
    chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("created_at")
}

/// The id of the due item queued for `event`.
async fn item_id(f: &Fixture, event: &Event) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM outbox WHERE community_id = $1 AND kind = $2 AND dedup_key = $3",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(REMINDER_DUE_KIND)
    .bind(event.id.to_hex())
    .fetch_one(f.state.db.pool())
    .await
    .expect("the reminder has an item")
}

/// What a worker that then crashed did: claim `event` with its item's token and
/// stop. Returns the token.
async fn claim_and_crash(f: &Fixture, event: &Event) -> i64 {
    let token = claim_token(item_id(f, event).await);
    let won = f
        .state
        .db
        .claim_due_reminder_with_stamp(
            Scope::channel_or_home(f.tenant.community(), None),
            event.id.as_bytes(),
            created(event),
            token,
        )
        .await
        .expect("claim");
    assert!(won, "the test's claim wins");
    token
}

async fn make_item_due(f: &Fixture) {
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE community_id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("make the item due");
}

async fn stamp(f: &Fixture, event: &Event) -> Option<i64> {
    sqlx::query_scalar("SELECT delivered_at FROM events WHERE community_id = $1 AND id = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(f.state.db.pool())
        .await
        .expect("read delivered_at")
}

async fn items(f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(REMINDER_DUE_KIND)
        .fetch_one(f.state.db.pool())
        .await
        .expect("count items")
}

async fn delivered(f: &Fixture, event: &Event) -> bool {
    let stamp: Option<i64> =
        sqlx::query_scalar("SELECT delivered_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(f.tenant.community().as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(f.state.db.pool())
            .await
            .expect("read delivered_at");
    stamp.is_some()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stored_reminder_is_queued_and_the_worker_delivers_it_once() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "worker-once", Some(now), now);
    store(&f, &keys, event.clone()).await;
    assert_eq!(items(&f).await, 1);

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(delivered(&f, &event).await);
    assert!(
        stamp(&f, &event).await.is_some_and(|stamp| stamp > 0),
        "the claim is confirmed with the delivery time"
    );
    assert_eq!(items(&f).await, 0, "a done item is deleted");

    assert_eq!(tick(&f, &f.state).await.claimed, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_replaced_version_is_never_delivered() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let first = reminder(&keys, "worker-replaced", Some(now), now - 5);
    // Completing the reminder replaces it with a version that has no `not_before`.
    let done = reminder(&keys, "worker-replaced", None, now);
    store(&f, &keys, first.clone()).await;
    store(&f, &keys, done.clone()).await;
    assert_eq!(items(&f).await, 1);

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(!delivered(&f, &done).await);
    assert_eq!(items(&f).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_publish_releases_the_claim_and_the_item_is_retried() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "worker-retry", Some(now), now);
    store(&f, &keys, event.clone()).await;

    // A relay whose Redis cannot be reached: the claim is taken, the publish
    // fails, the claim is released and the item stays queued.
    let report = tick(&f, &without_redis(&f).await).await;
    assert_eq!((report.claimed, report.retried), (1, 1), "{report:?}");
    assert!(!delivered(&f, &event).await, "the claim was released");
    assert_eq!(items(&f).await, 1);

    // The retry delivers once Redis is back.
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE community_id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("make the item due");
    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(delivered(&f, &event).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archived_community_is_not_delivered_to_and_its_item_waits() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "worker-archived", Some(now), now);
    store(&f, &keys, event.clone()).await;
    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("archive");

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.deferred), (1, 1), "{report:?}");
    assert!(!delivered(&f, &event).await);
    assert_eq!(items(&f).await, 1);

    let due_in: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM (next_attempt_at - now()))::float8 FROM outbox \
         WHERE community_id = $1 AND kind = $2",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(REMINDER_DUE_KIND)
    .fetch_one(f.state.db.pool())
    .await
    .expect("read due time");
    assert!(due_in > 300.0, "deferred only {due_in}s");
}

/// The worker reads a reminder, and the user then completes it. The shared
/// claim must refuse the stale version: a Redis that refuses every publish
/// would turn a claim that wins into an error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_reminder_replaced_after_it_was_read_is_not_published() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let first = reminder(&keys, "read-then-replaced", Some(now), now - 5);
    store(&f, &keys, first.clone()).await;
    let read = f
        .state
        .db
        .pending_reminder(
            Scope::channel_or_home(f.tenant.community(), None),
            first.id.as_bytes(),
            created(&first),
        )
        .await
        .expect("read")
        .expect("the reminder is pending");

    // The user completes it: the replacement soft-deletes the version read.
    store(&f, &keys, reminder(&keys, "read-then-replaced", None, now)).await;

    let broken = without_redis(&f).await;
    assert!(
        !deliver(&broken, &read.reminder, claim_token(Uuid::now_v7()))
            .await
            .expect("a refused claim publishes nothing"),
    );
    assert_eq!(stamp(&f, &first).await, None);
}

/// Same race through a deletion.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_reminder_deleted_after_it_was_read_is_not_published() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "read-then-deleted", Some(now), now);
    store(&f, &keys, event.clone()).await;
    let read = f
        .state
        .db
        .pending_reminder(
            Scope::channel_or_home(f.tenant.community(), None),
            event.id.as_bytes(),
            created(&event),
        )
        .await
        .expect("read")
        .expect("the reminder is pending");

    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .execute(f.state.db.pool())
        .await
        .expect("delete");

    let broken = without_redis(&f).await;
    assert!(
        !deliver(&broken, &read.reminder, claim_token(Uuid::now_v7()))
            .await
            .expect("no publish")
    );
    assert_eq!(stamp(&f, &event).await, None);
}

/// A stamp an old relay wrote: a random negative number, not any item's token.
const OLD_RELAYS_STAMP: i64 = -4_242_424_242_424_242_424;

/// A delivery stamped by a relay that predates the claim token is a delivery:
/// the worker must finish its item without publishing, whatever the sign of the
/// stamp. A publish would fail here, and be reported as a retry.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stamp_that_is_not_the_items_token_is_a_delivery() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "foreign-stamp", Some(now), now);
    store(&f, &keys, event.clone()).await;
    assert_ne!(claim_token(item_id(&f, &event).await), OLD_RELAYS_STAMP);
    sqlx::query("UPDATE events SET delivered_at = $3 WHERE community_id = $1 AND id = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(OLD_RELAYS_STAMP)
        .execute(f.state.db.pool())
        .await
        .expect("stamp as an old relay");

    let report = tick(&f, &without_redis(&f).await).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert_eq!(stamp(&f, &event).await, Some(OLD_RELAYS_STAMP));
    assert_eq!(items(&f).await, 0);
}

/// The confirmation of a published reminder is tried again, so one failed
/// write does not publish the reminder twice.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_confirmation_is_retried_before_the_item_is() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "confirm-retry", Some(now), now);
    store(&f, &keys, event.clone()).await;
    let read = f
        .state
        .db
        .pending_reminder(
            Scope::channel_or_home(f.tenant.community(), None),
            event.id.as_bytes(),
            created(&event),
        )
        .await
        .expect("read")
        .expect("the reminder is pending");
    let token = claim_token(item_id(&f, &event).await);

    let calls = AtomicUsize::new(0);
    let published = deliver_with(&f.state, &read.reminder, token, || {
        let call = calls.fetch_add(1, Ordering::SeqCst);
        let confirmed = f.state.db.confirm_due_reminder(
            Scope::channel_or_home(f.tenant.community(), None),
            &read.reminder.id,
            read.reminder.created_at,
            token,
        );
        async move {
            if call == 0 {
                Err(DbError::NotFound("injected".to_owned()))
            } else {
                confirmed.await
            }
        }
    })
    .await
    .expect("the second confirmation succeeds");
    assert!(published);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(stamp(&f, &event).await.is_some_and(|stamp| stamp > 0));
}

/// A confirmation that keeps failing releases the claim and reports the error,
/// so the item's retry delivers.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_confirmation_that_keeps_failing_releases_the_claim() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "confirm-fails", Some(now), now);
    store(&f, &keys, event.clone()).await;
    let read = f
        .state
        .db
        .pending_reminder(
            Scope::channel_or_home(f.tenant.community(), None),
            event.id.as_bytes(),
            created(&event),
        )
        .await
        .expect("read")
        .expect("the reminder is pending");
    let token = claim_token(item_id(&f, &event).await);

    let calls = AtomicUsize::new(0);
    let result = deliver_with(&f.state, &read.reminder, token, || {
        calls.fetch_add(1, Ordering::SeqCst);
        async { Err(DbError::NotFound("injected".to_owned())) }
    })
    .await;
    assert!(
        matches!(result, Err(DeliveryError::Confirm(_))),
        "{result:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(stamp(&f, &event).await, None, "the claim was released");

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(stamp(&f, &event).await.is_some_and(|stamp| stamp > 0));
}

/// A reminder stored before relays queued items has none. The scan queues it and
/// the worker delivers it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_scan_queues_a_reminder_stored_before_items_existed() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "pre-outbox", Some(now), now);
    store(&f, &keys, event.clone()).await;
    sqlx::query("DELETE FROM outbox WHERE community_id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("drop the item");
    assert_eq!(items(&f).await, 0);

    let next = scan_pass(&f.state, Utc::now().timestamp(), 100, None)
        .await
        .expect("scan");
    assert_eq!(next, None, "a short pass starts over");
    assert_eq!(items(&f).await, 1);
    assert!(!delivered(&f, &event).await, "the scan publishes nothing");
    // A second pass queues nothing more.
    scan_pass(&f.state, Utc::now().timestamp(), 100, None)
        .await
        .expect("scan");
    assert_eq!(items(&f).await, 1);

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(delivered(&f, &event).await);
}

/// Two reminders, the one that sorts first dead: its item failed, so the scan
/// keeps finding it. With a batch of one, the scan must move on past it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_scan_moves_past_a_dead_reminder_to_a_live_one() {
    let f = fixture().await;
    let mut keys = [Keys::generate(), Keys::generate()];
    keys.sort_by_key(|keys| keys.public_key().to_bytes());
    let [dead_keys, live_keys] = keys;
    let now = Utc::now().timestamp();
    let dead = reminder(&dead_keys, "dead", Some(now), now);
    let live = reminder(&live_keys, "live", Some(now), now);
    store(&f, &dead_keys, dead.clone()).await;
    store(&f, &live_keys, live.clone()).await;
    // The dead reminder's item failed and is kept; the live one has none.
    sqlx::query(
        "UPDATE outbox SET state = 'failed', finished_at = now(), next_attempt_at = NULL \
         WHERE community_id = $1 AND dedup_key = $2",
    )
    .bind(f.tenant.community().as_uuid())
    .bind(dead.id.to_hex())
    .execute(f.state.db.pool())
    .await
    .expect("fail the dead reminder's item");
    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND dedup_key = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(live.id.to_hex())
        .execute(f.state.db.pool())
        .await
        .expect("drop the live reminder's item");

    // The cursors the scan returns at the two rows. Read with a batch big enough
    // to hold every due reminder of a database that other tests share.
    let all = f
        .state
        .db
        .query_due_reminders(Scope::Fleet, Utc::now().timestamp(), 100_000, None)
        .await
        .expect("read the due reminders");
    let cursor_at = |event: &Event| {
        all.iter()
            .find(|row| row.id == event.id.as_bytes())
            .map(DueReminderKey::scan_cursor)
            .expect("the reminder is due")
    };
    let (dead_cursor, live_cursor) = (cursor_at(&dead), cursor_at(&live));

    // Walk the scan with a batch of one, and watch the cursors its own passes
    // return, not the queue: a scan of another test can queue the item too.
    // Other due reminders may sort in the way, so the walk is long, but it must
    // return the dead row's cursor and then move on to the live row's. Without
    // the cursor predicate it returns the same first row every time.
    let mut cursor = None;
    let mut seen_dead = false;
    let mut reached_live = false;
    for _ in 0..500 {
        cursor = scan_pass(&f.state, Utc::now().timestamp(), 1, cursor.as_ref())
            .await
            .expect("scan");
        if cursor.as_ref() == Some(&dead_cursor) {
            seen_dead = true;
        } else if cursor.as_ref() == Some(&live_cursor) {
            reached_live = true;
            break;
        }
    }
    assert!(seen_dead, "the scan returned the dead reminder's cursor");
    assert!(reached_live, "the scan moved past it to the live reminder");
    assert_eq!(items(&f).await, 2, "the live reminder was queued");
    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(delivered(&f, &live).await);
    assert!(!delivered(&f, &dead).await);
}

/// A pass that comes back short has reached the end, so the next one starts
/// over: a reminder that sorts before the cursor and became due since is found.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_scan_starts_over_after_a_short_pass() {
    let f = fixture().await;
    let mut keys = [Keys::generate(), Keys::generate()];
    keys.sort_by_key(|keys| keys.public_key().to_bytes());
    let [early_keys, late_keys] = keys;
    let now = Utc::now().timestamp();
    let late = reminder(&late_keys, "late", Some(now), now);
    let early = reminder(&early_keys, "early", Some(now + 3_600), now);
    store(&f, &late_keys, late.clone()).await;
    store(&f, &early_keys, early.clone()).await;
    sqlx::query("DELETE FROM outbox WHERE community_id = $1 AND dedup_key IN ($2, $3)")
        .bind(f.tenant.community().as_uuid())
        .bind(late.id.to_hex())
        .bind(early.id.to_hex())
        .execute(f.state.db.pool())
        .await
        .expect("drop the items");

    let cursor = scan_pass(&f.state, Utc::now().timestamp(), 1_000, None)
        .await
        .expect("scan");
    assert_eq!(cursor, None, "a short pass starts over");
    assert_eq!(items(&f).await, 1, "only the due reminder was queued");

    // The earlier reminder falls due.
    sqlx::query("UPDATE events SET not_before = $3 WHERE community_id = $1 AND id = $2")
        .bind(f.tenant.community().as_uuid())
        .bind(early.id.as_bytes().as_slice())
        .bind(now)
        .execute(f.state.db.pool())
        .await
        .expect("make it due");
    scan_pass(&f.state, Utc::now().timestamp(), 1_000, cursor.as_ref())
        .await
        .expect("scan");
    assert_eq!(items(&f).await, 2);
}

/// A relay that crashed on an item's claim of its fiftieth attempt, long after
/// the item was queued, left its token on the row. Reminder items have no
/// attempt cap or expiry, so the next claim runs the handler, which recognises
/// the token and publishes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claim_left_by_the_fiftieth_attempt_is_recovered() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "crash-at-fifty", Some(now), now);
    store(&f, &keys, event.clone()).await;
    sqlx::query(
        "UPDATE outbox SET attempts = 50, created_at = now() - interval '25 hours' \
         WHERE community_id = $1",
    )
    .bind(f.tenant.community().as_uuid())
    .execute(f.state.db.pool())
    .await
    .expect("age the item");
    let token = claim_and_crash(&f, &event).await;
    assert_eq!(stamp(&f, &event).await, Some(token));

    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert_eq!(report.abandoned, 0);
    assert!(stamp(&f, &event).await.is_some_and(|stamp| stamp > 0));
}

/// A handler that takes the claim, as the real one does, and then never
/// finishes.
struct StallsAfterClaim {
    state: Arc<AppState>,
    event: Event,
}

impl Handler for StallsAfterClaim {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        self.state
            .db
            .claim_due_reminder_with_stamp(
                Scope::channel_or_home(item.community, item.channel_id),
                self.event.id.as_bytes(),
                created(&self.event),
                claim_token(item.id),
            )
            .await
            .expect("claim");
        std::future::pending::<()>().await;
        Outcome::Done
    }
}

/// A handler that stalls on the item's fiftieth attempt is abandoned at its
/// lease. The item stays pending with its token on the row, and the next claim
/// publishes: a retry on a late attempt does not fail the item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_handler_abandoned_on_the_fiftieth_attempt_is_retried() {
    let f = fixture().await;
    let keys = Keys::generate();
    let now = Utc::now().timestamp();
    let event = reminder(&keys, "stall-at-fifty", Some(now), now);
    store(&f, &keys, event.clone()).await;
    sqlx::query("UPDATE outbox SET attempts = 49 WHERE community_id = $1")
        .bind(f.tenant.community().as_uuid())
        .execute(f.state.db.pool())
        .await
        .expect("set the attempts");
    let token = claim_token(item_id(&f, &event).await);

    let stalled = tick_with(
        &f,
        StallsAfterClaim {
            state: Arc::clone(&f.state),
            event: event.clone(),
        },
        Policy {
            lease: MIN_LEASE,
            ..Policy::new(REMINDER_DUE_KIND)
        },
    )
    .await;
    assert_eq!((stalled.claimed, stalled.retried), (1, 1), "{stalled:?}");
    assert_eq!(stalled.failed, 0, "{stalled:?}");
    let (state, attempts): (String, i32) =
        sqlx::query_as("SELECT state, attempts FROM outbox WHERE community_id = $1 AND kind = $2")
            .bind(f.tenant.community().as_uuid())
            .bind(REMINDER_DUE_KIND)
            .fetch_one(f.state.db.pool())
            .await
            .expect("read the item");
    assert_eq!((state.as_str(), attempts), ("pending", 50));
    assert_eq!(stamp(&f, &event).await, Some(token));

    make_item_due(&f).await;
    let report = tick(&f, &f.state).await;
    assert_eq!((report.claimed, report.done), (1, 1), "{report:?}");
    assert!(stamp(&f, &event).await.is_some_and(|stamp| stamp > 0));
}
