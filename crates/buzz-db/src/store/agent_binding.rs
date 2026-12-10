//! Delegation of an agent's roles to groups (NIP-OA, "Delegation"): binding
//! rows and the relay-signed kind:39011 record of each one.
//!
//! Only the agent's recorded NIP-OA owner binds or retires. A binding grants
//! one role (`admin` or `use`) to one group, and an agent holds at most one
//! binding per role that is not retired. The agent keeps its owner whatever
//! happens to a binding.

use buzz_core::kind::{KIND_AGENT_DELEGATION, KIND_NIP29_GROUP_METADATA};
use buzz_core::{CommunityId, StoredEvent};
use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Kind, Tag, Timestamp};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};
use crate::{CommunityTx, DbError, Result};

/// The role a binding delegates to its group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingRole {
    /// Administer the agent, and mention it.
    Admin,
    /// Mention the agent.
    Use,
}

impl BindingRole {
    /// Wire and column value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Use => "use",
        }
    }

    /// The role a wire or column value names, if any.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "use" => Some(Self::Use),
            _ => None,
        }
    }
}

/// Lifecycle state of a group binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingState {
    /// The group is live and holds the role.
    Active,
    /// The group is archived; restoring it reactivates the binding.
    Suspended,
    /// Terminal: the group was deleted or the owner retired the binding, and
    /// the role is free for a new binding.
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
    /// Archived: active bindings become suspended.
    Suspend,
    /// Restored: suspended bindings become active.
    Restore,
    /// Deleted: active and suspended bindings become retired.
    Retire,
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

    /// The states the move leaves, and the state it enters.
    fn states(self) -> (&'static [&'static str], BindingState) {
        match self {
            Self::Suspend => (&["active"], BindingState::Suspended),
            Self::Restore => (&["suspended"], BindingState::Active),
            Self::Retire => (&["active", "suspended"], BindingState::Retired),
        }
    }
}

/// One role an agent's owner delegated to a group.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentGroupBinding {
    /// The bound agent key.
    pub agent_pubkey: Vec<u8>,
    /// The delegated role.
    pub role: BindingRole,
    /// The group that holds the role.
    pub group_channel_id: Uuid,
    /// Current lifecycle state.
    pub state: BindingState,
    /// Stable id, new for every binding.
    pub binding_id: Uuid,
    /// Incremented on every state change.
    pub rev: i32,
    /// The agent's owner, who signed the request.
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
    /// The role named in the request's `role` tag.
    pub role: BindingRole,
    /// The group named in the request's `a` tag.
    pub group_channel_id: Uuid,
    /// The request's signer, which must be the agent's recorded owner.
    pub creator_pubkey: &'a [u8],
    /// The request's event id.
    pub request_event_id: &'a [u8],
    /// The request's optional `ref` tag.
    pub reference: Option<&'a str>,
}

/// A verified kind:24246 retire request. It names the binding id as well as
/// the agent, role and group, so a delayed retry cannot retire a later
/// binding of the same role.
#[derive(Clone, Copy, Debug)]
pub struct RetireRequest<'a> {
    /// The agent named in the request's `p` tag.
    pub agent_pubkey: &'a [u8],
    /// The role named in the request's `role` tag.
    pub role: BindingRole,
    /// The group named in the request's `a` tag.
    pub group_channel_id: Uuid,
    /// The binding named in the request's `binding` tag.
    pub binding_id: Uuid,
    /// The request's signer, which must be the agent's recorded owner.
    pub owner_pubkey: &'a [u8],
}

/// Why the relay refused a bind or retire request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingRefusal {
    /// The signer is not the agent's recorded owner, or it has none.
    NotAgentOwner,
    /// The group is missing, deleted, archived or not a group.
    GroupUnavailable,
    /// Another group holds the role.
    BindingConflict,
    /// No binding matches the retire request, or a later one replaced it.
    BindingNotFound,
}

impl BindingRefusal {
    /// Stable error code for the HTTP response.
    pub fn code(self) -> &'static str {
        match self {
            Self::NotAgentOwner => "not_agent_owner",
            Self::GroupUnavailable => "group_unavailable",
            Self::BindingConflict => "binding_conflict",
            Self::BindingNotFound => "binding_not_found",
        }
    }
}

/// Result of a bind or retire request.
#[derive(Clone, Debug)]
pub enum BindingOutcome {
    /// The binding is in the requested state.
    Applied {
        /// The binding row.
        binding: AgentGroupBinding,
        /// Its live kind:39011 record.
        receipt: Box<StoredEvent>,
        /// False when an earlier request already did this.
        changed: bool,
    },
    /// The request was refused and nothing was written.
    Refused(BindingRefusal),
}

/// A binding whose state a group lifecycle change moved, with its new record.
#[derive(Clone, Debug)]
pub struct BindingChange {
    /// The binding after the change.
    pub binding: AgentGroupBinding,
    /// The kind:39011 record written for it.
    pub receipt: StoredEvent,
}

/// Hold the admin grants and roster memberships that authorize membership changes
/// until the destination membership write commits.
pub(super) async fn lock_agent_admin_grants(
    tx: &mut CommunityTx,
    actor: &[u8],
    agents: &[Vec<u8>],
) -> Result<std::collections::HashSet<Vec<u8>>> {
    if agents.is_empty() {
        return Ok(Default::default());
    }
    let community = tx.community();
    // scope-lint: manual: multi-table FOR SHARE; binding.community_id = $1 and roster.community_id = binding.community_id
    let authorized = sqlx::query_scalar(
        "SELECT binding.agent_pubkey FROM agent_group_bindings binding \
         JOIN channel_members roster ON roster.community_id = binding.community_id \
           AND roster.channel_id = binding.group_channel_id \
         WHERE binding.community_id = $1 AND binding.agent_pubkey = ANY($2) \
           AND binding.role = 'admin' AND binding.state = 'active' \
           AND roster.pubkey = $3 AND roster.removed_at IS NULL \
         ORDER BY binding.binding_id FOR SHARE OF binding, roster",
    )
    .bind(community.as_uuid())
    .bind(agents)
    .bind(actor)
    .fetch_all(tx.conn())
    .await?;
    Ok(authorized.into_iter().collect())
}

/// Bind `request.role` of `request.agent_pubkey` to `request.group_channel_id`.
///
/// The owner check runs before any lock: the recorded owner is written once
/// and never changes. Lock order: the role's slot lock, then the group row
/// `FOR SHARE`, then the binding row. The slot lock orders binds and retires
/// of one role, and the row lock orders the bind against archive and delete.
pub async fn bind_agent_to_group(
    pool: &PgPool,
    community: CommunityId,
    request: BindRequest<'_>,
    relay_keys: &nostr::Keys,
) -> Result<BindingOutcome> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    if !is_recorded_owner(&mut tx, request.agent_pubkey, request.creator_pubkey).await? {
        return Ok(BindingOutcome::Refused(BindingRefusal::NotAgentOwner));
    }
    lock_role_slot(&mut tx, request.agent_pubkey, request.role).await?;
    if !group_is_live(&mut tx, request.group_channel_id).await? {
        return Ok(BindingOutcome::Refused(BindingRefusal::GroupUnavailable));
    }
    if let Some(existing) = lock_role_binding(&mut tx, request.agent_pubkey, request.role).await? {
        return existing_binding_outcome(tx, existing, &request, relay_keys).await;
    }
    let binding = insert_binding(&mut tx, &request).await?;
    let receipt = write_receipt(&mut tx, &binding, relay_keys).await?;
    tx.commit().await?;
    Ok(applied(binding, receipt, true))
}

/// Retire the binding `request` names, freeing its role for a new binding.
/// A retry returns the retired binding while its receipt is still the role's
/// live one.
pub async fn retire_agent_binding(
    pool: &PgPool,
    community: CommunityId,
    request: RetireRequest<'_>,
    relay_keys: &nostr::Keys,
) -> Result<BindingOutcome> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::Authorization,
    )
    .await?;
    if !is_recorded_owner(&mut tx, request.agent_pubkey, request.owner_pubkey).await? {
        return Ok(BindingOutcome::Refused(BindingRefusal::NotAgentOwner));
    }
    lock_role_slot(&mut tx, request.agent_pubkey, request.role).await?;
    let not_found = Ok(BindingOutcome::Refused(BindingRefusal::BindingNotFound));
    let Some(binding) = lock_binding_by_id(&mut tx, request.binding_id).await? else {
        return not_found;
    };
    let named = (
        binding.agent_pubkey.as_slice(),
        binding.role,
        binding.group_channel_id,
    ) == (request.agent_pubkey, request.role, request.group_channel_id);
    if !named {
        return not_found;
    }
    if binding.state != BindingState::Retired {
        let binding = retire_binding(&mut tx, binding.binding_id).await?;
        let receipt = write_receipt(&mut tx, &binding, relay_keys).await?;
        tx.commit().await?;
        return Ok(applied(binding, receipt, true));
    }
    match live_receipt(&mut tx, relay_keys, &binding).await? {
        Some(receipt) if receipt_names(&receipt, &binding) => Ok(applied(binding, receipt, false)),
        _ => not_found,
    }
}

fn applied(binding: AgentGroupBinding, receipt: StoredEvent, changed: bool) -> BindingOutcome {
    BindingOutcome::Applied {
        binding,
        receipt: Box::new(receipt),
        changed,
    }
}

/// Whether `signer` is the agent's recorded NIP-OA owner in this community.
async fn is_recorded_owner(
    tx: &mut CommunityTx,
    agent_pubkey: &[u8],
    signer: &[u8],
) -> Result<bool> {
    let community = tx.community();
    let owner: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id = $1 AND pubkey = $2",
    )
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .fetch_optional(tx.conn())
    .await?;
    Ok(owner.flatten().is_some_and(|owner| owner == signer))
}

/// Whether the group is a live group in this community, read `FOR SHARE` so
/// an archive or delete waits for the bind.
async fn group_is_live(tx: &mut CommunityTx, group_channel_id: Uuid) -> Result<bool> {
    let community = tx.community();
    let live: Option<bool> = sqlx::query_scalar(
        "SELECT channel_type = 'group' AND archived_at IS NULL FROM channels \
         WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(group_channel_id)
    .fetch_optional(tx.conn())
    .await?;
    Ok(live == Some(true))
}

/// A retry for the group that holds the role returns its binding; another
/// group conflicts until the binding is retired.
async fn existing_binding_outcome(
    mut tx: CommunityTx,
    existing: AgentGroupBinding,
    request: &BindRequest<'_>,
    relay_keys: &nostr::Keys,
) -> Result<BindingOutcome> {
    if existing.group_channel_id != request.group_channel_id {
        return Ok(BindingOutcome::Refused(BindingRefusal::BindingConflict));
    }
    let receipt = match live_receipt(&mut tx, relay_keys, &existing).await? {
        Some(receipt) => receipt,
        None => write_receipt(&mut tx, &existing, relay_keys).await?,
    };
    tx.commit().await?;
    Ok(applied(existing, receipt, false))
}

const BINDING_COLUMNS: &str = "agent_pubkey, role, group_channel_id, state, binding_id, rev, \
     creator_pubkey, request_event_id, ref";

fn row_to_binding(row: &sqlx::postgres::PgRow) -> Result<AgentGroupBinding> {
    let role: &str = row.try_get("role")?;
    Ok(AgentGroupBinding {
        agent_pubkey: row.try_get("agent_pubkey")?,
        role: BindingRole::parse(role)
            .ok_or_else(|| DbError::InvalidData(format!("unknown agent binding role {role:?}")))?,
        group_channel_id: row.try_get("group_channel_id")?,
        state: BindingState::parse(row.try_get("state")?)?,
        binding_id: row.try_get("binding_id")?,
        rev: row.try_get("rev")?,
        creator_pubkey: row.try_get("creator_pubkey")?,
        request_event_id: row.try_get("request_event_id")?,
        reference: row.try_get("ref")?,
    })
}

/// Lock the agent's slot for `role`, so binds and retires of one role run
/// one at a time and a new binding never races the unique index.
async fn lock_role_slot(
    tx: &mut CommunityTx,
    agent_pubkey: &[u8],
    role: BindingRole,
) -> Result<()> {
    let community = tx.community();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(\
         'agent-binding:' || $1::text || ':' || encode($2, 'hex') || ':' || $3, 0))",
    )
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .bind(role.as_str())
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// The binding that holds the role, if one is not retired.
async fn lock_role_binding(
    tx: &mut CommunityTx,
    agent_pubkey: &[u8],
    role: BindingRole,
) -> Result<Option<AgentGroupBinding>> {
    let community = tx.community();
    // scope-lint: manual: WHERE community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {BINDING_COLUMNS} FROM agent_group_bindings \
         WHERE community_id = $1 AND agent_pubkey = $2 AND role = $3 AND state <> 'retired' \
         FOR UPDATE"
    )))
    .bind(community.as_uuid())
    .bind(agent_pubkey)
    .bind(role.as_str())
    .fetch_optional(tx.conn())
    .await?;
    row.as_ref().map(row_to_binding).transpose()
}

async fn lock_binding_by_id(
    tx: &mut CommunityTx,
    binding_id: Uuid,
) -> Result<Option<AgentGroupBinding>> {
    let community = tx.community();
    // scope-lint: manual: WHERE community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {BINDING_COLUMNS} FROM agent_group_bindings \
         WHERE community_id = $1 AND binding_id = $2 FOR UPDATE"
    )))
    .bind(community.as_uuid())
    .bind(binding_id)
    .fetch_optional(tx.conn())
    .await?;
    row.as_ref().map(row_to_binding).transpose()
}

async fn insert_binding(
    tx: &mut CommunityTx,
    request: &BindRequest<'_>,
) -> Result<AgentGroupBinding> {
    let community = tx.community();
    // scope-lint: manual: inserts community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO agent_group_bindings \
         (community_id, agent_pubkey, role, group_channel_id, state, creator_pubkey, \
          request_event_id, ref) \
         VALUES ($1, $2, $3, $4, 'active', $5, $6, $7) RETURNING {BINDING_COLUMNS}"
    )))
    .bind(community.as_uuid())
    .bind(request.agent_pubkey)
    .bind(request.role.as_str())
    .bind(request.group_channel_id)
    .bind(request.creator_pubkey)
    .bind(request.request_event_id)
    .bind(request.reference)
    .fetch_one(tx.conn())
    .await?;
    row_to_binding(&row)
}

async fn retire_binding(tx: &mut CommunityTx, binding_id: Uuid) -> Result<AgentGroupBinding> {
    let community = tx.community();
    // scope-lint: manual: WHERE community_id = $1; BINDING_COLUMNS is a column list
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE agent_group_bindings SET state = 'retired', rev = rev + 1, updated_at = now() \
         WHERE community_id = $1 AND binding_id = $2 RETURNING {BINDING_COLUMNS}"
    )))
    .bind(community.as_uuid())
    .bind(binding_id)
    .fetch_one(tx.conn())
    .await?;
    row_to_binding(&row)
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
         WHERE community_id = $1 AND group_channel_id = $2 AND state = ANY($3) \
         RETURNING {BINDING_COLUMNS}"
    )))
    .bind(community.as_uuid())
    .bind(group_channel_id)
    .bind(from)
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

/// The `d` tag of the kind:39011 for an agent's role: `<agent hex>:<role>`.
pub fn receipt_address(agent_pubkey: &[u8], role: BindingRole) -> String {
    format!("{}:{}", hex::encode(agent_pubkey), role.as_str())
}

/// Whether `receipt` records `binding` (its `binding` tag names it).
fn receipt_names(receipt: &StoredEvent, binding: &AgentGroupBinding) -> bool {
    let binding_id = binding.binding_id.to_string();
    receipt.event.tags.iter().any(|tag| {
        tag.kind().to_string() == "binding" && tag.content() == Some(binding_id.as_str())
    })
}

/// The live kind:39011 for the binding's role.
async fn live_receipt(
    tx: &mut CommunityTx,
    relay_keys: &nostr::Keys,
    binding: &AgentGroupBinding,
) -> Result<Option<StoredEvent>> {
    let community = tx.community();
    let row = sqlx::query(
        "SELECT id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id \
         FROM events WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4 \
           AND deleted_at IS NULL \
         ORDER BY created_at DESC, id ASC LIMIT 1",
    )
    .bind(community.as_uuid())
    .bind(KIND_AGENT_DELEGATION as i32)
    .bind(relay_keys.public_key().to_bytes().as_slice())
    .bind(receipt_address(&binding.agent_pubkey, binding.role))
    .fetch_optional(tx.conn())
    .await?;
    match row {
        Some(row) => crate::event::row_to_stored_event(row),
        None => Ok(None),
    }
}

/// Sign and store the binding's kind:39011, replacing the role's live one.
/// `created_at` is at least one second past every earlier record for the
/// role, so each change replaces the last even within one second.
async fn write_receipt(
    tx: &mut CommunityTx,
    binding: &AgentGroupBinding,
    relay_keys: &nostr::Keys,
) -> Result<StoredEvent> {
    let community = tx.community();
    let address = receipt_address(&binding.agent_pubkey, binding.role);
    let newest: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT max(created_at) FROM events \
         WHERE community_id = $1 AND kind = $2 AND pubkey = $3 AND d_tag = $4",
    )
    .bind(community.as_uuid())
    .bind(KIND_AGENT_DELEGATION as i32)
    .bind(relay_keys.public_key().to_bytes().as_slice())
    .bind(&address)
    .fetch_one(tx.conn())
    .await?;
    let now = Timestamp::now().as_secs();
    let created_at = newest
        .map(|newest| (newest.timestamp() as u64 + 1).max(now))
        .unwrap_or(now);
    let event = EventBuilder::new(Kind::Custom(KIND_AGENT_DELEGATION as u16), "")
        .tags(receipt_tags(binding, &address, relay_keys)?)
        .custom_created_at(Timestamp::from(created_at))
        .sign_with_keys(relay_keys)
        .map_err(|e| DbError::InvalidData(format!("failed to sign kind:39011: {e}")))?;
    let written = crate::replaceable::replace_parameterized_event_in_transaction_impl(
        tx,
        &event,
        &address,
        None,
        ParameterizedReplacePrecondition::Unconditional,
    )
    .await?;
    if written.status != ParameterizedReplaceStatus::Inserted {
        return Err(DbError::InvalidData(format!(
            "kind:39011 for {address} was not stored: {:?}",
            written.status
        )));
    }
    Ok(written.event)
}

fn receipt_tags(
    binding: &AgentGroupBinding,
    address: &str,
    relay_keys: &nostr::Keys,
) -> Result<Vec<Tag>> {
    let agent = hex::encode(&binding.agent_pubkey);
    let group = group_address(&relay_keys.public_key(), binding.group_channel_id);
    let rev = binding.rev.to_string();
    let binding_id = binding.binding_id.to_string();
    let creator = hex::encode(&binding.creator_pubkey);
    let request = hex::encode(&binding.request_event_id);
    let mut tags = vec![
        vec!["d", address],
        vec!["p", agent.as_str()],
        vec!["a", group.as_str()],
        vec!["role", binding.role.as_str()],
        vec!["state", binding.state.as_str()],
        vec!["binding", binding_id.as_str()],
        vec!["rev", rev.as_str()],
        vec!["creator", creator.as_str()],
        vec!["e", request.as_str()],
    ];
    if let Some(reference) = &binding.reference {
        tags.push(vec!["ref", reference.as_str()]);
    }
    tags.push(vec!["-"]);
    tags.into_iter()
        .map(|parts| {
            Tag::parse(parts)
                .map_err(|e| DbError::InvalidData(format!("failed to build kind:39011 tag: {e}")))
        })
        .collect()
}

impl crate::Db {
    /// Preview whether the actor is on the agent's active admin roster.
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(
        name = "is_agent_admin_delegate",
        system = "postgresql"
    )]
    pub async fn is_agent_admin_delegate(
        &self,
        scope: crate::Scope,
        agent: &[u8],
        actor: &[u8],
    ) -> Result<bool> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            scope.home_key()?,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let grants = lock_agent_admin_grants(&mut tx, actor, &[agent.to_vec()]).await?;
        tx.commit().await?;
        Ok(grants.contains(agent))
    }

    /// Bind one of an agent's roles to a group and return the binding with
    /// its relay-signed kind:39011.
    ///
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(name = "bind_agent_to_group", system = "postgresql")]
    pub async fn bind_agent_to_group(
        &self,
        scope: crate::Scope,
        request: BindRequest<'_>,
        relay_keys: &nostr::Keys,
    ) -> Result<BindingOutcome> {
        bind_agent_to_group(&self.pool, scope.home_key()?, request, relay_keys).await
    }

    /// Retire an agent's binding and return it with its relay-signed
    /// kind:39011.
    ///
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(name = "retire_agent_binding", system = "postgresql")]
    pub async fn retire_agent_binding(
        &self,
        scope: crate::Scope,
        request: RetireRequest<'_>,
        relay_keys: &nostr::Keys,
    ) -> Result<BindingOutcome> {
        retire_agent_binding(&self.pool, scope.home_key()?, request, relay_keys).await
    }
}
