//! Durable, owner-scoped scheduled delivery. A dispatch holds its row lock until
//! the normal message ingest has returned, serializing cancellation with sending.

#[cfg(test)]
#[path = "scheduled/postgres_tests.rs"]
mod postgres_tests;

use std::collections::BTreeMap;

use buzz_core::CommunityId;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{
    runtime::{
        begin_community_sweep_transaction, begin_community_write_transaction,
        observability::WriterOperation,
    },
    AdmittedTx, Db, DbError, Result,
};

const MAX_DISPATCH_ATTEMPTS: i32 = 12;
const ACTIVE_LIMIT: i64 = 256;
const OWNER_LIMIT: i64 = 4096;
const RETAIN_SECONDS: i64 = 120 * 86_400;

/// A scheduled message; the signed event is never returned to another owner.
#[derive(Debug, Clone, Serialize)]
pub struct ScheduledMessage {
    /// Caller-generated idempotency key.
    pub id: Uuid,
    /// Compare-and-swap revision.
    pub revision: i64,
    /// Exact user-signed event to publish.
    pub event: serde_json::Value,
    /// Unix seconds chosen for delivery.
    pub send_at: i64,
    /// Scheduled, sent, failed or cancelled.
    pub status: String,
    /// Sanitized delivery failure, if any.
    pub error: Option<String>,
}

fn row_message(row: &sqlx::postgres::PgRow) -> Result<ScheduledMessage> {
    Ok(ScheduledMessage {
        id: row.try_get("id")?,
        revision: row.try_get("revision")?,
        event: row.try_get("event")?,
        send_at: row.try_get("send_at")?,
        status: row.try_get("status")?,
        error: row.try_get("error")?,
    })
}

fn conflict() -> DbError {
    DbError::InvalidData("scheduled-message-conflict".into())
}

/// Worker-owned admitted transaction. Dropping it rolls back the claim.
pub struct ScheduledDispatch {
    tx: Option<AdmittedTx>,
    pool: sqlx::PgPool,
    community: CommunityId,
    owner: Vec<u8>,
    /// Exact queued message.
    pub message: ScheduledMessage,
    attempts: i32,
}

impl ScheduledDispatch {
    /// Community admitted by the held transaction.
    pub fn community(&self) -> CommunityId {
        self.community
    }

    /// Recheck membership while locking it through the event insert.
    pub async fn lock_access(&mut self, channel: Uuid, require_relay_member: bool) -> Result<()> {
        let mut tx = self.tx.take().ok_or_else(conflict)?;
        let result =
            lock_scheduled_access(&mut tx, &self.owner, channel, require_relay_member).await;
        // Storage errors can abort the SQL transaction. Let the retry path
        // reacquire its exact revision in a fresh transaction in that case.
        if matches!(result, Ok(()) | Err(DbError::AccessDenied(_))) {
            self.tx = Some(tx);
        }
        result
    }

    /// Commit delivery, a permanent refusal, or a bounded transient backoff.
    pub async fn finish(mut self, status: &str, error: Option<&str>) -> Result<()> {
        if !matches!(status, "sent" | "failed" | "scheduled") {
            return Err(conflict());
        }
        let mut tx = if let Some(tx) = self.tx.take() {
            tx
        } else {
            // Persistence failure rolls its transaction back. Reacquire only
            // this unchanged pending revision to record retry state; a cancel,
            // edit, or successful concurrent delivery must win unchanged.
            if status == "sent" {
                return Ok(());
            }
            let mut tx = begin_community_write_transaction(
                &self.pool,
                self.community,
                WriterOperation::EventWrite,
            )
            .await?;
            let row = sqlx::query("SELECT attempts FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND id=$3 AND revision=$4 AND event=$5 AND status='scheduled' FOR UPDATE SKIP LOCKED")
                .bind(self.community.as_uuid()).bind(&self.owner).bind(self.message.id)
                .bind(self.message.revision).bind(&self.message.event).fetch_optional(tx.conn()).await?;
            let Some(row) = row else {
                return Ok(());
            };
            self.attempts = row.try_get("attempts")?;
            tx
        };
        let (status, error) = if status == "scheduled" && self.attempts + 1 >= MAX_DISPATCH_ATTEMPTS
        {
            (
                "failed",
                Some("Delivery could not be completed. Review and try again."),
            )
        } else {
            (status, error)
        };
        let delay = 2_i64.pow((self.attempts as u32).min(8));
        sqlx::query("WITH outcome AS (SELECT clock_timestamp() AS observed)
            UPDATE scheduled_messages SET status=$4, error=$5, attempts=attempts+1,
              next_attempt_at=CASE WHEN $4='scheduled' THEN ceil(extract(epoch FROM observed))::bigint+$6
                                   ELSE next_attempt_at END, updated_at=observed
            FROM outcome WHERE community_id=$1 AND owner=$2 AND id=$3")
            .bind(self.community.as_uuid()).bind(&self.owner).bind(self.message.id).bind(status).bind(error).bind(delay)
            .execute(tx.conn()).await?;
        tx.commit().await
    }

    /// Store the approved message, mentions, thread counters, push work and sent
    /// state on the claim transaction. A lost claim can never publish afterward.
    /// Pending queue timestamps reserve the replica fence until this commit.
    #[cfg(test)]
    async fn persist(
        &mut self,
        event: &nostr::Event,
        channel: Uuid,
        thread: Option<crate::event::ThreadMetadataParams<'_>>,
    ) -> Result<(buzz_core::StoredEvent, bool)> {
        self.persist_with(event, channel, async |tx| {
            crate::event::insert_event_with_thread_metadata_in_transaction(
                tx,
                event,
                Some(channel),
                thread,
            )
            .await
        })
        .await
    }

    /// Commit a scheduled event using the ordinary conversation writer and its
    /// transactional side effects, including visibility snapshots for DMs.
    pub async fn persist_with<T, E>(
        &mut self,
        event: &nostr::Event,
        channel: Uuid,
        write: impl AsyncFnOnce(&mut AdmittedTx) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<DbError>,
    {
        if event.kind.as_u16() != 9
            || serde_json::to_value(event).map_err(DbError::from)? != self.message.event
        {
            return Err(conflict().into());
        }
        let mut tx = self.tx.take().ok_or_else(conflict)?;
        // The probe caps its wall below all pending reservations before
        // publishing a heartbeat, so only this exact event may bypass the floor.
        tx.authorize_scheduled_event(event.id);
        let result = write(&mut tx).await?;
        lock_active_destination(&mut tx, channel).await?;
        sqlx::query("UPDATE scheduled_messages SET status='sent',error=NULL,updated_at=clock_timestamp() WHERE community_id=$1 AND owner=$2 AND id=$3")
            .bind(self.community.as_uuid()).bind(&self.owner).bind(self.message.id).execute(tx.conn()).await.map_err(DbError::from)?;
        tx.commit().await?;
        Ok(result)
    }
}

impl Db {
    /// Return all active items (capped at creation) and the last 100 sent items.
    pub async fn scheduled_list(
        &self,
        community: CommunityId,
        owner: &[u8],
    ) -> Result<Vec<ScheduledMessage>> {
        let rows = sqlx::query("(SELECT id,revision,event,send_at,status,error FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND status IN ('scheduled','failed') ORDER BY send_at,id LIMIT 256) UNION ALL (SELECT id,revision,event,send_at,status,error FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND status='sent' ORDER BY send_at DESC,id LIMIT 100)")
            .bind(community.as_uuid()).bind(owner).fetch_all(&self.pool).await?;
        rows.iter().map(row_message).collect()
    }

    /// Recognize an exact committed operation before retry-time freshness checks.
    /// No write is performed, and cancelled or superseded operations never replay.
    pub async fn scheduled_replayed(
        &self,
        community: CommunityId,
        owner: &[u8],
        id: Uuid,
        expected: Option<i64>,
        event: &serde_json::Value,
    ) -> Result<bool> {
        let revision = match expected {
            Some(value) => match value.checked_add(1) {
                Some(value) => value,
                None => return Ok(false),
            },
            None => 1,
        };
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND id=$3 AND revision=$4 AND event=$5 AND status IN ('scheduled','sent','failed'))")
            .bind(community.as_uuid()).bind(owner).bind(id).bind(revision).bind(event)
            .fetch_one(&self.pool).await?)
    }

    /// Insert/update/cancel under the owner's lock, using an explicit revision.
    /// Identical retries succeed after an acknowledgement was lost.
    #[allow(clippy::too_many_arguments)]
    pub async fn scheduled_mutate(
        &self,
        community: CommunityId,
        owner: &[u8],
        id: Uuid,
        expected: Option<i64>,
        event: Option<&serde_json::Value>,
        send_at: i64,
    ) -> Result<()> {
        let mut tx =
            begin_community_write_transaction(&self.pool, community, WriterOperation::EventWrite)
                .await?;
        let key = format!("scheduled:{community}:{}", hex::encode(owner));
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(key)
            .execute(tx.conn())
            .await?;
        let existing = sqlx::query("SELECT id,revision,event,event_id,send_at,status,error FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND id=$3 FOR UPDATE")
            .bind(community.as_uuid()).bind(owner).bind(id).fetch_optional(tx.conn()).await?;
        let event_id = event
            .map(|v| {
                v["id"]
                    .as_str()
                    .and_then(|s| hex::decode(s).ok())
                    .ok_or_else(conflict)
            })
            .transpose()?;
        if let Some(row) = existing {
            let current = row_message(&row)?;
            let acknowledged_revision = match expected {
                Some(revision) => revision.checked_add(1),
                None => Some(1),
            };
            if current.status != "cancelled"
                && acknowledged_revision == Some(current.revision)
                && event.is_some_and(|v| *v == current.event)
                && current.send_at == send_at
            {
                return tx.commit().await;
            }
            if event.is_none()
                && current.status == "cancelled"
                && expected == Some(current.revision - 1)
            {
                return tx.commit().await;
            }
            if expected != Some(current.revision)
                || !matches!(current.status.as_str(), "scheduled" | "failed")
            {
                return Err(conflict());
            }
            let stored: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)",
            )
            .bind(community.as_uuid())
            .bind(row.try_get::<Vec<u8>, _>("event_id")?)
            .fetch_one(tx.conn())
            .await?;
            if stored {
                sqlx::query("UPDATE scheduled_messages SET status='sent',error=NULL,updated_at=clock_timestamp() WHERE community_id=$1 AND owner=$2 AND id=$3")
                    .bind(community.as_uuid()).bind(owner).bind(id).execute(tx.conn()).await?;
                tx.commit().await?;
                return Err(conflict());
            }
            if event.is_none() {
                sqlx::query(
                    "UPDATE scheduled_messages SET revision=revision+1, event='null'::jsonb,
                    status='cancelled', error=NULL, attempts=0, updated_at=clock_timestamp()
                    WHERE community_id=$1 AND owner=$2 AND id=$3",
                )
                .bind(community.as_uuid())
                .bind(owner)
                .bind(id)
                .execute(tx.conn())
                .await?;
                return tx.commit().await;
            }
            validate_reservation(&mut tx, owner, event, send_at).await?;
            if event_id.is_some() {
                let duplicate: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND event_id=$3 AND id<>$4)")
                    .bind(community.as_uuid()).bind(owner).bind(&event_id).bind(id).fetch_one(tx.conn()).await?;
                if duplicate {
                    return Err(conflict());
                }
            }
            sqlx::query("UPDATE scheduled_messages SET revision=revision+1, event=$4, event_id=$5, send_at=$6, next_attempt_at=$6, status='scheduled', error=NULL, attempts=0, updated_at=now() WHERE community_id=$1 AND owner=$2 AND id=$3")
                .bind(community.as_uuid()).bind(owner).bind(id).bind(event).bind(event_id).bind(send_at)
                .execute(tx.conn()).await?;
        } else {
            if expected.is_some() || event.is_none() {
                return Err(conflict());
            }
            validate_reservation(&mut tx, owner, event, send_at).await?;
            let (active, total): (i64, i64) = sqlx::query_as(
                "SELECT count(*) FILTER (WHERE status IN ('scheduled','failed')), count(*)
                 FROM (SELECT status FROM scheduled_messages WHERE community_id=$1 AND owner=$2 LIMIT $3) owned")
                .bind(community.as_uuid()).bind(owner).bind(OWNER_LIMIT).fetch_one(tx.conn()).await?;
            if active >= ACTIVE_LIMIT || total >= OWNER_LIMIT {
                return Err(DbError::InvalidData("scheduled-message-limit".into()));
            }
            let inserted = sqlx::query("INSERT INTO scheduled_messages(community_id,owner,id,event,event_id,send_at,next_attempt_at) VALUES($1,$2,$3,$4,$5,$6,$6) ON CONFLICT (community_id,owner,event_id) DO NOTHING")
                .bind(community.as_uuid()).bind(owner).bind(id).bind(event).bind(event_id).bind(send_at).execute(tx.conn()).await?;
            if inserted.rows_affected() != 1 {
                return Err(conflict());
            }
        }
        tx.commit().await
    }

    /// Remove an indexed, bounded batch of stale terminal rows under tenant admission.
    pub async fn scheduled_prune(&self) -> Result<()> {
        let candidates: Vec<(Uuid, Vec<u8>, Uuid)> = sqlx::query_as(
            "SELECT s.community_id,s.owner,s.id FROM scheduled_messages s
             JOIN communities c ON c.id=s.community_id
             WHERE s.status IN ('cancelled','sent') AND c.deletion_state='active' AND c.deleted_at IS NULL
               AND GREATEST(s.send_at,ceil(extract(epoch FROM s.updated_at AT TIME ZONE 'UTC'))::bigint)
                   <= floor(extract(epoch FROM statement_timestamp()))::bigint-$1
             ORDER BY GREATEST(s.send_at,ceil(extract(epoch FROM s.updated_at AT TIME ZONE 'UTC'))::bigint)
             LIMIT 100",
        )
        .bind(RETAIN_SECONDS)
        .fetch_all(&self.pool)
        .await?;
        let mut communities: BTreeMap<Uuid, (Vec<Vec<u8>>, Vec<Uuid>)> = BTreeMap::new();
        for (community, owner, id) in candidates {
            let (owners, ids) = communities.entry(community).or_default();
            owners.push(owner);
            ids.push(id);
        }
        for (community, (owners, ids)) in communities {
            let Some(mut tx) = begin_community_sweep_transaction(
                &self.pool,
                CommunityId::from_uuid(community),
                WriterOperation::EventWrite,
            )
            .await?
            else {
                continue;
            };
            sqlx::query(
                "WITH expired AS (
                    SELECT s.owner,s.id FROM scheduled_messages s JOIN unnest($2::bytea[],$3::uuid[])
                       AS candidates(owner,id) USING(owner,id)
                    WHERE s.community_id=$1 AND s.status IN ('cancelled','sent')
                      AND GREATEST(s.send_at,ceil(extract(epoch FROM s.updated_at AT TIME ZONE 'UTC'))::bigint)
                          <= floor(extract(epoch FROM statement_timestamp()))::bigint-$4
                    FOR UPDATE OF s SKIP LOCKED
                 )
                 DELETE FROM scheduled_messages s USING expired e
                 WHERE s.community_id=$1 AND s.owner=e.owner AND s.id=e.id",
            )
            .bind(community).bind(owners).bind(ids).bind(RETAIN_SECONDS)
            .execute(tx.conn()).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Bounded fleet scan; each candidate is rechecked under admission and lock.
    pub async fn scheduled_due(
        &self,
        now: i64,
    ) -> Result<Vec<(CommunityId, String, Vec<u8>, Uuid)>> {
        let rows = sqlx::query("SELECT s.community_id,c.host,s.owner,s.id FROM scheduled_messages s JOIN communities c ON c.id=s.community_id WHERE s.status='scheduled' AND s.next_attempt_at<=$1 AND c.deletion_state='active' ORDER BY s.next_attempt_at LIMIT 100")
            .bind(now).fetch_all(&self.pool).await?;
        rows.iter()
            .map(|r| {
                Ok((
                    CommunityId::from_uuid(r.try_get("community_id")?),
                    r.try_get("host")?,
                    r.try_get("owner")?,
                    r.try_get("id")?,
                ))
            })
            .collect()
    }

    /// Claim a due item on one worker. Other workers skip the held row.
    pub async fn scheduled_claim(
        &self,
        community: CommunityId,
        owner: &[u8],
        id: Uuid,
        now: i64,
    ) -> Result<Option<ScheduledDispatch>> {
        let mut tx =
            begin_community_write_transaction(&self.pool, community, WriterOperation::EventWrite)
                .await?;
        tx.set_push_enqueue(self.push_enqueue.clone());
        let row = sqlx::query("SELECT id,revision,event,send_at,status,error,attempts FROM scheduled_messages WHERE community_id=$1 AND owner=$2 AND id=$3 AND status='scheduled' AND next_attempt_at<=$4 FOR UPDATE SKIP LOCKED")
            .bind(community.as_uuid()).bind(owner).bind(id).bind(now).fetch_optional(tx.conn()).await?;
        row.map(|r| {
            Ok(ScheduledDispatch {
                message: row_message(&r)?,
                attempts: r.try_get("attempts")?,
                tx: Some(tx),
                pool: self.pool.clone(),
                community,
                owner: owner.to_vec(),
            })
        })
        .transpose()
    }
}

// A new reservation must be newer than every previously proved fence wall.
// Use the writer's clock, including after lock waits; host clock skew must not
// admit an event behind an already published replica completeness proof.
async fn validate_reservation(
    tx: &mut AdmittedTx,
    owner: &[u8],
    event: Option<&serde_json::Value>,
    send_at: i64,
) -> Result<()> {
    let Some(event) = event else {
        return Ok(());
    };
    let created = event["created_at"].as_i64().ok_or_else(conflict)?;
    let now: i64 =
        sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            .fetch_one(tx.conn())
            .await?;
    if send_at < now - 300
        || send_at > now + 120 * 86_400
        || created < send_at - 300
        || created > send_at + 5
    {
        return Err(conflict());
    }
    let channel = event["tags"]
        .as_array()
        .and_then(|tags| tags.iter().find(|tag| tag[0] == "h"))
        .and_then(|tag| tag[1].as_str())
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(conflict)?;
    require_schedule_member(tx, owner, channel).await
}

async fn lock_scheduled_access(
    tx: &mut AdmittedTx,
    owner: &[u8],
    channel: Uuid,
    require_relay_member: bool,
) -> Result<()> {
    let community = tx.community();
    if require_relay_member {
        // Relay membership writers lock or update this row before revocation.
        let member = sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=$2 FOR SHARE",
        )
        .bind(community.as_uuid())
        .bind(hex::encode(owner))
        .fetch_optional(tx.conn())
        .await?;
        if member.is_none() {
            return Err(DbError::AccessDenied(
                "scheduled relay membership required".into(),
            ));
        }
    }
    // A DM writer can reuse this shared membership lock without an upgrade.
    // Defer the TTL and channel row locks until after the thread writes.
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), community, channel)
        .await?;
    require_schedule_member(tx, owner, channel).await
}

async fn lock_active_destination(tx: &mut AdmittedTx, channel: Uuid) -> Result<()> {
    // Ordinary message inserts lock the thread counters before refreshing
    // the channel TTL. Taking either of these locks before the insert can
    // deadlock an ordinary reply that already holds the parent counter row.
    crate::channel_members::lock_channel_ttl_shared_in_transaction(tx, channel).await?;
    let active = sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM channels WHERE community_id=$1 AND id=$2
         AND deleted_at IS NULL AND archived_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(tx.community().as_uuid())
    .bind(channel)
    .fetch_optional(tx.conn())
    .await?;
    if active.is_none() {
        return Err(DbError::AccessDenied(
            "scheduled conversation is unavailable".into(),
        ));
    }
    Ok(())
}

async fn require_schedule_member(tx: &mut AdmittedTx, owner: &[u8], channel: Uuid) -> Result<()> {
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM channel_members cm
            JOIN channels c ON c.community_id=cm.community_id AND c.id=cm.channel_id
            WHERE cm.community_id=$1 AND cm.channel_id=$2 AND cm.pubkey=$3
              AND cm.removed_at IS NULL AND cm.role<>'guest' AND c.deleted_at IS NULL
        )",
    )
    .bind(tx.community().as_uuid())
    .bind(channel)
    .bind(owner)
    .fetch_one(tx.conn())
    .await?;
    if !allowed {
        return Err(DbError::AccessDenied(
            "scheduled conversation membership required".into(),
        ));
    }
    Ok(())
}
