//! Reading a person's thread choices back, a thread with no reply included:
//! the activity list shows a thread only once it has one.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row as _;
use uuid::Uuid;

use super::model::Follow;
use crate::{observability, store::channel::legacy_channel_type_sql, Db, DbError, Result, Scope};

/// One thread the person followed, unfollowed or reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadFollow {
    /// The thread's channel.
    pub channel_id: Uuid,
    /// The thread's root.
    pub root_id: String,
    /// The choice. A muted thread is `unfollowed`; `auto` is one reset since.
    pub follow: Follow,
    /// When it was chosen, Unix seconds, rounded up: a choice made at a
    /// later second is newer. 0 when no time was recorded.
    pub at: i64,
}

/// Choices in the order they last changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FollowPage {
    /// The choices after the requested position.
    pub follows: Vec<ThreadFollow>,
    /// The position to continue from: the next page now, or what changed
    /// since, later.
    pub next: i64,
    /// Whether more follow now.
    pub more: bool,
    /// The position is not one of this account's: read from the start.
    pub reset: bool,
}

// scope-lint: manual: f, cm, c all bind community_id = $1; legacy adds a constant type list
/// The person's thread choices in channels they are in, as the list joins
/// them. A walk of their own thread rows, like a `since` read.
fn follows_sql() -> String {
    format!(
        r#"SELECT f.channel_id, f.root_id, f.state, f.state_set_at, f.seq
        FROM personal_read_frontiers f
        JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
            AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
        JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id AND c.deleted_at IS NULL
            AND {legacy}
        WHERE f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
            AND (f.state <> 'default' OR f.state_set_at IS NOT NULL)
            AND f.seq > $3 AND ($4::bytea[] IS NULL OR f.root_id = ANY($4))
        ORDER BY f.seq LIMIT $5"#,
        legacy = legacy_channel_type_sql("c.channel_type"),
    )
}

fn seconds_up(at: DateTime<Utc>) -> i64 {
    at.timestamp() + i64::from(at.timestamp_subsec_nanos() > 0)
}

impl Db {
    /// The person's thread choices that changed after `after` (0: all of
    /// them), at most `limit`; `roots` keeps only those threads. Every write
    /// to a person's rows takes the next value of one counter, so the order is
    /// commit order and no change is skipped. A mark on a chosen thread
    /// repeats it. Callers must recheck admission and membership before
    /// releasing rows.
    ///
    /// Scope: [`Scope::User`] naming the actor.
    pub async fn personal_thread_follows(
        &self,
        scope: Scope,
        after: i64,
        limit: usize,
        roots: Option<&[[u8; 32]]>,
    ) -> Result<FollowPage> {
        let (community, actor) = scope.user_key()?;
        let actor = actor.to_bytes();
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        sqlx::raw_sql(
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY;
             SET LOCAL statement_timeout = '3000ms'; SET LOCAL jit = off",
        )
        .execute(&mut *tx)
        .await?;
        let newest: Option<i64> = sqlx::query_scalar(
            "SELECT seq FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
        )
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .fetch_optional(&mut *tx)
        .await?;
        let newest = newest.unwrap_or(0);
        // Every write moves `newest`, so at it nothing changed: no walk.
        if after >= newest {
            let reset = after > newest;
            return Ok(FollowPage {
                next: if reset { 0 } else { after },
                reset,
                ..FollowPage::default()
            });
        }
        // scope-lint: manual: follows_sql() binds community_id = $1 on every table
        let rows = sqlx::query(sqlx::AssertSqlSafe(follows_sql()))
            .bind(community.as_uuid())
            .bind(actor.as_slice())
            .bind(after)
            .bind(roots.map(|roots| roots.iter().map(|id| id.to_vec()).collect::<Vec<_>>()))
            .bind(
                i64::try_from(limit).map_err(|_| DbError::InvalidData("invalid limit".into()))? + 1,
            )
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let more = rows.len() > limit;
        let mut page = FollowPage {
            next: newest,
            more,
            ..FollowPage::default()
        };
        for row in rows.iter().take(limit) {
            if more {
                page.next = row.try_get("seq")?;
            }
            page.follows.push(ThreadFollow {
                channel_id: row.try_get("channel_id")?,
                root_id: hex::encode(row.try_get::<Vec<u8>, _>("root_id")?),
                follow: Follow::of_stored(row.try_get("state")?),
                at: row
                    .try_get::<Option<DateTime<Utc>>, _>("state_set_at")?
                    .map_or(0, seconds_up),
            });
        }
        Ok(page)
    }
}
