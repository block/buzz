//! App-owned follow-up work for a newly inserted `events` row.
//!
//! Follow-up work for every durable event insert:
//!
//! - **Media references.** Project structured references in the same transaction
//!   as the inserted event. Events without references skip the SQL entirely.
//! - **Push match enqueue.** Eligible event IDs and signed timestamps are staged
//!   in memory. Commit submits them to a bounded best-effort worker using a
//!   dedicated connection.
//!   Push errors, delays, overload, and shutdown can drop wakes, never messages.
//! - **Search outbox.** A searchable event queues a durable `search_outbox`
//!   row in the same transaction when search indexing is enabled (see
//!   [`crate::search_outbox`]).
//! - **Reminder due item.** A reminder (`kind:30300`) with a `not_before` queues
//!   a due item in the generic outbox in the same transaction (see
//!   [`crate::reminder`]).
//! - **Channel TTL refresh.** A channel-scoped event pushes its ephemeral
//!   channel's `ttl_deadline` forward. [`CommunityTx`] records the channel and
//!   runs the refresh as the last statement before COMMIT (see
//!   [`refresh_channel_ttls`]). A refresh failure is logged and counted, and
//!   the event still commits.
//!
//! This replaced the `events_enqueue_push_match` and `events_refresh_channel_ttl`
//! triggers (migrations 0023, 0024, 0040; retired by 0063 and 0065), so nothing
//! in the database does this work any more. Every production
//! `INSERT INTO events` must call this module, enforced by source-policy tests.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use nostr::Event;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{CommunityTx, DbError, Result};

#[cfg(test)]
mod media_references_postgres_tests;

/// Event kinds that wake push subscribers. Keep identical to the relay's
/// validated NIP-PL descriptor.
pub(crate) const PUSH_MATCH_KINDS: [i32; 4] = [9, 40002, 45001, 45003];

/// Kind 9007 creates the channel and initializes its deadline itself.
const KIND_CHANNEL_CREATE: i32 = 9007;

/// SQLSTATE `lock_not_available`, raised when `lock_timeout` expires.
const SQLSTATE_LOCK_NOT_AVAILABLE: &str = "55P03";

static MEDIA_REFERENCE_WRITER_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable the live event projection. Defaults to off until every event
/// mutator and deletion executor has been upgraded. Cleanup is independent.
pub fn set_media_reference_writer_enabled(enabled: bool) {
    MEDIA_REFERENCE_WRITER_ENABLED.store(enabled, Ordering::Release);
}

pub(crate) fn media_reference_writer_enabled() -> bool {
    MEDIA_REFERENCE_WRITER_ENABLED.load(Ordering::Acquire)
}

pub(crate) type MediaEventKey = (DateTime<Utc>, Vec<u8>);

/// Remove projection rows for events already deleted on this transaction.
/// Run this as a separate statement: READ COMMITTED refreshes the snapshot
/// after DELETE may have waited for a backfill holding the source row lock.
pub(crate) async fn delete_media_references(
    tx: &mut CommunityTx,
    keys: Vec<MediaEventKey>,
) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let (dates, ids): (Vec<_>, Vec<_>) = keys.into_iter().unzip();
    sqlx::query(
        "DELETE FROM media_references r
         USING UNNEST($2::timestamptz[], $3::bytea[]) AS d(created_at, id)
         WHERE r.community_id=$1 AND r.event_created_at=d.created_at AND r.event_id=d.id",
    )
    .bind(tx.community().as_uuid())
    .bind(&dates)
    .bind(&ids)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Follow-up for an event row inserted in an admitted transaction.
///
/// Call only when the INSERT affected a row, after releasing any savepoint
/// that may roll it back. `created_at` must be the signed timestamp bound by
/// the INSERT, not receipt time. `event` is the event whose signed fields the
/// INSERT wrote. Follow-up writes either commit with the event or roll back with it.
pub(crate) async fn after_admitted_insert(
    tx: &mut CommunityTx,
    event: &Event,
    created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
) -> Result<()> {
    let event_id = event.id.as_bytes().as_slice();
    let kind = i32::from(event.kind.as_u16());
    if media_reference_writer_enabled() {
        upsert_media_references(tx, &[(event, created_at)]).await?;
    }
    tx.record_push_event(event_id, created_at, kind);
    crate::search_outbox::enqueue_in_transaction(tx, event_id, created_at, kind).await?;
    if kind == buzz_core::kind::KIND_EVENT_REMINDER as i32 {
        crate::reminder::enqueue_due_in_transaction(tx, event_id, created_at, channel_id).await?;
    }
    tx.record_channel_event(channel_id, kind);
    crate::store::activity::seen(tx, created_at, channel_id);
    Ok(())
}

/// Follow-up for historical imported event rows inserted in an admitted
/// channel-import batch transaction. Pass only events the INSERT added, each
/// with the signed `created_at` it bound.
///
/// Projects media references and enqueues `search_outbox` rows, one batch
/// statement each, so imported history is readable and searchable. It
/// deliberately skips push-notification wakes, live channel activity bumps,
/// and ephemeral TTL refreshes.
pub(crate) async fn after_admitted_import_insert(
    tx: &mut CommunityTx,
    events: &[(&Event, DateTime<Utc>)],
) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    if media_reference_writer_enabled() {
        upsert_media_references(tx, events).await?;
    }
    let (event_ids, created_ats): (Vec<_>, Vec<_>) = events
        .iter()
        .map(|(event, created_at)| (event.id.as_bytes().to_vec(), *created_at))
        .unzip();
    crate::search_outbox::enqueue_events_in_transaction(tx, &event_ids, &created_ats).await
}

/// Upsert the references of distinct events just inserted on this transaction.
async fn upsert_media_references(
    tx: &mut CommunityTx,
    events: &[(&Event, DateTime<Utc>)],
) -> Result<()> {
    let mut hashes = Vec::new();
    let mut bases = Vec::new();
    let mut masks = Vec::new();
    let mut created_ats = Vec::new();
    let mut event_ids = Vec::new();
    for (event, created_at) in events {
        let entries = buzz_core::media::extract_reference_entries(event);
        metrics::histogram!("buzz_media_reference_rows_per_event").record(entries.len() as f64);
        for ((hash, base), mask) in entries {
            hashes.push(hash);
            bases.push(base);
            masks.push(mask);
            created_ats.push(*created_at);
            event_ids.push(event.id.as_bytes().as_slice());
        }
    }
    if hashes.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO media_references \
             (community_id, sha256, url_base, event_created_at, event_id, source_mask) \
         SELECT $1, r.sha256, r.url_base, r.created_at, r.event_id, r.source_mask \
         FROM UNNEST($2::text[], $3::text[], $4::timestamptz[], $5::bytea[], $6::smallint[]) \
             AS r(sha256, url_base, created_at, event_id, source_mask) \
         ON CONFLICT (community_id, sha256, url_base, event_created_at, event_id) \
         DO UPDATE SET source_mask = media_references.source_mask | EXCLUDED.source_mask",
    )
    .bind(tx.community().as_uuid())
    .bind(&hashes)
    .bind(&bases)
    .bind(&created_ats)
    .bind(&event_ids)
    .bind(&masks)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// The channel whose TTL an event of `kind` in `channel_id` refreshes, if any.
pub(crate) fn ttl_refresh_channel(channel_id: Option<Uuid>, kind: i32) -> Option<Uuid> {
    channel_id.filter(|_| kind != KIND_CHANNEL_CREATE)
}

/// Refresh the TTL deadline of every channel that received an event in this
/// transaction. [`CommunityTx::commit`] calls this as its last work before
/// COMMIT, which keeps the deferred-trigger timing from migration 0024: the
/// deadline is computed at commit. An ephemeral channel's row lock, taken by
/// the UPDATE, is held through the remaining refreshes and the COMMIT round
/// trip; the trigger held it only inside COMMIT. A permanent channel's row is
/// never locked.
///
/// Channels are refreshed in sorted order, so two transactions that touch the
/// same channels cannot deadlock on the shared locks against an exclusive
/// waiter. Each refresh runs in its own savepoint. A failure is rolled back,
/// logged, and counted, and the event still commits, as with the trigger's
/// `EXCEPTION WHEN OTHERS`. A cancelled statement (`57014`) still rejects the
/// transaction, because plpgsql never caught it either.
pub(crate) async fn refresh_channel_ttls(
    conn: &mut PgConnection,
    community: CommunityId,
    channels: &BTreeSet<Uuid>,
) -> Result<()> {
    for &channel in channels {
        sqlx::query("SAVEPOINT channel_ttl_refresh")
            .execute(&mut *conn)
            .await?;
        match refresh_channel_ttl(conn, community, channel).await {
            Ok(()) => {
                sqlx::query("RELEASE SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
            }
            Err(error) => {
                // plpgsql `WHEN OTHERS` never caught `query_canceled`, so a
                // cancelled refresh has always rejected the event.
                if error.is_statement_cancelled() {
                    return Err(error);
                }
                sqlx::query("ROLLBACK TO SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query("RELEASE SAVEPOINT channel_ttl_refresh")
                    .execute(&mut *conn)
                    .await?;
                let reason = if sqlstate(&error).as_deref() == Some(SQLSTATE_LOCK_NOT_AVAILABLE) {
                    "lock_timeout"
                } else {
                    "error"
                };
                metrics::counter!(
                    "buzz_db_channel_ttl_refresh_failures_total",
                    "reason" => reason,
                )
                .increment(1);
                tracing::warn!(
                    error_kind = %error.kind(),
                    channel_id = %channel,
                    reason,
                    "channel TTL refresh failed; event committed without refreshing the deadline"
                );
            }
        }
    }
    Ok(())
}

async fn refresh_channel_ttl(
    conn: &mut PgConnection,
    community: CommunityId,
    channel: Uuid,
) -> Result<()> {
    // SHARED here, EXCLUSIVE in `update_channel` for TTL transitions: the same
    // total order the 0022 row lock gave, without serializing hot channels.
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(crate::channel::channel_ttl_lock_key(community, channel))
        .execute(&mut *conn)
        .await?;
    // A separate statement, so its snapshot is taken after the lock is
    // granted. `ttl_seconds IS NOT NULL` filters a permanent channel before
    // any tuple lock is taken, so its row is never locked (migration 0024).
    sqlx::query(
        "UPDATE channels \
         SET ttl_deadline = clock_timestamp() + make_interval(secs => ttl_seconds) \
         WHERE community_id = $1 AND id = $2 \
           AND ttl_seconds IS NOT NULL \
           AND archived_at IS NULL \
           AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn sqlstate(error: &DbError) -> Option<String> {
    match error.driver() {
        Some(sqlx::Error::Database(database_error)) => {
            database_error.code().map(|code| code.into_owned())
        }
        _ => None,
    }
}
