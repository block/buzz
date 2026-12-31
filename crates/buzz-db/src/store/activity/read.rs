//! The list: one read of a person's conversations, threads and mentions.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{postgres::PgRow, Connection as _, PgConnection, Row as _};
use uuid::Uuid;

use super::{
    attention::earns_attention_sql,
    fill,
    groups::{self, Groups, Source},
    model::*,
};
use crate::store::personal_read::FOLLOWED;
use crate::{
    observability,
    store::{channel::legacy_channel_type_sql, personal_read::ELIGIBLE_KINDS},
    Db, DbError, Result,
};

/// Most rows one read may name.
const MAX_NAMED: usize = 200;
// A write's response can name each intent's target and its conversation.
const _: () = assert!(2 * crate::store::personal_read::MAX_INTENTS <= MAX_NAMED);

/// Whether a row's unread counts toward the totals: not in an archived
/// channel, nor in a DM the person hid. The rows stay listed; only the badge
/// leaves them out. It reads the `c` and `cm` rows every query below already
/// joins.
const COUNTED: &str = "(c.archived_at IS NULL \
    AND (c.channel_type::text <> 'dm' OR cm.hidden_at IS NULL))";

// scope-lint: manual: event_mentions, cm, c, e, f all bind community_id = $1; legacy adds a constant type list
/// The person's unread mentions, from their newest mentions since their
/// floor. [`mention_total_sql`] counts them and [`mention_list_sql`] names
/// them.
pub(super) fn unread_mentions_sql(groups: &Groups) -> String {
    let people = r#"SELECT event_id, event_created_at, channel_id, root_id, received_at, read_at
        FROM event_mentions
        WHERE community_id = $1 AND pubkey_hex = $3
            AND received_at > GREATEST(COALESCE($4::timestamptz, 'infinity'), $6::timestamptz)
            AND channel_id IS NOT NULL AND channel_id <> '00000000-0000-0000-0000-000000000000'::uuid
            AND event_kind = ANY($5)
        ORDER BY received_at DESC, event_id LIMIT $7"#;
    let source = Source {
        actor: "$2",
        actor_hex: "$3",
        floor: "GREATEST(COALESCE($4::timestamptz, 'infinity'), $6::timestamptz)",
        kinds: "$5",
        cursor: None,
        scan: "$7",
        first_free: 19,
    }
    .union(people, groups);
    format!(
        r#"SELECT m.event_id, m.channel_id, m.received_at, {counted} AS counted
    FROM (
        {source}
    ) m
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = m.channel_id
        AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = m.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    JOIN events e ON e.community_id = $1 AND e.created_at = m.event_created_at
        AND e.id = m.event_id
    LEFT JOIN personal_read_frontiers f ON f.community_id = $1 AND f.actor = $2
        AND f.channel_id = m.channel_id AND f.root_id = COALESCE(m.root_id, ''::bytea)
    WHERE m.received_at > COALESCE(f.through_timestamp, '-infinity') AND m.read_at IS NULL
        AND e.deleted_at IS NULL AND e.pubkey <> $2 AND {earns}"#,
        legacy = legacy_channel_type_sql("c.channel_type"),
        earns = earns_attention_sql("e.tags"),
        counted = COUNTED,
    )
}

// scope-lint: manual: wraps unread_mentions_sql, filtered on community_id = $1
/// The unread mention total. Stops counting at `$18`.
pub(super) fn mention_total_sql(groups: &Groups) -> String {
    format!(
        "SELECT count(*) FROM (SELECT 1 FROM ({}) q WHERE q.counted LIMIT $18) unread",
        unread_mentions_sql(groups)
    )
}

// scope-lint: manual: wraps unread_mentions_sql, filtered on community_id = $1
/// The newest `$18` unread mentions, each with the total over all of them. It
/// names those the total leaves out too, since the feed shows them unread.
pub(super) fn mention_list_sql(groups: &Groups) -> String {
    format!(
        "SELECT q.event_id, q.channel_id, q.received_at, \
            count(*) FILTER (WHERE q.counted) OVER () AS total FROM ({}) q \
            ORDER BY q.received_at DESC, q.event_id LIMIT $18",
        unread_mentions_sql(groups)
    )
}

/// The read anchor of a conversation or thread row, from its frontier `f`
/// (absent for a conversation never marked) and the account's start `$4`.
/// Everything that arrived after the position `read_through_at` (before it is
/// rounded down to seconds) is unread, as `unread` computes. Below the floor
/// the stored anchor no longer bounds what is read, so it is left out. "Mark
/// unread from here" is shown only while the position is still the one it
/// set, with no anchor: a relay build that does not know the columns moves the
/// position without touching them, so the position is what proves them
/// current. One exception is accepted: such a build's rewind to another
/// message with the same arrival stamp leaves the same position, and the row
/// names the earlier one. Messages that share a stamp are read and unread
/// together.
const ANCHOR_COLUMNS: &str = "true AS anchored, \
    GREATEST(f.through_timestamp, $4::timestamptz) AS read_through_at, \
    CASE WHEN f.through_timestamp >= $4::timestamptz THEN f.through_message_id END \
        AS read_through_id, \
    CASE WHEN f.through_timestamp >= $4::timestamptz AND f.through_message_id IS NULL \
        AND f.through_timestamp = f.unread_from_at \
        THEN f.unread_from_message_id END AS unread_from_id";

/// Messages that arrived after this are unread: the read position in frontier
/// `f`, or the account's start `$4` if that is later. Until the account starts
/// it is infinity, so nothing is unread.
const POSITION: &str = "GREATEST(COALESCE(f.through_timestamp, '-infinity'), \
    COALESCE($4::timestamptz, 'infinity'))";

/// Only the head's author needs the alternate, and a live post usually
/// advanced their position past it. An older relay can leave an alternate
/// by the reader, or a pre-upgrade agents-only thread reply, so check its
/// author, liveness and attention eligibility.
/// OFFSET 0 keeps PostgreSQL from hashing all live events for this EXISTS.
fn unread_from_others_sql(at: &str, pubkey: &str) -> String {
    format!(
        "CASE WHEN h.{pubkey} <> $2 THEN h.{at} > {POSITION}
            WHEN h.{pubkey} = $2 AND h.other_received_at > {POSITION} THEN EXISTS (
                SELECT 1 FROM events o WHERE o.community_id = $1
                    AND o.created_at = h.other_created_at AND o.id = h.other_id
                    AND o.deleted_at IS NULL AND o.pubkey <> $2 AND {earns} OFFSET 0)
            ELSE false END",
        earns = earns_attention_sql("o.tags"),
    )
}

// scope-lint: manual: cm on community_id = $1; c, h, e, x join on it; f, o, and tm and t in read_in_thread, bind community_id = $1
/// The person's joined conversations, one row each. A conversation sorts by
/// the arrival of the message it shows, so a reply inside a thread does not
/// move it. The row shows no preview while its message, or the latest edit
/// its text came from, is deleted: a read that could not rebuild the row
/// still never shows deleted text.
fn conversations_sql() -> String {
    format!(
        r#"SELECT CASE WHEN c.channel_type::text = 'dm' THEN 'dm'
                    WHEN 'buzz.solo' = ANY(c.labels) THEN 'solo' ELSE 'channel' END AS kind,
                c.id::text AS id, c.id AS channel_id, NULL::bytea AS root_id,
                COALESCE(h.head_received_at, c.created_at) AS sort_at,
                CASE WHEN e.id IS NOT NULL AND (h.head_edit_id IS NULL OR x.id IS NOT NULL)
                    THEN h.head_id END AS preview_id,
                h.head_pubkey AS preview_pubkey, h.head_created_at AS preview_created_at,
                h.head_text AS preview_text,
                COALESCE(f.state, 'default') <> 'muted' AND (COALESCE(f.marked_unread, false)
                    OR (e.id IS NOT NULL AND {others}
                        AND NOT {read_in_thread})) AS unread,
                COALESCE(f.state, 'default') AS state, {counted} AS counted, {anchor}
            FROM channel_members cm
            JOIN channels c ON c.community_id = cm.community_id AND c.id = cm.channel_id
            LEFT JOIN channel_heads h ON h.community_id = c.community_id AND h.channel_id = c.id
            LEFT JOIN events e ON e.community_id = h.community_id
                AND e.created_at = h.head_created_at AND e.id = h.head_id
                AND e.deleted_at IS NULL
            LEFT JOIN events x ON x.community_id = h.community_id
                AND x.created_at = h.head_edit_at AND x.id = h.head_edit_id
                AND x.deleted_at IS NULL
            LEFT JOIN personal_read_frontiers f ON f.community_id = $1 AND f.actor = $2
                AND f.channel_id = c.id AND f.root_id = ''::bytea
            WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
                AND c.deleted_at IS NULL AND {legacy}
                AND ($16::uuid[] IS NULL OR c.id = ANY($16))"#,
        others = unread_from_others_sql("head_received_at", "head_pubkey"),
        legacy = legacy_channel_type_sql("c.channel_type"),
        anchor = ANCHOR_COLUMNS,
        read_in_thread = HEAD_READ_IN_THREAD,
        counted = COUNTED,
    )
}

/// Whether the newest message in row `h` by someone other than `$2` is a
/// broadcast reply that the person's thread position has reached. The
/// channel's own position stays put, so the next message is unread as usual.
const HEAD_READ_IN_THREAD: &str = "EXISTS (SELECT 1 FROM thread_metadata tm
        JOIN personal_read_frontiers t ON t.community_id = $1 AND t.actor = $2
            AND t.channel_id = c.id AND t.root_id = tm.root_event_id
        WHERE tm.community_id = $1
            AND tm.event_created_at = CASE WHEN h.head_pubkey = $2
                THEN h.other_created_at ELSE h.head_created_at END
            AND tm.event_id = CASE WHEN h.head_pubkey = $2
                THEN h.other_id ELSE h.head_id END
            AND tm.channel_id = c.id
            AND tm.depth = 1 AND tm.broadcast
            AND t.through_timestamp >= CASE WHEN h.head_pubkey = $2
                THEN h.other_received_at ELSE h.head_received_at END)";

// scope-lint: manual: f, cm, c, h, e, o all bind community_id = $1; legacy adds a constant type list
/// Threads the person followed, muted, flagged, or was part of within the
/// horizon, in channels they are still in. The horizon bounds the list by
/// recent activity rather than by a person's whole history; a followed thread
/// is outside it, listed and unread however long ago the person engaged.
fn threads_sql() -> String {
    format!(
        r#"SELECT 'thread' AS kind, encode(f.root_id, 'hex') AS id,
        f.channel_id, f.root_id, h.activity_at AS sort_at,
        CASE WHEN e.id IS NOT NULL THEN h.activity_id END AS preview_id,
        h.activity_pubkey AS preview_pubkey, h.activity_created_at AS preview_created_at,
        h.activity_text AS preview_text,
        f.state <> 'muted' AND (f.marked_unread
            OR ((f.state = 'followed' OR f.engaged_at >= $8::timestamptz - make_interval(secs => $9))
                AND e.id IS NOT NULL AND {others})) AS unread,
        f.state, {counted} AS counted, {anchor}
    FROM personal_read_frontiers f
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
        AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    JOIN thread_heads h ON h.community_id = $1 AND h.root_id = f.root_id
    LEFT JOIN events e ON e.community_id = $1 AND e.created_at = h.activity_created_at
        AND e.id = h.activity_id AND e.deleted_at IS NULL
    WHERE f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
        AND h.activity_at IS NOT NULL
        AND (f.state <> 'default' OR f.marked_unread
            OR f.engaged_at >= $8::timestamptz - make_interval(secs => $9))
        AND ($17::bytea[] IS NULL OR f.root_id = ANY($17))"#,
        others = unread_from_others_sql("activity_at", "activity_pubkey"),
        legacy = legacy_channel_type_sql("c.channel_type"),
        anchor = ANCHOR_COLUMNS,
        counted = COUNTED,
    )
}

// scope-lint: manual: event_mentions, cm, c, e, f all bind community_id = $1; legacy adds a constant type list
/// One page of the messages that tag the person, newest first, in channels
/// they are still in. A row's unread follows the read position of the channel
/// or thread it is in, unless the mention was read on its own (`read_at`).
///
/// The inner query walks the person's mentions in arrival order and stops at
/// `$10` of them, so a page costs a bounded scan however few rows pass the
/// joins and the unread filter (`$11`). The caller continues from the last
/// mention scanned.
pub(super) fn mentions_sql(groups: &Groups) -> String {
    let people = r#"SELECT event_id, event_created_at, channel_id, root_id, received_at, read_at
        FROM event_mentions
        WHERE community_id = $1 AND pubkey_hex = $3 AND received_at > $5::timestamptz
            AND channel_id IS NOT NULL AND channel_id <> '00000000-0000-0000-0000-000000000000'::uuid
            AND event_kind = ANY($6)
            AND received_at <= COALESCE($7::timestamptz, 'infinity')
            AND ($7::timestamptz IS NULL OR received_at < $7 OR event_id > $8)
        ORDER BY received_at DESC, event_id LIMIT $10"#;
    let source = Source {
        actor: "$2",
        actor_hex: "$3",
        floor: "$5::timestamptz",
        kinds: "$6",
        cursor: Some(("$7", "$8")),
        scan: "$10",
        first_free: 13,
    }
    .union(people, groups);
    format!(
        r#"SELECT 'mention' AS kind, encode(m.event_id, 'hex') AS id,
        m.channel_id, m.root_id, m.received_at AS sort_at,
        m.event_id AS preview_id, e.pubkey AS preview_pubkey,
        e.created_at AS preview_created_at, left(e.content, $9) AS preview_text,
        m.read_at IS NULL AND m.received_at > GREATEST(COALESCE(f.through_timestamp, '-infinity'),
            COALESCE($4::timestamptz, 'infinity')) AS unread,
        COALESCE(f.state, 'default') AS state, false AS anchored,
        NULL::timestamptz AS read_through_at, NULL::bytea AS read_through_id,
        NULL::bytea AS unread_from_id
    FROM (
        {source}
    ) m
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = m.channel_id
        AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = m.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    JOIN events e ON e.community_id = $1 AND e.created_at = m.event_created_at
        AND e.id = m.event_id AND e.deleted_at IS NULL AND e.pubkey <> $2
        AND {earns}
    LEFT JOIN personal_read_frontiers f ON f.community_id = $1 AND f.actor = $2
        AND f.channel_id = m.channel_id AND f.root_id = COALESCE(m.root_id, ''::bytea)
    WHERE NOT $11 OR (m.read_at IS NULL
        AND m.received_at > GREATEST(COALESCE(f.through_timestamp, '-infinity'),
            COALESCE($4::timestamptz, 'infinity')))
    ORDER BY m.received_at DESC, m.event_id LIMIT $12"#,
        legacy = legacy_channel_type_sql("c.channel_type"),
        earns = earns_attention_sql("e.tags"),
    )
}

// scope-lint: manual: event_mentions and the group branches' events, cm, r bind community_id = $1
/// The last mention the scan of [`mentions_sql`] reached, when it ran to its
/// bound: where the next page continues, whatever the page returned. `$7` is
/// the bound less one. With group branches `$8` is the person's key, bytes,
/// and their values follow.
fn mentions_scanned_sql(groups: &Groups) -> String {
    let people = r#"SELECT event_id, event_created_at, channel_id, root_id, received_at, read_at
    FROM event_mentions
    WHERE community_id = $1 AND pubkey_hex = $2 AND received_at > $3::timestamptz
        AND channel_id IS NOT NULL AND channel_id <> '00000000-0000-0000-0000-000000000000'::uuid
        AND event_kind = ANY($4)
        AND received_at <= COALESCE($5::timestamptz, 'infinity')
        AND ($5::timestamptz IS NULL OR received_at < $5 OR event_id > $6)
    ORDER BY received_at DESC, event_id LIMIT ($7 + 1)"#;
    let source = Source {
        actor: "$8",
        actor_hex: "$2",
        floor: "$3::timestamptz",
        kinds: "$4",
        cursor: Some(("$5", "$6")),
        scan: "($7 + 1)",
        first_free: 9,
    }
    .union(people, groups);
    format!(
        "SELECT received_at, event_id FROM ({source}) scanned
    ORDER BY received_at DESC, event_id OFFSET $7 LIMIT 1"
    )
}

// scope-lint: manual: m, cm, c all bind community_id = $1; legacy adds a constant type list
/// Whether a message tagged the person since the marker, in a channel the
/// unread mention total counts: the total may have changed though no row of
/// the list did. Only those channels, so a tag elsewhere tells the person
/// nothing. It checks less than [`unread_mentions_sql`] does: a tag that
/// total leaves out (a kind it doesn't count, a deleted message, the
/// person's own post, one already read) still asks for a recount. That only
/// costs a count; a new tag it counts is never missed. A counted mention
/// whose message is deleted is not a new tag, and it asks for none.
fn mentioned_since_sql(groups: &Groups) -> String {
    let arrived = Source {
        actor: "$4",
        actor_hex: "$2",
        floor: "$3",
        kinds: "$5",
        cursor: None,
        scan: "1",
        first_free: 6,
    }
    .arrived_since("$3", groups);
    let or_groups = if arrived.is_empty() {
        String::new()
    } else {
        format!("\n    OR {arrived}")
    };
    format!(
        r#"SELECT EXISTS (SELECT 1 FROM event_mentions m
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = m.channel_id
        AND cm.pubkey = $4 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = m.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    WHERE m.community_id = $1 AND m.pubkey_hex = $2 AND m.received_at >= $3::timestamptz){or_groups}"#,
        legacy = legacy_channel_type_sql("c.channel_type"),
    )
}

// scope-lint: manual: every branch: cm/f, c, h, f and tm bind community_id = $1; legacy adds a constant type list
/// The conversations and threads of the person's list that changed since a
/// marker: `(channel, thread root or '', whether they joined it)`.
///
/// It walks the person's own memberships and thread rows and looks each
/// shared row up by its key, so its cost follows the size of the person's
/// list, whatever the marker's age and however busy the community is. A
/// conversation changed when the person joined it, its shared row changed, or
/// the person changed their own row; a thread, the last two. A post moves its
/// author's read position without their counter, and an `audience=agents` post
/// does not move the shared row, so a read position moved to a message that
/// arrived since the marker reports it too. A relayed or scheduled one moves
/// neither, so joining a thread since the marker reports the thread. Archiving
/// or unarchiving a channel, or hiding a DM or bringing it back, changes what
/// the totals count, so each reports its conversation and the read recounts; a
/// read of threads alone does not look for it. Only channels of the types the
/// list shows, so a busy system channel doesn't make every member recount,
/// and a thread only in a conversation the person is still in, as the list
/// shows it. A conversation also changed when the person's position in its
/// broadcast head's thread moved ([`HEAD_READ_IN_THREAD`]). The third branch
/// finds that from the moved thread rows, so an idle read probes no thread
/// per channel.
fn changed_sql() -> String {
    format!(
        r#"(SELECT cm.channel_id, ''::bytea AS root_id,
        cm.sync_modified_at >= $4 AS joined, false AS follow_changed
    FROM channel_members cm
    JOIN channels c ON c.community_id = $1 AND c.id = cm.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    LEFT JOIN channel_heads h ON h.community_id = $1 AND h.channel_id = cm.channel_id
    LEFT JOIN personal_read_frontiers f ON f.community_id = $1 AND f.actor = $2
        AND f.channel_id = cm.channel_id AND f.root_id = ''::bytea
    WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
        AND (cm.sync_modified_at >= $4 OR ($6 AND (c.archived_at >= $4
            OR c.unarchived_at >= $4 OR cm.hidden_at >= $4 OR cm.unhidden_at >= $4
            OR h.updated_at >= $4 OR f.seq > $3 OR f.through_timestamp >= $4)))
    LIMIT $5)
    UNION ALL
    (SELECT f.channel_id, f.root_id, false AS joined,
        f.seq > $3 AND (f.state <> 'default' OR f.state_set_at IS NOT NULL) AS follow_changed
    FROM personal_read_frontiers f
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
        AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    LEFT JOIN thread_heads h ON h.community_id = $1 AND h.root_id = f.root_id
    WHERE $7 AND f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
        AND (f.seq > $3 OR h.updated_at >= $4 OR f.through_timestamp >= $4 OR f.engaged_at >= $4)
    LIMIT $5)
    UNION ALL
    (SELECT f.channel_id, ''::bytea AS root_id, false AS joined, false AS follow_changed
    FROM personal_read_frontiers f
    JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
        AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
    JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id AND c.deleted_at IS NULL
        AND {legacy}
    JOIN channel_heads h ON h.community_id = $1 AND h.channel_id = f.channel_id
    JOIN thread_metadata tm ON tm.community_id = $1
        AND tm.event_created_at = CASE WHEN h.head_pubkey = $2
            THEN h.other_created_at ELSE h.head_created_at END
        AND tm.event_id = CASE WHEN h.head_pubkey = $2
            THEN h.other_id ELSE h.head_id END
        AND tm.channel_id = f.channel_id
        AND tm.root_event_id = f.root_id AND tm.depth = 1 AND tm.broadcast
    WHERE $6 AND f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
        AND (f.seq > $3 OR f.through_timestamp >= $4)
    LIMIT $5)"#,
        legacy = legacy_channel_type_sql("c.channel_type"),
    )
}

/// The person's thread rows in channels they joined since the marker. A
/// client dropped them when the person left, and a first join can find
/// threads the person was tagged into before.
const JOINED_THREADS: &str = r#"SELECT f.root_id,
        (f.state <> 'default' OR f.state_set_at IS NOT NULL) AS follow_changed
    FROM personal_read_frontiers f
    WHERE f.community_id = $1 AND f.actor = $2 AND f.channel_id = ANY($3)
        AND f.root_id <> ''::bytea
    LIMIT $4"#;

// scope-lint: manual: wraps conversations_sql, threads_sql or mentions_sql, each filtered on community_id = $1
/// Wrap a group's rows with the read's filter, order and limit. `rank` is
/// the group's place in the sort order, for the cursor.
fn select_sql(base: &str, rank: u8) -> String {
    format!(
        r#"SELECT q.* FROM ({base}) q
        WHERE q.kind = ANY($10)
            AND ($11::timestamptz IS NULL OR q.sort_at < $11
                OR (q.sort_at = $11 AND ({rank} > $12
                    OR ({rank} = $12 AND q.id COLLATE "C" > $13))))
        ORDER BY q.sort_at DESC, q.id COLLATE "C" LIMIT $18"#
    )
}

// scope-lint: manual: wraps conversations_sql, threads_sql or mentions_sql, each filtered on community_id = $1
fn totals_sql(base: &str) -> String {
    format!(
        "SELECT q.kind, count(*) FILTER (WHERE q.unread AND q.counted) AS unread \
            FROM ({base}) q GROUP BY q.kind"
    )
}

/// Which page of the mention feed a read wants.
struct FeedPage<'a> {
    /// Resume after this row.
    before: Option<&'a Cursor>,
    /// Rows wanted.
    limit: usize,
    /// Only mentions not yet read.
    unread: bool,
}

/// What every query of one read binds, in `$n` order.
struct Binds<'a> {
    community: Uuid,
    actor: &'a [u8; 32],
    actor_hex: &'a str,
    snapshot: Snapshot,
    /// Mentions that arrived before this are not listed or counted.
    mention_floor: DateTime<Utc>,
    kinds: Vec<&'static str>,
    cursor: Option<(DateTime<Utc>, i32, &'a str)>,
    since: Option<Since>,
    /// The person's groups, when `g` tags count as mentions: empty otherwise.
    groups: &'a Groups,
}

/// Where a `since` read resumes: the person's sequence when the client last
/// read, and the time it read, less the commit skew.
#[derive(Clone, Copy)]
struct Since {
    seq: i64,
    at: DateTime<Utc>,
}

/// What one query of a read adds to [`Binds`].
#[derive(Default)]
struct Scope<'q> {
    /// Only these conversations.
    channels: Option<&'q [Uuid]>,
    /// Only these threads.
    roots: Option<&'q [Vec<u8>]>,
    limit: Option<i64>,
}

impl Binds<'_> {
    fn bind<'q>(
        &'q self,
        sql: String,
        scope: Scope<'q>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        // scope-lint: manual: callers pass select_sql, totals_sql, mention_total_sql or mention_list_sql; $1 is the read's community
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(self.community)
            .bind(self.actor.as_slice())
            .bind(self.actor_hex)
            .bind(self.snapshot.started_at)
            .bind(ELIGIBLE_KINDS.to_vec())
            .bind(self.mention_floor)
            .bind(MENTION_SCAN)
            .bind(self.snapshot.now)
            .bind(HORIZON_SECONDS as f64)
            .bind(&self.kinds)
            .bind(self.cursor.map(|c| c.0))
            .bind(self.cursor.map(|c| c.1))
            .bind(self.cursor.map(|c| c.2))
            .bind(self.since.map(|s| s.seq))
            .bind(self.since.map(|s| s.at))
            .bind(scope.channels)
            .bind(scope.roots)
            .bind(scope.limit)
    }
}

impl Binds<'_> {
    /// The unread mention total or list: [`Binds::bind`], then the groups'
    /// values, planned with those values. A cached generic plan cannot see them, and
    /// without them the planner chooses a plan that reads far more events.
    fn bind_mentions<'q>(
        &'q self,
        sql: String,
        scope: Scope<'q>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
        let query = self.groups.bind(self.bind(sql, scope));
        query.persistent(self.groups.branches() == 0)
    }
}

fn kind_of(name: &str) -> Result<RowKind> {
    RowKind::parse(name).ok_or_else(|| DbError::InvalidData("unknown row kind".into()))
}

/// How a read's check for rows behind the log ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Freshness {
    Checked,
    /// A query passed its statement timeout.
    TimedOut,
    /// A query lost a lock wait or a deadlock.
    Busy,
    /// Anything else: the read fails rather than hide it. That includes no
    /// connection in time and an unreachable database, which the read's own
    /// queries would meet again.
    Error,
}

impl Freshness {
    fn of(error: &DbError) -> Self {
        match error {
            DbError::Cancelled(_) => Self::TimedOut,
            DbError::LockTimeout(_) | DbError::Deadlock(_) => Self::Busy,
            _ => Self::Error,
        }
    }

    /// Whether the read goes on with its rows as stored.
    fn serves_stored(self) -> bool {
        self != Self::Error
    }

    /// The `outcome` label of `buzz_db_activity_freshness_check_seconds`.
    fn label(self) -> &'static str {
        match self {
            Self::Checked => "checked",
            Self::TimedOut => "timed_out",
            Self::Busy => "busy",
            Self::Error => "error",
        }
    }
}

fn row(row: &PgRow) -> Result<Row> {
    let kind = kind_of(row.try_get("kind")?)?;
    let sort_at: DateTime<Utc> = row.try_get("sort_at")?;
    let hex = |column: &str| -> Result<Option<String>> {
        Ok(row.try_get::<Option<Vec<u8>>, _>(column)?.map(hex::encode))
    };
    let preview = match hex("preview_id")? {
        Some(id) => Some(Preview {
            id,
            pubkey: hex("preview_pubkey")?.unwrap_or_default(),
            created_at: row
                .try_get::<DateTime<Utc>, _>("preview_created_at")?
                .timestamp(),
            text: row
                .try_get::<Option<String>, _>("preview_text")?
                .unwrap_or_default(),
        }),
        None => None,
    };
    let stored: &str = row.try_get("state")?;
    let state = match stored {
        "muted" => "muted",
        _ => "default",
    };
    let follow = (stored == FOLLOWED).then_some(FOLLOWED);
    let anchor = if row.try_get("anchored")? {
        Some(Anchor {
            read_through: row
                .try_get::<Option<DateTime<Utc>>, _>("read_through_at")?
                .map(|at| -> Result<ReadThrough> {
                    Ok(ReadThrough {
                        id: hex("read_through_id")?,
                        at: at.timestamp(),
                    })
                })
                .transpose()?,
            unread_from: hex("unread_from_id")?,
        })
    } else {
        None
    };
    Ok(Row {
        kind,
        id: row.try_get("id")?,
        channel_id: row.try_get("channel_id")?,
        root_id: hex("root_id")?,
        at: sort_at.timestamp(),
        preview,
        unread: row.try_get("unread")?,
        state,
        follow,
        anchor,
        sort_at: sort_at.timestamp_micros(),
    })
}

fn count(value: i64, most: u32) -> u32 {
    value.clamp(0, i64::from(most)) as u32
}

fn micros(value: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp_micros(value).ok_or(DbError::InvalidTimestamp(value))
}

fn reset() -> Page {
    Page {
        reset: true,
        ..Page::default()
    }
}

/// What a `since` read found changed.
#[derive(Default)]
struct Changed {
    channels: Vec<Uuid>,
    roots: Vec<Vec<u8>>,
    /// Channels the person joined, whose threads are all new to the client.
    joined: Vec<Uuid>,
    /// Any thread follow choice changed since the marker, or a channel was joined.
    follows_changed: bool,
}

impl Changed {
    fn is_empty(&self) -> bool {
        self.channels.is_empty() && self.roots.is_empty()
    }
}

/// Only the groups of `kinds`: a threads-only read still looks for joined
/// channels, whose threads are new to it. `None` when more changed than a
/// `since` read returns, across both groups.
async fn changed(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    since: Since,
    kinds: &[RowKind],
) -> Result<Option<Changed>> {
    let conversations = kinds.iter().any(|kind| kind.rank() == 0);
    let threads = kinds.contains(&RowKind::Thread);
    // scope-lint: manual: changed_sql() binds community_id = $1 on every table
    let rows = sqlx::query(sqlx::AssertSqlSafe(changed_sql()))
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .bind(since.seq)
        .bind(since.at)
        .bind(MAX_SINCE_ROWS as i64 + 1)
        .bind(conversations)
        .bind(threads)
        .fetch_all(&mut *conn)
        .await?;
    let mut changed = Changed::default();
    for row in rows {
        let channel: Uuid = row.try_get("channel_id")?;
        let root: Vec<u8> = row.try_get("root_id")?;
        if row.try_get("joined")? && threads {
            changed.joined.push(channel);
        }
        if row.try_get("follow_changed")? {
            changed.follows_changed = true;
        }
        if !root.is_empty() {
            changed.roots.push(root);
        } else if conversations && !changed.channels.contains(&channel) {
            // The first and third branches can both report a conversation.
            changed.channels.push(channel);
        }
    }
    if !changed.joined.is_empty() {
        add_joined_threads(conn, community, actor, &mut changed).await?;
    }
    if changed.channels.len() + changed.roots.len() > MAX_SINCE_ROWS {
        return Ok(None);
    }
    Ok(Some(changed))
}

/// Adds the person's threads in the channels they joined, which are all new
/// to the client.
async fn add_joined_threads(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    changed: &mut Changed,
) -> Result<()> {
    let rows = sqlx::query(JOINED_THREADS)
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .bind(&changed.joined)
        .bind(MAX_SINCE_ROWS as i64 + 1)
        .fetch_all(&mut *conn)
        .await?;
    for row in rows {
        if row.try_get("follow_changed")? {
            changed.follows_changed = true;
        }
        let root: Vec<u8> = row.try_get("root_id")?;
        if !changed.roots.contains(&root) {
            changed.roots.push(root);
        }
    }
    Ok(())
}

/// Why the query is invalid, if it is.
fn invalid(query: &Query) -> Option<&'static str> {
    let limit_ok = |limit: &usize| (1..=MAX_LIMIT).contains(limit);
    match &query.select {
        Select::Page { limit, .. } | Select::Mentions { limit, .. } if !limit_ok(limit) => {
            Some("invalid limit")
        }
        Select::Ids { channels, roots }
            if !(1..=MAX_NAMED).contains(&(channels.len() + roots.len())) =>
        {
            Some("invalid id list")
        }
        Select::Mentions { .. } => None,
        // Mentions are a feed of their own, not rows of this list.
        _ if query.kinds.contains(&RowKind::Mention) => Some("mentions are read on their own"),
        _ => None,
    }
}

impl Db {
    /// One read of the person's activity list.
    ///
    /// The first read starts the person's account: nothing stored before it
    /// is unread. First pages, `since` reads and reads of named rows first
    /// rebuild shared rows that are behind the event log. Callers must
    /// recheck admission and membership before releasing rows.
    pub async fn activity(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        retention_seconds: u32,
        query: &Query,
    ) -> Result<Page> {
        self.activity_with_groups(community, actor, retention_seconds, query, false)
            .await
    }

    /// [`Db::activity`], and with `group_mentions` a message that tags a
    /// group the person is in now counts as a mention of them, as a `p` tag
    /// does: in the mention feed, the unread total and a `since` read's check
    /// for a new mention. This is the relay's `mentionable_groups` switch.
    /// Off, it is what [`Db::activity`] reads.
    pub async fn activity_with_groups(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        retention_seconds: u32,
        query: &Query,
        group_mentions: bool,
    ) -> Result<Page> {
        if let Some(what) = invalid(query) {
            return Err(DbError::InvalidData(what.into()));
        }
        if let Select::Mentions {
            before,
            limit,
            unread,
        } = &query.select
        {
            return self
                .mentions(
                    community,
                    actor,
                    retention_seconds,
                    FeedPage {
                        before: before.as_ref(),
                        limit: *limit,
                        unread: *unread,
                    },
                    group_mentions,
                )
                .await;
        }
        let actor_bytes = actor.to_bytes();
        let actor_hex = hex::encode(actor_bytes);
        let named = match &query.select {
            Select::Ids { channels, roots } => Some((
                channels.clone(),
                roots.iter().map(|id| id.to_vec()).collect::<Vec<_>>(),
            )),
            _ => None,
        };
        let first = !matches!(
            &query.select,
            Select::Page {
                before: Some(_),
                ..
            }
        );
        if first {
            self.start_and_repair(community, &actor_bytes, named.as_ref())
                .await?;
        }

        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        // One snapshot for every query, so the marker, the rows and the
        // totals describe the same moment.
        let mut tx = conn.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql("SET LOCAL statement_timeout = '5000ms'; SET LOCAL jit = off")
            .execute(&mut *tx)
            .await?;
        let snapshot = snapshot(&mut tx, community, &actor_bytes).await?;
        let marker = Marker {
            seq: snapshot.seq,
            micros: snapshot.now.timestamp_micros(),
        };
        // Only a read that counts mentions needs the person's groups.
        let reader_groups = match &query.select {
            Select::Page { before: None, .. } | Select::Since(_) if group_mentions => {
                groups::of_reader(&mut tx, community, &actor_bytes).await?
            }
            _ => Groups::default(),
        };
        let horizon = snapshot.now - chrono::Duration::seconds(HORIZON_SECONDS);
        let since = match &query.select {
            Select::Since(since) => {
                let at = micros(since.micros)?;
                // A marker from before a forced reset rebuilds the list once:
                // the fresh marker carries the newer counter.
                if at < horizon || since.seq > snapshot.seq || since.seq < snapshot.reset_seq {
                    return Ok(reset());
                }
                Some(Since {
                    seq: since.seq,
                    at: at - chrono::Duration::seconds(COMMIT_SKEW_SECONDS),
                })
            }
            _ => None,
        };
        let wants = |rank: u8| query.kinds.iter().any(|kind| kind.rank() == rank);
        // A `since` read first finds what changed, then reads only those rows.
        let changed = match since {
            Some(since) => {
                match changed(&mut tx, community, &actor_bytes, since, &query.kinds).await? {
                    Some(changed) => Some(changed),
                    None => return Ok(reset()),
                }
            }
            None => None,
        };
        let (cursor, limit) = match &query.select {
            Select::Page { before, limit } => (before.as_ref(), Some(*limit)),
            Select::Since(_) => (None, Some(MAX_SINCE_ROWS)),
            Select::Ids { .. } => (None, None),
            Select::Mentions { .. } => (None, None),
        };
        let cursor = match cursor {
            Some(cursor) => Some((
                micros(cursor.micros)?,
                i32::from(cursor.rank),
                cursor.id.as_str(),
            )),
            None => None,
        };
        let listing = matches!(query.select, Select::Page { .. });
        let binds = Binds {
            community: *community.as_uuid(),
            actor: &actor_bytes,
            actor_hex: &actor_hex,
            snapshot,
            mention_floor: snapshot.now - chrono::Duration::seconds(i64::from(retention_seconds)),
            kinds: query.kinds.iter().map(|kind| kind.as_str()).collect(),
            cursor,
            since,
            groups: &reader_groups,
        };
        let conversations = conversations_sql();
        let threads = threads_sql();
        // The rows each group is restricted to; `None` is the whole group.
        let (channels, roots) = match (&changed, &named) {
            (Some(changed), _) => (
                Some(changed.channels.as_slice()),
                Some(changed.roots.as_slice()),
            ),
            (None, Some((channels, roots))) => (Some(channels.as_slice()), Some(roots.as_slice())),
            (None, None) => (None, None),
        };
        let row_limit = limit.map(|limit| limit as i64 + 1);
        let groups: [(u8, &str, Option<Scope<'_>>); 2] = [
            (
                0,
                &conversations,
                channels.is_none_or(|ids| !ids.is_empty()).then(|| Scope {
                    channels,
                    limit: row_limit,
                    ..Scope::default()
                }),
            ),
            (
                1,
                &threads,
                roots.is_none_or(|ids| !ids.is_empty()).then(|| Scope {
                    roots,
                    limit: row_limit,
                    ..Scope::default()
                }),
            ),
        ];
        let mut rows = Vec::new();
        let mut more = false;
        for (rank, base, scope) in groups {
            let Some(scope) = scope.filter(|_| wants(rank)) else {
                continue;
            };
            let found = binds
                .bind(select_sql(base, rank), scope)
                .fetch_all(&mut *tx)
                .await?;
            more |= limit.is_some_and(|limit| found.len() > limit);
            for found in &found {
                rows.push(row(found)?);
            }
        }
        if since.is_some() && more {
            return Ok(reset());
        }
        rows.sort_by(|a, b| {
            (b.sort_at, a.kind.rank(), &a.id).cmp(&(a.sort_at, b.kind.rank(), &b.id))
        });
        let follow_changes = match (since, &changed, wants(1)) {
            (Some(since), Some(changed), true) => Some(FollowChanges {
                after: since.seq,
                next: snapshot.seq,
                changed: changed.follows_changed,
            }),
            _ => None,
        };
        let mut page = Page {
            marker: first.then_some(marker),
            follow_changes,
            ..Page::default()
        };
        if let (true, Some(limit)) = (listing, limit) {
            more |= rows.len() > limit;
            rows.truncate(limit);
            page.next = match (more, rows.last()) {
                (true, Some(last)) => Some(last.cursor()),
                _ => None,
            };
        }
        page.rows = rows;
        if let Some(since) = since {
            // A conversation's removal is always reported: its threads go
            // with it.
            page.removed = removed(&mut tx, community, &actor_bytes, since.at).await?;
            if wants(1) {
                page.removed.extend(
                    removed_threads(&mut tx, community, &actor_bytes, since, snapshot.now).await?,
                );
            }
            // More removals than one read returns: the client reads again.
            if page.removed.len() > MAX_SINCE_ROWS {
                return Ok(reset());
            }
        }
        // A `since` read that found nothing has nothing new to count. A
        // mention is not a row of this list, so its arrival is asked for.
        let counted = match (&query.select, since) {
            (Select::Page { .. }, _) => first,
            (Select::Since(_), Some(Since { at, .. })) => {
                !page.rows.is_empty()
                    || !page.removed.is_empty()
                    || changed.as_ref().is_some_and(|changed| !changed.is_empty())
                    || (group_mentions
                        && group_membership_changed(&mut tx, community, &actor_bytes, at).await?)
                    || mentioned_since(
                        &mut tx,
                        community,
                        &actor_hex,
                        &actor_bytes,
                        at,
                        &reader_groups,
                    )
                    .await?
            }
            _ => false,
        };
        // `counted` misses a change in a group `kinds` leaves out.
        let mut mention_total = None;
        if since.is_some() && (counted || !(wants(0) && wants(1))) {
            let (unread, total) = unread_mentions(&mut tx, &binds).await?;
            page.unread_mentions = Some(unread);
            mention_total = Some(total);
        }
        if counted {
            page.totals =
                Some(totals(&mut tx, &binds, &conversations, &threads, mention_total).await?);
        }
        tx.commit().await?;
        Ok(page)
    }

    /// Starts the person's account, then rebuilds the shared rows the read
    /// would show that are behind the event log: all of them, or only the
    /// `named` channels and threads.
    ///
    /// The check for rows behind the log is best effort, like the rebuild:
    /// when one of its queries passes its statement timeout, loses a lock wait
    /// or deadlocks, the read serves the rows as stored (a deleted message or
    /// edit is never shown) and the next read checks again. Any other error
    /// fails the read, as does failing to start the account. Either way, what
    /// the check found before it stopped is rebuilt.
    async fn start_and_repair(
        &self,
        community: CommunityId,
        actor: &[u8; 32],
        named: Option<&(Vec<Uuid>, Vec<Vec<u8>>)>,
    ) -> Result<()> {
        self.start_account(community, actor).await?;
        let started = std::time::Instant::now();
        let (wanting, stopped) = self.find_wanting(community, actor, named).await;
        let outcome = stopped.as_ref().map_or(Freshness::Checked, Freshness::of);
        metrics::histogram!("buzz_db_activity_freshness_check_seconds", "outcome" => outcome.label())
            .record(started.elapsed().as_secs_f64());
        // What the check found before it stopped is rebuilt either way.
        if !wanting.is_empty() {
            self.repair_activity(community, &wanting).await;
        }
        match stopped {
            Some(error) if !outcome.serves_stored() => return Err(error),
            Some(error) => {
                tracing::debug!(error_kind = %error.kind(), %community, outcome = outcome.label(), "activity freshness not fully checked")
            }
            None => {}
        }
        Ok(())
    }

    /// The shared rows the read would show that are behind the event log,
    /// channels first, and the error the check stopped at, if any: a check
    /// that stops early keeps what it found.
    async fn find_wanting(
        &self,
        community: CommunityId,
        actor: &[u8; 32],
        named: Option<&(Vec<Uuid>, Vec<Vec<u8>>)>,
    ) -> (fill::Wanting, Option<DbError>) {
        let mut wanting = fill::Wanting::default();
        let stopped = async {
            let mut conn = observability::acquire_writer(
                &self.pool,
                observability::WriterOperation::SubscriptionHistory,
            )
            .await?;
            // Bounded like the read itself, so a request that gives up does not
            // leave the check running.
            let mut tx = conn.begin().await?;
            sqlx::raw_sql("SET LOCAL statement_timeout = '3000ms'; SET LOCAL jit = off")
                .execute(&mut *tx)
                .await?;
            let (channels, roots) = (named.map(|n| n.0.as_slice()), named.map(|n| n.1.as_slice()));
            #[cfg(test)]
            super::test_hooks::before(super::test_hooks::Query::Channels, community, &mut tx)
                .await?;
            wanting.channels = fill::wanting_channels(&mut tx, community, actor, channels).await?;
            #[cfg(test)]
            super::test_hooks::before(super::test_hooks::Query::Threads, community, &mut tx)
                .await?;
            wanting.threads = fill::wanting_threads(&mut tx, community, actor, roots).await?;
            Ok::<_, DbError>(())
        }
        .await
        .err();
        (wanting, stopped)
    }

    /// One page of the person's mentions, newest first; `unread` keeps only
    /// those not yet read. It reads no shared row, so it rebuilds nothing,
    /// and it returns no marker and no totals: the list read has those.
    async fn mentions(
        &self,
        community: CommunityId,
        actor: &nostr::PublicKey,
        retention_seconds: u32,
        page: FeedPage<'_>,
        group_mentions: bool,
    ) -> Result<Page> {
        let FeedPage {
            before,
            limit,
            unread,
        } = page;
        let actor_bytes = actor.to_bytes();
        let actor_hex = hex::encode(actor_bytes);
        let before = match before {
            Some(cursor) => Some((
                micros(cursor.micros)?,
                hex::decode(&cursor.id)
                    .ok()
                    .filter(|id| id.len() == 32)
                    .ok_or_else(|| DbError::InvalidData("invalid cursor".into()))?,
            )),
            None => None,
        };
        if before.is_none() {
            self.start_account(community, &actor_bytes).await?;
        }
        let mut conn = observability::acquire_writer(
            &self.pool,
            observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let mut tx = conn.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql("SET LOCAL statement_timeout = '5000ms'; SET LOCAL jit = off")
            .execute(&mut *tx)
            .await?;
        let snapshot = snapshot(&mut tx, community, &actor_bytes).await?;
        let floor = snapshot.now - chrono::Duration::seconds(i64::from(retention_seconds));
        // Nothing before the account's start is unread: do not scan it.
        let floor = match snapshot.started_at {
            Some(started) if unread => floor.max(started),
            _ => floor,
        };
        let groups = if group_mentions {
            groups::of_reader(&mut tx, community, &actor_bytes).await?
        } else {
            Groups::default()
        };
        // scope-lint: manual: mentions_sql() binds community_id = $1 on every table
        let found = groups
            .bind(
                sqlx::query(sqlx::AssertSqlSafe(mentions_sql(&groups)))
                    .bind(community.as_uuid())
                    .bind(actor_bytes.as_slice())
                    .bind(&actor_hex)
                    .bind(snapshot.started_at)
                    .bind(floor)
                    .bind(ELIGIBLE_KINDS.to_vec())
                    .bind(before.as_ref().map(|before| before.0))
                    .bind(before.as_ref().map(|before| before.1.as_slice()))
                    .bind(PREVIEW_CHARS as i32)
                    .bind(MENTION_SCAN)
                    .bind(unread)
                    .bind(limit as i64 + 1),
            )
            .persistent(groups.branches() == 0)
            .fetch_all(&mut *tx)
            .await?;
        let mut rows = found.iter().map(row).collect::<Result<Vec<_>>>()?;
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(Row::cursor)
        } else {
            // The page holds every row the scan passed. When the scan ran to
            // its bound there may be more beyond it: continue from there.
            mentions_scanned(
                &mut tx,
                community.as_uuid(),
                &actor_bytes,
                &actor_hex,
                floor,
                before.as_ref(),
                &groups,
            )
            .await?
            .map(|last| -> Result<Cursor> {
                Ok(Cursor {
                    micros: last
                        .try_get::<DateTime<Utc>, _>("received_at")?
                        .timestamp_micros(),
                    rank: RowKind::Mention.rank(),
                    id: hex::encode(last.try_get::<Vec<u8>, _>("event_id")?),
                })
            })
            .transpose()?
        };
        tx.commit().await?;
        Ok(Page {
            rows,
            next,
            ..Page::default()
        })
    }

    /// Start the person's account on their first read. Reading the list is
    /// what turns unread tracking on, so nothing older is ever unread.
    async fn start_account(&self, community: CommunityId, actor: &[u8; 32]) -> Result<()> {
        let started: Option<Option<DateTime<Utc>>> = sqlx::query_scalar(
            "SELECT started_at FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
        )
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        if started.flatten().is_some() {
            return Ok(());
        }
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        crate::store::personal_read::deadlines(tx.conn()).await?;
        sqlx::query(
            "INSERT INTO personal_read_accounts AS a (community_id,actor,started_at)
             VALUES ($1,$2,now())
             ON CONFLICT (community_id,actor) DO UPDATE SET started_at=now()
             WHERE a.started_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .execute(tx.conn())
        .await?;
        tx.commit().await
    }
}

/// Whether the person's membership of a group changed since `at`: they
/// joined, rejoined, left or were removed, or a group they are in was deleted.
/// The groups whose mentions count for them changed, so their unread mention
/// total may have, though no row of the list did.
///
/// This is what [`changed_sql`] and [`removed`] do for a channel of the list:
/// a membership row moved (`sync_modified_at`, which a join, a rejoin and a
/// removal set) or the channel was deleted under a current member. A rejoin
/// also moves the start of the membership (`member_since`), which is what
/// decides which of the group's mentions count; it is asked for on its own so
/// the recount does not depend on the writer moving both. Those two leave
/// the group channel type out, because the list does not show it, so a join
/// or leave of a group never made a `since` read recount. Only while the
/// relay counts group mentions.
async fn group_membership_changed(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    at: DateTime<Utc>,
) -> Result<bool> {
    Ok(sqlx::query(
        "SELECT EXISTS (
            SELECT 1 FROM channel_members cm
            JOIN channels c ON c.community_id = $1 AND c.id = cm.channel_id
                AND c.channel_type = 'group'
            WHERE cm.community_id = $1 AND cm.pubkey = $2
                AND (((cm.sync_modified_at >= $3 OR cm.member_since >= $3)
                        AND c.deleted_at IS NULL)
                    OR (c.deleted_at >= $3 AND cm.removed_at IS NULL
                        AND cm.role::text <> 'writer')))",
    )
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .bind(at)
    .fetch_one(&mut *conn)
    .await?
    .try_get(0)?)
}

/// Whether a message tagged the person, or one of their groups, since `at`:
/// the unread mention total may have changed though no row did.
async fn mentioned_since(
    conn: &mut PgConnection,
    community: CommunityId,
    actor_hex: &str,
    actor: &[u8; 32],
    at: DateTime<Utc>,
    groups: &Groups,
) -> Result<bool> {
    // scope-lint: manual: mentioned_since_sql() binds community_id = $1 on every table
    let query = sqlx::query(sqlx::AssertSqlSafe(mentioned_since_sql(groups)))
        .bind(community.as_uuid())
        .bind(actor_hex)
        .bind(at)
        .bind(actor.as_slice());
    let query = if groups.branches() == 0 {
        query
    } else {
        groups
            .bind(query.bind(ELIGIBLE_KINDS.to_vec()))
            .persistent(false)
    };
    Ok(query.fetch_one(&mut *conn).await?.try_get(0)?)
}

async fn snapshot(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
) -> Result<Snapshot> {
    let row = sqlx::query(
        "SELECT now() AS now, a.started_at, COALESCE(a.seq, 0) AS seq,
            COALESCE(a.reset_seq, 0) AS reset_seq
         FROM (SELECT 1) one LEFT JOIN personal_read_accounts a
            ON a.community_id=$1 AND a.actor=$2",
    )
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .fetch_one(&mut *conn)
    .await?;
    Ok(Snapshot {
        started_at: row.try_get("started_at")?,
        seq: row.try_get("seq")?,
        reset_seq: row.try_get("reset_seq")?,
        now: row.try_get("now")?,
    })
}

/// The last mention a scan of the person's mentions since `floor`, resumed
/// after `before`, reaches when it runs to its bound: `(received_at,
/// event_id)`.
async fn mentions_scanned(
    conn: &mut PgConnection,
    community: &Uuid,
    actor: &[u8; 32],
    actor_hex: &str,
    floor: DateTime<Utc>,
    before: Option<&(DateTime<Utc>, Vec<u8>)>,
    groups: &Groups,
) -> Result<Option<PgRow>> {
    // scope-lint: manual: mentions_scanned_sql() binds community_id = $1 on every table
    let scanned = sqlx::query(sqlx::AssertSqlSafe(mentions_scanned_sql(groups)))
        .bind(community)
        .bind(actor_hex)
        .bind(floor)
        .bind(ELIGIBLE_KINDS.to_vec())
        .bind(before.map(|before| before.0))
        .bind(before.map(|before| before.1.as_slice()))
        .bind(MENTION_SCAN - 1);
    // The group branches also name the person's key, then their values.
    let scanned = if groups.branches() == 0 {
        scanned
    } else {
        groups
            .bind(scanned.bind(actor.as_slice()))
            .persistent(false)
    };
    Ok(scanned.fetch_optional(&mut *conn).await?)
}

/// The person's newest unread mentions and the unread mention total.
async fn unread_mentions(
    conn: &mut PgConnection,
    binds: &Binds<'_>,
) -> Result<(UnreadMentions, i64)> {
    let scope = Scope {
        limit: Some(MAX_UNREAD_MENTIONS as i64 + 1),
        ..Scope::default()
    };
    let mut rows = binds
        .bind_mentions(mention_list_sql(binds.groups), scope)
        .fetch_all(&mut *conn)
        .await?;
    let total = match rows.first() {
        Some(row) => row.try_get("total")?,
        None => 0,
    };
    // Nothing before the account's start is unread, so nothing is scanned.
    let floor = binds
        .mention_floor
        .max(binds.snapshot.started_at.unwrap_or(binds.snapshot.now));
    let last = if rows.len() > MAX_UNREAD_MENTIONS {
        rows.truncate(MAX_UNREAD_MENTIONS);
        rows.last()
            .map(|row| row.try_get("received_at"))
            .transpose()?
    } else {
        // The last mention the scan reached, when it ran to its bound.
        mentions_scanned(
            conn,
            &binds.community,
            binds.actor,
            binds.actor_hex,
            floor,
            None,
            binds.groups,
        )
        .await?
        .map(|row| row.try_get("received_at"))
        .transpose()?
    };
    let ids = rows
        .iter()
        .map(|row| Ok(hex::encode(row.try_get::<Vec<u8>, _>("event_id")?)))
        .collect::<Result<_>>()?;
    let channels = rows
        .iter()
        .map(|row| row.try_get("channel_id"))
        .collect::<std::result::Result<_, _>>()?;
    let unread = UnreadMentions {
        ids,
        after: last.unwrap_or(floor).timestamp(),
        channels,
    };
    Ok((unread, total))
}

/// `mention` is the unread mention total, when the read already has it.
async fn totals(
    conn: &mut PgConnection,
    binds: &Binds<'_>,
    conversations: &str,
    threads: &str,
    mention: Option<i64>,
) -> Result<Totals> {
    let mut totals = Totals::default();
    for base in [conversations, threads] {
        let rows = binds
            .bind(totals_sql(base), Scope::default())
            .fetch_all(&mut *conn)
            .await?;
        for row in rows {
            let unread = count(row.try_get("unread")?, u32::MAX);
            match kind_of(row.try_get("kind")?)? {
                RowKind::Channel => totals.channel = unread,
                RowKind::Dm => totals.dm = unread,
                RowKind::Solo => totals.solo = unread,
                RowKind::Thread => totals.thread = unread,
                RowKind::Mention => {}
            }
        }
    }
    let unread = match mention {
        Some(unread) => unread,
        None => {
            let scope = Scope {
                limit: Some(i64::from(MAX_MENTIONS) + 1),
                ..Scope::default()
            };
            binds
                .bind_mentions(mention_total_sql(binds.groups), scope)
                .fetch_one(&mut *conn)
                .await?
                .try_get(0)?
        }
    };
    totals.mention = count(unread, MAX_MENTIONS);
    Ok(totals)
}

/// Conversations the person left, or that were deleted, since `since`. Their
/// thread and mention rows go with them: a client drops rows by channel. A
/// member demoted to `writer` can no longer read the conversation, so it is
/// reported as left; promotion back bumps `sync_modified_at` and lists it again.
async fn removed(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    since: DateTime<Utc>,
) -> Result<Vec<Removed>> {
    // A deletion is reported only to current members: someone who left
    // earlier no longer has the row.
    // scope-lint: manual: cm on community_id = $1, c joins on it; legacy adds a constant type list
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT c.id, c.channel_type::text AS channel_type, 'buzz.solo' = ANY(c.labels) AS solo
         FROM channel_members cm
         JOIN channels c ON c.community_id = cm.community_id AND c.id = cm.channel_id
         WHERE cm.community_id = $1 AND cm.pubkey = $2 AND {legacy}
            AND (((cm.removed_at IS NOT NULL OR cm.role::text = 'writer')
                    AND cm.sync_modified_at >= $3)
                OR (cm.removed_at IS NULL AND cm.role::text <> 'writer'
                    AND c.deleted_at >= $3))
         ORDER BY c.id LIMIT $4",
        legacy = legacy_channel_type_sql("c.channel_type"),
    )))
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .bind(since)
    .bind(MAX_SINCE_ROWS as i64 + 1)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let kind = match (
                row.try_get::<&str, _>("channel_type")?,
                row.try_get("solo")?,
            ) {
                ("dm", _) => RowKind::Dm,
                (_, true) => RowKind::Solo,
                _ => RowKind::Channel,
            };
            Ok(Removed {
                kind,
                id: row.try_get::<Uuid, _>("id")?.to_string(),
            })
        })
        .collect()
}

/// Threads that left the list since the marker: the person's own change since
/// `since.seq` (a state set back to `default`, or a flag cleared, on a thread
/// they are not otherwise part of), or a shared row that lost its last
/// activity since `since.at` (its only reply was deleted). A thread that only
/// aged out is not reported.
async fn removed_threads(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8; 32],
    since: Since,
    now: DateTime<Utc>,
) -> Result<Vec<Removed>> {
    // Only in conversations the person is still in: leaving one, or its
    // deletion, is reported by [`removed`], and its threads go with it.
    // scope-lint: manual: f, cm, c, h all bind community_id = $1; legacy adds a constant type list
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT encode(f.root_id, 'hex') AS id FROM personal_read_frontiers f
         JOIN channel_members cm ON cm.community_id = $1 AND cm.channel_id = f.channel_id
            AND cm.pubkey = $2 AND cm.removed_at IS NULL AND cm.role::text <> 'writer'
         JOIN channels c ON c.community_id = $1 AND c.id = f.channel_id
            AND c.deleted_at IS NULL AND {legacy}
         LEFT JOIN thread_heads h ON h.community_id = $1 AND h.root_id = f.root_id
         WHERE f.community_id = $1 AND f.actor = $2 AND f.root_id <> ''::bytea
            AND ((f.seq > $3 AND NOT (f.state <> 'default' OR f.marked_unread
                    OR COALESCE(f.engaged_at >= $4::timestamptz - make_interval(secs => $5),
                        false)))
                OR (h.activity_at IS NULL AND h.updated_at >= $7))
         ORDER BY f.seq LIMIT $6",
        legacy = legacy_channel_type_sql("c.channel_type"),
    )))
    .bind(community.as_uuid())
    .bind(actor.as_slice())
    .bind(since.seq)
    .bind(now)
    .bind(HORIZON_SECONDS as f64)
    .bind(MAX_SINCE_ROWS as i64 + 1)
    .bind(since.at)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Removed {
                kind: RowKind::Thread,
                id: row.try_get("id")?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_serves_stored_rows_only_through_transient_failures() {
        use crate::error::DriverError;
        let driver = || DriverError(sqlx::Error::Protocol("test".into()));
        let of = |error: DbError| Freshness::of(&error);
        assert_eq!(of(DbError::Cancelled(driver())), Freshness::TimedOut);
        assert_eq!(of(DbError::LockTimeout(driver())), Freshness::Busy);
        assert_eq!(of(DbError::Deadlock(driver())), Freshness::Busy);
        // The read's own queries would wait for the pool, or fail, again.
        for failing in [
            DbError::from(sqlx::Error::PoolTimedOut),
            DbError::from(sqlx::Error::PoolClosed),
            DbError::InvalidData("bad row".into()),
            DbError::Database(driver()),
        ] {
            assert_eq!(of(failing), Freshness::Error);
        }
        assert!(Freshness::TimedOut.serves_stored() && Freshness::Busy.serves_stored());
        assert!(!Freshness::Error.serves_stored());
    }
}
