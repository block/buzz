//! Durable acceptance-time channel audiences, independent of personal read state.

use crate::{error::Result, CommunityTx};
use chrono::{DateTime, Utc};
use nostr::Event;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

mod read;
pub use read::{Evidence, EvidencePage};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Configure the deployment-wide opt-in before accepting events. Enable only
/// after every accepting node and deletion executor supports this store.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether the deployment opted into atomic snapshots and evidence reads.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Validate signed addressing before taking the membership lock. Text never
/// addresses, and copies of thread content never inherit their source audience.
fn audience_channel(event: &Event, channel: Option<Uuid>) -> Option<Uuid> {
    if event.kind.as_u16() != 9 {
        return None;
    }
    let channel = channel?;
    let mut channels = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().is_some_and(|v| v == "h"));
    let scoped = channels.next()?.as_slice().get(1)?;
    if channels.next().is_some() || Uuid::parse_str(scoped).ok() != Some(channel) {
        return None;
    }
    if event.tags.iter().any(|tag| {
        tag.as_slice()
            .first()
            .is_some_and(|v| v == "buzz:sent-from-thread")
    }) {
        return None;
    }
    event
        .tags
        .iter()
        .any(|tag| {
            let parts = tag.as_slice();
            parts.len() == 2 && parts[0] == "mention-all" && parts[1] == "people"
        })
        .then_some(channel)
}

/// Lock before the event INSERT and any channel-row follow-up locks. The
/// caller keeps the lock until acceptance commits or rolls back.
pub(crate) async fn prepare(
    tx: &mut CommunityTx,
    event: &Event,
    channel: Option<Uuid>,
) -> Result<Option<Uuid>> {
    if !enabled() {
        return Ok(None);
    }
    let Some(channel) = audience_channel(event, channel) else {
        return Ok(None);
    };
    let community = tx.community();
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), community, channel)
        .await?;
    Ok(Some(channel))
}

/// Called only after a successful first INSERT, in that same admitted
/// transaction. One set-based statement records all recipients or fails the
/// entire acceptance. Never called for retries of already-stored events.
pub(crate) async fn snapshot(
    tx: &mut CommunityTx,
    event: &Event,
    channel: Option<Uuid>,
    created_at: DateTime<Utc>,
    received_at: DateTime<Utc>,
    root: Option<&[u8]>,
) -> Result<()> {
    let Some(channel) = channel else {
        return Ok(());
    };
    let community = tx.community();
    // Keep user eligibility as a unique-key lookup. For a newly populated
    // community, stale statistics can make a join repeatedly scan all of its
    // users instead. A missing user yields NULL and remains ineligible.
    sqlx::query(
        "INSERT INTO event_channel_mentions
        (community_id,pubkey_hex,event_id,channel_id,event_created_at,received_at,root_id,audience)
        SELECT cm.community_id,encode(cm.pubkey,'hex'),$3,cm.channel_id,$4,$5,$6,'people'
        FROM channel_members cm
        JOIN channels c ON c.community_id=cm.community_id AND c.id=cm.channel_id
        WHERE cm.community_id=$1 AND cm.channel_id=$2 AND cm.removed_at IS NULL
          AND cm.role IN ('owner','admin','member','guest') AND cm.pubkey<>$7
          AND c.channel_type IN ('stream','forum') AND c.deleted_at IS NULL
          AND NOT ('buzz.solo'=ANY(c.labels))
          AND (SELECT u.deactivated_at IS NULL AND u.agent_owner_pubkey IS NULL
               FROM users u
               WHERE u.community_id=cm.community_id AND u.pubkey=cm.pubkey) IS TRUE",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(event.id.as_bytes().as_slice())
    .bind(created_at)
    .bind(received_at)
    .bind(root)
    .bind(event.pubkey.as_bytes().as_slice())
    .execute(tx.conn())
    .await?;
    Ok(())
}

#[cfg(test)]
mod postgres_tests;
