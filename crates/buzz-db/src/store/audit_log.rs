//! Storage for the per-community hash-chain audit log (`audit_log`).
//!
//! `buzz-audit` computes and checks the chain hashes. This module owns the
//! SQL: community write admission, the per-community chain lock, the head
//! read, the insert, and the range reads.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use buzz_core::CommunityId;

use crate::{Db, DbConfig, DbError, DbPoolRole, DbPoolStats, Result};

/// Per-community audit-chain advisory lock key. Admission takes the community
/// deletion lock first; this key then serializes appends within that community.
const AUDIT_LOCK_NAMESPACE: &str = "buzz_audit:";

/// One `audit_log` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogRow {
    /// Community whose chain holds the row.
    pub community_id: Uuid,
    /// Sequence number, monotonic within `community_id` (starts at 1).
    pub seq: i64,
    /// Hash encoding version.
    pub hash_version: i16,
    /// The row's hash.
    pub hash: Vec<u8>,
    /// The previous row's hash, or `None` for a community's first row.
    pub prev_hash: Option<Vec<u8>>,
    /// The action name.
    pub action: String,
    /// Raw bytes of the actor's pubkey, if any.
    pub actor_pubkey: Option<Vec<u8>>,
    /// Identifier of the object acted upon, if any.
    pub object_id: Option<String>,
    /// JSON context.
    pub detail: serde_json::Value,
    /// When the row was recorded.
    pub created_at: DateTime<Utc>,
}

/// The newest row of one community's chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLogHead {
    /// The head row's sequence number.
    pub seq: i64,
    /// The head row's hash.
    pub hash: Vec<u8>,
}

/// Handle to the audit log, over its own writer pool.
///
/// The audit pool is separate from the serving writer pool, so a slow audit
/// append cannot take connections that event writes need.
#[derive(Debug, Clone)]
pub struct AuditLog {
    pool: PgPool,
}

impl AuditLog {
    /// Connect the audit pool: a small writer pool (5 connections, 1 kept
    /// open) with the [`DbPoolRole::Audit`] role. It gets the same session
    /// timeouts and isolation checks as every writer pool (see
    /// [`Db::connect_writer_pool`]). `config`'s reader URL and pool sizes are
    /// not used.
    pub async fn connect(config: &DbConfig) -> Result<Self> {
        let audit_config = DbConfig {
            read_database_url: None,
            max_connections: 5,
            min_connections: 1,
            writer_pool_role: DbPoolRole::Audit,
            ..config.clone()
        };
        Ok(Self {
            pool: Db::connect_writer_pool(&audit_config).await?,
        })
    }

    /// Create a handle over an existing pool. For tests.
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Pool utilisation, for the relay's pool metrics.
    pub fn pool_stats(&self) -> DbPoolStats {
        DbPoolStats::from_pool(&self.pool)
    }

    /// Append one row to `community`'s chain.
    ///
    /// In one transaction: admit the write to the community, take the
    /// community's chain lock, read the head, call `build` with it, and
    /// insert the row `build` returns. `build` must return a row for
    /// `community` with the next `seq`. Both locks are released on commit or
    /// rollback, including when the future is dropped.
    ///
    /// Admission refusal is [`DbError::AccessDenied`]. A lock or statement
    /// timeout surfaces as the database error, and nothing is written.
    pub async fn append<E>(
        &self,
        community: CommunityId,
        build: impl FnOnce(Option<AuditLogHead>) -> std::result::Result<AuditLogRow, E>,
    ) -> std::result::Result<AuditLogRow, E>
    where
        E: From<DbError>,
    {
        let mut tx = self.pool.begin().await.map_err(DbError::from)?;
        crate::deletion::guard_community_write(&mut tx, community).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{AUDIT_LOCK_NAMESPACE}{community}"))
            .execute(&mut *tx)
            .await
            .map_err(DbError::from)?;

        let head = sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT seq, hash FROM audit_log \
             WHERE community_id = $1 \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(community.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(DbError::from)?
        .map(|(seq, hash)| AuditLogHead { seq, hash });

        let row = build(head)?;
        if row.community_id != *community.as_uuid() {
            return Err(DbError::InvalidData(
                "audit row belongs to another community's chain".into(),
            )
            .into());
        }

        sqlx::query(
            "INSERT INTO audit_log \
                 (community_id, seq, hash, prev_hash, action, actor_pubkey, object_id, \
                  detail, created_at, hash_version) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(row.community_id)
        .bind(row.seq)
        .bind(&row.hash)
        .bind(row.prev_hash.as_deref())
        .bind(&row.action)
        .bind(row.actor_pubkey.as_deref())
        .bind(row.object_id.as_deref())
        .bind(&row.detail)
        .bind(row.created_at)
        .bind(row.hash_version)
        .execute(&mut *tx)
        .await
        .map_err(DbError::from)?;

        tx.commit().await.map_err(DbError::from)?;
        Ok(row)
    }

    /// Rows of `community`'s chain with `seq` in `[from_seq, to_seq]`, in
    /// `seq` order. Never returns another community's rows.
    pub async fn range(
        &self,
        community: CommunityId,
        from_seq: i64,
        to_seq: i64,
    ) -> Result<Vec<AuditLogRow>> {
        Ok(sqlx::query_as::<_, RowTuple>(
            "SELECT community_id, seq, hash_version, hash, prev_hash, action, actor_pubkey, \
                    object_id, detail, created_at \
             FROM audit_log \
             WHERE community_id = $1 AND seq BETWEEN $2 AND $3 \
             ORDER BY seq ASC",
        )
        .bind(community.as_uuid())
        .bind(from_seq)
        .bind(to_seq)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(AuditLogRow::from)
        .collect())
    }

    /// Up to `limit` rows of `community`'s chain from `from_seq`, in `seq`
    /// order. Never returns another community's rows.
    pub async fn page(
        &self,
        community: CommunityId,
        from_seq: i64,
        limit: i64,
    ) -> Result<Vec<AuditLogRow>> {
        Ok(sqlx::query_as::<_, RowTuple>(
            "SELECT community_id, seq, hash_version, hash, prev_hash, action, actor_pubkey, \
                    object_id, detail, created_at \
             FROM audit_log \
             WHERE community_id = $1 AND seq >= $2 \
             ORDER BY seq ASC \
             LIMIT $3",
        )
        .bind(community.as_uuid())
        .bind(from_seq)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(AuditLogRow::from)
        .collect())
    }
}

type RowTuple = (
    Uuid,
    i64,
    i16,
    Vec<u8>,
    Option<Vec<u8>>,
    String,
    Option<Vec<u8>>,
    Option<String>,
    serde_json::Value,
    DateTime<Utc>,
);

impl From<RowTuple> for AuditLogRow {
    fn from(
        (
            community_id,
            seq,
            hash_version,
            hash,
            prev_hash,
            action,
            actor_pubkey,
            object_id,
            detail,
            created_at,
        ): RowTuple,
    ) -> Self {
        Self {
            community_id,
            seq,
            hash_version,
            hash,
            prev_hash,
            action,
            actor_pubkey,
            object_id,
            detail,
            created_at,
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn audit_pool_installs_timeouts_and_bounds_advisory_lock_waits() {
        let audit = AuditLog::connect(&DbConfig {
            database_url: crate::test_support::database_url(),
            lock_timeout_ms: 500,
            idle_txn_timeout_ms: 60_000,
            statement_timeout_ms: 0,
            ..DbConfig::default()
        })
        .await
        .expect("connect audit pool");
        let pool = &audit.pool;
        assert_eq!(pool.options().get_max_connections(), 5);
        assert_eq!(pool.options().get_min_connections(), 1);

        let (lock, idle, statement, push): (String, String, String, String) = sqlx::query_as(
            "SELECT current_setting('lock_timeout'), \
                    current_setting('idle_in_transaction_session_timeout'), \
                    current_setting('statement_timeout'), \
                    current_setting('buzz.push_enabled')",
        )
        .fetch_one(pool)
        .await
        .expect("read effective audit pool GUCs");
        assert_eq!(lock, "500ms");
        assert_eq!(idle, "1min");
        assert_eq!(
            statement, "5min",
            "a disabled statement timeout installs the maximum"
        );
        assert_eq!(push, "off");

        let lock_key = i64::from_be_bytes(
            Uuid::new_v4().as_bytes()[..8]
                .try_into()
                .expect("eight UUID bytes"),
        );
        let mut holder = pool.acquire().await.expect("audit lock holder");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(lock_key)
            .execute(&mut *holder)
            .await
            .expect("hold audit advisory lock");

        let started = std::time::Instant::now();
        let mut waiter = pool.acquire().await.expect("audit lock waiter");
        let error = DbError::from(
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(lock_key)
                .execute(&mut *waiter)
                .await
                .expect_err("audit advisory-lock waiter must time out"),
        );
        assert!(error.is_lock_timeout(), "expected 55P03, got {error:?}");
        assert!(started.elapsed() < Duration::from_secs(5));

        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(lock_key)
            .execute(&mut *holder)
            .await
            .expect("release audit advisory lock");
    }
}
