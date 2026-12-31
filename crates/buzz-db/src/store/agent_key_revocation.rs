//! Durable key denial. All writes use a community-admitted transaction.
use super::relay_members::MembershipWrite;
use crate::{error::Result, CommunityId, CommunityTx, Db, DbError, Scope};
use nostr::{Event, Keys};
use sqlx::Row;
use uuid::Uuid;

/// A signed decision awaiting local socket shutdown.
#[derive(Debug, Clone)]
pub struct Decision {
    /// Community read from the writer database.
    pub community: CommunityId,
    /// Subject of the permanent denial.
    pub agent: Vec<u8>,
    /// Monotonic within the community admission lock.
    pub epoch: i64,
    /// Whether this worker can acknowledge the stored decision. The write
    /// independently checks the exact roster again.
    pub roster_matches: bool,
    /// Canonical signed event, including on a retry.
    pub id: Vec<u8>,
}

pub(super) async fn revoked(tx: &mut CommunityTx, key: &[u8]) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_key_revocations
        WHERE community_id=$1 AND agent_pubkey=$2)",
    )
    .bind(tx.community().as_uuid())
    .bind(key)
    .fetch_one(tx.conn())
    .await?)
}

/// Serialize new grants and membership with revocation, including when no
/// denial row exists yet. The lock also fences schedule acceptance.
pub(super) async fn ensure_available(tx: &mut CommunityTx, key: &[u8]) -> Result<()> {
    super::scheduled_send::lock_author_schedules(tx, key).await?;
    if revoked(tx, key).await? {
        return Err(DbError::AccessDenied("blocked: agent key revoked".into()));
    }
    Ok(())
}

/// Validate authority again inside the write. The caller appends the audit
/// entry only for a new decision and commits both together.
pub async fn record(
    tx: &mut CommunityTx,
    event: &Event,
    agent: &[u8],
    reason: &str,
    replicas: &[String],
    relay: &Keys,
) -> Result<(MembershipWrite<Decision>, bool)> {
    let community = tx.community();
    let owner = event.pubkey.to_bytes();
    crate::governance::fence_community_exclusive(tx, community).await?;
    crate::relay_invite::lock_admission(tx.conn(), community).await?;
    super::scheduled_send::lock_author_schedules(tx, agent).await?;
    let member: Option<String> = sqlx::query_scalar(
        "SELECT role FROM relay_members WHERE community_id=$1 AND pubkey=$2
         AND auto_join_pending IS NULL FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(event.pubkey.to_hex())
    .fetch_optional(tx.conn())
    .await?;
    let person = sqlx::query_scalar::<_, bool>(
        "SELECT NOT EXISTS (SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2
         AND (agent_owner_pubkey IS NOT NULL OR deactivated_at IS NOT NULL))",
    )
    .bind(community.as_uuid())
    .bind(owner.as_slice())
    .fetch_one(tx.conn())
    .await?;
    let restrictions =
        super::moderation::restriction_state_on(tx.conn(), community, &owner).await?;
    if member.is_none() || !person || restrictions.banned || restrictions.muted_until.is_some() {
        return Err(DbError::AccessDenied(
            "restricted: active owner required".into(),
        ));
    }
    let binding: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id=$1 AND pubkey=$2 FOR SHARE",
    )
    .bind(community.as_uuid())
    .bind(agent)
    .fetch_optional(tx.conn())
    .await?
    .flatten();
    let Some(binding) = binding else {
        return Err(DbError::AccessDenied(
            "restricted: unknown or unowned agent".into(),
        ));
    };
    if binding != owner || owner == agent {
        return Err(DbError::AccessDenied("restricted: not agent owner".into()));
    }
    // Lock the physical row, including a sole owner. The operator needs it
    // for a later transfer. Revocation itself never changes a role.
    let direct = sqlx::query(
        "SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=encode($2,'hex') FOR UPDATE",
    )
    .bind(community.as_uuid())
    .bind(agent)
    .fetch_optional(tx.conn())
    .await?;
    // Admission serializes epoch allocation and commit in each community.
    let inserted = sqlx::query_scalar::<_, i64>(
        "INSERT INTO agent_key_revocations
         (community_id,agent_pubkey,owner_pubkey,revocation_event_id,reason,required_replicas,epoch)
         VALUES ($1,$2,$3,$4,$5,$6,
           (SELECT COALESCE(max(epoch),0)+1 FROM agent_key_revocations WHERE community_id=$1))
         ON CONFLICT (community_id,agent_pubkey) DO NOTHING RETURNING epoch",
    )
    .bind(community.as_uuid())
    .bind(agent)
    .bind(owner.as_slice())
    .bind(event.id.as_bytes().as_slice())
    .bind(reason)
    .bind(replicas)
    .fetch_optional(tx.conn())
    .await?;
    let mut snapshot = None;
    let (id, epoch, roster_matches) = if let Some(epoch) = inserted {
        if !super::event::insert_event_in_transaction(tx, event, None)
            .await?
            .1
        {
            return Err(DbError::InvalidData("invalid: event already exists".into()));
        }
        // Single-value #p filters join event_mentions.
        crate::insert_mentions_in_transaction(tx, event, None).await?;
        // Retain the role, grants and join acceptance as evidence. The denial
        // removes the key from active reads, including the signed roster.
        if direct.is_some() {
            snapshot =
                Some(super::relay_members::write_nip43_membership_snapshot(tx, relay).await?);
        }
        super::scheduled_send::cancel_schedules_in_transaction(
            tx,
            super::scheduled_send::CancelTarget::Pubkey(agent),
            "disconnected",
            chrono::Utc::now().timestamp(),
        )
        .await?;
        (event.id.as_bytes().to_vec(), epoch, true)
    } else {
        sqlx::query_as(
            "SELECT revocation_event_id, epoch, required_replicas=$4 FROM agent_key_revocations
             WHERE community_id=$1 AND agent_pubkey=$2 AND owner_pubkey=$3",
        )
        .bind(community.as_uuid())
        .bind(agent)
        .bind(owner.as_slice())
        .bind(replicas)
        .fetch_one(tx.conn())
        .await?
    };
    Ok((
        MembershipWrite {
            snapshot,
            outcome: Decision {
                community,
                agent: agent.to_vec(),
                roster_matches,
                id,
                epoch,
            },
        },
        inserted.is_some(),
    ))
}

impl Db {
    /// Recover work even when a notification or the ingest process was lost.
    /// Read exact outstanding decisions, never infer progress from a maximum ID.
    pub async fn pending_key_revocations(
        &self,
        scope: Scope,
        replica: &str,
        roster: &[String],
        after: Option<(Uuid, i64)>,
    ) -> Result<Vec<Decision>> {
        scope.fleet_key()?;
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        let rows = sqlx::query(
            "SELECT community_id, agent_pubkey, revocation_event_id, epoch, required_replicas=$4 AS roster_matches
            FROM agent_key_revocations WHERE enforced_at IS NULL
            AND $1=ANY(required_replicas) AND NOT ($1=ANY(acknowledged))
            AND (community_id,epoch) > ($2,$3)
            ORDER BY community_id,epoch LIMIT 128",
        )
        .bind(replica)
        .bind(after.unwrap_or_default().0)
        .bind(after.unwrap_or_default().1)
        .bind(roster)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(Decision {
                    community: CommunityId::from_uuid(row.try_get::<Uuid, _>("community_id")?),
                    agent: row.try_get("agent_pubkey")?,
                    roster_matches: row.try_get("roster_matches")?,
                    epoch: row.try_get("epoch")?,
                    id: row.try_get("revocation_event_id")?,
                })
            })
            .collect()
    }

    /// Read confirmation from the primary. A missing decision is an error.
    pub async fn key_revocation_confirmed(&self, decision: &Decision) -> Result<bool> {
        let mut conn = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        Ok(sqlx::query_scalar(
            "SELECT enforced_at IS NOT NULL FROM agent_key_revocations
            WHERE community_id=$1 AND agent_pubkey=$2 AND revocation_event_id=$3",
        )
        .bind(decision.community.as_uuid())
        .bind(&decision.agent)
        .bind(&decision.id)
        .fetch_one(&mut *conn)
        .await?)
    }
}

/// Acknowledge only this process's slot. Concurrent updates serialize on
/// the decision row. The last acknowledgement also commits confirmation.
pub async fn acknowledge(
    tx: &mut CommunityTx,
    decision: &Decision,
    replica: &str,
    roster: &[String],
) -> Result<()> {
    sqlx::query("UPDATE agent_key_revocations SET
        acknowledged=array_append(acknowledged,$4),
        enforced_at=CASE WHEN required_replicas <@ array_append(acknowledged,$4) THEN clock_timestamp() END
        WHERE community_id=$1 AND agent_pubkey=$2 AND revocation_event_id=$3
        AND enforced_at IS NULL AND $4=ANY(required_replicas) AND NOT ($4=ANY(acknowledged))
        AND required_replicas=$5 AND epoch=$6")
        .bind(tx.community().as_uuid()).bind(&decision.agent).bind(&decision.id)
        .bind(replica).bind(roster).bind(decision.epoch).execute(tx.conn()).await?;
    Ok(())
}
