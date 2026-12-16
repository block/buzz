//! Backfill: store the target event's channel on reactions that predate it.
//!
//! A reaction row lives in the channel of the event it reacts to. Writers now
//! store that channel on `reactions.channel_id`, or [`HOME_CHANNEL_ID`] when
//! the target has none, and readers accept NULL and a channel. This
//! definition rewrites the old NULL rows from the target's
//! `events.channel_id` (the home id when it is NULL, or when the target row is
//! gone), so a later migration can make the column `NOT NULL`.
//!
//! The source set is every `(community_id, event_created_at, event_id, pubkey)`
//! group of `reactions`, in that order, which is a prefix of the primary key.
//! A group holds one row per emoji the user put on the event. Grouping keeps
//! the emoji, whose order depends on the database collation, out of the
//! position. A batch reads one page of groups, takes the community deletion
//! lock for each community that has a NULL channel on the page, and repairs
//! those rows. Every batch reads at most its limit of groups whatever their
//! channels, so its cost does not depend on how many NULL rows remain. A
//! rerun changes nothing.
//!
//! Start it only after every relay that writes reactions stores the channel.
//! A relay that still writes NULL after the bound is captured leaves rows
//! above the bound. The backfill never visits them, and validation, which
//! counts NULL rows only through the bound, does not see them: the run can
//! complete with such rows left. The readiness script counts every row in
//! every community, so gate the NOT NULL change on it, not on `completed`.

use std::num::NonZeroU32;

use buzz_core::CommunityId;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::backfill::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, InvalidBackfillId,
    StepError, StepResult, Validation,
};
use crate::HOME_CHANNEL_ID;

/// The stable ID. Changing the source set, order, mutation or validation
/// needs a new ID.
pub const REACTION_CHANNEL_BACKFILL_ID: &str = "reaction.channel.v1";

/// Most groups one batch reads.
const BATCH_LIMIT: u32 = 1000;

/// A reaction group: every reaction one user put on one event. The derived
/// order is how PostgreSQL orders the key: UUIDs, timestamps and bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReactionChannelPosition {
    community_id: Uuid,
    event_created_at: DateTime<Utc>,
    event_id: Vec<u8>,
    pubkey: Vec<u8>,
}

impl ReactionChannelPosition {
    /// The smallest key, where the first batch starts.
    fn first() -> Self {
        Self {
            community_id: Uuid::nil(),
            event_created_at: NaiveDate::from_ymd_opt(1, 1, 1)
                .and_then(|day| day.and_hms_opt(0, 0, 0))
                .map_or(DateTime::UNIX_EPOCH, |at| at.and_utc()),
            event_id: Vec::new(),
            pubkey: Vec::new(),
        }
    }
}

type Position = ReactionChannelPosition;
type Key = (Uuid, DateTime<Utc>, Vec<u8>, Vec<u8>);
type PageRow = (Uuid, DateTime<Utc>, Vec<u8>, Vec<u8>, bool);

/// The definition. See the module documentation.
pub struct ReactionChannel {
    id: BackfillId,
}

impl ReactionChannel {
    /// The definition, with its stable ID.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(REACTION_CHANNEL_BACKFILL_ID)?,
        })
    }
}

impl Backfill for ReactionChannel {
    type Position = ReactionChannelPosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "store the target event's channel on reactions that have none"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<Position>>> {
        Box::pin(async move {
            // scope-lint: fleet: the bound covers every community's rows
            let last: Option<Key> = sqlx::query_as(
                "SELECT community_id, event_created_at, event_id, pubkey FROM reactions \
                 ORDER BY community_id DESC, event_created_at DESC, event_id DESC, \
                          pubkey DESC LIMIT 1",
            )
            .fetch_optional(tx.conn())
            .await?;
            Ok(last.map(
                |(community_id, event_created_at, event_id, pubkey)| Position {
                    community_id,
                    event_created_at,
                    event_id,
                    pubkey,
                },
            ))
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, Position>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<Position>>> {
        Box::pin(async move {
            let first = Position::first();
            // Strictly after the checkpoint, or from the first row.
            let (from, from_inclusive) = match batch.after {
                Some(after) => (after, false),
                None => (&first, true),
            };
            let page = page_groups(
                tx.conn(),
                from,
                from_inclusive,
                batch.through,
                i64::from(batch.limit.get()),
            )
            .await?;
            let Some((last, _)) = page.last().cloned() else {
                return Ok(BatchProgress {
                    last: None,
                    items: 0,
                });
            };
            // Rows of a community that is gone stay as they are: its
            // deletion removes them. A community that is being deleted defers
            // the batch, so no checkpoint passes its rows. Only a community
            // with a row to repair on this page is admitted: one whose rows
            // already have a channel changes nothing, so a deletion that may
            // still be aborted must not hold up the repair of the others.
            let mut repair = Vec::new();
            let mut admitted: Option<(Uuid, bool)> = None;
            for (group, needs_repair) in &page {
                if !needs_repair {
                    continue;
                }
                let active = match admitted {
                    Some((current, active)) if current == group.community_id => active,
                    _ => {
                        let active = tx
                            .admit_community(CommunityId::from_uuid(group.community_id))
                            .await?;
                        admitted = Some((group.community_id, active));
                        active
                    }
                };
                if active {
                    repair.push(group.clone());
                }
            }
            set_channels(tx, &repair).await?;
            let items = u32::try_from(page.len())
                .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
            Ok(BatchProgress {
                last: Some(last),
                items,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a Position>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            // scope-lint: fleet: validation covers every community's rows
            let unrepaired: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM reactions WHERE channel_id IS NULL \
                 AND (community_id, event_created_at, event_id, pubkey) <= ($1, $2, $3, $4)",
            )
            .bind(bound.community_id)
            .bind(bound.event_created_at)
            .bind(&bound.event_id)
            .bind(&bound.pubkey)
            .fetch_one(tx.conn())
            .await?;
            Ok(if unrepaired == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{unrepaired} reactions through the bound still have no channel"
                ))
            })
        })
    }
}

/// Up to `limit` groups in `[from, through]` (or `(from, through]` when
/// `from_inclusive` is false), in key order, whatever their channel, each with
/// whether one of its rows has a NULL channel.
async fn page_groups(
    conn: &mut PgConnection,
    from: &Position,
    from_inclusive: bool,
    through: &Position,
    limit: i64,
) -> StepResult<Vec<(Position, bool)>> {
    // scope-lint: fleet: a batch pages across communities and admits each one it repairs
    let rows: Vec<PageRow> = sqlx::query_as(
        "SELECT community_id, event_created_at, event_id, pubkey, bool_or(channel_id IS NULL) \
         FROM reactions \
         WHERE (community_id, event_created_at, event_id, pubkey) >= ($1, $2, $3, $4) \
           AND ($5 OR (community_id, event_created_at, event_id, pubkey) <> ($1, $2, $3, $4)) \
           AND (community_id, event_created_at, event_id, pubkey) <= ($6, $7, $8, $9) \
         GROUP BY community_id, event_created_at, event_id, pubkey \
         ORDER BY community_id, event_created_at, event_id, pubkey LIMIT $10",
    )
    .bind(from.community_id)
    .bind(from.event_created_at)
    .bind(&from.event_id)
    .bind(&from.pubkey)
    .bind(from_inclusive)
    .bind(through.community_id)
    .bind(through.event_created_at)
    .bind(&through.event_id)
    .bind(&through.pubkey)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(community_id, event_created_at, event_id, pubkey, null)| {
            (
                Position {
                    community_id,
                    event_created_at,
                    event_id,
                    pubkey,
                },
                null,
            )
        })
        .collect())
}

/// Set the target event's channel on the listed groups' rows that still have
/// none: the home id when the event has no channel or is gone.
async fn set_channels(tx: &mut BackfillTx, groups: &[Position]) -> StepResult<()> {
    if groups.is_empty() {
        return Ok(());
    }
    let communities: Vec<Uuid> = groups.iter().map(|group| group.community_id).collect();
    let created: Vec<DateTime<Utc>> = groups.iter().map(|group| group.event_created_at).collect();
    let events: Vec<Vec<u8>> = groups.iter().map(|group| group.event_id.clone()).collect();
    let pubkeys: Vec<Vec<u8>> = groups.iter().map(|group| group.pubkey.clone()).collect();
    // scope-lint: fleet: each row is matched by its own primary-key prefix
    sqlx::query(
        "UPDATE reactions r SET channel_id = COALESCE( \
             (SELECT e.channel_id FROM events e \
              WHERE e.community_id = r.community_id AND e.created_at = r.event_created_at \
                AND e.id = r.event_id), $1) \
         FROM unnest($2::uuid[], $3::timestamptz[], $4::bytea[], $5::bytea[]) \
              AS k(community_id, event_created_at, event_id, pubkey) \
         WHERE r.community_id = k.community_id AND r.event_created_at = k.event_created_at \
           AND r.event_id = k.event_id AND r.pubkey = k.pubkey AND r.channel_id IS NULL",
    )
    .bind(HOME_CHANNEL_ID)
    .bind(communities)
    .bind(created)
    .bind(events)
    .bind(pubkeys)
    .execute(tx.conn())
    .await?;
    Ok(())
}
