//! The requests a channel with a membership authority (NIP-MA) holds for its
//! authority to decide: one row per kind:9000, 9001, 9021 or 9022 stored as a
//! request, from the moment it is stored until its kind:9023 decision.
//!
//! The row is what makes a request pending. A requester may withdraw its own
//! pending request with a kind:5 ([`remove_request`]); the decision refuses
//! a request whose row is gone. A request that has been decided is kept, with
//! its decision, for the life of the channel: no member's or admin's deletion
//! removes it. Only the operator's moderation or the requester's account
//! deletion does.

use std::collections::BTreeSet;

use buzz_core::membership_authority::decision::{
    check_decision, request_targets, same_request, Decision, ListKeys, RequestFacts,
};
use buzz_core::{CommunityId, StoredEvent};
use buzz_datastore_tracing::datastore_span;
use sqlx::Row;
use uuid::Uuid;

use crate::channel::ChannelRecord;
use crate::channel_members::{
    acquire_channel_membership_lock, lock_channel_for_member_put,
    lock_channel_ttl_shared_in_transaction, select_active_members, MemberRecord,
};
use crate::error::{DbError, Result};
use crate::store::membership_authority_lists::prune_lists;
use crate::{CommunityTx, Db, Scope};

/// What a request is judged against, read under the channel's locks: the
/// channel row and its active members, writers included. The roster is the
/// authority's current list, because only a list changes it.
#[derive(Debug, Clone)]
pub struct LockedChannel {
    /// The channel row.
    pub channel: ChannelRecord,
    /// Everyone with an active membership row.
    pub roster: Vec<MemberRecord>,
}

/// What the relay's checks decided for a request that passed them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestVerdict {
    /// Store it as pending.
    Store,
    /// It would change nothing (the person is already on the list, or
    /// already off it): the sender gets its `OK` and nothing is stored.
    NoOp,
}

/// How a request ended.
#[derive(Debug)]
pub enum RequestWrite {
    /// Stored as pending, with its event.
    Stored(Box<StoredEvent>),
    /// The event was already stored. Nothing changed.
    Duplicate(Box<StoredEvent>),
    /// The request is still pending: the event was stored before (a resend
    /// after a lost receipt), or the key has an equal request outstanding (the
    /// same join signed again). Nothing changed, and the answer is `pending:`.
    /// The event is the stored request that is pending.
    Pending(Box<StoredEvent>),
    /// It would change nothing. Nothing was stored.
    NoOp,
    /// A check refused it, with the client-visible reason. Nothing was stored.
    Refused(String),
    /// The key already has the most pending requests the channel allows.
    Capped,
    /// The channel is gone or has no membership authority. Nothing was stored.
    NotAuthorityChannel,
    /// The channel is archived: it takes no new requests. Nothing was stored.
    Archived,
}

/// The kind of the authority's member list, as the events table stores it.
const MEMBER_LIST_KIND: i32 = buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as i32;

/// How a decision ended.
#[derive(Debug)]
pub enum DecisionWrite {
    /// The decision settled its request. Committed.
    Decided(Box<StoredEvent>),
    /// The decision was already stored. Nothing changed.
    Duplicate(Box<StoredEvent>),
    /// The rules refused it, with the client-visible reason. Nothing was
    /// written.
    Refused(String),
    /// The channel is gone, has no membership authority, or its authority is
    /// not the decision's signer. Nothing was written.
    NotAuthorityChannel,
}

/// What the relay holds about a stored request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipRequest {
    /// The request's author, as recorded when it was stored.
    pub pubkey: Vec<u8>,
    /// Whether the authority has decided it.
    pub decided: bool,
}

/// Why a decided request is never deleted by a member or an admin.
const DECIDED: &str = "a decided membership request can't be deleted";

/// Why a pending request can't be withdrawn in an archived channel.
const ARCHIVED: &str = "channel is archived";

/// Who removes a request's event, which decides what happens to its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Removal {
    /// A kind:5, a kind:9005 or any other deletion the relay allowed: a
    /// pending request is withdrawn, and a decided one is never removed.
    Member,
    /// The operator's content moderation, which happens outside the protocol
    /// (NIP-MA): a request goes, pending or decided. A decision stays.
    Operator,
}

/// Remove the request `request_id` of `channel_id`, if it has a row, in the
/// transaction that soft-deletes its event.
///
/// A pending request loses its row and the lists only it could still have
/// cited are pruned: it is gone with no decision. A decided request loses its
/// row too when `removal` is [`Removal::Operator`]; its decision is kept and
/// reads its `request` as deleted.
///
/// The channel's locks come before anything else this function does to the
/// request, the order a decision uses, so a withdrawal and a decision of one
/// request are applied one after the other: either the decision commits first
/// and the withdrawal finds the request decided, or the withdrawal commits
/// first and the decision finds it gone. The row lock on the channel also
/// orders a withdrawal against an archive. A request with no row (any event in
/// an ordinary channel, one already withdrawn) takes no lock and changes
/// nothing.
///
/// For [`Removal::Member`] fails with [`DbError::InvalidData`] on a decided
/// request or in an archived channel, both of which the relay refuses before
/// it gets here; the checks under the locks close the races with a decision
/// or an archive that lands in between.
pub(crate) async fn remove_request(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    request_id: &[u8],
    removal: Removal,
) -> Result<()> {
    let community_id = tx.community();
    let has_row: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND request_id = $3)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id)
    .fetch_one(tx.conn())
    .await?;
    if !has_row {
        return Ok(());
    }
    match lock_channel_for_member_put(tx, channel_id).await {
        Ok(()) => {}
        // A deleted channel's requests go with it.
        Err(DbError::ChannelNotFound(_)) => return Ok(()),
        Err(error) => return Err(error),
    }
    if removal == Removal::Member {
        // Read under the row lock above, so an archive either committed
        // before this read or waits for this transaction.
        let archived: Option<bool> = sqlx::query_scalar(
            "SELECT archived_at IS NOT NULL FROM channels \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .fetch_optional(tx.conn())
        .await?;
        if archived == Some(true) {
            return Err(DbError::InvalidData(ARCHIVED.into()));
        }
    }
    let decided: Option<bool> = sqlx::query_scalar(
        "SELECT decision_id IS NOT NULL FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND request_id = $3 FOR UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id)
    .fetch_optional(tx.conn())
    .await?;
    match (decided, removal) {
        (None, _) => return Ok(()),
        (Some(true), Removal::Member) => return Err(DbError::InvalidData(DECIDED.into())),
        _ => {}
    }
    sqlx::query(
        "DELETE FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND request_id = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id)
    .execute(tx.conn())
    .await?;
    prune_lists(tx, channel_id).await?;
    Ok(())
}

/// The key set and place of the list `list_id` (or of the current list when
/// `None`) among the channel's kept lists.
async fn kept_list(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    list_id: Option<&[u8]>,
) -> Result<Option<ListKeys>> {
    let community_id = tx.community();
    let row: Option<(i64, Vec<Vec<u8>>)> = sqlx::query_as(
        "SELECT seq, members FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 \
           AND ($3::bytea IS NULL OR list_id = $3) \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(list_id)
    .fetch_optional(tx.conn())
    .await?;
    row.map(|(seq, members)| {
        let members: BTreeSet<[u8; 32]> = members
            .into_iter()
            .map(|key| {
                <[u8; 32]>::try_from(key)
                    .map_err(|_| DbError::InvalidData("kept list key is not 32 bytes".into()))
            })
            .collect::<Result<_>>()?;
        Ok(ListKeys { seq, members })
    })
    .transpose()
}

/// Settle a pending request with the authority's kind:9023 `event`, in one
/// transaction: store the decision, check it against the request and the lists
/// the channel kept, mark the request decided, and prune the lists nothing
/// can cite any more.
///
/// The locks are the ones [`crate::Db::apply_authority_list`] takes, in the
/// same order: the replacement lock of the authority's kind:39002, the
/// membership lock, the shared TTL lock, then the channel row. So a decision
/// and a list the authority publishes are applied one after the other, and
/// the check sees the current list a decision lands on; a list accepted in
/// between can't slip past it. A withdrawal of the request takes the
/// membership lock first and then the row, so it is ordered too.
async fn decide_request(
    pool: &sqlx::PgPool,
    push_enqueue: Option<crate::runtime::push_enqueue::PushEnqueue>,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
    decision: &Decision,
) -> Result<DecisionWrite> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(push_enqueue);

    let signer = event.pubkey.to_bytes();
    crate::replaceable::take_replacement_lock(&mut tx, MEMBER_LIST_KIND, &signer, Some(channel_id))
        .await?;
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    lock_channel_ttl_shared_in_transaction(&mut tx, channel_id).await?;
    // An archived channel still takes the authority's decisions (NIP-MA), so
    // the archive is not read here: only the authority matters.
    let channel: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT membership_authority FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    match channel {
        Some(Some(authority)) if authority.as_slice() == signer => {}
        _ => {
            tx.rollback().await?;
            return Ok(DecisionWrite::NotAuthorityChannel);
        }
    }

    let (stored, inserted) =
        crate::event::insert_event_with_thread_metadata_tx(&mut tx, event, Some(channel_id), None)
            .await?;
    if !inserted {
        tx.rollback().await?;
        return Ok(DecisionWrite::Duplicate(Box::new(stored)));
    }
    // The people it names read it through these (NIP-MA, "Decision").
    crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;

    let refuse = |reason: &str| DecisionWrite::Refused(reason.to_owned());
    let request_id = decision.request.as_bytes();
    let pending = sqlx::query(
        "SELECT e.*, r.after_seq AS after_seq, r.decision_id IS NOT NULL AS decided \
         FROM membership_authority_requests r \
         JOIN events e ON e.community_id = r.community_id AND e.id = r.request_id \
              AND e.deleted_at IS NULL \
         WHERE r.community_id = $1 AND r.channel_id = $2 AND r.request_id = $3 \
         FOR UPDATE OF r",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id.as_slice())
    .fetch_optional(tx.conn())
    .await?;
    let Some(pending) = pending else {
        tx.rollback().await?;
        return Ok(refuse(
            "the decision's request is not a pending request in this channel",
        ));
    };
    let (after_seq, decided): (i64, bool) =
        (pending.try_get("after_seq")?, pending.try_get("decided")?);
    if decided {
        tx.rollback().await?;
        return Ok(refuse(
            "the decision's request is not a pending request in this channel",
        ));
    }
    let request = crate::event::row_to_stored_event(pending)?
        .ok_or_else(|| DbError::InvalidData("stored request can't be read".into()))?
        .event;
    let targets = request_targets(&request)
        .map_err(|error| DbError::InvalidData(format!("stored request has no targets: {error}")))?;

    let cited = match &decision.list {
        Some(list) => kept_list(&mut tx, channel_id, Some(list.as_bytes().as_slice())).await?,
        None => None,
    };
    let current = kept_list(&mut tx, channel_id, None).await?;
    let facts = RequestFacts {
        kind: u32::from(request.kind.as_u16()),
        targets: &targets,
        after_seq,
    };
    if let Err(rejection) = check_decision(decision, &facts, cited.as_ref(), current.as_ref()) {
        tx.rollback().await?;
        return Ok(DecisionWrite::Refused(rejection.to_string()));
    }

    sqlx::query(
        "UPDATE membership_authority_requests SET decision_id = $4 \
         WHERE community_id = $1 AND channel_id = $2 AND request_id = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id.as_slice())
    .bind(event.id.as_bytes().as_slice())
    .execute(tx.conn())
    .await?;
    prune_lists(&mut tx, channel_id).await?;
    tx.commit().await?;
    Ok(DecisionWrite::Decided(Box::new(stored)))
}

/// The channels, outside a reader's usual scope, in which it may read some
/// of the requests and decisions of a channel with a membership authority
/// (NIP-MA). Resolved once per request by [`Db::request_read_channels`] and
/// carried on the query, which reads the rows below only from these channels:
///
/// - the requests of `authority_of`, while they are pending: the reader is
///   the channel's authority;
/// - the requests `involved_in` that the reader wrote, the decisions that
///   settled them, and the decisions that name the reader.
///
/// A reader that is a member (or reads an open channel) reads the channel's
/// requests and decisions through the ordinary scope as any other event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestReads {
    /// Live channels whose membership authority is the reader.
    pub authority_of: Vec<Uuid>,
    /// Live channels, with an authority or handed back to `none`, where the
    /// reader has a request or a decision names it. A decision is the reader's
    /// to read whether or not its request still exists.
    pub involved_in: Vec<Uuid>,
}

impl RequestReads {
    /// Whether the reader may read nothing outside its scope.
    pub fn is_empty(&self) -> bool {
        self.authority_of.is_empty() && self.involved_in.is_empty()
    }

    /// The channels of `allowed` only: what a channel-scoped token may read
    /// through this grant, which is an extra on top of its channel access.
    /// `None` is an unscoped credential and keeps every channel.
    #[must_use]
    pub fn within_token_scope(mut self, allowed: Option<&[Uuid]>) -> Self {
        if let Some(allowed) = allowed {
            self.authority_of
                .retain(|channel| allowed.contains(channel));
            self.involved_in.retain(|channel| allowed.contains(channel));
        }
        self
    }
}

/// `$1` is the community, `$2` the reader's key, `$3` its hex. The first
/// column is the channel, the second whether the reader is its authority.
/// A channel the relay has taken back from its authority keeps its decided
/// requests and their decisions, and a decision outlives its request: the
/// operator's moderation and the requester's account deletion take a request
/// out and leave the decision, which its `p` tags still make the reader's to
/// read. So a channel counts for the second half through the reader's own
/// ties alone, a request of its own or a decision that names it, and not
/// through what else the channel holds (a request row or an authority). Every
/// half seeks: the channels with an authority through their partial index, the
/// reader's own requests through the index on the requests' own
/// `(community, pubkey)` (a withdrawn request's row is deleted, so it no longer
/// ties the reader to the channel), the decisions naming it through the
/// mention index on `(community, key, kind)`, and the channels they lead to by
/// primary key: the work is the reader's requests and decisions, not the
/// community's channels. No half names `events`: this read runs on the writer
/// for every request-kind filter, and a statement that names a table waits
/// behind any lock on it when it is planned.
pub(crate) const REQUEST_READ_CHANNELS_SQL: &str = "SELECT c.id, TRUE FROM channels c \
     WHERE c.community_id = $1 AND c.membership_authority = $2 AND c.deleted_at IS NULL \
     UNION ALL \
     SELECT c.id, FALSE FROM channels c \
     WHERE c.community_id = $1 AND c.deleted_at IS NULL \
       AND c.id IN (SELECT r.channel_id FROM membership_authority_requests r \
                    WHERE r.community_id = $1 AND r.pubkey = $2 \
                    UNION \
                    SELECT m.channel_id FROM event_mentions m \
                    WHERE m.community_id = $1 AND m.pubkey_hex = $3 AND m.event_kind = 9023)";

/// The id of a request `event`'s key already has pending in the channel, of the
/// same kind, asking the same thing of the same people (`same_request`, the
/// reading ingest stored it by), if there is one.
async fn repeated_request(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
) -> Result<Option<Vec<u8>>> {
    let author = event.pubkey.to_bytes();
    let outstanding = sqlx::query(
        "SELECT e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content, e.sig, \
                e.received_at, e.channel_id \
         FROM membership_authority_requests r \
         JOIN events e ON e.community_id = r.community_id AND e.id = r.request_id \
         WHERE r.community_id = $1 AND r.channel_id = $2 AND r.pubkey = $3 \
           AND r.decision_id IS NULL AND e.kind = $4 AND e.deleted_at IS NULL \
           AND e.id <> $5",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(author.as_slice())
    .bind(i32::from(event.kind.as_u16()))
    .bind(event.id.as_bytes().as_slice())
    .fetch_all(conn)
    .await?;
    for row in outstanding {
        if let Some(earlier) = crate::event::row_to_stored_event(row)? {
            if same_request(&earlier.event, event) {
                return Ok(Some(earlier.event.id.as_bytes().to_vec()));
            }
        }
    }
    Ok(None)
}

/// The answer to a retry of the pending request `id`: that request, as it was
/// stored.
async fn pending_or_noop(
    pool: &sqlx::PgPool,
    community_id: CommunityId,
    id: &[u8],
) -> Result<RequestWrite> {
    Ok(
        match crate::event::get_event_by_id_including_deleted(pool, community_id, id).await? {
            Some(existing) => RequestWrite::Pending(Box::new(existing)),
            None => RequestWrite::NoOp,
        },
    )
}

/// Store `event`, a kind:9000, 9001, 9021 or 9022, as a pending request of
/// `channel_id`, in one transaction. Every refusal rolls back, so nothing is
/// stored partway.
///
/// The locks are the ones a member put takes (the membership lock, the shared
/// TTL lock, the channel row), in the channel lock order. The event is stored
/// first, so a second copy waits for the first and then finds it stored
/// ([`RequestWrite::Duplicate`]). Then the channel and its roster are read
/// under the locks and handed to `check`, which is the single decision: a list
/// that lands between the relay's reads and this write is seen by it, and a
/// decision cannot be made on a stale roster. The key's pending requests are
/// counted last, and the request's row records `after_seq`, the place of the
/// channel's current list, which only a later list can settle it from.
pub(crate) async fn store_request(
    pool: &sqlx::PgPool,
    push_enqueue: Option<crate::runtime::push_enqueue::PushEnqueue>,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
    cap: u32,
    check: impl FnOnce(&LockedChannel) -> std::result::Result<RequestVerdict, String>,
) -> Result<RequestWrite> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(push_enqueue);
    match lock_channel_for_member_put(&mut tx, channel_id).await {
        Ok(_) => {}
        Err(DbError::ChannelNotFound(_)) => {
            tx.rollback().await?;
            return Ok(RequestWrite::NotAuthorityChannel);
        }
        Err(error) => return Err(error),
    }

    let (stored, inserted) =
        crate::event::insert_event_with_thread_metadata_tx(&mut tx, event, Some(channel_id), None)
            .await?;
    if !inserted {
        // A resend of a request that still waits for the authority is told so,
        // as a request is when it is first stored.
        let still_pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM membership_authority_requests \
             WHERE community_id = $1 AND channel_id = $2 AND request_id = $3 \
               AND decision_id IS NULL)",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(event.id.as_bytes().as_slice())
        .fetch_one(tx.conn())
        .await?;
        tx.rollback().await?;
        return Ok(if still_pending {
            RequestWrite::Pending(Box::new(stored))
        } else {
            RequestWrite::Duplicate(Box::new(stored))
        });
    }
    crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;

    let channel =
        match crate::channel_members::get_channel_in(tx.conn(), community_id, channel_id).await {
            Ok(channel) => channel,
            Err(DbError::ChannelNotFound(_)) => {
                tx.rollback().await?;
                return Ok(RequestWrite::NotAuthorityChannel);
            }
            Err(error) => return Err(error),
        };
    if channel.membership_authority.is_none() {
        tx.rollback().await?;
        return Ok(RequestWrite::NotAuthorityChannel);
    }
    if channel.archived_at.is_some() {
        tx.rollback().await?;
        return Ok(RequestWrite::Archived);
    }
    let roster = select_active_members(tx.conn(), community_id, channel_id).await?;
    match check(&LockedChannel { channel, roster }) {
        Err(reason) => {
            tx.rollback().await?;
            return Ok(RequestWrite::Refused(reason));
        }
        Ok(RequestVerdict::NoOp) => {
            // A retry of a request still waiting for the authority is told so
            // even when the authority's list already carries its change: the
            // request is pending until it is decided, and the answer to its
            // retry does not depend on the list.
            let repeated = repeated_request(tx.conn(), community_id, channel_id, event).await?;
            tx.rollback().await?;
            return match repeated {
                Some(id) => pending_or_noop(pool, community_id, &id).await,
                None => Ok(RequestWrite::NoOp),
            };
        }
        Ok(RequestVerdict::Store) => {}
    }

    let author = event.pubkey.to_bytes();
    // The same request signed again (a retry after a lost receipt) is answered
    // as pending, not stored, and it comes before the cap, so a key at the cap
    // can still retry.
    if let Some(id) = repeated_request(tx.conn(), community_id, channel_id, event).await? {
        tx.rollback().await?;
        return pending_or_noop(pool, community_id, &id).await;
    }
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND decision_id IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(author.as_slice())
    .fetch_one(tx.conn())
    .await?;
    if pending >= i64::from(cap) {
        tx.rollback().await?;
        return Ok(RequestWrite::Capped);
    }
    sqlx::query(
        "INSERT INTO membership_authority_requests \
         (community_id, channel_id, request_id, pubkey, after_seq) \
         SELECT $1, $2, $3, $4, COALESCE(MAX(seq), 0) FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(event.id.as_bytes().as_slice())
    .bind(author.as_slice())
    .execute(tx.conn())
    .await?;
    // The request's identity, which outlives its row (see the migration).
    sqlx::query(
        "INSERT INTO membership_authority_request_events (community_id, request_id) \
         VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(community_id.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(RequestWrite::Stored(Box::new(stored)))
}

impl Db {
    /// The channels the user may read requests and decisions of outside its
    /// usual scope ([`RequestReads`]).
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "request_read_channels", system = "postgresql")]
    pub async fn request_read_channels(&self, scope: Scope) -> Result<RequestReads> {
        let Scope::User(community_id, user) = &scope else {
            return Err(DbError::InvalidData(
                "request_read_channels needs a user scope".into(),
            ));
        };
        let rows: Vec<(Uuid, bool)> = sqlx::query_as(REQUEST_READ_CHANNELS_SQL)
            .bind(community_id.as_uuid())
            .bind(user.to_bytes().as_slice())
            .bind(user.to_hex())
            .fetch_all(&self.pool)
            .await?;
        let mut reads = RequestReads::default();
        for (channel, authority) in rows {
            if authority {
                reads.authority_of.push(channel);
            } else {
                reads.involved_in.push(channel);
            }
        }
        Ok(reads)
    }

    /// Which of `candidates` (keys that are not members of the channel) may
    /// read `event`, a request or decision stored in it (NIP-MA).
    ///
    /// The answer is the history's, not a second rule beside it: each
    /// candidate's [`RequestReads`] are resolved as for a read
    /// ([`Db::request_read_channels`]), narrowed to this channel, and the
    /// stored event is tested by the very arms a read pushes
    /// (`push_request_arms`). So what the live fan-out sends a key is what
    /// its history read returns, for every request kind and the decision: a
    /// request goes to its author and, while pending, to the channel's current
    /// authority; a decision goes to the people it names, to the author of the
    /// request it settled, and to the current authority that signed it.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "request_event_readers", system = "postgresql")]
    pub async fn request_event_readers(
        &self,
        scope: Scope,
        event: &nostr::Event,
        candidates: &[Vec<u8>],
    ) -> Result<Vec<Vec<u8>>> {
        let (community_id, channel_id) = scope.channel_key()?;
        let kind = u32::from(event.kind.as_u16());
        let kinds_read = (
            buzz_core::membership_authority::decision::is_request_kind(kind),
            kind == buzz_core::kind::KIND_NIP29_REQUEST_DECISION,
        );
        let mut readers: Vec<Vec<u8>> = Vec::new();
        if !kinds_read.0 && !kinds_read.1 {
            return Ok(readers);
        }
        for key in candidates {
            let Ok(bytes) = <[u8; 32]>::try_from(key.as_slice()) else {
                continue;
            };
            let Ok(reader) = nostr::PublicKey::from_slice(&bytes) else {
                continue;
            };
            let mut reads = self
                .request_read_channels(Scope::User(community_id, reader))
                .await?;
            reads.authority_of.retain(|channel| *channel == channel_id);
            reads.involved_in.retain(|channel| *channel == channel_id);
            if reads.is_empty() {
                continue;
            }
            // scope-lint: manual: tests the one event of one channel by the read arms, which key on the row's own community_id and channel_id; the caller binds the community
            let mut qb = sqlx::QueryBuilder::<sqlx::Postgres>::new(
                "SELECT EXISTS (SELECT 1 FROM events WHERE community_id = ",
            );
            qb.push_bind(community_id.as_uuid())
                .push(" AND id = ")
                .push_bind(event.id.as_bytes().to_vec())
                .push(" AND channel_id = ")
                .push_bind(channel_id)
                .push(" AND deleted_at IS NULL AND (");
            crate::event::push_request_arms(&mut qb, "", kinds_read, &reads, &bytes, false);
            qb.push("))");
            let readable: bool = qb.build_query_scalar().fetch_one(&self.pool).await?;
            if readable {
                readers.push(key.clone());
            }
        }
        Ok(readers)
    }

    /// The key that is the channel's membership authority now, or `None` for a
    /// channel with none (or no live channel).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "channel_membership_authority", system = "postgresql")]
    pub async fn channel_membership_authority(&self, scope: Scope) -> Result<Option<Vec<u8>>> {
        let (community_id, channel_id) = scope.channel_key()?;
        Ok(sqlx::query_scalar(
            "SELECT membership_authority FROM channels \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .fetch_optional(&self.pool)
        .await?
        .flatten())
    }

    /// Whether the member list `list_id` of the channel is its current one
    /// ([`crate::event::current_list_sql`]), and live.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "is_current_channel_list", system = "postgresql")]
    pub async fn is_current_channel_list(&self, scope: Scope, list_id: &[u8]) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        // scope-lint: manual: tests one row by community_id, channel_id and id
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM events \
             WHERE community_id = $1 AND channel_id = $2 AND id = $3 AND kind = 39002 \
               AND deleted_at IS NULL AND {})",
            crate::event::current_list_sql("events.")
        );
        Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(list_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Store `event` as a pending request of the channel (see
    /// [`store_request`]'s rules), judged by `check` under the channel's locks.
    /// `cap` is the most pending requests one key may hold in the channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "store_membership_request", system = "postgresql")]
    pub async fn store_membership_request(
        &self,
        scope: Scope,
        event: &nostr::Event,
        cap: u32,
        check: impl FnOnce(&LockedChannel) -> std::result::Result<RequestVerdict, String> + Send,
    ) -> Result<RequestWrite> {
        let (community_id, channel_id) = scope.channel_key()?;
        store_request(
            &self.pool,
            self.push_enqueue.clone(),
            community_id,
            channel_id,
            event,
            cap,
            check,
        )
        .await
    }

    /// Settle a pending request with the authority's kind:9023 `event`, which
    /// parsed as `decision`, in one transaction; see [`DecisionWrite`].
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "decide_membership_request", system = "postgresql")]
    pub async fn decide_membership_request(
        &self,
        scope: Scope,
        event: &nostr::Event,
        decision: &Decision,
    ) -> Result<DecisionWrite> {
        let (community_id, channel_id) = scope.channel_key()?;
        decide_request(
            &self.pool,
            self.push_enqueue.clone(),
            community_id,
            channel_id,
            event,
            decision,
        )
        .await
    }

    /// The row of request `request_id` in the channel, `None` when the
    /// channel holds no such request (it was withdrawn, or never was one).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_membership_request", system = "postgresql")]
    pub async fn get_membership_request(
        &self,
        scope: Scope,
        request_id: &[u8],
    ) -> Result<Option<MembershipRequest>> {
        let (community_id, channel_id) = scope.channel_key()?;
        request_row(&self.pool, community_id, channel_id, request_id).await
    }
}

async fn request_row(
    pool: &sqlx::PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    request_id: &[u8],
) -> Result<Option<MembershipRequest>> {
    let row: Option<(Vec<u8>, bool)> = sqlx::query_as(
        "SELECT pubkey, decision_id IS NOT NULL FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND request_id = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(pubkey, decided)| MembershipRequest { pubkey, decided }))
}
