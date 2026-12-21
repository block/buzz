//! What Postgres holds for messages a search missed: the event, its latest
//! edit, its queued index updates, and the document its index should hold.
//! `buzz_search::lookup` compares that with the index.

use std::collections::{BTreeMap, HashMap};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};

use super::search_outbox::{
    bytes32, latest_edit_sql, read_documents_with_xmin, SearchDocument, SearchOutboxStore,
};
use crate::Result;

/// One message, read by [`SearchOutboxStore::lookup`].
#[derive(Debug, Clone)]
pub struct MessageRecord {
    /// The event looked up.
    pub event_id: [u8; 32],
    /// Its row, or `None` when the community has none.
    pub event: Option<EventRecord>,
    /// The document the index should hold, or `None` when it should hold
    /// none: the event is gone, deleted or of a kind the index leaves out.
    pub document: Option<SearchDocument>,
    /// Whether an index update waits in the queue.
    pub pending: bool,
    /// Whether an index update is parked after a failure.
    pub parked: bool,
}

/// The times of an event's row and of its latest edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventRecord {
    /// When the relay stored it, on the relay's clock.
    pub received_at: DateTime<Utc>,
    /// When it was deleted.
    pub deleted_at: Option<DateTime<Utc>>,
    /// Its latest live edit, the one whose text the index should hold.
    pub latest_edit: Option<EditRecord>,
}

/// The times of an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditRecord {
    /// When its author's client says it was made, which decides the latest.
    pub created_at: DateTime<Utc>,
    /// When the relay stored it, on the relay's clock.
    pub received_at: DateTime<Utc>,
}

impl SearchOutboxStore {
    /// Read the distinct `events` of `community` in one read-only snapshot,
    /// in the order given. Queued updates count when they reach the index of `generation`:
    /// the untagged ones, which go to every index written now, and the ones
    /// tagged with it. `None` is the index from before generations.
    pub async fn lookup(
        &self,
        community: CommunityId,
        events: &[[u8; 32]],
        generation: Option<i64>,
    ) -> Result<Vec<MessageRecord>> {
        let conn = crate::observability::acquire_writer(&self.pool, self.operation).await?;
        let mut tx = sqlx::Transaction::begin(
            conn,
            Some(sqlx::SqlStr::from_static(
                "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
            )),
        )
        .await?;
        let ids: Vec<&[u8]> = events.iter().map(|id| id.as_slice()).collect();

        // scope-lint: manual: events WHERE e.community_id = $1; only latest_edit_sql() is formatted
        let sql = format!(
            "SELECT e.id, e.created_at, e.received_at, e.deleted_at, \
                    edit.created_at, edit.received_at \
             FROM events e \
             LEFT JOIN LATERAL ({latest_edit}) edit ON true \
             WHERE e.community_id = $1 AND e.id = ANY($2)",
            latest_edit = latest_edit_sql("created_at, received_at"),
        );
        type EventRow = (
            Vec<u8>,
            DateTime<Utc>,
            DateTime<Utc>,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
            Option<DateTime<Utc>>,
        );
        let rows: Vec<EventRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
        let mut found = HashMap::with_capacity(rows.len());
        let mut stored = BTreeMap::new();
        for (id, created_at, received_at, deleted_at, edit_created_at, edit_received_at) in rows {
            let id = bytes32(id)?;
            stored.insert(id, created_at);
            found.insert(
                id,
                EventRecord {
                    received_at,
                    deleted_at,
                    latest_edit: edit_created_at.zip(edit_received_at).map(
                        |(created_at, received_at)| EditRecord {
                            created_at,
                            received_at,
                        },
                    ),
                },
            );
        }

        let mut documents: HashMap<[u8; 32], SearchDocument> =
            read_documents_with_xmin(&mut tx, community, &stored)
                .await?
                .into_iter()
                .map(|(document, _)| (document.event_id, document))
                .collect();

        let rows: Vec<(Vec<u8>, bool, bool)> = sqlx::query_as(
            "SELECT event_id, bool_or(parked_at IS NULL), bool_or(parked_at IS NOT NULL) \
             FROM search_outbox \
             WHERE community_id = $1 AND event_id = ANY($2) \
               AND (generation IS NULL OR generation = $3) \
             GROUP BY event_id",
        )
        .bind(community.as_uuid())
        .bind(&ids)
        .bind(generation)
        .fetch_all(&mut *tx)
        .await?;
        let mut queued = HashMap::with_capacity(rows.len());
        for (id, pending, parked) in rows {
            queued.insert(bytes32(id)?, (pending, parked));
        }
        tx.rollback().await?;

        Ok(events
            .iter()
            .map(|id| {
                let (pending, parked) = queued.get(id).copied().unwrap_or_default();
                MessageRecord {
                    event_id: *id,
                    event: found.get(id).copied(),
                    document: documents.remove(id),
                    pending,
                    parked,
                }
            })
            .collect())
    }
}
