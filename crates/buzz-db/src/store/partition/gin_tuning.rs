//! Bounded online storage-parameter tuning for GIN indexes on `events`.
//!
//! PostgreSQL forbids `ALTER INDEX <parent> SET (...)` on partitioned indexes
//! (`relkind = 'I'`). Tuning `gin_pending_list_limit` or `fastupdate` on a
//! partitioned GIN index like `idx_events_tags_gin` therefore applies per leaf
//! index (`relkind = 'i'`), each in its own short bounded transaction.
//!
//! During partition maintenance, newly created partitions inherit GIN storage
//! parameters automatically when all existing leaves share the same non-default
//! tuning. When leaf settings are mixed, inheritance falls back to copying the
//! replaced catch-all's tuning if it has any; otherwise newly created
//! partitions use PostgreSQL defaults and a warning is logged.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use buzz_datastore_tracing::datastore_span;
use serde::Serialize;
use sqlx::{postgres::types::Oid, PgConnection, Row};
use tracing::warn;

use super::qualified_relation_name;
use crate::{
    error::{DbError, Result},
    Db,
};

/// Canonical tag-containment GIN index name on `events`.
pub const EVENTS_TAGS_GIN_INDEX_NAME: &str = "idx_events_tags_gin";

/// PostgreSQL's minimum accepted value for `gin_pending_list_limit` (in KiB).
pub const MIN_GIN_PENDING_LIST_LIMIT_KB: u32 = 64;

/// Maximum operator-accepted value for `gin_pending_list_limit` (in KiB, 64 MiB).
pub const MAX_GIN_PENDING_LIST_LIMIT_KB: u32 = 65_536;

/// Default per-attempt `lock_timeout` in milliseconds for leaf `ALTER INDEX`.
pub const DEFAULT_GIN_LOCK_TIMEOUT_MS: u64 = 250;

/// Minimum accepted `lock_timeout` in milliseconds.
pub const MIN_GIN_LOCK_TIMEOUT_MS: u64 = 10;

/// Maximum accepted `lock_timeout` in milliseconds (30 seconds).
pub const MAX_GIN_LOCK_TIMEOUT_MS: u64 = 30_000;

/// Default number of retries after a `55P03` lock timeout on a leaf `ALTER INDEX`.
pub const DEFAULT_GIN_LOCK_RETRIES: u32 = 3;

/// Maximum operator-accepted retry count after a `55P03` lock timeout.
pub const MAX_GIN_LOCK_RETRIES: u32 = 20;

/// Default base backoff in milliseconds for bounded jittered lock-timeout retries.
pub const DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS: u64 = 100;

/// Minimum accepted base backoff in milliseconds for lock-timeout retries.
pub const MIN_GIN_LOCK_RETRY_BACKOFF_MS: u64 = 1;

/// Maximum accepted backoff ceiling in milliseconds for lock-timeout retries.
pub const MAX_GIN_LOCK_RETRY_BACKOFF_MS: u64 = 5_000;

const MIN_STATEMENT_TIMEOUT_SECS: u64 = 1;
const MAX_STATEMENT_TIMEOUT_SECS: u64 = 600;

/// Storage parameters applied to a GIN leaf index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct GinIndexTuning {
    /// Override PostgreSQL's `fastupdate` GIN storage parameter.
    pub fastupdate: Option<bool>,
    /// Override PostgreSQL's `gin_pending_list_limit` in KiB (`64..=65536`).
    pub pending_list_limit_kb: Option<u32>,
}

impl GinIndexTuning {
    /// Whether neither storage parameter is set.
    pub fn is_empty(&self) -> bool {
        self.fastupdate.is_none() && self.pending_list_limit_kb.is_none()
    }

    /// Validate that any configured storage parameters lie within safe bounds.
    pub fn validate(&self) -> Result<()> {
        if let Some(kb) = self.pending_list_limit_kb {
            if !(MIN_GIN_PENDING_LIST_LIMIT_KB..=MAX_GIN_PENDING_LIST_LIMIT_KB).contains(&kb) {
                return Err(DbError::InvalidData(format!(
                    "pending_list_limit_kb must be between {MIN_GIN_PENDING_LIST_LIMIT_KB} \
                     and {MAX_GIN_PENDING_LIST_LIMIT_KB}"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn to_set_clause(self) -> Result<String> {
        self.validate()?;
        let mut parts = Vec::with_capacity(2);
        if let Some(fastupdate) = self.fastupdate {
            parts.push(format!(
                "fastupdate = {}",
                if fastupdate { "on" } else { "off" }
            ));
        }
        if let Some(kb) = self.pending_list_limit_kb {
            parts.push(format!("gin_pending_list_limit = {kb}"));
        }
        if parts.is_empty() {
            return Err(DbError::InvalidData(
                "at least one of fastupdate or pending_list_limit_kb must be set".into(),
            ));
        }
        Ok(parts.join(", "))
    }

    pub(crate) fn from_reloptions(options: &[String]) -> Option<Self> {
        let mut tuning = Self::default();
        for entry in options {
            let Some((key, value)) = entry.split_once('=') else {
                continue;
            };
            match key.trim() {
                "fastupdate" => {
                    tuning.fastupdate = match value.trim().to_ascii_lowercase().as_str() {
                        "on" | "true" | "1" => Some(true),
                        "off" | "false" | "0" => Some(false),
                        _ => None,
                    };
                }
                "gin_pending_list_limit" => {
                    if let Ok(kb) = value.trim().parse::<u32>() {
                        if (MIN_GIN_PENDING_LIST_LIMIT_KB..=MAX_GIN_PENDING_LIST_LIMIT_KB)
                            .contains(&kb)
                        {
                            tuning.pending_list_limit_kb = Some(kb);
                        }
                    }
                }
                _ => {}
            }
        }
        (!tuning.is_empty()).then_some(tuning)
    }

    pub(crate) fn matches_reloptions(&self, options: &[String]) -> bool {
        let current = Self::from_reloptions(options).unwrap_or_default();
        self.fastupdate
            .is_none_or(|want| current.fastupdate == Some(want))
            && self
                .pending_list_limit_kb
                .is_none_or(|want| current.pending_list_limit_kb == Some(want))
    }

    pub(crate) fn has_tunable_reloptions(options: &[String]) -> bool {
        options.iter().any(|entry| {
            matches!(
                entry.split_once('=').map(|(key, _)| key.trim()),
                Some("fastupdate" | "gin_pending_list_limit")
            )
        })
    }

    pub(crate) fn apply_projected(self, current: Option<Self>) -> Option<Self> {
        let base = current.unwrap_or_default();
        let merged = Self {
            fastupdate: self.fastupdate.or(base.fastupdate),
            pending_list_limit_kb: self.pending_list_limit_kb.or(base.pending_list_limit_kb),
        };
        (!merged.is_empty()).then_some(merged)
    }
}

fn rollover_warnings(index_name: &str, leaves: &[(String, Option<GinIndexTuning>)]) -> Vec<String> {
    if leaves.len() <= 1 {
        return Vec::new();
    }
    let first = leaves[0].1;
    if leaves.iter().all(|(_, tuning)| *tuning == first) {
        return Vec::new();
    }

    let mut warnings = Vec::new();
    let mut default_tables: Vec<&str> = leaves
        .iter()
        .filter_map(|(table, tuning)| tuning.is_none().then_some(table.as_str()))
        .collect();
    default_tables.sort_unstable();

    let catch_all = leaves
        .iter()
        .find(|(table, _)| table.ends_with("_p_future"))
        .map(|(table, tuning)| (table.as_str(), *tuning));

    if !default_tables.is_empty() {
        warnings.push(format!(
            "leaves of {index_name} have mixed GIN storage parameters; \
             already-created partitions using PostgreSQL defaults: {}",
            default_tables.join(", ")
        ));
        match catch_all {
            Some((catch_all_name, None)) => warnings.push(format!(
                "catch-all partition {catch_all_name} uses PostgreSQL defaults; \
                 mixed settings only inherit when the replaced catch-all has tuning to copy, \
                 so newly created future partitions will also use PostgreSQL defaults \
                 until all leaves (or {catch_all_name}) are tuned"
            )),
            Some((catch_all_name, Some(_))) => warnings.push(format!(
                "mixed settings only inherit from replaced catch-all {catch_all_name}; \
                 partitions created without replacing {catch_all_name} will use PostgreSQL defaults \
                 unless all leaves share the same tuning"
            )),
            None => warnings.push(
                "mixed settings only inherit when a tuned catch-all partition is replaced; \
                 newly created future partitions will use PostgreSQL defaults \
                 until all leaves share the same tuning"
                    .into(),
            ),
        }
    } else {
        match catch_all {
            Some((catch_all_name, _)) => warnings.push(format!(
                "leaves of {index_name} have mixed non-default GIN storage parameters; \
                 rollover inherits from replaced catch-all {catch_all_name} when present \
                 and otherwise creates new partitions with PostgreSQL defaults"
            )),
            None => warnings.push(format!(
                "leaves of {index_name} have mixed non-default GIN storage parameters; \
                 rollover inherits only when a tuned catch-all is replaced \
                 and otherwise creates new partitions with PostgreSQL defaults"
            )),
        }
    }

    warnings
}

fn needs_alter(reset: bool, tuning: GinIndexTuning, reloptions: &[String]) -> bool {
    if reset {
        GinIndexTuning::has_tunable_reloptions(reloptions)
    } else if !tuning.is_empty() {
        !tuning.matches_reloptions(reloptions)
    } else {
        false
    }
}

fn jittered_retry_delay_ms(base_ms: u64, retry_index: u32) -> u64 {
    let cap = base_ms
        .saturating_mul(1u64 << retry_index.min(10))
        .min(MAX_GIN_LOCK_RETRY_BACKOFF_MS);
    let floor = cap / 2;
    let span = cap.saturating_sub(floor);
    if span == 0 {
        cap
    } else {
        floor + (rand::random::<u64>() % (span + 1))
    }
}

/// Options for tuning GIN leaf storage parameters across a partitioned or standalone index.
#[derive(Debug, Clone)]
pub struct GinIndexTuneOptions {
    /// Unqualified GIN index name in the connection's current schema.
    pub index: String,
    /// Optional leaf table or leaf index name to tune exclusively.
    pub partition: Option<String>,
    /// Optional `fastupdate` setting (`on`/`off`).
    pub fastupdate: Option<bool>,
    /// Optional `gin_pending_list_limit` in KiB (`64..=65536`).
    pub pending_list_limit_kb: Option<u32>,
    /// Reset both `fastupdate` and `gin_pending_list_limit` back to PostgreSQL defaults.
    pub reset: bool,
    /// Flush existing pending lists via `gin_clean_pending_list` after altering each leaf.
    pub clean_pending_lists: bool,
    /// Inspect current `reloptions` without mutating any leaf index.
    pub dry_run: bool,
    /// Per-attempt `lock_timeout` in milliseconds (`10..=30000`).
    pub lock_timeout_ms: u64,
    /// Maximum number of retries after a `55P03` lock timeout (`0..=20`).
    pub max_lock_retries: u32,
    /// Base backoff in milliseconds for bounded jittered lock-timeout retries (`1..=5000`).
    pub lock_retry_backoff_ms: u64,
    /// Per-leaf `statement_timeout` in seconds (`1..=600`).
    pub statement_timeout_secs: u64,
}

impl Default for GinIndexTuneOptions {
    fn default() -> Self {
        Self {
            index: EVENTS_TAGS_GIN_INDEX_NAME.into(),
            partition: None,
            fastupdate: None,
            pending_list_limit_kb: None,
            reset: false,
            clean_pending_lists: true,
            dry_run: true,
            lock_timeout_ms: DEFAULT_GIN_LOCK_TIMEOUT_MS,
            max_lock_retries: DEFAULT_GIN_LOCK_RETRIES,
            lock_retry_backoff_ms: DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS,
            statement_timeout_secs: 60,
        }
    }
}

/// Per-leaf outcome of a `tune_gin_index` run.
#[derive(Debug, Clone, Serialize)]
pub struct GinIndexTuneLeaf {
    /// Schema containing the leaf index and its table.
    pub schema_name: String,
    /// Leaf index name.
    pub index_name: String,
    /// Indexed table (partition) name.
    pub table_name: String,
    /// `pg_class.reloptions` before the run.
    pub reloptions_before: Vec<String>,
    /// `pg_class.reloptions` after the run (same as before on dry run or skipped alter).
    pub reloptions_after: Vec<String>,
    /// Whether `ALTER INDEX` was skipped because the leaf already had the requested settings.
    pub alter_skipped: bool,
    /// Number of `ALTER INDEX` attempts executed for this leaf (`0` on dry run or no-op skip).
    pub alter_attempts: u32,
    /// Pending pages merged after tuning (0 on dry run or when cleaning is skipped).
    pub pages_cleaned: u64,
    /// Elapsed time for this leaf's processing in milliseconds.
    pub duration_ms: u64,
    /// Failure for this leaf; absent on success or dry run.
    pub error: Option<String>,
}

/// JSON-serializable aggregate report for `tune_gin_index`.
#[derive(Debug, Clone, Serialize)]
pub struct GinIndexTuneReport {
    /// Whether this was a non-mutating inspection run.
    pub dry_run: bool,
    /// Root GIN index name requested.
    pub index: String,
    /// Number of leaf GIN indexes matched in the catalog.
    pub indexes_matched: usize,
    /// Number of leaf GIN indexes altered and committed.
    pub indexes_updated: usize,
    /// Number of leaf GIN indexes whose `ALTER INDEX` was skipped as already matching.
    pub indexes_skipped: usize,
    /// Whether the run stopped early after the first `ALTER INDEX` failure.
    pub stopped_on_error: bool,
    /// Total pending pages merged across processed leaves (PostgreSQL's native unit).
    pub total_pages_cleaned: u64,
    /// Rollover and mixed-settings warnings when sibling or future partitions would use defaults.
    pub warnings: Vec<String>,
    /// Per-leaf results ordered by schema and index name.
    pub indexes: Vec<GinIndexTuneLeaf>,
}

impl Db {
    /// Tune `fastupdate` and/or `gin_pending_list_limit` on each physical leaf
    /// of a GIN index, one bounded transaction per leaf.
    ///
    /// Uses OID-based recursive catalog expansion identical to
    /// [`Db::clean_gin_pending_lists`]. Leaves that already match the requested
    /// settings skip `ALTER INDEX` (avoiding `AccessExclusiveLock`) while still
    /// allowing pending-list cleanup to run. Lock timeouts (`55P03`) retry with
    /// bounded jittered backoff; the run stops on the first `ALTER INDEX`
    /// failure without hiding earlier completed leaves.
    #[datastore_span(name = "tune_gin_index", system = "postgresql")]
    pub async fn tune_gin_index(&self, opts: GinIndexTuneOptions) -> Result<GinIndexTuneReport> {
        self.tune_gin_index_with_cleaner(opts, |oid, lock_timeout, stmt_timeout| async move {
            self.clean_gin_pending_list(oid, &lock_timeout, &stmt_timeout)
                .await
        })
        .await
    }

    async fn tune_gin_index_with_cleaner<F, Fut>(
        &self,
        opts: GinIndexTuneOptions,
        mut clean_pending_list: F,
    ) -> Result<GinIndexTuneReport>
    where
        F: FnMut(Oid, String, String) -> Fut,
        Fut: std::future::Future<Output = Result<u64>>,
    {
        if !(MIN_GIN_LOCK_TIMEOUT_MS..=MAX_GIN_LOCK_TIMEOUT_MS).contains(&opts.lock_timeout_ms) {
            return Err(DbError::InvalidData(format!(
                "lock_timeout_ms must be between {MIN_GIN_LOCK_TIMEOUT_MS} and {MAX_GIN_LOCK_TIMEOUT_MS}"
            )));
        }
        if opts.max_lock_retries > MAX_GIN_LOCK_RETRIES {
            return Err(DbError::InvalidData(format!(
                "max_lock_retries must be at most {MAX_GIN_LOCK_RETRIES}"
            )));
        }
        if !(MIN_GIN_LOCK_RETRY_BACKOFF_MS..=MAX_GIN_LOCK_RETRY_BACKOFF_MS)
            .contains(&opts.lock_retry_backoff_ms)
        {
            return Err(DbError::InvalidData(format!(
                "lock_retry_backoff_ms must be between {MIN_GIN_LOCK_RETRY_BACKOFF_MS} \
                 and {MAX_GIN_LOCK_RETRY_BACKOFF_MS}"
            )));
        }
        if !(MIN_STATEMENT_TIMEOUT_SECS..=MAX_STATEMENT_TIMEOUT_SECS)
            .contains(&opts.statement_timeout_secs)
        {
            return Err(DbError::InvalidData(format!(
                "statement_timeout_secs must be between {MIN_STATEMENT_TIMEOUT_SECS} \
                 and {MAX_STATEMENT_TIMEOUT_SECS}"
            )));
        }

        let tuning = GinIndexTuning {
            fastupdate: opts.fastupdate,
            pending_list_limit_kb: opts.pending_list_limit_kb,
        };
        tuning.validate()?;
        if opts.reset && !tuning.is_empty() {
            return Err(DbError::InvalidData(
                "reset cannot be combined with fastupdate or pending_list_limit_kb".into(),
            ));
        }
        if !opts.dry_run && !opts.reset && tuning.is_empty() {
            return Err(DbError::InvalidData(
                "specify --pending-list-limit-kb, --fastupdate, or --reset when applying".into(),
            ));
        }

        let alter_action = if opts.reset {
            Some("RESET (fastupdate, gin_pending_list_limit)".to_string())
        } else if !tuning.is_empty() {
            Some(format!("SET ({})", tuning.to_set_clause()?))
        } else {
            None
        };

        let lock_timeout = format!("{}ms", opts.lock_timeout_ms);
        let stmt_timeout = format!("{}s", opts.statement_timeout_secs);

        let mut discovery = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *discovery)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
            .bind(&stmt_timeout)
            .execute(&mut *discovery)
            .await?;
        let root_row = sqlx::query(
            "SELECT c.oid, (c.relkind = 'I') AS is_partitioned \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_am am ON am.oid = c.relam \
             WHERE n.nspname = pg_catalog.current_schema() \
               AND c.relname = $1 \
               AND c.relkind IN ('i', 'I') \
               AND am.amname = 'gin'",
        )
        .bind(&opts.index)
        .fetch_optional(&mut *discovery)
        .await?;
        let root_row = root_row.ok_or_else(|| {
            DbError::InvalidData(format!(
                "GIN index not found in current schema: {:?}",
                opts.index
            ))
        })?;
        let root: Oid = root_row.try_get("oid")?;
        let is_partitioned: bool = root_row.try_get("is_partitioned")?;
        let rows = sqlx::query(
            "WITH RECURSIVE tree AS ( \
                 SELECT $1::oid AS oid \
                 UNION ALL \
                 SELECT h.inhrelid FROM pg_catalog.pg_inherits h JOIN tree ON h.inhparent = tree.oid \
             ) \
             SELECT c.oid, n.nspname::text AS schema_name, c.relname::text AS index_name, \
                    t.relname::text AS table_name, \
                    COALESCE(c.reloptions, ARRAY[]::text[]) AS reloptions, \
                    (n.nspname = pg_catalog.current_schema() \
                     AND tn.nspname = pg_catalog.current_schema() \
                     AND am.amname = 'gin' \
                     AND i.indisvalid AND i.indisready AND i.indislive) AS usable \
             FROM tree \
             JOIN pg_catalog.pg_class c ON c.oid = tree.oid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
             JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
             JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
             JOIN pg_catalog.pg_am am ON am.oid = c.relam \
             WHERE c.relkind = 'i' \
               AND ($2::text IS NULL OR c.relname = $2 OR t.relname = $2) \
             ORDER BY n.nspname, c.relname",
        )
        .bind(root)
        .bind(&opts.partition)
        .fetch_all(&mut *discovery)
        .await?;
        if rows.is_empty() {
            return Err(DbError::InvalidData(
                "no leaf GIN indexes matched the index/partition selection".into(),
            ));
        }
        for row in &rows {
            if !row.try_get::<bool, _>("usable")? {
                return Err(DbError::InvalidData(
                    "selected leaf must be a valid, ready, live GIN index and table in the current schema"
                        .into(),
                ));
            }
        }
        discovery.commit().await?;

        let mut report = GinIndexTuneReport {
            dry_run: opts.dry_run,
            index: opts.index,
            indexes_matched: rows.len(),
            indexes_updated: 0,
            indexes_skipped: 0,
            stopped_on_error: false,
            total_pages_cleaned: 0,
            warnings: Vec::new(),
            indexes: Vec::with_capacity(rows.len()),
        };

        let mut matched_oids = HashSet::with_capacity(rows.len());
        for row in rows {
            let oid: Oid = row.try_get("oid")?;
            matched_oids.insert(oid);
            let schema_name: String = row.try_get("schema_name")?;
            let index_name: String = row.try_get("index_name")?;
            let table_name: String = row.try_get("table_name")?;
            let reloptions_before: Vec<String> = row.try_get("reloptions")?;
            let started = Instant::now();

            let mut leaf = GinIndexTuneLeaf {
                schema_name: schema_name.clone(),
                index_name: index_name.clone(),
                table_name,
                reloptions_after: reloptions_before.clone(),
                reloptions_before,
                alter_skipped: false,
                alter_attempts: 0,
                pages_cleaned: 0,
                duration_ms: 0,
                error: None,
            };

            let mut alter_failed = false;
            if !opts.dry_run {
                let Some(action) = alter_action.as_deref() else {
                    return Err(DbError::InvalidData(
                        "missing ALTER INDEX action for non-dry-run tune".into(),
                    ));
                };
                if !needs_alter(opts.reset, tuning, &leaf.reloptions_before) {
                    leaf.alter_skipped = true;
                    report.indexes_skipped += 1;
                    if opts.clean_pending_lists {
                        match clean_pending_list(oid, lock_timeout.clone(), stmt_timeout.clone())
                            .await
                        {
                            Ok(pages) => {
                                leaf.pages_cleaned = pages;
                                report.total_pages_cleaned += pages;
                            }
                            Err(error) => {
                                leaf.error = Some(format!(
                                    "ALTER INDEX skipped (already at requested settings), \
                                     but gin_clean_pending_list failed: {error}"
                                ));
                            }
                        }
                    }
                } else {
                    let alter_sql = format!(
                        "ALTER INDEX {} {action}",
                        qualified_relation_name(&schema_name, &index_name)
                    );
                    let (attempts, alter_result) = self
                        .alter_gin_leaf_with_retry(
                            oid,
                            &alter_sql,
                            &lock_timeout,
                            &stmt_timeout,
                            opts.max_lock_retries,
                            opts.lock_retry_backoff_ms,
                        )
                        .await;
                    leaf.alter_attempts = attempts;

                    match alter_result {
                        Ok(after) => {
                            leaf.reloptions_after = after;
                            report.indexes_updated += 1;
                            if opts.clean_pending_lists {
                                match clean_pending_list(
                                    oid,
                                    lock_timeout.clone(),
                                    stmt_timeout.clone(),
                                )
                                .await
                                {
                                    Ok(pages) => {
                                        leaf.pages_cleaned = pages;
                                        report.total_pages_cleaned += pages;
                                    }
                                    Err(error) => {
                                        leaf.error = Some(format!(
                                            "ALTER INDEX committed, but gin_clean_pending_list failed: {error}"
                                        ));
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            leaf.error = Some(error.to_string());
                            alter_failed = true;
                            report.stopped_on_error = true;
                        }
                    }
                }
            }

            leaf.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            report.indexes.push(leaf);
            if alter_failed {
                break;
            }
        }

        if is_partitioned {
            let catalog_leaves = self
                .load_partitioned_leaf_tunings(root, &stmt_timeout)
                .await?;
            let effective_leaves: Vec<(String, Option<GinIndexTuning>)> = catalog_leaves
                .into_iter()
                .map(|(oid, table_name, current)| {
                    let effective = if opts.dry_run && matched_oids.contains(&oid) {
                        if opts.reset {
                            None
                        } else if !tuning.is_empty() {
                            tuning.apply_projected(current)
                        } else {
                            current
                        }
                    } else {
                        current
                    };
                    (table_name, effective)
                })
                .collect();
            report.warnings = rollover_warnings(&report.index, &effective_leaves);
        }

        Ok(report)
    }

    async fn load_partitioned_leaf_tunings(
        &self,
        root: Oid,
        stmt_timeout: &str,
    ) -> Result<Vec<(Oid, String, Option<GinIndexTuning>)>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
            .bind(stmt_timeout)
            .execute(&mut *tx)
            .await?;
        let rows = sqlx::query(
            "WITH RECURSIVE tree AS ( \
                 SELECT $1::oid AS oid \
                 UNION ALL \
                 SELECT h.inhrelid FROM pg_catalog.pg_inherits h JOIN tree ON h.inhparent = tree.oid \
             ) \
             SELECT c.oid, t.relname::text AS table_name, \
                    COALESCE(c.reloptions, ARRAY[]::text[]) AS reloptions \
             FROM tree \
             JOIN pg_catalog.pg_class c ON c.oid = tree.oid \
             JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
             JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
             WHERE c.relkind = 'i' \
               AND i.indisvalid AND i.indisready \
             ORDER BY t.relname",
        )
        .bind(root)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;

        let mut leaves = Vec::with_capacity(rows.len());
        for row in rows {
            let oid: Oid = row.try_get("oid")?;
            let table_name: String = row.try_get("table_name")?;
            let reloptions: Vec<String> = row.try_get("reloptions")?;
            leaves.push((
                oid,
                table_name,
                GinIndexTuning::from_reloptions(&reloptions),
            ));
        }
        Ok(leaves)
    }

    async fn alter_gin_leaf_with_retry(
        &self,
        oid: Oid,
        alter_sql: &str,
        lock_timeout: &str,
        stmt_timeout: &str,
        max_lock_retries: u32,
        backoff_ms: u64,
    ) -> (u32, Result<Vec<String>>) {
        let total_attempts = max_lock_retries.saturating_add(1);
        for attempt in 1..=total_attempts {
            let outcome: Result<Vec<String>> = async {
                let mut tx = self.pool.begin().await?;
                sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, true)")
                    .bind(lock_timeout)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
                    .bind(stmt_timeout)
                    .execute(&mut *tx)
                    .await?;
                execute_gin_ddl(&mut tx, alter_sql.to_owned()).await?;
                let after: Vec<String> = sqlx::query_scalar(
                    "SELECT COALESCE(reloptions, ARRAY[]::text[]) \
                     FROM pg_catalog.pg_class WHERE oid = $1::oid",
                )
                .bind(oid)
                .fetch_one(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(after)
            }
            .await;

            match outcome {
                Ok(after) => return (attempt, Ok(after)),
                Err(error) if error.is_lock_timeout() && attempt < total_attempts => {
                    let delay_ms = jittered_retry_delay_ms(backoff_ms, attempt - 1);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(error) => return (attempt, Err(error)),
            }
        }
        unreachable!("total_attempts is at least 1")
    }

    async fn clean_gin_pending_list(
        &self,
        oid: Oid,
        lock_timeout: &str,
        stmt_timeout: &str,
    ) -> Result<u64> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, true)")
            .bind(lock_timeout)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
            .bind(stmt_timeout)
            .execute(&mut *tx)
            .await?;
        let cleaned: i64 =
            sqlx::query_scalar("SELECT pg_catalog.gin_clean_pending_list($1::oid::regclass)")
                .bind(oid)
                .fetch_one(&mut *tx)
                .await?;
        let pages = u64::try_from(cleaned)
            .map_err(|_| DbError::InvalidData("negative pending-page count".into()))?;
        tx.commit().await?;
        Ok(pages)
    }
}

pub(super) async fn collect_inherited_gin_tuning(
    conn: &mut PgConnection,
    parent_oid: i64,
    replaced_catch_all: Option<&str>,
    explicit_tags_tuning: Option<GinIndexTuning>,
) -> Result<HashMap<i64, GinIndexTuning>> {
    if let Some(explicit) = explicit_tags_tuning {
        explicit.validate()?;
    }
    let rows = sqlx::query(
        "SELECT parent_idx.oid::bigint AS parent_idx_oid, \
                parent_idx.relname::text AS parent_idx_name, \
                child_tbl.relname::text AS child_table_name, \
                COALESCE(child_idx.reloptions, ARRAY[]::text[]) AS reloptions \
         FROM pg_catalog.pg_index pi \
         JOIN pg_catalog.pg_class parent_idx ON parent_idx.oid = pi.indexrelid \
         JOIN pg_catalog.pg_am am ON am.oid = parent_idx.relam \
         LEFT JOIN pg_catalog.pg_inherits edge ON edge.inhparent = parent_idx.oid \
         LEFT JOIN pg_catalog.pg_class child_idx \
           ON child_idx.oid = edge.inhrelid AND child_idx.relkind = 'i' \
         LEFT JOIN pg_catalog.pg_index ci ON ci.indexrelid = child_idx.oid \
         LEFT JOIN pg_catalog.pg_class child_tbl ON child_tbl.oid = ci.indrelid \
         WHERE pi.indrelid = $1::bigint::oid \
           AND parent_idx.relkind = 'I' \
           AND am.amname = 'gin' \
           AND (child_idx.oid IS NULL OR (ci.indisvalid AND ci.indisready)) \
         ORDER BY parent_idx.oid, child_tbl.relname",
    )
    .bind(parent_oid)
    .fetch_all(&mut *conn)
    .await?;

    struct ParentGinLeaves {
        name: String,
        leaves: Vec<(Option<String>, Option<GinIndexTuning>)>,
    }

    let mut per_parent: HashMap<i64, ParentGinLeaves> = HashMap::new();
    for row in rows {
        let parent_idx_oid: i64 = row.try_get("parent_idx_oid")?;
        let parent_idx_name: String = row.try_get("parent_idx_name")?;
        let child_table_name: Option<String> = row.try_get("child_table_name")?;
        let reloptions: Vec<String> = row.try_get("reloptions")?;
        let parsed = GinIndexTuning::from_reloptions(&reloptions);
        per_parent
            .entry(parent_idx_oid)
            .or_insert_with(|| ParentGinLeaves {
                name: parent_idx_name,
                leaves: Vec::new(),
            })
            .leaves
            .push((child_table_name, parsed));
    }

    let mut inherited = HashMap::new();
    for (
        parent_idx_oid,
        ParentGinLeaves {
            name: parent_idx_name,
            leaves,
        },
    ) in per_parent
    {
        if parent_idx_name == EVENTS_TAGS_GIN_INDEX_NAME {
            if let Some(explicit) = explicit_tags_tuning {
                if !explicit.is_empty() {
                    inherited.insert(parent_idx_oid, explicit);
                    continue;
                }
            }
        }
        let concrete: Vec<(&str, Option<GinIndexTuning>)> = leaves
            .iter()
            .filter_map(|(tbl, tuning)| tbl.as_deref().map(|name| (name, *tuning)))
            .collect();
        if concrete.is_empty() {
            continue;
        }
        let first = concrete[0].1;
        if concrete.iter().all(|(_, tuning)| *tuning == first) {
            if let Some(uniform) = first {
                inherited.insert(parent_idx_oid, uniform);
            }
            continue;
        }
        if let Some(catch_all_name) = replaced_catch_all {
            if let Some((_, Some(catch_all_tuning))) =
                concrete.iter().find(|(tbl, _)| *tbl == catch_all_name)
            {
                warn!(
                    parent_index = %parent_idx_name,
                    catch_all = %catch_all_name,
                    fastupdate = ?catch_all_tuning.fastupdate,
                    pending_list_limit_kb = ?catch_all_tuning.pending_list_limit_kb,
                    "leaf GIN storage parameters are mixed; inheriting tuning for new partitions from replaced catch-all"
                );
                inherited.insert(parent_idx_oid, *catch_all_tuning);
                continue;
            }
        }
        warn!(
            parent_index = %parent_idx_name,
            replaced_catch_all = ?replaced_catch_all,
            "leaf GIN storage parameters are mixed and no tuned catch-all is being replaced; new partitions will use PostgreSQL defaults"
        );
    }

    Ok(inherited)
}

pub(super) async fn apply_gin_tuning_to_new_children(
    conn: &mut PgConnection,
    parent_oid: i64,
    new_children: &[String],
    tuning_by_parent_index: &HashMap<i64, GinIndexTuning>,
) -> Result<()> {
    if new_children.is_empty() || tuning_by_parent_index.is_empty() {
        return Ok(());
    }
    let parent_index_oids: Vec<i64> = tuning_by_parent_index.keys().copied().collect();
    let rows = sqlx::query(
        "SELECT edge.inhparent::bigint AS parent_idx_oid, \
                idx_ns.nspname::text AS schema_name, \
                child_idx.relname::text AS index_name \
         FROM pg_catalog.pg_class child_tbl \
         JOIN pg_catalog.pg_namespace tbl_ns ON tbl_ns.oid = child_tbl.relnamespace \
         JOIN pg_catalog.pg_inherits tbl_edge \
           ON tbl_edge.inhrelid = child_tbl.oid AND tbl_edge.inhparent = $1::bigint::oid \
         JOIN pg_catalog.pg_index ci ON ci.indrelid = child_tbl.oid \
         JOIN pg_catalog.pg_class child_idx ON child_idx.oid = ci.indexrelid \
         JOIN pg_catalog.pg_namespace idx_ns ON idx_ns.oid = child_idx.relnamespace \
         JOIN pg_catalog.pg_inherits edge ON edge.inhrelid = child_idx.oid \
         WHERE tbl_ns.nspname = pg_catalog.current_schema() \
           AND child_tbl.relname = ANY($2) \
           AND edge.inhparent::bigint = ANY($3) \
           AND child_idx.relkind = 'i' \
         ORDER BY idx_ns.nspname, child_idx.relname",
    )
    .bind(parent_oid)
    .bind(new_children)
    .bind(&parent_index_oids)
    .fetch_all(&mut *conn)
    .await?;

    for row in rows {
        let parent_idx_oid: i64 = row.try_get("parent_idx_oid")?;
        let Some(tuning) = tuning_by_parent_index.get(&parent_idx_oid) else {
            continue;
        };
        let schema_name: String = row.try_get("schema_name")?;
        let index_name: String = row.try_get("index_name")?;
        let set_clause = tuning.to_set_clause()?;
        let sql = format!(
            "ALTER INDEX {} SET ({set_clause})",
            qualified_relation_name(&schema_name, &index_name)
        );
        execute_gin_ddl(conn, sql).await?;
    }
    Ok(())
}

async fn execute_gin_ddl(conn: &mut PgConnection, sql: String) -> Result<()> {
    // scope-lint: fleet: GIN storage parameter DDL is deployment-wide physical index maintenance
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gin_index_tuning_validates_bounds_and_formats_set_clause() {
        let valid = GinIndexTuning {
            fastupdate: Some(true),
            pending_list_limit_kb: Some(512),
        };
        assert_eq!(
            valid.to_set_clause().unwrap(),
            "fastupdate = on, gin_pending_list_limit = 512"
        );

        let fastupdate_off = GinIndexTuning {
            fastupdate: Some(false),
            pending_list_limit_kb: None,
        };
        assert_eq!(fastupdate_off.to_set_clause().unwrap(), "fastupdate = off");

        for invalid in [0, 63, MAX_GIN_PENDING_LIST_LIMIT_KB + 1] {
            let bad = GinIndexTuning {
                fastupdate: None,
                pending_list_limit_kb: Some(invalid),
            };
            assert!(bad.validate().is_err(), "expected {invalid} to fail");
        }
        assert!(GinIndexTuning::default().to_set_clause().is_err());
    }

    #[test]
    fn parses_reloptions_into_gin_index_tuning() {
        assert_eq!(GinIndexTuning::from_reloptions(&[]), None);
        assert_eq!(
            GinIndexTuning::from_reloptions(&[
                "gin_pending_list_limit=512".into(),
                "fastupdate=off".into(),
            ]),
            Some(GinIndexTuning {
                fastupdate: Some(false),
                pending_list_limit_kb: Some(512),
            })
        );
        assert_eq!(
            GinIndexTuning::from_reloptions(&["gin_pending_list_limit=256".into()]),
            Some(GinIndexTuning {
                fastupdate: None,
                pending_list_limit_kb: Some(256),
            })
        );
    }

    #[test]
    fn needs_alter_skips_matching_settings_and_empty_resets() {
        let want_limit = GinIndexTuning {
            fastupdate: None,
            pending_list_limit_kb: Some(512),
        };
        assert!(needs_alter(false, want_limit, &[]));
        assert!(!needs_alter(
            false,
            want_limit,
            &["gin_pending_list_limit=512".into()]
        ));
        assert!(!needs_alter(
            false,
            want_limit,
            &["fastupdate=off".into(), "gin_pending_list_limit=512".into()]
        ));
        assert!(needs_alter(
            false,
            want_limit,
            &["gin_pending_list_limit=256".into()]
        ));

        let want_both = GinIndexTuning {
            fastupdate: Some(true),
            pending_list_limit_kb: Some(512),
        };
        assert!(needs_alter(
            false,
            want_both,
            &["gin_pending_list_limit=512".into()]
        ));
        assert!(!needs_alter(
            false,
            want_both,
            &["fastupdate=on".into(), "gin_pending_list_limit=512".into()]
        ));

        assert!(!needs_alter(true, GinIndexTuning::default(), &[]));
        assert!(!needs_alter(
            true,
            GinIndexTuning::default(),
            &["fillfactor=90".into()]
        ));
        assert!(needs_alter(
            true,
            GinIndexTuning::default(),
            &["gin_pending_list_limit=512".into()]
        ));
        assert!(needs_alter(
            true,
            GinIndexTuning::default(),
            &["fastupdate=off".into()]
        ));
    }

    #[test]
    fn jittered_retry_delay_stays_within_bounded_exponential_window() {
        for base_ms in [
            MIN_GIN_LOCK_RETRY_BACKOFF_MS,
            DEFAULT_GIN_LOCK_RETRY_BACKOFF_MS,
            MAX_GIN_LOCK_RETRY_BACKOFF_MS,
        ] {
            for retry_index in 0..=15 {
                let cap = base_ms
                    .saturating_mul(1u64 << retry_index.min(10))
                    .min(MAX_GIN_LOCK_RETRY_BACKOFF_MS);
                let floor = cap / 2;
                for _ in 0..16 {
                    let delay = jittered_retry_delay_ms(base_ms, retry_index);
                    assert!(
                        (floor..=cap).contains(&delay),
                        "delay {delay} outside [{floor}, {cap}] for base={base_ms} retry={retry_index}"
                    );
                }
            }
        }
    }

    #[test]
    fn rollover_warnings_cover_uniform_and_mixed_leaf_configurations() {
        let tune_512 = Some(GinIndexTuning {
            fastupdate: None,
            pending_list_limit_kb: Some(512),
        });
        let tune_256 = Some(GinIndexTuning {
            fastupdate: None,
            pending_list_limit_kb: Some(256),
        });

        assert!(rollover_warnings("idx_events_tags_gin", &[]).is_empty());
        assert!(
            rollover_warnings("idx_events_tags_gin", &[("events_p_past".into(), tune_512)])
                .is_empty()
        );
        assert!(rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p_past".into(), None),
                ("events_p_future".into(), None),
            ]
        )
        .is_empty());
        assert!(rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p_past".into(), tune_512),
                ("events_p_future".into(), tune_512),
            ]
        )
        .is_empty());

        let default_catch_all = rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p_past".into(), tune_512),
                ("events_p2027_01".into(), None),
                ("events_p_future".into(), None),
            ],
        );
        assert_eq!(default_catch_all.len(), 2, "{default_catch_all:?}");
        assert!(default_catch_all[0].contains("events_p2027_01"));
        assert!(default_catch_all[0].contains("events_p_future"));
        assert!(default_catch_all[1].contains("events_p_future uses PostgreSQL defaults"));

        let tuned_catch_all = rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p_past".into(), None),
                ("events_p_future".into(), tune_256),
            ],
        );
        assert_eq!(tuned_catch_all.len(), 2, "{tuned_catch_all:?}");
        assert!(tuned_catch_all[0].contains("events_p_past"));
        assert!(tuned_catch_all[1].contains("only inherit from replaced catch-all events_p_future"));

        let no_catch_all = rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p2026_12".into(), tune_512),
                ("events_p2027_01".into(), None),
            ],
        );
        assert_eq!(no_catch_all.len(), 2, "{no_catch_all:?}");
        assert!(no_catch_all[1]
            .contains("newly created future partitions will use PostgreSQL defaults"));

        let mixed_non_default = rollover_warnings(
            "idx_events_tags_gin",
            &[
                ("events_p_past".into(), tune_512),
                ("events_p_future".into(), tune_256),
            ],
        );
        assert_eq!(mixed_non_default.len(), 1, "{mixed_non_default:?}");
        assert!(mixed_non_default[0].contains("mixed non-default"));
        assert!(mixed_non_default[0].contains("events_p_future"));
    }

    #[test]
    fn apply_projected_merges_only_requested_fields() {
        let existing = Some(GinIndexTuning {
            fastupdate: Some(false),
            pending_list_limit_kb: Some(512),
        });
        let update_limit = GinIndexTuning {
            fastupdate: None,
            pending_list_limit_kb: Some(256),
        };
        assert_eq!(
            update_limit.apply_projected(existing),
            Some(GinIndexTuning {
                fastupdate: Some(false),
                pending_list_limit_kb: Some(256),
            })
        );
        assert_eq!(GinIndexTuning::default().apply_projected(None), None);
    }
}

#[cfg(test)]
mod postgres_tests;
