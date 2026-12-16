//! Backfill: index the mentions that predate the per-user mentions index.
//!
//! `user_mentions` is written by an outbox worker, and only after a durable
//! marker says the index was activated ([`crate::user_mentions`],
//! "Activation"). Before that, nothing queued an item, so every mention an
//! event stored before the marker has an `event_mentions` row and no
//! `user_mentions` row. This definition fills the second from the first.
//!
//! # Source set and order
//!
//! Every `event_mentions` row, in primary-key order `(community_id,
//! pubkey_hex, event_id)`. The position is that key, with the event id in hex,
//! which sorts like the bytes it stands for. Hex pubkeys are written
//! lowercase, so PostgreSQL's order of them and Rust's agree.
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
//! after that.
//!
//! # A batch
//!
//! A batch covers the rows of one user at most: it finds the first user at or
//! after the checkpoint, reads up to [`BATCH_LIMIT`] of that user's rows
//! through the bound, and writes them in the batch transaction. So one batch
//! changes one user key, and its cost does not depend on how many rows lack an
//! index row. The write is [`user_mentions::upsert_rows`], the statement the
//! worker runs, so the two share one upsert key, the same values and the
//! erasure protocol: a recipient or an author under an erasure fence gets no
//! row, and the shared identity locks make an erasure that installs a fence
//! wait for the batch and count its rows.
//!
//! The batch reads the truth the way the worker does: a row is indexed when
//! its event is live. It takes `FOR SHARE` on the `event_mentions` and
//! `events` rows it reads and holds them to commit. A removal path (soft
//! delete, supersede, purge) changes one of those rows, so it either commits
//! before the batch reads, and the batch sees the event as gone, or waits for
//! the batch to commit. In the second case the removal's own item runs after
//! the batch's row exists and deletes it. Without the lock, a worker's delete
//! could land between the batch's read and its write and leave a row for a
//! removed event.
//!
//! A live worker and a rerun write the same values to the same key, so they
//! cannot disagree and a rerun changes nothing. The batch never deletes: no
//! row of this index exists before activation, and after it every removal
//! queues its own cleanup.
//!
//! A community that is gone is skipped, one that is being deleted defers the
//! batch (see [`BackfillTx::admit_community`]).
//!
//! # Validation
//!
//! The postcondition: every live `event_mentions` row through the bound has a
//! `user_mentions` row, unless its recipient or its author is under an erasure
//! fence. A mention stored after activation, at a key below the bound, is the
//! worker's and may not be indexed yet when validation reads. So a missing row
//! while `user_mentions` items are still queued defers validation: it retries
//! later without using an attempt. A missing row with nothing queued is a
//! violation, reported with its count.

use std::num::NonZeroU32;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, InvalidBackfillId,
    StepError, StepResult, Validation,
};
use super::user_mentions::{self, IndexRow, Mention};
use crate::HOME_CHANNEL_ID;

/// The stable ID. Changing the source set, order, mutation or validation
/// needs a new ID.
pub const USER_MENTIONS_BACKFILL_ID: &str = "user_mentions.index.v1";

/// Most rows one batch reads. Each distinct author in a batch adds identity
/// locks, which are bounded to 4096 per transaction.
const BATCH_LIMIT: u32 = 500;

/// A row of `event_mentions`, by its primary key. The derived order is the
/// order the backfill visits rows in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UserMentionsPosition {
    community_id: Uuid,
    pubkey_hex: String,
    /// The event id, in hex.
    event_id: String,
}

impl UserMentionsPosition {
    /// The position before every row: no event has an empty id.
    fn start() -> Self {
        Self {
            community_id: Uuid::nil(),
            pubkey_hex: String::new(),
            event_id: String::new(),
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
        "index the mentions stored before the per-user mentions index was activated"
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
                 ORDER BY community_id DESC, pubkey_hex DESC, event_id DESC LIMIT 1",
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
            let after = batch
                .after
                .cloned()
                .unwrap_or_else(UserMentionsPosition::start);
            let Some((community_id, pubkey_hex)) =
                first_user(tx.conn(), &after, batch.through).await?
            else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            // Continue after the checkpoint's event when the checkpoint is
            // inside this user's rows, otherwise from the user's first row.
            let from = if after.community_id == community_id && after.pubkey_hex == pubkey_hex {
                after.event_id.as_str()
            } else {
                ""
            };
            let page = page_events(
                tx.conn(),
                (community_id, &pubkey_hex),
                from,
                batch.through,
                i64::from(batch.limit.get()),
            )
            .await?;
            let Some((last_id, _)) = page.last() else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            let last = UserMentionsPosition {
                community_id,
                pubkey_hex: pubkey_hex.clone(),
                event_id: hex::encode(last_id),
            };
            let items = u32::try_from(page.len())
                .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
            // A community that is gone keeps its rows for its deletion to
            // remove; one that is being deleted defers the batch.
            let community = CommunityId::from_uuid(community_id);
            if tx.admit_community(community).await? {
                let ids: Vec<Vec<u8>> = page.into_iter().map(|(id, _)| id).collect();
                let rows = live_rows(tx.conn(), community_id, &pubkey_hex, &ids).await?;
                user_mentions::upsert_rows(tx.conn(), community, &pubkey_hex, &rows).await?;
            }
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
            let missing = count_missing(tx.conn(), bound).await?;
            if missing == 0 {
                return Ok(Validation::Holds);
            }
            if items_queued(tx.conn()).await? {
                return Err(StepError::deferred(format!(
                    "{missing} mentions through the bound are not indexed yet and the \
                     index worker still has items queued"
                )));
            }
            Ok(Validation::Violated(format!(
                "{missing} live mentions through the bound have no index row"
            )))
        })
    }
}

/// Defer until the activation marker is committed.
async fn require_activation(conn: &mut PgConnection) -> StepResult<()> {
    // scope-lint: manual: the marker table is deployment-global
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

/// The user of the first row after `after` through `through`.
async fn first_user(
    conn: &mut PgConnection,
    after: &UserMentionsPosition,
    through: &UserMentionsPosition,
) -> StepResult<Option<(Uuid, String)>> {
    // scope-lint: fleet: a batch finds the next user across communities and admits the one it writes
    let user = sqlx::query_as(
        "SELECT community_id, pubkey_hex FROM event_mentions \
         WHERE (community_id, pubkey_hex, event_id) > ($1, $2, decode($3, 'hex')) \
           AND (community_id, pubkey_hex, event_id) <= ($4, $5, decode($6, 'hex')) \
         ORDER BY community_id, pubkey_hex, event_id LIMIT 1",
    )
    .bind(after.community_id)
    .bind(&after.pubkey_hex)
    .bind(&after.event_id)
    .bind(through.community_id)
    .bind(&through.pubkey_hex)
    .bind(&through.event_id)
    .fetch_optional(conn)
    .await?;
    Ok(user)
}

/// Up to `limit` of one user's mention rows with an event id after `from` (hex,
/// empty for the first) and not after `through`, in order, with each event's
/// `created_at`.
async fn page_events(
    conn: &mut PgConnection,
    (community_id, pubkey_hex): (Uuid, &str),
    from: &str,
    through: &UserMentionsPosition,
    limit: i64,
) -> StepResult<Vec<(Vec<u8>, DateTime<Utc>)>> {
    let rows = sqlx::query_as(
        "SELECT event_id, event_created_at FROM event_mentions \
         WHERE community_id = $1 AND pubkey_hex = $2 AND event_id > decode($3, 'hex') \
           AND (community_id, pubkey_hex, event_id) <= ($4, $5, decode($6, 'hex')) \
         ORDER BY event_id LIMIT $7",
    )
    .bind(community_id)
    .bind(pubkey_hex)
    .bind(from)
    .bind(through.community_id)
    .bind(&through.pubkey_hex)
    .bind(&through.event_id)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows)
}

/// The rows to index among `ids`, the events one user is mentioned in: those
/// whose event is live, as the worker reads it. The `event_mentions` and
/// `events` rows stay share-locked to the end of the transaction, so a removal
/// of one of them waits for the batch and its item runs after the batch's
/// write.
async fn live_rows(
    conn: &mut PgConnection,
    community_id: Uuid,
    pubkey_hex: &str,
    ids: &[Vec<u8>],
) -> StepResult<Vec<IndexRow>> {
    let rows: Vec<LiveRow> = sqlx::query_as(
        "SELECT mention.event_id, mention.event_created_at, ev.channel_id, ev.kind, ev.pubkey \
         FROM event_mentions mention \
         JOIN events ev ON ev.community_id = mention.community_id AND ev.id = mention.event_id \
          AND ev.created_at = mention.event_created_at \
         WHERE mention.community_id = $1 AND mention.pubkey_hex = $2 \
           AND mention.event_id = ANY($3) AND ev.deleted_at IS NULL \
         ORDER BY mention.event_id \
         FOR SHARE OF mention, ev",
    )
    .persistent(false)
    .bind(community_id)
    .bind(pubkey_hex)
    .bind(ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| IndexRow {
            event_id: row.event_id,
            created_at: row.event_created_at,
            mention: Mention {
                channel_id: row.channel_id.unwrap_or(HOME_CHANNEL_ID),
                kind: row.kind,
                author: hex::encode(row.pubkey),
            },
        })
        .collect())
}

/// What [`live_rows`] reads for one mention.
#[derive(sqlx::FromRow)]
struct LiveRow {
    event_id: Vec<u8>,
    event_created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
    kind: i32,
    pubkey: Vec<u8>,
}

/// Live mentions through `bound` that have no index row, and whose recipient
/// and author are not under an erasure fence.
async fn count_missing(conn: &mut PgConnection, bound: &UserMentionsPosition) -> StepResult<i64> {
    // scope-lint: fleet: validation covers every community's rows
    let missing = sqlx::query_scalar(
        "SELECT count(*) FROM event_mentions mention \
         JOIN events ev ON ev.community_id = mention.community_id AND ev.id = mention.event_id \
          AND ev.created_at = mention.event_created_at \
         WHERE (mention.community_id, mention.pubkey_hex, mention.event_id) \
                   <= ($1, $2, decode($3, 'hex')) \
           AND ev.deleted_at IS NULL \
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
    .bind(&bound.pubkey_hex)
    .bind(&bound.event_id)
    .fetch_one(conn)
    .await?;
    Ok(missing)
}

/// Whether any `user_mentions` outbox item is waiting for the worker.
async fn items_queued(conn: &mut PgConnection) -> StepResult<bool> {
    // scope-lint: fleet: a plain existence scan of the queue, across communities
    let queued = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM outbox WHERE kind = $1 AND state = 'pending')",
    )
    .bind(user_mentions::OUTBOX_KIND)
    .fetch_one(conn)
    .await?;
    Ok(queued)
}
