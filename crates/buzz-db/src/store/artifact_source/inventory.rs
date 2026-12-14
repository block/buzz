use super::{load_operation, load_scope, Reservation, ScopeState, SourceOperation, SourceScope};
use crate::store::artifact_query::{
    prepare_read_snapshot, push_channel_access, read_connection, read_snapshot,
};
use crate::{CommunityTx, Db, Result};
use buzz_core::artifact_source::{
    Binding, Mode, MAX_INVENTORY, MAX_INVENTORY_BYTES, PROOF_SECONDS,
};
use serde::Serialize;
use sqlx::{FromRow, PgConnection, Postgres, QueryBuilder, Transaction};
use std::collections::BTreeSet;
use tokio::time::{timeout_at, Instant};
use uuid::Uuid;

const PAGE_ROWS: i64 = 100;

/// Owner-visible row from one frozen source inventory.
#[derive(Serialize)]
pub struct InventoryRow {
    /// Canonical resource hash.
    pub resource: String,
    /// Application-defined source and task reference.
    pub source: String,
    /// Immutable artifact identity.
    pub artifact: Uuid,
    /// Current revision at the snapshot.
    pub revision: String,
    /// Current artifact home.
    pub home: Uuid,
    /// Worker public key.
    pub worker: String,
    /// Work channel.
    pub channel: Uuid,
    /// Work conversation anchor, when declared.
    pub root: Option<String>,
    /// Whether the owner confirmed the worker is inactive.
    pub archived: bool,
}

/// One bounded inventory and its coverage at the captured generation.
pub struct Inventory {
    /// Only rows the scope owner is allowed to read.
    pub rows: Vec<InventoryRow>,
    /// Compare-and-swap value for updating enrolled scope coverage.
    pub generation: i64,
    /// Snapshot generation if the entire enrolled inventory was accounted for.
    pub complete_generation: Option<i64>,
}

#[derive(FromRow)]
struct Candidate {
    artifact: Uuid,
    resource: Vec<u8>,
    source: String,
    worker: Vec<u8>,
    channel: Uuid,
    root: Option<Vec<u8>>,
    archived: bool,
    home: Option<Uuid>,
    revision: Option<Vec<u8>>,
    visible: bool,
}

impl Candidate {
    fn into_visible_row(self) -> Option<InventoryRow> {
        let (home, revision) = (self.home?, self.revision?);
        if !self.visible {
            return None;
        }
        Some(InventoryRow {
            resource: hex::encode(self.resource),
            source: self.source,
            artifact: self.artifact,
            revision: hex::encode(revision),
            home,
            worker: hex::encode(self.worker),
            channel: self.channel,
            root: self.root.map(hex::encode),
            archived: self.archived,
        })
    }
}

async fn readable_channels(
    conn: &mut PgConnection,
    scope: SourceScope,
    channels: &[Uuid],
) -> Result<BTreeSet<Uuid>> {
    // scope-lint: manual: c.community_id is bound below; members join on community_id.
    let mut query = QueryBuilder::new("SELECT c.id FROM channels c WHERE c.community_id=");
    query
        .push_bind(scope.community.as_uuid())
        .push(" AND c.id=ANY(")
        .push_bind(channels)
        .push(") AND ");
    push_channel_access(&mut query, scope.owner.as_bytes(), &[scope.channel]);
    let ids = query.build_query_scalar().fetch_all(conn).await?;
    Ok(ids.into_iter().collect())
}

pub(super) async fn can_read(
    conn: &mut PgConnection,
    scope: SourceScope,
    channels: &[Uuid],
) -> Result<bool> {
    let readable = readable_channels(conn, scope, channels).await?;
    Ok(channels.iter().all(|channel| readable.contains(channel)))
}

pub(super) async fn valid_root(
    conn: &mut PgConnection,
    scope: SourceScope,
    binding: &Binding,
) -> Result<bool> {
    let Some(root) = binding.root else {
        return Ok(true);
    };
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND channel_id=$2
         AND id=$3 AND deleted_at IS NULL AND kind IN (9,40002,45001,45003))",
    )
    .bind(scope.community.as_uuid())
    .bind(binding.channel)
    .bind(root.as_bytes())
    .fetch_one(conn)
    .await?)
}

// scope-lint: manual: caller supplies a fixed channel UUID expression from the scoped query.
fn push_readable_channel(
    query: &mut QueryBuilder<Postgres>,
    scope: SourceScope,
    channel: &'static str,
) {
    query
        .push("EXISTS (SELECT 1 FROM channels c WHERE c.community_id=")
        .push_bind(*scope.community.as_uuid())
        .push(" AND c.id=")
        .push(channel)
        .push(" AND ");
    push_channel_access(query, scope.owner.as_bytes(), &[scope.channel]);
    query.push(")");
}

// scope-lint: manual: each event and head joins on community_id; bindings filter that key.
fn push_candidate_visibility(query: &mut QueryBuilder<Postgres>, scope: SourceScope) {
    query.push(
        "(e.id IS NOT NULL AND (b.route_root IS NULL OR EXISTS (SELECT 1 FROM events root
             WHERE root.community_id=b.community_id AND root.id=b.route_root
               AND root.channel_id=b.route_channel AND root.deleted_at IS NULL
               AND root.kind IN (9,40002,45001,45003))) AND ",
    );
    push_readable_channel(query, scope, "h.channel_id");
    query.push(" AND ");
    push_readable_channel(query, scope, "b.route_channel");
    // Preserve missing or redacted heads so they always make the cut incomplete.
    query.push(") AS visible FROM artifact_source_bindings b
         LEFT JOIN artifact_heads h ON h.community_id=b.community_id AND h.artifact_id=b.artifact_id
           AND h.event_id=b.event_id
         LEFT JOIN events e ON e.community_id=h.community_id AND e.id=h.event_id AND e.channel_id=h.channel_id
           AND e.kind=45010 AND e.deleted_at IS NULL
         WHERE b.community_id=").push_bind(*scope.community.as_uuid())
        .push(" AND b.scope_id=").push_bind(scope.id);
}

async fn page(
    conn: &mut PgConnection,
    scope: SourceScope,
    after: Option<Uuid>,
) -> Result<Vec<Candidate>> {
    // scope-lint: manual: push_candidate_visibility binds b.community_id and scopes every join.
    let mut query = QueryBuilder::new(
        "SELECT b.artifact_id AS artifact,b.resource,b.source,b.worker,b.route_channel AS channel,b.route_root AS root,
           b.archived,h.channel_id AS home,e.id AS revision, ",
    );
    push_candidate_visibility(&mut query, scope);
    if let Some(after) = after {
        query.push(" AND b.artifact_id>").push_bind(after);
    }
    query
        .push(" ORDER BY b.artifact_id LIMIT ")
        .push_bind(PAGE_ROWS);
    Ok(query.build_query_as().fetch_all(conn).await?)
}

async fn scan(
    conn: &mut PgConnection,
    scope: SourceScope,
    mut collect: impl FnMut(InventoryRow),
) -> Result<bool> {
    let mut after = None;
    let mut total = 0;
    let mut complete = true;
    loop {
        let candidates = page(conn, scope, after).await?;
        let Some(last) = candidates.last() else {
            return Ok(complete);
        };
        after = Some(last.artifact);
        total += candidates.len();
        if total > MAX_INVENTORY {
            return Ok(false);
        }
        for candidate in candidates {
            match candidate.into_visible_row() {
                Some(row) => collect(row),
                None => complete = false,
            }
        }
        if total % (PAGE_ROWS as usize) != 0 {
            return Ok(complete);
        }
    }
}

pub(super) async fn proof_is_current(
    tx: &mut CommunityTx,
    scope: SourceScope,
    current: &ScopeState,
    reservation: &Reservation,
) -> Result<bool> {
    let Some((generation, started_at)) = reservation.proof else {
        return Ok(false);
    };
    if (current.complete, current.generation) != (true, generation) || !proof_is_fresh(started_at) {
        return Ok(false);
    }
    // Access and redaction can change without advancing the generation. Check
    // the whole bounded scope in one statement while holding its write lock.
    // scope-lint: manual: both helpers bind the same community and scope every join.
    let mut query = QueryBuilder::new("SELECT ");
    push_readable_channel(&mut query, scope, "origin.id");
    query
        .push(" AND (SELECT count(*) <= ")
        .push_bind(MAX_INVENTORY as i64)
        .push(" AND COALESCE(bool_and(visible), true) FROM (SELECT ");
    push_candidate_visibility(&mut query, scope);
    query
        .push(" ORDER BY b.artifact_id LIMIT ")
        .push_bind(MAX_INVENTORY as i64 + 1)
        .push(") checked) FROM (SELECT ")
        .push_bind(scope.channel)
        .push("::uuid AS id) origin");
    Ok(query.build_query_scalar().fetch_one(tx.conn()).await?)
}

fn proof_is_fresh(started_at: u64) -> bool {
    let now = chrono::Utc::now().timestamp() as u64;
    now.checked_sub(started_at)
        .is_some_and(|age| age < PROOF_SECONDS)
}

#[derive(Default)]
struct InventoryBuffer {
    rows: Vec<InventoryRow>,
    response_bytes: usize,
}

impl InventoryBuffer {
    fn push(&mut self, row: InventoryRow) {
        // Fixed fields fit in 512 bytes. JSON escaping can expand
        // each source byte to six bytes.
        self.response_bytes += 512 + 6 * row.source.len();
        if self.response_bytes <= MAX_INVENTORY_BYTES {
            self.rows.push(row);
        }
    }
}

async fn refresh_access(
    conn: &mut PgConnection,
    scope: SourceScope,
    rows: &mut Vec<InventoryRow>,
) -> Result<Option<bool>> {
    // Access changes during the read can revoke data before it leaves
    // the relay, even though every row came from the same frozen cut.
    let channels: BTreeSet<_> = rows
        .iter()
        .flat_map(|r| [r.home, r.channel])
        .chain([scope.channel])
        .collect();
    let mut latest = Transaction::<Postgres>::begin(conn, None).await?;
    sqlx::query("SET LOCAL statement_timeout='2s'")
        .execute(&mut *latest)
        .await?;
    let readable = readable_channels(
        &mut latest,
        scope,
        &channels.into_iter().collect::<Vec<_>>(),
    )
    .await?;
    latest.commit().await?;
    if !readable.contains(&scope.channel) {
        return Ok(None);
    }
    let count = rows.len();
    rows.retain(|row| readable.contains(&row.channel) && readable.contains(&row.home));
    Ok(Some(count == rows.len()))
}

async fn read_inventory(conn: &mut PgConnection, scope: SourceScope) -> Result<Option<Inventory>> {
    let mut tx = Transaction::<Postgres>::begin(&mut *conn, None).await?;
    prepare_read_snapshot(&mut tx).await?;
    let Some(current) = load_scope(&mut tx, scope, false).await? else {
        return Ok(None);
    };
    if !can_read(&mut tx, scope, &[scope.channel]).await? {
        return Ok(None);
    }
    let mut buffer = InventoryBuffer::default();
    let accounted_for = scan(&mut tx, scope, |row| buffer.push(row)).await?;
    tx.commit().await?;
    let Some(visible) = refresh_access(conn, scope, &mut buffer.rows).await? else {
        return Ok(None);
    };
    let complete = current.complete
        && scope.epoch == Some(current.admission_epoch)
        && accounted_for
        && visible
        && buffer.response_bytes <= MAX_INVENTORY_BYTES;
    Ok(Some(Inventory {
        complete_generation: complete.then_some(current.generation),
        generation: current.coverage_generation,
        rows: buffer.rows,
    }))
}

impl Db {
    /// Read a bounded inventory and return its connection before releasing the work slot.
    pub async fn artifact_source_inventory(
        &self,
        scope: SourceScope,
        deadline: Instant,
    ) -> Result<Option<Inventory>> {
        let Ok(connection) = timeout_at(deadline, read_connection(self)).await else {
            return Ok(None);
        };
        let mut connection = connection?;
        let result = timeout_at(deadline, read_inventory(&mut connection, scope)).await;
        // On interruption, SQLx has queued a rollback on this borrowed connection.
        // Await its pool return so another scan cannot start while cleanup runs.
        connection.return_to_pool().await;
        result.unwrap_or(Ok(None))
    }

    /// Read the latest state of the specified operation under the owner's
    /// source scope. Missing and inaccessible scopes answer alike.
    pub async fn artifact_source_operation(
        &self,
        scope: SourceScope,
        id: Uuid,
    ) -> Result<Option<SourceOperation>> {
        let mut tx = read_snapshot(self).await?;
        if load_scope(&mut tx, scope, false).await?.is_none()
            || !can_read(&mut tx, scope, &[scope.channel]).await?
        {
            return Ok(None);
        }
        let operation = load_operation(&mut tx, scope, id)
            .await?
            .map(|saved| SourceOperation {
                held: !saved.released,
                mode: if saved.sweep {
                    Mode::Sweep
                } else {
                    Mode::Dispatch
                },
                admitted: saved.artifact_id.is_some(),
            });
        tx.commit().await?;
        Ok(operation)
    }
}
