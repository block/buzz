//! Attributed upload leases and a bounded, primary-database drain observation.

use super::{CommunityId, DbError, DeletionStore, Duration, Result, ServingWriteLease};
use uuid::Uuid;

/// Current media upload tickets in one community.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct MediaUploadActivity {
    /// Community where these uploads were admitted.
    pub community_id: Uuid,
    /// Attributed uploads whose heartbeat is still current.
    pub active: i64,
    /// Legacy uploads without an authoritative signer; cannot exclude this user.
    pub unattributed: i64,
}

impl DeletionStore {
    /// Register a verified media signer on the serving lease.
    pub async fn acquire_media_upload_lease(
        &self,
        community: CommunityId,
        actor: &[u8],
        executor: &str,
        duration: Duration,
    ) -> Result<ServingWriteLease> {
        nostr::PublicKey::from_slice(actor)
            .map_err(|_| DbError::InvalidData("invalid upload signer".into()))?;
        self.acquire_attributed_serving_write_lease(
            community,
            "media_upload",
            executor,
            duration,
            Some(actor),
        )
        .await
    }

    /// Observe uploads once, without waiting for any upload to finish.
    ///
    /// This does not block future admission. The caller must first establish
    /// that every serving replica rejects new uploads for this user and its
    /// agents, and that all replicas implement attributed lease tracking.
    /// Match direct agent ownership in the ticket's community at observation time,
    /// as media cleanup does when it selects files.
    pub async fn user_media_upload_activity(
        &self,
        pubkey: &str,
    ) -> Result<(Vec<MediaUploadActivity>, bool)> {
        let pubkey = crate::user_deletion::normalize_user_deletion_pubkey(pubkey)?;
        let actor = hex::decode(pubkey).map_err(|e| DbError::InvalidData(e.to_string()))?;
        self.bounded_serving_lease_sql(super::SERVING_WRITE_LEASE_SQL_TIMEOUT, async |conn| {
            let mut tx = super::serving_lease_transaction(conn).await?;
            let standby: bool = sqlx::query_scalar("SELECT pg_is_in_recovery()")
                .fetch_one(&mut *tx)
                .await?;
            if standby {
                return Err(DbError::DeletionSafety(
                    "media drain requires the primary database".into(),
                ));
            }
            // scope-lint: fleet: user deletion reads one user's upload leases in every community; users match each lease by community_id
            let mut rows = sqlx::query_as::<_, MediaUploadActivity>(
                "SELECT l.community_id,
                    count(*) FILTER (WHERE l.actor_pubkey IS NOT NULL) AS active,
                    count(*) FILTER (WHERE l.actor_pubkey IS NULL) AS unattributed
                 FROM community_serving_write_leases l
                 WHERE l.operation = 'media_upload' AND l.lease_until >= now() AND (
                    l.actor_pubkey IS NULL OR l.actor_pubkey = $1 OR
                    EXISTS (SELECT 1 FROM users u WHERE u.community_id = l.community_id
                        AND u.pubkey = l.actor_pubkey AND u.agent_owner_pubkey = $1))
                 GROUP BY l.community_id ORDER BY l.community_id LIMIT 1001",
            )
            .bind(actor)
            .fetch_all(&mut *tx)
            .await?;
            let truncated = rows.len() > 1000;
            rows.truncate(1000);
            tx.commit().await?;
            Ok((rows, truncated))
        })
        .await
    }
}
