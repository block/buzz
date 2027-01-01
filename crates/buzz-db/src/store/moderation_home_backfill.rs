//! Backfill: store the home channel id on moderation rows that predate it.
//!
//! Reports and actions about the whole community used to store a NULL
//! `channel_id`. Writers now store [`HOME_CHANNEL_ID`], and readers accept
//! both. This definition rewrites the old NULL rows, so a later migration can
//! make the column `NOT NULL`.
//!
//! The source set is every row of `moderation_reports`, then every row of
//! `moderation_actions`, each ordered by its primary key
//! `(community_id, id)`. A batch reads one page of keys, takes the community
//! deletion lock for each community that has a NULL channel on the page, and
//! sets the home id on those rows. Every batch reads at most its
//! limit of rows whatever their channels, so its cost does not depend on how
//! many NULL rows remain. A rerun changes nothing.
//!
//! Start it only after every relay that writes these tables stores the home
//! id: a relay that still writes NULL after the bound is captured leaves rows
//! the backfill never visits, and validation then fails.

use std::num::NonZeroU32;

use buzz_core::CommunityId;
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
pub const MODERATION_HOME_CHANNEL_BACKFILL_ID: &str = "moderation.home_channel.v1";

/// Most rows one batch reads.
const BATCH_LIMIT: u32 = 1000;

/// Which moderation table a position is in. Reports come first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Table {
    Reports,
    Actions,
}

/// A row of one moderation table, by its primary key. The derived order is
/// the order the backfill visits rows in: table first, then
/// `(community_id, id)`, which is how PostgreSQL orders UUIDs too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModerationHomePosition {
    table: Table,
    community_id: Uuid,
    id: Uuid,
}

type Key = (Uuid, Uuid);

impl ModerationHomePosition {
    fn key(&self) -> Key {
        (self.community_id, self.id)
    }
}

/// The definition. See the module documentation.
pub struct ModerationHomeChannel {
    id: BackfillId,
}

impl ModerationHomeChannel {
    /// The definition, with its stable ID.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(MODERATION_HOME_CHANNEL_BACKFILL_ID)?,
        })
    }
}

/// The smallest and largest keys, as bounds for a table-wide range.
const MIN_KEY: Key = (Uuid::nil(), Uuid::nil());
const MAX_KEY: Key = (Uuid::from_u128(u128::MAX), Uuid::from_u128(u128::MAX));

impl Backfill for ModerationHomeChannel {
    type Position = ModerationHomePosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "store the home channel id on moderation reports and actions that have no channel"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<ModerationHomePosition>>> {
        Box::pin(async move {
            // The bound is the last row of the last table that has any.
            for table in [Table::Actions, Table::Reports] {
                if let Some((community_id, id)) = last_key(tx.conn()?, table).await? {
                    return Ok(Some(ModerationHomePosition {
                        table,
                        community_id,
                        id,
                    }));
                }
            }
            Ok(None)
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, ModerationHomePosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<ModerationHomePosition>>> {
        Box::pin(async move {
            for table in [Table::Reports, Table::Actions] {
                if batch.after.is_some_and(|after| table < after.table)
                    || table > batch.through.table
                {
                    continue;
                }
                // Strictly after the checkpoint when it is in this table,
                // otherwise from the table's first row.
                let (from, from_inclusive) = match batch.after {
                    Some(after) if after.table == table => (after.key(), false),
                    _ => (MIN_KEY, true),
                };
                let through = if batch.through.table == table {
                    batch.through.key()
                } else {
                    MAX_KEY
                };
                let page = page_keys(
                    tx.conn()?,
                    table,
                    from,
                    from_inclusive,
                    through,
                    i64::from(batch.limit.get()),
                )
                .await?;
                let Some(&(last_community, last_id, _)) = page.last() else {
                    continue;
                };
                // Rows of a community that is gone stay as they are: its
                // deletion removes them. A community that is being deleted
                // defers the batch, so no checkpoint passes its rows. Only a
                // community with a row to repair on this page is admitted:
                // one whose rows already have a channel changes nothing, so a
                // deletion that may still be aborted must not hold up the
                // repair of the others.
                let mut communities = Vec::new();
                let mut ids = Vec::new();
                let mut admitted: Option<(Uuid, bool)> = None;
                for &(community_id, id, needs_repair) in &page {
                    if !needs_repair {
                        continue;
                    }
                    let active = match admitted {
                        Some((current, active)) if current == community_id => active,
                        _ => {
                            let active = tx
                                .admit_community(CommunityId::from_uuid(community_id))
                                .await?;
                            admitted = Some((community_id, active));
                            active
                        }
                    };
                    if active {
                        communities.push(community_id);
                        ids.push(id);
                    }
                }
                set_home_channel(tx.conn()?, table, &communities, &ids).await?;
                let items = u32::try_from(page.len())
                    .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
                return Ok(BatchProgress {
                    last: Some(ModerationHomePosition {
                        table,
                        community_id: last_community,
                        id: last_id,
                    }),
                    items,
                });
            }
            Ok(BatchProgress {
                last: None,
                items: 0,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a ModerationHomePosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let mut unrepaired = 0_i64;
            for table in [Table::Reports, Table::Actions] {
                if table > bound.table {
                    continue;
                }
                let through = if bound.table == table {
                    bound.key()
                } else {
                    MAX_KEY
                };
                unrepaired += count_null_channels(tx.conn()?, table, through).await?;
            }
            Ok(if unrepaired == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{unrepaired} moderation rows through the bound still have no channel"
                ))
            })
        })
    }
}

async fn last_key(conn: &mut PgConnection, table: Table) -> StepResult<Option<Key>> {
    // scope-lint: fleet: the bound covers every community's rows
    let key = match table {
        Table::Reports => {
            sqlx::query_as(
                "SELECT community_id, id FROM moderation_reports \
                 ORDER BY community_id DESC, id DESC LIMIT 1",
            )
            .fetch_optional(conn)
            .await?
        }
        Table::Actions => {
            sqlx::query_as(
                "SELECT community_id, id FROM moderation_actions \
                 ORDER BY community_id DESC, id DESC LIMIT 1",
            )
            .fetch_optional(conn)
            .await?
        }
    };
    Ok(key)
}

/// Up to `limit` keys in `[from, through]` (or `(from, through]` when
/// `from_inclusive` is false), in primary-key order, whatever their channel,
/// each with whether its channel is NULL.
async fn page_keys(
    conn: &mut PgConnection,
    table: Table,
    from: Key,
    from_inclusive: bool,
    through: Key,
    limit: i64,
) -> StepResult<Vec<(Uuid, Uuid, bool)>> {
    // scope-lint: fleet: a batch pages across communities and admits each one it repairs
    let keys = match table {
        Table::Reports => {
            sqlx::query_as(
                "SELECT community_id, id, channel_id IS NULL FROM moderation_reports \
                 WHERE (community_id, id) >= ($1, $2) \
                   AND ($3 OR (community_id, id) <> ($1, $2)) \
                   AND (community_id, id) <= ($4, $5) \
                 ORDER BY community_id, id LIMIT $6",
            )
            .bind(from.0)
            .bind(from.1)
            .bind(from_inclusive)
            .bind(through.0)
            .bind(through.1)
            .bind(limit)
            .fetch_all(conn)
            .await?
        }
        Table::Actions => {
            sqlx::query_as(
                "SELECT community_id, id, channel_id IS NULL FROM moderation_actions \
                 WHERE (community_id, id) >= ($1, $2) \
                   AND ($3 OR (community_id, id) <> ($1, $2)) \
                   AND (community_id, id) <= ($4, $5) \
                 ORDER BY community_id, id LIMIT $6",
            )
            .bind(from.0)
            .bind(from.1)
            .bind(from_inclusive)
            .bind(through.0)
            .bind(through.1)
            .bind(limit)
            .fetch_all(conn)
            .await?
        }
    };
    Ok(keys)
}

/// Set the home id on the listed rows that still have no channel.
async fn set_home_channel(
    conn: &mut PgConnection,
    table: Table,
    communities: &[Uuid],
    ids: &[Uuid],
) -> StepResult<()> {
    if ids.is_empty() {
        return Ok(());
    }
    // scope-lint: fleet: each row is matched by its own (community_id, id) key
    match table {
        Table::Reports => {
            sqlx::query(
                "UPDATE moderation_reports r SET channel_id = $1 \
                 FROM unnest($2::uuid[], $3::uuid[]) AS k(community_id, id) \
                 WHERE r.community_id = k.community_id AND r.id = k.id \
                   AND r.channel_id IS NULL",
            )
            .bind(HOME_CHANNEL_ID)
            .bind(communities)
            .bind(ids)
            .execute(conn)
            .await?;
        }
        Table::Actions => {
            sqlx::query(
                "UPDATE moderation_actions a SET channel_id = $1 \
                 FROM unnest($2::uuid[], $3::uuid[]) AS k(community_id, id) \
                 WHERE a.community_id = k.community_id AND a.id = k.id \
                   AND a.channel_id IS NULL",
            )
            .bind(HOME_CHANNEL_ID)
            .bind(communities)
            .bind(ids)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

async fn count_null_channels(
    conn: &mut PgConnection,
    table: Table,
    through: Key,
) -> StepResult<i64> {
    // scope-lint: fleet: validation covers every community's rows
    let count = match table {
        Table::Reports => {
            sqlx::query_scalar(
                "SELECT count(*) FROM moderation_reports \
                 WHERE channel_id IS NULL AND (community_id, id) <= ($1, $2)",
            )
            .bind(through.0)
            .bind(through.1)
            .fetch_one(conn)
            .await?
        }
        Table::Actions => {
            sqlx::query_scalar(
                "SELECT count(*) FROM moderation_actions \
                 WHERE channel_id IS NULL AND (community_id, id) <= ($1, $2)",
            )
            .bind(through.0)
            .bind(through.1)
            .fetch_one(conn)
            .await?
        }
    };
    Ok(count)
}
