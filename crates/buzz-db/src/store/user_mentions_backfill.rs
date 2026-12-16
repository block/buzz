//! Backfill: index the mentions that predate the per-user mentions index.
//!
//! `user_mentions` is written by an outbox worker, and only after a durable
//! marker says the index was activated ([`crate::user_mentions`],
//! "Activation"). Before that, nothing queued an item, so every mention an
//! event stored before the marker has an `event_mentions` row and no
//! `user_mentions` row. This definition queues the missing items.
//!
//! It writes no `user_mentions` row itself. Those rows are keyed by user, and
//! the worker writes them in one user's transaction, under the erasure fence
//! and the shared identity locks, reading the truth (a live event and its
//! `event_mentions` row) at the time it runs. A backfill that wrote them from
//! its own transaction would repeat that protocol and span many user keys at
//! once. Queueing the worker's own items keeps one writer, one upsert key and
//! one erasure protocol, and the worker deletes a row whose event was removed
//! after its item was queued.
//!
//! # Source set and order
//!
//! Every `event_mentions` row, in the order `(community_id, event_id,
//! pubkey_hex)`. The first two are a UUID and a byte string, which no
//! collation changes, and `idx_event_mentions_community_event` serves them.
//! The recipient only orders the rows of one event, and is compared as bytes
//! (`COLLATE "C"`), as Rust compares it. So PostgreSQL's order of positions
//! and Rust's agree under any database collation, without the primary key
//! index (which is in the database's default collation) having to serve a
//! bytewise comparison. The position is that key, with the event id in hex.
//!
//! # Gate
//!
//! The definition does nothing until the activation marker is committed. A
//! start before then, and a batch before then, is deferred: the row stays
//! `pending` or `running` with a diagnostic that names the missing
//! activation, no attempt is used, and it retries by itself. Once the marker
//! is committed, every path that read "not activated" has committed, so the
//! bound captured at start covers every mention stored before it, and every
//! later mention is the worker's. A relay with `BUZZ_USER_MENTIONS_INDEX` on
//! activates the index when it starts, so an operator starts this definition
//! after that, with the worker running.
//!
//! # A batch
//!
//! A batch reads up to [`BATCH_LIMIT`] `event_mentions` rows after the
//! checkpoint, through the bound, groups them by event, and queues one item
//! per event and [`RECIPIENTS_PER_ITEM`] recipients. A recipient whose key the
//! worker cannot write is skipped, because the worker refuses an item that
//! names one whole. A community that is gone is skipped, one that is being
//! deleted defers the batch (see [`BackfillTx::admit_community`]). Items are
//! idempotent, so a batch that runs twice, or a mention the live path queued
//! too, costs a redundant reconcile and changes nothing.
//!
//! The batch does not read `events`: the worker decides whether the event is
//! live. It defers while [`QUEUE_LIMIT`] items or more are waiting for the
//! worker, so the backfill cannot grow the queue without bound.
//!
//! # Validation
//!
//! The postcondition: every live `event_mentions` row through the bound has a
//! `user_mentions` row, unless its recipient or its author is under an erasure
//! fence, or its recipient is not a key the index can hold (the worker's own
//! rule, [`user_mentions::is_indexable`]).
//!
//! The rows are the worker's, so validation normally runs while items are
//! still queued. One statement reads the missing rows and, for each, whether a
//! pending item names that exact row (same community, event, time and
//! recipient). One statement has one snapshot, so a worker that commits a row
//! and finishes its item while validation runs cannot make a covered row look
//! uncovered. A missing row that no pending item covers is a violation,
//! whatever else is queued. If every missing row is covered, validation defers:
//! it retries later without using an attempt. The statement streams the rows
//! that pass a cheap shape check, and the exact key rule runs in Rust on each
//! one, with no limit before it.
//!
//! The framework gives validation no resume point, so its cost is the whole
//! pass in one statement under the validation timeout; see the PR for its
//! measured cost.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, InvalidBackfillId,
    StepError, StepResult, Validation,
};
use super::outbox;
use super::user_mentions::{self, RECIPIENTS_PER_ITEM};

/// The stable ID. Changing the source set, order, mutation or validation
/// needs a new ID.
pub const USER_MENTIONS_BACKFILL_ID: &str = "user_mentions.index.v1";

/// Most `event_mentions` rows one batch reads, so at most this many recipients
/// are queued.
const BATCH_LIMIT: u32 = 500;

/// The batch defers while this many `user_mentions` items or more wait for the
/// worker. The count stops here, so its cost is bounded too.
const QUEUE_LIMIT: i64 = 10_000;

/// A row of `event_mentions`, by its primary key. The derived order is the
/// order the backfill visits rows in, and the order SQL uses: see "Source set
/// and order" in the module documentation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UserMentionsPosition {
    community_id: Uuid,
    /// The event id, in lowercase hex.
    event_id: String,
    pubkey_hex: String,
}

impl UserMentionsPosition {
    /// The position before every row: no event has an empty id.
    fn start() -> Self {
        Self {
            community_id: Uuid::nil(),
            event_id: String::new(),
            pubkey_hex: String::new(),
        }
    }
}

/// The definition. See the module documentation.
pub struct UserMentionsIndex {
    id: BackfillId,
}

impl UserMentionsIndex {
    /// The definition, with its stable ID.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(USER_MENTIONS_BACKFILL_ID)?,
        })
    }
}

impl Backfill for UserMentionsIndex {
    type Position = UserMentionsPosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "queue the index of the mentions stored before the per-user mentions index was activated"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<UserMentionsPosition>>> {
        Box::pin(async move {
            require_activation(tx.conn()).await?;
            // scope-lint: fleet: the bound covers every community's rows
            let last: Option<(Uuid, String, String)> = sqlx::query_as(
                "SELECT community_id, pubkey_hex, encode(event_id, 'hex') FROM event_mentions \
                 ORDER BY community_id DESC, event_id DESC, pubkey_hex COLLATE \"C\" DESC LIMIT 1",
            )
            .fetch_optional(tx.conn())
            .await?;
            Ok(last.map(
                |(community_id, pubkey_hex, event_id)| UserMentionsPosition {
                    community_id,
                    pubkey_hex,
                    event_id,
                },
            ))
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, UserMentionsPosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<UserMentionsPosition>>> {
        Box::pin(async move {
            require_activation(tx.conn()).await?;
            if queue_is_full(tx.conn()).await? {
                return Err(StepError::deferred(format!(
                    "{QUEUE_LIMIT} per-user mentions items or more are waiting for the index worker"
                )));
            }
            let after = batch
                .after
                .cloned()
                .unwrap_or_else(UserMentionsPosition::start);
            let rows = page(
                tx.conn(),
                &after,
                batch.through,
                i64::from(batch.limit.get()),
            )
            .await?;
            let Some(last) = rows.last() else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            let last = UserMentionsPosition {
                community_id: last.community_id,
                event_id: hex::encode(&last.event_id),
                pubkey_hex: last.pubkey_hex.clone(),
            };
            let items = u32::try_from(rows.len())
                .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
            queue_items(tx, rows).await?;
            Ok(BatchProgress {
                last: Some(last),
                items,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a UserMentionsPosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            match missing_rows(tx.conn(), bound).await? {
                Missing { uncovered, .. } if uncovered > 0 => Ok(Validation::Violated(format!(
                    "{uncovered} live mentions through the bound have no index row and no \
                     queued item"
                ))),
                Missing { covered, .. } if covered > 0 => Err(StepError::deferred(format!(
                    "{covered} mentions through the bound are not indexed yet and the index \
                     worker has items queued for them"
                ))),
                Missing { .. } => Ok(Validation::Holds),
            }
        })
    }
}

/// Defer until the activation marker is committed.
async fn require_activation(conn: &mut PgConnection) -> StepResult<()> {
    let activated: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_mentions_activation)")
            .fetch_one(conn)
            .await?;
    if activated {
        Ok(())
    } else {
        Err(StepError::deferred(
            "the per-user mentions index is not activated: a relay with \
             BUZZ_USER_MENTIONS_INDEX on activates it when it starts",
        ))
    }
}

/// A mention row the batch read.
#[derive(sqlx::FromRow)]
struct SourceRow {
    community_id: Uuid,
    pubkey_hex: String,
    event_id: Vec<u8>,
    event_created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
}

/// Up to `limit` rows after `after` and not after `through`, in key order.
async fn page(
    conn: &mut PgConnection,
    after: &UserMentionsPosition,
    through: &UserMentionsPosition,
    limit: i64,
) -> StepResult<Vec<SourceRow>> {
    // scope-lint: fleet: a batch reads across communities and admits each one it queues for
    let rows = sqlx::query_as(
        "SELECT community_id, pubkey_hex, event_id, event_created_at, channel_id \
         FROM event_mentions \
         WHERE (community_id, event_id) >= ($1, decode($2, 'hex')) \
           AND ((community_id, event_id) > ($1, decode($2, 'hex')) \
                OR pubkey_hex COLLATE \"C\" > $3) \
           AND (community_id, event_id) <= ($4, decode($5, 'hex')) \
           AND ((community_id, event_id) < ($4, decode($5, 'hex')) \
                OR pubkey_hex COLLATE \"C\" <= $6) \
         ORDER BY community_id, event_id, pubkey_hex COLLATE \"C\" LIMIT $7",
    )
    .bind(after.community_id)
    .bind(&after.event_id)
    .bind(&after.pubkey_hex)
    .bind(through.community_id)
    .bind(&through.event_id)
    .bind(&through.pubkey_hex)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows)
}

/// What one queued item reconciles: an event, in a community.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct EventKey {
    community_id: Uuid,
    event_id: Vec<u8>,
    created_at: i64,
    channel_id: Option<Uuid>,
}

/// Queue the items for `rows`: one per event and [`RECIPIENTS_PER_ITEM`]
/// recipients. A community that is gone is skipped, and a recipient the worker
/// cannot write is left out.
async fn queue_items(tx: &mut BackfillTx, rows: Vec<SourceRow>) -> StepResult<()> {
    let mut events: BTreeMap<EventKey, Vec<String>> = BTreeMap::new();
    for row in rows {
        if !user_mentions::is_indexable(&row.pubkey_hex) {
            continue;
        }
        let key = EventKey {
            community_id: row.community_id,
            event_id: row.event_id,
            created_at: row.event_created_at.timestamp(),
            // The home channel is stored as no channel or as the nil id.
            channel_id: row.channel_id.filter(|channel| !channel.is_nil()),
        };
        events.entry(key).or_default().push(row.pubkey_hex);
    }
    let mut admitted: BTreeMap<Uuid, bool> = BTreeMap::new();
    for (key, recipients) in events {
        let community = CommunityId::from_uuid(key.community_id);
        let active = match admitted.get(&key.community_id) {
            Some(active) => *active,
            None => {
                let active = tx.admit_community(community).await?;
                admitted.insert(key.community_id, active);
                active
            }
        };
        if !active {
            continue;
        }
        for chunk in recipients.chunks(RECIPIENTS_PER_ITEM) {
            let payload = user_mentions::reconcile_payload(&key.event_id, key.created_at, chunk)?;
            outbox::enqueue_in_backfill(
                tx,
                community,
                &user_mentions::reconcile_item(key.channel_id, &payload),
            )
            .await?;
        }
    }
    Ok(())
}

/// Whether [`QUEUE_LIMIT`] `user_mentions` items or more are pending.
async fn queue_is_full(conn: &mut PgConnection) -> StepResult<bool> {
    // scope-lint: fleet: a bounded count of the queue, across communities
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT 1 FROM outbox WHERE kind = $1 AND state = 'pending' \
         LIMIT $2) queued",
    )
    .bind(user_mentions::OUTBOX_KIND)
    .bind(QUEUE_LIMIT)
    .fetch_one(conn)
    .await?;
    Ok(pending >= QUEUE_LIMIT)
}

/// The live mentions through the bound that have no index row, and whose
/// recipient and author are not under an erasure fence, that the index can
/// hold.
struct Missing {
    /// Rows a pending item names.
    covered: u64,
    /// Rows no pending item names.
    uncovered: u64,
}

/// Read the missing rows and, in the same statement and so the same snapshot,
/// whether a pending item names each of them.
///
/// The `pending` side lists the (community, event, time, recipient) tuples of
/// the pending `user_mentions` items, once each. A row is covered when its own
/// tuple is among them, so work queued for other rows does not hide a lost
/// one. The payload is read defensively: an item the worker would refuse names
/// nothing here.
///
/// The shape check keeps only recipients that look like a key; the exact rule
/// ([`user_mentions::is_indexable`], which includes a curve check that SQL
/// cannot do here) runs in Rust on every row that remains, and nothing limits
/// the rows before it.
async fn missing_rows(
    conn: &mut PgConnection,
    bound: &UserMentionsPosition,
) -> StepResult<Missing> {
    // scope-lint: fleet: validation covers every community's rows
    let mut rows = sqlx::query_as::<_, (String, bool)>(
        "WITH pending AS ( \
             SELECT DISTINCT item.community_id, item.payload->>'id' AS event_id, \
                    CASE WHEN jsonb_typeof(item.payload->'created_at') = 'number' \
                         THEN (item.payload->>'created_at')::numeric END AS created_at, \
                    recipient \
             FROM outbox item \
             CROSS JOIN LATERAL jsonb_array_elements_text( \
                 CASE WHEN jsonb_typeof(item.payload->'recipients') = 'array' \
                      THEN item.payload->'recipients' ELSE '[]'::jsonb END) AS recipient \
             WHERE item.kind = $4 AND item.state = 'pending') \
         SELECT mention.pubkey_hex, pending.recipient IS NOT NULL AS covered \
         FROM event_mentions mention \
         JOIN events ev ON ev.community_id = mention.community_id AND ev.id = mention.event_id \
          AND ev.created_at = mention.event_created_at \
         LEFT JOIN pending ON pending.community_id = mention.community_id \
          AND pending.event_id = encode(mention.event_id, 'hex') \
          AND pending.created_at = extract(epoch FROM mention.event_created_at)::numeric \
          AND pending.recipient = mention.pubkey_hex \
         WHERE (mention.community_id, mention.event_id) <= ($1, decode($2, 'hex')) \
           AND ((mention.community_id, mention.event_id) < ($1, decode($2, 'hex')) \
                OR mention.pubkey_hex COLLATE \"C\" <= $3) \
           AND ev.deleted_at IS NULL \
           AND mention.pubkey_hex ~ '^[0-9a-fA-F]{64}$' \
           AND NOT EXISTS ( \
               SELECT 1 FROM user_mentions indexed \
               WHERE indexed.community_id = mention.community_id \
                 AND indexed.pubkey_hex = mention.pubkey_hex \
                 AND indexed.event_id = mention.event_id) \
           AND NOT EXISTS ( \
               SELECT 1 FROM user_deletion_fences fence \
               WHERE fence.pubkey = ANY(ARRAY[mention.pubkey_hex::text, encode(ev.pubkey, 'hex')]) \
                 AND (fence.scope_community_id IS NULL \
                      OR fence.scope_community_id = mention.community_id))",
    )
    .bind(bound.community_id)
    .bind(&bound.event_id)
    .bind(&bound.pubkey_hex)
    .bind(user_mentions::OUTBOX_KIND)
    .fetch(conn);
    let mut missing = Missing {
        covered: 0,
        uncovered: 0,
    };
    while let Some((recipient, covered)) = rows.try_next().await? {
        if !user_mentions::is_indexable(&recipient) {
            continue;
        }
        if covered {
            missing.covered += 1;
        } else {
            missing.uncovered += 1;
        }
    }
    Ok(missing)
}
