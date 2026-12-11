//! Execution of an internally generated plan, never an imported JSON manifest.
use super::*;
use crate::entity_deletion::EntityLease;

impl UserDeletionStore {
    /// Shared entry point for direct commands and workflow content cleanup.
    ///
    /// Read-only mode prints the plan. Delete mode commits bounded batches;
    /// when a workflow lease and stage ID are supplied, each batch also checks
    /// the existing request ownership and approved scope. Reruns select remaining rows.
    pub async fn run_message_batches(
        &self,
        options: &ContentBatchOptions,
        mode: crate::user_deletion::ExecutionMode,
        stage: Option<(&EntityLease, Uuid)>,
        writer: &mut impl Write,
    ) -> Result<ContentBatchSummary> {
        match mode {
            crate::user_deletion::ExecutionMode::ReadOnly => {
                self.preview_message_batches(options, writer).await
            }
            crate::user_deletion::ExecutionMode::Delete => {
                self.execute_message_batches(options, writer, stage).await
            }
        }
    }

    async fn execute_message_batches(
        &self,
        options: &ContentBatchOptions,
        writer: &mut impl Write,
        stage: Option<(&EntityLease, Uuid)>,
    ) -> Result<ContentBatchSummary> {
        // A private one-connection pool pins the temporary worklist's session
        // while allowing each batch to own an admitted transaction. It never
        // returns temporary tables or session settings to the serving pool.
        let session = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_with((*self.pool.connect_options()).clone())
            .await?;
        let result = execute_session(&session, options, writer, stage).await;
        session.close().await;
        result
    }
}

async fn execute_session(
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
    writer: &mut impl Write,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<ContentBatchSummary> {
    let mut plan = prepare_session(session, options).await?;
    plan.start["record"] = json!("delete_start");
    plan.start["read_only"] = json!(false);
    plan.start["execution"] =
        json!("print each batch, commit, then print batch_committed; rerun after interruption");
    line(writer, &plan.start)?;
    for batch in &plan.batches {
        execute_owned_batch(session, options, &plan.start, batch, writer, stage).await?;
    }
    forget_stale_previews(session, options, &plan.start, stage).await?;
    grouped::verify_remaining(&mut *session.acquire().await?, options, &plan.start).await?;
    plan.summary.record = "delete_complete";
    line(writer, &plan.summary)?;
    Ok(plan.summary)
}

/// Plan the run on the session's one connection and load the plan into its
/// temporary worklist, in one repeatable-read snapshot.
pub(super) async fn prepare_session(
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
) -> Result<Plan> {
    let mut planning = session.begin().await?;
    sqlx::query("SET LOCAL statement_timeout='30s'")
        .execute(&mut *planning)
        .await?;
    sqlx::query("SET LOCAL lock_timeout='3s'")
        .execute(&mut *planning)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *planning)
        .await?;
    // Selection, retention and fingerprints share one snapshot. The temporary
    // worklist belongs to this detached session and disappears on disconnect.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *planning)
        .await?;
    let plan = plan(&mut planning, options, &mut std::io::sink(), true).await?;
    if plan.summary.warnings != 0 {
        return Err(invalid("selected records have active-work warnings; nothing deleted; inspect --read-only output"));
    }
    grouped::prepare(&mut planning, options.community, &plan).await?;
    planning.commit().await?;
    Ok(plan)
}

pub(super) fn items(batch: &Value) -> Result<&Vec<Value>> {
    batch["items"]
        .as_array()
        .ok_or_else(|| invalid("invalid internal batch"))
}

// SQL identifiers and key expressions are exclusively from this static list.
// JSON keys are bound parameters, never interpolated SQL or caller input.
pub(super) fn selection(item: &Value) -> Result<(&'static str, &'static str)> {
    Ok(match item["table"].as_str() {
        Some("events") => ("events", "id=decode($2->>'id','hex') AND created_at=($2->>'created_at')::timestamptz"),
        Some("reactions") => ("reactions", "event_id=decode($2->>'event_id','hex') AND event_created_at=($2->>'event_created_at')::timestamptz AND pubkey=decode($2->>'pubkey','hex') AND emoji=$2->>'emoji'"),
        Some("event_mentions") => ("event_mentions", "event_id=decode($2->>'event_id','hex') AND pubkey_hex=$2->>'pubkey_hex'"),
        Some("push_match_queue") => ("push_match_queue", "event_id=decode($2->>'event_id','hex')"),
        Some("push_wake_outbox") => ("push_wake_outbox", "id=($2->>'id')::uuid"),
        Some("operator_listener_outbox") => ("operator_listener_outbox", "id=($2->>'id')::uuid"),
        Some("workflows") => ("workflows", "id=($2->>'id')::uuid"),
        Some("workflow_runs") => ("workflow_runs", "id=($2->>'id')::uuid"),
        Some("workflow_approvals") => ("workflow_approvals", "token=decode($2->>'token','hex')"),
        Some("scheduled_workflow_fires") => ("scheduled_workflow_fires", "workflow_id=($2->>'workflow_id')::uuid AND scheduled_for=($2->>'scheduled_for')::timestamptz"),
        Some("push_leases") => ("push_leases", "author=decode($2->>'author','hex') AND installation_id=$2->>'installation_id'"),
        Some("scheduled_sends") => ("scheduled_sends", "author=decode($2->>'author','hex') AND schedule_id=$2->>'schedule_id'"),
        _ => return Err(invalid("unknown internal batch table")),
    })
}

pub(super) async fn execute_owned_batch(
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    batch: &Value,
    writer: &mut impl Write,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<()> {
    // A blocked or failed output must never hold a community write lock.
    line(writer, batch)?;
    let mut tx = admitted(session, options, start, stage).await?;
    grouped::execute(&mut tx, batch).await?;
    if let Some((lease, _)) = stage {
        crate::store::entity_deletion::lock_owned(tx.conn(), lease).await?;
    }
    tx.commit().await?;
    line(
        writer,
        &json!({"record":"batch_committed", "number":batch["number"], "items":items(batch)?.len()}),
    )?;
    Ok(())
}

/// Clear the cached previews that still name a target once every batch has
/// committed (see [`grouped::stale_previews`]), so a row that slipped past a
/// batch does not keep every rerun refusing. Found without the lock; only a
/// run that finds some takes it, admitted like a batch.
async fn forget_stale_previews(
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<()> {
    let targets = grouped::targets(start)?;
    let stale =
        grouped::stale_previews(&mut *session.acquire().await?, options.community, &targets)
            .await?;
    if stale.is_empty() {
        return Ok(());
    }
    let mut tx = admitted(session, options, start, stage).await?;
    grouped::forget_stale_previews(tx.conn(), options.community, &targets, &stale).await?;
    if let Some((lease, _)) = stage {
        crate::store::entity_deletion::lock_owned(tx.conn(), lease).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Begin a transaction holding the community's exclusive deletion lock,
/// with the plan's ownership and any stage's approved scope rechecked, and
/// admit it for the community's writes.
async fn admitted(
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<crate::CommunityTx> {
    let community = options.community;
    let mut tx = session.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout='3s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout='3s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    // Serving writers no longer take the shared form of this lock, so it
    // excludes only other holders of the exclusive form. Replies and reactions
    // do not depend on it: their writers lock the event they name
    // `FOR KEY SHARE` and the batch locks it `FOR UPDATE` (`grouped::execute`),
    // which `parent_locks_postgres_tests` proves with this lock bypassed. Keep
    // the exclusive section short: at most one bounded batch, never the whole
    // run. The lock still orders the outbox check below against an indexer's
    // first read. The community admission follows (`CommunityTx::admit` below).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(crate::deletion::community_deletion_lock_key(
            crate::CommunityId::from_uuid(community),
        ))
        .execute(&mut *tx)
        .await?;
    // This runs outside the relay (`buzz-admin user-deletions`), where nothing
    // else turns the outbox on. An indexer marks the database before it reads
    // any message, then waits (`SearchOutboxStore::first_read_barrier`) until
    // every transaction that began before the mark has ended, this one
    // included, so a batch that decided "off" here commits before the first
    // read of the events it changes.
    crate::search_outbox::enable_if_indexed(&mut tx).await?;
    #[cfg(any(test, feature = "test-support"))]
    crate::search_outbox::test_hooks::pause_after_enablement_check().await;
    ownership::recheck(&mut tx, options, start).await?;
    if let Some((lease, stage_id)) = stage {
        let request = crate::store::entity_deletion::lock_owned(&mut tx, lease).await?;
        crate::store::entity_deletion::validate_approved_inventory(&mut tx, &request).await?;
        let expected = crate::user_deletion::UserDeletionInventory::read(&request)?
            .non_owner_inputs(&request.target, Some(community))?;
        let inputs: Option<Value> = sqlx::query_scalar("SELECT metadata_json->'inputs' FROM entity_deletion_stage_history WHERE id=$1 AND request_id=$2 AND stage='purge_content' AND target_community_id=$3 AND is_current AND status='running' FOR UPDATE")
            .bind(stage_id).bind(lease.request_id).bind(community).fetch_optional(&mut *tx).await?;
        if request.target != normalize_user_deletion_pubkey(&options.pubkey)?
            || inputs.as_ref() != Some(&expected)
        {
            return Err(invalid("content stage differs from approved scope"));
        }
    }
    crate::CommunityTx::admit(
        tx,
        &crate::deletion::DeletionStore::new(session.clone()),
        crate::WriteScope::Community(crate::CommunityId::from_uuid(community)),
    )
    .await
}
