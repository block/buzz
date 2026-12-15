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
//! Every function here runs on a caller-owned transaction that holds the
//! channel's membership lock (the list's replacement lock first, where it
//! takes one), so `MAX(seq) + 1` can't race.

use std::collections::BTreeMap;

use buzz_core::channel::MemberRole;
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::CommunityTx;

/// Keep `list_id`, the list the transaction is accepting, and the keys it
/// names, then prune what no pending request can cite any more. Returns the
/// list's `seq`. `created_at` is the list event's own timestamp, kept with its
/// id as the position the next list must beat ([`newest_list`]).
pub(crate) async fn record_list(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    list_id: &[u8],
    created_at: chrono::DateTime<chrono::Utc>,
    members: &BTreeMap<String, MemberRole>,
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
         (community_id, channel_id, list_id, seq, created_at, members) \
         SELECT $1, $2, $3, COALESCE(MAX(seq), 0) + 1, $4, $5 \
         FROM membership_authority_lists WHERE community_id = $1 AND channel_id = $2 \
         RETURNING seq",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(list_id)
    .bind(created_at)
    .bind(&keys)
    .fetch_one(tx.conn())
    .await?;
    prune_lists(tx, channel_id).await?;
    Ok(seq)
}

/// The `(created_at, list_id)` of the newest list the channel accepted, from
/// the kept lists rather than the kind:39002 event: an operator can take that
/// event down (NIP-MA), and the next list must still beat the one taken down.
/// `None` when the channel has accepted no list since the table was added.
pub(crate) async fn newest_list(
    tx: &mut CommunityTx,
    channel_id: Uuid,
) -> Result<Option<(chrono::DateTime<chrono::Utc>, Vec<u8>)>> {
    Ok(sqlx::query_as(
        "SELECT created_at, list_id FROM membership_authority_lists \
         WHERE community_id = $1 AND channel_id = $2 ORDER BY seq DESC LIMIT 1",
    )
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?)
}

/// Delete the lists that can no longer settle anything: every list but the
/// current one that was accepted at or before the oldest pending request was
/// stored. A pending request cites a list with `seq > after_seq`, and
/// `after_seq` is at least the oldest pending request's, so nothing deleted
/// can be cited. With no pending request only the current list stays. Call it
/// whenever a list is accepted or a pending request stops being pending.
pub(crate) async fn prune_lists(tx: &mut CommunityTx, channel_id: Uuid) -> Result<u64> {
    let community_id = tx.community();
    let result = sqlx::query(
        "DELETE FROM membership_authority_lists lists \
         WHERE lists.community_id = $1 AND lists.channel_id = $2 \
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
