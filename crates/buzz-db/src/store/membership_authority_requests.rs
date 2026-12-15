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

impl Db {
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
