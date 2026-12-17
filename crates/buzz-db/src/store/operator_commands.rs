//! Tenant-scoped operator proposals, approvals and execution receipts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CommunityTx, Db, DbError, Result, Scope};

/// The narrow command arguments an operator approves.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RenameChannel {
    /// Listed channel to rename.
    pub channel_id: Uuid,
    /// Name the operator expects to replace.
    pub expected_name: String,
    /// Canonical new name.
    pub new_name: String,
}

/// The durable proposal and its approval and execution receipts.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct OperatorCommand {
    /// Request identifier, scoped to the community.
    pub id: Uuid,
    /// Command discriminator.
    pub kind: String,
    /// Target channel.
    pub channel_id: Uuid,
    /// Expected current name.
    pub expected_name: String,
    /// Approved destination name.
    pub new_name: String,
    /// Proposer's authenticated Nostr public key.
    pub proposed_by: String,
    /// When the request was recorded.
    pub proposed_at: DateTime<Utc>,
    /// Independent approver's authenticated Nostr public key.
    pub approved_by: Option<String>,
    /// When approval committed.
    pub approved_at: Option<DateTime<Utc>>,
    /// Event committed together with the rename.
    pub executed_event_id: Option<String>,
    /// When execution committed.
    pub executed_at: Option<DateTime<Utc>>,
}

impl Db {
    /// Inspect a request scoped to the community home.
    pub async fn operator_command(
        &self,
        scope: Scope,
        id: Uuid,
    ) -> Result<Option<OperatorCommand>> {
        let community = scope.home_key()?;
        Ok(sqlx::query_as(
            "SELECT * FROM operator_command_requests WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Record a rename proposal. Retrying the same ID, actor and arguments is
    /// idempotent. The scope must be the community home.
    pub async fn propose_operator_rename(
        &self,
        scope: Scope,
        id: Uuid,
        actor: &str,
        rename: &RenameChannel,
    ) -> Result<Option<OperatorCommand>> {
        let community = scope.home_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let record = sqlx::query_as(
            "INSERT INTO operator_command_requests
               (community_id, id, kind, channel_id, expected_name, new_name, proposed_by)
             VALUES ($1, $2, 'rename_channel', $3, $4, $5, $6)
             ON CONFLICT (community_id, id) DO UPDATE SET id = EXCLUDED.id
             WHERE operator_command_requests.kind = EXCLUDED.kind
               AND operator_command_requests.channel_id = EXCLUDED.channel_id
               AND operator_command_requests.expected_name = EXCLUDED.expected_name
               AND operator_command_requests.new_name = EXCLUDED.new_name
               AND operator_command_requests.proposed_by = EXCLUDED.proposed_by
             RETURNING *",
        )
        .bind(community.as_uuid())
        .bind(id)
        .bind(rename.channel_id)
        .bind(&rename.expected_name)
        .bind(&rename.new_name)
        .bind(actor)
        .fetch_optional(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(record)
    }

    /// Bind approval to the exact proposal from a different operator.
    /// The scope must be the community home.
    pub async fn approve_operator_rename(
        &self,
        scope: Scope,
        id: Uuid,
        actor: &str,
        rename: &RenameChannel,
    ) -> Result<Option<OperatorCommand>> {
        let community = scope.home_key()?;
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let record = sqlx::query_as(
            "UPDATE operator_command_requests
             SET approved_by = $3, approved_at = COALESCE(approved_at, now())
             WHERE community_id = $1 AND id = $2 AND kind = 'rename_channel'
               AND proposed_by <> $3 AND (approved_by IS NULL OR approved_by = $3)
               AND channel_id = $4 AND expected_name = $5 AND new_name = $6
             RETURNING *",
        )
        .bind(community.as_uuid())
        .bind(id)
        .bind(actor)
        .bind(rename.channel_id)
        .bind(&rename.expected_name)
        .bind(&rename.new_name)
        .fetch_optional(tx.conn())
        .await?;
        tx.commit().await?;
        Ok(record)
    }
}

/// Consume a channel rename approval in the same transaction as the event
/// and channel update. The caller holds the channel settings row lock.
pub(crate) async fn consume_rename(
    tx: &mut CommunityTx,
    id: Uuid,
    channel_id: Uuid,
    current_name: &str,
    new_name: &str,
    event: &nostr::Event,
) -> Result<()> {
    let community = tx.community();
    let result = sqlx::query(
        "UPDATE operator_command_requests
         SET executed_event_id = $7, executed_at = now()
         WHERE community_id = $1 AND id = $2 AND kind = 'rename_channel'
           AND channel_id = $3 AND expected_name = $4 AND new_name = $5
           AND approved_by = $6 AND executed_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(id)
    .bind(channel_id)
    .bind(current_name)
    .bind(new_name)
    .bind(event.pubkey.to_hex())
    .bind(event.id.to_hex())
    .execute(tx.conn())
    .await?;
    if result.rows_affected() != 1 {
        return Err(DbError::AccessDenied(
            "rename approval is missing, already used, or the channel name has changed".into(),
        ));
    }
    Ok(())
}
