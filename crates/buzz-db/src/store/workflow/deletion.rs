//! Keep the executable workflow and its client-visible definition in sync.

use buzz_core::{kind::KIND_WORKFLOW_DEF, StoredEvent};
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use nostr::Event;
use uuid::Uuid;

use crate::CommunityTx;
use crate::{Db, DbError, Result, Scope};

/// Committed changes made by a workflow-coordinate deletion.
#[derive(Debug, Default)]
pub struct WorkflowDeletionOutcome {
    /// Whether either the executable workflow or a visible definition was removed.
    pub changed: bool,
    /// Removed executable workflow's channel, for trigger-cache invalidation.
    pub channel_id: Option<Uuid>,
}

impl Db {
    /// Delete an authorized workflow coordinate and its definition atomically.
    ///
    /// Shares the replacement lock with definition saves. A deletion older than
    /// the live definition is a no-op. Missing projections are tolerated so a
    /// retry can remove definitions left behind by older relay versions.
    /// Reports committed changes independently of the optional workflow channel.
    /// No tombstone is retained: clients may intentionally publish backdated definitions.
    ///
    /// Scope: [`Scope::Community`]. It looks the workflow up by owner and `d`
    /// tag, so its channel is not known yet, and deletes the workflow and its
    /// runs, approvals and scheduled fires in whatever channel the workflow is.
    #[datastore_span(name = "delete_workflow_by_coordinate", system = "postgresql")]
    pub async fn delete_workflow_by_coordinate(
        &self,
        scope: Scope,
        owner_pubkey: &[u8],
        d_tag: &str,
        deletion_created_at_secs: i64,
    ) -> Result<WorkflowDeletionOutcome> {
        let community = scope.whole_community_key()?;
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await?;
        let outcome =
            delete_workflow_in_transaction(&mut tx, owner_pubkey, d_tag, deletion_created_at_secs)
                .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    /// Commit the public deletion request and both workflow projections together.
    ///
    /// The returned boolean grants dispatch ownership: either this transaction
    /// inserted the request, or it repaired an older relay's incomplete deletion.
    /// Concurrent identical requests cannot split those two outcomes across commits.
    /// Authorization of the coordinate is the caller's responsibility.
    ///
    /// Scope: [`Scope::Community`]. The workflow's channel is not known yet,
    /// and it deletes the workflow in whatever channel it is. A cross-scope
    /// write: it also stores the deletion request, a channel-less event
    /// ([`Scope::Home`]), and writes one mention row per p-tagged user
    /// ([`Scope::User`]).
    pub async fn insert_workflow_deletion(
        &self,
        scope: Scope,
        event: &Event,
        owner_pubkey: &[u8],
        d_tag: &str,
    ) -> Result<(StoredEvent, bool, Option<Uuid>)> {
        let community = scope.whole_community_key()?;
        let mut tx = self
            .begin_event_write_transaction(crate::WriteScope::Community(community))
            .await?;
        let (stored, inserted) =
            crate::event::insert_event_in_transaction(&mut tx, event, None).await?;
        if inserted {
            // Unlike best-effort indexing for ordinary events, deletion fails
            // closed: its public request and discoverability commit together.
            crate::runtime::insert_mentions_in_transaction(&mut tx, event, None).await?;
        }
        let outcome = delete_workflow_in_transaction(
            &mut tx,
            owner_pubkey,
            d_tag,
            event.created_at.as_secs() as i64,
        )
        .await?;
        tx.commit().await?;
        Ok((stored, inserted || outcome.changed, outcome.channel_id))
    }
}

async fn delete_workflow_in_transaction(
    tx: &mut CommunityTx,
    owner_pubkey: &[u8],
    d_tag: &str,
    deletion_created_at_secs: i64,
) -> Result<WorkflowDeletionOutcome> {
    let community_id = tx.community();
    let cutoff = DateTime::from_timestamp(deletion_created_at_secs, 0)
        .ok_or(DbError::InvalidTimestamp(deletion_created_at_secs))?;
    let lock_key = crate::store::replaceable::workflow_def_lock_key(community_id, d_tag);
    crate::observability::observe_event_lock(
        crate::observability::LockType::Replacement,
        KIND_WORKFLOW_DEF as i32,
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(tx.conn()),
    )
    .await?;

    // UUID coordinates are canonical; retain the legacy name-based path.
    // Lock the workflow first: a concurrent run, approval or fire insert must
    // lock it `FOR KEY SHARE` (the reference checks in `workflow.rs`), so the
    // child deletes below see every committed child, and an insert that starts
    // later finds the workflow gone.
    let workflow_id = Uuid::parse_str(d_tag).ok();
    let target: Option<(Uuid, Vec<u8>)> = if let Some(workflow_id) = workflow_id {
        sqlx::query_as(
            "SELECT id, owner_pubkey FROM workflows \
             WHERE community_id = $1 AND id = $2 \
             FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(workflow_id)
        .fetch_optional(tx.conn())
        .await?
    } else {
        sqlx::query_as(
            "SELECT id, owner_pubkey FROM workflows \
             WHERE community_id = $1 AND owner_pubkey = $2 AND name = $3 \
             LIMIT 1 FOR UPDATE",
        )
        .bind(community_id.as_uuid())
        .bind(owner_pubkey)
        .bind(d_tag)
        .fetch_optional(tx.conn())
        .await?
    };

    // If the workflow exists under a different owner, this deletion is
    // unauthorized for the workflow and must be a no-op.
    if let Some((_, ref actual_owner)) = target {
        if actual_owner.as_slice() != owner_pubkey {
            return Ok(WorkflowDeletionOutcome::default());
        }
    }

    let head: Option<DateTime<Utc>> = if target.is_some() {
        // Shared or agent-owner-edited workflows may have a live kind:30620
        // revision signed by a co-editor rather than `owner_pubkey`.
        sqlx::query_scalar(
            "SELECT created_at FROM events WHERE community_id = $1 AND kind = $2 \
             AND d_tag = $3 AND deleted_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(community_id.as_uuid())
        .bind(KIND_WORKFLOW_DEF as i32)
        .bind(d_tag)
        .fetch_optional(tx.conn())
        .await?
    } else {
        // Orphaned-definition repair path (no workflows row): stay scoped to
        // the caller's coordinate pubkey.
        sqlx::query_scalar(
            "SELECT created_at FROM events WHERE community_id = $1 AND kind = $2 \
             AND pubkey = $3 AND d_tag = $4 AND deleted_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(community_id.as_uuid())
        .bind(KIND_WORKFLOW_DEF as i32)
        .bind(owner_pubkey)
        .bind(d_tag)
        .fetch_optional(tx.conn())
        .await?
    };
    if head.is_some_and(|created_at| created_at > cutoff) {
        return Ok(WorkflowDeletionOutcome::default());
    }

    let deleted_channel = match target {
        Some((id, _)) => Some(delete_workflow_with_children(tx, id).await?),
        None => None,
    };
    let definitions = if deleted_channel.is_some() {
        // Remove all live kind:30620 revisions for this workflow regardless of
        // which authorized editor signed the latest revision.
        sqlx::query(
            "UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND kind = $2 \
             AND d_tag = $3 AND deleted_at IS NULL AND created_at <= $4",
        )
        .bind(community_id.as_uuid())
        .bind(KIND_WORKFLOW_DEF as i32)
        .bind(d_tag)
        .bind(cutoff)
        .execute(tx.conn())
        .await?
    } else {
        sqlx::query(
            "UPDATE events SET deleted_at = NOW() WHERE community_id = $1 AND kind = $2 \
             AND pubkey = $3 AND d_tag = $4 AND deleted_at IS NULL AND created_at <= $5",
        )
        .bind(community_id.as_uuid())
        .bind(KIND_WORKFLOW_DEF as i32)
        .bind(owner_pubkey)
        .bind(d_tag)
        .bind(cutoff)
        .execute(tx.conn())
        .await?
    };
    let changed = deleted_channel.is_some() || definitions.rows_affected() > 0;
    let channel_id = deleted_channel.flatten();
    Ok(WorkflowDeletionOutcome {
        changed,
        channel_id,
    })
}

/// Delete a locked workflow and the rows that hang off it, children first, so
/// no foreign-key action is needed: scheduled fires, approvals (of the workflow
/// or any of its runs), then runs. Returns the workflow's `channel_id`.
async fn delete_workflow_with_children(tx: &mut CommunityTx, id: Uuid) -> Result<Option<Uuid>> {
    let community = *tx.community().as_uuid();
    // Fires go before the run lock. A new fire claim key-share locks the
    // workflow, which is already locked. Attaching a run to a fire locks the
    // fire row and, while the fire's run foreign key exists, then key-share
    // locks the run, so taking the run lock first would invert that order and
    // can deadlock; deleting the fire first waits for any in-flight attach
    // instead, and an attach that starts later finds no fire to update.
    sqlx::query(
        "DELETE FROM scheduled_workflow_fires WHERE community_id = $1 AND workflow_id = $2",
    )
    .bind(community)
    .bind(id)
    .execute(tx.conn())
    .await?;
    // The workflow lock stops new runs, but an approval naming another workflow
    // can still reference one of these runs; its reference check key-share locks
    // only that run.
    // Lock the runs (in a fixed order) so such an insert either commits before
    // the approval delete below or waits until this transaction ends.
    sqlx::query(
        "SELECT id FROM workflow_runs WHERE community_id = $1 AND workflow_id = $2 \
             ORDER BY id FOR UPDATE",
    )
    .bind(community)
    .bind(id)
    .execute(tx.conn())
    .await?;
    sqlx::query(
        "DELETE FROM workflow_approvals WHERE community_id = $1 AND (workflow_id = $2 \
             OR run_id IN (SELECT id FROM workflow_runs \
             WHERE community_id = $1 AND workflow_id = $2))",
    )
    .bind(community)
    .bind(id)
    .execute(tx.conn())
    .await?;
    sqlx::query("DELETE FROM workflow_runs WHERE community_id = $1 AND workflow_id = $2")
        .bind(community)
        .bind(id)
        .execute(tx.conn())
        .await?;
    Ok(sqlx::query_scalar(
        "DELETE FROM workflows WHERE community_id = $1 AND id = $2 RETURNING channel_id",
    )
    .bind(community)
    .bind(id)
    .fetch_one(tx.conn())
    .await?)
}

#[cfg(test)]
#[path = "deletion_tests.rs"]
mod postgres_tests;
