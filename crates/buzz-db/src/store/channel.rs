//! Channel lifecycle and metadata persistence.
//!
//! Channels have two visibility modes:
//! - `open`: searchable, anyone can join
//! - `private`: hidden, invite-only

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::{Db, Scope};
use buzz_core::{nip_fi::CommunityPolicy, CommunityId, StoredEvent};
use buzz_datastore_tracing::datastore_span;

// Re-export the canonical enum definitions from buzz-core.
// These live in core (zero I/O deps) so the SDK can share them
// without pulling in sqlx/tokio.
pub use buzz_core::channel::{
    decide_member_put, ChannelJoinRole, ChannelType, ChannelVisibility, MemberPut, MemberPutDenial,
    MemberRole,
};

// Keep the established channel module paths compatible while membership SQL
// and invariants live in their dedicated store module.
pub use crate::channel_members::{
    add_member, get_accessible_channel_ids, get_accessible_channels, get_bot_members,
    get_member_count, get_member_counts_bulk, get_member_role, get_members, get_members_bulk,
    get_users_bulk, is_member, list_large_channel_rosters_needing_reconciliation,
    lock_member_snapshot, membership_pairs, remove_member, AccessibleChannel, BotChannelEntry,
    BotMemberRecord, ChannelIdentity, LargeChannelRoster, LockedMemberSnapshot, MemberRecord,
    UserRecord,
};

/// A channel row as returned from the database.
#[derive(Debug, Clone)]
pub struct ChannelRecord {
    /// Unique channel identifier.
    pub id: Uuid,
    /// Human-readable channel name.
    pub name: String,
    /// Channel type string (e.g. `"stream"`, `"forum"`, `"dm"`).
    pub channel_type: String,
    /// Visibility string (`"open"` or `"private"`).
    pub visibility: String,
    /// Optional channel description.
    pub description: Option<String>,
    /// Optional canvas (rich document) content.
    pub canvas: Option<String>,
    /// Compressed public key bytes of the channel creator.
    pub created_by: Vec<u8>,
    /// When the channel was created.
    pub created_at: DateTime<Utc>,
    /// When the channel was last updated.
    pub updated_at: DateTime<Utc>,
    /// When the channel was archived, if applicable.
    pub archived_at: Option<DateTime<Utc>>,
    /// When the channel was soft-deleted, if applicable.
    pub deleted_at: Option<DateTime<Utc>>,
    /// NIP-29 group ID for external Nostr clients.
    pub nip29_group_id: Option<String>,
    /// Whether posts must be associated with a topic.
    pub topic_required: bool,
    /// Optional cap on the number of members.
    pub max_members: Option<i32>,
    /// Current channel topic (short, visible in header).
    pub topic: Option<String>,
    /// Compressed public key bytes of the user who last set the topic.
    pub topic_set_by: Option<Vec<u8>>,
    /// When the topic was last set.
    pub topic_set_at: Option<DateTime<Utc>>,
    /// Channel purpose / description of intent.
    pub purpose: Option<String>,
    /// Compressed public key bytes of the user who last set the purpose.
    pub purpose_set_by: Option<Vec<u8>>,
    /// When the purpose was last set.
    pub purpose_set_at: Option<DateTime<Utc>>,
    /// TTL in seconds for ephemeral channels. `None` means permanent.
    pub ttl_seconds: Option<i32>,
    /// Deadline by which a new message must arrive or the channel is auto-archived.
    pub ttl_deadline: Option<DateTime<Utc>>,
    /// Labels published as `["t", <label>]` after the channel type tag.
    pub labels: Vec<String>,
    /// The role a new person gets (`"member"` or `"guest"`). Parse with
    /// [`buzz_core::channel::ChannelJoinRole::parse_fail_closed`].
    pub join_role: String,
    /// Whether the channel is left out of channel listings for non-members.
    /// It matters only while the channel is open: anyone can still read and
    /// join an unlisted open channel by naming it, and private channels are
    /// never listed to non-members.
    pub unlisted: bool,
    /// Whether the relay joins new community members into this channel. Only
    /// effective while the channel is open and unarchived; see
    /// [`group_metadata_tags`] and [`list_auto_join_channels`].
    pub auto_join: bool,
    /// Whether only owners and admins may add people. While it is on, nobody
    /// joins on their own, so `auto_join` has no effect. See
    /// [`buzz_core::channel::decide_member_put`].
    pub admin_adds: bool,
    /// Groups only: whether a message may mention the group with a `g` tag.
    /// A mentionable group always has a [`handle`](Self::handle).
    pub mentionable: bool,
    /// Groups only: the lowercase `[a-z0-9-]` name people type after `@` to
    /// mention the group ([`buzz_core::channel::parse_group_handle`]), unique
    /// among the community's groups. `None` until the group has one.
    pub handle: Option<String>,
    /// The 32-byte x-only key that signs this channel's member list
    /// (NIP-MA), or `None` for a channel whose membership the relay decides.
    /// Set when the channel is created, or later by an upgrade list; a handoff
    /// list changes or clears it. Never changed by a settings event. Every
    /// membership rule keys on this column, never on a config flag.
    pub membership_authority: Option<Vec<u8>>,
    /// The community the channel belongs to: the `community` tag on its
    /// kind:39000 when it has a membership authority.
    pub community_id: Uuid,
}

impl ChannelRecord {
    /// The key that signs this channel's member list (NIP-MA), or `None` for
    /// a channel whose membership the relay decides. Use this wherever the
    /// key itself is needed; a channel is sealed when `membership_authority`
    /// is set, even if the stored bytes did not parse as a key.
    pub fn membership_authority_key(&self) -> Option<nostr::PublicKey> {
        self.membership_authority
            .as_deref()
            .and_then(|bytes| nostr::PublicKey::from_slice(bytes).ok())
    }

    /// The facts every group-state event publishes about this channel.
    pub fn identity(&self) -> ChannelIdentity {
        ChannelIdentity {
            channel_type: self.channel_type.clone(),
            labels: self.labels.clone(),
            created_by: self.created_by.clone(),
        }
    }
}

/// Creates a new channel, bootstraps the creator as owner, and returns the record.
#[allow(clippy::too_many_arguments)]
pub async fn create_channel(
    pool: &PgPool,
    community_id: CommunityId,
    name: &str,
    channel_type: ChannelType,
    visibility: ChannelVisibility,
    description: Option<&str>,
    created_by: &[u8],
    ttl_seconds: Option<i32>,
    labels: &[String],
    unlisted: bool,
) -> Result<ChannelRecord> {
    if created_by.len() != 32 {
        return Err(DbError::InvalidData(format!(
            "pubkey must be 32 bytes, got {}",
            created_by.len()
        )));
    }

    let name = buzz_core::channel::canonical_channel_name(name);
    if name.trim().is_empty() {
        return Err(DbError::InvalidData("channel name is required".into()));
    }

    // Channel ids stay UUIDv4, not `buzz_core::new_row_id()`: push leases
    // accept only v4 `#h` values (`h_grammar` in nip11.rs, see
    // docs/buzz-push.md), so a v7 channel id would stop its members' leases
    // from renewing.
    let id = Uuid::new_v4();

    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;

    // Every group gets a handle, as in `insert_channel_rows`.
    let handle = if channel_type == ChannelType::Group {
        Some(default_group_handle(tx.conn(), community_id, name).await?)
    } else {
        None
    };
    sqlx::query(
        r#"
        INSERT INTO channels (id, community_id, name, channel_type, visibility, description, created_by, ttl_seconds, ttl_deadline, labels, unlisted, handle)
        VALUES ($1, $2, $3, $4::channel_type, $5::channel_visibility, $6, $7, $8,
                CASE WHEN $8 IS NOT NULL THEN NOW() + ($8 || ' seconds')::interval ELSE NULL END, $9, $10, $11)
        "#,
    )
    .bind(id)
    .bind(community_id.as_uuid())
    .bind(name)
    .bind(channel_type.as_str())
    .bind(visibility.as_str())
    .bind(description)
    .bind(created_by)
    .bind(ttl_seconds)
    .bind(labels)
    .bind(unlisted)
    .bind(handle.as_deref())
    .execute(tx.conn())
    .await
    .map_err(|e| name_or_handle_taken(e, Some(name), handle.as_deref()))?;

    sqlx::query(concat!(
        r#"
        INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
        VALUES ($1, $2, $3, 'owner', $4)
        ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET
            sync_modified_at = CASE WHEN channel_members.removed_at IS NOT NULL THEN clock_timestamp() ELSE channel_members.sync_modified_at END,
            "#,
        "member_since = CASE WHEN channel_members.removed_at IS NOT NULL THEN clock_timestamp() ELSE channel_members.member_since END",
        r#",
            removed_at = NULL,
            removed_by = NULL,
            role = EXCLUDED.role
        "#,
    ))
    .bind(community_id.as_uuid())
    .bind(id)
    .bind(created_by)
    .bind(created_by)
    .execute(tx.conn())
    .await?;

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
        FROM channels WHERE community_id = $1 AND id = $2
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(id)
    .fetch_one(tx.conn())
    .await?;

    let record = row_to_channel_record(row)?;
    tx.commit().await?;
    Ok(record)
}

/// Creates a channel with a client-supplied UUID (idempotent via ON CONFLICT DO NOTHING).
///
/// Returns `(record, true)` if the channel was newly created, or `(record, false)` if a
/// channel with `channel_id` already exists (duplicate — caller should reject the event).
#[allow(clippy::too_many_arguments)]
pub async fn create_channel_with_id(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    name: &str,
    channel_type: ChannelType,
    visibility: ChannelVisibility,
    description: Option<&str>,
    created_by: &[u8],
    ttl_seconds: Option<i32>,
    labels: &[String],
) -> Result<(ChannelRecord, bool)> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;

    let was_created = insert_channel_rows(
        &mut tx,
        channel_id,
        NewChannel {
            name,
            channel_type,
            visibility,
            description,
            created_by,
            ttl_seconds,
            labels,
            unlisted: false,
            admin_adds: false,
            handle: Default::default(),
            mentionable: false,
            membership_authority: None,
            members: &[],
        },
        CommunityPolicy::default(),
    )
    .await?;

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
        FROM channels WHERE community_id = $1 AND id = $2
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_one(tx.conn())
    .await?;

    let record = row_to_channel_record(row)?;
    tx.commit().await?;
    Ok((record, was_created))
}

/// A channel to create: the fields a kind:9007 sets.
pub struct NewChannel<'a> {
    /// Display name, canonicalized before storage.
    pub name: &'a str,
    /// Stream, forum, DM, …
    pub channel_type: ChannelType,
    /// Open or private.
    pub visibility: ChannelVisibility,
    /// The `about` text.
    pub description: Option<&'a str>,
    /// The creator's 32-byte pubkey; becomes the owner.
    pub created_by: &'a [u8],
    /// Ephemeral channel lifetime.
    pub ttl_seconds: Option<i32>,
    /// Labels validated by `buzz_core::channel::parse_channel_labels`.
    pub labels: &'a [String],
    /// Leave the channel out of listings for non-members from the start.
    pub unlisted: bool,
    /// Let only owners and admins add people from the start.
    pub admin_adds: bool,
    /// Groups only: the handle the kind:9007 named, already parsed by
    /// [`buzz_core::channel::parse_group_handle`]; a taken one refuses the
    /// create. `None` gives a group its default ([`default_group_handle`]).
    pub handle: Option<&'a str>,
    /// Groups only: let messages mention the group from the start.
    pub mentionable: bool,
    /// The 32-byte key that signs the channel's member list (NIP-MA). When
    /// set, the channel starts with no members at all, not even its creator,
    /// and `members` must be empty.
    pub membership_authority: Option<&'a [u8]>,
    /// 32-byte pubkeys added as ordinary members invited by the creator.
    /// Event-based creation rechecks agent placement policy in the transaction.
    pub members: &'a [Vec<u8>],
}

/// What [`Db::create_channel_with_event`] did.
#[derive(Debug)]
pub enum ChannelCreate {
    /// The channel, its members and the create event committed together,
    /// with the co-owner the create added beyond its explicit members (an
    /// agent creator's verified owner).
    Created(Box<StoredEvent>, Option<Vec<u8>>),
    /// The UUID was already taken and nothing was written. `resent` is true
    /// when the stored create that took it is this same event.
    Exists {
        /// This exact event is the channel's stored create.
        resent: bool,
    },
}

/// See [`Db::create_channel_with_event`].
pub(crate) async fn create_channel_with_event(
    db: &Db,
    community_id: CommunityId,
    channel_id: Uuid,
    channel: NewChannel<'_>,
    event: &nostr::Event,
) -> Result<ChannelCreate> {
    let mut tx = crate::begin_community_event_write_transaction(
        &db.pool,
        crate::WriteScope::Community(community_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(db.push_enqueue.clone());

    let (channel_type, created_by, members) =
        (channel.channel_type, channel.created_by, channel.members);
    let sealed = channel.membership_authority.is_some();
    if !insert_channel_rows(&mut tx, channel_id, channel, db.nip_fi_community_policy).await? {
        let resent = crate::event::live_event_exists(tx.conn(), community_id, event).await?;
        return Ok(ChannelCreate::Exists { resent });
    }
    // A DM is identified by its people and a group refuses agents. A channel
    // with a membership authority takes its members only from the authority.
    let co_owner = if !sealed && matches!(channel_type, ChannelType::Stream | ChannelType::Forum) {
        add_agent_owner_as_co_owner(
            &mut tx,
            channel_id,
            created_by,
            members,
            db.nip_fi_community_policy,
        )
        .await?
    } else {
        None
    };

    // The same writes as `Db::insert_event_with_thread_metadata`.
    let (stored, inserted) =
        crate::event::insert_event_with_thread_metadata_tx(&mut tx, event, Some(channel_id), None)
            .await?;
    if inserted {
        crate::insert_mentions_in_transaction(&mut tx, event, Some(channel_id)).await?;
    }
    tx.commit().await?;
    Ok(ChannelCreate::Created(Box::new(stored), co_owner))
}

/// Makes the creator's verified NIP-OA owner, if it is an agent, a co-owner,
/// so the owner can always remove the agent from the channel it created.
/// An owner the create did not name passes the same placement check as an
/// explicit member, and a refusal refuses the create. Returns that owner
/// when it was not already one of `members`.
async fn add_agent_owner_as_co_owner(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    created_by: &[u8],
    members: &[Vec<u8>],
    nip_fi_policy: CommunityPolicy,
) -> Result<Option<Vec<u8>>> {
    let community_id = tx.community();
    let owner: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users \
         WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NOT NULL",
    )
    .bind(community_id.as_uuid())
    .bind(created_by)
    .fetch_optional(tx.conn())
    .await?;
    let Some(owner) = owner else {
        return Ok(None);
    };
    let named = members.contains(&owner);
    if !named {
        let owner_slice = std::slice::from_ref(&owner);
        let refusals = crate::channel_members::channel_invite_refusals(
            tx,
            owner_slice,
            created_by,
            nip_fi_policy,
        )
        .await?;
        if let Some(reason) = refusals.get(&owner) {
            return Err(DbError::AccessDenied(format!(
                "the agent's owner can't be added as a co-owner: {reason}"
            )));
        }
    }
    sqlx::query(
        r#"
        INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
        VALUES ($1, $2, $3, 'owner', $4)
        ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET role = 'owner'
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(&owner)
    .bind(created_by)
    .execute(tx.conn())
    .await?;
    // A membership change like a kind:9000's: the roster re-sign is retried
    // from this item if the one after the commit fails.
    crate::membership_authority::queue_discovery_refresh(tx, channel_id).await?;
    Ok((!named).then_some(owner))
}

/// Inserts the channel row, its owner and its initial members on `tx`.
/// Returns `false`, having written nothing, when `channel_id` already exists.
async fn insert_channel_rows(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    channel: NewChannel<'_>,
    nip_fi_policy: CommunityPolicy,
) -> Result<bool> {
    let NewChannel {
        name,
        channel_type,
        visibility,
        description,
        created_by,
        ttl_seconds,
        labels,
        unlisted,
        admin_adds,
        handle,
        mentionable,
        membership_authority,
        members,
    } = channel;
    let community_id = tx.community();
    if created_by.len() != 32 {
        return Err(DbError::InvalidData(format!(
            "pubkey must be 32 bytes, got {}",
            created_by.len()
        )));
    }

    if channel_id == crate::HOME_CHANNEL_ID {
        return Err(DbError::InvalidData(
            "channel_id must not be the all-zero UUID (reserved for the community home)".into(),
        ));
    }

    if let Some(authority) = membership_authority {
        if authority.len() != 32 {
            return Err(DbError::InvalidData(format!(
                "membership authority must be 32 bytes, got {}",
                authority.len()
            )));
        }
        if !members.is_empty() {
            return Err(DbError::InvalidData(
                "a channel with a membership authority starts with no members".into(),
            ));
        }
    }

    let name = buzz_core::channel::canonical_channel_name(name);
    if name.trim().is_empty() {
        return Err(DbError::InvalidData("channel name is required".into()));
    }
    if let Some(refusal) = admin_adds_refusal(
        admin_adds,
        name,
        channel_type.as_str(),
        visibility.as_str(),
        false,
    ) {
        return Err(DbError::AccessDenied(refusal.into()));
    }
    // Every group gets a handle: the one the event named, which
    // GROUP_HANDLE_INDEX refuses when taken, or its default.
    let handle = if channel_type == ChannelType::Group {
        Some(match handle {
            Some(handle) => {
                lock_group_handles(tx.conn(), community_id).await?;
                handle.to_owned()
            }
            None => default_group_handle(tx.conn(), community_id, name).await?,
        })
    } else if mentionable || handle.is_some() {
        return Err(DbError::AccessDenied(GROUP_SETTINGS_ONLY.into()));
    } else {
        None
    };
    let handle = handle.as_deref();
    // A kind:9021 into a channel with an authority is a request, never a join,
    // so it strands a starter as `admin_adds` does.
    if membership_authority.is_some()
        && admin_adds_strands_starter(
            true,
            name,
            channel_type.as_str(),
            visibility.as_str(),
            false,
        )
    {
        return Err(DbError::AccessDenied(AUTHORITY_STARTER_REFUSAL.into()));
    }

    let rows_affected = sqlx::query(
        r#"
        INSERT INTO channels (id, community_id, name, channel_type, visibility, description, created_by, ttl_seconds, ttl_deadline, labels, unlisted, admin_adds, mentionable, handle, membership_authority)
        VALUES ($1, $2, $3, $4::channel_type, $5::channel_visibility, $6, $7, $8,
                CASE WHEN $8 IS NOT NULL THEN NOW() + ($8 || ' seconds')::interval ELSE NULL END, $9, $10, $11, $12, $13, $14)
        ON CONFLICT (community_id, id) DO NOTHING
        "#,
    )
    .bind(channel_id)
    .bind(community_id.as_uuid())
    .bind(name)
    .bind(channel_type.as_str())
    .bind(visibility.as_str())
    .bind(description)
    .bind(created_by)
    .bind(ttl_seconds)
    .bind(labels)
    .bind(unlisted)
    .bind(admin_adds)
    .bind(mentionable)
    .bind(handle)
    .bind(membership_authority)
    .execute(tx.conn())
    .await
    .map_err(|e| name_or_handle_taken(e, Some(name), handle))?
    .rows_affected();

    if rows_affected == 0 {
        return Ok(false);
    }
    let refusals =
        crate::channel_members::channel_invite_refusals(tx, members, created_by, nip_fi_policy)
            .await?;
    if let Some(reason) = members.iter().find_map(|member| refusals.get(member)) {
        return Err(DbError::AccessDenied((*reason).into()));
    }
    insert_initial_channel_members(tx, channel_id, created_by, membership_authority, members)
        .await?;
    Ok(true)
}

async fn insert_initial_channel_members(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    created_by: &[u8],
    membership_authority: Option<&[u8]>,
    members: &[Vec<u8>],
) -> Result<()> {
    // A channel with a membership authority has no members until the
    // authority publishes its list: neither the creator nor anyone else is
    // added here. `members` is empty for such a channel, so main's invite
    // policy check above has nothing to refuse.
    if membership_authority.is_some() {
        return Ok(());
    }
    let community_id = tx.community();

    // Bootstrap the creator as owner.
    sqlx::query(concat!(
        r#"
        INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
        VALUES ($1, $2, $3, 'owner', $4)
        ON CONFLICT (community_id, channel_id, pubkey) DO UPDATE SET
            sync_modified_at = CASE WHEN channel_members.removed_at IS NOT NULL THEN clock_timestamp() ELSE channel_members.sync_modified_at END,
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
    .bind(created_by)
    .bind(created_by)
    .execute(tx.conn())
    .await?;

    for member in members
        .iter()
        .filter(|member| member.as_slice() != created_by)
    {
        if member.len() != 32 {
            return Err(DbError::InvalidData(format!(
                "pubkey must be 32 bytes, got {}",
                member.len()
            )));
        }
        sqlx::query(
            r#"
            INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by)
            VALUES ($1, $2, $3, 'member', $4)
            ON CONFLICT (community_id, channel_id, pubkey) DO NOTHING
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .bind(member)
        .bind(created_by)
        .execute(tx.conn())
        .await?;
    }
    Ok(())
}

/// The unique index (migration 0083) that keeps two channels the channel
/// directory lists from sharing a name in a community, ignoring case. It
/// covers open, not unlisted streams and forums that are not deleted; an
/// archived channel keeps its name. Private channels, DMs and the other
/// types may repeat names: nobody browses them side by side, and refusing a
/// name that a private channel holds would tell anyone that the channel
/// exists. A write that claims a taken name waits for a concurrent writer of
/// that name to finish, then fails if it committed.
const LISTED_NAME_INDEX: &str = "idx_channels_listed_name";

/// The unique index on a group's name, ignoring case (migration 0122). A
/// group may share a listed channel's name, since a group is mentioned with
/// `@` and a channel with `#`.
const GROUP_NAME_INDEX: &str = "idx_channels_group_name";

/// The unique index on a group's handle (migration 20261215152500). Handles
/// are stored lowercase, so it ignores case.
const GROUP_HANDLE_INDEX: &str = "idx_channels_group_handle";

/// How many suffixed candidates [`default_group_handle`] checks per read.
const GROUP_HANDLE_CANDIDATES: u32 = 100;

/// Serializes every write of a group handle in a community, explicit or
/// default, until the transaction ends: a default picked under it sees every
/// handle another writer is about to commit, so it takes the next free one
/// rather than failing on [`GROUP_HANDLE_INDEX`]. An explicit handle that
/// another writer took first still fails there. Groups and handle edits are
/// rare, so the community-wide lock costs nothing in practice.
async fn lock_group_handles(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("buzz_group_handles:{}", community_id.as_uuid()))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The default handle of a group named `name`: the first of `base`,
/// `base-2`, `base-3`, … that no group in the community holds, where `base`
/// comes from the name ([`buzz_core::channel::group_handle_from_name`],
/// [`buzz_core::channel::group_handle_candidate`]). Reads on the writer's
/// transaction, a hundred candidates at a time; there are fewer groups than
/// candidates it would ever need. It holds [`lock_group_handles`], so a
/// default never loses to another writer's handle and refuses an event that
/// named none.
async fn default_group_handle(
    conn: &mut sqlx::PgConnection,
    community_id: CommunityId,
    name: &str,
) -> Result<String> {
    lock_group_handles(conn, community_id).await?;
    let base = buzz_core::channel::group_handle_from_name(name);
    let mut first = 1u32;
    loop {
        let candidates: Vec<String> = (first..first.saturating_add(GROUP_HANDLE_CANDIDATES))
            .map(|n| buzz_core::channel::group_handle_candidate(&base, n))
            .collect();
        let taken: std::collections::HashSet<String> = sqlx::query_scalar(
            "SELECT handle FROM channels WHERE community_id = $1 AND channel_type = 'group' \
             AND deleted_at IS NULL AND handle = ANY($2)",
        )
        .bind(community_id.as_uuid())
        .bind(&candidates)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
        if let Some(free) = candidates.into_iter().find(|c| !taken.contains(c)) {
            return Ok(free);
        }
        first = first
            .checked_add(GROUP_HANDLE_CANDIDATES)
            .ok_or_else(|| DbError::GroupHandleTaken(base.clone()))?;
    }
}

/// The refusal for a handle or `mentionable` on a channel that is not a group.
pub const GROUP_SETTINGS_ONLY: &str = "handle and mentionable are only available on groups";

/// SQL that is true for a channel the channel directory lists: the predicate
/// of [`LISTED_NAME_INDEX`]. An archived channel is still listed.
pub(crate) const LISTED_CHANNEL_SQL: &str =
    "visibility = 'open' AND NOT unlisted AND channel_type IN ('stream', 'forum') \
     AND deleted_at IS NULL";

/// Names of the starter channels that released desktop and mobile apps join
/// every invitee into by kind:9021, matching by name.
const STARTER_CHANNEL_NAMES: [&str; 2] = ["general", "welcome-everyone"];

/// The channel types that may turn `admin_adds` on. Other types admit people
/// on paths that never read it: a DM grows by kind:41011, for one.
const ADMIN_ADDS_CHANNEL_TYPES: [ChannelType; 3] =
    [ChannelType::Stream, ChannelType::Forum, ChannelType::Group];

/// The refusal for [`admin_adds_strands_starter`].
const ADMIN_ADDS_STARTER_REFUSAL: &str =
    "admin_adds is not available on the general and welcome-everyone channels";

/// The refusal for a starter-named stream that has a membership authority: the
/// relay never joins anyone into it on their own kind:9021, which is only ever
/// a request, so setup in a released app would wait on it for ever.
const AUTHORITY_STARTER_REFUSAL: &str =
    "a channel with a membership authority can't be the general or welcome-everyone channel";

/// The refusal for turning `auto_join` on for a channel with a membership
/// authority: the relay never joins anyone into such a channel.
pub const AUTO_JOIN_AUTHORITY_REFUSAL: &str =
    "auto_join is not available on a channel with a membership authority";

/// The refusal for a channel type outside [`ADMIN_ADDS_CHANNEL_TYPES`].
const ADMIN_ADDS_TYPE_REFUSAL: &str =
    "admin_adds is only available on stream, forum and group channels";

/// Whether a channel of `channel_type` may carry an `admin_adds` setting.
fn admin_adds_type_allowed(channel_type: &str) -> bool {
    ADMIN_ADDS_CHANNEL_TYPES
        .iter()
        .any(|allowed| allowed.as_str() == channel_type)
}

/// Why a channel left in this state may not have `admin_adds` on, if it may
/// not: its type is not in [`ADMIN_ADDS_CHANNEL_TYPES`], or it is a starter
/// (see [`admin_adds_strands_starter`]).
fn admin_adds_refusal(
    admin_adds: bool,
    name: &str,
    channel_type: &str,
    visibility: &str,
    archived: bool,
) -> Option<&'static str> {
    if !admin_adds {
        None
    } else if !admin_adds_type_allowed(channel_type) {
        Some(ADMIN_ADDS_TYPE_REFUSAL)
    } else if admin_adds_strands_starter(admin_adds, name, channel_type, visibility, archived) {
        Some(ADMIN_ADDS_STARTER_REFUSAL)
    } else {
        None
    }
}

/// Whether `admin_adds` would leave a channel that released apps treat as a
/// starter (an open, unarchived stream named `general` or
/// `welcome-everyone`, matched as they match it: trimmed, ignoring case)
/// refusing their kind:9021. They retry a refused starter join forever, so
/// every invitee would be stuck in setup.
fn admin_adds_strands_starter(
    admin_adds: bool,
    name: &str,
    channel_type: &str,
    visibility: &str,
    archived: bool,
) -> bool {
    let name = buzz_core::channel::canonical_channel_name(name)
        .trim()
        .to_lowercase();
    admin_adds
        && !archived
        && visibility == ChannelVisibility::Open.as_str()
        && channel_type == ChannelType::Stream.as_str()
        && STARTER_CHANNEL_NAMES.contains(&name.as_str())
}

/// Reports a channel write that [`LISTED_NAME_INDEX`] refused as
/// [`DbError::ChannelNameTaken`], and one that [`GROUP_NAME_INDEX`] refused
/// as [`DbError::GroupNameTaken`], for `name`, the name the channel would
/// have had; and one that [`GROUP_HANDLE_INDEX`] refused as
/// [`DbError::GroupHandleTaken`] for `handle`, the handle the group would
/// have had.
fn name_or_handle_taken(error: sqlx::Error, name: Option<&str>, handle: Option<&str>) -> DbError {
    let constraint = match &error {
        sqlx::Error::Database(db) => db.constraint(),
        _ => None,
    };
    match (constraint, name, handle) {
        (Some(LISTED_NAME_INDEX), Some(name), _) => DbError::ChannelNameTaken(name.to_owned()),
        (Some(GROUP_NAME_INDEX), Some(name), _) => DbError::GroupNameTaken(name.to_owned()),
        (Some(GROUP_HANDLE_INDEX), _, Some(handle)) => DbError::GroupHandleTaken(handle.to_owned()),
        _ => error.into(),
    }
}

/// SQL that is true when `column` holds a legacy channel type
/// ([`buzz_core::channel::LEGACY_CHANNEL_TYPES`]): `<column> IN ('stream', …)`.
///
/// A query that a client did not ask to widen uses this, not
/// `<> 'system'`, so a channel type added later stays hidden (NIP-CL).
pub(crate) fn legacy_channel_type_sql(column: &str) -> String {
    let types = buzz_core::channel::LEGACY_CHANNEL_TYPES
        .iter()
        .map(|channel_type| format!("'{channel_type}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{column} IN ({types})")
}

/// Fetches a channel record by `(community_id, id)`. Returns `ChannelNotFound` if missing or deleted.
pub async fn get_channel(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<ChannelRecord> {
    get_channel_with_operation(
        pool,
        community_id,
        channel_id,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

async fn get_channel_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    operation: crate::observability::WriterOperation,
) -> Result<ChannelRecord> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    select_channel(&mut connection, community_id, channel_id).await
}

/// Read a live channel on `conn`.
pub(crate) async fn select_channel(
    conn: &mut sqlx::PgConnection,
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
    .fetch_optional(conn)
    .await?
    .ok_or(DbError::ChannelNotFound(channel_id))?;

    row_to_channel_record(row)
}

/// Returns the canvas content for a channel, if any.
pub async fn get_canvas(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Option<String>> {
    let row = sqlx::query(
        "SELECT canvas FROM channels WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(pool)
    .await?
    .ok_or(DbError::ChannelNotFound(channel_id))?;
    Ok(row.try_get("canvas")?)
}

/// Sets or clears the canvas content for a channel.
pub async fn set_canvas(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    canvas: Option<&str>,
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let rows = sqlx::query(
        "UPDATE channels SET canvas = $1 WHERE community_id = $2 AND id = $3 AND deleted_at IS NULL",
    )
        .bind(canvas)
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .execute(tx.conn())
        .await?;
    if rows.rows_affected() == 0 {
        return Err(DbError::ChannelNotFound(channel_id));
    }
    tx.commit().await?;
    Ok(())
}

/// Lists channels in a community, optionally filtered by visibility string.
pub async fn list_channels(
    pool: &PgPool,
    community_id: CommunityId,
    visibility: Option<&str>,
) -> Result<Vec<ChannelRecord>> {
    list_channels_with_operation(
        pool,
        community_id,
        visibility,
        crate::observability::WriterOperation::Authorization,
    )
    .await
}

async fn list_channels_with_operation(
    pool: &PgPool,
    community_id: CommunityId,
    visibility: Option<&str>,
    operation: crate::observability::WriterOperation,
) -> Result<Vec<ChannelRecord>> {
    let mut connection = crate::observability::acquire_writer(pool, operation).await?;
    let rows = if let Some(vis) = visibility {
        sqlx::query(
            r#"
            SELECT id, name, channel_type::text AS channel_type, visibility::text AS visibility,
                   description, canvas,
                   created_by, created_at, updated_at, archived_at, deleted_at,
                   nip29_group_id, topic_required, max_members,
                   topic, topic_set_by, topic_set_at,
                   purpose, purpose_set_by, purpose_set_at,
                   ttl_seconds, ttl_deadline, labels, join_role, unlisted, auto_join, admin_adds, mentionable, handle,
               membership_authority, community_id
            FROM channels
            WHERE community_id = $1 AND deleted_at IS NULL AND visibility::text = $2
            ORDER BY created_at DESC
            LIMIT 1000
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(vis)
        .fetch_all(&mut *connection)
        .await?
    } else {
        sqlx::query(
            r#"
            SELECT id, name, channel_type::text AS channel_type, visibility::text AS visibility,
                   description, canvas,
                   created_by, created_at, updated_at, archived_at, deleted_at,
                   nip29_group_id, topic_required, max_members,
                   topic, topic_set_by, topic_set_at,
                   purpose, purpose_set_by, purpose_set_at,
                   ttl_seconds, ttl_deadline, labels, join_role, unlisted, auto_join, admin_adds, mentionable, handle,
               membership_authority, community_id
            FROM channels
            WHERE community_id = $1 AND deleted_at IS NULL
            ORDER BY created_at DESC
            LIMIT 1000
            "#,
        )
        .bind(community_id.as_uuid())
        .fetch_all(&mut *connection)
        .await?
    };

    rows.into_iter().map(row_to_channel_record).collect()
}

/// Lists the channels whose `auto_join` is effective: set on a stream channel
/// that is open, unarchived and not deleted. Oldest first, so the first
/// default channel a member sees is the one that was flagged first.
///
/// Every effective channel, not a page of them: kind:9002 accepts the flag on
/// any number of channels, and the kind:39000 `auto_join` tag promises the
/// relay joins new members there, so a cap here would silently break that
/// promise for the channels past it. The set is bounded by the community's
/// channels, each flagged by a relay owner or admin.
pub async fn list_auto_join_channels(
    pool: &PgPool,
    community_id: CommunityId,
) -> Result<Vec<ChannelRecord>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let rows = sqlx::query(
        r#"
        SELECT id, name, channel_type::text AS channel_type, visibility::text AS visibility,
               description, canvas,
               created_by, created_at, updated_at, archived_at, deleted_at,
               nip29_group_id, topic_required, max_members,
               topic, topic_set_by, topic_set_at,
               purpose, purpose_set_by, purpose_set_at,
               ttl_seconds, ttl_deadline, labels, join_role, unlisted, auto_join, admin_adds, mentionable, handle,
               membership_authority, community_id
        FROM channels
        WHERE community_id = $1 AND auto_join AND NOT admin_adds AND channel_type = 'stream'
          AND visibility = 'open' AND archived_at IS NULL AND deleted_at IS NULL
          AND membership_authority IS NULL
        ORDER BY created_at ASC
        "#,
    )
    .bind(community_id.as_uuid())
    .fetch_all(&mut *connection)
    .await?;
    rows.into_iter().map(row_to_channel_record).collect()
}

/// The effective `auto_join` channels (see [`list_auto_join_channels`]) where
/// `pubkey` has never had a membership row, active or removed; oldest first.
///
/// A kind:9022 leave or a kind:9001 removal keeps the row with `removed_at`
/// set, so a channel the person left is not listed. Read without the
/// membership lock: [`crate::channel_members::put_first_member`] decides
/// again under it. Runs on every admitted AUTH to a community that does not
/// require relay membership; `idx_channels_auto_join` (migration 20261209192103) serves
/// the outer scan, so keep its predicate and this `WHERE` in step. The
/// `membership_authority IS NULL` filter is a residual one: the relay never
/// joins anyone into a channel with a membership authority, and such a
/// channel cannot have `auto_join` on, so the index needs no new predicate.
pub async fn list_never_joined_auto_join_channels(
    pool: &PgPool,
    community_id: CommunityId,
    pubkey: &[u8],
) -> Result<Vec<Uuid>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    let ids = sqlx::query_scalar(
        r#"
        SELECT c.id
        FROM channels c
        WHERE c.community_id = $1 AND c.auto_join AND NOT c.admin_adds
          AND c.channel_type = 'stream'
          AND c.visibility = 'open' AND c.archived_at IS NULL AND c.deleted_at IS NULL
          AND c.membership_authority IS NULL
          AND NOT EXISTS (
              SELECT 1 FROM channel_members m
              WHERE m.community_id = c.community_id AND m.channel_id = c.id
                AND m.pubkey = $2
          )
        ORDER BY c.created_at ASC
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_all(&mut *connection)
    .await?;
    Ok(ids)
}

/// A channel archived by the ephemeral-channel reaper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReapedEphemeralChannel {
    /// Community that owns the archived channel.
    pub community_id: CommunityId,
    /// Normalized host mapped to that community.
    pub host: String,
    /// Archived channel UUID.
    pub channel_id: Uuid,
}

pub(crate) fn row_to_channel_record(row: sqlx::postgres::PgRow) -> Result<ChannelRecord> {
    let id: Uuid = row.try_get("id")?;
    let topic_required: bool = row.try_get("topic_required")?;

    // topic/purpose fields are new — use try_get and fall back to None if the
    // column is absent (e.g. queries that don't SELECT these columns yet).
    let topic: Option<String> = row.try_get("topic").unwrap_or(None);
    let topic_set_by: Option<Vec<u8>> = row.try_get("topic_set_by").unwrap_or(None);
    let topic_set_at: Option<DateTime<Utc>> = row.try_get("topic_set_at").unwrap_or(None);
    let purpose: Option<String> = row.try_get("purpose").unwrap_or(None);
    let purpose_set_by: Option<Vec<u8>> = row.try_get("purpose_set_by").unwrap_or(None);
    let purpose_set_at: Option<DateTime<Utc>> = row.try_get("purpose_set_at").unwrap_or(None);
    let ttl_seconds: Option<i32> = row.try_get("ttl_seconds").unwrap_or(None);
    let ttl_deadline: Option<DateTime<Utc>> = row.try_get("ttl_deadline").unwrap_or(None);

    Ok(ChannelRecord {
        id,
        name: row.try_get("name")?,
        channel_type: row.try_get("channel_type")?,
        visibility: row.try_get("visibility")?,
        description: row.try_get("description")?,
        canvas: row.try_get("canvas")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        archived_at: row.try_get("archived_at")?,
        deleted_at: row.try_get("deleted_at")?,
        nip29_group_id: row.try_get("nip29_group_id")?,
        topic_required,
        max_members: row.try_get("max_members")?,
        topic,
        topic_set_by,
        topic_set_at,
        purpose,
        purpose_set_by,
        purpose_set_at,
        ttl_seconds,
        ttl_deadline,
        labels: row.try_get("labels")?,
        // Selected by every channel-record query. A missing column is an
        // error, never a silent `member`: the write gate depends on it.
        join_role: row.try_get("join_role")?,
        // Selected by every channel-record query, like `join_role`.
        unlisted: row.try_get("unlisted")?,
        auto_join: row.try_get("auto_join")?,
        admin_adds: row.try_get("admin_adds")?,
        mentionable: row.try_get("mentionable")?,
        handle: row.try_get("handle")?,
        membership_authority: row.try_get("membership_authority")?,
        community_id: row.try_get("community_id")?,
    })
}

/// Whether [`group_metadata_tags`] reads the member roster for `channel`:
/// only a DM's kind:39000 lists its participants. The locked snapshot that
/// feeds it reads the roster under the same predicate.
pub fn group_metadata_uses_members(channel: &ChannelRecord) -> bool {
    channel.channel_type == ChannelType::Dm.as_str()
}

/// The roles a channel's relay-signed NIP-29 kind:39001 admins event lists.
/// The locked snapshot that feeds it reads only these members.
pub const GROUP_ADMIN_ROLES: [MemberRole; 2] = [MemberRole::Owner, MemberRole::Admin];

/// The tags of a channel's relay-signed NIP-29 kind:39001 admins event.
/// Shared by the relay, account cleanup and admin reconciliation. Only owners
/// and admins are listed, even when the supplied roster contains other roles.
pub fn group_admins_tags(
    group_id: &str,
    identity: &ChannelIdentity,
    members: &[MemberRecord],
) -> std::result::Result<Vec<nostr::Tag>, nostr::event::tag::Error> {
    let mut tags = group_list_identity_tags(group_id, Some(identity))?;
    for member in members.iter().filter(|member| {
        GROUP_ADMIN_ROLES
            .iter()
            .any(|role| role.as_str() == member.role)
    }) {
        tags.push(nostr::Tag::parse([
            "p",
            &hex::encode(&member.pubkey),
            &member.role,
        ])?);
    }
    Ok(tags)
}

/// The tags of a channel's relay-signed NIP-29 kind:39002 members event.
/// Shared by the relay, account cleanup and admin reconciliation. A missing
/// channel identity still permits publishing the captured member roster.
pub fn group_members_tags(
    group_id: &str,
    identity: Option<&ChannelIdentity>,
    members: &[MemberRecord],
) -> std::result::Result<Vec<nostr::Tag>, nostr::event::tag::Error> {
    let mut tags = group_list_identity_tags(group_id, identity)?;
    for member in members {
        // NIP-29: ["p", pubkey, relay_url, role]. The canonical relay is
        // implicit because it signs the event, so relay_url stays empty.
        tags.push(nostr::Tag::parse([
            "p",
            &hex::encode(&member.pubkey),
            "",
            &member.role,
        ])?);
    }
    Ok(tags)
}

/// Sign and replace one group-state event while the caller holds its
/// replacement lock. The caller commits or rolls back the replacement.
pub(crate) async fn replace_signed_group_state_under_lock(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    kind: i32,
    tags: Vec<nostr::Tag>,
    signer: &nostr::Keys,
) -> Result<(StoredEvent, bool)> {
    let relay_pubkey = signer.public_key().to_bytes();
    let community_id = tx.community();
    // The relay's member list is dated past every live list of the channel,
    // the handoff lists of earlier authorities included (NIP-MA). Its other
    // state events order only against its own.
    let latest: Option<u64> = if kind == 39002 {
        crate::membership_authority::newest_member_list(
            tx.conn(),
            community_id,
            channel_id,
            relay_pubkey.as_slice(),
        )
        .await?
        .map(|head| head.created_at)
    } else {
        let created_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT created_at FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3 \
             AND channel_id = $4 AND deleted_at IS NULL ORDER BY created_at DESC, id ASC LIMIT 1",
        )
        .bind(community_id.as_uuid())
        .bind(kind)
        .bind(relay_pubkey.as_slice())
        .bind(channel_id)
        .fetch_optional(tx.conn())
        .await?;
        created_at.map(|timestamp| timestamp.timestamp() as u64)
    };
    let now = nostr::Timestamp::now().as_secs();
    let timestamp = latest
        .map(|timestamp| timestamp.saturating_add(1))
        .unwrap_or(now)
        .max(now);
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind as u16), "")
        .tags(tags)
        .allow_self_tagging()
        .custom_created_at(nostr::Timestamp::from(timestamp))
        .sign_with_keys(signer)
        .map_err(|error| DbError::InvalidData(error.to_string()))?;
    crate::replaceable::replace_addressable_event_under_lock(tx, &event, Some(channel_id)).await
}

fn group_list_identity_tags(
    group_id: &str,
    identity: Option<&ChannelIdentity>,
) -> std::result::Result<Vec<nostr::Tag>, nostr::event::tag::Error> {
    let mut tags = vec![nostr::Tag::identifier(group_id)];
    if let Some(identity) = identity {
        tags.extend(buzz_core::channel::group_state_identity_tags(
            &identity.channel_type,
            &identity.labels,
            &identity.created_by,
        )?);
    }
    Ok(tags)
}

/// The tag a group's kind:39000 carries while the group may be mentioned.
const MENTIONABLE_TAG: &str = "mentionable";

/// Drop what [`group_metadata_tags`] would not publish while
/// `mentionable_allowed` is off from `tags`, the tags of a kind:39000 already
/// built or published, for a writer that re-signs a live event's tags instead
/// of building them from the row. For a group that is both of its mentionable
/// tags: the bare `mentionable` flag and the `["t","mentionable"]` discovery
/// tag that follows it (what `#t:["mentionable"]` finds). A stream's or forum's
/// own `mentionable` label is a label, not that tag, and stays. The channel
/// type is the first `t` tag, as the builder writes it before any label. It
/// only removes: a writer never turns the flag on this way.
pub fn withhold_unpublished_mentionable(tags: &mut Vec<Vec<String>>, mentionable_allowed: bool) {
    if mentionable_allowed {
        return;
    }
    let is_group = tags
        .iter()
        .find(|tag| tag.first().map(String::as_str) == Some("t"))
        .is_some_and(|tag| tag.get(1).map(String::as_str) == Some(ChannelType::Group.as_str()));
    tags.retain(|tag| {
        tag.as_slice() != [MENTIONABLE_TAG]
            && !(is_group && tag.as_slice() == ["t", buzz_core::channel::MENTIONABLE_GROUP_TAG])
    });
}

/// The tags of a channel's relay-signed NIP-29 kind:39000 metadata event.
///
/// This is the single builder for kind:39000: the relay's discovery emitter,
/// an authority change's re-sign, the account-deletion re-sign and the
/// `buzz-admin` backfill all call it, so the published flags cannot drift
/// apart. `members` is read only when [`group_metadata_uses_members`] holds,
/// for DM participant `p` tags.
///
/// `mentionable_allowed` is the publication policy for a group's `mentionable`
/// flag: it is published only where the stored flag is set and the writer may
/// advertise it. The relay passes its `mentionable_groups` switch; a writer
/// that cannot read the switch passes whether the group's live kind:39000
/// already advertises the flag, or `false`, so it never turns the flag on.
/// Every caller states it, so none can re-advertise a leftover `true`.
///
/// The NIP-29 access flags follow the channel's settings:
/// - `private` (members-only read), or Buzz's explicit `public`;
/// - `restricted` (only a writing role may write) for private channels and
///   for open channels with `join_role = guest`; an unknown `join_role` fails
///   closed to `guest`;
/// - `closed` (join requests ignored) only when kind:9021 cannot self-join:
///   every non-open channel, and every channel with `admin_adds` on.
///
/// Buzz also publishes the explicit `["join_role", ...]` value, so clients
/// can tell what joining gives (show Join or Follow) without inferring it
/// from the flags, a bare `["unlisted"]` flag when the channel is
/// unlisted, a bare `admin_adds` flag while only owners and admins may add
/// people, a group's bare `mentionable` flag and `["handle", ...]`, and a
/// bare `auto_join` tag while the relay joins new
/// community members into the channel. The `unlisted` flag is published as
/// stored, whatever the visibility, so clients see the setting; it only
/// changes listings while the channel is open. `auto_join` is published only
/// while the column is set and the channel is open, unarchived and without
/// `admin_adds`: a stale `true` on any other channel is not published, so
/// what kind:39000 says is what the relay does.
pub fn group_metadata_tags(
    channel: &ChannelRecord,
    members: &[MemberRecord],
    mentionable_allowed: bool,
) -> Vec<Vec<String>> {
    let tag = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    let mut tags = vec![
        tag(&["d", &channel.id.to_string()]),
        tag(&["name", &channel.name]),
    ];
    if let Some(desc) = channel.description.as_deref().filter(|d| !d.is_empty()) {
        tags.push(tag(&["about", desc]));
    }
    let open = channel.visibility == ChannelVisibility::Open.as_str();
    if open {
        // Explicit "public" tag complements NIP-29's absence-of-"private"
        // convention, making channel visibility self-describing for clients.
        tags.push(tag(&["public"]));
    } else {
        tags.push(tag(&["private"]));
    }
    if channel.unlisted {
        tags.push(tag(&["unlisted"]));
    }
    if channel.admin_adds {
        tags.push(tag(&["admin_adds"]));
    }
    // A group's mention settings. Only a group created before handles existed
    // and not edited since has no handle; it cannot be mentionable, since
    // turning that on stores one. An archived group cannot be mentioned, so it
    // is never published as mentionable, and neither is one the writer may not
    // advertise (`mentionable_allowed`).
    let mentionable = channel.mentionable && channel.archived_at.is_none() && mentionable_allowed;
    if channel.channel_type == ChannelType::Group.as_str() {
        if mentionable {
            tags.push(tag(&[MENTIONABLE_TAG]));
        }
        if let Some(handle) = channel.handle.as_deref() {
            tags.push(tag(&["handle", handle]));
        }
    }
    let join_role = ChannelJoinRole::parse_fail_closed(&channel.join_role);
    // `restricted`: a non-member cannot write here, because joining would
    // give a guest or, with `admin_adds`, is not possible at all.
    if !open || join_role == ChannelJoinRole::Guest || channel.admin_adds {
        tags.push(tag(&["restricted"]));
    }
    // NIP-29 hidden tag: hide metadata from non-members. Set for DMs and
    // for private system channels. Not a security boundary — access control
    // is handled by channel-scoped storage.
    if channel.channel_type == ChannelType::System.as_str() && !open {
        tags.push(tag(&["hidden"]));
    }
    if group_metadata_uses_members(channel) {
        tags.push(tag(&["hidden"]));
        // Include participant pubkeys in kind:39000 for DMs so clients can
        // resolve display names without a separate kind:39002 fetch.
        for m in members {
            tags.push(tag(&["p", &hex::encode(&m.pubkey)]));
        }
    }
    if !open || channel.admin_adds {
        tags.push(tag(&["closed"]));
    }
    // Channel type tag so clients can distinguish stream/forum/dm without
    // inference, then one `t` per label, then the creator. The same tags lead
    // 39001 and 39002 (see `buzz_core::channel::group_state_identity_tags`).
    tags.push(tag(&["t", &channel.channel_type]));
    // A group's label stored as `mentionable` before that value was the
    // discovery tag is not published: on a group, `["t","mentionable"]` means
    // the bare flag is there too, so a read bound to it (a scoped token's)
    // never sees a group that stopped being mentionable. Other channel types
    // keep publishing such a label; clients need the bare flag anyway.
    let is_group = channel.channel_type == ChannelType::Group.as_str();
    for label in channel
        .labels
        .iter()
        .filter(|label| !is_group || *label != buzz_core::channel::MENTIONABLE_GROUP_TAG)
    {
        tags.push(tag(&["t", label]));
    }
    tags.push(tag(&["P", &hex::encode(&channel.created_by)]));
    // A mentionable group is also findable by `#t:["mentionable"]`, so a
    // client lists every one in one read. It follows `P`, so a reader that
    // takes the `t`s before `P` as labels (NIP-CL identity tags) never sees
    // it as one.
    if mentionable && is_group {
        tags.push(tag(&["t", buzz_core::channel::MENTIONABLE_GROUP_TAG]));
    }
    // Creation time, so readers can pick the oldest of two channels. The
    // event's own created_at changes on every edit.
    tags.push(tag(&[
        buzz_core::channel::CHANNEL_CREATED_AT_TAG,
        &channel.created_at.timestamp().to_string(),
    ]));
    tags.push(tag(&["join_role", join_role.as_str()]));
    // NIP-MA: the channel's community, on every channel (an owner copies it
    // into an upgrade list), in NIP-GG's `community` tag format, and the
    // membership authority of a channel that has one. Discovery only: the
    // relay signs this event, so a reader that grants anything outside the
    // relay learns the authority from somewhere else.
    tags.push(tag(&[
        buzz_core::membership_authority::COMMUNITY_TAG,
        &channel.community_id.to_string(),
    ]));
    if let Some(authority) = channel.membership_authority.as_deref() {
        tags.push(tag(&[
            buzz_core::membership_authority::MEMBERSHIP_AUTHORITY_TAG,
            &hex::encode(authority),
        ]));
    }
    if channel.auto_join && open && channel.archived_at.is_none() && !channel.admin_adds {
        tags.push(tag(&["auto_join"]));
    }
    // Optional topic / purpose for richer client UX
    if let Some(topic) = channel.topic.as_deref().filter(|t| !t.is_empty()) {
        tags.push(tag(&["topic", topic]));
    }
    if let Some(purpose) = channel.purpose.as_deref().filter(|p| !p.is_empty()) {
        tags.push(tag(&["purpose", purpose]));
    }
    // Archived state — clients use this to hide channels from the sidebar.
    if channel.archived_at.is_some() {
        tags.push(tag(&["archived", "true"]));
    }
    // Ephemeral channel TTL — clients use this to show countdown timers.
    if let Some(ttl) = channel.ttl_seconds {
        tags.push(tag(&["ttl", &ttl.to_string()]));
    }
    if let Some(deadline) = channel.ttl_deadline {
        tags.push(tag(&["ttl_deadline", &deadline.to_rfc3339()]));
    }
    tags
}

/// A channel and its active members, read behind the replacement lock of the
/// channel's relay-signed kind:39000 or kind:39001 event, with the
/// `created_at` of that event's live copy.
///
/// The event built from this snapshot is stored by [`Self::replace`] before
/// the lock is released, so racing publishers store in the order they read,
/// each one second past the last: the live event never falls back to state
/// read before a newer publisher's. kind:39002 has the same fence in
/// [`LockedMemberSnapshot`].
pub struct LockedGroupStateSnapshot {
    /// The channel, read behind the lock.
    pub channel: ChannelRecord,
    /// The active members the kind's tags use, read behind the lock: every
    /// member for a DM's kind:39000 (its `p` tags), owners and admins for
    /// kind:39001, and none for any other kind:39000, whose tags do not
    /// mention members. Reading only those keeps the lock short on large
    /// channels.
    pub members: Vec<MemberRecord>,
    /// `created_at` of the coordinate's live event, if it has one.
    pub latest_created_at: Option<u64>,
    /// The tags of the coordinate's live event, if it has one.
    pub latest_tags: Option<Vec<Vec<String>>>,
    kind: i32,
    relay_pubkey: Vec<u8>,
    tx: crate::CommunityTx,
    /// Times lock, reads and replacement as one `replace_addressable_event`
    /// transaction, which is where these writes were timed before.
    timer: crate::observability::TransactionTimer,
}

impl LockedGroupStateSnapshot {
    /// Store `event`, built from this snapshot, as the coordinate's live
    /// event, and release the lock. Returns `(event, false)`, storing
    /// nothing, when an equal or newer event is already live.
    pub async fn replace(self, event: &nostr::Event) -> Result<(StoredEvent, bool)> {
        let Self {
            channel,
            kind,
            relay_pubkey,
            mut tx,
            timer,
            ..
        } = self;
        let channel_id = channel.id;
        if buzz_core::kind::event_kind_i32(event) != kind
            || event.pubkey.to_bytes().as_slice() != relay_pubkey.as_slice()
            || crate::event::extract_d_tag(event) != Some(channel_id.to_string())
        {
            return Err(DbError::InvalidData(
                "group-state replacement does not match its locked coordinate".into(),
            ));
        }
        timer
            .observe(async {
                let (stored, inserted) = crate::replaceable::replace_addressable_event_under_lock(
                    &mut tx,
                    event,
                    Some(channel_id),
                )
                .await?;
                if inserted {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                Ok((stored, inserted))
            })
            .await
    }
}

/// What [`lock_group_state`] read behind the replacement lock.
pub(crate) struct GroupStateRead {
    /// The channel.
    pub(crate) channel: ChannelRecord,
    /// The members the kind's tags use (see [`LockedGroupStateSnapshot`]).
    pub(crate) members: Vec<MemberRecord>,
    /// The coordinate's live event, if it has one.
    pub(crate) latest: Option<LiveGroupEvent>,
}

/// The live relay-signed event of a group-state coordinate.
pub(crate) struct LiveGroupEvent {
    pub(crate) created_at: u64,
    pub(crate) tags: Vec<Vec<String>>,
    pub(crate) content: String,
}

/// Take the replacement lock of `channel_id`'s relay-signed `kind` event on
/// `tx`, then read the live channel, the members that kind's tags use and the
/// live event behind it. The body of [`lock_group_state_snapshot`], shared
/// with writers that bring their own admitted transaction. A deleted or
/// unknown channel is [`DbError::ChannelNotFound`].
pub(crate) async fn lock_group_state(
    tx: &mut crate::CommunityTx,
    kind: i32,
    relay_pubkey: &[u8],
    channel_id: Uuid,
) -> Result<GroupStateRead> {
    if kind != 39000 && kind != 39001 {
        return Err(DbError::InvalidData(format!(
            "group-state snapshots cover kind:39000 and kind:39001, not kind:{kind}"
        )));
    }
    let community_id = tx.community();
    crate::replaceable::take_replacement_lock(tx, kind, relay_pubkey, Some(channel_id)).await?;
    let channel = select_channel(tx.conn(), community_id, channel_id).await?;
    let members = if kind == 39001 {
        crate::channel_members::select_active_members_in_roles(
            tx.conn(),
            community_id,
            channel_id,
            &GROUP_ADMIN_ROLES,
        )
        .await?
    } else if group_metadata_uses_members(&channel) {
        crate::channel_members::select_active_members(tx.conn(), community_id, channel_id).await?
    } else {
        Vec::new()
    };
    let latest: Option<(DateTime<Utc>, String, String)> = sqlx::query_as(
        "SELECT created_at, tags::text, content FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3 \
         AND channel_id = $4 AND deleted_at IS NULL ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community_id.as_uuid())
    .bind(kind)
    .bind(relay_pubkey)
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;
    let latest = latest
        .map(|(created_at, tags, content)| {
            Ok::<_, DbError>(LiveGroupEvent {
                created_at: created_at.timestamp() as u64,
                tags: serde_json::from_str::<Vec<Vec<String>>>(&tags)
                    .map_err(|e| DbError::InvalidData(format!("stored tags are not tags: {e}")))?,
                content,
            })
        })
        .transpose()?;
    Ok(GroupStateRead {
        channel,
        members,
        latest,
    })
}

/// Take the replacement lock of `channel_id`'s relay-signed `kind` event
/// (39000 or 39001), then read the channel, the members that kind's tags
/// use and the live event's `created_at` behind it. See
/// [`LockedGroupStateSnapshot`]. Any other `kind` is refused.
pub async fn lock_group_state_snapshot(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    kind: i32,
    relay_pubkey: &[u8],
) -> Result<LockedGroupStateSnapshot> {
    if kind != 39000 && kind != 39001 {
        return Err(DbError::InvalidData(format!(
            "group-state snapshots cover kind:39000 and kind:39001, not kind:{kind}"
        )));
    }
    // The same writer population and transaction timer as
    // `Db::replace_addressable_event`, which stored these events before.
    let mut tx = crate::begin_community_event_write_transaction_with_legacy_metrics(
        pool,
        crate::WriteScope::Channel(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let timer = crate::observability::TransactionTimer::start(
        crate::observability::TransactionOperation::ReplaceAddressableEvent,
    );
    let GroupStateRead {
        channel,
        members,
        latest,
    } = lock_group_state(&mut tx, kind, relay_pubkey, channel_id).await?;
    Ok(LockedGroupStateSnapshot {
        channel,
        members,
        latest_created_at: latest.as_ref().map(|event| event.created_at),
        latest_tags: latest.map(|event| event.tags),
        kind,
        relay_pubkey: relay_pubkey.to_vec(),
        tx,
        timer,
    })
}

/// Partial update for channel metadata. Every field is `None` to leave the
/// column unchanged.
#[derive(Default)]
pub struct ChannelUpdate {
    /// New channel name, or `None` to leave unchanged.
    pub name: Option<String>,
    /// New channel description, or `None` to leave unchanged.
    pub description: Option<String>,
    /// New visibility (`"open"`/`"private"`), or `None` to leave unchanged.
    pub visibility: Option<String>,
    /// TTL change: outer `None` leaves it unchanged, `Some(None)` clears the
    /// ephemeral TTL (channel becomes permanent), `Some(Some(secs))` sets it.
    /// On any change the `ttl_deadline` is reset to `NOW() + ttl_seconds`.
    pub ttl_seconds: Option<Option<i32>>,
    /// Replacement label set (empty clears it), or `None` to leave unchanged.
    /// Callers validate with `buzz_core::channel::parse_channel_labels`.
    pub labels: Option<Vec<String>>,
    /// New join role (`"member"`/`"guest"`), or `None` to leave unchanged.
    pub join_role: Option<String>,
    /// New unlisted flag, or `None` to leave unchanged. It decides listing,
    /// not admission, so it does not take the membership lock.
    pub unlisted: Option<bool>,
    /// Whether the relay joins new community members into the channel, or
    /// `None` to leave unchanged. `Some(true)` needs an open, unarchived
    /// channel; `apply_channel_metadata_event` refuses it otherwise.
    pub auto_join: Option<bool>,
    /// Whether only owners and admins may add people, or `None` to leave
    /// unchanged. It decides admission, so it takes the membership lock.
    pub admin_adds: Option<bool>,
    /// Groups only: whether messages may mention the group, or `None` to
    /// leave unchanged. Turning it on for a group without a handle gives the
    /// group its default handle, derived from its name.
    pub mentionable: Option<bool>,
    /// Groups only: a new handle, already parsed by
    /// [`buzz_core::channel::parse_group_handle`], or `None` to leave
    /// unchanged. A handle is never cleared.
    pub handle: Option<String>,
}

impl ChannelUpdate {
    /// True when no field is set.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.visibility.is_none()
            && self.ttl_seconds.is_none()
            && self.labels.is_none()
            && self.join_role.is_none()
            && self.unlisted.is_none()
            && self.auto_join.is_none()
            && self.admin_adds.is_none()
            && self.mentionable.is_none()
            && self.handle.is_none()
    }

    /// True when the update changes a setting that decides admission:
    /// visibility, `join_role` or `admin_adds`.
    pub fn changes_admission(&self) -> bool {
        self.visibility.is_some() || self.join_role.is_some() || self.admin_adds.is_some()
    }
}

/// Updates channel metadata dynamically.
///
/// At least one field must be provided; returns `InvalidData` otherwise.
/// Returns the updated `ChannelRecord` on success.
///
/// `sender` must be the authenticated pubkey making the change. It decides
/// the private-to-open rule, as for kind:9002 (see [`update_channel_on`]).
pub async fn update_channel(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    updates: ChannelUpdate,
    sender: &[u8],
) -> Result<ChannelRecord> {
    if updates.is_empty() {
        return Err(DbError::InvalidData(
            "at least one field must be provided for update".to_string(),
        ));
    }

    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut locked = lock_channel_for_settings_write(&mut tx, channel_id, &updates).await?;
    update_channel_on(&mut locked, updates, sender).await?;
    tx.commit().await?;

    get_channel_with_operation(
        pool,
        community_id,
        channel_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
}

#[derive(Clone, Copy)]
enum TtlLock {
    Shared,
    Exclusive,
}

/// Takes the per-channel TTL advisory lock (see [`channel_ttl_lock_key`]) on `tx`.
async fn lock_channel_ttl(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    mode: TtlLock,
) -> Result<()> {
    let sql = match mode {
        TtlLock::Shared => "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))",
        TtlLock::Exclusive => "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
    };
    sqlx::query(sql)
        .bind(channel_ttl_lock_key(tx.community(), channel_id))
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// The only way to write a channel's settings. Only
/// [`lock_channel_for_settings_write`] makes one, after it takes the locks
/// on the transaction it borrows, and every settings write is a method on
/// it. The borrow binds the locks to that transaction: a writer cannot use
/// them with another transaction or after its commit, skip a lock, or take
/// the locks in a different order.
pub(crate) struct ChannelSettingsWriter<'tx> {
    tx: &'tx mut crate::CommunityTx,
    channel_id: Uuid,
    admission: bool,
    ttl: TtlLock,
    previous_visibility: String,
    archived: bool,
    listed: bool,
    admin_adds: bool,
    sealed: bool,
    name: String,
    channel_type: String,
    handle: Option<String>,
}

impl ChannelSettingsWriter<'_> {
    /// The channel's visibility when the lock was taken (`"open"` or `"private"`).
    pub(crate) fn previous_visibility(&self) -> &str {
        &self.previous_visibility
    }

    /// Whether the channel was archived when the lock was taken. The row
    /// lock keeps this current until the transaction ends.
    pub(crate) fn archived(&self) -> bool {
        self.archived
    }

    /// Whether the channel was listed ([`LISTED_CHANNEL_SQL`]) when the lock
    /// was taken. The row lock keeps this current until the transaction ends.
    pub(crate) fn listed(&self) -> bool {
        self.listed
    }

    /// Whether the channel had `admin_adds` on when the lock was taken. The
    /// row lock keeps this current until the transaction ends.
    pub(crate) fn admin_adds(&self) -> bool {
        self.admin_adds
    }

    /// Whether the channel names a membership authority (NIP-MA) as of the
    /// lock. A list can change the column (an upgrade, a handoff), but only in
    /// a transaction that holds this lock, so the answer holds until the lock
    /// is released.
    pub(crate) fn has_membership_authority(&self) -> bool {
        self.sealed
    }

    /// The channel's name and type when the lock was taken. The row lock
    /// keeps them current until the transaction ends.
    pub(crate) fn name_and_type(&self) -> (&str, &str) {
        (&self.name, &self.channel_type)
    }

    /// The locked transaction, for writes that are not channel settings
    /// (for example, storing the event that requested the change).
    pub(crate) fn tx(&mut self) -> &mut crate::CommunityTx {
        self.tx
    }

    /// Refuse `updates` if this lock does not cover them. This catches a
    /// caller that took the lock for one set of changes and then writes
    /// another set.
    fn check_covers(&self, updates: &ChannelUpdate) -> Result<()> {
        let covered = (self.admission || !updates.changes_admission())
            && (matches!(self.ttl, TtlLock::Exclusive) || updates.ttl_seconds.is_none());
        if covered {
            Ok(())
        } else {
            Err(DbError::InvalidData(
                "channel settings write is not covered by its lock".into(),
            ))
        }
    }
}

/// Takes, on `tx`, every lock a write to `channel_id`'s settings needs, in
/// the one order that all channel writers use:
///
/// 1. the channel's membership lock, when `updates` changes visibility,
///    `join_role` or `admin_adds`. Those settings decide admission, and `put_member` and
///    a huddle join decide admission under this lock. So an admission either
///    sees the old setting and commits first, or sees the new one.
/// 2. the channel's TTL lock: EXCLUSIVE for a TTL change, SHARED otherwise.
///    A TTL change can switch the event-commit fast path
///    (`event_follow_up::refresh_channel_ttls`, which reads `ttl_seconds`
///    under the SHARED lock). With the EXCLUSIVE lock, a concurrent event
///    either sees the new TTL or commits before this change.
/// 3. the channel row, `FOR NO KEY UPDATE`.
///
/// Roster publication holds the membership lock and then, at commit, takes
/// the TTL lock and updates the row. A huddle join and a `put_members`
/// membership write take the membership lock, then the TTL lock, then the
/// row; the row lock is what orders them against an archive, which does not
/// take the membership lock. A writer that took these locks in any other
/// order could wait for one of them while it waits for this one.
///
/// Returns `ChannelNotFound` when the channel is missing or deleted.
pub(crate) async fn lock_channel_for_settings_write<'tx>(
    tx: &'tx mut crate::CommunityTx,
    channel_id: Uuid,
    updates: &ChannelUpdate,
) -> Result<ChannelSettingsWriter<'tx>> {
    let ttl = if updates.ttl_seconds.is_some() {
        TtlLock::Exclusive
    } else {
        TtlLock::Shared
    };
    lock_channel_row(tx, channel_id, updates.changes_admission(), ttl).await
}

/// Takes the locks that deleting `channel_id` needs, in the same order as
/// [`lock_channel_for_settings_write`]. A delete ends admission, so it takes
/// the membership lock: a membership write or a huddle join either commits
/// first or, under the lock, finds the channel deleted. A delete does not
/// change the TTL, so the TTL lock is SHARED.
async fn lock_channel_for_delete(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
) -> Result<ChannelSettingsWriter<'_>> {
    lock_channel_row(tx, channel_id, true, TtlLock::Shared).await
}

async fn lock_channel_row(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    admission: bool,
    ttl: TtlLock,
) -> Result<ChannelSettingsWriter<'_>> {
    // scope-lint: manual: channels WHERE community_id = $1 AND id = $2; {} is a column predicate
    let community_id = tx.community();
    if admission {
        crate::channel_members::acquire_channel_membership_lock(
            tx.conn(),
            community_id,
            channel_id,
        )
        .await?;
    }
    lock_channel_ttl(tx, channel_id, ttl).await?;
    // `FOR NO KEY UPDATE`, like a huddle join: it orders this write against
    // every other settings write and a huddle join, but not against a
    // `KEY SHARE` lock on the channel (`insert_auto_membership`'s channel
    // check).
    #[allow(clippy::type_complexity)]
    let (previous_visibility, archived, listed, admin_adds, sealed, name, channel_type, handle): (
        String,
        bool,
        bool,
        bool,
        bool,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT visibility::text, archived_at IS NOT NULL, {LISTED_CHANNEL_SQL}, admin_adds, \
             membership_authority IS NOT NULL, name, channel_type::text, handle \
             FROM channels \
             WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL FOR NO KEY UPDATE"
    )))
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?
    .ok_or(DbError::ChannelNotFound(channel_id))?;
    Ok(ChannelSettingsWriter {
        tx,
        channel_id,
        admission,
        ttl,
        previous_visibility,
        archived,
        listed,
        admin_adds,
        sealed,
        name,
        channel_type,
        handle,
    })
}

/// Writes the set fields of `updates` to the locked channel row on `tx`.
/// The caller owns the commit.
///
/// Opening a private channel publishes its existing history to new readers.
/// So a private channel may be opened only when it has never held anyone but
/// `sender` and `sender`'s own agents (NIP-OA), for example a Solo chat;
/// removed members count, because their posts stay. A visibility change
/// holds the membership lock (`lock_channel_for_settings_write`), so the
/// member set read here stays the same until commit.
async fn update_channel_on(
    w: &mut ChannelSettingsWriter<'_>,
    mut updates: ChannelUpdate,
    sender: &[u8],
) -> Result<()> {
    if updates.is_empty() {
        return Err(DbError::InvalidData(
            "at least one field must be provided for update".to_string(),
        ));
    }
    w.check_covers(&updates)?;
    // The relay never joins anyone into a channel whose membership its
    // authority sets (NIP-MA). This is the one writer of the column, so the
    // event path and `update_channel` both refuse here.
    if updates.auto_join == Some(true) && w.has_membership_authority() {
        return Err(DbError::AccessDenied(
            AUTO_JOIN_AUTHORITY_REFUSAL.to_string(),
        ));
    }
    if updates.visibility.as_deref() == Some(ChannelVisibility::Open.as_str())
        && w.previous_visibility() == ChannelVisibility::Private.as_str()
    {
        if has_member_besides_sender_and_agents(w, sender).await? {
            return Err(DbError::AccessDenied(PRIVATE_TO_OPEN_REFUSAL.to_string()));
        }
        // Private imported history never turns source authors into Buzz
        // channel members, so refuse private-to-open whenever this channel has
        // any `require_private_target` import session (even completed or
        // aborted, since abort does not undo committed batches).
        let has_private_import: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM channel_import_jobs \
                 WHERE community_id = $1 \
                   AND channel_id = $2 \
                   AND require_private_target \
             )",
        )
        .bind(w.tx.community().as_uuid())
        .bind(w.channel_id)
        .fetch_one(w.tx.conn())
        .await?;
        if has_private_import {
            return Err(DbError::AccessDenied(
                "a private channel with private imported history cannot be made open; create a new open channel instead".to_string(),
            ));
        }
    }
    let channel_id = w.channel_id;
    let tx = &mut *w.tx;
    let community_id = tx.community();
    if let Some(name) = updates.name.as_mut() {
        *name = buzz_core::channel::canonical_channel_name(name).to_owned();
        if name.is_empty() {
            return Err(DbError::InvalidData("channel name is required".into()));
        }
    }
    if w.channel_type != ChannelType::Group.as_str()
        && (updates.mentionable.is_some() || updates.handle.is_some())
    {
        return Err(DbError::AccessDenied(GROUP_SETTINGS_ONLY.into()));
    }
    // A group created before handles existed gets its default on its first
    // settings edit (any kind:9002 but an archive or unarchive alone), so a
    // mentionable group always has a handle. A handle is never cleared.
    if w.channel_type == ChannelType::Group.as_str() && updates.handle.is_some() {
        lock_group_handles(tx.conn(), community_id).await?;
    }
    if w.channel_type == ChannelType::Group.as_str()
        && updates.handle.is_none()
        && w.handle.is_none()
    {
        let name = updates.name.as_deref().unwrap_or(&w.name);
        updates.handle = Some(default_group_handle(tx.conn(), community_id, name).await?);
    }

    // One static statement. A `None` field binds NULL and keeps the column
    // (`COALESCE`); no field can be set to NULL, except through the TTL flag,
    // which sets or clears the TTL and resets its deadline from now.
    // Keep each audience's last loss separately: unlisting can take a channel
    // out of broad reads before another edit takes it out of named reads.
    let ttl_set = updates.ttl_seconds.is_some();
    let ttl_seconds = updates.ttl_seconds.flatten();
    let q = sqlx::query(
        "UPDATE channels SET \
         name = COALESCE($1, name), \
         description = COALESCE($2, description), \
         visibility = COALESCE($3::channel_visibility, visibility), \
         join_role = COALESCE($4, join_role), \
         unlisted = COALESCE($5, unlisted), \
         auto_join = COALESCE($6, auto_join), \
         admin_adds = COALESCE($7, admin_adds), \
         ttl_seconds = CASE WHEN $8 THEN $9::int ELSE ttl_seconds END, \
         ttl_deadline = CASE WHEN $8 THEN NOW() + $9::int * INTERVAL '1 second' \
                             ELSE ttl_deadline END, \
         labels = COALESCE($10::text[], labels), \
         mentionable = COALESCE($13, mentionable), \
         handle = COALESCE($14, handle), \
         artifact_access_modified_at = CASE \
             WHEN (COALESCE($3::channel_visibility, visibility) = 'open' \
                   AND (visibility <> 'open' OR (unlisted AND NOT COALESCE($5, unlisted)))) \
               OR ($8 AND $9::int IS NULL AND ttl_seconds IS NOT NULL) \
             THEN clock_timestamp() ELSE artifact_access_modified_at END, \
         artifact_listed_access_lost_at = CASE \
             WHEN ttl_seconds IS NULL AND visibility = 'open' AND NOT unlisted \
               AND (COALESCE($3::channel_visibility, visibility) <> 'open' \
                    OR COALESCE($5, unlisted) OR ($8 AND $9::int IS NOT NULL)) \
             THEN clock_timestamp() ELSE artifact_listed_access_lost_at END, \
         artifact_open_access_lost_at = CASE \
             WHEN ttl_seconds IS NULL AND visibility = 'open' \
               AND (COALESCE($3::channel_visibility, visibility) <> 'open' \
                    OR ($8 AND $9::int IS NOT NULL)) \
             THEN clock_timestamp() ELSE artifact_open_access_lost_at END, \
         artifact_member_access_lost_at = CASE \
             WHEN ttl_seconds IS NULL AND $8 AND $9::int IS NOT NULL \
             THEN clock_timestamp() ELSE artifact_member_access_lost_at END, \
         updated_at = NOW() \
         WHERE community_id = $11 AND id = $12 AND deleted_at IS NULL",
    )
    .bind(updates.name.as_deref())
    .bind(updates.description.as_deref())
    .bind(updates.visibility.as_deref())
    .bind(updates.join_role.as_deref())
    .bind(updates.unlisted)
    .bind(updates.auto_join)
    .bind(updates.admin_adds)
    .bind(ttl_set)
    .bind(ttl_seconds)
    .bind(updates.labels.as_ref())
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(updates.mentionable)
    .bind(updates.handle.as_deref());

    // The locked name is what a visibility or unlisted change that
    // [`LISTED_NAME_INDEX`] refuses would have listed.
    let result = q.execute(tx.conn()).await.map_err(|e| {
        name_or_handle_taken(
            e,
            Some(updates.name.as_deref().unwrap_or(&w.name)),
            updates.handle.as_deref(),
        )
    })?;
    if result.rows_affected() == 0 {
        return Err(DbError::ChannelNotFound(channel_id));
    }
    Ok(())
}

/// Sets the topic for a channel, recording who set it and when.
pub async fn set_topic(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    topic: &str,
    set_by: &[u8],
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut locked =
        lock_channel_for_settings_write(&mut tx, channel_id, &ChannelUpdate::default()).await?;
    set_topic_on(&mut locked, topic, set_by).await?;
    tx.commit().await?;
    Ok(())
}

async fn set_topic_on(w: &mut ChannelSettingsWriter<'_>, topic: &str, set_by: &[u8]) -> Result<()> {
    let channel_id = w.channel_id;
    let tx = &mut *w.tx;
    let result = sqlx::query(
        "UPDATE channels SET topic = $1, topic_set_by = $2, topic_set_at = NOW() \
         WHERE community_id = $3 AND id = $4 AND deleted_at IS NULL",
    )
    .bind(topic)
    .bind(set_by)
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::ChannelNotFound(channel_id));
    }
    Ok(())
}

/// Sets the purpose for a channel, recording who set it and when.
pub async fn set_purpose(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
    purpose: &str,
    set_by: &[u8],
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut locked =
        lock_channel_for_settings_write(&mut tx, channel_id, &ChannelUpdate::default()).await?;
    set_purpose_on(&mut locked, purpose, set_by).await?;
    tx.commit().await?;
    Ok(())
}

async fn set_purpose_on(
    w: &mut ChannelSettingsWriter<'_>,
    purpose: &str,
    set_by: &[u8],
) -> Result<()> {
    let channel_id = w.channel_id;
    let tx = &mut *w.tx;
    let result = sqlx::query(
        "UPDATE channels SET purpose = $1, purpose_set_by = $2, purpose_set_at = NOW() \
         WHERE community_id = $3 AND id = $4 AND deleted_at IS NULL",
    )
    .bind(purpose)
    .bind(set_by)
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .execute(tx.conn())
    .await?;
    if result.rows_affected() == 0 {
        return Err(DbError::ChannelNotFound(channel_id));
    }
    Ok(())
}

/// Archives a channel.
///
/// Returns `AccessDenied` if the channel is already archived.
/// Returns `ChannelNotFound` if the channel does not exist or is deleted.
pub async fn archive_channel(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut locked =
        lock_channel_for_settings_write(&mut tx, channel_id, &ChannelUpdate::default()).await?;
    set_archived_on(&mut locked, true).await?;
    tx.commit().await?;
    Ok(())
}

/// Unarchives a channel.
///
/// Returns `AccessDenied` if the channel is not currently archived.
/// Returns `ChannelNotFound` if the channel does not exist or is deleted.
pub async fn unarchive_channel(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut locked =
        lock_channel_for_settings_write(&mut tx, channel_id, &ChannelUpdate::default()).await?;
    set_archived_on(&mut locked, false).await?;
    tx.commit().await?;
    Ok(())
}

/// Archives (`archive = true`) or restores the channel on `tx`. Refuses with
/// `AccessDenied` when the channel is already in that state. Restoring an
/// ephemeral channel restarts its TTL deadline.
async fn set_archived_on(w: &mut ChannelSettingsWriter<'_>, archive: bool) -> Result<()> {
    let channel_id = w.channel_id;
    let tx = &mut *w.tx;
    let community_id = tx.community();
    let row = sqlx::query(
        "SELECT archived_at FROM channels WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(tx.conn())
    .await?;

    match row {
        None => return Err(DbError::ChannelNotFound(channel_id)),
        Some(r) => {
            let archived_at: Option<DateTime<Utc>> = r.try_get("archived_at")?;
            if archive && archived_at.is_some() {
                return Err(DbError::AccessDenied(
                    "channel is already archived".to_string(),
                ));
            }
            if !archive && archived_at.is_none() {
                return Err(DbError::AccessDenied("channel is not archived".to_string()));
            }
        }
    }

    let sql = if archive {
        "UPDATE channels SET archived_at = NOW() \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL AND archived_at IS NULL"
    } else {
        "UPDATE channels SET archived_at = NULL, unarchived_at = clock_timestamp(), \
             ttl_deadline = CASE \
                 WHEN ttl_seconds IS NOT NULL THEN NOW() + (ttl_seconds || ' seconds')::interval \
                 ELSE ttl_deadline \
             END \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL AND archived_at IS NOT NULL"
    };
    sqlx::query(sql)
        .bind(community_id.as_uuid())
        .bind(channel_id)
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// The channel changes named by one kind:9002 event. `None` leaves a value
/// unchanged.
#[derive(Default)]
pub struct ChannelMetadataEdit {
    /// Name, description, visibility, TTL, labels, `join_role` and `auto_join`.
    pub columns: ChannelUpdate,
    /// New topic, recorded as set by the event's author.
    pub topic: Option<String>,
    /// New purpose, recorded as set by the event's author.
    pub purpose: Option<String>,
    /// `Some(true)` archives the channel; `Some(false)` restores it.
    pub archived: Option<bool>,
    /// Set for a relay operator's name-only rename, whatever the operator's
    /// channel role. It may rename an archived listed channel
    /// ([`LISTED_CHANNEL_SQL`]), which stays archived. Checked under the row
    /// lock.
    pub operator_rename: bool,
    /// Set when the actor is the channel's owner or admin. An operator rename
    /// without it applies only to a listed channel.
    pub channel_authority: bool,
}

/// The result of [`Db::apply_channel_metadata_event`].
pub struct ChannelMetadataWrite {
    /// The stored kind:9002 event.
    pub stored: StoredEvent,
    /// `false` when the event was already stored. Nothing was changed then:
    /// its changes committed with it the first time.
    pub inserted: bool,
    /// The channel's visibility before this event (`"open"` or `"private"`).
    pub previous_visibility: String,
}

/// The refusal of a private-to-open change on a channel that holds, or once
/// held, someone besides the sender and the sender's own agents.
const PRIVATE_TO_OPEN_REFUSAL: &str =
    "a private channel with other members cannot be made open; create a new open channel instead";

/// Whether the locked channel has a member, current or removed, that is neither
/// `sender` nor an agent whose NIP-OA owner is `sender`. Removed members count:
/// their posts stay in the history that opening would publish.
async fn has_member_besides_sender_and_agents(
    w: &mut ChannelSettingsWriter<'_>,
    sender: &[u8],
) -> Result<bool> {
    let channel_id = w.channel_id;
    let tx = w.tx();
    let community_id = tx.community();
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM channel_members m \
         LEFT JOIN users u ON u.community_id = m.community_id AND u.pubkey = m.pubkey \
         WHERE m.community_id = $1 AND m.channel_id = $2 \
         AND m.pubkey <> $3 AND u.agent_owner_pubkey IS DISTINCT FROM $3)",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .bind(sender)
    .fetch_one(tx.conn())
    .await?)
}

pub(crate) async fn apply_channel_metadata_event(
    pool: &PgPool,
    push_enqueue: Option<crate::runtime::push_enqueue::PushEnqueue>,
    community_id: CommunityId,
    channel_id: Uuid,
    event: &nostr::Event,
    edit: ChannelMetadataEdit,
    system_messages: &[nostr::Event],
) -> Result<ChannelMetadataWrite> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(community_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(push_enqueue);

    // The row lock also orders two copies of the same event: the second
    // waits, then sees the first stored.
    let mut locked = lock_channel_for_settings_write(&mut tx, channel_id, &edit.columns).await?;
    let previous_visibility = locked.previous_visibility().to_owned();

    // The same writes as `Db::insert_event_with_thread_metadata`.
    let (stored, inserted) = crate::event::insert_event_with_thread_metadata_tx(
        locked.tx(),
        event,
        Some(channel_id),
        None,
    )
    .await?;
    if !inserted {
        tx.rollback().await?;
        return Ok(ChannelMetadataWrite {
            stored,
            inserted,
            previous_visibility,
        });
    }
    // Decide the archive state and an operator's right to rename here,
    // after the duplicate check and under the row lock, not during
    // validation. A resend that races the first commit then sees that commit
    // as a duplicate (above), never as a channel already in the requested
    // state, and an owner who makes the channel private or unlisted
    // meanwhile is seen.
    if edit.operator_rename && !edit.channel_authority && !locked.listed() {
        return Err(DbError::AccessDenied(
            "a relay operator may rename only a listed channel".to_string(),
        ));
    }
    match (locked.archived(), edit.archived) {
        (true, Some(false)) | (false, None | Some(true)) => {}
        (true, None) if edit.operator_rename && locked.listed() => {}
        (true, _) => return Err(DbError::AccessDenied("channel is archived".to_string())),
        (false, Some(false)) => {
            return Err(DbError::AccessDenied("channel is not archived".to_string()));
        }
    }
    // `auto_join` only makes sense where a kind:9021 self-join would work:
    // an open, unarchived channel. Decide it here, under the row lock and
    // after the archive decision, on the state this event leaves behind, so
    // one event may open a channel and flag it, and a concurrent archive
    // cannot slip past a check made before the lock. Either value needs the
    // event to leave the channel open: the relay role that authorizes
    // `auto_join` needs no channel membership, so a `false` on a private
    // channel would store and fan out an event, with its mentions and
    // notice, in a channel its sender cannot read. One refusal for both
    // values also keeps the response from telling them apart.
    if let Some(auto_join) = edit.columns.auto_join {
        let visibility = edit
            .columns
            .visibility
            .as_deref()
            .unwrap_or(locked.previous_visibility());
        let archived = edit.archived.unwrap_or(locked.archived());
        if visibility != ChannelVisibility::Open.as_str() || (auto_join && archived) {
            return Err(DbError::AccessDenied(
                "auto_join requires an open, unarchived channel".to_string(),
            ));
        }
        // Nobody joins a channel with `admin_adds` on by themselves, so it
        // cannot be a default channel either.
        let admin_adds = edit.columns.admin_adds.unwrap_or(locked.admin_adds());
        if auto_join && admin_adds {
            return Err(DbError::AccessDenied(
                "auto_join is not available while only owners and admins can add people"
                    .to_string(),
            ));
        }
    }
    let (locked_name, channel_type) = locked.name_and_type();
    // Any `admin_adds` tag, `false` too, is refused on a type that can never
    // have the setting, as `auto_join` is: a no-op write would still post an
    // `admin_adds_changed` notice there.
    if edit.columns.admin_adds.is_some() && !admin_adds_type_allowed(channel_type) {
        return Err(DbError::AccessDenied(ADMIN_ADDS_TYPE_REFUSAL.into()));
    }
    // Decided on the state this event leaves behind, so renaming, opening or
    // unarchiving a starter with `admin_adds` on is refused too.
    if let Some(refusal) = admin_adds_refusal(
        edit.columns.admin_adds.unwrap_or(locked.admin_adds()),
        edit.columns.name.as_deref().unwrap_or(locked_name),
        channel_type,
        edit.columns
            .visibility
            .as_deref()
            .unwrap_or(locked.previous_visibility()),
        edit.archived.unwrap_or(locked.archived()),
    ) {
        return Err(DbError::AccessDenied(refusal.into()));
    }
    // The same state, for a channel with a membership authority, whatever its
    // `admin_adds`: a rename (an operator's included), opening or unarchiving
    // that would leave it a starter is refused.
    if locked.has_membership_authority()
        && admin_adds_strands_starter(
            true,
            edit.columns.name.as_deref().unwrap_or(locked_name),
            channel_type,
            edit.columns
                .visibility
                .as_deref()
                .unwrap_or(locked.previous_visibility()),
            edit.archived.unwrap_or(locked.archived()),
        )
    {
        return Err(DbError::AccessDenied(AUTHORITY_STARTER_REFUSAL.into()));
    }
    crate::insert_mentions_in_transaction(locked.tx(), event, Some(channel_id)).await?;

    let ChannelMetadataEdit {
        columns,
        topic,
        purpose,
        archived,
        operator_rename: _,
        channel_authority: _,
    } = edit;
    let actor = event.pubkey.to_bytes();
    if !columns.is_empty() {
        update_channel_on(&mut locked, columns, &actor).await?;
    }
    if let Some(topic) = topic {
        set_topic_on(&mut locked, &topic, &actor).await?;
    }
    if let Some(purpose) = purpose {
        set_purpose_on(&mut locked, &purpose, &actor).await?;
    }
    if let Some(archive) = archived {
        set_archived_on(&mut locked, archive).await?;
    }
    // The same writes as `Db::insert_event`.
    for message in system_messages {
        let (_, message_inserted) =
            crate::event::insert_event_in_transaction(locked.tx(), message, Some(channel_id))
                .await?;
        if message_inserted {
            crate::insert_mentions_in_transaction(locked.tx(), message, Some(channel_id)).await?;
        }
    }
    tx.commit().await?;
    Ok(ChannelMetadataWrite {
        stored,
        inserted,
        previous_visibility,
    })
}

/// Soft-delete a channel by setting `deleted_at = NOW()`.
///
/// Returns `Ok(true)` if the channel was deleted, `Ok(false)` if already
/// deleted or not found.
pub async fn soft_delete_channel(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<bool> {
    Ok(
        soft_delete_channel_capturing_members(pool, community_id, channel_id)
            .await?
            .is_some(),
    )
}

/// A deleted channel's type and the members active when it was deleted.
#[derive(Debug, Clone)]
pub struct DeletedChannel {
    /// The channel's type, e.g. `stream`.
    pub channel_type: String,
    /// The pubkeys of its active members, oldest first.
    pub members: Vec<Vec<u8>>,
}

/// [`soft_delete_channel`], also returning who was a member at the deletion's
/// serialization point: read under the same membership lock, so a join either
/// commits first and is included, or waits and is then refused. Cancels any
/// pending NIP-SL scheduled sends for `channel_id` in the same transaction.
/// `None` when the channel was already deleted or never existed.
pub async fn soft_delete_channel_capturing_members(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<Option<DeletedChannel>> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let mut writer = match lock_channel_for_delete(&mut tx, channel_id).await {
        Ok(writer) => writer,
        Err(DbError::ChannelNotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let channel_type: String = sqlx::query_scalar(
        "SELECT channel_type::text FROM channels WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_one(writer.tx.conn())
    .await?;
    // scope-lint: roster: channel deletion captures every member, writers included, for removal notices
    let members: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT pubkey FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND removed_at IS NULL \
         ORDER BY joined_at ASC",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_all(writer.tx.conn())
    .await?;
    soft_delete_on(&mut writer).await?;
    drop(writer);
    // A deleted channel decides no request: its pending requests and the
    // lists kept for them go with it (NIP-MA, "Archive and deletion").
    crate::store::membership_authority_lists::clear_channel(&mut tx, channel_id).await?;
    crate::scheduled_send::cancel_schedules_in_transaction(
        &mut tx,
        crate::scheduled_send::CancelTarget::Channel(channel_id),
        "channel_deleted",
        chrono::Utc::now().timestamp(),
    )
    .await?;
    tx.commit().await?;
    Ok(Some(DeletedChannel {
        channel_type,
        members,
    }))
}

async fn soft_delete_on(w: &mut ChannelSettingsWriter<'_>) -> Result<()> {
    if !w.admission {
        return Err(DbError::InvalidData(
            "channel delete is not covered by its lock".into(),
        ));
    }
    let channel_id = w.channel_id;
    let community_id = w.tx.community();
    // Artifact sync reads `deleted_at` as a change time, like other sync stamps.
    sqlx::query(
        "UPDATE channels SET deleted_at = clock_timestamp() WHERE community_id = $1 AND id = $2",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .execute(w.tx.conn())
    .await?;
    Ok(())
}

/// Archive ephemeral channels whose TTL deadline has passed.
///
/// Returns the `(community_id, host, channel_id)` list that was archived. Idempotent — the
/// `archived_at IS NULL` guard prevents double-archiving even if called
/// concurrently from multiple relay pods.
pub async fn reap_expired_ephemeral_channels(pool: &PgPool) -> Result<Vec<ReapedEphemeralChannel>> {
    let mut connection = crate::observability::acquire_writer(
        pool,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    // scope-lint: fleet: the TTL reaper finds expired channels in every community
    let communities: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT ch.community_id FROM channels AS ch \
         JOIN communities AS c ON ch.community_id = c.id \
         WHERE ch.ttl_seconds IS NOT NULL \
           AND ch.ttl_deadline < NOW() \
           AND ch.archived_at IS NULL \
           AND ch.deleted_at IS NULL \
           AND c.archived_at IS NULL \
         ORDER BY ch.community_id",
    )
    .fetch_all(&mut *connection)
    .await?;
    drop(connection);
    let reaped = crate::sweep_admitted_communities(
        pool,
        communities,
        crate::observability::WriterOperation::Maintenance,
        "ephemeral_channel_reap",
        |id, mut tx| async move {
            // This archive takes no advisory lock, unlike
            // `lock_channel_for_settings_write`. It does not need one: it is
            // a single UPDATE whose WHERE clause holds every condition for
            // the archive. The UPDATE waits for the row lock of any writer
            // that holds the row (a TTL refresh, a settings write, a huddle
            // join). Under READ COMMITTED, PostgreSQL then checks the WHERE
            // clause again against the version that writer committed. So a
            // refresh that moved the deadline wins, a channel archived or
            // deleted meanwhile is skipped, and a join that held the row
            // commits first. Do not split this into a read and a write.
            let rows = sqlx::query(
                "UPDATE channels AS ch SET archived_at = NOW() \
                 FROM communities AS c \
                 WHERE ch.community_id = $1 AND ch.community_id = c.id \
                   AND ch.ttl_seconds IS NOT NULL AND ch.ttl_deadline < NOW() \
                   AND ch.archived_at IS NULL AND ch.deleted_at IS NULL \
                   AND c.archived_at IS NULL \
                 RETURNING ch.community_id, c.host, ch.id",
            )
            .bind(id)
            .fetch_all(tx.conn())
            .await?;
            let parsed = rows
                .into_iter()
                .map(|row| {
                    Ok(ReapedEphemeralChannel {
                        community_id: CommunityId::from_uuid(row.try_get("community_id")?),
                        host: row.try_get("host")?,
                        channel_id: row.try_get("id")?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            tx.commit().await?;
            Ok(parsed)
        },
    )
    .await;
    Ok(reaped.into_iter().flatten().collect())
}

impl Db {
    /// Creates a new channel, bootstraps the creator as owner, and returns the record.
    ///
    /// The channel id is made here, so the call names the community's home.
    /// Scope: [`Scope::Home`].
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(name = "create_channel", system = "postgresql")]
    pub async fn create_channel(
        &self,
        scope: Scope,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
        description: Option<&str>,
        created_by: &[u8],
        ttl_seconds: Option<i32>,
    ) -> Result<ChannelRecord> {
        let community_id = scope.home_key()?;
        create_channel(
            &self.pool,
            community_id,
            name,
            channel_type,
            visibility,
            description,
            created_by,
            ttl_seconds,
            &[],
            false,
        )
        .await
    }

    /// Creates a channel with a client-supplied UUID.
    ///
    /// Returns `(record, true)` if newly created, `(record, false)` if already exists.
    /// Scope: [`Scope::Channel`].
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(name = "create_channel_with_id", system = "postgresql")]
    pub async fn create_channel_with_id(
        &self,
        scope: Scope,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
        description: Option<&str>,
        created_by: &[u8],
        ttl_seconds: Option<i32>,
    ) -> Result<(ChannelRecord, bool)> {
        let (community_id, channel_id) = scope.channel_key()?;
        create_channel_with_id(
            &self.pool,
            community_id,
            channel_id,
            name,
            channel_type,
            visibility,
            description,
            created_by,
            ttl_seconds,
            &[],
        )
        .await
    }

    /// Creates `channel_id` from its kind:9007 `event`: the channel, its
    /// owner, its initial members and the event itself commit in one
    /// transaction, so a channel row always has its create event beside it.
    ///
    /// A concurrent copy of the same create waits on the first one's channel
    /// insert, then sees either the committed event (`Exists { resent: true }`)
    /// or, if the first rolled back, an untaken UUID.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "create_channel_with_event", system = "postgresql")]
    pub async fn create_channel_with_event(
        &self,
        scope: Scope,
        channel: NewChannel<'_>,
        event: &nostr::Event,
    ) -> Result<ChannelCreate> {
        let (community_id, channel_id) = scope.channel_key()?;
        create_channel_with_event(self, community_id, channel_id, channel, event).await
    }

    /// Stores the kind:9002 `event` for `channel_id`, applies `edit`, and
    /// stores the relay-signed `system_messages` that announce it, all in one
    /// transaction. If any write fails, nothing is stored, so a client can
    /// resend the same event. A resend of a stored event changes nothing and
    /// returns `inserted: false`.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "apply_channel_metadata_event", system = "postgresql")]
    pub async fn apply_channel_metadata_event(
        &self,
        scope: Scope,
        event: &nostr::Event,
        edit: ChannelMetadataEdit,
        system_messages: &[nostr::Event],
    ) -> Result<ChannelMetadataWrite> {
        let (community_id, channel_id) = scope.channel_key()?;
        apply_channel_metadata_event(
            &self.pool,
            self.push_enqueue.clone(),
            community_id,
            channel_id,
            event,
            edit,
            system_messages,
        )
        .await
    }

    /// Creates a channel with a relay-chosen UUID, an initial label set and
    /// an initial unlisted flag.
    ///
    /// Scope: [`Scope::Home`].
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(name = "create_labeled_channel", system = "postgresql")]
    pub async fn create_labeled_channel(
        &self,
        scope: Scope,
        name: &str,
        channel_type: ChannelType,
        visibility: ChannelVisibility,
        description: Option<&str>,
        created_by: &[u8],
        ttl_seconds: Option<i32>,
        labels: &[String],
        unlisted: bool,
    ) -> Result<ChannelRecord> {
        let community_id = scope.home_key()?;
        create_channel(
            &self.pool,
            community_id,
            name,
            channel_type,
            visibility,
            description,
            created_by,
            ttl_seconds,
            labels,
            unlisted,
        )
        .await
    }

    /// Fetches a channel record by ID.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_channel", system = "postgresql")]
    pub async fn get_channel(&self, scope: Scope) -> Result<ChannelRecord> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_channel(&self.pool, community_id, channel_id).await
    }

    /// Fetch a channel whose result directly gates an event mutation or
    /// post-commit event side effect.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_channel_for_event_write", system = "postgresql")]
    pub async fn get_channel_for_event_write(&self, scope: Scope) -> Result<ChannelRecord> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_channel_with_operation(
            &self.pool,
            community_id,
            channel_id,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
    }

    /// Read a channel's kind:39000 or kind:39001 inputs behind that event's
    /// replacement lock. See [`LockedGroupStateSnapshot`].
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "lock_group_state_snapshot", system = "postgresql")]
    pub async fn lock_group_state_snapshot(
        &self,
        scope: Scope,
        kind: i32,
        relay_pubkey: &[u8],
    ) -> Result<LockedGroupStateSnapshot> {
        let (community_id, channel_id) = scope.channel_key()?;
        lock_group_state_snapshot(&self.pool, community_id, channel_id, kind, relay_pubkey).await
    }

    /// Returns the canvas content for a channel, if any.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "get_canvas", system = "postgresql")]
    pub async fn get_canvas(&self, scope: Scope) -> Result<Option<String>> {
        let (community_id, channel_id) = scope.channel_key()?;
        get_canvas(&self.pool, community_id, channel_id).await
    }

    /// Sets or clears the canvas content for a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "set_canvas", system = "postgresql")]
    pub async fn set_canvas(&self, scope: Scope, canvas: Option<&str>) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        set_canvas(&self.pool, community_id, channel_id, canvas).await
    }

    /// Lists channels, optionally filtered by visibility.
    ///
    /// Scope: [`Scope::Home`]. It reads the community's channel directory,
    /// which is keyed by [`Scope::Home`].
    #[datastore_span(name = "list_channels", system = "postgresql")]
    pub async fn list_channels(
        &self,
        scope: Scope,
        visibility: Option<&str>,
    ) -> Result<Vec<ChannelRecord>> {
        let community_id = scope.home_key()?;
        list_channels(&self.pool, community_id, visibility).await
    }

    /// Lists the channels the relay joins new community members into:
    /// `auto_join` set, open, unarchived and not deleted; oldest first.
    ///
    /// Scope: [`Scope::Home`]. It reads the community's channel directory,
    /// which is keyed by [`Scope::Home`].
    #[datastore_span(name = "list_auto_join_channels", system = "postgresql")]
    pub async fn list_auto_join_channels(&self, scope: Scope) -> Result<Vec<ChannelRecord>> {
        let community_id = scope.home_key()?;
        list_auto_join_channels(&self.pool, community_id).await
    }

    /// Lists the effective `auto_join` channels the scope's user has never
    /// been a member of, active or removed (see
    /// [`list_never_joined_auto_join_channels`]).
    ///
    /// Scope: [`Scope::User`]. A cross-scope read: the auto-join channels come
    /// from the community's directory (the [`Scope::Home`] keys), filtered by
    /// the user's memberships.
    #[datastore_span(name = "list_never_joined_auto_join_channels", system = "postgresql")]
    pub async fn list_never_joined_auto_join_channels(&self, scope: Scope) -> Result<Vec<Uuid>> {
        let (community_id, pubkey) = scope.user_key()?;
        list_never_joined_auto_join_channels(&self.pool, community_id, &pubkey.to_bytes()).await
    }

    /// Lists channels during startup reconciliation.
    ///
    /// Scope: [`Scope::Home`]. It reads the community's channel directory,
    /// which is keyed by [`Scope::Home`].
    #[datastore_span(name = "list_channels_for_bootstrap", system = "postgresql")]
    pub async fn list_channels_for_bootstrap(
        &self,
        scope: Scope,
        visibility: Option<&str>,
    ) -> Result<Vec<ChannelRecord>> {
        let community_id = scope.home_key()?;
        list_channels_with_operation(
            &self.pool,
            community_id,
            visibility,
            crate::observability::WriterOperation::Bootstrap,
        )
        .await
    }

    /// Applies every field set in `updates`, visibility included. `sender`
    /// must be the authenticated pubkey making the change; it decides the
    /// private-to-open rule.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "update_channel", system = "postgresql")]
    pub async fn update_channel(
        &self,
        scope: Scope,
        updates: ChannelUpdate,
        sender: &[u8],
    ) -> Result<ChannelRecord> {
        let (community_id, channel_id) = scope.channel_key()?;
        update_channel(&self.pool, community_id, channel_id, updates, sender).await
    }

    /// Sets the topic for a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "set_topic", system = "postgresql")]
    pub async fn set_topic(&self, scope: Scope, topic: &str, set_by: &[u8]) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        set_topic(&self.pool, community_id, channel_id, topic, set_by).await
    }

    /// Sets the purpose for a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "set_purpose", system = "postgresql")]
    pub async fn set_purpose(&self, scope: Scope, purpose: &str, set_by: &[u8]) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        set_purpose(&self.pool, community_id, channel_id, purpose, set_by).await
    }

    /// Archives a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "archive_channel", system = "postgresql")]
    pub async fn archive_channel(&self, scope: Scope) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        archive_channel(&self.pool, community_id, channel_id).await
    }

    /// Archive only while the caller still owns the lifecycle decision.
    /// Recheck after acquiring channel locks and before commit, so a queued
    /// write cannot act on authority retired while it waited. False means
    /// nothing was written: authority was lost (rolled back), or the channel
    /// was already archived. Admission uses the same row lock and cannot
    /// interleave.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "archive_channel_if", system = "postgresql")]
    pub async fn archive_channel_if<Fut>(
        &self,
        scope: Scope,
        authorized: impl Fn() -> Fut + Send,
    ) -> Result<bool>
    where
        Fut: std::future::Future<Output = Result<bool>> + Send,
    {
        let (community_id, channel_id) = scope.channel_key()?;
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Channel(community_id, channel_id))
            .await?;
        let mut locked =
            lock_channel_for_settings_write(&mut tx, channel_id, &ChannelUpdate::default()).await?;
        if locked.archived {
            return Ok(false);
        }
        if !authorized().await? {
            return Ok(false);
        }
        set_archived_on(&mut locked, true).await?;
        if !authorized().await? {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Unarchives a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "unarchive_channel", system = "postgresql")]
    pub async fn unarchive_channel(&self, scope: Scope) -> Result<()> {
        let (community_id, channel_id) = scope.channel_key()?;
        unarchive_channel(&self.pool, community_id, channel_id).await
    }

    /// Soft-delete a channel.
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "soft_delete_channel", system = "postgresql")]
    pub async fn soft_delete_channel(&self, scope: Scope) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_key()?;
        soft_delete_channel(&self.pool, community_id, channel_id).await
    }

    /// See [`soft_delete_channel_capturing_members`].
    ///
    /// Scope: [`Scope::Channel`].
    #[datastore_span(name = "soft_delete_channel_capturing_members", system = "postgresql")]
    pub async fn soft_delete_channel_capturing_members(
        &self,
        scope: Scope,
    ) -> Result<Option<DeletedChannel>> {
        let (community_id, channel_id) = scope.channel_key()?;
        soft_delete_channel_capturing_members(&self.pool, community_id, channel_id).await
    }

    /// Archive ephemeral channels whose TTL deadline has passed.
    ///
    /// Scope: [`Scope::Fleet`]: a sweep across communities.
    #[datastore_span(name = "reap_expired_ephemeral_channels", system = "postgresql")]
    pub async fn reap_expired_ephemeral_channels(
        &self,
        scope: Scope,
    ) -> Result<Vec<ReapedEphemeralChannel>> {
        scope.fleet_key()?;
        reap_expired_ephemeral_channels(&self.pool).await
    }
}

/// The per-channel TTL advisory lock key. Event commits take it SHARED
/// (`event_follow_up::refresh_channel_ttls`); TTL transitions in
/// [`update_channel`] and [`apply_channel_metadata_event`] take it EXCLUSIVE. Both sides build it here, so the keys
/// cannot drift.
pub(crate) fn channel_ttl_lock_key(community: CommunityId, channel: Uuid) -> String {
    format!("buzz_channel_ttl:{}:{channel}", community.as_uuid())
}

#[cfg(test)]
mod group_list_tag_tests {
    use super::*;

    #[test]
    fn group_lists_preserve_identity_role_positions_and_roster_order() {
        let identity = ChannelIdentity {
            channel_type: "forum".into(),
            labels: vec!["news".into(), "team".into()],
            created_by: vec![0xab; 32],
        };
        let roles = [
            "member", "owner", "guest", "admin", "bot", "unknown", "writer",
        ];
        let members: Vec<_> = roles
            .iter()
            .enumerate()
            .map(|(index, role)| MemberRecord {
                channel_id: Uuid::nil(),
                pubkey: vec![index as u8; 32],
                role: (*role).into(),
                joined_at: Utc::now(),
                invited_by: None,
                removed_at: None,
            })
            .collect();
        let tag = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| (*part).to_string())
                .collect::<Vec<_>>()
        };
        let prefix = vec![
            tag(&["d", "group"]),
            tag(&["t", "forum"]),
            tag(&["t", "news"]),
            tag(&["t", "team"]),
            tag(&["P", &"ab".repeat(32)]),
        ];
        let raw = |tags: Vec<nostr::Tag>| {
            tags.into_iter()
                .map(|tag| tag.as_slice().to_vec())
                .collect::<Vec<_>>()
        };
        let mut admins = prefix.clone();
        admins.extend([
            tag(&["p", &"01".repeat(32), "owner"]),
            tag(&["p", &"03".repeat(32), "admin"]),
        ]);
        assert_eq!(
            raw(group_admins_tags("group", &identity, &members).unwrap()),
            admins
        );
        let mut roster = prefix.clone();
        roster.extend([
            tag(&["p", &"00".repeat(32), "", "member"]),
            tag(&["p", &"01".repeat(32), "", "owner"]),
            tag(&["p", &"02".repeat(32), "", "guest"]),
            tag(&["p", &"03".repeat(32), "", "admin"]),
            tag(&["p", &"04".repeat(32), "", "bot"]),
            tag(&["p", &"05".repeat(32), "", "unknown"]),
            tag(&["p", &"06".repeat(32), "", "writer"]),
        ]);
        assert_eq!(
            raw(group_members_tags("group", Some(&identity), &members).unwrap()),
            roster
        );
        assert_eq!(
            raw(group_admins_tags("group", &identity, &[]).unwrap()),
            prefix
        );
        assert_eq!(
            raw(group_members_tags("group", Some(&identity), &[]).unwrap()),
            prefix
        );
        let without_identity = std::iter::once(tag(&["d", "group"]))
            .chain(roster.into_iter().skip(prefix.len()))
            .collect::<Vec<_>>();
        assert_eq!(
            raw(group_members_tags("group", None, &members).unwrap()),
            without_identity
        );
        assert_eq!(
            raw(group_members_tags("group", None, &[]).unwrap()),
            vec![tag(&["d", "group"])]
        );
    }
}

#[cfg(test)]
mod group_metadata_tag_tests {
    use super::*;

    fn channel(visibility: &str, join_role: &str) -> ChannelRecord {
        let now = Utc::now();
        ChannelRecord {
            id: Uuid::nil(),
            name: "news".into(),
            channel_type: "stream".into(),
            visibility: visibility.into(),
            description: None,
            canvas: None,
            created_by: vec![1; 32],
            created_at: now,
            updated_at: now,
            archived_at: None,
            deleted_at: None,
            nip29_group_id: None,
            topic_required: false,
            max_members: None,
            topic: None,
            topic_set_by: None,
            topic_set_at: None,
            purpose: None,
            purpose_set_by: None,
            purpose_set_at: None,
            ttl_seconds: None,
            ttl_deadline: None,
            labels: Vec::new(),
            join_role: join_role.into(),
            unlisted: false,
            admin_adds: false,
            mentionable: false,
            handle: None,
            auto_join: false,
            membership_authority: None,
            community_id: Uuid::nil(),
        }
    }

    /// Every channel publishes its community, once, as NIP-GG's `community`
    /// tag, whether or not it has an authority; only a channel with one
    /// publishes `membership_authority`.
    /// Mutation: drop the community tag, or publish it only for a channel with
    /// an authority → RED.
    #[test]
    fn every_channel_publishes_its_community_and_an_authority_channel_its_authority() {
        let mut sealed = channel("private", "member");
        sealed.membership_authority = Some(vec![0xab; 32]);
        sealed.community_id = Uuid::from_u128(7);
        let named = |tags: &[Vec<String>], name: &str| {
            tags.iter()
                .filter(|tag| tag.first().map(String::as_str) == Some(name))
                .cloned()
                .collect::<Vec<_>>()
        };
        let community = vec![vec![
            "community".to_string(),
            Uuid::from_u128(7).to_string(),
        ]];
        let tags = group_metadata_tags(&sealed, &[], true);
        assert_eq!(
            named(&tags, "membership_authority"),
            vec![vec!["membership_authority".to_string(), "ab".repeat(32)]]
        );
        assert_eq!(named(&tags, "community"), community);

        let mut ordinary = channel("private", "member");
        ordinary.community_id = Uuid::from_u128(7);
        let tags = group_metadata_tags(&ordinary, &[], true);
        assert!(named(&tags, "membership_authority").is_empty());
        assert_eq!(named(&tags, "community"), community);
    }

    fn flags(channel: &ChannelRecord) -> Vec<&'static str> {
        let tags = group_metadata_tags(channel, &[], true);
        ["private", "public", "restricted", "closed"]
            .into_iter()
            .filter(|flag| tags.iter().any(|t| t == &vec![flag.to_string()]))
            .collect()
    }

    /// The NIP-29 access flags follow visibility and join_role. Open channels
    /// never publish `closed`: kind:9021 self-join works there.
    #[test]
    fn access_flags_follow_settings() {
        let cases: &[(&str, &str, &[&str])] = &[
            ("open", "member", &["public"]),
            ("open", "guest", &["public", "restricted"]),
            ("private", "member", &["private", "restricted", "closed"]),
            ("private", "guest", &["private", "restricted", "closed"]),
            // An unknown join_role value fails closed to `guest`.
            ("open", "bogus", &["public", "restricted"]),
        ];
        for (visibility, join_role, expected) in cases {
            assert_eq!(
                flags(&channel(visibility, join_role)),
                *expected,
                "{visibility}/{join_role}"
            );
        }
    }

    #[test]
    fn publishes_the_explicit_join_role_value() {
        let tags = group_metadata_tags(&channel("open", "guest"), &[], true);
        assert!(tags.contains(&vec!["join_role".to_string(), "guest".to_string()]));
        let tags = group_metadata_tags(&channel("open", "member"), &[], true);
        assert!(tags.contains(&vec!["join_role".to_string(), "member".to_string()]));
        // An unknown stored value is published as the value the relay enforces.
        let tags = group_metadata_tags(&channel("open", "bogus"), &[], true);
        assert!(tags.contains(&vec!["join_role".to_string(), "guest".to_string()]));
    }

    /// The bare `auto_join` tag is effective-state: published only while the
    /// column is set and the channel is open and unarchived.
    #[test]
    fn publishes_auto_join_only_while_effective() {
        let has_tag = |channel: &ChannelRecord| {
            group_metadata_tags(channel, &[], true).contains(&vec!["auto_join".to_string()])
        };
        let mut flagged = channel("open", "member");
        assert!(!has_tag(&flagged), "unset");
        flagged.auto_join = true;
        assert!(has_tag(&flagged), "open, unarchived");
        let mut archived = channel("open", "member");
        archived.auto_join = true;
        archived.archived_at = Some(Utc::now());
        assert!(!has_tag(&archived), "archived");
        let mut private = channel("private", "member");
        private.auto_join = true;
        assert!(!has_tag(&private), "private");
    }

    /// The type `t` tag comes first among `t` tags, then the creator `P`,
    /// as on 39001 and 39002; kind:39000 also carries the creation time.
    #[test]
    fn publishes_the_type_creator_and_creation_time() {
        let channel = channel("open", "member");
        let tags = group_metadata_tags(&channel, &[], true);
        let at = |name: &str| tags.iter().position(|t| t[0] == name).expect(name);
        assert_eq!(tags[at("t")], vec!["t", "stream"]);
        assert_eq!(at("P"), at("t") + 1);
        assert_eq!(tags[at("P")], vec!["P".to_string(), "01".repeat(32)]);
        assert_eq!(
            tags[at("created_at")],
            vec![
                "created_at".to_string(),
                channel.created_at.timestamp().to_string()
            ]
        );
    }

    /// Labels follow the type `t` tag and come before the creator `P`, the
    /// same order as `buzz_core::channel::group_state_identity_tags`.
    #[test]
    fn publishes_labels_between_the_type_and_the_creator() {
        let mut channel = channel("open", "member");
        channel.labels = vec!["workspace".into(), "agent-attention".into()];
        let tags = group_metadata_tags(&channel, &[], true);
        let identity: Vec<&Vec<String>> =
            tags.iter().filter(|t| t[0] == "t" || t[0] == "P").collect();
        let expected = buzz_core::channel::group_state_identity_tags(
            &channel.channel_type,
            &channel.labels,
            &channel.created_by,
        )
        .expect("identity tags")
        .into_iter()
        .map(|tag| tag.to_vec())
        .collect::<Vec<_>>();
        assert_eq!(identity, expected.iter().collect::<Vec<_>>());
    }

    /// `unlisted` is a bare flag, published as stored for either visibility,
    /// and absent for a listed channel. It never adds NIP-29 `hidden`: an
    /// unlisted channel's metadata stays readable by id.
    #[test]
    fn publishes_the_unlisted_flag_as_stored() {
        let unlisted = vec!["unlisted".to_string()];
        let hidden = vec!["hidden".to_string()];
        for visibility in ["open", "private"] {
            let mut channel = channel(visibility, "member");
            assert!(!group_metadata_tags(&channel, &[], true).contains(&unlisted));
            channel.unlisted = true;
            let tags = group_metadata_tags(&channel, &[], true);
            assert!(tags.contains(&unlisted), "{visibility}");
            assert!(!tags.contains(&hidden), "{visibility}");
        }
    }

    /// `admin_adds` is a bare flag that also adds NIP-29 `closed` and
    /// `restricted` to an open channel, since nobody joins or writes there on
    /// their own, and withholds `auto_join`.
    #[test]
    fn publishes_admin_adds_as_closed_and_not_auto_join() {
        let flag = |name: &str| vec![name.to_string()];
        let mut open = channel("open", "member");
        open.auto_join = true;
        let tags = group_metadata_tags(&open, &[], true);
        assert!(!tags.contains(&flag("admin_adds")));
        assert!(!tags.contains(&flag("closed")));
        assert!(!tags.contains(&flag("restricted")));
        open.admin_adds = true;
        let tags = group_metadata_tags(&open, &[], true);
        assert!(tags.contains(&flag("admin_adds")));
        assert!(tags.contains(&flag("closed")));
        assert!(tags.contains(&flag("restricted")));
        assert!(!tags.contains(&flag("auto_join")));
        let mut private = channel("private", "member");
        private.admin_adds = true;
        let tags = group_metadata_tags(&private, &[], true);
        assert!(tags.contains(&flag("admin_adds")));
        assert_eq!(tags.iter().filter(|t| t[0] == "closed").count(), 1);
        assert_eq!(tags.iter().filter(|t| t[0] == "restricted").count(), 1);
    }

    /// The tags a writer that re-signs live tags withholds are exactly the
    /// ones the builder leaves out while the policy is off, for every channel
    /// type: masking what the builder published with the policy on gives what
    /// the builder publishes with it off. A group loses its flag and its
    /// discovery tag; a stream's or forum's own `mentionable` label stays.
    #[test]
    fn withholding_follows_what_the_builder_publishes() {
        let label = vec!["t".to_string(), "mentionable".to_string()];
        let flag = vec!["mentionable".to_string()];
        for channel_type in [ChannelType::Group, ChannelType::Stream, ChannelType::Forum] {
            for labels in [
                vec![],
                vec!["mentionable".to_string(), "design".to_string()],
            ] {
                let mut row = channel("open", "member");
                row.channel_type = channel_type.as_str().to_owned();
                row.mentionable = channel_type == ChannelType::Group;
                row.handle = row.mentionable.then(|| "design".to_owned());
                row.labels = labels.clone();
                let mut masked = group_metadata_tags(&row, &[], true)
                    .iter()
                    .map(|tag| tag.as_slice().to_vec())
                    .collect::<Vec<_>>();
                if channel_type == ChannelType::Group {
                    assert!(masked.contains(&flag) && masked.contains(&label));
                }
                withhold_unpublished_mentionable(&mut masked, false);
                let built = group_metadata_tags(&row, &[], false)
                    .iter()
                    .map(|tag| tag.as_slice().to_vec())
                    .collect::<Vec<_>>();
                assert_eq!(masked, built, "{channel_type:?} with labels {labels:?}");
                assert!(!masked.contains(&flag));
                assert_eq!(
                    masked.contains(&label),
                    channel_type != ChannelType::Group && !labels.is_empty(),
                    "{channel_type:?} with labels {labels:?}"
                );
                // With the policy on nothing is removed.
                let mut kept = group_metadata_tags(&row, &[], true)
                    .iter()
                    .map(|tag| tag.as_slice().to_vec())
                    .collect::<Vec<_>>();
                let live = kept.clone();
                withhold_unpublished_mentionable(&mut kept, true);
                assert_eq!(kept, live);
            }
        }
    }

    /// A group publishes `mentionable` as a bare flag and its handle as
    /// stored; other channel types publish neither, even with stray values.
    #[test]
    fn publishes_a_groups_mention_settings() {
        let handle = vec!["handle".to_string(), "design".to_string()];
        let mentionable = vec!["mentionable".to_string()];
        let mut group = channel("open", "member");
        group.channel_type = ChannelType::Group.as_str().to_owned();
        let tags = group_metadata_tags(&group, &[], true);
        assert!(!tags.iter().any(|t| t[0] == "handle"));
        assert!(!tags.contains(&mentionable));
        group.handle = Some("design".into());
        let tags = group_metadata_tags(&group, &[], true);
        assert!(tags.contains(&handle));
        assert!(!tags.contains(&mentionable));
        group.mentionable = true;
        let tags = group_metadata_tags(&group, &[], true);
        assert!(tags.contains(&handle));
        assert!(tags.contains(&mentionable));
        // NIP-CL identity order: type, labels, `P`, and only then the
        // discovery tag, so it is never read as a label.
        let mut labelled = group.clone();
        labelled.labels = vec!["design".into()];
        let creator = "01".repeat(32);
        let labelled_tags = group_metadata_tags(&labelled, &[], true);
        let order: Vec<Vec<&str>> = labelled_tags
            .iter()
            .filter(|t| t[0] == "t" || t[0] == "P")
            .map(|t| t.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            order,
            [
                vec!["t", "group"],
                vec!["t", "design"],
                vec!["P", creator.as_str()],
                vec!["t", "mentionable"],
            ]
        );
        // An archived group is not published as mentionable.
        let mut archived = group.clone();
        archived.archived_at = Some(chrono::Utc::now());
        let tags = group_metadata_tags(&archived, &[], true);
        assert!(!tags.contains(&mentionable));
        assert!(!tags.contains(&vec!["t".to_string(), "mentionable".to_string()]));
        // A legacy `mentionable` label is not published, so the discovery
        // tag appears only with the flag; once mentionable, it appears once.
        let mut legacy = group.clone();
        legacy.labels = vec!["mentionable".into(), "design".into()];
        legacy.mentionable = false;
        let tags = group_metadata_tags(&legacy, &[], true);
        assert!(!tags.contains(&vec!["t".to_string(), "mentionable".to_string()]));
        assert!(tags.contains(&vec!["t".to_string(), "design".to_string()]));
        legacy.mentionable = true;
        let count = group_metadata_tags(&legacy, &[], true)
            .iter()
            .filter(|t| t[..] == ["t", "mentionable"])
            .count();
        assert_eq!(count, 1);
        // A stream keeps publishing its legacy label.
        let mut legacy_stream = legacy.clone();
        legacy_stream.channel_type = ChannelType::Stream.as_str().to_owned();
        legacy_stream.mentionable = false;
        assert!(group_metadata_tags(&legacy_stream, &[], true)
            .contains(&vec!["t".to_string(), "mentionable".to_string()]));
        assert!(tags.contains(&handle));
        // A writer that may not advertise it masks the record.
        let tags = group_metadata_tags(&group, &[], false);
        assert!(!tags.contains(&mentionable));
        let mut stream = group.clone();
        stream.channel_type = ChannelType::Stream.as_str().to_owned();
        let tags = group_metadata_tags(&stream, &[], true);
        assert!(!tags
            .iter()
            .any(|t| t[0] == "handle" || t[0] == "mentionable" || t[1..] == ["mentionable"]));
    }

    /// Private system channels are hidden, like DMs; open ones are not.
    #[test]
    fn hides_private_system_channels() {
        let hidden = |visibility: &str| {
            let mut channel = channel(visibility, "member");
            channel.channel_type = "system".into();
            group_metadata_tags(&channel, &[], true).contains(&vec!["hidden".to_string()])
        };
        assert!(hidden("private"));
        assert!(!hidden("open"));
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::user::ensure_user;
    use nostr::Keys;

    async fn setup_pool() -> PgPool {
        PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB")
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

        get_channel(pool, CommunityId::from_uuid(community_id), id).await
    }

    async fn insert_channel_with_id(
        pool: &PgPool,
        community_id: Uuid,
        id: Uuid,
        name: &str,
        created_by: &[u8],
    ) {
        sqlx::query(
            r#"
            INSERT INTO channels
                (id, community_id, name, channel_type, visibility, created_by)
            VALUES
                ($1, $2, $3, 'stream', 'open', $4)
            "#,
        )
        .bind(id)
        .bind(community_id)
        .bind(name)
        .bind(created_by)
        .execute(pool)
        .await
        .expect("insert channel with fixed id");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn get_channel_is_scoped_when_channel_uuid_collides_across_communities() {
        let pool = setup_pool().await;
        let community_a = make_test_community(&pool).await;
        let community_b = make_test_community(&pool).await;
        let channel_id = Uuid::new_v4();
        let creator = random_pubkey();

        insert_channel_with_id(
            &pool,
            community_a,
            channel_id,
            "community-a-channel",
            &creator,
        )
        .await;
        insert_channel_with_id(
            &pool,
            community_b,
            channel_id,
            "community-b-channel",
            &creator,
        )
        .await;

        let a = get_channel(&pool, CommunityId::from_uuid(community_a), channel_id)
            .await
            .expect("community A channel should resolve");
        let b = get_channel(&pool, CommunityId::from_uuid(community_b), channel_id)
            .await
            .expect("community B channel should resolve");

        assert_eq!(a.name, "community-a-channel");
        assert_eq!(b.name, "community-b-channel");

        let listed_a = list_channels(&pool, CommunityId::from_uuid(community_a), None)
            .await
            .expect("list community A channels");
        assert!(listed_a
            .iter()
            .any(|row| row.id == channel_id && row.name == "community-a-channel"));
        assert!(!listed_a
            .iter()
            .any(|row| row.id == channel_id && row.name == "community-b-channel"));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn join_role_defaults_to_member_and_updates_round_trip() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_pk = random_pubkey();
        ensure_user(&pool, community, &owner_pk)
            .await
            .expect("ensure owner");
        let channel = create_test_channel(
            &pool,
            community_id,
            "test-join-role-round-trip",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner_pk,
            None,
        )
        .await
        .expect("create channel");
        assert_eq!(channel.join_role, "member");

        let updated = update_channel(
            &pool,
            community,
            channel.id,
            ChannelUpdate {
                join_role: Some("guest".into()),
                ..Default::default()
            },
            &owner_pk,
        )
        .await
        .expect("set join_role");
        assert_eq!(updated.join_role, "guest");
        assert_eq!(
            get_channel(&pool, community, channel.id)
                .await
                .expect("reload")
                .join_role,
            "guest"
        );

        // The column CHECK rejects values the relay does not know.
        assert!(update_channel(
            &pool,
            community,
            channel.id,
            ChannelUpdate {
                join_role: Some("admin".into()),
                ..Default::default()
            },
            &owner_pk,
        )
        .await
        .is_err());
    }

    /// `update_channel` writes only the fields it is given, in one static
    /// statement: each field alone leaves the others as they were, the TTL
    /// sets and clears together with its deadline, empty text and an empty
    /// label set are values, and a channel with the same id in another
    /// community is not touched.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn update_channel_writes_only_the_given_fields() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let other_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        ensure_user(&pool, community, &owner)
            .await
            .expect("ensure owner");
        let channel = create_test_channel(
            &pool,
            community_id,
            "update-fields",
            ChannelType::Stream,
            ChannelVisibility::Open,
            Some("first description"),
            &owner,
            None,
        )
        .await
        .expect("create channel");
        insert_channel_with_id(&pool, other_id, channel.id, "same-id-elsewhere", &owner).await;
        let update = |updates: ChannelUpdate| {
            let pool = pool.clone();
            let owner = owner.clone();
            let id = channel.id;
            async move {
                update_channel(&pool, community, id, updates, &owner)
                    .await
                    .expect("update channel")
            }
        };

        let renamed = update(ChannelUpdate {
            name: Some("update-fields-renamed".into()),
            ..Default::default()
        })
        .await;
        assert_eq!(renamed.name, "update-fields-renamed");
        assert_eq!(renamed.description.as_deref(), Some("first description"));
        assert_eq!(renamed.visibility, "open");
        assert_eq!(renamed.join_role, "member");
        assert!(!renamed.unlisted && !renamed.auto_join && !renamed.admin_adds);
        assert!(renamed.labels.is_empty() && renamed.ttl_seconds.is_none());
        assert!(renamed.updated_at >= channel.updated_at);

        // Every other field alone, then the TTL pair.
        let described = update(ChannelUpdate {
            description: Some(String::new()),
            ..Default::default()
        })
        .await;
        assert_eq!(described.description.as_deref(), Some(""));
        assert_eq!(described.name, "update-fields-renamed");
        let guest = update(ChannelUpdate {
            join_role: Some("guest".into()),
            ..Default::default()
        })
        .await;
        assert_eq!(guest.join_role, "guest");
        assert!(!guest.unlisted && !guest.auto_join && !guest.admin_adds);
        // The three flags one at a time: each leaves the other two alone, and
        // `Some(false)` clears a flag that is set.
        let unlisted = update(ChannelUpdate {
            unlisted: Some(true),
            ..Default::default()
        })
        .await;
        assert!(unlisted.unlisted && !unlisted.auto_join && !unlisted.admin_adds);
        let auto_join = update(ChannelUpdate {
            auto_join: Some(true),
            ..Default::default()
        })
        .await;
        assert!(auto_join.unlisted && auto_join.auto_join && !auto_join.admin_adds);
        let admin_adds = update(ChannelUpdate {
            admin_adds: Some(true),
            ..Default::default()
        })
        .await;
        assert!(admin_adds.unlisted && admin_adds.auto_join && admin_adds.admin_adds);
        let unlisted_off = update(ChannelUpdate {
            unlisted: Some(false),
            ..Default::default()
        })
        .await;
        assert!(!unlisted_off.unlisted && unlisted_off.auto_join && unlisted_off.admin_adds);
        let auto_join_off = update(ChannelUpdate {
            auto_join: Some(false),
            ..Default::default()
        })
        .await;
        assert!(!auto_join_off.unlisted && !auto_join_off.auto_join && auto_join_off.admin_adds);
        let admin_adds_off = update(ChannelUpdate {
            admin_adds: Some(false),
            ..Default::default()
        })
        .await;
        assert!(
            !admin_adds_off.unlisted && !admin_adds_off.auto_join && !admin_adds_off.admin_adds
        );
        assert_eq!(
            admin_adds_off.join_role, "guest",
            "flags leave the role alone"
        );
        let labelled = update(ChannelUpdate {
            labels: Some(vec!["alpha".into(), "beta".into()]),
            ..Default::default()
        })
        .await;
        assert_eq!(labelled.labels, ["alpha", "beta"]);
        assert_eq!(labelled.join_role, "guest");
        assert_eq!(labelled.description.as_deref(), Some(""));
        let timed = update(ChannelUpdate {
            ttl_seconds: Some(Some(3600)),
            ..Default::default()
        })
        .await;
        assert_eq!(timed.ttl_seconds, Some(3600));
        let deadline = timed.ttl_deadline.expect("a TTL sets its deadline");
        let from_now = (deadline - Utc::now()).num_seconds();
        assert!(
            (3500..=3600).contains(&from_now),
            "deadline {from_now}s away"
        );
        assert_eq!(timed.labels, ["alpha", "beta"]);
        let hidden = update(ChannelUpdate {
            visibility: Some("private".into()),
            labels: Some(Vec::new()),
            ..Default::default()
        })
        .await;
        assert_eq!(hidden.visibility, "private");
        assert!(hidden.labels.is_empty());
        assert_eq!(hidden.ttl_seconds, Some(3600), "the TTL is kept");
        let permanent = update(ChannelUpdate {
            ttl_seconds: Some(None),
            ..Default::default()
        })
        .await;
        assert!(permanent.ttl_seconds.is_none() && permanent.ttl_deadline.is_none());
        assert_eq!(permanent.visibility, "private");

        let elsewhere = get_channel(&pool, CommunityId::from_uuid(other_id), channel.id)
            .await
            .expect("same id in the other community");
        assert_eq!(elsewhere.name, "same-id-elsewhere");
        assert_eq!(elsewhere.visibility, "open");
        assert_eq!(elsewhere.description, None);
        assert!(elsewhere.labels.is_empty());
    }

    /// `update_channel` applies the kind:9002 private-to-open rule to its
    /// `sender`: opening fails while anyone else is, or was, a member, and the
    /// channel stays private. A channel holding only the sender opens.
    ///
    /// Mutation: drop the check from `update_channel_on` → the shared
    /// channel opens (RED).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn update_channel_refuses_opening_a_private_channel_with_other_members() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let (owner, other) = (random_pubkey(), random_pubkey());
        let open = || ChannelUpdate {
            visibility: Some("open".into()),
            ..Default::default()
        };
        let add = |channel: Uuid, pubkey: Vec<u8>, removed: bool| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, removed_at) \
                     VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END)",
                )
                .bind(community_id)
                .bind(channel)
                .bind(pubkey)
                .bind(removed)
                .execute(&pool)
                .await
                .expect("insert member");
            }
        };

        for removed in [false, true] {
            let shared = create_test_channel(
                &pool,
                community_id,
                "shared",
                ChannelType::Stream,
                ChannelVisibility::Private,
                None,
                &owner,
                None,
            )
            .await
            .expect("create shared channel");
            add(shared.id, other.clone(), removed).await;
            for sender in [&owner, &other] {
                let err = update_channel(&pool, community, shared.id, open(), sender)
                    .await
                    .expect_err("opening a shared private channel must fail");
                assert!(
                    matches!(&err, DbError::AccessDenied(m) if m == PRIVATE_TO_OPEN_REFUSAL),
                    "removed={removed}: {err:?}"
                );
            }
            assert_eq!(
                get_channel(&pool, community, shared.id)
                    .await
                    .expect("reload shared")
                    .visibility,
                "private",
                "removed={removed}"
            );
        }

        let solo = create_test_channel(
            &pool,
            community_id,
            "solo",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &owner,
            None,
        )
        .await
        .expect("create solo channel");
        let opened = update_channel(&pool, community, solo.id, open(), &owner)
            .await
            .expect("the only member may open the channel");
        assert_eq!(opened.visibility, "open");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn conditional_archive_rechecks_authority_before_committing() {
        let pool = setup_pool().await;
        let community_uuid = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_uuid);
        let owner = random_pubkey();
        ensure_user(&pool, community, &owner).await.unwrap();
        let channel = create_test_channel(
            &pool,
            community_uuid,
            "conditional-archive",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &owner,
            None,
        )
        .await
        .unwrap();
        let db = Db::from_pool(pool.clone());
        // An old owner's archive queues behind a channel writer; ownership
        // retires before the lock becomes available.
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT id FROM channels WHERE community_id = $1 AND id = $2 FOR NO KEY UPDATE",
        )
        .bind(community.as_uuid())
        .bind(channel.id)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
        let authorized = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let authorization = authorized.clone();
        let queued_db = Db::from_pool(pool.clone());
        let queued = tokio::spawn(async move {
            queued_db
                .archive_channel_if(Scope::Channel(community, channel.id), || async {
                    Ok(authorization.load(std::sync::atomic::Ordering::SeqCst))
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND pid <> pg_backend_pid()",
                ).fetch_one(&pool).await.unwrap();
                if waiting > 0 { break; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        authorized.store(false, std::sync::atomic::Ordering::SeqCst);
        blocker.rollback().await.unwrap();
        assert!(!queued.await.unwrap().unwrap());
        assert!(db
            .get_channel(Scope::Channel(community, channel.id))
            .await
            .unwrap()
            .archived_at
            .is_none());
        let checks = std::sync::atomic::AtomicUsize::new(0);
        // Authority is lost after the update, before commit: it must roll back.
        assert!(!db
            .archive_channel_if(Scope::Channel(community, channel.id), || async {
                Ok(checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0)
            })
            .await
            .unwrap());
        assert!(db
            .get_channel(Scope::Channel(community, channel.id))
            .await
            .unwrap()
            .archived_at
            .is_none());
        assert!(db
            .archive_channel_if(Scope::Channel(community, channel.id), || async { Ok(true) })
            .await
            .unwrap());
        assert!(db
            .get_channel(Scope::Channel(community, channel.id))
            .await
            .unwrap()
            .archived_at
            .is_some());
        // Already archived (the creator ended the Huddle first) is terminal:
        // nothing to write, not an error.
        assert!(!db
            .archive_channel_if(Scope::Channel(community, channel.id), || async { Ok(true) })
            .await
            .unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn test_unarchive_expired_ephemeral_channel_renews_ttl_deadline() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner_pk = random_pubkey();
        ensure_user(&pool, community, &owner_pk)
            .await
            .expect("ensure owner");

        let channel = create_test_channel(
            &pool,
            community_id,
            "test-unarchive-renews-ttl",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner_pk,
            Some(60),
        )
        .await
        .expect("create ephemeral channel");

        sqlx::query(
            "UPDATE channels SET archived_at = NOW(), ttl_deadline = NOW() - interval '1 second' WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id)
        .bind(channel.id)
        .execute(&pool)
        .await
        .expect("expire and archive channel");

        unarchive_channel(&pool, community, channel.id)
            .await
            .expect("unarchive expired ephemeral channel");

        let channel = get_channel(&pool, community, channel.id)
            .await
            .expect("reload channel");
        assert!(
            channel.archived_at.is_none(),
            "channel should be unarchived"
        );
        assert!(
            channel.ttl_deadline.expect("ttl deadline") > Utc::now(),
            "unarchive should renew ttl_deadline into the future"
        );

        let reaped = reap_expired_ephemeral_channels(&pool)
            .await
            .expect("run reaper");
        assert!(
            !reaped
                .iter()
                .any(|row| row.community_id == community && row.channel_id == channel.id),
            "reaper should not immediately rearchive renewed channel"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reap_expired_ephemeral_channels_returns_row_community_and_host() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let expected_host: String =
            sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("load community host");
        let owner_pk = random_pubkey();
        ensure_user(&pool, community, &owner_pk)
            .await
            .expect("ensure owner");
        let channel = create_test_channel(
            &pool,
            community_id,
            "test-reaper-host-provenance",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner_pk,
            Some(60),
        )
        .await
        .expect("create ephemeral channel");

        sqlx::query(
            "UPDATE channels SET ttl_deadline = NOW() - interval '1 second' WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id)
        .bind(channel.id)
        .execute(&pool)
        .await
        .expect("expire channel");

        let reaped = reap_expired_ephemeral_channels(&pool)
            .await
            .expect("run reaper");
        assert!(
            reaped.iter().any(|row| {
                row.community_id == community
                    && row.host == expected_host
                    && row.channel_id == channel.id
            }),
            "reaper should carry the archived row's community id and host"
        );
    }

    fn create_event(creator: &Keys, channel_id: Uuid) -> nostr::Event {
        nostr::EventBuilder::new(nostr::Kind::Custom(9007), "")
            .tags([
                nostr::Tag::parse(["h", &channel_id.to_string()]).expect("h tag"),
                nostr::Tag::parse(["name", "start"]).expect("name tag"),
            ])
            .sign_with_keys(creator)
            .expect("sign 9007")
    }

    fn new_channel<'a>(created_by: &'a [u8], members: &'a [Vec<u8>]) -> NewChannel<'a> {
        NewChannel {
            name: "start",
            channel_type: ChannelType::Stream,
            visibility: ChannelVisibility::Private,
            description: None,
            created_by,
            ttl_seconds: None,
            labels: &[],
            unlisted: false,
            admin_adds: false,
            handle: Default::default(),
            mentionable: false,
            membership_authority: None,
            members,
        }
    }

    /// Holds a create open on its own transaction (channel row and event both
    /// written, not committed) while the same create runs again beside it.
    async fn resend_beside_open_create(commit_first: bool) -> ChannelCreate {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let members = vec![random_pubkey()];
        let channel_id = Uuid::new_v4();
        let event = create_event(&creator, channel_id);

        let mut first = crate::begin_community_write_transaction(
            &pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin first create");
        assert!(insert_channel_rows(
            &mut first,
            channel_id,
            new_channel(&creator_bytes, &members),
            CommunityPolicy::default(),
        )
        .await
        .expect("first create's rows"));
        crate::event::insert_event_with_thread_metadata_tx(
            &mut first,
            &event,
            Some(channel_id),
            None,
        )
        .await
        .expect("first create's event");

        let resend = tokio::spawn({
            let (pool, event, creator_bytes, members) = (
                pool.clone(),
                event.clone(),
                creator_bytes.clone(),
                members.clone(),
            );
            async move {
                create_channel_with_event(
                    &Db::from_pool(pool),
                    community,
                    channel_id,
                    new_channel(&creator_bytes, &members),
                    &event,
                )
                .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !resend.is_finished(),
            "the resend waits for the open create instead of answering early"
        );

        if commit_first {
            first.commit().await.expect("commit first create");
        } else {
            drop(first);
        }
        let outcome = resend.await.expect("resend task").expect("resend outcome");
        let roster = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT pubkey FROM channel_members WHERE community_id = $1 AND channel_id = $2 \
             AND removed_at IS NULL ORDER BY pubkey",
        )
        .bind(community.as_uuid())
        .bind(channel_id)
        .fetch_all(&pool)
        .await
        .expect("roster");
        let mut expected = vec![creator_bytes, members[0].clone()];
        expected.sort();
        assert_eq!(
            roster, expected,
            "the channel has its owner and member once"
        );
        outcome
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_resend_beside_an_open_create_confirms_it_once_committed() {
        let outcome = resend_beside_open_create(true).await;
        assert!(
            matches!(outcome, ChannelCreate::Exists { resent: true }),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_resend_beside_a_failed_create_creates_the_channel() {
        let outcome = resend_beside_open_create(false).await;
        assert!(matches!(outcome, ChannelCreate::Created(..)), "{outcome:?}");
    }

    /// Holds an open create of the listed channel `race` on its own
    /// transaction while a second create claims the same name beside it.
    async fn second_listed_create_beside_open_create(commit_first: bool) -> Result<ChannelCreate> {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let listed = |name: &'static str| NewChannel {
            name,
            visibility: ChannelVisibility::Open,
            ..new_channel(&creator_bytes, &[])
        };

        let mut first = crate::begin_community_write_transaction(
            &pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin first create");
        assert!(insert_channel_rows(
            &mut first,
            Uuid::new_v4(),
            listed("race"),
            CommunityPolicy::default()
        )
        .await
        .expect("first create's rows"));

        let second_id = Uuid::new_v4();
        let second = tokio::spawn({
            let (creator, creator_bytes) = (creator.clone(), creator_bytes.clone());
            async move {
                let pool = crate::test_support::named_pool("listed-name-race").await;
                create_channel_with_event(
                    &Db::from_pool(pool),
                    community,
                    second_id,
                    NewChannel {
                        name: "RACE",
                        visibility: ChannelVisibility::Open,
                        ..new_channel(&creator_bytes, &[])
                    },
                    &create_event(&creator, second_id),
                )
                .await
            }
        });
        crate::test_support::wait_for_lock_wait(&pool, "listed-name-race").await;
        assert!(
            !second.is_finished(),
            "the second create waits for the open create's name"
        );

        if commit_first {
            first.commit().await.expect("commit first create");
        } else {
            drop(first);
        }
        second.await.expect("second create task")
    }

    /// A group created with its default handle beside an open create that
    /// names that handle waits for it, then takes the next free one instead
    /// of failing: explicit handles and defaults share one lock.
    /// Mutation: drop `lock_group_handles` from the explicit-handle path →
    /// the default create fails with `GroupHandleTaken`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_default_handle_beside_an_open_explicit_one_takes_the_next_free_handle() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let group = |name: &'static str, handle: Option<&'static str>| NewChannel {
            name,
            channel_type: ChannelType::Group,
            visibility: ChannelVisibility::Open,
            admin_adds: true,
            handle,
            ..new_channel(&creator_bytes, &[])
        };

        let mut first = crate::begin_community_write_transaction(
            &pool,
            community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin explicit create");
        assert!(insert_channel_rows(
            &mut first,
            Uuid::new_v4(),
            group("Ops", Some("design")),
            CommunityPolicy::default()
        )
        .await
        .expect("explicit create's rows"));

        let second_id = Uuid::new_v4();
        let second = tokio::spawn({
            let (creator, creator_bytes) = (creator.clone(), creator_bytes.clone());
            async move {
                let pool = crate::test_support::named_pool("group-handle-race").await;
                let db = Db::from_pool(pool);
                create_channel_with_event(
                    &db,
                    community,
                    second_id,
                    NewChannel {
                        name: "Design",
                        channel_type: ChannelType::Group,
                        visibility: ChannelVisibility::Open,
                        admin_adds: true,
                        ..new_channel(&creator_bytes, &[])
                    },
                    &create_event(&creator, second_id),
                )
                .await
                .map(|_| ())?;
                Ok::<_, DbError>(
                    select_channel(&mut *db.pool().acquire().await?, community, second_id)
                        .await?
                        .handle,
                )
            }
        });
        crate::test_support::wait_for_lock_wait(&pool, "group-handle-race").await;
        assert!(
            !second.is_finished(),
            "the default waits for the explicit handle"
        );
        first.commit().await.expect("commit explicit create");
        let handle = second
            .await
            .expect("default create task")
            .expect("default create");
        assert_eq!(handle.as_deref(), Some("design-2"));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_listed_create_beside_an_open_create_of_its_name_is_refused_once_committed() {
        let outcome = second_listed_create_beside_open_create(true).await;
        assert!(
            matches!(&outcome, Err(DbError::ChannelNameTaken(name)) if name == "RACE"),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_listed_create_beside_a_failed_create_of_its_name_succeeds() {
        let outcome = second_listed_create_beside_open_create(false).await;
        assert!(
            matches!(outcome, Ok(ChannelCreate::Created(..))),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_create_whose_event_fails_leaves_no_channel() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let channel_id = Uuid::new_v4();
        // An ephemeral kind is refused by the event insert, after the rows.
        let unstorable = nostr::EventBuilder::new(nostr::Kind::Custom(20_000), "")
            .sign_with_keys(&creator)
            .expect("sign");
        let members = [random_pubkey()];
        create_channel_with_event(
            &Db::from_pool(pool.clone()),
            community,
            channel_id,
            new_channel(&creator_bytes, &members),
            &unstorable,
        )
        .await
        .expect_err("the event insert fails");
        assert!(
            get_channel(&pool, community, channel_id).await.is_err(),
            "the channel rolls back with its event"
        );
        let retry = create_channel_with_event(
            &Db::from_pool(pool.clone()),
            community,
            channel_id,
            new_channel(&creator_bytes, &members),
            &create_event(&creator, channel_id),
        )
        .await
        .expect("retry");
        assert!(matches!(retry, ChannelCreate::Created(..)), "{retry:?}");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_agents_stream_or_forum_makes_its_owner_a_co_owner() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let agent = Keys::generate();
        let agent_bytes = agent.public_key().to_bytes().to_vec();
        let owner = random_pubkey();
        for pk in [&agent_bytes, &owner] {
            ensure_user(&pool, community, pk).await.expect("user");
        }
        crate::user::set_agent_owner(&pool, community, &agent_bytes, &owner)
            .await
            .expect("record owner");
        for (channel_type, co_owner) in [
            (ChannelType::Stream, true),
            (ChannelType::Forum, true),
            (ChannelType::Dm, false),
            (ChannelType::Group, false),
        ] {
            let channel_id = Uuid::new_v4();
            let name = format!("agent-{}", channel_id.simple());
            let created = create_channel_with_event(
                &Db::from_pool(pool.clone()),
                community,
                channel_id,
                NewChannel {
                    name: &name,
                    channel_type,
                    ..new_channel(&agent_bytes, &[])
                },
                &create_event(&agent, channel_id),
            )
            .await
            .expect("create");
            let ChannelCreate::Created(_, added) = created else {
                panic!("{created:?}");
            };
            assert_eq!(
                added.as_ref(),
                co_owner.then_some(&owner),
                "{channel_type:?}"
            );
            let members = crate::channel_members::get_members(&pool, community, channel_id)
                .await
                .expect("members");
            let role = |pk: &[u8]| {
                members
                    .iter()
                    .find(|m| m.pubkey == pk)
                    .map(|m| m.role.as_str())
            };
            assert_eq!(role(&agent_bytes), Some("owner"), "{channel_type:?}");
            assert_eq!(
                role(&owner),
                co_owner.then_some("owner"),
                "{channel_type:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_owner_whose_policy_refuses_placement_refuses_the_agents_create() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let agent = Keys::generate();
        let agent_bytes = agent.public_key().to_bytes().to_vec();
        let owner = random_pubkey();
        for pk in [&agent_bytes, &owner] {
            ensure_user(&pool, community, pk).await.expect("user");
        }
        crate::user::set_agent_owner(&pool, community, &agent_bytes, &owner)
            .await
            .expect("record owner");
        crate::user::set_channel_add_policy(&pool, community, &owner, "nobody")
            .await
            .expect("owner refuses every add");
        for members in [vec![owner.clone()], vec![]] {
            let channel_id = Uuid::new_v4();
            let err = create_channel_with_event(
                &Db::from_pool(pool.clone()),
                community,
                channel_id,
                new_channel(&agent_bytes, &members),
                &create_event(&agent, channel_id),
            )
            .await
            .expect_err("the owner can't be placed");
            assert!(matches!(err, DbError::AccessDenied(_)), "{err:?}");
            assert!(get_channel(&pool, community, channel_id).await.is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn another_create_for_a_taken_channel_writes_nothing() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = Keys::generate();
        let creator_bytes = creator.public_key().to_bytes().to_vec();
        let channel_id = Uuid::new_v4();
        let first = create_channel_with_event(
            &Db::from_pool(pool.clone()),
            community,
            channel_id,
            new_channel(&creator_bytes, &[]),
            &create_event(&creator, channel_id),
        )
        .await
        .expect("first create");
        assert!(matches!(first, ChannelCreate::Created(..)), "{first:?}");

        let other = Keys::generate();
        let other_bytes = other.public_key().to_bytes().to_vec();
        let intruder = random_pubkey();
        let second = create_channel_with_event(
            &Db::from_pool(pool.clone()),
            community,
            channel_id,
            new_channel(&other_bytes, std::slice::from_ref(&intruder)),
            &create_event(&other, channel_id),
        )
        .await
        .expect("second create");
        assert!(
            matches!(second, ChannelCreate::Exists { resent: false }),
            "{second:?}"
        );
        let members = crate::channel_members::get_members(&pool, community, channel_id)
            .await
            .expect("members");
        assert_eq!(members.len(), 1, "only the first creator is a member");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn soft_delete_captures_members_at_its_serialization_point() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let early = random_pubkey();
        let late = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "delete-captures-members",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");
        let channel_id = channel.id;

        // Queue a join, then the delete, behind a held membership lock: the
        // join is serialized before the delete, so the delete must see it.
        let snapshot =
            crate::channel_members::lock_member_snapshot(&pool, community, channel_id, &[9u8; 32])
                .await
                .expect("hold membership lock");
        let join_pool = crate::test_support::named_pool("join-before-delete").await;
        let early_key = early.clone();
        let join = tokio::spawn(async move {
            crate::channel_members::add_member(
                &join_pool,
                community,
                channel_id,
                &early_key,
                MemberRole::Member,
                None,
            )
            .await
        });
        crate::test_support::wait_for_lock_wait(&pool, "join-before-delete").await;
        let delete_pool = crate::test_support::named_pool("delete-after-join").await;
        let delete = tokio::spawn(async move {
            soft_delete_channel_capturing_members(&delete_pool, community, channel_id).await
        });
        crate::test_support::wait_for_lock_wait(&pool, "delete-after-join").await;
        snapshot.release().await.expect("release membership lock");

        join.await.expect("join task").expect("join before delete");
        let deleted = delete
            .await
            .expect("delete task")
            .expect("delete")
            .expect("channel was live");
        assert_eq!(deleted.channel_type, "stream");
        assert_eq!(deleted.members, vec![owner, early]);

        // A join after the delete is refused, so nobody is left un-notified.
        assert!(crate::channel_members::add_member(
            &pool,
            community,
            channel_id,
            &late,
            MemberRole::Member,
            None,
        )
        .await
        .is_err());
        assert!(
            soft_delete_channel_capturing_members(&pool, community, channel_id)
                .await
                .expect("second delete")
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn soft_delete_waits_for_membership_lock() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let owner = random_pubkey();
        let channel = create_test_channel(
            &pool,
            community_id,
            "delete-vs-roster",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create channel");

        // A roster publication holds the membership lock. A delete ends
        // admission, so it must wait, like any membership write.
        let snapshot =
            crate::channel_members::lock_member_snapshot(&pool, community, channel.id, &[9u8; 32])
                .await
                .expect("capture locked roster");
        let delete_pool = crate::test_support::named_pool("delete-vs-roster").await;
        let channel_id = channel.id;
        let delete =
            tokio::spawn(
                async move { soft_delete_channel(&delete_pool, community, channel_id).await },
            );
        crate::test_support::wait_for_lock_wait(&pool, "delete-vs-roster").await;
        assert!(
            !delete.is_finished(),
            "delete must wait for the roster fence"
        );
        snapshot.release().await.expect("release roster fence");
        assert!(delete.await.expect("delete task").expect("delete"));

        assert!(
            !soft_delete_channel(&pool, community, channel.id)
                .await
                .expect("second delete"),
            "a second delete finds no live channel"
        );
    }

    /// A group-state snapshot reads behind its coordinate's replacement lock.
    /// One taken while another is held waits for it, then sees a channel
    /// change committed while it waited and the held snapshot's stored
    /// `created_at`. Mutation: read the channel or the live timestamp before
    /// taking the lock → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn group_state_snapshot_reads_behind_the_replacement_lock() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let channel = create_test_channel(
            &pool,
            community_id,
            "group-state-snapshot",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &random_pubkey(),
            None,
        )
        .await
        .expect("create channel");
        let relay = Keys::generate();
        let relay_pubkey = relay.public_key().to_bytes();

        let held = lock_group_state_snapshot(&pool, community, channel.id, 39000, &relay_pubkey)
            .await
            .expect("hold snapshot");
        assert_eq!(held.latest_created_at, None);
        let waiter_pool = crate::test_support::named_pool("group-state-snapshot").await;
        let channel_id = channel.id;
        let waiter = tokio::spawn(async move {
            lock_group_state_snapshot(&waiter_pool, community, channel_id, 39000, &relay_pubkey)
                .await
        });
        crate::test_support::wait_for_lock_wait(&pool, "group-state-snapshot").await;
        sqlx::query("UPDATE channels SET topic = 'changed while waiting' WHERE id = $1")
            .bind(channel.id)
            .execute(&pool)
            .await
            .expect("change the channel");

        let held_at = 1_800_000_000;
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(39000), "")
            .tags(
                group_metadata_tags(&held.channel, &held.members, true)
                    .into_iter()
                    .map(|tag| nostr::Tag::parse(tag).expect("tag")),
            )
            .custom_created_at(nostr::Timestamp::from(held_at))
            .sign_with_keys(&relay)
            .expect("sign 39000");
        assert!(held.replace(&event).await.expect("store held snapshot").1);

        let next = waiter.await.expect("waiter task").expect("next snapshot");
        assert_eq!(next.channel.topic.as_deref(), Some("changed while waiting"));
        assert_eq!(next.latest_created_at, Some(held_at));
    }

    /// A snapshot reads only the members its kind's tags use, and the tags
    /// built from it are the ones the full roster would give: none of the
    /// roster for a stream's kind:39000, owners and admins in roster order
    /// for kind:39001, the whole roster for a DM's kind:39000. Any other
    /// kind is refused. Mutation: read the roster for a stream's kind:39000,
    /// or drop the role filter for kind:39001 → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn group_state_snapshot_reads_the_members_its_kind_publishes() {
        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let relay_pubkey = Keys::generate().public_key().to_bytes();
        let roster = async |channel_id: Uuid| {
            let mut conn = pool.acquire().await.expect("acquire");
            crate::channel_members::select_active_members(&mut conn, community, channel_id)
                .await
                .expect("roster")
        };
        let who = |members: &[MemberRecord]| {
            members
                .iter()
                .map(|m| (m.pubkey.clone(), m.role.clone()))
                .collect::<Vec<_>>()
        };
        // `create_test_channel` seats the creator as owner; the rest join
        // directly, past the join-role policy `add_member` applies.
        let seat = async |channel_id: Uuid, role: &str| {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, $4::member_role)",
            )
            .bind(community_id)
            .bind(channel_id)
            .bind(random_pubkey())
            .bind(role)
            .execute(&pool)
            .await
            .expect("seat member");
        };

        let owner = random_pubkey();
        let stream = create_test_channel(
            &pool,
            community_id,
            "group-state-members",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .expect("create stream");
        for role in ["member", "admin", "guest"] {
            seat(stream.id, role).await;
        }
        let all = roster(stream.id).await;
        assert_eq!(all.len(), 4);

        let metadata = lock_group_state_snapshot(&pool, community, stream.id, 39000, &relay_pubkey)
            .await
            .expect("stream 39000 snapshot");
        assert!(metadata.members.is_empty(), "{:?}", who(&metadata.members));
        assert_eq!(
            group_metadata_tags(&metadata.channel, &metadata.members, true),
            group_metadata_tags(&metadata.channel, &all, true)
        );
        drop(metadata);

        let admins = lock_group_state_snapshot(&pool, community, stream.id, 39001, &relay_pubkey)
            .await
            .expect("stream 39001 snapshot");
        let expected: Vec<_> = all
            .iter()
            .filter(|m| m.role == "owner" || m.role == "admin")
            .cloned()
            .collect();
        assert_eq!(expected.len(), 2);
        assert_eq!(who(&admins.members), who(&expected));
        drop(admins);

        let dm = create_test_channel(
            &pool,
            community_id,
            "group-state-members-dm",
            ChannelType::Dm,
            ChannelVisibility::Private,
            None,
            &owner,
            None,
        )
        .await
        .expect("create dm");
        seat(dm.id, "member").await;
        let dm_all = roster(dm.id).await;
        assert_eq!(dm_all.len(), 2);
        let dm_metadata = lock_group_state_snapshot(&pool, community, dm.id, 39000, &relay_pubkey)
            .await
            .expect("dm 39000 snapshot");
        assert_eq!(who(&dm_metadata.members), who(&dm_all));
        let tags = group_metadata_tags(&dm_metadata.channel, &dm_metadata.members, true);
        assert_eq!(
            tags,
            group_metadata_tags(&dm_metadata.channel, &dm_all, true)
        );
        assert_eq!(tags.iter().filter(|t| t[0] == "p").count(), 2);
        drop(dm_metadata);

        let refused = lock_group_state_snapshot(&pool, community, dm.id, 39002, &relay_pubkey)
            .await
            .err()
            .expect("kind:39002 is not a group-state snapshot");
        assert!(matches!(refused, DbError::InvalidData(_)), "{refused:?}");
    }

    /// A group-state write takes its replacement lock once: the snapshot
    /// takes it and the replacement runs under it, so the lock metrics see
    /// one acquisition per write, as they do for
    /// `Db::replace_addressable_event`, each labelled with the written kind.
    /// Mutation: take the lock again in `replace_addressable_event_under_lock`,
    /// or drop the kind from `take_replacement_lock` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn group_state_replacement_takes_its_lock_once() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let pool = setup_pool().await;
        let community_id = make_test_community(&pool).await;
        let community = CommunityId::from_uuid(community_id);
        let channel = create_test_channel(
            &pool,
            community_id,
            "group-state-lock-once",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &random_pubkey(),
            None,
        )
        .await
        .expect("create channel");
        let relay = Keys::generate();
        let relay_pubkey = relay.public_key().to_bytes();
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        // A debugging snapshot drains what it reads, so each call returns the
        // acquisitions since the previous one.
        let replacement_acquisitions_since_last = |kind: &str| {
            snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, _, _, _)| {
                    key.key().name() == "buzz_db_advisory_lock_acquisitions_total"
                        && key.key().labels().any(|label| {
                            label.key() == "lock_type"
                                && label.value()
                                    == crate::observability::LockType::Replacement.as_str()
                        })
                        && key
                            .key()
                            .labels()
                            .any(|label| label.key() == "kind" && label.value() == kind)
                })
                .map(|(_, _, _, value)| match value {
                    DebugValue::Counter(count) => count,
                    other => panic!("acquisitions are a counter, got {other:?}"),
                })
                .sum::<u64>()
        };

        let snapshot =
            lock_group_state_snapshot(&pool, community, channel.id, 39000, &relay_pubkey)
                .await
                .expect("snapshot");
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(39000), "")
            .tags(
                group_metadata_tags(&snapshot.channel, &snapshot.members, true)
                    .into_iter()
                    .map(|tag| nostr::Tag::parse(tag).expect("tag")),
            )
            .sign_with_keys(&relay)
            .expect("sign 39000");
        assert!(snapshot.replace(&event).await.expect("store").1);
        assert_eq!(
            replacement_acquisitions_since_last("39000"),
            1,
            "one lock per group-state write"
        );

        let profile = nostr::EventBuilder::new(nostr::Kind::Custom(0), "{}")
            .sign_with_keys(&relay)
            .expect("sign kind:0");
        assert!(
            Db::from_pool(pool.clone())
                .replace_addressable_event(crate::Scope::Home(community), &profile)
                .await
                .expect("store kind:0")
                .1
        );
        assert_eq!(
            replacement_acquisitions_since_last("0"),
            1,
            "one lock per addressable replace"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channel_create_rejects_the_home_channel_id() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let creator = random_pubkey();

        let result = create_channel_with_id(
            &pool,
            community,
            crate::HOME_CHANNEL_ID,
            "home",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            &creator,
            None,
            &[],
        )
        .await;

        assert!(
            matches!(result, Err(DbError::InvalidData(_))),
            "the home channel id is reserved: {result:?}"
        );
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM channels WHERE community_id = $1 AND id = $2")
                .bind(community.as_uuid())
                .bind(crate::HOME_CHANNEL_ID)
                .fetch_one(&pool)
                .await
                .expect("count channels");
        assert_eq!(rows, 0);
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::channel_members::MemberRole;

    /// A store call that gets a scope of the wrong kind fails before any
    /// statement runs, so a pool that never connects is enough.
    #[tokio::test]
    async fn channel_and_membership_calls_reject_a_scope_of_the_wrong_kind() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://scope:scope@127.0.0.1:1/scope") // sadscan:disable np.postgres.1 -- unreachable test fixture
            .expect("lazy pool");
        pool.close().await;
        let db = Db::from_pool(pool);
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        let invalid = |result: Result<_>| {
            assert!(matches!(result, Err(DbError::InvalidData(_))));
        };

        for wrong in [
            Scope::Home(community),
            Scope::User(community, pubkey),
            Scope::Channels(community, vec![channel]),
            Scope::Fleet,
        ] {
            invalid(db.get_channel(wrong.clone()).await.map(drop));
            invalid(
                db.add_member(wrong.clone(), &[1; 32], MemberRole::Member, None)
                    .await
                    .map(drop),
            );
            invalid(db.get_members(wrong).await.map(drop));
        }
        // A channel scope is wrong for a call that lists the community.
        let in_channel = Scope::Channel(community, channel);
        invalid(db.list_channels(in_channel.clone(), None).await.map(drop));
        invalid(
            db.get_accessible_channel_ids(in_channel.clone())
                .await
                .map(drop),
        );
        invalid(db.get_members_bulk(in_channel.clone()).await.map(drop));
        invalid(
            db.reap_expired_ephemeral_channels(in_channel)
                .await
                .map(drop),
        );
    }
}
