//! Channel membership and roster persistence.
//!
//! Membership mutations share one advisory-lock namespace. Relay-authored
//! roster snapshots hold that same lock through replacement publication.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::channel::{row_to_channel_record, ChannelRecord};
use crate::error::{DbError, Result};
use crate::store::authority_metadata::GROUP_METADATA_CHANNELS_SQL;
use crate::store::membership_authority::MEMBER_LIST_GRANTS_SQL;
use crate::{CommunityTx, Db, ReadAt, Scope};
use buzz_core::{
    kind::{KIND_NIP29_GROUP_ADMINS, KIND_NIP29_GROUP_MEMBERS},
    nip_fi::CommunityPolicy,
    CommunityId, StoredEvent,
};
use buzz_datastore_tracing::datastore_span;

pub use buzz_core::channel::MemberRole;

/// `(pubkey, channel_id)` membership rows.
pub type PubkeyChannels = Vec<(Vec<u8>, Uuid)>;

/// A channel membership row as returned from the database.
#[derive(Debug, Clone)]
pub struct MemberRecord {
    /// The channel this membership belongs to.
    pub channel_id: Uuid,
    /// Compressed public key bytes of the member.
    pub pubkey: Vec<u8>,
    /// Role string (e.g. `"owner"`, `"member"`, `"bot"`).
    pub role: String,
    /// When the member joined.
    pub joined_at: DateTime<Utc>,
    /// Who invited this member, if applicable.
    pub invited_by: Option<Vec<u8>>,
    /// When the member was removed, if applicable.
    pub removed_at: Option<DateTime<Utc>>,
}

/// A conditional role change for an existing Solo member.
pub struct SoloMemberRoleChange {
    /// The member whose role is being edited.
    pub target: nostr::PublicKey,
    /// The active role the signer saw when confirming.
    pub expected_role: MemberRole,
    /// The requested access (admin, participating, or viewing only).
    pub role: MemberRole,
}

/// Namespace for the per-channel membership advisory lock. Serializes the
/// role-authorization + last-owner-count + write sequences in [`add_member`]
/// and [`remove_member`] against each other.
///
/// Both functions read an owner COUNT and then write a *different* row than the
/// one they counted, so `READ COMMITTED` snapshot isolation alone permits two
/// concurrent demotions (or a demotion racing a removal) to each observe two
/// owners, each pass, and together leave zero — the exact governance loss the
/// guards exist to prevent. An advisory key rather than `SELECT ... FOR UPDATE`
/// on the channel row, so a removal, which takes only this key, does not
/// serialize against the row's writers that leave admission alone
/// (`set_topic`, `set_canvas`, the TTL transition). Admissions also lock the
/// row, after this key (see [`lock_channel_for_member_put`]), because the row
/// is what orders an archive against them. Distinct key domain from
/// `buzz_channel_ttl:`.
const CHANNEL_MEMBERSHIP_LOCK_NAMESPACE: &str = "buzz_channel_membership:";

/// Take the per-channel membership lock. MUST be the first statement in the
/// transaction that then reads roles/owner counts and writes membership, so the
/// whole check-then-write sequence is atomic against a concurrent one.
pub(crate) async fn acquire_channel_membership_lock(
    tx: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    take_channel_membership_lock(tx, community_id, channel_id, false).await
}

/// Take the per-channel membership lock in shared mode: a DM message holds it
/// while it reads and clears hides, so it never overlaps a hide (which takes
/// it exclusively) yet never waits on another message.
pub(crate) async fn acquire_channel_membership_lock_shared(
    tx: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    take_channel_membership_lock(tx, community_id, channel_id, true).await
}

async fn take_channel_membership_lock(
    tx: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    shared: bool,
) -> Result<()> {
    let sql = if shared {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
    } else {
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
    };
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::Membership,
        sqlx::query(sql)
            .bind(format!(
                "{CHANNEL_MEMBERSHIP_LOCK_NAMESPACE}{}:{}",
                community_id.as_uuid(),
                channel_id
            ))
            .execute(&mut *tx),
    )
    .await?;
    Ok(())
}

/// Check that a kind:39002 roster has canonical p tags and names exactly the
/// active members, each with its role.
/// The caller holds this channel's membership advisory lock on the admitted
/// transaction before calling. Every writer that changes the membership of an
/// existing channel takes that key before reading roles or changing rows
/// (channel creation inserts rows that no other transaction can see yet),
/// including both kick paths
/// (`execute_kick_with_marker` and `deploy_kick_member` in
/// relay_admin_actions.rs), so no removal can commit between this check and
/// the roster commit. The replacement writer takes replacement key ->
/// membership key -> old-head row locks.
///
/// On failure, DO raises the PostgreSQL error that migration 0032's retired
/// trigger raised, so callers see the same SQLSTATE and message.
pub(crate) async fn validate_channel_roster_snapshot(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    tags: &serde_json::Value,
) -> Result<()> {
    // scope-lint: roster: roster validation checks every member, writers included
    let verdict: i32 = sqlx::query_scalar(
        r#"
        SELECT CASE WHEN EXISTS (
            SELECT 1 FROM jsonb_array_elements($3::jsonb) AS roster_tag(tag_json)
            WHERE roster_tag.tag_json->>0 = 'p'
              AND (jsonb_array_length(roster_tag.tag_json) <> 4
                   OR COALESCE(roster_tag.tag_json->>1, '') !~ '^[0-9a-fA-F]{64}$'
                   OR roster_tag.tag_json->>2 <> ''
                   OR COALESCE(roster_tag.tag_json->>3, '')
                      NOT IN ('owner', 'admin', 'bot', 'member', 'guest', 'writer'))
        ) THEN 1
        WHEN
            (SELECT COALESCE(array_agg(encode(cm.pubkey, 'hex') || ':' || cm.role::text
                                        ORDER BY cm.pubkey), ARRAY[]::text[])
             FROM channel_members cm
             WHERE cm.community_id = $1 AND cm.channel_id = $2
               AND cm.removed_at IS NULL)
            IS DISTINCT FROM
            (SELECT COALESCE(array_agg(lower(roster_tag.tag_json->>1) || ':' ||
                                        (roster_tag.tag_json->>3)
                                        ORDER BY decode(roster_tag.tag_json->>1, 'hex')),
                             ARRAY[]::text[])
             FROM jsonb_array_elements($3::jsonb) AS roster_tag(tag_json)
             WHERE roster_tag.tag_json->>0 = 'p')
        THEN 2 ELSE 0 END
        "#,
    )
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .bind(tags)
    .fetch_one(tx.conn())
    .await?;
    // scope-lint: manual: the DO blocks only raise an error; they read no table
    match verdict {
        0 => return Ok(()),
        1 => sqlx::query(
            "DO $$ BEGIN RAISE EXCEPTION 'kind 39002 roster contains an invalid p tag' USING ERRCODE = '23514'; END $$",
        ),
        _ => sqlx::query(
            "DO $$ BEGIN RAISE EXCEPTION 'kind 39002 roster does not match canonical channel membership' USING ERRCODE = '23514'; END $$",
        ),
    }
    .execute(tx.conn())
    .await?;
    Err(DbError::InvalidData(
        "roster check did not reject invalid snapshot".into(),
    ))
}

/// Apply the roster fence to a general event writer. A caller that already
/// holds the membership key takes it again; PostgreSQL advisory locks are
/// reentrant for their current owner.
pub(crate) async fn guard_channel_roster_event(
    tx: &mut CommunityTx,
    kind: i32,
    channel_id: Option<Uuid>,
    tags: &serde_json::Value,
) -> Result<()> {
    if kind == 39002 {
        if let Some(channel_id) = channel_id {
            let community_id = tx.community();
            acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
            // The general writers store only the relay's own lists, and the
            // relay signs none for a channel with a membership authority.
            if authority_of(tx.conn(), community_id, channel_id)
                .await?
                .is_some()
            {
                return Err(DbError::AccessDenied(RELAY_SIGNED_LIST_REFUSAL.into()));
            }
            validate_channel_roster_snapshot(tx, channel_id, tags).await?;
        }
    }
    Ok(())
}

/// The refusal every membership writer returns for a channel that names a
/// membership authority (NIP-MA): only the authority's own list changes who
/// is in it.
fn authority_refusal() -> DbError {
    DbError::AccessDenied(buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY.to_owned())
}

/// Refuses, with [`DbError::AccessDenied`], a membership write to a channel
/// that names a membership authority. Called by every writer of
/// `channel_members` that does not already hold the channel row, on its own
/// transaction and under the membership lock, so the answer holds for the
/// write. A missing channel passes: each writer already handles it.
pub(crate) async fn refuse_authority_channel(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    if authority_of(conn, community_id, channel_id)
        .await?
        .is_some()
    {
        return Err(authority_refusal());
    }
    Ok(())
}

/// The membership authority a channel names, or `None` for an ordinary
/// channel and for a channel that does not exist.
async fn authority_of(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Option<Vec<u8>>> {
    let authority: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT membership_authority FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(conn)
    .await?;
    Ok(authority.flatten())
}

// ── Transaction-level membership helpers (for commit_participant_join) ────────

/// Proof that a caller-owned transaction holds the membership locks of a set
/// of channels. Only [`lock_channel_memberships_in_transaction`] makes one,
/// after it takes the locks on the transaction it borrows. The borrow binds
/// the locks to that transaction: the proof cannot be used with another
/// transaction or after its commit. Membership writes that compose with other
/// work on the caller's transaction (a huddle join) are methods on it, so
/// they cannot run without the lock.
pub struct ChannelMembershipLocks<'tx> {
    tx: &'tx mut CommunityTx,
    channels: Vec<Uuid>,
}

impl ChannelMembershipLocks<'_> {
    /// The locked transaction, for the other reads and writes of the caller's
    /// operation.
    pub fn tx(&mut self) -> &mut CommunityTx {
        self.tx
    }

    fn check_covers(&self, channel_id: Uuid) -> Result<()> {
        if self.channels.contains(&channel_id) {
            Ok(())
        } else {
            Err(DbError::InvalidData(
                "channel membership write is not covered by its lock".into(),
            ))
        }
    }

    /// Auto-add a member (for ephemeral-channel admission).
    ///
    /// Inserts or reactivates the membership row at `Member` role with the
    /// given `invited_by` (channel creator for huddle auto-add). Refuses a
    /// channel whose membership lock this proof does not hold.
    ///
    /// Used by `commit_participant_join` to atomically add membership and the
    /// `48101` event in a single transaction under a session effect permit.
    ///
    /// The channel must exist in the transaction's community; it is locked
    /// `FOR KEY SHARE` before the insert, and a missing channel returns
    /// [`DbError::NotFound`] without writing. The membership lock this proof
    /// holds is an advisory lock and does not guard the channel row.
    pub async fn insert_auto_membership(
        &mut self,
        channel_id: Uuid,
        pubkey: &[u8],
        invited_by: &[u8],
    ) -> Result<()> {
        self.check_covers(channel_id)?;
        let community_id = self.tx.community();
        crate::store::reference_check::require_channel(self.tx.conn(), community_id, channel_id)
            .await?;
        refuse_authority_channel(self.tx.conn(), community_id, channel_id).await?;
        sqlx::query(concat!(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
            VALUES ($1, $2, $3, 'member'::member_role, $4)
            ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET
                sync_modified_at = CASE WHEN channel_members.removed_at IS NOT NULL
                    OR (channel_members.role::text IS DISTINCT FROM EXCLUDED.role::text
                        AND 'writer' IN (channel_members.role::text, EXCLUDED.role::text))
                    THEN clock_timestamp() ELSE channel_members.sync_modified_at END,
                "#,
            "member_since = CASE WHEN channel_members.removed_at IS NOT NULL THEN clock_timestamp() ELSE channel_members.member_since END",
            r#",
                removed_at = NULL,
                removed_by = NULL,
                role = EXCLUDED.role
            "#,
        ))
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(pubkey)
        .bind(invited_by)
        .execute(self.tx.conn())
        .await?;
        Ok(())
    }
}

/// Take the membership lock of each distinct channel in UUID order on a
/// caller-owned transaction, and return the proof that holds them.
///
/// These locks come first in the channel lock order (membership, then TTL,
/// then the channel row; see `channel::lock_channel_for_settings_write`).
/// Take them before any other channel lock on `tx`.
pub async fn lock_channel_memberships_in_transaction<'tx>(
    tx: &'tx mut CommunityTx,
    channels: &[Uuid],
) -> Result<ChannelMembershipLocks<'tx>> {
    let community_id = tx.community();
    let mut channels = channels.to_vec();
    channels.sort_unstable();
    channels.dedup();
    for &channel_id in &channels {
        acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    }
    Ok(ChannelMembershipLocks { tx, channels })
}

/// Lock the channel row on a caller-owned transaction and return its
/// `archived_at` (`None` when the channel is not archived, or is soft-deleted).
///
/// A channel with no row in the transaction's community returns
/// [`DbError::ChannelNotFound`]: a join into a channel that was purged must not
/// proceed as if the channel were merely not archived. A soft-deleted channel
/// keeps its row, so it is not a missing parent and reads as not archived; the
/// callers' own checks refuse it.
///
/// The `FOR NO KEY UPDATE` row lock makes `archive_channel`'s
/// `UPDATE channels SET archived_at = NOW()` wait until the caller commits or
/// rolls back, so a join cannot commit into a channel archived concurrently.
/// `FOR UPDATE` would invert the lock order against a membership writer that
/// key-share locks `channels` after taking the advisory membership lock
/// ([`ChannelMembershipLocks::insert_auto_membership`]'s channel check);
/// `FOR NO KEY UPDATE` still
/// blocks archive (a non-key update) and a delete, but is compatible with
/// `KEY SHARE`. Re-reading under the lock is safe: the caller already holds it.
pub async fn lock_channel_archived_at_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Uuid,
) -> Result<Option<DateTime<Utc>>> {
    let community_id = tx.community();
    let row: Option<(Option<DateTime<Utc>>, bool)> = sqlx::query_as(
        "SELECT archived_at, deleted_at IS NOT NULL FROM channels \
         WHERE community_id = $1 AND id = $2 \
         FOR NO KEY UPDATE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    match row {
        None => Err(DbError::ChannelNotFound(channel_id)),
        Some((_, true)) => Ok(None),
        Some((archived_at, false)) => Ok(archived_at),
    }
}

/// Take the shared TTL lock of `channel_id` on a caller-owned transaction.
///
/// An event in an ephemeral channel refreshes the channel's TTL at commit,
/// which takes this lock and then updates the channel row. A transaction that
/// locks that row earlier takes this lock first, so the order stays
/// membership lock, TTL lock, row against a TTL change in `update_channel`.
/// The commit-time refresh takes the same lock again, which is a no-op.
pub async fn lock_channel_ttl_shared_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Uuid,
) -> Result<()> {
    let community_id = tx.community();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(crate::channel::channel_ttl_lock_key(
            community_id,
            channel_id,
        ))
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// The channel settings that decide whether a non-member may write.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ChannelWriteSettings {
    /// `"open"` or `"private"`.
    pub visibility: String,
    /// The stored `join_role`.
    pub join_role: String,
    /// Whether only owners and admins may add people.
    pub admin_adds: bool,
}

/// The live channel's [`ChannelWriteSettings`] on a caller-owned
/// transaction, or `None` when the channel is missing or deleted. These
/// settings change only under the channel's membership lock, so a caller
/// holding that lock reads the value that stays in force until it commits.
pub async fn channel_write_settings_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Uuid,
) -> Result<Option<ChannelWriteSettings>> {
    let community_id = tx.community();
    let settings = sqlx::query_as::<_, ChannelWriteSettings>(
        "SELECT visibility::text AS visibility, join_role, admin_adds FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    Ok(settings)
}

/// Check whether a pubkey is an active channel member with read authority on a
/// caller-owned transaction. A writer is not: see [`is_member`].
///
/// Runs the same query as `is_member` but within the caller's transaction so
/// the read is serialized with any concurrent membership writes on the same lock.
pub async fn is_member_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<bool> {
    let community_id = tx.community();
    let row = sqlx::query(
        "SELECT COUNT(*) as cnt FROM channel_members cm \
         JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
         WHERE cm.community_id = $1 AND cm.channel_id = $2 AND cm.pubkey = $3 AND cm.removed_at IS NULL \
           AND cm.role::text <> 'writer'",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_one(tx.conn())
    .await?;
    let cnt: i64 = row.try_get("cnt")?;
    Ok(cnt > 0)
}

/// Read a pubkey's active channel role on a caller-owned transaction, or
/// `None` when it is not an active member.
pub async fn active_role_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<Option<String>> {
    let community_id = tx.community();
    get_active_role_tx(tx.conn(), community_id, channel_id, pubkey).await
}

// ── End transaction-level helpers ─────────────────────────────────────────────

/// The immutable facts that every relay-signed group-state event
/// (kinds 39000–39002) publishes about its channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelIdentity {
    /// Channel type string (e.g. `"stream"`, `"forum"`, `"dm"`).
    pub channel_type: String,
    /// Labels, published as `t` tags after the channel type.
    pub labels: Vec<String>,
    /// Public key bytes of the channel creator (the kind:9007 signer).
    pub created_by: Vec<u8>,
}

/// A count and a digest of a roster's members: `p` tags or `channel_members`
/// rows, each as `<pubkey hex>:<role>` in pubkey order. Both sides are
/// computed by the same SQL shape, so equal digests mean the same members with
/// the same roles, and only the digests travel, never the rows.
/// See [`Db::relay_roster_checks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberDigest {
    /// How many members.
    pub count: i64,
    /// `md5` of the members in pubkey order.
    pub digest: String,
}

/// What a roster check compares for one channel: the identity tags the relay's
/// live kind:39002 carries and the digest of its `p` tags, against the
/// identity the channel has now and the digest of its active members.
/// See [`Db::relay_roster_checks`].
#[derive(Debug, Clone)]
pub struct RosterCheck {
    /// The channel's identity tags, as the roster publishes them.
    pub identity: ChannelIdentity,
    /// The relay's live list's tags other than its `p` tags.
    pub live_other_tags: Vec<Vec<String>>,
    /// The members the live list names.
    pub live_members: MemberDigest,
    /// The active members `channel_members` has.
    pub table_members: MemberDigest,
}

/// `md5('')`: the digest of a roster with no members.
pub const EMPTY_MEMBERS_DIGEST: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// Why the relay may not sign the member list of a channel with a membership
/// authority: only the authority's own list is the roster (NIP-MA).
const RELAY_SIGNED_LIST_REFUSAL: &str =
    "a channel with a membership authority has no relay-signed member list";

/// An active member roster captured while holding the channel's membership
/// serialization lock on one writer connection.
pub struct LockedMemberSnapshot {
    /// Canonical active members captured behind the lock.
    pub members: Vec<MemberRecord>,
    /// The channel's type, labels and creator, read on the same connection, so the
    /// roster carries the same identity tags as the channel's other
    /// group-state events. `None` when no channel row exists.
    pub identity: Option<ChannelIdentity>,
    /// The channel's membership authority (NIP-MA), read on the same
    /// connection. When set, the relay never signs the channel's member list:
    /// [`Self::replace_member_event`] refuses to store one.
    pub membership_authority: Option<Vec<u8>>,
    channel_id: Uuid,
    relay_pubkey: Vec<u8>,
    tx: CommunityTx,
}

impl LockedMemberSnapshot {
    /// The channel whose membership lock this guard holds.
    pub fn channel_id(&self) -> Uuid {
        self.channel_id
    }

    /// Return the `created_at` the relay's next member snapshot must pass: the
    /// newest live kind:39002 of the channel, of any signer, using this guard's
    /// existing connection. The relay's own lists are one order with the
    /// handoff lists a channel keeps from when it had an authority (NIP-MA):
    /// after a handoff to `none`, each relay list is dated past the handoff
    /// list, which may itself be dated ahead of the relay's clock.
    pub async fn latest_member_event_timestamp(&mut self) -> Result<Option<u64>> {
        let community_id = self.tx.community();
        let head = crate::membership_authority::newest_member_list(
            self.tx.conn(),
            community_id,
            self.channel_id,
            self.relay_pubkey.as_slice(),
        )
        .await?;
        Ok(head.map(|head| head.created_at))
    }

    /// The tags of the relay's live kind:39002 of this channel, read behind the
    /// lock, or `None` when it has none. A refresh compares them with the
    /// roster it would sign and leaves a list that already says so alone.
    pub async fn live_member_event_tags(&mut self) -> Result<Option<Vec<Vec<String>>>> {
        let community_id = self.tx.community();
        let tags: Option<String> = sqlx::query_scalar(
            "SELECT tags::text FROM events WHERE community_id = $1 AND kind = 39002 \
             AND pubkey = $2 AND channel_id = $3 AND deleted_at IS NULL \
             ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(community_id.as_uuid())
        .bind(self.relay_pubkey.as_slice())
        .bind(self.channel_id)
        .fetch_optional(self.tx.conn())
        .await?;
        tags.map(|tags| {
            serde_json::from_str::<Vec<Vec<String>>>(&tags)
                .map_err(|e| DbError::InvalidData(format!("stored tags are not tags: {e}")))
        })
        .transpose()
    }

    /// Replace the relay-authored member snapshot on this guard's existing
    /// connection. The membership lock therefore spans capture and replacement
    /// without a nested pool checkout.
    pub async fn replace_member_event(
        &mut self,
        event: &nostr::Event,
    ) -> Result<(buzz_core::StoredEvent, bool)> {
        let channel_id = self.channel_id;
        if self.membership_authority.is_some() {
            return Err(DbError::AccessDenied(RELAY_SIGNED_LIST_REFUSAL.into()));
        }
        if event.pubkey.to_bytes().as_slice() != self.relay_pubkey.as_slice()
            || crate::event::extract_d_tag(event) != Some(channel_id.to_string())
        {
            return Err(DbError::InvalidData(
                "member snapshot replacement does not match its locked coordinate".into(),
            ));
        }
        replace_member_list_on(&mut self.tx, channel_id, event).await
    }

    /// Commit the replacement and release the membership lock.
    pub async fn release(self) -> Result<()> {
        self.tx.commit().await?;
        Ok(())
    }
}

/// Store `event`, a kind:39002 member list of `channel_id`, as the channel's
/// current list on a transaction that holds the channel's replacement lock
/// for the event's signer and its membership lock. The caller checked who may
/// sign the list; this checks the rest of the roster rules.
///
/// The list must name exactly the active members and their roles
/// ([`validate_channel_roster_snapshot`]), so the caller writes the
/// membership first, on the same transaction. A list that does not beat the
/// stored head is returned as `(event, false)` and writes nothing. The
/// superseded head is deleted, not soft-deleted
/// ([`crate::replaceable::hard_deletes_superseded`]). The caller owns the
/// commit.
pub(crate) async fn replace_member_list_on(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    event: &nostr::Event,
) -> Result<(buzz_core::StoredEvent, bool)> {
    let community_id = tx.community();
    let kind = buzz_core::kind::event_kind_i32(event);
    if kind != 39002 {
        return Err(DbError::InvalidData(
            "member snapshot replacement requires kind 39002".into(),
        ));
    }
    let pubkey = event.pubkey.to_bytes();
    let created_at_secs = event.created_at.as_secs() as i64;
    let created_at = chrono::DateTime::from_timestamp(created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(created_at_secs))?;
    let (head_sql, supersede_sql) = crate::replaceable::replacement_sql(
        true,
        crate::replaceable::hard_deletes_superseded(kind),
    );
    // scope-lint: manual: replacement_sql head read: events WHERE community_id = $1 (replacement_scope!)
    let existing: Option<(chrono::DateTime<Utc>, Vec<u8>)> = sqlx::query_as(head_sql)
        .bind(community_id.as_uuid())
        .bind(kind)
        .bind(pubkey.as_slice())
        .bind(channel_id)
        .fetch_optional(tx.conn())
        .await?;
    let incoming_id = event.id.as_bytes().as_slice();
    if let Some((existing_ts, existing_id)) = existing {
        if created_at < existing_ts
            || (created_at == existing_ts && incoming_id >= existing_id.as_slice())
        {
            return Ok((
                buzz_core::StoredEvent::with_received_at(
                    event.clone(),
                    Utc::now(),
                    Some(channel_id),
                    false,
                ),
                false,
            ));
        }
    }
    let tags = serde_json::to_value(&event.tags)?;
    validate_channel_roster_snapshot(tx, channel_id, &tags).await?;
    crate::replica_fence::guard_event_created_at_floor(tx, created_at, Some(channel_id)).await?;
    // A superseded roster is deleted, not soft-deleted.
    // scope-lint: manual: replacement_sql supersede: events and event_mentions pin community_id = $1
    let retired = sqlx::query_as(supersede_sql)
        .bind(community_id.as_uuid())
        .bind(kind)
        .bind(pubkey.as_slice())
        .bind(channel_id)
        .fetch_all(tx.conn())
        .await?;
    crate::user_mentions::stage_removed(tx, &crate::user_mentions::removed_from_rows(retired))
        .await?;
    let received_at = Utc::now();
    let sig = event.sig.serialize();
    let inserted = sqlx::query("INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT DO NOTHING")
        .bind(community_id.as_uuid()).bind(event.id.as_bytes().as_slice())
        .bind(pubkey.as_slice()).bind(created_at).bind(kind).bind(tags)
        .bind(&event.content).bind(sig.as_slice()).bind(received_at).bind(channel_id)
        .bind(crate::event::extract_d_tag(event)).execute(tx.conn()).await?;
    if inserted.rows_affected() == 0 {
        return Err(DbError::InvalidData(
            "member snapshot event id already exists".into(),
        ));
    }
    crate::store::event_follow_up::after_admitted_insert(
        tx,
        event.id.as_bytes().as_slice(),
        created_at,
        kind,
        Some(channel_id),
    )
    .await?;
    crate::insert_mentions_in_transaction(tx, event, Some(channel_id)).await?;
    Ok((
        buzz_core::StoredEvent::with_received_at(
            event.clone(),
            received_at,
            Some(channel_id),
            true,
        ),
        true,
    ))
}

/// Capture all active members while holding the same per-channel lock used by
/// membership writers.
///
/// The returned guard must remain alive through publication. This prevents a
/// rolling relay from publishing an older roster after a concurrent add or
/// remove has committed and published newer membership state.
pub async fn lock_member_snapshot(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    relay_pubkey: &[u8],
) -> Result<LockedMemberSnapshot> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    // Match the canonical replacement writer's lock order: the replacement
    // key, then the membership key (`guard_channel_roster_event` takes it
    // again before the insert; advisory locks are reentrant).
    let members_kind = buzz_core::kind::KIND_NIP29_GROUP_MEMBERS as i32;
    let replacement_lock = crate::replaceable::event_replacement_lock_key(
        community_id,
        members_kind,
        relay_pubkey,
        Some(channel_id.as_bytes()),
    );
    crate::observability::observe_event_lock(
        crate::observability::LockType::Replacement,
        members_kind,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(replacement_lock)
            .execute(tx.conn()),
    )
    .await?;
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    let members = select_active_members(tx.conn(), community_id, channel_id).await?;
    let channel = sqlx::query_as::<_, (String, Vec<String>, Vec<u8>, Option<Vec<u8>>)>(
        "SELECT channel_type::text, labels, created_by, membership_authority FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    let (identity, membership_authority) = match channel {
        Some((channel_type, labels, created_by, membership_authority)) => (
            Some(ChannelIdentity {
                channel_type,
                labels,
                created_by,
            }),
            membership_authority,
        ),
        None => (None, None),
    };
    Ok(LockedMemberSnapshot {
        members,
        identity,
        membership_authority,
        channel_id,
        relay_pubkey: relay_pubkey.to_vec(),
        tx,
    })
}

/// Add a member to a channel.
///
/// The caller picks the role explicitly. See [`put_member`].
pub async fn add_member(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    role: MemberRole,
    invited_by: Option<&[u8]>,
) -> Result<MemberRecord> {
    put_member(
        pool,
        community_id,
        channel_id,
        pubkey,
        Some(role),
        invited_by,
    )
    .await
}

/// Add a member to a channel, or change an active member's role (kind:9000,
/// and the kind:9021 self-join).
///
/// `invited_by` is the actor; `None` means the target is adding themselves.
/// `requested` is `None` when the event has no `role` tag: an active member
/// then keeps their role, and a new member gets the channel's `join_role`.
///
/// This is the authority for every admission rule
/// ([`buzz_core::channel::decide_member_put`]), and for the last-owner rule.
/// The relay validator applies the same rules earlier only to give the client
/// a real error. Everything the decision reads — the channel's visibility,
/// `join_role` and `admin_adds`, and the actor's and target's active roles —
/// is read in one transaction after the channel's membership lock. A change
/// to any of those settings takes the same lock ([`crate::channel::update_channel`]), so
/// neither a membership write nor a setting change can slip between the
/// decision and the write.
///
/// An archived channel admits nobody new: a target who is not an active
/// member is refused with `AccessDenied` while `archived_at` is set. The
/// archive state is read under the channel row lock, which every archive
/// write needs too (see [`lock_channel_for_member_put`]).
///
/// There is no creator exception: channel creation installs the creator as
/// owner in the same transaction, so a creator without an active row was
/// removed and is admitted like anyone else.
pub async fn put_member(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    requested: Option<MemberRole>,
    invited_by: Option<&[u8]>,
) -> Result<MemberRecord> {
    let target = MemberPut { pubkey, requested };
    let mut results = put_members(pool, community_id, channel_id, &[target], invited_by).await?;
    results
        .pop()
        .expect("put_members returns one result per target")
        .map(|put| put.member)
}

/// One person a [`put_members`] call adds or changes.
#[derive(Debug, Clone, Copy)]
pub struct MemberPut<'a> {
    /// The person's 32-byte pubkey.
    pub pubkey: &'a [u8],
    /// The role asked for; `None` asks for no role change (see [`put_member`]).
    pub requested: Option<MemberRole>,
}

/// One [`put_members`] write, and the role the member held just before it.
#[derive(Debug, Clone)]
pub struct PutMemberResult {
    /// The membership row after the write.
    pub member: MemberRecord,
    /// The active role before the write; `None` when they were not an active
    /// member. Read under the same lock as the write.
    pub prior_role: Option<String>,
}

/// [`put_member`] for several people at once (kind:9000 naming several `p`
/// tags), in one transaction under one membership lock.
///
/// Each person is decided exactly as [`put_member`] would decide them, in
/// order, as though each had been its own write: a decision sees the roles
/// the earlier people in the call were given, and the last-owner rule counts
/// the owners they leave. The roles involved and the owner count are read once
/// and the writes go out as one upsert, so the round trips do not grow with
/// the number of people.
///
/// Returns one result per target, in order. A refused person
/// ([`DbError::AccessDenied`], or [`DbError::InvalidData`] for a malformed
/// pubkey) is not written and does not stop the others. The outer error means
/// nothing was written. A pubkey may appear only once.
pub async fn put_members(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    targets: &[MemberPut<'_>],
    invited_by: Option<&[u8]>,
) -> Result<Vec<Result<PutMemberResult>>> {
    check_distinct_targets(targets)?;
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;

    // First statements: serialize the whole decision / owner-count / upsert
    // sequence against concurrent membership writes and archives of this
    // channel.
    lock_channel_for_member_put(&mut tx, channel_id).await?;
    let actor = invited_by.map(|pubkey| MemberPutActor {
        pubkey,
        invite_refusals: None,
    });
    let results = put_members_on(&mut tx, channel_id, targets, actor).await?;
    tx.commit().await?;
    Ok(results)
}

/// Self-join `pubkey` to `channel_id` as [`put_member`] with no actor and no
/// requested role (so the channel's `join_role` applies), but only if
/// `pubkey` has never had a membership row in the channel, active or removed.
/// Returns `None`, writing nothing, when such a row exists.
///
/// The row is checked under the [`put_member`] locks, so a leave, a join or
/// another first join of the same person commits wholly before or after this
/// write: two sign-ins racing each other write once, and a leave that commits
/// first keeps the person out. A refusal (an archived or private channel) is
/// the [`put_member`] error.
pub async fn put_first_member(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<Option<MemberRecord>> {
    put_first_member_with_pending(pool, community_id, channel_id, pubkey, None).await
}

async fn put_first_member_with_pending(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    pending: Option<Uuid>,
) -> Result<Option<MemberRecord>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let admitted_at = if let Some(pending) = pending {
        // Fence removal/re-admission and completion against an older worker.
        // Keep this lock through the channel write, on the same connection.
        let current = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT created_at FROM relay_members \
             WHERE community_id = $1 AND pubkey = $2 AND auto_join_pending = $3 FOR SHARE",
        )
        .bind(community_id.as_uuid())
        .bind(hex::encode(pubkey))
        .bind(pending)
        .fetch_optional(tx.conn())
        .await?;
        let Some(created_at) = current else {
            tx.rollback().await?;
            return Ok(None);
        };
        Some(created_at)
    } else {
        None
    };
    lock_channel_for_member_put(&mut tx, channel_id).await?;
    let history: Option<(Option<DateTime<Utc>>,)> = sqlx::query_as(
        "SELECT removed_at FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;
    if let Some((removed_at,)) = history {
        // Ordinary first joins preserve all history. Recovery preserves a
        // leave from this admission, but fresh roster admissions retain the
        // original behavior of restoring earlier removed memberships.
        if admitted_at.is_none() || removed_at.is_none() || removed_at >= admitted_at {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    let target = MemberPut {
        pubkey,
        requested: None,
    };
    let put = put_members_on(&mut tx, channel_id, &[target], None)
        .await?
        .pop()
        .ok_or_else(|| DbError::InvalidData("membership put returned no result".to_string()))?;
    match put {
        Ok(put) => {
            tx.commit().await?;
            Ok(Some(put.member))
        }
        Err(refused) => {
            tx.rollback().await?;
            if pending.is_some() && matches!(refused, DbError::AccessDenied(_)) {
                Ok(None)
            } else {
                Err(refused)
            }
        }
    }
}

/// The result of [`Db::put_members_with_event`].
pub enum MemberPutEventWrite {
    /// The event was stored and at least one person was written. One result
    /// per target, in order, as from [`put_members`].
    Applied {
        /// The stored kind:9000 event.
        stored: buzz_core::StoredEvent,
        /// One result per target.
        results: Vec<Result<PutMemberResult>>,
    },
    /// The event was already stored. Nothing changed: its membership changes
    /// committed with it the first time.
    Duplicate(buzz_core::StoredEvent),
    /// Every person was refused, so nothing was stored. One error per target.
    Refused(Vec<DbError>),
}

/// Store a kind:9000 `event` and apply its [`put_members`] writes in one
/// transaction. If any write fails, nothing is stored, so the client can
/// resend the same event and have it applied.
///
/// The locks of [`put_members`] come first, so a second copy of the event
/// waits for the first and then finds it stored.
pub(crate) async fn put_members_with_event(
    db: &Db,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
    targets: &[MemberPut<'_>],
    thread_meta: Option<crate::event::ThreadMetadataParams<'_>>,
) -> Result<MemberPutEventWrite> {
    check_distinct_targets(targets)?;
    let mut tx = crate::begin_community_event_write_transaction(
        &db.pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(db.push_enqueue.clone());
    lock_channel_for_member_put(&mut tx, channel_id).await?;

    // The same writes as `Db::insert_event_with_thread_metadata`.
    let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
        &mut tx,
        event,
        Some(channel_id),
        thread_meta,
    )
    .await?;
    if !inserted {
        tx.rollback().await?;
        return Ok(MemberPutEventWrite::Duplicate(stored));
    }
    crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;

    let actor = event.pubkey.to_bytes();
    let keys: Vec<_> = targets
        .iter()
        .map(|target| target.pubkey.to_vec())
        .collect();
    let invite_refusals =
        channel_invite_refusals(&mut tx, &keys, &actor, db.nip_fi_community_policy).await?;
    let actor = MemberPutActor {
        pubkey: &actor,
        invite_refusals: Some(&invite_refusals),
    };
    let results = put_members_on(&mut tx, channel_id, targets, Some(actor)).await?;
    if results.iter().all(Result::is_err) {
        tx.rollback().await?;
        return Ok(MemberPutEventWrite::Refused(
            results.into_iter().filter_map(Result::err).collect(),
        ));
    }
    // The relay re-signs the channel's roster after the commit, best effort; a
    // failure is retried from this item, which commits with the membership.
    crate::membership_authority::queue_discovery_refresh(&mut tx, channel_id).await?;
    tx.commit().await?;
    Ok(MemberPutEventWrite::Applied { stored, results })
}

/// Take the locks of a [`put_members`] write on `tx`, in the channel lock
/// order (see `channel::lock_channel_for_settings_write`): the membership
/// lock, the shared TTL lock, then the channel row `FOR NO KEY UPDATE`.
///
/// The row lock is what orders the write against an archive. Every archive
/// and unarchive updates that row (`archive_channel`, a kind:9002 `archived`
/// tag, the TTL reaper's single UPDATE), and none of them takes the
/// membership lock. So an archive either commits before [`put_members_on`]
/// reads `archived_at`, or waits until this write commits.
pub(crate) async fn lock_channel_for_member_put(
    tx: &mut CommunityTx,
    channel_id: Uuid,
) -> Result<()> {
    let community_id = tx.community();
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    lock_channel_ttl_shared_in_transaction(tx, channel_id).await?;
    lock_channel_archived_at_in_transaction(tx, channel_id).await?;
    Ok(())
}

fn check_distinct_targets(targets: &[MemberPut<'_>]) -> Result<()> {
    let mut seen = std::collections::HashSet::with_capacity(targets.len());
    match targets.iter().find(|t| !seen.insert(t.pubkey)) {
        Some(dup) => Err(DbError::InvalidData(format!(
            "pubkey {} appears more than once",
            hex::encode(dup.pubkey)
        ))),
        None => Ok(()),
    }
}

// Under `owner_only`, the recorded NIP-OA owner and the owners, admins and
// members of the active admin group's roster may place the agent through
// kind:9000 invites and kind:9007 initial membership.
pub(super) async fn channel_invite_refusals(
    tx: &mut CommunityTx,
    targets: &[Vec<u8>],
    actor: &[u8],
    nip_fi_policy: CommunityPolicy,
) -> Result<HashMap<Vec<u8>, &'static str>> {
    if targets.iter().all(|target| target == actor) {
        return Ok(HashMap::new());
    }
    let community = tx.community();
    let policies: Vec<(Vec<u8>, String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT pubkey, channel_add_policy::text, agent_owner_pubkey FROM users \
         WHERE community_id = $1 AND pubkey = ANY($2) AND pubkey <> $3 \
           AND channel_add_policy <> 'anyone' \
         ORDER BY pubkey FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(targets)
    .bind(actor)
    .fetch_all(tx.conn())
    .await?;
    let mut refusals = HashMap::new();
    let mut needs_delegation = Vec::new();
    for (agent, policy, owner) in policies {
        match (policy.as_str(), owner.as_deref()) {
            ("nobody", _) => {
                refusals.insert(
                    agent,
                    "policy:nobody — this agent has disabled external channel additions",
                );
            }
            ("owner_only", None) => {
                refusals.insert(agent, "policy:owner_only — agent has no owner set");
            }
            ("owner_only", Some(owner)) if owner != actor => needs_delegation.push(agent),
            _ => {}
        }
    }
    let delegated =
        crate::agent_grant::lock_agent_admin_grants(tx, actor, &needs_delegation, nip_fi_policy)
            .await?;
    refusals.extend(
        needs_delegation
            .into_iter()
            .filter(|agent| !delegated.contains(agent))
            .map(|agent| {
                (
                    agent,
                    "policy:owner_only — only the agent owner or an admin delegate can add this agent",
                )
            }),
    );
    Ok(refusals)
}

#[derive(Clone, Copy)]
struct MemberPutActor<'a> {
    pubkey: &'a [u8],
    invite_refusals: Option<&'a HashMap<Vec<u8>, &'static str>>,
}

/// The decisions and upsert of [`put_members`], on a transaction that holds
/// `channel_id`'s [`lock_channel_for_member_put`] locks. The caller owns the
/// commit.
async fn put_members_on(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    targets: &[MemberPut<'_>],
    invitation: Option<MemberPutActor<'_>>,
) -> Result<Vec<Result<PutMemberResult>>> {
    let invited_by = invitation.map(|actor| actor.pubkey);
    let invite_refusals = invitation.and_then(|actor| actor.invite_refusals);
    let community_id = tx.community();
    let channel = get_channel_tx(tx.conn(), community_id, channel_id).await?;
    let archived = channel.archived_at.is_some();
    let private = channel.visibility == "private";
    let join_role = buzz_core::channel::ChannelJoinRole::parse_fail_closed(&channel.join_role);
    let admin_adds = channel.admin_adds;
    // Only the authority's own list changes who is in such a channel: every
    // target is refused and nothing is written.
    if channel.membership_authority.is_some() {
        return Ok(targets.iter().map(|_| Err(authority_refusal())).collect());
    }

    // Active roles of everyone the decisions read: the targets and the actor.
    let mut involved: Vec<Vec<u8>> = targets.iter().map(|t| t.pubkey.to_vec()).collect();
    if let Some(actor) = invited_by {
        involved.push(actor.to_vec());
    }
    // scope-lint: roster: role changes read the current role of any member, writers included
    let mut roles: std::collections::HashMap<Vec<u8>, String> = sqlx::query(
        "SELECT pubkey, role::text AS role FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = ANY($3) AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(&involved)
    .fetch_all(tx.conn())
    .await?
    .into_iter()
    .map(|row| Ok((row.try_get("pubkey")?, row.try_get("role")?)))
    .collect::<Result<_>>()?;

    // Owners gained (+) or lost (-) by the decisions so far, against the count
    // before this call, which is read only if a demotion needs it.
    let mut owner_delta: i64 = 0;
    let mut owners_before: Option<i64> = None;

    let mut decided: Vec<Result<(Option<String>, MemberRole)>> = Vec::with_capacity(targets.len());
    for target in targets {
        if target.pubkey.len() != 32 {
            decided.push(Err(DbError::InvalidData(format!(
                "pubkey must be 32 bytes, got {}",
                target.pubkey.len()
            ))));
            continue;
        }
        let actor = invited_by.unwrap_or(target.pubkey);
        let current_role = roles.get(target.pubkey).cloned();
        if archived && current_role.is_none() {
            decided.push(Err(DbError::AccessDenied(
                "channel is archived".to_string(),
            )));
            continue;
        }
        let actor_role: Option<MemberRole> = roles
            .get(actor)
            .map(|r| {
                r.parse()
                    .map_err(|_| DbError::InvalidData(format!("invalid role in database: {r}")))
            })
            .transpose()?;

        let effective_role =
            match buzz_core::channel::decide_member_put(buzz_core::channel::MemberPut {
                private,
                join_role,
                admin_adds,
                actor_role,
                target_is_actor: actor == target.pubkey,
                target_role: current_role.as_deref(),
                requested: target.requested,
            }) {
                Ok(role) => role,
                Err(denial) => {
                    decided.push(Err(DbError::AccessDenied(
                        member_put_denial_message(denial).to_string(),
                    )));
                    continue;
                }
            };

        if let Some(reason) = invite_refusals.and_then(|refusals| refusals.get(target.pubkey)) {
            decided.push(Err(DbError::AccessDenied((*reason).into())));
            continue;
        }
        let was_owner = current_role.as_deref() == Some("owner");
        let is_owner = effective_role == MemberRole::Owner;
        // Defense-in-depth, mirroring `remove_member`: a demotion must not
        // strip the channel of its last owner, which would leave nobody able
        // to moderate, edit metadata, or re-grant ownership.
        if was_owner && !is_owner {
            let before = match owners_before {
                Some(count) => count,
                None => {
                    let row = sqlx::query(
                        "SELECT COUNT(*) as cnt FROM channel_members \
                         WHERE community_id = $1 AND channel_id = $2 AND role = 'owner' AND removed_at IS NULL",
                    )
                    .bind(community_id.as_uuid())
                    .bind(channel_id)
                    .fetch_one(tx.conn())
                    .await?;
                    let count: i64 = row.try_get("cnt")?;
                    *owners_before.insert(count)
                }
            };
            if before + owner_delta <= 1 {
                decided.push(Err(DbError::AccessDenied(
                    "cannot demote the last owner — transfer ownership first".to_string(),
                )));
                continue;
            }
            owner_delta -= 1;
        } else if is_owner && !was_owner {
            owner_delta += 1;
        }

        roles.insert(target.pubkey.to_vec(), effective_role.as_str().to_string());
        decided.push(Ok((current_role, effective_role)));
    }

    let (write_keys, write_roles): (Vec<Vec<u8>>, Vec<&str>) = targets
        .iter()
        .zip(&decided)
        .filter_map(|(target, decision)| {
            let (_, role) = decision.as_ref().ok()?;
            Some((target.pubkey.to_vec(), role.as_str()))
        })
        .unzip();
    let mut written: std::collections::HashMap<Vec<u8>, MemberRecord> =
        std::collections::HashMap::with_capacity(write_keys.len());
    if !write_keys.is_empty() {
        for member in
            upsert_member_roles(tx, channel_id, &write_keys, &write_roles, invited_by).await?
        {
            written.insert(member.pubkey.clone(), member);
        }
    }

    Ok(targets
        .iter()
        .zip(decided)
        .map(|(target, decision)| {
            let (prior_role, _) = decision?;
            let member = written.remove(target.pubkey).ok_or_else(|| {
                DbError::InvalidData("membership upsert returned no row".to_string())
            })?;
            Ok(PutMemberResult { member, prior_role })
        })
        .collect())
}

/// The upsert behind every write that adds people or changes their roles:
/// upsert `keys` into `channel_id` with the matching `roles`, on a
/// transaction that already holds [`lock_channel_for_member_put`]. The caller
/// has decided every write; this only stores it. A removed row comes back to
/// life and its `member_since` is restamped (the writing side of
/// `member_start_sql!`); `sync_modified_at` moves only when a client's view of
/// the row changes (a return, or a change to or from `writer`).
pub(super) async fn upsert_member_roles(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    keys: &[Vec<u8>],
    roles: &[&str],
    invited_by: Option<&[u8]>,
) -> Result<Vec<MemberRecord>> {
    let community_id = tx.community();
    let rows = sqlx::query(
        r#"
        INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
        SELECT $1, $2, t.pubkey, t.role::member_role, $5
        FROM UNNEST($3::bytea[], $4::text[]) AS t(pubkey, role)
        ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET
            sync_modified_at = CASE WHEN channel_members.removed_at IS NOT NULL
                OR (channel_members.role::text IS DISTINCT FROM EXCLUDED.role::text
                    AND 'writer' IN (channel_members.role::text, EXCLUDED.role::text))
                THEN clock_timestamp() ELSE channel_members.sync_modified_at END,
            member_since = CASE WHEN channel_members.removed_at IS NOT NULL
                THEN clock_timestamp() ELSE channel_members.member_since END,
            removed_at = NULL,
            removed_by = NULL,
            removed_by_event = NULL,
            role = EXCLUDED.role
        RETURNING channel_id, pubkey, role::text AS role, joined_at, invited_by, removed_at
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(keys)
    .bind(roles)
    .bind(invited_by)
    .fetch_all(tx.conn())
    .await?;
    rows.into_iter().map(row_to_member_record).collect()
}

/// The client-visible reason for a [`buzz_core::channel::MemberPutDenial`].
fn member_put_denial_message(denial: buzz_core::channel::MemberPutDenial) -> &'static str {
    use buzz_core::channel::MemberPutDenial as D;
    match denial {
        D::NotAMember => "private channel requires an invite from an active member",
        D::ElevatedRoleGrant => "only owners/admins may grant elevated roles",
        D::WriterGrant => "only owners/admins may grant the writer role",
        D::OwnershipChange => "only owners may grant ownership or change an owner's role",
        D::GuestCannotAdd => "only members can add people in this channel",
        D::SelfJoinAboveJoinRole => {
            "joining this channel gives the guest role; ask a member to make you a member"
        }
        D::RoleChange => "only owners/admins may change an active member's role",
        D::AdminOnlyAdds => "only owners and admins can add people to this channel",
    }
}

/// Remove a member from a channel (soft delete).
///
/// `actor_pubkey` must be an active owner/admin, the agent's owner, a person
/// removing an agent from a DM, or the member removing themselves. Only a
/// channel owner, or an admin or member who is the target agent's verified
/// owner, may remove another channel owner. When that agent is the last owner,
/// its owner is made owner in the same transaction.
///
/// Returns `Err(DbError::MemberNotFound)` if the target is not an active member.
///
/// The per-channel membership lock is the transaction's first statement, so the
/// actor's role check, the last-owner count, and the UPDATE are all serialized
/// against concurrent membership writes — otherwise a concurrent demotion of the
/// actor could commit after their role was read and this removal would proceed on
/// a stale elevated role.
///
/// The `removal_authority` lookup deliberately runs *before* the
/// transaction opens: it borrows a second connection from `pool`, and issuing
/// it while holding the lock could deadlock against ourselves on a small pool.
/// That is safe because a channel's type never changes and
/// `agent_owner_pubkey` is immutable once set — [`crate::user::set_agent_owner`]
/// only updates it when it `IS NULL` (first-mint-wins), so the answer cannot
/// change under us in a way that needs serialization. The target's owner role
/// read alongside it is only a hint that chooses the locks; it is re-read
/// under them.
pub async fn remove_member(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    actor_pubkey: &[u8],
) -> Result<()> {
    let is_self_remove = pubkey == actor_pubkey;

    // Ownership is immutable and the target-role hint is re-read under the
    // lock; neither may be queried while holding it (second pool connection).
    // Resolved up front so every *mutable* authorization read can sit behind
    // the serialization point below.
    let authority = if is_self_remove {
        RemovalAuthority::default()
    } else {
        removal_authority(pool, community_id, channel_id, pubkey, actor_pubkey).await?
    };

    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;

    lock_owner_removal_admission(&mut tx, authority).await?;
    // Serialize the actor-role check, the last-owner count and the UPDATE
    // against concurrent membership writes on this channel (same key as
    // `add_member`).
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;

    remove_member_on(&mut tx, channel_id, pubkey, actor_pubkey, authority).await?;
    tx.commit().await?;
    Ok(())
}

/// What a member who is neither owner nor admin may still remove.
#[derive(Clone, Copy, Default)]
struct RemovalAuthority {
    /// The actor is the target agent's verified owner, which also lets an
    /// admin or member remove it when it holds the owner role.
    owns_agent: bool,
    /// The actor may remove the target as a non-owner member: they own the
    /// agent, hold an admin delegation for it, or are a person removing an
    /// agent from a DM.
    may_remove: bool,
    /// The target held the owner role when authority was read: only then
    /// does the removal take the community fence and admission.
    target_owner: bool,
}

impl RemovalAuthority {
    /// An owner's removal of their owner-role agent, which takes the extra
    /// locks and checks the signer's standing under them.
    fn owner_target(self) -> bool {
        self.owns_agent && self.target_owner
    }
}

/// An agent's owner may remove it even as a channel owner, so neither a ban
/// nor a relay-seat revocation of the owner may commit while that removal
/// decides. Take the community fence, then invitation admission (which bans
/// take exclusively), both shared, before the membership lock.
async fn lock_owner_removal_admission(
    tx: &mut CommunityTx,
    authority: RemovalAuthority,
) -> Result<()> {
    if authority.owner_target() {
        let community = tx.community();
        crate::governance::fence_community_shared(tx, community).await?;
        crate::relay_invite::lock_admission_shared(tx.conn(), community).await?;
    }
    Ok(())
}

/// Read before the lock: a channel's type and a target's agent ownership
/// never change, and an actor who is a person can only later become an
/// agent, which is the same as this removal landing first.
async fn removal_authority(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    actor_pubkey: &[u8],
) -> Result<RemovalAuthority> {
    let (owns_agent, target_owner) = crate::user::agent_ownership_and_owner_role(
        pool,
        community_id,
        channel_id,
        pubkey,
        actor_pubkey,
    )
    .await?;
    let may_remove = owns_agent
        || crate::user::may_remove_agent_from_dm(
            pool,
            community_id,
            channel_id,
            pubkey,
            actor_pubkey,
        )
        .await?;
    Ok(RemovalAuthority {
        owns_agent,
        may_remove,
        target_owner,
    })
}

/// The signer holds a relay seat, or neither the deployment nor the
/// community requires one.
async fn signer_holds_required_seat(tx: &mut CommunityTx, signer: &[u8]) -> Result<bool> {
    let community = tx.community();
    Ok(sqlx::query_scalar(
        "SELECT NOT (co.require_relay_membership \
                     OR current_setting('buzz.require_relay_membership', true) IS NOT DISTINCT FROM 'on') \
           OR EXISTS (SELECT 1 FROM relay_members rm WHERE rm.community_id = $1 \
             AND rm.pubkey = encode($2, 'hex')) \
         FROM communities co WHERE co.id = $1",
    )
    .bind(community.as_uuid())
    .bind(signer)
    .fetch_one(tx.conn())
    .await?)
}

async fn delegated_channel_removal(
    tx: &mut CommunityTx,
    agent: &[u8],
    actor: &[u8],
    nip_fi_policy: CommunityPolicy,
) -> Result<bool> {
    let (community, channel_id) = Scope::from(tx.scope()).channel_key()?;
    if get_channel_tx(tx.conn(), community, channel_id)
        .await?
        .channel_type
        == "dm"
    {
        return Ok(false);
    }
    let grants =
        crate::agent_grant::lock_agent_admin_grants(tx, actor, &[agent.to_vec()], nip_fi_policy)
            .await?;
    Ok(grants.contains(agent))
}

/// Apply a removal on an admitted transaction holding the membership lock.
async fn remove_member_on(
    tx: &mut CommunityTx,
    channel_id: Uuid,
    pubkey: &[u8],
    actor_pubkey: &[u8],
    authority: RemovalAuthority,
) -> Result<()> {
    let community_id = tx.community();
    refuse_authority_channel(tx.conn(), community_id, channel_id).await?;
    let is_self_remove = pubkey == actor_pubkey;
    let target_role = get_active_role_tx(tx.conn(), community_id, channel_id, pubkey).await?;
    if !is_self_remove {
        let actor_role_str = get_active_role_tx(tx.conn(), community_id, channel_id, actor_pubkey)
            .await?
            .ok_or_else(|| DbError::AccessDenied("actor is not an active member".to_string()))?;
        let actor_role: MemberRole = actor_role_str.parse().map_err(|_| {
            DbError::InvalidData(format!("invalid role in database: {actor_role_str}"))
        })?;
        if actor_role == MemberRole::Writer {
            // Removing someone else is not a poster's write, even for an
            // agent's owner. A writer may only leave.
            return Err(DbError::AccessDenied(
                "a writer may not remove other members".to_string(),
            ));
        }
        // An agent's verified owner who is a full member or admin may remove
        // it even when it holds the owner role; an admin delegate may not.
        if target_role.as_deref() == Some("owner")
            && actor_role != MemberRole::Owner
            && !(authority.owns_agent
                && matches!(actor_role, MemberRole::Admin | MemberRole::Member))
        {
            return Err(DbError::AccessDenied(
                "only owners may remove another owner".to_string(),
            ));
        }
        if target_role.as_deref() == Some("owner") && authority.owns_agent {
            // The agent became an owner after authority was read, so this
            // removal holds none of the locks below; refuse rather than take
            // them out of order.
            if !authority.target_owner {
                return Err(DbError::AccessDenied(
                    "the agent's role changed; retry the removal".to_string(),
                ));
            }
            // The fence and admission are held shared (see
            // `lock_owner_removal_admission`), so these reads are current.
            let restriction =
                crate::moderation::restriction_state_on(tx.conn(), community_id, actor_pubkey)
                    .await?;
            if restriction.banned
                || restriction
                    .muted_until
                    .is_some_and(|until| until > chrono::Utc::now())
            {
                return Err(DbError::SignerRestricted(restriction));
            }
            if !signer_holds_required_seat(tx, actor_pubkey).await? {
                return Err(DbError::SignerSeatRequired);
            }
        }
        if !actor_role.is_elevated() && !authority.may_remove {
            return Err(DbError::AccessDenied(
                "only owners/admins, the agent's owner, or a person removing an agent from a DM may remove other members".to_string(),
            ));
        }
    }

    // Defense-in-depth: prevent removing the last owner regardless of caller.
    // Callers (REST handlers, NIP-29 handlers) also check this, but the DB
    // layer enforces it as the final safety net.
    if target_role.as_deref() == Some("owner") {
        let row = sqlx::query(
            "SELECT COUNT(*) as cnt FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND role = 'owner' AND removed_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .fetch_one(tx.conn())
        .await?;
        let owner_count: i64 = row.try_get("cnt")?;
        if owner_count <= 1 {
            if is_self_remove {
                return Err(DbError::AccessDenied(
                    "cannot remove the last owner — transfer ownership first".to_string(),
                ));
            }
            // Reaching here as a non-owner means the actor owns this
            // last-owner agent: they become the owner before it leaves.
            sqlx::query(
                "UPDATE channel_members SET role = 'owner' \
                 WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
            )
            .bind(community_id.as_uuid())
            .bind(channel_id)
            .bind(actor_pubkey)
            .execute(tx.conn())
            .await?;
        }
    }

    // scope-lint: roster: removal applies to any active member, writers included
    let result = sqlx::query(
        r#"
        UPDATE channel_members
        SET removed_at = clock_timestamp(), sync_modified_at = clock_timestamp(), removed_by = $1
        WHERE community_id = $2 AND channel_id = $3 AND pubkey = $4 AND removed_at IS NULL
        "#,
    )
    .bind(actor_pubkey)
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .execute(tx.conn())
    .await?;

    if result.rows_affected() == 0 {
        return Err(DbError::MemberNotFound(channel_id));
    }
    crate::dm::release_dm_identity(tx.conn(), community_id, channel_id, pubkey).await?;

    Ok(())
}

/// Returns `true` if the given pubkey is an active member of the channel with
/// read authority.
///
/// This is the one definition of "is a member" for every read, fan-out and
/// notification decision, and so are the other membership readers below
/// ([`get_active_membership_ids_read_at`], [`membership_pairs`],
/// [`active_members_up_to`],
/// [`get_member_channels_read_at`], [`get_readable_named_only_channels`],
/// [`get_accessible_channels`]): a `writer` row is active and counts for write
/// authority (see [`get_member_role`]) but never for read authority. A writer
/// reads only what a non-member reads in an open channel.
pub async fn is_member(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<bool> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let row = sqlx::query(
        "SELECT COUNT(*) as cnt FROM channel_members cm \
         JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
         WHERE cm.community_id = $1 AND cm.channel_id = $2 AND cm.pubkey = $3 AND cm.removed_at IS NULL \
           AND cm.role::text <> 'writer'",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_one(&mut *connection)
    .await?;
    let cnt: i64 = row.try_get("cnt")?;
    Ok(cnt > 0)
}

/// Up to `limit` channel IDs for which [`is_member`] is true (never a channel the
/// pubkey is only a writer in), with the read's connection
/// checkout time. Unlike discovery's [`get_member_channel_ids`], this includes
/// every channel type and does not grant open-channel access to non-members.
/// A result of `limit` rows may be incomplete; callers must not cache it as a full set.
pub async fn get_active_membership_ids_read_at(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    limit: u32,
) -> Result<ReadAt<Vec<Uuid>>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let read_at = std::time::Instant::now();
    let value = sqlx::query_scalar(
        "SELECT cm.channel_id FROM channel_members cm \
         JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
         WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL \
           AND cm.role::text <> 'writer' LIMIT $3",
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .bind(i64::from(limit))
    .fetch_all(&mut *connection)
    .await?;
    Ok(ReadAt { value, read_at })
}

/// [`get_active_membership_ids_read_at`] for many pubkeys in one statement:
/// `(pubkey, channel_id)` rows, up to `limit` per pubkey. A pubkey with
/// `limit` rows may be incomplete; callers must not cache it as a full set.
pub async fn get_active_membership_ids_bulk_read_at(
    pool: &PgPool,
    community_id: CommunityId,
    pubkeys: &[Vec<u8>],
    limit: u32,
) -> Result<ReadAt<PubkeyChannels>> {
    if pubkeys.is_empty() {
        return Ok(ReadAt {
            value: Vec::new(),
            read_at: std::time::Instant::now(),
        });
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let read_at = std::time::Instant::now();
    // One bounded read per pubkey, as in the single-user query: each user's
    // scan stops at `limit` rows.
    let rows = sqlx::query(
        "SELECT u.pubkey, m.channel_id FROM unnest($2::bytea[]) AS u(pubkey) \
         CROSS JOIN LATERAL ( \
           SELECT cm.channel_id FROM channel_members cm \
           JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
           WHERE cm.community_id = $1 AND cm.pubkey = u.pubkey AND cm.removed_at IS NULL \
             AND cm.role::text <> 'writer' \
           LIMIT $3 \
         ) m",
    )
    .bind(community_id.as_uuid())
    .bind(pubkeys)
    .bind(i64::from(limit))
    .fetch_all(&mut *connection)
    .await?;
    let value = rows
        .into_iter()
        .map(|row| Ok((row.try_get("pubkey")?, row.try_get("channel_id")?)))
        .collect::<Result<_>>()?;
    Ok(ReadAt { value, read_at })
}

/// Verify that a member is still removed under the channel-membership lock,
/// serializing with any concurrent [`add_member`] call on the same channel.
///
/// Returns `true` when `removed_at IS NOT NULL` for `(community_id, channel_id,
/// pubkey)` — i.e., the removal that crash-recovery is re-applying is still the
/// current state and no re-add has reversed it.
///
/// Uses the same `pg_advisory_xact_lock` key as [`add_member`] so that a
/// concurrent re-add either sees this check complete (and then sets `removed_at
/// = NULL` after recovery finishes) or serializes before it (in which case this
/// check observes the re-add and returns `false`, preventing stale eviction).
///
/// Designed for use before firing subscription eviction and workflow
/// disablement: cache invalidation is always safe (it only drops a stale
/// positive), but eviction and workflow-disable must not target a member who
/// was legitimately re-added after the kick committed.
///
/// **Use [`membership_removal_fence`] instead of this function** when the caller
/// needs to hold the advisory lock through the destructive effects themselves.
/// This function releases the lock immediately after the read; concurrent
/// `add_member` calls can commit between the return and the caller's effects.
pub async fn verify_member_still_removed(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<bool> {
    let connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let mut tx = sqlx::Transaction::begin(connection, None).await?;
    acquire_channel_membership_lock(&mut tx, community_id, channel_id).await?;

    let row = sqlx::query(
        "SELECT removed_at FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(&mut *tx)
    .await?;

    // Row absent → never joined or hard-deleted; treat as removed (safe to skip
    // eviction for someone who isn't and wasn't a member).
    let still_removed = match row {
        None => true,
        Some(r) => {
            let removed_at: Option<chrono::DateTime<Utc>> = r.try_get("removed_at")?;
            removed_at.is_some()
        }
    };
    tx.rollback().await?;
    Ok(still_removed)
}

/// A guard that holds the per-channel membership advisory lock for the
/// duration of kick live side effects.
///
/// Acquired via [`membership_removal_fence`]. The lock is released when the
/// guard is dropped (the inner transaction rolls back). Callers must NOT drop
/// the guard until after subscription eviction and workflow-disable complete,
/// so that no concurrent [`add_member`] can commit between the `still_removed`
/// observation and the destructive effects.
///
/// After firing all live side effects, call
/// [`commit_disabling_workflows`][Self::commit_disabling_workflows] to run
/// the durable workflow-disable UPDATE on this guard's own connection and
/// commit the transaction (releasing the lock). If the guard is dropped
/// without committing, the inner transaction rolls back — the advisory lock
/// is released, but no domain writes persist.
pub struct MembershipRemovalFence {
    /// `true` when the member row still has `removed_at IS NOT NULL` — i.e., no
    /// re-add has reversed the kick since it committed. When `false`, the caller
    /// must NOT fire eviction or workflow-disable.
    pub still_removed: bool,
    // Holds the advisory transaction lock. The caller commits via
    // `commit_disabling_workflows`; on drop without commit the tx rolls back.
    tx: CommunityTx,
}

impl MembershipRemovalFence {
    /// Run the workflow-disable UPDATE on this guard's own connection, then
    /// commit the transaction (releasing the advisory lock).
    ///
    /// By running the UPDATE inside the same connection that holds the lock,
    /// no additional pool connection is needed — preventing the self-deadlock
    /// that would arise from a pool-size-N scenario where every kick holds one
    /// connection while trying to acquire a second for the disable write.
    ///
    /// The commit makes the disable durable before the lock is released, so
    /// there is no window between "workflows disabled" and "lock released."
    ///
    /// On failure the transaction is rolled back (the advisory lock is still
    /// released), and the error is returned to the caller to handle (log/skip).
    pub async fn commit_disabling_workflows(
        mut self,
        community_id: CommunityId,
        channel_id: Uuid,
        owner_pubkey: &[u8],
    ) -> crate::Result<u64> {
        let affected = crate::workflow::disable_workflows_for_owner_in_channel_on_conn(
            &mut self.tx,
            community_id,
            channel_id,
            owner_pubkey,
        )
        .await?;
        self.tx.commit().await?;
        Ok(affected)
    }
}

/// Acquire the per-channel membership advisory lock and check whether the
/// kicked member is still removed, returning a [`MembershipRemovalFence`] that
/// keeps the lock alive until the guard is dropped.
///
/// By holding the lock from the moment of the `removed_at` check until after
/// the caller's subscription eviction and workflow-disable complete, this
/// prevents the window where a concurrent [`add_member`] could commit between
/// the check and the effects (the race that [`verify_member_still_removed`]
/// leaves open, since it releases the lock before returning).
///
/// The guard is read-only before [`Self::commit_disabling_workflows`] is called.
/// Once the caller has finished its effects, dropping the guard releases the
/// lock (the transaction is implicitly rolled back if not committed). To
/// durably write the workflow-disable and release the lock in one step, call
/// [`Self::commit_disabling_workflows`].
///
/// Write admission is taken up front, before the membership lock, so the
/// lock order matches [`add_member`]. Taking it lazily in
/// [`Self::commit_disabling_workflows`] would invert that order. As a result,
/// a community that leaves `active` between the kick commit and this call
/// refuses the fence, and the caller skips its live side effects. That is
/// intended: the membership cache is already invalidated and fan-out
/// re-checks membership before delivery.
pub async fn membership_removal_fence(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<MembershipRemovalFence> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;

    let row = sqlx::query(
        "SELECT removed_at FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(tx.conn())
    .await?;

    // Row absent → never joined or hard-deleted; treat as removed (safe to
    // skip eviction for someone who isn't and wasn't a member).
    let still_removed = match row {
        None => true,
        Some(r) => {
            let removed_at: Option<chrono::DateTime<Utc>> = r.try_get("removed_at")?;
            removed_at.is_some()
        }
    };

    Ok(MembershipRemovalFence { still_removed, tx })
}

/// [`membership_removal_fence`] for a key that must still be an active member
/// at `role`: the fence for the destructive effects of a role change (a
/// demotion to writer or guest), held under the same advisory lock as
/// [`add_member`]. The guard's `still_removed` is `true` while the key still
/// holds `role` and nothing has changed it since the caller read it.
pub async fn membership_role_fence(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
    role: &str,
) -> Result<MembershipRemovalFence> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
    let holds: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 \
           AND removed_at IS NULL AND role::text = $4)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .bind(role)
    .fetch_one(tx.conn())
    .await?;
    Ok(MembershipRemovalFence {
        still_removed: holds,
        tx,
    })
}

/// Return which of the given (channel, pubkey) combinations are active
/// memberships, restricted to non-deleted channels — one statement for any
/// batch size (T2b). Semantics per pair match [`is_member`].
pub async fn membership_pairs(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
    pubkeys: &[Vec<u8>],
) -> Result<Vec<(Uuid, Vec<u8>)>> {
    if channel_ids.is_empty() || pubkeys.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(
        "SELECT cm.channel_id, cm.pubkey FROM channel_members cm \
         JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
         WHERE cm.community_id = $1 AND cm.channel_id = ANY($2) AND cm.pubkey = ANY($3) AND cm.removed_at IS NULL \
           AND cm.role::text <> 'writer'",
    )
    .bind(community_id.as_uuid())
    .bind(channel_ids)
    .bind(pubkeys)
    .fetch_all(&mut *connection)
    .await?;
    rows.into_iter()
        .map(|row| Ok((row.try_get("channel_id")?, row.try_get("pubkey")?)))
        .collect()
}

/// [`active_members_up_to`]'s statement: `$1` community, `$2` channels, `$3`
/// the most rows to return. Public so a test can pin its cost.
///
/// The role is compared without a cast so the rows come from
/// `idx_channel_members_active` alone, and the channels are checked once, not
/// once per member.
pub const ACTIVE_MEMBERS_UP_TO_SQL: &str = "SELECT cm.channel_id, cm.pubkey \
     FROM channel_members cm \
     WHERE cm.community_id = $1 AND cm.channel_id = ANY(ARRAY( \
         SELECT c.id FROM channels c \
         WHERE c.community_id = $1 AND c.id = ANY($2) AND c.deleted_at IS NULL)) \
       AND cm.removed_at IS NULL AND cm.role <> 'writer' \
     LIMIT $3";

/// Every active (channel, pubkey) membership in `channel_ids`, in one
/// statement, or `None` when there are more than `max`: never a partial list.
/// Membership per pair matches [`is_member`].
pub async fn active_members_up_to(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
    max: usize,
) -> Result<Option<Vec<(Uuid, Vec<u8>)>>> {
    if channel_ids.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(ACTIVE_MEMBERS_UP_TO_SQL)
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        // One more than `max` tells a full list from a cut one.
        .bind(i64::try_from(max).unwrap_or(i64::MAX).saturating_add(1))
        .fetch_all(&mut *connection)
        .await?;
    if rows.len() > max {
        return Ok(None);
    }
    rows.into_iter()
        .map(|row| Ok((row.try_get("channel_id")?, row.try_get("pubkey")?)))
        .collect::<Result<_>>()
        .map(Some)
}

/// Returns all active members of the given channel, ordered by `joined_at`.
///
/// The roster is returned in full and is never truncated: callers use it to
/// build the kind 39002 (NIP-29 group members) snapshot and to resolve actor
/// roles for admin-event authorization, so a partial list silently hides late
/// joiners from channel discovery and makes them read as non-members.
///
/// Returns an empty list if the channel has been soft-deleted.
pub async fn get_members(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Vec<MemberRecord>> {
    get_members_with_operation(
        pool,
        community_id,
        channel_id,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

async fn get_members_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    operation: crate::observability::WriterOperation,
) -> Result<Vec<MemberRecord>> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    select_active_members(&mut connection, community_id, channel_id).await
}

/// Read a live channel's active members on `conn`, oldest first.
pub(crate) async fn select_active_members(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Vec<MemberRecord>> {
    select_active_members_filtered(conn, community_id, channel_id, None).await
}

/// The active members of `channel_id` whose role is one of `roles`, in the
/// order [`select_active_members`] returns them.
pub(crate) async fn select_active_members_in_roles(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    roles: &[MemberRole],
) -> Result<Vec<MemberRecord>> {
    let roles: Vec<&str> = roles.iter().map(MemberRole::as_str).collect();
    select_active_members_filtered(conn, community_id, channel_id, Some(&roles)).await
}

async fn select_active_members_filtered(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    roles: Option<&[&str]>,
) -> Result<Vec<MemberRecord>> {
    let rows = sqlx::query(
        r#"
        SELECT cm.channel_id, cm.pubkey, cm.role::text AS role, cm.joined_at, cm.invited_by, cm.removed_at
        FROM channel_members cm
        JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL
        WHERE cm.community_id = $1 AND cm.channel_id = $2 AND cm.removed_at IS NULL
          AND ($3::text[] IS NULL OR cm.role::text = ANY($3))
        ORDER BY cm.joined_at ASC
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(roles)
    .fetch_all(conn)
    .await?;
    rows.into_iter().map(row_to_member_record).collect()
}

/// Returns active members for multiple channels in a single query.
///
/// Designed for small-batch use (e.g. DM participant resolution where each
/// channel has 2-9 members). For large channel sets, consider pagination.
/// Returns a flat `Vec<MemberRecord>` ordered by `joined_at`; callers should
/// group by `channel_id` if per-channel access is needed.
/// Returns an empty vec immediately when `channel_ids` is empty.
pub async fn get_members_bulk(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
) -> Result<Vec<MemberRecord>> {
    if channel_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: roster: the member list includes writers; callers gate it on read access
    let rows = sqlx::query(
        r#"
        SELECT cm.channel_id, cm.pubkey, cm.role::text AS role, cm.joined_at, cm.invited_by, cm.removed_at
        FROM channel_members cm
        JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL
        WHERE cm.community_id = $1 AND cm.channel_id = ANY($2) AND cm.removed_at IS NULL
        ORDER BY cm.joined_at ASC
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_ids)
    .fetch_all(&mut *connection)
    .await?;
    rows.into_iter().map(row_to_member_record).collect()
}

/// Get all channel IDs accessible to a pubkey.
///
/// Includes channels where the pubkey is an active member AND all listed open
/// channels. Open channels must be included in REQ filter resolution.
///
/// Only legacy channel types are in either half
/// ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]): this is the implicit scope
/// of queries that do not name a channel, so system channels and any type
/// added later stay out. Unlisted open channels stay out of the open half for
/// the same reason; a member still has them through the member half. A query
/// that names such a channel, or opts in to system channels, adds them from
/// [`get_readable_named_only_channels`].
pub async fn get_accessible_channel_ids(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<Vec<Uuid>> {
    let mut ids = get_member_channel_ids(pool, community_id, pubkey).await?;
    let open = get_listed_open_channel_ids(pool, community_id).await?;
    merge_channel_ids(&mut ids, &open);
    Ok(ids)
}

/// Channel IDs split by how a query reaches them: the legacy-type channels
/// in its implicit scope, and the named-only channels with their type (see
/// [`get_readable_named_only_channels`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelSet {
    /// Channels of legacy types ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]).
    pub implicit: Vec<Uuid>,
    /// Channels of every other type, with the type as text.
    pub named_only: Vec<(Uuid, String)>,
    /// Channels whose kind:39000 the reader may read without reading the
    /// channel (NIP-MA, [`crate::Db::group_metadata_channels`]). Only a
    /// member-channel read fills it, in the same statement as the
    /// memberships but apart from them: a grant is no membership and is in
    /// neither of the sets above, so it can never widen the reader's
    /// channels.
    pub metadata_grants: Vec<Uuid>,
    /// The member lists (kind:39002) the reader may read without reading the
    /// channel (NIP-MA, [`crate::Db::member_list_grants`]), filled and kept
    /// apart from the memberships like [`ChannelSet::metadata_grants`].
    pub list_grants: Vec<crate::membership_authority::ListGrant>,
}

impl FromIterator<(Uuid, String)> for ChannelSet {
    fn from_iter<I: IntoIterator<Item = (Uuid, String)>>(rows: I) -> Self {
        let mut set = Self::default();
        for (id, channel_type) in rows {
            if buzz_core::channel::LEGACY_CHANNEL_TYPES.contains(&channel_type.as_str()) {
                set.implicit.push(id);
            } else {
                set.named_only.push((id, channel_type));
            }
        }
        set
    }
}

/// The member half of [`get_accessible_channel_ids`]: legacy-type channels
/// where the pubkey is an active member.
pub async fn get_member_channel_ids(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<Vec<Uuid>> {
    Ok(get_member_channels_read_at(pool, community_id, pubkey)
        .await?
        .value
        .implicit)
}

/// A row of the member read's one statement: `(channel, type, kind, list id,
/// as authority)`, kind 0 a membership (with its type), 1 a metadata grant, 2 a
/// member-list grant (with the list it covers and whether it is held as the
/// channel's authority).
type MemberReadRow = (Uuid, Option<String>, i16, Option<Vec<u8>>, Option<bool>);

/// Every channel where the pubkey is an active member with read authority (not
/// a writer), split by type, and the channels whose kind:39000 it may read
/// without the channel ([`ChannelSet::metadata_grants`]), with
/// when its connection was checked out. Its implicit half is
/// [`get_member_channel_ids`]; its named-only half is the member part of
/// [`get_readable_named_only_channels`].
///
/// The member ids drive primary-key lookups on `channels`. As a join, a
/// reader with thousands of memberships got a plan that scanned every live
/// channel in the community.
pub async fn get_member_channels_read_at(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<ReadAt<ChannelSet>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let read_at = std::time::Instant::now();
    // One statement, so the grants and the memberships are one snapshot, and
    // a reader with no authority channel costs no round trip of its own for
    // them. A grant row carries no type and is kept out of the member sets:
    // kind 1 is a metadata grant, kind 2 a member-list grant (with the list it
    // covers, if it covers one).
    // scope-lint: manual: every arm pins community_id = $1 (the grant SQL does)
    let sql = format!(
        "SELECT c.id, c.channel_type::text, 0::int2, NULL::bytea, NULL::bool FROM channels c \
         WHERE c.community_id = $1 AND c.deleted_at IS NULL \
           AND c.id = ANY(ARRAY( \
             SELECT cm.channel_id FROM channel_members cm \
             WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL \
               AND cm.role::text <> 'writer')) \
         UNION ALL \
         SELECT g.id, NULL, 1::int2, NULL, NULL FROM ({GROUP_METADATA_CHANNELS_SQL}) g \
         UNION ALL \
         SELECT g.id, NULL, 2::int2, g.list_id, g.as_authority FROM ({MEMBER_LIST_GRANTS_SQL}) g"
    );
    let rows: Vec<MemberReadRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(community_id.as_uuid())
        .bind(pubkey)
        .fetch_all(&mut *connection)
        .await?;
    let mut members = Vec::new();
    let mut metadata_grants = Vec::new();
    let mut list_grants = Vec::new();
    for (id, channel_type, kind, list_id, as_authority) in rows {
        match (kind, channel_type) {
            (0, Some(channel_type)) => members.push((id, channel_type)),
            (2, _) => list_grants.push(crate::membership_authority::ListGrant {
                channel: id,
                list_id: list_id.unwrap_or_default(),
                as_authority: as_authority.unwrap_or_default(),
            }),
            _ => metadata_grants.push(id),
        }
    }
    let mut value: ChannelSet = members.into_iter().collect();
    value.metadata_grants = metadata_grants;
    value.list_grants = list_grants;
    Ok(ReadAt { value, read_at })
}

/// The open half of [`get_accessible_channel_ids`]: listed open channels of
/// legacy types. It is the same for every reader in the community.
pub async fn get_listed_open_channel_ids(
    pool: &PgPool,
    community_id: CommunityId,
) -> Result<Vec<Uuid>> {
    Ok(get_listed_open_channels_read_at(pool, community_id)
        .await?
        .value
        .implicit)
}

/// Every listed open channel, split by type, with when its connection was
/// checked out. Its implicit half is [`get_listed_open_channel_ids`]; its
/// named-only half is the listed part of [`get_readable_named_only_channels`].
pub async fn get_listed_open_channels_read_at(
    pool: &PgPool,
    community_id: CommunityId,
) -> Result<ReadAt<ChannelSet>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let read_at = std::time::Instant::now();
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT id, channel_type::text
        FROM channels
        WHERE community_id = $1 AND visibility = 'open' AND NOT unlisted AND deleted_at IS NULL
        "#,
    )
    .bind(community_id.as_uuid())
    .fetch_all(&mut *connection)
    .await?;
    Ok(ReadAt {
        value: rows.into_iter().collect(),
        read_at,
    })
}

/// Appends the channels of `more` that `ids` lacks.
pub fn merge_channel_ids(ids: &mut Vec<Uuid>, more: &[Uuid]) {
    let have: std::collections::HashSet<Uuid> = ids.iter().copied().collect();
    ids.extend(more.iter().filter(|id| !have.contains(id)));
}

/// A channel that [`get_readable_named_only_channels`] found readable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadableNamedOnlyChannel {
    /// The channel id.
    pub id: Uuid,
    /// Its channel type, as text.
    pub channel_type: String,
    /// Whether an opt-in for its type (`#t:["system"]` or `#P` for a system
    /// channel, `#t:["group"]` for a group) may add it. False for an unlisted channel the reader is not a member of: only
    /// a filter that names it reads it.
    pub opt_in: bool,
}

/// The channels that a pubkey can read but that [`get_accessible_channel_ids`]
/// leaves out:
/// - channels of non-legacy types (system channels, and any type added later)
///   where it is an active member, and every open one that is listed or among
///   `named`, the channels the request names;
/// - each unlisted open channel of a legacy type among `named`. A member of
///   one also has it through [`get_accessible_channel_ids`]; listing it here
///   as well is harmless, since a filter's scope is deduplicated.
///
/// Uncached, so a caller can trust it for a channel the request names. With
/// no names, it is the named-only halves of [`get_member_channels_read_at`] and
/// [`get_listed_open_channels_read_at`] together, which the relay caches. A
/// read reaches one only by naming it, or, for system channels, by opting in
/// to them. The opt-in needs every listed system channel, so those are all
/// loaded; an unlisted channel is loaded only when named, since a community
/// can have many, and it is marked so the opt-in never adds it for a
/// non-member ([`ReadableNamedOnlyChannel::opt_in`]).
///
/// This runs on the writer for every strong query that opts in to system
/// channels. It is the union of three arms, deduplicated by channel id. Each
/// arm is shaped for one index; the planner still picks the access path, so a
/// community where most channels are open still has the listed arm read most of
/// them:
/// - the non-legacy channels where the pubkey is an active member: the
///   member ids come from `idx_channel_members_pubkey`, and `channels` is read
///   by primary key for just those. The ids go in as an array on purpose. Joined
///   plainly, the planner reads every channel of the community first, since
///   few are non-legacy and `NOT IN` cannot use an index;
/// - the non-legacy open listed channels, for
///   `idx_channels_community_visibility`;
/// - the unlisted open channels of any type among `named`, by primary key.
///   Skipped when `named` is empty.
///
/// A channel in several arms is one row, and its `opt_in` is true if any arm
/// says so (`NOT unlisted OR is_member`).
pub async fn get_readable_named_only_channels(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    named: &[Uuid],
) -> Result<Vec<ReadableNamedOnlyChannel>> {
    Ok(named_access(pool, community_id, pubkey, named, false)
        .await?
        .channels)
}

/// What [`get_named_access`] found: the channels
/// [`get_readable_named_only_channels`] finds, and which of the named channels
/// the reader may read a kind of without reading the channel (NIP-MA).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedAccess {
    /// The readable non-legacy channels, as [`get_readable_named_only_channels`].
    pub channels: Vec<ReadableNamedOnlyChannel>,
    /// The named channels whose kind:39000 the reader may read without the
    /// channel ([`crate::Db::group_metadata_channels`]'s rule), apart from the
    /// channels above: no membership.
    pub metadata_grants: Vec<Uuid>,
    /// The named channels whose member list (kind:39002) the reader may read
    /// without the channel ([`crate::Db::member_list_grants`]'s rule), each
    /// with the one list it covers if it covers one: no membership either.
    pub list_grants: Vec<crate::membership_authority::ListGrant>,
}

/// [`get_readable_named_only_channels`] and, in the same statement, the grants
/// among `named` (a reader that names nothing has none to look for, and gets
/// none). This is the one owner of the grants of a channel a request names: a
/// cached access read can predate a channel created on another pod, so the
/// names it cannot answer are looked up here, uncached, with the rest of what
/// the reader may read of them, and a failure is this lookup's failure, not a
/// second query's.
pub async fn get_named_access(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    named: &[Uuid],
) -> Result<NamedAccess> {
    named_access(pool, community_id, pubkey, named, true).await
}

async fn named_access(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    named: &[Uuid],
    with_grants: bool,
) -> Result<NamedAccess> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: manual: named_only_channels_sql() filters every arm on community_id = $1
    let sql = named_only_channels_sql(!named.is_empty(), with_grants && !named.is_empty());
    let query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community_id.as_uuid())
        .bind(pubkey);
    let query = if named.is_empty() {
        query
    } else {
        query.bind(named)
    };
    let rows = query.fetch_all(&mut *connection).await?;

    let mut access = NamedAccess::default();
    for row in rows {
        let id = row.try_get("channel_id")?;
        match row.try_get::<i16, _>("kind")? {
            1 => access.metadata_grants.push(id),
            2 => access
                .list_grants
                .push(crate::membership_authority::ListGrant {
                    channel: id,
                    list_id: row.try_get("list_id")?,
                    as_authority: row.try_get("as_authority")?,
                }),
            _ => access.channels.push(ReadableNamedOnlyChannel {
                id,
                channel_type: row.try_get("channel_type")?,
                opt_in: row.try_get("opt_in")?,
            }),
        }
    }
    Ok(access)
}

/// The SQL of [`get_readable_named_only_channels`]. `$1` is the community,
/// `$2` the pubkey and, with `with_named`, `$3` the named channel ids. With
/// `with_grants` (which needs `with_named`) it also returns, as rows of kind 1
/// and 2, the named channels the reader may read the metadata or the member
/// list of without the channel.
fn named_only_channels_sql(with_named: bool, with_grants: bool) -> String {
    // scope-lint: manual: every channels and channel_members arm binds community_id = $1
    let legacy_types = crate::store::channel::legacy_channel_type_sql("c.channel_type");
    // Built only from constants.
    let named_arm = if with_named {
        "
          UNION ALL
          SELECT c.id, c.channel_type::text AS channel_type,
                 EXISTS (
                   SELECT 1 FROM channel_members cm
                   WHERE cm.community_id = c.community_id AND cm.channel_id = c.id
                     AND cm.pubkey = $2 AND cm.removed_at IS NULL
                     AND cm.role::text <> 'writer'
                 ) AS opt_in
          FROM channels c
          WHERE c.community_id = $1 AND c.id = ANY($3)
            AND c.visibility = 'open' AND c.unlisted AND c.deleted_at IS NULL"
    } else {
        ""
    };
    let channels = format!(
        r#"
        SELECT arms.id AS channel_id, arms.channel_type, bool_or(arms.opt_in) AS opt_in,
               0::int2 AS kind, NULL::bytea AS list_id, NULL::bool AS as_authority
        FROM (
          SELECT c.id, c.channel_type::text AS channel_type, TRUE AS opt_in
          FROM channels c
          WHERE c.community_id = $1
            AND c.id = ANY(ARRAY(
              SELECT cm.channel_id FROM channel_members cm
              WHERE cm.community_id = $1 AND cm.pubkey = $2 AND cm.removed_at IS NULL
                AND cm.role::text <> 'writer'
            ))
            AND c.deleted_at IS NULL AND NOT {legacy_types}
          UNION ALL
          SELECT c.id, c.channel_type::text AS channel_type, TRUE AS opt_in
          FROM channels c
          WHERE c.community_id = $1 AND c.visibility = 'open' AND NOT c.unlisted
            AND c.deleted_at IS NULL AND NOT {legacy_types}{named_arm}
        ) arms
        GROUP BY arms.id, arms.channel_type
        "#,
    );
    if !with_grants {
        return channels;
    }
    // The grants among the named channels: the same rule as the member read's
    // (`get_member_channels_read_at`), limited to `$3`.
    format!(
        "{channels} UNION ALL \
         SELECT g.id, NULL::text, NULL::bool, 1::int2, NULL::bytea, NULL::bool \
           FROM ({GROUP_METADATA_CHANNELS_SQL}) g WHERE g.id = ANY($3) \
         UNION ALL \
         SELECT g.id, NULL::text, NULL::bool, 2::int2, g.list_id, g.as_authority \
           FROM ({MEMBER_LIST_GRANTS_SQL}) g WHERE g.id = ANY($3)"
    )
}

/// The type of channel `channel_id`, deleted or not, or `None` when no such
/// channel exists. Membership notices carry it as their `t` tag (NIP-CL).
pub async fn channel_type_of(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Option<String>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    Ok(sqlx::query_scalar(
        "SELECT channel_type::text FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(&mut *connection)
    .await?)
}

/// The channels in `channel_ids` whose type is not a legacy type
/// ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]), deleted or not, each with
/// its type: system channels and any type added later. A filter reads them
/// only by naming them.
pub async fn named_only_channels_among(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
) -> Result<Vec<(Uuid, String)>> {
    if channel_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: manual: channels WHERE community_id = $1; the {} predicate has no tables
    let sql = format!(
        "SELECT id, channel_type::text FROM channels \
         WHERE community_id = $1 AND id = ANY($2) AND NOT {}",
        crate::store::channel::legacy_channel_type_sql("channel_type")
    );
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        .fetch_all(&mut *connection)
        .await?)
}

/// The channels in `channel_ids` the channel directory lists
/// ([`crate::store::channel::LISTED_CHANNEL_SQL`]). Push lets a non-member's
/// lease match a mention only in these.
pub async fn listed_channels_among(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
) -> Result<Vec<Uuid>> {
    if channel_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: manual: channels WHERE community_id = $1; the {} predicate has no tables
    let sql = format!(
        "SELECT id FROM channels WHERE community_id = $1 AND id = ANY($2) AND {}",
        crate::store::channel::LISTED_CHANNEL_SQL
    );
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        .fetch_all(&mut *connection)
        .await?)
}

/// The groups a `g` tag may mention: `mentionable` on, neither archived nor
/// deleted.
const MENTIONABLE_GROUPS_AMONG_SQL: &str = "SELECT c.id FROM channels c \
     WHERE c.community_id = $1 AND c.id = ANY($2) \
       AND c.channel_type = 'group' AND c.mentionable \
       AND c.archived_at IS NULL AND c.deleted_at IS NULL";

/// The most members [`mentioned_group_members_capped`] reads per group.
/// One more than any group lease's limit allows plus the sender, so reading
/// this many proves the group overflows that limit.
pub const MENTIONED_GROUP_READ_CAP: i64 = 22;

/// [`mentioned_group_members_capped`]'s statement: `$1` community, `$2`
/// groups, `$3` per-group cap, `$4`/`$5` the parallel (group, received-at)
/// pairs to read the members for. Public so a test can pin its plan.
///
/// A member counts for a pair only if their current membership began at or
/// before its received-at, and that applies before the cap: members who
/// joined after the message never take one of the cap's slots.
///
/// As at delivery ([`member_of_any_at`]), a tagged channel counts only if it
/// is a group that still exists: a relay with the switch off stores any
/// channel id in a `g` tag, and a stream's members are not mentioned by one.
/// Whether the group is mentionable now does not matter. Ingest checked that
/// when it accepted the message, and turning it off, or archiving the group,
/// does not take back a mention already received.
// scope-lint: manual: channels c WHERE c.community_id = $1, channel_members cm ON cm.community_id = c.community_id
pub const MENTIONED_GROUP_MEMBERS_SQL: &str = concat!(
    "SELECT c.id AS channel_id, p.received_at, m.pubkey FROM channels c \
     JOIN UNNEST($4::uuid[], $5::timestamptz[]) AS p(channel_id, received_at) \
       ON p.channel_id = c.id \
     CROSS JOIN LATERAL (SELECT cm.pubkey FROM channel_members cm \
       WHERE cm.community_id = c.community_id AND cm.channel_id = c.id \
         AND cm.removed_at IS NULL AND cm.role <> 'writer' \
         AND ",
    member_start_sql!("cm"),
    " <= p.received_at \
       ORDER BY cm.pubkey LIMIT $3) m \
     WHERE c.community_id = $1 AND c.id = ANY($2) \
       AND c.channel_type = 'group' AND c.deleted_at IS NULL"
);

/// Up to `per_group` active members (writers excluded) of each group in
/// `channel_ids` that still exists, read in one statement, once for each
/// (group, received-at) pair in `received`: the members whose current
/// membership began at or before that instant, the moment the relay received
/// a message that mentions the group. Each group
/// is read from `idx_channel_members_active`, which holds only active
/// non-writers, in key order and stops at the cap, so a group of any size or
/// history costs at most `per_group` index rows per pair, plus any member
/// who joined after the instant; a group that returns `per_group` members
/// may have more. A channel that is not a group, or is deleted, returns
/// none; whether the group is mentionable now is not read. Nor is the
/// relay's switch: the caller reads it.
///
/// The whole read, connection checkout included, fits in `budget`: the
/// statement runs under a transaction-local `statement_timeout` of what is
/// left, and a read cut off here closes its connection instead of returning
/// it to the pool, so a slow read never holds a writer connection past it.
pub async fn mentioned_group_members_capped(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
    received: &[(Uuid, DateTime<Utc>)],
    per_group: i64,
    budget: std::time::Duration,
) -> Result<Vec<(Uuid, DateTime<Utc>, Vec<u8>)>> {
    if channel_ids.is_empty() || received.is_empty() || per_group <= 0 {
        return Ok(Vec::new());
    }
    let deadline = tokio::time::Instant::now() + budget;
    let mut connection = crate::observability::acquire_writer_until(
        pool,
        crate::observability::WriterOperation::Authorization,
        deadline,
    )
    .await?;
    let read = async {
        let mut tx = sqlx::Connection::begin(&mut *connection).await?;
        // The statement stops at the database too, not only here.
        let left = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis()
            .max(1);
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(format!("{left}ms"))
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(MENTIONED_GROUP_MEMBERS_SQL)
            .bind(community_id.as_uuid())
            .bind(channel_ids)
            .bind(per_group)
            .bind(received.iter().map(|(group, _)| *group).collect::<Vec<_>>())
            .bind(received.iter().map(|(_, at)| *at).collect::<Vec<_>>())
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.try_get("channel_id")?,
                    row.try_get("received_at")?,
                    row.try_get("pubkey")?,
                ))
            })
            .collect::<Result<Vec<_>>>()
    };
    match tokio::time::timeout_at(deadline, read).await {
        Ok(result) => result,
        Err(_) => {
            // Its protocol state is unknown: close it rather than hand it to
            // the next writer.
            drop(connection.detach());
            Err(sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "group member read exceeded its budget",
            ))
            .into())
        }
    }
}

/// The channels in `channel_ids` that a message may mention with a `g` tag:
/// groups with `mentionable` on that are neither archived nor deleted. It
/// does not read the relay's `mentionable_groups` switch; the caller does.
pub async fn mentionable_groups_among(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
) -> Result<Vec<Uuid>> {
    if channel_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    Ok(sqlx::query_scalar(MENTIONABLE_GROUPS_AMONG_SQL)
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        .fetch_all(&mut *connection)
        .await?)
}

/// [`member_of_any_at`]'s statement: `$1` community, `$2` groups, `$3` the
/// person, `$4` the instant. See `member_of_any_at_sql!`.
// scope-lint: manual: channel_members gm WHERE gm.community_id = $1, channels gc ON gc.community_id = gm.community_id
const MEMBER_OF_ANY_AT_SQL: &str =
    concat!("SELECT ", member_of_any_at_sql!("$1", "$2", "$3", "$4"));

/// Whether `pubkey` was a member (writers excluded) of any channel in
/// `channel_ids` at `at`: its current membership began at or before that
/// instant, and it had not been removed by then. A removal after `at` does
/// not count against them, so a person who left the group between a
/// message's arrival and its push still counts as a member at arrival. Push
/// delivery uses this for a recipient who is not in the channel: the groups a
/// message tags must have included them when the relay received it, and must
/// still exist (a deleted group no longer counts, as on the read paths).
pub async fn member_of_any_at(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
    pubkey: &[u8],
    at: DateTime<Utc>,
) -> Result<bool> {
    if channel_ids.is_empty() {
        return Ok(false);
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    Ok(sqlx::query_scalar(MEMBER_OF_ANY_AT_SQL)
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        .bind(pubkey)
        .bind(at)
        .fetch_one(&mut *connection)
        .await?)
}

/// A large channel whose canonical active-member count may need its legacy
/// discovery snapshot repaired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LargeChannelRoster {
    /// Community that owns the channel.
    pub community_id: CommunityId,
    /// Canonical host for the owning community.
    pub host: String,
    /// Channel whose roster snapshot differs from canonical membership.
    pub channel_id: Uuid,
    /// Canonical active-member count.
    pub member_count: i64,
}

/// Returns active channels whose canonical roster exceeds `minimum_members`.
///
/// Only active communities are scanned: archived communities must not have
/// their discovery state rewritten, and deleting or tombstoned communities
/// would only produce fenced-write failures.
///
/// This is an internal cross-community maintenance read. Callers must preserve
/// the returned community id when reading or rewriting discovery state.
pub async fn list_large_channel_rosters_needing_reconciliation(
    pool: &PgPool,
    minimum_members: i64,
    relay_pubkey: &[u8],
) -> Result<Vec<LargeChannelRoster>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    // scope-lint: fleet: the roster reconciler finds large rosters in every community
    // scope-lint: roster: roster size counts every member, writers included
    let rows = sqlx::query(
        r#"
        WITH large_rosters AS (
            SELECT cm.community_id, cm.channel_id, COUNT(*) AS member_count
            FROM channel_members cm
            JOIN channels ch
              ON ch.community_id = cm.community_id
             AND ch.id = cm.channel_id
             AND ch.deleted_at IS NULL
             AND ch.membership_authority IS NULL
            WHERE cm.removed_at IS NULL
            GROUP BY cm.community_id, cm.channel_id
            HAVING COUNT(*) > $1
        )
        SELECT lr.community_id, community.host, lr.channel_id, lr.member_count
        FROM large_rosters lr
        JOIN communities community
          ON community.id = lr.community_id
         AND community.archived_at IS NULL
         AND community.deleted_at IS NULL
         AND community.deletion_state = 'active'
        JOIN LATERAL (
            SELECT roster.tags
            FROM events roster
            WHERE roster.community_id = lr.community_id
              AND roster.channel_id = lr.channel_id
              AND roster.kind = 39002
              AND roster.pubkey = $2
              AND roster.deleted_at IS NULL
            ORDER BY roster.created_at DESC, roster.id ASC
            LIMIT 1
        ) live_roster ON true
        WHERE lr.member_count <> (
            SELECT COUNT(*)
            FROM jsonb_array_elements(live_roster.tags) tag
            WHERE tag->>0 = 'p'
        )
        ORDER BY lr.community_id, lr.channel_id
        "#,
    )
    .bind(minimum_members)
    .bind(relay_pubkey)
    .fetch_all(&mut *connection)
    .await?;

    rows.into_iter()
        .map(|row| {
            Ok(LargeChannelRoster {
                community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                host: row.try_get("host")?,
                channel_id: row.try_get("channel_id")?,
                member_count: row.try_get("member_count")?,
            })
        })
        .collect()
}

/// Transaction-aware variant of [`get_active_role_tx`].
async fn get_active_role_tx(
    tx: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<Option<String>> {
    // scope-lint: roster: the role lookup behind the write gate must see writers
    let row = sqlx::query(
        "SELECT role::text AS role FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.map(|r| r.try_get("role")).transpose()?)
}

/// Transaction-aware variant of [`get_channel`].
/// A live channel's row on `conn`.
pub(crate) async fn get_channel_in(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<ChannelRecord> {
    get_channel_tx(conn, community_id, channel_id).await
}

async fn get_channel_tx(
    tx: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<ChannelRecord> {
    let row = sqlx::query(
        r#"
        SELECT id, name, channel_type::text AS channel_type, visibility::text AS visibility,
               description, canvas,
               created_by, created_at, updated_at, archived_at, deleted_at,
               nip29_group_id, topic_required, max_members,
               topic, topic_set_by, topic_set_at,
               purpose, purpose_set_by, purpose_set_at,
               ttl_seconds, ttl_deadline, labels, join_role, unlisted, auto_join, admin_adds, mentionable, handle,
               membership_authority, community_id
        FROM channels WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(DbError::ChannelNotFound(channel_id))?;
    row_to_channel_record(row)
}

/// A channel entry returned as part of a bot member record.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct BotChannelEntry {
    /// Channel display name.
    pub name: String,
    /// Channel UUID (as string from the DB).
    pub id: String,
}

/// Bot member record — a user with role=bot, with their channel memberships aggregated.
#[derive(Debug, Clone)]
pub struct BotMemberRecord {
    /// Compressed public key bytes of the bot user.
    pub pubkey: Vec<u8>,
    /// Optional display name for the bot.
    pub display_name: Option<String>,
    /// Optional agent type identifier.
    pub agent_type: Option<String>,
    /// Optional JSON capabilities descriptor.
    pub capabilities: Option<serde_json::Value>,
    /// Channel entries with both name and UUID, from json_agg.
    pub channels: Vec<BotChannelEntry>,
}

/// User record for bulk lookup.
#[derive(Debug, Clone)]
pub struct UserRecord {
    /// Compressed public key bytes of the user.
    pub pubkey: Vec<u8>,
    /// Optional display name.
    pub display_name: Option<String>,
    /// Optional avatar image URL.
    pub avatar_url: Option<String>,
    /// Optional NIP-05 identifier (e.g. `user@example.com`).
    pub nip05_handle: Option<String>,
}

/// A channel record paired with whether the querying user is an active member.
#[derive(Debug, Clone)]
pub struct AccessibleChannel {
    /// The channel record.
    pub channel: ChannelRecord,
    /// Whether the querying user is an active member of this channel.
    pub is_member: bool,
}

/// Returns full channel records for all channels a user can access:
/// listed open channels (visible to everyone) plus channels where the user is
/// an active member. An unlisted open channel is returned only to its members.
///
/// Uses a LEFT JOIN on channel_members (PK: channel_id + pubkey) which produces at
/// most one row per channel. Results are ordered stream -> forum -> dm, then by name.
///
/// If `visibility_filter` is `Some("open")` or `Some("private")`, only channels with
/// that visibility value are returned. `None` returns all accessible channels.
pub async fn get_accessible_channels(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
    visibility_filter: Option<&str>,
    member_only: Option<bool>,
) -> Result<Vec<AccessibleChannel>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // When `member_only` is `Some(true)`, restrict to channels where the user
    // has an active membership (cm.channel_id IS NOT NULL). This is a strict
    // subset of the default result set and is pushed into SQL so the LIMIT 1000
    // applies to the filtered set, not the pre-filter set.
    let membership_clause = if member_only == Some(true) {
        "AND cm.channel_id IS NOT NULL"
    } else {
        // Unlisted open channels are listed to their members only.
        "AND ((c.visibility = 'open' AND NOT c.unlisted) OR cm.channel_id IS NOT NULL)"
    };

    // scope-lint: manual: channels WHERE c.community_id = $1; cm joined on community_id
    let base = format!(
        r#"
        SELECT c.id, c.name, c.channel_type::text AS channel_type,
               c.visibility::text AS visibility, c.description, c.canvas,
               c.created_by, c.created_at, c.updated_at, c.archived_at, c.deleted_at,
               c.nip29_group_id, c.topic_required, c.max_members,
               c.topic, c.topic_set_by, c.topic_set_at,
               c.purpose, c.purpose_set_by, c.purpose_set_at,
               c.ttl_seconds, c.ttl_deadline, c.labels, c.join_role, c.unlisted, c.auto_join,
               c.admin_adds, c.mentionable, c.handle,
               c.membership_authority, c.community_id,
               (cm.channel_id IS NOT NULL) AS is_member
        FROM channels c
        LEFT JOIN channel_members cm
            ON c.community_id = cm.community_id AND c.id = cm.channel_id AND cm.pubkey = $2 AND cm.removed_at IS NULL
               AND cm.role::text <> 'writer'
        WHERE c.community_id = $1 AND c.deleted_at IS NULL
          {membership_clause}
          AND (c.channel_type != 'dm' OR cm.hidden_at IS NULL)
          AND {legacy_types}
    "#,
        legacy_types = crate::store::channel::legacy_channel_type_sql("c.channel_type"),
    );

    let sql = if visibility_filter.is_some() {
        format!("{base}  AND c.visibility::text = $3\n        ORDER BY array_position(ARRAY['stream','forum','dm']::text[], c.channel_type::text), c.name\n        LIMIT 1000")
    } else {
        format!("{base}        ORDER BY array_position(ARRAY['stream','forum','dm']::text[], c.channel_type::text), c.name\n        LIMIT 1000")
    };

    let query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community_id.as_uuid())
        .bind(pubkey);
    let query = if let Some(vis) = visibility_filter {
        query.bind(vis)
    } else {
        query
    };

    let rows = query.fetch_all(&mut *connection).await?;
    rows.into_iter()
        .map(|row| {
            let is_member: bool = row.try_get("is_member").unwrap_or(false);
            let channel = row_to_channel_record(row)?;
            Ok(AccessibleChannel { channel, is_member })
        })
        .collect()
}

/// Returns all bot-role members with their channel memberships in one community.
///
/// Channels are returned as a JSON array of `{name, id}` objects via `json_agg`,
/// preserving the 1:1 name↔UUID pairing. No separate string_agg ordering issues.
/// Members with no active channel memberships are excluded (INNER JOIN on channels).
pub async fn get_bot_members(
    pool: &PgPool,
    community_id: CommunityId,
) -> Result<Vec<BotMemberRecord>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(
        r#"
        SELECT cm.pubkey, u.display_name, u.agent_type, u.capabilities,
               COALESCE(json_agg(DISTINCT jsonb_build_object('name', c.name, 'id', c.id::text)), '[]') AS channels_json
        FROM channel_members cm
        LEFT JOIN users u ON cm.community_id = u.community_id AND cm.pubkey = u.pubkey
        JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL
        WHERE cm.community_id = $1 AND cm.role = 'bot' AND cm.removed_at IS NULL
        GROUP BY cm.pubkey, u.display_name, u.agent_type, u.capabilities
        LIMIT 1000
        "#,
    )
    .bind(community_id.as_uuid())
    .fetch_all(&mut *connection)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let capabilities: Option<serde_json::Value> = row.try_get("capabilities")?;
        let channels_json: serde_json::Value = row
            .try_get::<serde_json::Value, _>("channels_json")
            .unwrap_or(serde_json::Value::Array(vec![]));
        let channels: Vec<BotChannelEntry> =
            serde_json::from_value(channels_json).unwrap_or_default();
        out.push(BotMemberRecord {
            pubkey: row.try_get("pubkey")?,
            display_name: row.try_get("display_name")?,
            agent_type: row.try_get("agent_type")?,
            capabilities,
            channels,
        });
    }
    Ok(out)
}

/// Bulk-fetch user records by pubkey inside one community.
///
/// Returns only users that exist in the `users` table. Ordering matches input order
/// is NOT guaranteed — callers should index by pubkey if order matters.
/// Returns an empty vec immediately when `pubkeys` is empty (no query issued).
pub async fn get_users_bulk(
    pool: &PgPool,
    community_id: CommunityId,
    pubkeys: &[Vec<u8>],
) -> Result<Vec<UserRecord>> {
    get_users_bulk_with_operation(
        pool,
        community_id,
        pubkeys,
        crate::observability::WriterOperation::SubscriptionHistory,
    )
    .await
}

async fn get_users_bulk_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    pubkeys: &[Vec<u8>],
    operation: crate::observability::WriterOperation,
) -> Result<Vec<UserRecord>> {
    if pubkeys.is_empty() {
        return Ok(Vec::new());
    }
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;

    let rows = sqlx::query(
        "SELECT pubkey, display_name, avatar_url, nip05_handle \
         FROM users WHERE community_id = $1 AND pubkey = ANY($2)",
    )
    .bind(community_id.as_uuid())
    .bind(pubkeys)
    .fetch_all(&mut *connection)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(UserRecord {
            pubkey: row.try_get("pubkey")?,
            display_name: row.try_get("display_name")?,
            avatar_url: row.try_get("avatar_url")?,
            nip05_handle: row.try_get("nip05_handle")?,
        });
    }
    Ok(out)
}

fn row_to_member_record(row: sqlx::postgres::PgRow) -> Result<MemberRecord> {
    let channel_id: Uuid = row.try_get("channel_id")?;

    Ok(MemberRecord {
        channel_id,
        pubkey: row.try_get("pubkey")?,
        role: row.try_get("role")?,
        joined_at: row.try_get("joined_at")?,
        invited_by: row.try_get("invited_by")?,
        removed_at: row.try_get("removed_at")?,
    })
}

/// Returns the count of active (non-removed) members in a channel.
pub async fn get_member_count(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<i64> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: roster: the member count includes writers
    let row = sqlx::query(
        "SELECT COUNT(*) as cnt FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_one(&mut *connection)
    .await?;
    Ok(row.try_get("cnt")?)
}

/// Bulk-fetch member counts for a set of channel IDs.
///
/// Returns a map of `channel_id -> count`. Channels with zero members are omitted.
/// Single query regardless of input size.
pub async fn get_member_counts_bulk(
    pool: &PgPool,
    community_id: CommunityId,
    channel_ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, i64>> {
    if channel_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;

    // scope-lint: roster: the member counts include writers, as in get_member_count
    let rows = sqlx::query(
        "SELECT channel_id, COUNT(*) as cnt FROM channel_members \
         WHERE community_id = $1 AND removed_at IS NULL AND channel_id = ANY($2) \
         GROUP BY channel_id",
    )
    .bind(community_id.as_uuid())
    .bind(channel_ids)
    .fetch_all(&mut *connection)
    .await?;

    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get("channel_id")?;
        let cnt: i64 = row.try_get("cnt")?;
        map.insert(id, cnt);
    }
    Ok(map)
}

/// Get the active role of a pubkey in a channel, **including `writer`**.
///
/// Returns `None` if the pubkey is not an active member. This is write
/// authority's source: a writer row is active here and nowhere in the read
/// membership queries above. Do not use `role.is_some()` as "may read".
pub async fn get_member_role(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    pubkey: &[u8],
) -> Result<Option<String>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    // scope-lint: roster: the role lookup behind the write gate must see writers
    let row = sqlx::query(
        "SELECT cm.role::text AS role FROM channel_members cm \
         JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id AND c.deleted_at IS NULL \
         WHERE cm.community_id = $1 AND cm.channel_id = $2 AND cm.pubkey = $3 AND cm.removed_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(pubkey)
    .fetch_optional(&mut *connection)
    .await?;
    Ok(row.map(|r| r.try_get("role")).transpose()?)
}

impl Db {
    /// Capture the active roster while holding the membership-writer lock.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "lock_member_snapshot", system = "postgresql")]
    pub async fn lock_member_snapshot(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<LockedMemberSnapshot> {
        let (community_id, channel_id) = scope.channel_key()?;
        lock_member_snapshot(&self.pool, community_id, channel_id, relay_pubkey).await
    }

    /// Adds a member to a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "add_member", system = "postgresql")]
    pub async fn add_member(
        &self,
        scope: Scope,
        pubkey: &[u8],
        role: MemberRole,
        invited_by: Option<&[u8]>,
    ) -> Result<MemberRecord> {
        let (community_id, channel_id) = scope.channel_key()?;
        add_member(
            &self.pool,
            community_id,
            channel_id,
            pubkey,
            role,
            invited_by,
        )
        .await
    }

    /// Adds a member or changes a role, deciding the role from the request
    /// and current channel state (see [`put_member`]).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "put_member", system = "postgresql")]
    pub async fn put_member(
        &self,
        scope: Scope,
        pubkey: &[u8],
        requested: Option<MemberRole>,
        invited_by: Option<&[u8]>,
    ) -> Result<MemberRecord> {
        let (community_id, channel_id) = scope.channel_key()?;
        put_member(
            &self.pool,
            community_id,
            channel_id,
            pubkey,
            requested,
            invited_by,
        )
        .await
    }

    /// Complete one pending default-channel join, preserving leaves since admission.
    /// A stale token or a removed relay member writes nothing.
    ///
    /// Scope: [`Scope::Channel`]. The call also reads the community's relay
    /// roster, which is outside the channel.
    #[datastore_span(name = "put_pending_default_member", system = "postgresql")]
    pub async fn put_pending_default_member(
        &self,
        scope: Scope,
        pubkey: &[u8],
        pending: Uuid,
    ) -> Result<Option<MemberRecord>> {
        let (community, channel) = scope.channel_key()?;
        put_first_member_with_pending(&self.pool, community, channel, pubkey, Some(pending)).await
    }

    /// Self-joins `pubkey` with the channel's `join_role` only if they have
    /// never been a member of the channel (see [`put_first_member`]).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "put_first_member", system = "postgresql")]
    pub async fn put_first_member(
        &self,
        scope: Scope,
        pubkey: &[u8],
    ) -> Result<Option<MemberRecord>> {
        let (community_id, channel_id) = scope.channel_key()?;
        put_first_member(&self.pool, community_id, channel_id, pubkey).await
    }

    /// Preview agent policies and delegated grants for kind:9000 and kind:9007.
    /// The write checks them again before committing any membership changes.
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "channel_invite_refusals", system = "postgresql")]
    pub async fn channel_invite_refusals(
        &self,
        scope: Scope,
        targets: &[Vec<u8>],
        actor: &[u8],
    ) -> Result<HashMap<Vec<u8>, &'static str>> {
        let community = scope.home_key()?;
        if targets.iter().all(|target| target == actor) {
            return Ok(HashMap::new());
        }
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let refusals =
            channel_invite_refusals(&mut tx, targets, actor, self.nip_fi_community_policy).await?;
        tx.commit().await?;
        Ok(refusals)
    }

    /// Stores a kind:9000 `event` and applies its [`put_members`] writes,
    /// with the event's author as the actor, in one transaction (see
    /// [`put_members_with_event`]).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "put_members_with_event", system = "postgresql")]
    pub async fn put_members_with_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
        targets: &[MemberPut<'_>],
        thread_meta: Option<crate::event::ThreadMetadataParams<'_>>,
    ) -> Result<MemberPutEventWrite> {
        let (community_id, channel_id) = scope.channel_key()?;
        put_members_with_event(self, community_id, channel_id, event, targets, thread_meta).await
    }

    /// Store a signed Solo role command, its membership change, and both
    /// relay-signed membership lists in one transaction. A duplicate returns
    /// the stored command with no new lists.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "change_solo_member_role_with_event", system = "postgresql")]
    pub async fn change_solo_member_role_with_event(
        &self,
        scope: Scope,
        change: SoloMemberRoleChange,
        event: &nostr::Event,
        relay_signer: &nostr::Keys,
    ) -> Result<(StoredEvent, Vec<StoredEvent>)> {
        let (community, channel_id) = scope.channel_key()?;
        let actor = event.pubkey.to_bytes();
        let target = change.target.to_bytes();
        let denied = |reason: &str| DbError::AccessDenied(reason.to_owned());
        if actor == target || change.expected_role == MemberRole::Owner {
            return Err(denied("cannot change a Solo owner's role"));
        }
        let read_agent_owner = match (change.expected_role, change.role) {
            (MemberRole::Admin | MemberRole::Member | MemberRole::Bot, MemberRole::Guest) => false,
            (MemberRole::Admin | MemberRole::Guest, MemberRole::Member)
            | (MemberRole::Member | MemberRole::Bot | MemberRole::Guest, MemberRole::Admin) => true,
            _ => return Err(denied("unsupported Solo member role transition")),
        };

        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::Channel(community, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        // Roster replacement takes its coordinate lock before the membership
        // lock. Account cleanup takes both list locks in this same order.
        let relay_pubkey = relay_signer.public_key().to_bytes();
        let admins_kind = KIND_NIP29_GROUP_ADMINS as i32;
        let members_kind = KIND_NIP29_GROUP_MEMBERS as i32;
        for kind in [admins_kind, members_kind] {
            crate::replaceable::take_replacement_lock(
                &mut tx,
                kind,
                &relay_pubkey,
                Some(channel_id),
            )
            .await?;
        }
        lock_channel_for_member_put(&mut tx, channel_id).await?;
        let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
            &mut tx,
            event,
            Some(channel_id),
            None,
        )
        .await?;
        if !inserted {
            tx.rollback().await?;
            return Ok((stored, Vec::new()));
        }

        let channel = get_channel_tx(tx.conn(), community, channel_id).await?;
        if channel.channel_type != "stream"
            || channel.visibility != "private"
            || !channel.labels.iter().any(|label| label == "buzz.solo")
            // A label alone makes no channel a Solo chat: one with a
            // membership authority never changes members by any other route.
            || channel.membership_authority.is_some()
        {
            return Err(denied("channel is not a Solo chat"));
        }
        if channel.archived_at.is_some() {
            return Err(denied("channel is archived"));
        }
        let actor_role = get_active_role_tx(tx.conn(), community, channel_id, &actor).await?;
        if actor_role.as_deref() != Some(MemberRole::Owner.as_str()) {
            return Err(denied("only a Solo chat owner may change member roles"));
        }

        // Only the relay's verified ownership record establishes agent identity.
        let agent_owner: Option<Vec<u8>> = if read_agent_owner {
            sqlx::query_scalar(
                "SELECT agent_owner_pubkey FROM users \
                 WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NOT NULL",
            )
            .bind(community.as_uuid())
            .bind(target.as_slice())
            .fetch_optional(tx.conn())
            .await?
        } else {
            None
        };
        let role = match change.role {
            MemberRole::Admin if agent_owner.as_deref() != Some(actor.as_slice()) => {
                return Err(denied(
                    "only an agent's owner may grant it Admin in a Solo chat",
                ));
            }
            MemberRole::Member if agent_owner.is_some() => MemberRole::Bot,
            MemberRole::Member if change.expected_role == MemberRole::Guest => {
                return Err(denied(
                    "only a verified agent may move from Viewing only to Participating",
                ));
            }
            role => role,
        };

        // Update the active row in place. The same channel lock serializes
        // removal and role writes, and a mismatch never inserts a membership.
        let affected = sqlx::query(
            "UPDATE channel_members SET role = $4::member_role \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 \
               AND removed_at IS NULL AND role = $5::member_role",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .bind(target.as_slice())
        .bind(role.as_str())
        .bind(change.expected_role.as_str())
        .execute(tx.conn())
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(denied(
                "membership or role changed; refresh before trying again",
            ));
        }
        crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;

        let members = select_active_members(tx.conn(), community, channel_id).await?;
        let group_id = channel_id.to_string();
        let identity = channel.identity();
        let mut group_state = Vec::with_capacity(2);
        for (kind, tags) in [
            (
                admins_kind,
                crate::channel::group_admins_tags(&group_id, &identity, &members),
            ),
            (
                members_kind,
                crate::channel::group_members_tags(&group_id, Some(&identity), &members),
            ),
        ] {
            let tags = tags.map_err(|error| DbError::InvalidData(error.to_string()))?;
            let (snapshot, inserted) = crate::channel::replace_signed_group_state_under_lock(
                &mut tx,
                channel_id,
                kind,
                tags,
                relay_signer,
            )
            .await?;
            if !inserted {
                return Err(DbError::InvalidData(
                    "Solo group state replacement failed".into(),
                ));
            }
            group_state.push(snapshot);
        }
        tx.commit().await?;
        Ok((stored, group_state))
    }

    /// Removes a member from a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "remove_member", system = "postgresql")]
    pub async fn remove_member(
        &self,
        scope: Scope,
        pubkey: &[u8],
        actor_pubkey: &[u8],
    ) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        remove_member(&self.pool, community_id, channel_id, pubkey, actor_pubkey).await
    }

    /// Store a kind:9001 command and its removal together. A locked refusal
    /// rolls back the event; a duplicate never removes a rejoined member.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "remove_member_with_event", system = "postgresql")]
    pub async fn remove_member_with_event(
        &self,
        scope: Scope,
        pubkey: &[u8],
        event: &nostr::Event,
        thread_meta: Option<crate::event::ThreadMetadataParams<'_>>,
    ) -> Result<(buzz_core::StoredEvent, bool)> {
        let (community_id, channel_id) = scope.channel_key()?;
        let actor = event.pubkey.to_bytes();
        // Ownership is immutable and the target-role hint is re-read under the
        // lock; look both up before taking a pooled transaction.
        let mut authority = if pubkey == actor.as_slice() {
            RemovalAuthority::default()
        } else {
            removal_authority(&self.pool, community_id, channel_id, pubkey, &actor).await?
        };
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::Channel(community_id, channel_id),
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        lock_owner_removal_admission(&mut tx, authority).await?;
        acquire_channel_membership_lock(tx.conn(), community_id, channel_id).await?;
        let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
            &mut tx,
            event,
            Some(channel_id),
            thread_meta,
        )
        .await?;
        if !inserted {
            tx.rollback().await?;
            return Ok((stored, false));
        }
        crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;
        authority.may_remove = authority.may_remove
            || (pubkey != actor.as_slice()
                && delegated_channel_removal(
                    &mut tx,
                    pubkey,
                    &actor,
                    self.nip_fi_community_policy,
                )
                .await?);
        remove_member_on(&mut tx, channel_id, pubkey, &actor, authority).await?;
        // The relay re-signs the channel's roster after the commit, best
        // effort; a failure is retried from this item, which commits with the
        // removal.
        crate::membership_authority::queue_discovery_refresh(&mut tx, channel_id).await?;
        tx.commit().await?;
        Ok((stored, true))
    }

    /// Returns `true` if the pubkey is an active member.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "is_member", system = "postgresql")]
    pub async fn is_member(&self, scope: Scope, pubkey: &[u8]) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        is_member(&self.pool, community_id, channel_id, pubkey).await
    }

    /// Returns `true` when the member row still has `removed_at IS NOT NULL`,
    /// holding the channel-membership advisory lock so the check serializes
    /// with concurrent [`add_member`] calls.
    ///
    /// **Note:** this function releases the lock before returning. Use
    /// [`Db::membership_removal_fence`] when the advisory lock must remain
    /// held through subscription eviction and workflow-disable.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "verify_member_still_removed", system = "postgresql")]
    pub async fn verify_member_still_removed(&self, scope: Scope, pubkey: &[u8]) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        verify_member_still_removed(&self.pool, community_id, channel_id, pubkey).await
    }

    /// Acquire the per-channel membership advisory lock and return a
    /// [`MembershipRemovalFence`] that keeps the lock alive until it is
    /// dropped or committed via [`MembershipRemovalFence::commit_disabling_workflows`].
    ///
    /// The guard's `still_removed` field indicates whether the kick is still
    /// the current state (i.e., no re-add has reversed it). When `true`, the
    /// caller fires eviction and then calls
    /// [`MembershipRemovalFence::commit_disabling_workflows`] to durably
    /// write the workflow-disable and commit the transaction (releasing the
    /// lock). When `false`, the member was re-added and effects must be skipped.
    /// Dropping the guard without committing releases the advisory lock (the
    /// transaction is implicitly rolled back).
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "membership_removal_fence", system = "postgresql")]
    pub async fn membership_removal_fence(
        &self,
        scope: Scope,
        pubkey: &[u8],
    ) -> Result<MembershipRemovalFence> {
        let (community_id, channel_id) = scope.channel_key()?;
        membership_removal_fence(&self.pool, community_id, channel_id, pubkey).await
    }

    /// [`membership_role_fence`]: the fence for the effects of a role change,
    /// whose `still_removed` is whether the key still holds `role`.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "membership_role_fence", system = "postgresql")]
    pub async fn membership_role_fence(
        &self,
        scope: Scope,
        pubkey: &[u8],
        role: &str,
    ) -> Result<MembershipRemovalFence> {
        let (community_id, channel_id) = scope.channel_key()?;
        membership_role_fence(&self.pool, community_id, channel_id, pubkey, role).await
    }

    /// Return the active (channel, pubkey) membership pairs among the given
    /// sets, in one statement.
    ///
    /// Scope: [`Scope::Channels`]; `pubkeys` are the members to look for.
    #[datastore_span(name = "membership_pairs", system = "postgresql")]
    pub async fn membership_pairs(
        &self,
        scope: Scope,
        pubkeys: &[Vec<u8>],
    ) -> Result<Vec<(Uuid, Vec<u8>)>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        membership_pairs(&self.pool, community_id, channel_ids, pubkeys).await
    }

    /// Every active (channel, pubkey) membership in the given channels, in
    /// one statement, or `None` when there are more than `max`.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "active_members_up_to", system = "postgresql")]
    pub async fn active_members_up_to(
        &self,
        scope: Scope,
        max: usize,
    ) -> Result<Option<Vec<(Uuid, Vec<u8>)>>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        active_members_up_to(&self.pool, community_id, channel_ids, max).await
    }

    /// Returns all active members of a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_members", system = "postgresql")]
    pub async fn get_members(&self, scope: Scope) -> Result<Vec<MemberRecord>> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_members(&self.pool, community_id, channel_id).await
    }

    /// The facts a roster check needs for each of `scope`'s channels: the
    /// identity and the digest of the active members in `channel_members`
    /// against the tags and the digest of the `p` tags of the relay's live
    /// kind:39002. Three statements on one writer connection, however many
    /// channels are named and however many members they have: one row per
    /// channel each time, the members only as a count and a digest, so a
    /// channel with thousands of members costs what one with two does. A
    /// channel is left out of the answer when the relay's list is not its
    /// roster (it names a membership authority, whose lists are the roster and
    /// which the table follows), when the relay has no live list for it
    /// (nothing is served, which a taken-down list also is), or when it is
    /// gone.
    ///
    /// The members are filtered as [`select_active_members`] filters them, and
    /// each is `<pubkey hex>:<role text>`, which is what
    /// [`group_members_tags`](crate::channel::group_members_tags) writes in a
    /// `p` tag's first and fourth places; the digests are over that, in
    /// pubkey order. A test holds the two renderings together.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "relay_roster_checks", system = "postgresql")]
    pub async fn relay_roster_checks(
        &self,
        scope: Scope,
        relay_pubkey: &[u8],
    ) -> Result<HashMap<Uuid, RosterCheck>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        if channel_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let channels = sqlx::query_as::<_, (Uuid, String, Vec<String>, Vec<u8>)>(
            "SELECT id, channel_type::text, labels, created_by \
             FROM channels WHERE community_id = $1 AND id = ANY($2) AND deleted_at IS NULL \
             AND membership_authority IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(channel_ids)
        .fetch_all(&mut *conn)
        .await?;
        if channels.is_empty() {
            return Ok(HashMap::new());
        }
        let eligible: Vec<Uuid> = channels.iter().map(|(id, ..)| *id).collect();
        // The live list of each (the newest, the lowest id among ties, as one
        // channel's read picks it): its other tags, and its `p` tags as a
        // count and a digest.
        let lists = sqlx::query_as::<_, (Uuid, String, i64, String)>(
            "SELECT l.channel_id, \
                    (SELECT coalesce(jsonb_agg(t), '[]'::jsonb) \
                       FROM jsonb_array_elements(l.tags) t WHERE t->>0 <> 'p')::text, \
                    (SELECT count(*) FROM jsonb_array_elements(l.tags) t WHERE t->>0 = 'p'), \
                    (SELECT md5(coalesce(string_agg((t->>1) || ':' || coalesce(t->>3, ''), ',' \
                                ORDER BY (t->>1) COLLATE \"C\"), '')) \
                       FROM jsonb_array_elements(l.tags) t WHERE t->>0 = 'p') \
             FROM (SELECT DISTINCT ON (channel_id) channel_id, tags FROM events \
                   WHERE community_id = $1 AND kind = 39002 AND pubkey = $2 \
                   AND channel_id = ANY($3) AND deleted_at IS NULL \
                   ORDER BY channel_id, created_at DESC, id ASC) l",
        )
        .bind(community_id.as_uuid())
        .bind(relay_pubkey)
        .bind(&eligible)
        .fetch_all(&mut *conn)
        .await?;
        if lists.is_empty() {
            return Ok(HashMap::new());
        }
        let with_list: Vec<Uuid> = lists.iter().map(|(id, ..)| *id).collect();
        // scope-lint: roster: the roster check compares the member list, writers included
        let members = sqlx::query_as::<_, (Uuid, i64, String)>(
            "SELECT cm.channel_id, count(*), \
                    md5(string_agg(encode(cm.pubkey, 'hex') || ':' || cm.role::text, ',' \
                        ORDER BY encode(cm.pubkey, 'hex') COLLATE \"C\")) \
             FROM channel_members cm \
             JOIN channels c ON cm.community_id = c.community_id AND cm.channel_id = c.id \
                  AND c.deleted_at IS NULL \
             WHERE cm.community_id = $1 AND cm.channel_id = ANY($2) AND cm.removed_at IS NULL \
             GROUP BY cm.channel_id",
        )
        .bind(community_id.as_uuid())
        .bind(&with_list)
        .fetch_all(&mut *conn)
        .await?;
        let mut table: HashMap<Uuid, MemberDigest> = members
            .into_iter()
            .map(|(id, count, digest)| (id, MemberDigest { count, digest }))
            .collect();
        let mut identities: HashMap<Uuid, ChannelIdentity> = channels
            .into_iter()
            .map(|(id, channel_type, labels, created_by)| {
                (
                    id,
                    ChannelIdentity {
                        channel_type,
                        labels,
                        created_by,
                    },
                )
            })
            .collect();
        let mut checks = HashMap::with_capacity(lists.len());
        for (id, other, count, digest) in lists {
            let Some(identity) = identities.remove(&id) else {
                continue;
            };
            let live_other_tags = serde_json::from_str::<Vec<Vec<String>>>(&other)
                .map_err(|e| DbError::InvalidData(format!("stored tags are not tags: {e}")))?;
            checks.insert(
                id,
                RosterCheck {
                    identity,
                    live_other_tags,
                    live_members: MemberDigest { count, digest },
                    // A channel with no active member has no row: the digest
                    // of nothing, as the list side computes it.
                    table_members: table.remove(&id).unwrap_or_else(|| MemberDigest {
                        count: 0,
                        digest: EMPTY_MEMBERS_DIGEST.to_owned(),
                    }),
                },
            );
        }
        Ok(checks)
    }

    /// Return a channel roster used to build or validate an event mutation.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_members_for_event_write", system = "postgresql")]
    pub async fn get_members_for_event_write(&self, scope: Scope) -> Result<Vec<MemberRecord>> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_members_with_operation(
            &self.pool,
            community_id,
            channel_id,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Returns active members for multiple channels in a single query.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "get_members_bulk", system = "postgresql")]
    pub async fn get_members_bulk(&self, scope: Scope) -> Result<Vec<MemberRecord>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        get_members_bulk(&self.pool, community_id, channel_ids).await
    }

    /// Get all channel IDs accessible to a pubkey.
    ///
    /// Scope: [`Scope::User`]. A cross-scope read: besides the user's
    /// memberships, it reads the community's listed open channels (the
    /// [`Scope::Home`] directory), so a non-member gets them too.
    #[datastore_span(name = "get_accessible_channel_ids", system = "postgresql")]
    pub async fn get_accessible_channel_ids(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_accessible_channel_ids(&self.pool, community_id, &pubkey).await
    }

    /// Bounded active memberships across every channel type for authorization.
    /// `limit` rows may be incomplete; request cap + 1 to detect oversized users.
    ///
    /// Scope: [`Scope::User`]. A cross-scope read: it reads the user's
    /// `channel_members` rows in every channel.
    #[datastore_span(name = "get_active_membership_ids", system = "postgresql")]
    pub async fn get_active_membership_ids_read_at(
        &self,
        scope: Scope,
        limit: u32,
    ) -> Result<ReadAt<Vec<Uuid>>> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_active_membership_ids_read_at(&self.pool, community_id, &pubkey, limit).await
    }

    /// [`Self::get_active_membership_ids_read_at`] for many pubkeys in one
    /// statement, as `(pubkey, channel_id)` rows, up to `limit` per pubkey.
    ///
    /// Scope: [`Scope::Community`]. It reads each pubkey's memberships in
    /// every channel.
    #[datastore_span(name = "get_active_membership_ids_bulk", system = "postgresql")]
    pub async fn get_active_membership_ids_bulk_read_at(
        &self,
        scope: Scope,
        pubkeys: &[Vec<u8>],
        limit: u32,
    ) -> Result<ReadAt<PubkeyChannels>> {
        let community_id = scope.whole_community_key()?;
        get_active_membership_ids_bulk_read_at(&self.pool, community_id, pubkeys, limit).await
    }

    /// Every channel where a pubkey is an active member, split by type, with
    /// when its connection was checked out. See [`get_member_channels_read_at`].
    /// The span keeps the name of the read it replaced, so dashboards keep
    /// their history.
    ///
    /// Scope: [`Scope::User`]. A cross-scope read: it reads the user's
    /// `channel_members` rows in every channel.
    #[datastore_span(name = "get_member_channel_ids", system = "postgresql")]
    pub async fn get_member_channels_read_at(&self, scope: Scope) -> Result<ReadAt<ChannelSet>> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_member_channels_read_at(&self.pool, community_id, &pubkey).await
    }

    /// Every listed open channel, split by type, with when its connection
    /// was checked out, for caches that bound staleness from the read. See
    /// [`get_listed_open_channels_read_at`]. The span keeps the name of the
    /// read it replaced, so dashboards keep their history.
    ///
    /// Scope: [`Scope::Home`]. It reads the community's channel directory,
    /// which is keyed by [`Scope::Home`].
    #[datastore_span(name = "get_listed_open_channel_ids", system = "postgresql")]
    pub async fn get_listed_open_channels_read_at(
        &self,
        scope: Scope,
    ) -> Result<ReadAt<ChannelSet>> {
        let community_id = scope.home_key()?;
        get_listed_open_channels_read_at(&self.pool, community_id).await
    }

    /// The channels of non-legacy types the scope's user can read (member, or
    /// open and listed or among `named`), and the unlisted open channels among
    /// `named`. See [`get_readable_named_only_channels`].
    ///
    /// Scope: [`Scope::User`], the reader. A cross-scope read: besides the
    /// reader's memberships, it reads the community's listed open channels
    /// whatever `named` holds, and `named` adds unlisted open channels by id.
    /// No channel list bounds the result, so the call takes no
    /// [`Scope::Channels`].
    #[datastore_span(name = "get_readable_named_only_channels", system = "postgresql")]
    pub async fn get_readable_named_only_channels(
        &self,
        scope: Scope,
        named: &[Uuid],
    ) -> Result<Vec<ReadableNamedOnlyChannel>> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_readable_named_only_channels(&self.pool, community_id, &pubkey, named).await
    }

    /// [`Db::get_readable_named_only_channels`] and the named channels the
    /// reader may read the kind:39000 of without the channel, from the same
    /// statement. See [`get_named_access`].
    ///
    /// Scope: [`Scope::User`], as [`Db::get_readable_named_only_channels`].
    #[datastore_span(name = "get_named_access", system = "postgresql")]
    pub async fn get_named_access(&self, scope: Scope, named: &[Uuid]) -> Result<NamedAccess> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_named_access(&self.pool, community_id, &pubkey, named).await
    }

    /// The type of channel `channel_id`, deleted or not, or `None` when no
    /// such channel exists.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "channel_type_of", system = "postgresql")]
    pub async fn channel_type_of(&self, scope: Scope) -> Result<Option<String>> {
        let (community_id, channel_id) = scope.channel_key()?;
        channel_type_of(&self.pool, community_id, channel_id).await
    }

    /// The channels in `channel_ids` whose type is not a legacy type, deleted
    /// or not, each with its type.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "named_only_channels_among", system = "postgresql")]
    pub async fn named_only_channels_among(&self, scope: Scope) -> Result<Vec<(Uuid, String)>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        named_only_channels_among(&self.pool, community_id, channel_ids).await
    }

    /// The channels in `channel_ids` the channel directory lists.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "listed_channels_among", system = "postgresql")]
    pub async fn listed_channels_among(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        listed_channels_among(&self.pool, community_id, channel_ids).await
    }

    /// The channels in `channel_ids` that a message may mention with a `g`
    /// tag: unarchived, undeleted groups with `mentionable` on. The caller
    /// checks the relay's `mentionable_groups` switch.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "mentionable_groups_among", system = "postgresql")]
    pub async fn mentionable_groups_among(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        mentionable_groups_among(&self.pool, community_id, channel_ids).await
    }

    /// Whether `pubkey` was a member of any channel in the scope at `at`.
    /// See [`member_of_any_at`].
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "member_of_any_at", system = "postgresql")]
    pub async fn member_of_any_at(
        &self,
        scope: Scope,
        pubkey: &[u8],
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let (community_id, channel_ids) = scope.channels_key()?;
        member_of_any_at(&self.pool, community_id, channel_ids, pubkey, at).await
    }

    /// Up to `per_group` members of each group that still exists, for each
    /// (group, received-at) pair. See
    /// [`mentioned_group_members_capped`].
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "mentioned_group_members_capped", system = "postgresql")]
    pub async fn mentioned_group_members_capped(
        &self,
        scope: Scope,
        received: &[(Uuid, DateTime<Utc>)],
        per_group: i64,
        budget: std::time::Duration,
    ) -> Result<Vec<(Uuid, DateTime<Utc>, Vec<u8>)>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        mentioned_group_members_capped(
            &self.pool,
            community_id,
            channel_ids,
            received,
            per_group,
            budget,
        )
        .await
    }

    /// Returns large active-channel rosters whose relay-authored snapshots differ.
    ///
    /// Scope: [`Scope::Fleet`]: a sweep across communities.
    #[datastore_span(
        name = "list_large_channel_rosters_needing_reconciliation",
        system = "postgresql"
    )]
    pub async fn list_large_channel_rosters_needing_reconciliation(
        &self,
        scope: Scope,
        minimum_members: i64,
        relay_pubkey: &[u8],
    ) -> Result<Vec<LargeChannelRoster>> {
        scope.fleet_key()?;
        list_large_channel_rosters_needing_reconciliation(&self.pool, minimum_members, relay_pubkey)
            .await
    }

    /// Returns full channel records for all channels a user can access.
    ///
    /// Scope: [`Scope::User`]. A cross-scope read: besides the user's
    /// memberships, it reads the community's listed open channels (the
    /// [`Scope::Home`] directory).
    #[datastore_span(name = "get_accessible_channels", system = "postgresql")]
    pub async fn get_accessible_channels(
        &self,
        scope: Scope,
        visibility_filter: Option<&str>,
        member_only: Option<bool>,
    ) -> Result<Vec<AccessibleChannel>> {
        let (community_id, pubkey) = scope.user_key()?;
        let pubkey = pubkey.to_bytes();
        get_accessible_channels(
            &self.pool,
            community_id,
            &pubkey,
            visibility_filter,
            member_only,
        )
        .await
    }

    /// Returns all bot-role members with their aggregated channel names in one community.
    ///
    /// Scope: [`Scope::Community`]. It reads the bot `channel_members` rows in
    /// every channel.
    #[datastore_span(name = "get_bot_members", system = "postgresql")]
    pub async fn get_bot_members(&self, scope: Scope) -> Result<Vec<BotMemberRecord>> {
        let community_id = scope.whole_community_key()?;
        get_bot_members(&self.pool, community_id).await
    }

    /// Bulk-fetch user records by pubkey.
    ///
    /// Scope: [`Scope::Home`]: the users are listed together.
    #[datastore_span(name = "get_users_bulk", system = "postgresql")]
    pub async fn get_users_bulk(
        &self,
        scope: Scope,
        pubkeys: &[Vec<u8>],
    ) -> Result<Vec<UserRecord>> {
        let community_id = scope.home_key()?;
        get_users_bulk(&self.pool, community_id, pubkeys).await
    }

    /// Bulk-fetch user names while constructing an event and its mention tags.
    ///
    /// Scope: [`Scope::Home`]: the users are listed together.
    #[datastore_span(name = "get_users_bulk_for_event_write", system = "postgresql")]
    pub async fn get_users_bulk_for_event_write(
        &self,
        scope: Scope,
        pubkeys: &[Vec<u8>],
    ) -> Result<Vec<UserRecord>> {
        let community_id = scope.home_key()?;
        get_users_bulk_with_operation(
            &self.pool,
            community_id,
            pubkeys,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Returns the count of active members in a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_member_count", system = "postgresql")]
    pub async fn get_member_count(&self, scope: Scope) -> Result<i64> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_member_count(&self.pool, community_id, channel_id).await
    }

    /// Bulk-fetch member counts for a set of channel IDs.
    ///
    /// Scope: [`Scope::Channels`].
    #[datastore_span(name = "get_member_counts_bulk", system = "postgresql")]
    pub async fn get_member_counts_bulk(
        &self,
        scope: Scope,
    ) -> Result<std::collections::HashMap<Uuid, i64>> {
        let (community_id, channel_ids) = scope.channels_key()?;
        get_member_counts_bulk(&self.pool, community_id, channel_ids).await
    }

    /// Get the active role of a pubkey in a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_member_role", system = "postgresql")]
    pub async fn get_member_role(&self, scope: Scope, pubkey: &[u8]) -> Result<Option<String>> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_member_role(&self.pool, community_id, channel_id, pubkey).await
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::channel::{ChannelType, ChannelVisibility};
    use crate::migration;
    use crate::test_support::ScratchDb;
    use crate::user::{ensure_user, set_agent_owner};
    use crate::Scope;
    use nostr::Keys;
    use sqlx::postgres::PgPoolOptions;

    async fn setup_pool() -> PgPool {
        PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn active_membership_snapshot_matches_point_checks_for_all_channel_types() {
        let pool = setup_pool().await;
        let a = CommunityId::from_uuid(make_test_community(&pool).await);
        let b = CommunityId::from_uuid(make_test_community(&pool).await);
        let user = random_pubkey();
        let other_user = random_pubkey();
        let mut channels = Vec::new();
        for (i, kind) in ["stream", "forum", "dm", "workflow", "system"]
            .iter()
            .enumerate()
        {
            for visibility in ["open", "private"] {
                let channel = Uuid::new_v4();
                channels.push(channel);
                for community in [a, b] {
                    sqlx::query("INSERT INTO channels (community_id, id, name, channel_type, visibility, created_by, archived_at) VALUES ($1, $2, $2::text, $3::channel_type, $4::channel_visibility, $5, NOW())")
                        .bind(community.as_uuid()).bind(channel).bind(kind).bind(visibility).bind(&user)
                        .execute(&pool).await.unwrap();
                    // Same user and channel IDs in two communities, but different memberships.
                    if community == a || i == 0 {
                        sqlx::query("INSERT INTO channel_members (community_id, channel_id, pubkey, hidden_at) VALUES ($1, $2, $3, NOW())")
                            .bind(community.as_uuid()).bind(channel).bind(&user).execute(&pool).await.unwrap();
                    }
                }
            }
        }
        sqlx::query("UPDATE channel_members SET removed_at = NOW() WHERE community_id = $1 AND channel_id = $2")
            .bind(a.as_uuid()).bind(channels[0]).execute(&pool).await.unwrap();
        sqlx::query("UPDATE channels SET deleted_at = NOW() WHERE community_id = $1 AND id = $2")
            .bind(a.as_uuid())
            .bind(channels[1])
            .execute(&pool)
            .await
            .unwrap();
        channels.push(Uuid::new_v4()); // Missing channel.
        for community in [a, b] {
            for pubkey in [&user, &other_user] {
                let snapshot = get_active_membership_ids_read_at(&pool, community, pubkey, 100)
                    .await
                    .unwrap();
                for channel in &channels {
                    assert_eq!(
                        snapshot.value.contains(channel),
                        is_member(&pool, community, *channel, pubkey).await.unwrap(),
                        "snapshot differs for {community:?}/{channel}"
                    );
                }
                if community == a && pubkey == &user {
                    assert_eq!(
                        snapshot.value.len(),
                        8,
                        "archived and hidden memberships still count, removed/deleted ones do not"
                    );
                    let listed = get_member_channel_ids(&pool, community, pubkey)
                        .await
                        .unwrap();
                    assert!(
                        snapshot.value.len() > listed.len(),
                        "system memberships must not inherit discovery's filter"
                    );
                }
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn membership_snapshot_clock_starts_after_pool_wait() {
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let user = random_pubkey();
        let held = pool.acquire().await.unwrap();
        let read = get_active_membership_ids_read_at(&pool, community, &user, 100);
        tokio::pin!(read);
        assert!(futures_util::poll!(&mut read).is_pending());
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let released = std::time::Instant::now();
        drop(held);
        assert!(read.await.unwrap().read_at >= released);
    }

    /// `membership_role_fence` takes the channel's membership advisory lock,
    /// the one every add and removal takes, so a second fence (or a write) waits
    /// until the first is dropped, and reports whether the key still holds the
    /// role the caller read: `true` for the role it has, `false` for another
    /// role and for a removed key.
    /// Mutation: drop `acquire_channel_membership_lock` from the fence → the
    /// second fence does not wait → RED; compare no role → the mismatch → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_role_fence_holds_the_lock_and_reports_the_role() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (member, removed) = (random_pubkey(), random_pubkey());
        let channel = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO channels (community_id, id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, $2::text, 'stream', 'open', $3)",
        )
        .bind(community.as_uuid())
        .bind(channel)
        .bind(&member)
        .execute(&pool)
        .await
        .unwrap();
        for (key, removed_at) in [(&member, false), (&removed, true)] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role, removed_at) \
                 VALUES ($1, $2, $3, 'member', CASE WHEN $4 THEN NOW() END)",
            )
            .bind(community.as_uuid())
            .bind(channel)
            .bind(key)
            .bind(removed_at)
            .execute(&pool)
            .await
            .unwrap();
        }

        let first = membership_role_fence(&pool, community, channel, &member, "member")
            .await
            .unwrap();
        assert!(first.still_removed, "the key holds the role it was read at");
        let second = tokio::spawn({
            let pool = pool.clone();
            let member = member.clone();
            async move { membership_role_fence(&pool, community, channel, &member, "writer").await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert!(!second.is_finished(), "the second fence waits for the lock");
        drop(first);
        let second = second.await.unwrap().unwrap();
        assert!(!second.still_removed, "the key is not a writer");
        drop(second);
        let gone = membership_role_fence(&pool, community, channel, &removed, "member")
            .await
            .unwrap();
        assert!(!gone.still_removed, "a removed key holds no role");
    }

    fn random_pubkey() -> Vec<u8> {
        Keys::generate().public_key().to_bytes().to_vec()
    }

    async fn make_test_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("channel-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_test_channel(
        pool: &PgPool,
        community_id: Uuid,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
        description: Option<&str>,
        created_by: &[u8],
        ttl_seconds: Option<i32>,
    ) -> Result<ChannelRecord> {
        let id = Uuid::new_v4();

        sqlx::query(
            r#"
            INSERT INTO channels
                (id, community_id, name, channel_type, visibility, description, created_by, ttl_seconds, ttl_deadline)
            VALUES
                ($1, $2, $3, $4::channel_type, $5::channel_visibility, $6, $7, $8,
                 CASE WHEN $8 IS NOT NULL THEN NOW() + ($8 || ' seconds')::interval ELSE NULL END)
            "#,
        )
        .bind(id)
        .bind(community_id)
        .bind(name)
        .bind(channel_type.as_str())
        .bind(visibility.as_str())
        .bind(description)
        .bind(created_by)
        .bind(ttl_seconds)
        .execute(pool)
        .await
        .expect("insert test channel");

        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
            VALUES ($1, $2, $3, 'owner', $4)
            "#,
        )
        .bind(community_id)
        .bind(id)
        .bind(created_by)
        .bind(created_by)
        .execute(pool)
        .await
        .expect("insert owner membership");

        crate::channel::get_channel(pool, CommunityId::from_uuid(community_id), id).await
    }

    /// A person who has never been in a flagged channel is listed for it and
    /// joined once, with the channel's `join_role`; a second put finds the
    /// row; after a leave the channel is neither listed nor joined again. An
    /// unflagged channel is never listed.
    ///
    /// Two racing first joins write once.
    ///
    /// Mutations: drop the row check from `put_first_member` → the leave is
    /// undone (RED); take the locks after the row check → racing joins both
    /// write (RED); drop the `NOT EXISTS` from
    /// `list_never_joined_auto_join_channels` → the left channel is still
    /// listed (RED).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn first_member_put_joins_once_and_never_undoes_a_leave() {
        use crate::channel::{list_never_joined_auto_join_channels, update_channel, ChannelUpdate};
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (owner, person) = (random_pubkey(), random_pubkey());
        let mut channels = Vec::new();
        for name in ["general", "announcements", "random"] {
            let channel = create_test_channel(
                &pool,
                *community.as_uuid(),
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner,
                None,
            )
            .await
            .expect("create channel");
            channels.push(channel.id);
        }
        let (general, announcements, unflagged) = (channels[0], channels[1], channels[2]);
        for (channel, join_role) in [(general, None), (announcements, Some("guest"))] {
            update_channel(
                &pool,
                community,
                channel,
                ChannelUpdate {
                    auto_join: Some(true),
                    join_role: join_role.map(str::to_string),
                    ..Default::default()
                },
                &owner,
            )
            .await
            .expect("flag channel");
        }

        let never_joined = || list_never_joined_auto_join_channels(&pool, community, &person);
        assert_eq!(
            never_joined().await.expect("list"),
            [general, announcements]
        );

        let put_first = |channel| put_first_member(&pool, community, channel, &person);
        assert_eq!(
            put_first(general).await.expect("first put").map(|m| m.role),
            Some("member".to_string())
        );
        assert_eq!(
            put_first(announcements)
                .await
                .expect("first put")
                .map(|m| m.role),
            Some("guest".to_string()),
            "the channel's join_role applies"
        );
        assert!(put_first(general).await.expect("second put").is_none());
        assert!(never_joined().await.expect("list").is_empty());

        // Two first joins of the same person racing each other write once.
        for _ in 0..5 {
            let racer = random_pubkey();
            let (a, b) = tokio::join!(
                put_first_member(&pool, community, general, &racer),
                put_first_member(&pool, community, general, &racer),
            );
            let written = [a.expect("racing put"), b.expect("racing put")]
                .iter()
                .filter(|put| put.is_some())
                .count();
            assert_eq!(written, 1, "racing first joins write once");
        }

        remove_member(&pool, community, general, &person, &person)
            .await
            .expect("leave");
        assert!(never_joined().await.expect("list").is_empty());
        assert!(put_first(general).await.expect("put after leave").is_none());
        assert_eq!(
            get_member_role(&pool, community, general, &person)
                .await
                .expect("role"),
            None,
            "a leave stands"
        );
        assert_eq!(
            get_member_role(&pool, community, unflagged, &person)
                .await
                .expect("role"),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_users_bulk_is_scoped_when_pubkey_exists_in_multiple_communities() {
        let pool = setup_pool().await;
        let community_a = make_test_community(&pool).await;
        let community_b = make_test_community(&pool).await;
        let community_a = CommunityId::from_uuid(community_a);
        let community_b = CommunityId::from_uuid(community_b);
        let pubkey = random_pubkey();

        sqlx::query(
            "INSERT INTO users (community_id, pubkey, display_name) VALUES ($1, $2, $3), ($4, $5, $6)",
        )
        .bind(community_a.as_uuid())
        .bind(&pubkey)
        .bind("community-a-profile")
        .bind(community_b.as_uuid())
        .bind(&pubkey)
        .bind("community-b-profile")
        .execute(&pool)
        .await
        .expect("insert same pubkey in two communities");

        let users = get_users_bulk(&pool, community_a, std::slice::from_ref(&pubkey))
            .await
            .expect("bulk fetch users");

        assert_eq!(users.len(), 1);
        assert_eq!(
            users[0].display_name.as_deref(),
            Some("community-a-profile")
        );
    }

    /// An input list with a repeated key, a key nobody has and a key of
    /// another community returns one row per matching key.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_users_bulk_returns_one_row_per_matching_key() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let other = CommunityId::from_uuid(make_test_community(&pool).await);
        let (present, elsewhere, missing) = (random_pubkey(), random_pubkey(), random_pubkey());
        ensure_user(&pool, community, &present)
            .await
            .expect("ensure user");
        ensure_user(&pool, other, &elsewhere)
            .await
            .expect("ensure user elsewhere");

        let users = get_users_bulk(
            &pool,
            community,
            &[
                present.clone(),
                present.clone(),
                elsewhere.clone(),
                missing.clone(),
            ],
        )
        .await
        .expect("bulk fetch users");
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].pubkey, present);
    }

    /// Counts cover active members of the named channels only: a removed
    /// member, an unnamed channel, the same channel id in another community
    /// and a channel with no members are all left out.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_member_counts_bulk_counts_active_members_of_named_channels() {
        let pool = setup_pool().await;
        let community = make_test_community(&pool).await;
        let other = make_test_community(&pool).await;
        let (named, unnamed, empty) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let insert_member = |community: Uuid, channel: Uuid, removed: bool| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, removed_at) \
                     VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END)",
                )
                .bind(community)
                .bind(channel)
                .bind(random_pubkey())
                .bind(removed)
                .execute(&pool)
                .await
                .expect("insert member");
            }
        };
        for (community, channel, removed) in [
            (community, named, false),
            (community, named, false),
            (community, named, true),
            (community, unnamed, false),
            (other, named, false),
        ] {
            insert_member(community, channel, removed).await;
        }

        let counts = get_member_counts_bulk(
            &pool,
            CommunityId::from_uuid(community),
            &[named, named, empty],
        )
        .await
        .expect("bulk member counts");
        assert_eq!(counts, std::collections::HashMap::from([(named, 2)]));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_agent_owner_can_remove_bot() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_pk = random_pubkey();
        let agent_pk = random_pubkey();

        // Create users and set agent ownership
        ensure_user(&pool, community, &owner_pk)
            .await
            .expect("ensure owner");
        ensure_user(&pool, community, &agent_pk)
            .await
            .expect("ensure agent");
        set_agent_owner(&pool, community, &agent_pk, &owner_pk)
            .await
            .expect("set agent owner");

        // Create a channel owned by someone else entirely
        let channel_owner_pk = random_pubkey();
        ensure_user(&pool, community, &channel_owner_pk)
            .await
            .expect("ensure channel owner");
        let channel = create_test_channel(
            &pool,
            community_id,
            "test-bot-remove",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &channel_owner_pk,
            None,
        )
        .await
        .expect("create channel");

        // Add owner and agent as regular members
        add_member(
            &pool,
            community,
            channel.id,
            &owner_pk,
            MemberRole::Member,
            None,
        )
        .await
        .expect("add owner as member");
        add_member(
            &pool,
            community,
            channel.id,
            &agent_pk,
            MemberRole::Member,
            None,
        )
        .await
        .expect("add agent as member");

        // Owner should be able to remove their agent
        remove_member(&pool, community, channel.id, &agent_pk, &owner_pk)
            .await
            .expect("agent owner should be able to remove their bot");

        // Verify the agent is no longer a member
        assert!(
            !is_member(&pool, community, channel.id, &agent_pk)
                .await
                .expect("is_member check"),
            "agent should no longer be a member"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn accessible_channel_ids_are_not_truncated_at_one_thousand() {
        let database_url = crate::test_support::database_url();
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let viewer = random_pubkey();
        let channel_count = 1_001;

        sqlx::query(
            r#"
            INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
            SELECT gen_random_uuid(), $1, 'high-volume-' || n, 'stream', 'open', $2
            FROM generate_series(1, $3) n
            "#,
        )
        .bind(community_id)
        .bind(&viewer)
        .bind(channel_count)
        .execute(&pool)
        .await
        .expect("insert high-volume open channels");

        let channel_ids = get_accessible_channel_ids(&pool, community, &viewer)
            .await
            .expect("load accessible channel ids");
        assert_eq!(channel_ids.len(), channel_count as usize);
    }

    /// `get_members` must return the complete roster, not a truncated prefix.
    ///
    /// The relay builds the kind 39002 (NIP-29 group members) snapshot and every
    /// admin role lookup from this list, so a cap silently hides late joiners:
    /// their clients never discover the channel, and an owner past the cutoff
    /// reads as a non-member.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_members_returns_full_roster_beyond_1000() {
        let database_url = crate::test_support::database_url();
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let creator = random_pubkey();

        // create_test_channel also inserts the creator as the first (owner) member.
        let channel = create_test_channel(
            &pool,
            community_id,
            "high-volume-roster",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &creator,
            None,
        )
        .await
        .expect("create test channel");

        // Bulk-insert additional members with strictly increasing `joined_at`, so
        // member N lands at roster position N (the creator holds position 0).
        // The final member is an owner joining well past the old 1000-row cutoff.
        let extra_members = 1_500;
        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at)
            SELECT
                $1,
                $2,
                decode(lpad(to_hex(n), 64, '0'), 'hex'),
                (CASE WHEN n = $3 THEN 'owner' ELSE 'member' END)::member_role,
                NOW() + (n || ' seconds')::interval
            FROM generate_series(1, $3) n
            "#,
        )
        .bind(community_id)
        .bind(channel.id)
        .bind(extra_members)
        .execute(&pool)
        .await
        .expect("insert high-volume channel members");

        let members = get_members(&pool, community, channel.id)
            .await
            .expect("load channel members");

        assert_eq!(
            members.len(),
            extra_members as usize + 1,
            "get_members truncated the roster"
        );

        // The last joiner sits at the final roster position — past any
        // 1000-row cap — which also pins the documented `joined_at` ordering.
        let late_owner = hex::decode(format!("{:064x}", extra_members)).expect("hex pubkey");
        let late = members.last().expect("roster is non-empty");
        assert_eq!(
            late.pubkey, late_owner,
            "member who joined after the 1000th must be present and ordered last"
        );
        assert_eq!(
            late.role, "owner",
            "role of a late-joining owner must resolve correctly"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn large_roster_reconciliation_candidates_respect_snapshot_count_and_signer() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let creator = random_pubkey();
        let relay_pubkey = random_pubkey();
        let other_relay_pubkey = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "stale-large-roster",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &creator,
            None,
        )
        .await
        .expect("create test channel");

        let extra_members = 1_500;
        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at)
            SELECT $1, $2, decode(lpad(to_hex(n), 64, '0'), 'hex'), 'member',
                   NOW() + (n || ' seconds')::interval
            FROM generate_series(1, $3) n
            "#,
        )
        .bind(community_id)
        .bind(channel.id)
        .bind(extra_members)
        .execute(&pool)
        .await
        .expect("insert large roster");

        // The roster check requires canonical four-field p tags
        // whose roles exactly match channel_members, including the creator's
        // owner row created by create_test_channel.
        let creator_hex = hex::encode(&creator);
        let stale_tags: Vec<serde_json::Value> =
            std::iter::once(serde_json::json!(["d", channel.id.to_string()]))
                .chain(std::iter::once(serde_json::json!([
                    "p",
                    creator_hex,
                    "",
                    "owner"
                ])))
                .chain(
                    (1..1_000).map(|n| serde_json::json!(["p", format!("{n:064x}"), "", "member"])),
                )
                .collect();
        let complete_tags: Vec<serde_json::Value> =
            std::iter::once(serde_json::json!(["d", channel.id.to_string()]))
                .chain(std::iter::once(serde_json::json!([
                    "p",
                    creator_hex,
                    "",
                    "owner"
                ])))
                .chain(
                    (1..=1_500)
                        .map(|n| serde_json::json!(["p", format!("{n:064x}"), "", "member"])),
                )
                .collect();
        let other_complete_tags: Vec<serde_json::Value> =
            std::iter::once(serde_json::json!(["d", channel.id.to_string()]))
                .chain(std::iter::once(serde_json::json!([
                    "p",
                    hex::encode(&creator),
                    "",
                    "owner"
                ])))
                .chain(
                    (1..=extra_members)
                        .map(|n| serde_json::json!(["p", format!("{n:064x}"), "", "member"])),
                )
                .collect();

        // Insert canonical-looking history first, then corrupt the newest row
        // with UPDATE to model a stale snapshot that predates the roster
        // fence. Writers cannot insert new stale snapshots.
        sqlx::query(
            r#"
            INSERT INTO events
                (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag)
            VALUES
                ($1, $2, $3, NOW() - INTERVAL '1 minute', 39002, $4, '', $5, $6, $7),
                ($1, $8, $3, NOW(), 39002, $4, '', $5, $6, $7)
            "#,
        )
        .bind(community_id)
        .bind(random_pubkey())
        .bind(&relay_pubkey)
        .bind(serde_json::Value::Array(complete_tags.clone()))
        .bind(vec![0u8; 64])
        .bind(channel.id)
        .bind(channel.id.to_string())
        .bind(random_pubkey())
        .execute(&pool)
        .await
        .expect("insert historical duplicate snapshots");
        sqlx::query(
            "UPDATE events SET tags = $1 WHERE community_id = $2 AND channel_id = $3 \
             AND kind = 39002 AND pubkey = $4 AND created_at = (SELECT MAX(created_at) \
             FROM events WHERE community_id = $2 AND channel_id = $3 AND kind = 39002 AND pubkey = $4)",
        )
        .bind(serde_json::Value::Array(stale_tags))
        .bind(community_id)
        .bind(channel.id)
        .bind(&relay_pubkey)
        .execute(&pool)
        .await
        .expect("simulate pre-fence stale live snapshot");

        // The same channel UUID in another tenant is deliberately valid. A
        // complete snapshot there must not mask this tenant's stale head.
        let other_community_id = make_test_community(&pool).await;
        // Insert directly because create_test_channel generates a fresh UUID,
        // while this test needs the same channel ID in both tenants. Direct
        // insertion skips the helper's creator membership, so add the owner
        // row explicitly below.
        sqlx::query(
            r#"
            INSERT INTO channels
                (id, community_id, name, channel_type, visibility, created_by)
            VALUES ($1, $2, 'same-id-complete-roster', 'stream', 'open', $3)
            "#,
        )
        .bind(channel.id)
        .bind(other_community_id)
        .bind(&creator)
        .execute(&pool)
        .await
        .expect("insert same channel id in other tenant");
        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at)
            VALUES ($1, $2, $3, 'owner', NOW())
            "#,
        )
        .bind(other_community_id)
        .bind(channel.id)
        .bind(&creator)
        .execute(&pool)
        .await
        .expect("insert other-tenant owner");
        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at)
            SELECT $1, $2, decode(lpad(to_hex(n), 64, '0'), 'hex'), 'member',
                   NOW() + (n || ' seconds')::interval
            FROM generate_series(1, $3) n
            "#,
        )
        .bind(other_community_id)
        .bind(channel.id)
        .bind(extra_members)
        .execute(&pool)
        .await
        .expect("insert complete other-tenant roster");
        sqlx::query(
            r#"
            INSERT INTO events
                (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag)
            VALUES ($1, $2, $3, NOW(), 39002, $4, '', $5, $6, $7)
            "#,
        )
        .bind(other_community_id)
        .bind(random_pubkey())
        .bind(&relay_pubkey)
        .bind(serde_json::Value::Array(other_complete_tags))
        .bind(vec![0u8; 64])
        .bind(channel.id)
        .bind(channel.id.to_string())
        .execute(&pool)
        .await
        .expect("insert complete other-tenant snapshot");

        // Put the stale channel behind the 1,000 newest channels that the old
        // list_channels-based sweep could see. This set-based scan has no such
        // pagination ceiling.
        sqlx::query(
            r#"
            INSERT INTO channels
                (id, community_id, name, channel_type, visibility, created_by, created_at)
            SELECT gen_random_uuid(), $1, 'newer-decoy-' || n, 'stream', 'open', $2,
                   NOW() + (n || ' seconds')::interval
            FROM generate_series(1, 1000) n
            "#,
        )
        .bind(community_id)
        .bind(&creator)
        .execute(&pool)
        .await
        .expect("insert channels beyond old list ceiling");

        let candidates =
            list_large_channel_rosters_needing_reconciliation(&pool, 1_000, &relay_pubkey)
                .await
                .expect("find stale snapshot");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].community_id, community);
        assert_eq!(candidates[0].channel_id, channel.id);
        assert_eq!(candidates[0].member_count, 1_501);

        let other_signer_candidates =
            list_large_channel_rosters_needing_reconciliation(&pool, 1_000, &other_relay_pubkey)
                .await
                .expect("other signer is isolated from relay-authored snapshot");
        assert!(other_signer_candidates.is_empty());

        sqlx::query(
            "UPDATE events SET tags = $1, created_at = NOW() + INTERVAL '1 minute' WHERE community_id = $2 AND channel_id = $3 AND kind = 39002 AND pubkey = $4 AND created_at = (SELECT MAX(created_at) FROM events WHERE community_id = $2 AND channel_id = $3 AND kind = 39002 AND pubkey = $4 AND deleted_at IS NULL)",
        )
        .bind(serde_json::Value::Array(complete_tags))
        .bind(community_id)
        .bind(channel.id)
        .bind(&relay_pubkey)
        .execute(&pool)
        .await
        .expect("complete snapshot");

        let converged =
            list_large_channel_rosters_needing_reconciliation(&pool, 1_000, &relay_pubkey)
                .await
                .expect("check converged snapshot");
        assert!(converged.is_empty());
    }

    /// Seed a channel whose roster (owner + one member) has diverged from its
    /// live relay-authored kind-39002 snapshot (owner only).
    async fn seed_divergent_roster(pool: &PgPool, community_id: Uuid, relay_pubkey: &[u8]) -> Uuid {
        let creator = random_pubkey();
        let channel = create_test_channel(
            pool,
            community_id,
            "divergent-roster",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &creator,
            None,
        )
        .await
        .expect("create test channel");
        let tags = serde_json::json!([
            ["d", channel.id.to_string()],
            ["p", hex::encode(&creator), "", "owner"]
        ]);
        sqlx::query(
            r#"
            INSERT INTO events
                (community_id, id, pubkey, created_at, kind, tags, content, sig, channel_id, d_tag)
            VALUES ($1, $2, $3, NOW(), 39002, $4, '', $5, $6, $7)
            "#,
        )
        .bind(community_id)
        .bind(random_pubkey())
        .bind(relay_pubkey)
        .bind(tags)
        .bind(vec![0u8; 64])
        .bind(channel.id)
        .bind(channel.id.to_string())
        .execute(pool)
        .await
        .expect("insert roster snapshot");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, joined_at) \
             VALUES ($1, $2, $3, 'member', NOW())",
        )
        .bind(community_id)
        .bind(channel.id)
        .bind(random_pubkey())
        .execute(pool)
        .await
        .expect("diverge roster");
        channel.id
    }

    /// Startup roster reconciliation must not rewrite discovery state for
    /// archived communities, nor attempt fenced writes for deleting or
    /// tombstoned ones. Same active-community predicate as #7558.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn large_roster_reconciliation_skips_archived_and_deleted_communities() {
        let pool = setup_pool().await;
        let relay_pubkey = random_pubkey();
        let mut fixtures = Vec::new();
        for label in ["active", "archived", "quiescing", "fenced", "tombstone"] {
            let community_id = make_test_community(&pool).await;
            let channel_id = seed_divergent_roster(&pool, community_id, &relay_pubkey).await;
            fixtures.push((label, community_id, channel_id));
        }
        for (label, community_id, _) in &fixtures {
            match *label {
                "active" => {}
                "archived" => {
                    sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
                        .bind(community_id)
                        .execute(&pool)
                        .await
                        .expect("archive fixture");
                }
                state => crate::test_support::set_deletion_state(&pool, *community_id, state).await,
            }
        }

        let candidates = list_large_channel_rosters_needing_reconciliation(&pool, 1, &relay_pubkey)
            .await
            .expect("list candidates");
        let found: Vec<(CommunityId, Uuid)> = candidates
            .iter()
            .map(|c| (c.community_id, c.channel_id))
            .collect();
        let (_, active_community, active_channel) = fixtures[0];
        assert_eq!(
            found,
            vec![(CommunityId::from_uuid(active_community), active_channel)],
            "only the active community's divergent roster may be reconciled"
        );
    }

    /// A random non-admin, non-owner user cannot remove someone else's bot.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_random_user_cannot_remove_bot() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_pk = random_pubkey();
        let agent_pk = random_pubkey();
        let random_pk = random_pubkey();

        // Create users and set agent ownership
        ensure_user(&pool, community, &owner_pk)
            .await
            .expect("ensure owner");
        ensure_user(&pool, community, &agent_pk)
            .await
            .expect("ensure agent");
        ensure_user(&pool, community, &random_pk)
            .await
            .expect("ensure random");
        set_agent_owner(&pool, community, &agent_pk, &owner_pk)
            .await
            .expect("set agent owner");

        // Create a channel
        let channel_owner_pk = random_pubkey();
        ensure_user(&pool, community, &channel_owner_pk)
            .await
            .expect("ensure channel owner");
        let channel = create_test_channel(
            &pool,
            community_id,
            "test-bot-no-remove",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &channel_owner_pk,
            None,
        )
        .await
        .expect("create channel");

        // Add random user and agent as regular members
        add_member(
            &pool,
            community,
            channel.id,
            &random_pk,
            MemberRole::Member,
            None,
        )
        .await
        .expect("add random as member");
        add_member(
            &pool,
            community,
            channel.id,
            &agent_pk,
            MemberRole::Member,
            None,
        )
        .await
        .expect("add agent as member");

        // Random user should NOT be able to remove the agent
        let result = remove_member(&pool, community, channel.id, &agent_pk, &random_pk).await;
        assert!(
            result.is_err(),
            "random user should not be able to remove someone else's bot"
        );
    }

    /// SECURITY REPRO (Dawn, kind:9000 demotion report): an unprivileged plain
    /// member calls add_member with role=Member against the channel OWNER.
    /// If this succeeds, add_member has no demotion authorization and no
    /// last-owner guard.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn repro_unprivileged_member_can_demote_owner() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let victim_owner = random_pubkey();
        let attacker = random_pubkey();

        for pk in [&victim_owner, &attacker] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }

        let channel = create_test_channel(
            &pool,
            community_id,
            "repro-demote-owner",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &victim_owner,
            None,
        )
        .await
        .expect("create channel");

        // create_test_channel already seeds the creator as 'owner', mirroring
        // create_channel's own INSERT (channel.rs:131-145).
        let role_of = |members: Vec<MemberRecord>, pk: Vec<u8>| -> Option<String> {
            members.into_iter().find(|m| m.pubkey == pk).map(|m| m.role)
        };
        let before = role_of(
            get_members(&pool, community, channel.id)
                .await
                .expect("members"),
            victim_owner.clone(),
        );
        assert_eq!(
            before.as_deref(),
            Some("owner"),
            "victim must start as owner"
        );

        // Attacker: plain member, not owner/admin.
        add_member(
            &pool,
            community,
            channel.id,
            &attacker,
            MemberRole::Member,
            None,
        )
        .await
        .expect("attacker self-joins open channel");

        // The attack: attacker is `invited_by` and demotes the owner.
        let res = add_member(
            &pool,
            community,
            channel.id,
            &victim_owner,
            MemberRole::Member,
            Some(&attacker),
        )
        .await;

        let after = role_of(
            get_members(&pool, community, channel.id)
                .await
                .expect("members"),
            victim_owner.clone(),
        );
        let owners = get_members(&pool, community, channel.id)
            .await
            .expect("members")
            .into_iter()
            .filter(|m| m.role == "owner")
            .count();

        assert!(
            res.is_err(),
            "unprivileged member must not be able to demote the owner"
        );
        assert_eq!(after.as_deref(), Some("owner"), "owner role must survive");
        assert_eq!(owners, 1, "channel must still have its owner");
    }

    /// SECURITY REPRO (Dawn): same demotion on a PRIVATE channel, where the
    /// attacker is a plain member. The report claims any member suffices here.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn repro_private_channel_member_can_demote_owner() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let victim_owner = random_pubkey();
        let attacker = random_pubkey();

        for pk in [&victim_owner, &attacker] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }

        let channel = create_test_channel(
            &pool,
            community_id,
            "repro-demote-owner-private",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &victim_owner,
            None,
        )
        .await
        .expect("create private channel");

        // Owner invites the attacker as a plain member (legitimate).
        add_member(
            &pool,
            community,
            channel.id,
            &attacker,
            MemberRole::Member,
            Some(&victim_owner),
        )
        .await
        .expect("owner invites attacker");

        // Attack: plain member demotes the owner.
        let res = add_member(
            &pool,
            community,
            channel.id,
            &victim_owner,
            MemberRole::Member,
            Some(&attacker),
        )
        .await;

        let members = get_members(&pool, community, channel.id)
            .await
            .expect("members");
        let victim_role = members
            .iter()
            .find(|m| m.pubkey == victim_owner)
            .map(|m| m.role.clone());
        let owners = members.iter().filter(|m| m.role == "owner").count();

        assert!(
            res.is_err(),
            "plain member must not be able to demote the owner on a private channel"
        );
        assert_eq!(
            victim_role.as_deref(),
            Some("owner"),
            "owner role must survive"
        );
        assert_eq!(owners, 1, "channel must still have its owner");
    }

    /// A `writer` holds a membership row with write authority only: every
    /// shared read of "who may read this channel" excludes it, in a private
    /// channel, while an open channel stays readable to it as to anyone. Only
    /// an owner or admin grants it, and it may leave but not remove others.
    ///
    /// Mutation: drop `AND cm.role::text <> 'writer'` from any read helper
    /// (`is_member`, `membership_pairs`, `get_accessible_channel_ids`,
    /// `get_member_channels_read_at`, `get_accessible_channels`) and the
    /// matching assertion fails.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn writer_has_write_authority_and_no_read_authority() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let member = random_pubkey();
        let writer = random_pubkey();
        let outsider = random_pubkey();
        for pk in [&owner, &member, &writer, &outsider] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let mut channels = Vec::new();
        for (name, visibility) in [
            ("writer-private", ChannelVisibility::Private),
            ("writer-open", ChannelVisibility::Open),
        ] {
            let channel = create_test_channel(
                &pool,
                community_id,
                name,
                ChannelType::Stream,
                visibility,
                None,
                &owner,
                None,
            )
            .await
            .expect("create channel");
            add_member(
                &pool,
                community,
                channel.id,
                &member,
                MemberRole::Member,
                Some(&owner),
            )
            .await
            .expect("add member");
            channels.push(channel.id);
        }
        let (private, open) = (channels[0], channels[1]);

        // Granting: a member cannot, an owner can.
        let err = add_member(
            &pool,
            community,
            private,
            &writer,
            MemberRole::Writer,
            Some(&member),
        )
        .await
        .expect_err("a member must not grant writer");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        for channel in [private, open] {
            let added = add_member(
                &pool,
                community,
                channel,
                &writer,
                MemberRole::Writer,
                Some(&owner),
            )
            .await
            .expect("an owner grants writer");
            assert_eq!(added.role, "writer");
        }

        // Write authority is the role row.
        for channel in [private, open] {
            assert_eq!(
                get_member_role(&pool, community, channel, &writer)
                    .await
                    .expect("role")
                    .as_deref(),
                Some("writer")
            );
        }

        // Read authority: none from the membership, in every shared read.
        for channel in [private, open] {
            assert!(
                !is_member(&pool, community, channel, &writer)
                    .await
                    .expect("is_member"),
                "a writer is not a reader of {channel}"
            );
        }
        let pairs = membership_pairs(
            &pool,
            community,
            &[private, open],
            &[writer.clone(), member.clone()],
        )
        .await
        .expect("pairs");
        assert!(pairs.iter().all(|(_, pk)| pk != &writer), "{pairs:?}");
        assert_eq!(pairs.len(), 2, "the member keeps both: {pairs:?}");

        let accessible = get_accessible_channel_ids(&pool, community, &writer)
            .await
            .expect("accessible ids");
        assert!(!accessible.contains(&private), "private stays unreadable");
        assert!(accessible.contains(&open), "an open channel stays readable");
        let member_channels = get_member_channels_read_at(&pool, community, &writer)
            .await
            .expect("member channels");
        assert!(
            member_channels.value.implicit.is_empty(),
            "a writer is a reader of nothing through membership: {:?}",
            member_channels.value
        );
        let listed = get_accessible_channels(&pool, community, &writer, None, None)
            .await
            .expect("accessible channels");
        let listed: Vec<Uuid> = listed.iter().map(|c| c.channel.id).collect();
        assert!(!listed.contains(&private), "{listed:?}");
        assert!(listed.contains(&open), "{listed:?}");
        let listed = get_accessible_channels(&pool, community, &writer, None, Some(true))
            .await
            .expect("member-only channels");
        assert!(listed.is_empty(), "member-only is a read: {listed:?}");
        let snapshot = get_active_membership_ids_read_at(&pool, community, &writer, 100)
            .await
            .expect("snapshot");
        assert!(snapshot.value.is_empty(), "{:?}", snapshot.value);

        // The member and the outsider are unchanged by the writer's presence.
        assert!(is_member(&pool, community, private, &member).await.unwrap());
        assert!(!is_member(&pool, community, private, &outsider)
            .await
            .unwrap());

        // A writer cannot remove another member, but can leave.
        let err = remove_member(&pool, community, private, &member, &writer)
            .await
            .expect_err("a writer must not remove others");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        remove_member(&pool, community, private, &writer, &writer)
            .await
            .expect("a writer may leave");
        assert_eq!(
            get_member_role(&pool, community, private, &writer)
                .await
                .expect("role"),
            None
        );
    }

    /// A member may promote a guest to member, as they may add a new member.
    /// They still cannot grant an elevated role, and a guest or non-member
    /// cannot promote anyone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn member_may_promote_a_guest_to_member_only() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let member = random_pubkey();
        let guest = random_pubkey();
        let other_guest = random_pubkey();
        let outsider = random_pubkey();
        for pk in [&owner, &member, &guest, &other_guest, &outsider] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "member-promotes-guest",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        add_member(
            &pool,
            community,
            channel.id,
            &member,
            MemberRole::Member,
            Some(&owner),
        )
        .await
        .expect("add member");
        for pk in [&guest, &other_guest] {
            add_member(&pool, community, channel.id, pk, MemberRole::Guest, None)
                .await
                .expect("join as guest");
        }

        for (actor, role) in [
            (&other_guest, MemberRole::Member),
            (&outsider, MemberRole::Member),
            (&member, MemberRole::Admin),
        ] {
            let err = add_member(&pool, community, channel.id, &guest, role, Some(actor))
                .await
                .expect_err("promotion must be refused");
            assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        }

        add_member(
            &pool,
            community,
            channel.id,
            &guest,
            MemberRole::Member,
            Some(&member),
        )
        .await
        .expect("a member may promote a guest");
        let role = get_member_role(&pool, community, channel.id, &guest)
            .await
            .expect("read role");
        assert_eq!(role.as_deref(), Some("member"));

        // Promotion is one way: the member cannot demote them again.
        let err = add_member(
            &pool,
            community,
            channel.id,
            &guest,
            MemberRole::Guest,
            Some(&member),
        )
        .await
        .expect_err("a member cannot demote a member");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");

        // Roles mean the same for agents: any member may raise a guest
        // agent, not only its owner.
        let agent = random_pubkey();
        let agent_owner = random_pubkey();
        for pk in [&agent, &agent_owner] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        set_agent_owner(&pool, community, &agent, &agent_owner)
            .await
            .expect("set agent owner");
        add_member(
            &pool,
            community,
            channel.id,
            &agent,
            MemberRole::Guest,
            None,
        )
        .await
        .expect("agent joins as guest");
        add_member(
            &pool,
            community,
            channel.id,
            &agent,
            MemberRole::Member,
            Some(&member),
        )
        .await
        .expect("any member may raise a guest agent");
        let role = get_member_role(&pool, community, channel.id, &agent)
            .await
            .expect("read role");
        assert_eq!(role.as_deref(), Some("member"));
    }

    /// `put_members` decides each person as though each were its own write:
    /// later decisions see the roles earlier people were given, including the
    /// actor's own, and the last-owner rule counts owners the call gains and
    /// loses. A refused person is not written and does not stop the others.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn put_members_decides_each_person_in_order() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let heir = random_pubkey();
        let late = random_pubkey();
        let member = random_pubkey();
        for pk in [&owner, &heir, &late, &member] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "put-members-order",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        put_member(&pool, community, channel.id, &member, None, Some(&owner))
            .await
            .expect("seed member");
        let put = |pubkey, requested| MemberPut { pubkey, requested };

        // The sole owner cannot step down before an heir is named, but the
        // heir is still added.
        let results = put_members(
            &pool,
            community,
            channel.id,
            &[
                put(&owner, Some(MemberRole::Member)),
                put(&heir, Some(MemberRole::Owner)),
            ],
            Some(&owner),
        )
        .await
        .expect("first batch");
        assert!(
            matches!(&results[0], Err(DbError::AccessDenied(m)) if m.contains("last owner")),
            "{:?}",
            results[0]
        );
        let heir_put = results[1].as_ref().expect("heir added");
        assert_eq!(heir_put.member.role, "owner");
        assert_eq!(heir_put.prior_role, None);

        // With the heir counted, the owner may step down in the same call. The
        // owner is then a plain member, so the admin grant after it is
        // refused, and the member re-added at their role reports that role.
        let results = put_members(
            &pool,
            community,
            channel.id,
            &[
                put(&owner, Some(MemberRole::Member)),
                put(&late, Some(MemberRole::Admin)),
                put(&member, None),
            ],
            Some(&owner),
        )
        .await
        .expect("second batch");
        let stepped_down = results[0].as_ref().expect("owner steps down");
        assert_eq!(stepped_down.member.role, "member");
        assert_eq!(stepped_down.prior_role.as_deref(), Some("owner"));
        assert!(
            matches!(&results[1], Err(DbError::AccessDenied(_))),
            "{:?}",
            results[1]
        );
        let readded = results[2].as_ref().expect("member re-added");
        assert_eq!(readded.prior_role.as_deref(), Some("member"));
        assert_eq!(readded.member.role, "member");
        assert_eq!(
            get_member_role(&pool, community, channel.id, &late)
                .await
                .expect("read role"),
            None
        );

        // A repeated pubkey refuses the call.
        let err = put_members(
            &pool,
            community,
            channel.id,
            &[put(&late, None), put(&late, None)],
            Some(&heir),
        )
        .await
        .expect_err("duplicate pubkey");
        assert!(matches!(err, DbError::InvalidData(_)), "{err:?}");
    }

    /// `put_members_with_event` stores the event only with the writes it
    /// carries: a stored event applies its people, a resend changes nothing,
    /// and an event whose every person is refused under the lock is not
    /// stored. Mutations: commit when everyone is refused → the refused event
    /// is stored → RED; write people on a duplicate → the removed person is
    /// back → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn put_members_with_event_stores_the_event_with_its_writes() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let (owner, outsider) = (Keys::generate(), Keys::generate());
        let (owner_pk, outsider_pk) = (
            owner.public_key().to_bytes().to_vec(),
            outsider.public_key().to_bytes().to_vec(),
        );
        let person = random_pubkey();
        for pk in [&owner_pk, &outsider_pk, &person] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "put-members-event",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &owner_pk,
            None,
        )
        .await
        .expect("create channel");
        let event = |actor: &Keys| {
            nostr::EventBuilder::new(nostr::Kind::Custom(9000), "")
                .tags([
                    nostr::Tag::parse(["h", &channel.id.to_string()]).unwrap(),
                    nostr::Tag::parse(["p", &hex::encode(&person)]).unwrap(),
                ])
                .sign_with_keys(actor)
                .expect("sign 9000")
        };
        let targets = [MemberPut {
            pubkey: &person,
            requested: None,
        }];
        let stored = |id: nostr::EventId| {
            let pool = pool.clone();
            async move {
                crate::event::get_event_by_id(&pool, community, id.as_bytes())
                    .await
                    .expect("read event")
                    .is_some()
            }
        };

        let db = Db::from_pool(pool.clone());
        let scope = Scope::Channel(community, channel.id);
        // A non-member may not add anyone to a private channel.
        let refused = event(&outsider);
        let write = db
            .put_members_with_event(scope.clone(), &refused, &targets, None)
            .await
            .expect("refused write");
        assert!(
            matches!(&write, MemberPutEventWrite::Refused(errors)
                if matches!(errors.as_slice(), [DbError::AccessDenied(_)])),
            "expected a refusal"
        );
        assert!(!stored(refused.id).await, "a refused event is not stored");
        assert_eq!(
            get_member_role(&pool, community, channel.id, &person)
                .await
                .expect("read role"),
            None
        );

        let added = event(&owner);
        let write = db
            .put_members_with_event(scope.clone(), &added, &targets, None)
            .await
            .expect("applied write");
        let MemberPutEventWrite::Applied { results, .. } = write else {
            panic!("expected the event to apply");
        };
        let put = results[0].as_ref().expect("person added");
        assert_eq!(put.prior_role, None);
        assert!(stored(added.id).await);

        // A resend finds the event stored and leaves the roster alone.
        remove_member(&pool, community, channel.id, &person, &owner_pk)
            .await
            .expect("remove person");
        let write = db
            .put_members_with_event(scope, &added, &targets, None)
            .await
            .expect("duplicate write");
        assert!(matches!(write, MemberPutEventWrite::Duplicate(_)));
        assert_eq!(
            get_member_role(&pool, community, channel.id, &person)
                .await
                .expect("read role"),
            None
        );
    }

    /// `put_member` enforces admission itself, so a caller that skips the
    /// relay validator still cannot join an announce channel above
    /// `join_role`, and a guest still cannot add anyone. No role tag keeps an
    /// active member's role and gives a new member `join_role`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn put_member_enforces_announce_admission() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let joiner = random_pubkey();
        let invitee = random_pubkey();
        let outsider = random_pubkey();
        for pk in [&owner, &joiner, &invitee, &outsider] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "put-member-announce",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        crate::channel::update_channel(
            &pool,
            community,
            channel.id,
            crate::channel::ChannelUpdate {
                join_role: Some("guest".into()),
                ..Default::default()
            },
            &owner,
        )
        .await
        .expect("make announce channel");

        // A joiner cannot ask for more than `join_role`.
        let err = put_member(
            &pool,
            community,
            channel.id,
            &joiner,
            Some(MemberRole::Member),
            None,
        )
        .await
        .expect_err("self-join above join_role");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        // No role tag: a new member gets `join_role`.
        let joined = put_member(&pool, community, channel.id, &joiner, None, None)
            .await
            .expect("self-join");
        assert_eq!(joined.role, "guest");

        // A guest cannot add anyone, and neither can a non-member where
        // joining gives `guest`.
        for actor in [&joiner, &outsider] {
            let err = put_member(
                &pool,
                community,
                channel.id,
                &invitee,
                Some(MemberRole::Guest),
                Some(actor),
            )
            .await
            .expect_err("guest or outsider add");
            assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        }
        assert_eq!(
            get_member_role(&pool, community, channel.id, &invitee)
                .await
                .expect("read role"),
            None
        );

        // A member adds with no role tag: the new member gets `join_role`;
        // then no role tag keeps the role the owner raised them to.
        let added = put_member(&pool, community, channel.id, &invitee, None, Some(&owner))
            .await
            .expect("owner adds");
        assert_eq!(added.role, "guest");
        put_member(
            &pool,
            community,
            channel.id,
            &invitee,
            Some(MemberRole::Member),
            Some(&owner),
        )
        .await
        .expect("owner raises");
        let kept = put_member(&pool, community, channel.id, &invitee, None, Some(&owner))
            .await
            .expect("re-add without role tag");
        assert_eq!(kept.role, "member");
    }

    /// A `join_role` change and an admission are ordered by the membership
    /// lock: a join that waits on an uncommitted change to `guest` is decided
    /// on the new setting once it commits, not on the old one.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn put_member_waits_for_a_concurrent_join_role_change() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let joiner = random_pubkey();
        for pk in [&owner, &joiner] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "put-member-join-role-race",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        // The same lock order as `update_channel`: the lock, then the row update.
        let mut tx = pool.begin().await.expect("begin");
        acquire_channel_membership_lock(&mut tx, community, channel.id)
            .await
            .expect("lock");
        sqlx::query("UPDATE channels SET join_role = 'guest' WHERE community_id = $1 AND id = $2")
            .bind(community_id)
            .bind(channel.id)
            .execute(&mut *tx)
            .await
            .expect("change join_role");

        let join = tokio::spawn({
            let pool = pool.clone();
            let channel_id = channel.id;
            let joiner = joiner.clone();
            async move {
                put_member(
                    &pool,
                    community,
                    channel_id,
                    &joiner,
                    Some(MemberRole::Member),
                    None,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !join.is_finished(),
            "the join must wait for the setting change"
        );
        tx.commit().await.expect("commit setting change");

        let err = join
            .await
            .expect("join task")
            .expect_err("the join is decided on join_role = guest");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        assert_eq!(
            get_member_role(&pool, community, channel.id, &joiner)
                .await
                .expect("read role"),
            None
        );

        // The other order: `update_channel` waits for an admission that holds
        // the lock.
        let mut admission = pool.begin().await.expect("begin admission");
        acquire_channel_membership_lock(&mut admission, community, channel.id)
            .await
            .expect("lock");
        let update = tokio::spawn({
            let pool = pool.clone();
            let channel_id = channel.id;
            let owner = owner.clone();
            async move {
                crate::channel::update_channel(
                    &pool,
                    community,
                    channel_id,
                    crate::channel::ChannelUpdate {
                        join_role: Some("member".into()),
                        ..Default::default()
                    },
                    &owner,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !update.is_finished(),
            "a join_role change must wait for an admission in progress"
        );
        admission.commit().await.expect("commit admission");
        update
            .await
            .expect("update task")
            .expect("join_role change");
    }

    /// An archive and an admission are ordered by the channel row lock, and an
    /// archived channel admits nobody new. A join that waits on an uncommitted
    /// archive is refused once it commits, with no row, and re-adding a
    /// removed member is refused too. A kind:9000 add that waits on an
    /// uncommitted archive is refused the same way, and its event is not
    /// stored. The other order: an archive waits for an admission that holds
    /// the locks.
    /// The archive here is the TTL reaper's single UPDATE, which takes no
    /// advisory lock. The join and the kind:9000 add each wait on their own
    /// archive, so neither queues behind the other's membership lock.
    /// Mutations: drop the row lock from `lock_channel_for_member_put`, take
    /// only the membership lock in `put_members_with_event`, or drop the
    /// archived refusal from `put_members_on` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn put_member_waits_for_a_concurrent_archive() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_keys = Keys::generate();
        let owner = owner_keys.public_key().to_bytes().to_vec();
        let joiner = random_pubkey();
        let removed = random_pubkey();
        let invitee = random_pubkey();
        for pk in [&owner, &joiner, &removed, &invitee] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        let channel = create_test_channel(
            &pool,
            community_id,
            "put-member-archive-race",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        put_member(&pool, community, channel.id, &removed, None, None)
            .await
            .expect("join before the archive");
        remove_member(&pool, community, channel.id, &removed, &removed)
            .await
            .expect("leave before the archive");

        let mut archive = pool.begin().await.expect("begin archive");
        sqlx::query(
            "UPDATE channels SET archived_at = NOW() \
             WHERE community_id = $1 AND id = $2 AND archived_at IS NULL",
        )
        .bind(community_id)
        .bind(channel.id)
        .execute(&mut *archive)
        .await
        .expect("archive");

        let join_pool = crate::test_support::named_pool("put-member-archive-race").await;
        let join = tokio::spawn({
            let channel_id = channel.id;
            let joiner = joiner.clone();
            async move { put_member(&join_pool, community, channel_id, &joiner, None, None).await }
        });
        crate::test_support::wait_for_lock_wait(&pool, "put-member-archive-race").await;
        assert!(!join.is_finished(), "the join must wait for the archive");
        archive.commit().await.expect("commit archive");

        let err = join
            .await
            .expect("join task")
            .expect_err("the join is decided on the archived channel");
        assert!(
            matches!(&err, DbError::AccessDenied(reason) if reason == "channel is archived"),
            "{err:?}"
        );
        let readd = put_member(&pool, community, channel.id, &removed, None, Some(&owner))
            .await
            .expect_err("an archived channel does not reactivate a removed member");
        assert!(
            matches!(&readd, DbError::AccessDenied(reason) if reason == "channel is archived"),
            "{readd:?}"
        );

        // A kind:9000 add stores its event in the same transaction as the
        // write, so it takes the same locks: it waits on an uncommitted
        // archive, then is refused and stores nothing.
        crate::channel::unarchive_channel(&pool, community, channel.id)
            .await
            .expect("unarchive before the kind:9000 race");
        let mut archive = pool.begin().await.expect("begin second archive");
        sqlx::query(
            "UPDATE channels SET archived_at = NOW() \
             WHERE community_id = $1 AND id = $2 AND archived_at IS NULL",
        )
        .bind(community_id)
        .bind(channel.id)
        .execute(&mut *archive)
        .await
        .expect("archive again");
        let add = nostr::EventBuilder::new(nostr::Kind::Custom(9000), "")
            .tags([
                nostr::Tag::parse(["h", &channel.id.to_string()]).unwrap(),
                nostr::Tag::parse(["p", &hex::encode(&invitee)]).unwrap(),
            ])
            .sign_with_keys(&owner_keys)
            .expect("sign 9000");
        let add_pool = crate::test_support::named_pool("put-members-event-archive-race").await;
        let add_write = tokio::spawn({
            let channel_id = channel.id;
            let add = add.clone();
            let invitee = invitee.clone();
            async move {
                let targets = [MemberPut {
                    pubkey: &invitee,
                    requested: None,
                }];
                put_members_with_event(
                    &Db::from_pool(add_pool),
                    community,
                    channel_id,
                    &add,
                    &targets,
                    None,
                )
                .await
            }
        });
        crate::test_support::wait_for_lock_wait(&pool, "put-members-event-archive-race").await;
        assert!(
            !add_write.is_finished(),
            "the kind:9000 add must wait for the archive"
        );
        archive.commit().await.expect("commit second archive");
        let write = add_write
            .await
            .expect("kind:9000 task")
            .expect("kind:9000 write");
        assert!(
            matches!(&write, MemberPutEventWrite::Refused(errors)
                if matches!(errors.as_slice(),
                    [DbError::AccessDenied(reason)] if reason == "channel is archived")),
            "expected an archived refusal"
        );
        assert!(
            crate::event::get_event_by_id(&pool, community, add.id.as_bytes())
                .await
                .expect("read event")
                .is_none(),
            "a refused kind:9000 is not stored"
        );

        let mut roles = Vec::new();
        for pk in [&owner, &joiner, &removed, &invitee] {
            roles.push(
                get_member_role(&pool, community, channel.id, pk)
                    .await
                    .expect("read role"),
            );
        }
        assert_eq!(roles, [Some("owner".to_string()), None, None, None]);

        // The other order: an archive waits for an admission that holds the
        // locks, and the member it admitted stays a member.
        crate::channel::unarchive_channel(&pool, community, channel.id)
            .await
            .expect("unarchive");
        let mut admission = crate::begin_community_write_transaction(
            &pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin admission");
        lock_channel_for_member_put(&mut admission, channel.id)
            .await
            .expect("lock for the admission");
        let targets = [MemberPut {
            pubkey: &joiner,
            requested: None,
        }];
        let admitted = put_members_on(&mut admission, channel.id, &targets, None)
            .await
            .expect("admission");
        assert!(admitted[0].is_ok(), "{admitted:?}");
        let archive_pool = crate::test_support::named_pool("archive-vs-admission").await;
        let archive = tokio::spawn({
            let channel_id = channel.id;
            async move { crate::channel::archive_channel(&archive_pool, community, channel_id).await }
        });
        crate::test_support::wait_for_lock_wait(&pool, "archive-vs-admission").await;
        assert!(
            !archive.is_finished(),
            "an archive must wait for an admission in progress"
        );
        admission.commit().await.expect("commit admission");
        archive.await.expect("archive task").expect("archive");
        assert_eq!(
            get_member_role(&pool, community, channel.id, &joiner)
                .await
                .expect("read role"),
            Some("member".to_string())
        );
    }

    /// A `join_role` change on an ephemeral channel and a roster publication
    /// take the channel's locks in one order. The roster holds the membership
    /// lock and refreshes the channel's TTL (TTL lock, then row) at commit. A
    /// settings change that locked the row first and then waited for the
    /// membership lock would deadlock with it, or make the refresh time out
    /// and be dropped.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn join_role_change_waits_for_a_roster_publication_on_an_ephemeral_channel() {
        join_role_change_waits_for_roster_publication(SettingsWriter::UpdateChannel).await;
    }

    /// The kind:9002 path stores the event and applies its changes in its own
    /// transaction. It must take the same locks in the same order as
    /// `update_channel`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn kind_9002_join_role_change_waits_for_a_roster_publication_on_an_ephemeral_channel() {
        join_role_change_waits_for_roster_publication(SettingsWriter::Kind9002).await;
    }

    #[derive(Clone, Copy)]
    enum SettingsWriter {
        UpdateChannel,
        Kind9002,
    }

    async fn join_role_change_waits_for_roster_publication(writer: SettingsWriter) {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "roster-join-role-lock-order",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            Some(3600),
        )
        .await
        .expect("create ephemeral channel");
        let deadline_before = channel.ttl_deadline.expect("ephemeral deadline");

        let snapshot_pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect one-connection pool");
        let relay_keys = Keys::generate();
        let mut snapshot = lock_member_snapshot(
            &snapshot_pool,
            community,
            channel.id,
            &relay_keys.public_key().to_bytes(),
        )
        .await
        .expect("capture locked roster");

        let update = tokio::spawn({
            let pool = pool.clone();
            let channel_id = channel.id;
            let owner = owner.clone();
            async move {
                let updates = crate::channel::ChannelUpdate {
                    join_role: Some("guest".into()),
                    ..Default::default()
                };
                match writer {
                    SettingsWriter::UpdateChannel => {
                        crate::channel::update_channel(
                            &pool, community, channel_id, updates, &owner,
                        )
                        .await
                    }
                    SettingsWriter::Kind9002 => {
                        let edit_event = nostr::EventBuilder::new(nostr::Kind::Custom(9002), "")
                            .tags(vec![
                                nostr::Tag::parse(["h", &channel_id.to_string()]).expect("h tag"),
                                nostr::Tag::parse(["join_role", "guest"]).expect("join_role tag"),
                            ])
                            .sign_with_keys(&Keys::generate())
                            .expect("sign kind:9002");
                        let write = crate::channel::apply_channel_metadata_event(
                            &pool,
                            None,
                            community,
                            channel_id,
                            &edit_event,
                            crate::channel::ChannelMetadataEdit {
                                columns: updates,
                                ..Default::default()
                            },
                            &[],
                        )
                        .await?;
                        assert!(write.inserted, "the kind:9002 event must be stored");
                        crate::channel::get_channel(&pool, community, channel_id).await
                    }
                }
            }
        });
        // The kind:9002 writer also stores an event before it would reach
        // the row, so give an unblocked writer time to finish. A blocked
        // writer waits until the roster commits, so this cannot pass early.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(
            !update.is_finished(),
            "the join_role change must wait for the roster publication"
        );

        let event = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags(vec![
                nostr::Tag::parse(["d", &channel.id.to_string()]).expect("d tag"),
                nostr::Tag::parse(["p", &hex::encode(&owner), "", "owner"]).expect("p tag"),
            ])
            .sign_with_keys(&relay_keys)
            .expect("sign roster");
        let (_, inserted) = snapshot
            .replace_member_event(&event)
            .await
            .expect("replace roster");
        assert!(inserted);
        snapshot.release().await.expect("publish roster");

        let updated = update
            .await
            .expect("update task")
            .expect("join_role change after the roster");
        assert_eq!(updated.join_role, "guest");
        let deadline_after = updated.ttl_deadline.expect("ephemeral deadline");
        assert!(
            deadline_after > deadline_before,
            "the roster's TTL refresh must not be dropped: {deadline_before} -> {deadline_after}"
        );
    }

    /// The fix must not break legitimate role management: an owner demoting a
    /// co-owner (while another owner remains) must still succeed, and promotion
    /// by an owner must still succeed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_can_still_manage_roles_after_demotion_guard() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let other = random_pubkey();

        for pk in [&owner, &other] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }

        let channel = create_test_channel(
            &pool,
            community_id,
            "roles-still-manageable",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        // Owner promotes `other` to owner — allowed (actor is elevated).
        add_member(
            &pool,
            community,
            channel.id,
            &other,
            MemberRole::Owner,
            Some(&owner),
        )
        .await
        .expect("owner may promote to owner");

        // Owner demotes the co-owner back to member — allowed: actor is elevated
        // and another owner remains, so the last-owner guard does not trip.
        add_member(
            &pool,
            community,
            channel.id,
            &other,
            MemberRole::Member,
            Some(&owner),
        )
        .await
        .expect("owner may demote a co-owner while another owner remains");

        let members = get_members(&pool, community, channel.id)
            .await
            .expect("members");
        let role_of = |pk: &Vec<u8>| {
            members
                .iter()
                .find(|m| &m.pubkey == pk)
                .map(|m| m.role.clone())
        };
        assert_eq!(role_of(&other).as_deref(), Some("member"));
        assert_eq!(role_of(&owner).as_deref(), Some("owner"));

        // Idempotent re-add at the SAME role must stay unguarded even from a
        // non-elevated actor — the huddle bot-add path depends on this.
        let bot = random_pubkey();
        ensure_user(&pool, community, &bot)
            .await
            .expect("ensure bot");
        add_member(
            &pool,
            community,
            channel.id,
            &bot,
            MemberRole::Bot,
            Some(&owner),
        )
        .await
        .expect("add bot");
        add_member(
            &pool,
            community,
            channel.id,
            &bot,
            MemberRole::Bot,
            Some(&other),
        )
        .await
        .expect("re-adding at the same role must remain idempotent");

        // But the last owner cannot be demoted, even by themselves.
        let err = add_member(
            &pool,
            community,
            channel.id,
            &owner,
            MemberRole::Member,
            Some(&owner),
        )
        .await
        .expect_err("last owner must not be demotable");
        println!("last-owner demotion rejected: {err}");
    }

    /// Isolates the actor-authorization guard from the last-owner guard.
    ///
    /// `repro_unprivileged_member_can_demote_owner` demotes the *sole* owner, so
    /// the last-owner guard alone is enough to reject it: stubbing out the actor
    /// check leaves that test green and the authorization hole invisible. Here a
    /// second owner remains, so the last-owner guard cannot fire and only the
    /// actor check stands between an unprivileged member and a co-owner's role.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unprivileged_member_cannot_demote_a_co_owner() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let co_owner = random_pubkey();
        let attacker = random_pubkey();

        for pk in [&owner, &co_owner, &attacker] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }

        let channel = create_test_channel(
            &pool,
            community_id,
            "co-owner-demotion-authz",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        add_member(
            &pool,
            community,
            channel.id,
            &co_owner,
            MemberRole::Owner,
            Some(&owner),
        )
        .await
        .expect("owner may promote a co-owner");

        add_member(
            &pool,
            community,
            channel.id,
            &attacker,
            MemberRole::Member,
            None,
        )
        .await
        .expect("attacker self-joins the open channel");

        // Two owners remain, so the last-owner guard cannot reject this. Only
        // the actor-authorization check can.
        let err = add_member(
            &pool,
            community,
            channel.id,
            &co_owner,
            MemberRole::Member,
            Some(&attacker),
        )
        .await
        .expect_err("an unprivileged member must not demote a co-owner");
        println!("co-owner demotion by unprivileged actor rejected: {err}");

        let members = get_members(&pool, community, channel.id)
            .await
            .expect("members");
        let role_of = |pk: &Vec<u8>| {
            members
                .iter()
                .find(|m| &m.pubkey == pk)
                .map(|m| m.role.clone())
        };
        assert_eq!(
            role_of(&co_owner).as_deref(),
            Some("owner"),
            "co-owner must keep their role"
        );
        assert_eq!(
            members.iter().filter(|m| m.role == "owner").count(),
            2,
            "both owners must survive"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn admins_cannot_change_ownership_or_remove_owners() {
        let pool = setup_pool().await;
        let (community, channel_id, owner, co_owner) =
            channel_with_two_owners(&pool, "owner-precedence").await;
        let admin = random_pubkey();
        let member = random_pubkey();
        let newcomer = random_pubkey();
        for pk in [&admin, &member, &newcomer] {
            ensure_user(&pool, community, pk)
                .await
                .expect("ensure user");
        }
        add_member(
            &pool,
            community,
            channel_id,
            &admin,
            MemberRole::Admin,
            Some(&owner),
        )
        .await
        .expect("owner grants admin");
        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Member,
            Some(&admin),
        )
        .await
        .expect("admin adds member");

        // Granting owner to self, another member, or a new member must fail.
        // So must demoting/removing a co-owner even while another owner remains.
        for (target, requested) in [
            (&admin, MemberRole::Owner),
            (&member, MemberRole::Owner),
            (&newcomer, MemberRole::Owner),
            (&co_owner, MemberRole::Admin),
        ] {
            let err = add_member(
                &pool,
                community,
                channel_id,
                target,
                requested,
                Some(&admin),
            )
            .await
            .expect_err("admin must not change ownership");
            assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        }
        let err = remove_member(&pool, community, channel_id, &co_owner, &admin)
            .await
            .expect_err("admin must not remove an owner");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
        let members = get_members(&pool, community, channel_id)
            .await
            .expect("members");
        for (pk, role) in [
            (&owner, "owner"),
            (&co_owner, "owner"),
            (&admin, "admin"),
            (&member, "member"),
        ] {
            assert!(members.iter().any(|m| &m.pubkey == pk && m.role == role));
        }
        assert!(!members.iter().any(|m| m.pubkey == newcomer));

        // Admins keep ordinary role management and removal authority.
        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Admin,
            Some(&admin),
        )
        .await
        .expect("admin promotes another admin");
        remove_member(&pool, community, channel_id, &member, &admin)
            .await
            .expect("admin removes another admin");
        // Owners can remove co-owners; the last-owner guard still applies.
        remove_member(&pool, community, channel_id, &co_owner, &owner)
            .await
            .expect("owner removes co-owner");
        remove_member(&pool, community, channel_id, &owner, &owner)
            .await
            .expect_err("last-owner guard remains in force");
    }

    /// An agent that is a channel's only owner, with its verified owner
    /// added as `human_role` (when given). Returns
    /// `(community, channel_id, agent, human)`.
    async fn last_owner_agent(
        pool: &PgPool,
        human_role: Option<MemberRole>,
    ) -> (CommunityId, Uuid, Vec<u8>, Vec<u8>) {
        let community = CommunityId::from_uuid(make_test_community(pool).await);
        let (agent, human) = (random_pubkey(), random_pubkey());
        for pk in [&agent, &human] {
            ensure_user(pool, community, pk).await.expect("ensure user");
        }
        set_agent_owner(pool, community, &agent, &human)
            .await
            .expect("set agent owner");
        let channel = create_test_channel(
            pool,
            *community.as_uuid(),
            "agent-owned",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &agent,
            None,
        )
        .await
        .expect("create channel");
        if let Some(role) = human_role {
            add_member(pool, community, channel.id, &human, role, Some(&agent))
                .await
                .expect("add human");
        }
        (community, channel.id, agent, human)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_owner_removes_its_last_owner_agent_and_becomes_owner() {
        let pool = setup_pool().await;
        for role in [MemberRole::Member, MemberRole::Admin] {
            let (community, channel_id, agent, human) = last_owner_agent(&pool, Some(role)).await;
            remove_member(&pool, community, channel_id, &agent, &human)
                .await
                .expect("owner removes its last-owner agent");
            let members = get_members(&pool, community, channel_id)
                .await
                .expect("members");
            assert_eq!(members.len(), 1, "{role:?}");
            assert_eq!(members[0].pubkey, human);
            assert_eq!(members[0].role, "owner");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_owner_removes_its_co_owner_agent_without_promotion() {
        let pool = setup_pool().await;
        let (community, channel_id, owner, agent) =
            channel_with_two_owners(&pool, "agent-co-owner").await;
        let human = random_pubkey();
        ensure_user(&pool, community, &human)
            .await
            .expect("ensure user");
        set_agent_owner(&pool, community, &agent, &human)
            .await
            .expect("set agent owner");
        add_member(
            &pool,
            community,
            channel_id,
            &human,
            MemberRole::Member,
            Some(&owner),
        )
        .await
        .expect("add human");
        remove_member(&pool, community, channel_id, &agent, &human)
            .await
            .expect("owner removes its co-owner agent");
        let members = get_members(&pool, community, channel_id)
            .await
            .expect("members");
        assert!(!members.iter().any(|m| m.pubkey == agent));
        assert!(members
            .iter()
            .any(|m| m.pubkey == owner && m.role == "owner"));
        assert!(members
            .iter()
            .any(|m| m.pubkey == human && m.role == "member"));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn only_a_full_member_owner_may_remove_its_owner_role_agent() {
        let pool = setup_pool().await;
        for role in [Some(MemberRole::Writer), Some(MemberRole::Guest), None] {
            let (community, channel_id, agent, human) = last_owner_agent(&pool, role).await;
            let err = remove_member(&pool, community, channel_id, &agent, &human)
                .await
                .expect_err("refused");
            assert!(matches!(err, DbError::AccessDenied(_)), "{role:?}: {err:?}");
            let members = get_members(&pool, community, channel_id)
                .await
                .expect("members");
            assert!(
                members
                    .iter()
                    .any(|m| m.pubkey == agent && m.role == "owner"),
                "{role:?}"
            );
            assert!(
                !members
                    .iter()
                    .any(|m| m.pubkey == human && m.role == "owner"),
                "{role:?}"
            );
        }
        // The agent still cannot leave as the last owner.
        let (community, channel_id, agent, _) =
            last_owner_agent(&pool, Some(MemberRole::Member)).await;
        let err = remove_member(&pool, community, channel_id, &agent, &agent)
            .await
            .expect_err("last owner may not leave");
        assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
    }

    /// Sets up an open channel with exactly two owners, returning
    /// `(community, channel_id, owner_a, owner_b)`.
    async fn channel_with_two_owners(
        pool: &PgPool,
        name: &str,
    ) -> (CommunityId, Uuid, Vec<u8>, Vec<u8>) {
        let community_id = make_test_community(pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_a = random_pubkey();
        let owner_b = random_pubkey();
        for pk in [&owner_a, &owner_b] {
            ensure_user(pool, community, pk).await.expect("ensure user");
        }

        let channel = create_test_channel(
            pool,
            community_id,
            name,
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner_a,
            None,
        )
        .await
        .expect("create channel");

        add_member(
            pool,
            community,
            channel.id,
            &owner_b,
            MemberRole::Owner,
            Some(&owner_a),
        )
        .await
        .expect("promote second owner");

        (community, channel.id, owner_a, owner_b)
    }

    fn signed_roster(
        keys: &Keys,
        channel_id: Uuid,
        members: &[(&[u8], &str, &str)],
    ) -> nostr::Event {
        use nostr::{EventBuilder, Kind, Tag};

        let mut tags = vec![Tag::parse(["d", &channel_id.to_string()]).expect("d tag")];
        for (pubkey, relay, role) in members {
            tags.push(Tag::parse(["p", &hex::encode(pubkey), relay, role]).expect("p tag"));
        }
        EventBuilder::new(Kind::Custom(39002), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign roster")
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn app_roster_guard_locked_writer_rejects_stale_and_accepts_current_without_trigger() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let owner = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_uuid,
            "app-roster-locked",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        let keys = Keys::generate();
        let stale = signed_roster(&keys, channel.id, &[]);
        let mut snapshot =
            lock_member_snapshot(&pool, community, channel.id, &keys.public_key().to_bytes())
                .await
                .expect("lock snapshot");
        assert_eq!(
            snapshot.tx.scope(),
            crate::WriteScope::Channel(community, channel.id),
            "the snapshot transaction records the locked channel"
        );
        let error = snapshot
            .replace_member_event(&stale)
            .await
            .expect_err("app must reject stale roster without trigger");
        assert!(matches!(error.driver(), Some(sqlx::Error::Database(db))
            if db.code().as_deref() == Some("23514")
            && db.message() == "kind 39002 roster does not match canonical channel membership"));
        drop(snapshot);

        let current = signed_roster(&keys, channel.id, &[(&owner, "", "owner")]);
        let mut snapshot =
            lock_member_snapshot(&pool, community, channel.id, &keys.public_key().to_bytes())
                .await
                .expect("lock current snapshot");
        assert!(
            snapshot
                .replace_member_event(&current)
                .await
                .expect("current roster")
                .1
        );
        snapshot.release().await.expect("commit current roster");
        let live_id: Vec<u8> = sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id=$1 AND channel_id=$2 \
             AND kind=39002 AND deleted_at IS NULL",
        )
        .bind(community_uuid)
        .bind(channel.id)
        .fetch_one(&pool)
        .await
        .expect("load current roster");
        assert_eq!(live_id, current.id.as_bytes().to_vec());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn app_roster_guard_verdicts_for_roster_input_table() {
        use nostr::{EventBuilder, Kind, Tag};
        use serde_json::json;

        let pool = setup_pool().await;
        let owner = random_pubkey();
        let owner_hex = hex::encode(&owner);
        let extra_hex = hex::encode(random_pubkey());
        let invalid = "kind 39002 roster contains an invalid p tag";
        let mismatch = "kind 39002 roster does not match canonical channel membership";
        let mut cases = vec![
            (
                "three-field p",
                json!([["p", owner_hex, ""]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "five-field p",
                json!([["p", owner_hex, "", "owner", "extra"]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "63-char pubkey",
                json!([["p", &owner_hex[..63], "", "owner"]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "non-hex pubkey",
                json!([["p", "z".repeat(64), "", "owner"]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "nonempty relay",
                json!([["p", owner_hex, "wss://relay.invalid", "owner"]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "unknown role",
                json!([["p", owner_hex, "", "moderator"]]),
                Some("owner"),
                Some(invalid),
            ),
            (
                "duplicate member",
                json!([["p", owner_hex, "", "owner"], ["p", owner_hex, "", "owner"]]),
                Some("owner"),
                Some(mismatch),
            ),
            (
                "role mismatch",
                json!([["p", owner_hex, "", "admin"]]),
                Some("owner"),
                Some(mismatch),
            ),
            ("missing member", json!([]), Some("owner"), Some(mismatch)),
            (
                "extra member",
                json!([
                    ["p", owner_hex, "", "owner"],
                    ["p", extra_hex, "", "member"]
                ]),
                Some("owner"),
                Some(mismatch),
            ),
            (
                "uppercase real member",
                json!([["p", owner_hex.to_uppercase(), "", "owner"]]),
                Some("owner"),
                None,
            ),
            (
                "non-p tags ignored",
                json!([
                    ["p", owner_hex, "", "owner"],
                    ["name", "ignored"],
                    ["x"],
                    ["P", "not a p tag"]
                ]),
                Some("owner"),
                None,
            ),
            ("empty roster and membership", json!([]), None, None),
            (
                "nonempty roster and empty membership",
                json!([["p", owner_hex, "", "owner"]]),
                None,
                Some(mismatch),
            ),
        ];
        for role in ["owner", "admin", "bot", "member", "guest"] {
            cases.push((role, json!([["p", owner_hex, "", role]]), Some(role), None));
        }
        assert_ne!(
            owner_hex,
            owner_hex.to_uppercase(),
            "uppercase case must change the input"
        );

        let database_error = |error: sqlx::Error| match error {
            sqlx::Error::Database(error) => (
                error.code().expect("SQLSTATE").into_owned(),
                error.message().to_owned(),
            ),
            error => panic!("expected a database verdict, got {error:?}"),
        };
        let keys = Keys::generate();
        let db = Db::from_pool(pool.clone());
        for (name, tags, role, expected_error) in cases {
            let community_uuid = make_test_community(&pool).await;
            let community = CommunityId::from_uuid(community_uuid);
            let channel = create_test_channel(
                &pool,
                community_uuid,
                name,
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &owner,
                None,
            )
            .await
            .expect("create case channel");
            if let Some(role) = role {
                sqlx::query("UPDATE channel_members SET role=$3::member_role WHERE community_id=$1 AND channel_id=$2")
                    .bind(community_uuid)
                    .bind(channel.id)
                    .bind(role)
                    .execute(&pool)
                    .await
                    .expect("set canonical case role");
            } else {
                sqlx::query("UPDATE channel_members SET removed_at=NOW() WHERE community_id=$1 AND channel_id=$2")
                    .bind(community_uuid)
                    .bind(channel.id)
                    .execute(&pool)
                    .await
                    .expect("empty active membership");
            }
            let mut tags: Vec<Vec<String>> = serde_json::from_value(tags).expect("case tag arrays");
            tags.insert(0, vec!["d".into(), channel.id.to_string()]);
            let event = EventBuilder::new(Kind::Custom(39002), "")
                .tags(tags.iter().map(|tag| Tag::parse(tag).expect("case tag")))
                .sign_with_keys(&keys)
                .expect("sign case");
            let app = db
                .replace_addressable_event(Scope::Channel(community, channel.id), &event)
                .await
                .map(|(_, inserted)| inserted)
                .map_err(|error| match error.into_driver() {
                    Ok(error) => database_error(error),
                    Err(error) => {
                        panic!("expected app database verdict for {name}, got {error:?}")
                    }
                });
            let expected =
                expected_error.map_or(Ok(true), |message| Err(("23514".into(), message.into())));
            assert_eq!(app, expected, "app roster check: {name}");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn app_roster_guard_covers_generic_and_parameterized_writers_without_trigger() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let owner = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_uuid,
            "app-roster-generic",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        let stale = signed_roster(&Keys::generate(), channel.id, &[]);
        let db = Db::from_pool(pool.clone());

        for result in [
            db.insert_event(Scope::Channel(community, channel.id), &stale)
                .await,
            db.insert_event_with_thread_metadata(
                Scope::Channel(community, channel.id),
                &stale,
                None,
            )
            .await,
            db.replace_parameterized_event(
                Scope::Channel(community, channel.id),
                &stale,
                &channel.id.to_string(),
            )
            .await,
        ] {
            let error = result.expect_err("every event writer must reject stale roster");
            assert!(matches!(error.driver(), Some(sqlx::Error::Database(db))
                if db.code().as_deref() == Some("23514")
                && db.message() == "kind 39002 roster does not match canonical channel membership"));
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn app_roster_guard_rechecks_after_concurrent_membership_commit_without_trigger() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let owner = random_pubkey();
        let newcomer = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_uuid,
            "app-roster-race",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        let old = signed_roster(&Keys::generate(), channel.id, &[(&owner, "", "owner")]);

        let mut holder = pool.begin().await.expect("hold membership transaction");
        acquire_channel_membership_lock(&mut holder, community, channel.id)
            .await
            .expect("hold membership key");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by) \
             VALUES ($1, $2, $3, 'member', $4)",
        )
        .bind(community_uuid)
        .bind(channel.id)
        .bind(&newcomer)
        .bind(&owner)
        .execute(&mut *holder)
        .await
        .expect("stage newer canonical roster");

        let writer_pool = pool.clone();
        let old_id = old.id.as_bytes().to_vec();
        let writer = tokio::spawn(async move {
            Db::from_pool(writer_pool)
                .replace_addressable_event(Scope::Channel(community, channel.id), &old)
                .await
        });
        // A waiting advisory lock proves the old publication has reached the
        // app fence before the newer canonical membership commits.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype='advisory' \
                     AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))",
                )
                .fetch_one(&pool)
                .await
                .expect("observe waiting roster writer");
                if waiting { break; }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("old roster writer must wait for membership key");
        holder
            .commit()
            .await
            .expect("commit newer canonical roster");

        let error = writer
            .await
            .expect("join old writer")
            .expect_err("old in-flight roster must be rejected");
        assert!(matches!(error.driver(), Some(sqlx::Error::Database(db))
            if db.code().as_deref() == Some("23514")
            && db.message() == "kind 39002 roster does not match canonical channel membership"));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE id=$1")
            .bind(old_id)
            .fetch_one(&pool)
            .await
            .expect("count rejected old roster");
        assert_eq!(count, 0);
    }

    /// A captured roster holds the same lock as membership writers until the
    /// publisher explicitly releases it. This is the freshness fence used by
    /// rolling-deploy reconciliation.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn locked_member_snapshot_blocks_post_capture_membership_mutation() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let newcomer = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "snapshot-freshness-fence",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        let snapshot_pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect one-connection pool");
        let relay_keys = Keys::generate();
        let mut snapshot = lock_member_snapshot(
            &snapshot_pool,
            community,
            channel.id,
            &relay_keys.public_key().to_bytes(),
        )
        .await
        .expect("capture locked roster");
        assert_eq!(snapshot.members.len(), 1);
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags(vec![
                nostr::Tag::parse(["d", &channel.id.to_string()]).expect("d tag"),
                nostr::Tag::parse(["p", &hex::encode(&owner), "", "owner"]).expect("p tag"),
            ])
            .sign_with_keys(&relay_keys)
            .expect("sign roster");
        let other_channel = nostr::EventBuilder::new(nostr::Kind::Custom(39002), "")
            .tags(vec![
                nostr::Tag::parse(["d", &Uuid::new_v4().to_string()]).expect("d tag"),
                nostr::Tag::parse(["p", &hex::encode(&owner), "", "owner"]).expect("p tag"),
            ])
            .sign_with_keys(&relay_keys)
            .expect("sign roster for another channel");
        assert!(
            matches!(
                snapshot.replace_member_event(&other_channel).await,
                Err(DbError::InvalidData(_))
            ),
            "a roster whose d tag names another channel must not replace the locked one"
        );
        let (_, inserted) = snapshot
            .replace_member_event(&event)
            .await
            .expect("replace roster on held connection");
        assert!(inserted);

        let mut contender = pool.begin().await.expect("begin membership writer");
        let acquired: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!(
                    "{CHANNEL_MEMBERSHIP_LOCK_NAMESPACE}{}:{}",
                    community.as_uuid(),
                    channel.id
                ))
                .fetch_one(&mut *contender)
                .await
                .expect("try membership writer lock");
        assert!(
            !acquired,
            "membership mutation must wait until the captured roster is published"
        );
        contender.rollback().await.expect("rollback contender");

        snapshot.release().await.expect("release snapshot fence");
        add_member(
            &pool,
            community,
            channel.id,
            &newcomer,
            MemberRole::Member,
            None,
        )
        .await
        .expect("membership mutation after publication");
        assert_eq!(
            get_members(&pool, community, channel.id)
                .await
                .expect("fresh roster")
                .len(),
            2
        );
    }

    /// Captured roster publication must hold the same shared community-deletion
    /// lock as serving event writes so deletion fencing can serialize against it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn locked_member_snapshot_holds_shared_community_fence_lock() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "snapshot-community-fence-lock",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        let snapshot_pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect one-connection pool");
        let relay_keys = Keys::generate();
        let snapshot = lock_member_snapshot(
            &snapshot_pool,
            community,
            channel.id,
            &relay_keys.public_key().to_bytes(),
        )
        .await
        .expect("capture locked roster");

        let mut contender = pool.begin().await.expect("begin deletion contender");
        let exclusive_taken: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(crate::deletion::community_deletion_lock_key(community))
                .fetch_one(&mut *contender)
                .await
                .expect("try exclusive community deletion lock");
        assert!(
            !exclusive_taken,
            "snapshot publication must hold a shared community deletion lock"
        );
        contender.rollback().await.expect("rollback contender");

        snapshot.release().await.expect("release snapshot fence");
    }

    /// The lock must be shared with `remove_member`: a demotion racing an owner
    /// removal goes through a separate count/update path, so both must serialize
    /// on the same key or they can jointly empty the owner set.
    ///
    /// Deterministic rather than timing-based: an outer transaction takes the
    /// per-channel membership key first, then each membership writer must block
    /// until it is released. Verified by mutation — dropping the lock from either
    /// function makes that call return immediately and fails this test.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn membership_writes_serialize_on_the_shared_channel_lock() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, owner_b) =
            channel_with_two_owners(&pool, "membership-lock-shared").await;

        for label in ["add_member", "remove_member"] {
            // Hold the same advisory key an in-tree membership write would take.
            let mut holder = pool.begin().await.expect("begin lock holder");
            acquire_channel_membership_lock(&mut holder, community, channel_id)
                .await
                .expect("holder acquires membership key");

            let pool2 = pool.clone();
            let (target, actor) = (owner_a.clone(), owner_b.clone());
            let mut writer = tokio::spawn(async move {
                match label {
                    "add_member" => add_member(
                        &pool2,
                        community,
                        channel_id,
                        &target,
                        MemberRole::Member,
                        Some(&actor),
                    )
                    .await
                    .map(|_| ()),
                    _ => remove_member(&pool2, community, channel_id, &target, &actor).await,
                }
            });

            // While the key is held, the writer must make no progress.
            let blocked =
                tokio::time::timeout(std::time::Duration::from_millis(750), &mut writer).await;
            assert!(
                blocked.is_err(),
                "{label} completed while the channel membership key was held — \
                 it is not serializing on the shared lock"
            );
            println!("{label} blocked on the held membership key, as required");

            // Releasing the key lets it proceed.
            holder.rollback().await.expect("release membership key");
            tokio::time::timeout(std::time::Duration::from_secs(10), writer)
                .await
                .expect("writer must proceed once the key is released")
                .expect("writer task panicked")
                .expect("writer must succeed after the key is released");

            // Restore two owners for the next iteration.
            add_member(
                &pool,
                community,
                channel_id,
                &owner_a,
                MemberRole::Owner,
                Some(&owner_b),
            )
            .await
            .expect("restore second owner");
        }
    }

    /// Every *mutable* authorization read must sit behind the membership lock.
    /// A remover that reads its elevated role before acquiring the lock can be
    /// demoted by a concurrent writer and still proceed on the stale role.
    ///
    /// Deterministic: the holder takes the key, `remove_member` blocks on it, the
    /// holder then demotes the remover and commits. Once the key is released the
    /// remover must re-read its (now unprivileged) role and be rejected.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn remove_member_rejects_an_actor_demoted_while_it_waited() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, owner_b) =
            channel_with_two_owners(&pool, "stale-actor-role").await;
        // owner_b removes a plain member, so the last-owner guard is not what
        // rejects this — only the actor's own role can.
        let victim = random_pubkey();
        ensure_user(&pool, community, &victim)
            .await
            .expect("ensure victim");
        add_member(
            &pool,
            community,
            channel_id,
            &victim,
            MemberRole::Member,
            Some(&owner_a),
        )
        .await
        .expect("add victim");

        let mut holder = pool.begin().await.expect("begin lock holder");
        acquire_channel_membership_lock(&mut holder, community, channel_id)
            .await
            .expect("holder acquires membership key");

        let pool2 = pool.clone();
        let (actor, target) = (owner_b.clone(), victim.clone());
        let mut remover = tokio::spawn(async move {
            remove_member(&pool2, community, channel_id, &target, &actor).await
        });

        // Must be waiting on the key, not already authorized past it.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(750), &mut remover)
                .await
                .is_err(),
            "remove_member must block on the membership key before authorizing"
        );

        // Demote the waiting actor to a plain member and release the key.
        sqlx::query(
            "UPDATE channel_members SET role = 'member' \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .bind(&owner_b)
        .execute(&mut *holder)
        .await
        .expect("demote the waiting actor");
        holder.commit().await.expect("commit demotion");

        let result = tokio::time::timeout(std::time::Duration::from_secs(10), remover)
            .await
            .expect("remover must proceed once the key is released")
            .expect("remover task panicked");

        let err = result.expect_err("a demoted actor must not remove another member");
        println!("stale-role removal rejected: {err}");

        // The victim must still be an active member.
        let members = get_members(&pool, community, channel_id)
            .await
            .expect("members");
        assert!(
            members.iter().any(|m| m.pubkey == victim),
            "victim must not have been removed by a demoted actor"
        );
    }

    /// A soft-removed row keeps its stored `role`, but that role is history,
    /// not live authority — `removed_at` says it is no longer in force. So
    /// reactivation must land at the baseline the caller was authorized for,
    /// never at the role the row happens to remember.
    ///
    /// Regression for the sharper vulnerability the alternative would create:
    /// an owner kicked by another owner self-rejoins through the kind:9021
    /// path (`Member`, no inviter) and must come back as a plain member. If
    /// `add_member` inferred authority from the removed row, soft-deleted
    /// ownership would be a resurrection token.
    ///
    /// Two owners on purpose, so the last-owner guard can never be what
    /// decides the outcome — only role resolution can.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn kicked_owner_rejoins_as_member_not_owner() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, owner_b) =
            channel_with_two_owners(&pool, "kicked-owner-rejoin").await;

        // owner_a kicks owner_b (allowed: owner_a remains as the last owner).
        remove_member(&pool, community, channel_id, &owner_b, &owner_a)
            .await
            .expect("an owner may remove another owner");

        let stored: String = sqlx::query_scalar(
            "SELECT role::text FROM channel_members \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .bind(&owner_b)
        .fetch_one(&pool)
        .await
        .expect("stored role survives soft removal");
        assert_eq!(
            stored, "owner",
            "the removed row still remembers `owner` — which is exactly why \
             authorization must not read it"
        );

        // The kind:9021 self-rejoin path: `Member`, no inviter.
        add_member(
            &pool,
            community,
            channel_id,
            &owner_b,
            MemberRole::Member,
            None,
        )
        .await
        .expect("a removed member may rejoin an open channel");

        let rejoined = get_member_role(&pool, community, channel_id, &owner_b)
            .await
            .expect("read role after rejoin");
        assert_eq!(
            rejoined.as_deref(),
            Some("member"),
            "a kicked owner must rejoin at baseline privilege, not regain ownership"
        );
    }

    /// A rejoin starts a new membership: `member_since` is stamped when a
    /// removed member is added again, and only then. A first join leaves it
    /// unset (the start is the join), and re-adding an active member, as a
    /// role change does, keeps it. `joined_at` keeps the first join, so
    /// `COALESCE(member_since, joined_at)` is the current start.
    /// Mutation: drop the `member_since` assignment from the writer, or
    /// stamp it on a row that was not removed → RED.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn a_rejoin_starts_a_new_membership_for_every_writer() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, _owner_b) =
            channel_with_two_owners(&pool, "member-since-rejoin").await;
        let db = Db::from_pool(pool.clone());
        let member = random_pubkey();
        let state = |pubkey: Vec<u8>| {
            let pool = pool.clone();
            async move {
                sqlx::query_as::<_, (DateTime<Utc>, Option<DateTime<Utc>>)>(
                    "SELECT joined_at, member_since FROM channel_members \
                     WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
                )
                .bind(community.as_uuid())
                .bind(channel_id)
                .bind(pubkey)
                .fetch_one(&pool)
                .await
                .expect("member row")
            }
        };
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(20));

        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Member,
            Some(&owner_a),
        )
        .await
        .expect("join");
        let (joined, since) = state(member.clone()).await;
        assert_eq!(since, None, "a first join leaves member_since unset");

        // Re-adding an active member (a role change) is not a rejoin.
        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Admin,
            Some(&owner_a),
        )
        .await
        .expect("role change");
        assert_eq!(state(member.clone()).await, (joined, None));

        // The put writer: remove, then add again.
        pause().await;
        remove_member(&pool, community, channel_id, &member, &owner_a)
            .await
            .expect("remove");
        pause().await;
        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Member,
            Some(&owner_a),
        )
        .await
        .expect("rejoin");
        let (kept, since) = state(member.clone()).await;
        assert_eq!(kept, joined, "joined_at keeps the first join");
        let first_rejoin = since.expect("a rejoin stamps member_since");
        assert!(first_rejoin > joined);

        // The same member, active again: another role change keeps it.
        add_member(
            &pool,
            community,
            channel_id,
            &member,
            MemberRole::Admin,
            Some(&owner_a),
        )
        .await
        .expect("role change after rejoin");
        assert_eq!(state(member.clone()).await.1, Some(first_rejoin));

        // The auto-membership writer (huddle join): remove, then join again.
        pause().await;
        remove_member(&pool, community, channel_id, &member, &owner_a)
            .await
            .expect("remove again");
        pause().await;
        let mut tx = db
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await
            .expect("begin join");
        let mut locks = lock_channel_memberships_in_transaction(&mut tx, &[channel_id])
            .await
            .expect("membership lock");
        locks
            .insert_auto_membership(channel_id, &member, &owner_a)
            .await
            .expect("auto join");
        drop(locks);
        tx.commit().await.expect("commit join");
        let (kept, since) = state(member.clone()).await;
        assert_eq!(kept, joined);
        assert!(
            since.expect("the second rejoin stamps it") > first_rejoin,
            "each rejoin moves the start"
        );
    }

    /// A first join is stamped when its row is written, not when its
    /// transaction began. An add that waits on the channel's membership lock
    /// while a message arrives is dated after that message, so a group
    /// mention the relay received during the wait does not count for the new
    /// member. The same message counts for the owners, who were there. A
    /// removal after the message does not undo a member's start, and
    /// `member_of_any_at` reads the same rule at delivery.
    /// Mutation: restore `now()` (the transaction start) as the default of
    /// `channel_members.joined_at` → RED.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn a_first_join_is_dated_at_the_write_not_the_transaction_start() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, owner_b) =
            channel_with_two_owners(&pool, "first-join-write-time").await;
        sqlx::query(
            "UPDATE channels SET channel_type = 'group', mentionable = true \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .execute(&pool)
        .await
        .expect("make the channel a mentionable group");
        let newcomer = random_pubkey();

        // The add begins and waits on the membership key; the message arrives
        // while it waits; then the add proceeds.
        let mut holder = pool.begin().await.expect("begin lock holder");
        acquire_channel_membership_lock(&mut holder, community, channel_id)
            .await
            .expect("holder acquires membership key");
        let (add_pool, target, actor) = (pool.clone(), newcomer.clone(), owner_a.clone());
        let mut add = tokio::spawn(async move {
            add_member(
                &add_pool,
                community,
                channel_id,
                &target,
                MemberRole::Member,
                Some(&actor),
            )
            .await
        });
        let blocked = tokio::time::timeout(std::time::Duration::from_millis(750), &mut add).await;
        assert!(blocked.is_err(), "the add must wait on the membership key");
        let received_at = Utc::now();
        holder.rollback().await.expect("release membership key");
        let record = add.await.expect("join add").expect("add");
        assert!(
            record.joined_at > received_at,
            "the first join is dated at the write, after the message"
        );

        let at = |received_at: DateTime<Utc>| {
            let pool = pool.clone();
            async move {
                let mut members: Vec<Vec<u8>> = mentioned_group_members_capped(
                    &pool,
                    community,
                    &[channel_id],
                    &[(channel_id, received_at)],
                    MENTIONED_GROUP_READ_CAP,
                    std::time::Duration::from_secs(5),
                )
                .await
                .expect("group read")
                .into_iter()
                .map(|(_, _, pubkey)| pubkey)
                .collect();
                members.sort();
                members
            }
        };
        let mut owners = vec![owner_a.clone(), owner_b.clone()];
        owners.sort();
        assert_eq!(
            at(received_at).await,
            owners,
            "a message received during the add's wait does not count for the new member"
        );
        let mut everyone = owners.clone();
        everyone.push(newcomer.clone());
        everyone.sort();
        assert_eq!(at(Utc::now()).await, everyone, "a later message does");

        let was_member = |pubkey: Vec<u8>, at: DateTime<Utc>| {
            let pool = pool.clone();
            async move {
                member_of_any_at(&pool, community, &[channel_id], &pubkey, at)
                    .await
                    .expect("membership at")
            }
        };
        assert!(!was_member(newcomer.clone(), received_at).await);
        assert!(was_member(owner_a.clone(), received_at).await);
        let after_join = Utc::now();
        assert!(was_member(newcomer.clone(), after_join).await);
        remove_member(&pool, community, channel_id, &newcomer, &owner_a)
            .await
            .expect("remove");
        assert!(
            was_member(newcomer.clone(), after_join).await,
            "removed after the message: still a member when it arrived"
        );
        assert!(
            !was_member(newcomer.clone(), Utc::now()).await,
            "a message after the removal does not count"
        );
        assert!(
            !member_of_any_at(&pool, community, &[], &owner_a, after_join)
                .await
                .expect("no groups"),
            "no groups, no membership"
        );
        sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(channel_id)
            .execute(&pool)
            .await
            .expect("delete group");
        assert!(
            !was_member(owner_a.clone(), received_at).await,
            "a deleted group no longer counts"
        );
    }

    /// A removed creator is not re-admitted to a private channel by being its
    /// creator. A kind:9021 self-join can pass the relay's open-channel check
    /// and reach `put_member` after the channel became private; it must be
    /// refused there, not turned into a creator bootstrap that restores
    /// ownership. The same holds for a self-add that names the creator as
    /// inviter and for one that asks for `owner`.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn removed_creator_cannot_rejoin_a_private_channel() {
        let pool = setup_pool().await;
        let (community, channel_id, creator, other_owner) =
            channel_with_two_owners(&pool, "removed-creator-private").await;

        remove_member(&pool, community, channel_id, &creator, &other_owner)
            .await
            .expect("an owner may remove the creator");
        crate::channel::update_channel(
            &pool,
            community,
            channel_id,
            crate::channel::ChannelUpdate {
                visibility: Some("private".into()),
                ..Default::default()
            },
            &other_owner,
        )
        .await
        .expect("make the channel private");

        for (requested, invited_by) in [
            (None, None),
            (None, Some(creator.as_slice())),
            (Some(MemberRole::Owner), Some(creator.as_slice())),
        ] {
            let result = put_member(
                &pool, community, channel_id, &creator, requested, invited_by,
            )
            .await;
            assert!(
                matches!(result, Err(DbError::AccessDenied(_))),
                "a removed creator must not rejoin a private channel \
                 (requested {requested:?}, inviter set {}): {result:?}",
                invited_by.is_some()
            );
        }
        let role = get_member_role(&pool, community, channel_id, &creator)
            .await
            .expect("read creator role");
        assert_eq!(role, None, "the removed creator must stay removed");
    }

    /// The other side of the same boundary: reactivation may reach an elevated
    /// role, but only because a *currently* elevated granter asked for it.
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn removed_owner_is_restored_only_by_a_current_owner() {
        let pool = setup_pool().await;
        let (community, channel_id, owner_a, owner_b) =
            channel_with_two_owners(&pool, "removed-owner-restore").await;

        remove_member(&pool, community, channel_id, &owner_b, &owner_a)
            .await
            .expect("an owner may remove another owner");

        // An unprivileged member cannot re-add them at `owner`.
        let rando = random_pubkey();
        ensure_user(&pool, community, &rando)
            .await
            .expect("ensure rando");
        add_member(
            &pool,
            community,
            channel_id,
            &rando,
            MemberRole::Member,
            None,
        )
        .await
        .expect("rando self-joins open channel");
        let denied = add_member(
            &pool,
            community,
            channel_id,
            &owner_b,
            MemberRole::Owner,
            Some(&rando),
        )
        .await;
        assert!(
            matches!(denied, Err(DbError::AccessDenied(_))),
            "an unprivileged actor must not re-add anyone at `owner`, got {denied:?}"
        );

        // The remaining owner can.
        add_member(
            &pool,
            community,
            channel_id,
            &owner_b,
            MemberRole::Owner,
            Some(&owner_a),
        )
        .await
        .expect("a current owner may restore ownership");
        let restored = get_member_role(&pool, community, channel_id, &owner_b)
            .await
            .expect("read role after restore");
        assert_eq!(restored.as_deref(), Some("owner"));
    }

    /// Insert identical community + channel rows into a database so the same
    /// (community, channel) ids resolve in both writer and replica.
    async fn seed_community_channel(
        pool: &PgPool,
        community: Uuid,
        channel: Uuid,
        author: &nostr::Keys,
    ) {
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("replica-routing-{}.example", community.simple()))
            .execute(pool)
            .await
            .expect("insert community");
        crate::channel::create_channel_with_id(
            pool,
            CommunityId::from_uuid(community),
            channel,
            &format!("replica-routing-{channel}"),
            crate::channel::ChannelType::Stream,
            crate::channel::ChannelVisibility::Open,
            None,
            author.public_key().to_bytes().as_slice(),
            None,
            &[],
        )
        .await
        .expect("create channel");
    }

    /// Migration 0095 retires the 0032 roster trigger. Before it, the trigger
    /// and its function are installed; after it, both are gone and the
    /// database accepts a raw kind:39002 insert that disagrees with
    /// membership, because only the app-side check guards rosters now.
    ///
    /// Mutation: remove the DROP statements from 0095 → the trigger refuses
    /// the insert → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0095_retires_the_roster_trigger() {
        use nostr::{EventBuilder, Keys, Kind, Tag};

        async fn roster_trigger_installed(pool: &PgPool) -> bool {
            sqlx::query_scalar(
                "SELECT to_regprocedure('public.guard_channel_roster_snapshot()') IS NOT NULL \
                 OR EXISTS (SELECT 1 FROM pg_trigger \
                            WHERE tgname = 'trg_events_guard_channel_roster_snapshot')",
            )
            .fetch_one(pool)
            .await
            .expect("look up the roster trigger")
        }

        let (pool, _scratch) = ScratchDb::migrated_through(
            &crate::test_support::database_url(),
            "roster_fence_retired",
            94,
        )
        .await;
        assert!(
            roster_trigger_installed(&pool).await,
            "before 0095 the trigger is installed"
        );
        migration::run_migrations(&pool)
            .await
            .expect("apply migration 0095");
        assert!(
            !roster_trigger_installed(&pool).await,
            "0095 must drop the roster trigger and its function"
        );

        let community_uuid = Uuid::new_v4();
        let channel = Uuid::new_v4();
        let owner_keys = Keys::generate();
        seed_community_channel(&pool, community_uuid, channel, &owner_keys).await;
        let stranger = Keys::generate().public_key().to_hex();
        let event = EventBuilder::new(Kind::Custom(39002), "")
            .tags(vec![
                Tag::parse(["d", channel.to_string().as_str()]).expect("d tag"),
                Tag::parse(["p", stranger.as_str(), "", "owner"]).expect("p tag"),
            ])
            .sign_with_keys(&Keys::generate())
            .expect("sign roster");
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id, d_tag) \
             VALUES ($1, $2, $3, NOW(), 39002, $4, '', $5, NOW(), $6, $7)",
        )
        .bind(community_uuid)
        .bind(event.id.as_bytes().as_slice())
        .bind(event.pubkey.to_bytes().as_slice())
        .bind(serde_json::to_value(&event.tags).expect("tags"))
        .bind(event.sig.serialize().as_slice())
        .bind(channel)
        .bind(channel.to_string())
        .execute(&pool)
        .await
        .expect("without the trigger, a raw roster insert is not checked");
    }
}
