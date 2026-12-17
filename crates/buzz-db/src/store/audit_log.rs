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

/// Why [`AuditLog::append`] or [`AuditLog::append_batch`] failed.
///
/// A failure before the commit rolls back and writes nothing. If the
/// connection fails during the commit itself, the error is [`Self::Db`] and
/// the rows may or may not have been written.
#[derive(Debug)]
pub enum AuditAppendError<E> {
    /// Community write admission failed. [`DbError::AccessDenied`] means the
    /// community refused the write; any other error came from the admission
    /// query itself (for example a lock or statement timeout).
    Admission(DbError),
    /// A chain query failed, or `build` returned a row that does not extend
    /// the locked head ([`DbError::InvalidData`]).
    Db(DbError),
    /// `build` failed.
    Build(E),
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
    /// `Db::connect_writer_pool`). `config`'s reader URL and pool sizes are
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
    #[cfg(any(test, feature = "test-support"))]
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
    /// insert the row `build` returns. The row must extend the head: same
    /// community, `seq` one past the head's (1 for an empty chain), and
    /// `prev_hash` equal to the head's hash (`None` for an empty chain).
    /// Both locks are released on commit or rollback, including when the
    /// future is dropped.
    pub async fn append<E>(
        &self,
        community: CommunityId,
        build: impl FnOnce(Option<AuditLogHead>) -> std::result::Result<AuditLogRow, E>,
    ) -> std::result::Result<AuditLogRow, AuditAppendError<E>> {
        let mut rows = self
            .append_batch(community, |head| build(head).map(|row| vec![row]))
            .await?;
        rows.pop().ok_or_else(|| {
            AuditAppendError::Db(DbError::InvalidData("audit append produced no row".into()))
        })
    }

    /// Append one or more contiguous rows to `community`'s chain in a single
    /// transaction.
    ///
    /// In one transaction: admit the write to the community, take the
    /// community's chain lock, read the head, call `build` with it, validate
    /// that every returned row belongs to `community` and extends the previous
    /// row's `(seq, hash)` starting from the locked head, and insert all rows
    /// in a single statement (bulk `UNNEST` for multi-row batches) before
    /// committing.
    ///
    /// If `build` returns an empty `Vec`, rolls back without writing and
    /// returns `Ok(Vec::new())`. Both locks are released on commit or rollback,
    /// including when the future is dropped.
    pub async fn append_batch<E>(
        &self,
        community: CommunityId,
        build: impl FnOnce(Option<AuditLogHead>) -> std::result::Result<Vec<AuditLogRow>, E>,
    ) -> std::result::Result<Vec<AuditLogRow>, AuditAppendError<E>> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AuditAppendError::Db(e.into()))?;
        crate::deletion::guard_community_write(&mut tx, community)
            .await
            .map_err(AuditAppendError::Admission)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("{AUDIT_LOCK_NAMESPACE}{community}"))
            .execute(&mut *tx)
            .await
            .map_err(|e| AuditAppendError::Db(e.into()))?;

        let head = sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT seq, hash FROM audit_log \
             WHERE community_id = $1 \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(community.as_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AuditAppendError::Db(e.into()))?
        .map(|(seq, hash)| AuditLogHead { seq, hash });

        let head_snapshot = head.clone();
        let rows = build(head).map_err(AuditAppendError::Build)?;
        if rows.is_empty() {
            tx.rollback()
                .await
                .map_err(|e| AuditAppendError::Db(e.into()))?;
            return Ok(rows);
        }

        validate_contiguous_chain(community, head_snapshot.as_ref(), &rows)
            .map_err(AuditAppendError::Db)?;

        if let [row] = rows.as_slice() {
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
            .map_err(|e| AuditAppendError::Db(e.into()))?;
        } else {
            let len = rows.len();
            let mut seqs = Vec::with_capacity(len);
            let mut hashes = Vec::with_capacity(len);
            let mut prev_hashes = Vec::with_capacity(len);
            let mut actions = Vec::with_capacity(len);
            let mut actor_pubkeys = Vec::with_capacity(len);
            let mut object_ids = Vec::with_capacity(len);
            let mut details = Vec::with_capacity(len);
            let mut created_ats = Vec::with_capacity(len);
            let mut hash_versions = Vec::with_capacity(len);

            for row in &rows {
                seqs.push(row.seq);
                hashes.push(row.hash.as_slice());
                prev_hashes.push(row.prev_hash.as_deref());
                actions.push(row.action.as_str());
                actor_pubkeys.push(row.actor_pubkey.as_deref());
                object_ids.push(row.object_id.as_deref());
                details.push(row.detail.clone());
                created_ats.push(row.created_at);
                hash_versions.push(row.hash_version);
            }

            sqlx::query(
                "INSERT INTO audit_log \
                     (community_id, seq, hash, prev_hash, action, actor_pubkey, object_id, \
                      detail, created_at, hash_version) \
                 SELECT $1, t.seq, t.hash, t.prev_hash, t.action, t.actor_pubkey, t.object_id, \
                        t.detail, t.created_at, t.hash_version \
                 FROM UNNEST( \
                     $2::bigint[], \
                     $3::bytea[], \
                     $4::bytea[], \
                     $5::text[], \
                     $6::bytea[], \
                     $7::text[], \
                     $8::jsonb[], \
                     $9::timestamptz[], \
                     $10::smallint[] \
                 ) AS t( \
                     seq, \
                     hash, \
                     prev_hash, \
                     action, \
                     actor_pubkey, \
                     object_id, \
                     detail, \
                     created_at, \
                     hash_version \
                 )",
            )
            .bind(community.as_uuid())
            .bind(&seqs)
            .bind(&hashes)
            .bind(&prev_hashes)
            .bind(&actions)
            .bind(&actor_pubkeys)
            .bind(&object_ids)
            .bind(&details)
            .bind(&created_ats)
            .bind(&hash_versions)
            .execute(&mut *tx)
            .await
            .map_err(|e| AuditAppendError::Db(e.into()))?;
        }

        tx.commit()
            .await
            .map_err(|e| AuditAppendError::Db(e.into()))?;
        Ok(rows)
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

fn validate_contiguous_chain(
    community: CommunityId,
    head: Option<&AuditLogHead>,
    rows: &[AuditLogRow],
) -> Result<()> {
    let mut expected_seq = match head {
        Some(head) => head
            .seq
            .checked_add(1)
            .ok_or_else(|| DbError::InvalidData("audit sequence number overflow".into()))?,
        None => 1,
    };
    let mut expected_prev = head.map(|head| head.hash.as_slice());

    for row in rows {
        if row.community_id != *community.as_uuid() {
            return Err(DbError::InvalidData(
                "audit row belongs to another community's chain".into(),
            ));
        }
        if row.seq != expected_seq || row.prev_hash.as_deref() != expected_prev {
            return Err(DbError::InvalidData(
                "audit row does not extend the chain head".into(),
            ));
        }
        expected_seq = expected_seq
            .checked_add(1)
            .ok_or_else(|| DbError::InvalidData("audit sequence number overflow".into()))?;
        expected_prev = Some(row.hash.as_slice());
    }
    Ok(())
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
mod tests {
    use super::*;

    fn row(community: Uuid, seq: i64, prev_hash: Option<Vec<u8>>) -> AuditLogRow {
        AuditLogRow {
            community_id: community,
            seq,
            hash_version: 2,
            hash: vec![seq as u8; 32],
            prev_hash,
            action: "event_created".into(),
            actor_pubkey: None,
            object_id: None,
            detail: serde_json::json!({}),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn validate_contiguous_chain_accepts_empty_singleton_and_multi_row_batches() {
        let id = Uuid::new_v4();
        let community = CommunityId::from_uuid(id);

        assert!(validate_contiguous_chain(community, None, &[]).is_ok());

        let r1 = row(id, 1, None);
        assert!(validate_contiguous_chain(community, None, std::slice::from_ref(&r1)).is_ok());

        let r2 = row(id, 2, Some(r1.hash.clone()));
        let r3 = row(id, 3, Some(r2.hash.clone()));
        assert!(
            validate_contiguous_chain(community, None, &[r1.clone(), r2.clone(), r3.clone()])
                .is_ok()
        );

        let head = AuditLogHead {
            seq: 1,
            hash: r1.hash,
        };
        assert!(validate_contiguous_chain(community, Some(&head), &[r2, r3]).is_ok());
    }

    #[test]
    fn validate_contiguous_chain_rejects_broken_links_and_wrong_community() {
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let community = CommunityId::from_uuid(id);

        let r1 = row(id, 1, None);
        let r2 = row(id, 2, Some(r1.hash.clone()));

        // Wrong community on second row.
        let bad_community = row(other, 2, Some(r1.hash.clone()));
        assert!(matches!(
            validate_contiguous_chain(community, None, &[r1.clone(), bad_community]),
            Err(DbError::InvalidData(_))
        ));

        // Skipped seq inside batch.
        let skipped = row(id, 3, Some(r1.hash.clone()));
        assert!(matches!(
            validate_contiguous_chain(community, None, &[r1.clone(), skipped]),
            Err(DbError::InvalidData(_))
        ));

        // Wrong prev_hash on third row.
        let broken_link = row(id, 3, Some(vec![0xff; 32]));
        assert!(matches!(
            validate_contiguous_chain(community, None, &[r1, r2, broken_link]),
            Err(DbError::InvalidData(_))
        ));
    }
}

#[cfg(test)]
mod postgres_tests {
    use std::time::Duration;

    use super::*;

    fn row(community: Uuid, seq: i64, prev_hash: Option<Vec<u8>>) -> AuditLogRow {
        AuditLogRow {
            community_id: community,
            seq,
            hash_version: 1,
            hash: vec![seq as u8; 32],
            prev_hash,
            action: "event_created".into(),
            actor_pubkey: None,
            object_id: None,
            detail: serde_json::json!({}),
            created_at: Utc::now(),
        }
    }

    /// `append` refuses a row that does not extend the locked head, and
    /// writes nothing for it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn append_rejects_rows_that_do_not_extend_the_head() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect test database");
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("audit-{id}.example"))
            .execute(&pool)
            .await
            .expect("create community");
        let community = CommunityId::from_uuid(id);
        let log = AuditLog::from_pool(pool);

        let first = row(id, 1, None);
        let genesis_hash = first.hash.clone();
        log.append(community, |head| {
            assert_eq!(head, None);
            Ok::<_, DbError>(first)
        })
        .await
        .expect("append the first row");

        let bad_rows = [
            ("skipped seq", row(id, 3, Some(genesis_hash.clone()))),
            ("repeated seq", row(id, 1, Some(genesis_hash.clone()))),
            ("wrong prev_hash", row(id, 2, Some(vec![0xee; 32]))),
            ("missing prev_hash", row(id, 2, None)),
        ];
        for (case, bad) in bad_rows {
            let error = log
                .append(community, |_| Ok::<_, DbError>(bad))
                .await
                .expect_err(case);
            assert!(
                matches!(error, AuditAppendError::Db(DbError::InvalidData(_))),
                "{case}: {error:?}"
            );
        }

        let rows = log.range(community, 1, i64::MAX).await.expect("read chain");
        assert_eq!(rows.len(), 1, "a rejected row must not be written");
        log.append(community, |head| {
            let head = head.expect("chain head");
            assert_eq!((head.seq, &head.hash), (1, &genesis_hash));
            Ok::<_, DbError>(row(id, 2, Some(head.hash)))
        })
        .await
        .expect("the next row still extends the chain");
    }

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

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn append_batch_inserts_contiguous_rows_and_rolls_back_invalid_batches() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect test database");
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("audit-batch-{id}.example"))
            .execute(&pool)
            .await
            .expect("create community");
        let community = CommunityId::from_uuid(id);
        let log = AuditLog::from_pool(pool);

        // Empty batch writes nothing.
        let empty = log
            .append_batch(community, |head| {
                assert_eq!(head, None);
                Ok::<_, DbError>(Vec::new())
            })
            .await
            .expect("empty batch succeeds");
        assert!(empty.is_empty());
        assert!(log.range(community, 1, i64::MAX).await.unwrap().is_empty());

        // Multi-row batch from genesis with mixed nullable fields.
        let mut r1 = row(id, 1, None);
        r1.actor_pubkey = Some(vec![0x11; 32]);
        r1.object_id = Some("obj-1".into());
        r1.detail = serde_json::json!({"index": 1, "nested": {"ok": true}});

        let mut r2 = row(id, 2, Some(r1.hash.clone()));
        r2.actor_pubkey = None;
        r2.object_id = None;
        r2.detail = serde_json::json!({});

        let mut r3 = row(id, 3, Some(r2.hash.clone()));
        r3.actor_pubkey = Some(vec![0x33; 32]);
        r3.object_id = Some("obj-3".into());
        r3.detail = serde_json::json!({"index": 3});

        let expected_hash_3 = r3.hash.clone();
        let written = log
            .append_batch(community, |head| {
                assert_eq!(head, None);
                Ok::<_, DbError>(vec![r1, r2, r3])
            })
            .await
            .expect("genesis batch appends");
        assert_eq!(written.len(), 3);

        // Batch with a broken link in the middle rolls back completely.
        let err = log
            .append_batch(community, |head| {
                let head = head.expect("head after genesis batch");
                assert_eq!((head.seq, &head.hash), (3, &expected_hash_3));
                let ok_row = row(id, 4, Some(head.hash));
                let bad_row = row(id, 5, Some(vec![0xee; 32]));
                Ok::<_, DbError>(vec![ok_row, bad_row])
            })
            .await
            .expect_err("broken batch must fail");
        assert!(matches!(err, AuditAppendError::Db(DbError::InvalidData(_))));

        // Verify none of the rejected batch's rows were persisted.
        let stored = log.range(community, 1, i64::MAX).await.expect("read chain");
        assert_eq!(stored.len(), 3);
        assert_eq!(stored[0].actor_pubkey.as_deref(), Some(&[0x11; 32][..]));
        assert_eq!(stored[0].object_id.as_deref(), Some("obj-1"));
        assert_eq!(stored[1].actor_pubkey, None);
        assert_eq!(stored[1].object_id, None);
        assert_eq!(stored[2].seq, 3);
    }
}
