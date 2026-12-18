//! Execution of an internally generated plan, never an imported JSON manifest.
//!
//! # Time limits
//!
//! Work that holds no community lock (planning, the stale-preview scan and
//! the final verification) gets [`UNLOCKED_STATEMENT_TIMEOUT`] per statement:
//! nobody else waits on it. Work that holds the exclusive community deletion
//! lock (each batch and each stale-preview chunk) blocks every writer in the
//! community, so it gets [`LOCKED_STATEMENT_TIMEOUT`] per statement and, in
//! total, `LOCKED_HOLD_BUDGET` from taking the lock to the start of commit.
//! A per-statement limit alone does not bound how long a transaction of many
//! statements holds the lock. Exceeding either rolls the transaction back;
//! committed batches stay committed and a rerun plans only what is left.
use super::*;
use crate::entity_deletion::EntityLease;
use crate::store::user_deletion::{
    exceeded_hold_budget, within_hold_budget, HeldLock, LOCKED_STATEMENT_TIMEOUT,
};
use std::time::Instant;

/// Statement timeout for work that holds no community lock.
pub(super) const UNLOCKED_STATEMENT_TIMEOUT: &str = "30s";
/// What to do when a batch or stale-preview chunk runs out of hold budget.
const SMALLER_BATCH: &str = "rerun with a smaller --batch-size";
/// Lock wait limit for every transaction here.
pub(super) const LOCK_TIMEOUT: &str = "3s";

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
        let result = execute_session(&session, &self.pool, options, writer, stage).await;
        session.close().await;
        result
    }
}

/// `pool` is the serving pool: it ends the session's connection if a batch
/// runs out of hold budget (see [`within_hold_budget`]).
async fn execute_session(
    session: &sqlx::PgPool,
    pool: &sqlx::PgPool,
    options: &ContentBatchOptions,
    writer: &mut impl Write,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<ContentBatchSummary> {
    let started = Instant::now();
    let result = prepare_session(session, options).await;
    let mut plan = failed(writer, "planning", None, started, result)?;
    plan.start["record"] = json!("delete_start");
    plan.start["read_only"] = json!(false);
    plan.start["execution"] =
        json!("print each batch, commit, then print batch_committed; rerun after interruption");
    line(writer, &plan.start)?;
    for batch in &plan.batches {
        let started = Instant::now();
        let result =
            execute_owned_batch(session, pool, options, &plan.start, batch, writer, stage).await;
        failed(writer, "batch", Some(batch), started, result)?;
    }
    let started = Instant::now();
    let result = forget_stale_previews(session, pool, options, &plan.start, stage).await;
    failed(writer, "stale_previews", None, started, result)?;
    let started = Instant::now();
    let result = async {
        let mut tx = unlocked(session).await?;
        grouped::verify_remaining(&mut tx, options, &plan.start).await?;
        tx.rollback().await?;
        Ok(())
    }
    .await;
    failed(writer, "verify_remaining", None, started, result)?;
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
    // Selection, retention and fingerprints share one snapshot. The temporary
    // worklist belongs to this detached session and disappears on disconnect.
    // The isolation level must come first: `limits` runs a SELECT.
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *planning)
        .await?;
    limits(&mut planning, UNLOCKED_STATEMENT_TIMEOUT).await?;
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
// It is also the table list content cleanup declares to the table registry.
pub(super) const SELECTIONS: &[(&str, &str)] = &[
    ("events", "id=decode($2->>'id','hex') AND created_at=($2->>'created_at')::timestamptz"),
    ("reactions", "event_id=decode($2->>'event_id','hex') AND event_created_at=($2->>'event_created_at')::timestamptz AND pubkey=decode($2->>'pubkey','hex') AND emoji=$2->>'emoji'"),
    ("event_mentions", "event_id=decode($2->>'event_id','hex') AND pubkey_hex=$2->>'pubkey_hex'"),
    ("push_match_queue", "event_id=decode($2->>'event_id','hex')"),
    ("push_wake_outbox", "id=($2->>'id')::uuid"),
    ("operator_listener_outbox", "id=($2->>'id')::uuid"),
    ("workflows", "id=($2->>'id')::uuid"),
    ("workflow_runs", "id=($2->>'id')::uuid"),
    ("workflow_approvals", "token=decode($2->>'token','hex')"),
    ("scheduled_workflow_fires", "workflow_id=($2->>'workflow_id')::uuid AND scheduled_for=($2->>'scheduled_for')::timestamptz"),
    ("push_leases", "author=decode($2->>'author','hex') AND installation_id=$2->>'installation_id'"),
    ("scheduled_sends", "author=decode($2->>'author','hex') AND schedule_id=$2->>'schedule_id'"),
];

pub(super) fn selection(item: &Value) -> Result<(&'static str, &'static str)> {
    let table = item["table"].as_str();
    SELECTIONS
        .iter()
        .copied()
        .find(|(name, _)| Some(*name) == table)
        .ok_or_else(|| invalid("unknown internal batch table"))
}

pub(super) async fn execute_owned_batch(
    session: &sqlx::PgPool,
    pool: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    batch: &Value,
    writer: &mut impl Write,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<()> {
    // A blocked or failed output must never hold a community write lock.
    line(writer, batch)?;
    let (raw, held) = lock_community(session, options.community).await?;
    let tx = within_hold_budget(held, pool, SMALLER_BATCH, async {
        let mut tx = admit_locked(raw, session, options, start, stage).await?;
        grouped::execute(&mut tx, batch).await?;
        if let Some((lease, _)) = stage {
            crate::store::entity_deletion::lock_owned(tx.conn(), lease).await?;
        }
        Ok(tx)
    })
    .await?;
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
    pool: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<()> {
    let targets = grouped::targets(start)?;
    let stale = {
        let mut tx = unlocked(session).await?;
        let stale = grouped::stale_previews(&mut tx, options.community, &targets).await?;
        tx.rollback().await?;
        stale
    };
    // The scan can find far more rows than a batch holds; clear them in
    // chunks of the batch size, one locked transaction each, so no chunk
    // holds the lock longer than a batch would.
    for chunk in stale.chunks(usize::from(options.batch_size)) {
        let (raw, held) = lock_community(session, options.community).await?;
        let tx = within_hold_budget(held, pool, SMALLER_BATCH, async {
            let mut tx = admit_locked(raw, session, options, start, stage).await?;
            grouped::forget_stale_previews(tx.conn(), options.community, &targets, &chunk).await?;
            if let Some((lease, _)) = stage {
                crate::store::entity_deletion::lock_owned(tx.conn(), lease).await?;
            }
            Ok(tx)
        })
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

/// Set this transaction's statement and lock-wait limits and time zone.
/// This is a SELECT, so it takes the transaction's snapshot: set the
/// isolation level before calling it.
async fn limits(conn: &mut PgConnection, statement_timeout: &str) -> Result<()> {
    sqlx::query(
        "SELECT set_config('statement_timeout',$1,true), set_config('lock_timeout',$2,true),
            set_config('TimeZone','UTC',true)",
    )
    .bind(statement_timeout)
    .bind(LOCK_TIMEOUT)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// A read-only transaction on the private session for work that holds no
/// community lock. The session's planning limits ended with its commit, so
/// these are set again rather than left to the connection's defaults.
async fn unlocked(session: &sqlx::PgPool) -> Result<sqlx::Transaction<'static, sqlx::Postgres>> {
    let mut tx = session.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED, READ ONLY")
        .execute(&mut *tx)
        .await?;
    limits(&mut tx, UNLOCKED_STATEMENT_TIMEOUT).await?;
    Ok(tx)
}

/// Record a failed phase as a JSON line, without row content, and pass the
/// result through. The error itself names the cause but not which phase or
/// batch it came from, nor how long it ran.
fn failed<T>(
    writer: &mut impl Write,
    phase: &str,
    batch: Option<&Value>,
    started: Instant,
    result: Result<T>,
) -> Result<T> {
    if let Err(error) = &result {
        line(
            writer,
            &json!({
                "record": "phase_failed", "phase": phase,
                "batch": batch.map(|b| &b["number"]),
                "items": batch.and_then(|b| b["items"].as_array()).map(Vec::len),
                "tables": batch.and_then(|b| batch_tables(b).ok()),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "error_kind": error.kind(),
                "cause": cause(error),
            }),
        )?;
    }
    result
}

/// Which limit a failure hit, if it hit one.
fn cause(error: &DbError) -> Option<&'static str> {
    if exceeded_hold_budget(error) {
        Some("hold_budget")
    } else if error.is_statement_cancelled() {
        Some("statement_timeout")
    } else if error.is_lock_timeout() {
        Some("lock_timeout")
    } else {
        None
    }
}

/// The tables a batch writes, in order, without any row keys.
fn batch_tables(batch: &Value) -> Result<Vec<&str>> {
    let mut tables: Vec<&str> = Vec::new();
    for item in items(batch)? {
        if let Some(table) = item["table"].as_str() {
            if !tables.contains(&table) {
                tables.push(table);
            }
        }
    }
    Ok(tables)
}

/// Begin a transaction on the private session and take the community's
/// exclusive deletion lock. The returned lock records when it was granted,
/// which starts the hold budget.
async fn lock_community(
    session: &sqlx::PgPool,
    community: Uuid,
) -> Result<(sqlx::Transaction<'static, sqlx::Postgres>, HeldLock)> {
    let mut tx = session.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    limits(&mut tx, LOCKED_STATEMENT_TIMEOUT).await?;
    // Serving writers hold the shared form of this lock, so taking it
    // exclusive keeps every writer out of the community while the batch runs:
    // that is the exclusion in force today. Keep the section short: at most one
    // bounded batch, never the whole run. The batch does not depend on it for
    // replies and reactions: their writers lock the event they name
    // `FOR KEY SHARE` and the batch locks it `FOR UPDATE` (`grouped::execute`),
    // which `parent_locks_postgres_tests` proves with this lock bypassed. The
    // lock still orders the outbox check in `admit_locked` against an
    // indexer's first read, and keeps an activity-preview rebuild from copying
    // a message the batch is erasing before the batch commits.
    let held = HeldLock::take(&mut tx, community).await?;
    Ok((tx, held))
}

/// Recheck, under the lock [`lock_community`] took, the community's state,
/// the plan's ownership and any stage's approved scope, and admit the
/// transaction for the community's writes.
async fn admit_locked(
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    session: &sqlx::PgPool,
    options: &ContentBatchOptions,
    start: &Value,
    stage: Option<(&EntityLease, Uuid)>,
) -> Result<crate::CommunityTx> {
    let community = options.community;
    crate::deletion::guard_community_write(&mut tx, crate::CommunityId::from_uuid(community))
        .await?;
    // This runs outside the relay (`buzz-admin user-deletions`), where nothing
    // else turns the outbox on. An indexer marks the database before it reads
    // any message, and its reads wait for this lock, so checking here, per
    // batch, also covers an indexer that starts mid-job.
    crate::search_outbox::enable_if_indexed(&mut tx).await?;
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
