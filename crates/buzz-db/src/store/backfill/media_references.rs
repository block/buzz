//! Repair the signed-event projection maintained by admitted event writers.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use buzz_core::{media::extract_reference_entries_from_parts, CommunityId};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{
    Backfill, BackfillId, BackfillTx, Batch, BatchProgress, BoxFuture, EventPosition,
    InvalidBackfillId, StepError, StepResult, Validation, ValidationPage,
};

#[cfg(test)]
mod postgres_tests;

/// Stable identity of the historical media reference projection.
pub const MEDIA_REFERENCES_BACKFILL_ID: &str = "media.references.v1";
const BATCH_LIMIT: NonZeroU32 = match NonZeroU32::new(5_000) {
    Some(limit) => limit,
    None => panic!("the media backfill limit is not zero"),
};
const PAYLOAD_BUDGET: usize = 16 * 1024 * 1024;
const ENTRY_BUDGET: usize = 32_768;

/// Populate reference keys for live historical events; never starts itself.
pub struct MediaReferences(BackfillId);

impl MediaReferences {
    /// Construct the manual definition registered by the relay.
    pub fn new() -> Result<Self, InvalidBackfillId> {
        Ok(Self(BackfillId::new(MEDIA_REFERENCES_BACKFILL_ID)?))
    }
}

type Key = (Uuid, DateTime<Utc>, Vec<u8>);

/// Independent inclusive bounds for the event repair and the orphan sweep.
/// Both are frozen at start; later work is owned by the serving writers.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MediaPosition {
    events: Option<EventPosition>,
    references: Option<EventPosition>,
    cursor: Cursor,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Cursor {
    Events(Option<EventPosition>),
    References(Option<EventPosition>),
    Done,
}

impl MediaPosition {
    fn at(&self, cursor: Cursor) -> Self {
        Self {
            cursor,
            ..self.clone()
        }
    }
}

const VALIDATION_PAGES_PER_SLICE: usize = 64;
// A page in the reference index covers event identities rather than each
// duplicate hash/base row; keep those pages smaller than event pages.
const SWEEP_KEYS: i64 = 256;

fn require_writer() -> StepResult<()> {
    if crate::store::event_follow_up::media_reference_writer_enabled() {
        Ok(())
    } else {
        Err(StepError::blocked("enable the media reference writer throughout the fleet before starting or completing this backfill"))
    }
}

impl Backfill for MediaReferences {
    type Position = MediaPosition;

    fn id(&self) -> &BackfillId {
        &self.0
    }
    fn description(&self) -> &str {
        "Populate and validate the structured media reference index."
    }
    fn batch_limit(&self) -> NonZeroU32 {
        BATCH_LIMIT
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<MediaPosition>>> {
        Box::pin(async move {
            require_writer()?;
            // scope-lint: fleet: capture the deployment-wide event PK upper bound, read only
            let events = sqlx::query_as::<_, Key>("SELECT community_id, created_at, id FROM events ORDER BY community_id DESC, created_at DESC, id DESC LIMIT 1")
                .fetch_optional(tx.conn()).await?.map(EventPosition::from_row);
            // scope-lint: fleet: capture the independent projection upper bound, including orphan-only communities
            let references = sqlx::query_as::<_, Key>("SELECT community_id, event_created_at, event_id FROM media_references ORDER BY community_id DESC,event_created_at DESC,event_id DESC LIMIT 1")
                .fetch_optional(tx.conn()).await?.map(EventPosition::from_row);
            Ok(
                (events.is_some() || references.is_some()).then_some(MediaPosition {
                    events,
                    references,
                    cursor: Cursor::Done,
                }),
            )
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, MediaPosition>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<MediaPosition>>> {
        Box::pin(async move {
            let bound = batch.through;
            let cursor = batch
                .after
                .map(|p| &p.cursor)
                .unwrap_or(&Cursor::Events(None));
            match cursor {
                Cursor::Events(after) => {
                    let keys = next_keys(
                        tx.conn(),
                        Sources::Events,
                        after.as_ref(),
                        bound.events.as_ref(),
                        i64::from(batch.limit.get()),
                    )
                    .await?;
                    let Some(first) = keys.first() else {
                        let next = if bound.references.is_some() {
                            Cursor::References(None)
                        } else {
                            Cursor::Done
                        };
                        return Ok(progress(bound, next, 0));
                    };
                    let community = first.0;
                    let covered = if tx
                        .admit_community(CommunityId::from_uuid(community))
                        .await?
                    {
                        // Liveness is rechecked under a source row lock before writing.
                        let projected =
                            inspect(tx.conn(), community, &keys, Inspect::Repair).await?;
                        let Projection::Repair { rows, covered } = projected else {
                            return Err(StepError::blocked("unexpected media projection result"));
                        };
                        if !rows.hashes.is_empty() {
                            sqlx::query("INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask)
                                SELECT $1,r.hash,r.base,r.created_at,r.id,r.mask
                                FROM UNNEST($2::text[], $3::text[], $4::timestamptz[], $5::bytea[], $6::smallint[])
                                     AS r(hash,base,created_at,id,mask)
                                ON CONFLICT (community_id,sha256,url_base,event_created_at,event_id)
                                DO UPDATE SET source_mask = media_references.source_mask | EXCLUDED.source_mask")
                                .bind(community).bind(&rows.hashes).bind(&rows.bases).bind(&rows.dates).bind(&rows.ids).bind(&rows.masks)
                                .execute(tx.conn()).await?;
                        }
                        covered
                    } else {
                        keys.len()
                    };
                    let last = last_covered(&keys, covered)?;
                    Ok(progress(bound, Cursor::Events(Some(last)), covered))
                }
                Cursor::References(after) => {
                    let keys = next_keys(
                        tx.conn(),
                        Sources::References,
                        after.as_ref(),
                        bound.references.as_ref(),
                        SWEEP_KEYS.min(i64::from(batch.limit.get())),
                    )
                    .await?;
                    let Some(first) = keys.first() else {
                        return Ok(progress(bound, Cursor::Done, 0));
                    };
                    let community = first.0;
                    sweep_nonlive(tx, community, &keys).await?;
                    Ok(progress(
                        bound,
                        Cursor::References(Some(last_covered(&keys, keys.len())?)),
                        keys.len(),
                    ))
                }
                Cursor::Done => Ok(progress(bound, Cursor::Done, 0)),
            }
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a MediaPosition>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let mut cursor = None;
            loop {
                match self.validate_page(tx, bound, cursor.as_ref()).await? {
                    ValidationPage::Finish(verdict) => return Ok(verdict),
                    ValidationPage::Advance(next) => cursor = Some(next),
                }
            }
        })
    }

    fn uses_validation_checkpoint(&self) -> bool {
        true
    }

    fn validate_page<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a MediaPosition>,
        cursor: Option<&'a serde_json::Value>,
    ) -> BoxFuture<'a, StepResult<ValidationPage>> {
        Box::pin(async move {
            let Some(bound) = bound else {
                require_writer()?;
                return Ok(ValidationPage::Finish(Validation::Holds));
            };
            let mut cursor = cursor
                .cloned()
                .map(serde_json::from_value::<Cursor>)
                .transpose()
                .map_err(|_| StepError::blocked("invalid media validation checkpoint"))?
                .unwrap_or(Cursor::Events(None));
            // Bound total work too, not just the portion attributed to any one
            // community. Tiny tenants complete several pages per transaction.
            let mut remaining = i64::from(BATCH_LIMIT.get());
            for _ in 0..VALIDATION_PAGES_PER_SLICE {
                match cursor {
                    Cursor::Events(ref after) => {
                        let keys = next_keys(
                            tx.conn(),
                            Sources::Events,
                            after.as_ref(),
                            bound.events.as_ref(),
                            remaining,
                        )
                        .await?;
                        let Some(first) = keys.first() else {
                            cursor = Cursor::References(None);
                            continue;
                        };
                        let covered = match inspect(tx.conn(), first.0, &keys, Inspect::Validate)
                            .await?
                        {
                            Projection::Missing => {
                                return Ok(ValidationPage::Finish(Validation::Violated(
                                    "live events are missing projected media keys or source bits"
                                        .into(),
                                )))
                            }
                            Projection::Validated(covered) => covered,
                            Projection::Repair { .. } => {
                                return Err(StepError::blocked(
                                    "unexpected media validation result",
                                ))
                            }
                        };
                        cursor = Cursor::Events(Some(last_covered(&keys, covered)?));
                        remaining -= covered as i64;
                    }
                    Cursor::References(ref after) => {
                        let keys = next_keys(
                            tx.conn(),
                            Sources::References,
                            after.as_ref(),
                            bound.references.as_ref(),
                            SWEEP_KEYS.min(remaining),
                        )
                        .await?;
                        let Some(first) = keys.first() else {
                            require_writer()?;
                            return Ok(ValidationPage::Finish(Validation::Holds));
                        };
                        // Ordinary soft deletion intentionally retains tombstone
                        // projections. Only a physically missing parent is an
                        // invariant violation after the historical sweep.
                        if !missing_parents(tx.conn(), first.0, &keys, false)
                            .await?
                            .is_empty()
                        {
                            return Ok(ValidationPage::Finish(Validation::Violated(
                                "media references remain without stored parent events".into(),
                            )));
                        }
                        cursor = Cursor::References(Some(last_covered(&keys, keys.len())?));
                        remaining -= keys.len() as i64;
                    }
                    Cursor::Done => {
                        return Err(StepError::blocked(
                            "invalid finished media validation checkpoint",
                        ))
                    }
                }
                if remaining == 0 {
                    break;
                }
            }
            Ok(ValidationPage::Advance(
                serde_json::to_value(cursor).map_err(|_| {
                    StepError::blocked("could not encode media validation checkpoint")
                })?,
            ))
        })
    }
}

fn progress(bound: &MediaPosition, cursor: Cursor, covered: usize) -> BatchProgress<MediaPosition> {
    BatchProgress {
        last: Some(bound.at(cursor)),
        items: covered as u32,
    }
}

fn last_covered(keys: &[Key], covered: usize) -> StepResult<EventPosition> {
    covered
        .checked_sub(1)
        .and_then(|i| keys.get(i))
        .cloned()
        .map(EventPosition::from_row)
        .ok_or_else(|| StepError::blocked("media backfill page did not advance"))
}

#[derive(Clone, Copy)]
enum Sources {
    Events,
    References,
}

async fn next_keys(
    conn: &mut PgConnection,
    source: Sources,
    after: Option<&EventPosition>,
    through: Option<&EventPosition>,
    limit: i64,
) -> StepResult<Vec<Key>> {
    let Some(through) = through else {
        return Ok(Vec::new());
    };
    if let Some(after) = after {
        let same_tenant = keys_for_community(
            conn,
            source,
            after.community_id,
            Some(after),
            through,
            limit,
        )
        .await?;
        if !same_tenant.is_empty() {
            return Ok(same_tenant);
        }
    }
    let (end_community, end_at, end_id) = through.key()?;
    let query = match source {
        // scope-lint: fleet: find one next tenant in the frozen event range
        Sources::Events => "SELECT community_id FROM events WHERE (community_id,created_at,id)<=($1,$2,$3) AND ($4::uuid IS NULL OR community_id>$4) AND deleted_at IS NULL ORDER BY community_id LIMIT 1",
        // scope-lint: fleet: find one next tenant in the frozen projection range
        Sources::References => "SELECT community_id FROM media_references WHERE (community_id,event_created_at,event_id)<=($1,$2,$3) AND ($4::uuid IS NULL OR community_id>$4) ORDER BY community_id LIMIT 1",
    };
    let community: Option<Uuid> = sqlx::query_scalar(query)
        .persistent(false)
        .bind(end_community)
        .bind(end_at)
        .bind(end_id)
        .bind(after.map(|p| p.community_id))
        .fetch_optional(&mut *conn)
        .await?;
    let Some(community) = community else {
        return Ok(Vec::new());
    };
    let page = keys_for_community(conn, source, community, None, through, limit).await?;
    if page.is_empty() {
        // A selected community disappeared between statements. Do not treat
        // that as exhaustion while later tenants might still contain work.
        return Err(StepError::retryable(
            "media backfill tenant changed during page selection",
        ));
    }
    Ok(page)
}

async fn keys_for_community(
    conn: &mut PgConnection,
    source: Sources,
    community: Uuid,
    after: Option<&EventPosition>,
    through: &EventPosition,
    limit: i64,
) -> StepResult<Vec<Key>> {
    let (end_community, end_at, end_id) = through.key()?;
    let start = after.map(EventPosition::key).transpose()?;
    let query = match source {
        Sources::Events => "SELECT community_id,created_at,id FROM events WHERE community_id=$1
          AND ($2::timestamptz IS NULL OR (created_at,id)>($2,$3)) AND (community_id,created_at,id)<=($4,$5,$6)
          AND deleted_at IS NULL ORDER BY created_at,id LIMIT $7",
        Sources::References => "SELECT DISTINCT community_id,event_created_at,event_id FROM media_references WHERE community_id=$1
          AND ($2::timestamptz IS NULL OR (event_created_at,event_id)>($2,$3)) AND (community_id,event_created_at,event_id)<=($4,$5,$6)
          ORDER BY event_created_at,event_id LIMIT $7",
    };
    Ok(sqlx::query_as(query)
        .persistent(false)
        .bind(community)
        .bind(start.as_ref().map(|k| k.1))
        .bind(start.as_ref().map(|k| k.2.as_slice()))
        .bind(end_community)
        .bind(end_at)
        .bind(end_id)
        .bind(limit)
        .fetch_all(conn)
        .await?)
}

async fn missing_parents(
    conn: &mut PgConnection,
    community: Uuid,
    keys: &[Key],
    live_only: bool,
) -> StepResult<Vec<(DateTime<Utc>, Vec<u8>)>> {
    let (dates, ids): (Vec<_>, Vec<_>) =
        keys.iter().map(|(_, date, id)| (*date, id.clone())).unzip();
    Ok(sqlx::query_as("SELECT k.created_at,k.id FROM UNNEST($2::timestamptz[],$3::bytea[]) AS k(created_at,id)
        WHERE NOT EXISTS (SELECT 1 FROM events e WHERE e.community_id=$1 AND e.created_at=k.created_at
            AND e.id=k.id AND (NOT $4 OR e.deleted_at IS NULL) OFFSET 0)")
        .bind(community).bind(dates).bind(ids).bind(live_only).fetch_all(conn).await?)
}

async fn sweep_nonlive(tx: &mut BackfillTx, community: Uuid, keys: &[Key]) -> StepResult<()> {
    if !tx
        .admit_community(CommunityId::from_uuid(community))
        .await?
    {
        return Ok(());
    }
    let missing = missing_parents(tx.conn(), community, keys, true).await?;
    if missing.is_empty() {
        return Ok(());
    }
    let (dates, ids): (Vec<_>, Vec<_>) = missing.into_iter().unzip();
    // Lock the candidate projection rows first and decide against a fresh
    // snapshot. An exact parent reinsert concurrent with this sweep either
    // already committed (and is preserved) or must wait to upsert its refs.
    sqlx::query(
        "SELECT 1 FROM media_references r
         JOIN UNNEST($2::timestamptz[],$3::bytea[]) AS k(created_at,id)
           ON r.event_created_at=k.created_at AND r.event_id=k.id
         WHERE r.community_id=$1 FOR UPDATE OF r",
    )
    .bind(community)
    .bind(&dates)
    .bind(&ids)
    .execute(tx.conn())
    .await?;
    sqlx::query("DELETE FROM media_references r
         USING UNNEST($2::timestamptz[],$3::bytea[]) AS k(created_at,id)
         WHERE r.community_id=$1 AND r.event_created_at=k.created_at AND r.event_id=k.id
           AND NOT EXISTS (SELECT 1 FROM events e WHERE e.community_id=$1 AND e.created_at=k.created_at AND e.id=k.id AND e.deleted_at IS NULL OFFSET 0)")
        .bind(community).bind(&dates).bind(&ids).execute(tx.conn()).await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Inspect {
    Repair,
    Validate,
}

enum Projection {
    Repair { rows: MediaRows, covered: usize },
    Validated(usize),
    Missing,
}

// scope-lint: manual: each candidate query pins events, communities and any projection rows to $1
macro_rules! candidate_sql {
    ($extra:literal, $locking:literal) => {
        concat!("SELECT k.ord,e.kind,e.tags,e.content ", $extra,
            " FROM UNNEST($2::timestamptz[], $3::bytea[]) WITH ORDINALITY AS k(created_at,id,ord)
             JOIN communities c ON c.id=$1 AND c.deleted_at IS NULL
             CROSS JOIN LATERAL (
                 SELECT source.created_at,source.id,source.kind,
                     CASE WHEN strpos(source.tags::text, '/media/') > 0 THEN source.tags::text END AS tags,
                     CASE WHEN source.kind IN (0,30175) THEN source.content END AS content
                 FROM events source WHERE source.community_id=$1 AND source.created_at=k.created_at AND source.id=k.id
                    AND source.deleted_at IS NULL
                    AND (source.kind IN (0,30175) OR strpos(source.tags::text, '/media/') > 0)
                 OFFSET 0 ", $locking, ") e ORDER BY k.ord")
    };
}

async fn inspect(
    conn: &mut PgConnection,
    community: Uuid,
    keys: &[Key],
    purpose: Inspect,
) -> StepResult<Projection> {
    let (dates, ids): (Vec<_>, Vec<_>) =
        keys.iter().map(|(_, date, id)| (*date, id.clone())).unzip();
    let sql = match purpose {
        // Use the partition key lookup for each selected identity, even when
        // a generic plan does not know how many keys are in the arrays.
        Inspect::Repair => candidate_sql!("", "FOR SHARE OF source"),
        // Read source and actual projection in one statement snapshot. Erasure
        // must not show us pre-delete source with post-delete projection.
        Inspect::Validate => candidate_sql!(", (SELECT jsonb_agg(jsonb_build_array(r.sha256,r.url_base,r.source_mask))
             FROM media_references r WHERE r.community_id=$1 AND r.event_created_at=e.created_at AND r.event_id=e.id) AS existing", ""),
    };
    // scope-lint: manual: candidate_sql binds events, communities and media_references to $1
    let mut stream = sqlx::query(sql)
        .bind(community)
        .bind(&dates)
        .bind(&ids)
        .fetch(conn);
    let mut bytes = 0usize;
    let mut rows = MediaRows::default();
    let mut covered = keys.len();
    while let Some(row) = stream.try_next().await? {
        let ord: i64 = row.try_get("ord")?;
        let index = usize::try_from(ord - 1)
            .map_err(|_| StepError::blocked("invalid media backfill ordinality"))?;
        let Some((_, date, id)) = keys.get(index) else {
            return Err(StepError::blocked("invalid media backfill ordinality"));
        };
        let tags: Option<&str> = row.try_get("tags")?;
        let content: Option<&str> = row.try_get("content")?;
        let size = tags
            .map_or(0, str::len)
            .saturating_add(content.map_or(0, str::len));
        if size > PAYLOAD_BUDGET {
            return Err(StepError::blocked(
                "one event exceeds the media backfill payload budget",
            ));
        }
        if bytes.saturating_add(size) > PAYLOAD_BUDGET {
            covered = index;
            break;
        }
        bytes += size;
        let tags: nostr::Tags = tags
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| StepError::blocked("invalid stored event tags in media backfill"))?
            .unwrap_or_default();
        let kind: i32 = row.try_get("kind")?;
        let kind = u16::try_from(kind)
            .map_err(|_| StepError::blocked("invalid stored event kind in media backfill"))?;
        let entries =
            extract_reference_entries_from_parts(kind, &tags, content.unwrap_or_default());
        match purpose {
            Inspect::Repair => {
                if entries.len() > ENTRY_BUDGET {
                    return Err(StepError::blocked(
                        "one event exceeds the media backfill entry budget",
                    ));
                }
                if rows.hashes.len() + entries.len() > ENTRY_BUDGET {
                    covered = index;
                    break;
                }
                for ((hash, base), mask) in entries {
                    rows.dates.push(*date);
                    rows.ids.push(id.clone());
                    rows.hashes.push(hash);
                    rows.bases.push(base);
                    rows.masks.push(mask);
                }
            }
            Inspect::Validate if !entries.is_empty() => {
                let current: Option<sqlx::types::Json<Vec<(String, String, i16)>>> =
                    row.try_get("existing")?;
                let current: BTreeMap<_, _> = current
                    .into_iter()
                    .flat_map(|r| r.0)
                    .map(|(hash, base, mask)| ((hash, base), mask))
                    .collect();
                if !entries.iter().all(|(key, expected)| {
                    current
                        .get(key)
                        .is_some_and(|mask| mask & expected == *expected)
                }) {
                    return Ok(Projection::Missing);
                }
            }
            Inspect::Validate => {}
        }
    }
    Ok(match purpose {
        Inspect::Repair => Projection::Repair { rows, covered },
        Inspect::Validate => Projection::Validated(covered),
    })
}

#[derive(Default)]
struct MediaRows {
    dates: Vec<DateTime<Utc>>,
    ids: Vec<Vec<u8>>,
    hashes: Vec<String>,
    bases: Vec<String>,
    masks: Vec<i16>,
}
