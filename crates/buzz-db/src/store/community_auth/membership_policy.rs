//! Per-community members-only admission, fenced by the same host lease as
//! NIP-FI policy so no pod can keep serving an open snapshot after commit.

use sqlx::Row;

use super::{CommunityAuthPolicy, POLICY_LEASE_DRAIN, POLICY_LEASE_NAMESPACE};
use crate::{Db, Result, Scope};

/// Result of a members-only toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipPolicyOutcome {
    /// Committed; carries the value before and the policy after the write.
    Applied {
        /// Stored value before this write.
        previous: bool,
        /// Policy as committed.
        policy: CommunityAuthPolicy,
    },
    /// Nothing was written.
    Refused(&'static str),
}

impl Db {
    /// Set a community's members-only admission.
    ///
    /// Every flip bumps `policy_generation` so cached snapshots are ordered.
    /// Closing drains outstanding host leases before commit, so every fill
    /// after commit observes the closed policy, and holds the Git community
    /// fence alone, so it is serialized with Git decisions that read the
    /// community open. Closing requires an owner.
    /// The locked row's host must equal `expected_host`.
    ///
    /// Scope: [`Scope::Home`].
    pub async fn set_community_require_relay_membership(
        &self,
        scope: Scope,
        expected_host: &str,
        desired: bool,
    ) -> Result<MembershipPolicyOutcome> {
        // Refuse a wrong scope before taking a connection.
        scope.home_key()?;
        let connection = crate::observability::acquire_writer(
            &self.pool,
            crate::observability::WriterOperation::Authorization,
        )
        .await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        crate::store::operator_commands::require_single_signer(&mut tx).await?;
        let outcome = self
            .set_community_require_relay_membership_in_transaction(
                &mut tx,
                scope,
                expected_host,
                desired,
            )
            .await?;
        if matches!(outcome, MembershipPolicyOutcome::Applied { .. }) {
            tx.commit().await?;
        }
        Ok(outcome)
    }

    /// [`Self::set_community_require_relay_membership`] on `tx`, which the
    /// caller commits (with an operator command's receipt).
    pub async fn set_community_require_relay_membership_in_transaction(
        &self,
        tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
        scope: Scope,
        expected_host: &str,
        desired: bool,
    ) -> Result<MembershipPolicyOutcome> {
        let community = scope.home_key()?;
        let community_id = *community.as_uuid();
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut **tx)
            .await?;
        crate::deletion::lock_community_deletion_shared(tx, community).await?;
        if desired {
            // Closing withdraws Git authority that rested on open admission:
            // take the Git community fence alone, as member removal does,
            // so no Git decision that read the community open is in flight.
            // Lands wait out the drain below.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(crate::governance::community_fence_key(community))
                .execute(&mut **tx)
                .await?;
        }
        let Some(row) = sqlx::query(
            "SELECT host, archived_at IS NULL AND deleted_at IS NULL
            AND deletion_state = 'active' AS active, requires_nip_fi, policy_generation,
            require_relay_membership FROM communities WHERE id = $1 FOR NO KEY UPDATE",
        )
        .bind(community_id)
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(MembershipPolicyOutcome::Refused("community_not_found"));
        };
        if row.try_get::<String, _>("host")? != expected_host {
            return Ok(MembershipPolicyOutcome::Refused("host_conflict"));
        }
        if !row.try_get::<bool, _>("active")? {
            return Ok(MembershipPolicyOutcome::Refused("lifecycle_conflict"));
        }
        let previous: bool = row.try_get("require_relay_membership")?;
        let old_generation: i64 = row.try_get("policy_generation")?;
        let mut policy = CommunityAuthPolicy {
            community_id,
            requires_nip_fi: row.try_get("requires_nip_fi")?,
            policy_generation: old_generation,
            require_relay_membership: previous,
        };
        if previous == desired {
            return Ok(MembershipPolicyOutcome::Applied { previous, policy });
        }
        if old_generation == i64::MAX {
            return Ok(MembershipPolicyOutcome::Refused(
                "policy_generation_exhausted",
            ));
        }
        if desired {
            let has_owner: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM relay_members
                WHERE community_id = $1 AND role = 'owner')",
            )
            .bind(community_id)
            .fetch_one(&mut **tx)
            .await?;
            if !has_owner {
                return Ok(MembershipPolicyOutcome::Refused("owner_required"));
            }
        }
        // Lock order matches the NIP-FI policy write: deletion-shared,
        // community row, host lease.
        let lease_host = buzz_core::tenant::normalize_host(&row.try_get::<String, _>("host")?);
        sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
            .bind(POLICY_LEASE_NAMESPACE)
            .bind(&lease_host)
            .execute(&mut **tx)
            .await?;
        if desired {
            tokio::time::sleep(POLICY_LEASE_DRAIN).await;
        }
        self.deletion_store()
            .guard_transaction(tx, community)
            .await?;
        policy.policy_generation = old_generation + 1;
        policy.require_relay_membership = desired;
        sqlx::query(
            "UPDATE communities SET policy_generation = $2, require_relay_membership = $3 \
             WHERE id = $1 AND deletion_state = 'active'",
        )
        .bind(community_id)
        .bind(policy.policy_generation)
        .bind(desired)
        .execute(&mut **tx)
        .await?;
        Ok(MembershipPolicyOutcome::Applied { previous, policy })
    }
}
