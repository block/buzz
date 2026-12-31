use super::model::*;
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use crate::{observability, CommunityTx, Db, Result, Scope};

/// `carry_unread` intents ignored because the person's carryover had already
/// closed. Each one is a scope that NIP-RS showed unread and the relay does
/// not: a client that let another intent ahead of its carryover, a late
/// retry, or a second device upgrading after the first.
const CARRY_AFTER_CLOSE: &str = "buzz_db_activity_carry_unread_after_close_total";

/// An intent's ids, decoded before any database work: a malformed one is
/// `invalid`, never `blocked`, and takes no lock.
struct Operands {
    /// The thread root, empty for a channel timeline.
    root: Vec<u8>,
    /// What the intent changes.
    op: Op,
}

/// An intent's change, with the message it names, if it names one.
enum Op {
    At(At),
    Unread,
    Carry,
    /// Carried state from an older client (`carry_state`).
    CarryState(&'static str),
    /// The stored state: `set_state`'s, or a `set_follow`'s without a time.
    State(&'static str),
    /// A `set_follow` with the time the person chose it.
    FollowAt(Follow, DateTime<Utc>),
}

/// An intent that names a message: what it does, and the message's id.
struct At {
    what: AtMessage,
    id: [u8; 32],
}

/// What an intent that names a message does with it.
#[derive(Clone, Copy)]
enum AtMessage {
    /// `mark_through`.
    Through,
    /// `mark_read`.
    Read,
    /// `mark_unread` with a `message_id`.
    UnreadFrom,
}

fn operands(intent: &ReadIntent) -> Option<Operands> {
    let root = match &intent.target().root_id {
        Some(root) => parse_event_id(root)?.to_vec(),
        None => Vec::new(),
    };
    let at = |what, id: &str| {
        Some(Op::At(At {
            what,
            id: parse_event_id(id)?,
        }))
    };
    let op = match intent {
        ReadIntent::MarkThrough { message_id, .. } => at(AtMessage::Through, message_id)?,
        ReadIntent::MarkRead { message_id, .. } => at(AtMessage::Read, message_id)?,
        ReadIntent::MarkUnread {
            message_id: Some(message_id),
            ..
        } => at(AtMessage::UnreadFrom, message_id)?,
        ReadIntent::MarkUnread {
            message_id: None, ..
        } => Op::Unread,
        ReadIntent::CarryUnread { .. } => Op::Carry,
        ReadIntent::CarryState { state, .. } => Op::CarryState(state.as_str()),
        ReadIntent::SetState { state, .. } => Op::State(state.as_str()),
        // A follow is a thread's: a channel timeline has none.
        ReadIntent::SetFollow { target, .. } if target.root_id.is_none() => return None,
        ReadIntent::SetFollow {
            follow,
            at: Some(at),
            ..
        } => {
            let at = DateTime::from_timestamp(i64::from(*at), 0)?;
            if at > Utc::now() + chrono::Duration::seconds(MAX_FOLLOW_LEAD_SECONDS) {
                return None;
            }
            Op::FollowAt(*follow, at)
        }
        ReadIntent::SetFollow { follow, .. } => Op::State(follow.stored()),
    };
    Some(Operands { root, op })
}

pub(crate) async fn deadlines(conn: &mut PgConnection) -> Result<()> {
    sqlx::query("SET LOCAL statement_timeout = '2000ms'")
        .execute(&mut *conn)
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '500ms'")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Take the person's account row, starting the account if this is their
/// first personal write. Returns the next value of their change counter and
/// whether their NIP-RS carryover is still open: they have made no mark or
/// unread here, and a `set_state` or `set_follow` of any kind leaves it open.
/// Holding the row serializes the person's own writes, never shared
/// conversation rows, so counter order is commit order.
async fn lock_account(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
) -> Result<(i64, bool)> {
    Ok(sqlx::query_as(
        "INSERT INTO personal_read_accounts AS a (community_id,actor,started_at,seq)
         VALUES ($1,$2,now(),1)
         ON CONFLICT (community_id,actor) DO UPDATE
         SET started_at=COALESCE(a.started_at, now()), seq=a.seq+1
         RETURNING seq, carry_closed_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .fetch_one(tx.conn())
    .await?)
}

/// Resource access is independent of roster membership. Do not row-lock shared
/// conversation tables: private progress must not serialize legacy ingest or
/// deletion. A racing revoke hides projections; it need not erase private intent.
async fn access(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8],
    channel: Uuid,
) -> Result<bool> {
    let visibility: Option<String> = sqlx::query_scalar(
        "SELECT visibility::text FROM channels
         WHERE community_id=$1 AND id=$2 AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_optional(&mut *conn)
    .await?;
    match visibility.as_deref() {
        None => Ok(false),
        Some("open") => Ok(true),
        Some(_) => member(conn, community, actor, channel).await,
    }
}

/// Whether the person is a member of the channel, as the list joins it.
async fn member(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8],
    channel: Uuid,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT pubkey FROM channel_members WHERE community_id=$1 AND channel_id=$2
         AND pubkey=$3 AND removed_at IS NULL AND role::text <> 'writer'",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(actor)
    .fetch_optional(&mut *conn)
    .await?
    .is_some())
}

struct Message {
    id: Vec<u8>,
    received_at: DateTime<Utc>,
    root: Option<Vec<u8>>,
    /// A reply by its own tags, with no thread row to name its root.
    unresolved: bool,
    /// A depth-1 reply broadcast to the channel: part of both timelines.
    broadcast: bool,
}

/// A channel event and its canonical ancestry. `kinds` bounds the lookup: an
/// anchor must be a kind that can be unread; a thread root need not be.
async fn message(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
    id: &[u8],
    kinds: Option<&[i32]>,
) -> Result<Option<Message>> {
    let row = sqlx::query(
        "SELECT e.id, e.received_at, e.tags, tm.root_event_id,
             COALESCE(tm.depth = 1 AND tm.broadcast, false) AS broadcast
         FROM events e LEFT JOIN thread_metadata tm ON tm.community_id=e.community_id
             AND tm.event_created_at=e.created_at AND tm.event_id=e.id AND tm.channel_id=e.channel_id
         WHERE e.community_id=$1 AND e.channel_id=$2 AND e.id=$3
             AND ($4::int4[] IS NULL OR e.kind=ANY($4))
         LIMIT 1",
    ).bind(community.as_uuid()).bind(channel).bind(id).bind(kinds).fetch_optional(&mut *conn).await?;
    row.map(|row| {
        let received_at: DateTime<Utc> = row.try_get("received_at")?;
        let id: Vec<u8> = row.try_get("id")?;
        let root: Option<Vec<u8>> = row.try_get("root_event_id")?;
        let tags: serde_json::Value = row.try_get("tags")?;
        let tags: Vec<Vec<String>> = serde_json::from_value(tags)
            .map_err(|_| crate::DbError::InvalidData("invalid message tags".into()))?;
        let markers =
            buzz_core::nip10::parse_thread_markers_from_parts(tags.iter().map(Vec::as_slice));
        Ok(Message {
            id,
            received_at,
            unresolved: markers.resolve().is_some() && root.is_none(),
            root,
            broadcast: row.try_get("broadcast")?,
        })
    })
    .transpose()
}

/// Whose write this is, and what `lock_account` read for it.
#[derive(Clone, Copy)]
struct Account<'a> {
    community: CommunityId,
    actor: &'a [u8],
    /// The value of their change counter this write takes.
    seq: i64,
    /// Whether their NIP-RS carryover is still open.
    carry_open: bool,
    /// Whether a `g` tag naming a group they are in counts as a mention of
    /// them: the relay's `mentionable_groups` switch.
    group_mentions: bool,
}

/// What an intent changes: a channel's timeline, or one thread of it (`root`
/// is empty for the timeline).
#[derive(Clone, Copy)]
struct Context<'a> {
    channel: Uuid,
    root: &'a [u8],
}

impl Context<'_> {
    /// Whether the message is one of the context's own: a channel's
    /// top-level message or broadcast reply, or a thread's root or reply.
    fn holds(&self, msg: &Message) -> bool {
        let root = self.root;
        if root.is_empty() {
            let is_reply = msg.root.as_ref().is_some_and(|r| r != &msg.id);
            return !is_reply || msg.broadcast;
        }
        msg.id == root || msg.root.as_deref() == Some(root)
    }
}

/// Whether the person may change the context: a channel they can access, and
/// for a thread, a root of that channel.
async fn valid_target(
    conn: &mut PgConnection,
    account: Account<'_>,
    context: Context<'_>,
) -> Result<bool> {
    let Account {
        community, actor, ..
    } = account;
    let Context { channel, root } = context;
    if !access(conn, community, actor, channel).await? {
        return Ok(false);
    }
    if !root.is_empty() {
        // Deleted roots still own living replies, and so do roots of a kind
        // that is never unread itself (a diff). Validate actual ancestry, not
        // absence of metadata: a missing index row is not a top-level proof.
        // A reply is never a root, whether or not its own root is known.
        let Some(msg) = message(conn, community, channel, root, None).await? else {
            return Ok(false);
        };
        if msg.unresolved || msg.root.as_ref().is_some_and(|r| r != &msg.id) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the intent unfollows a thread in a DM. An unfollow is stored as a
/// mute, and a DM always gets through: NIP-RS says an unfollow does not
/// suppress DMs. Checked after access, so it tells no one without access that
/// a channel is a DM.
async fn unfollows_a_dm(
    conn: &mut PgConnection,
    community: CommunityId,
    intent: &ReadIntent,
) -> Result<bool> {
    let ReadIntent::SetFollow {
        target,
        follow: Follow::Unfollowed,
        ..
    } = intent
    else {
        return Ok(false);
    };
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT channel_type::text = 'dm' FROM channels WHERE community_id=$1 AND id=$2",
    )
    .bind(community.as_uuid())
    .bind(target.channel_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(false))
}

/// Wrap an upsert of a person's frontier row, keyed by `$1`..`$4`, so the
/// statement returns whether the row's read state changed, not only its
/// counter stamp. `prev` is the row as the statement found it; a new row
/// counts as a change.
macro_rules! frontier_upsert {
    ($upsert:literal) => {
        // scope-lint: manual: `prev` filters community_id = $1 and each upsert writes it
        concat!(
            "WITH prev AS (
                SELECT through_timestamp, through_message_id, marked_unread, state
                FROM personal_read_frontiers
                WHERE community_id=$1 AND actor=$2 AND channel_id=$3 AND root_id=$4),
             written AS (",
            $upsert,
            " RETURNING through_timestamp, through_message_id, marked_unread, state)
             SELECT NOT EXISTS (SELECT 1 FROM prev) OR EXISTS (
                SELECT 1 FROM prev, written
                WHERE (prev.through_timestamp, prev.through_message_id,
                       prev.marked_unread, prev.state)
                   IS DISTINCT FROM (written.through_timestamp, written.through_message_id,
                       written.marked_unread, written.state))"
        )
    };
}

/// What an applied intent does to the context's row.
enum Change<'a> {
    /// Advance through a message and clear a manual unread.
    Through(&'a Message),
    Unread,
    State(&'static str),
    /// Stamp the row with the counter only, so `since` reports a change
    /// made beside it (a mention read on its own).
    Touch,
}

/// Write the person's row for a context, stamped with their counter. A read
/// position only advances: the anchor follows the greatest arrival, and an
/// equal arrival keeps the existing anchor. Whether the row's read state
/// changed: the counter is stamped either way, so `since` repeats the row.
///
/// A state set with no time of its own is the newest choice: a different state
/// is stamped at least a second past the one it replaces so a retry of a
/// fast-clock choice never undoes it, even at the 120 s lead limit, while a
/// repeated identical state keeps `GREATEST(now(), f.state_set_at)` so retries
/// cannot advance the stamp ahead of the clock.
///
/// A follow fills a missing engagement time with the epoch and keeps a real
/// one. A relay older than follows computes a thread's unread from
/// `engaged_at` alone, and a NULL there makes that unread NULL, which fails its
/// whole read; the epoch makes it false. This relay ignores `engaged_at` for a
/// followed thread, and the epoch is past every horizon, so nothing else reads
/// it differently from NULL.
async fn write(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    change: Change<'_>,
) -> Result<bool> {
    let (through, unread, state) = match change {
        Change::Through(msg) => (Some(msg), Some(false), None),
        Change::Unread => (None, Some(true), None),
        Change::State(state) => (None, None, Some(state)),
        Change::Touch => (None, None, None),
    };
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, state, state_set_at, seq, engaged_at)
         VALUES ($1,$2,$3,$4,$5,$6,COALESCE($7,false),COALESCE($8,'default'),
            CASE WHEN $8 IS NOT NULL THEN now() END,$9,
            CASE WHEN $8 = 'followed' THEN 'epoch'::timestamptz END)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE
                WHEN EXCLUDED.through_timestamp > COALESCE(f.through_timestamp,'-infinity')
                THEN EXCLUDED.through_message_id ELSE f.through_message_id END,
            through_timestamp=GREATEST(f.through_timestamp, EXCLUDED.through_timestamp),
            marked_unread=COALESCE($7, f.marked_unread),
            state=COALESCE($8, f.state),
            state_set_at=CASE
                WHEN $8 IS NULL THEN f.state_set_at
                WHEN f.state = $8 THEN GREATEST(now(), f.state_set_at)
                ELSE GREATEST(now(), f.state_set_at + interval '1 second') END,
            engaged_at=COALESCE(f.engaged_at, EXCLUDED.engaged_at),
            seq=EXCLUDED.seq"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(through.map(|msg| msg.received_at))
    .bind(through.map(|msg| msg.id.as_slice()))
    .bind(unread)
    .bind(state)
    .bind(account.seq)
    .fetch_one(tx.conn())
    .await
    .map_err(Into::into)
}

/// One-time carryover of a conversation or thread's state: sets `state` only
/// while `state_set_at IS NULL` (no explicit `set_state` or `set_follow` has
/// been recorded for this context). Leaves `state_set_at` NULL so a later
/// `set_state` still applies and takes ownership.
async fn carry_state(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    state: &'static str,
) -> Result<bool> {
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, state, seq)
         VALUES ($1,$2,$3,$4,$5,$6)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET state=EXCLUDED.state,
             seq=EXCLUDED.seq
         WHERE f.state_set_at IS NULL
           AND f.state IS DISTINCT FROM EXCLUDED.state"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(state)
    .bind(account.seq)
    .fetch_one(tx.conn())
    .await
    .map_err(Into::into)
}

/// A follow made at `at`: applies only over a choice made before it, so the
/// order writes arrive in does not matter. `state_set_at` keeps the newest
/// choice's time. Of two made at once, `unfollowed` beats `auto` which beats
/// `followed`, extending NIP-RS's merge rule to a total order shared with
/// desktop and mobile clients.
/// A stored time is compared as `/me/follows` reports it, rounded up to a
/// second, so the relay and its clients agree on which choice is newer.
/// `engaged_at` is filled as in [`write`].
async fn follow_at(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    follow: Follow,
    at: DateTime<Utc>,
) -> Result<bool> {
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, state, state_set_at, seq, engaged_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,
            CASE WHEN $5 = 'followed' THEN 'epoch'::timestamptz END)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET state=EXCLUDED.state,
             state_set_at=EXCLUDED.state_set_at,
             engaged_at=COALESCE(f.engaged_at, EXCLUDED.engaged_at),
             seq=EXCLUDED.seq
         WHERE f.state_set_at IS NULL
            OR date_trunc('second', f.state_set_at + interval '999999 microseconds')
                < EXCLUDED.state_set_at
            OR (date_trunc('second', f.state_set_at + interval '999999 microseconds')
                    = EXCLUDED.state_set_at
                AND ((EXCLUDED.state = 'muted' AND f.state <> 'muted')
                  OR (EXCLUDED.state = 'default' AND f.state = 'followed')))"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(follow.stored())
    .bind(at)
    .bind(account.seq)
    .fetch_one(tx.conn())
    .await
    .map_err(Into::into)
}

/// "Mark unread from here": the read position moves back to the instant
/// before the message's arrival, and the context is flagged unread. It only
/// moves back, so nothing before the message is read by it: a position
/// already earlier, or never set, stays as it is. Messages that share its
/// arrival stamp are unread with it, as they are read with it. Mentions read
/// on their own from that message on are unread again. A position it moves
/// back records the message and that position (`unread_from_message_id`,
/// `unread_from_at`): where every device draws the "New messages" line. They
/// are not cleared: a read shows the message only while the position is still
/// that one, with no anchor (`through_message_id`), so any later move, by any
/// relay build, hides it. Whether the row or any mention changed: the line
/// moves only with the position, which the row comparison sees.
async fn before(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<bool> {
    let position = msg.received_at - chrono::Duration::microseconds(1);
    // scope-lint: manual: frontier_upsert's `prev` and the upsert both bind community_id = $1
    let row_changed: bool = sqlx::query_scalar(frontier_upsert!(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, seq)
         VALUES ($1,$2,$3,$4,NULL,NULL,true,$6)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE WHEN f.through_timestamp > $5
                THEN NULL ELSE f.through_message_id END,
            unread_from_message_id=CASE WHEN f.through_timestamp > $5
                THEN $7 ELSE f.unread_from_message_id END,
            unread_from_at=CASE WHEN f.through_timestamp > $5
                THEN $5 ELSE f.unread_from_at END,
            through_timestamp=CASE WHEN f.through_timestamp > $5
                THEN $5 ELSE f.through_timestamp END,
            marked_unread=true, seq=EXCLUDED.seq"
    ))
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(position)
    .bind(account.seq)
    .bind(msg.id.as_slice())
    .fetch_one(tx.conn())
    .await?;
    // The mentions of the messages `anchor` accepts for this context: a
    // channel's top-level messages and broadcast replies, or a thread's root
    // and its replies.
    let mentions_changed = sqlx::query(
        "UPDATE event_mentions m SET read_at=NULL
         WHERE m.community_id=$1 AND m.pubkey_hex=$2 AND m.received_at >= $3
            AND m.channel_id=$4 AND m.read_at IS NOT NULL
            AND CASE WHEN $5 = ''::bytea
                THEN m.root_id IS NULL OR EXISTS (
                    SELECT 1 FROM thread_metadata tm
                    WHERE tm.community_id=m.community_id
                        AND tm.event_created_at=m.event_created_at
                        AND tm.event_id=m.event_id AND tm.channel_id=m.channel_id
                        AND tm.depth=1 AND tm.broadcast)
                ELSE m.root_id=$5 OR m.event_id=$5 END",
    )
    .bind(account.community.as_uuid())
    .bind(hex::encode(account.actor))
    .bind(msg.received_at)
    .bind(context.channel)
    .bind(context.root)
    .execute(tx.conn())
    .await?
    .rows_affected()
        > 0;
    // The same for group mentions read on their own: their marker goes, as
    // the `p` mention's `read_at` does.
    let group_mentions_changed = sqlx::query(
        "DELETE FROM group_mention_reads r
         WHERE r.community_id=$1 AND r.actor=$2 AND r.received_at >= $3
            AND r.channel_id=$4
            AND CASE WHEN $5 = ''::bytea
                THEN r.root_id IS NULL OR EXISTS (
                    SELECT 1 FROM thread_metadata tm
                    WHERE tm.community_id=r.community_id
                        AND tm.event_created_at=r.event_created_at
                        AND tm.event_id=r.event_id AND tm.channel_id=r.channel_id
                        AND tm.depth=1 AND tm.broadcast)
                ELSE r.root_id=$5 OR r.event_id=$5 END",
    )
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(msg.received_at)
    .bind(context.channel)
    .bind(context.root)
    .execute(tx.conn())
    .await?
    .rows_affected()
        > 0;
    Ok(row_changed || mentions_changed || group_mentions_changed)
}

/// Read one mention of the person on its own. Whether anything changed: the
/// mention was unread by the activity feed's test, so it arrived after both
/// the read position of its channel or thread and the account's start. One
/// the position already covers is stamped read all the same, a change no
/// read can see. So is one with no `received_at` (written before 0118 and
/// never backfilled): the feed does not list it.
///
/// A message that tags the person with `p` is read on its `event_mentions`
/// row. One that tags a group they are in (with the switch on) has no row, so
/// the read writes the person's own marker, `group_mention_reads`, under the
/// same test. A message that tags both is the `p` mention and nothing else.
async fn read_mention(
    tx: &mut CommunityTx,
    account: Account<'_>,
    channel: Uuid,
    msg: &Message,
) -> Result<bool> {
    let was_unread: Option<bool> = sqlx::query_scalar(
        "UPDATE event_mentions m SET read_at=now()
         WHERE m.community_id=$1 AND m.pubkey_hex=$2 AND m.event_id=$3 AND m.read_at IS NULL
         RETURNING m.received_at IS NOT NULL AND m.received_at > GREATEST(
             COALESCE((SELECT f.through_timestamp FROM personal_read_frontiers f
                 WHERE f.community_id=$1 AND f.actor=$4 AND f.channel_id=m.channel_id
                   AND f.root_id=COALESCE(m.root_id, ''::bytea)), '-infinity'),
             COALESCE((SELECT a.started_at FROM personal_read_accounts a
                 WHERE a.community_id=$1 AND a.actor=$4), 'infinity'))",
    )
    .bind(account.community.as_uuid())
    .bind(hex::encode(account.actor))
    .bind(msg.id.as_slice())
    .bind(account.actor)
    .fetch_optional(tx.conn())
    .await?;
    if was_unread.is_some() || !account.group_mentions {
        return Ok(was_unread == Some(true));
    }
    read_group_mention(tx, account, channel, msg).await
}

/// Write the person's read marker for a message that mentions them through a
/// group, if it does: an eligible, live message of someone else, in `channel`,
/// with a `g` tag naming a group they are a current member of and have been
/// since the relay received it (the Activity reads' start test). Whether
/// anything changed, as for [`read_mention`]. A message that has a `p`
/// mention row of theirs is that mention, and is left to it.
async fn read_group_mention(
    tx: &mut CommunityTx,
    account: Account<'_>,
    channel: Uuid,
    msg: &Message,
) -> Result<bool> {
    let has_row: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM event_mentions
         WHERE community_id=$1 AND pubkey_hex=$2 AND event_id=$3 AND received_at IS NOT NULL)",
    )
    .bind(account.community.as_uuid())
    .bind(hex::encode(account.actor))
    .bind(msg.id.as_slice())
    .fetch_one(tx.conn())
    .await?;
    if has_row {
        return Ok(false);
    }
    // The marker exists only for a mention that counts: the message must name
    // a group the person is in now AND have been received at or after the
    // start of that membership, by the one `start_test` the Activity reads
    // use. Without it, a member who joined after the message could be marked
    // as having read, and told they had unread, a mention that never counted.
    let [open, middle, close] = crate::store::activity::groups::start_test("e");
    let counts = format!("{open}(SELECT ids FROM mine){middle}(SELECT starts FROM mine){close}");
    // scope-lint: manual: mine (channel_members cm, channels c), events e, thread_metadata tm and the marker each bind community_id = $1; member_start_sql!() reads only cm
    let sql = format!(
        "WITH mine AS (
            SELECT array_agg(cm.channel_id::text) AS ids, array_agg({start}) AS starts
            FROM channel_members cm
            JOIN channels c ON c.community_id=$1 AND c.id=cm.channel_id
                AND c.channel_type = 'group' AND c.deleted_at IS NULL
            WHERE cm.community_id=$1 AND cm.pubkey=$4 AND cm.removed_at IS NULL
                AND cm.role::text <> 'writer')
         INSERT INTO group_mention_reads AS r
            (community_id, actor, event_id, event_created_at, channel_id, received_at, root_id, read_at)
         SELECT $1, $4, e.id, e.created_at, e.channel_id, e.received_at,
            CASE WHEN tm.depth >= 1 THEN tm.root_event_id END, now()
         FROM events e
         LEFT JOIN thread_metadata tm ON tm.community_id=e.community_id
            AND tm.event_created_at=e.created_at AND tm.event_id=e.id
         WHERE e.community_id=$1 AND e.id=$3 AND e.channel_id=$5 AND e.kind=ANY($6)
            AND e.deleted_at IS NULL AND e.pubkey <> $4
            AND {counts}
         ON CONFLICT (community_id, actor, event_id) DO NOTHING
         RETURNING r.received_at > GREATEST(
             COALESCE((SELECT f.through_timestamp FROM personal_read_frontiers f
                 WHERE f.community_id=$1 AND f.actor=$4 AND f.channel_id=r.channel_id
                   AND f.root_id=COALESCE(r.root_id, ''::bytea)), '-infinity'),
             COALESCE((SELECT a.started_at FROM personal_read_accounts a
                 WHERE a.community_id=$1 AND a.actor=$4), 'infinity'))",
        start = member_start_sql!("cm"),
    );
    let was_unread: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(account.community.as_uuid())
        .bind(hex::encode(account.actor))
        .bind(msg.id.as_slice())
        .bind(account.actor)
        .bind(channel)
        .bind(ELIGIBLE_KINDS.to_vec())
        .fetch_optional(tx.conn())
        .await?;
    Ok(was_unread == Some(true))
}

/// Whether the person's list shows this thread: they muted, flagged or
/// followed it, or were part of it within the horizon. The same test as the
/// list's and `since`'s removed threads.
async fn thread_listed(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM personal_read_frontiers f
            WHERE f.community_id=$1 AND f.actor=$2 AND f.channel_id=$3 AND f.root_id=$4
               AND (f.state<>'default' OR f.marked_unread
                    OR COALESCE(f.engaged_at >= now() - make_interval(secs => $5), false)))",
    )
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .bind(context.channel)
    .bind(context.root)
    .bind(crate::store::activity::HORIZON_SECONDS as f64)
    .fetch_one(tx.conn())
    .await?)
}

/// An eligible message of the context: a channel's timeline message, or a
/// thread's root or reply.
async fn anchor(
    conn: &mut PgConnection,
    community: CommunityId,
    context: Context<'_>,
    id: &[u8],
) -> Result<Option<Message>> {
    let msg = message(conn, community, context.channel, id, Some(&ELIGIBLE_KINDS)).await?;
    if msg.as_ref().is_some_and(|msg| msg.unresolved) {
        return Err(crate::DbError::InvalidData(
            "unresolved message ancestry".into(),
        ));
    }
    Ok(msg.filter(|msg| context.holds(msg)))
}

/// Close the carryover on the person's first mark or unread. A `set_state` or
/// `set_follow` of any kind leaves it open.
async fn close_carry(tx: &mut CommunityTx, account: Account<'_>) -> Result<()> {
    sqlx::query(
        "UPDATE personal_read_accounts SET carry_closed_at=now()
         WHERE community_id=$1 AND actor=$2 AND carry_closed_at IS NULL",
    )
    .bind(account.community.as_uuid())
    .bind(account.actor)
    .execute(tx.conn())
    .await?;
    Ok(())
}

async fn apply(
    tx: &mut CommunityTx,
    account: Account<'_>,
    intent: &ReadIntent,
    operands: &Operands,
) -> Result<IntentResult> {
    let result = apply_one(tx, account, intent, operands).await?;
    // A state change leaves it open: moving mutes over is the client's other
    // one-time startup step, a follow may come at any time, and a later carry
    // cannot undo a mute (a muted scope never shows unread).
    let closes_carry = account.carry_open
        && result.outcome == IntentOutcome::Applied
        && !matches!(
            intent,
            ReadIntent::CarryUnread { .. }
                | ReadIntent::CarryState { .. }
                | ReadIntent::SetState { .. }
                | ReadIntent::SetFollow { .. }
        );
    if closes_carry {
        close_carry(tx, account).await?;
    }
    Ok(result)
}

/// Reads one mention on its own. A thread the person's list does not show
/// stamps the conversation instead, which is always listed, so `since`
/// reports the change and never a thread it did not list as removed.
async fn mark_read(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    msg: &Message,
) -> Result<IntentResult> {
    if !read_mention(tx, account, context.channel, msg).await? {
        return Ok(IntentResult::applied(false));
    }
    let stamped = if context.root.is_empty() || thread_listed(tx, account, context).await? {
        context
    } else {
        Context {
            channel: context.channel,
            root: &[],
        }
    };
    write(tx, account, stamped, Change::Touch).await?;
    Ok(IntentResult::applied(true))
}

async fn apply_one(
    tx: &mut CommunityTx,
    account: Account<'_>,
    intent: &ReadIntent,
    operands: &Operands,
) -> Result<IntentResult> {
    let context = Context {
        channel: intent.target().channel_id,
        root: &operands.root,
    };
    if !valid_target(tx.conn(), account, context).await? {
        return Ok(IntentResult::BLOCKED);
    }
    if matches!(intent, ReadIntent::SetFollow { .. })
        && !member(tx.conn(), account.community, account.actor, context.channel).await?
    {
        return Ok(IntentResult::BLOCKED);
    }
    if unfollows_a_dm(tx.conn(), account.community, intent).await? {
        return Ok(IntentResult::INVALID);
    }
    let change = match &operands.op {
        Op::At(at) => return at_message(tx, account, context, at).await,
        Op::Unread => Change::Unread,
        Op::Carry if !account.carry_open => {
            // Still applied, so the client stops retrying it.
            metrics::counter!(CARRY_AFTER_CLOSE).increment(1);
            return Ok(IntentResult::applied(false));
        }
        Op::Carry => Change::Unread,
        Op::CarryState(state) => {
            let changed = carry_state(tx, account, context, state).await?;
            return Ok(IntentResult::applied(changed));
        }
        Op::State(state) => Change::State(state),
        Op::FollowAt(follow, at) => {
            let changed = follow_at(tx, account, context, *follow, *at).await?;
            return Ok(IntentResult::applied(changed));
        }
    };
    let changed = write(tx, account, context, change).await?;
    Ok(IntentResult::applied(changed))
}

/// Apply an intent that names a message: blocked unless the message is in
/// its context.
async fn at_message(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
    at: &At,
) -> Result<IntentResult> {
    let Some(msg) = anchor(tx.conn(), account.community, context, &at.id).await? else {
        return Ok(IntentResult::BLOCKED);
    };
    let changed = match at.what {
        AtMessage::Through => write(tx, account, context, Change::Through(&msg)).await?,
        AtMessage::UnreadFrom => before(tx, account, context, &msg).await?,
        AtMessage::Read => return mark_read(tx, account, context, &msg).await,
    };
    let conversation = changed && head_in_thread(tx, account, context).await?;
    Ok(IntentResult {
        conversation,
        ..IntentResult::applied(changed)
    })
}

/// Whether the context is a thread whose broadcast reply decides its
/// conversation's unread for the actor (the conversation's head, or its
/// `other` when the head is the actor's own). Moving that thread's position
/// then changes the conversation's unread too.
async fn head_in_thread(
    tx: &mut CommunityTx,
    account: Account<'_>,
    context: Context<'_>,
) -> Result<bool> {
    if context.root.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_heads h
            JOIN thread_metadata tm ON tm.community_id = h.community_id
                AND tm.event_created_at = CASE WHEN h.head_pubkey = $4
                    THEN h.other_created_at ELSE h.head_created_at END
                AND tm.event_id = CASE WHEN h.head_pubkey = $4
                    THEN h.other_id ELSE h.head_id END
            WHERE h.community_id = $1 AND h.channel_id = $2
                AND tm.channel_id = $2 AND tm.root_event_id = $3
                AND tm.depth = 1 AND tm.broadcast)",
    )
    .bind(account.community.as_uuid())
    .bind(context.channel)
    .bind(context.root)
    .bind(account.actor)
    .fetch_one(tx.conn())
    .await?)
}

impl Db {
    /// Apply one independent intent. A malformed id is `invalid` before the
    /// transaction starts. Blocked/invalid intents roll back *all* private
    /// account changes, the counter included. Retrying after an
    /// ambiguous commit is safe because only fixed operands are used.
    ///
    /// Scope: [`Scope::User`] naming the actor. The intent's channel is part of
    /// the intent, so the caller does not repeat it. A cross-scope read: it
    /// also reads that channel's member, event and thread rows
    /// ([`Scope::Channel`]).
    pub async fn apply_personal_read_intent(
        &self,
        scope: Scope,
        intent: &ReadIntent,
    ) -> Result<IntentResult> {
        self.apply_personal_read_intent_with_groups(scope, intent, false)
            .await
    }

    /// [`Db::apply_personal_read_intent`]; with `group_mentions`, the relay's
    /// `mentionable_groups` switch, reading a message that tags one of the
    /// person's groups writes the person's read marker for it. Off, such a
    /// message has nothing of its own to read. "Mark unread from here" takes
    /// markers back whatever the switch says, as it does a `p` mention's.
    pub async fn apply_personal_read_intent_with_groups(
        &self,
        scope: Scope,
        intent: &ReadIntent,
        group_mentions: bool,
    ) -> Result<IntentResult> {
        let (community, actor) = scope.user_key()?;
        let Some(operands) = operands(intent) else {
            return Ok(IntentResult::INVALID);
        };
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        deadlines(tx.conn()).await?;
        let actor = actor.to_bytes();
        let (seq, carry_open) = lock_account(&mut tx, community, &actor).await?;
        let account = Account {
            community,
            actor: &actor,
            seq,
            carry_open,
            group_mentions,
        };
        let result = apply(&mut tx, account, intent, &operands).await?;
        match result.outcome {
            IntentOutcome::Applied => tx.commit().await?,
            IntentOutcome::Blocked | IntentOutcome::Invalid => tx.rollback().await?,
        }
        Ok(result)
    }
}

#[cfg(test)]
mod lock_probe_postgres_tests {
    //! An intent's open transaction locks no shared conversation row:
    //! ingest and the legacy writers never wait on a person's read intent.
    use super::*;
    use crate::channel::{ChannelType, ChannelVisibility};
    use nostr::{EventBuilder, Keys, Kind};
    use sqlx::PgPool;

    /// A private channel with a TTL, both people in it, and one message.
    struct Probe {
        pool: PgPool,
        db: Db,
        community: CommunityId,
        channel: Uuid,
        me: Keys,
        message: nostr::Event,
    }

    async fn probe() -> Probe {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect");
        let db = Db::from_pool(pool.clone());
        let community = db
            .ensure_configured_community(
                crate::Scope::Fleet,
                &format!("lockprobe-{}.local", Uuid::new_v4()),
            )
            .await
            .expect("community")
            .id;
        let me = Keys::generate();
        let other = Keys::generate();
        let channel = db
            .create_channel(
                crate::Scope::Home(community),
                &format!("lockprobe-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Private,
                None,
                &other.public_key().to_bytes(),
                None,
            )
            .await
            .expect("channel")
            .id;
        for member in [&me, &other] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey) \
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .bind(member.public_key().to_bytes().as_slice())
            .execute(&pool)
            .await
            .expect("join");
        }
        sqlx::query("UPDATE channels SET ttl_seconds=86400 WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(channel)
            .execute(&pool)
            .await
            .expect("ttl");
        let message = EventBuilder::new(Kind::Custom(9), "anchor")
            .sign_with_keys(&other)
            .expect("sign");
        db.insert_event(crate::Scope::Channel(community, channel), &message)
            .await
            .expect("store anchor");

        Probe {
            pool,
            db,
            community,
            channel,
            me,
            message,
        }
    }

    /// Ingest stores a message within 2 s, and the legacy writers take the
    /// channel, event and membership rows within 100 ms each.
    async fn assert_shared_rows_free(probe: &Probe) {
        // Ingest in the channel, TTL refresh included, while the intent is open.
        let incoming = EventBuilder::new(Kind::Custom(9), "concurrent ingest")
            .sign_with_keys(&Keys::generate())
            .expect("sign");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            probe.db.insert_event(
                crate::Scope::Channel(probe.community, probe.channel),
                &incoming,
            ),
        )
        .await
        .expect("ingest waited on the open intent")
        .expect("ingest");
        let mut legacy = probe.pool.begin().await.expect("begin legacy");
        sqlx::query("SET LOCAL lock_timeout='100ms'")
            .execute(&mut *legacy)
            .await
            .expect("lock timeout");
        sqlx::query(
            "UPDATE channels SET ttl_deadline=clock_timestamp()+interval '1 day' \
             WHERE community_id=$1 AND id=$2",
        )
        .bind(probe.community.as_uuid())
        .bind(probe.channel)
        .execute(&mut *legacy)
        .await
        .expect("channel row free");
        sqlx::query(
            "UPDATE events SET deleted_at=clock_timestamp() WHERE community_id=$1 AND id=$2",
        )
        .bind(probe.community.as_uuid())
        .bind(probe.message.id.as_bytes().as_slice())
        .execute(&mut *legacy)
        .await
        .expect("event row free");
        sqlx::query(
            "UPDATE channel_members SET removed_at=clock_timestamp() \
             WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
        )
        .bind(probe.community.as_uuid())
        .bind(probe.channel)
        .bind(probe.me.public_key().to_bytes().as_slice())
        .execute(&mut *legacy)
        .await
        .expect("membership row free");
        legacy.rollback().await.expect("rollback legacy");
    }

    async fn held_intent(make: impl Fn(Uuid, &nostr::Event) -> ReadIntent) {
        let probe = probe().await;
        let community = probe.community;
        let mut held = crate::begin_community_write_transaction(
            &probe.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin");
        deadlines(held.conn()).await.expect("deadlines");
        let actor = probe.me.public_key().to_bytes();
        let (seq, carry_open) = lock_account(&mut held, community, &actor)
            .await
            .expect("lock account");
        let account = Account {
            community,
            actor: &actor,
            seq,
            carry_open,
            group_mentions: false,
        };
        let intent = make(probe.channel, &probe.message);
        let ops = operands(&intent).expect("operands");
        assert_eq!(
            apply(&mut held, account, &intent, &ops)
                .await
                .expect("apply")
                .outcome,
            IntentOutcome::Applied
        );
        assert_shared_rows_free(&probe).await;
        held.rollback().await.expect("rollback held");
    }

    fn target(channel: Uuid) -> ReadTarget {
        ReadTarget {
            channel_id: channel,
            root_id: None,
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn probe_held_mark_through_locks_no_shared_row() {
        held_intent(|c, m| ReadIntent::MarkThrough {
            target: target(c),
            message_id: m.id.to_hex(),
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn probe_held_mark_unread_from_here_locks_no_shared_row() {
        held_intent(|c, m| ReadIntent::MarkUnread {
            target: target(c),
            message_id: Some(m.id.to_hex()),
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn probe_held_mark_read_locks_no_shared_row() {
        held_intent(|c, m| ReadIntent::MarkRead {
            target: target(c),
            message_id: m.id.to_hex(),
        })
        .await;
    }
}
