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

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use uuid::Uuid;

use crate::channel_members::lock_channel_for_member_put;
use crate::error::{DbError, Result};
use crate::store::membership_authority_lists::prune_lists;
use crate::{CommunityTx, Db, Scope};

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
    /// Live authority channels where the reader has a request, or a decision
    /// names it.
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
/// Every half seeks: the channels with an authority through their partial
/// index, the reader's own requests through the index on the requests' own
/// `(community, pubkey)` (a withdrawn request's row is deleted, so it no longer
/// ties the reader to the channel), the decisions naming it through the
/// mention index on `(community, key, kind)`. No half names `events`: this read
/// runs on the writer for every request-kind filter, and a statement that names
/// a table waits behind any lock on it when it is planned.
const REQUEST_READ_CHANNELS_SQL: &str = "SELECT c.id, TRUE FROM channels c \
     WHERE c.community_id = $1 AND c.membership_authority = $2 AND c.deleted_at IS NULL \
     UNION ALL \
     SELECT c.id, FALSE FROM channels c \
     WHERE c.community_id = $1 AND c.membership_authority IS NOT NULL AND c.deleted_at IS NULL \
       AND c.id IN (SELECT r.channel_id FROM membership_authority_requests r \
                    WHERE r.community_id = $1 AND r.pubkey = $2 \
                    UNION \
                    SELECT m.channel_id FROM event_mentions m \
                    WHERE m.community_id = $1 AND m.pubkey_hex = $3 AND m.event_kind = 9023)";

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
