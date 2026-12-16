//! Backfill: store the home channel id on workflow rows that predate it.
//!
//! A workflow with no channel used to store a NULL `channel_id`, and its runs,
//! approvals and scheduled fires stored no channel at all. Writers now store
//! the workflow's channel on every one of these rows, or [`HOME_CHANNEL_ID`]
//! when the workflow has none, and readers accept both. This definition
//! rewrites the old NULL rows, so a later migration can make the columns
//! `NOT NULL`:
//!
//! - `workflows`: NULL becomes the home id. A workflow's channel never
//!   changes, so a NULL row has none.
//! - `workflow_runs`, `workflow_approvals`, `scheduled_workflow_fires`: the
//!   channel of the row's workflow, or the home id when the workflow has none
//!   or is gone.
//!
//! The source set is every row of the four tables, in the order above, each
//! ordered by its primary key. A batch reads one page of keys, takes the
//! community deletion lock for each community that has a NULL channel on the
//! page, and repairs those rows. Every batch reads at most its limit of rows
//! whatever their channels, so its cost does not depend on how many NULL rows
//! remain. A rerun changes nothing.
//!
//! Start it only after every relay that writes these tables stores the home
//! id. A relay that still writes NULL after the bound is captured leaves rows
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
pub const WORKFLOW_HOME_CHANNEL_BACKFILL_ID: &str = "workflow.home_channel.v1";

/// Most rows one batch reads.
const BATCH_LIMIT: u32 = 1000;

/// A row of `workflows` or `workflow_runs`, by its primary key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct IdKey {
    community_id: Uuid,
    id: Uuid,
}

/// A row of `workflow_approvals`, by its primary key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TokenKey {
    community_id: Uuid,
    token: Vec<u8>,
}

/// A row of `scheduled_workflow_fires`, by its primary key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FireKey {
    community_id: Uuid,
    workflow_id: Uuid,
    scheduled_for: DateTime<Utc>,
}

/// A row of one of the four tables. The derived order is the order the
/// backfill visits rows in: table first, then the primary key, which is how
/// PostgreSQL orders UUIDs, bytes and timestamps too.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowHomePosition {
    /// A row of `workflows`.
    Workflow(IdKey),
    /// A row of `workflow_runs`.
    Run(IdKey),
    /// A row of `workflow_approvals`.
    Approval(TokenKey),
    /// A row of `scheduled_workflow_fires`.
    Fire(FireKey),
}

/// Which table a position is in, in visiting order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Table {
    Workflows,
    Runs,
    Approvals,
    Fires,
}

const TABLES: [Table; 4] = [
    Table::Workflows,
    Table::Runs,
    Table::Approvals,
    Table::Fires,
];

type Position = WorkflowHomePosition;

impl Position {
    fn table(&self) -> Table {
        match self {
            Self::Workflow(_) => Table::Workflows,
            Self::Run(_) => Table::Runs,
            Self::Approval(_) => Table::Approvals,
            Self::Fire(_) => Table::Fires,
        }
    }

    fn community(&self) -> Uuid {
        match self {
            Self::Workflow(key) | Self::Run(key) => key.community_id,
            Self::Approval(key) => key.community_id,
            Self::Fire(key) => key.community_id,
        }
    }

    /// The smallest key of `table`, where its first batch starts.
    fn first(table: Table) -> Self {
        let nil = Uuid::nil();
        match table {
            Table::Workflows => Self::Workflow(IdKey {
                community_id: nil,
                id: nil,
            }),
            Table::Runs => Self::Run(IdKey {
                community_id: nil,
                id: nil,
            }),
            Table::Approvals => Self::Approval(TokenKey {
                community_id: nil,
                token: Vec::new(),
            }),
            Table::Fires => Self::Fire(FireKey {
                community_id: nil,
                workflow_id: nil,
                scheduled_for: NaiveDate::from_ymd_opt(1, 1, 1)
                    .and_then(|day| day.and_hms_opt(0, 0, 0))
                    .map_or(DateTime::UNIX_EPOCH, |at| at.and_utc()),
            }),
        }
    }
}

/// The definition. See the module documentation.
pub struct WorkflowHomeChannel {
    id: BackfillId,
}

impl WorkflowHomeChannel {
    /// The definition, with its stable ID.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self {
            id: BackfillId::new(WORKFLOW_HOME_CHANNEL_BACKFILL_ID)?,
        })
    }
}

impl Backfill for WorkflowHomeChannel {
    type Position = WorkflowHomePosition;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "store the home channel id on workflows, runs, approvals and scheduled fires that have no channel"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::MIN.saturating_add(BATCH_LIMIT - 1)
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<Position>>> {
        Box::pin(async move {
            // The bound is the last row of the last table that has any.
            for table in TABLES.into_iter().rev() {
                if let Some(last) = last_key(tx.conn(), table).await? {
                    return Ok(Some(last));
                }
            }
            Ok(None)
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, Position>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<Position>>> {
        Box::pin(async move {
            for table in TABLES {
                if batch.after.is_some_and(|after| table < after.table())
                    || table > batch.through.table()
                {
                    continue;
                }
                // Strictly after the checkpoint when it is in this table,
                // otherwise from the table's first row.
                let first = Position::first(table);
                let (from, from_inclusive) = match batch.after {
                    Some(after) if after.table() == table => (after, false),
                    _ => (&first, true),
                };
                let through = (batch.through.table() == table).then_some(batch.through);
                let page = page_keys(
                    tx.conn(),
                    from,
                    from_inclusive,
                    through,
                    i64::from(batch.limit.get()),
                )
                .await?;
                let Some((last, _)) = page.last().cloned() else {
                    continue;
                };
                // Rows of a community that is gone stay as they are: its
                // deletion removes them. A community that is being deleted
                // defers the batch, so no checkpoint passes its rows. Only a
                // community with a row to repair on this page is admitted:
                // one whose rows already have a channel changes nothing, so a
                // deletion that may still be aborted must not hold up the
                // repair of the others.
                let mut repair = Vec::new();
                let mut admitted: Option<(Uuid, bool)> = None;
                for (position, needs_repair) in &page {
                    if !needs_repair {
                        continue;
                    }
                    let community = position.community();
                    let active = match admitted {
                        Some((current, active)) if current == community => active,
                        _ => {
                            let active = tx
                                .admit_community(CommunityId::from_uuid(community))
                                .await?;
                            admitted = Some((community, active));
                            active
                        }
                    };
                    if active {
                        repair.push(position.clone());
                    }
                }
                set_channels(tx.conn(), table, &repair).await?;
                let items = u32::try_from(page.len())
                    .map_err(|_| StepError::blocked("batch read more rows than its limit"))?;
                return Ok(BatchProgress {
                    last: Some(last),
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
        bound: Option<&'a Position>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let mut unrepaired = 0_i64;
            for table in TABLES {
                if table > bound.table() {
                    continue;
                }
                let through = (bound.table() == table).then_some(bound);
                unrepaired += count_null_channels(tx.conn(), table, through).await?;
            }
            Ok(if unrepaired == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!(
                    "{unrepaired} workflow rows through the bound still have no channel"
                ))
            })
        })
    }
}

/// The key a bounded query binds when it has no upper bound (the flag says
/// so), and the key of a table-wide scan otherwise unused.
fn unbounded(through: Option<&Position>, table: Table) -> (bool, Position) {
    match through {
        Some(through) => (false, through.clone()),
        None => (true, Position::first(table)),
    }
}

async fn last_key(conn: &mut PgConnection, table: Table) -> StepResult<Option<Position>> {
    // scope-lint: fleet: the bound covers every community's rows
    Ok(match table {
        Table::Workflows => sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT community_id, id FROM workflows ORDER BY community_id DESC, id DESC LIMIT 1",
        )
        .fetch_optional(conn)
        .await?
        .map(|(community_id, id)| Position::Workflow(IdKey { community_id, id })),
        Table::Runs => sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT community_id, id FROM workflow_runs \
             ORDER BY community_id DESC, id DESC LIMIT 1",
        )
        .fetch_optional(conn)
        .await?
        .map(|(community_id, id)| Position::Run(IdKey { community_id, id })),
        Table::Approvals => sqlx::query_as::<_, (Uuid, Vec<u8>)>(
            "SELECT community_id, token FROM workflow_approvals \
             ORDER BY community_id DESC, token DESC LIMIT 1",
        )
        .fetch_optional(conn)
        .await?
        .map(|(community_id, token)| {
            Position::Approval(TokenKey {
                community_id,
                token,
            })
        }),
        Table::Fires => sqlx::query_as::<_, (Uuid, Uuid, DateTime<Utc>)>(
            "SELECT community_id, workflow_id, scheduled_for FROM scheduled_workflow_fires \
             ORDER BY community_id DESC, workflow_id DESC, scheduled_for DESC LIMIT 1",
        )
        .fetch_optional(conn)
        .await?
        .map(|(community_id, workflow_id, scheduled_for)| {
            Position::Fire(FireKey {
                community_id,
                workflow_id,
                scheduled_for,
            })
        }),
    })
}

/// Up to `limit` keys of `from`'s table in `[from, through]` (or
/// `(from, through]` when `from_inclusive` is false; no upper bound when
/// `through` is `None`), in primary-key order, whatever their channel, each
/// with whether its channel is NULL.
async fn page_keys(
    conn: &mut PgConnection,
    from: &Position,
    from_inclusive: bool,
    through: Option<&Position>,
    limit: i64,
) -> StepResult<Vec<(Position, bool)>> {
    let (no_upper_bound, through) = unbounded(through, from.table());
    // The `through` key always has the same shape as `from`: both are in
    // the table being paged.
    // scope-lint: fleet: a batch pages across communities and admits each one it repairs
    Ok(match (from, &through) {
        (Position::Workflow(from), Position::Workflow(through)) => {
            sqlx::query_as::<_, (Uuid, Uuid, bool)>(
                "SELECT community_id, id, channel_id IS NULL FROM workflows \
                 WHERE (community_id, id) >= ($1, $2) \
                   AND ($3 OR (community_id, id) <> ($1, $2)) \
                   AND ($4 OR (community_id, id) <= ($5, $6)) \
                 ORDER BY community_id, id LIMIT $7",
            )
            .bind(from.community_id)
            .bind(from.id)
            .bind(from_inclusive)
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(through.id)
            .bind(limit)
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|(community_id, id, null)| (Position::Workflow(IdKey { community_id, id }), null))
            .collect()
        }
        (Position::Run(from), Position::Run(through)) => sqlx::query_as::<_, (Uuid, Uuid, bool)>(
            "SELECT community_id, id, channel_id IS NULL FROM workflow_runs \
                 WHERE (community_id, id) >= ($1, $2) \
                   AND ($3 OR (community_id, id) <> ($1, $2)) \
                   AND ($4 OR (community_id, id) <= ($5, $6)) \
                 ORDER BY community_id, id LIMIT $7",
        )
        .bind(from.community_id)
        .bind(from.id)
        .bind(from_inclusive)
        .bind(no_upper_bound)
        .bind(through.community_id)
        .bind(through.id)
        .bind(limit)
        .fetch_all(conn)
        .await?
        .into_iter()
        .map(|(community_id, id, null)| (Position::Run(IdKey { community_id, id }), null))
        .collect(),
        (Position::Approval(from), Position::Approval(through)) => {
            sqlx::query_as::<_, (Uuid, Vec<u8>, bool)>(
                "SELECT community_id, token, channel_id IS NULL FROM workflow_approvals \
                 WHERE (community_id, token) >= ($1, $2) \
                   AND ($3 OR (community_id, token) <> ($1, $2)) \
                   AND ($4 OR (community_id, token) <= ($5, $6)) \
                 ORDER BY community_id, token LIMIT $7",
            )
            .bind(from.community_id)
            .bind(&from.token)
            .bind(from_inclusive)
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(&through.token)
            .bind(limit)
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|(community_id, token, null)| {
                (
                    Position::Approval(TokenKey {
                        community_id,
                        token,
                    }),
                    null,
                )
            })
            .collect()
        }
        (Position::Fire(from), Position::Fire(through)) => {
            sqlx::query_as::<_, (Uuid, Uuid, DateTime<Utc>, bool)>(
                "SELECT community_id, workflow_id, scheduled_for, channel_id IS NULL \
                 FROM scheduled_workflow_fires \
                 WHERE (community_id, workflow_id, scheduled_for) >= ($1, $2, $3) \
                   AND ($4 OR (community_id, workflow_id, scheduled_for) <> ($1, $2, $3)) \
                   AND ($5 OR (community_id, workflow_id, scheduled_for) <= ($6, $7, $8)) \
                 ORDER BY community_id, workflow_id, scheduled_for LIMIT $9",
            )
            .bind(from.community_id)
            .bind(from.workflow_id)
            .bind(from.scheduled_for)
            .bind(from_inclusive)
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(through.workflow_id)
            .bind(through.scheduled_for)
            .bind(limit)
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|(community_id, workflow_id, scheduled_for, null)| {
                (
                    Position::Fire(FireKey {
                        community_id,
                        workflow_id,
                        scheduled_for,
                    }),
                    null,
                )
            })
            .collect()
        }
        _ => return Err(StepError::blocked("page bounds are in different tables")),
    })
}

/// Set the channel on the listed rows of `table` that still have none:
/// the home id for a workflow, and for a child row its workflow's channel,
/// or the home id when the workflow has none or is gone.
async fn set_channels(conn: &mut PgConnection, table: Table, rows: &[Position]) -> StepResult<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let ids = || {
        let mut communities = Vec::with_capacity(rows.len());
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            if let Position::Workflow(key) | Position::Run(key) = row {
                communities.push(key.community_id);
                ids.push(key.id);
            }
        }
        (communities, ids)
    };
    // scope-lint: fleet: each row is matched by its own primary key
    match table {
        Table::Workflows => {
            let (communities, ids) = ids();
            sqlx::query(
                "UPDATE workflows w SET channel_id = $1 \
                 FROM unnest($2::uuid[], $3::uuid[]) AS k(community_id, id) \
                 WHERE w.community_id = k.community_id AND w.id = k.id \
                   AND w.channel_id IS NULL",
            )
            .bind(HOME_CHANNEL_ID)
            .bind(communities)
            .bind(ids)
            .execute(conn)
            .await?;
        }
        Table::Runs => {
            let (communities, ids) = ids();
            sqlx::query(
                "UPDATE workflow_runs r SET channel_id = COALESCE( \
                     (SELECT w.channel_id FROM workflows w \
                      WHERE w.community_id = r.community_id AND w.id = r.workflow_id), $1) \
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
        Table::Approvals => {
            let mut communities = Vec::with_capacity(rows.len());
            let mut tokens = Vec::with_capacity(rows.len());
            for row in rows {
                if let Position::Approval(key) = row {
                    communities.push(key.community_id);
                    tokens.push(key.token.clone());
                }
            }
            sqlx::query(
                "UPDATE workflow_approvals a SET channel_id = COALESCE( \
                     (SELECT w.channel_id FROM workflows w \
                      WHERE w.community_id = a.community_id AND w.id = a.workflow_id), $1) \
                 FROM unnest($2::uuid[], $3::bytea[]) AS k(community_id, token) \
                 WHERE a.community_id = k.community_id AND a.token = k.token \
                   AND a.channel_id IS NULL",
            )
            .bind(HOME_CHANNEL_ID)
            .bind(communities)
            .bind(tokens)
            .execute(conn)
            .await?;
        }
        Table::Fires => {
            let mut communities = Vec::with_capacity(rows.len());
            let mut workflows = Vec::with_capacity(rows.len());
            let mut scheduled = Vec::with_capacity(rows.len());
            for row in rows {
                if let Position::Fire(key) = row {
                    communities.push(key.community_id);
                    workflows.push(key.workflow_id);
                    scheduled.push(key.scheduled_for);
                }
            }
            sqlx::query(
                "UPDATE scheduled_workflow_fires f SET channel_id = COALESCE( \
                     (SELECT w.channel_id FROM workflows w \
                      WHERE w.community_id = f.community_id AND w.id = f.workflow_id), $1) \
                 FROM unnest($2::uuid[], $3::uuid[], $4::timestamptz[]) \
                      AS k(community_id, workflow_id, scheduled_for) \
                 WHERE f.community_id = k.community_id AND f.workflow_id = k.workflow_id \
                   AND f.scheduled_for = k.scheduled_for AND f.channel_id IS NULL",
            )
            .bind(HOME_CHANNEL_ID)
            .bind(communities)
            .bind(workflows)
            .bind(scheduled)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

/// Rows of `table` through `through` (all of them when `None`) that still
/// store NULL.
async fn count_null_channels(
    conn: &mut PgConnection,
    table: Table,
    through: Option<&Position>,
) -> StepResult<i64> {
    let (no_upper_bound, through) = unbounded(through, table);
    // scope-lint: fleet: validation covers every community's rows
    let count = match (table, &through) {
        (Table::Workflows, Position::Workflow(through)) => {
            sqlx::query_scalar(
                "SELECT count(*) FROM workflows WHERE channel_id IS NULL \
                 AND ($1 OR (community_id, id) <= ($2, $3))",
            )
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(through.id)
            .fetch_one(conn)
            .await?
        }
        (Table::Runs, Position::Run(through)) => {
            sqlx::query_scalar(
                "SELECT count(*) FROM workflow_runs WHERE channel_id IS NULL \
                 AND ($1 OR (community_id, id) <= ($2, $3))",
            )
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(through.id)
            .fetch_one(conn)
            .await?
        }
        (Table::Approvals, Position::Approval(through)) => {
            sqlx::query_scalar(
                "SELECT count(*) FROM workflow_approvals WHERE channel_id IS NULL \
                 AND ($1 OR (community_id, token) <= ($2, $3))",
            )
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(&through.token)
            .fetch_one(conn)
            .await?
        }
        (Table::Fires, Position::Fire(through)) => {
            sqlx::query_scalar(
                "SELECT count(*) FROM scheduled_workflow_fires WHERE channel_id IS NULL \
                 AND ($1 OR (community_id, workflow_id, scheduled_for) <= ($2, $3, $4))",
            )
            .bind(no_upper_bound)
            .bind(through.community_id)
            .bind(through.workflow_id)
            .bind(through.scheduled_for)
            .fetch_one(conn)
            .await?
        }
        _ => return Err(StepError::blocked("bound is in a different table")),
    };
    Ok(count)
}
