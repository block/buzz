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
//! `definition_hash`, a different creation generation, not enabled, no row).
//! The match is checked again under a lock on the workflow row in the
//! transaction that claims the instant and creates the run
//! ([`start_scheduled_run`]), so an edit that commits between the worker's
//! lookup and its claim cannot fire the old definition. No writer of workflow
//! rows needs to know about the queue, except the one that creates a version,
//! which queues that version's first item ([`upsert_workflow_scheduled`]).

use std::time::Duration;

use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::{require_workflow_parents, row_to_workflow_record, RunCause, WorkflowRecord};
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

/// The creation generation of a workflow row: its `created_at` as a fixed
/// 20-character UTC string. A workflow deleted and recreated under the same id
/// and the same definition has a new generation, so an item queued for the old
/// row never fires the new one. Matches the SQL
/// `to_char(created_at AT TIME ZONE 'UTC', 'YYYYMMDDHH24MISSUS')`.
pub fn schedule_generation(created_at: DateTime<Utc>) -> String {
    created_at.format("%Y%m%d%H%M%S%6f").to_string()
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
    /// The creation generation of the workflow row the item was queued for.
    pub generation: String,
}

impl ScheduleItemTarget {
    /// Read a fire item's payload. `None` when it names no workflow or instant.
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        Some(Self {
            workflow_id: Uuid::parse_str(payload.get("workflow_id")?.as_str()?).ok()?,
            scheduled_for: DateTime::from_timestamp(payload.get("scheduled_for")?.as_i64()?, 0)?,
            definition_hash: hex::decode(payload.get("definition_hash")?.as_str()?).ok()?,
            generation: payload.get("generation")?.as_str()?.to_owned(),
        })
    }
}

/// The dedup key of a fire item: one per workflow generation, definition
/// version and instant, so a repeated write of the same version and the sweep
/// queue one item, while an edit that keeps the next instant still queues its
/// own. The part before the instant is [`dedup_key_prefix`].
fn dedup_key(
    workflow_id: Uuid,
    generation: &str,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> String {
    format!(
        "{}{}",
        dedup_key_prefix(workflow_id, generation, definition_hash),
        scheduled_for.timestamp()
    )
}

/// `{workflow}:{generation}:{version}:`, what every item of one workflow
/// generation and definition version starts with.
fn dedup_key_prefix(workflow_id: Uuid, generation: &str, definition_hash: &[u8]) -> String {
    let version = hex::encode(&definition_hash[..definition_hash.len().min(8)]);
    format!("{workflow_id}:{generation}:{version}:")
}

/// Queue the fire item of `workflow_id` for `scheduled_for` in `tx`, due then
/// (at once when that is past). Returns `false` when an item already holds the
/// key.
pub(crate) async fn enqueue_schedule_in_transaction(
    tx: &mut CommunityTx,
    channel_id: Option<Uuid>,
    workflow_id: Uuid,
    generation: &str,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> Result<bool> {
    let key = dedup_key(workflow_id, generation, definition_hash, scheduled_for);
    let payload = serde_json::json!({
        "workflow_id": workflow_id.to_string(),
        "scheduled_for": scheduled_for.timestamp(),
        "definition_hash": hex::encode(definition_hash),
        "generation": generation,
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
        RETURNING id, enabled, status::text AS status, created_at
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
        let generation = schedule_generation(row.try_get("created_at")?);
        enqueue_schedule_in_transaction(
            &mut tx,
            channel_id,
            id,
            &generation,
            definition_hash,
            first_fire,
        )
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
    generation: &str,
    definition_hash: &[u8],
    scheduled_for: DateTime<Utc>,
) -> Result<bool> {
    let key = dedup_key(workflow_id, generation, definition_hash, scheduled_for);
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
    generation: &str,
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
        generation,
        definition_hash,
        scheduled_for,
    )
    .await?;
    tx.commit().await?;
    Ok(queued)
}

/// Where a page of [`list_unscheduled_workflows`] stopped: the sort key of the
/// last workflow it returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleSweepCursor {
    created_at: DateTime<Utc>,
    community_id: Uuid,
    workflow_id: Uuid,
}

impl ScheduleSweepCursor {
    /// The cursor that resumes after `workflow`.
    pub fn after(workflow: &WorkflowRecord) -> Self {
        Self {
            created_at: workflow.created_at,
            community_id: *workflow.community_id.as_uuid(),
            workflow_id: workflow.id,
        }
    }
}

/// Up to `limit` active, enabled schedule workflows with a channel that have
/// no pending fire item for their current generation and definition version,
/// oldest first by `(created_at, community_id, id)` and strictly after
/// `after`. Workflows that already have an item never take a place in the
/// page, so a large fleet of covered workflows cannot hide an uncovered one.
///
/// Scope: fleet. The repair sweep reads every community's workflows.
pub async fn list_unscheduled_workflows(
    pool: &PgPool,
    after: Option<&ScheduleSweepCursor>,
    limit: i64,
) -> Result<Vec<WorkflowRecord>> {
    // scope-lint: fleet: the repair sweep lists schedule workflows of every community that lack a fire item
    let rows = sqlx::query(
        r#"
        SELECT w.id, w.community_id, w.name, w.owner_pubkey, w.channel_id, w.definition, w.definition_hash,
               w.status::text AS status, w.enabled, w.created_at, w.updated_at
        FROM workflows w
        JOIN communities c ON c.id = w.community_id
        WHERE w.status = 'active'
          AND w.enabled = TRUE
          AND w.channel_id IS NOT NULL
          AND w.definition->'trigger'->>'on' = 'schedule'
          AND c.archived_at IS NULL
          AND ($1::timestamptz IS NULL
               OR (w.created_at, w.community_id, w.id) > ($1, $2::uuid, $3::uuid))
          AND NOT EXISTS (
              SELECT 1 FROM outbox o
              WHERE o.community_id = w.community_id
                AND o.channel_id = w.channel_id
                AND o.kind = $4
                AND o.state = 'pending'
                AND o.dedup_key LIKE w.id::text
                    || ':' || to_char(w.created_at AT TIME ZONE 'UTC', 'YYYYMMDDHH24MISSUS')
                    || ':' || encode(substring(w.definition_hash FROM 1 FOR 8), 'hex')
                    || ':%'
          )
        ORDER BY w.created_at, w.community_id, w.id
        LIMIT $5
        "#,
    )
    .bind(after.map(|c| c.created_at))
    .bind(after.map(|c| c.community_id))
    .bind(after.map(|c| c.workflow_id))
    .bind(WORKFLOW_SCHEDULE_KIND)
    .bind(limit.clamp(1, super::LIST_MAX_LIMIT))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_workflow_record).collect()
}

/// The fire of one schedule instant, as the worker asks for it.
#[derive(Debug, Clone)]
pub struct ScheduledRunRequest<'a> {
    /// The workflow to fire.
    pub workflow_id: Uuid,
    /// The instant being fired: the key of its claim.
    pub scheduled_for: DateTime<Utc>,
    /// The definition version the worker validated.
    pub definition_hash: &'a [u8],
    /// The creation generation ([`schedule_generation`]) the worker validated.
    pub generation: &'a str,
    /// The owner the worker checked the authority of.
    pub owner_pubkey: &'a [u8],
    /// The channel the worker checked the authority in.
    pub channel_id: Uuid,
    /// The trigger context stored with the run.
    pub trigger_context: &'a serde_json::Value,
}

/// What [`start_scheduled_run`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledRunStart {
    /// The workflow row no longer is what the worker validated (deleted and
    /// recreated, edited, disabled, moved). Nothing was written. The row's
    /// current version has its own item.
    Stale,
    /// Another relay or an earlier attempt already holds the claim.
    AlreadyClaimed,
    /// The claim was taken and this run was created, together.
    Started(Uuid),
}

/// Claim the fire of `request.scheduled_for` and create its run, in one
/// transaction that holds a share lock on the workflow row.
///
/// The lock keeps an edit, disable or delete of the row from committing in
/// between: the row is read under it and must still be active, enabled, in the
/// request's channel with its owner, at the request's definition version and
/// creation generation, or nothing is written and the result is
/// [`ScheduledRunStart::Stale`]. The claim and the run commit together, so a
/// failure never leaves a claimed instant without a run; the worker retries it.
pub async fn start_scheduled_run(
    pool: &PgPool,
    community_id: CommunityId,
    request: &ScheduledRunRequest<'_>,
) -> Result<ScheduledRunStart> {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community_id,
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let row = sqlx::query(
        r#"
        SELECT definition_hash, owner_pubkey, channel_id, enabled, status::text AS status,
               created_at
        FROM workflows
        WHERE community_id = $1 AND id = $2
        FOR SHARE
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(request.workflow_id)
    .fetch_optional(tx.conn())
    .await?;
    let Some(row) = row else {
        return Ok(ScheduledRunStart::Stale);
    };
    let still_current = row.try_get::<Vec<u8>, _>("definition_hash")? == request.definition_hash
        && row.try_get::<Vec<u8>, _>("owner_pubkey")? == request.owner_pubkey
        && row.try_get::<Option<Uuid>, _>("channel_id")? == Some(request.channel_id)
        && row.try_get::<bool, _>("enabled")?
        && row.try_get::<String, _>("status")? == "active"
        && schedule_generation(row.try_get("created_at")?) == request.generation;
    if !still_current {
        return Ok(ScheduledRunStart::Stale);
    }
    let claimed = sqlx::query(
        r#"
        INSERT INTO scheduled_workflow_fires (community_id, workflow_id, scheduled_for, channel_id)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (community_id, workflow_id, scheduled_for) DO NOTHING
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(request.workflow_id)
    .bind(request.scheduled_for)
    .bind(request.channel_id)
    .execute(tx.conn())
    .await?
    .rows_affected();
    if claimed == 0 {
        return Ok(ScheduledRunStart::AlreadyClaimed);
    }
    let run_id = buzz_core::new_row_id();
    let cause = RunCause::Schedule;
    sqlx::query(
        r#"
        INSERT INTO workflow_runs
            (community_id, id, workflow_id, status, trigger_event_id, current_step, execution_trace,
             trigger_context, cause_source, cause_pubkey, channel_id)
        VALUES ($1, $2, $3, 'pending', NULL, 0, '[]', $4, $5, $6, $7)
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(run_id)
    .bind(request.workflow_id)
    .bind(request.trigger_context)
    .bind(cause.source())
    .bind(cause.pubkey())
    .bind(request.channel_id)
    .execute(tx.conn())
    .await?;
    sqlx::query(
        "UPDATE scheduled_workflow_fires SET workflow_run_id = $4 \
         WHERE community_id = $1 AND workflow_id = $2 AND scheduled_for = $3",
    )
    .bind(community_id.as_uuid())
    .bind(request.workflow_id)
    .bind(request.scheduled_for)
    .bind(run_id)
    .execute(tx.conn())
    .await?;
    tx.commit().await?;
    Ok(ScheduledRunStart::Started(run_id))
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
        generation: &str,
        definition_hash: &[u8],
        scheduled_for: DateTime<Utc>,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        schedule_item_exists(
            &self.pool,
            community_id,
            channel_id,
            workflow_id,
            generation,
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
        generation: &str,
        definition_hash: &[u8],
        scheduled_for: DateTime<Utc>,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        enqueue_workflow_schedule(
            &self.pool,
            community_id,
            channel_id,
            workflow_id,
            generation,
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

    /// Active, enabled schedule workflows with a channel and no pending fire
    /// item for their current version, after `after`, at most `limit`.
    ///
    /// Scope: [`Scope::Fleet`]. The repair sweep reads every community.
    #[datastore_span(name = "list_unscheduled_workflows", system = "postgresql")]
    pub async fn list_unscheduled_workflows(
        &self,
        scope: Scope,
        after: Option<&ScheduleSweepCursor>,
        limit: i64,
    ) -> Result<Vec<WorkflowRecord>> {
        scope.fleet_key()?;
        list_unscheduled_workflows(&self.pool, after, limit).await
    }

    /// Claim a schedule instant and create its run in one transaction, if the
    /// workflow still is the version and generation the request names.
    ///
    /// Scope: any community scope (lookup by workflow id).
    #[datastore_span(name = "start_scheduled_run", system = "postgresql")]
    pub async fn start_scheduled_run(
        &self,
        scope: Scope,
        request: &ScheduledRunRequest<'_>,
    ) -> Result<ScheduledRunStart> {
        let community_id = scope.community_key()?;
        start_scheduled_run(&self.pool, community_id, request).await
    }
}
