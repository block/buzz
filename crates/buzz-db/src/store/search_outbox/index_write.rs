//! Indexing through the generic outbox: the `search.index` item and the
//! transaction a worker holds while it writes the items' documents.
//!
//! An item names one event (and, for a follow-up or a backfill, one index
//! generation). The worker re-reads the event at write time, so the item
//! carries no state and duplicates are harmless; that is also why items have
//! no dedup key: a key holds while an item is claimed, so a change that lands
//! after the worker read the event would be absorbed by the item in flight and
//! lost.
//!
//! Ordering is the legacy claim's: [`SearchOutboxStore::begin_index_write`]
//! takes the same partition advisory locks (same class, same hash) and the same
//! `search_index_version` sequence as [`super::claim_batch`], so a legacy batch
//! and a generic one never hold states of one message at once, whichever
//! order a rolling deploy runs them in.

use std::time::Duration;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;

use super::{
    read_documents_with_xmin, SearchDocument, SearchOutboxStore, CLAIM_LOCK_CLASS, CLAIM_PARTITIONS,
};
use crate::outbox::{self, NewOutboxItem};
use crate::{CommunityTx, DbError, Result};

/// The outbox kind of an item that asks for one event to be indexed.
pub const INDEX_ITEM_KIND: &str = "search.index";

/// Claims allowed before an item fails as exhausted. Only a lease that ends
/// without a finish (a worker that crashed) uses one: the handler defers every
/// transient failure, which uses none, so an outage never exhausts items.
pub const INDEX_ITEM_MAX_ATTEMPTS: i32 = 50;

/// What a `search.index` item asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRequest {
    /// The event to index, or to remove from the index when it is gone.
    pub event_id: [u8; 32],
    /// The event's signed creation time: with the id, the key of its row.
    pub event_created_at: DateTime<Utc>,
    /// The one generation to write. `None` writes every writable generation.
    pub generation: Option<i64>,
}

impl IndexRequest {
    /// The payload of the item that carries this request.
    pub fn payload(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "event_id": hex::encode(self.event_id),
            "event_created_at": self.event_created_at,
        });
        if let (Some(generation), Some(map)) = (self.generation, payload.as_object_mut()) {
            map.insert("generation".to_owned(), generation.into());
        }
        payload
    }

    /// The request an item's payload describes, or `None` if it is malformed.
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        let event_id = hex::decode(payload.get("event_id")?.as_str()?)
            .ok()?
            .try_into()
            .ok()?;
        let event_created_at =
            serde_json::from_value(payload.get("event_created_at")?.clone()).ok()?;
        let generation = match payload.get("generation") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_i64()?),
        };
        Some(Self {
            event_id,
            event_created_at,
            generation,
        })
    }
}

/// An item to queue for the generation a write could not finish.
#[derive(Debug, Clone, Copy)]
pub struct FollowUp {
    /// The channel of the item being finished, or `None` for home.
    pub channel_id: Option<Uuid>,
    /// What to write, tagged with its one generation.
    pub request: IndexRequest,
}

/// Events locked, read and versioned for one community's index write. Holds an
/// admitted transaction, so the community cannot be fenced for deletion while
/// the write runs, and the partition locks until [`IndexWrite::finish`] (or a
/// drop, which rolls back and releases them).
#[must_use = "dropping a write releases its locks; call finish()"]
pub struct IndexWrite {
    tx: CommunityTx,
    /// The current state of every locked event that is live and searchable.
    pub documents: Vec<SearchDocument>,
    /// Locked events that are gone, deleted or not searchable: their documents
    /// must be removed from the index.
    pub removed: Vec<[u8; 32]>,
    /// Events whose partition another batch holds. They were not read: ask
    /// again shortly.
    pub busy: Vec<[u8; 32]>,
    /// The next value of `search_index_version`, taken after the locks and the
    /// read, so a later batch of the same event reads a later state and gets a
    /// larger version.
    pub version: i64,
    /// How long Postgres lets this transaction sit idle before it ends the
    /// session, if it does. The write is idle time, so it must end well before.
    pub idle_limit: Option<Duration>,
}

impl IndexWrite {
    /// Queue `follow_ups` (one statement per [`outbox::MAX_BATCH`]), park a `search_outbox` row for each of `refused`,
    /// clear the parked rows `written` settles, and commit, releasing the
    /// locks. Call once the index holds what this write could write.
    ///
    /// `refused` holds one request per document an index refused for good,
    /// tagged with the generation that refused it. Its parked row is the
    /// legacy indexer's record of a refusal: the legacy parked retry tries it
    /// again, and `promote` counts the rows of the `building` generation
    /// ([`SearchOutboxStore::promote_readiness`]), so a generation that refused
    /// a document is not promoted without an operator. A refusal that already
    /// has a parked row adds none: a deferred item that is refused again on
    /// each retry keeps one row. The partition locks this write holds keep two
    /// writes of one event from both inserting it.
    ///
    /// `written` holds each `(generation, event)` the index now holds at this
    /// write's version. A parked row for the same event and generation is
    /// deleted, as the legacy indexer does on success, so a refusal a later
    /// write fixed no longer holds `promote` until the parked retry runs.
    pub async fn finish(
        mut self,
        follow_ups: &[FollowUp],
        refused: &[IndexRequest],
        written: &[(i64, [u8; 32])],
    ) -> Result<()> {
        let payloads: Vec<serde_json::Value> = follow_ups
            .iter()
            .map(|follow_up| follow_up.request.payload())
            .collect();
        let items: Vec<NewOutboxItem<'_>> = follow_ups
            .iter()
            .zip(&payloads)
            .map(|(follow_up, payload)| NewOutboxItem {
                channel_id: follow_up.channel_id,
                kind: INDEX_ITEM_KIND,
                dedup_key: None,
                payload,
                max_attempts: INDEX_ITEM_MAX_ATTEMPTS,
                run_after: Duration::ZERO,
                expires_after: None,
            })
            .collect();
        let batch = usize::try_from(outbox::MAX_BATCH).unwrap_or(1);
        for chunk in items.chunks(batch) {
            outbox::enqueue_batch_in_transaction(&mut self.tx, chunk).await?;
        }
        if !refused.is_empty() {
            let event_ids: Vec<&[u8]> = refused.iter().map(|r| r.event_id.as_slice()).collect();
            let created: Vec<DateTime<Utc>> = refused.iter().map(|r| r.event_created_at).collect();
            let generations: Vec<Option<i64>> = refused.iter().map(|r| r.generation).collect();
            sqlx::query(
                "INSERT INTO search_outbox \
                     (community_id, event_id, event_created_at, parked_at, generation) \
                 SELECT DISTINCT $1::uuid, r.event_id, r.event_created_at, now(), r.generation \
                 FROM unnest($2::bytea[], $3::timestamptz[], $4::bigint[]) \
                   AS r(event_id, event_created_at, generation) \
                 WHERE NOT EXISTS ( \
                     SELECT 1 FROM search_outbox p \
                     WHERE p.community_id = $1 AND p.event_id = r.event_id \
                       AND p.generation IS NOT DISTINCT FROM r.generation \
                       AND p.parked_at IS NOT NULL)",
            )
            .bind(self.tx.community().as_uuid())
            .bind(&event_ids)
            .bind(&created)
            .bind(&generations)
            .execute(self.tx.conn())
            .await?;
        }
        if !written.is_empty() {
            let generations: Vec<i64> = written.iter().map(|(generation, _)| *generation).collect();
            let event_ids: Vec<&[u8]> = written.iter().map(|(_, event)| event.as_slice()).collect();
            sqlx::query(
                "DELETE FROM search_outbox o \
                 USING unnest($2::bigint[], $3::bytea[]) AS w(generation, event_id) \
                 WHERE o.community_id = $1 \
                   AND o.parked_at IS NOT NULL \
                   AND o.generation = w.generation \
                   AND o.event_id = w.event_id",
            )
            .bind(self.tx.community().as_uuid())
            .bind(&generations)
            .bind(&event_ids)
            .execute(self.tx.conn())
            .await?;
        }
        self.tx.commit().await
    }
}

/// The partition of an event's queue: the same function as the claim's SQL.
fn partition(event_id: &[u8; 32]) -> i32 {
    i32::from(event_id[0]) % CLAIM_PARTITIONS
}

impl SearchOutboxStore {
    /// Lock the partitions of `requests`' events, read the events' current
    /// state and take a version. Returns `None` when the community's deletion
    /// has started (nothing to index: its rows go with the purge).
    ///
    /// The locks are the claim's: a partition a legacy batch or another write
    /// holds is not waited for; its events come back in [`IndexWrite::busy`].
    pub async fn begin_index_write(
        &self,
        community: CommunityId,
        requests: &[IndexRequest],
    ) -> Result<Option<IndexWrite>> {
        let Some(mut tx) =
            crate::begin_community_sweep_transaction(&self.pool, community, self.operation).await?
        else {
            return Ok(None);
        };
        let mut partitions: Vec<i32> = requests
            .iter()
            .map(|request| partition(&request.event_id))
            .collect();
        partitions.sort_unstable();
        partitions.dedup();
        let locked: Vec<i32> = sqlx::query_scalar(
            "SELECT p FROM unnest($3::int[]) AS p \
             WHERE pg_try_advisory_xact_lock($1, hashtext($2::text || '/' || p))",
        )
        .bind(CLAIM_LOCK_CLASS)
        .bind(community.as_uuid())
        .bind(&partitions)
        .fetch_all(tx.conn())
        .await?;

        let mut queued = std::collections::BTreeMap::new();
        let mut busy = Vec::new();
        for request in requests {
            if locked.contains(&partition(&request.event_id)) {
                queued.insert(request.event_id, request.event_created_at);
            } else {
                busy.push(request.event_id);
            }
        }
        let read = if queued.is_empty() {
            Vec::new()
        } else {
            read_documents_with_xmin(&mut tx, &queued).await?
        };
        let (version, idle_limit_ms): (i64, i64) = sqlx::query_as(
            "SELECT nextval('search_index_version'), \
                    (EXTRACT(EPOCH FROM current_setting('idle_in_transaction_session_timeout')::interval) \
                     * 1000)::bigint",
        )
        .fetch_one(tx.conn())
        .await?;
        let idle_limit = u64::try_from(idle_limit_ms)
            .ok()
            .filter(|limit| *limit > 0)
            .map(Duration::from_millis);
        let mut documents = Vec::with_capacity(read.len());
        for (document, _) in read {
            queued.remove(&document.event_id);
            documents.push(document);
        }
        Ok(Some(IndexWrite {
            tx,
            documents,
            removed: queued.into_keys().collect(),
            busy,
            version,
            idle_limit,
        }))
    }
}

/// A generation's state as the handler needs it: whether it still takes writes.
/// The registry is one global table, not a tenant's.
pub async fn generation_states(
    store: &SearchOutboxStore,
    generations: &[i64],
) -> Result<std::collections::HashMap<i64, String>> {
    if generations.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query(
        "SELECT generation, state FROM search_index_generations WHERE generation = ANY($1)",
    )
    .bind(generations)
    .fetch_all(&store.pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<i64, _>("generation")?,
                row.try_get::<String, _>("state")?,
            ))
        })
        .collect::<std::result::Result<_, DbError>>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips_with_and_without_a_generation() {
        let created = DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap_or_default();
        for generation in [None, Some(7)] {
            let request = IndexRequest {
                event_id: [9; 32],
                event_created_at: created,
                generation,
            };
            assert_eq!(
                IndexRequest::from_payload(&request.payload()),
                Some(request)
            );
        }
    }

    #[test]
    fn malformed_payloads_are_refused() {
        for payload in [
            serde_json::json!({}),
            serde_json::json!({"event_id": "zz", "event_created_at": "2024-01-01T00:00:00Z"}),
            serde_json::json!({"event_id": "00", "event_created_at": "2024-01-01T00:00:00Z"}),
            serde_json::json!({"event_id": "00".repeat(32), "event_created_at": "nope"}),
            serde_json::json!({"event_id": "00".repeat(32), "event_created_at": "2024-01-01T00:00:00Z", "generation": "x"}),
        ] {
            assert_eq!(IndexRequest::from_payload(&payload), None, "{payload}");
        }
    }

    #[test]
    fn partition_matches_the_claim_sql() {
        // `get_byte(event_id, 0) % CLAIM_PARTITIONS` in the claim's SQL.
        let mut id = [0u8; 32];
        id[0] = 200;
        assert_eq!(partition(&id), 200 % CLAIM_PARTITIONS);
    }
}
