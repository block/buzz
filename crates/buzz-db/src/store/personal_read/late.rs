//! Messages that arrive just after ones written later than them.
//!
//! A read position is an arrival time, but a person reads to the bottom of a
//! list ordered by when messages were written, by their authors' clocks. When
//! two clocks differ, or two messages share a second, the later arrival can
//! sort above the earlier one. A position at the bottom message's arrival
//! would then leave the conversation unread for the message just above it.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};

use super::{
    model::ELIGIBLE_KINDS,
    writes::{Account, Context, Message},
};
use crate::Result;

/// How far from the marked message a late arrival still counts as clock skew:
/// it arrived at most this long after it, by the relay's clock, and is dated
/// at most this long before it. When two authors' clocks differ by some time,
/// their messages can only swap places within that time. Buzz's desktop app
/// allows other authors' clocks the same lead.
///
/// Neither bound is enough alone. A message dated minutes ahead sits at the
/// bottom while others arrive above it, and one queued for minutes, or dated
/// back, arrives far above the bottom, even right after the marked message:
/// neither says the person was shown it.
const MAX_SKEW_SECONDS: i64 = 5;
/// Stored events, or thread replies, examined after the marked message. Past
/// it the mark reads only its own message.
const LATER_SCAN: i64 = 512;
/// Messages compared in the marked message's own second.
const SAME_SECOND: i64 = 64;

/// Where a message sorts by when it was written: its signed second, the
/// millisecond its `ms` tag adds, then its id. Buzz's apps show messages in
/// this order.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Written {
    second: DateTime<Utc>,
    ms: u16,
    id: Vec<u8>,
}

impl Written {
    pub(super) fn new(second: DateTime<Utc>, tags: &[Vec<String>], id: Vec<u8>) -> Self {
        let ms = tags
            .iter()
            .find(|tag| tag.first().is_some_and(|name| name == "ms"))
            .and_then(|tag| offset_ms(tag.get(1)?))
            .unwrap_or(0);
        Self { second, ms, id }
    }
}

/// A canonical 0-999 offset; anything else counts as none.
fn offset_ms(value: &str) -> Option<u16> {
    let ms: u16 = value.parse().ok()?;
    (ms < 1000 && ms.to_string() == value).then_some(ms)
}

/// The arrival a mark through `msg` reads to. It is `msg`'s own, unless the
/// context's newest message is a late arrival, written before `msg` and
/// within [`MAX_SKEW_SECONDS`] of it: then it is that message's. Only the newest decides
/// unread, so one behind a newer unread message changes nothing until the
/// newer one is read.
///
/// A position is one arrival time, so it reads everything that arrived up to
/// it. It therefore moves on only when every message that arrived in between
/// was also written before `msg`: one written later may never have been shown.
pub(super) async fn reads_to(
    conn: &mut PgConnection,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<DateTime<Utc>> {
    let own = msg.received_at;
    let Some(newest) = late_newest(conn, account, context, msg).await? else {
        return Ok(own);
    };
    let passes_later = arrived_later(conn, account, context, msg, newest).await?;
    Ok(if passes_later { own } else { newest })
}

/// The arrival of the context's newest message, when it arrived just after
/// `msg` and is dated in `msg`'s second or just before it. Nothing when the
/// person's position already covers it, as on a repeated mark.
///
/// A deleted message stays in the shared row until a read rebuilds it, and
/// nobody can be shown it, so it moves no position: the mark reads only `msg`.
/// Every lookup is by primary key.
async fn late_newest(
    conn: &mut PgConnection,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<Option<DateTime<Utc>>> {
    let sql = if context.root.is_empty() {
        "SELECT h.head_received_at FROM channel_heads h
         JOIN events e ON e.community_id=$1 AND e.created_at=h.head_created_at
             AND e.id=h.head_id AND e.deleted_at IS NULL
         LEFT JOIN personal_read_frontiers f ON f.community_id=$1 AND f.actor=$8
             AND f.channel_id=$2 AND f.root_id=$3
         WHERE h.community_id=$1 AND h.channel_id=$2
             AND h.head_received_at > $4 AND h.head_received_at <= $6
             AND h.head_created_at <= $5 AND h.head_created_at >= $7
             AND h.head_received_at > COALESCE(f.through_timestamp, '-infinity')"
    } else {
        "SELECT h.activity_at FROM thread_heads h
         JOIN events e ON e.community_id=$1 AND e.created_at=h.activity_created_at
             AND e.id=h.activity_id AND e.deleted_at IS NULL
         LEFT JOIN personal_read_frontiers f ON f.community_id=$1 AND f.actor=$8
             AND f.channel_id=$2 AND f.root_id=$3
         WHERE h.community_id=$1 AND h.channel_id=$2 AND h.root_id=$3
             AND h.activity_at > $4 AND h.activity_at <= $6
             AND h.activity_created_at <= $5 AND h.activity_created_at >= $7
             AND h.activity_at > COALESCE(f.through_timestamp, '-infinity')"
    };
    let skew = chrono::Duration::seconds(MAX_SKEW_SECONDS);
    Ok(sqlx::query_scalar(sql)
        .bind(account.community.as_uuid())
        .bind(context.channel)
        .bind(context.root)
        .bind(msg.received_at)
        .bind(msg.written.second)
        .bind(msg.received_at + skew)
        .bind(msg.written.second - skew)
        .bind(account.actor)
        .fetch_optional(&mut *conn)
        .await?)
}

/// Whether a message of the context written after `msg` arrived after it, up
/// to `newest`. Also true when the scan's bounds leave that unknown. Each
/// scanned row's other half is a `LATERAL ... LIMIT 1` lookup by key: a plain
/// join lets the planner merge with every event the community stored since.
/// None run once the scan is full, since the answer is then known.
async fn arrived_later(
    conn: &mut PgConnection,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
    newest: DateTime<Utc>,
) -> Result<bool> {
    let sql = if context.root.is_empty() {
        "WITH later AS (
             SELECT id, created_at, received_at, kind, deleted_at, tags FROM events
             WHERE community_id=$1 AND channel_id=$2 AND $3=''::bytea AND created_at >= $4
             ORDER BY created_at LIMIT $8)
         SELECT s.scanned, n.id, n.created_at, n.tags
         FROM (SELECT count(*) AS scanned FROM later) s
         LEFT JOIN LATERAL (
             SELECT l.id, l.created_at, l.tags FROM later l
             LEFT JOIN LATERAL (
                 SELECT depth, broadcast FROM thread_metadata
                 WHERE community_id=$1 AND event_created_at=l.created_at AND event_id=l.id
                 LIMIT 1) tm ON true
             WHERE s.scanned < $8 AND l.received_at > $5 AND l.received_at <= $6
                 AND l.kind=ANY($7) AND l.deleted_at IS NULL
                 AND (tm.depth IS NULL OR tm.depth=0 OR (tm.depth=1 AND tm.broadcast))
             ORDER BY l.created_at DESC LIMIT $9) n ON true"
    } else {
        "WITH later AS (
             SELECT event_id, event_created_at FROM thread_metadata
             WHERE community_id=$1 AND channel_id=$2 AND root_event_id=$3
                 AND event_created_at >= $4
             ORDER BY event_created_at LIMIT $8)
         SELECT s.scanned, n.id, n.created_at, n.tags
         FROM (SELECT count(*) AS scanned FROM later) s
         LEFT JOIN LATERAL (
             SELECT e.id, e.created_at, e.tags FROM later l
             CROSS JOIN LATERAL (
                 SELECT id, created_at, received_at, kind, deleted_at, tags FROM events
                 WHERE community_id=$1 AND created_at=l.event_created_at AND id=l.event_id
                 LIMIT 1) e
             WHERE s.scanned < $8 AND e.received_at > $5 AND e.received_at <= $6
                 AND e.kind=ANY($7) AND e.deleted_at IS NULL
             ORDER BY e.created_at DESC LIMIT $9) n ON true"
    };
    let rows = sqlx::query(sql)
        .bind(account.community.as_uuid())
        .bind(context.channel)
        .bind(context.root)
        .bind(msg.written.second)
        .bind(msg.received_at)
        .bind(newest)
        .bind(ELIGIBLE_KINDS)
        .bind(LATER_SCAN)
        .bind(SAME_SECOND)
        .fetch_all(&mut *conn)
        .await?;
    if rows.len() as i64 >= SAME_SECOND {
        return Ok(true);
    }
    for row in rows {
        if row.try_get::<i64, _>("scanned")? >= LATER_SCAN {
            return Ok(true);
        }
        let Some(id) = row.try_get::<Option<Vec<u8>>, _>("id")? else {
            continue;
        };
        let Ok(tags) = serde_json::from_value::<Vec<Vec<String>>>(row.try_get("tags")?) else {
            return Ok(true);
        };
        if Written::new(row.try_get("created_at")?, &tags, id) > msg.written {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(second: i64, ms: Option<&str>, id: u8) -> Written {
        let tags: Vec<Vec<String>> = ms
            .iter()
            .map(|ms| vec!["ms".to_owned(), (*ms).to_owned()])
            .collect();
        let second = DateTime::from_timestamp(second, 0).expect("timestamp");
        Written::new(second, &tags, vec![id])
    }

    #[test]
    fn written_order_is_the_second_then_ms_then_id() {
        assert!(written(2, None, 0) > written(1, Some("999"), 9));
        assert!(written(1, Some("20"), 0) > written(1, Some("3"), 9));
        assert!(written(1, Some("0"), 1) > written(1, None, 0));
        assert_eq!(written(1, Some("0"), 1), written(1, None, 1));
    }

    #[test]
    fn an_ms_tag_that_is_not_canonical_counts_as_none() {
        for value in ["1000", "007", "-1", "+5", "1.5", "", " 5", "x"] {
            assert_eq!(written(1, Some(value), 1), written(1, None, 1), "{value:?}");
        }
    }
}
