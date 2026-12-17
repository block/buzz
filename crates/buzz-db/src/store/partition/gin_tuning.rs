//! Bounded online storage-parameter tuning for GIN indexes on `events`.
//!
//! PostgreSQL forbids `ALTER INDEX <parent> SET (...)` on partitioned indexes
//! (`relkind = 'I'`). Tuning `gin_pending_list_limit` or `fastupdate` on a
//! partitioned GIN index like `idx_events_tags_gin` therefore applies per leaf
//! index (`relkind = 'i'`), each in its own short bounded transaction, and
//! partition maintenance propagates the active tuning to newly created monthly
//! partitions and replacement catch-alls so future partitions never regress to
//! PostgreSQL's 4 MiB default pending list.

use std::collections::HashMap;
use std::time::Instant;

use buzz_datastore_tracing::datastore_span;
use serde::Serialize;
use sqlx::{postgres::types::Oid, PgConnection, Row};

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

const MIN_LOCK_TIMEOUT_SECS: u64 = 1;
const MAX_LOCK_TIMEOUT_SECS: u64 = 30;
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
    /// Per-leaf `lock_timeout` in seconds (`1..=30`).
    pub lock_timeout_secs: u64,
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
            lock_timeout_secs: 2,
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
    /// `pg_class.reloptions` after the run (same as before on dry run).
    pub reloptions_after: Vec<String>,
    /// Pending pages merged after tuning (0 on dry run or when cleaning is skipped).
    pub pages_cleaned: u64,
    /// Elapsed time for this leaf's transaction in milliseconds.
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
    /// Number of leaf GIN indexes successfully updated.
    pub indexes_updated: usize,
    /// Total pending pages merged across updated leaves (PostgreSQL's native unit).
    pub total_pages_cleaned: u64,
    /// Per-leaf results ordered by schema and index name.
    pub indexes: Vec<GinIndexTuneLeaf>,
}

impl Db {
    /// Tune `fastupdate` and/or `gin_pending_list_limit` on each physical leaf
    /// of a GIN index, one bounded transaction per leaf.
    ///
    /// Uses OID-based recursive catalog expansion identical to
    /// [`Db::clean_gin_pending_lists`]. A failure on one leaf is recorded
    /// without hiding earlier completed leaves.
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
        if !(MIN_LOCK_TIMEOUT_SECS..=MAX_LOCK_TIMEOUT_SECS).contains(&opts.lock_timeout_secs) {
            return Err(DbError::InvalidData(format!(
                "lock_timeout_secs must be between {MIN_LOCK_TIMEOUT_SECS} and {MAX_LOCK_TIMEOUT_SECS}"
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

        let lock_timeout = format!("{}s", opts.lock_timeout_secs);
        let stmt_timeout = format!("{}s", opts.statement_timeout_secs);

        let mut discovery = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *discovery)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
            .bind(&stmt_timeout)
            .execute(&mut *discovery)
            .await?;
        let root: Option<Oid> = sqlx::query_scalar(
            "SELECT c.oid FROM pg_catalog.pg_class c \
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
        let root = root.ok_or_else(|| {
            DbError::InvalidData(format!(
                "GIN index not found in current schema: {:?}",
                opts.index
            ))
        })?;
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
            total_pages_cleaned: 0,
            indexes: Vec::with_capacity(rows.len()),
        };

        for row in rows {
            let oid: Oid = row.try_get("oid")?;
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
                pages_cleaned: 0,
                duration_ms: 0,
                error: None,
            };

            if !opts.dry_run {
                let Some(action) = alter_action.as_deref() else {
                    return Err(DbError::InvalidData(
                        "missing ALTER INDEX action for non-dry-run tune".into(),
                    ));
                };
                let alter_sql = format!(
                    "ALTER INDEX {} {action}",
                    qualified_relation_name(&schema_name, &index_name)
                );
                let alter_result: Result<Vec<String>> = async {
                    let mut tx = self.pool.begin().await?;
                    sqlx::query("SELECT pg_catalog.set_config('lock_timeout', $1, true)")
                        .bind(&lock_timeout)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
                        .bind(&stmt_timeout)
                        .execute(&mut *tx)
                        .await?;
                    execute_gin_ddl(&mut tx, alter_sql).await?;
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
                    Err(error) => leaf.error = Some(error.to_string()),
                }
            }

            leaf.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            report.indexes.push(leaf);
        }

        Ok(report)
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
        if let Some(first) = concrete[0].1 {
            if concrete.iter().all(|(_, t)| *t == Some(first)) {
                inherited.insert(parent_idx_oid, first);
                continue;
            }
        }
        if let Some(catch_all_name) = replaced_catch_all {
            if let Some((_, Some(catch_all_tuning))) =
                concrete.iter().find(|(tbl, _)| *tbl == catch_all_name)
            {
                inherited.insert(parent_idx_oid, *catch_all_tuning);
            }
        }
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
}

#[cfg(test)]
mod postgres_tests;
