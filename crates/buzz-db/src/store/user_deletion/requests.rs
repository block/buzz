//! Submit a user request and its discovered inventory in one transaction.
use super::{normalize_user_deletion_pubkey, UserDeletionStore};
use crate::entity_deletion::EntityRequest;
use crate::store::entity_deletion::requests::{
    inventory_digest, validate_operator, REQUEST_COLUMNS,
};
use crate::{DbError, Result};
impl UserDeletionStore {
    /// Save a request or return an identical previous submission.
    ///
    /// A conflicting operator or reason returns an error without changing the
    /// existing request. Concurrent identical submissions converge on one row.
    /// Legacy submitted rows acquire their inventory on matching resubmission.
    /// Hex and npub inputs normalize to the same target; saved inventories are not refreshed.
    pub async fn submit(
        &self,
        target: &str,
        requested_by: &str,
        reason: Option<&str>,
    ) -> Result<EntityRequest> {
        self.submit_for_mode(target, requested_by, reason, false)
            .await
    }

    /// Freeze one inventory per subject and mode. Separate progress prevents a
    /// read-only stage from satisfying a later deletion of the same subject.
    pub async fn submit_for_mode(
        &self,
        subject: &str,
        requested_by: &str,
        reason: Option<&str>,
        read_only: bool,
    ) -> Result<EntityRequest> {
        self.submit_with_account_option(subject, requested_by, reason, read_only, false)
            .await
    }

    /// Include the external account choice in the inventory approved for this request.
    pub async fn submit_with_account_option(
        &self,
        subject: &str,
        requested_by: &str,
        reason: Option<&str>,
        read_only: bool,
        skip_account: bool,
    ) -> Result<EntityRequest> {
        if read_only && skip_account {
            return Err(DbError::DeletionSafety(
                "skip-account requires a deletion request".into(),
            ));
        }
        let subject = normalize_user_deletion_pubkey(subject)?;
        let target = if read_only {
            format!("read-only:{subject}")
        } else {
            subject.clone()
        };
        validate_operator(requested_by)?;
        if reason.is_some_and(|r| r.len() > 4096) {
            return Err(DbError::DeletionSafety("reason exceeds 4096 bytes".into()));
        }
        let mut tx = self.pool.begin().await?;
        let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
            "INSERT INTO entity_deletion_requests (target, requested_by, reason)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(&target)
        .bind(requested_by)
        .bind(reason)
        .fetch_optional(&mut *tx)
        .await?;
        // scope-lint: manual: only entity_deletion_requests, not a tenant table; {} is columns
        let mut request: EntityRequest = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {REQUEST_COLUMNS}
             FROM entity_deletion_requests WHERE entity_type = 'user' AND target = $1
               AND ($2::uuid IS NULL OR id = $2) FOR UPDATE",
        )))
        .bind(&target)
        .bind(inserted)
        .fetch_one(&mut *tx)
        .await?;
        if request.requested_by != requested_by
            || request.reason.as_deref() != reason
            || (request.status != "submitted"
                && super::UserDeletionInventory::read(&request)?.skip_account != skip_account)
        {
            return Err(DbError::DeletionSafety(format!(
                "target already has request {}; inspect it before resubmission",
                request.id
            )));
        }
        if request.status == "submitted" {
            let mut inventory = super::discovery::generate_inventory_on(&mut tx, &subject).await?;
            if skip_account {
                // Older workers must reject an inventory that excludes external account operations.
                inventory["workflow_version"] = 3.into();
                inventory["skip_account"] = true.into();
            }
            let digest = inventory_digest(&inventory)?;
            // scope-lint: manual: updates entity_deletion_requests by id, which is not a tenant table; {} is columns
            request = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "UPDATE entity_deletion_requests
                 SET status = 'inventoried', inventory_manifest = $2, inventory_digest = $3,
                     updated_at = now()
                 WHERE id = $1
                 RETURNING {REQUEST_COLUMNS}",
            )))
            .bind(request.id)
            .bind(inventory)
            .bind(digest)
            .fetch_one(&mut *tx)
            .await?;
            // Validate shape and supported scope before committing either the
            // inventory or request. Unsupported execution fails, never filters.
            super::UserDeletionInventory::read(&request)?;
        }
        tx.commit().await?;
        Ok(request)
    }

    /// Start an independent preview from the original request's frozen inventory.
    pub async fn create_preview(&self, original_id: uuid::Uuid) -> Result<EntityRequest> {
        let id = uuid::Uuid::new_v4();
        // Targets are unique per entity type. Include both request IDs in the
        // preview target so repeated previews retain their own stage history.
        let mut tx = self.pool.begin().await?;
        // scope-lint: manual: only entity_deletion_requests, not a tenant table; {} is columns
        let preview: EntityRequest = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "INSERT INTO entity_deletion_requests
                 (id, target, requested_by, reason, status, inventory_manifest, inventory_digest)
             SELECT $2, 'read-only:' || id::text || '/' || $2::uuid::text || '/' || target,
                    requested_by, reason, 'inventoried', inventory_manifest, inventory_digest
             FROM entity_deletion_requests
             WHERE id = $1 AND entity_type = 'user' AND target NOT LIKE 'read-only:%'
               AND inventory_digest IS NOT NULL
             RETURNING {REQUEST_COLUMNS}"
        )))
        .bind(original_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            DbError::DeletionSafety("preview requires an inventoried original user request".into())
        })?;
        super::UserDeletionInventory::read(&preview)?;
        crate::store::entity_deletion::requests::validated_inventory_digest(&preview)?;
        tx.commit().await?;
        Ok(preview)
    }
}

impl UserDeletionStore {
    /// Validate the user inventory and save approval in the shared approval transaction.
    pub async fn approve(
        &self,
        id: uuid::Uuid,
        approved_by: &str,
        digest: &str,
    ) -> Result<EntityRequest> {
        crate::store::entity_deletion::EntityDeletionStore::new(self.pool.clone())
            .approve_validated(id, approved_by, digest, |request| {
                super::UserDeletionInventory::read(request).map(|_| ())
            })
            .await
    }
}
