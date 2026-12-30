//! An example backfill definition: a template for new definitions and a way
//! to exercise the backfill lifecycle and admin screens without changing data.
//!
//! [`EventsWalk`] walks every row of `events` in primary-key order and
//! changes nothing. Each method marks where a real definition does its work.
//! The relay registers it only when `BUZZ_EXAMPLE_BACKFILL` is on (see
//! `docs/data-backfills.md`, "Writing a definition").

use std::num::NonZeroU32;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::definition::{Backfill, BackfillTx, BoxFuture, StepResult};
use super::types::{BackfillId, Batch, BatchProgress, InvalidBackfillId, StepError, Validation};

#[cfg(test)]
mod postgres_tests;

/// The example's stable ID. A real definition gets a new ID whenever its
/// source set, ordering, mutation or validation changes.
pub const EXAMPLE_BACKFILL_ID: &str = "example.events-walk.v1";

/// Events one batch covers.
const BATCH_LIMIT: NonZeroU32 = match NonZeroU32::new(500) {
    Some(limit) => limit,
    None => panic!("the batch limit is not zero"),
};

/// A position in `events`: its primary key, in the same column order, so the
/// row comparisons can use each monthly partition's primary-key index. The
/// leading `community_id` gives no time cutoff, so a batch reads every
/// partition. The derived order compares fields in declaration order and
/// matches PostgreSQL's: `Uuid` and lowercase hex compare bytewise, like
/// `uuid` and `bytea`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EventPosition {
    /// The event's community.
    pub community_id: Uuid,
    /// The event's `created_at`.
    pub created_at: DateTime<Utc>,
    /// The event ID, as lowercase hex.
    pub id: String,
}

impl EventPosition {
    pub(super) fn from_row((community_id, created_at, id): (Uuid, DateTime<Utc>, Vec<u8>)) -> Self {
        Self {
            community_id,
            created_at,
            id: hex::encode(id),
        }
    }

    /// The SQL key. Positions come only from this definition, so a bad ID is
    /// a defect: block the backfill instead of retrying it.
    pub(super) fn key(&self) -> StepResult<(Uuid, DateTime<Utc>, Vec<u8>)> {
        let id = hex::decode(&self.id)
            .map_err(|_| StepError::blocked("event position id is not hex"))?;
        Ok((self.community_id, self.created_at, id))
    }
}

/// Walks every event through the bound and changes nothing.
pub struct EventsWalk {
    id: BackfillId,
    limit: NonZeroU32,
}

impl EventsWalk {
    /// The example definition.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(EXAMPLE_BACKFILL_ID)?,
            limit: BATCH_LIMIT,
        })
    }

    /// The example with a smaller batch, so tests cover several batches.
    #[cfg(test)]
    fn with_batch_limit(limit: NonZeroU32) -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            limit,
            ..Self::new()?
        })
    }
}

impl Backfill for EventsWalk {
    type Position = EventPosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "Example: walks every event in primary-key order and changes nothing."
    }

    fn batch_limit(&self) -> NonZeroU32 {
        self.limit
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<EventPosition>>> {
        Box::pin(async move {
            // The greatest key now. The walk covers every key through this
            // fence, not every row that existed at capture: an event written
            // later in a community that sorts lower falls inside it, and a
            // batch walks it if it sorts after the checkpoint. Batch and
            // validation reads see live data. A real definition makes its
            // write path keep new rows correct, so it never depends on which
            // side of the fence they land.
            // scope-lint: fleet: the example walks every community's events and only reads
            let row = sqlx::query_as::<_, (Uuid, DateTime<Utc>, Vec<u8>)>(
                "SELECT community_id, created_at, id FROM events \
                 ORDER BY community_id DESC, created_at DESC, id DESC LIMIT 1",
            )
            .fetch_optional(tx.conn())
            .await?;
            Ok(row.map(EventPosition::from_row))
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, EventPosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<EventPosition>>> {
        Box::pin(async move {
            let (through_community, through_created, through_id) = batch.through.key()?;
            let limit = i64::from(batch.limit.get());
            // Read the next keys after the checkpoint, through the bound.
            let rows = match batch.after.map(EventPosition::key).transpose()? {
                None => {
                    // scope-lint: fleet: the example walks every community's events and only reads
                    sqlx::query_as::<_, (Uuid, DateTime<Utc>, Vec<u8>)>(
                        "SELECT community_id, created_at, id FROM events \
                         WHERE (community_id, created_at, id) <= ($1, $2, $3) \
                         ORDER BY community_id, created_at, id LIMIT $4",
                    )
                    .bind(through_community)
                    .bind(through_created)
                    .bind(&through_id)
                    .bind(limit)
                    .fetch_all(tx.conn())
                    .await?
                }
                Some((after_community, after_created, after_id)) => {
                    // scope-lint: fleet: the example walks every community's events and only reads
                    sqlx::query_as::<_, (Uuid, DateTime<Utc>, Vec<u8>)>(
                        "SELECT community_id, created_at, id FROM events \
                         WHERE (community_id, created_at, id) > ($1, $2, $3) \
                           AND (community_id, created_at, id) <= ($4, $5, $6) \
                         ORDER BY community_id, created_at, id LIMIT $7",
                    )
                    .bind(after_community)
                    .bind(after_created)
                    .bind(&after_id)
                    .bind(through_community)
                    .bind(through_created)
                    .bind(&through_id)
                    .bind(limit)
                    .fetch_all(tx.conn())
                    .await?
                }
            };
            // A real definition repairs these rows here, in this transaction.
            // Before it writes a community's rows it calls
            // `tx.admit_community(..)`: skip the rows on `Ok(false)` and
            // return the error on `Err`, so the batch rolls back and retries.
            // The example writes nothing, so it admits nothing.
            let items = u32::try_from(rows.len())
                .map_err(|_| StepError::blocked("batch returned more rows than u32"))?;
            Ok(BatchProgress {
                last: rows.into_iter().last().map(EventPosition::from_row),
                items,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a EventPosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let (community, created, id) = bound.key()?;
            // A real definition checks that no row through the bound still
            // needs repair. The example checks an invariant the write path
            // keeps: every event ID is 32 bytes.
            // scope-lint: fleet: the example validates every community's events and only reads
            let malformed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM events \
                 WHERE (community_id, created_at, id) <= ($1, $2, $3) \
                   AND octet_length(id) <> 32",
            )
            .bind(community)
            .bind(created)
            .bind(&id)
            .fetch_one(tx.conn())
            .await?;
            Ok(if malformed == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{malformed} events have an ID that is not 32 bytes"
                ))
            })
        })
    }
}
