//! Community lifecycle and host-map persistence.

use crate::Scope;
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;

use crate::{relay_members, Db, DbError, ReadAt, Result};

// Admission and policy must select the same serving row. A deletion request
// alone does not stop serving; begin_quiescing changes deletion_state.
pub(super) const SERVING_HOST_QUERY: &str = "SELECT id, host, requires_nip_fi, policy_generation,
    require_relay_membership
    FROM communities WHERE lower(host) = lower($1)
    AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active'";

/// A community's NIP-11 decoration, read together so discovery takes one
/// checkout.
#[derive(Debug, Clone, Default)]
pub struct CommunityMetadata {
    /// The workspace icon, if set.
    pub icon: Option<String>,
    /// Who may create shared channels.
    pub channel_creation: buzz_core::community::ChannelCreationPolicy,
}

/// Community host-map row returned by [`Db::lookup_community_by_host`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Normalized host that maps to this community.
    pub host: String,
}

/// Community row returned by idempotent community ensure/create operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredCommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Normalized host that maps to this community.
    pub host: String,
    /// True only when this call inserted the `communities` row.
    pub created: bool,
}

/// Community row returned by an atomic create-with-owner operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedCommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Normalized host stored for the community.
    pub host: String,
    /// Whether this transaction inserted the community.
    pub created: bool,
    /// Stored policy read from the inserted or existing row.
    pub requires_nip_fi: bool,
    /// Stored members-only admission from the inserted or existing row.
    pub require_relay_membership: bool,
}

/// Result of atomically creating a community with its initial owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateCommunityWithOwnerResult {
    /// The community was created, or an identical retried create found it.
    Created(CreatedCommunityRecord),
    /// The host already belongs to another owner.
    HostExists,
    /// The intended owner has reached the active or lifetime community limit.
    LimitReached,
}

/// Community row returned by operator-plane ownership reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedCommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Normalized host that maps to this community.
    pub host: String,
    /// When the community row was created.
    pub created_at: DateTime<Utc>,
    /// When the community was archived; absent while active.
    pub archived_at: Option<DateTime<Utc>>,
}

/// Owner-list rows plus the authoritative quota projection from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedCommunitiesPage {
    /// Visible live owner memberships, excluding communities already under deletion.
    pub communities: Vec<OwnedCommunityRecord>,
    /// De-duplicated live memberships and incomplete owner deletion reservations.
    pub quota_used: i64,
    /// Configured active limit only; the lifetime cap is reflected in `can_create`.
    pub quota_limit: i64,
    /// Whether the snapshot leaves room under both the active and lifetime caps.
    pub can_create: bool,
}

/// Community row returned by an owner-authorized archive operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedCommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Reserved canonical host.
    pub host: String,
    /// Durable first-archive timestamp.
    pub archived_at: DateTime<Utc>,
}

/// Community row returned by an owner-authorized unarchive operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnarchivedCommunityRecord {
    /// Stable server-resolved community id.
    pub id: CommunityId,
    /// Reserved canonical host restored to active admission.
    pub host: String,
}

/// Result of an owner-authorized unarchive attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnarchiveCommunityResult {
    /// The community is active, with archive state cleared idempotently.
    Unarchived(UnarchivedCommunityRecord),
    /// Durable deletion intent exists and wins over restoration.
    DeletionPending,
    /// The host is absent, unavailable, or not owned by the asserted pubkey.
    NotFound,
}

/// The advisory lock key that orders kind:9037 policy changes against the
/// channel writes deciding under the policy.
pub(crate) fn channel_creation_lock_key(community: CommunityId) -> String {
    format!("channel_creation:{}", community.as_uuid())
}

impl Db {
    /// Returns the community mapped to a normalized request host, if one exists.
    ///
    /// The caller owns host normalization and turns `None` into the fail-closed
    /// request/connection error. buzz-db only reads the durable host map.
    ///
    /// Scope: [`Scope::Fleet`].
    pub async fn lookup_community_by_host(
        &self,
        scope: Scope,
        normalized_host: &str,
    ) -> Result<Option<CommunityRecord>> {
        scope.fleet_key()?;
        Ok(self
            .lookup_community_by_host_read_at(Scope::Fleet, normalized_host)
            .await?
            .value)
    }

    /// [`Self::lookup_community_by_host`], with when its connection was
    /// checked out, for caches that bound staleness from the read.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "lookup_community_by_host", system = "postgresql")]
    pub async fn lookup_community_by_host_read_at(
        &self,
        scope: Scope,
        normalized_host: &str,
    ) -> Result<ReadAt<Option<CommunityRecord>>> {
        scope.fleet_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::TenantResolution,
        )
        .await?;
        let read_at = std::time::Instant::now();
        let row = sqlx::query(SERVING_HOST_QUERY)
            .bind(normalized_host)
            .fetch_optional(&mut *connection)
            .await?;

        let value = row
            .map(|row| {
                let id: Uuid = row.try_get("id")?;
                let host: String = row.try_get("host")?;

                Ok::<_, DbError>(CommunityRecord {
                    id: CommunityId::from_uuid(id),
                    host,
                })
            })
            .transpose()?;
        Ok(ReadAt { value, read_at })
    }

    /// Returns whether a community id still exists in the active lifecycle state.
    ///
    /// Scope: [`Scope::Home`].
    pub async fn is_community_active(&self, scope: Scope) -> Result<bool> {
        let community_id = scope.home_key()?;
        Ok(self
            .is_community_active_read_at(Scope::Home(community_id))
            .await?
            .value)
    }

    /// [`Self::is_community_active`], with when its connection was checked
    /// out, for caches that bound staleness from the read.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "is_community_active", system = "postgresql")]
    pub async fn is_community_active_read_at(&self, scope: Scope) -> Result<ReadAt<bool>> {
        let community_id = scope.home_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let read_at = std::time::Instant::now();
        let value = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM communities WHERE id = $1 AND archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active')",
        )
        .bind(community_id.as_uuid())
        .fetch_one(&mut *connection)
        .await?;
        Ok(ReadAt { value, read_at })
    }

    /// Runs `apply` while holding the community row lock only when the exact
    /// archive transition is still current.
    ///
    /// Serializing the synchronous action with unarchive prevents the final
    /// lifecycle order from becoming "restored, then disconnected". The exact
    /// timestamp also rejects delayed commands from an earlier archive cycle.
    ///
    /// `FOR NO KEY UPDATE` conflicts with unarchive's `FOR UPDATE` and its
    /// `archived_at` update, but not with the `FOR KEY SHARE` locks that child
    /// inserts referencing `communities(id)` take, so the fence never waits
    /// on ordinary community writes.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "with_community_archive_fence", system = "postgresql")]
    pub async fn with_community_archive_fence<T>(
        &self,
        scope: Scope,
        archived_at: DateTime<Utc>,
        apply: impl FnOnce() -> T,
    ) -> Result<Option<T>> {
        let community_id = scope.home_key()?;
        let (mut tx, transaction_timer) = crate::observability::begin_transaction(
            &self.pool,
            crate::observability::TransactionOperation::CommunityArchiveFence,
        )
        .await?;
        transaction_timer
            .observe(async move {
                let matches = sqlx::query_scalar::<_, bool>(
                    r#"SELECT COALESCE(archived_at = $2, FALSE)
               FROM communities
               WHERE id = $1
                 AND deletion_state = 'active'
                 AND deleted_at IS NULL
               FOR NO KEY UPDATE"#,
                )
                .bind(community_id.as_uuid())
                .bind(archived_at)
                .fetch_optional(&mut *tx)
                .await?
                .unwrap_or(false);

                if !matches {
                    tx.rollback().await?;
                    return Ok(None);
                }

                let result = apply();
                tx.commit().await?;
                Ok(Some(result))
            })
            .await
    }

    /// Runs `apply` while holding the community row lock only when the
    /// community is not active. The callback receives the current archive
    /// transition, or `None` when the row is deleted, deleting, or missing.
    ///
    /// The row lock serializes the synchronous action with unarchive so a
    /// periodic lifecycle revalidation cannot disconnect a community after it
    /// has been restored. Missing community ids are also treated as inactive.
    /// Revalidation calls it for each bound community whose unlocked
    /// lifecycle read is not active, so it takes `FOR NO KEY UPDATE` for the
    /// same reason as [`Self::with_community_archive_fence`].
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "with_inactive_community_fence", system = "postgresql")]
    pub async fn with_inactive_community_fence<T>(
        &self,
        scope: Scope,
        apply: impl FnOnce(Option<DateTime<Utc>>) -> T,
    ) -> Result<Option<T>> {
        let community_id = scope.home_key()?;
        let (mut tx, transaction_timer) = crate::observability::begin_transaction(
            &self.pool,
            crate::observability::TransactionOperation::InactiveCommunityFence,
        )
        .await?;
        transaction_timer
            .observe(async move {
                let lifecycle = sqlx::query_as::<_, (Option<DateTime<Utc>>, bool)>(
                    r#"SELECT archived_at,
                      deleted_at IS NOT NULL OR deletion_state <> 'active'
               FROM communities
               WHERE id = $1
               FOR NO KEY UPDATE"#,
                )
                .bind(community_id.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;

                let archived_at = match lifecycle {
                    Some((None, false)) => {
                        tx.rollback().await?;
                        return Ok(None);
                    }
                    Some((archived_at, false)) => archived_at,
                    Some((_, true)) | None => None,
                };

                let result = apply(archived_at);
                tx.commit().await?;
                Ok(Some(result))
            })
            .await
    }

    /// Returns a community by host regardless of lifecycle state. Operator-plane only.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(
        name = "lookup_community_by_host_for_management",
        system = "postgresql"
    )]
    pub async fn lookup_community_by_host_for_management(
        &self,
        scope: Scope,
        normalized_host: &str,
    ) -> Result<Option<CommunityRecord>> {
        scope.fleet_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let row = sqlx::query("SELECT id, host FROM communities WHERE lower(host) = lower($1)")
            .bind(normalized_host)
            .fetch_optional(&mut *connection)
            .await?;
        row.map(|row| {
            Ok(CommunityRecord {
                id: CommunityId::from_uuid(row.try_get("id")?),
                host: row.try_get("host")?,
            })
        })
        .transpose()
    }

    /// Active communities the identity has joined, regardless of role.
    /// Operator-plane callers must authenticate before exposing this cross-tenant read.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "list_communities_joined_by", system = "postgresql")]
    pub async fn list_communities_joined_by(
        &self,
        scope: Scope,
        pubkey: &str,
    ) -> Result<Vec<CommunityRecord>> {
        scope.fleet_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.host FROM communities c
            JOIN relay_members rm ON rm.community_id = c.id
            WHERE rm.pubkey = $1 AND c.archived_at IS NULL
              AND NOT EXISTS (
                  SELECT 1 FROM community_deletion_requests request
                  WHERE request.community_id = c.id AND request.stage <> 'aborted'
              )
            ORDER BY c.created_at ASC, c.host ASC
            "#,
        )
        .bind(pubkey.to_ascii_lowercase())
        .fetch_all(&mut *connection)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(CommunityRecord {
                    id: CommunityId::from_uuid(row.try_get("id")?),
                    host: row.try_get("host")?,
                })
            })
            .collect()
    }

    /// Lists communities where `owner_pubkey` currently holds the `owner` role.
    ///
    /// This is an operator-plane helper, not a tenant-scoped data-plane read:
    /// callers must gate it on deployment-level operator auth before exposing it.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "list_communities_owned_by", system = "postgresql")]
    pub async fn list_communities_owned_by(
        &self,
        scope: Scope,
        owner_pubkey: &str,
    ) -> Result<OwnedCommunitiesPage> {
        scope.fleet_key()?;
        let owner_pubkey = owner_pubkey.to_ascii_lowercase();
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.host, c.created_at, c.archived_at
            FROM communities c
            JOIN relay_members rm ON rm.community_id = c.id
            WHERE rm.pubkey = $1
              AND rm.role = 'owner'
              AND NOT EXISTS (
                  SELECT 1 FROM community_deletion_requests request
                  WHERE request.community_id = c.id AND request.stage <> 'aborted'
              )
            ORDER BY c.created_at ASC, c.host ASC
            "#,
        )
        .bind(&owner_pubkey)
        .fetch_all(&mut *tx)
        .await?;
        let communities = rows
            .into_iter()
            .map(|row| {
                let id: Uuid = row.try_get("id")?;
                let host: String = row.try_get("host")?;
                let created_at: DateTime<Utc> = row.try_get("created_at")?;
                let archived_at: Option<DateTime<Utc>> = row.try_get("archived_at")?;
                Ok(OwnedCommunityRecord {
                    id: CommunityId::from_uuid(id),
                    host,
                    created_at,
                    archived_at,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let quota = relay_members::owner_quota_in_transaction(&mut tx, &owner_pubkey).await?;
        tx.commit().await?;
        Ok(OwnedCommunitiesPage {
            communities,
            quota_used: quota.active,
            quota_limit: relay_members::max_communities_per_owner(),
            can_create: quota.admits(),
        })
    }

    /// Returns the normalized host mapped to a community id, if the community
    /// exists.
    ///
    /// The reverse of [`lookup_community_by_host`]: used by side-effect
    /// producers that already hold a server-resolved `CommunityId` (e.g. the
    /// workflow action sink running a run owned by some community) and need a
    /// fully-formed [`buzz_core::tenant::TenantContext`] — host included — to
    /// fan out under *that* community rather than the deployment default. The
    /// community is authoritative; the host is read back for labelling only and
    /// is never used to re-derive the community.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "lookup_community_host", system = "postgresql")]
    pub async fn lookup_community_host(
        &self,
        scope: Scope,
        community_id: CommunityId,
    ) -> Result<Option<String>> {
        scope.fleet_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::TenantResolution,
        )
        .await?;
        let row = sqlx::query(
            r#"
            SELECT host
            FROM communities
            WHERE id = $1
              AND archived_at IS NULL
              AND deleted_at IS NULL
              AND deletion_state = 'active'
            "#,
        )
        .bind(community_id.as_uuid())
        .fetch_optional(&mut *connection)
        .await?;

        row.map(|row| {
            let host: String = row.try_get("host")?;
            Ok(host)
        })
        .transpose()
    }

    /// Returns the community's workspace icon (NIP-11 `icon`), if set.
    ///
    /// Set by relay admins/owners via the kind:9033 command; the value is
    /// validated and size-capped at that write path.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "get_community_icon", system = "postgresql")]
    pub async fn get_community_icon(&self, scope: Scope) -> Result<Option<String>> {
        Ok(self.get_community_metadata(scope.home_key()?).await?.icon)
    }

    /// Returns the community's NIP-11 decoration. A missing community reads
    /// as the default.
    #[datastore_span(name = "get_community_metadata", system = "postgresql")]
    pub async fn get_community_metadata(
        &self,
        community_id: CommunityId,
    ) -> Result<CommunityMetadata> {
        let row = sqlx::query("SELECT icon, channel_creation FROM communities WHERE id = $1")
            .bind(community_id.as_uuid())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(CommunityMetadata::default());
        };
        let icon: Option<String> = row.try_get("icon")?;
        let channel_creation: String = row.try_get("channel_creation")?;
        Ok(CommunityMetadata {
            icon: icon.filter(|icon| !icon.is_empty()),
            channel_creation: buzz_core::community::ChannelCreationPolicy::parse_fail_closed(
                &channel_creation,
            ),
        })
    }

    /// Sets or clears (`None`) the community's workspace icon.
    ///
    /// Scope: [`Scope::Home`].
    #[datastore_span(name = "set_community_icon", system = "postgresql")]
    pub async fn set_community_icon(&self, scope: Scope, icon: Option<&str>) -> Result<()> {
        let community_id = scope.home_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let affected = sqlx::query(
            r#"
            UPDATE communities
            SET icon = $2
            WHERE id = $1 AND deletion_state = 'active' AND deleted_at IS NULL
            "#,
        )
        .bind(community_id.as_uuid())
        .bind(icon)
        .execute(&mut *connection)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(DbError::AccessDenied(format!(
                "community {community_id} is missing or write-fenced"
            )));
        }
        Ok(())
    }

    /// Returns who may create shared channels in the community. A missing
    /// community reads as the default.
    #[datastore_span(name = "get_channel_creation_policy", system = "postgresql")]
    pub async fn get_channel_creation_policy(
        &self,
        community_id: CommunityId,
    ) -> Result<buzz_core::community::ChannelCreationPolicy> {
        Ok(self
            .get_community_metadata(community_id)
            .await?
            .channel_creation)
    }

    /// Sets who may create shared channels in the community.
    /// Sets the policy if `actor` (32-byte pubkey) is the community's owner or
    /// an admin. Holds the policy lock exclusively, so a channel write
    /// deciding under the shared lock sees the policy either before or after
    /// this change, and reads the actor's roster row `FOR SHARE`, so a
    /// concurrent demotion or removal either commits first and refuses this
    /// change, or waits for it.
    #[datastore_span(name = "set_channel_creation_policy", system = "postgresql")]
    pub async fn set_channel_creation_policy(
        &self,
        community_id: CommunityId,
        policy: buzz_core::community::ChannelCreationPolicy,
        actor: &[u8],
    ) -> Result<()> {
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::EventWrite,
        )
        .await?;
        let mut tx = sqlx::Connection::begin(&mut *connection).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(channel_creation_lock_key(community_id))
            .execute(&mut *tx)
            .await?;
        // The community row before the roster row, the order ownership
        // transfer takes them in.
        let active = sqlx::query(
            "SELECT 1 FROM communities \
             WHERE id = $1 AND deletion_state = 'active' AND deleted_at IS NULL \
             FOR NO KEY UPDATE",
        )
        .bind(community_id.as_uuid())
        .fetch_optional(&mut *tx)
        .await?;
        if active.is_none() {
            return Err(DbError::AccessDenied(format!(
                "community {community_id} is missing or write-fenced"
            )));
        }
        let role: Option<String> = sqlx::query_scalar(
            "SELECT role FROM relay_members \
             WHERE community_id = $1 AND pubkey = $2 FOR SHARE",
        )
        .bind(community_id.as_uuid())
        .bind(hex::encode(actor))
        .fetch_optional(&mut *tx)
        .await?;
        if !buzz_core::community::CommunityAuthority::new(role.as_deref(), &[]).is_steward() {
            return Err(DbError::AccessDenied(
                "actor not authorized: must be admin or owner".to_string(),
            ));
        }
        let affected = sqlx::query(
            "UPDATE communities SET channel_creation = $2 \
             WHERE id = $1 AND deletion_state = 'active' AND deleted_at IS NULL",
        )
        .bind(community_id.as_uuid())
        .bind(policy.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(DbError::AccessDenied(format!(
                "community {community_id} is missing or write-fenced"
            )));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Look up an existing host for legacy operator convergence without creating.
    ///
    /// Matches ensure's lifecycle rules, including archived rows. Returns None
    /// for missing hosts and rejects tombstones. No row or issuer is inserted.
    /// Release this short transaction before calling `provision_owner`, which
    /// acquires its own lifecycle locks in the established order.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "existing_configured_community", system = "postgresql")]
    pub async fn existing_configured_community(
        &self,
        scope: Scope,
        normalized_host: &str,
    ) -> Result<Option<EnsuredCommunityRecord>> {
        scope.fleet_key()?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        let row = sqlx::query(
            "SELECT id, host, deletion_state, deleted_at FROM communities \
             WHERE lower(host) = lower($1) FOR NO KEY UPDATE",
        )
        .bind(normalized_host)
        .fetch_optional(&mut *tx)
        .await?;
        let record = row
            .map(|row| {
                let state: String = row.try_get("deletion_state")?;
                let deleted_at: Option<DateTime<Utc>> = row.try_get("deleted_at")?;
                if state != "active" || deleted_at.is_some() {
                    return Err(DbError::AccessDenied(format!(
                        "community host {normalized_host:?} is permanently tombstoned"
                    )));
                }
                Ok(EnsuredCommunityRecord {
                    id: CommunityId::from_uuid(row.try_get("id")?),
                    host: row.try_get("host")?,
                    created: false,
                })
            })
            .transpose()?;
        tx.commit().await?;
        Ok(record)
    }

    /// Ensure a configured community host exists and return its row.
    ///
    /// This is the startup/config seeding path for N=1 deployments. Migrations
    /// create the schema only; deployment-specific hosts are not hardcoded into
    /// schema history.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "ensure_configured_community", system = "postgresql")]
    pub async fn ensure_configured_community(
        &self,
        scope: Scope,
        normalized_host: &str,
    ) -> Result<EnsuredCommunityRecord> {
        scope.fleet_key()?;
        self.ensure_configured_community_with_nip_fi_issuers(Scope::Fleet, normalized_host, &[])
            .await
    }

    /// Like [`Db::ensure_configured_community`], binding `nip_fi_issuers` to
    /// the community in the same transaction when this call creates its row.
    /// An existing row keeps its bindings unchanged.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(
        name = "ensure_configured_community_with_nip_fi_issuers",
        system = "postgresql"
    )]
    pub async fn ensure_configured_community_with_nip_fi_issuers(
        &self,
        scope: Scope,
        normalized_host: &str,
        nip_fi_issuers: &[String],
    ) -> Result<EnsuredCommunityRecord> {
        scope.fleet_key()?;
        self.ensure_configured_community_with_operation(
            normalized_host,
            nip_fi_issuers,
            crate::observability::WriterOperation::Authorization,
        )
        .await
    }

    /// Ensure the deployment-configured community during process bootstrap,
    /// binding `nip_fi_issuers` when this call creates its row.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(
        name = "ensure_configured_community_for_bootstrap",
        system = "postgresql"
    )]
    pub async fn ensure_configured_community_for_bootstrap(
        &self,
        scope: Scope,
        normalized_host: &str,
        nip_fi_issuers: &[String],
    ) -> Result<EnsuredCommunityRecord> {
        scope.fleet_key()?;
        self.ensure_configured_community_with_operation(
            normalized_host,
            nip_fi_issuers,
            crate::observability::WriterOperation::Bootstrap,
        )
        .await
    }

    async fn ensure_configured_community_with_operation(
        &self,
        normalized_host: &str,
        nip_fi_issuers: &[String],
        operation: crate::observability::WriterOperation,
    ) -> Result<EnsuredCommunityRecord> {
        let connection = crate::observability::acquire_writer(&self.pool, operation).await?;
        let mut connection = sqlx::Transaction::begin(connection, None).await?;
        let row = sqlx::query(
            r#"
            INSERT INTO communities (host)
            VALUES ($1)
            ON CONFLICT (lower(host)) DO UPDATE SET host = communities.host
            WHERE communities.deletion_state = 'active'
              AND communities.deleted_at IS NULL
            RETURNING id, host, (xmax = 0) AS created
            "#,
        )
        .bind(normalized_host)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or_else(|| {
            DbError::AccessDenied(format!(
                "community host {normalized_host:?} is permanently tombstoned"
            ))
        })?;

        let id = CommunityId::from_uuid(row.try_get("id")?);
        let host: String = row.try_get("host")?;
        let created: bool = row.try_get("created")?;
        if created {
            self.insert_nip_fi_issuers_in_transaction(&mut connection, id, nip_fi_issuers)
                .await?;
        }
        connection.commit().await?;

        Ok(EnsuredCommunityRecord { id, host, created })
    }

    /// Atomically creates a community and its initial owner.
    ///
    /// Holds a per-owner advisory lock while enforcing the ownership limit.
    /// Identical create retries return the original record; host collisions and
    /// limit failures remain distinguishable to the operator API.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "create_community_with_owner", system = "postgresql")]
    pub async fn create_community_with_owner(
        &self,
        scope: Scope,
        normalized_host: &str,
        owner_pubkey: &str,
        relay_keypair: &nostr::Keys,
    ) -> Result<relay_members::MembershipWrite<CreateCommunityWithOwnerResult>> {
        scope.fleet_key()?;
        self.create_community_with_owner_and_nip_fi_issuers(
            Scope::Fleet,
            normalized_host,
            owner_pubkey,
            &[],
            relay_keypair,
        )
        .await
    }

    /// Like [`Db::create_community_with_owner`], binding `nip_fi_issuers` to
    /// the new community in the same transaction. Identical retries return the
    /// original record without touching its bindings. Operator tenant creation
    /// must use [`Db::create_community_with_owner_and_nip_fi_policy`] to apply
    /// the configured creation requirement.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(
        name = "create_community_with_owner_and_nip_fi_issuers",
        system = "postgresql"
    )]
    pub async fn create_community_with_owner_and_nip_fi_issuers(
        &self,
        scope: Scope,
        normalized_host: &str,
        owner_pubkey: &str,
        nip_fi_issuers: &[String],
        relay_keypair: &nostr::Keys,
    ) -> Result<relay_members::MembershipWrite<CreateCommunityWithOwnerResult>> {
        scope.fleet_key()?;
        self.create_community_with_owner_and_nip_fi_policy(
            Scope::Fleet,
            normalized_host,
            owner_pubkey,
            nip_fi_issuers,
            false,
            false,
            relay_keypair,
        )
        .await
    }

    /// Atomically create a community, owner, issuer bindings, initial NIP-FI
    /// policy (generation 1 when required, otherwise 0) and members-only
    /// admission. Identical retries keep the original policy and bindings.
    /// Required creation needs issuers.
    ///
    /// Scope: [`Scope::Fleet`].
    #[allow(clippy::too_many_arguments)]
    #[datastore_span(
        name = "create_community_with_owner_and_nip_fi_policy",
        system = "postgresql"
    )]
    pub async fn create_community_with_owner_and_nip_fi_policy(
        &self,
        scope: Scope,
        normalized_host: &str,
        owner_pubkey: &str,
        nip_fi_issuers: &[String],
        requires_nip_fi: bool,
        require_relay_membership: bool,
        relay_keypair: &nostr::Keys,
    ) -> Result<relay_members::MembershipWrite<CreateCommunityWithOwnerResult>> {
        scope.fleet_key()?;
        use relay_members::MembershipWrite;
        let owner_pubkey = owner_pubkey.to_ascii_lowercase();
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;

        // Serialize on the owner pubkey so concurrent creates to the same
        // owner cannot both pass the ownership count check.
        crate::observability::observe_advisory_lock(
            crate::observability::LockType::Membership,
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(relay_members::owner_count_advisory_lock_key(&owner_pubkey))
                .execute(&mut *tx),
        )
        .await?;

        let row = sqlx::query(
            r#"
            INSERT INTO communities
                (host, requires_nip_fi, policy_generation, require_relay_membership)
            VALUES ($1, $2, CASE WHEN $2 THEN 1 ELSE 0 END, $3)
            ON CONFLICT (lower(host)) DO NOTHING
            RETURNING id, host, requires_nip_fi, require_relay_membership
            "#,
        )
        .bind(normalized_host)
        .bind(requires_nip_fi)
        .bind(require_relay_membership)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(row) = row {
            if requires_nip_fi && nip_fi_issuers.is_empty() {
                return Err(DbError::NipFiBindingRequired);
            }
            let id: Uuid = row.try_get("id")?;
            let host: String = row.try_get("host")?;

            // Enforce the limit before inserting the new owner row.
            if !relay_members::owner_quota_in_transaction(&mut tx, &owner_pubkey)
                .await?
                .admits()
            {
                tx.rollback().await?;
                return Ok(MembershipWrite::unchanged(
                    CreateCommunityWithOwnerResult::LimitReached,
                ));
            }

            // The community row was just created in this transaction. Admit
            // its first tenant row before inserting the initial owner.
            self.deletion_store()
                .guard_transaction(&mut tx, CommunityId::from_uuid(id))
                .await?;

            sqlx::query(
                "INSERT INTO relay_members (community_id, pubkey, role, added_by) VALUES ($1, $2, 'owner', NULL)",
            )
            .bind(id)
            .bind(&owner_pubkey)
            .execute(&mut *tx)
            .await?;
            self.insert_nip_fi_issuers_in_transaction(
                &mut tx,
                CommunityId::from_uuid(id),
                nip_fi_issuers,
            )
            .await?;
            let tx = crate::CommunityTx::admit(
                tx,
                &self.deletion_store(),
                crate::WriteScope::Home(CommunityId::from_uuid(id)),
            )
            .await?;
            let record = CreateCommunityWithOwnerResult::Created(CreatedCommunityRecord {
                id: CommunityId::from_uuid(id),
                host,
                created: true,
                requires_nip_fi: row.try_get("requires_nip_fi")?,
                require_relay_membership: row.try_get("require_relay_membership")?,
            });
            relay_members::commit_membership_write(tx, record, true, relay_keypair).await
        } else {
            let existing = sqlx::query(
                r#"
                SELECT c.id, c.host, c.requires_nip_fi, c.require_relay_membership
                FROM communities c
                JOIN relay_members rm ON rm.community_id = c.id
                WHERE lower(c.host) = lower($1)
                  AND lower(rm.pubkey) = lower($2)
                  AND rm.role = 'owner'
                  AND c.archived_at IS NULL
                  AND c.deletion_state = 'active'
                  AND c.deleted_at IS NULL
                "#,
            )
            .bind(normalized_host)
            .bind(&owner_pubkey)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(existing) = existing else {
                tx.rollback().await?;
                return Ok(MembershipWrite::unchanged(
                    CreateCommunityWithOwnerResult::HostExists,
                ));
            };
            let record = CreateCommunityWithOwnerResult::Created(CreatedCommunityRecord {
                id: CommunityId::from_uuid(existing.try_get("id")?),
                host: existing.try_get("host")?,
                created: false,
                requires_nip_fi: existing.try_get("requires_nip_fi")?,
                require_relay_membership: existing.try_get("require_relay_membership")?,
            });
            tx.commit().await?;
            Ok(MembershipWrite::unchanged(record))
        }
    }

    /// Idempotently archives a community when the asserted pubkey is its current owner.
    ///
    /// Locks the community row before reading ownership so a concurrent owner
    /// transfer, whose `FOR NO KEY UPDATE` conflicts with this one, has one
    /// serial order with the archive. The weaker lock lets the archive
    /// proceed past reference checks' `FOR KEY SHARE`. A single
    /// `UPDATE ... FROM relay_members` would keep its pre-lock ownership
    /// snapshot after waiting and could archive the new owner's community on
    /// the old owner's assertion.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "archive_community_owned_by", system = "postgresql")]
    pub async fn archive_community_owned_by(
        &self,
        scope: Scope,
        normalized_host: &str,
        owner_pubkey: &str,
        protected_deployment_host: &str,
    ) -> Result<Option<ArchivedCommunityRecord>> {
        scope.fleet_key()?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        let target = sqlx::query(
            "SELECT id FROM communities \
             WHERE lower(host) = lower($1) AND lower(host) <> lower($2) \
               AND deletion_state = 'active' AND deleted_at IS NULL FOR NO KEY UPDATE",
        )
        .bind(normalized_host)
        .bind(protected_deployment_host)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(target) = target else {
            tx.rollback().await?;
            return Ok(None);
        };
        let community_id: Uuid = target.try_get("id")?;
        let is_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM relay_members \
             WHERE community_id = $1 AND lower(pubkey) = lower($2) AND role = 'owner')",
        )
        .bind(community_id)
        .bind(owner_pubkey)
        .fetch_one(&mut *tx)
        .await?;
        if !is_owner {
            tx.rollback().await?;
            return Ok(None);
        }
        let row = sqlx::query(
            "UPDATE communities SET archived_at = COALESCE(archived_at, now()) \
             WHERE id = $1 AND deletion_state = 'active' RETURNING id, host, archived_at",
        )
        .bind(community_id)
        .fetch_one(&mut *tx)
        .await?;
        let archived = ArchivedCommunityRecord {
            id: CommunityId::from_uuid(row.try_get("id")?),
            host: row.try_get("host")?,
            archived_at: row.try_get("archived_at")?,
        };
        tx.commit().await?;
        Ok(Some(archived))
    }

    /// Idempotently restores a community when the asserted pubkey is its current owner.
    ///
    /// Locks the community row so owner-deletion admission and restoration have
    /// one serial order. A non-aborted deletion request returns
    /// [`UnarchiveCommunityResult::DeletionPending`] without clearing archive state.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "unarchive_community_owned_by", system = "postgresql")]
    pub async fn unarchive_community_owned_by(
        &self,
        scope: Scope,
        normalized_host: &str,
        owner_pubkey: &str,
    ) -> Result<UnarchiveCommunityResult> {
        scope.fleet_key()?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        let target = sqlx::query(
            "SELECT id, host FROM communities \
             WHERE lower(host) = lower($1) AND deletion_state = 'active' \
               AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(normalized_host)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(target) = target else {
            tx.rollback().await?;
            return Ok(UnarchiveCommunityResult::NotFound);
        };
        let community_id: Uuid = target.try_get("id")?;
        let is_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM relay_members \
             WHERE community_id = $1 AND lower(pubkey) = lower($2) AND role = 'owner')",
        )
        .bind(community_id)
        .bind(owner_pubkey)
        .fetch_one(&mut *tx)
        .await?;
        if !is_owner {
            tx.rollback().await?;
            return Ok(UnarchiveCommunityResult::NotFound);
        }
        let deletion_pending: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM community_deletion_requests \
             WHERE community_id = $1 AND stage <> 'aborted')",
        )
        .bind(community_id)
        .fetch_one(&mut *tx)
        .await?;
        if deletion_pending {
            tx.rollback().await?;
            return Ok(UnarchiveCommunityResult::DeletionPending);
        }
        sqlx::query(
            "UPDATE communities SET archived_at = NULL WHERE id = $1 AND deletion_state = 'active'",
        )
        .bind(community_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(UnarchiveCommunityResult::Unarchived(
            UnarchivedCommunityRecord {
                id: CommunityId::from_uuid(community_id),
                host: target.try_get("host")?,
            },
        ))
    }

    /// Returns the community that owns a channel, if the channel exists.
    ///
    /// Internal relay producers use this to derive tenant context from the row
    /// they are acting on, rather than falling back to an implicit default.
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "community_of_channel", system = "postgresql")]
    pub async fn community_of_channel(
        &self,
        scope: Scope,
        channel_id: Uuid,
    ) -> Result<Option<CommunityId>> {
        scope.fleet_key()?;
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::TenantResolution,
        )
        .await?;
        let row = sqlx::query(
            r#"
            SELECT community_id
            FROM channels
            WHERE id = $1
              AND deleted_at IS NULL
            "#,
        )
        .bind(channel_id)
        .fetch_optional(&mut *connection)
        .await?;

        row.map(|row| {
            let id: Uuid = row.try_get("community_id")?;
            Ok(CommunityId::from_uuid(id))
        })
        .transpose()
    }

    /// Batched version of [`Self::community_of_channel`]: given a list of
    /// channel UUIDs, returns a map from channel id → owning community
    /// for every channel that exists (soft-deletes excluded).
    ///
    /// Used by the runtime conformance read-seam emitters in `buzz-relay`:
    /// after a `query_events`/`get_events_by_ids` returns N rows, the
    /// emitter collects distinct `channel_id`s, calls this once, then
    /// projects each row's true community label independently of the
    /// fetch query's WHERE clause. That independence is what makes the
    /// `Inv_NonInterference` / `Inv_ReadConfinement` gate non-vacuous —
    /// a mutation that dropped `community_id = $X` from the fetch query
    /// would still let this helper return the row's true label, and the
    /// checker would see the mismatch.
    ///
    /// Channels missing from the result map (deleted or never existed)
    /// are intentionally not present rather than mapped to a default —
    /// callers MUST treat "channel-id not in map" as a coverage breach,
    /// never as "use the resolved community".
    ///
    /// Scope: [`Scope::Fleet`].
    #[datastore_span(name = "communities_of_channels", system = "postgresql")]
    pub async fn communities_of_channels(
        &self,
        scope: Scope,
        channel_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, CommunityId>> {
        scope.fleet_key()?;
        if channel_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::SubscriptionHistory,
        )
        .await?;
        let rows = sqlx::query(
            r#"
            SELECT id, community_id
            FROM channels
            WHERE id = ANY($1)
              AND deleted_at IS NULL
            "#,
        )
        .bind(channel_ids)
        .fetch_all(&mut *connection)
        .await?;

        let mut out = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let ch: Uuid = row.try_get("id")?;
            let cm: Uuid = row.try_get("community_id")?;
            out.insert(ch, CommunityId::from_uuid(cm));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod postgres_tests {
    //! Pin the load-bearing contract for `Db::communities_of_channels`:
    //! a channel id that does NOT exist MUST be absent from the result
    //! map, never mapped to a default. The relay-side read-row emitter
    //! relies on this — a missing entry triggers `MissingLookup →
    //! ImplBug{row_community_lookup_missing} → CoverageBreach`. If this
    //! helper ever started returning a default/zero entry for unknown
    //! channels, that fail-closed chain would go blind.
    use super::*;
    use sqlx::PgPool;

    async fn setup_db() -> Db {
        let database_url = crate::test_support::database_url();
        let pool = PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");
        Db::from_pool(pool)
    }

    async fn make_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("communities-of-channels-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert community");
        id
    }

    async fn insert_channel(pool: &PgPool, community_id: Uuid, channel_id: Uuid) {
        let creator: Vec<u8> = vec![0u8; 32];
        sqlx::query(
            r#"
            INSERT INTO channels
                (id, community_id, name, channel_type, visibility, created_by)
            VALUES
                ($1, $2, $3, 'stream'::channel_type, 'open'::channel_visibility, $4)
            "#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(format!("ch-{}", channel_id.simple()))
        .bind(&creator)
        .execute(pool)
        .await
        .expect("insert channel");
    }

    #[test]
    fn community_implementation_tests_and_spans_have_single_owners() {
        let community_source = include_str!("community.rs");
        let lib_source = include_str!("../lib.rs");
        let operations = [
            "lookup_community_by_host",
            "is_community_active",
            "with_community_archive_fence",
            "with_inactive_community_fence",
            "lookup_community_by_host_for_management",
            "list_communities_owned_by",
            "lookup_community_host",
            "get_community_icon",
            "get_community_metadata",
            "set_community_icon",
            "get_channel_creation_policy",
            "set_channel_creation_policy",
            "ensure_configured_community",
            "create_community_with_owner",
            "archive_community_owned_by",
            "unarchive_community_owned_by",
            "community_of_channel",
            "communities_of_channels",
        ];
        for operation in operations {
            let standard_method = format!("pub async fn {operation}(");
            let generic_method = format!("pub async fn {operation}<");
            let method_count = community_source.matches(&standard_method).count()
                + community_source.matches(&generic_method).count();
            assert_eq!(
                method_count, 1,
                "{operation} implementation must live exactly once in community.rs",
            );
            assert!(
                !lib_source.contains(&standard_method) && !lib_source.contains(&generic_method),
                "{operation} implementation must not remain in lib.rs",
            );

            let span = format!("name = \"{operation}\"");
            assert_eq!(
                community_source.matches(&span).count(),
                1,
                "{operation} must have exactly one datastore span",
            );
            assert!(
                !lib_source.contains(&span),
                "{operation} datastore span must not remain in lib.rs",
            );
        }

        let records = [
            "CommunityRecord",
            "EnsuredCommunityRecord",
            "CreatedCommunityRecord",
            "OwnedCommunityRecord",
            "OwnedCommunitiesPage",
            "ArchivedCommunityRecord",
            "UnarchivedCommunityRecord",
        ];
        for record in records {
            let declaration = format!("pub struct {record}");
            assert_eq!(community_source.matches(&declaration).count(), 1);
            assert!(!lib_source.contains(&declaration));
        }
        let result_declaration = format!("pub {} {}", "enum", "CreateCommunityWithOwnerResult");
        assert_eq!(community_source.matches(&result_declaration).count(), 1);
        assert!(!lib_source.contains(&result_declaration));

        let moved_tests = [
            "lookup_community_by_host_matches_case_insensitive_host_index",
            "create_community_with_owner_is_atomic_and_create_only",
            "unarchive_community_owned_by_restores_admission_idempotently",
            "archive_disconnect_fence_tracks_the_exact_archive_transition",
            "create_community_with_owner_enforces_per_owner_limit",
            "concurrent_same_owner_create_returns_the_winning_row_to_both_callers",
            "ensure_configured_community_reports_insert_winner",
            "list_communities_owned_by_returns_only_owner_rows",
            "communities_of_channels_present_for_existing_absent_for_missing",
        ];
        for test in moved_tests {
            let declaration = format!("async fn {test}");
            assert_eq!(community_source.matches(&declaration).count(), 1);
            assert!(!lib_source.contains(&declaration));
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn lookup_community_by_host_matches_case_insensitive_host_index() {
        let db = setup_db().await;
        let id = Uuid::new_v4();
        let lower_host = format!("lookup-community-{}.example", id.simple());
        let stored_host = lower_host.to_uppercase();

        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&stored_host)
            .execute(&db.pool)
            .await
            .expect("insert mixed-case community host");

        let found = db
            .lookup_community_by_host(Scope::Fleet, &lower_host)
            .await
            .expect("lookup lower-case host")
            .expect("community found by lower-case host");
        assert_eq!(found.id, CommunityId::from_uuid(id));
        assert_eq!(found.host, stored_host);

        let found = db
            .lookup_community_by_host(Scope::Fleet, &stored_host)
            .await
            .expect("lookup stored-case host")
            .expect("community found by stored-case host");
        assert_eq!(found.id, CommunityId::from_uuid(id));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn create_community_with_owner_is_atomic_and_create_only() {
        let db = setup_db().await;
        let host = format!("create-only-{}.example", Uuid::new_v4().simple());
        let owner = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let keys = nostr::Keys::generate();
        let write = db
            .create_community_with_owner(Scope::Fleet, &host, owner, &keys)
            .await
            .expect("create community");
        let CreateCommunityWithOwnerResult::Created(created) = write.outcome else {
            panic!("expected new community");
        };
        crate::relay_members::assert_membership_list_matches(
            &db.pool,
            created.id,
            &keys,
            write.snapshot.as_ref(),
        )
        .await;
        assert_eq!(created.host, host);
        let owner_role: Option<String> = sqlx::query_scalar(
            "SELECT role FROM relay_members WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(created.id.as_uuid())
        .bind(owner)
        .fetch_optional(&db.pool)
        .await
        .expect("owner role");
        assert_eq!(owner_role.as_deref(), Some("owner"));

        let retry = db
            .create_community_with_owner(
                Scope::Fleet,
                &host.to_ascii_uppercase(),
                owner,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("same-owner retry");
        assert_eq!(
            retry,
            CreateCommunityWithOwnerResult::Created(CreatedCommunityRecord {
                created: false,
                ..created.clone()
            }),
            "retry returns the original row"
        );

        let collision = db
            .create_community_with_owner(Scope::Fleet, &host, other, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("collision result");
        assert_eq!(collision, CreateCommunityWithOwnerResult::HostExists);
        let roles: Vec<(String, String)> = sqlx::query_as(
            "SELECT pubkey, role FROM relay_members WHERE community_id = $1 ORDER BY pubkey",
        )
        .bind(created.id.as_uuid())
        .fetch_all(&db.pool)
        .await
        .expect("community roles");
        assert_eq!(roles, vec![(owner.to_string(), "owner".to_string())]);

        db.bootstrap_owner(Scope::Home(created.id), other, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("rotate owner");
        let post_rotation_retry = db
            .create_community_with_owner(Scope::Fleet, &host, owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("post-rotation retry");
        assert_eq!(
            post_rotation_retry,
            CreateCommunityWithOwnerResult::HostExists
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unarchive_community_owned_by_restores_admission_idempotently() {
        let db = setup_db().await;
        let host = format!("unarchive-{}.example", Uuid::new_v4().simple());
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let outsider = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let created = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community");
        let CreateCommunityWithOwnerResult::Created(created) = created else {
            panic!("expected new community");
        };

        let archived = db
            .archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example")
            .await
            .expect("archive community")
            .expect("owned community");
        assert_eq!(archived.id, created.id);
        assert!(
            db.lookup_community_by_host(Scope::Fleet, &host)
                .await
                .expect("active lookup")
                .is_none(),
            "archived communities must fail admission"
        );
        assert_eq!(
            db.unarchive_community_owned_by(Scope::Fleet, &host, &outsider)
                .await
                .expect("wrong-owner unarchive"),
            UnarchiveCommunityResult::NotFound
        );
        assert_eq!(
            db.unarchive_community_owned_by(Scope::Fleet, "missing.example", &owner)
                .await
                .expect("unknown-host unarchive"),
            UnarchiveCommunityResult::NotFound
        );

        let restored = db
            .unarchive_community_owned_by(Scope::Fleet, &host.to_ascii_uppercase(), &owner)
            .await
            .expect("unarchive community");
        let UnarchiveCommunityResult::Unarchived(restored) = restored else {
            panic!("expected owned community")
        };
        assert_eq!(restored.id, created.id);
        assert_eq!(restored.host, host);
        assert_eq!(
            db.lookup_community_by_host(Scope::Fleet, &host)
                .await
                .expect("restored lookup")
                .expect("active community")
                .id,
            created.id
        );
        assert_eq!(
            db.get_relay_member(Scope::Home(created.id), &owner)
                .await
                .expect("owner lookup")
                .expect("owner remains")
                .role,
            "owner"
        );

        let retry = db
            .unarchive_community_owned_by(Scope::Fleet, &host, &owner)
            .await
            .expect("idempotent retry");
        assert_eq!(retry, UnarchiveCommunityResult::Unarchived(restored));
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn archive_disconnect_fence_tracks_the_exact_archive_transition() {
        let db = setup_db().await;
        let host = format!("archive-fence-{}.example", Uuid::new_v4().simple());
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let created = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community");
        let CreateCommunityWithOwnerResult::Created(created) = created else {
            panic!("expected new community");
        };
        let first_archive = db
            .archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example")
            .await
            .expect("archive community")
            .expect("owned community");

        assert_eq!(
            db.with_community_archive_fence(
                Scope::Home(created.id),
                first_archive.archived_at,
                || "applied"
            )
            .await
            .expect("matching archive fence"),
            Some("applied")
        );
        assert!(matches!(
            db.unarchive_community_owned_by(Scope::Fleet, &host, &owner)
                .await
                .expect("unarchive community"),
            UnarchiveCommunityResult::Unarchived(_)
        ));
        assert_eq!(
            db.with_community_archive_fence(
                Scope::Home(created.id),
                first_archive.archived_at,
                || "stale"
            )
            .await
            .expect("unarchived fence"),
            None
        );

        let replacement_archived_at = first_archive.archived_at + chrono::Duration::seconds(1);
        sqlx::query("UPDATE communities SET archived_at = $2 WHERE id = $1")
            .bind(created.id.as_uuid())
            .bind(replacement_archived_at)
            .execute(&db.pool)
            .await
            .expect("replace archive transition");
        assert_eq!(
            db.with_community_archive_fence(
                Scope::Home(created.id),
                first_archive.archived_at,
                || "stale"
            )
            .await
            .expect("stale archive fence"),
            None
        );
        assert_eq!(
            db.with_community_archive_fence(
                Scope::Home(created.id),
                replacement_archived_at,
                || "replacement"
            )
            .await
            .expect("replacement archive fence"),
            Some("replacement")
        );
    }

    async fn named_contender_db(application_name: &str) -> Db {
        Db::from_pool(crate::test_support::named_pool(application_name).await)
    }

    /// An archive that queues behind an ownership transfer must re-check
    /// ownership after the transfer commits. Neither serial order lets the
    /// previous owner archive the new owner's community.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn archive_queued_behind_transfer_rechecks_the_current_owner() {
        let db = setup_db().await;
        let host = format!("archive-transfer-{}.example", Uuid::new_v4().simple());
        let previous_owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let new_owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let CreateCommunityWithOwnerResult::Created(created) = db
            .create_community_with_owner(
                Scope::Fleet,
                &host,
                &previous_owner,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("create community")
        else {
            panic!("expected new community");
        };

        // Pause the transfer after it locks the community row: it next locks
        // the owner rows, which this transaction holds.
        let mut owner_rows_gate = db.pool.begin().await.expect("begin owner-row gate");
        sqlx::query(
            "SELECT 1 FROM relay_members WHERE community_id = $1 AND role = 'owner' FOR UPDATE",
        )
        .bind(created.id.as_uuid())
        .execute(&mut *owner_rows_gate)
        .await
        .expect("hold owner rows");

        let transfer_name = format!("archive-transfer-tx-{}", Uuid::new_v4().simple());
        let transfer_db = named_contender_db(&transfer_name).await;
        let transfer = tokio::spawn({
            let community = created.id;
            let previous_owner = previous_owner.clone();
            let new_owner = new_owner.clone();
            async move {
                transfer_db
                    .transfer_ownership(
                        Scope::Home(community),
                        &new_owner,
                        &previous_owner,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
            }
        });
        crate::test_support::wait_for_lock_wait(&db.pool, &transfer_name).await;

        let archive_name = format!("archive-transfer-archive-{}", Uuid::new_v4().simple());
        let archive_db = named_contender_db(&archive_name).await;
        let archive = tokio::spawn({
            let host = host.clone();
            let previous_owner = previous_owner.clone();
            async move {
                archive_db
                    .archive_community_owned_by(
                        Scope::Fleet,
                        &host,
                        &previous_owner,
                        "protected.example",
                    )
                    .await
            }
        });
        crate::test_support::wait_for_lock_wait(&db.pool, &archive_name).await;

        owner_rows_gate
            .rollback()
            .await
            .expect("release owner-row gate");
        let transfer = tokio::time::timeout(std::time::Duration::from_secs(5), transfer)
            .await
            .expect("transfer completes")
            .expect("join transfer")
            .expect("transfer");
        let archive = tokio::time::timeout(std::time::Duration::from_secs(5), archive)
            .await
            .expect("archive completes")
            .expect("join archive")
            .expect("archive");

        assert!(matches!(
            transfer,
            crate::relay_members::TransferResult::Transferred { .. }
        ));
        assert_eq!(
            archive, None,
            "the previous owner's archive must be refused"
        );
        assert!(db
            .is_community_active(Scope::Home(created.id))
            .await
            .expect("community state"));
        assert!(db
            .archive_community_owned_by(Scope::Fleet, &host, &new_owner, "protected.example")
            .await
            .expect("new-owner archive")
            .is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn inactive_community_fence_holds_the_row_lock_through_disconnect() {
        let db = setup_db().await;
        let host = format!(
            "inactive-community-fence-{}.example",
            Uuid::new_v4().simple()
        );
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let created = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community");
        let CreateCommunityWithOwnerResult::Created(created) = created else {
            panic!("expected new community");
        };
        let archived = db
            .archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example")
            .await
            .expect("archive community")
            .expect("owned community");

        let fenced_db = db.clone();
        let community_id = created.id;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let runtime = tokio::runtime::Handle::current();
        let fence = tokio::task::spawn_blocking(move || {
            runtime.block_on(fenced_db.with_inactive_community_fence(
                Scope::Home(community_id),
                move |archived_at| {
                    assert_eq!(archived_at, Some(archived.archived_at));
                    entered_tx.send(()).expect("report entered fence");
                    release_rx.recv().expect("release fenced disconnect");
                    "disconnected"
                },
            ))
        });
        entered_rx.await.expect("fence acquired row lock");

        let mut contender = db.pool.begin().await.expect("begin lock contender");
        sqlx::query("SET LOCAL lock_timeout = '100ms'")
            .execute(&mut *contender)
            .await
            .expect("set contender lock timeout");
        let lock_error = sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
            .bind(created.id.as_uuid())
            .execute(&mut *contender)
            .await
            .expect_err("unarchive update must contend on the fenced row lock");
        assert_eq!(
            lock_error
                .as_database_error()
                .and_then(|error| error.code().map(|code| code.into_owned()))
                .as_deref(),
            Some("55P03"),
            "the contender must fail specifically because the row lock is held"
        );
        contender
            .rollback()
            .await
            .expect("roll back timed-out contender");

        release_tx.send(()).expect("release fence");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), fence)
                .await
                .expect("fence completes after release")
                .expect("fence task")
                .expect("inactive community fence"),
            Some("disconnected")
        );
        assert!(matches!(
            db.unarchive_community_owned_by(Scope::Fleet, &host, &owner)
                .await
                .expect("unarchive community"),
            UnarchiveCommunityResult::Unarchived(_)
        ));
        assert!(db
            .is_community_active(Scope::Home(created.id))
            .await
            .expect("restored community state"));
    }

    /// Reference checks hold `FOR KEY SHARE` on the community row for their
    /// whole transaction. Archive and the lifecycle fences must not queue
    /// behind them, or a busy community stalls the operator archive and
    /// revalidation and conn-control on every pod. `FOR UPDATE` would block
    /// here; `FOR NO KEY UPDATE` must not.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn lifecycle_fences_do_not_wait_on_foreign_key_share_locks() {
        let db = setup_db().await;
        let host = format!("fence-key-share-{}.example", Uuid::new_v4().simple());
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let CreateCommunityWithOwnerResult::Created(created) = db
            .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("create community")
        else {
            panic!("expected new community");
        };
        let mut child_writer = db.pool.begin().await.expect("begin child writer");
        sqlx::query("SELECT 1 FROM communities WHERE id = $1 FOR KEY SHARE")
            .bind(created.id.as_uuid())
            .execute(&mut *child_writer)
            .await
            .expect("hold the lock a child-row insert takes");

        let wait = std::time::Duration::from_secs(5);
        let archived = tokio::time::timeout(
            wait,
            db.archive_community_owned_by(Scope::Fleet, &host, &owner, "protected.example"),
        )
        .await
        .expect("archive must not wait on FOR KEY SHARE")
        .expect("archive community")
        .expect("owned community");
        assert_eq!(
            tokio::time::timeout(
                wait,
                db.with_inactive_community_fence(Scope::Home(created.id), |_| "inactive")
            )
            .await
            .expect("inactive fence must not wait on FOR KEY SHARE")
            .expect("inactive fence"),
            Some("inactive")
        );
        assert_eq!(
            tokio::time::timeout(
                wait,
                db.with_community_archive_fence(
                    Scope::Home(created.id),
                    archived.archived_at,
                    || "archived"
                )
            )
            .await
            .expect("archive fence must not wait on FOR KEY SHARE")
            .expect("archive fence"),
            Some("archived")
        );
        child_writer.rollback().await.expect("release child writer");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn create_community_with_owner_enforces_per_owner_limit() {
        let db = setup_db().await;
        let owner = format!("{:064x}", Uuid::new_v4().as_u128());

        // The fiftieth create succeeds, then the fifty-first is rejected.
        for i in 0..crate::relay_members::MAX_COMMUNITIES_PER_OWNER {
            let host = format!("limit-test-{}-{}.example", i, Uuid::new_v4().simple());
            assert!(matches!(
                db.create_community_with_owner(
                    Scope::Fleet,
                    &host,
                    &owner,
                    &nostr::Keys::generate()
                )
                .await
                .map(|write| write.outcome)
                .expect("create community"),
                CreateCommunityWithOwnerResult::Created(_)
            ));
        }

        let page = db
            .list_communities_owned_by(Scope::Fleet, &owner)
            .await
            .expect("owner quota at fifty");
        assert_eq!(
            page.quota_used,
            crate::relay_members::MAX_COMMUNITIES_PER_OWNER
        );
        assert!(!page.can_create);

        let host = format!("limit-test-overflow-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            db.create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
                .await
                .map(|write| write.outcome)
                .expect("create community call"),
            CreateCommunityWithOwnerResult::LimitReached
        );
        assert!(
            db.lookup_community_by_host(Scope::Fleet, &host)
                .await
                .expect("look up rolled-back fresh host")
                .is_none(),
            "limit rejection must roll back the fresh community row"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn concurrent_same_owner_create_returns_the_winning_row_to_both_callers() {
        let db = setup_db().await;
        let host = format!("concurrent-create-{}.example", Uuid::new_v4().simple());
        let owner = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        let keys = nostr::Keys::generate();
        let (first, second) = tokio::join!(
            db.create_community_with_owner(Scope::Fleet, &host, owner, &keys),
            db.create_community_with_owner(Scope::Fleet, &host, owner, &keys),
        );
        let (first, second) = (
            first.map(|write| write.outcome),
            second.map(|write| write.outcome),
        );
        let first = first.expect("first concurrent create");
        let second = second.expect("second concurrent create");

        let (
            CreateCommunityWithOwnerResult::Created(first),
            CreateCommunityWithOwnerResult::Created(second),
        ) = (first, second)
        else {
            panic!("both concurrent callers must receive the stored community");
        };
        assert_eq!(
            first.id, second.id,
            "conflict loser re-reads the winning row"
        );
        assert_eq!(first.host, second.host);
        assert_eq!(first.requires_nip_fi, second.requires_nip_fi);
        assert_ne!(
            first.created, second.created,
            "exactly one caller inserted the row"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ensure_configured_community_reports_insert_winner() {
        let db = setup_db().await;
        let host = format!("ensure-community-{}.example", Uuid::new_v4().simple());

        let first = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("first ensure");
        assert!(first.created, "first ensure should report created");
        assert_eq!(first.host, host);

        let second = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("second ensure");
        assert!(!second.created, "second ensure should report existed");
        assert_eq!(second.id, first.id);
        assert_eq!(second.host, host);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn list_communities_owned_by_returns_only_owner_rows() {
        let db = setup_db().await;
        let community_a = CommunityId::from_uuid(make_community(&db.pool).await);
        let community_b = CommunityId::from_uuid(make_community(&db.pool).await);
        let community_c = CommunityId::from_uuid(make_community(&db.pool).await);
        // Unique per run: `list_communities_owned_by` is keyed only by pubkey,
        // so a shared fixed pubkey picks up communities leaked by sibling
        // ignored tests running against the same database.
        let owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let owner = owner.as_str();
        let other = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let other = other.as_str();

        db.bootstrap_owner(Scope::Home(community_a), owner, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("owner A");
        db.bootstrap_owner(Scope::Home(community_b), other, &nostr::Keys::generate())
            .await
            .map(|write| write.outcome)
            .expect("other owner B");
        db.add_relay_member(
            Scope::Home(community_c),
            owner,
            "admin",
            None,
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("admin C");

        let owned = db
            .list_communities_owned_by(Scope::Fleet, owner)
            .await
            .expect("list owned communities");

        assert_eq!(owned.communities.len(), 1);
        assert_eq!(owned.communities[0].id, community_a);
        assert_eq!(owned.quota_used, 1);
        assert_eq!(
            owned.quota_limit,
            crate::relay_members::max_communities_per_owner()
        );
        assert!(owned.can_create);

        // Discovery includes every membership role, while management remains owner-only.
        let community_d = CommunityId::from_uuid(make_community(&db.pool).await);
        db.add_relay_member(
            Scope::Home(community_d),
            owner,
            "member",
            None,
            &nostr::Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("member D");
        let joined = db
            .list_communities_joined_by(Scope::Fleet, &owner.to_uppercase())
            .await
            .expect("joined");
        let ids: Vec<_> = joined.iter().map(|row| row.id).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&community_a));
        assert!(ids.contains(&community_c));
        assert!(ids.contains(&community_d));
        assert!(!ids.contains(&community_b));
        sqlx::query("UPDATE communities SET archived_at = NOW() WHERE id = $1")
            .bind(community_d.as_uuid())
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            db.list_communities_joined_by(Scope::Fleet, owner)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn owner_quota_serializes_concurrent_create_and_transfer_with_reservation() {
        let db = setup_db().await;
        let recipient = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let source_owner = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

        for index in 0..(crate::relay_members::MAX_COMMUNITIES_PER_OWNER - 2) {
            let host = format!("quota-live-{index}-{}.example", Uuid::new_v4().simple());
            assert!(matches!(
                db.create_community_with_owner(
                    Scope::Fleet,
                    &host,
                    &recipient,
                    &nostr::Keys::generate()
                )
                .await
                .map(|write| write.outcome)
                .expect("create live quota fixture"),
                CreateCommunityWithOwnerResult::Created(_)
            ));
        }
        let reserved_host = format!("quota-held-{}.example", Uuid::new_v4().simple());
        let reserved = db
            .create_community_with_owner(
                Scope::Fleet,
                &reserved_host,
                &recipient,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("create reservation fixture");
        let CreateCommunityWithOwnerResult::Created(reserved) = reserved else {
            panic!("expected reservation community")
        };
        sqlx::query(
            "INSERT INTO community_deletion_requests \
             (id, community_id, community_host, requested_by, request_origin, owner_pubkey, \
              mediating_operator_pubkey, acknowledgement_version) \
             VALUES ($1, $2, $3, $4, 'owner', $4, $5, 1)",
        )
        .bind(Uuid::new_v4())
        .bind(reserved.id.as_uuid())
        .bind(&reserved_host)
        .bind(&recipient)
        .bind("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .execute(&db.pool)
        .await
        .expect("insert reservation");
        sqlx::query("DELETE FROM relay_members WHERE community_id = $1")
            .bind(reserved.id.as_uuid())
            .execute(&db.pool)
            .await
            .expect("simulate purged membership");

        let transfer_host = format!("quota-transfer-{}.example", Uuid::new_v4().simple());
        let transfer_target = db
            .create_community_with_owner(
                Scope::Fleet,
                &transfer_host,
                &source_owner,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("create transfer target");
        let CreateCommunityWithOwnerResult::Created(transfer_target) = transfer_target else {
            panic!("expected transfer target")
        };
        let create_host = format!("quota-race-{}.example", Uuid::new_v4().simple());

        let keys = nostr::Keys::generate();
        let (create, transfer) = tokio::join!(
            db.create_community_with_owner(Scope::Fleet, &create_host, &recipient, &keys),
            db.transfer_ownership(
                Scope::Home(transfer_target.id),
                &recipient,
                &source_owner,
                &keys
            ),
        );
        let create = create
            .map(|write| write.outcome)
            .expect("concurrent create result");
        let transfer = transfer
            .map(|write| write.outcome)
            .expect("concurrent transfer result");
        let create_won = matches!(create, CreateCommunityWithOwnerResult::Created(_));
        let transfer_won = matches!(
            transfer,
            crate::relay_members::TransferResult::Transferred { .. }
        );
        assert_ne!(create_won, transfer_won, "exactly one owner grant may win");
        assert!(
            matches!(create, CreateCommunityWithOwnerResult::LimitReached) || create_won,
            "create loser must observe the quota"
        );
        assert!(
            matches!(transfer, crate::relay_members::TransferResult::LimitReached) || transfer_won,
            "transfer loser must observe the quota"
        );
        assert_eq!(
            db.list_communities_owned_by(Scope::Fleet, &recipient)
                .await
                .expect("post-race quota")
                .quota_used,
            crate::relay_members::max_communities_per_owner()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn completed_owner_deletions_count_toward_lifetime_cap() {
        let db = setup_db().await;
        let owner = format!("{:064x}", Uuid::new_v4().as_u128());
        let other_owner = format!("{:064x}", Uuid::new_v4().as_u128());
        let operator = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // Create and completely delete up to the lifetime cap: each tombstone
        // frees its active slot but keeps its host and its lifetime count.
        for i in 0..crate::relay_members::MAX_LIFETIME_COMMUNITIES_PER_OWNER {
            let host = format!("lifetime-{i}-{}.example", Uuid::new_v4().simple());
            let CreateCommunityWithOwnerResult::Created(record) = db
                .create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
                .await
                .map(|write| write.outcome)
                .expect("create under lifetime cap")
            else {
                panic!("create {i} must succeed below the lifetime cap")
            };
            sqlx::query(
                "INSERT INTO community_deletion_requests \
                 (id, community_id, community_host, requested_by, request_origin, owner_pubkey, \
                  mediating_operator_pubkey, acknowledgement_version, stage, completed_at) \
                 VALUES ($1, $2, $3, $4, 'owner', $4, $5, 1, 'retention_pending', now())",
            )
            .bind(Uuid::new_v4())
            .bind(record.id.as_uuid())
            .bind(&host)
            .bind(&owner)
            .bind(operator)
            .execute(&db.pool)
            .await
            .expect("insert completed owner deletion");
            sqlx::query("DELETE FROM relay_members WHERE community_id = $1")
                .bind(record.id.as_uuid())
                .execute(&db.pool)
                .await
                .expect("simulate purged membership");
        }

        let page = db
            .list_communities_owned_by(Scope::Fleet, &owner)
            .await
            .expect("owner list at lifetime cap");
        assert_eq!(page.quota_used, 0, "completed deletions free active slots");
        assert_eq!(
            page.quota_limit,
            crate::relay_members::max_communities_per_owner(),
            "active limit is shown separately"
        );
        assert!(!page.can_create, "the lifetime cap still blocks creation");

        let host = format!("lifetime-overflow-{}.example", Uuid::new_v4().simple());
        assert_eq!(
            db.create_community_with_owner(Scope::Fleet, &host, &owner, &nostr::Keys::generate())
                .await
                .map(|write| write.outcome)
                .expect("create past lifetime cap"),
            CreateCommunityWithOwnerResult::LimitReached
        );

        let transfer_host = format!("lifetime-transfer-{}.example", Uuid::new_v4().simple());
        let CreateCommunityWithOwnerResult::Created(target) = db
            .create_community_with_owner(
                Scope::Fleet,
                &transfer_host,
                &other_owner,
                &nostr::Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("create transfer target")
        else {
            panic!("expected transfer target")
        };
        assert_eq!(
            db.transfer_ownership(
                Scope::Home(target.id),
                &owner,
                &other_owner,
                &nostr::Keys::generate()
            )
            .await
            .map(|write| write.outcome)
            .expect("transfer past lifetime cap"),
            crate::relay_members::TransferResult::LimitReached
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn communities_of_channels_present_for_existing_absent_for_missing() {
        let db = setup_db().await;
        let community = make_community(&db.pool).await;
        let existing = Uuid::new_v4();
        insert_channel(&db.pool, community, existing).await;

        // Channel that is NOT inserted — the load-bearing case.
        let missing = Uuid::new_v4();

        let result = db
            .communities_of_channels(Scope::Fleet, &[existing, missing])
            .await
            .expect("communities_of_channels");

        // (1) Existing channel → present with its true community.
        assert_eq!(
            result.get(&existing).copied(),
            Some(CommunityId::from_uuid(community)),
            "existing channel must map to its true community",
        );

        // (2) Missing channel → ABSENT from the map (never defaulted).
        // This is the contract the relay-side `MissingLookup → ImplBug`
        // fail-closed guard-rail depends on. If this assertion ever
        // weakens to `result.get(&missing) != Some(community)`, the
        // mutate-bite below stops biting.
        assert!(
            !result.contains_key(&missing),
            "missing channel must be absent from the result map, got {:?}",
            result.get(&missing),
        );

        // (3) Map size matches: exactly one entry, the existing one.
        assert_eq!(
            result.len(),
            1,
            "result map must contain only existing channels"
        );
    }
}
