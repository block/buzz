//! The channel directory: one row per channel with its name, listing state
//! and DM identity (`schema/tables/public/channel_directory.sql`).
//!
//! The row is a copy of the channel's `channels` row. A channel writer never
//! builds it from its own inputs: it writes `channels`, then calls
//! [`sync_channel`] on the same connection, which upserts the directory row
//! from the channel row as that transaction sees it. So the directory row
//! commits or rolls back with the channel change, whatever the change was,
//! and a rename, an archive and a DM identity change all take the same path.
//!
//! Nothing reads the directory yet, and it has no unique index (see the
//! schema file). Name and DM uniqueness stay with the indexes on `channels`.
//!
//! # Rollout and repair
//!
//! A relay that predates this table does not write it, so during a rollout a
//! row can be missing (an old relay created the channel), stale (an old relay
//! renamed, archived or deleted it) or orphaned (an old deletion executor
//! purged a community and skipped this table). Every write here replaces the
//! whole row, so a channel any new relay writes afterwards heals. No chart
//! "required stop" is needed: nothing reads the table, and no unique index can
//! refuse a write because of a stale row.
//!
//! The 800b backfill reconciles both directions: it resyncs every live
//! channel with the statement below, and it deletes directory rows whose
//! channel is gone or deleted, which removes the orphans an old executor left.
//! The cutover of reads and uniqueness to the directory (800b) requires that
//! reconcile to finish with 0 missing, 0 stale and 0 orphan rows.
//!
//! Any repair must lock the source channel row before it copies it, so a
//! stale snapshot cannot overwrite a concurrent rename. The statement below
//! does that (`FOR UPDATE`); a writer already holds the lock, so the clause
//! costs it nothing.
//!
//! This module is the only writer of the table. `tests/channel_directory_source.rs`
//! fails when another statement writes it.

use buzz_core::CommunityId;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::error::Result;

/// Upserts the directory row of one channel from its `channels` row.
///
/// Does nothing when the channel has no row, so a caller may sync after a
/// write that matched nothing. The caller holds the transaction that wrote
/// the channel and does not commit before this returns.
pub(crate) async fn sync_channel(
    conn: &mut PgConnection,
    community: CommunityId,
    channel_id: Uuid,
) -> Result<()> {
    sync_channels(conn, community, &[channel_id]).await
}

/// Upserts the directory rows of many channels of one community in a single
/// statement. Same projection and same rules as [`sync_channel`], which calls
/// this with one id. An empty list does nothing.
pub(crate) async fn sync_channels(
    conn: &mut PgConnection,
    community: CommunityId,
    channel_ids: &[Uuid],
) -> Result<()> {
    if channel_ids.is_empty() {
        return Ok(());
    }
    // The two CASE predicates spell `LISTED_CHANNEL_SQL` and the group-name
    // rule out, so the statement is static text the scope lint can check. A
    // Postgres test pins them to the indexes' own predicates. `FOR UPDATE`
    // locks the source rows in id order before they are copied.
    sqlx::query(
        "INSERT INTO channel_directory \
             (community_id, channel_id, name, channel_type, visibility, unlisted, \
              archived_at, deleted_at, listed_name, group_name, participant_hash, \
              nip29_group_id) \
         SELECT community_id, id, name, channel_type, visibility, unlisted, \
                archived_at, deleted_at, \
                CASE WHEN visibility = 'open' AND NOT unlisted \
                          AND channel_type IN ('stream', 'forum') \
                          AND deleted_at IS NULL \
                     THEN lower(name) END, \
                CASE WHEN channel_type = 'group' AND deleted_at IS NULL \
                     THEN lower(name) END, \
                participant_hash, nip29_group_id \
         FROM channels WHERE community_id = $1 AND id = ANY($2) \
         ORDER BY id FOR UPDATE \
         ON CONFLICT (community_id, channel_id) DO UPDATE SET \
             name = EXCLUDED.name, \
             channel_type = EXCLUDED.channel_type, \
             visibility = EXCLUDED.visibility, \
             unlisted = EXCLUDED.unlisted, \
             archived_at = EXCLUDED.archived_at, \
             deleted_at = EXCLUDED.deleted_at, \
             listed_name = EXCLUDED.listed_name, \
             group_name = EXCLUDED.group_name, \
             participant_hash = EXCLUDED.participant_hash, \
             nip29_group_id = EXCLUDED.nip29_group_id",
    )
    .bind(community.as_uuid())
    .bind(channel_ids)
    .execute(conn)
    .await?;
    Ok(())
}
