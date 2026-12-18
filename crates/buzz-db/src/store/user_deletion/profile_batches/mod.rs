//! Profile erasure. Preview and deletion share the exact immutable plan.
//! Concurrent writes to target data can invalidate the result after verification.
use super::{normalize_user_deletion_pubkey, UserDeletionStore};
use crate::{entity_deletion::EntityLease, DbError, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{Connection, PgConnection};
use std::io::Write;
use uuid::Uuid;

mod events;
mod ownership;
pub use events::{Skipped, SkippedDefinition};
mod plan;
#[cfg(test)]
mod postgres_tests;
mod rows;

/// Every table profile cleanup changes, from its row tables, for the table
/// registry's check. `CHILDREN` is the list the cleanup runs; the four
/// top-level tables are listed by hand, so a new top-level `Table` must be
/// added here too.
#[cfg(test)]
pub(super) fn cleaned_tables() -> Vec<&'static str> {
    [&rows::EVENTS, &rows::HEADS, &rows::ARCHIVES, &rows::USERS]
        .into_iter()
        .chain(rows::CHILDREN)
        .map(|table| table.name)
        .collect()
}

/// Explicit scope for standalone profile preview and deletion.
pub struct ProfileBatchOptions {
    /// Surviving community whose profiles are selected.
    pub community: Uuid,
    /// Human key as hex or npub.
    pub pubkey: String,
    /// Explicitly trusted current/historical relay signing keys.
    pub relay_pubkeys: Vec<String>,
    /// Row mutations per transaction, 1..=100.
    pub batch_size: u16,
    /// Maximum planned mutations, 1..=1,000,000; overflow makes no changes.
    pub max_items: u32,
}

/// Result for this profile scope, never a claim of complete account erasure.
#[derive(Debug, Serialize)]
pub struct ProfileBatchSummary {
    /// preview_complete or delete_complete, emitted only on success.
    pub record: &'static str,
    /// Proposed or committed row mutations.
    pub items: usize,
    /// Proposed or committed transactions.
    pub batches: usize,
    /// Human and current community agents discovered for this invocation.
    pub target_pubkeys: Vec<String>,
    /// Outstanding prerequisites observed before preceding stages have applied changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prerequisites: Vec<String>,
    /// Agent definitions left in place because this community cannot confirm
    /// they are the target's to delete. They never block cleanup. A workflow
    /// stage keeps them across retries in its `skipped` metadata.
    #[serde(skip_serializing_if = "Skipped::is_empty")]
    pub skipped: Skipped,
}

#[derive(Clone)]
struct Scope {
    community: Uuid,
    human: String,
    targets: Vec<String>,
    bytes: Vec<Vec<u8>>,
    relays: Vec<String>,
}

struct Plan {
    scope: Scope,
    ops: Vec<rows::Operation>,
    blockers: Vec<String>,
    skipped: Skipped,
    /// Agents whose definitions are deleted only because they have no user
    /// row here; every write rechecks that none has appeared.
    absent: Vec<String>,
    /// Lengths of the leading groups of operations that must each commit
    /// whole: those definitions and their dependents.
    atomic: Vec<usize>,
}

impl UserDeletionStore {
    /// Preview or execute a standalone profile plan against isolated data.
    ///
    /// No workflow is enabled, lease acquired or deletion journal modified.
    /// `relay_secret` is required only to replace a shared archive snapshot;
    /// it must match that snapshot's trusted signer and is never printed.
    pub async fn run_profile_batches(
        &self,
        options: &ProfileBatchOptions,
        delete: bool,
        relay_secret: Option<&str>,
        writer: &mut impl Write,
    ) -> Result<ProfileBatchSummary> {
        self.profile_batches(options, delete, relay_secret, false, None, writer)
            .await
    }

    /// Inspect the same profile plan while reporting unmet prerequisites as data.
    /// This cannot delete, sign replacements, or certify erasure. Query and planning
    /// errors still fail; only successfully inspected prerequisites are reported.
    pub async fn preview_profile_plan(
        &self,
        options: &ProfileBatchOptions,
        writer: &mut impl Write,
    ) -> Result<ProfileBatchSummary> {
        self.profile_batches(options, false, None, true, None, writer)
            .await
    }

    /// Execute an approved workflow stage, fencing every batch with its worker lease.
    pub async fn delete_profile_stage(
        &self,
        options: &ProfileBatchOptions,
        relay_secret: Option<&str>,
        stage: (&EntityLease, Uuid),
        writer: &mut impl Write,
    ) -> Result<ProfileBatchSummary> {
        self.profile_batches(options, true, relay_secret, false, Some(stage), writer)
            .await
    }

    async fn profile_batches(
        &self,
        options: &ProfileBatchOptions,
        delete: bool,
        relay_secret: Option<&str>,
        report_prerequisites: bool,
        stage: Option<(&EntityLease, Uuid)>,
        writer: &mut impl Write,
    ) -> Result<ProfileBatchSummary> {
        if !(1..=100).contains(&options.batch_size) || !(1..=1_000_000).contains(&options.max_items)
        {
            return Err(invalid(
                "batch-size must be 1..100 and max-items 1..1000000",
            ));
        }
        let mut conn = self.pool.acquire().await?.detach();
        // Detached connection closes on every return/cancellation; settings never leak to the pool.
        sqlx::query("SET statement_timeout='30s'")
            .execute(&mut conn)
            .await?;
        sqlx::query("SET lock_timeout='3s'")
            .execute(&mut conn)
            .await?;
        sqlx::query("SET TIME ZONE 'UTC'")
            .execute(&mut conn)
            .await?;
        let mut snapshot = conn.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *snapshot)
            .await?;
        let mut plan = plan::build(&mut snapshot, options).await?;
        snapshot.rollback().await?;
        // Each group of definitions selected because their agent has no user
        // row here commits whole with its dependents; the rest one row at a time.
        let mut units = Vec::new();
        let mut at = 0;
        for len in &plan.atomic {
            units.push(at..at + len);
            at += len;
        }
        units.extend((at..plan.ops.len()).map(|i| i..i + 1));
        let costs: Vec<usize> = units
            .iter()
            .map(|unit| {
                plan.ops[unit.clone()]
                    .iter()
                    .map(rows::Operation::cost)
                    .sum()
            })
            .collect();
        let largest = costs[..plan.atomic.len()]
            .iter()
            .copied()
            .max()
            .unwrap_or(0);
        if largest > 100 {
            plan.blockers.push(format!("an agent definition selected because its agent has no user row here, with its dependents, needs {largest} row mutations in one batch, more than the maximum batch-size of 100; operator review required"));
        } else if largest > usize::from(options.batch_size) {
            plan.blockers.push(format!("an agent definition selected because its agent has no user row here, with its dependents, needs one batch; rerun with batch-size of at least {largest}"));
        }
        line(
            writer,
            &json!({"record":"profile_batches_start", "community":options.community,
            "target_pubkeys":plan.scope.targets, "read_only":!delete,
            "blockers":plan.blockers, "skipped":plan.skipped,
            "retained":["deletion records", "replay protection", "repositories"],
            "external_work":["media objects", "client caches", "online admission and writer fencing"]}),
        )?;
        let signer = if delete && plan.ops.iter().any(|o| o.snapshot.is_some()) {
            Some(
                nostr::Keys::parse(relay_secret.ok_or_else(|| {
                    invalid("archive snapshot replacement requires BUZZ_RELAY_PRIVATE_KEY")
                })?)
                .map_err(|_| invalid("invalid relay signing key"))?,
            )
        } else {
            None
        };
        if delete && !plan.blockers.is_empty() {
            return Err(invalid(
                "profile prerequisites unresolved; see printed blockers; no changes made",
            ));
        }
        let absent_bytes: Vec<Vec<u8>> = plan
            .absent
            .iter()
            .map(|p| hex::decode(p).map_err(|_| invalid("invalid agent key")))
            .collect::<Result<_>>()?;
        // Journal skips before the first write, and again with each agent
        // removal, so a retry that can no longer discover a removed agent
        // still reports what was left in place.
        let mut skipped = plan.skipped.clone();
        if delete {
            if let Some(stage) = stage {
                skipped = self.record_skipped(stage, &plan.scope, &skipped).await?;
            }
        }
        // Sign before the first mutation: a missing/wrong key cannot strand a partial deletion.
        let replacements = events::sign_snapshots(&plan, signer.as_ref())?;
        let mut groups = Vec::new();
        let mut start = 0;
        let mut count = 0;
        for (unit, &cost) in units.iter().zip(&costs) {
            if unit.len() == 1 && cost > usize::from(options.batch_size) {
                return Err(invalid(
                    "archive replacement needs batch-size of at least 2",
                ));
            }
            if count > 0 && count + cost > usize::from(options.batch_size) {
                groups.push(&plan.ops[start..unit.start]);
                start = unit.start;
                count = 0;
            }
            count += cost;
        }
        if start < plan.ops.len() {
            groups.push(&plan.ops[start..]);
        }
        let items: usize = plan.ops.iter().map(rows::Operation::cost).sum();
        if items > options.max_items as usize {
            return Err(invalid(
                "profile mutations exceed max-items; no changes made",
            ));
        }
        let mut batches = 0;
        let mut remaining_targets = plan.scope.targets.clone();
        for (batch_index, batch) in groups.iter().enumerate() {
            line(
                writer,
                &json!({"record":"proposed_batch", "number":batch_index+1,
                "items":batch.iter().map(rows::Operation::description).collect::<Vec<_>>()}),
            )?;
            if delete {
                let mut raw = self.pool.begin().await?;
                locked_limits(&mut raw).await?;
                let held = lock(&mut raw, &plan.scope).await?;
                // The exclusive lock blocks every writer in the community, so
                // the batch must finish within the hold budget or roll back.
                let tx = super::within_hold_budget(held, &self.pool, "rerun with a smaller --batch-size", async {
                    ensure_active(&mut raw, &plan.scope).await?;
                    if let Some((lease, id)) = stage {
                        super::validate_cleanup_stage(
                            &mut raw,
                            lease,
                            id,
                            "purge_profile",
                            Some(plan.scope.community),
                            &plan.scope.human,
                        )
                        .await?;
                    }
                    let mut tx = crate::CommunityTx::admit(
                        raw,
                        &crate::deletion::DeletionStore::new(self.pool.clone()),
                        crate::WriteScope::Community(buzz_core::CommunityId::from_uuid(
                            plan.scope.community,
                        )),
                    )
                    .await?;
                    ownership::recheck(tx.conn(), &plan.scope, &remaining_targets).await?;
                    if !absent_bytes.is_empty() {
                        let appeared: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=ANY($2::bytea[]))")
                            .bind(plan.scope.community).bind(&absent_bytes).fetch_one(tx.conn()).await?;
                        if appeared {
                            return Err(invalid("an agent named by a planned agent definition now has a user row; retry to re-plan, which skips it"));
                        }
                    }
                    for op in *batch {
                        rows::apply(&mut tx, &plan.scope, op, &replacements).await?;
                    }
                    // Removing an agent's row hides its definitions from later
                    // plans, so record the ones left in place in the same commit.
                    let mut found = Skipped::default();
                    for op in *batch {
                        if let Some(agent) = removed_agent(op, &plan.scope)? {
                            found.merge(events::definitions_of(tx.conn(), &plan.scope, agent).await?);
                        }
                    }
                    if !found.is_empty() {
                        match stage {
                            Some((_, id)) => skipped = journal_skipped(tx.conn(), id, &found).await?,
                            None => skipped.merge(found),
                        }
                    }
                    if let Some((lease, _)) = stage {
                        crate::store::entity_deletion::lock_owned(tx.conn(), lease).await?;
                    }
                    Ok(tx)
                })
                .await?;
                tx.commit().await?;
                for op in *batch {
                    if let Some(agent) = removed_agent(op, &plan.scope)? {
                        remaining_targets.retain(|p| p != agent);
                    }
                }
                line(
                    writer,
                    &json!({"record":"batch_committed","number":batch_index+1,"items":batch.iter().map(rows::Operation::cost).sum::<usize>()}),
                )?;
            }
            batches += 1;
        }
        if !plan.blockers.is_empty() && !report_prerequisites {
            return Err(invalid(
                "preview has unresolved prerequisites; no completion marker",
            ));
        }
        if delete {
            // Original proven keys are inspection-only: removed identities must not shrink
            // final verification or become imported authority for a later invocation.
            let mut tx = conn.begin().await?;
            locked_limits(&mut tx).await?;
            let held = lock(&mut tx, &plan.scope).await?;
            // The final check's size follows the community's remaining
            // profile rows, not --batch-size.
            let remaining = super::within_hold_budget(held, &self.pool, "the final check does not depend on --batch-size; rerun when the community is quieter", async {
                ensure_active(&mut tx, &plan.scope).await?;
                ownership::recheck(&mut tx, &plan.scope, &remaining_targets).await?;
                plan::inspect(&mut tx, plan.scope.clone(), options.max_items).await
            })
            .await?;
            if !remaining.ops.is_empty() || !remaining.blockers.is_empty() {
                return Err(invalid(
                    "profile rows or dependencies remain; cleanup did not complete",
                ));
            }
            tx.commit().await?;
            skipped.merge(remaining.skipped.clone());
            if let Some(stage) = stage {
                skipped = self.record_skipped(stage, &plan.scope, &skipped).await?;
            }
            // The journal keeps history; the result lists what still exists.
            // A later attempt may have deleted a definition an earlier one kept.
            // The final check's definitions come first so a capped journal of
            // since-deleted events cannot crowd out ones known to remain.
            let history = surviving(&mut conn, plan.scope.community, skipped).await?;
            skipped = remaining.skipped;
            skipped.merge(history);
            if let Some((lease, id)) = stage {
                let mut tx = self.pool.begin().await?;
                super::validate_cleanup_stage(
                    &mut tx,
                    lease,
                    id,
                    "purge_profile",
                    Some(plan.scope.community),
                    &plan.scope.human,
                )
                .await?;
                sqlx::query(
                    "UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json, '{skipped}', $2), updated_at = clock_timestamp() WHERE id = $1",
                )
                .bind(id)
                .bind(serde_json::to_value(&skipped)?)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
            }
        }
        let summary = ProfileBatchSummary {
            record: if delete {
                "delete_complete"
            } else if !plan.blockers.is_empty() {
                "preview_with_prerequisites"
            } else {
                "preview_complete"
            },
            items,
            batches,
            target_pubkeys: plan.scope.targets,
            prerequisites: plan.blockers,
            skipped,
        };
        line(writer, &summary)?;
        conn.close().await?;
        Ok(summary)
    }
}

impl UserDeletionStore {
    /// Merge `skipped` into the stage's journal, validating the stage first.
    async fn record_skipped(
        &self,
        (lease, stage_id): (&EntityLease, Uuid),
        scope: &Scope,
        skipped: &Skipped,
    ) -> Result<Skipped> {
        let mut tx = self.pool.begin().await?;
        super::validate_cleanup_stage(
            &mut tx,
            lease,
            stage_id,
            "purge_profile",
            Some(scope.community),
            &scope.human,
        )
        .await?;
        let merged = journal_skipped(&mut tx, stage_id, skipped).await?;
        tx.commit().await?;
        Ok(merged)
    }
}

/// Merge `skipped` into the stage's `skipped_journal`, the history of every
/// definition any attempt left in place, and return the merged journal. The
/// caller holds the stage's parent lock.
async fn journal_skipped(
    conn: &mut PgConnection,
    stage_id: Uuid,
    skipped: &Skipped,
) -> Result<Skipped> {
    let stored: Option<Value> = sqlx::query_scalar(
        "SELECT metadata_json->'skipped_journal' FROM entity_deletion_stage_history WHERE id=$1",
    )
    .bind(stage_id)
    .fetch_one(&mut *conn)
    .await?;
    let mut merged: Skipped = match stored {
        Some(stored) => serde_json::from_value(stored)?,
        None => Skipped::default(),
    };
    merged.merge(skipped.clone());
    if !merged.is_empty() {
        sqlx::query(
            "UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json, '{skipped_journal}', $2), updated_at = clock_timestamp() WHERE id = $1",
        )
        .bind(stage_id)
        .bind(serde_json::to_value(&merged)?)
        .execute(&mut *conn)
        .await?;
    }
    Ok(merged)
}

/// Keep only the definitions whose events still exist here.
async fn surviving(
    conn: &mut PgConnection,
    community: Uuid,
    mut skipped: Skipped,
) -> Result<Skipped> {
    let ids: Vec<Vec<u8>> = skipped
        .definitions
        .iter()
        .map(|d| hex::decode(&d.event).map_err(|_| invalid("invalid skipped event id")))
        .collect::<Result<_>>()?;
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT encode(id,'hex') FROM events WHERE community_id=$1 AND id=ANY($2::bytea[])",
    )
    .bind(community)
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    skipped.definitions.retain(|d| kept.contains(&d.event));
    Ok(skipped)
}

/// The agent whose identity row `op` removes, if any.
fn removed_agent<'a>(op: &'a rows::Operation, scope: &Scope) -> Result<Option<&'a str>> {
    if op.table.name != "users" {
        return Ok(None);
    }
    let key = op.key["pubkey"]
        .as_str()
        .and_then(|key| key.strip_prefix("\\x"))
        .ok_or_else(|| invalid("invalid identity key"))?;
    Ok((key != scope.human).then_some(key))
}

/// Limits for a transaction that will take the exclusive community deletion
/// lock. Planning and the history read keep the connection's 30s limit; they
/// hold no community lock, so nobody waits on them.
async fn locked_limits(conn: &mut PgConnection) -> Result<()> {
    sqlx::query(
        "SELECT set_config('statement_timeout',$1,true), set_config('lock_timeout','3s',true),
            set_config('TimeZone','UTC',true)",
    )
    .bind(super::LOCKED_STATEMENT_TIMEOUT)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Take the schema-destruction lock shared and the community's deletion lock
/// exclusive. The hold budget starts when the second is granted.
async fn lock(conn: &mut PgConnection, scope: &Scope) -> Result<super::HeldLock> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(crate::deletion::SCHEMA_DESTRUCTION_LOCK_KEY)
        .execute(&mut *conn)
        .await?;
    super::HeldLock::take(conn, scope.community).await
}

/// Refuse a community that is gone or being deleted whole. Run under the
/// exclusive lock, inside the hold budget.
async fn ensure_active(conn: &mut PgConnection, scope: &Scope) -> Result<()> {
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM communities WHERE id=$1 AND deletion_state='active' AND deleted_at IS NULL)")
        .bind(scope.community).fetch_one(conn).await?;
    if !active {
        return Err(invalid(
            "community is absent or undergoing whole-community deletion",
        ));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> DbError {
    DbError::DeletionSafety(message.into())
}
fn line(writer: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err(invalid("output exceeds 2 MiB; reduce batch-size"));
    }
    writer
        .write_all(&bytes)
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|e| invalid(format!("profile batch output failed: {e}")))
}
