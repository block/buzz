//! Backfill: tag historical channel metadata with its community (NIP-MA).
//!
//! The relay signs a kind:39000 for every channel. Releases before NIP-MA left
//! out its `community` tag, and no event replaces an old kind:39000 until its
//! channel next changes, so a channel nobody has touched still serves the old
//! one. A membership authority copies the community from that event into the
//! lists it publishes, so every live channel's metadata must carry it before an
//! operator turns the authority flag on. This definition re-signs each live
//! kind:39000 that lacks the tag with the relay key, with the tag added and
//! every other tag and the content unchanged, except a `mentionable` flag the
//! relay's `mentionable_groups` switch no longer publishes, which is left out.
//!
//! It writes through the relay's own group-state path: the replacement lock of
//! the channel's kind:39000 ([`lock_group_state`]) and
//! `replace_addressable_event_under_lock`, the writer a new channel's metadata
//! goes through, on the batch's transaction. The target writes and the
//! checkpoint therefore commit together, under the claim fence the engine
//! checks before it commits, and a batch that rolls back leaves no re-signed
//! event behind.
//!
//! The source set is every live channel, by `(community_id, channel_id)`. A
//! batch reads one page of at most [`BATCH_LIMIT`] channels whether or not they
//! need the tag, so its cost does not depend on how many remain. For each
//! channel on the page whose live kind:39000 lacks the tag, and whose community
//! admits writes, it takes the replacement lock and reads the live event again
//! before it writes: a channel that was tagged, replaced or deleted since the
//! page was read is left alone. A rerun changes nothing, and a resume after a
//! failed batch starts at the committed checkpoint.
//!
//! Notes for operators:
//!
//! - There is no live fan-out. The replacement is stored, not published to
//!   connected subscribers: clients see the tag on their next read of the
//!   channel's kind:39000.
//! - Each re-signed event refreshes the channel's TTL deadline, as any event
//!   written to a channel does. That is intended, as it was for the startup
//!   repair this replaces.
//! - Start it only after every relay that signs kind:39000 adds the tag, so no
//!   old writer leaves a new untagged event behind the bound. Validation
//!   fails while any live channel through the bound still lacks it.

use std::num::NonZeroU32;

use buzz_core::membership_authority::COMMUNITY_TAG;
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, InvalidBackfillId,
    StepError, StepResult, Validation,
};
use crate::{DbError, WriteScope};

/// The stable ID. Changing the source set, order, mutation or validation
/// needs a new ID.
pub const CHANNEL_METADATA_COMMUNITY_TAG_BACKFILL_ID: &str = "channel_metadata.community_tag.v1";

/// Most channels one batch reads, and so most it re-signs. Small, because the
/// batch holds each re-signed channel's replacement lock until it commits, and
/// a channel's ordinary metadata writes wait for it.
const BATCH_LIMIT: u32 = 25;

/// The relay-signed channel metadata kind (NIP-29).
const GROUP_METADATA_KIND: u16 = 39000;

/// A live channel, by its primary key. The derived order is the order the
/// backfill visits channels in: `(community_id, channel_id)`, which is how
/// PostgreSQL orders UUIDs too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChannelMetadataPosition {
    community_id: Uuid,
    channel_id: Uuid,
}

impl ChannelMetadataPosition {
    fn key(&self) -> (Uuid, Uuid) {
        (self.community_id, self.channel_id)
    }
}

/// The smallest key; no channel has it, the nil channel being the home id.
const MIN_KEY: (Uuid, Uuid) = (Uuid::nil(), Uuid::nil());

/// The definition. See the module documentation.
pub struct ChannelMetadataCommunityTag {
    id: BackfillId,
    relay_keys: Keys,
    /// The relay's `mentionable_groups` switch, the publication policy for the
    /// flag the replacement carries (see [`crate::channel::group_metadata_tags`]).
    mentionable_groups: bool,
    /// Runs between a batch's page read and its first lock, where a
    /// concurrent writer can change a channel the page flagged.
    #[cfg(test)]
    pub(crate) after_page: Option<std::sync::Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>>,
}

impl ChannelMetadataCommunityTag {
    /// The definition, with its stable ID. `relay_keys` is the relay's signing
    /// key: it signs every channel's kind:39000, so only its events are read
    /// and replaced. `mentionable_groups` is the relay's switch for
    /// advertising a group as mentionable: with it off the replacement leaves
    /// the flag out, as any kind:39000 the relay signs does.
    pub fn new(relay_keys: Keys, mentionable_groups: bool) -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(CHANNEL_METADATA_COMMUNITY_TAG_BACKFILL_ID)?,
            relay_keys,
            mentionable_groups,
            #[cfg(test)]
            after_page: None,
        })
    }

    fn relay_pubkey(&self) -> [u8; 32] {
        self.relay_keys.public_key().to_bytes()
    }
}

impl Backfill for ChannelMetadataCommunityTag {
    type Position = ChannelMetadataPosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "add the community tag to every live channel's kind:39000 metadata that lacks it"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<ChannelMetadataPosition>>> {
        Box::pin(async move {
            // scope-lint: fleet: the bound covers every community's channels
            let last: Option<(Uuid, Uuid)> = sqlx::query_as(
                "SELECT community_id, id FROM channels WHERE deleted_at IS NULL \
                 ORDER BY community_id DESC, id DESC LIMIT 1",
            )
            .fetch_optional(tx.conn()?)
            .await?;
            Ok(
                last.map(|(community_id, channel_id)| ChannelMetadataPosition {
                    community_id,
                    channel_id,
                }),
            )
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, ChannelMetadataPosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<ChannelMetadataPosition>>> {
        Box::pin(async move {
            let after = batch.after.map_or(MIN_KEY, ChannelMetadataPosition::key);
            let through = batch.through.key();
            let page = page_channels(
                tx.conn()?,
                &self.relay_pubkey(),
                after,
                through,
                i64::from(batch.limit.get()),
            )
            .await?;
            #[cfg(test)]
            if let Some(hook) = &self.after_page {
                hook().await;
            }
            let Some(&(last_community, last_channel, _)) = page.last() else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            // Rows of a community that is gone stay as they are. A community
            // that is being deleted defers the batch, so no checkpoint passes
            // its channels. Only a community with a channel to repair on this
            // page is admitted, as for the moderation backfill.
            let mut admitted: Option<(Uuid, bool)> = None;
            for &(community_id, channel_id, untagged) in &page {
                if !untagged {
                    continue;
                }
                let active = match admitted {
                    Some((current, active)) if current == community_id => active,
                    _ => {
                        let active = tx
                            .admit_community(CommunityId::from_uuid(community_id))
                            .await?;
                        admitted = Some((community_id, active));
                        active
                    }
                };
                if active {
                    self.tag_channel(tx, CommunityId::from_uuid(community_id), channel_id)
                        .await?;
                }
            }
            let items = u32::try_from(page.len())
                .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
            Ok(BatchProgress {
                last: Some(ChannelMetadataPosition {
                    community_id: last_community,
                    channel_id: last_channel,
                }),
                items,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a ChannelMetadataPosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let untagged = count_untagged(tx.conn()?, &self.relay_pubkey(), bound.key()).await?;
            Ok(if untagged == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{untagged} live channels through the bound still have kind:39000 metadata without a community tag"
                ))
            })
        })
    }
}

impl ChannelMetadataCommunityTag {
    /// Re-sign `channel_id`'s kind:39000 with the community tag added, behind
    /// its replacement lock, if its live event still lacks the tag. The
    /// community is admitted on `tx`.
    async fn tag_channel(
        &self,
        tx: &mut BackfillTx,
        community: CommunityId,
        channel_id: Uuid,
    ) -> StepResult<()> {
        let keys = self.relay_keys.clone();
        let mentionable_groups = self.mentionable_groups;
        let relay_pubkey = self.relay_pubkey();
        tx.with_admitted_scope(WriteScope::Channel(community, channel_id), |writer| {
            Box::pin(async move {
                // The same lock and read a new channel's metadata publication
                // takes, and the replacement behind it.
                let state = match crate::channel::lock_group_state(
                    writer,
                    i32::from(GROUP_METADATA_KIND),
                    &relay_pubkey,
                    channel_id,
                )
                .await
                {
                    Ok(state) => state,
                    // Deleted since the page was read.
                    Err(DbError::ChannelNotFound(_)) => return Ok(()),
                    Err(error) => return Err(error),
                };
                let Some(live) = state.latest else {
                    return Ok(());
                };
                let tagged = live.tags.iter().any(|tag| {
                    tag.first().map(String::as_str) == Some(COMMUNITY_TAG)
                        && tag.get(1) == Some(&community.to_string())
                });
                if tagged {
                    return Ok(());
                }
                let mut tags = live.tags;
                // Every other tag stays as published, except that the flag the
                // relay would not publish now is left out, as in any other
                // kind:39000 it signs.
                crate::channel::withhold_unpublished_mentionable(&mut tags, mentionable_groups);
                // Where a new publication puts it: after `join_role`.
                let at = tags
                    .iter()
                    .position(|tag| tag.first().map(String::as_str) == Some("join_role"))
                    .map_or(tags.len(), |position| position + 1);
                tags.insert(at, vec![COMMUNITY_TAG.to_owned(), community.to_string()]);
                let tags = tags
                    .into_iter()
                    .map(Tag::parse)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| DbError::InvalidData(format!("stored tag does not parse: {e}")))?;
                // One second past the live event, so the replacement never
                // loses a same-second tiebreak (NIP-16).
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let created_at = (live.created_at + 1).max(now);
                let event = EventBuilder::new(Kind::Custom(GROUP_METADATA_KIND), live.content)
                    .tags(tags)
                    .custom_created_at(nostr::Timestamp::from(created_at))
                    .sign_with_keys(&keys)
                    .map_err(|e| DbError::InvalidData(format!("failed to sign kind:39000: {e}")))?;
                // A duplicate id retires the old head before it fails to
                // insert, so keep a savepoint to restore it.
                sqlx::query("SAVEPOINT channel_metadata_community_tag")
                    .execute(writer.conn())
                    .await?;
                let (_, inserted) = crate::replaceable::replace_addressable_event_under_lock(
                    writer,
                    &event,
                    Some(channel_id),
                )
                .await?;
                let finish = if inserted {
                    "RELEASE SAVEPOINT channel_metadata_community_tag"
                } else {
                    "ROLLBACK TO SAVEPOINT channel_metadata_community_tag"
                };
                sqlx::query(finish).execute(writer.conn()).await?;
                Ok(())
            })
        })
        .await
    }
}

/// The condition that a live relay-signed kind:39000 `e` of a channel of
/// community `ch.community_id` lacks the `community` tag: the tag whose key
/// (position 0) is `community` and whose value (position 1) is the community,
/// not any array that merely contains the string, such as the `name` tag of a
/// channel called `community`.
macro_rules! untagged_metadata_exists {
    () => {
        "EXISTS (SELECT 1 FROM events e \
                 WHERE e.community_id = ch.community_id AND e.kind = 39000 AND e.pubkey = $1 \
                   AND e.channel_id = ch.id AND e.deleted_at IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM jsonb_array_elements(e.tags) AS tag(value) \
                                   WHERE tag.value ->> 0 = 'community' \
                                     AND tag.value ->> 1 = ch.community_id::text))"
    };
}

/// Up to `limit` live channels strictly after `after` and no later than
/// `through`, in key order, each with whether its kind:39000 lacks the tag.
async fn page_channels(
    conn: &mut PgConnection,
    relay_pubkey: &[u8],
    after: (Uuid, Uuid),
    through: (Uuid, Uuid),
    limit: i64,
) -> StepResult<Vec<(Uuid, Uuid, bool)>> {
    // scope-lint: fleet: a batch pages across communities and admits each one it repairs
    let page = sqlx::query_as(concat!(
        "SELECT ch.community_id, ch.id, ",
        untagged_metadata_exists!(),
        " FROM channels ch \
         WHERE (ch.community_id, ch.id) > ($2, $3) \
           AND (ch.community_id, ch.id) <= ($4, $5) \
           AND ch.deleted_at IS NULL \
         ORDER BY ch.community_id, ch.id LIMIT $6"
    ))
    .bind(relay_pubkey)
    .bind(after.0)
    .bind(after.1)
    .bind(through.0)
    .bind(through.1)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(page)
}

/// Live channels through `through`, of communities that admit writes, whose
/// kind:39000 lacks the tag.
async fn count_untagged(
    conn: &mut PgConnection,
    relay_pubkey: &[u8],
    through: (Uuid, Uuid),
) -> StepResult<i64> {
    // scope-lint: fleet: validation covers every community's channels
    let count = sqlx::query_scalar(concat!(
        "SELECT count(*) FROM channels ch \
         JOIN communities community ON community.id = ch.community_id \
         WHERE (ch.community_id, ch.id) <= ($2, $3) \
           AND ch.deleted_at IS NULL \
           AND community.deleted_at IS NULL AND community.deletion_state = 'active' \
           AND ",
        untagged_metadata_exists!()
    ))
    .bind(relay_pubkey)
    .bind(through.0)
    .bind(through.1)
    .fetch_one(conn)
    .await?;
    Ok(count)
}
