//! Who reads the kind:39000 of a private channel with a membership authority
//! (NIP-MA, "Who can read the list"), beyond its members.
//!
//! The authority signs the channel's lists, so it needs the channel's `t`, `P`
//! and `community` from that event, and it can always read it. The creator
//! reads it until the authority's first list, to check that the channel got
//! its authority, and may delete the channel until then. Neither need be a
//! member. Only the kind:39000 is granted: no other kind of the channel, and
//! no other channel.

use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::{Db, Scope};
use buzz_datastore_tracing::datastore_span;

/// The channels whose kind:39000 a user may read without reading the channel:
/// [`Db::group_metadata_channels`]. `$1` is the community, `$2` the user. A
/// reader's member-channel read selects the same arms with its memberships
/// (`channel_members::get_member_channels_read_at`), apart from them, so a
/// grant can never widen the reader's channels; the named access lookup
/// (`channel_members::get_named_access`) limits them to the channels it is
/// asked about.
///
/// Each branch seeks an index: the authority by the partial index on the
/// channels that name one, the creator by `idx_channels_created_by`. The
/// creator's branch is closed by any list the channel has accepted, from any
/// signer (a row of `membership_authority_lists`, a primary-key seek), so a
/// handoff to a key that has not published yet does not reopen it. It is also
/// closed by the channel's first list from its authority, which the channel
/// row records (`membership_authority_list_id`, never cleared: a list taken
/// down is still the first list). It names no table but `channels` and the
/// lists the channel keeps: this read is part of every reader's access lookup,
/// which must not wait on `events`.
pub(crate) const GROUP_METADATA_CHANNELS_SQL: &str = "SELECT c.id FROM channels c \
     WHERE c.community_id = $1 AND c.membership_authority = $2 \
       AND c.deleted_at IS NULL AND c.visibility::text <> 'open' \
     UNION \
     SELECT c.id FROM channels c \
     WHERE c.community_id = $1 AND c.created_by = $2 \
       AND c.membership_authority IS NOT NULL \
       AND c.deleted_at IS NULL AND c.visibility::text <> 'open' \
       AND c.membership_authority_list_id IS NULL \
       AND NOT EXISTS (SELECT 1 FROM membership_authority_lists k \
                       WHERE k.community_id = c.community_id AND k.channel_id = c.id)";

/// Which of the candidates ($3) may read the kind:39000 of channel $2 in
/// community $1 without being members: [`Db::group_metadata_readers`]. The
/// same rule as [`GROUP_METADATA_CHANNELS_SQL`], for one channel.
const GROUP_METADATA_READERS_SQL: &str = "SELECT k.key FROM unnest($3::bytea[]) AS k(key) \
     WHERE EXISTS (SELECT 1 FROM channels c \
                   WHERE c.community_id = $1 AND c.id = $2 \
                     AND c.deleted_at IS NULL AND c.visibility::text <> 'open' \
                     AND (c.membership_authority = k.key \
                          OR (c.created_by = k.key AND c.membership_authority IS NOT NULL \
                              AND c.membership_authority_list_id IS NULL \
                              AND NOT EXISTS (SELECT 1 FROM membership_authority_lists h \
                                              WHERE h.community_id = c.community_id \
                                                AND h.channel_id = c.id))))";

/// Whether `$3` created channel `$2` of community `$1`, which names an
/// authority that has signed no list for it: [`Db::creator_may_delete_authority_channel`].
/// The same "no list yet" test as the metadata grant above: no list the
/// channel accepted from any signer (an upgrade list is the creator's own, and
/// a handoff's key may not have published), and none the authority signed, so
/// a list taken down is still the first list.
const CREATOR_MAY_DELETE_SQL: &str = "SELECT EXISTS (SELECT 1 FROM channels c \
     WHERE c.community_id = $1 AND c.id = $2 AND c.created_by = $3 \
       AND c.membership_authority IS NOT NULL AND c.deleted_at IS NULL \
       AND c.membership_authority_list_id IS NULL \
       AND NOT EXISTS (SELECT 1 FROM membership_authority_lists k \
                       WHERE k.community_id = c.community_id AND k.channel_id = c.id))";

impl Db {
    /// Whether `creator` may delete the channel (NIP-MA): it created a channel
    /// that names a membership authority, and the authority has signed no
    /// list for it. Nobody is an owner before the first list, so without this
    /// a channel whose authority never publishes could never be deleted.
    /// Once a list exists (taken down or not) only its owners can.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "creator_may_delete_authority_channel", system = "postgresql")]
    pub async fn creator_may_delete_authority_channel(
        &self,
        scope: Scope,
        creator: &[u8],
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        Ok(sqlx::query_scalar(CREATOR_MAY_DELETE_SQL)
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(creator)
            .fetch_one(&self.pool)
            .await?)
    }

    /// The channels whose kind:39000 `user` may read without reading the
    /// channel (NIP-MA), in one query: a private channel that names `user` as
    /// its authority, and one `user` created while its authority has signed
    /// no list for it. A channel `user` reads as a member or as a reader of an
    /// open channel is not listed here.
    ///
    /// Scope: [`Scope::User`].
    #[datastore_span(name = "group_metadata_channels", system = "postgresql")]
    pub async fn group_metadata_channels(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let Scope::User(community_id, user) = &scope else {
            return Err(DbError::InvalidData(
                "group_metadata_channels needs a user scope".into(),
            ));
        };
        Ok(sqlx::query_scalar(GROUP_METADATA_CHANNELS_SQL)
            .bind(community_id.as_uuid())
            .bind(user.to_bytes().as_slice())
            .fetch_all(&self.pool)
            .await?)
    }

    /// Which of `candidates` (keys that are not members of the channel) may
    /// read its kind:39000 (see [`Db::group_metadata_channels`]), for live
    /// delivery.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "group_metadata_readers", system = "postgresql")]
    pub async fn group_metadata_readers(
        &self,
        scope: Scope,
        candidates: &[Vec<u8>],
    ) -> Result<Vec<Vec<u8>>> {
        let (community_id, channel_id) = scope.channel_key()?;
        Ok(sqlx::query_scalar(GROUP_METADATA_READERS_SQL)
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(candidates)
            .fetch_all(&self.pool)
            .await?)
    }
}
