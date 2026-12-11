//! The worker that fills the per-user mentions index (`user_mentions`) from
//! the outbox items the event writers queue.

use std::time::Duration;

use buzz_db::user_mentions::{Applied, UserMentionIndexer, OUTBOX_KIND};
use buzz_db::{Db, DbError};
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Items one batch runs at once. Each applies at most
/// `RECIPIENTS_PER_ITEM` users a few at a time under the indexer's own cap, so
/// this bounds the claim, not the database load.
const BATCH: i64 = 32;

/// How long an idle worker waits before it looks for due items again.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

struct UserMentionsHandler(UserMentionIndexer);

impl Handler for UserMentionsHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        outcome(self.0.apply(item).await)
    }
}

/// An unreadable item can never succeed; any other error may later. An item
/// whose event changed while it wrote runs again.
fn outcome(result: Result<Applied, DbError>) -> Outcome {
    match result {
        Ok(Applied::Done) => Outcome::Done,
        Ok(Applied::Changed) => Outcome::Retry {
            error: "the event changed while its mentions were written".to_owned(),
            after: None,
        },
        Err(DbError::InvalidData(error)) => Outcome::Fail { error },
        Err(error) => Outcome::Retry {
            error: error.to_string(),
            after: None,
        },
    }
}

/// The worker's settings. Items carry no attempt limit and no expiry, so a
/// failure only delays them, at the policy's capped backoff.
fn policy() -> Policy {
    let mut policy = Policy::new(OUTBOX_KIND);
    policy.batch = BATCH;
    policy.poll_interval = POLL_INTERVAL;
    policy
}

/// Start the worker and return its task at once. The task activates the
/// index first, retrying until the marker commits, and stays idle until then.
/// Serving never waits for it, and a failure to activate never stops the
/// relay: a long removal transaction only delays indexing. The task stops once
/// `shutdown` is cancelled, whether it is still activating or running.
pub async fn spawn(db: &Db, shutdown: CancellationToken) -> JoinHandle<()> {
    let db = db.clone();
    tokio::spawn(async move {
        if !activate(&db, &shutdown).await {
            return;
        }
        let worker = Worker::new(
            db.outbox_store(),
            UserMentionsHandler(db.user_mention_indexer()),
            policy(),
        );
        worker.run(shutdown).await;
    })
}

/// Retry [`Db::activate_user_mentions`] until it commits, backing off
/// with jitter between failures. Returns false if `shutdown` came first.
async fn activate(db: &Db, shutdown: &CancellationToken) -> bool {
    let mut delay = Duration::from_millis(500);
    loop {
        let activated = tokio::select! {
            () = shutdown.cancelled() => return false,
            result = db.activate_user_mentions() => result,
        };
        match activated {
            Ok(()) => return true,
            Err(error) => {
                tracing::warn!(error_kind = %error.kind(), "activating the user mentions index failed; retrying");
            }
        }
        let jitter =
            Duration::from_millis(rand::random::<u64>() % (delay.as_millis() as u64 / 2 + 1));
        tokio::select! {
            () = shutdown.cancelled() => return false,
            () = tokio::time::sleep(delay + jitter) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unreadable_item_fails_for_good() {
        assert_eq!(outcome(Ok(Applied::Done)), Outcome::Done);
        assert!(matches!(
            outcome(Ok(Applied::Changed)),
            Outcome::Retry { after: None, .. }
        ));
        assert!(matches!(
            outcome(Err(DbError::InvalidData("bad payload".into()))),
            Outcome::Fail { .. }
        ));
        assert!(matches!(
            outcome(Err(DbError::InvalidTimestamp(-1))),
            Outcome::Retry { after: None, .. }
        ));
    }

    mod postgres_tests {
        use super::*;
        use crate::test_support::ScratchDatabase;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// The real handler behind a database outage: the first `outage` calls
        /// fail, then it reaches the database again.
        struct Outage {
            inner: UserMentionsHandler,
            outage: Arc<AtomicUsize>,
        }

        impl Handler for Outage {
            async fn handle(&self, item: &ClaimedItem) -> Outcome {
                let failing = self
                    .outage
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
                if failing {
                    return Outcome::Retry {
                        error: "database unreachable".to_owned(),
                        after: None,
                    };
                }
                self.inner.handle(item).await
            }
        }

        fn mention_list(author: &nostr::Keys, who: &nostr::Keys, secs: u64) -> nostr::Event {
            nostr::EventBuilder::new(nostr::Kind::ContactList, "")
                .tags([nostr::Tag::parse(["p", who.public_key().to_hex().as_str()]).expect("tag")])
                .custom_created_at(nostr::Timestamp::from(secs))
                .sign_with_keys(author)
                .expect("event")
        }

        async fn rows(db: &Db, community: uuid::Uuid) -> i64 {
            sqlx::query_scalar("SELECT count(*) FROM user_mentions WHERE community_id = $1")
                .bind(community)
                .fetch_one(db.pool())
                .await
                .expect("count")
        }

        async fn until(db: &Db, community: uuid::Uuid, want: i64) -> bool {
            for _ in 0..200 {
                if rows(db, community).await == want {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        }

        async fn marked(db: &Db) -> bool {
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_mentions_activation)")
                .fetch_one(db.pool())
                .await
                .expect("marker")
        }

        /// Starting the worker never waits for activation. A removal transaction
        /// holds the marker table open, so the marker cannot commit: the relay
        /// still starts and writes still go through, nothing is queued and the
        /// worker stays idle. When the holder commits, activation commits, the
        /// event writers queue, and the worker drains the queue.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn startup_does_not_wait_for_activation_and_the_worker_runs_once_it_commits() {
            let scratch = ScratchDatabase::migrated("mentions_start").await;
            let db = scratch.db.clone();
            let community = uuid::Uuid::new_v4();
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community)
                .bind(format!("start-{}.example", community.simple()))
                .execute(db.pool())
                .await
                .expect("community");
            let scope = buzz_db::Scope::Home(buzz_core::CommunityId::from_uuid(community));
            let (author, who, other) = (
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
            );
            let now = nostr::Timestamp::now().as_secs();

            // A removal transaction in flight: it holds ROW SHARE on the marker table.
            let mut holder = db.pool().begin().await.expect("begin");
            sqlx::query("LOCK TABLE user_mentions_activation IN ROW SHARE MODE")
                .execute(&mut *holder)
                .await
                .expect("lock");
            let holder_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *holder)
                .await
                .expect("pid");

            let shutdown = CancellationToken::new();
            let task = tokio::time::timeout(Duration::from_secs(2), spawn(&db, shutdown.clone()))
                .await
                .expect("startup does not wait for the marker");

            // Activation is trying and blocked behind the holder.
            let mut waiting = false;
            for _ in 0..200 {
                waiting = sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE query LIKE 'LOCK TABLE user_mentions_activation IN EXCLUSIVE%' \
                       AND $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(holder_backend)
                .fetch_one(db.pool())
                .await
                .expect("blocked")
                    > 0;
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(waiting, "activation waits for the removal in flight");

            // Serving goes on: writes are admitted, queue nothing, and the marker
            // and the worker are still inactive.
            tokio::time::timeout(Duration::from_secs(10), async {
                db.replace_addressable_event(scope.clone(), &mention_list(&author, &who, now - 20))
                    .await
                    .expect("first list");
                db.replace_addressable_event(
                    scope.clone(),
                    &mention_list(&author, &other, now - 10),
                )
                .await
                .expect("second list");
            })
            .await
            .expect("writes are served while activation waits");
            assert!(!marked(&db).await);
            assert_eq!(rows(&db, community).await, 0);
            assert!(!task.is_finished());

            // The holder commits: activation commits and the worker starts.
            holder.commit().await.expect("release");
            let mut active = false;
            for _ in 0..200 {
                if marked(&db).await {
                    active = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(active, "activation commits once the holder is gone");

            // Queued work drains: a list that mentions `who` is indexed, and its
            // replacement removes the row.
            db.replace_addressable_event(scope.clone(), &mention_list(&author, &who, now))
                .await
                .expect("third list");
            assert!(until(&db, community, 1).await, "the worker indexes the row");
            db.replace_addressable_event(scope, &mention_list(&author, &other, now + 10))
                .await
                .expect("fourth list");
            assert!(
                until_only(&db, community, &other).await,
                "and takes it back"
            );

            shutdown.cancel();
            task.await.expect("the worker stops");
        }

        /// Shutdown cancels a worker that is still activating.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn shutdown_stops_a_worker_that_is_still_activating() {
            let scratch = ScratchDatabase::migrated("mentions_start").await;
            let db = scratch.db.clone();
            let mut holder = db.pool().begin().await.expect("begin");
            sqlx::query("LOCK TABLE user_mentions_activation IN ROW SHARE MODE")
                .execute(&mut *holder)
                .await
                .expect("lock");
            let shutdown = CancellationToken::new();
            let task = spawn(&db, shutdown.clone()).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(!task.is_finished());
            shutdown.cancel();
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("the worker stops while activating")
                .expect("task");
            assert!(!marked(&db).await);
            holder.rollback().await.expect("release");
        }

        /// A scratch database is dropped when the test panics before its end.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn a_scratch_database_is_dropped_after_an_early_panic() {
            let scratch = ScratchDatabase::migrated("mentions_start").await;
            let name = scratch.name().to_owned();
            let outcome = tokio::spawn(async move {
                let _scratch = scratch;
                panic!("a test that fails before its cleanup");
            })
            .await;
            assert!(outcome.is_err(), "the task panicked");
            let admin = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("admin");
            let left: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_database WHERE datname = $1")
                    .bind(&name)
                    .fetch_one(&admin)
                    .await
                    .expect("count");
            assert_eq!(left, 0, "the guard dropped {name}");
        }

        /// A cleanup item must not be pruned after repeated failures: nothing
        /// would record which recipients still hold a stale row. The real worker,
        /// with the real handler behind a simulated outage, fails the cleanup
        /// well past ten times and then removes the row.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn a_cleanup_item_outlives_an_outage_longer_than_ten_attempts() {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect test database");
            buzz_db::user_mentions::activate(&pool)
                .await
                .expect("activate the index");
            let db = Db::from_pool(pool);
            let community = uuid::Uuid::new_v4();
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community)
                .bind(format!("outage-{}.example", community.simple()))
                .execute(db.pool())
                .await
                .expect("community");
            let scope = buzz_db::Scope::Home(buzz_core::CommunityId::from_uuid(community));

            let outage = Arc::new(AtomicUsize::new(0));
            let mut settings = policy();
            settings.poll_interval = Duration::from_millis(100);
            settings.backoff_base = Duration::from_millis(100);
            settings.backoff_max = Duration::from_millis(100);
            let shutdown = CancellationToken::new();
            let worker = Worker::new(
                db.outbox_store(),
                Outage {
                    inner: UserMentionsHandler(db.user_mention_indexer()),
                    outage: Arc::clone(&outage),
                },
                settings,
            );
            let task = tokio::spawn(worker.run(shutdown.clone()));

            // A list that mentions `who` is indexed.
            let (author, who, other) = (
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
            );
            let now = nostr::Timestamp::now().as_secs();
            db.replace_addressable_event(scope.clone(), &mention_list(&author, &who, now - 10))
                .await
                .expect("first list");
            assert!(until(&db, community, 1).await, "the row is indexed");

            // The database becomes unreachable for the handler, and the list is
            // replaced: the old row is stale and only the queued item knows.
            outage.store(30, Ordering::SeqCst);
            db.replace_addressable_event(scope, &mention_list(&author, &other, now))
                .await
                .expect("second list");
            assert!(
                until(&db, community, 1).await && outage.load(Ordering::SeqCst) > 0,
                "the stale row is still there during the outage"
            );
            // The outage ends: failures (each of the two queued items fails past the old limit of ten)
            // later the item still runs and the row for `who` goes.
            assert!(
                until_only(&db, community, &other).await,
                "the stale row is removed"
            );
            assert_eq!(outage.load(Ordering::SeqCst), 0);

            shutdown.cancel();
            task.await.expect("worker stops");
        }

        /// Waits until the community's only row is `who`'s.
        async fn until_only(db: &Db, community: uuid::Uuid, who: &nostr::Keys) -> bool {
            for _ in 0..300 {
                let held: Vec<String> = sqlx::query_scalar(
                    "SELECT pubkey_hex FROM user_mentions WHERE community_id = $1",
                )
                .bind(community)
                .fetch_all(db.pool())
                .await
                .expect("rows");
                if held == vec![who.public_key().to_hex()] {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            false
        }
    }
}
