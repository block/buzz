//! Delegation of an agent's roles to groups (NIP-OA, "Delegation").
//!
//! The agent's recorded NIP-OA owner signs a kind:30181 grant that gives one
//! role (`admin` or `use`) to one group. The signed event is the record: the
//! relay checks the signer and, for an active grant, the group when it stores
//! the grant, and reads the current grant again whenever it authorizes a
//! channel placement. The agent keeps its owner whatever happens to a grant.

use std::collections::HashSet;

use buzz_core::kind::KIND_AGENT_ROLE_GRANT;
use buzz_core::StoredEvent;
use uuid::Uuid;

use crate::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};
use crate::{CommunityTx, DbError, Result};

/// The role a grant gives its group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrantRole {
    /// Administer the agent, which includes placing it in channels.
    Admin,
    /// Mention the agent.
    Use,
}

impl GrantRole {
    /// Wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Use => "use",
        }
    }

    /// The role a wire value names, if any.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "use" => Some(Self::Use),
            _ => None,
        }
    }
}

/// A kind:30181 whose tags the relay has validated.
#[derive(Clone, Copy, Debug)]
pub struct RoleGrant<'a> {
    /// The agent named in the `p` tag.
    pub agent_pubkey: &'a [u8],
    /// The role named in the `role` tag.
    pub role: GrantRole,
    /// The group named in the `a` tag.
    pub group_channel_id: Uuid,
    /// For `state=retired`, the grant its `e` tag retires; `None` when active.
    pub retires: Option<&'a [u8]>,
}

impl RoleGrant<'_> {
    /// The grant's `d` tag: `<agent hex>:<role>:<group id>`.
    pub fn address(&self) -> String {
        format!(
            "{}:{}:{}",
            hex::encode(self.agent_pubkey),
            self.role.as_str(),
            self.group_channel_id
        )
    }
}

/// Why the relay refused to store a grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GrantRefusal {
    /// The signer is not the agent's recorded owner, or the agent has none.
    NotAgentOwner,
    /// An active grant's group is missing, deleted, archived or not a group.
    GroupUnavailable,
    /// Another group that is not deleted holds the agent's active `admin` grant.
    AdminHeldElsewhere,
    /// A newer grant, or a lower-id grant of the same second, is current.
    Superseded,
    /// This exact grant was stored before and has since been replaced or deleted.
    NoLongerCurrent,
    /// A retirement's `e` does not name the current grant.
    NotCurrentGrant,
}

impl GrantRefusal {
    /// The refusal's reason, after the `invalid:` prefix.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotAgentOwner => "the signer is not the agent's recorded owner",
            Self::GroupUnavailable => "the group is missing, archived, deleted or not a group",
            Self::AdminHeldElsewhere => {
                "another group holds this agent's active admin grant; retire it first"
            }
            Self::Superseded => {
                "the current grant for this agent, role and group is later, \
                 or of the same second with a lower id"
            }
            Self::NoLongerCurrent => "this grant was replaced or deleted; publish a new one",
            Self::NotCurrentGrant => "the retirement's e tag does not name the current grant",
        }
    }
}

/// Result of storing a grant.
#[derive(Clone, Debug)]
pub enum GrantWrite {
    /// The grant is the current one for its address.
    Stored(Box<StoredEvent>),
    /// This exact grant was already current.
    Duplicate(Box<StoredEvent>),
    /// Nothing was written.
    Refused(GrantRefusal),
}

/// A live, active kind:30181 `role_grant`. Ingest keeps one live version per
/// address, so a live row is the address's current grant.
const LIVE_ACTIVE_GRANT: &str = "role_grant.kind = $2 AND role_grant.deleted_at IS NULL \
     AND EXISTS (SELECT 1 FROM jsonb_array_elements(role_grant.tags) tag \
                 WHERE tag->>0 = 'state' AND tag->>1 = 'active')";

/// The agents in `agents` whose current active `admin` grant names a live
/// group with `actor` as an owner, admin or member on its roster, while the grant's owner is still admitted
/// and not banned. The owner is admitted when the community is open, or when
/// it is a relay member under the relay's membership requirement (the
/// `buzz.require_relay_membership` session setting, see
/// [`crate::DbConfig::require_relay_membership`]) or the community's own.
/// The grant is found by its exact `d`, one per group the actor is on. The
/// grant, group and roster rows stay share-locked until the caller's
/// membership write commits, so a retirement, archive or roster removal cannot
/// slip in between the check and the write.
pub(super) async fn lock_agent_admin_grants(
    tx: &mut CommunityTx,
    actor: &[u8],
    agents: &[Vec<u8>],
) -> Result<HashSet<Vec<u8>>> {
    if agents.is_empty() {
        return Ok(HashSet::new());
    }
    let community = tx.community();
    // scope-lint: manual: multi-table FOR SHARE; agent.community_id = $1 and every join matches it
    let authorized = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT agent.pubkey FROM users agent \
         JOIN channel_members roster ON roster.community_id = agent.community_id \
           AND roster.pubkey = $4 AND roster.removed_at IS NULL AND roster.role IN ('owner', 'admin', 'member') \
         JOIN channels grp ON grp.community_id = agent.community_id AND grp.id = roster.channel_id \
           AND grp.channel_type = 'group' AND grp.archived_at IS NULL AND grp.deleted_at IS NULL \
         JOIN events role_grant ON role_grant.community_id = agent.community_id \
           AND role_grant.pubkey = agent.agent_owner_pubkey \
           AND role_grant.d_tag = encode(agent.pubkey, 'hex') || ':admin:' || grp.id::text \
           AND {LIVE_ACTIVE_GRANT} \
         JOIN communities co ON co.id = agent.community_id \
         WHERE agent.community_id = $1 AND agent.pubkey = ANY($3) \
           AND NOT EXISTS (SELECT 1 FROM community_bans ban \
             WHERE ban.community_id = agent.community_id AND ban.pubkey = agent.agent_owner_pubkey \
               AND ban.banned AND (ban.ban_expires_at IS NULL OR ban.ban_expires_at > now())) \
           AND (NOT (co.require_relay_membership \
                     OR current_setting('buzz.require_relay_membership', true) IS NOT DISTINCT FROM 'on') \
             OR EXISTS (SELECT 1 FROM relay_members rm WHERE rm.community_id = agent.community_id \
               AND rm.pubkey = encode(agent.agent_owner_pubkey, 'hex'))) \
         ORDER BY agent.pubkey FOR SHARE OF role_grant, grp, roster"
    )))
    .bind(community.as_uuid())
    .bind(KIND_AGENT_ROLE_GRANT as i32)
    .bind(agents)
    .bind(actor)
    .fetch_all(tx.conn())
    .await?;
    Ok(authorized.into_iter().collect())
}

/// Store a validated grant as its address's current event. An exact resend is
/// answered before any other check, so a retry after a lost `OK` sees the
/// first answer even once the group is archived.
///
/// Lock order: the group row `FOR SHARE` (active grants), then the agent's
/// admin slot (admin grants), then the address. The group lock orders the
/// grant against archive and delete; the slot lock orders two admin grants
/// for different groups, so at most one is active.
async fn store_role_grant(
    db: &crate::Db,
    community: buzz_core::CommunityId,
    event: &nostr::Event,
    grant: RoleGrant<'_>,
) -> Result<GrantWrite> {
    let mut tx = crate::begin_community_event_write_transaction(
        &db.pool,
        crate::WriteScope::Community(community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    tx.set_push_enqueue(db.push_enqueue.clone());
    if let Some(resend) = resent(&mut tx, event).await? {
        return Ok(resend);
    }
    let owner = event.pubkey.to_bytes();
    if let Some(refusal) = refusal_before_write(&mut tx, &owner, &grant).await? {
        return Ok(GrantWrite::Refused(refusal));
    }
    let precondition = match grant.retires {
        Some(current) => ParameterizedReplacePrecondition::ExpectedRevision(current),
        None => ParameterizedReplacePrecondition::Unconditional,
    };
    let written = db
        .replace_parameterized_event_in_transaction(
            crate::Scope::Home(community),
            &mut tx,
            event,
            &grant.address(),
            precondition,
        )
        .await?;
    let refusal = match written.status {
        ParameterizedReplaceStatus::Inserted => {
            tx.commit().await?;
            return Ok(GrantWrite::Stored(Box::new(written.event)));
        }
        ParameterizedReplaceStatus::Duplicate => {
            return Ok(GrantWrite::Duplicate(Box::new(written.event)))
        }
        ParameterizedReplaceStatus::Superseded => GrantRefusal::Superseded,
        ParameterizedReplaceStatus::RevisionMissing
        | ParameterizedReplaceStatus::RevisionMismatch => GrantRefusal::NotCurrentGrant,
        ParameterizedReplaceStatus::ReplayOnlyMiss => {
            return Err(DbError::InvalidData(
                "kind:30181 never stores replay-only".into(),
            ))
        }
    };
    Ok(GrantWrite::Refused(refusal))
}

/// The answer to an exact resend: a live row is the current grant, and a
/// deleted one was replaced or deleted. `None` when the id is new.
async fn resent(tx: &mut CommunityTx, event: &nostr::Event) -> Result<Option<GrantWrite>> {
    let community = tx.community();
    let live: Option<bool> = sqlx::query_scalar(
        "SELECT deleted_at IS NULL FROM events WHERE community_id = $1 AND id = $2",
    )
    .bind(community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .fetch_optional(tx.conn())
    .await?;
    Ok(live.map(|live| {
        if live {
            GrantWrite::Duplicate(Box::new(StoredEvent::new(event.clone(), None)))
        } else {
            GrantWrite::Refused(GrantRefusal::NoLongerCurrent)
        }
    }))
}

/// The owner, group and single-admin checks, taking their locks in order.
async fn refusal_before_write(
    tx: &mut CommunityTx,
    owner: &[u8],
    grant: &RoleGrant<'_>,
) -> Result<Option<GrantRefusal>> {
    if !is_recorded_owner(tx, grant.agent_pubkey, owner).await? {
        return Ok(Some(GrantRefusal::NotAgentOwner));
    }
    let active = grant.retires.is_none();
    if active && !group_is_live(tx, grant.group_channel_id).await? {
        return Ok(Some(GrantRefusal::GroupUnavailable));
    }
    if grant.role != GrantRole::Admin {
        return Ok(None);
    }
    lock_admin_slot(tx, owner, grant.agent_pubkey).await?;
    if active && admin_held_elsewhere(tx, owner, grant).await? {
        return Ok(Some(GrantRefusal::AdminHeldElsewhere));
    }
    Ok(None)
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
/// an archive or delete waits for the grant's transaction.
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

/// Serialize admin grants and retirements of one agent by one owner.
async fn lock_admin_slot(tx: &mut CommunityTx, owner: &[u8], agent_pubkey: &[u8]) -> Result<()> {
    let community = tx.community();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(\
         'agent-role-grant:' || $1::text || ':' || encode($2, 'hex') || ':' \
         || encode($3, 'hex') || ':admin', 0))",
    )
    .bind(community.as_uuid())
    .bind(owner)
    .bind(agent_pubkey)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Whether another group that is not deleted already holds the agent's active
/// `admin` grant. A deleted group never returns, so its grant is ignored.
async fn admin_held_elsewhere(
    tx: &mut CommunityTx,
    owner: &[u8],
    grant: &RoleGrant<'_>,
) -> Result<bool> {
    let community = tx.community();
    // scope-lint: manual: role_grant.community_id = $1 and grp.community_id matches it
    let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM events role_grant \
         JOIN channels grp ON grp.community_id = role_grant.community_id \
           AND grp.id::text = split_part(role_grant.d_tag, ':', 3) AND grp.deleted_at IS NULL \
         WHERE role_grant.community_id = $1 AND role_grant.pubkey = $4 \
           AND role_grant.d_tag LIKE encode($3, 'hex') || ':admin:%' \
           AND role_grant.d_tag <> $5 AND {LIVE_ACTIVE_GRANT})"
    )))
    .bind(community.as_uuid())
    .bind(KIND_AGENT_ROLE_GRANT as i32)
    .bind(grant.agent_pubkey)
    .bind(owner)
    .bind(grant.address())
    .fetch_one(tx.conn())
    .await?;
    Ok(held)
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

    /// Store a kind:30181 grant whose tags the caller validated, after checking
    /// its signer, its group and the single active admin grant.
    ///
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(
        name = "store_agent_role_grant",
        system = "postgresql"
    )]
    pub async fn store_agent_role_grant(
        &self,
        scope: crate::Scope,
        event: &nostr::Event,
        grant: RoleGrant<'_>,
    ) -> Result<GrantWrite> {
        store_role_grant(self, scope.home_key()?, event, grant).await
    }

    /// The answer to an exact resend of a stored kind:30181, or `None` when
    /// its id is new.
    ///
    /// Scope: [`crate::Scope::Home`].
    #[buzz_datastore_tracing::datastore_span(
        name = "resent_agent_role_grant",
        system = "postgresql"
    )]
    pub async fn resent_agent_role_grant(
        &self,
        scope: crate::Scope,
        event: &nostr::Event,
    ) -> Result<Option<GrantWrite>> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            scope.home_key()?,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let resend = resent(&mut tx, event).await?;
        tx.commit().await?;
        Ok(resend)
    }
}
