//! What changing a channel's membership authority writes (NIP-MA, "Changing
//! authorities"), on the transaction that accepts the list that changes it.
//!
//! [`crate::membership_authority`] decides whether a list is an upgrade or a
//! handoff; this module does the rest of the atomic step: record the new
//! authority, re-sign what the relay says about the channel, and, when the
//! channel goes back to the relay, drop what waited on the old authority and
//! sign the relay's own member list again.
//!
//! The relay's three group-state coordinates for the channel (kind:39000,
//! 39001 and 39002, signed by the relay's key) are locked by the caller, before
//! the membership lock, so a re-sign racing this write is ordered with it: it
//! reads the channel after the commit, never the column this write replaced.

use buzz_core::{CommunityId, StoredEvent};
use nostr::Keys;
use uuid::Uuid;

use crate::channel::{
    group_admins_tags, group_members_tags, group_metadata_tags, GROUP_ADMIN_ROLES,
};
use crate::error::{DbError, Result};
use crate::CommunityTx;

/// The kinds of the relay's group-state events, in the order their locks are
/// taken (the order [`crate::membership_authority`] documents).
pub(crate) const RELAY_GROUP_STATE_KINDS: [i32; 3] = [39000, 39001, 39002];

/// Record `authority` as the channel's membership authority, or `None` for
/// the relay.
pub(crate) async fn set_authority(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    authority: Option<&[u8]>,
) -> Result<()> {
    let community_id = tx.community();
    sqlx::query(
        "UPDATE channels SET membership_authority = $3, updated_at = NOW() \
         WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(authority)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Stop serving the relay's own kind:39002 for the channel: an upgraded
/// channel's list is its authority's. The event is soft-deleted, as a
/// channel's delete does, and its mention rows go with it. It still counts in
/// the channel's order of lists, so the authority's next list is newer than
/// it.
pub(crate) async fn retire_relay_member_list(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    relay_pubkey: &[u8],
) -> Result<()> {
    let (_, soft_delete) = crate::replaceable::replacement_sql(true, false);
    let community_id = tx.community();
    // scope-lint: manual: replacement_sql supersede: events and event_mentions pin community_id = $1
    let retired = sqlx::query_as(soft_delete)
        .bind(community_id.as_uuid())
        .bind(39002_i32)
        .bind(relay_pubkey)
        .bind(channel_id)
        .fetch_all(tx.conn())
        .await?;
    crate::user_mentions::stage_removed(tx, &crate::user_mentions::removed_from_rows(retired)).await
}

/// Withdraw every pending request of the channel, as the requesters would: the
/// request rows go and so do the stored request events. A decided request and
/// its decision stay. Nothing is sent: only the requester signs a withdrawal.
///
/// Rows first, then events, so the event's deletion finds no row to withdraw.
pub(crate) async fn drop_pending_requests(tx: &mut CommunityTx, channel_id: Uuid) -> Result<()> {
    let community_id = tx.community();
    let dropped: Vec<Vec<u8>> = sqlx::query_scalar(
        "DELETE FROM membership_authority_requests \
         WHERE community_id = $1 AND channel_id = $2 AND decision_id IS NULL \
         RETURNING request_id",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_all(tx.conn())
    .await?;
    for request_id in dropped {
        // The rows are gone already, so the deletion finds none to withdraw.
        crate::event::soft_delete_event_and_update_thread_in_tx(
            tx,
            &request_id,
            None,
            None,
            None,
            crate::store::membership_authority_requests::Removal::Member,
        )
        .await?;
    }
    crate::store::membership_authority_lists::prune_lists(tx, channel_id).await?;
    Ok(())
}

/// Re-sign the channel's kind:39000 and kind:39001 from its row and members
/// as the transaction now has them, and store them. With `member_list`, also
/// sign and store the relay's kind:39002, dated past every live list of the
/// channel (the handoff list included, which may be dated ahead of the relay's
/// clock). The caller holds the relay's replacement locks for all three. The
/// kind:39000 is built as the relay's emitter builds it, under the policy's
/// `mentionable_groups`, so a re-sign never advertises what the relay would not.
pub(crate) async fn resign_group_state(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    policy: &crate::membership_authority::AuthorityListPolicy<'_>,
    member_list: bool,
) -> Result<Vec<StoredEvent>> {
    let relay_keys = policy.relay_keys;
    let mentionable_groups = policy.mentionable_groups;
    let community_id: CommunityId = tx.community();
    let channel = crate::channel::select_channel(tx.conn(), community_id, channel_id).await?;
    let group_id = channel_id.to_string();
    let mut stored = Vec::with_capacity(3);

    let members = if crate::channel::group_metadata_uses_members(&channel) {
        crate::channel_members::select_active_members(tx.conn(), community_id, channel_id).await?
    } else {
        Vec::new()
    };
    let metadata = group_metadata_tags(&channel, &members, mentionable_groups)
        .into_iter()
        .map(nostr::Tag::parse)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| DbError::InvalidData(error.to_string()))?;
    stored.push(replace_state(tx, channel_id, 39000, metadata, relay_keys).await?);

    let admins = crate::channel_members::select_active_members_in_roles(
        tx.conn(),
        community_id,
        channel_id,
        &GROUP_ADMIN_ROLES,
    )
    .await?;
    let admin_tags = group_admins_tags(&group_id, &channel.identity(), &admins)
        .map_err(|error| DbError::InvalidData(error.to_string()))?;
    stored.push(replace_state(tx, channel_id, 39001, admin_tags, relay_keys).await?);

    if member_list {
        let everyone =
            crate::channel_members::select_active_members(tx.conn(), community_id, channel_id)
                .await?;
        let tags = group_members_tags(&group_id, Some(&channel.identity()), &everyone)
            .map_err(|error| DbError::InvalidData(error.to_string()))?;
        stored.push(replace_state(tx, channel_id, 39002, tags, relay_keys).await?);
    }
    Ok(stored)
}

/// Sign and store one of the relay's group-state events. A write that does not
/// take its place (an equal or newer event is live) is an error: the caller
/// rolls the whole change back rather than commit a channel whose events
/// disagree with its row.
async fn replace_state(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    kind: i32,
    tags: Vec<nostr::Tag>,
    relay_keys: &Keys,
) -> Result<StoredEvent> {
    let (stored, inserted) = crate::channel::replace_signed_group_state_under_lock(
        tx, channel_id, kind, tags, relay_keys,
    )
    .await?;
    if !inserted {
        return Err(DbError::InvalidData(format!(
            "kind:{kind} re-sign did not take its place; authority change rolled back"
        )));
    }
    Ok(stored)
}
