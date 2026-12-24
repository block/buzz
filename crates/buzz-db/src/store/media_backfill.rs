//! Operator progress and uploader attribution for the S3 upload-record import.
use buzz_core::CommunityId;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    begin_community_write_transaction, observability::WriterOperation, Db, DbError, Result, Scope,
};

/// A request's last committed position.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Request {
    /// Operator-visible request ID.
    pub id: Uuid,
    /// Fingerprint of the configured endpoint and bucket.
    pub source: String,
    /// Exclusive upper bound, at upload timestamps’ one-second resolution.
    pub cutoff: DateTime<Utc>,
    /// Number of 24-hour periods preceding the cutoff, or all retained history when absent.
    pub last_days: Option<i32>,
    /// First UTC date to include, when explicitly selected.
    pub st_date: Option<NaiveDate>,
    /// Last UTC date to include, capped by the submission cutoff.
    pub end_date: Option<NaiveDate>,
    /// Committed S3 key marker.
    pub key_marker: Option<String>,
    /// Committed S3 version marker.
    pub version_marker: Option<String>,
    /// Actual last listed key, independent of the opaque storage continuation.
    pub last_object_key: Option<String>,
    /// Successfully committed pages.
    pub batches: i64,
    /// Listed entries covered by committed community groups.
    pub examined: i64,
    /// Previously absent associations inserted.
    pub inserted: i64,
    /// Receipt failures written to the operator report before advancing.
    pub skipped_failed_receipts: i64,
    /// Entries skipped because their keys do not identify upload receipts.
    pub skipped_unknown_keys: i64,
    /// Entries skipped when a community group could not be imported because writes were closed.
    pub skipped_community_entries: i64,
    /// Most recent community skipped because writes were closed.
    pub last_skipped_community: Option<Uuid>,
    /// Sampled page continuation for bounded-memory cycle detection across resumes.
    #[serde(skip_serializing)]
    pub cursor_anchor: Option<Vec<String>>,
    /// True after committing the final page.
    pub completed: bool,
    /// Last unsuccessful operation, cleared on successful retry.
    pub last_error: Option<String>,
}

impl Request {
    /// Whether the receipt's whole-second timestamp falls within the saved window.
    pub fn includes_upload(&self, timestamp: i64) -> bool {
        let midnight = |date: NaiveDate| date.and_time(NaiveTime::MIN).and_utc().timestamp();
        let cutoff = self.cutoff.timestamp();
        let start = self
            .st_date
            .map(midnight)
            .or_else(|| self.last_days.map(|days| cutoff - i64::from(days) * 86_400));
        let end = self
            .end_date
            .map_or(cutoff, |day| cutoff.min(midnight(day) + 86_400));
        start.is_none_or(|start| timestamp >= start) && timestamp < end
    }
}

/// One validated historical upload, scoped by its batch's community.
pub struct Claim {
    /// Authenticated uploader from the upload record.
    pub uploader: nostr::PublicKey,
    /// Validated content hash.
    pub sha256: String,
}

/// Inputs committed with one community group in an S3 page.
pub struct CommunityGroup<'a> {
    /// Request at the beginning of this group.
    pub request: &'a Request,
    /// Community common to this group, absent for an empty page.
    pub community: Option<Uuid>,
    /// Number of listed entries, including skipped delete markers.
    pub examined: i64,
    /// Entries whose keys do not have the upload-receipt shape.
    pub unknown_keys: i64,
    /// Individual receipt failures already synced to the report.
    pub failed_receipts: i64,
    /// This group finishes the listing page.
    pub page_end: bool,
    /// Last object key examined in this group, absent for an empty page.
    pub last_object_key: Option<&'a str>,
    /// Both S3 markers for a truncated page, absent at the end.
    pub next: Option<(&'a str, Option<&'a str>)>,
}

impl Db {
    /// Register an operator-initiated fleet import.
    pub async fn submit_media_backfill(
        &self,
        scope: Scope,
        source: &str,
        last_days: Option<i32>,
        st_date: Option<NaiveDate>,
        end_date: Option<NaiveDate>,
    ) -> Result<Uuid> {
        scope.fleet_key()?;
        if matches!((st_date, end_date), (Some(start), Some(end)) if start > end) {
            return Err(DbError::InvalidData(
                "st_date must be on or before end_date".into(),
            ));
        }
        let id = buzz_core::new_row_id();
        sqlx::query(
            "INSERT INTO media_backfill_requests (id, source, last_days, st_date, end_date) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(id)
        .bind(source)
        .bind(last_days)
        .bind(st_date)
        .bind(end_date)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Read progress from the writer, including the last committed community group.
    pub async fn media_backfill_request(&self, scope: Scope, id: Uuid) -> Result<Request> {
        scope.fleet_key()?;
        Ok(
            sqlx::query_as("SELECT * FROM media_backfill_requests WHERE id = $1")
                .bind(id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Retain the failing operation only if this generation is still current.
    pub async fn fail_media_backfill(
        &self,
        scope: Scope,
        id: Uuid,
        examined: i64,
        message: &str,
    ) -> Result<()> {
        scope.fleet_key()?;
        sqlx::query("UPDATE media_backfill_requests SET last_error=left($3, 2048) WHERE id=$1 AND examined=$2 AND NOT completed")
            .bind(id).bind(examined).bind(message).execute(&self.pool).await?;
        Ok(())
    }

    /// After a failed group, checkpoint a lifecycle skip under the community
    /// deletion lock. A storage or database error for an active community retries.
    pub async fn skip_unwritable_media_backfill_group(
        &self,
        scope: Scope,
        group: &CommunityGroup<'_>,
        community: Uuid,
    ) -> Result<Option<Request>> {
        scope.fleet_key()?;
        let mut tx = self.pool.begin().await?;
        crate::deletion::lock_community_deletion_shared(&mut tx, CommunityId::from_uuid(community))
            .await?;
        let writable: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM communities WHERE id=$1 AND deleted_at IS NULL AND deletion_state = 'active')",
        )
        .bind(community)
        .fetch_one(&mut *tx)
        .await?;
        if writable {
            return Ok(None);
        }
        let progress = advance(&mut tx, group, 0, Some(community)).await?;
        tx.commit().await?;
        Ok(Some(progress))
    }

    /// Commit historical claims and the next cursor atomically, including on a retry.
    pub async fn commit_media_backfill(
        &self,
        scope: Scope,
        group: &CommunityGroup<'_>,
        claims: &[Claim],
    ) -> Result<Request> {
        scope.fleet_key()?;
        if claims.is_empty() {
            let mut tx = self.pool.begin().await?;
            let progress = advance(&mut tx, group, 0, None).await?;
            tx.commit().await?;
            return Ok(progress);
        }
        let community = group
            .community
            .ok_or_else(|| DbError::InvalidData("upload page has no community".into()))?;
        let mut tx = begin_community_write_transaction(
            &self.pool,
            CommunityId::from_uuid(community),
            WriterOperation::Maintenance,
        )
        .await?;
        let actors: Vec<_> = claims
            .iter()
            .map(|c| c.uploader.to_bytes().to_vec())
            .collect();
        let hashes: Vec<_> = claims.iter().map(|c| c.sha256.as_str()).collect();
        // Serialize the short import transaction with deletion intake. A deletion
        // submitted afterward discovers the committed claims. A destructive
        // request already under way owns cleanup for its human and scoped agents.
        // scope-lint: manual: the lock covers operator-global deletion requests.
        sqlx::query("LOCK TABLE entity_deletion_requests IN SHARE MODE")
            .execute(tx.conn())
            .await?;
        let inserted = sqlx::query(
            "INSERT INTO media_uploaders (community_id, pubkey, sha256)
             SELECT $1, a.actor, a.hash FROM unnest($2::bytea[], $3::text[]) AS a(actor,hash)
             WHERE NOT EXISTS (SELECT 1 FROM user_deletion_fences f WHERE f.pubkey=encode(a.actor,'hex')
                               AND (f.scope_community_id IS NULL OR f.scope_community_id=$1))
             AND NOT EXISTS (SELECT 1 FROM entity_deletion_requests r WHERE r.entity_type='user'
                 AND r.status IN ('running','retry_wait','completed') AND
                 (r.target=encode(a.actor,'hex') OR r.target=(SELECT encode(u.agent_owner_pubkey,'hex')
                  FROM users u WHERE u.community_id=$1 AND u.pubkey=a.actor)))
             AND NOT EXISTS (SELECT 1 FROM entity_deletion_stage_history s
                 WHERE s.target_community_id=$1 AND s.stage='purge_profile'
                   AND s.metadata_json->'result'->>'record'='delete_complete'
                   AND (s.metadata_json->'result'->'target_pubkeys') ? encode(a.actor,'hex'))
             ON CONFLICT DO NOTHING"
        ).bind(community).bind(actors).bind(hashes).execute(tx.conn()).await?.rows_affected();
        let progress = advance(tx.conn(), group, inserted as i64, None).await?;
        tx.commit().await?;
        Ok(progress)
    }
}

async fn advance(
    conn: &mut PgConnection,
    group: &CommunityGroup<'_>,
    inserted: i64,
    skipped_community: Option<Uuid>,
) -> Result<Request> {
    let (key, version) = group.next.unzip();
    // Remember the continuation at completed page counts 1, 2, 4, ... .
    // An opaque-marker loop eventually returns to an anchor within its cycle.
    let anchor = group
        .next
        .filter(|_| group.page_end && ((group.request.batches + 1) as u64).is_power_of_two())
        .map(|(key, version)| vec![key, version.unwrap_or_default()]);
    sqlx::query_as(
        "UPDATE media_backfill_requests
         SET key_marker=$3, version_marker=$4, last_object_key=$13, batches=batches+$8, examined=examined+$5,
             inserted=inserted+$6, completed=$7, last_error=NULL,
             skipped_unknown_keys=skipped_unknown_keys+$9,
             skipped_failed_receipts=skipped_failed_receipts+$12,
             skipped_community_entries=skipped_community_entries+CASE WHEN $10::uuid IS NULL THEN 0 ELSE $5-$9-$12 END,
             last_skipped_community=COALESCE($10,last_skipped_community),
             cursor_anchor=COALESCE($11,cursor_anchor)
         WHERE id=$1 AND examined=$2 AND NOT completed RETURNING *",
    )
    .bind(group.request.id)
    .bind(group.request.examined)
    .bind(key)
    .bind(version.flatten())
    .bind(group.examined)
    .bind(inserted)
    .bind(group.next.is_none())
    .bind(i64::from(group.page_end))
    .bind(group.unknown_keys)
    .bind(skipped_community)
    .bind(anchor)
    .bind(group.failed_receipts)
    .bind(group.last_object_key)
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| {
        DbError::InvalidData("media backfill position changed; resume the request".into())
    })
}
