//! The activation marker of the per-user mentions index: which paths queue
//! items before and after it, and the barrier that makes every path that read
//! "not activated" commit before the first index write.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::PgPool;
use tokio::time::timeout;

use super::{count, event, fixture, inactive_fixture, mention, now, Fixture};
use crate::channel::{ChannelType, ChannelVisibility};
use crate::user_mentions::{activate, try_activate, MarkerPause, MARKER_READ};
use crate::{Db, Scope};

const BOUND: Duration = Duration::from_secs(20);

async fn queued(f: &Fixture) -> i64 {
    count(
        &f.db.pool,
        "SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = 'user_mentions'",
        f.community,
    )
    .await
}

async fn marked(pool: &PgPool) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_mentions_activation)")
        .fetch_one(pool)
        .await
        .expect("marker")
}

/// Wait, for a bounded time, until a backend whose statement is a `LOCK TABLE`
/// of the marker is blocked on backend `pid`. No sleep stands in for the wait:
/// the lock manager says who is blocked.
async fn wait_until_lock_blocked_on(pool: &PgPool, pid: i32) {
    let deadline = Instant::now() + BOUND;
    while Instant::now() < deadline {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE query LIKE 'LOCK TABLE user_mentions_activation%' \
               AND $1 = ANY(pg_blocking_pids(pid))",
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
    panic!("no marker lock became blocked on backend {pid}");
}

/// A removal that pauses after it read the marker and before it commits: the
/// production contact-list replacement, run with the marker read paused.
struct PausedRemoval {
    pause: Arc<MarkerPause>,
    task: tokio::task::JoinHandle<()>,
    backend: i32,
}

async fn pause_removal(f: &Arc<Fixture>, author: &Keys, who: &Keys, secs: u64) -> PausedRemoval {
    let pause = MarkerPause::new();
    let task = {
        let (f, author, who) = (Arc::clone(f), author.clone(), who.clone());
        tokio::spawn(MARKER_READ.scope(Arc::clone(&pause), async move {
            f.replace_contact_list(&author, &[&who], secs).await;
        }))
    };
    timeout(BOUND, pause.reached.notified())
        .await
        .expect("the removal reads the marker");
    let backend = pause
        .backend
        .lock()
        .expect("backend slot")
        .expect("the paused backend");
    PausedRemoval {
        pause,
        task,
        backend,
    }
}

impl PausedRemoval {
    async fn finish(self) {
        self.pause.release.notify_one();
        timeout(BOUND, self.task)
            .await
            .expect("the removal finishes")
            .expect("the removal task");
    }
}

/// Before activation neither the add path nor the removal path queues an
/// item, so a deployment that never turns the index on accumulates nothing.
/// After it, both queue.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn before_activation_the_add_and_remove_paths_queue_nothing() {
    let f = inactive_fixture().await;
    let (a, b, author) = (Keys::generate(), Keys::generate(), Keys::generate());

    f.write_message(&event(9, "hi", vec![mention(&a)], now()), true)
        .await; // the add path
    f.replace_contact_list(&author, &[&a], now() - 10).await;
    f.replace_contact_list(&author, &[&b], now()).await; // the remove path
    assert_eq!(queued(&f).await, 0, "nothing is queued before activation");
    assert_eq!(f.all_user_rows().await, 0);
    assert!(!marked(&f.db.pool).await);

    activate(&f.db.pool).await.expect("activate");
    assert!(marked(&f.db.pool).await);
    f.write_message(&event(9, "hi again", vec![mention(&a)], now()), true)
        .await;
    f.replace_contact_list(&author, &[&a], now() + 10).await;
    f.replace_contact_list(&author, &[&b], now() + 20).await;
    assert!(
        queued(&f).await >= 3,
        "the add and the remove paths queue after activation"
    );
}

/// Activation holds its exclusive lock when a removal starts. The removal
/// waits for it (it is blocked on the activation's backend), reads the
/// marker after the lock with a fresh snapshot, sees it set, and queues the
/// cleanup. A removal that read the marker before it waited would have queued
/// nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_removal_that_waits_behind_activation_sees_it_and_queues_cleanup() {
    let f = Arc::new(inactive_fixture().await);
    let (author, who) = (Keys::generate(), Keys::generate());
    f.replace_contact_list(&author, &[&who], now() - 10).await;
    assert_eq!(queued(&f).await, 0);

    // The activation transaction: marker inserted, not committed.
    let mut holder = f.db.pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE user_mentions_activation IN EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .expect("lock");
    sqlx::query("INSERT INTO user_mentions_activation DEFAULT VALUES")
        .execute(&mut *holder)
        .await
        .expect("marker");
    let holder_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .expect("pid");

    let removal = {
        let (f, author, who) = (Arc::clone(&f), author.clone(), Keys::generate());
        tokio::spawn(async move { f.replace_contact_list(&author, &[&who], now()).await })
    };
    wait_until_lock_blocked_on(&f.db.pool, holder_backend).await;
    assert!(!removal.is_finished());
    holder.commit().await.expect("commit activation");
    timeout(BOUND, removal)
        .await
        .expect("the removal finishes")
        .expect("removal task");

    let items = f.outbox_items().await;
    assert!(
        items
            .iter()
            .any(|(_, recipients)| recipients == &vec![who.public_key().to_hex()]),
        "the removal queued the cleanup for the retired list: {items:?}"
    );
}

/// A replaceable write that read "not activated" and has not committed holds
/// activation off: activation is blocked on it. After both commit, the first
/// index write finds no row for the retired event. Without the barrier the
/// activation would finish first, the index write would read the event while
/// the removal was still in flight, and its row would outlive the removal.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activation_waits_for_a_replaceable_removal_in_flight() {
    let f = Arc::new(inactive_fixture().await);
    let (author, who, next) = (Keys::generate(), Keys::generate(), Keys::generate());
    let first = f.replace_contact_list(&author, &[&who], now() - 10).await;

    let removal = pause_removal(&f, &author, &next, now()).await;
    let activation = {
        let pool = f.db.pool.clone();
        tokio::spawn(async move { activate(&pool).await })
    };
    wait_until_lock_blocked_on(&f.db.pool, removal.backend).await;
    assert!(!activation.is_finished());
    assert!(!marked(&f.db.pool).await, "activation has not committed");

    removal.finish().await;
    timeout(BOUND, activation)
        .await
        .expect("activation finishes")
        .expect("activation task")
        .expect("activate");
    assert!(marked(&f.db.pool).await);

    // The first index write, as the backfill or a worker would make it.
    f.index(&first, &[&who]).await;
    assert!(
        f.user_rows(first.id.as_bytes()).await.is_empty(),
        "no row for the retired event"
    );
}

/// A channel with one member and a relay key that signs its roster snapshots.
struct Roster {
    channel: uuid::Uuid,
    relay: Keys,
    creator: Keys,
}

impl Roster {
    async fn new(f: &Fixture) -> Self {
        let creator = Keys::generate();
        f.db.ensure_user(Scope::Home(f.community), creator.public_key().as_bytes())
            .await
            .expect("user");
        let channel =
            f.db.create_channel(
                Scope::Home(f.community),
                "roster",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                creator.public_key().as_bytes(),
                None,
            )
            .await
            .expect("channel")
            .id;
        Self {
            channel,
            relay: Keys::generate(),
            creator,
        }
    }

    /// Replace the roster snapshot, through `db`, with one made at `secs`.
    /// The roster names the creator, so each replacement retires one
    /// mention row.
    async fn replace(&self, db: &Db, f: &Fixture, secs: u64) -> nostr::Event {
        let event = EventBuilder::new(Kind::Custom(39002), "")
            .tags([
                Tag::identifier(self.channel.to_string()),
                Tag::parse(["p", &self.creator.public_key().to_hex(), "", "owner"]).expect("p"),
            ])
            .custom_created_at(nostr::Timestamp::from(secs))
            .sign_with_keys(&self.relay)
            .expect("roster");
        let mut snapshot = db
            .lock_member_snapshot(
                Scope::Channel(f.community, self.channel),
                &self.relay.public_key().to_bytes(),
            )
            .await
            .expect("lock snapshot");
        snapshot
            .replace_member_event(&event)
            .await
            .expect("replace roster");
        snapshot.release().await.expect("commit roster");
        event
    }
}

/// The same barrier for the roster writer: a replacement paused after its
/// marker read holds activation off, and one that starts after activation
/// queues the cleanup.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_roster_removal_in_flight_holds_activation_and_one_after_it_queues_cleanup() {
    let f = Arc::new(inactive_fixture().await);
    let roster = Arc::new(Roster::new(&f).await);
    roster.replace(&f.db, &f, now() - 20).await;
    roster.replace(&f.db, &f, now() - 10).await; // a removal, before activation
    assert_eq!(queued(&f).await, 0);

    let pause = MarkerPause::new();
    let removal = {
        let (f, roster) = (Arc::clone(&f), Arc::clone(&roster));
        tokio::spawn(MARKER_READ.scope(Arc::clone(&pause), async move {
            roster.replace(&f.db, &f, now()).await
        }))
    };
    timeout(BOUND, pause.reached.notified())
        .await
        .expect("the roster writer reads the marker");
    let backend = pause.backend.lock().expect("slot").expect("backend");
    let activation = {
        let pool = f.db.pool.clone();
        tokio::spawn(async move { activate(&pool).await })
    };
    wait_until_lock_blocked_on(&f.db.pool, backend).await;
    assert!(!activation.is_finished());
    pause.release.notify_one();
    timeout(BOUND, removal)
        .await
        .expect("roster")
        .expect("task");
    timeout(BOUND, activation)
        .await
        .expect("activation")
        .expect("task")
        .expect("activate");

    roster.replace(&f.db, &f, now() + 10).await;
    let items = f.outbox_items().await;
    assert_eq!(
        items.len(),
        2,
        "the new roster's item and the cleanup of the old one: {items:?}"
    );
}

/// Activation never makes a long removal stall the writers behind it: its
/// lock request gives up after a short wait and rolls back, so a new removal
/// is not queued behind it, and it succeeds once the holder commits.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activation_gives_up_behind_a_long_removal_and_does_not_stall_new_ones() {
    let f = Arc::new(inactive_fixture().await);
    let (author, other, who, next) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    f.replace_contact_list(&author, &[&who], now() - 10).await;
    f.replace_contact_list(&other, &[&who], now() - 10).await;
    let holder = pause_removal(&f, &author, &next, now()).await;

    let started = Instant::now();
    assert!(
        !try_activate(&f.db.pool).await.expect("attempt"),
        "activation times out behind the removal"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!marked(&f.db.pool).await);

    // A new removal goes through without waiting for the holder.
    timeout(
        Duration::from_secs(5),
        f.replace_contact_list(&other, &[&next], now()),
    )
    .await
    .expect("a new removal is not queued behind a timed-out activation");

    holder.finish().await;
    activate(&f.db.pool).await.expect("activate");
    assert!(marked(&f.db.pool).await);
}

/// A relay with the feature on has filled the index. A deletion process that
/// has no feature setting at all (a second handle on the database, with
/// nothing set in it) retires the events, and the cleanup it queues makes the
/// real worker remove the stale rows. Through the replaceable writer and the
/// roster writer; the message erasure is in the content-batch tests.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_process_without_the_feature_setting_still_queues_cleanup() {
    let f = fixture().await;
    let (author, who, next) = (Keys::generate(), Keys::generate(), Keys::generate());
    let roster = Roster::new(&f).await;
    // The enabled relay fills the index.
    let first = f.replace_contact_list(&author, &[&who], now() - 10).await;
    let old_roster = roster.replace(&f.db, &f, now() - 10).await;
    let scopes = [
        Scope::Home(f.community),
        Scope::Channel(f.community, roster.channel),
    ];
    for scope in &scopes {
        for item in f.claim(scope).await {
            f.indexer().apply(&item).await.expect("index");
        }
    }
    assert_eq!(f.user_rows(first.id.as_bytes()).await.len(), 1);
    assert_eq!(f.user_rows(old_roster.id.as_bytes()).await.len(), 1);

    // The other process: its own pool, no feature setting.
    let other = Db::from_pool(
        PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect"),
    );
    let replacement = EventBuilder::new(Kind::ContactList, "")
        .tags([mention(&next)])
        .custom_created_at(nostr::Timestamp::from(now()))
        .sign_with_keys(&author)
        .expect("contact list");
    other
        .replace_addressable_event(Scope::Home(f.community), &replacement)
        .await
        .expect("replace");
    roster.replace(&other, &f, now()).await;
    for scope in &scopes {
        let items = f.claim(scope).await;
        assert!(!items.is_empty(), "the other process queued items");
        for item in items {
            other
                .user_mention_indexer()
                .apply(&item)
                .await
                .expect("apply");
        }
    }
    assert!(
        f.user_rows(first.id.as_bytes()).await.is_empty(),
        "the worker removed the retired list's row"
    );
    assert!(
        f.user_rows(old_roster.id.as_bytes()).await.is_empty(),
        "and the retired roster's row"
    );
}

/// The marker belongs to its database: a second database in the same process
/// stays inactive after the first activates, and queues nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_second_database_stays_inactive_after_the_first_activates() {
    let (first, second) = (inactive_fixture().await, inactive_fixture().await);
    let (author, who, next) = (Keys::generate(), Keys::generate(), Keys::generate());
    activate(&first.db.pool).await.expect("activate");

    for f in [&first, &second] {
        f.replace_contact_list(&author, &[&who], now() - 10).await;
        f.replace_contact_list(&author, &[&next], now()).await;
    }
    assert!(queued(&first).await >= 2, "the activated database queues");
    assert_eq!(queued(&second).await, 0, "the other one does not");
    assert!(!marked(&second.db.pool).await);
}

/// After activation a queueing path still takes `ROW SHARE` and reads the
/// marker: with another session holding the marker table `EXCLUSIVE` it waits,
/// and it queues once that session lets go. In production only activation
/// takes `EXCLUSIVE`, and it stops once the marker is committed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_activated_writer_still_takes_the_marker_lock() {
    let f = Arc::new(inactive_fixture().await);
    let (author, who, next) = (Keys::generate(), Keys::generate(), Keys::generate());
    activate(&f.db.pool).await.expect("activate");
    f.replace_contact_list(&author, &[&who], now() - 10).await;

    let mut holder = f.db.pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE user_mentions_activation IN EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .expect("lock");
    let holder_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .expect("pid");
    let before = queued(&f).await;
    let removal = {
        let (f, author) = (Arc::clone(&f), author.clone());
        tokio::spawn(async move { f.replace_contact_list(&author, &[&next], now()).await })
    };
    wait_until_lock_blocked_on(&f.db.pool, holder_backend).await;
    assert!(!removal.is_finished());
    holder.rollback().await.expect("release");
    timeout(BOUND, removal)
        .await
        .expect("the removal finishes")
        .expect("removal task");
    assert!(queued(&f).await > before, "the removal queued its cleanup");
}

/// An activator that lost the race to another pod stops requesting
/// `EXCLUSIVE` once that pod commits the marker. A writer holds `ROW SHARE`
/// throughout, so every attempt times out; the activator still returns,
/// because it reads the committed marker before its next attempt.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_waiting_activator_stops_once_another_commits_the_marker() {
    let f = inactive_fixture().await;
    let mut writer = f.db.pool.begin().await.expect("begin");
    sqlx::query("LOCK TABLE user_mentions_activation IN ROW SHARE MODE")
        .execute(&mut *writer)
        .await
        .expect("row share");
    let writer_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .expect("pid");

    let activator = {
        let pool = f.db.pool.clone();
        tokio::spawn(async move { activate(&pool).await })
    };
    // The activator is past its first marker read once its lock request
    // waits on the writer.
    wait_until_lock_blocked_on(&f.db.pool, writer_backend).await;

    // Another pod commits the marker. `ROW EXCLUSIVE` does not conflict with
    // the writer's `ROW SHARE`.
    sqlx::query("INSERT INTO user_mentions_activation DEFAULT VALUES ON CONFLICT DO NOTHING")
        .execute(&f.db.pool)
        .await
        .expect("commit the marker");

    timeout(BOUND, activator)
        .await
        .expect("the activator stops once the marker is committed")
        .expect("activator task")
        .expect("activate");
    writer.rollback().await.expect("release the writer");
}
