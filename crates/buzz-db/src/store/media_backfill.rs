//! Operator progress and uploader attribution for the S3 upload-record import.
use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
use std::collections::BTreeSet;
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
    /// Committed S3 key marker.
    pub key_marker: Option<String>,
    /// Committed S3 version marker.
    pub version_marker: Option<String>,
    /// Successfully committed pages.
    pub batches: i64,
    /// Listed entries covered by committed community groups.
    pub examined: i64,
    /// Previously absent associations inserted.
    pub inserted: i64,
    /// True after committing the final page.
    pub completed: bool,
    /// Last unsuccessful operation, cleared on successful retry.
    pub last_error: Option<String>,
}

/// One validated historical upload, scoped by its batch's community.
pub struct Claim {
    /// Authenticated uploader from the upload record.
    pub uploader: nostr::PublicKey,
    /// Validated content hash.
    pub sha256: String,
    /// Canonical file extension from the upload pipeline.
    pub ext: String,
}

/// Inputs committed with one community group in an S3 page.
pub struct Batch<'a> {
    /// Request at the beginning of this group.
    pub request: &'a Request,
    /// Community common to this group, absent for an empty page.
    pub community: Option<Uuid>,
    /// Validated records through the request cutoff.
    pub claims: &'a [Claim],
    /// Number of listed entries, including skipped delete markers.
    pub examined: i64,
    /// This group finishes the listing page.
    pub page_end: bool,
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
    ) -> Result<Uuid> {
        scope.fleet_key()?;
        Ok(sqlx::query_scalar(
            "INSERT INTO media_backfill_requests (source, last_days) VALUES ($1, $2) RETURNING id",
        )
        .bind(source)
        .bind(last_days)
        .fetch_one(&self.pool)
        .await?)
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

    /// Commit historical claims and the next cursor atomically, including on a retry.
    pub async fn commit_media_backfill(&self, scope: Scope, batch: Batch<'_>) -> Result<Request> {
        scope.fleet_key()?;
        if batch.claims.is_empty() {
            let mut tx = self.pool.begin().await?;
            let progress = advance(&mut tx, &batch, 0).await?;
            tx.commit().await?;
            return Ok(progress);
        }
        let community = batch
            .community
            .ok_or_else(|| DbError::InvalidData("upload page has no community".into()))?;
        let tenant = CommunityId::from_uuid(community);
        let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id=$1")
            .bind(community)
            .fetch_one(&self.pool)
            .await?;
        // The lookup recognizes both URL schemes and root-relative media URLs.
        let base = format!("https://{host}/media");
        let mut checked = BTreeSet::new();
        let mut published = BTreeSet::new();
        for claim in batch.claims {
            if checked.insert((&claim.sha256, &claim.ext)) {
                // A reference counts even in a channel this uploader cannot read.
                let access = self
                    .media_access(
                        Scope::Community(tenant),
                        &claim.sha256,
                        &claim.ext,
                        &base,
                        claim.uploader.as_bytes(),
                        false,
                        |_, _| false,
                    )
                    .await?;
                if matches!(
                    access,
                    crate::media::MediaAccess::Allowed | crate::media::MediaAccess::Restricted
                ) {
                    published.insert(claim.sha256.as_str());
                }
            }
        }
        let mut tx = begin_community_write_transaction(
            &self.pool,
            CommunityId::from_uuid(community),
            WriterOperation::Maintenance,
        )
        .await?;
        let actors: Vec<_> = batch
            .claims
            .iter()
            .map(|c| c.uploader.to_bytes().to_vec())
            .collect();
        let hashes: Vec<_> = batch.claims.iter().map(|c| c.sha256.as_str()).collect();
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
        if !published.is_empty() {
            // An earlier upload may already have created its uploader row.
            sqlx::query(
                "INSERT INTO media_publications (community_id, sha256)
                 SELECT $1, hash FROM unnest($2::text[]) AS p(hash)
                 WHERE EXISTS (SELECT 1 FROM media_uploaders u WHERE u.community_id=$1 AND u.sha256=p.hash)
                 ON CONFLICT DO NOTHING",
            )
            .bind(community)
            .bind(published.into_iter().collect::<Vec<_>>())
            .execute(tx.conn())
            .await?;
        }
        let progress = advance(tx.conn(), &batch, inserted as i64).await?;
        tx.commit().await?;
        Ok(progress)
    }
}

async fn advance(conn: &mut PgConnection, batch: &Batch<'_>, inserted: i64) -> Result<Request> {
    let (key, version) = batch.next.unzip();
    sqlx::query_as(
        "UPDATE media_backfill_requests
         SET key_marker=$3, version_marker=$4, batches=batches+$8, examined=examined+$5,
             inserted=inserted+$6, completed=$7, last_error=NULL
         WHERE id=$1 AND examined=$2 AND NOT completed RETURNING *",
    )
    .bind(batch.request.id)
    .bind(batch.request.examined)
    .bind(key)
    .bind(version.flatten())
    .bind(batch.examined)
    .bind(inserted)
    .bind(batch.next.is_none())
    .bind(i64::from(batch.page_end))
    .fetch_optional(conn)
    .await?
    .ok_or_else(|| {
        DbError::InvalidData("media backfill position changed; resume the request".into())
    })
}
