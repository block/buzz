//! Transactional audience checks for recipient-directed DMs.
use super::{
    find_or_create_dm, show_dm, AgentAddPolicy, ChannelRecord, CommunityTx, DbError, Result,
};
use nostr::PublicKey;
use uuid::Uuid;

/// Open the exact pair on the command's transaction. An ineligible recipient or
/// changed audience rolls back the open and its command acknowledgement together.
pub async fn open_recipient_dm(
    tx: &mut CommunityTx,
    author: PublicKey,
    recipient: PublicKey,
    policy: AgentAddPolicy<'_>,
) -> Result<(ChannelRecord, bool)> {
    let community = tx.community();
    let author = author.as_bytes().as_slice();
    let participants = [author, recipient.as_bytes().as_slice()];
    let (channel, created) =
        find_or_create_dm(tx.conn(), community, &participants, author, false, policy).await?;
    require_pair(tx, channel.id, author, recipient).await?;
    if !created {
        show_dm(tx, channel.id, author).await?;
    }
    Ok((channel, created))
}

/// Require a current person on this community's roster. Hold the roster and user
/// rows through commit so removal, deactivation or agent attribution serializes
/// with a recipient-directed write.
async fn require_dm_recipient(tx: &mut CommunityTx, recipient: PublicKey) -> Result<()> {
    let community = tx.community();
    let row = sqlx::query(
        "SELECT 1 FROM relay_members r JOIN users u
           ON u.community_id = r.community_id AND u.pubkey = $3
         WHERE r.community_id = $1 AND r.pubkey = $2
           AND u.deactivated_at IS NULL AND u.agent_owner_pubkey IS NULL
           AND NOT EXISTS (SELECT 1 FROM archived_identities a
                           WHERE a.community_id = r.community_id AND a.pubkey = r.pubkey)
         FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(recipient.to_hex())
    .bind(recipient.as_bytes().as_slice())
    .fetch_optional(tx.conn())
    .await?;
    row.ok_or(DbError::DmRecipientMismatch)?;
    Ok(())
}

/// Serialize a guarded post or edit with DM membership changes.
pub(crate) async fn guard_recipient_write(
    tx: &mut CommunityTx,
    channel: Option<Uuid>,
    event: &nostr::Event,
) -> Result<()> {
    if !matches!(
        u32::from(event.kind.as_u16()),
        buzz_core::kind::KIND_STREAM_MESSAGE | buzz_core::kind::KIND_STREAM_MESSAGE_EDIT
    ) {
        return Ok(());
    }
    let Some(recipient) =
        buzz_core::dm_recipient::recipient(event).map_err(|_| DbError::DmRecipientMismatch)?
    else {
        return Ok(());
    };
    let author = event.pubkey.as_bytes().as_slice();
    let channel = channel.ok_or(DbError::DmRecipientMismatch)?;
    require_pair(tx, channel, author, recipient).await
}

async fn require_pair(
    tx: &mut CommunityTx,
    channel: Uuid,
    author: &[u8],
    recipient: PublicKey,
) -> Result<()> {
    let community = tx.community();
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), community, channel)
        .await?;
    // Bound the read even if a caller addresses this guard to a large stream.
    // scope-lint: roster: DMs refuse the writer role, so every DM member reads
    let members: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT m.pubkey FROM channel_members m JOIN channels c
           ON c.community_id = m.community_id AND c.id = m.channel_id
         WHERE c.community_id = $1 AND c.id = $2 AND c.channel_type = 'dm'
           AND c.archived_at IS NULL AND c.deleted_at IS NULL AND m.removed_at IS NULL
         LIMIT 3",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_all(tx.conn())
    .await?;
    if members.len() != 2
        || !members.iter().any(|m| m == author)
        || !members.iter().any(|m| m.as_slice() == recipient.as_bytes())
    {
        return Err(DbError::DmRecipientMismatch);
    }
    require_dm_recipient(tx, recipient).await
}
