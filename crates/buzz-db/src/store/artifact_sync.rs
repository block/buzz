//! Indexed artifact changes. Each page reads current authority on the writer.
use crate::{Db, DbError, Result, Scope};
use buzz_core::{artifact::ArtifactQuery, StoredEvent};
use chrono::{DateTime, Utc};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Row};
use uuid::Uuid;

/// Maximum changes or requested identities in one page.
pub const PAGE_ROWS: usize = 100;

/// A stable position within one timestamp window.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Position {
    /// Database timestamp of the change.
    pub at: DateTime<Utc>,
    /// Change source, which separates equal keys from different tables.
    pub source: i32,
    /// Stable identity within that source.
    pub id: String,
}

/// A changed identity that requires a current, permission-scoped read.
pub struct Candidate {
    /// Position used after this candidate is processed.
    pub position: Position,
    /// Artifact to revalidate, absent for a removed membership.
    pub artifact_id: Option<Uuid>,
    /// Channel that left the reader's scope after a membership or policy change
    /// or deletion.
    pub removed_channel: Option<Uuid>,
}

impl Db {
    /// Choose the incremental artifact scope for this serving handle. Set once
    /// at startup, before sharing the handle with readers or settings writers.
    pub fn with_artifact_ttl_sync(mut self, enabled: bool) -> Self {
        self.artifact_ttl_sync_enabled = enabled;
        self
    }

    /// Whether incremental artifact sync includes auto-archiving channels.
    pub fn artifact_ttl_sync_enabled(&self) -> bool {
        self.artifact_ttl_sync_enabled
    }

    /// Read server time and the community's access-policy stamp.
    ///
    /// This relay's channel writes do not move the stamp; an older relay's
    /// channel access changes do, and a moved stamp resets incremental sync.
    ///
    /// Scope: [`Scope::Home`].
    pub async fn artifact_sync_boundary(
        &self,
        scope: Scope,
    ) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
        let community = scope.home_key()?;
        sqlx::query_as("SELECT clock_timestamp(),artifact_policy_modified_at FROM communities WHERE id=$1 AND deletion_state='active' AND deleted_at IS NULL")
            .bind(community.as_uuid()).fetch_optional(&self.pool).await?
            .ok_or_else(|| DbError::InvalidData("artifact sync community unavailable".into()))
    }

    /// Find at most one page plus one look-ahead row, without a channel roster.
    ///
    /// Scope: any community scope. A query with `h` channels passes
    /// [`Scope::Channels`]; one without passes [`Scope::Community`].
    pub async fn artifact_sync_candidates(
        &self,
        scope: Scope,
        reader: &[u8],
        since: Option<DateTime<Utc>>,
        until: DateTime<Utc>,
        after: Option<&Position>,
        query: &ArtifactQuery,
    ) -> Result<Vec<Candidate>> {
        let community = scope.community_key()?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::query("SET LOCAL statement_timeout='2s'")
            .execute(&mut *tx)
            .await?;
        let types = query
            .tags
            .iter()
            .filter(|(n, _)| n == "type")
            .flat_map(|(_, v)| v.iter().cloned())
            .collect::<Vec<_>>();
        let named = query
            .tags
            .iter()
            .filter(|(n, _)| n == "h")
            .flat_map(|(_, v)| v.iter().filter_map(|id| id.parse::<Uuid>().ok()))
            .collect::<Vec<_>>();
        let rows = sqlx::query(CANDIDATES)
            .bind(community.as_uuid())
            .bind(reader)
            .bind(since)
            .bind(until)
            .bind(after.map(|p| p.at))
            .bind(after.map(|p| p.source))
            .bind(after.map(|p| p.id.as_str()))
            .bind(types)
            .bind(named)
            .bind((PAGE_ROWS + 1) as i64)
            .bind(buzz_core::channel::LEGACY_CHANNEL_TYPES.to_vec())
            .bind(query.tags.iter().any(|(name, _)| name == "h"))
            .bind(self.artifact_ttl_sync_enabled)
            .fetch_all(&mut *tx)
            .await?;
        let candidates = rows
            .into_iter()
            .map(|r| {
                Ok(Candidate {
                    position: Position {
                        at: r.try_get("at")?,
                        source: r.try_get("source")?,
                        id: r.try_get("id")?,
                    },
                    artifact_id: r.try_get("artifact_id")?,
                    removed_channel: r.try_get("removed_channel")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        tx.commit().await?;
        Ok(candidates)
    }

    /// Return current matching events for bounded known identities.
    /// Omitted identities have the same unavailable meaning for every cause.
    ///
    /// Scope: any community scope (lookup by artifact id). A query with `h`
    /// channels passes [`Scope::Channels`]; one without passes
    /// [`Scope::Community`].
    pub async fn artifact_sync_current(
        &self,
        scope: Scope,
        reader: &[u8],
        query: &ArtifactQuery,
        ids: &[Uuid],
    ) -> Result<Vec<StoredEvent>> {
        let community = scope.community_key()?;
        if ids.len() > PAGE_ROWS {
            return Err(DbError::ArtifactSyncLimit);
        }
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL statement_timeout='2s'")
            .execute(&mut *tx)
            .await?;
        // scope-lint: manual: predicates() pushes WHERE e.community_id=$; joins/subqueries match it
        let mut qb = QueryBuilder::new("SELECT e.id,e.pubkey,e.created_at,e.kind,e.tags,e.content,e.sig,e.received_at,e.channel_id FROM events e ");
        super::artifact_query::predicates(&mut qb, community, reader, query);
        qb.push(" AND a.artifact_id=ANY(").push_bind(ids).push(")");
        if !self.artifact_ttl_sync_enabled {
            qb.push(" AND EXISTS (SELECT 1 FROM channels c WHERE c.community_id=e.community_id AND c.id=e.channel_id AND c.ttl_seconds IS NULL)");
        }
        qb.push(" LIMIT ").push_bind(PAGE_ROWS as i64);
        let mut events = Vec::new();
        let mut bytes = 0;
        {
            let mut rows = qb.build().fetch(&mut *tx);
            while let Some(row) = rows.try_next().await? {
                if let Some(event) = crate::event::row_to_stored_event(row)? {
                    bytes += serde_json::to_vec(&event.event)
                        .map_err(|e| DbError::InvalidData(e.to_string()))?
                        .len()
                        + 512;
                    if bytes > 8_388_608 {
                        return Err(DbError::ArtifactSyncLimit);
                    }
                    events.push(event);
                }
            }
        }
        tx.commit().await?;
        Ok(events)
    }
}

// Keep candidate access rules aligned with artifact_query::predicates, which owns
// current-state visibility. This query also reads retained move, membership and
// deleted channel rows, and settings that took away access.
const CANDIDATES: &str = r#"
WITH visible AS NOT MATERIALIZED (
    SELECT c.id,c.deleted_at,c.artifact_access_modified_at FROM channels c
    WHERE c.community_id=$1 AND ($13::boolean OR c.ttl_seconds IS NULL)
      AND (NOT $12::boolean OR c.id=ANY($9))
      AND (c.channel_type::text=ANY($11) OR c.id=ANY($9))
      AND ((c.visibility='open' AND (NOT c.unlisted OR c.id=ANY($9))) OR EXISTS (
        SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id
        AND m.channel_id=c.id AND m.pubkey=$2 AND m.removed_at IS NULL
        AND m.role::text <> 'writer'))
), readable AS NOT MATERIALIZED (
    SELECT id,artifact_access_modified_at FROM visible WHERE deleted_at IS NULL
), changes AS (
    SELECT a.modified_at AS at,1 AS source,a.artifact_id::text AS id,
           a.artifact_id,NULL::uuid AS removed_channel
    FROM artifact_heads a
    WHERE a.community_id=$1 AND a.modified_at >= COALESCE($3::timestamptz,'epoch'::timestamptz)
      AND a.modified_at <= $4 AND a.channel_id IN (SELECT id FROM readable)
      AND ($3::timestamptz IS NOT NULL OR NOT a.deleted)
      AND (cardinality($8::text[])=0 OR a.artifact_type=ANY($8))
    UNION ALL
    SELECT m.sync_modified_at,0,m.channel_id::text,NULL::uuid,m.channel_id
    FROM channel_members m WHERE m.community_id=$1 AND m.pubkey=$2
      AND $3::timestamptz IS NOT NULL AND m.sync_modified_at >= $3
      AND m.sync_modified_at <= $4
      AND (m.removed_at IS NOT NULL OR m.role::text = 'writer')
      AND (NOT $12::boolean OR m.channel_id=ANY($9))
      AND NOT EXISTS (SELECT 1 FROM readable r WHERE r.id=m.channel_id)
    UNION ALL
    SELECT m.sync_modified_at,2,a.artifact_id::text,a.artifact_id,NULL::uuid
    FROM channel_members m JOIN artifact_heads a
      ON a.community_id=m.community_id AND a.channel_id=m.channel_id
    WHERE m.community_id=$1 AND m.pubkey=$2 AND m.removed_at IS NULL
      AND m.role::text <> 'writer'
      AND $3::timestamptz IS NOT NULL AND m.sync_modified_at >= $3
      AND m.sync_modified_at <= $4 AND a.channel_id IN (SELECT id FROM readable)
      AND (cardinality($8::text[])=0 OR a.artifact_type=ANY($8))
    UNION ALL
    SELECT DISTINCT r.modified_at,3,r.artifact_id::text,r.artifact_id,NULL::uuid
    FROM artifact_revisions r WHERE r.community_id=$1
      AND r.source_channel_id IS NOT NULL AND r.source_channel_id IN (SELECT id FROM readable)
      AND $3::timestamptz IS NOT NULL AND r.modified_at >= $3 AND r.modified_at <= $4
    UNION ALL
    -- A deleted channel keeps its last settings and roster, so they show who
    -- could read it.
    SELECT v.deleted_at,4,v.id::text,NULL::uuid,v.id FROM visible v
    WHERE $3::timestamptz IS NOT NULL AND v.deleted_at >= $3 AND v.deleted_at <= $4
    UNION ALL
    SELECT r.artifact_access_modified_at,5,a.artifact_id::text,a.artifact_id,NULL::uuid
    FROM readable r JOIN artifact_heads a ON a.community_id=$1 AND a.channel_id=r.id
    WHERE $3::timestamptz IS NOT NULL AND r.artifact_access_modified_at >= $3
      AND r.artifact_access_modified_at <= $4
      AND (cardinality($8::text[])=0 OR a.artifact_type=ANY($8))
    UNION ALL
    -- A loss proves prior access only for its own audience. Read the latest
    -- loss in this window that applies to this query and this reader.
    SELECT loss.at,6,c.id::text,NULL::uuid,c.id
    FROM channels c
    CROSS JOIN LATERAL (
        SELECT max(at) AS at FROM (VALUES
            (c.artifact_listed_access_lost_at),
            (CASE WHEN c.id=ANY($9) THEN c.artifact_open_access_lost_at END),
            (CASE WHEN NOT $13::boolean AND EXISTS (
                SELECT 1 FROM channel_members m WHERE m.community_id=c.community_id
                AND m.channel_id=c.id AND m.pubkey=$2 AND m.removed_at IS NULL
                AND m.role::text <> 'writer' AND m.joined_at <= c.artifact_member_access_lost_at
            ) THEN c.artifact_member_access_lost_at END)
        ) AS audience(at) WHERE at BETWEEN $3 AND $4
    ) loss
    WHERE c.community_id=$1 AND $3::timestamptz IS NOT NULL
      AND GREATEST(c.artifact_listed_access_lost_at,c.artifact_open_access_lost_at,
                   c.artifact_member_access_lost_at) >= $3
      AND (NOT $12::boolean OR c.id=ANY($9))
      AND (c.channel_type::text=ANY($11) OR c.id=ANY($9))
      -- A drained mode cutover resets progress and supersedes losses stamped
      -- under the previous scope. Do not replay those through the overlap.
      AND loss.at >= (SELECT artifact_policy_modified_at FROM communities WHERE id=$1)
      -- If these settings still allowed the reader when the channel was
      -- deleted, the deletion branch owns its removal.
      AND NOT EXISTS (SELECT 1 FROM visible v WHERE v.id=c.id)
)
SELECT * FROM changes WHERE $5::timestamptz IS NULL OR (at,source,id)>($5,$6,$7)
ORDER BY at,source,id LIMIT $10
"#;
