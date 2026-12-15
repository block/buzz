//! The lists a membership authority's channel has accepted (NIP-MA), kept so
//! a decision can cite one that a newer list has since replaced.
//!
//! The channel's kind:39002 is replaced, and the superseded one hard-deleted,
//! each time the authority publishes. A kind:9023 may cite any list accepted
//! after the request it settles was stored, so the relay keeps the id and key
//! set of the current list and of every list accepted since the oldest
//! pending request was stored, and prunes the rest. `seq` orders a channel's
//! accepted lists, from 1; a request records the `seq` of the current list
//! when it is stored (`after_seq`), so "accepted after the request" is one
//! comparison, decided under the channel's membership lock rather than by
//! clocks.
//!
//! A list that handed the channel on (`handoff`) is never pruned: the relay
//! serves it for as long as it keeps the channel, and its row is what says who
//! may read it then. It stops being one when the outgoing key publishes again
//! and its newer list replaces it ([`demote_handoff`]).
//!
//! Every function here runs on a caller-owned transaction that holds the
//! channel's membership lock (the list's replacement lock first, where it
//! takes one), so `MAX(seq) + 1` can't race.

use std::collections::BTreeMap;

use buzz_core::channel::MemberRole;
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::CommunityTx;

/// What an accepted list leaves in the history besides its keys.
pub(crate) struct ListRecord<'a> {
    /// The keys the list dropped, other than a `writer`.
    pub removed: &'a [Vec<u8>],
    /// The keys the list names a `writer`, and the writers it dropped: the keys
    /// that may not read it.
    pub blocked: &'a [Vec<u8>],
    /// Whether the list handed the channel to another key or to the relay.
    pub handoff: bool,
}

/// Keep `list_id`, the list the transaction is accepting, and the keys it
/// names, then prune what no pending request can cite any more. Returns the
/// list's `seq`. `created_at` is the list event's own timestamp, kept with its
/// id as the position the next list must beat
/// ([`crate::membership_authority::newest_member_list`]).
pub(crate) async fn record_list(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    list_id: &[u8],
    created_at: chrono::DateTime<chrono::Utc>,
    members: &BTreeMap<String, MemberRole>,
    record: &ListRecord<'_>,
) -> Result<i64> {
    let community_id = tx.community();
    // Sorted, so the stored array is a function of the key set.
    let keys: Vec<Vec<u8>> = members
        .keys()
        .map(|key| {
            hex::decode(key)
                .map_err(|_| DbError::InvalidData("list member is not a hex key".into()))
        })
        .collect::<Result<_>>()?;
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO membership_authority_lists \
         (community_id, channel_id, list_id, seq, created_at, members, removed, handoff, blocked, \
          readers_known) \
         SELECT $1, $2, $3, COALESCE(MAX(seq), 0) + 1, $4, $5, $6, $7, $8, TRUE \
         FROM membership_authority_lists WHERE community_id = $1 AND channel_id = $2 \
         RETURNING seq",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(list_id)
    .bind(created_at)
    .bind(&keys)
    .bind(record.removed)
    .bind(record.handoff)
    .bind(record.blocked)
    .fetch_one(tx.conn())
    .await?;
    prune_lists(tx, channel_id).await?;
    Ok(seq)
}

/// Delete the lists that can no longer settle anything: every list but the
/// current one that was accepted at or before the oldest pending request was
/// stored, other than a handoff list, which stays. A pending request cites a
/// list with `seq > after_seq`, and `after_seq` is at least the oldest pending
/// request's, so nothing deleted can be cited. With no pending request only
/// the current list and the handoff lists stay. Call it whenever a list is
/// accepted or a pending request stops being pending.
pub(crate) async fn prune_lists(tx: &mut CommunityTx, channel_id: Uuid) -> Result<u64> {
    let community_id = tx.community();
    let result = sqlx::query(
        "DELETE FROM membership_authority_lists lists \
         WHERE lists.community_id = $1 AND lists.channel_id = $2 AND NOT lists.handoff \
           AND lists.seq < (SELECT MAX(current.seq) FROM membership_authority_lists current \
                            WHERE current.community_id = $1 AND current.channel_id = $2) \
           AND lists.seq <= COALESCE((SELECT MIN(pending.after_seq) \
                                      FROM membership_authority_requests pending \
                                      WHERE pending.community_id = $1 AND pending.channel_id = $2 \
                                        AND pending.decision_id IS NULL), lists.seq)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    Ok(result.rows_affected())
}

/// The list `list_id` is no longer a handoff list: the key that signed it
/// published again and its newer list replaced it, so the relay no longer
/// serves it. The row is then pruned like any other once no pending request
/// can cite it.
pub(crate) async fn demote_handoff(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    list_id: &[u8],
) -> Result<()> {
    let community_id = tx.community();
    sqlx::query(
        "UPDATE membership_authority_lists SET handoff = FALSE \
         WHERE community_id = $1 AND channel_id = $2 AND list_id = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(list_id)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Drop everything the channel kept for requests and decisions: its lists and
/// its requests. A deleted channel decides nothing, and its pending requests
/// go with it (NIP-MA, "Archive and deletion").
pub(crate) async fn clear_channel(tx: &mut CommunityTx, channel_id: Uuid) -> Result<()> {
    let community_id = tx.community();
    sqlx::query(
        "DELETE FROM membership_authority_requests WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    sqlx::query(
        "DELETE FROM membership_authority_lists WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    Ok(())
}
