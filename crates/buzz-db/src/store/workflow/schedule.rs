//! The due queue of schedule-triggered workflows.
//!
//! A workflow whose trigger is `schedule` (cron or interval) has one
//! [`WORKFLOW_SCHEDULE_KIND`] item in the generic outbox ([`crate::outbox`])
//! per definition version and fire instant, due at that instant. A worker on
//! the item's shard resolves it to the live workflow with
//! [`Db::get_schedule_workflow`], fires it once it wins
//! [`Db::claim_scheduled_workflow_fire`], and queues the item of the next
//! instant. The caller computes instants (the cron and interval math lives in
//! the workflow engine); this module only stores them.
//!
//! Items are never edited. A workflow that was edited, disabled or deleted
//! leaves its old items behind, and the worker finishes each of them without
//! firing when it no longer matches the live row (a different
//! `definition_hash`, not enabled, no row). No writer of workflow rows needs to
//! know about the queue, except the one that creates a version, which queues
//! that version's first item ([`upsert_workflow_scheduled`]).

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::{require_workflow_parents, row_to_workflow_record, WorkflowRecord};
use crate::error::{DbError, Result};
use crate::outbox::{self, NewOutboxItem};
use crate::{CommunityTx, Db, Scope, HOME_CHANNEL_ID};

/// The outbox kind of a scheduled workflow's fire item.
pub const WORKFLOW_SCHEDULE_KIND: &str = "workflow.schedule";

/// Claims the worker may spend on one fire item. A fire is claimed once per
/// instant in `scheduled_workflow_fires`, so a retry never fires twice; the
/// cap only bounds a handler that keeps failing before the claim.
pub const WORKFLOW_SCHEDULE_MAX_ATTEMPTS: i32 = 50;

/// A scheduled workflow, and whether its community is archived.
#[derive(Debug, Clone)]
pub struct ScheduleWorkflow {
    /// The workflow row.
    pub workflow: WorkflowRecord,
    /// Whether the workflow's community is archived. Nothing fires there.
    pub community_archived: bool,
}

/// What a fire item's payload names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleItemTarget {
    /// The workflow to fire.
    pub workflow_id: Uuid,
    /// The instant this item fires, the `scheduled_for` of its claim.
    pub scheduled_for: DateTime<Utc>,
    /// The definition version the item was queued for.
    pub definition_hash: Vec<u8>,
}

impl ScheduleItemTarget {
    /// Read a fire item's payload. `None` when it names no workflow or instant.
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        Some(Self {
            workflow_id: Uuid::parse_str(payload.get("workflow_id")?.as_str()?).ok()?,
            scheduled_for: DateTime::from_timestamp(payload.get("scheduled_for")?.as_i64()?, 0)?,
            definition_hash: hex::decode(payload.get("definition_hash")?.as_str()?).ok()?,
        })
    }
}

/// The dedup key of a fire item: one per workflow, definition version and
/// instant, so a repeated write of the same version and the sweep queue one
/// item, while an edit that keeps the next instant still queues its own.
fn dedup_key(workflow_id: Uuid, definition_hash: &[u8], scheduled_for: DateTime<Utc>) -> String {
    let version = hex::encode(&definition_hash[..definition_hash.len().min(8)]);
    format!("{workflow_id}:{version}:{}", scheduled_for.timestamp())
}

/// Queue the fire item of `workflow_id` for `scheduled_for` in `tx`, due then
/// (at once when that is past). Returns `false` when an item already holds the
/// key.
pub(crate) async fn enqueue_schedule_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Option<Uuid>,
    workflow_id: Uuid,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> Result<bool> {
    let key = dedup_key(workflow_id, definition_hash, scheduled_for);
    let payload = serde_json::json!({
        "workflow_id": workflow_id.to_string(),
        "scheduled_for": scheduled_for.timestamp(),
        "definition_hash": hex::encode(definition_hash),
    });
    let run_after = u64::try_from((scheduled_for - Utc::now()).num_seconds().max(0)).unwrap_or(0);
    outbox::enqueue_in_transaction(
        tx,
        &NewOutboxItem {
            channel_id,
            kind: WORKFLOW_SCHEDULE_KIND,
            dedup_key: Some(&key),
            payload: &payload,
            max_attempts: WORKFLOW_SCHEDULE_MAX_ATTEMPTS,
            run_after: Duration::from_secs(run_after),
            expires_after: None,
        },
    )
    .await
}

/// [`super::upsert_workflow`], and when `first_fire` is set and the stored
/// row is active and enabled, queue the fire item of that instant for the
/// stored definition in the same transaction. The caller computes `first_fire`
/// from the definition it writes; `None` for a workflow with no schedule.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_workflow_scheduled(
    pool: &PgPool,
    community_id: CommunityId,
    id: Uuid,
    channel_id: Option<Uuid>,
    owner_pubkey: &[u8],
    name: &str,
    definition_json: &str,
    definition_hash: &[u8],
    first_fire: Option<DateTime<Utc>>,
) -> Result<()> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    require_workflow_parents(tx.conn(), community_id, owner_pubkey, channel_id).await?;
    let row = sqlx::query(
        r#"
        INSERT INTO workflows
            (community_id, id, name, owner_pubkey, channel_id, definition, definition_hash, status, enabled)
        VALUES ($1, $2, $3, $4, $5, $6::jsonb, $7, 'active', TRUE)
        ON CONFLICT (community_id, id) DO UPDATE
        SET name = EXCLUDED.name,
            definition = EXCLUDED.definition,
            definition_hash = EXCLUDED.definition_hash,
            updated_at = NOW()
        WHERE workflows.owner_pubkey = EXCLUDED.owner_pubkey
          AND workflows.channel_id IS NOT DISTINCT FROM EXCLUDED.channel_id
        RETURNING id, enabled, status::text AS status
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(id)
    .bind(name)
    .bind(owner_pubkey)
    .bind(channel_id)
    .bind(definition_json)
    .bind(definition_hash)
    .fetch_optional(tx.conn())
    .await?;
    let Some(row) = row else {
        return Err(DbError::AccessDenied(format!(
            "workflow {id} belongs to a different owner or channel"
        )));
    };
    let live =
        row.try_get::<bool, _>("enabled")? && row.try_get::<String, _>("status")? == "active";
    if let (true, Some(first_fire)) = (live, first_fire) {
        enqueue_schedule_in_transaction(&mut tx, channel_id, id, definition_hash, first_fire)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The workflow `workflow_id` with its community's archived flag, or `None`
/// when it does not exist in the community.
pub async fn get_schedule_workflow(
    pool: &PgPool,
    community_id: CommunityId,
    workflow_id: Uuid,
) -> Result<Option<ScheduleWorkflow>> {
    let row = sqlx::query(
        r#"
        SELECT w.id, w.community_id, w.name, w.owner_pubkey, w.channel_id, w.definition,
               w.definition_hash, w.status::text AS status, w.enabled, w.created_at,
               w.updated_at, c.archived_at IS NOT NULL AS archived
        FROM workflows w
        JOIN communities c ON c.id = w.community_id
        WHERE w.community_id = $1 AND w.id = $2
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(workflow_id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let community_archived = row.try_get("archived")?;
        Ok(ScheduleWorkflow {
            workflow: row_to_workflow_record(row)?,
            community_archived,
        })
    })
    .transpose()
}

/// Whether an item for this workflow, definition version and instant is
/// queued or recorded (any state).
pub async fn schedule_item_exists(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    workflow_id: Uuid,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> Result<bool> {
    let key = dedup_key(workflow_id, definition_hash, scheduled_for);
    Ok(sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM outbox WHERE community_id = $1 AND channel_id = $2 AND kind = $3 \
         AND dedup_key = $4",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id.unwrap_or(HOME_CHANNEL_ID))
    .bind(WORKFLOW_SCHEDULE_KIND)
    .bind(key)
    .fetch_optional(pool)
    .await?
    .is_some())
}

/// Queue the fire item of `workflow_id` for `scheduled_for`. Returns `false`
/// when an item already holds the key.
pub async fn enqueue_workflow_schedule(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    workflow_id: Uuid,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> Result<bool> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let queued = enqueue_schedule_in_transaction(
        &mut tx,
        channel_id,
        workflow_id,
        definition_hash,
        scheduled_for,
    )
    .await?;
    tx.commit().await?;
    Ok(queued)
}

/// Delete the claims of `workflow_id` made before `older_than`. The claims of
/// one workflow are pruned when it fires, so no scan of every community is
/// needed. Returns how many were deleted.
pub async fn prune_workflow_fires(
    pool: &PgPool,
    community_id: CommunityId,
    workflow_id: Uuid,
    older_than: DateTime<Utc>,
) -> Result<u64> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::Maintenance,
    )
    .await?;
    let deleted = sqlx::query(
        "DELETE FROM scheduled_workflow_fires \
         WHERE community_id = $1 AND workflow_id = $2 AND scheduled_for < $3",
    )
    .bind(community_id.as_uuid())
    .bind(workflow_id)
    .bind(older_than)
    .execute(tx.conn())
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(deleted)
}

impl Db {
    /// [`Db::upsert_workflow`], and when `first_fire` is set, queue that
    /// instant's fire item in the same transaction if the stored workflow is
    /// active and enabled.
    ///
    /// Scope: [`Scope::Channel`] for a workflow bound to a channel, or
    /// [`Scope::Home`] for a workflow with no channel. A cross-scope read, as
    /// [`Db::upsert_workflow`] is.
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(name = "upsert_workflow_scheduled", system = "postgresql")]
    pub async fn upsert_workflow_scheduled(
        &self,
        scope: Scope,
        id: Uuid,
        owner_pubkey: &[u8],
        name: &str,
        definition_json: &str,
        definition_hash: &[u8],
        first_fire: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        upsert_workflow_scheduled(
            &self.pool,
            community_id,
            id,
            channel_id,
            owner_pubkey,
            name,
            definition_json,
            definition_hash,
            first_fire,
        )
        .await
    }

    /// The workflow with its community's archived flag, or `None` when the
    /// community has no such workflow.
    ///
    /// Scope: any community scope (lookup by workflow id).
    #[datastore_span(name = "get_schedule_workflow", system = "postgresql")]
    pub async fn get_schedule_workflow(
        &self,
        scope: Scope,
        workflow_id: Uuid,
    ) -> Result<Option<ScheduleWorkflow>> {
        let community_id = scope.community_key()?;
        get_schedule_workflow(&self.pool, community_id, workflow_id).await
    }

    /// Whether a fire item of this workflow version and instant exists.
    ///
    /// Scope: [`Scope::Channel`] for a workflow with a channel, else
    /// [`Scope::Home`].
    #[datastore_span(name = "schedule_item_exists", system = "postgresql")]
    pub async fn schedule_item_exists(
        &self,
        scope: Scope,
        workflow_id: Uuid,
        definition_hash: &[u8],
        scheduled_for: DateTime<Utc>,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        schedule_item_exists(
            &self.pool,
            community_id,
            channel_id,
            workflow_id,
            definition_hash,
            scheduled_for,
        )
        .await
    }

    /// Queue a fire item for `scheduled_for`. Returns `false` when one
    /// already exists.
    ///
    /// Scope: [`Scope::Channel`] for a workflow with a channel, else
    /// [`Scope::Home`].
    #[datastore_span(name = "enqueue_workflow_schedule", system = "postgresql")]
    pub async fn enqueue_workflow_schedule(
        &self,
        scope: Scope,
        workflow_id: Uuid,
        definition_hash: &[u8],
        scheduled_for: DateTime<Utc>,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        enqueue_workflow_schedule(
            &self.pool,
            community_id,
            channel_id,
            workflow_id,
            definition_hash,
            scheduled_for,
        )
        .await
    }

    /// Delete a workflow's fire claims made before `older_than`.
    ///
    /// Scope: any community scope (lookup by workflow id).
    #[datastore_span(name = "prune_workflow_fires", system = "postgresql")]
    pub async fn prune_workflow_fires(
        &self,
        scope: Scope,
        workflow_id: Uuid,
        older_than: DateTime<Utc>,
    ) -> Result<u64> {
        let community_id = scope.community_key()?;
        prune_workflow_fires(&self.pool, community_id, workflow_id, older_than).await
    }
}
