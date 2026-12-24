//! Durable handoff for isolated media-storage accounting, and the object-store
//! taxonomy sweep record, on the control-plane store ([`crate::ControlPlane`]).
//!
//! The worker's leader lock is not a control-plane method: it is a session
//! advisory lock on a dedicated connection, like
//! [`crate::leader_lock::SessionLeader`], so [`Db::try_lock_storage_accounting`]
//! stays on [`Db`]. The leader writes the snapshot through that same session.

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{postgres::PgConnection, Connection};
use uuid::Uuid;

use crate::{observability, ControlPlane, Db, DbError, Result};

/// Deployment-global advisory lock for the run-once storage worker.
pub const STORAGE_ACCOUNTING_LOCK_KEY: i64 = 0x4255_5a5a_5354_4f52;

/// Owns the detached PostgreSQL session that excludes overlapping workers.
pub struct StorageAccountingLeader {
    connection: PgConnection,
}

/// A community that storage-usage delivery reports on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageUsageCommunity {
    /// The community UUID used by the snapshot's per-community map.
    pub id: Uuid,
    /// The canonical host stored on the community row.
    pub host: String,
    /// Whether the community is serving: not archived and not being deleted.
    pub active: bool,
}

/// The newest complete snapshot stored by the worker.
#[derive(Debug, Clone)]
pub struct StoredStorageSnapshot {
    /// Serialized `buzz_media::BucketSnapshot`.
    pub snapshot: serde_json::Value,
    /// Database commit time for freshness reporting.
    pub completed_at: DateTime<Utc>,
    /// Wall-clock duration of the successful S3 fold.
    pub duration_ms: i64,
    /// Object ceiling configured for that run.
    pub max_objects: i64,
    /// Image or source revision supplied by the worker.
    pub code_sha: String,
}

/// One durable fleet-wide object-store taxonomy sweep record.
#[derive(Debug, Clone, Serialize)]
pub struct TaxonomySweep {
    /// Sweep identity.
    pub id: Uuid,
    /// Listing start time.
    pub started_at: DateTime<Utc>,
    /// Record time.
    pub completed_at: DateTime<Utc>,
    /// Total objects listed.
    pub listed_objects: i64,
    /// Exact count of keys outside the known writer taxonomy.
    pub unknown_object_count: i64,
    /// Bounded sample of unknown keys.
    pub unknown_key_sample: Vec<String>,
    /// Fleet object cap the sweep ran under.
    pub object_cap: i64,
}

type TaxonomySweepRow = (
    Uuid,
    DateTime<Utc>,
    DateTime<Utc>,
    i64,
    i64,
    sqlx::types::Json<Vec<String>>,
    i64,
);

impl StorageAccountingLeader {
    /// Atomically replace the singleton through the lock-owning session.
    #[datastore_span(name = "save_storage_accounting_snapshot", system = "postgresql")]
    pub async fn save_snapshot(
        &mut self,
        snapshot: &serde_json::Value,
        duration_ms: i64,
        max_objects: i64,
        code_sha: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO storage_accounting_snapshots \
             (singleton, snapshot, completed_at, duration_ms, max_objects, code_sha) \
             VALUES (TRUE, $1, transaction_timestamp(), $2, $3, $4) \
             ON CONFLICT (singleton) DO UPDATE SET \
               snapshot = EXCLUDED.snapshot, \
               completed_at = EXCLUDED.completed_at, \
               duration_ms = EXCLUDED.duration_ms, \
               max_objects = EXCLUDED.max_objects, \
               code_sha = EXCLUDED.code_sha",
        )
        .bind(snapshot)
        .bind(duration_ms)
        .bind(max_objects)
        .bind(code_sha)
        .execute(&mut self.connection)
        .await?;
        Ok(())
    }

    /// Unlock the lease on its own session, then close that session.
    ///
    /// Dropping the leader frees the lease only once PostgreSQL notices the
    /// closed socket and ends the old backend, which can lag on a loaded
    /// server. When this returns `Ok`, the unlock has run on the lease's own
    /// session, so the lease is already free for a successor's
    /// [`Db::try_lock_storage_accounting`], even if the close then failed.
    /// An error means the unlock failed or this session no longer held the
    /// lease.
    #[datastore_span(name = "release_storage_accounting", system = "postgresql")]
    pub async fn release(mut self) -> Result<()> {
        let unlocked = sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
            .bind(STORAGE_ACCOUNTING_LOCK_KEY)
            .fetch_one(&mut self.connection)
            .await;
        let _ = self.connection.close().await;
        if unlocked? {
            Ok(())
        } else {
            Err(DbError::InvalidData(
                "storage-accounting session did not hold its lease".into(),
            ))
        }
    }
}

impl Db {
    /// Try to acquire the deployment-global storage-worker lease.
    #[datastore_span(name = "try_lock_storage_accounting", system = "postgresql")]
    pub async fn try_lock_storage_accounting(&self) -> Result<Option<StorageAccountingLeader>> {
        let mut connection = observability::acquire_writer_with_legacy_metrics(
            &self.pool,
            observability::WriterOperation::Maintenance,
        )
        .await?;
        let acquired = sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
            .bind(STORAGE_ACCOUNTING_LOCK_KEY)
            .fetch_one(&mut *connection)
            .await?;
        Ok(acquired.then(|| StorageAccountingLeader {
            connection: connection.detach(),
        }))
    }
}

impl ControlPlane {
    /// Load the newest complete worker snapshot from the writer.
    #[datastore_span(name = "load_storage_accounting_snapshot", system = "postgresql")]
    pub async fn load_storage_accounting_snapshot(&self) -> Result<Option<StoredStorageSnapshot>> {
        let mut connection =
            observability::acquire_writer(&self.pool, observability::WriterOperation::Maintenance)
                .await?;
        let row = sqlx::query_as::<_, (serde_json::Value, DateTime<Utc>, i64, i64, String)>(
            "SELECT snapshot, completed_at, duration_ms, max_objects, code_sha \
             FROM storage_accounting_snapshots WHERE singleton = TRUE",
        )
        .fetch_optional(&mut *connection)
        .await?;
        Ok(row.map(
            |(snapshot, completed_at, duration_ms, max_objects, code_sha)| StoredStorageSnapshot {
                snapshot,
                completed_at,
                duration_ms,
                max_objects,
                code_sha,
            },
        ))
    }

    /// Load only the newest snapshot's commit time, so a poller can detect a
    /// new snapshot without decoding the full per-community payload.
    #[datastore_span(name = "load_storage_accounting_completed_at", system = "postgresql")]
    pub async fn load_storage_accounting_completed_at(&self) -> Result<Option<DateTime<Utc>>> {
        let mut connection =
            observability::acquire_writer(&self.pool, observability::WriterOperation::Maintenance)
                .await?;
        Ok(sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT completed_at FROM storage_accounting_snapshots WHERE singleton = TRUE",
        )
        .fetch_optional(&mut *connection)
        .await?)
    }

    /// List every community with its host and whether it is still serving.
    #[datastore_span(name = "storage_usage_communities", system = "postgresql")]
    pub async fn storage_usage_communities(&self) -> Result<Vec<StorageUsageCommunity>> {
        let mut connection =
            observability::acquire_writer(&self.pool, observability::WriterOperation::Maintenance)
                .await?;
        let rows = sqlx::query_as::<_, (Uuid, String, bool)>(
            "SELECT id, host, \
               (archived_at IS NULL AND deleted_at IS NULL AND deletion_state = 'active') \
             FROM communities",
        )
        .fetch_all(&mut *connection)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, host, active)| StorageUsageCommunity { id, host, active })
            .collect())
    }

    /// Record one completed fleet-wide taxonomy sweep.
    pub async fn record_taxonomy_sweep(
        &self,
        started_at: DateTime<Utc>,
        listed_objects: u64,
        unknown_object_count: u64,
        unknown_key_sample: &[String],
        object_cap: u64,
    ) -> Result<TaxonomySweep> {
        let listed = i64::try_from(listed_objects)
            .map_err(|_| DbError::DeletionSafety("sweep object count overflow".to_string()))?;
        let unknown = i64::try_from(unknown_object_count)
            .map_err(|_| DbError::DeletionSafety("sweep unknown count overflow".to_string()))?;
        let cap = i64::try_from(object_cap)
            .map_err(|_| DbError::DeletionSafety("sweep object cap overflow".to_string()))?;
        // Completion is authoritative database time. Small positive sweeper
        // skew is clamped at that boundary; materially future starts are rejected.
        let row: Option<(Uuid, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "INSERT INTO storage_taxonomy_sweeps \
             (started_at, completed_at, listed_objects, unknown_object_count, \
              unknown_key_sample, object_cap) \
             SELECT LEAST($1, db_now), db_now, $2, $3, $4, $5 \
             FROM (SELECT clock_timestamp() AS db_now) clock \
             WHERE $1 <= db_now + interval '5 minutes' \
             RETURNING id, started_at, completed_at",
        )
        .bind(started_at)
        .bind(listed)
        .bind(unknown)
        .bind(sqlx::types::Json(unknown_key_sample))
        .bind(cap)
        .fetch_optional(&self.pool)
        .await?;
        let (id, started_at, completed_at) = row.ok_or_else(|| {
            DbError::DeletionSafety(
                "taxonomy sweep start time is more than five minutes in the future".to_string(),
            )
        })?;
        Ok(TaxonomySweep {
            id,
            started_at,
            completed_at,
            listed_objects: listed,
            unknown_object_count: unknown,
            unknown_key_sample: unknown_key_sample.to_vec(),
            object_cap: cap,
        })
    }

    /// Return the most recently completed taxonomy sweep, if any.
    pub async fn latest_taxonomy_sweep(&self) -> Result<Option<TaxonomySweep>> {
        let row: Option<TaxonomySweepRow> = sqlx::query_as(
            "SELECT id, started_at, completed_at, listed_objects, unknown_object_count, \
                    unknown_key_sample, object_cap \
             FROM storage_taxonomy_sweeps ORDER BY completed_at DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(id, started_at, completed_at, listed, unknown, sample, cap)| TaxonomySweep {
                id,
                started_at,
                completed_at,
                listed_objects: listed,
                unknown_object_count: unknown,
                unknown_key_sample: sample.0,
                object_cap: cap,
            },
        ))
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn complete_snapshot_replaces_atomically_and_worker_lock_excludes_overlap() {
        let (pool, _scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), "storage_accounting").await;
        let first = Db::from_pool(pool.clone());
        let second = Db::from_pool(pool.clone());

        let mut leader = first
            .try_lock_storage_accounting()
            .await
            .expect("first lock")
            .expect("first worker owns lock");
        assert!(
            second
                .try_lock_storage_accounting()
                .await
                .expect("second lock")
                .is_none(),
            "overlapping worker must not start"
        );

        leader
            .save_snapshot(&serde_json::json!({"version": 1}), 10, 100, "a")
            .await
            .expect("save first snapshot");
        leader
            .save_snapshot(&serde_json::json!({"version": 2}), 20, 200, "b")
            .await
            .expect("replace snapshot");
        let stored = second
            .control_plane()
            .load_storage_accounting_snapshot()
            .await
            .expect("load snapshot")
            .expect("snapshot exists");
        assert_eq!(stored.snapshot, serde_json::json!({"version": 2}));
        assert_eq!(stored.duration_ms, 20);
        assert_eq!(stored.max_objects, 200);
        assert_eq!(stored.code_sha, "b");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn lost_lock_session_cannot_overwrite_successor_snapshot() {
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&crate::test_support::database_url())
            .await
            .expect("connect admin");
        let (pool, _scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), "storage_accounting").await;
        let first = Db::from_pool(pool.clone());
        let second = Db::from_pool(pool.clone());

        let mut stale_leader = first
            .try_lock_storage_accounting()
            .await
            .expect("first lock")
            .expect("first worker owns lock");
        let stale_backend_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
            .fetch_one(&mut stale_leader.connection)
            .await
            .expect("load first worker backend pid");
        let terminated = sqlx::query_scalar::<_, bool>("SELECT pg_terminate_backend($1)")
            .bind(stale_backend_pid)
            .fetch_one(&admin)
            .await
            .expect("terminate first worker backend");
        assert!(terminated, "first worker backend must terminate");

        let mut fresh_leader = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(leader) = second
                    .try_lock_storage_accounting()
                    .await
                    .expect("successor lock attempt")
                {
                    break leader;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("successor acquires released lock");

        fresh_leader
            .save_snapshot(&serde_json::json!({"worker": "fresh"}), 20, 200, "b")
            .await
            .expect("successor publishes fresh snapshot");
        stale_leader
            .save_snapshot(&serde_json::json!({"worker": "stale"}), 30, 100, "a")
            .await
            .expect_err("worker that lost its lock session cannot publish");

        let stored = second
            .control_plane()
            .load_storage_accounting_snapshot()
            .await
            .expect("load snapshot")
            .expect("snapshot exists");
        assert_eq!(stored.snapshot, serde_json::json!({"worker": "fresh"}));
        assert_eq!(stored.duration_ms, 20);
        assert_eq!(stored.max_objects, 200);
        assert_eq!(stored.code_sha, "b");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn released_lease_admits_successor_before_old_session_exits() {
        let (pool, _scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), "storage_accounting").await;
        let db = Db::from_pool(pool.clone());

        let mut leader = db
            .try_lock_storage_accounting()
            .await
            .expect("first lock")
            .expect("first worker owns lock");
        // A closing backend drops its temp tables before it frees session
        // locks. Locking the leader's temp table keeps that backend alive
        // after release, so only an explicit unlock can admit a successor.
        sqlx::query("CREATE TEMP TABLE exit_fence ()")
            .execute(&mut leader.connection)
            .await
            .expect("create leader temp table");
        let (temp_schema, leader_pid) = sqlx::query_as::<_, (String, i32)>(
            "SELECT pg_my_temp_schema()::regnamespace::text, pg_backend_pid()",
        )
        .fetch_one(&mut leader.connection)
        .await
        .expect("load leader session");
        let mut exit_fence = pool.begin().await.expect("begin exit fence");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {temp_schema}.exit_fence IN ACCESS SHARE MODE"
        )))
        .execute(&mut *exit_fence)
        .await
        .expect("hold the leader's temp-table cleanup");

        leader.release().await.expect("release lease");
        let mut successor = db
            .try_lock_storage_accounting()
            .await
            .expect("successor lock attempt")
            .expect("a released lease must admit a successor at once");
        let leader_alive = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
        )
        .bind(leader_pid)
        .fetch_one(&pool)
        .await
        .expect("load leader backend");
        assert!(leader_alive, "the old backend must not have exited yet");
        exit_fence
            .rollback()
            .await
            .expect("let the old backend exit");

        // A session that no longer holds the lease must not report it freed.
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(STORAGE_ACCOUNTING_LOCK_KEY)
            .execute(&mut successor.connection)
            .await
            .expect("unlock out from under the successor");
        successor
            .release()
            .await
            .expect_err("releasing a lease the session lost must fail");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn usage_delivery_reads_snapshot_time_and_community_states() {
        let (pool, _scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), "storage_accounting").await;
        let db = Db::from_pool(pool.clone());

        assert_eq!(
            db.control_plane()
                .load_storage_accounting_completed_at()
                .await
                .expect("load absent completed_at"),
            None
        );
        let mut leader = db
            .try_lock_storage_accounting()
            .await
            .expect("lock")
            .expect("worker owns lock");
        leader
            .save_snapshot(&serde_json::json!({"version": 1}), 10, 100, "a")
            .await
            .expect("save snapshot");
        let stored = db
            .control_plane()
            .load_storage_accounting_snapshot()
            .await
            .expect("load snapshot")
            .expect("snapshot exists");
        assert_eq!(
            db.control_plane()
                .load_storage_accounting_completed_at()
                .await
                .expect("load completed_at"),
            Some(stored.completed_at)
        );

        let mut expected = Vec::new();
        for (host, archived, state, active) in [
            ("active.example", false, "active", true),
            ("archived.example", true, "active", false),
            ("quiescing.example", false, "quiescing", false),
            ("tombstone.example", false, "tombstone", false),
        ] {
            let id = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO communities (host, archived_at, deletion_state) \
                 VALUES ($1, CASE WHEN $2 THEN now() END, $3) RETURNING id",
            )
            .bind(host)
            .bind(archived)
            .bind(state)
            .fetch_one(&pool)
            .await
            .expect("insert community");
            expected.push(StorageUsageCommunity {
                id,
                host: host.to_string(),
                active,
            });
        }
        let mut communities = db
            .control_plane()
            .storage_usage_communities()
            .await
            .expect("list communities");
        communities.retain(|community| expected.iter().any(|e| e.id == community.id));
        communities.sort_by(|a, b| a.host.cmp(&b.host));
        expected.sort_by(|a, b| a.host.cmp(&b.host));
        assert_eq!(communities, expected);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn taxonomy_sweep_uses_database_completion_order() {
        let (pool, _scratch) =
            ScratchDb::migrated(&crate::test_support::database_url(), "storage_taxonomy").await;
        let db = Db::from_pool(pool);
        // The deletion tooling reaches the same table through its store.
        let deletion_plane = db.deletion_store().control_plane();
        assert!(db
            .control_plane()
            .latest_taxonomy_sweep()
            .await
            .expect("latest sweep on an empty table")
            .is_none());

        deletion_plane
            .record_taxonomy_sweep(Utc::now() + chrono::Duration::minutes(1), 1, 0, &[], 100)
            .await
            .expect("record skewed clean sweep");
        let dirty = db
            .control_plane()
            .record_taxonomy_sweep(Utc::now(), 1, 1, &["unknown".to_string()], 100)
            .await
            .expect("record later dirty sweep");
        deletion_plane
            .record_taxonomy_sweep(Utc::now() + chrono::Duration::minutes(10), 1, 0, &[], 100)
            .await
            .expect_err("a start time past the skew bound is rejected");

        let latest = deletion_plane
            .latest_taxonomy_sweep()
            .await
            .expect("latest sweep")
            .expect("a sweep exists");
        assert_eq!(latest.id, dirty.id);
        assert_eq!(latest.unknown_key_sample, vec!["unknown".to_string()]);
    }
}
