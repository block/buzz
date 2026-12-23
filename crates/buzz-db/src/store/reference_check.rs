//! In-transaction parent checks for the community, channel, user,
//! relay-member and workflow references that used to be foreign keys, and the
//! event a reply or reaction names, which never could be one.
//!
//! Each helper locks the parent row `FOR KEY SHARE`: the lock a foreign key's
//! check takes, so a concurrent delete of the parent (which locks it
//! `FOR UPDATE` first) either waits for the writing transaction or runs first
//! and makes the check fail. The foreign keys are dropped (migrations
//! 0102-0104), so these checks are the only guard.
//!
//! A missing parent is `DbError::NotFound`, never a silent success; only
//! [`lock_event`] reports it to the caller, which has its own outcome. Every
//! lookup below the community is scoped by `community_id`, so a parent that
//! exists only in another community is missing.

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::{DbError, Result};
use crate::{CommunityId, HOME_CHANNEL_ID};

/// Lock `communities (id)` `FOR KEY SHARE`, or fail with `NotFound`.
///
/// Any lifecycle state satisfies the reference, as it did under the foreign
/// key: a tombstoned community keeps its row. Writers that must refuse a
/// community being deleted use write admission instead.
pub(crate) async fn require_community(
    conn: &mut PgConnection,
    community_id: CommunityId,
) -> Result<()> {
    sqlx::query_scalar::<_, i32>("SELECT 1 FROM communities WHERE id = $1 FOR KEY SHARE")
        .bind(community_id.as_uuid())
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or_else(|| DbError::NotFound(format!("community {community_id}")))
}

/// Lock `channels (community_id, id)` `FOR KEY SHARE`, or fail with `NotFound`.
///
/// A soft-deleted channel keeps its row and still satisfies a reference, as it
/// did under the foreign key.
pub(crate) async fn require_channel(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM channels WHERE community_id = $1 AND id = $2 FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(channel_id)
    .fetch_optional(conn)
    .await?
    .map(|_| ())
    .ok_or_else(|| DbError::NotFound(format!("channel {channel_id}")))
}

/// [`require_channel`] for a nullable reference: `None` references nothing.
pub(crate) async fn require_optional_channel(
    conn: &mut PgConnection,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
) -> Result<()> {
    match channel_id {
        Some(channel_id) => require_channel(conn, community_id, channel_id).await,
        None => Ok(()),
    }
}

/// Lock `users (community_id, pubkey)` `FOR KEY SHARE`, or fail with
/// `NotFound(what)`.
pub(crate) async fn require_user(
    conn: &mut PgConnection,
    community_id: CommunityId,
    pubkey: &[u8],
    what: &str,
) -> Result<()> {
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM users WHERE community_id = $1 AND pubkey = $2 FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_optional(conn)
    .await?
    .map(|_| ())
    .ok_or_else(|| DbError::NotFound(what.to_owned()))
}

/// Lock `relay_members (community_id, pubkey)` `FOR KEY SHARE`, or fail with
/// `NotFound`.
///
/// Member removal locks the row `FOR UPDATE`, deletes the member's join-policy
/// acceptances, then the member, so an acceptance written under this lock is
/// either deleted with the member or refused.
pub(crate) async fn require_relay_member(
    conn: &mut PgConnection,
    community_id: CommunityId,
    pubkey: &str,
) -> Result<()> {
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM relay_members WHERE community_id = $1 AND pubkey = $2
         AND NOT EXISTS (SELECT 1 FROM agent_key_revocations r
                         WHERE r.community_id = $1 AND encode(r.agent_pubkey, 'hex') = relay_members.pubkey) FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(pubkey)
    .fetch_optional(conn)
    .await?
    .map(|_| ())
    .ok_or_else(|| DbError::NotFound(format!("relay member {pubkey}")))
}

/// Lock `workflows (community_id, id)` `FOR KEY SHARE`, or fail with `NotFound`.
///
/// Returns the channel a row that belongs to the workflow stores: the
/// workflow's channel, or [`HOME_CHANNEL_ID`] when it has none.
pub(crate) async fn require_workflow(
    conn: &mut PgConnection,
    community_id: CommunityId,
    workflow_id: Uuid,
) -> Result<Uuid> {
    sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT channel_id FROM workflows WHERE community_id = $1 AND id = $2 FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(workflow_id)
    .fetch_optional(conn)
    .await?
    .map(|channel| channel.unwrap_or(HOME_CHANNEL_ID))
    .ok_or_else(|| DbError::NotFound(format!("workflow {workflow_id}")))
}

/// Lock `workflow_runs (community_id, id)` `FOR KEY SHARE`, or fail with
/// `NotFound` when the run is missing or belongs to another workflow.
pub(crate) async fn require_workflow_run(
    conn: &mut PgConnection,
    community_id: CommunityId,
    workflow_id: Uuid,
    run_id: Uuid,
) -> Result<()> {
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM workflow_runs WHERE community_id = $1 AND id = $2 AND workflow_id = $3 \
         FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(run_id)
    .bind(workflow_id)
    .fetch_optional(conn)
    .await?
    .map(|_| ())
    .ok_or_else(|| DbError::NotFound(format!("workflow_run {run_id} of workflow {workflow_id}")))
}

/// Lock `events (community_id, created_at, id)` `FOR KEY SHARE` and say whether
/// the row exists. With `live_only`, a soft-deleted or erased row counts as
/// missing.
///
/// This is the lock a foreign key from a reply or a reaction to its event
/// would take, so the check gives the writer the same guarantee: user-deletion
/// content batches lock the events they erase `FOR UPDATE` before they look for
/// replies and reactions. An erase is a non-key `UPDATE`, which does not
/// conflict with this lock, so the batch's explicit `FOR UPDATE` is what makes
/// it wait.
///
/// `events` is partitioned by `created_at`. The key includes it, so Postgres
/// prunes to the one partition before it locks. The statement is not cached
/// (`.persistent(false)`): on PostgreSQL 16 a cached statement may switch to a
/// generic plan, which takes a relation lock on every partition before runtime
/// pruning. An unnamed statement is planned with its bound parameters.
///
/// The caller decides what a missing row means. Call it after the child row's
/// write, as a foreign key's check runs: a transaction that locks the child
/// first and then the event (a batch that erases a reaction, then its event)
/// would otherwise deadlock with a writer that took the event first.
pub(crate) async fn lock_event(
    conn: &mut PgConnection,
    community_id: CommunityId,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    live_only: bool,
) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM events WHERE community_id = $1 AND id = $2 AND created_at = $3 \
         AND (NOT $4 OR deleted_at IS NULL) FOR KEY SHARE",
    )
    .bind(community_id.as_uuid())
    .bind(event_id)
    .bind(created_at)
    .bind(live_only)
    .persistent(false)
    .fetch_optional(conn)
    .await?
    .is_some())
}
