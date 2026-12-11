use super::{load_operation, load_scope, Reservation, ScopeState, SourceOperation, SourceScope};
use crate::store::artifact_query::{read_connection, read_snapshot};
use crate::{CommunityTx, Db, Result};
use buzz_core::artifact_source::{
    Binding, Mode, MAX_INVENTORY, MAX_INVENTORY_BYTES, PROOF_SECONDS,
};
use serde::Serialize;
use sqlx::{FromRow, PgConnection};
use std::collections::BTreeSet;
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
    anchor_exists: bool,
}

impl Candidate {
    fn visible(self, readable: &BTreeSet<Uuid>) -> Option<InventoryRow> {
        let (home, revision) = (self.home?, self.revision?);
        if !self.anchor_exists || ![home, self.channel].iter().all(|id| readable.contains(id)) {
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
    let ids = sqlx::query_scalar(
        "SELECT c.id FROM channels c WHERE c.community_id=$1 AND c.id=ANY($2)
         AND c.deleted_at IS NULL AND (c.visibility='open' OR EXISTS (
            SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id AND m.channel_id=c.id
            AND m.pubkey=$3 AND m.removed_at IS NULL AND m.role::text <> 'writer'))",
    )
    .bind(scope.community.as_uuid())
    .bind(channels)
    .bind(scope.owner.as_bytes())
    .fetch_all(conn)
    .await?;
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

// Left joins keep missing or redacted heads in the scan so their absence
// cannot turn restricted or damaged state into a complete inventory.
async fn page(
    conn: &mut PgConnection,
    scope: SourceScope,
    after: Uuid,
    resource: Option<&[u8]>,
) -> Result<Vec<Candidate>> {
    Ok(sqlx::query_as(
        "SELECT b.artifact_id AS artifact,b.resource,b.source,b.worker,b.route_channel AS channel,b.route_root AS root,
           b.archived,h.channel_id AS home,e.id AS revision,
           (b.route_root IS NULL OR EXISTS(SELECT 1 FROM events root
             WHERE root.community_id=b.community_id AND root.id=b.route_root
               AND root.channel_id=b.route_channel AND root.deleted_at IS NULL)) AS anchor_exists
         FROM artifact_source_bindings b
         LEFT JOIN artifact_heads h USING (community_id,artifact_id)
         LEFT JOIN events e ON e.community_id=h.community_id AND e.id=h.event_id AND e.channel_id=h.channel_id
           AND e.deleted_at IS NULL
         WHERE b.community_id=$1 AND b.scope_id=$2 AND b.artifact_id>$3
           AND ($4::bytea IS NULL OR b.resource=$4)
         ORDER BY b.artifact_id LIMIT $5",
    )
    .bind(scope.community.as_uuid()).bind(scope.id).bind(after).bind(resource).bind(PAGE_ROWS)
    .fetch_all(conn).await?)
}

fn channels_in_page(candidates: &[Candidate]) -> Vec<Uuid> {
    candidates
        .iter()
        .flat_map(|c| [Some(c.channel), c.home].into_iter().flatten())
        .collect()
}

async fn scan(
    conn: &mut PgConnection,
    scope: SourceScope,
    resource: Option<&[u8]>,
    mut collect: impl FnMut(InventoryRow),
) -> Result<bool> {
    let mut after = Uuid::nil();
    let mut total = 0;
    let mut complete = true;
    loop {
        let candidates = page(conn, scope, after, resource).await?;
        let Some(last) = candidates.last() else {
            return Ok(complete);
        };
        after = last.artifact;
        total += candidates.len();
        if total > MAX_INVENTORY {
            return Ok(false);
        }
        let readable = readable_channels(conn, scope, &channels_in_page(&candidates)).await?;
        for candidate in candidates {
            match candidate.visible(&readable) {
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
    // The generation fences all binding changes. Check the target's
    // visibility and payload again because channel access and redaction can
    // change independently of that generation.
    scan(tx.conn(), scope, Some(&reservation.resource), |_| {}).await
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
    db: &Db,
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
    let mut latest = read_connection(db).await?;
    let readable = readable_channels(
        &mut latest,
        scope,
        &channels.into_iter().collect::<Vec<_>>(),
    )
    .await?;
    if !readable.contains(&scope.channel) {
        return Ok(None);
    }
    let count = rows.len();
    rows.retain(|row| readable.contains(&row.channel) && readable.contains(&row.home));
    Ok(Some(count == rows.len()))
}

impl Db {
    /// Read one internally paged inventory. A partial HTTP response cannot
    /// carry a usable terminal proof.
    pub async fn artifact_source_inventory(&self, scope: SourceScope) -> Result<Option<Inventory>> {
        let mut tx = read_snapshot(self).await?;
        let Some(current) = load_scope(&mut tx, scope, false).await? else {
            return Ok(None);
        };
        if !can_read(&mut tx, scope, &[scope.channel]).await? {
            return Ok(None);
        }
        let mut buffer = InventoryBuffer::default();
        let accounted_for = scan(&mut tx, scope, None, |row| buffer.push(row)).await?;
        tx.commit().await?;
        let Some(visible) = refresh_access(self, scope, &mut buffer.rows).await? else {
            return Ok(None);
        };
        let complete = current.complete
            && accounted_for
            && visible
            && buffer.response_bytes <= MAX_INVENTORY_BYTES;
        Ok(Some(Inventory {
            complete_generation: complete.then_some(current.generation),
            generation: current.coverage_generation,
            rows: buffer.rows,
        }))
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
