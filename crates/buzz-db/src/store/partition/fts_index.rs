use std::time::{Duration, Instant};

use buzz_datastore_tracing::datastore_span;
use serde::Serialize;
use sqlx::{postgres::types::Oid, PgConnection, Row};

use super::maintenance::MAINTENANCE_LOCK_NAMESPACE;
use super::qualified_relation_name;
use crate::{
    error::{DbError, Result},
    store::{search_backfill, search_index, search_outbox},
    Db,
};

/// Canonical PostgreSQL full-text search index name on `events`.
pub const EVENTS_FTS_INDEX_NAME: &str = "idx_events_search_tsv";

const EVENTS_TABLE_NAME: &str = "events";
const MIN_LOCK_TIMEOUT_SECS: u64 = 1;
const MAX_LOCK_TIMEOUT_SECS: u64 = 30;
const MIN_STATEMENT_TIMEOUT_SECS: u64 = 1;
const MAX_RETIRE_STATEMENT_TIMEOUT_SECS: u64 = 300;
const MAX_RESTORE_STATEMENT_TIMEOUT_SECS: u64 = 3600;
const MAX_RETIRE_OUTBOX_LAG: Duration = Duration::from_secs(60);

/// Status of one physical leaf index belonging to `idx_events_search_tsv`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostgresFtsIndexLeaf {
    /// Schema containing the leaf index and table.
    pub schema_name: String,
    /// Leaf index name.
    pub index_name: String,
    /// Partition table name (or `events` when standalone).
    pub table_name: String,
    /// Main-fork relation size in bytes.
    pub size_bytes: i64,
    /// Whether the leaf index is valid, ready, and live.
    pub valid: bool,
}

/// Live catalog status of `idx_events_search_tsv` on `events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostgresFtsIndexStatus {
    /// Schema in which `events` and its index were resolved.
    pub schema_name: String,
    /// Whether `idx_events_search_tsv` exists on `events`.
    pub parent_present: bool,
    /// Whether the parent index is valid, ready, and live.
    pub parent_valid: bool,
    /// `"partitioned"` (`relkind = 'I'`), `"standalone"` (`relkind = 'i'`), or `None`.
    pub parent_kind: Option<String>,
    /// Number of physical leaf indexes attached to `idx_events_search_tsv`.
    pub leaf_count: usize,
    /// Combined main-fork size in bytes across all leaf indexes.
    pub total_size_bytes: i64,
    /// Per-leaf catalog details, ordered by schema and index name.
    pub leaves: Vec<PostgresFtsIndexLeaf>,
}

impl PostgresFtsIndexStatus {
    /// Whether `idx_events_search_tsv` is present, valid, and usable for Postgres FTS.
    pub fn is_ready(&self) -> bool {
        self.parent_present && self.parent_valid && self.leaves.iter().all(|leaf| leaf.valid)
    }
}

/// Options for retiring `idx_events_search_tsv`.
#[derive(Debug, Clone)]
pub struct RetirePostgresFtsOptions {
    /// Inspect preconditions and index sizes without dropping anything.
    pub dry_run: bool,
    /// Bypass the OpenSearch active-generation and backfill-complete guard.
    pub skip_opensearch_check: bool,
    /// Bounded `lock_timeout` in seconds (`1..=30`).
    pub lock_timeout_secs: u64,
    /// Bounded `statement_timeout` in seconds (`1..=300`).
    pub statement_timeout_secs: u64,
}

impl Default for RetirePostgresFtsOptions {
    fn default() -> Self {
        Self {
            dry_run: true,
            skip_opensearch_check: false,
            lock_timeout_secs: 2,
            statement_timeout_secs: 30,
        }
    }
}

/// Result of a `retire_postgres_fts_index` run.
#[derive(Debug, Clone, Serialize)]
pub struct RetirePostgresFtsReport {
    /// Whether this was a non-mutating dry run.
    pub dry_run: bool,
    /// True when `idx_events_search_tsv` was already absent before the run.
    pub already_retired: bool,
    /// True when this run dropped `idx_events_search_tsv`.
    pub dropped: bool,
    /// Whether the OpenSearch active-generation and backfill precondition ran.
    pub opensearch_checked: bool,
    /// Active OpenSearch generation verified during precondition checks, if any.
    pub active_generation: Option<i64>,
    /// Total bytes occupied by `idx_events_search_tsv` leaves before the drop.
    pub reclaimed_bytes_estimate: i64,
    /// Index status before the operation.
    pub before: PostgresFtsIndexStatus,
    /// Index status after the operation.
    pub after: PostgresFtsIndexStatus,
    /// Total wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

/// Options for restoring `idx_events_search_tsv` online.
#[derive(Debug, Clone)]
pub struct RestorePostgresFtsOptions {
    /// Inspect missing partition indexes without building or attaching anything.
    pub dry_run: bool,
    /// Bounded `lock_timeout` in seconds (`1..=30`) for `ON ONLY` and `ATTACH PARTITION`.
    pub lock_timeout_secs: u64,
    /// Bounded `statement_timeout` in seconds (`1..=3600`) for per-partition concurrent builds.
    pub statement_timeout_secs: u64,
}

impl Default for RestorePostgresFtsOptions {
    fn default() -> Self {
        Self {
            dry_run: true,
            lock_timeout_secs: 2,
            statement_timeout_secs: 300,
        }
    }
}

/// Per-partition outcome for `restore_postgres_fts_index`.
#[derive(Debug, Clone, Serialize)]
pub struct RestorePostgresFtsLeafReport {
    /// Partition table name (or `events` when standalone).
    pub table_name: String,
    /// Leaf index name built or attached.
    pub index_name: String,
    /// Action taken (`"planned"`, `"already_attached"`, `"attached_existing"`, or `"built_and_attached"`).
    pub action: String,
    /// Duration for this leaf in milliseconds.
    pub duration_ms: u64,
}

/// Result of a `restore_postgres_fts_index` run.
#[derive(Debug, Clone, Serialize)]
pub struct RestorePostgresFtsReport {
    /// Whether this was a non-mutating dry run.
    pub dry_run: bool,
    /// True when `idx_events_search_tsv` was already present and valid.
    pub already_present: bool,
    /// True when this run created or attached any index.
    pub restored: bool,
    /// Per-leaf actions taken or planned.
    pub leaves: Vec<RestorePostgresFtsLeafReport>,
    /// Index status before the operation.
    pub before: PostgresFtsIndexStatus,
    /// Index status after the operation.
    pub after: PostgresFtsIndexStatus,
    /// Total wall-clock duration in milliseconds.
    pub duration_ms: u64,
}

impl Db {
    /// Read the current catalog status of `idx_events_search_tsv` on `events`.
    #[datastore_span(name = "postgres_fts_index_status", system = "postgresql")]
    pub async fn postgres_fts_index_status(&self) -> Result<PostgresFtsIndexStatus> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', '5s', true)")
            .execute(&mut *tx)
            .await?;
        let status = read_fts_status(&mut tx).await?;
        tx.commit().await?;
        Ok(status)
    }

    /// Safely retire `idx_events_search_tsv` for deployments where external
    /// search (OpenSearch) is the primary message search backend.
    ///
    /// When `opts.skip_opensearch_check` is false, this verifies that:
    /// 1. the `search_outbox` is enabled and maintained,
    /// 2. an `active` OpenSearch generation exists and its index is created,
    /// 3. `search_backfill` has zero remaining communities for that generation, and
    /// 4. `search_outbox` has zero queued or parked rows for that generation and
    ///    bounded live outbox lag.
    ///
    /// Partitioned indexes are dropped inside a single short transaction with
    /// bounded `lock_timeout` and the partition-maintenance advisory lock;
    /// standalone indexes use `DROP INDEX CONCURRENTLY`.
    #[datastore_span(name = "retire_postgres_fts_index", system = "postgresql")]
    pub async fn retire_postgres_fts_index(
        &self,
        opts: RetirePostgresFtsOptions,
    ) -> Result<RetirePostgresFtsReport> {
        validate_timeout(
            "lock_timeout_secs",
            opts.lock_timeout_secs,
            MIN_LOCK_TIMEOUT_SECS,
            MAX_LOCK_TIMEOUT_SECS,
        )?;
        validate_timeout(
            "statement_timeout_secs",
            opts.statement_timeout_secs,
            MIN_STATEMENT_TIMEOUT_SECS,
            MAX_RETIRE_STATEMENT_TIMEOUT_SECS,
        )?;

        let started = Instant::now();
        let active_generation = if opts.skip_opensearch_check {
            None
        } else {
            Some(self.verify_opensearch_ready_for_fts_retirement().await?)
        };

        let before = self.postgres_fts_index_status().await?;
        let reclaimed_bytes_estimate = before.total_size_bytes;

        if !before.parent_present {
            return Ok(RetirePostgresFtsReport {
                dry_run: opts.dry_run,
                already_retired: true,
                dropped: false,
                opensearch_checked: !opts.skip_opensearch_check,
                active_generation,
                reclaimed_bytes_estimate: 0,
                after: before.clone(),
                before,
                duration_ms: elapsed_ms(started),
            });
        }

        if opts.dry_run {
            return Ok(RetirePostgresFtsReport {
                dry_run: true,
                already_retired: false,
                dropped: false,
                opensearch_checked: !opts.skip_opensearch_check,
                active_generation,
                reclaimed_bytes_estimate,
                after: before.clone(),
                before,
                duration_ms: elapsed_ms(started),
            });
        }

        if before.parent_kind.as_deref() == Some("standalone") {
            self.drop_standalone_index_concurrently(
                &before.schema_name,
                opts.lock_timeout_secs,
                opts.statement_timeout_secs,
            )
            .await?;
        } else {
            self.drop_partitioned_fts_index(
                &before.schema_name,
                opts.lock_timeout_secs,
                opts.statement_timeout_secs,
            )
            .await?;
        }

        let after = self.postgres_fts_index_status().await?;
        if after.parent_present {
            return Err(DbError::InvalidData(format!(
                "{EVENTS_FTS_INDEX_NAME} still exists after retirement attempt"
            )));
        }

        Ok(RetirePostgresFtsReport {
            dry_run: false,
            already_retired: false,
            dropped: true,
            opensearch_checked: !opts.skip_opensearch_check,
            active_generation,
            reclaimed_bytes_estimate,
            before,
            after,
            duration_ms: elapsed_ms(started),
        })
    }

    /// Rebuild `idx_events_search_tsv` online across `events` and its partitions.
    ///
    /// For partitioned `events`, this creates the metadata-only parent index
    /// (`CREATE INDEX ... ON ONLY events`), builds each missing leaf partition
    /// index with `CREATE INDEX CONCURRENTLY` outside any transaction (zero
    /// write blocking), and attaches each leaf with `ALTER INDEX ... ATTACH
    /// PARTITION` under a bounded `lock_timeout`. Resumable after interruption.
    #[datastore_span(name = "restore_postgres_fts_index", system = "postgresql")]
    pub async fn restore_postgres_fts_index(
        &self,
        opts: RestorePostgresFtsOptions,
    ) -> Result<RestorePostgresFtsReport> {
        validate_timeout(
            "lock_timeout_secs",
            opts.lock_timeout_secs,
            MIN_LOCK_TIMEOUT_SECS,
            MAX_LOCK_TIMEOUT_SECS,
        )?;
        validate_timeout(
            "statement_timeout_secs",
            opts.statement_timeout_secs,
            MIN_STATEMENT_TIMEOUT_SECS,
            MAX_RESTORE_STATEMENT_TIMEOUT_SECS,
        )?;

        let started = Instant::now();
        let before = self.postgres_fts_index_status().await?;
        if before.is_ready() {
            return Ok(RestorePostgresFtsReport {
                dry_run: opts.dry_run,
                already_present: true,
                restored: false,
                leaves: Vec::new(),
                after: before.clone(),
                before,
                duration_ms: elapsed_ms(started),
            });
        }

        let (schema_name, events_is_partitioned, partition_tables) =
            self.discover_events_partitions().await?;

        if !events_is_partitioned {
            let mut leaves = vec![RestorePostgresFtsLeafReport {
                table_name: EVENTS_TABLE_NAME.to_string(),
                index_name: EVENTS_FTS_INDEX_NAME.to_string(),
                action: "planned".to_string(),
                duration_ms: 0,
            }];
            if opts.dry_run {
                return Ok(RestorePostgresFtsReport {
                    dry_run: true,
                    already_present: false,
                    restored: false,
                    leaves,
                    after: before.clone(),
                    before,
                    duration_ms: elapsed_ms(started),
                });
            }
            let leaf_started = Instant::now();
            if before.parent_present {
                self.drop_standalone_index_concurrently(
                    &schema_name,
                    opts.lock_timeout_secs,
                    opts.statement_timeout_secs,
                )
                .await?;
            }
            self.create_index_concurrently(
                &schema_name,
                EVENTS_FTS_INDEX_NAME,
                EVENTS_TABLE_NAME,
                opts.lock_timeout_secs,
                opts.statement_timeout_secs,
            )
            .await?;
            leaves[0].action = "built_and_attached".to_string();
            leaves[0].duration_ms = elapsed_ms(leaf_started);
            let after = self.postgres_fts_index_status().await?;
            if !after.is_ready() {
                return Err(DbError::InvalidData(format!(
                    "{EVENTS_FTS_INDEX_NAME} is not valid after restore attempt"
                )));
            }
            return Ok(RestorePostgresFtsReport {
                dry_run: false,
                already_present: false,
                restored: true,
                leaves,
                before,
                after,
                duration_ms: elapsed_ms(started),
            });
        }

        let attached_tables: std::collections::HashSet<&str> = before
            .leaves
            .iter()
            .filter(|leaf| leaf.valid)
            .map(|leaf| leaf.table_name.as_str())
            .collect();

        if opts.dry_run {
            let leaves = partition_tables
                .iter()
                .map(|table| RestorePostgresFtsLeafReport {
                    table_name: table.clone(),
                    index_name: leaf_fts_index_name(table),
                    action: if attached_tables.contains(table.as_str()) {
                        "already_attached".to_string()
                    } else {
                        "planned".to_string()
                    },
                    duration_ms: 0,
                })
                .collect();
            return Ok(RestorePostgresFtsReport {
                dry_run: true,
                already_present: false,
                restored: false,
                leaves,
                after: before.clone(),
                before,
                duration_ms: elapsed_ms(started),
            });
        }

        if !before.parent_present {
            self.create_parent_fts_index_on_only(
                &schema_name,
                opts.lock_timeout_secs,
                opts.statement_timeout_secs,
            )
            .await?;
        }

        let mut leaf_reports = Vec::with_capacity(partition_tables.len());
        for table in &partition_tables {
            let leaf_started = Instant::now();
            let leaf_index = leaf_fts_index_name(table);
            if attached_tables.contains(table.as_str()) {
                leaf_reports.push(RestorePostgresFtsLeafReport {
                    table_name: table.clone(),
                    index_name: leaf_index,
                    action: "already_attached".to_string(),
                    duration_ms: elapsed_ms(leaf_started),
                });
                continue;
            }

            let action = match self
                .existing_unattached_leaf_fts_index(&schema_name, table, &leaf_index)
                .await?
            {
                Some(true) => {
                    self.attach_fts_leaf_index(
                        &schema_name,
                        &leaf_index,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    "attached_existing"
                }
                Some(false) => {
                    self.drop_leaf_index_concurrently(
                        &schema_name,
                        &leaf_index,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    self.create_index_concurrently(
                        &schema_name,
                        &leaf_index,
                        table,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    self.attach_fts_leaf_index(
                        &schema_name,
                        &leaf_index,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    "built_and_attached"
                }
                None => {
                    self.create_index_concurrently(
                        &schema_name,
                        &leaf_index,
                        table,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    self.attach_fts_leaf_index(
                        &schema_name,
                        &leaf_index,
                        opts.lock_timeout_secs,
                        opts.statement_timeout_secs,
                    )
                    .await?;
                    "built_and_attached"
                }
            };

            leaf_reports.push(RestorePostgresFtsLeafReport {
                table_name: table.clone(),
                index_name: leaf_index,
                action: action.to_string(),
                duration_ms: elapsed_ms(leaf_started),
            });
        }

        let after = self.postgres_fts_index_status().await?;
        if !after.is_ready() {
            return Err(DbError::InvalidData(format!(
                "{EVENTS_FTS_INDEX_NAME} is not valid after restore attempt"
            )));
        }

        Ok(RestorePostgresFtsReport {
            dry_run: false,
            already_present: false,
            restored: true,
            leaves: leaf_reports,
            before,
            after,
            duration_ms: elapsed_ms(started),
        })
    }

    async fn verify_opensearch_ready_for_fts_retirement(&self) -> Result<i64> {
        if !search_outbox::is_index_maintained(&self.pool).await? {
            return Err(DbError::InvalidData(
                "refusing to retire idx_events_search_tsv: search_outbox is not enabled \
                 (configure OpenSearch first, or pass --skip-opensearch-check)"
                    .into(),
            ));
        }
        let Some(active) = search_index::active(&self.pool).await? else {
            return Err(DbError::InvalidData(
                "refusing to retire idx_events_search_tsv: no active OpenSearch index generation \
                 is recorded in search_index_generations"
                    .into(),
            ));
        };
        if active.created_age.is_none() {
            return Err(DbError::InvalidData(format!(
                "refusing to retire idx_events_search_tsv: active OpenSearch generation {} \
                 ({}) has not finished index creation",
                active.generation, active.index_name
            )));
        }
        let remaining = search_backfill::remaining(&self.pool, active.generation).await?;
        if remaining > 0 {
            return Err(DbError::InvalidData(format!(
                "refusing to retire idx_events_search_tsv: active OpenSearch generation {} \
                 still has {remaining} communities remaining in search_backfill",
                active.generation
            )));
        }
        let readiness = self
            .search_outbox_store()
            .promote_readiness(active.generation)
            .await?;
        if readiness.building_queued > 0 {
            return Err(DbError::InvalidData(format!(
                "refusing to retire idx_events_search_tsv: active OpenSearch generation {} \
                 still has {} unparked outbox rows",
                active.generation, readiness.building_queued
            )));
        }
        if readiness.building_parked > 0 {
            return Err(DbError::InvalidData(format!(
                "refusing to retire idx_events_search_tsv: active OpenSearch generation {} \
                 has {} parked outbox rows",
                active.generation, readiness.building_parked
            )));
        }
        if let Some(lag) = readiness.oldest_null_lag {
            if lag > MAX_RETIRE_OUTBOX_LAG {
                return Err(DbError::InvalidData(format!(
                    "refusing to retire idx_events_search_tsv: live outbox lag is {}s (limit {}s)",
                    lag.as_secs(),
                    MAX_RETIRE_OUTBOX_LAG.as_secs()
                )));
            }
        }
        Ok(active.generation)
    }

    async fn drop_partitioned_fts_index(
        &self,
        schema: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        configure_ddl_tx(&mut tx, lock_timeout_secs, statement_timeout_secs).await?;
        acquire_maintenance_advisory_lock(&mut tx).await?;
        verify_fts_index_belongs_to_events(&mut tx).await?;

        let sql = format!(
            "DROP INDEX {}",
            qualified_relation_name(schema, EVENTS_FTS_INDEX_NAME)
        );
        execute_fts_ddl(&mut tx, sql).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn drop_standalone_index_concurrently(
        &self,
        schema: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        self.drop_leaf_index_concurrently(
            schema,
            EVENTS_FTS_INDEX_NAME,
            lock_timeout_secs,
            statement_timeout_secs,
        )
        .await
    }

    async fn drop_leaf_index_concurrently(
        &self,
        schema: &str,
        index_name: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let sql = format!(
            "DROP INDEX CONCURRENTLY IF EXISTS {}",
            qualified_relation_name(schema, index_name)
        );
        self.run_concurrent_ddl(sql, lock_timeout_secs, statement_timeout_secs)
            .await
    }

    async fn create_parent_fts_index_on_only(
        &self,
        schema: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        configure_ddl_tx(&mut tx, lock_timeout_secs, statement_timeout_secs).await?;
        acquire_maintenance_advisory_lock(&mut tx).await?;
        let sql = format!(
            "CREATE INDEX {} ON ONLY {} USING GIN (search_tsv)",
            quote_ident(EVENTS_FTS_INDEX_NAME),
            qualified_relation_name(schema, EVENTS_TABLE_NAME)
        );
        execute_fts_ddl(&mut tx, sql).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn create_index_concurrently(
        &self,
        schema: &str,
        index_name: &str,
        table_name: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let sql = format!(
            "CREATE INDEX CONCURRENTLY {} ON {} USING GIN (search_tsv)",
            quote_ident(index_name),
            qualified_relation_name(schema, table_name)
        );
        self.run_concurrent_ddl(sql, lock_timeout_secs, statement_timeout_secs)
            .await
    }

    async fn attach_fts_leaf_index(
        &self,
        schema: &str,
        leaf_index_name: &str,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        configure_ddl_tx(&mut tx, lock_timeout_secs, statement_timeout_secs).await?;
        let sql = format!(
            "ALTER INDEX {} ATTACH PARTITION {}",
            qualified_relation_name(schema, EVENTS_FTS_INDEX_NAME),
            qualified_relation_name(schema, leaf_index_name)
        );
        execute_fts_ddl(&mut tx, sql).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn run_concurrent_ddl(
        &self,
        sql: String,
        lock_timeout_secs: u64,
        statement_timeout_secs: u64,
    ) -> Result<()> {
        let mut conn = self.pool.acquire().await?;
        conn.close_on_drop();
        let lock_timeout = format!("{lock_timeout_secs}s");
        let stmt_timeout = format!("{statement_timeout_secs}s");
        sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, false)")
            .bind(&lock_timeout)
            .execute(&mut *conn)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, false)")
            .bind(&stmt_timeout)
            .execute(&mut *conn)
            .await?;
        execute_fts_ddl(&mut conn, sql).await
    }

    async fn discover_events_partitions(&self) -> Result<(String, bool, Vec<String>)> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        let parent_row = sqlx::query(
            "SELECT c.oid, n.nspname::text AS schema_name, c.relkind::text AS relkind \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = pg_catalog.current_schema() \
               AND c.relname = $1 \
               AND c.relkind IN ('r', 'p')",
        )
        .bind(EVENTS_TABLE_NAME)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DbError::InvalidData("events table not found in current schema".into()))?;
        let parent_oid: Oid = parent_row.try_get("oid")?;
        let schema_name: String = parent_row.try_get("schema_name")?;
        let relkind: String = parent_row.try_get("relkind")?;
        let is_partitioned = relkind == "p";

        let partitions = if is_partitioned {
            sqlx::query_scalar::<_, String>(
                "WITH RECURSIVE tree AS ( \
                     SELECT $1::oid AS oid \
                     UNION ALL \
                     SELECT h.inhrelid FROM pg_catalog.pg_inherits h JOIN tree ON h.inhparent = tree.oid \
                 ) \
                 SELECT c.relname::text \
                 FROM tree \
                 JOIN pg_catalog.pg_class c ON c.oid = tree.oid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = 'r' \
                   AND n.nspname = $2 \
                 ORDER BY c.relname",
            )
            .bind(parent_oid)
            .bind(&schema_name)
            .fetch_all(&mut *tx)
            .await?
        } else {
            Vec::new()
        };
        tx.commit().await?;
        Ok((schema_name, is_partitioned, partitions))
    }

    /// Check whether a canonical leaf index already exists unattached on `table`.
    /// Returns `Some(true)` if valid/ready, `Some(false)` if invalid, `None` if absent.
    async fn existing_unattached_leaf_fts_index(
        &self,
        schema: &str,
        table: &str,
        index_name: &str,
    ) -> Result<Option<bool>> {
        let row = sqlx::query(
            "SELECT (i.indisvalid AND i.indisready AND i.indislive) AS valid, \
                    t.relname::text AS table_name, \
                    am.amname::text AS amname \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
             JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
             JOIN pg_catalog.pg_am am ON am.oid = c.relam \
             WHERE n.nspname = $1 \
               AND c.relname = $2 \
               AND c.relkind = 'i'",
        )
        .bind(schema)
        .bind(index_name)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let actual_table: String = row.try_get("table_name")?;
        let amname: String = row.try_get("amname")?;
        if actual_table != table || amname != "gin" {
            return Err(DbError::InvalidData(format!(
                "existing index {index_name} belongs to table {actual_table} (am={amname}), \
                 cannot reuse for {table}"
            )));
        }
        Ok(Some(row.try_get("valid")?))
    }
}

async fn read_fts_status(conn: &mut PgConnection) -> Result<PostgresFtsIndexStatus> {
    let schema_name: String = sqlx::query_scalar("SELECT pg_catalog.current_schema()::text")
        .fetch_one(&mut *conn)
        .await?;

    let parent = sqlx::query(
        "SELECT c.oid, c.relkind::text AS relkind, \
                (i.indisvalid AND i.indisready AND i.indislive) AS valid \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_am am ON am.oid = c.relam \
         WHERE n.nspname = $1 \
           AND c.relname = $2 \
           AND t.relname = $3 \
           AND c.relkind IN ('i', 'I') \
           AND am.amname = 'gin'",
    )
    .bind(&schema_name)
    .bind(EVENTS_FTS_INDEX_NAME)
    .bind(EVENTS_TABLE_NAME)
    .fetch_optional(&mut *conn)
    .await?;

    let Some(parent) = parent else {
        return Ok(PostgresFtsIndexStatus {
            schema_name,
            parent_present: false,
            parent_valid: false,
            parent_kind: None,
            leaf_count: 0,
            total_size_bytes: 0,
            leaves: Vec::new(),
        });
    };

    let root_oid: Oid = parent.try_get("oid")?;
    let relkind: String = parent.try_get("relkind")?;
    let parent_valid: bool = parent.try_get("valid")?;
    let parent_kind = Some(if relkind == "I" {
        "partitioned".to_string()
    } else {
        "standalone".to_string()
    });

    let leaf_rows = sqlx::query(
        "WITH RECURSIVE tree AS ( \
             SELECT $1::oid AS oid \
             UNION ALL \
             SELECT h.inhrelid FROM pg_catalog.pg_inherits h JOIN tree ON h.inhparent = tree.oid \
         ) \
         SELECT n.nspname::text AS schema_name, \
                c.relname::text AS index_name, \
                t.relname::text AS table_name, \
                pg_catalog.pg_relation_size(c.oid) AS size_bytes, \
                (i.indisvalid AND i.indisready AND i.indislive) AS valid \
         FROM tree \
         JOIN pg_catalog.pg_class c ON c.oid = tree.oid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         WHERE c.relkind = 'i' \
         ORDER BY n.nspname, c.relname",
    )
    .bind(root_oid)
    .fetch_all(&mut *conn)
    .await?;

    let mut total_size_bytes = 0_i64;
    let mut leaves = Vec::with_capacity(leaf_rows.len());
    for row in leaf_rows {
        let size_bytes: i64 = row.try_get("size_bytes")?;
        total_size_bytes = total_size_bytes.saturating_add(size_bytes);
        leaves.push(PostgresFtsIndexLeaf {
            schema_name: row.try_get("schema_name")?,
            index_name: row.try_get("index_name")?,
            table_name: row.try_get("table_name")?,
            size_bytes,
            valid: row.try_get("valid")?,
        });
    }

    Ok(PostgresFtsIndexStatus {
        schema_name,
        parent_present: true,
        parent_valid,
        parent_kind,
        leaf_count: leaves.len(),
        total_size_bytes,
        leaves,
    })
}

async fn verify_fts_index_belongs_to_events(conn: &mut PgConnection) -> Result<()> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
             SELECT 1 \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
             JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
             JOIN pg_catalog.pg_am am ON am.oid = c.relam \
             WHERE n.nspname = pg_catalog.current_schema() \
               AND c.relname = $1 \
               AND t.relname = $2 \
               AND c.relkind = 'I' \
               AND am.amname = 'gin' \
         )",
    )
    .bind(EVENTS_FTS_INDEX_NAME)
    .bind(EVENTS_TABLE_NAME)
    .fetch_one(&mut *conn)
    .await?;
    if !exists {
        return Err(DbError::InvalidData(format!(
            "{EVENTS_FTS_INDEX_NAME} on {EVENTS_TABLE_NAME} disappeared before drop"
        )));
    }
    Ok(())
}

async fn configure_ddl_tx(
    conn: &mut PgConnection,
    lock_timeout_secs: u64,
    statement_timeout_secs: u64,
) -> Result<()> {
    let lock_timeout = format!("{lock_timeout_secs}s");
    let stmt_timeout = format!("{statement_timeout_secs}s");
    for (setting, value) in [
        ("lock_timeout", lock_timeout.as_str()),
        ("statement_timeout", stmt_timeout.as_str()),
        ("idle_in_transaction_session_timeout", stmt_timeout.as_str()),
        ("application_name", "buzz_fts_index_maintenance"),
    ] {
        sqlx::query("SELECT pg_catalog.set_config($1, $2, true)")
            .bind(setting)
            .bind(value)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn acquire_maintenance_advisory_lock(conn: &mut PgConnection) -> Result<()> {
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_catalog.pg_try_advisory_xact_lock(\
         pg_catalog.hashtextextended($1 || pg_catalog.current_schema()::text, 0))",
    )
    .bind(MAINTENANCE_LOCK_NAMESPACE)
    .fetch_one(&mut *conn)
    .await?;
    if !acquired {
        return Err(DbError::InvalidData(
            "another partition or index maintenance session holds the schema maintenance lock; \
             retry once it finishes"
                .into(),
        ));
    }
    Ok(())
}

async fn execute_fts_ddl(conn: &mut PgConnection, sql: String) -> Result<()> {
    // scope-lint: fleet: events index DDL is deployment-wide physical index maintenance
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

fn leaf_fts_index_name(table_name: &str) -> String {
    format!("{table_name}_search_tsv_idx")
}

fn quote_ident(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn validate_timeout(name: &str, value: u64, min: u64, max: u64) -> Result<()> {
    if !(min..=max).contains(&value) {
        return Err(DbError::InvalidData(format!(
            "{name} must be between {min} and {max}"
        )));
    }
    Ok(())
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_status_is_ready_requires_valid_parent_and_all_valid_leaves() {
        let ready = PostgresFtsIndexStatus {
            schema_name: "public".into(),
            parent_present: true,
            parent_valid: true,
            parent_kind: Some("partitioned".into()),
            leaf_count: 1,
            total_size_bytes: 16384,
            leaves: vec![PostgresFtsIndexLeaf {
                schema_name: "public".into(),
                index_name: "events_p2026_01_search_tsv_idx".into(),
                table_name: "events_p2026_01".into(),
                size_bytes: 16384,
                valid: true,
            }],
        };
        assert!(ready.is_ready());

        let mut absent = ready.clone();
        absent.parent_present = false;
        assert!(!absent.is_ready());

        let mut invalid_parent = ready.clone();
        invalid_parent.parent_valid = false;
        assert!(!invalid_parent.is_ready());

        let mut invalid_leaf = ready;
        invalid_leaf.leaves[0].valid = false;
        assert!(!invalid_leaf.is_ready());
    }

    #[test]
    fn leaf_index_name_matches_postgres_convention() {
        assert_eq!(
            leaf_fts_index_name("events_p2026_12"),
            "events_p2026_12_search_tsv_idx"
        );
        assert_eq!(
            leaf_fts_index_name("events_p_future"),
            "events_p_future_search_tsv_idx"
        );
    }
}

#[cfg(test)]
mod postgres_tests;
