//! Read-only queries against an operator-provided upload index. The connection
//! belongs to the index database, which can be separate from the relay.
use super::{media::validate_hash, UserDeletionTargets};
use crate::{Db, DbError, Result, Scope};

impl Db {
    /// Page through this bucket's indexed uploads for the human and scoped agents.
    pub async fn user_media_scan_candidates(
        &self,
        scope: Scope,
        bucket: &str,
        targets: &UserDeletionTargets,
        after: &str,
        limit: u16,
    ) -> Result<Vec<String>> {
        scope.fleet_key()?;
        if !(1..=500).contains(&limit) {
            return Err(DbError::InvalidData("invalid scan page size".into()));
        }
        if !after.is_empty() {
            validate_hash(after)?;
        }
        let (communities, agents) = scan_agents(targets);
        let hashes: Vec<String> = sqlx::query_scalar(
            r#"SELECT DISTINCT content_hash COLLATE "C" AS hash FROM public.scans
               WHERE bucket = $1 AND uploader_id = ANY($2::text[])
                 AND (uploader_id = $3 OR (community_id, uploader_id) IN
                      (SELECT * FROM unnest($4::text[], $5::text[])))
                 AND content_hash COLLATE "C" > $6
               ORDER BY hash LIMIT $7"#,
        )
        .bind(bucket)
        .bind(targets.pubkeys())
        .bind(&targets.human)
        .bind(communities)
        .bind(agents)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        for hash in &hashes {
            validate_hash(hash)?;
        }
        Ok(hashes)
    }

    /// Preserve candidates with an outside or unattributed claim on this index.
    pub async fn user_media_scan_shared(
        &self,
        scope: Scope,
        bucket: &str,
        targets: &UserDeletionTargets,
        hashes: &[String],
    ) -> Result<Vec<String>> {
        scope.fleet_key()?;
        if hashes.len() > 500 {
            return Err(DbError::InvalidData("invalid scan sharing batch".into()));
        }
        let (communities, agents) = scan_agents(targets);
        Ok(sqlx::query_scalar(
            "SELECT DISTINCT content_hash FROM public.scans
             WHERE bucket = $1 AND content_hash = ANY($2::text[])
               AND (uploader_id = $3 OR (community_id, uploader_id) IN
                    (SELECT * FROM unnest($4::text[], $5::text[]))) IS NOT TRUE",
        )
        .bind(bucket)
        .bind(hashes)
        .bind(&targets.human)
        .bind(communities)
        .bind(agents)
        .fetch_all(&self.pool)
        .await?)
    }
}

fn scan_agents(targets: &UserDeletionTargets) -> (Vec<String>, Vec<&str>) {
    targets
        .agents
        .iter()
        .map(|(community, key)| (community.to_string(), key.as_str()))
        .unzip()
}
