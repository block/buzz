//! Backfill: queue a `reminder.due` item for every pending reminder that has
//! none.
//!
//! A relay that stores a reminder (`kind:30300` with a `not_before` tag) queues
//! its due item in the same transaction ([`crate::reminder`]). Reminders stored
//! by relays that predate the queue have no item. Until now a scan in the
//! relay found them and queued their items. This definition does that once,
//! under the framework, so the scan can be deleted.
//!
//! The source set is every live, undelivered reminder, in the order of the
//! partial index `idx_events_not_before`: `(community_id, not_before)`, then
//! `created_at` and `id` to make the position total. A batch reads one page of
//! positions after the checkpoint, through the bound, whatever their items,
//! so its cost does not depend on how many items are missing. For each row on
//! the page that has no item it queues one, with the dedup key and payload the
//! writer uses ([`crate::reminder`]), in the row's channel (the home for a
//! reminder with none), due at `not_before`, at once when that is past. A row
//! that already has an item, in any state, queues nothing, so a rerun, and a
//! reminder the writer queued, change nothing. A reminder that was replaced,
//! deleted or delivered is not in the source set: the worker would finish its
//! item without publishing anyway.
//!
//! An archived community is covered like any other: the worker defers its items
//! until it is unarchived, and a reminder without an item would be lost then.
//!
//! The queued item and the event row stay independent. The worker still reads
//! the row when the item runs and claims it with `events.delivered_at`, so a
//! reminder delivered or replaced after its item was queued is never published
//! twice or late.
//!
//! Start it only after every relay that writes reminders queues their items.
//! A relay that still writes reminders without items after the bound is
//! captured is only partly caught. Such a row at a position the walk already
//! passed (below the checkpoint) is never visited, and validation, which reads
//! every position through the bound, fails on it. Such a row above the bound is
//! neither visited nor validated, so the backfill can complete while it has no
//! item. Completion alone therefore does not prove every reminder is covered:
//! [`Db::reminder_due_backfill_readiness`] is the proof the scan can go. It
//! reads every reminder now, whatever its position, and also counts a reminder
//! whose only items ended without delivering (failed or exhausted), which no
//! worker will claim again.

use std::num::NonZeroU32;

use buzz_core::kind::KIND_EVENT_REMINDER;
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::backfill::{
    Backfill, BackfillId, BackfillState, BackfillTx, Batch, BatchProgress, BoxFuture,
    InvalidBackfillId, StepError, StepResult, Validation,
};
use super::outbox::{enqueue_many_in_backfill, BackfillItem};
use super::reminder::{due_payload, REMINDER_DUE_KIND, REMINDER_MAX_ATTEMPTS};
use crate::{channel_from_db, Db, Result, Scope, HOME_CHANNEL_ID};

/// The stable ID. Changing the source set, order, mutation or validation
/// needs a new ID.
pub const REMINDER_DUE_BACKFILL_ID: &str = "reminder.due_items.v1";

/// Most reminders one batch reads.
const BATCH_LIMIT: u32 = 500;

/// A pending reminder's place in the walk. The derived order is the order of
/// the walk: `community_id`, `not_before`, `created_at`, then the event id,
/// compared as lowercase hex, which is how PostgreSQL orders the bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReminderDuePosition {
    community_id: Uuid,
    not_before: i64,
    created_at: DateTime<Utc>,
    id: String,
}

/// A position as SQL binds it.
type Key = (Uuid, i64, DateTime<Utc>, Vec<u8>);

impl ReminderDuePosition {
    fn from_row((community_id, not_before, created_at, id): Key) -> Self {
        Self {
            community_id,
            not_before,
            created_at,
            id: hex::encode(id),
        }
    }

    /// Positions come only from this definition, so a bad id is a defect:
    /// block the backfill instead of retrying it.
    fn key(&self) -> StepResult<Key> {
        let id = hex::decode(&self.id)
            .map_err(|_| StepError::blocked("reminder position id is not hex"))?;
        Ok((self.community_id, self.not_before, self.created_at, id))
    }
}

/// The definition. See the module documentation.
pub struct ReminderDueItems {
    id: BackfillId,
}

impl ReminderDueItems {
    /// The definition, with its stable ID.
    pub fn new() -> std::result::Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(REMINDER_DUE_BACKFILL_ID)?,
        })
    }
}

/// A row of a page: its position, its channel, and whether it lacks an item.
type PageRow = (Uuid, i64, DateTime<Utc>, Vec<u8>, Option<Uuid>, bool);

impl Backfill for ReminderDueItems {
    type Position = ReminderDuePosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "queue a due item for every pending reminder that has none"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<ReminderDuePosition>>> {
        Box::pin(async move {
            // scope-lint: fleet: the bound covers every community's pending reminders
            let last: Option<Key> = sqlx::query_as(
                "SELECT community_id, not_before, created_at, id FROM events \
                 WHERE kind = $1 AND not_before IS NOT NULL \
                   AND deleted_at IS NULL AND delivered_at IS NULL \
                 ORDER BY community_id DESC, not_before DESC, created_at DESC, id DESC LIMIT 1",
            )
            .bind(KIND_EVENT_REMINDER as i32)
            .fetch_optional(tx.conn())
            .await?;
            Ok(last.map(ReminderDuePosition::from_row))
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, ReminderDuePosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<ReminderDuePosition>>> {
        Box::pin(async move {
            let through = batch.through.key()?;
            // Strictly after the checkpoint, or from the first row.
            let (from, from_inclusive) = match batch.after {
                Some(after) => (after.key()?, false),
                None => (min_key(), true),
            };
            let page = page_rows(
                tx.conn(),
                &from,
                from_inclusive,
                &through,
                i64::from(batch.limit.get()),
            )
            .await?;
            let Some(last) = page.last() else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            let last_position =
                ReminderDuePosition::from_row((last.0, last.1, last.2, last.3.clone()));
            let now = Utc::now().timestamp();
            // A reminder that has an item changes nothing, so its community
            // is not admitted: a deletion that may still be aborted must not
            // hold up the repair of the others. A community that is gone is
            // skipped, because its deletion removes the rows. One that is
            // being deleted defers the batch.
            let mut items = Vec::new();
            let mut admitted: Option<(Uuid, bool)> = None;
            for (community_id, not_before, created_at, id, channel_id, needs_item) in &page {
                if !needs_item {
                    continue;
                }
                let active = match admitted {
                    Some((current, active)) if current == *community_id => active,
                    _ => {
                        let active = tx
                            .admit_community(CommunityId::from_uuid(*community_id))
                            .await?;
                        admitted = Some((*community_id, active));
                        active
                    }
                };
                if !active {
                    continue;
                }
                let dedup_key = hex::encode(id);
                items.push(BackfillItem {
                    community: CommunityId::from_uuid(*community_id),
                    channel_id: channel_from_db(*channel_id),
                    payload: due_payload(&dedup_key, *created_at),
                    dedup_key,
                    run_after_secs: u64::try_from(not_before.saturating_sub(now)).unwrap_or(0),
                });
            }
            enqueue_many_in_backfill(tx.conn(), REMINDER_DUE_KIND, REMINDER_MAX_ATTEMPTS, &items)
                .await?;
            let covered = u32::try_from(page.len())
                .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
            Ok(BatchProgress {
                last: Some(last_position),
                items: covered,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a ReminderDuePosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let missing = count_without_item(tx.conn(), &bound.key()?).await?;
            Ok(if missing == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{missing} pending reminders through the bound have no due item"
                ))
            })
        })
    }
}

/// The smallest key, to start the first batch from.
fn min_key() -> Key {
    (Uuid::nil(), i64::MIN, DateTime::UNIX_EPOCH, Vec::new())
}

/// The page of a batch. The two-column row comparisons are what the partial
/// index `idx_events_not_before` serves; the four-column ones fix the exact
/// position, with the event id as the unique tiebreaker, so reminders that
/// share a community, due time and `created_at` are each visited once.
const PAGE_SQL: &str = "SELECT e.community_id, e.not_before, e.created_at, e.id, e.channel_id, \
                NOT EXISTS (SELECT 1 FROM outbox o \
                            WHERE o.community_id = e.community_id \
                              AND o.channel_id = COALESCE(e.channel_id, $12) \
                              AND o.kind = $13 \
                              AND o.dedup_key = encode(e.id, 'hex')) \
         FROM events e \
         WHERE e.kind = $1 AND e.not_before IS NOT NULL \
           AND e.deleted_at IS NULL AND e.delivered_at IS NULL \
           AND (e.community_id, e.not_before) >= ($2, $3) \
           AND (e.community_id, e.not_before, e.created_at, e.id) >= ($2, $3, $4, $5) \
           AND ($6 OR (e.community_id, e.not_before, e.created_at, e.id) <> ($2, $3, $4, $5)) \
           AND (e.community_id, e.not_before) <= ($7, $8) \
           AND (e.community_id, e.not_before, e.created_at, e.id) <= ($7, $8, $9, $10) \
         ORDER BY e.community_id, e.not_before, e.created_at, e.id LIMIT $11";

/// Up to `limit` pending reminders in `[from, through]` (`(from, through]`
/// when `from_inclusive` is false), in walk order, each with whether it lacks
/// a due item. The two-column prefix comparisons are what the partial index
/// serves; the four-column ones fix the exact position.
async fn page_rows(
    conn: &mut PgConnection,
    from: &Key,
    from_inclusive: bool,
    through: &Key,
    limit: i64,
) -> StepResult<Vec<PageRow>> {
    // scope-lint: fleet: a batch pages across communities and admits each one it repairs
    let rows = sqlx::query_as(PAGE_SQL)
        .bind(KIND_EVENT_REMINDER as i32)
        .bind(from.0)
        .bind(from.1)
        .bind(from.2)
        .bind(&from.3)
        .bind(from_inclusive)
        .bind(through.0)
        .bind(through.1)
        .bind(through.2)
        .bind(&through.3)
        .bind(limit)
        .bind(HOME_CHANNEL_ID)
        .bind(REMINDER_DUE_KIND)
        .fetch_all(conn)
        .await?;
    Ok(rows)
}

/// Pending reminders that have no due item, through `bound`, in every
/// community. An item in any state counts as covered: it holds the dedup key.
async fn count_without_item(
    conn: &mut PgConnection,
    bound: &Key,
) -> std::result::Result<i64, sqlx::Error> {
    let through = bound;
    // scope-lint: fleet: the check covers every community's pending reminders
    let count = sqlx::query_scalar(
        "SELECT count(*) FROM events e \
         WHERE e.kind = $1 AND e.not_before IS NOT NULL \
           AND e.deleted_at IS NULL AND e.delivered_at IS NULL \
           AND (e.community_id, e.not_before, e.created_at, e.id) <= ($2, $3, $4, $5) \
           AND NOT EXISTS (SELECT 1 FROM outbox o \
                           WHERE o.community_id = e.community_id \
                             AND o.channel_id = COALESCE(e.channel_id, $6) \
                             AND o.kind = $7 \
                             AND o.dedup_key = encode(e.id, 'hex'))",
    )
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(through.0)
    .bind(through.1)
    .bind(through.2)
    .bind(&through.3)
    .bind(HOME_CHANNEL_ID)
    .bind(REMINDER_DUE_KIND)
    .fetch_one(conn)
    .await?;
    Ok(count)
}

/// Whether the scan that queues items for old reminders can be removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderDueReadiness {
    /// The backfill is `completed`.
    pub completed: bool,
    /// Pending reminders, in any community, that have no due item now.
    pub pending_without_item: i64,
    /// Pending reminders whose items have all ended (`done` or `failed`): no
    /// worker will claim them again, and once the items are pruned they look
    /// like [`Self::pending_without_item`].
    pub pending_with_only_finished_items: i64,
}

impl ReminderDueReadiness {
    /// The backfill completed, and every pending reminder has an item a worker
    /// can still claim.
    pub fn is_ready(&self) -> bool {
        self.completed
            && self.pending_without_item == 0
            && self.pending_with_only_finished_items == 0
    }
}

/// Pending reminders in every community with no due item, and with only items
/// that ended.
async fn count_unserved(conn: &mut PgConnection) -> std::result::Result<(i64, i64), sqlx::Error> {
    // scope-lint: fleet: the check covers every community's pending reminders
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE i.total = 0), \
                count(*) FILTER (WHERE i.total > 0 AND i.waiting = 0) \
         FROM events e \
         CROSS JOIN LATERAL ( \
             SELECT count(*) AS total, count(*) FILTER (WHERE o.state = 'pending') AS waiting \
             FROM outbox o \
             WHERE o.community_id = e.community_id \
               AND o.channel_id = COALESCE(e.channel_id, $2) \
               AND o.kind = $3 \
               AND o.dedup_key = encode(e.id, 'hex')) i \
         WHERE e.kind = $1 AND e.not_before IS NOT NULL \
           AND e.deleted_at IS NULL AND e.delivered_at IS NULL",
    )
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(HOME_CHANNEL_ID)
    .bind(REMINDER_DUE_KIND)
    .fetch_one(conn)
    .await
}

impl Db {
    /// Whether every pending reminder has a due item a worker can claim: the
    /// backfill [`REMINDER_DUE_BACKFILL_ID`] is `completed`, no pending
    /// reminder lacks an item now, and none has only items that ended. It reads
    /// every reminder, not only those under the backfill's bound. The relay's
    /// catch-up scan may be removed once this is ready on a deployment whose
    /// relays all queue items.
    ///
    /// Scope: [`Scope::Fleet`]. The count reads every community.
    #[datastore_span(name = "reminder_due_backfill_readiness", system = "postgresql")]
    pub async fn reminder_due_backfill_readiness(
        &self,
        scope: Scope,
    ) -> Result<ReminderDueReadiness> {
        scope.fleet_key()?;
        let id = BackfillId::new(REMINDER_DUE_BACKFILL_ID)
            .map_err(|error| crate::DbError::InvalidData(error.to_string()))?;
        let completed = self
            .backfill_store()
            .get(&id)
            .await?
            .is_some_and(|record| record.state == BackfillState::Completed);
        let mut conn = self.pool.acquire().await?;
        let (pending_without_item, pending_with_only_finished_items) =
            count_unserved(&mut conn).await?;
        Ok(ReminderDueReadiness {
            completed,
            pending_without_item,
            pending_with_only_finished_items,
        })
    }
}
