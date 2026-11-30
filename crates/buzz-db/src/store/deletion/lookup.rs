//! Community-ID lookup for parent deletion workflows.

use super::*;

impl DeletionStore {
    /// Read lifecycle from the community itself, including tombstones.
    pub async fn community_state(&self, community: CommunityId) -> Result<String> {
        sqlx::query_scalar("SELECT deletion_state FROM communities WHERE id=$1")
            .bind(community.as_uuid())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| {
                DbError::DeletionSafety(format!("missing approved community {community}"))
            })
    }

    /// Check current ownership before directing an operator to an existing active child.
    pub async fn check_user_deletion_owner(
        &self,
        community: CommunityId,
        target: &str,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        crate::user_deletion::check_community_ownership(
            &mut tx,
            target,
            *community.as_uuid(),
            true,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn check_user_child_before_quiescing(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        token: &LeaseToken,
    ) -> Result<()> {
        // A schema predating user-child provenance can only contain ordinary community requests.
        let expanded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='community_deletion_requests'::regclass
             AND attname='user_deletion_target' AND NOT attisdropped)",
        ).fetch_one(&mut **tx).await?;
        if expanded {
            let target: Option<String> = sqlx::query_scalar(
                "SELECT user_deletion_target FROM community_deletion_requests WHERE id=$1",
            )
            .bind(token.request_id)
            .fetch_one(&mut **tx)
            .await?;
            if let Some(target) = target {
                crate::user_deletion::check_community_ownership(
                    tx,
                    &target,
                    *token.community_id.as_uuid(),
                    true,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Find the current request, including terminal requests. If only aborted
    /// requests exist, return the latest one; callers must not silently recreate it.
    pub async fn find_for_community(
        &self,
        community: CommunityId,
    ) -> Result<Option<DeletionRequest>> {
        let row = sqlx::query(
            "SELECT * FROM community_deletion_requests WHERE community_id = $1
             ORDER BY (stage = 'aborted'), created_at DESC, id DESC LIMIT 1",
        )
        .bind(community.as_uuid())
        .fetch_optional(&self.pool)
        .await?;
        row.map(row_to_request).transpose()
    }
}
