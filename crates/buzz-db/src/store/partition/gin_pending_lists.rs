//! Explicit operator maintenance for GIN write buffers, using catalog OIDs only.

use std::time::Instant;

use buzz_datastore_tracing::datastore_span;
use serde::Serialize;
use sqlx::{postgres::types::Oid, Row};

use crate::{
    error::{DbError, Result},
    Db,
};

/// Options for explicit, deployment-wide GIN pending-list maintenance.
#[derive(Debug, Clone)]
pub struct GinPendingListCleanOptions {
    /// Unqualified GIN index name in the connection's current schema.
    pub index: String,
    /// Optional leaf table or leaf index name to clean exclusively.
    pub partition: Option<String>,
    /// Inspect sizes without flushing any pending list.
    pub dry_run: bool,
    /// Per-statement budget, including lock acquisition; must be 1..=600 seconds.
    pub statement_timeout_secs: u64,
}

impl Default for GinPendingListCleanOptions {
    fn default() -> Self {
        Self {
            index: "idx_events_tags_gin".into(),
            partition: None,
            dry_run: false,
            statement_timeout_secs: 60,
        }
    }
}

/// Result for one catalog-resolved leaf index. Failures do not hide prior work.
#[derive(Debug, Serialize)]
pub struct GinPendingListCleanIndex {
    /// Schema containing the leaf index and its table.
    pub schema_name: String,
    /// Leaf index name.
    pub index_name: String,
    /// Indexed table name.
    pub table_name: String,
    /// Main-fork size immediately before the attempted cleanup, if available.
    pub size_before_bytes: Option<i64>,
    /// Pending pages merged, NOT bytes (PostgreSQL's native return unit).
    pub pages_cleaned: u64,
    /// Elapsed time for this leaf's transaction in milliseconds.
    pub duration_ms: u64,
    /// Cleanup or concurrent-drop failure; absent on success or a dry run.
    pub error: Option<String>,
}

/// JSON-serializable aggregate of an explicit GIN maintenance run.
#[derive(Debug, Serialize)]
pub struct GinPendingListCleanReport {
    /// Whether this was a non-mutating size inspection.
    pub dry_run: bool,
    /// Number of leaf indexes selected from the catalog.
    pub indexes_matched: usize,
    /// Successfully committed cleanup calls (including already-empty lists).
    pub indexes_cleaned: usize,
    /// Sum of pending pages merged by successful calls, NOT bytes.
    pub total_pages_cleaned: u64,
    /// Per-leaf results, ordered by schema and index name.
    pub indexes: Vec<GinPendingListCleanIndex>,
}

impl Db {
    /// Flushes GIN pending lists on the writer, one bounded transaction per leaf.
    ///
    /// This is index maintenance, not a tenant data mutation. The connection must
    /// own each index (or have equivalent PostgreSQL privileges). A failure on one
    /// leaf is reported without retrying it or hiding earlier completed leaves.
    #[datastore_span(name = "clean_gin_pending_lists", system = "postgresql")]
    pub async fn clean_gin_pending_lists(
        &self,
        opts: GinPendingListCleanOptions,
    ) -> Result<GinPendingListCleanReport> {
        if !(1..=600).contains(&opts.statement_timeout_secs) {
            return Err(DbError::InvalidData(
                "statement_timeout_secs must be between 1 and 600".into(),
            ));
        }
        let timeout = format!("{}s", opts.statement_timeout_secs);
        let mut discovery = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *discovery)
            .await?;
        sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
            .bind(&timeout)
            .execute(&mut *discovery)
            .await?;
        let root: Option<Oid> = sqlx::query_scalar(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
             JOIN pg_catalog.pg_am am ON am.oid=c.relam \
             WHERE n.nspname=current_schema() AND c.relname=$1 \
             AND c.relkind IN ('i','I') AND am.amname='gin'",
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
                 SELECT h.inhrelid FROM pg_catalog.pg_inherits h JOIN tree ON h.inhparent=tree.oid \
             ) \
             SELECT c.oid, n.nspname::text AS schema_name, c.relname::text AS index_name, \
                    t.relname::text AS table_name, \
                    (n.nspname=current_schema() AND tn.nspname=current_schema() \
                     AND am.amname='gin' AND i.indisvalid AND i.indisready AND i.indislive) AS usable \
             FROM tree JOIN pg_catalog.pg_class c ON c.oid=tree.oid \
             JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
             JOIN pg_catalog.pg_index i ON i.indexrelid=c.oid \
             JOIN pg_catalog.pg_class t ON t.oid=i.indrelid \
             JOIN pg_catalog.pg_namespace tn ON tn.oid=t.relnamespace \
             JOIN pg_catalog.pg_am am ON am.oid=c.relam \
             WHERE c.relkind='i' \
               AND ($2::text IS NULL OR c.relname=$2 OR t.relname=$2) \
             ORDER BY n.nspname,c.relname",
        ).bind(root).bind(&opts.partition).fetch_all(&mut *discovery).await?;
        if rows.is_empty() {
            return Err(DbError::InvalidData(
                "no leaf GIN indexes matched the index/partition selection".into(),
            ));
        }
        // Validate the entire selection before making even the first write.
        for row in &rows {
            if !row.try_get::<bool, _>("usable")? {
                return Err(DbError::InvalidData("selected leaf must be a valid, ready, live GIN index and table in the current schema".into()));
            }
        }
        discovery.commit().await?;

        let mut report = GinPendingListCleanReport {
            dry_run: opts.dry_run,
            indexes_matched: rows.len(),
            indexes_cleaned: 0,
            total_pages_cleaned: 0,
            indexes: Vec::with_capacity(rows.len()),
        };
        for row in rows {
            let oid: Oid = row.try_get("oid")?;
            let started = Instant::now();
            let mut item = GinPendingListCleanIndex {
                schema_name: row.try_get("schema_name")?,
                index_name: row.try_get("index_name")?,
                table_name: row.try_get("table_name")?,
                size_before_bytes: None,
                pages_cleaned: 0,
                duration_ms: 0,
                error: None,
            };
            let result: Result<u64> = async {
                let mut tx = self.pool.begin().await?;
                if opts.dry_run {
                    sqlx::query("SET TRANSACTION READ ONLY")
                        .execute(&mut *tx)
                        .await?;
                }
                sqlx::query("SELECT pg_catalog.set_config('statement_timeout', $1, true)")
                    .bind(&timeout)
                    .execute(&mut *tx)
                    .await?;
                item.size_before_bytes = Some(
                    sqlx::query_scalar::<_, i64>(
                        "SELECT pg_catalog.pg_relation_size($1::oid::regclass)",
                    )
                    .bind(oid)
                    .fetch_one(&mut *tx)
                    .await?,
                );
                let pages = if opts.dry_run {
                    0
                } else {
                    let pages: i64 = sqlx::query_scalar(
                        "SELECT pg_catalog.gin_clean_pending_list($1::oid::regclass)",
                    )
                    .bind(oid)
                    .fetch_one(&mut *tx)
                    .await?;
                    u64::try_from(pages)
                        .map_err(|_| DbError::InvalidData("negative pending-page count".into()))?
                };
                tx.commit().await?;
                Ok(pages)
            }
            .await;
            match result {
                Ok(pages) => {
                    item.pages_cleaned = pages;
                    report.total_pages_cleaned += pages;
                    if !opts.dry_run {
                        report.indexes_cleaned += 1;
                    }
                }
                Err(error) => item.error = Some(error.to_string()),
            }
            item.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            report.indexes.push(item);
        }
        Ok(report)
    }
}

#[cfg(test)]
mod postgres_tests;
