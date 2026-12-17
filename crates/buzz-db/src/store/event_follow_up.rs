//! App-owned follow-up work for a newly inserted `events` row.
//!
//! Four pieces of work follow every durable event insert:
//!
//! - **Push match enqueue.** Eligible event IDs and signed timestamps are staged
//!   in memory. Commit submits them to a bounded best-effort worker using a
//!   dedicated connection.
//!   Push errors, delays, overload, and shutdown can drop wakes, never messages.
//! - **Search outbox.** A searchable event queues a durable `search_outbox`
//!   row in the same transaction when search indexing is enabled (see
//!   [`crate::search_outbox`]).
//! - **Reminder due item.** A reminder (`kind:30300`) with a `not_before` queues
//!   a due item in the generic outbox in the same transaction (see
//!   [`crate::reminder`]).
//! - **Channel TTL refresh.** A channel-scoped event pushes its ephemeral
//!   channel's `ttl_deadline` forward. [`CommunityTx`] records the channel and
//!   runs the refresh as the last statement before COMMIT (see
//!   [`refresh_channel_ttls`]). A refresh failure is logged and counted, and
//!   the event still commits.
//!
//! This replaced the `events_enqueue_push_match` and `events_refresh_channel_ttl`
//! triggers (migrations 0023, 0024, 0040; retired by 0063 and 0065), so nothing
//! in the database does this work any more. Every production
//! `INSERT INTO events` must call this module, enforced by source-policy tests.

use std::collections::BTreeSet;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{CommunityTx, DbError, Result};

/// Event kinds that wake push subscribers. Keep identical to the relay's
/// validated NIP-PL descriptor.
pub(crate) const PUSH_MATCH_KINDS: [i32; 4] = [9, 40002, 45001, 45003];

/// Kind 9007 creates the channel and initializes its deadline itself.
const KIND_CHANNEL_CREATE: i32 = 9007;

/// SQLSTATE `lock_not_available`, raised when `lock_timeout` expires.
const SQLSTATE_LOCK_NOT_AVAILABLE: &str = "55P03";

/// Follow-up for an event row inserted in an admitted transaction.
///
/// Call only when the INSERT affected a row, after releasing any savepoint
/// that may roll it back. `created_at` must be the signed timestamp bound by
/// the INSERT, not receipt time. Stages push work for after commit, queues the
/// search outbox row and a reminder's due item, records TTL work, and tells the channel's activity row an
/// event exists.
pub(crate) async fn after_admitted_insert(
    tx: &mut CommunityTx,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    kind: i32,
    channel_id: Option<Uuid>,
) -> Result<()> {
    tx.record_push_event(event_id, created_at, kind);
    crate::search_outbox::enqueue_in_transaction(tx, event_id, created_at, kind).await?;
    if kind == buzz_core::kind::KIND_EVENT_REMINDER as i32 {
        crate::reminder::enqueue_due_in_transaction(tx, event_id, created_at, channel_id).await?;
    }
    tx.record_channel_event(channel_id, kind);
    crate::store::activity::seen(tx, created_at, channel_id);
    Ok(())
}

/// The channel whose TTL an event of `kind` in `channel_id` refreshes, if any.
pub(crate) fn ttl_refresh_channel(channel_id: Option<Uuid>, kind: i32) -> Option<Uuid> {
    channel_id.filter(|_| kind != KIND_CHANNEL_CREATE)
}

/// Refresh the TTL deadline of every channel that received an event in this
/// transaction. [`CommunityTx::commit`] calls this as its last work before
/// COMMIT, which keeps the deferred-trigger timing from migration 0024: the
/// deadline is computed at commit. An ephemeral channel's row lock, taken by
/// the UPDATE, is held through the remaining refreshes and the COMMIT round
/// trip; the trigger held it only inside COMMIT. A permanent channel's row is
/// never locked.
///
/// Channels are refreshed in sorted order, so two transactions that touch the
/// same channels cannot deadlock on the shared locks against an exclusive
/// waiter. Each refresh runs in its own savepoint. A failure is rolled back,
/// logged, and counted, and the event still commits, as with the trigger's
/// `EXCEPTION WHEN OTHERS`. A cancelled statement (`57014`) still rejects the
/// transaction, because plpgsql never caught it either.
pub(crate) async fn refresh_channel_ttls(
    conn: &mut PgConnection,
    community: CommunityId,
    channels: &BTreeSet<Uuid>,
) -> Result<()> {
    for &channel in channels {
        sqlx::query("SAVEPOINT channel_ttl_refresh")
            .execute(&mut *conn)
            .await?;
        match refresh_channel_ttl(conn, community, channel).await {
            Ok(()) => {
                sqlx::query("RELEASE SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
            }
            Err(error) => {
                // plpgsql `WHEN OTHERS` never caught `query_canceled`, so a
                // cancelled refresh has always rejected the event.
                if error.is_statement_cancelled() {
                    return Err(error);
                }
                sqlx::query("ROLLBACK TO SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
                let reason = if sqlstate(&error).as_deref() == Some(SQLSTATE_LOCK_NOT_AVAILABLE) {
                    "lock_timeout"
                } else {
                    "error"
                };
                metrics::counter!(
                    "buzz_db_channel_ttl_refresh_failures_total",
                    "reason" => reason,
                )
                .increment(1);
                tracing::warn!(
                    error_kind = %error.kind(),
                    channel_id = %channel,
                    reason,
                    "channel TTL refresh failed; event committed without refreshing the deadline"
                );
            }
        }
    }
    Ok(())
}

async fn refresh_channel_ttl(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
) -> Result<()> {
    // SHARED here, EXCLUSIVE in `update_channel` for TTL transitions: the same
    // total order the 0022 row lock gave, without serializing hot channels.
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(crate::channel::channel_ttl_lock_key(community, channel))
        .execute(&mut *conn)
        .await?;
    // A separate statement, so its snapshot is taken after the lock is
    // granted. `ttl_seconds IS NOT NULL` filters a permanent channel before
    // any tuple lock is taken, so its row is never locked (migration 0024).
    sqlx::query(
        "UPDATE channels \
         SET ttl_deadline = clock_timestamp() + make_interval(secs => ttl_seconds) \
         WHERE community_id = $1 AND id = $2 \
           AND ttl_seconds IS NOT NULL \
           AND archived_at IS NULL \
           AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn sqlstate(error: &DbError) -> Option<String> {
    match error.driver() {
        Some(sqlx::Error::Database(database_error)) => {
            database_error.code().map(|code| code.into_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{ChannelType, ChannelVisibility};
    use crate::{migration, Db, DbConfig, Scope};
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration;

    struct TempDb {
        admin_url: String,
        db_name: String,
        db_url: String,
    }

    impl TempDb {
        async fn create() -> Self {
            let admin_url = std::env::var("BUZZ_POSTGRES_ADMIN_URL")
                .unwrap_or_else(|_| "postgres://localhost:5432/postgres".to_owned());
            let db_name = format!("buzz_write_perf_{}", Uuid::new_v4().simple());
            let admin = PgPoolOptions::new()
                .max_connections(1)
                .connect(&admin_url)
                .await
                .expect("connect to postgres admin url");
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
                .execute(&admin)
                .await
                .expect("create temporary database");
            admin.close().await;

            let db_url = match admin_url.rfind('/') {
                Some(idx) => format!("{}/{db_name}", &admin_url[..idx]),
                None => format!("{admin_url}/{db_name}"),
            };
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect(&db_url)
                .await
                .expect("connect to temporary database");
            migration::run_migrations(&pool)
                .await
                .expect("run migrations on temporary database");
            pool.close().await;

            Self {
                admin_url,
                db_name,
                db_url,
            }
        }

        async fn drop_db(self) {
            let admin = PgPoolOptions::new()
                .max_connections(1)
                .connect(&self.admin_url)
                .await
                .expect("connect to postgres admin url for drop");
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.db_name
            )))
            .execute(&admin)
            .await;
            admin.close().await;
        }
    }

    #[test]
    fn ttl_refresh_channel_skips_channel_create() {
        let ch = Uuid::new_v4();
        assert_eq!(ttl_refresh_channel(Some(ch), 9), Some(ch));
        assert_eq!(ttl_refresh_channel(Some(ch), KIND_CHANNEL_CREATE), None);
        assert_eq!(ttl_refresh_channel(None, 9), None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn permanent_channel_write_skips_ttl_savepoint_while_expiring_refreshes() {
        let tmp = TempDb::create().await;
        let db = Db::new(&DbConfig {
            database_url: tmp.db_url.clone(),
            ..DbConfig::default()
        })
        .await
        .expect("open db");

        let community_uuid = Uuid::new_v4();
        let community = CommunityId::from_uuid(community_uuid);
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_uuid)
            .bind(format!("ttl-skip-{}.example", community_uuid.simple()))
            .execute(db.pool())
            .await
            .expect("create community");

        let keys = Keys::generate();
        let pubkey = keys.public_key().to_bytes();

        let permanent = db
            .create_channel(
                Scope::Home(community),
                "permanent-general",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &pubkey,
                None,
            )
            .await
            .expect("create permanent channel");
        assert!(permanent.ttl_seconds.is_none());

        let expiring = db
            .create_channel(
                Scope::Home(community),
                "expiring-general",
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &pubkey,
                Some(3600),
            )
            .await
            .expect("create expiring channel");
        assert_eq!(expiring.ttl_seconds, Some(3600));

        // Hold the EXCLUSIVE channel TTL advisory lock for the permanent channel
        // on a separate connection. If the write path attempted `refresh_channel_ttls`
        // (SAVEPOINT + shared advisory lock + UPDATE channels), it would block here.
        let mut locker = db.pool().begin().await.expect("begin locker tx");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(crate::channel::channel_ttl_lock_key(
                community,
                permanent.id,
            ))
            .execute(&mut *locker)
            .await
            .expect("acquire exclusive channel ttl lock");

        let perm_event = EventBuilder::new(Kind::Custom(9), "permanent msg")
            .tag(Tag::parse(["h", &permanent.id.to_string()]).expect("h tag"))
            .sign_with_keys(&keys)
            .expect("sign permanent event");

        let (_stored, inserted) = tokio::time::timeout(
            Duration::from_secs(2),
            db.insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, permanent.id),
                &perm_event,
                None,
                false,
            ),
        )
        .await
        .expect("permanent channel write must not block on TTL advisory lock")
        .expect("insert permanent event");
        assert!(inserted);
        locker.rollback().await.expect("release locker");

        let perm_deadline: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(permanent.id)
        .fetch_one(db.pool())
        .await
        .expect("read permanent deadline");
        assert!(perm_deadline.is_none());

        // Set the expiring channel's deadline back and verify a write with
        // `refresh_channel_ttl = true` pushes it forward.
        let old_deadline = Utc::now() + chrono::Duration::seconds(600);
        sqlx::query("UPDATE channels SET ttl_deadline = $3 WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(expiring.id)
            .bind(old_deadline)
            .execute(db.pool())
            .await
            .expect("rewind expiring deadline");

        let exp_event = EventBuilder::new(Kind::Custom(9), "expiring msg")
            .tag(Tag::parse(["h", &expiring.id.to_string()]).expect("h tag"))
            .sign_with_keys(&keys)
            .expect("sign expiring event");
        let (_stored, inserted) = db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, expiring.id),
                &exp_event,
                None,
                true,
            )
            .await
            .expect("insert expiring event");
        assert!(inserted);

        let new_deadline: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(expiring.id)
        .fetch_one(db.pool())
        .await
        .expect("read expiring deadline");
        assert!(
            new_deadline.is_some_and(|d| d > old_deadline + chrono::Duration::seconds(2400)),
            "expiring channel ttl_deadline must refresh forward: old={old_deadline}, new={new_deadline:?}"
        );

        // Verify direct reply to root combines reply_count and descendant_count
        // updates into a single UPDATE and increments both counters.
        let root_ts =
            DateTime::from_timestamp(perm_event.created_at.as_secs() as i64, 0).expect("ts");
        let reply_event = EventBuilder::new(Kind::Custom(9), "direct reply")
            .tag(Tag::parse(["h", &permanent.id.to_string()]).expect("h tag"))
            .sign_with_keys(&keys)
            .expect("sign reply");
        let reply_ts =
            DateTime::from_timestamp(reply_event.created_at.as_secs() as i64, 0).expect("ts");
        let meta = crate::event::ThreadMetadataParams {
            event_created_at: reply_ts,
            event_id: reply_event.id.as_bytes(),
            channel_id: permanent.id,
            parent_event_id: Some(perm_event.id.as_bytes()),
            parent_event_created_at: Some(root_ts),
            root_event_id: Some(perm_event.id.as_bytes()),
            root_event_created_at: Some(root_ts),
            depth: 1,
            broadcast: false,
        };
        let (_stored, inserted) = db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, permanent.id),
                &reply_event,
                Some(meta),
                false,
            )
            .await
            .expect("insert direct reply");
        assert!(inserted);
        let (reply_count, descendant_count): (i32, i32) = sqlx::query_as(
            "SELECT reply_count, descendant_count FROM thread_metadata \
             WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(perm_event.id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .expect("read root thread metadata");
        assert_eq!(reply_count, 1);
        assert_eq!(descendant_count, 1);

        // Verify inline created_at floor rejects stale events and rolls back
        // both events and search_outbox atomically.
        db.enable_search_outbox()
            .await
            .expect("enable search outbox");
        let fresh_search_event = EventBuilder::new(Kind::Custom(9), "searchable fresh")
            .tag(Tag::parse(["h", &permanent.id.to_string()]).expect("h tag"))
            .sign_with_keys(&keys)
            .expect("sign fresh searchable");
        let (_stored, inserted) = db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, permanent.id),
                &fresh_search_event,
                None,
                false,
            )
            .await
            .expect("insert fresh searchable");
        assert!(inserted);
        let outbox_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(fresh_search_event.id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .expect("count search outbox");
        assert_eq!(
            outbox_count, 1,
            "CTE must enqueue exactly one search_outbox row"
        );

        // Replaying the same event must be a duplicate and enqueue zero extra rows.
        let (_stored, dup_inserted) = db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, permanent.id),
                &fresh_search_event,
                None,
                false,
            )
            .await
            .expect("duplicate insert");
        assert!(!dup_inserted);
        let outbox_count_after_dup: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(fresh_search_event.id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .expect("count search outbox after dup");
        assert_eq!(outbox_count_after_dup, 1);

        // Stale event below CREATED_AT_FLOOR_SECS must be rejected and leave zero rows.
        let stale_ts = (Utc::now() - chrono::Duration::seconds(3600)).timestamp() as u64;
        let stale_event = EventBuilder::new(Kind::Custom(9), "stale below floor")
            .custom_created_at(Timestamp::from_secs(stale_ts))
            .tag(Tag::parse(["h", &permanent.id.to_string()]).expect("h tag"))
            .sign_with_keys(&keys)
            .expect("sign stale");
        let stale_res = db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, permanent.id),
                &stale_event,
                None,
                false,
            )
            .await;
        assert!(
            matches!(stale_res, Err(DbError::CreatedAtFloorRejected)),
            "expected CreatedAtFloorRejected, got {stale_res:?}"
        );
        let stale_outbox: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM search_outbox WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community.as_uuid())
        .bind(stale_event.id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .expect("count stale search outbox");
        assert_eq!(
            stale_outbox, 0,
            "rolled-back floor rejection must not leave outbox row"
        );

        db.pool().close().await;
        tmp.drop_db().await;
    }
}
