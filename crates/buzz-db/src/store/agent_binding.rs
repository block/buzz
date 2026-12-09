//! Group ownership of agent keys (NIP-OA): binding rows and the relay-signed
//! kind:39011 record of each one.
//!
//! A binding and a personal owner exclude each other. Both are written under
//! the community's admission lock, and each writer refuses when the other
//! already holds the key.

use buzz_core::kind::{KIND_AGENT_OWNERSHIP, KIND_NIP29_GROUP_METADATA};
use buzz_core::{CommunityId, StoredEvent};
use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Kind, Tag, Timestamp};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};
use crate::{CommunityTx, DbError, Result};

/// Lifecycle state of a group binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingState {
    /// The owning group is live and the agent may act for it.
    Active,
    /// The owning group is archived or deleted.
    Suspended,
    /// Terminal: the key can never be bound or personally owned again.
    Retired,
}

impl BindingState {
    /// Wire and column value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Retired => "retired",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "active" => Ok(Self::Active),
            "suspended" => Ok(Self::Suspended),
            "retired" => Ok(Self::Retired),
            other => Err(DbError::InvalidData(format!(
                "unknown agent binding state {other:?}"
            ))),
        }
    }
}

/// How a group's archive, restore or delete moves its bindings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BindingMove {
    /// Archived or deleted: active bindings become suspended.
    Suspend,
    /// Restored: suspended bindings become active.
    Restore,
}

impl BindingMove {
    /// The move for archiving (`true`) or restoring (`false`) a group.
    pub(crate) fn archive(archived: bool) -> Self {
        if archived {
            Self::Suspend
        } else {
            Self::Restore
        }
    }

    fn states(self) -> (BindingState, BindingState) {
        match self {
            Self::Suspend => (BindingState::Active, BindingState::Suspended),
            Self::Restore => (BindingState::Suspended, BindingState::Active),
        }
    }
}

/// One agent key's group binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentGroupBinding {
    /// The bound agent key.
    pub agent_pubkey: Vec<u8>,
    /// The owning group.
    pub group_channel_id: Uuid,
    /// Current lifecycle state.
    pub state: BindingState,
    /// Stable id, assigned once per agent key.
    pub binding_id: Uuid,
    /// Incremented on every state change.
    pub rev: i32,
    /// The group member who requested the binding (audit only).
    pub creator_pubkey: Vec<u8>,
    /// Id of the kind:24246 request that created the binding.
    pub request_event_id: Vec<u8>,
    /// Opaque caller reference from the request's `ref` tag.
    pub reference: Option<String>,
}

/// A verified kind:24246 bind request.
#[derive(Clone, Copy, Debug)]
pub struct BindRequest<'a> {
    /// The agent key, proven by the caller's NIP-98 signature.
    pub agent_pubkey: &'a [u8],
    /// The group named in the request's `a` tag.
    pub group_channel_id: Uuid,
    /// The request's signer.
    pub creator_pubkey: &'a [u8],
    /// The request's event id.
    pub request_event_id: &'a [u8],
    /// The request's optional `ref` tag.
    pub reference: Option<&'a str>,
}

/// Why the relay refused a bind request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindRefusal {
    /// The creator is not a current owner, admin or member of the group.
    NotGroupMember,
    /// The group is missing, deleted, archived or not a group.
    GroupUnavailable,
    /// The key already has an owner, a membership, a restriction or an archive.
    AgentKeyNotFresh,
    /// The key is bound to another group.
    BindingConflict,
    /// The key's binding is retired.
    BindingRetired,
}

impl BindRefusal {
    /// Stable error code for the HTTP response.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotGroupMember => "not_group_member",
            Self::GroupUnavailable => "group_unavailable",
            Self::AgentKeyNotFresh => "agent_key_not_fresh",
            Self::BindingConflict => "binding_conflict",
            Self::BindingRetired => "binding_retired",
        }
    }
}

/// Result of a bind request.
#[derive(Clone, Debug)]
pub enum BindOutcome {
    /// The key is bound to the requested group.
    Bound {
        /// The binding row.
        binding: AgentGroupBinding,
        /// The live kind:39011 record of it.
        receipt: Box<StoredEvent>,
        /// False when an earlier request already made this binding.
        created: bool,
    },
    /// The request was refused and nothing was written.
    Refused(BindRefusal),
}

/// A binding whose state a group lifecycle change moved, with its new record.
#[derive(Clone, Debug)]
pub struct BindingChange {
    /// The binding after the change.
    pub binding: AgentGroupBinding,
    /// The kind:39011 record written for it.
    pub receipt: StoredEvent,
}

/// Bind `request.agent_pubkey` to `request.group_channel_id`.
///
/// The group and creator are checked first without locks, so a request from
/// outside the group never waits for the community's admission lock or holds
/// it, then checked again under the locks.
///
/// Lock order: admission, then the group's membership lock (shared), then the
/// group row `FOR SHARE`, then the agent key lock, then the binding row. The
/// admission lock orders it against every personal-owner writer, the
/// membership lock against role changes, the row lock against archive and
/// delete, and the key lock against roster writes in any group.
pub async fn bind_agent_to_group(
    pool: &PgPool,
    community: CommunityId,
    request: BindRequest<'_>,
    relay_keys: &nostr::Keys,
) -> Result<BindOutcome> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    if let Some(refusal) = check_group_and_creator(&mut tx, &request, "").await? {
        return Ok(BindOutcome::Refused(refusal));
    }
    crate::relay_invite::lock_admission(tx.conn(), community).await?;
    crate::channel_members::acquire_channel_membership_lock_shared(
        tx.conn(),
        community,
        request.group_channel_id,
    )
    .await?;
    if let Some(refusal) = check_group_and_creator(&mut tx, &request, "FOR SHARE").await? {
        return Ok(BindOutcome::Refused(refusal));
    }
    lock_agent_keys(tx.conn(), community, &[request.agent_pubkey]).await?;
    if let Some(existing) = lock_binding(&mut tx, request.agent_pubkey).await? {
        return existing_binding_outcome(tx, existing, &request, relay_keys).await;
    }
    if !agent_key_is_fresh(&mut tx, request.agent_pubkey).await? {
        return Ok(BindOutcome::Refused(BindRefusal::AgentKeyNotFresh));
    }
    let binding = insert_binding(&mut tx, &request).await?;
    let receipt = write_receipt(&mut tx, &binding, relay_keys).await?;
    tx.commit().await?;
    Ok(BindOutcome::Bound {
        binding,
        receipt: Box::new(receipt),
        created: true,
    })
}

/// Why the group or creator rules out `request`, if they do. `group_lock`
/// is the row lock clause on the group read: empty before the bind's locks,
/// `FOR SHARE` under them.
async fn check_group_and_creator(
    tx: &mut CommunityTx,
    request: &BindRequest<'_>,
    group_lock: &str,
) -> Result<Option<BindRefusal>> {
    let community = tx.community();
    // scope-lint: manual: WHERE community_id = $1; group_lock is empty or FOR SHARE
    let live_group: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT channel_type = 'group' AND archived_at IS NULL FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL {group_lock}"
    )))
    .bind(community.as_uuid())
    .bind(request.group_channel_id)
    .fetch_optional(tx.conn())
    .await?;
    if live_group != Some(true) {
        return Ok(Some(BindRefusal::GroupUnavailable));
    }
    let creator_qualifies: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_members \
         WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3 \
           AND removed_at IS NULL AND role IN ('owner', 'admin', 'member'))",
    )
    .bind(community.as_uuid())
    .bind(request.group_channel_id)
    .bind(request.creator_pubkey)
    .fetch_one(tx.conn())
    .await?;
    Ok((!creator_qualifies).then_some(BindRefusal::NotGroupMember))
}

async fn existing_binding_outcome(
    mut tx: CommunityTx,
    existing: AgentGroupBinding,
    request: &BindRequest<'_>,
    relay_keys: &nostr::Keys,
) -> Result<BindOutcome> {
    let refusal = match existing.state {
        BindingState::Retired => Some(BindRefusal::BindingRetired),
        _ if existing.group_channel_id != request.group_channel_id => {
            Some(BindRefusal::BindingConflict)
        }
        BindingState::Suspended => Some(BindRefusal::GroupUnavailable),
        BindingState::Active => None,
    };
    if let Some(refusal) = refusal {
        return Ok(BindOutcome::Refused(refusal));
    }
    let receipt = match live_receipt(&mut tx, relay_keys, &existing.agent_pubkey).await? {
        Some(receipt) => receipt,
        None => write_receipt(&mut tx, &existing, relay_keys).await?,
    };
    tx.commit().await?;
    Ok(BindOutcome::Bound {
        binding: existing,
        receipt: Box::new(receipt),
        created: false,
    })
}

/// Whether nothing in the community has claimed the key yet: no personal
/// owner, relay or channel membership, active restriction, or archive.
async fn agent_key_is_fresh(tx: &mut CommunityTx, agent_pubkey: &[u8]) -> Result<bool> {
    let community = tx.community();
    let agent_hex = hex::encode(agent_pubkey);
    let claimed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users \
             WHERE community_id = $1 AND pubkey = $2 AND agent_owner_pubkey IS NOT NULL) \
         OR EXISTS (SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = $3) \
         OR EXISTS (SELECT 1 FROM channel_members WHERE community_id = $1 AND pubkey = $2) \
         OR EXISTS (SELECT 1 FROM archived_identities WHERE community_id = $1 AND pubkey = $3)",
    )
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .bind(&agent_hex)
    .fetch_one(tx.conn())
    .await?;
    if claimed {
        return Ok(false);
    }
    Ok(!crate::relay_invite::principal_restricted(tx.conn(), community, &agent_hex).await?)
}

const BINDING_COLUMNS: &str = "agent_pubkey, group_channel_id, state, binding_id, rev, \
     creator_pubkey, request_event_id, ref";

fn row_to_binding(row: &sqlx::postgres::PgRow) -> Result<AgentGroupBinding> {
    Ok(AgentGroupBinding {
        agent_pubkey: row.try_get("agent_pubkey")?,
        group_channel_id: row.try_get("group_channel_id")?,
        state: BindingState::parse(row.try_get("state")?)?,
        binding_id: row.try_get("binding_id")?,
        rev: row.try_get("rev")?,
        creator_pubkey: row.try_get("creator_pubkey")?,
        request_event_id: row.try_get("request_event_id")?,
        reference: row.try_get("ref")?,
    })
}

async fn lock_binding(
    tx: &mut CommunityTx,
    agent_pubkey: &[u8],
) -> Result<Option<AgentGroupBinding>> {
    let community = tx.community();
    // scope-lint: manual: WHERE community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {BINDING_COLUMNS} FROM agent_group_bindings \
         WHERE community_id = $1 AND agent_pubkey = $2 FOR UPDATE"
    )))
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .fetch_optional(tx.conn())
    .await?;
    row.as_ref().map(row_to_binding).transpose()
}

async fn insert_binding(
    tx: &mut CommunityTx,
    request: &BindRequest<'_>,
) -> Result<AgentGroupBinding> {
    let community = tx.community();
    sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(community.as_uuid())
        .bind(request.agent_pubkey)
        .execute(tx.conn())
        .await?;
    // scope-lint: manual: inserts community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO agent_group_bindings \
         (community_id, agent_pubkey, group_channel_id, state, creator_pubkey, request_event_id, ref) \
         VALUES ($1, $2, $3, 'active', $4, $5, $6) RETURNING {BINDING_COLUMNS}"
    )))
    .bind(community.as_uuid())
    .bind(request.agent_pubkey)
    .bind(request.group_channel_id)
    .bind(request.creator_pubkey)
    .bind(request.request_event_id)
    .bind(request.reference)
    .fetch_one(tx.conn())
    .await?;
    row_to_binding(&row)
}

/// Refusal for a group-bound key in a group roster: a group's members are
/// people.
pub const GROUP_PEOPLE_ONLY: &str = "a group's members must be people, not agents";

/// Lock each key's binding slot, in key order, in one statement. A bind and a
/// group roster write for the same key take it after their channel locks, so
/// they serialize even when they name different groups.
pub(crate) async fn lock_agent_keys(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    keys: &[&[u8]],
) -> Result<()> {
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    if keys.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
         hashtextextended('agent-binding:' || $1::text || ':' || encode(key, 'hex'), 0)) \
         FROM unnest($2::bytea[]) WITH ORDINALITY AS k(key, ord) ORDER BY ord",
    )
    .bind(community.as_uuid())
    .bind(&keys)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The subset of `keys` with a group binding in any state, read under their
/// [`lock_agent_keys`] locks so a concurrent bind of any of them, to any
/// group, commits first or waits.
pub(crate) async fn locked_bound_keys(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    keys: &[&[u8]],
) -> Result<std::collections::HashSet<Vec<u8>>> {
    lock_agent_keys(conn, community, keys).await?;
    let bound: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT agent_pubkey FROM agent_group_bindings \
         WHERE community_id = $1 AND agent_pubkey = ANY($2)",
    )
    .bind(community.as_uuid())
    .bind(keys)
    .fetch_all(&mut *conn)
    .await?;
    Ok(bound.into_iter().collect())
}

pub(crate) const GROUP_AGENT_INVITE: &str =
    "group-owned agents must be invited by a member of their owning group";

/// A bound target's invitation needs a live binding and a live human role
/// in its owning group. Hold the same per-key locks as binding creation.
pub(crate) async fn locked_channel_invites(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    keys: &[&[u8]],
    inviter: Option<&[u8]>,
) -> Result<std::collections::HashMap<Vec<u8>, bool>> {
    lock_agent_keys(conn, community, keys).await?;
    let rows: Vec<(Vec<u8>, bool)> = sqlx::query_as(
        "SELECT b.agent_pubkey, b.state = 'active' AND EXISTS ( \
           SELECT 1 FROM channel_members m \
           WHERE m.community_id = b.community_id AND m.channel_id = b.group_channel_id \
             AND m.pubkey = $3 AND m.removed_at IS NULL \
             AND m.role IN ('owner', 'admin', 'member') FOR SHARE \
         ) FROM agent_group_bindings b \
         WHERE b.community_id = $1 AND b.agent_pubkey = ANY($2) FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(keys)
    .bind(inviter)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Whether the key has a group binding in any state. Personal-owner writers
/// call it under the admission lock.
pub(crate) async fn is_bound(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    agent_pubkey: &[u8],
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_group_bindings \
         WHERE community_id = $1 AND agent_pubkey = $2)",
    )
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .fetch_one(&mut *conn)
    .await?)
}

/// Apply `change` to every binding of `group_channel_id`, and write each
/// changed one's new kind:39011 in the caller's transaction. A channel that is
/// not a group has no bindings, so nothing changes.
///
/// Channel archive, restore and delete call it after locking the channel row,
/// so the change commits or rolls back with the channel's.
pub(crate) async fn change_group_bindings(
    tx: &mut CommunityTx,
    group_channel_id: Uuid,
    change: BindingMove,
    relay_keys: &nostr::Keys,
) -> Result<Vec<BindingChange>> {
    let community = tx.community();
    let (from, to) = change.states();
    // scope-lint: manual: WHERE community_id = $1; BINDING_COLUMNS is a column list
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE agent_group_bindings SET state = $4, rev = rev + 1, updated_at = now() \
         WHERE community_id = $1 AND group_channel_id = $2 AND state = $3 \
         RETURNING {BINDING_COLUMNS}"
    )))
    .bind(community.as_uuid())
    .bind(group_channel_id)
    .bind(from.as_str())
    .bind(to.as_str())
    .fetch_all(tx.conn())
    .await?;
    let mut changes = Vec::with_capacity(rows.len());
    for row in &rows {
        let binding = row_to_binding(row)?;
        let receipt = write_receipt(tx, &binding, relay_keys).await?;
        changes.push(BindingChange { binding, receipt });
    }
    Ok(changes)
}

/// The `a` coordinate of a group's relay-signed kind:39000 metadata.
pub fn group_address(relay_pubkey: &nostr::PublicKey, group_channel_id: Uuid) -> String {
    format!(
        "{KIND_NIP29_GROUP_METADATA}:{}:{group_channel_id}",
        relay_pubkey.to_hex()
    )
}

async fn live_receipt(
    tx: &mut CommunityTx,
    relay_keys: &nostr::Keys,
    agent_pubkey: &[u8],
) -> Result<Option<StoredEvent>> {
    let community = tx.community();
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4 \
           AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community.as_uuid())
    .bind(KIND_AGENT_OWNERSHIP as i32)
    .bind(relay_keys.public_key().to_bytes().as_slice())
    .bind(hex::encode(agent_pubkey))
    .fetch_optional(tx.conn())
    .await?;
    match row {
        Some(row) => crate::event::row_to_stored_event(row),
        None => Ok(None),
    }
}

/// Sign and store the binding's kind:39011, replacing the live one.
/// `created_at` is at least one second past every earlier record for the key,
/// so each state change replaces the last even within one second.
async fn write_receipt(
    tx: &mut CommunityTx,
    binding: &AgentGroupBinding,
    relay_keys: &nostr::Keys,
) -> Result<StoredEvent> {
    let community = tx.community();
    let agent_hex = hex::encode(&binding.agent_pubkey);
    let newest: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT max(created_at) FROM events \
         WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4",
    )
    .bind(community.as_uuid())
    .bind(KIND_AGENT_OWNERSHIP as i32)
    .bind(relay_keys.public_key().to_bytes().as_slice())
    .bind(&agent_hex)
    .fetch_one(tx.conn())
    .await?;
    let now = Timestamp::now().as_secs();
    let created_at = newest
        .map(|newest| (newest.timestamp() as u64 + 1).max(now))
        .unwrap_or(now);
    let event = EventBuilder::new(Kind::Custom(KIND_AGENT_OWNERSHIP as u16), "")
        .tags(receipt_tags(binding, &agent_hex, relay_keys)?)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(relay_keys)
        .map_err(|e| DbError::InvalidData(format!("failed to sign kind:39011: {e}")))?;
    let written = crate::replaceable::replace_parameterized_event_in_transaction_impl(
        tx,
        &event,
        &agent_hex,
        None,
        ParameterizedReplacePrecondition::Unconditional,
    )
    .await?;
    if written.status != ParameterizedReplaceStatus::Inserted {
        return Err(DbError::InvalidData(format!(
            "kind:39011 for {agent_hex} was not stored: {:?}",
            written.status
        )));
    }
    Ok(written.event)
}

fn receipt_tags(
    binding: &AgentGroupBinding,
    agent_hex: &str,
    relay_keys: &nostr::Keys,
) -> Result<Vec<Tag>> {
    let address = group_address(&relay_keys.public_key(), binding.group_channel_id);
    let rev = binding.rev.to_string();
    let binding_id = binding.binding_id.to_string();
    let creator = hex::encode(&binding.creator_pubkey);
    let request = hex::encode(&binding.request_event_id);
    [
        vec!["d", agent_hex],
        vec!["p", agent_hex],
        vec!["owner", "group"],
        vec!["a", address.as_str()],
        vec!["state", binding.state.as_str()],
        vec!["binding", binding_id.as_str()],
        vec!["rev", rev.as_str()],
        vec!["creator", creator.as_str()],
        vec!["e", request.as_str()],
        vec!["-"],
    ]
    .into_iter()
    .map(|parts| {
        Tag::parse(parts)
            .map_err(|e| DbError::InvalidData(format!("failed to build kind:39011 tag: {e}")))
    })
    .collect()
}

/// The authoritative binding used at relay admission.
#[derive(Debug, sqlx::FromRow)]
pub struct AgentBindingAdmission {
    state: String,
    /// The exact SPIFFE subject, if the binding pins one.
    pub workload_subject: Option<String>,
}

impl AgentBindingAdmission {
    /// Whether this binding permits admission.
    pub fn is_active(&self) -> bool {
        self.state == BindingState::Active.as_str()
    }
}

impl crate::Db {
    /// Whether any community has a binding in any state. Used to validate
    /// the deployment's admission configuration at startup.
    ///
    /// Scope: [`crate::Scope::Fleet`].
    pub async fn has_agent_group_bindings(&self, scope: crate::Scope) -> Result<bool> {
        scope.fleet_key()?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let exists =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM public.agent_group_bindings)")
                .fetch_one(&mut *conn)
                .await;
        match exists {
            // An out-of-band migration may not have created the table yet.
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42P01") => {
                Ok(false)
            }
            result => Ok(result?),
        }
    }

    /// Read from the writer so suspension and retirement take effect even
    /// when a valid assertion or a replica still reflects the old state.
    #[buzz_datastore_tracing::datastore_span(name = "group_agent_admission", system = "postgresql")]
    pub async fn group_agent_admission(
        &self,
        scope: crate::Scope,
        pubkey: &[u8],
    ) -> Result<Option<AgentBindingAdmission>> {
        let community = scope.home_key()?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        Ok(sqlx::query_as::<_, AgentBindingAdmission>(
            "SELECT state, workload_subject FROM agent_group_bindings \
             WHERE community_id = $1 AND agent_pubkey = $2",
        )
        .bind(community.as_uuid())
        .bind(pubkey)
        .fetch_optional(&mut *conn)
        .await?)
    }

    /// Bind an agent key to a group under the admission lock and return the
    /// binding with its relay-signed kind:39011.
    ///
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(name = "bind_agent_to_group", system = "postgresql")]
    pub async fn bind_agent_to_group(
        &self,
        scope: crate::Scope,
        request: BindRequest<'_>,
        relay_keys: &nostr::Keys,
    ) -> Result<BindOutcome> {
        bind_agent_to_group(&self.pool, scope.home_key()?, request, relay_keys).await
    }
}
