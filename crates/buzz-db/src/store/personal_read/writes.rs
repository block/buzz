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
    /// The message a `mark_through`, `mark_read` or message `mark_unread`
    /// names.
    anchor: Option<[u8; 32]>,
}

fn operands(intent: &ReadIntent) -> Option<Operands> {
    let root = match &intent.target().root_id {
        Some(root) => parse_event_id(root)?.to_vec(),
        None => Vec::new(),
    };
    let anchor = match intent {
        ReadIntent::MarkThrough { message_id, .. }
        | ReadIntent::MarkRead { message_id, .. }
        | ReadIntent::MarkUnread {
            message_id: Some(message_id),
            ..
        } => Some(parse_event_id(message_id)?),
        ReadIntent::MarkUnread {
            message_id: None, ..
        }
        | ReadIntent::CarryUnread { .. }
        | ReadIntent::SetState { .. } => None,
    };
    Some(Operands { root, anchor })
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
/// unread here, and a `set_state` of any kind leaves it open. Holding the row
/// serializes the person's own writes, never shared conversation rows, so
/// counter order is commit order.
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
        Some(_) => Ok(sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT pubkey FROM channel_members WHERE community_id=$1 AND channel_id=$2
             AND pubkey=$3 AND removed_at IS NULL",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(actor)
        .fetch_optional(&mut *conn)
        .await?
        .is_some()),
    }
}

struct Message {
    id: Vec<u8>,
    received_at: DateTime<Utc>,
    root: Option<Vec<u8>>,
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
        if markers.resolve().is_some() && root.is_none() {
            return Err(crate::DbError::InvalidData(
                "unresolved message ancestry".into(),
            ));
        }
        Ok(Message {
            id,
            received_at,
            root,
            broadcast: row.try_get("broadcast")?,
        })
    })
    .transpose()
}

async fn valid_target(
    conn: &mut PgConnection,
    community: CommunityId,
    actor: &[u8],
    channel: Uuid,
    root: &[u8],
) -> Result<bool> {
    if !access(conn, community, actor, channel).await? {
        return Ok(false);
    }
    if !root.is_empty() {
        // Deleted roots still own living replies, and so do roots of a kind
        // that is never unread itself (a diff). Validate actual ancestry, not
        // absence of metadata: a missing index row is not a top-level proof.
        let Some(msg) = message(conn, community, channel, root, None).await? else {
            return Ok(false);
        };
        if msg.root.as_ref().is_some_and(|r| r != &msg.id) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What an applied intent does to the context's row.
enum Change<'a> {
    /// Advance through a message and clear a manual unread.
    Through(&'a Message),
    Unread,
    State(ReadState),
    /// Stamp the row with the counter only, so `since` reports a change
    /// made beside it (a mention read on its own).
    Touch,
}

/// Write the person's row for a context, stamped with their counter. A read
/// position only advances: the anchor follows the greatest arrival, and an
/// equal arrival keeps the existing anchor.
async fn write(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    target: &ReadTarget,
    root: &[u8],
    seq: i64,
    change: Change<'_>,
) -> Result<()> {
    let (through, unread, state) = match change {
        Change::Through(msg) => (Some(msg), Some(false), None),
        Change::Unread => (None, Some(true), None),
        Change::State(state) => (None, None, Some(state.as_str())),
        Change::Touch => (None, None, None),
    };
    sqlx::query(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, state, seq)
         VALUES ($1,$2,$3,$4,$5,$6,COALESCE($7,false),COALESCE($8,'default'),$9)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE
                WHEN EXCLUDED.through_timestamp > COALESCE(f.through_timestamp,'-infinity')
                THEN EXCLUDED.through_message_id ELSE f.through_message_id END,
            through_timestamp=GREATEST(f.through_timestamp, EXCLUDED.through_timestamp),
            marked_unread=COALESCE($7, f.marked_unread),
            state=COALESCE($8, f.state),
            seq=EXCLUDED.seq",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .bind(target.channel_id)
    .bind(root)
    .bind(through.map(|msg| msg.received_at))
    .bind(through.map(|msg| msg.id.as_slice()))
    .bind(unread)
    .bind(state)
    .bind(seq)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// "Mark unread from here": the read position moves back to the instant
/// before the message's arrival, and the context is flagged unread. It only
/// moves back, so nothing before the message is read by it: a position
/// already earlier, or never set, stays as it is. Messages that share its
/// arrival stamp are unread with it, as they are read with it. Mentions read
/// on their own from that message on are unread again.
async fn before(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    target: &ReadTarget,
    root: &[u8],
    seq: i64,
    msg: &Message,
) -> Result<()> {
    let position = msg.received_at - chrono::Duration::microseconds(1);
    sqlx::query(
        "INSERT INTO personal_read_frontiers AS f
         (community_id, actor, channel_id, root_id, through_timestamp, through_message_id,
            marked_unread, seq)
         VALUES ($1,$2,$3,$4,NULL,NULL,true,$6)
         ON CONFLICT (community_id, actor, channel_id, root_id) DO UPDATE
         SET through_message_id=CASE WHEN f.through_timestamp > $5
                THEN NULL ELSE f.through_message_id END,
            through_timestamp=CASE WHEN f.through_timestamp > $5
                THEN $5 ELSE f.through_timestamp END,
            marked_unread=true, seq=EXCLUDED.seq",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .bind(target.channel_id)
    .bind(root)
    .bind(position)
    .bind(seq)
    .execute(tx.conn())
    .await?;
    // The mentions of the messages `anchor` accepts for this context: a
    // channel's top-level messages and broadcast replies, or a thread's root
    // and its replies.
    sqlx::query(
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
    .bind(community.as_uuid())
    .bind(hex::encode(actor))
    .bind(msg.received_at)
    .bind(target.channel_id)
    .bind(root)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Read one mention of the person on its own. Whether anything changed.
async fn read_mention(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    msg: &Message,
) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE event_mentions SET read_at=now()
         WHERE community_id=$1 AND pubkey_hex=$2 AND event_id=$3 AND read_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(hex::encode(actor))
    .bind(msg.id.as_slice())
    .execute(tx.conn())
    .await?
    .rows_affected()
        > 0)
}

/// Whether the person's list shows this thread: they muted, flagged or
/// followed it, or were part of it within the horizon. The same test as the
/// list's and `since`'s removed threads.
async fn thread_listed(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    target: &ReadTarget,
    root: &[u8],
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM personal_read_frontiers f
            WHERE f.community_id=$1 AND f.actor=$2 AND f.channel_id=$3 AND f.root_id=$4
               AND (f.state<>'default' OR f.marked_unread
                    OR COALESCE(f.engaged_at >= now() - make_interval(secs => $5), false)))",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .bind(target.channel_id)
    .bind(root)
    .bind(crate::store::activity::HORIZON_SECONDS as f64)
    .fetch_one(tx.conn())
    .await?)
}

/// An eligible message of the target's context: a channel's timeline
/// message, or a thread's root or reply.
async fn anchor(
    conn: &mut PgConnection,
    community: CommunityId,
    target: &ReadTarget,
    root: &[u8],
    id: &[u8],
) -> Result<Option<Message>> {
    let Some(msg) = message(
        conn,
        community,
        target.channel_id,
        id,
        Some(&ELIGIBLE_KINDS),
    )
    .await?
    else {
        return Ok(None);
    };
    let is_reply = msg.root.as_ref().is_some_and(|r| r != &msg.id);
    if (root.is_empty() && is_reply && !msg.broadcast)
        || (!root.is_empty() && msg.id != root && msg.root.as_deref() != Some(root))
    {
        return Ok(None);
    }
    Ok(Some(msg))
}

/// Close the carryover on the person's first mark or unread. A `set_state` of
/// any kind leaves it open.
async fn close_carry(tx: &mut CommunityTx, community: CommunityId, actor: &[u8]) -> Result<()> {
    sqlx::query(
        "UPDATE personal_read_accounts SET carry_closed_at=now()
         WHERE community_id=$1 AND actor=$2 AND carry_closed_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(actor)
    .execute(tx.conn())
    .await?;
    Ok(())
}

async fn apply(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    seq: i64,
    intent: &ReadIntent,
    operands: &Operands,
    carry_open: bool,
) -> Result<IntentOutcome> {
    let outcome = apply_one(tx, community, actor, seq, intent, operands, carry_open).await?;
    // A state change leaves it open: moving mutes over is the client's other
    // one-time startup step, and a later carry cannot undo a mute (a muted
    // scope never shows unread).
    if carry_open
        && outcome == IntentOutcome::Applied
        && !matches!(
            intent,
            ReadIntent::CarryUnread { .. } | ReadIntent::SetState { .. }
        )
    {
        close_carry(tx, community, actor).await?;
    }
    Ok(outcome)
}

async fn apply_one(
    tx: &mut CommunityTx,
    community: CommunityId,
    actor: &[u8],
    seq: i64,
    intent: &ReadIntent,
    operands: &Operands,
    carry_open: bool,
) -> Result<IntentOutcome> {
    let target = intent.target();
    let root = &operands.root;
    if !valid_target(tx.conn(), community, actor, target.channel_id, root).await? {
        return Ok(IntentOutcome::Blocked);
    }
    let msg = match &operands.anchor {
        Some(id) => match anchor(tx.conn(), community, target, root, id).await? {
            Some(msg) => Some(msg),
            None => return Ok(IntentOutcome::Blocked),
        },
        None => None,
    };
    let change = match (intent, msg.as_ref()) {
        (ReadIntent::MarkThrough { .. }, Some(msg)) => Change::Through(msg),
        (ReadIntent::MarkUnread { .. }, Some(msg)) => {
            before(tx, community, actor, target, root, seq, msg).await?;
            return Ok(IntentOutcome::Applied);
        }
        (ReadIntent::MarkUnread { .. }, None) => Change::Unread,
        (ReadIntent::CarryUnread { .. }, None) => {
            if !carry_open {
                // Still applied, so the client stops retrying it.
                metrics::counter!(CARRY_AFTER_CLOSE).increment(1);
                return Ok(IntentOutcome::Applied);
            }
            Change::Unread
        }
        (ReadIntent::MarkRead { .. }, Some(msg)) => {
            if !read_mention(tx, community, actor, msg).await? {
                return Ok(IntentOutcome::Applied);
            }
            if !root.is_empty() && !thread_listed(tx, community, actor, target, root).await? {
                // A thread the person's list does not show: stamp the
                // conversation instead, which is always listed, so `since`
                // reports the change and never a thread it did not list as
                // removed.
                let channel = ReadTarget {
                    channel_id: target.channel_id,
                    root_id: None,
                };
                write(tx, community, actor, &channel, &[], seq, Change::Touch).await?;
                return Ok(IntentOutcome::Applied);
            }
            Change::Touch
        }
        (ReadIntent::SetState { state, .. }, _) => Change::State(*state),
        _ => return Ok(IntentOutcome::Invalid),
    };
    write(tx, community, actor, target, root, seq, change).await?;
    Ok(IntentOutcome::Applied)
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
    ) -> Result<IntentOutcome> {
        let (community, actor) = scope.user_key()?;
        let Some(operands) = operands(intent) else {
            return Ok(IntentOutcome::Invalid);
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
        let outcome = apply(
            &mut tx, community, &actor, seq, intent, &operands, carry_open,
        )
        .await?;
        match outcome {
            IntentOutcome::Applied => tx.commit().await?,
            IntentOutcome::Blocked | IntentOutcome::Invalid => tx.rollback().await?,
        }
        Ok(outcome)
    }
}
