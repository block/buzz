//! Embedded SQLx migrations for Buzz.
//!
//! Fresh deployments apply the checked-in additive SQL files under
//! `migrations/`. The multi-tenant rewrite begins from a clean consolidated
//! `0001`; legacy single-tenant cutover/backfill is a separate operator script,
//! not startup migration state.

use std::future::Future;

use sqlx::{Connection, PgConnection, PgPool};

use crate::deletion::SCHEMA_DESTRUCTION_LOCK_KEY;
use crate::Result;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Run all pending Buzz database migrations.
///
/// The entire run holds the exclusive [`SCHEMA_DESTRUCTION_LOCK_KEY`] session
/// lock, serializing schema changes against destructive deletion transactions
/// (which take the shared counterpart while they validate the live catalog
/// and act on it). Every migration statement executes on the same backend
/// that owns the lock — see [`with_exclusive_schema_destruction_lock`] for
/// why that binding, not the explicit unlock, is the safety contract.
/// Migration execution must never bypass this wrapper — a source lint
/// (`migration_execution_cannot_bypass_schema_destruction_lock`) enforces
/// that `MIGRATOR.run` has no other call site.
pub async fn run_migrations(pool: &PgPool) -> Result<()> {
    with_exclusive_schema_destruction_lock(pool, |mut conn| async move {
        let outcome = run_migrations_locked(&mut conn).await;
        (conn, outcome)
    })
    .await
}

#[cfg(test)]
pub(crate) async fn run_migrations_through(pool: &PgPool, target: i64) -> Result<()> {
    with_exclusive_schema_destruction_lock(pool, |mut conn| async move {
        let outcome = async {
            reject_legacy_nip_rs_cardinality_ambiguity(&mut conn).await?;
            MIGRATOR.run_to(target, &mut conn).await?;
            Ok(())
        }
        .await;
        (conn, outcome)
    })
    .await
}

/// Add later schema required by the deletion catalog to fixtures that retain
/// the historical fence objects. These fixtures never migrate further.
#[cfg(test)]
pub(crate) async fn add_catalog_schema_after_fence_retirement(pool: &PgPool) -> Result<()> {
    // Tenant tables (0106, 0107) and upload lease attribution (0111).
    for version in [106, 107, 111] {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == version)
            .ok_or_else(|| crate::DbError::InvalidData(format!("no migration {version}")))?;
        sqlx::raw_sql(migration.sql.as_str()).execute(pool).await?;
    }
    Ok(())
}

async fn run_migrations_locked(conn: &mut PgConnection) -> Result<()> {
    reject_legacy_nip_rs_cardinality_ambiguity(conn).await?;
    for (version, doc, indexes) in INLINE_INDEX_BUILDS {
        MIGRATOR.run_to(version - 1, &mut *conn).await?;
        build_indexes_before_migration(conn, *version, doc, indexes).await?;
    }
    MIGRATOR.run(&mut *conn).await?;
    Ok(())
}

/// Indexes that a migration verifies but refuses to build on a populated
/// table, keyed by that migration's version, with the document that describes
/// its concurrent prebuild, as `(name, definition)`.
///
/// Migrations 0076, 0078 and 0081 are checksum-frozen and expect every
/// populated database to prebuild these indexes with `CREATE INDEX
/// CONCURRENTLY`. Startup migration builds a missing index here instead, under
/// the same bounded budgets 0049 uses, so a small populated database upgrades
/// like an empty one and a large one still fails closed. `CONCURRENTLY` is not
/// used: a replica blocked on the migration lock holds a snapshot that a
/// concurrent build would wait for. New migrations build their own indexes
/// inline (docs/database.md Rule 6); the `frozen_prebuild_guards_have_inline_builds`
/// test keeps this list equal to the migrations that refuse populated tables.
type InlineIndexBuilds = &'static [(&'static str, &'static str)];

const INLINE_INDEX_BUILDS: &[(i64, &str, InlineIndexBuilds)] = &[
    (
        76,
        "docs/artifact-sync-deployment.md",
        &[(
            "idx_artifact_revisions_artifact",
            "CREATE INDEX idx_artifact_revisions_artifact \
             ON public.artifact_revisions (community_id, artifact_id)",
        )],
    ),
    (
        78,
        "docs/artifact-sync-deployment.md",
        &[
            (
                "artifact_heads_modified",
                "CREATE INDEX artifact_heads_modified \
                 ON public.artifact_heads (community_id, modified_at, artifact_id)",
            ),
            (
                "artifact_heads_channel",
                "CREATE INDEX artifact_heads_channel \
                 ON public.artifact_heads (community_id, channel_id, artifact_id)",
            ),
            (
                "channel_members_sync",
                "CREATE INDEX channel_members_sync \
                 ON public.channel_members (community_id, pubkey, sync_modified_at, channel_id)",
            ),
            (
                "artifact_revisions_moves",
                "CREATE INDEX artifact_revisions_moves \
                 ON public.artifact_revisions (community_id, modified_at, event_id) \
                 WHERE source_channel_id IS NOT NULL",
            ),
        ],
    ),
    (
        81,
        "docs/profile-search.md",
        &[(
            "idx_nip_fi_profile_heads_names",
            // The exact pg_get_indexdef form migration 0081 verifies.
            r#"CREATE INDEX idx_nip_fi_profile_heads_names ON public.nip_fi_profile_heads USING gin (to_tsvector('simple'::regconfig, ((((COALESCE((jsonb_path_query_first(event, 'strict $."tags"[*]?(@[0] == "display_name")[1]'::jsonpath, '{}'::jsonb, true) #>> '{}'::text[]), ''::text) || ' '::text) || COALESCE((jsonb_path_query_first(event, 'strict $."tags"[*]?(@[0] == "username")[1]'::jsonpath, '{}'::jsonb, true) #>> '{}'::text[]), ''::text)) || ' '::text) || COALESCE((jsonb_path_query_first(event, 'strict $."tags"[*]?(@[0] == "full_name")[1]'::jsonpath, '{}'::jsonb, true) #>> '{}'::text[]), ''::text))))"#,
        )],
    ),
];

/// Build each missing index in `indexes` in its own bounded transaction
/// unless migration `version` is already recorded, so no build holds its
/// writer-conflicting lock past its own budget. An existing index, valid or
/// not, is left for the migration to verify, and is skipped before
/// `CREATE INDEX` so a prebuilt deployment never requests that lock.
async fn build_indexes_before_migration(
    conn: &mut PgConnection,
    version: i64,
    doc: &str,
    indexes: InlineIndexBuilds,
) -> Result<()> {
    let applied: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM _sqlx_migrations WHERE version = $1)")
            .bind(version)
            .fetch_one(&mut *conn)
            .await?;
    if applied {
        return Ok(());
    }
    let build = async {
        for (name, definition) in indexes {
            let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(format!("public.{name}"))
                .fetch_one(&mut *conn)
                .await?;
            if !exists {
                let mut tx = conn.begin().await?;
                sqlx::raw_sql("SET LOCAL lock_timeout = '1s'; SET LOCAL statement_timeout = '5s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::raw_sql(*definition).execute(&mut *tx).await?;
                tx.commit().await?;
            }
        }
        Ok::<(), sqlx::Error>(())
    };
    build.await.map_err(|error| {
        // Only a lock or statement timeout means the table is too large or
        // too busy for the startup budget; pass any other failure through.
        let over_budget = error
            .as_database_error()
            .and_then(|db| db.code())
            .is_some_and(|code| code == "55P03" || code == "57014");
        if !over_budget {
            return error.into();
        }
        crate::DbError::InvalidData(format!(
            "migration {version} blocked: building its indexes within the startup budget failed \
             ({error}); prebuild them concurrently as described in {doc}, then retry"
        ))
    })
}

/// Run `op` while holding the exclusive schema/destruction session lock.
///
/// `op` receives ownership of the detached connection that owns the advisory
/// lock and must run every statement on it, handing the same connection back
/// with its outcome. That same-backend lifetime — not the explicit unlock —
/// is the safety contract: PostgreSQL releases a session lock only when its
/// backend finishes, so cancelling this future (dropping the connection while
/// a migration statement is still executing server-side) cannot expose the
/// lock to shared destructive holders before that statement's backend
/// terminates. On completion the lock is explicitly released on the returned
/// connection (success and error alike) and the connection is closed, never
/// returning a locked session to the pool.
pub(crate) async fn with_exclusive_schema_destruction_lock<T, F, Fut>(
    pool: &PgPool,
    op: F,
) -> Result<T>
where
    F: FnOnce(PgConnection) -> Fut,
    Fut: Future<Output = (PgConnection, Result<T>)>,
{
    let mut lock_conn = crate::observability::acquire_writer_with_legacy_metrics(
        pool,
        crate::observability::WriterOperation::Bootstrap,
    )
    .await?
    .detach();
    // This dedicated connection intentionally waits for the current migration
    // or schema-destruction owner and may then run long DDL. Exempt those two
    // phases from runtime lock/statement budgets. Keep the idle-in-transaction
    // timeout: a client wedged idle mid-migration is still a lock holder that
    // should be reaped. The detached connection is closed below and never
    // returns these session settings to the pool.
    sqlx::raw_sql("SET lock_timeout = 0; SET statement_timeout = 0")
        .execute(&mut lock_conn)
        .await?;
    crate::observability::observe_advisory_lock(
        crate::observability::LockType::MigrationSchemaSafety,
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
            .execute(&mut lock_conn),
    )
    .await?;
    let (mut lock_conn, outcome) = op(lock_conn).await;
    let unlock = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
        .execute(&mut lock_conn)
        .await;
    let _ = lock_conn.close().await;
    let value = outcome?;
    unlock?;
    Ok(value)
}

/// Migration 0007 is checksum-frozen and predates exact NIP-RS tag-cardinality
/// enforcement. A populated database still on 0001-0006 must not let 0007
/// irreversibly purge duplicate-tag history. Fail before sqlx starts its
/// migration transaction so an operator can inspect and repair those rows.
async fn reject_legacy_nip_rs_cardinality_ambiguity(conn: &mut PgConnection) -> Result<()> {
    let migrations_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(&mut *conn)
            .await?;
    if migrations_table.is_none() {
        return Ok(());
    }
    let applied: Option<i64> =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&mut *conn)
            .await?;
    if applied.is_none_or(|version| version >= 7) {
        return Ok(());
    }

    let ambiguous: bool = sqlx::query_scalar(
        "SELECT EXISTS (\
             SELECT 1 FROM events e \
             WHERE e.kind = 30078 \
               AND e.d_tag ~ '^read-state:[0-9a-f]{32}$' \
               AND (\
                   jsonb_typeof(e.tags) IS DISTINCT FROM 'array' \
                   OR (\
                       EXISTS (\
                           SELECT 1 FROM jsonb_array_elements(\
                               CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END\
                           ) tag \
                           WHERE tag = '[\"t\", \"read-state\"]'::jsonb\
                       ) \
                       AND (\
                           (SELECT count(*) FROM jsonb_array_elements(\
                               CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END\
                            ) tag \
                            WHERE jsonb_typeof(tag) = 'array' \
                              AND tag->0 = '\"d\"'::jsonb) <> 1 \
                           OR NOT EXISTS (\
                               SELECT 1 FROM jsonb_array_elements(\
                                   CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END\
                               ) tag \
                               WHERE jsonb_typeof(tag) = 'array' \
                                 AND jsonb_array_length(tag) >= 2 \
                                 AND jsonb_typeof(tag->1) = 'string' \
                                 AND tag->>0 = 'd' \
                                 AND tag->>1 = e.d_tag\
                           ) \
                           OR (SELECT count(*) FROM jsonb_array_elements(\
                               CASE WHEN jsonb_typeof(e.tags) = 'array' THEN e.tags ELSE '[]'::jsonb END\
                           ) tag WHERE tag = '[\"t\", \"read-state\"]'::jsonb) <> 1\
                       )\
                   )\
               )\
         )",
    )
    .fetch_one(conn)
    .await?;

    if ambiguous {
        return Err(crate::DbError::InvalidData(
            "NIP-RS migration blocked: pre-0007 database contains kind-30078 rows with ambiguous d/t tag cardinality; repair or remove those nonconforming rows before retrying"
                .into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "follow_up_retirement_tests.rs"]
mod retirement_postgres_tests;

#[cfg(test)]
#[path = "media_index_prebuild_postgres_tests.rs"]
mod media_index_prebuild_postgres_tests;

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;
    use std::{
        collections::BTreeSet,
        fs,
        path::{Path, PathBuf},
    };

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    /// Connection parameters parsed out of a PostgreSQL URL so the parity test
    /// can pass them to the `bin/pgschema` binary, which
    /// takes discrete `--host/--port/--user/--password/--db` flags rather than a
    /// URL. Only the shapes this test emits (`BUZZ_TEST_DATABASE_URL` /
    /// `DATABASE_URL` / `TEST_DB_URL`) are supported.
    struct PgConn {
        host: String,
        port: u16,
        user: String,
        password: String,
    }

    fn parse_pg_url(url: &str) -> PgConn {
        let opts: sqlx::postgres::PgConnectOptions =
            url.parse().expect("parse postgres connection url");
        PgConn {
            host: opts.get_host().to_owned(),
            port: opts.get_port(),
            user: opts.get_username().to_owned(),
            password: parse_pg_password(url),
        }
    }

    /// `PgConnectOptions` intentionally does not expose the password via a
    /// getter, so read it straight out of the URL authority. Falls back to the
    /// `PGPASSWORD` env var, then empty.
    fn parse_pg_password(url: &str) -> String {
        url.split_once("://")
            .and_then(|(_, rest)| rest.split_once('@'))
            .map(|(authority, _)| authority)
            .and_then(|authority| authority.split_once(':'))
            .map(|(_, pass)| pass.to_owned())
            .or_else(|| std::env::var("PGPASSWORD").ok())
            .unwrap_or_default()
    }

    /// Runs `bin/pgschema <command>` against `db`, which doubles as the plan
    /// database (`--plan-*`): that avoids the embedded-Postgres download and
    /// matches start-relay-for-tests.sh. Runs from the repository root, like
    /// every pgschema caller, so `.pgschemaignore` applies.
    fn pgschema(conn: &PgConn, db: &str, command: &[&str]) -> std::process::Output {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let port = conn.port.to_string();
        std::process::Command::new(repo_root.join("bin/pgschema"))
            .current_dir(&repo_root)
            .args(command)
            .args([
                "--file",
                "schema/schema.sql",
                "--host",
                &conn.host,
                "--port",
                &port,
                "--user",
                &conn.user,
                "--password",
                &conn.password,
                "--db",
                db,
                "--plan-host",
                &conn.host,
                "--plan-port",
                &port,
                "--plan-user",
                &conn.user,
                "--plan-password",
                &conn.password,
                "--plan-db",
                db,
            ])
            .output()
            .expect("run bin/pgschema (hermit env required)")
    }

    /// Dated monthlies `schema/partitions/` declares, e.g. `events_p2026_01`.
    fn declared_monthlies() -> BTreeSet<String> {
        let dir = crate::test_support::desired_state_schema_dir().join("partitions");
        let mut names = BTreeSet::new();
        for entry in fs::read_dir(&dir).expect("read schema/partitions") {
            let sql = fs::read_to_string(entry.expect("partition file").path())
                .expect("read partition file");
            names.extend(
                sql.lines()
                    .filter_map(|line| line.strip_prefix("CREATE TABLE "))
                    .filter_map(|rest| rest.split_whitespace().next())
                    .filter(|name| {
                        name.rsplit_once("_p").is_some_and(|(_, month)| {
                            month.starts_with(|c: char| c.is_ascii_digit())
                        })
                    })
                    .map(str::to_owned),
            );
        }
        names
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ConstraintKind {
        PrimaryKey,
        Unique,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ConstraintLint {
        table: String,
        kind: ConstraintKind,
        description: String,
        columns: Vec<String>,
    }

    /// Concatenated SQL of every embedded migration, in version order.
    ///
    /// The tenant-isolation lints must cover objects introduced by *any*
    /// migration, not just the consolidated `0001`. Concatenating keeps that
    /// coverage honest as additive migrations (e.g. `0002_git_repo_names`) land.
    fn migration_sql() -> String {
        let mut migrations: Vec<_> = MIGRATOR.iter().collect();
        migrations.sort_by_key(|migration| migration.version);
        assert!(
            !migrations.is_empty(),
            "at least the initial migration must exist"
        );
        migrations
            .iter()
            .map(|migration| migration.sql.as_ref())
            .collect::<Vec<&str>>()
            .join("\n")
    }

    fn strip_sql_comments(sql: &str) -> String {
        sql.lines()
            .map(|line| line.split_once("--").map_or(line, |(before, _)| before))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn normalize_sql(sql: &str) -> String {
        strip_sql_comments(sql)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase()
    }

    fn split_sql_statements(sql: &str) -> Vec<String> {
        let sql = strip_sql_comments(sql);
        let bytes = sql.as_bytes();
        let mut statements = Vec::new();
        let mut start = 0usize;
        let mut idx = 0usize;
        let mut in_single_quote = false;
        let mut in_dollar_quote = false;

        while idx < bytes.len() {
            match bytes[idx] {
                b'\'' if !in_dollar_quote => {
                    in_single_quote = !in_single_quote;
                    idx += 1;
                }
                b'$' if !in_single_quote && idx + 1 < bytes.len() && bytes[idx + 1] == b'$' => {
                    in_dollar_quote = !in_dollar_quote;
                    idx += 2;
                }
                b';' if !in_single_quote && !in_dollar_quote => {
                    let statement = sql[start..idx].trim();
                    if !statement.is_empty() {
                        statements.push(statement.to_owned());
                    }
                    start = idx + 1;
                    idx += 1;
                }
                _ => idx += 1,
            }
        }

        let tail = sql[start..].trim();
        if !tail.is_empty() {
            statements.push(tail.to_owned());
        }

        statements
    }

    fn find_matching_paren(sql: &str, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (offset, byte) in sql.as_bytes()[open..].iter().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(open + offset);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn split_top_level_csv(input: &str) -> Vec<String> {
        let mut parts = Vec::new();
        let mut start = 0usize;
        let mut depth = 0usize;
        for (idx, byte) in input.bytes().enumerate() {
            match byte {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    parts.push(input[start..idx].trim().to_owned());
                    start = idx + 1;
                }
                _ => {}
            }
        }
        let tail = input[start..].trim();
        if !tail.is_empty() {
            parts.push(tail.to_owned());
        }
        parts
    }

    fn identifier_after_keyword(statement: &str, keyword: &str) -> Option<String> {
        let lower = statement.to_ascii_lowercase();
        let keyword_pos = lower.find(keyword)?;
        let mut remainder = statement[keyword_pos + keyword.len()..].trim_start();
        for prefix in ["if not exists", "if exists", "only"] {
            if remainder.to_ascii_lowercase().starts_with(prefix) {
                remainder = remainder[prefix.len()..].trim_start();
            }
        }

        let identifier = remainder
            .split(|ch: char| ch.is_whitespace() || ch == '(')
            .next()?
            .trim_matches('"')
            .rsplit('.')
            .next()?
            .trim_matches('"')
            .to_ascii_lowercase();
        (!identifier.is_empty()).then_some(identifier)
    }

    fn first_parenthesized_columns(input: &str) -> Vec<String> {
        let Some(open) = input.find('(') else {
            return Vec::new();
        };
        let Some(close) = find_matching_paren(input, open) else {
            return Vec::new();
        };

        split_top_level_csv(&input[open + 1..close])
            .into_iter()
            .filter_map(|column| {
                let name = column
                    .trim()
                    .trim_matches('"')
                    .split_whitespace()
                    .next()?
                    .trim_matches('"')
                    .to_ascii_lowercase();
                (!name.is_empty()).then_some(name)
            })
            .collect()
    }

    fn column_definition_name(definition: &str) -> Option<String> {
        let trimmed = definition.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("constraint ")
            || lower.starts_with("primary key")
            || lower.starts_with("foreign key")
            || lower.starts_with("unique")
            || lower.starts_with("check ")
            || lower.starts_with("exclude ")
        {
            return None;
        }

        let name = trimmed
            .split_whitespace()
            .next()?
            .trim_matches('"')
            .to_ascii_lowercase();
        (!name.is_empty()).then_some(name)
    }

    fn create_table_body(statement: &str) -> Option<(String, Vec<String>)> {
        let table = identifier_after_keyword(statement, "create table")?;
        let open = statement.find('(')?;
        let close = find_matching_paren(statement, open)?;
        Some((table, split_top_level_csv(&statement[open + 1..close])))
    }

    fn create_table_definitions(sql: &str) -> Vec<(String, Vec<String>)> {
        split_sql_statements(sql)
            .into_iter()
            .filter_map(|statement| {
                let normalized = statement.trim_start().to_ascii_lowercase();
                if !normalized.starts_with("create table") || normalized.contains(" partition of ")
                {
                    return None;
                }
                create_table_body(&statement)
            })
            .collect()
    }

    fn create_tables(sql: &str) -> BTreeSet<String> {
        create_table_definitions(sql)
            .into_iter()
            .map(|(table, _)| table)
            .collect()
    }

    fn table_has_not_null_community_id(definitions: &[String]) -> bool {
        definitions.iter().any(|definition| {
            column_definition_name(definition).as_deref() == Some("community_id")
                && normalize_sql(definition).contains("not null")
        })
    }

    fn operator_global_tables(sql: &str) -> BTreeSet<String> {
        let mut globals = BTreeSet::new();
        let normalized = normalize_sql(sql);
        let Some(insert_pos) = normalized.find("insert into _operator_global_tables") else {
            return globals;
        };

        for value in [
            "communities",
            "rate_limit_violations",
            "_operator_global_tables",
            "push_gateway_challenges",
            "push_gateway_installations",
            "push_gateway_delegations",
            "push_gateway_endpoint_quotas",
            "push_gateway_delivery_auth_replays",
            "push_gateway_delivery_request_replays",
            "product_feedback",
            "replica_heartbeat",
            "community_deletion_requests",
            "entity_deletion_approvals",
            "entity_deletion_requests",
            "entity_deletion_stage_history",
            "user_deletion_fences",
            "community_deletion_approvals",
            "community_deletion_checkpoints",
            "community_deletion_manifest_keys",
            "storage_taxonomy_sweeps",
            "community_serving_write_leases",
            "community_deletion_executor_heartbeats",
            "relay_operators",
            "relay_admin_actions",
            "relay_admin_outbox",
            "relay_operator_audit",
            "storage_accounting_snapshots",
            "operator_listener_pubkeys",
            "operator_listener_outbox",
            "community_auth_upgrades",
            "search_index_generations",
        ] {
            if normalized[insert_pos..].contains(&format!("'{value}'")) {
                globals.insert(value.to_owned());
            }
        }

        globals
    }

    fn scoped_tables(sql: &str) -> BTreeSet<String> {
        let globals = operator_global_tables(sql);
        create_tables(sql)
            .into_iter()
            .filter(|table| !globals.contains(table))
            .collect()
    }

    fn constraint_lint_for_definition(table: &str, definition: &str) -> Option<ConstraintLint> {
        let normalized = normalize_sql(definition);
        let definition_without_name = if normalized.starts_with("constraint ") {
            let after_constraint = definition
                .trim_start()
                .splitn(3, char::is_whitespace)
                .nth(2)
                .unwrap_or("");
            normalize_sql(after_constraint)
        } else {
            normalized.clone()
        };

        if definition_without_name.starts_with("primary key") {
            Some(ConstraintLint {
                table: table.to_owned(),
                kind: ConstraintKind::PrimaryKey,
                description: definition.to_owned(),
                columns: first_parenthesized_columns(&definition_without_name),
            })
        } else if definition_without_name.starts_with("unique") {
            Some(ConstraintLint {
                table: table.to_owned(),
                kind: ConstraintKind::Unique,
                description: definition.to_owned(),
                columns: first_parenthesized_columns(&definition_without_name),
            })
        } else if normalized.contains(" primary key") {
            column_definition_name(definition).map(|column| ConstraintLint {
                table: table.to_owned(),
                kind: ConstraintKind::PrimaryKey,
                description: definition.to_owned(),
                columns: vec![column],
            })
        } else if normalized.contains(" unique") {
            column_definition_name(definition).map(|column| ConstraintLint {
                table: table.to_owned(),
                kind: ConstraintKind::Unique,
                description: definition.to_owned(),
                columns: vec![column],
            })
        } else {
            None
        }
    }

    fn table_constraints(sql: &str, scoped_tables: &BTreeSet<String>) -> Vec<ConstraintLint> {
        create_table_definitions(sql)
            .into_iter()
            .filter(|(table, _)| scoped_tables.contains(table))
            .flat_map(|(table, definitions)| {
                definitions.into_iter().filter_map(move |definition| {
                    constraint_lint_for_definition(&table, &definition)
                })
            })
            .collect()
    }

    fn alter_table_constraints(sql: &str, scoped_tables: &BTreeSet<String>) -> Vec<ConstraintLint> {
        split_sql_statements(sql)
            .into_iter()
            .filter_map(|statement| {
                let normalized = normalize_sql(&statement);
                if !normalized.starts_with("alter table") {
                    return None;
                }

                let table = identifier_after_keyword(&statement, "alter table")?;
                if !scoped_tables.contains(&table) {
                    return None;
                }

                let add_pos = normalized.find(" add ")?;
                let definition = normalized[add_pos + " add ".len()..].trim();
                constraint_lint_for_definition(&table, definition)
            })
            .collect()
    }

    fn unique_indexes(sql: &str, scoped_tables: &BTreeSet<String>) -> Vec<ConstraintLint> {
        split_sql_statements(sql)
            .into_iter()
            .filter_map(|statement| {
                let normalized = normalize_sql(&statement);
                if !normalized.starts_with("create unique index") {
                    return None;
                }

                let lower_statement = statement.to_ascii_lowercase();
                let on_pos = lower_statement.find(" on ")?;
                let table = statement[on_pos + " on ".len()..]
                    .trim_start()
                    .split(|ch: char| ch.is_whitespace() || ch == '(')
                    .next()?
                    .trim_matches('"')
                    .rsplit('.')
                    .next()?
                    .trim_matches('"')
                    .to_ascii_lowercase();

                scoped_tables.contains(&table).then(|| ConstraintLint {
                    table,
                    kind: ConstraintKind::Unique,
                    description: statement.clone(),
                    columns: first_parenthesized_columns(&statement[on_pos + " on ".len()..]),
                })
            })
            .collect()
    }

    fn scoped_constraint_lints(sql: &str, scoped_tables: &BTreeSet<String>) -> Vec<ConstraintLint> {
        let mut constraints = table_constraints(sql, scoped_tables);
        constraints.extend(alter_table_constraints(sql, scoped_tables));
        constraints.extend(unique_indexes(sql, scoped_tables));
        constraints
    }

    fn is_allowed_partition_primary_key_exception(constraint: &ConstraintLint) -> bool {
        constraint.table == "delivery_log"
            && constraint.kind == ConstraintKind::PrimaryKey
            && constraint.columns == ["delivered_at", "id"]
    }

    fn scoped_constraint_violations(sql: &str) -> Vec<ConstraintLint> {
        let scoped_tables = scoped_tables(sql);
        scoped_constraint_lints(sql, &scoped_tables)
            .into_iter()
            .filter(|constraint| {
                if is_allowed_partition_primary_key_exception(constraint) {
                    return false;
                }
                constraint.columns.first().map(String::as_str) != Some("community_id")
            })
            .collect()
    }

    fn forbidden_channels_community_id_mutations(sql: &str) -> Vec<String> {
        split_sql_statements(sql)
            .into_iter()
            .filter(|statement| {
                let normalized = normalize_sql(statement);
                let updates_channels =
                    identifier_after_keyword(statement, "update").as_deref() == Some("channels");
                let update_assignments = normalized
                    .split_once(" set ")
                    .map(|(_, tail)| tail.split_once(" where ").map_or(tail, |(set, _)| set));
                let mutates_with_update = updates_channels
                    && update_assignments
                        .is_some_and(|assignments| assignments.contains("community_id"));
                let alters_channels = identifier_after_keyword(statement, "alter table").as_deref()
                    == Some("channels");
                let drops_channels = identifier_after_keyword(statement, "drop table").as_deref()
                    == Some("channels");
                let drops_or_rewrites_column = alters_channels
                    && (normalized.contains("drop column community_id")
                        || normalized.contains("alter column community_id")
                        || normalized.contains("rename column community_id")
                        || normalized.contains("rename community_id")
                        || normalized.contains("drop trigger")
                        || normalized.contains("disable trigger"));

                mutates_with_update || drops_or_rewrites_column || drops_channels
            })
            .collect()
    }

    /// Migrations up to this one created, then dropped, every trigger,
    /// function and foreign key. docs/database.md Rules 1 and 2 forbid later
    /// migrations from adding any.
    const LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION: i64 = 104;

    /// The last migration that writes rows. docs/database.md Rule 3 forbids
    /// later migrations from writing any.
    const LAST_MIGRATION_WITH_DATA_WRITES: i64 = 55;

    /// The words of `sql` as `(line, WORD)`, read the way PostgreSQL reads
    /// them. `--` and nested `/* */` comments are whitespace. Quoted
    /// identifiers and string literals are data, except a literal passed to
    /// `EXECUTE` or `format(`, which is SQL. Dollar-quoted bodies, such as a
    /// `DO` block, are SQL. Each `;` is a word too, and the words of a nested
    /// body sit between [`BODY_START`] and [`BODY_END`], so a check can find
    /// where a statement ends and tell top-level SQL from a `DO` block.
    fn sql_words(sql: &str, first_line: usize) -> Vec<(usize, String)> {
        let chars: Vec<char> = sql.chars().collect();
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let mut words: Vec<(usize, String)> = Vec::new();
        let mut line = first_line;
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            if c == '\n' {
                line += 1;
                i += 1;
            } else if c == '-' && next == Some('-') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            } else if c == '/' && next == Some('*') {
                let mut depth = 0;
                while i < chars.len() {
                    match (chars[i], chars.get(i + 1)) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        (ch, _) => {
                            line += usize::from(ch == '\n');
                            i += 1;
                        }
                    }
                }
            } else if c == '\'' || c == '"' {
                // `E'...'` strings take backslash escapes.
                let escapes = c == '\''
                    && i > 0
                    && chars[i - 1].eq_ignore_ascii_case(&'e')
                    && words.last().is_some_and(|(_, word)| word == "E");
                if escapes {
                    words.pop();
                }
                let start_line = line;
                let mut body = String::new();
                i += 1;
                while i < chars.len() {
                    let ch = chars[i];
                    line += usize::from(ch == '\n');
                    if escapes && ch == '\\' {
                        body.extend(chars.get(i + 1));
                        i += 2;
                    } else if ch == c && chars.get(i + 1) == Some(&c) {
                        body.push(c);
                        i += 2;
                    } else if ch == c {
                        i += 1;
                        break;
                    } else {
                        body.push(ch);
                        i += 1;
                    }
                }
                let runs_as_sql = c == '\''
                    && words
                        .last()
                        .is_some_and(|(_, word)| word == "EXECUTE" || word == "FORMAT");
                if runs_as_sql {
                    words.push((start_line, BODY_START.to_owned()));
                    words.extend(sql_words(&body, start_line));
                    words.push((line, BODY_END.to_owned()));
                }
            } else if c == '$' {
                // A `$tag$ ... $tag$` body is read as SQL on its own, so a
                // stray quote inside it cannot hide the rest of the file.
                let end = chars[i + 1..]
                    .iter()
                    .position(|&ch| !is_word(ch))
                    .map_or(chars.len(), |offset| i + 1 + offset);
                if chars.get(end) == Some(&'$') {
                    let delimiter = &chars[i..=end];
                    let body_start = end + 1;
                    let body_end = (body_start..chars.len())
                        .find(|&j| chars[j..].starts_with(delimiter))
                        .unwrap_or(chars.len());
                    let body: String = chars[body_start..body_end].iter().collect();
                    words.push((line, BODY_START.to_owned()));
                    words.extend(sql_words(&body, line));
                    line += body.matches('\n').count();
                    words.push((line, BODY_END.to_owned()));
                    i = (body_end + delimiter.len()).min(chars.len());
                } else {
                    i += 1;
                }
            } else if is_word(c) {
                let start = i;
                while i < chars.len() && is_word(chars[i]) {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                words.push((line, word.to_ascii_uppercase()));
            } else {
                if c == ';' {
                    words.push((line, ";".to_owned()));
                }
                i += 1;
            }
        }
        words
    }

    /// The [`sql_words`] marker before the words of a dollar-quoted body or
    /// an `EXECUTE` string.
    const BODY_START: &str = "$(";
    /// The [`sql_words`] marker after them.
    const BODY_END: &str = "$)";

    /// Each `(line, construct)` in `sql` that creates a trigger, function,
    /// procedure, rule or foreign key.
    fn forbidden_schema_objects(sql: &str) -> Vec<(usize, String)> {
        let tokens = sql_words(sql, 1);
        let mut found = Vec::new();
        for (i, (line, token)) in tokens.iter().enumerate() {
            let rest = tokens[i + 1..].iter().map(|(_, t)| t.as_str());
            let construct = match token.as_str() {
                "REFERENCES" => Some("REFERENCES".to_owned()),
                "FOREIGN" if rest.clone().next() == Some("KEY") => Some("FOREIGN KEY".to_owned()),
                "CREATE" => {
                    let mut words = vec!["CREATE"];
                    words.extend(
                        rest.take_while(|t| {
                            matches!(*t, "OR" | "REPLACE" | "CONSTRAINT" | "EVENT")
                        }),
                    );
                    let object = tokens.get(i + words.len()).map(|(_, t)| t.as_str());
                    object
                        .filter(|t| matches!(*t, "FUNCTION" | "PROCEDURE" | "TRIGGER" | "RULE"))
                        .map(|object| {
                            words.push(object);
                            words.join(" ")
                        })
                }
                _ => None,
            };
            found.extend(construct.map(|construct| (*line, construct)));
        }
        found
    }

    /// Each `(line, statement)` in `sql` that writes rows, which
    /// docs/database.md Rule 3 forbids in a migration: `UPDATE … SET`,
    /// `DELETE FROM`, `MERGE INTO`, `TRUNCATE`, an `INSERT` whose rows are not
    /// a `VALUES` list of constants or `DEFAULT VALUES`, and `CREATE TABLE …
    /// AS`, top-level `SELECT … INTO` or `CREATE MATERIALIZED VIEW`, which
    /// fill a table from existing rows. Constant seed rows (`INSERT … VALUES`)
    /// are schema and pass. Privileges (`GRANT UPDATE ON`), row locks (`FOR
    /// UPDATE`), referential actions (`ON DELETE`) and PL/pgSQL `SELECT …
    /// INTO` a variable inside a `DO` block are not writes.
    fn migration_data_writes(sql: &str) -> Vec<(usize, String)> {
        let tokens = sql_words(sql, 1);
        let word = |i: usize| tokens.get(i).map_or("", |(_, t)| t.as_str());
        // The words from `start` to the end of their statement or body.
        let statement = |start: usize| {
            (start..tokens.len())
                .map(word)
                .take_while(|t| !matches!(*t, ";" | BODY_END))
        };
        let mut depth = 0usize;
        let mut found = Vec::new();
        for (i, (line, token)) in tokens.iter().enumerate() {
            match token.as_str() {
                BODY_START => depth += 1,
                BODY_END => depth = depth.saturating_sub(1),
                _ => {}
            }
            let prev = i.checked_sub(1).map_or("", word);
            let next = word(i + 1);
            let write = match token.as_str() {
                "UPDATE" if !matches!(prev, "ON" | "FOR" | "KEY") => (i + 1..i + 7)
                    .map(word)
                    .take_while(|t| !matches!(*t, "" | ";" | "ON" | "TO" | "FROM" | "WHERE"))
                    .any(|t| t == "SET")
                    .then(|| "UPDATE".to_owned()),
                "DELETE" if next == "FROM" => Some("DELETE FROM".to_owned()),
                "MERGE" if next == "INTO" => Some("MERGE INTO".to_owned()),
                "TRUNCATE" if prev != "ON" && next != "ON" => Some("TRUNCATE".to_owned()),
                "INSERT" if next == "INTO" => {
                    let source = statement(i + 2).find(|t| {
                        matches!(
                            *t,
                            "VALUES" | "DEFAULT" | "SELECT" | "WITH" | "TABLE" | "EXECUTE"
                        )
                    });
                    match source {
                        Some("VALUES") if statement(i + 2).any(|t| t == "SELECT") => {
                            Some("INSERT INTO … VALUES (SELECT …)".to_owned())
                        }
                        Some("VALUES" | "DEFAULT") => None,
                        Some(source) => Some(format!("INSERT INTO … {source}")),
                        None => Some("INSERT INTO".to_owned()),
                    }
                }
                // `INTO` after `INSERT` or `MERGE` is that statement's target,
                // as in `WITH c AS (SELECT …) INSERT INTO t …`.
                "SELECT"
                    if depth == 0
                        && statement(i).collect::<Vec<_>>().windows(2).any(|pair| {
                            pair[1] == "INTO" && !matches!(pair[0], "INSERT" | "MERGE")
                        }) =>
                {
                    Some("SELECT … INTO".to_owned())
                }
                "CREATE" => {
                    let mut j = i + 1;
                    while matches!(
                        word(j),
                        "OR" | "REPLACE" | "UNLOGGED" | "TEMP" | "TEMPORARY" | "GLOBAL" | "LOCAL"
                    ) {
                        j += 1;
                    }
                    match word(j) {
                        "MATERIALIZED" if word(j + 1) == "VIEW" => {
                            Some("CREATE MATERIALIZED VIEW".to_owned())
                        }
                        "TABLE" => {
                            j += 1;
                            if word(j) == "IF" {
                                j += 3;
                            }
                            // `name AS` or `schema.name AS`.
                            (word(j + 1) == "AS" || word(j + 2) == "AS")
                                .then(|| "CREATE TABLE … AS".to_owned())
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            found.extend(write.map(|write| (*line, write)));
        }
        found
    }

    /// Every migration file after `version`, as `(name, sql)` in order.
    fn migrations_after(version: i64) -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read migrations/")
            .map(|entry| entry.expect("migrations/ entry").file_name())
            .filter_map(|name| name.into_string().ok())
            .filter(|name| name.ends_with(".sql"))
            .collect();
        names.sort();
        let number = |name: &str| -> i64 {
            name.split('_')
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("migration file without a version: {name}"))
        };
        assert!(
            names.iter().any(|name| number(name) == version),
            "migration {version} is missing"
        );
        names
            .into_iter()
            .filter(|name| number(name) > version)
            .map(|name| {
                let sql = fs::read_to_string(dir.join(&name)).expect("read migration");
                (name, sql)
            })
            .collect()
    }

    /// Where `file`, a path under `schema/`, breaks docs/database.md Rules 1,
    /// 2 and 4: only `tables/public/`, `types/`, `sequences/`, `partitions/`
    /// and `seeds/` hold schema files, and no file declares a trigger, function,
    /// procedure, rule or foreign key.
    fn desired_state_file_violations(file: &str, text: &str) -> Vec<String> {
        let allowed = [
            "tables/public/",
            "types/",
            "sequences/",
            "partitions/",
            "seeds/",
        ];
        let misplaced = (file != "schema.sql" && !allowed.iter().any(|dir| file.starts_with(dir)))
            .then(|| {
                format!(
                    "schema/{file}: only {} may hold schema files",
                    allowed.join(", ")
                )
            });
        misplaced
            .into_iter()
            .chain(
                forbidden_schema_objects(text)
                    .into_iter()
                    .map(|(line, construct)| format!("schema/{file}:{line}: {construct}")),
            )
            .collect()
    }

    #[test]
    fn embedded_migrator_contains_consolidated_initial_schema() {
        let mut migrations: Vec<_> = MIGRATOR.iter().collect();
        migrations.sort_by_key(|migration| migration.version);

        assert_eq!(migrations.len(), 116);
        assert_eq!(migrations[115].version, 116);
        // Group names (0116): an additive unique index built inline under
        // the lock and statement budgets, never concurrently.
        let group_names = strip_sql_comments(migrations[115].sql.as_str());
        assert!(group_names.contains("SET LOCAL lock_timeout = '1s';"));
        assert!(group_names.contains("SET LOCAL statement_timeout = '5s';"));
        assert!(group_names.contains("CREATE UNIQUE INDEX idx_channels_group_name"));
        assert!(!group_names.contains("CONCURRENTLY"));
        assert!(crate::test_support::desired_state_schema_sql().contains(
            "CREATE UNIQUE INDEX idx_channels_group_name ON channels (community_id, lower(name))"
        ));
        assert_eq!(migrations[114].version, 115);
        assert!(strip_sql_comments(migrations[114].sql.as_str())
            .contains("ADD VALUE IF NOT EXISTS 'group'"));
        assert_eq!(migrations[113].version, 114);
        assert!(strip_sql_comments(migrations[113].sql.as_str())
            .contains("ADD COLUMN admin_adds BOOLEAN NOT NULL DEFAULT FALSE"));
        assert_eq!(migrations[112].version, 113);
        assert!(strip_sql_comments(migrations[112].sql.as_str())
            .contains("CREATE TABLE search_index_generations"));
        assert_eq!(migrations[111].version, 112);
        assert!(migrations[111]
            .sql
            .as_str()
            .contains("ALTER TABLE relay_invites ALTER COLUMN expires_at DROP NOT NULL"));
        assert!(migrations[111]
            .sql
            .as_str()
            .contains("IF to_regclass('public.relay_invites_revoked_at_idx') IS NULL THEN"));
        assert_eq!(migrations[110].version, 111);
        assert!(migrations[110]
            .sql
            .as_str()
            .contains("ADD COLUMN actor_pubkey"));
        assert_eq!(migrations[109].version, 110);
        assert_eq!(migrations[108].version, 109);
        assert!(strip_sql_comments(migrations[108].sql.as_str()).contains("'submitted'"));
        assert_eq!(migrations[107].version, 108);
        assert!(strip_sql_comments(migrations[107].sql.as_str())
            .contains("CREATE SEQUENCE search_index_version"));
        assert_eq!(migrations[106].version, 107);
        assert!(strip_sql_comments(migrations[106].sql.as_str())
            .contains("CREATE TABLE search_backfill"));
        assert_eq!(migrations[105].version, 106);
        assert!(
            strip_sql_comments(migrations[105].sql.as_str()).contains("CREATE TABLE search_outbox")
        );
        assert_eq!(migrations[104].version, 105);
        assert!(strip_sql_comments(migrations[104].sql.as_str())
            .contains("ADD COLUMN finished BOOLEAN NOT NULL DEFAULT true;"));
        assert_eq!(migrations[103].version, 104);
        let event_table_drops = strip_sql_comments(migrations[103].sql.as_str());
        assert!(event_table_drops
            .contains("LOCK TABLE events, delivery_log, communities IN ACCESS EXCLUSIVE MODE;"));
        assert!(event_table_drops.contains("DROP CONSTRAINT events_community_id_fkey;"));
        assert_eq!(migrations[102].version, 103);
        assert!(strip_sql_comments(migrations[102].sql.as_str())
            .contains("ALTER TABLE users DROP CONSTRAINT users_community_id_fkey;"));
        assert_eq!(migrations[101].version, 102);
        assert!(strip_sql_comments(migrations[101].sql.as_str()).contains(
            "ALTER TABLE join_policy_acceptances DROP CONSTRAINT join_policy_acceptances_community_id_pubkey_fkey;"
        ));
        assert_eq!(migrations[100].version, 101);
        assert!(strip_sql_comments(migrations[100].sql.as_str())
            .contains("DROP CONSTRAINT IF EXISTS push_gateway_delegations_installation_id_fkey"));
        assert_eq!(migrations[89].version, 90);
        assert!(migrations[89]
            .sql
            .as_str()
            .contains("DROP FUNCTION enforce_community_write_fence();"));
        assert!(migrations[83]
            .sql
            .as_str()
            .contains("ADD COLUMN auto_join_pending UUID"));
        assert!(migrations[84]
            .sql
            .as_str()
            .contains("ADD COLUMN requested_requires_nip_fi BOOLEAN NOT NULL DEFAULT true"));
        assert!(migrations[85]
            .sql
            .as_str()
            .contains("CREATE TABLE media_uploaders"));
        assert!(migrations[86]
            .sql
            .as_str()
            .contains("ADD COLUMN cause_source TEXT"));
        assert!(migrations[87]
            .sql
            .as_str()
            .contains("VALIDATE CONSTRAINT workflow_runs_cause_pubkey_check"));
        // 0089 retires the deferred created_at floor trigger and its function.
        assert_eq!(migrations[88].version, 89);
        let retire_floor = strip_sql_comments(migrations[88].sql.as_str());
        assert!(retire_floor.contains("DROP TRIGGER IF EXISTS events_created_at_floor ON events;"));
        assert!(retire_floor.contains("DROP FUNCTION IF EXISTS events_created_at_floor_guard();"));
        assert_eq!(migrations[92].version, 93);
        assert!(migrations[92]
            .sql
            .as_str()
            .contains("ADD COLUMN platform TEXT NOT NULL DEFAULT 'ios'"));
        for (index, migration) in migrations.iter().enumerate() {
            assert_eq!(migration.version, (index + 1) as i64);
        }
        // 0096 retires the five single-table guard triggers and functions.
        assert_eq!(migrations[95].version, 96);
        assert!(migrations[95]
            .sql
            .as_str()
            .contains("SET LOCAL lock_timeout = '5s'"));
        // 0098-0100 undo 0097's community artifact expand without a table
        // scan under ACCESS EXCLUSIVE.
        assert_eq!(migrations[97].version, 98);
        assert!(strip_sql_comments(migrations[97].sql.as_str())
            .contains("CHECK (channel_id IS NOT NULL) NOT VALID;"));
        assert_eq!(migrations[98].version, 99);
        assert!(strip_sql_comments(migrations[98].sql.as_str())
            .contains("VALIDATE CONSTRAINT artifact_heads_channel_id_not_null;"));
        assert_eq!(migrations[99].version, 100);
        let unexpand = strip_sql_comments(migrations[99].sql.as_str());
        assert!(
            unexpand.contains("ALTER TABLE artifact_heads ALTER COLUMN channel_id SET NOT NULL;")
        );
        assert!(unexpand.contains("ALTER TABLE communities DROP COLUMN artifact_type_policies;"));
        assert!(migrations[79]
            .sql
            .as_str()
            .contains("ADD COLUMN auto_join BOOLEAN NOT NULL DEFAULT false"));
        // Listed channel names (0083): a bounded contract index that refuses
        // to build over unrepaired duplicates. The desired schema carries the
        // same plain index.
        assert_eq!(migrations[82].version, 83);
        let listed_names = strip_sql_comments(migrations[82].sql.as_str());
        assert!(listed_names.contains("SET LOCAL lock_timeout = '1s';"));
        assert!(listed_names.contains("SET LOCAL statement_timeout = '5s';"));
        assert!(listed_names.contains("CREATE UNIQUE INDEX idx_channels_listed_name"));
        assert!(!listed_names.contains("CONCURRENTLY"));
        assert!(crate::test_support::desired_state_schema_sql().contains(
            "CREATE UNIQUE INDEX idx_channels_listed_name ON channels (community_id, lower(name))"
        ));
        assert_eq!(migrations[94].version, 95);
        let retire_roster_fence = strip_sql_comments(migrations[94].sql.as_str());
        for statement in [
            "SET LOCAL lock_timeout = '1s';",
            "SET LOCAL statement_timeout = '5s';",
            "DROP TRIGGER trg_events_guard_channel_roster_snapshot ON events;",
            "DROP FUNCTION guard_channel_roster_snapshot();",
        ] {
            assert!(
                retire_roster_fence.contains(statement),
                "0095 must run {statement}"
            );
        }
        assert!(migrations[70]
            .sql
            .as_str()
            .contains("ADD COLUMN unlisted BOOLEAN NOT NULL DEFAULT FALSE"));
        assert_eq!(migrations[67].version, 68);
        assert!(migrations[67]
            .sql
            .as_str()
            .contains("CREATE TABLE entity_deletion_requests"));
        assert_eq!(migrations[64].version, 65);
        let retire_ttl = strip_sql_comments(migrations[64].sql.as_str());
        for statement in [
            "SET LOCAL lock_timeout = '5s';",
            "DROP TRIGGER events_refresh_channel_ttl ON events;",
            "DROP FUNCTION refresh_channel_ttl_after_event_insert();",
        ] {
            assert!(retire_ttl.contains(statement), "0065 must run {statement}");
        }
        let desired_schema = crate::test_support::desired_state_schema_sql();
        assert!(!desired_schema.contains("events_refresh_channel_ttl"));
        assert!(!desired_schema.contains("refresh_channel_ttl_after_event_insert"));
        assert!(desired_schema.contains("legacy_admission BOOLEAN NOT NULL DEFAULT true"));
        assert_eq!(migrations[65].version, 66);
        assert!(migrations[65]
            .sql
            .as_str()
            .contains("CREATE TABLE community_nip_fi_issuers"));
        assert_eq!(migrations[74].version, 75);
        let invite_migration = strip_sql_comments(migrations[74].sql.as_str());
        assert!(invite_migration.contains("SET LOCAL lock_timeout = '5s'"));
        assert!(invite_migration.contains("SET LOCAL statement_timeout = '30s'"));
        assert!(
            invite_migration.contains("ADD COLUMN legacy_admission BOOLEAN NOT NULL DEFAULT true")
        );
        assert!(invite_migration.contains("ADD COLUMN revoked_at TIMESTAMPTZ"));
        assert!(!invite_migration.to_ascii_uppercase().contains("UPDATE "));
        assert!(!invite_migration
            .to_ascii_uppercase()
            .contains("CREATE FUNCTION"));
        assert!(!desired_schema.contains("invite_admission_lock"));

        assert_eq!(migrations[58].version, 59);
        assert!(migrations[58].sql.as_str().contains("buzz.push_enabled"));
        assert_eq!(migrations[59].version, 60);
        assert!(migrations[59]
            .sql
            .as_str()
            .contains("ALTER TABLE push_leases DROP COLUMN app_profile"));
        assert_eq!(migrations[60].version, 61);
        assert!(migrations[60].sql.as_str().contains("ADD COLUMN labels"));
        assert_eq!(migrations[61].version, 62);
        assert!(migrations[61]
            .sql
            .as_str()
            .contains("ALTER TYPE channel_type ADD VALUE IF NOT EXISTS 'system'"));
        assert_eq!(migrations[63].version, 64);
        assert!(migrations[63]
            .sql
            .as_str()
            .contains("CREATE FUNCTION profile_name_fields"));
        // The app owns the NIP-RS watermark, retention-free purge and
        // mention liveness, so 0091 drops the migration-only triggers that
        // 0009, 0010, 0011 and 0019 installed. Those files stay frozen.
        assert_eq!(migrations[90].version, 91);
        let retire_nip_rs = strip_sql_comments(migrations[90].sql.as_str());
        for statement in [
            "SET LOCAL lock_timeout = '5s';",
            "DROP TRIGGER trg_events_nip_rs_watermark ON events;",
            "DROP TRIGGER trg_events_guard_nip_rs_hard_delete ON events;",
            "DROP TRIGGER trg_events_purge_soft_deleted_nip_rs ON events;",
            "DROP TRIGGER trg_events_purge_soft_deleted_buzz_mesh_status ON events;",
            "DROP TRIGGER trg_event_mentions_require_live_event ON event_mentions;",
            "DROP FUNCTION guard_nip_rs_watermark();",
            "DROP FUNCTION guard_nip_rs_hard_delete();",
            "DROP FUNCTION purge_soft_deleted_nip_rs();",
            "DROP FUNCTION purge_soft_deleted_buzz_mesh_status();",
            "DROP FUNCTION guard_event_mention_live();",
        ] {
            assert!(
                retire_nip_rs.contains(statement),
                "0091 must run {statement}"
            );
        }
        assert!(
            retire_nip_rs.find("SET LOCAL lock_timeout").unwrap()
                < retire_nip_rs.find("DROP TRIGGER").unwrap(),
            "0091 must bound its ACCESS EXCLUSIVE lock on events before the first DROP"
        );
        // The relay builds the deletion lock key in Rust and reads profile
        // names inline, so 0094 drops both plain SQL functions. 0029 and 0064
        // stay frozen.
        assert_eq!(migrations[93].version, 94);
        let retire_functions = strip_sql_comments(migrations[93].sql.as_str());
        for statement in [
            "SET LOCAL lock_timeout = '5s';",
            "DROP FUNCTION community_deletion_lock_key(UUID);",
            "DROP FUNCTION profile_name_fields(TEXT);",
        ] {
            assert!(
                retire_functions.contains(statement),
                "0094 must run {statement}"
            );
        }
        assert!(!retire_functions.contains("CASCADE"));
        assert_eq!(migrations[55].version, 56);
        assert!(migrations[55]
            .sql
            .as_str()
            .contains("CREATE TABLE personal_read_accounts"));
        assert_eq!(migrations[56].version, 57);
        assert!(migrations[56]
            .sql
            .as_str()
            .contains("ALTER TABLE personal_read_accounts ADD COLUMN started_at"));
        assert_eq!(migrations[57].version, 58);
        assert!(migrations[57]
            .sql
            .as_str()
            .contains("ADD COLUMN through_message_id"));
        assert_eq!(migrations[66].version, 67);
        assert!(migrations[66]
            .sql
            .as_str()
            .contains("ADD COLUMN join_role TEXT NOT NULL DEFAULT 'member'"));
        assert_eq!(migrations[48].version, 49);
        assert_eq!(migrations[49].version, 50);
        assert_eq!(migrations[50].version, 51);
        assert_eq!(migrations[51].version, 52);
        assert_eq!(migrations[52].version, 53);
        assert_eq!(migrations[53].version, 54);
        assert_eq!(migrations[54].version, 55);
        assert!(migrations[48]
            .sql
            .as_str()
            .contains("idx_thread_metadata_window"));
        assert!(migrations[50]
            .sql
            .as_str()
            .contains("community_deletion_owner_provenance"));
        assert!(migrations[52].sql.as_str().contains("approval_origin"));
        assert!(migrations[52]
            .sql
            .as_str()
            .contains("community_deletion_requests_owner_preparable"));
        assert!(migrations[53]
            .sql
            .as_str()
            .contains("community_deletion_requests_owner_quota_reservations"));
        assert!(migrations[54]
            .sql
            .as_str()
            .contains("idx_relay_admin_actions_direct_request"));
        assert_eq!(migrations[0].version, 1);
        assert_eq!(&*migrations[0].description, "initial schema");
        assert!(migrations[0]
            .sql
            .as_str()
            .contains("CREATE TABLE communities"));
        assert!(migrations[0].sql.as_str().contains("CREATE TABLE channels"));
        assert!(migrations[0]
            .sql
            .as_str()
            .contains("CREATE TABLE scheduled_workflow_fires"));
        assert!(migrations[0]
            .sql
            .as_str()
            .contains("CREATE TABLE audit_log"));
        assert!(migrations[0]
            .sql
            .as_str()
            .contains("CREATE TABLE _operator_global_tables"));
        assert!(migrations[0]
            .sql
            .as_str()
            .contains("search_tsv  TSVECTOR GENERATED ALWAYS"));

        // The git repo-name registry is an additive migration, never folded into
        // 0001 — folding it would change 0001's checksum and break brownfield
        // startup (sqlx VersionMismatch). It must live in its own version, and
        // 0001 must not carry it.
        assert_eq!(migrations[1].version, 2);
        assert!(migrations[1]
            .sql
            .as_str()
            .contains("CREATE TABLE git_repo_names"));
        assert!(!migrations[0].sql.as_str().contains("git_repo_names"));

        // Same additive-migration rule for the per-community workspace icon
        // (NIP-11 `icon`): its own version, never folded into 0001.
        assert_eq!(migrations[2].version, 3);
        assert!(migrations[2]
            .sql
            .as_str()
            .contains("ALTER TABLE communities ADD COLUMN icon"));
        assert!(!migrations[0].sql.as_str().contains("icon"));
        // Same additive-migration rule for the e-tag containment GIN index
        // (channel-window aux closure): its own version, never folded into 0001.
        assert_eq!(migrations[3].version, 4);
        assert!(migrations[3]
            .sql
            .as_str()
            .contains("CREATE INDEX idx_events_tags_gin"));
        assert!(!migrations[0].sql.as_str().contains("idx_events_tags_gin"));
        // schema.sql (CI / isolated relay bootstrap) must carry the same index,
        // or e-tag reads there run on plans prod never sees.
        assert!(crate::test_support::desired_state_schema_sql().contains(
            "CREATE INDEX idx_events_tags_gin ON events USING GIN (tags jsonb_path_ops)"
        ));

        // NIP-AM (kind 44200) FTS exclusion: additive migration, never folded
        // into 0001 — folding would change 0001's checksum and break brownfield
        // startup. Migration 5 drops and re-adds the generated `search_tsv`
        // column with the extended kind-44200 exclusion. 0001 must NOT carry 44200.
        assert_eq!(migrations[4].version, 5);
        assert!(migrations[4].sql.as_str().contains("search_tsv"));
        assert!(migrations[4].sql.as_str().contains("44200"));
        assert!(!migrations[0].sql.as_str().contains("44200"));

        // Community moderation (reports/bans/audit): additive migration, never
        // folded into 0001 — same brownfield checksum rule as above.
        assert_eq!(migrations[5].version, 6);
        assert!(migrations[5]
            .sql
            .as_str()
            .contains("CREATE TABLE moderation_reports"));
        assert!(migrations[5]
            .sql
            .as_str()
            .contains("CREATE TABLE community_bans"));
        assert!(migrations[5]
            .sql
            .as_str()
            .contains("CREATE TABLE moderation_actions"));
        for action in crate::moderation::MODERATION_ACTION_CHECK_VOCAB {
            assert!(
                migrations[5].sql.as_str().contains(&format!("'{action}'")),
                "migration 0006 moderation_actions.action CHECK must allow {action}"
            );
        }
        assert!(!migrations[0].sql.as_str().contains("moderation_reports"));
        // NIP-RS retention is additive and boot-safe: seed replay watermarks
        // before deleting payload history, without rewriting search storage.
        assert_eq!(migrations[6].version, 7);
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("LOCK TABLE events IN SHARE ROW EXCLUSIVE MODE"));
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("CREATE TABLE parameterized_event_watermarks"));
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("INSERT INTO parameterized_event_watermarks"));
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("CREATE INDEX idx_event_mentions_community_event"));
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("NIP-RS retention blocked: deleted event outranks live head"));
        assert!(migrations[6]
            .sql
            .as_str()
            .contains("DELETE FROM events old"));
        assert!(!migrations[6]
            .sql
            .as_str()
            .contains("ALTER TABLE events DROP COLUMN search_tsv"));

        // Fresh installs opt into the positive search allowlist without making
        // populated databases rewrite their events heap during relay startup.
        assert_eq!(migrations[7].version, 8);
        assert!(migrations[7]
            .sql
            .as_str()
            .contains("IF NOT EXISTS (SELECT 1 FROM events LIMIT 1)"));
        assert!(migrations[7]
            .sql
            .as_str()
            .contains("CASE WHEN kind IN (0, 9, 40002, 45001, 45003)"));
        assert!(migrations[7].sql.as_str().contains("ELSE NULL::tsvector"));

        // Mixed-version guards are additive because 0007/0008 may already be
        // recorded by a running relay and their sqlx checksums are immutable.
        assert_eq!(migrations[8].version, 9);
        assert!(migrations[8]
            .sql
            .as_str()
            .contains("CREATE TRIGGER trg_events_nip_rs_watermark"));
        assert!(migrations[8]
            .sql
            .as_str()
            .contains("stale NIP-RS event rejected by durable watermark"));
        assert!(migrations[8]
            .sql
            .as_str()
            .contains("CREATE TRIGGER trg_events_purge_soft_deleted_nip_rs"));
        assert!(migrations[8]
            .sql
            .as_str()
            .contains("CREATE TRIGGER trg_event_mentions_require_live_event"));

        assert_eq!(migrations[9].version, 10);
        assert!(migrations[9]
            .sql
            .as_str()
            .contains("CREATE OR REPLACE FUNCTION guard_nip_rs_watermark"));
        assert!(migrations[9].sql.as_str().contains("RETURN NULL"));

        assert_eq!(migrations[10].version, 11);
        assert!(migrations[10]
            .sql
            .as_str()
            .contains("CREATE OR REPLACE FUNCTION guard_nip_rs_watermark"));
        assert!(migrations[10]
            .sql
            .as_str()
            .contains("CREATE OR REPLACE FUNCTION purge_soft_deleted_nip_rs"));
        assert!(migrations[10].sql.as_str().contains("tag->>0 = 'd'"));
        assert!(migrations[10].sql.as_str().contains(") = 1"));

        // Push leases and their durable outbox are relay-owned and structurally
        // community-scoped; the public gateway remains stateless.
        assert_eq!(migrations[11].version, 12);
        assert!(migrations[11]
            .sql
            .as_str()
            .contains("CREATE TABLE push_leases"));
        assert!(migrations[11]
            .sql
            .as_str()
            .contains("CREATE TABLE push_wake_outbox"));
        assert!(migrations[11]
            .sql
            .as_str()
            .contains("PRIMARY KEY (community_id, author, installation_id)"));
        assert!(!migrations[0].sql.as_str().contains("push_leases"));

        assert_eq!(migrations[12].version, 13);
        assert!(migrations[12]
            .sql
            .as_str()
            .contains("ADD COLUMN endpoint_enabled"));

        // Kind 30350 is author-only encrypted data, so its ciphertext is never
        // indexed for NIP-50 search. Preserve the 0001 checksum and extend the
        // generated expression additively.
        assert_eq!(migrations[13].version, 14);
        assert!(migrations[13].sql.as_str().contains("30350"));
        assert!(migrations[13].sql.as_str().contains("search_tsv"));
        assert!(!migrations[0].sql.as_str().contains("30350"));

        // NIP-PMA kind:30179 FTS exclusion (0033): same wrap-the-existing-
        // expression shape as 0014 so brownfield databases stop tokenizing
        // private managed-agent ciphertext without a policy rewrite. (The
        // migration itself still rewrites the events heap and rebuilds the
        // GIN index — see the 0033 header for the operational cost.)
        assert_eq!(migrations[32].version, 33);
        assert!(migrations[32].sql.as_str().contains("kind = 30179"));
        assert!(migrations[32].sql.as_str().contains("search_tsv"));
        assert!(!migrations[0].sql.as_str().contains("30179"));
        assert!(crate::test_support::desired_state_schema_sql()
            .contains("kind IN (1059, 30179, 30300, 30350, 30622, 44100, 44101, 44200)"));

        // Public push-gateway authority is intentionally deployment-global and
        // durable: immediate revocation and hostile-relay admission cannot be
        // honestly provided by a stateless gateway.
        assert_eq!(migrations[14].version, 15);
        assert!(migrations[14]
            .sql
            .as_str()
            .contains("CREATE TABLE push_gateway_installations"));
        assert!(migrations[14]
            .sql
            .as_str()
            .contains("push_gateway_delegations"));
        assert!(migrations[14]
            .sql
            .as_str()
            .contains("_operator_global_tables"));

        // Community archival and product feedback landed concurrently. Keep
        // both additive migrations in a single, unambiguous sequence.
        assert_eq!(migrations[15].version, 16);
        assert!(migrations[15]
            .sql
            .as_str()
            .contains("ADD COLUMN archived_at"));

        // Product feedback is a deployment-private sidecar; community_id is
        // provenance, not an operator-review authorization boundary.
        assert_eq!(migrations[16].version, 17);
        assert!(migrations[16]
            .sql
            .as_str()
            .contains("CREATE TABLE product_feedback"));
        assert!(migrations[16]
            .sql
            .as_str()
            .contains("community_id UUID NOT NULL"));
        assert!(migrations[16]
            .sql
            .as_str()
            .contains("('product_feedback', 'deployment product inbox"));
        assert!(!migrations[0].sql.as_str().contains("product_feedback"));

        // Matching is driven from a parent-table trigger so all partition and
        // internal insertion paths share the same crash-safe allowlist seam.
        assert_eq!(migrations[17].version, 18);
        let matcher = migrations[17].sql.as_str();
        assert!(matcher.contains("CREATE TABLE push_match_queue"));
        assert!(matcher.contains("AFTER INSERT ON events"));
        assert!(matcher.contains("NEW.kind IN (7, 9, 1059, 40007, 46010)"));
        assert!(!migrations[0].sql.as_str().contains("push_match_queue"));

        // Mesh status is a heartbeat, not an audit stream. The additive
        // migration removes accumulated soft-deleted payloads and covers old
        // writers during rolling deploys without changing kind:30003 broadly.
        assert_eq!(migrations[18].version, 19);
        let mesh_retention = migrations[18].sql.as_str();
        assert!(mesh_retention.contains("buzz-mesh-member-status:%"));
        assert!(mesh_retention.contains("buzz-mesh-status"));
        assert!(mesh_retention
            .contains("CREATE TRIGGER trg_events_purge_soft_deleted_buzz_mesh_status"));
        assert!(!migrations[0]
            .sql
            .as_str()
            .contains("purge_soft_deleted_buzz_mesh_status"));

        // Join policy acceptances landed concurrently with mesh status retention;
        // keep both additive migrations in a single, unambiguous sequence.
        assert_eq!(migrations[19].version, 20);
        assert!(migrations[19]
            .sql
            .as_str()
            .contains("CREATE TABLE join_policy_acceptances"));

        assert!(!migrations[0]
            .sql
            .as_str()
            .contains("join_policy_acceptances"));

        // Channel TTL refresh belongs to the event insertion transaction so a
        // concurrent permanent -> ephemeral transition cannot be missed.
        assert_eq!(migrations[21].version, 22);
        let ttl_refresh = migrations[21].sql.as_str();
        assert!(ttl_refresh.contains("CREATE CONSTRAINT TRIGGER events_refresh_channel_ttl"));
        assert!(ttl_refresh.contains("AFTER INSERT ON events"));
        assert!(ttl_refresh.contains("DEFERRABLE INITIALLY DEFERRED"));
        assert!(ttl_refresh.contains("clock_timestamp()"));
        assert!(ttl_refresh.contains("NEW.kind <> 9007"));

        // T1b push gate: the match-queue trigger only enqueues when the
        // community has an eligible lease, ordered against lease activations
        // through the shared/exclusive per-community advisory lock.
        assert_eq!(migrations[22].version, 23);
        let push_gate = migrations[22].sql.as_str();
        assert!(push_gate.contains("CREATE OR REPLACE FUNCTION enqueue_push_match_job"));
        assert!(push_gate.contains("pg_advisory_xact_lock_shared"));
        assert!(push_gate.contains("'buzz_push_gate:' || NEW.community_id::text"));
        assert!(push_gate.contains("endpoint_enabled"));

        // T1a repair: the TTL refresh trigger synchronizes on a shared
        // per-channel advisory lock instead of FOR UPDATE on the channel row,
        // so permanent-channel commits no longer serialize.
        assert_eq!(migrations[23].version, 24);
        let ttl_shared = migrations[23].sql.as_str();
        assert!(ttl_shared
            .contains("CREATE OR REPLACE FUNCTION refresh_channel_ttl_after_event_insert"));
        assert!(ttl_shared.contains("pg_advisory_xact_lock_shared"));
        assert!(ttl_shared.contains("'buzz_channel_ttl:' || NEW.community_id::text"));
        // The row read must be a bare SELECT (comments describe the removed
        // FOR UPDATE; the executable body must not reintroduce it).
        assert!(ttl_shared.contains("SELECT ttl_seconds INTO channel_ttl"));
        assert!(!strip_sql_comments(ttl_shared)
            .to_lowercase()
            .contains("for update"));
        assert!(ttl_shared.contains("NEW.kind <> 9007"));

        // Use-limited invite links: durable relay_invites table stores only
        // the SHA-256 of an opaque v2 code, scoped by community_id. Never
        // listed in _operator_global_tables — it is community-scoped.
        assert_eq!(migrations[24].version, 25);
        let relay_invites = migrations[24].sql.as_str();
        assert!(relay_invites.contains("CREATE TABLE relay_invites"));
        assert!(relay_invites
            .contains("token_hash   BYTEA       NOT NULL CHECK (length(token_hash) = 32)"));
        assert!(relay_invites.contains("PRIMARY KEY (community_id, id)"));
        assert!(relay_invites.contains("UNIQUE (community_id, token_hash)"));
        assert!(
            relay_invites.contains("max_uses     INTEGER     CHECK (max_uses BETWEEN 1 AND 10000)")
        );
        assert!(relay_invites.contains("CHECK (max_uses IS NULL OR use_count <= max_uses)"));
        assert!(relay_invites.contains("role = 'member'"));
        assert!(relay_invites
            .contains("CREATE INDEX relay_invites_expires_at_idx ON relay_invites (expires_at)"));
        assert!(!relay_invites.contains("_operator_global_tables"));

        let desired_schema = crate::test_support::desired_state_schema_sql();
        assert!(
            desired_schema.contains("CREATE TABLE join_policy_acceptances"),
            "desired-state schema must include join-policy evidence used by invite claims",
        );

        // Replica heartbeat (this branch, renumbered to 0026 after
        // 0025_relay_invites landed on main): the fence's portable read-side
        // observation. A single CHECK'd row makes the token update the
        // serialization point (multi-pod commit ordering), and the epoch
        // column is what detects token resets — both are load-bearing for
        // the routing proof.
        assert_eq!(migrations[25].version, 26);
        let heartbeat = migrations[25].sql.as_str();
        assert!(heartbeat.contains("CREATE TABLE replica_heartbeat"));
        assert!(heartbeat.contains("CHECK (id = 1)"));
        assert!(heartbeat.contains("epoch"));
        assert!(heartbeat.contains("INSERT INTO replica_heartbeat (id) VALUES (1)"));
        assert!(heartbeat.contains("_operator_global_tables"));

        // Channel-id lookup index (0027): serves tenant-independent channel lookups.
        assert_eq!(migrations[26].version, 27);
        let channel_id_index = migrations[26].sql.as_str();
        assert!(channel_id_index.contains("idx_channels_id_live"));
        assert!(channel_id_index.contains("INCLUDE (community_id)"));
        assert!(channel_id_index.contains("WHERE deleted_at IS NULL"));
        assert!(!channel_id_index.contains("CREATE UNIQUE INDEX"));
        assert!(desired_schema.contains("idx_channels_id_live"));

        // Main owns 0028 for long reaction payloads.
        assert_eq!(migrations[27].version, 28);
        let long_reactions = migrations[27].sql.as_str();
        assert!(
            long_reactions.contains("ALTER TABLE reactions ALTER COLUMN emoji TYPE VARCHAR(66)")
        );
        assert!(desired_schema.contains("emoji               VARCHAR(66) NOT NULL"));

        // Durable whole-community deletion control plane and universal DB fence.
        assert_eq!(migrations[28].version, 29);
        let deletion = migrations[28].sql.as_str();
        assert!(deletion.contains("CREATE TABLE community_deletion_requests"));
        assert!(deletion.contains("CREATE TABLE community_deletion_approvals"));
        assert!(deletion.contains("CREATE TABLE community_deletion_checkpoints"));
        assert!(deletion.contains("CREATE TABLE community_serving_write_leases"));
        assert!(deletion.contains("CREATE TABLE community_deletion_executor_heartbeats"));
        assert!(deletion.contains("CREATE FUNCTION community_write_allowed"));
        assert!(deletion.contains("LANGUAGE plpgsql VOLATILE"));
        assert!(deletion.contains("CREATE FUNCTION assert_community_write_allowed"));
        assert!(deletion.contains("current_setting('transaction_isolation') <> 'read committed'"));
        assert!(deletion.contains("ERRCODE = 'invalid_transaction_state'"));
        assert!(deletion.contains("CREATE FUNCTION enforce_community_write_fence"));
        assert!(deletion.contains("CREATE FUNCTION attach_community_write_fence"));
        assert!(deletion.contains("community_write_fence_excluded_table"));
        assert!(deletion.contains("CREATE FUNCTION enforce_community_tombstone"));
        let retirement = migrations
            .iter()
            .find(|migration| migration.version == 90)
            .expect("retirement migration 0090")
            .sql
            .as_str();
        assert!(retirement.starts_with("SET LOCAL lock_timeout = '5s';"));
        // Tables added after docs/database.md Rule 1 never had a fence.
        let never_fenced = [
            "nip_fi_profile_heads",
            "media_uploaders",
            "media_publications",
            "search_outbox",
            "search_backfill",
        ];
        for table in crate::deletion::EXPECTED_SCOPED_TABLES
            .iter()
            .chain(crate::deletion::RETIRING_SCOPED_TABLES)
            .filter(|table| !never_fenced.contains(table))
        {
            assert!(
                retirement.contains(&format!(
                    "DROP TRIGGER IF EXISTS community_write_fence_{table} ON {table};"
                )),
                "0090 must retire the universal fence on {table}"
            );
        }
        for signature in [
            "attach_community_write_fence(REGCLASS)",
            "enforce_community_write_fence()",
            "assert_community_write_allowed(UUID)",
            "community_write_allowed(UUID)",
            "community_write_fence_excluded_table(NAME)",
        ] {
            assert!(retirement.contains(&format!("DROP FUNCTION {signature};")));
        }
        assert!(!retirement.contains("DROP FUNCTION enforce_community_tombstone"));
        assert!(deletion.contains("community tombstones are permanent"));
        assert!(deletion.contains("SET LOCAL lock_timeout = '5s'"));
        assert!(deletion.contains("'active', 'quiescing', 'fenced', 'tombstone'"));
        assert!(deletion.contains("_operator_global_tables"));
        assert!(deletion.contains("'submitted', 'inventoried', 'approved', 'fenced', 'drained'"));
        assert!(deletion.contains("UNIQUE (id, community_id, inventory_digest)"));
        assert!(deletion.contains("FOREIGN KEY (request_id, community_id, inventory_digest)"));
        assert!(deletion.contains("prevent_community_deletion_request_retargeting"));
        assert!(deletion.contains("prevent_community_deletion_approval_removal"));

        assert!(deletion.contains("retry_stage TEXT CHECK"));
        assert!(desired_schema.contains("retry_stage TEXT CHECK"));

        // Recovery migration 0030 alters populated tables and must preserve
        // the same fail-fast lock behavior as the deletion migration.
        assert_eq!(migrations[29].version, 30);
        let deletion_recovery = migrations[29].sql.as_str();
        assert!(deletion_recovery.contains("SET LOCAL lock_timeout = '5s'"));

        // Mixed-version channel-roster fence: old canonical replacement writers
        // acquire their replacement key before INSERT; this trigger then takes
        // the membership key and validates the exact active pubkey/role p-tag set.
        assert_eq!(migrations[31].version, 32);
        let roster_fence = migrations[31].sql.as_str();
        assert!(roster_fence.contains("CREATE TRIGGER trg_events_guard_channel_roster_snapshot"));
        assert!(roster_fence.contains("NEW.kind <> 39002"));
        assert!(roster_fence.contains("'buzz_channel_membership:'"));
        assert!(roster_fence.contains("cm.removed_at IS NULL"));
        assert!(roster_fence.contains("cm.role::text"));
        assert!(roster_fence.contains("jsonb_array_length(roster_tag.tag_json) <> 4"));
        assert!(roster_fence.contains("roster_tag.tag_json->>3"));
        assert!(roster_fence.contains("snapshot_members IS DISTINCT FROM canonical_members"));
        assert!(roster_fence.contains("ERRCODE = '23514'"));

        // Migration 0095 retires this fence; the desired state never installs it.
        assert!(!desired_schema.contains("guard_channel_roster_snapshot"));

        // The single-row heartbeat table is updated continuously. Prevent
        // autovacuum from truncating its heap so standby queries are not
        // cancelled by the ACCESS EXCLUSIVE truncation lock replay.
        assert_eq!(migrations[33].version, 34);
        let heartbeat_vacuum = migrations[33].sql.as_str();
        assert!(heartbeat_vacuum.contains("ALTER TABLE replica_heartbeat"));
        assert!(heartbeat_vacuum.contains("vacuum_truncate = false"));
        assert!(desired_schema.contains("vacuum_truncate = false"));

        // pgschema intentionally reconciles DDL, not seed DML or table storage
        // parameters. Its post-apply reconciliation must restore and verify
        // both parts of the live heartbeat contract for fresh bootstraps.
        let pgschema_reconciliation =
            include_str!("../../../../scripts/reconcile-schema-after-pgschema.sql");
        assert!(pgschema_reconciliation
            .contains("ALTER TABLE replica_heartbeat SET (vacuum_truncate = false)"));
        assert!(pgschema_reconciliation.contains("INSERT INTO replica_heartbeat (id) VALUES (1)"));
        assert!(pgschema_reconciliation.contains("ON CONFLICT (id) DO NOTHING"));
        assert!(pgschema_reconciliation.contains("pg_class"));
        assert!(pgschema_reconciliation.contains("reloptions"));

        assert_eq!(migrations[34].version, 35);
        let relay_operators = migrations[34].sql.as_str();
        assert!(
            relay_operators.contains("CREATE TABLE relay_operators"),
            "migration 35 must create relay_operators"
        );
        assert!(
            relay_operators.contains("_operator_global_tables"),
            "migration 35 must register relay_operators in _operator_global_tables"
        );
        assert!(
            relay_operators.contains("actor_authority"),
            "migration 35 must add actor_authority to moderation_actions"
        );
        assert!(
            relay_operators.contains("processing"),
            "migration 35 must add processing status to moderation_reports"
        );

        assert_eq!(migrations[35].version, 36);
        let relay_admin_actions = migrations[35].sql.as_str();
        assert!(
            relay_admin_actions.contains("CREATE TABLE relay_admin_actions"),
            "migration 36 must create relay_admin_actions"
        );
        assert!(
            relay_admin_actions.contains("CREATE TABLE relay_admin_outbox"),
            "migration 36 must create relay_admin_outbox"
        );
        assert!(
            relay_admin_actions.contains("request_id"),
            "migration 36 relay_admin_actions must include request_id for idempotency"
        );
        assert!(
            relay_admin_actions.contains("step_marker"),
            "migration 36 relay_admin_actions must include step_marker for crash recovery"
        );

        assert_eq!(migrations[36].version, 37);
        let action_lease = migrations[36].sql.as_str();
        assert!(
            action_lease.contains("action_lease_token"),
            "migration 37 must add action_lease_token to relay_admin_actions"
        );
        assert!(
            action_lease.contains("action_lease_expires_at"),
            "migration 37 must add action_lease_expires_at to relay_admin_actions"
        );
        assert!(
            action_lease.contains("attempt_count"),
            "migration 37 must add attempt_count to relay_admin_outbox"
        );
        assert!(
            action_lease.contains("retry_after"),
            "migration 37 must add retry_after to relay_admin_outbox"
        );

        assert_eq!(migrations[38].version, 39);
        let operator_audit = migrations[38].sql.as_str();
        assert!(
            operator_audit.contains("CREATE TABLE relay_operator_audit"),
            "migration 39 must create relay_operator_audit"
        );
        assert!(
            operator_audit.contains("_operator_global_tables"),
            "migration 39 must register relay_operator_audit in _operator_global_tables"
        );

        assert_eq!(migrations[40].version, 41);
        let identity_foundation = migrations[40].sql.as_str();
        assert!(identity_foundation.contains("CREATE TABLE identity_bindings"));
        assert!(identity_foundation.contains("CREATE TABLE identity_lifecycle_history"));

        assert_eq!(migrations[41].version, 42);
        let authorization_foundation = migrations[41].sql.as_str();
        assert!(authorization_foundation.contains("CREATE TABLE authorization_events"));
        assert!(authorization_foundation.contains("CREATE TABLE protected_object_authority"));

        // Brownfield relay databases created through SQLx still carry the
        // production/sandbox constraint from 0015. Converge them to the same
        // dogfood-only authority declared by the desired-state schema.
        assert_eq!(migrations[42].version, 43);
        let dogfood_profile = migrations[42].sql.as_str();
        assert!(dogfood_profile.contains("DELETE FROM push_gateway_delegations"));
        assert!(dogfood_profile.contains("DELETE FROM push_gateway_installations"));
        assert!(dogfood_profile
            .contains("DROP CONSTRAINT push_gateway_installations_app_profile_check"));
        assert!(dogfood_profile.contains("CHECK (app_profile = 'buzz-ios-dogfood')"));
        assert!(!desired_schema.contains("app_profile"));

        // Drop the Phase-A NIP-FI relay-side authority ledger (0041 + 0042).
        // OSS Buzz is stateless for identity (spec v2, PR #7214); the durable
        // ledger tables are dead code. Restores community_write_fence_excluded_table
        // to its pre-0041 body so the deletion catalog no longer includes the
        // removed relations.
        assert_eq!(migrations[43].version, 44);
        let ledger_removal = migrations[43].sql.as_str();
        assert!(ledger_removal.contains("DROP TABLE authorization_operation_receipts"));
        assert!(ledger_removal.contains("DROP TABLE identity_bindings"));
        assert!(ledger_removal.contains("DROP TABLE authorization_events"));
        assert!(ledger_removal
            .contains("CREATE OR REPLACE FUNCTION community_write_fence_excluded_table"));
        // The restored exclusion function must NOT list any NIP-FI relation.
        assert!(!ledger_removal.contains("'authorization_operation_receipts'"));
        assert!(!ledger_removal.contains("'identity_bindings'"));
        assert_eq!(migrations[45].version, 46);
        assert!(migrations[45]
            .sql
            .as_str()
            .contains("CREATE TABLE storage_accounting_snapshots"));
        assert_eq!(migrations[47].version, 48);
        assert!(migrations[47]
            .sql
            .as_str()
            .contains("ADD COLUMN hash_version SMALLINT"));
        assert_eq!(migrations[49].version, 50);
        assert!(migrations[49]
            .sql
            .as_str()
            .contains("CREATE TABLE operator_listener_pubkeys"));
        assert!(migrations[49]
            .sql
            .as_str()
            .contains("CREATE TABLE operator_listener_outbox"));
        assert!(migrations[49]
            .sql
            .as_str()
            .contains("CREATE OR REPLACE FUNCTION community_write_fence_excluded_table"));
        assert!(migrations[49]
            .sql
            .as_str()
            .contains("'rate_limit_violations', 'operator_listener_outbox'"));
        for index in [
            "operator_listener_pubkeys_target",
            "operator_listener_pubkeys_created_at",
            "operator_listener_outbox_due",
            "operator_listener_outbox_recovery",
            "operator_listener_outbox_created_at",
        ] {
            assert!(
                migrations[49].sql.as_str().contains(index),
                "migration 0050 must declare {index}"
            );
            assert!(
                desired_schema.contains(index),
                "schema.sql must declare {index}"
            );
        }
        for index_shape in [
            "ON operator_listener_outbox (next_attempt_at, created_at, id)",
            "ON operator_listener_outbox (lease_until, created_at, id)",
        ] {
            assert!(
                migrations[49].sql.as_str().contains(index_shape),
                "migration 0050 must declare {index_shape}"
            );
            assert!(
                desired_schema.contains(index_shape),
                "schema.sql must declare {index_shape}"
            );
        }
        assert_eq!(migrations[51].version, 52);
        assert!(migrations[51]
            .sql
            .as_str()
            .contains("CREATE TABLE artifact_heads"));
    }

    #[test]
    fn every_pgschema_apply_runs_post_apply_reconciliation() {
        fn files_under(root: &Path) -> Vec<PathBuf> {
            let mut pending = vec![root.to_owned()];
            let mut files = Vec::new();

            while let Some(path) = pending.pop() {
                for entry in fs::read_dir(&path)
                    .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
                {
                    let path = entry.expect("directory entry").path();
                    if path.is_dir() {
                        pending.push(path);
                    } else {
                        files.push(path);
                    }
                }
            }

            files
        }

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let roots = [
            repo_root.join("scripts"),
            repo_root.join(".github/workflows"),
        ];
        let mut apply_count = 0;

        for path in roots.iter().flat_map(|root| files_under(root)) {
            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            let lines: Vec<_> = contents.lines().collect();

            for (index, line) in lines.iter().enumerate() {
                if !line.contains("./bin/pgschema apply") {
                    continue;
                }

                apply_count += 1;
                let following_lines = &lines[index + 1..(index + 7).min(lines.len())];
                assert!(
                    following_lines.iter().any(|line| line.contains(
                        "scripts/reconcile-schema-after-pgschema.sql"
                    )),
                    "{} must run scripts/reconcile-schema-after-pgschema.sql immediately after pgschema apply",
                    path.display()
                );
            }
        }

        assert!(
            apply_count > 0,
            "expected at least one pgschema apply caller"
        );
    }

    /// pgschema cannot drop a foreign key from a partitioned table, so the
    /// launcher that reuses its database drops those keys before apply.
    #[test]
    fn partitioned_foreign_key_drop_runs_before_reused_apply() {
        let launcher = include_str!("../../../../scripts/start-relay-for-tests.sh");
        let drop_at = launcher
            .find("scripts/drop-partitioned-foreign-keys.sql")
            .expect("start-relay-for-tests.sh runs scripts/drop-partitioned-foreign-keys.sql");
        let apply_at = launcher
            .find("./bin/pgschema apply")
            .expect("start-relay-for-tests.sh runs pgschema apply");
        assert!(
            drop_at < apply_at,
            "start-relay-for-tests.sh must drop the partitioned foreign keys before pgschema apply"
        );
    }

    /// The reconcile script repairs `events_pkey` after every apply, and
    /// `start-relay-for-tests.sh` runs the same repair before apply so a reused
    /// database reconciled before the repair existed can still be applied.
    #[test]
    fn events_pkey_repair_runs_before_reused_apply_and_matches_reconcile() {
        let repair = include_str!("../../../../scripts/repair-events-pkey.sql");
        let block = &repair[repair.find("DO $$").expect("repair script has a DO block")..];
        assert!(
            include_str!("../../../../scripts/reconcile-schema-after-pgschema.sql").contains(block),
            "scripts/reconcile-schema-after-pgschema.sql must carry scripts/repair-events-pkey.sql's \
             DO block verbatim"
        );

        let launcher = include_str!("../../../../scripts/start-relay-for-tests.sh");
        let repair_at = launcher
            .find("scripts/repair-events-pkey.sql")
            .expect("start-relay-for-tests.sh runs scripts/repair-events-pkey.sql");
        let apply_at = launcher
            .find("./bin/pgschema apply")
            .expect("start-relay-for-tests.sh runs pgschema apply");
        assert!(
            repair_at < apply_at,
            "start-relay-for-tests.sh must repair events_pkey before pgschema apply"
        );
    }

    /// `.pgschemaignore` hides dated monthlies from pgschema so a re-apply
    /// cannot drop the ones the relay created at runtime. Each monthly
    /// `schema/partitions/` declares must be exempt, or pgschema would stop
    /// creating it on a fresh database.
    #[test]
    fn pgschemaignore_exempts_exactly_the_declared_monthlies() {
        let ignore =
            fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.pgschemaignore"))
                .expect("read .pgschemaignore");
        let exempt: BTreeSet<String> = ignore
            .lines()
            .filter_map(|line| {
                line.trim()
                    .trim_end_matches(',')
                    .strip_prefix("\"!")?
                    .strip_suffix('"')
            })
            .map(str::to_owned)
            .collect();
        assert_eq!(
            exempt,
            declared_monthlies(),
            ".pgschemaignore `!` exemptions must match the monthlies schema/partitions/ declares"
        );
    }

    #[test]
    fn workflow_run_error_codes_are_additive_and_backfilled_without_parsing_diagnostics() {
        let mut migrations: Vec<_> = MIGRATOR.iter().collect();
        migrations.sort_by_key(|migration| migration.version);

        assert_eq!(migrations[30].version, 31);
        let sql = migrations[30].sql.as_str();
        assert!(sql.contains("ALTER TABLE workflow_runs ADD COLUMN error_code TEXT"));
        assert!(sql.contains("SET error_code = 'legacy_unclassified'"));
        assert!(sql.contains("status IN ('failed', 'cancelled')"));
        assert!(!sql.contains("error_message LIKE"));
        assert!(!MIGRATOR
            .iter()
            .find(|migration| migration.version == 1)
            .expect("initial migration")
            .sql
            .as_str()
            .contains("error_code"));
        assert!(
            crate::test_support::desired_state_schema_sql().contains("error_code          TEXT")
        );
    }

    /// `schema/schema.sql` includes every desired-state file exactly once, and
    /// `schema/tables/public/` (the SchemaBot schema directory's `public`
    /// namespace) holds only one table per file: its CREATE TABLE plus the
    /// CREATE INDEX statements on it. Types, partitions and seed rows belong
    /// in the sibling directories SchemaBot never reads, and no file declares a
    /// trigger, function, procedure, rule or foreign key.
    #[test]
    fn desired_state_schema_layout_is_complete_and_schemabot_shaped() {
        use std::collections::BTreeSet;

        fn sql_files(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("read schema directory") {
                let path = entry.expect("schema directory entry").path();
                if path.is_dir() {
                    sql_files(&path, root, out);
                } else if path.extension().is_some_and(|ext| ext == "sql") {
                    let relative = path.strip_prefix(root).expect("schema-relative path");
                    out.push(relative.to_str().expect("utf-8 path").replace('\\', "/"));
                }
            }
        }

        let schema_dir = crate::test_support::desired_state_schema_dir();
        let manifest =
            std::fs::read_to_string(schema_dir.join("schema.sql")).expect("read schema/schema.sql");
        let mut included = Vec::new();
        for line in manifest.lines() {
            if let Some(include) = line.strip_prefix("\\i ") {
                included.push(include.trim().to_owned());
            }
        }
        let included_set: BTreeSet<_> = included.iter().cloned().collect();
        assert_eq!(
            included.len(),
            included_set.len(),
            "schema.sql includes a file twice"
        );

        let mut on_disk = Vec::new();
        sql_files(&schema_dir, &schema_dir, &mut on_disk);
        let on_disk: BTreeSet<_> = on_disk.into_iter().filter(|f| f != "schema.sql").collect();
        assert_eq!(
            on_disk, included_set,
            "every schema/ file must be included by schema/schema.sql exactly once"
        );
        let violations: Vec<String> = std::iter::once("schema.sql")
            .chain(included.iter().map(String::as_str))
            .flat_map(|file| {
                let text =
                    std::fs::read_to_string(schema_dir.join(file)).expect("read schema file");
                desired_state_file_violations(file, &text)
            })
            .collect();
        assert!(
            violations.is_empty(),
            "docs/database.md Rules 1, 2 and 4:\n{}",
            violations.join("\n")
        );

        fn strip_comments(text: &str) -> String {
            text.lines()
                .map(|line| line.split_once("--").map_or(line, |(code, _)| code))
                .collect::<Vec<_>>()
                .join("\n")
        }

        // Table and index DDL must live in its table file, where SchemaBot
        // reads it. A merge conflict resolved by pasting DDL into the manifest,
        // or DDL in a sibling directory, would still build and pass CI.
        for line in strip_comments(&manifest).lines().map(str::trim) {
            assert!(
                line.is_empty()
                    || line.starts_with("\\i ")
                    || line.to_ascii_uppercase().starts_with("CREATE EXTENSION "),
                "schema/schema.sql may only hold \\i includes and CREATE EXTENSION; \
                 put table DDL in tables/public/<table>.sql: {line:.80}"
            );
        }
        let non_table_files = std::iter::once("schema.sql").chain(
            included
                .iter()
                .map(String::as_str)
                .filter(|f| !f.starts_with("tables/public/")),
        );
        for file in non_table_files {
            let text = std::fs::read_to_string(schema_dir.join(file)).expect("read schema file");
            for statement in strip_comments(&text).to_ascii_uppercase().split(';') {
                let tokens: Vec<_> = statement.split_whitespace().collect();
                assert!(
                    !tokens.windows(2).any(|pair| matches!(
                        pair,
                        ["CREATE" | "UNIQUE", "INDEX"] | ["DROP" | "ALTER", "TABLE" | "INDEX"]
                    )),
                    "{file} may not create, alter or drop tables or indexes; \
                     change tables/public/<table>.sql instead"
                );
                let creates_table = tokens.iter().enumerate().any(|(i, token)| {
                    *token == "CREATE"
                        && tokens[i + 1..].iter().find(|t| {
                            !matches!(**t, "UNLOGGED" | "TEMP" | "TEMPORARY" | "GLOBAL" | "LOCAL")
                        }) == Some(&"TABLE")
                });
                assert!(
                    !creates_table
                        || (file.starts_with("partitions/")
                            && tokens.windows(2).any(|pair| pair == ["PARTITION", "OF"])),
                    "{file} may not CREATE TABLE; only partitions/ may, and only PARTITION OF. \
                     Declare tables in tables/public/<table>.sql"
                );
            }
        }

        let tables_dir = schema_dir.join("tables");
        for entry in std::fs::read_dir(&tables_dir).expect("read schema/tables") {
            let path = entry.expect("schema/tables entry").path();
            assert!(
                path.is_dir() && path.file_name().is_some_and(|name| name == "public"),
                "schema/tables may contain only the `public` namespace: {}",
                path.display()
            );
        }
        let mut tables = 0;
        for file in included.iter().filter(|f| f.starts_with("tables/public/")) {
            let table = file
                .strip_prefix("tables/public/")
                .and_then(|name| name.strip_suffix(".sql"))
                .expect("table file name");
            let text = std::fs::read_to_string(schema_dir.join(file)).expect("read table file");
            let code = strip_comments(&text);
            let mut creates = 0;
            for statement in code
                .split(';')
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            {
                if statement.is_empty() {
                    continue;
                }
                if let Some(rest) = statement.strip_prefix("CREATE TABLE ") {
                    assert!(
                        rest.starts_with(&format!("{table} (")) && !rest.contains(" PARTITION OF "),
                        "{file} may only create table {table}: {statement:.80}"
                    );
                    creates += 1;
                } else {
                    let index = statement
                        .strip_prefix("CREATE INDEX ")
                        .or_else(|| statement.strip_prefix("CREATE UNIQUE INDEX "))
                        .unwrap_or_else(|| {
                            panic!("{file} may only hold CREATE TABLE/INDEX: {statement:.80}")
                        });
                    assert!(
                        !index.starts_with("IF NOT EXISTS ")
                            && !index.starts_with("CONCURRENTLY "),
                        "{file} must use a plain CREATE INDEX (SchemaBot refuses IF NOT EXISTS and CONCURRENTLY): {statement:.80}"
                    );
                    assert!(
                        index.contains(&format!(" ON {table} ")),
                        "{file} may only index {table}: {statement:.80}"
                    );
                }
            }
            assert_eq!(creates, 1, "{file} must create exactly one table");
            tables += 1;
        }
        assert!(tables > 0, "schema/tables/public declares no tables");
    }

    #[test]
    fn push_match_trigger_is_narrowed_to_message_kinds_additively() {
        let mut migrations: Vec<_> = MIGRATOR.iter().collect();
        migrations.sort_by_key(|migration| migration.version);

        assert_eq!(migrations[39].version, 40);
        let sql = migrations[39].sql.as_str();
        assert!(sql.contains("CREATE OR REPLACE FUNCTION enqueue_push_match_job"));
        assert!(sql.contains("NEW.kind IN (9, 40002, 45001, 45003)"));
        assert!(!sql.contains("NEW.kind IN (7, 9, 1059, 40007, 46010)"));

        let desired_schema = crate::test_support::desired_state_schema_sql();
        assert!(!desired_schema.contains("enqueue_push_match_job"));
        assert!(!desired_schema.contains("events_enqueue_push_match"));
        assert!(!desired_schema.contains("NEW.kind IN (7, 9, 1059, 40007, 46010)"));
    }

    #[test]
    fn migration_lint_detects_tables_missing_community_id_by_default() {
        let sql = r#"
            CREATE TABLE communities (id UUID PRIMARY KEY);
            CREATE TABLE widgets (id UUID PRIMARY KEY);
            CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
            INSERT INTO _operator_global_tables (table_name, reason) VALUES
                ('communities', 'tenant registry'),
                ('_operator_global_tables', 'registry');
        "#;

        let definitions = create_table_definitions(sql);
        let scoped = scoped_tables(sql);
        let missing = definitions
            .into_iter()
            .filter(|(table, _)| scoped.contains(table))
            .filter(|(_, definitions)| !table_has_not_null_community_id(definitions))
            .map(|(table, _)| table)
            .collect::<Vec<_>>();

        assert_eq!(missing, vec!["widgets"]);
    }

    #[test]
    fn migration_lint_detects_scoped_key_constraints_not_led_by_community_id() {
        let sql = r#"
            CREATE TABLE widgets (
                community_id UUID NOT NULL,
                id UUID PRIMARY KEY,
                slug TEXT,
                CONSTRAINT widgets_name_unique UNIQUE (slug)
            );
            CREATE UNIQUE INDEX idx_widgets_slug ON widgets (slug);
            ALTER TABLE widgets ADD CONSTRAINT widgets_alter_slug_unique UNIQUE (slug);
            CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
            INSERT INTO _operator_global_tables (table_name, reason) VALUES
                ('_operator_global_tables', 'registry');
        "#;

        let violations = scoped_constraint_violations(sql);

        assert!(violations
            .iter()
            .any(|violation| violation.kind == ConstraintKind::PrimaryKey));
        assert_eq!(
            violations
                .iter()
                .filter(|violation| violation.kind == ConstraintKind::Unique)
                .count(),
            3
        );
    }

    #[test]
    fn migration_lint_accepts_scoped_key_constraints_led_by_community_id() {
        let sql = r#"
            CREATE TABLE widgets (
                community_id UUID NOT NULL,
                id UUID NOT NULL,
                slug TEXT NOT NULL,
                PRIMARY KEY (community_id, id),
                UNIQUE (community_id, slug)
            );
            CREATE UNIQUE INDEX idx_widgets_slug ON widgets (community_id, slug);
            ALTER TABLE widgets ADD CONSTRAINT widgets_alter_slug_unique UNIQUE (community_id, slug);
            CREATE TABLE _operator_global_tables (table_name TEXT PRIMARY KEY, reason TEXT NOT NULL);
            INSERT INTO _operator_global_tables (table_name, reason) VALUES
                ('_operator_global_tables', 'registry');
        "#;

        assert!(scoped_constraint_violations(sql).is_empty());
    }

    #[test]
    fn schema_object_lint_reports_each_construct_with_its_line() {
        let sql = "-- A comment may say REFERENCES or CREATE FUNCTION.\n\
                   CREATE TABLE widgets (community_id UUID NOT NULL, parent UUID);\n\
                   CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;\n\
                   create or replace\n\
                   procedure p() LANGUAGE sql AS $$ $$;\n\
                   CREATE CONSTRAINT TRIGGER t AFTER INSERT ON widgets FOR EACH ROW EXECUTE FUNCTION f();\n\
                   CREATE EVENT TRIGGER e ON ddl_command_start EXECUTE FUNCTION f();\n\
                   CREATE RULE r AS ON INSERT TO widgets DO INSTEAD NOTHING;\n\
                   ALTER TABLE widgets ADD COLUMN owner UUID REFERENCES widgets (parent);\n\
                   ALTER TABLE widgets ADD CONSTRAINT fk FOREIGN KEY (parent) REFERENCES widgets (parent);\n\
                   DO $$ BEGIN EXECUTE 'CREATE TRIGGER t2 BEFORE INSERT ON widgets FOR EACH ROW EXECUTE FUNCTION f()'; END $$;\n\
                   CREATE OR REPLACE VIEW v AS SELECT 1;\n\
                   CREATE INDEX idx_widgets ON widgets (community_id);\n\
                   CREATE /* a helper for this migration */ FUNCTION g() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;\n\
                   ALTER TABLE widgets ADD CONSTRAINT fk2 FOREIGN /* the parent */ KEY (parent)\n\
                   /* a block comment\n\
                   over two lines, /* nested */ CREATE FUNCTION h() */ DROP FUNCTION g();\n\
                   ALTER TABLE widgets ADD COLUMN section text DEFAULT 'references';\n\
                   COMMENT ON TABLE widgets IS 'Never CREATE TRIGGER here; it''s FOREIGN KEY free';\n\
                   ALTER TABLE widgets ADD COLUMN \"references\" text;\n\
                   DO $body$ BEGIN EXECUTE format('CREATE TRIGGER %I AFTER INSERT ON widgets', 't3'); END $body$;\n\
                   DO $$ BEGIN EXECUTE E'CREATE RULE r2 AS ON INSERT TO widgets DO INSTEAD NOTHING'; END $$;\n\
                   COMMENT ON COLUMN widgets.owner IS $$Owner's id$$;\n\
                   ALTER TABLE widgets ADD COLUMN owner2 UUID REFERENCES widgets (parent);\n\
                   DO $outer$ BEGIN EXECUTE $inner$CREATE FUNCTION i() RETURNS int LANGUAGE sql AS 'SELECT 1'$inner$;\n\
                   END $outer$;\n\
                   SELECT $1 FROM widgets; CREATE RULE r3 AS ON INSERT TO widgets DO INSTEAD NOTHING;\n";
        let found = forbidden_schema_objects(sql);
        let found: Vec<_> = found.iter().map(|(line, c)| (*line, c.as_str())).collect();
        assert_eq!(
            found,
            [
                (3, "CREATE FUNCTION"),
                (4, "CREATE OR REPLACE PROCEDURE"),
                (6, "CREATE CONSTRAINT TRIGGER"),
                (7, "CREATE EVENT TRIGGER"),
                (8, "CREATE RULE"),
                (9, "REFERENCES"),
                (10, "FOREIGN KEY"),
                (10, "REFERENCES"),
                (11, "CREATE TRIGGER"),
                (14, "CREATE FUNCTION"),
                (15, "FOREIGN KEY"),
                (21, "CREATE TRIGGER"),
                (22, "CREATE RULE"),
                (24, "REFERENCES"),
                (25, "CREATE FUNCTION"),
                (27, "CREATE RULE"),
            ]
        );
    }

    #[test]
    fn data_write_lint_reports_each_write_with_its_line() {
        let sql = "-- A comment may say UPDATE widgets SET x = 1 or DELETE FROM widgets.\n\
                   UPDATE widgets SET owner = NULL WHERE owner = '';\n\
                   update only public.widgets as w\n\
                   set owner = NULL;\n\
                   DELETE FROM widgets WHERE owner IS NULL;\n\
                   INSERT INTO widget_counts (community_id, n) SELECT community_id, count(*) FROM widgets GROUP BY 1;\n\
                   INSERT INTO widget_counts WITH c AS (SELECT 1) SELECT * FROM c;\n\
                   INSERT INTO _operator_global_tables (table_name, reason) VALUES ('widgets', 'global');\n\
                   INSERT INTO replica_heartbeat DEFAULT VALUES;\n\
                   INSERT INTO seeds (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET id = EXCLUDED.id;\n\
                   MERGE INTO widgets USING other ON true WHEN MATCHED THEN DELETE;\n\
                   TRUNCATE widgets;\n\
                   CREATE TABLE widget_copy AS SELECT * FROM widgets;\n\
                   CREATE UNLOGGED TABLE IF NOT EXISTS public.widget_copy2 AS TABLE widgets;\n\
                   CREATE MATERIALIZED VIEW widget_view AS SELECT 1;\n\
                   DO $$ BEGIN EXECUTE format('UPDATE %I SET owner = NULL', 'widgets'); END $$;\n\
                   GRANT SELECT, UPDATE, DELETE, TRUNCATE ON widgets TO reader;\n\
                   GRANT UPDATE (owner) ON widgets TO writer;\n\
                   SELECT 1 FROM widgets FOR UPDATE;\n\
                   SELECT 1 FROM widgets FOR NO KEY UPDATE;\n\
                   ALTER TABLE widgets ALTER COLUMN owner SET DEFAULT '';\n\
                   CREATE TABLE widget_log (community_id UUID NOT NULL, note text DEFAULT 'DELETE FROM widgets');\n\
                   CREATE OR REPLACE VIEW widget_names AS SELECT 1;\n\
                   COMMENT ON TABLE widgets IS 'Never UPDATE widgets SET owner here';\n\
                   DO $$ BEGIN IF EXISTS (SELECT 1 FROM widgets) THEN RAISE EXCEPTION 'backfill first'; END IF; END $$;\n\
                   INSERT INTO seeds (id) VALUES ((SELECT max(id) FROM widgets));\n\
                   SELECT * INTO widget_backup FROM widgets;\n\
                   DO $$ DECLARE n int; BEGIN SELECT count(*) INTO n FROM widgets; END $$;\n\
                   DO $$ DECLARE populated boolean; BEGIN EXECUTE format('SELECT EXISTS(SELECT 1 FROM %I)', 'widgets') INTO populated; END $$;\n\
                   WITH ids AS (SELECT 1) INSERT INTO seeds SELECT * FROM ids;\n";
        let found = migration_data_writes(sql);
        let found: Vec<_> = found.iter().map(|(line, w)| (*line, w.as_str())).collect();
        assert_eq!(
            found,
            [
                (2, "UPDATE"),
                (3, "UPDATE"),
                (5, "DELETE FROM"),
                (6, "INSERT INTO … SELECT"),
                (7, "INSERT INTO … WITH"),
                (10, "UPDATE"),
                (11, "MERGE INTO"),
                (12, "TRUNCATE"),
                (13, "CREATE TABLE … AS"),
                (14, "CREATE TABLE … AS"),
                (15, "CREATE MATERIALIZED VIEW"),
                (16, "UPDATE"),
                (26, "INSERT INTO … VALUES (SELECT …)"),
                (27, "SELECT … INTO"),
                (30, "INSERT INTO … SELECT"),
            ]
        );
    }

    #[test]
    fn desired_state_file_check_rejects_forbidden_directories_and_objects() {
        let cases = [
            ("functions/placeholder.sql", "-- empty", 1),
            ("triggers/placeholder.sql", "", 1),
            (
                "tables/public/widgets.sql",
                "CREATE TABLE widgets (\n  parent uuid REFERENCES widgets (id)\n);",
                1,
            ),
            (
                "seeds/widgets.sql",
                "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;",
                1,
            ),
            (
                "tables/public/widgets.sql",
                "CREATE TABLE widgets (id uuid, section text DEFAULT 'references');",
                0,
            ),
            (
                "types/widget_kind.sql",
                "CREATE TYPE widget_kind AS ENUM ('a');",
                0,
            ),
            (
                "sequences/widget_number.sql",
                "CREATE SEQUENCE widget_number AS BIGINT;",
                0,
            ),
            ("schema.sql", "\\i tables/public/widgets.sql", 0),
        ];
        for (file, text, expected) in cases {
            let violations = desired_state_file_violations(file, text);
            assert_eq!(violations.len(), expected, "{file}: {violations:?}");
        }
        assert_eq!(
            desired_state_file_violations(
                "tables/public/widgets.sql",
                "CREATE TABLE widgets (\n  parent uuid REFERENCES widgets (id)\n);"
            ),
            ["schema/tables/public/widgets.sql:2: REFERENCES"]
        );
    }

    /// Returns `true` when the first SQL statement in `sql` is
    /// `SET LOCAL lock_timeout = <bounded>` (or `TO <bounded>`), ignoring
    /// leading/interspersed `--` and nested `/* ... */` comments. Rejects
    /// `-- no-transaction` migrations (where `SET LOCAL` is a no-op), `0`,
    /// `'0ms'`, `DEFAULT`, sub-millisecond values that PostgreSQL rounds down
    /// to `0` (unbounded), and any non-positive or malformed value.
    fn starts_with_bounded_lock_timeout(sql: &str) -> bool {
        if sql
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("-- no-transaction"))
        {
            return false;
        }
        let chars: Vec<char> = sql.chars().collect();
        let mut tokens: Vec<String> = Vec::new();
        let mut i = 0;

        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            if c.is_whitespace() {
                i += 1;
            } else if c == '-' && next == Some('-') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            } else if c == '/' && next == Some('*') {
                let mut depth = 0;
                while i < chars.len() {
                    match (chars[i], chars.get(i + 1)) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
            } else if c == ';' {
                break;
            } else if c == '=' {
                tokens.push("=".to_owned());
                i += 1;
            } else if c == '\'' || c == '"' {
                let quote = c;
                let mut body = String::new();
                i += 1;
                while i < chars.len() {
                    if chars[i] == quote && chars.get(i + 1) == Some(&quote) {
                        body.push(quote);
                        i += 2;
                    } else if chars[i] == quote {
                        i += 1;
                        break;
                    } else {
                        body.push(chars[i]);
                        i += 1;
                    }
                }
                tokens.push(body);
            } else {
                let start = i;
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], ';' | '=' | '\'' | '"')
                    && !(chars[i] == '-' && chars.get(i + 1) == Some(&'-'))
                    && !(chars[i] == '/' && chars.get(i + 1) == Some(&'*'))
                {
                    i += 1;
                }
                tokens.push(chars[start..i].iter().collect());
            }
            if tokens.len() > 5 {
                return false;
            }
        }

        if tokens.len() != 5 {
            return false;
        }
        if !tokens[0].eq_ignore_ascii_case("set")
            || !tokens[1].eq_ignore_ascii_case("local")
            || !tokens[2].eq_ignore_ascii_case("lock_timeout")
            || !(tokens[3] == "=" || tokens[3].eq_ignore_ascii_case("to"))
        {
            return false;
        }

        let value = tokens[4].trim();
        if value.is_empty() || value.eq_ignore_ascii_case("default") {
            return false;
        }
        let num_end = value
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .unwrap_or(value.len());
        let (num_part, unit_part) = value.split_at(num_end);
        let Ok(amount) = num_part.parse::<f64>() else {
            return false;
        };
        if !amount.is_finite() || amount <= 0.0 {
            return false;
        }
        let unit = unit_part.trim().to_ascii_lowercase();
        let ms = match unit.as_str() {
            "" | "ms" => amount,
            "us" => amount / 1_000.0,
            "s" => amount * 1_000.0,
            "min" => amount * 60_000.0,
            "h" => amount * 3_600_000.0,
            "d" => amount * 86_400_000.0,
            _ => return false,
        };
        ms.is_finite() && ms >= 1.0
    }

    #[test]
    fn lock_timeout_guard_handles_comments_and_rejects_unbounded_values() {
        let cases = [
            ("SET LOCAL lock_timeout = '5s'; SELECT 1;", true),
            ("set local lock_timeout to '500ms';", true),
            ("SET LOCAL lock_timeout = 5000;", true),
            ("SET LOCAL lock_timeout = '1ms';", true),
            ("SET LOCAL lock_timeout = '1000us';", true),
            (
                "/* block header\n /* nested comment */ */\n-- line comment\nSET LOCAL lock_timeout = '5s';\nALTER TABLE t ADD COLUMN x INT;",
                true,
            ),
            ("SET /* inline */ LOCAL lock_timeout = '10s';", true),
            ("SET LOCAL lock_timeout = 0;", false),
            ("SET LOCAL lock_timeout = '0';", false),
            ("SET LOCAL lock_timeout = '0ms';", false),
            ("SET LOCAL lock_timeout = '0s';", false),
            ("SET LOCAL lock_timeout = '1us';", false),
            ("SET LOCAL lock_timeout = '500us';", false),
            ("SET LOCAL lock_timeout = '0.4ms';", false),
            ("SET LOCAL lock_timeout = DEFAULT;", false),
            ("SET LOCAL lock_timeout TO default;", false),
            ("SET LOCAL lock_timeout = '-5s';", false),
            ("SET lock_timeout = '5s';", false),
            (
                "-- no-transaction\nSET LOCAL lock_timeout = '5s';",
                false,
            ),
            ("ALTER TABLE t ADD COLUMN x INT;\nSET LOCAL lock_timeout = '5s';", false),
            ("/* only a comment */", false),
        ];
        for (sql, expected) in cases {
            assert_eq!(
                starts_with_bounded_lock_timeout(sql),
                expected,
                "unexpected result for SQL: {sql:?}"
            );
        }
    }

    #[test]
    fn new_migrations_start_by_bounding_the_lock_wait() {
        // A DDL statement queued behind a long transaction blocks every query on
        // the table until it gets its lock, so a migration without a lock_timeout
        // can stall the relay fleet during a deploy (docs/database.md rule 6).
        // The versions listed predate the rule. The push gateway's migrations
        // follow the same rules.
        let roots = [
            ("migrations", 66),
            ("crates/buzz-push-gateway/migrations", 6),
        ];
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut missing = Vec::new();
        for (dir, last_exempt) in roots {
            for entry in fs::read_dir(repo.join(dir)).expect("read migrations directory") {
                let path = entry.expect("migrations entry").path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(version) = name
                    .strip_suffix(".sql")
                    .and_then(|stem| stem.split('_').next())
                    .and_then(|version| version.parse::<u32>().ok())
                else {
                    continue;
                };
                if version <= last_exempt {
                    continue;
                }
                let sql = fs::read_to_string(&path).expect("read migration");
                if !starts_with_bounded_lock_timeout(&sql) {
                    missing.push(format!("{dir}/{name}"));
                }
            }
        }
        missing.sort();
        assert!(
            missing.is_empty(),
            "start each migration with `SET LOCAL lock_timeout = '5s';` before any other statement:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn migrations_after_retirement_add_no_triggers_functions_or_foreign_keys() {
        let violations: Vec<String> = migrations_after(LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION)
            .into_iter()
            .flat_map(|(name, sql)| {
                forbidden_schema_objects(&sql)
                    .into_iter()
                    .map(move |(line, construct)| format!("migrations/{name}:{line}: {construct}"))
            })
            .collect();
        assert!(
            violations.is_empty(),
            "docs/database.md Rules 1 and 2: a migration may not add a trigger, function, \
             procedure, rule or foreign key. Do the work in the owning writer's transaction:\n{}",
            violations.join("\n")
        );
    }

    /// Community deletion skips a tenant table its release does not list,
    /// on the premise that only application code fills a new table. A
    /// migration that writes rows, such as `0007`'s backfill, breaks that
    /// premise and Rule 3.
    #[test]
    fn migrations_after_last_data_write_write_no_rows() {
        let violations: Vec<String> = migrations_after(LAST_MIGRATION_WITH_DATA_WRITES)
            .into_iter()
            .flat_map(|(name, sql)| {
                migration_data_writes(&sql)
                    .into_iter()
                    .map(move |(line, write)| format!("migrations/{name}:{line}: {write}"))
            })
            .collect();
        assert!(
            violations.is_empty(),
            "docs/database.md Rule 3: a migration may not write rows. Use a backfill \
             (docs/data-backfills.md); constant seed rows may use INSERT … VALUES:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn all_non_operator_global_tables_have_not_null_community_id() {
        let sql = migration_sql();
        let sql = sql.as_str();
        let scoped = scoped_tables(sql);
        let missing = create_table_definitions(sql)
            .into_iter()
            .filter(|(table, _)| scoped.contains(table))
            .filter(|(_, definitions)| !table_has_not_null_community_id(definitions))
            .map(|(table, _)| table)
            .collect::<Vec<_>>();

        assert!(
            missing.is_empty(),
            "every table not listed in _operator_global_tables must carry NOT NULL community_id; missing: {}",
            missing.join(", ")
        );
    }

    #[test]
    fn scoped_primary_key_and_unique_constraints_lead_with_community_id() {
        let sql = migration_sql();
        let sql = sql.as_str();
        let violations = scoped_constraint_violations(sql)
            .into_iter()
            .map(|constraint| {
                format!(
                    "{}. {:?} constraint must lead with community_id: {}",
                    constraint.table, constraint.kind, constraint.description
                )
            })
            .collect::<Vec<_>>();

        assert!(
            violations.is_empty(),
            "tenant-scoped tables are all tables not listed in _operator_global_tables; primary key and unique constraints, and unique indexes, on those tables must lead with community_id:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn channels_community_id_is_immutable_after_insert() {
        let sql = migration_sql();
        let sql = sql.as_str();
        let forbidden_mutations = forbidden_channels_community_id_mutations(sql);

        assert!(
            forbidden_mutations.is_empty(),
            "channels.community_id must not be re-tenanted after insert; forbidden migration statements:\n{}",
            forbidden_mutations.join("\n---\n")
        );
    }

    #[test]
    fn migration_execution_cannot_bypass_schema_destruction_lock() {
        fn rust_sources(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read workspace source dir") {
                let path = entry.expect("read workspace source entry").path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|name| name == "target") {
                        continue;
                    }
                    rust_sources(&path, files);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
        }
        fn count(haystack: &str, needle: &str) -> usize {
            haystack.matches(needle).count()
        }

        // Build the needles so this test's own source never matches them.
        let migrate_macro = ["sqlx", "::migrate!"].concat();
        let migrator_run = ["MIGRATOR", ".run("].concat();
        let migrator_run_to = ["MIGRATOR", ".run_to("].concat();

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let this_file = manifest_dir.join("src/runtime/migration.rs");
        let crates_dir = manifest_dir.parent().expect("workspace crates dir");
        // The push gateway migrates its own dedicated authority database; it
        // never holds relay tenant tables, so it is exempt from the relay
        // schema/destruction lock. The community_id check below keeps that
        // exemption honest.
        let push_gateway_exception = crates_dir.join("buzz-push-gateway/src/postgres.rs");
        let push_gateway_migrations = crates_dir.join("buzz-push-gateway/migrations");
        for entry in
            std::fs::read_dir(&push_gateway_migrations).expect("read push gateway migrations")
        {
            let path = entry.expect("read push gateway migration entry").path();
            let sql = std::fs::read_to_string(&path).expect("read push gateway migration");
            assert!(
                !sql.to_ascii_lowercase().contains("community_id"),
                "{} defines community-scoped data; its migrator would bypass the \
                 schema/destruction lock and must move under buzz-db migrations",
                path.display()
            );
        }
        let mut files = Vec::new();
        rust_sources(crates_dir, &mut files);
        for path in &files {
            let source = std::fs::read_to_string(path).expect("read rust source");
            let (macro_hits, run_hits, run_to_hits) = (
                count(&source, &migrate_macro),
                count(&source, &migrator_run),
                count(&source, &migrator_run_to),
            );
            if *path == this_file {
                assert_eq!(
                    (macro_hits, run_hits, run_to_hits),
                    (1, 1, 2),
                    "migration.rs must embed the migrator once, run it once in production, \
                     and have one test-only and one production bounded run"
                );
            } else if *path == push_gateway_exception {
                continue;
            } else {
                assert_eq!(
                    (macro_hits, run_hits, run_to_hits),
                    (0, 0, 0),
                    "{} embeds or runs a SQLx migrator outside the schema/destruction \
                     lock contract; route migration execution through \
                     buzz_db migration::run_migrations",
                    path.display()
                );
            }
        }

        // Within migration.rs, the single run site must sit inside
        // `run_migrations_locked`, and the only public entry point must wrap
        // it in the exclusive session lock.
        let source = std::fs::read_to_string(&this_file).expect("read migration.rs");
        let entry = source
            .find("pub async fn run_migrations(")
            .expect("public migration entry point");
        let locked = source
            .find("async fn run_migrations_locked(")
            .expect("locked migration body");
        let wrapper = source
            .find("async fn with_exclusive_schema_destruction_lock")
            .expect("exclusive lock wrapper");
        let run_site = source.find(&migrator_run).expect("migrator run site");
        let run_to_site = source
            .find(&migrator_run_to)
            .expect("bounded test migrator run site");
        assert!(
            source[entry..locked].contains("with_exclusive_schema_destruction_lock("),
            "run_migrations must delegate through the exclusive schema/destruction lock"
        );
        let production_run_to_site = source[run_to_site + 1..]
            .find(&migrator_run_to)
            .map(|offset| run_to_site + 1 + offset)
            .expect("production bounded migrator run site");
        assert!(
            run_site > locked
                && run_site < wrapper
                && production_run_to_site > locked
                && production_run_to_site < run_site,
            "the production migrator run sites must live inside run_migrations_locked"
        );
        assert!(
            run_to_site > entry
                && run_to_site < locked
                && source[entry..run_to_site].contains("#[cfg(test)]")
                && source[entry..run_to_site].contains("with_exclusive_schema_destruction_lock("),
            "the bounded migrator run must remain test-only and use the exclusive lock wrapper"
        );
        assert!(
            source[wrapper..].contains("pg_advisory_lock($1)")
                && source[wrapper..].contains("pg_advisory_unlock($1)"),
            "the lock wrapper must acquire and explicitly release the session lock"
        );
    }

    #[test]
    fn owner_deletion_auto_approval_migration_matches_desired_schema() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 53)
            .expect("embedded migration 0053")
            .sql
            .as_ref()
            .to_ascii_lowercase();
        let schema = crate::test_support::desired_state_schema_sql().to_ascii_lowercase();

        for sql in [&migration, &schema] {
            assert!(sql.contains("approval_origin text not null default 'operator'"));
            assert!(sql.contains("approval_origin in ('operator', 'owner_automatic')"));
            assert!(sql.contains("'submitted', 'approved', 'fenced'"));
            assert!(sql.contains("community_deletion_requests_owner_preparable"));
            assert!(sql.contains("request_origin = 'owner'"));
            assert!(sql.contains("stage = 'submitted'"));
        }
        assert!(migration.contains("set local lock_timeout = '5s'"));
    }

    #[test]
    fn owner_deletion_quota_reservation_index_matches_desired_schema() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 54)
            .expect("embedded migration 0054")
            .sql
            .as_ref()
            .to_ascii_lowercase();
        let schema = crate::test_support::desired_state_schema_sql().to_ascii_lowercase();

        for sql in [&migration, &schema] {
            assert!(sql.contains("community_deletion_requests_owner_quota_reservations"));
            assert!(sql.contains("request_origin = 'owner'"));
            assert!(sql.contains("stage <> 'aborted'"));
            assert!(sql.contains("include (community_id, completed_at)"));
        }
        assert!(migration.contains("set local lock_timeout = '5s'"));
    }

    /// Structural parity between migration 0029's deletion surface and the
    /// desired-state bootstrap schema (`schema/schema.sql`).
    ///
    /// Compares parsed statements, not substrings: every deletion control-
    /// plane table, function, trigger, and index 0028 creates must exist in
    /// schema.sql with an identical normalized definition; every operator-
    /// global registry row 0028 inserts must be inserted by schema.sql; every column
    /// 0028 adds to `communities` must exist in the desired-state
    /// `communities` table. A desired-state bootstrap that passes this test
    /// cannot silently omit part of the deletion surface the way the
    /// pre-parity schema.sql omitted `community_deletion_manifest_keys` (and
    /// its immutability trigger) and `storage_taxonomy_sweeps` — booting
    /// healthy, then wedging post-fence when the freeze stage first touched
    /// the missing relation.
    #[test]
    fn deletion_surface_parity_between_migration_0029_and_schema_sql() {
        use std::collections::BTreeMap;

        #[derive(Default)]
        struct DeletionSurface {
            tables: BTreeMap<String, String>,
            functions: BTreeMap<String, String>,
            triggers: BTreeMap<String, String>,
            indexes: BTreeSet<String>,
            registry_rows: BTreeSet<(String, String)>,
            communities_added_columns: BTreeSet<String>,
        }

        fn quoted_strings(statement: &str) -> Vec<String> {
            let mut strings = Vec::new();
            let mut current: Option<String> = None;
            let mut chars = statement.chars().peekable();
            while let Some(ch) = chars.next() {
                match (&mut current, ch) {
                    (None, '\'') => current = Some(String::new()),
                    (Some(literal), '\'') => {
                        if chars.peek() == Some(&'\'') {
                            literal.push('\'');
                            chars.next();
                        } else {
                            strings.push(current.take().expect("open literal"));
                        }
                    }
                    (Some(literal), other) => literal.push(other),
                    (None, _) => {}
                }
            }
            strings
        }

        /// Drop foreign-key elements and inline `REFERENCES` clauses from a
        /// normalized `CREATE TABLE`.
        fn without_foreign_keys(table: &str) -> String {
            let open = table.find('(').expect("table body");
            let close = find_matching_paren(table, open).expect("table body end");
            let elements: Vec<String> = split_top_level_csv(&table[open + 1..close])
                .into_iter()
                .filter(|element| !element.starts_with("foreign key"))
                .map(|element| {
                    let Some(start) = element.find(" references ") else {
                        return element;
                    };
                    let paren = start + element[start..].find('(').expect("referenced columns");
                    let mut end = find_matching_paren(&element, paren).expect("columns end") + 1;
                    for action in [
                        " on delete cascade",
                        " on delete set null",
                        " on delete restrict",
                        " on delete no action",
                    ] {
                        if element[end..].starts_with(action) {
                            end += action.len();
                        }
                    }
                    format!("{}{}", &element[..start], &element[end..])
                })
                .collect();
            format!(
                "{}({}){}",
                &table[..open],
                elements.join(", "),
                &table[close + 1..]
            )
        }

        fn surface(sql: &str) -> DeletionSurface {
            let mut surface = DeletionSurface::default();
            for statement in split_sql_statements(sql) {
                let normalized = normalize_sql(&statement);
                if normalized.starts_with("create table") {
                    let table = identifier_after_keyword(&statement, "create table")
                        .expect("table identifier");
                    surface.tables.insert(table, normalized.clone());
                } else if normalized.starts_with("create function")
                    || normalized.starts_with("create or replace function")
                {
                    let function = identifier_after_keyword(&statement, "function")
                        .expect("function identifier");
                    surface.functions.insert(function, normalized.clone());
                } else if normalized.starts_with("create trigger") {
                    let trigger = identifier_after_keyword(&statement, "create trigger")
                        .expect("trigger identifier");
                    surface.triggers.insert(trigger, normalized.clone());
                } else if normalized.starts_with("create index")
                    || normalized.starts_with("create unique index")
                {
                    surface.indexes.insert(normalized.clone());
                } else if normalized.starts_with("insert into _operator_global_tables") {
                    let literals = quoted_strings(&statement);
                    assert!(
                        literals.len().is_multiple_of(2),
                        "operator-global registry insert must be (table_name, reason) rows"
                    );
                    for row in literals.chunks(2) {
                        surface
                            .registry_rows
                            .insert((row[0].clone(), row[1].clone()));
                    }
                } else if normalized.starts_with("alter table communities") {
                    for added in normalized.split("add column ").skip(1) {
                        let column = added
                            .split_whitespace()
                            .next()
                            .expect("added column name")
                            .to_owned();
                        surface.communities_added_columns.insert(column);
                    }
                }
            }
            surface
        }

        let migration_0029: &str = MIGRATOR
            .iter()
            .find(|migration| migration.version == 29)
            .expect("embedded migration 0029")
            .sql
            .as_ref();
        let schema_sql = crate::test_support::desired_state_schema_sql();

        let migration = surface(migration_0029);
        let schema = surface(&schema_sql);

        assert_eq!(
            migration.tables.len(),
            7,
            "0029 deletion control plane must define exactly the known tables: {:?}",
            migration.tables.keys().collect::<Vec<_>>()
        );
        assert!(!migration.registry_rows.is_empty());

        for (table, definition) in &migration.tables {
            let in_schema = schema
                .tables
                .get(table)
                .unwrap_or_else(|| panic!("schema.sql is missing deletion table {table}"));
            // 0111 adds upload attribution. Compare the original surface here;
            // live admin_schema_parity checks all new columns and constraints.
            let original_schema = if table == "community_serving_write_leases" {
                let open = in_schema.find('(').expect("table body");
                let close = find_matching_paren(in_schema, open).expect("table body end");
                let elements: Vec<_> = split_top_level_csv(&in_schema[open + 1..close])
                    .into_iter()
                    .filter(|element| !element.starts_with("actor_pubkey "))
                    .collect();
                format!(
                    "{}({}){}",
                    &in_schema[..open],
                    elements.join(", "),
                    &in_schema[close + 1..]
                )
            } else {
                in_schema.clone()
            };
            // 0102-0104 dropped every foreign key; the rest must not drift.
            if table != "community_deletion_requests" && table != "community_deletion_approvals" {
                assert_eq!(
                    without_foreign_keys(&original_schema),
                    without_foreign_keys(definition),
                    "schema.sql definition of {table} drifted from migration 0029"
                );
            }
        }
        let migration_approval_table = migration
            .tables
            .get("community_deletion_approvals")
            .expect("0029 approval table");
        let schema_approval_table = schema
            .tables
            .get("community_deletion_approvals")
            .expect("schema.sql approval table");
        let invariant = "inventory_digest bytea not null check (length(inventory_digest) = 32)";
        assert!(
            migration_approval_table.contains(invariant),
            "0029 deletion approvals are missing {invariant}"
        );
        assert!(
            schema_approval_table.contains(invariant),
            "schema.sql deletion approvals are missing {invariant}"
        );
        let migration_request_table = migration
            .tables
            .get("community_deletion_requests")
            .expect("0029 deletion request table");
        for request_table in [
            migration_request_table,
            schema
                .tables
                .get("community_deletion_requests")
                .expect("schema.sql deletion request table"),
        ] {
            assert!(
                request_table.contains("unique (id, community_id, inventory_digest)"),
                "deletion requests must expose the exact composite approval target"
            );
        }
        for (function, definition) in &migration.functions {
            if [
                "community_write_fence_excluded_table",
                "community_write_allowed",
                "assert_community_write_allowed",
                "enforce_community_write_fence",
                "attach_community_write_fence",
                "community_deletion_lock_key",
                // 0096 retires the four deletion guard functions.
                "enforce_community_tombstone",
                "prevent_community_deletion_request_retargeting",
                "prevent_community_deletion_approval_removal",
                "protect_community_deletion_manifest_keys",
            ]
            .contains(&function.as_str())
            {
                assert!(!schema.functions.contains_key(function));
                continue;
            }
            let in_schema = schema
                .functions
                .get(function)
                .unwrap_or_else(|| panic!("schema.sql is missing deletion function {function}"));
            if function != "prevent_community_deletion_request_retargeting" {
                assert_eq!(
                    in_schema, definition,
                    "schema.sql definition of {function}() drifted from migration 0029"
                );
            }
        }
        let request_table = schema
            .tables
            .get("community_deletion_requests")
            .expect("schema.sql deletion request table");
        for owner_provenance_fragment in [
            "request_origin text not null default 'operator'",
            "owner_pubkey text",
            "mediating_operator_pubkey text",
            "acknowledgement_version integer",
            "constraint community_deletion_owner_provenance check",
        ] {
            assert!(
                request_table.contains(owner_provenance_fragment),
                "schema.sql deletion requests are missing {owner_provenance_fragment}"
            );
        }
        for (trigger, definition) in &migration.triggers {
            if matches!(
                trigger.as_str(),
                "communities_deletion_tombstone"
                    | "community_deletion_request_retargeting_guard"
                    | "community_deletion_approval_removal_guard"
                    | "community_deletion_manifest_keys_guard"
            ) {
                assert!(!schema.triggers.contains_key(trigger));
                continue;
            }
            let in_schema = schema
                .triggers
                .get(trigger)
                .unwrap_or_else(|| panic!("schema.sql is missing deletion trigger {trigger}"));
            assert_eq!(
                in_schema, definition,
                "schema.sql definition of trigger {trigger} drifted from migration 0029"
            );
        }
        for index in &migration.indexes {
            assert!(
                schema.indexes.contains(index),
                "schema.sql is missing (or drifted on) deletion index: {index}"
            );
        }
        for row in &migration.registry_rows {
            assert!(
                schema.registry_rows.contains(row),
                "schema.sql is missing operator-global registry row {row:?}"
            );
        }
        let personal = surface(
            MIGRATOR
                .iter()
                .find(|m| m.version == 56)
                .expect("personal read migration")
                .sql
                .as_ref(),
        );
        // 0057 adds personal_read_accounts.started_at after 0056's CREATE TABLE.
        let started_at_column = "started_at timestamptz, ";
        assert!(MIGRATOR
            .iter()
            .find(|m| m.version == 57)
            .expect("personal read start migration")
            .sql
            .as_str()
            .contains("ADD COLUMN started_at TIMESTAMPTZ"));
        assert!(schema
            .tables
            .get("personal_read_accounts")
            .expect("schema.sql personal read accounts")
            .contains(started_at_column));
        // 0058 replaces the frontier's whole-channel cut with its anchor ID.
        let threads_through_column = "threads_through_timestamp timestamptz \
            check (threads_through_timestamp is null or root_id = ''::bytea), ";
        let through_message_column =
            "through_message_id bytea check (octet_length(through_message_id) = 32), ";
        let through_message = MIGRATOR
            .iter()
            .find(|m| m.version == 58)
            .expect("personal read anchor migration")
            .sql
            .as_str();
        assert!(through_message.contains("DROP COLUMN threads_through_timestamp"));
        for (table, definition) in personal.tables {
            // `without_foreign_keys` also normalizes spacing, so apply it to both.
            let in_schema = schema.tables.get(&table).map(|schema_definition| {
                let schema_definition = without_foreign_keys(schema_definition);
                if table == "personal_read_accounts" {
                    schema_definition.replacen(started_at_column, "", 1)
                } else {
                    schema_definition
                }
            });
            // 0102 dropped the foreign keys that 0056 created.
            let definition = without_foreign_keys(&definition);
            let definition = if table == "personal_read_frontiers" {
                definition.replacen(threads_through_column, through_message_column, 1)
            } else {
                definition
            };
            assert_eq!(
                in_schema.as_ref(),
                Some(&definition),
                "personal read table {table} differs"
            );
        }

        // 0029's ALTER TABLE additions are expressed inline by the
        // desired-state `communities` definition; require the columns to
        // exist there (exact definition equality is impossible across the
        // ALTER/inline representations — behavior is pinned by the
        // desired-state bootstrap deletion test).
        let communities_columns = split_sql_statements(&schema_sql)
            .into_iter()
            .find_map(|statement| {
                let (table, body) = create_table_body(&statement)?;
                (table == "communities").then_some(body)
            })
            .expect("schema.sql defines communities");
        let column_names: BTreeSet<String> = communities_columns
            .iter()
            .filter_map(|definition| column_definition_name(definition))
            .collect();
        for column in &migration.communities_added_columns {
            assert!(
                column_names.contains(column),
                "schema.sql communities table is missing 0028 column {column}"
            );
        }
        assert!(!migration.communities_added_columns.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn schema_destruction_lock_excludes_shared_holders_and_releases_on_both_paths() {
        let pool = connect_test_pool().await;
        async fn assert_exclusive_lock_free(pool: &PgPool) {
            let mut probe = pool.acquire().await.expect("acquire lock probe");
            let free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                .fetch_one(&mut *probe)
                .await
                .expect("probe try-lock");
            assert!(free, "schema/destruction session lock must be released");
            sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                .execute(&mut *probe)
                .await
                .expect("probe unlock");
        }

        let probe_pool = pool.clone();
        with_exclusive_schema_destruction_lock(&pool, move |conn| async move {
            // While a migration run is in flight, destructive transactions
            // must be unable to take their shared counterpart.
            let mut probe = probe_pool.acquire().await.expect("acquire shared probe");
            let shared_available: bool =
                sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
                    .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                    .fetch_one(&mut *probe)
                    .await
                    .expect("probe shared try-lock");
            assert!(
                !shared_available,
                "exclusive migration lock must exclude shared destructive holders"
            );
            (conn, Ok(()))
        })
        .await
        .expect("locked migration op");
        assert_exclusive_lock_free(&pool).await;

        let failed: Result<()> = with_exclusive_schema_destruction_lock(&pool, |conn| async {
            (
                conn,
                Err(crate::DbError::InvalidData(
                    "forced migration failure".into(),
                )),
            )
        })
        .await;
        assert!(failed.is_err(), "op failure must propagate");
        assert_exclusive_lock_free(&pool).await;
    }

    /// Cancellation must not release the exclusion contract while migration
    /// SQL is still executing server-side.
    ///
    /// The op parks an `ALTER TABLE` behind an ACCESS EXCLUSIVE table lock
    /// held by another session, then the whole locked run is aborted. Because
    /// the advisory lock lives on the same backend that runs the DDL,
    /// dropping the client future cannot release it: the backend keeps the
    /// session lock until it finishes the statement and dies on the closed
    /// socket. The shared (destructive) counterpart must stay unavailable for
    /// that entire interval — and the orphaned DDL really does commit after
    /// cancellation, which is exactly the window the lock has to cover.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cancelled_migration_cannot_expose_shared_lock_while_ddl_backend_lives() {
        use std::time::Instant;

        // Dedicated database: the probe table and the orphaned backend must
        // stay invisible to concurrent tests in the shared database.
        let base_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());
        let probe_db = ScratchDb::create(&base_url, "buzz_lock_cancel").await;
        let pool = PgPool::connect(probe_db.url())
            .await
            .expect("connect probe database");
        sqlx::query("CREATE TABLE schema_lock_cancel_probe (id int)")
            .execute(&pool)
            .await
            .expect("create probe table");

        // Park the migration DDL server-side: the op's ALTER TABLE waits on
        // this ACCESS EXCLUSIVE lock, pinning the backend mid-statement.
        let mut blocker = pool.begin().await.expect("open blocker transaction");
        sqlx::query("LOCK TABLE schema_lock_cancel_probe IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await
            .expect("hold probe table lock");

        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<i32>();
        let task_pool = pool.clone();
        let locked_run = tokio::spawn(async move {
            with_exclusive_schema_destruction_lock(&task_pool, move |mut conn| async move {
                let outcome: Result<()> = async {
                    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(&mut conn)
                        .await?;
                    let _ = pid_tx.send(pid);
                    sqlx::query(
                        "ALTER TABLE schema_lock_cancel_probe \
                         ADD COLUMN committed_after_cancel int",
                    )
                    .execute(&mut conn)
                    .await?;
                    Ok(())
                }
                .await;
                (conn, outcome)
            })
            .await
        });
        let ddl_pid = pid_rx.await.expect("locked op reports its backend pid");
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE pid = $1 AND wait_event_type = 'Lock')",
            )
            .bind(ddl_pid)
            .fetch_one(&pool)
            .await
            .expect("poll DDL wait state");
            if waiting {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "migration DDL never parked on the table lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }

        locked_run.abort();
        let joined = locked_run.await;
        assert!(
            joined.is_err_and(|err| err.is_cancelled()),
            "locked migration run must abort mid-statement"
        );

        // The client future is gone, but the DDL backend is alive: the shared
        // destructive lock must remain unavailable for that whole interval.
        for _ in 0..20 {
            let backend_alive: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                    .bind(ddl_pid)
                    .fetch_one(&pool)
                    .await
                    .expect("poll DDL backend liveness");
            assert!(
                backend_alive,
                "parked DDL backend must outlive client cancellation"
            );
            let shared_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
                .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                .fetch_one(&pool)
                .await
                .expect("probe shared lock");
            assert!(
                !shared_free,
                "cancellation must not expose the shared lock while migration DDL is executing"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Release the table lock: the orphaned backend finishes the ALTER,
        // commits, then exits on the dead socket — only then may shared
        // destructive holders enter.
        blocker.rollback().await.expect("release probe table lock");
        let mut probe = pool.acquire().await.expect("acquire shared-lock probe");
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let shared_free: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock_shared($1)")
                .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                .fetch_one(&mut *probe)
                .await
                .expect("probe shared lock after backend exit");
            if shared_free {
                sqlx::query("SELECT pg_advisory_unlock_shared($1)")
                    .bind(SCHEMA_DESTRUCTION_LOCK_KEY)
                    .execute(&mut *probe)
                    .await
                    .expect("release shared probe lock");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shared lock must become available once the DDL backend exits"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        drop(probe);

        // The cancelled statement committed after the client vanished —
        // exactly the interval the same-backend lock covered.
        let committed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
             WHERE table_name = 'schema_lock_cancel_probe' \
               AND column_name = 'committed_after_cancel')",
        )
        .fetch_one(&pool)
        .await
        .expect("inspect orphaned DDL outcome");
        assert!(
            committed,
            "orphaned migration DDL commits after cancellation; the lock must cover it"
        );
    }

    pub(super) async fn connect_test_pool() -> PgPool {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());

        PgPool::connect(&database_url)
            .await
            .expect("connect to test DB")
    }

    pub(super) async fn reset_public_schema(pool: &PgPool) {
        sqlx::query("DROP SCHEMA IF EXISTS public CASCADE")
            .execute(pool)
            .await
            .expect("drop public schema");
        sqlx::query("CREATE SCHEMA IF NOT EXISTS public")
            .execute(pool)
            .await
            .expect("create public schema");
    }

    /// Every trigger, function, procedure, rule and foreign key in the
    /// database. Extension members, such as pgcrypto's functions, are not
    /// the schema's own objects.
    async fn schema_objects(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT 'trigger ' || tgrelid::regclass::text || '.' || tgname \
             FROM pg_trigger WHERE NOT tgisinternal \
             UNION ALL SELECT 'event trigger ' || evtname FROM pg_event_trigger \
             UNION ALL SELECT 'function ' || p.oid::regprocedure::text FROM pg_proc p \
             JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'public' AND NOT EXISTS (SELECT 1 FROM pg_depend d \
             WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') \
             UNION ALL SELECT 'foreign key ' || conrelid::regclass::text || '.' || conname \
             FROM pg_constraint WHERE contype = 'f' \
             UNION ALL SELECT 'rule ' || schemaname || '.' || tablename || '.' || rulename \
             FROM pg_rules WHERE schemaname NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY 1",
        )
        .fetch_all(pool)
        .await
        .expect("read schema objects")
    }

    async fn applied_versions(pool: &PgPool) -> Vec<i64> {
        sqlx::query_scalar::<_, i64>(
            "SELECT version FROM _sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(pool)
        .await
        .expect("read applied migrations")
    }

    /// The desired-state file (`schema/schema.sql`) and the incremental
    /// migrations are two independent sources of the same schema. When a
    /// migration mutates the admin tables, `schema.sql` must be hand-updated to
    /// match — nothing enforces that automatically, and the lease/claim-token
    /// migrations (0035/0036) once drifted for exactly this reason.
    ///
    /// This bootstraps one probe database from `schema.sql` **through the real
    /// `bin/pgschema apply` binary** — the exact path CI (`ci.yml`) and both
    /// test-relay launchers take — and migrates another through the latest
    /// migration, then asserts the admin and entity-intake tables have identical
    /// column definitions (name, type, nullability, default) and index shapes, including each
    /// key's catalog sort/null options (`pg_index.indoption`), and that the
    /// `channels` columns match. Columns are keyed
    /// by name, not ordinal, because migrations append via `ALTER TABLE` while
    /// `schema.sql` declares them inline — positions legitimately differ, shapes
    /// must not. Entity-intake constraints are also compared in the live catalog.
    /// `events` and its partitions must carry the same primary key on both
    /// probes, so the reconcile script's `events_pkey` rebuild cannot drift from
    /// the migrations. Partitions are compared as a set of key definitions
    /// because the two paths create different months.
    ///
    /// Driving the real binary is load-bearing: `pgschema` 1.7.4 discards
    /// per-key `NULLS FIRST`/`NULLS LAST` when it re-emits an index, so a naive
    /// `sqlx::raw_sql(schema.sql)` bootstrap would preserve ordering the actual
    /// deployment path silently drops — the same false-confidence class as the
    /// drift this test guards against. `indoption` (not just `indexdef` text) is
    /// asserted so a resurrected `NULLS FIRST` in a migration that `pgschema`
    /// cannot represent is caught.
    ///
    /// It also asserts that neither path leaves a trigger, function, rule or
    /// foreign key (docs/database.md Rules 1 and 2).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn admin_schema_parity_between_desired_state_and_migrations() {
        async fn columns(
            pool: &PgPool,
            table: &str,
        ) -> Vec<(
            String,
            String,
            String,
            Option<String>,
            String,
            Option<String>,
        )> {
            sqlx::query_as(
                "SELECT column_name, data_type, is_nullable, column_default, \
                 is_identity, identity_generation \
                 FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = $1 \
                 ORDER BY column_name",
            )
            .bind(table)
            .fetch_all(pool)
            .await
            .expect("read column definitions")
        }

        // Index name + rendered definition + per-key sort/null options. indoption
        // is a int2vector rendered as text (e.g. `{2,0}` = NULLS FIRST ASC on key
        // 0, plain ASC on key 1) so ordering divergences that `indexdef` text may
        // still show but `pgschema` cannot reproduce are compared structurally.
        async fn index_shapes(pool: &PgPool, table: &str) -> Vec<(String, String, String)> {
            sqlx::query_as(
                "SELECT c.relname, pg_get_indexdef(i.indexrelid), i.indoption::int2[]::text \
                 FROM pg_class c \
                 JOIN pg_index i ON i.indexrelid = c.oid \
                 JOIN pg_class t ON t.oid = i.indrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 WHERE n.nspname = 'public' AND t.relname = $1 \
                 ORDER BY c.relname",
            )
            .bind(table)
            .fetch_all(pool)
            .await
            .expect("read index shapes")
        }

        async fn constraints(pool: &PgPool, table: &str) -> Vec<(String, String, bool)> {
            sqlx::query_as(
                "SELECT con.conname, pg_get_constraintdef(con.oid), con.convalidated \
                 FROM pg_constraint con \
                 JOIN pg_class t ON t.oid = con.conrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 WHERE n.nspname = 'public' AND t.relname = $1 \
                 ORDER BY con.conname",
            )
            .bind(table)
            .fetch_all(pool)
            .await
            .expect("read constraint definitions")
        }

        // Distinct (is the parent, key definition) pairs across events and its
        // partitions.
        async fn events_key_defs(pool: &PgPool) -> Vec<(bool, String)> {
            sqlx::query_as(
                "SELECT DISTINCT conrelid = 'events'::regclass, pg_get_constraintdef(oid) \
                 FROM pg_constraint \
                 WHERE contype = 'p' AND conrelid IN ( \
                     SELECT 'events'::regclass \
                     UNION ALL \
                     SELECT inhrelid FROM pg_inherits WHERE inhparent = 'events'::regclass) \
                 ORDER BY 1, 2",
            )
            .fetch_all(pool)
            .await
            .expect("read events key definitions")
        }

        let base_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());
        let conn = parse_pg_url(&base_url);

        let desired_db = ScratchDb::create(&base_url, "buzz_admin_desired").await;
        let migrated_db = ScratchDb::create(&base_url, "buzz_admin_migrated").await;

        // Bootstrap the desired-state probe the way the test-relay launchers do:
        // the real pgschema binary, then the post-apply reconcile script.
        let apply = pgschema(&conn, desired_db.name(), &["apply", "--auto-approve"]);
        assert!(
            apply.status.success(),
            "pgschema apply failed: {}\n{}",
            String::from_utf8_lossy(&apply.stdout),
            String::from_utf8_lossy(&apply.stderr),
        );

        let desired = PgPool::connect(desired_db.url())
            .await
            .expect("connect desired-state probe database");
        sqlx::raw_sql(include_str!(
            "../../../../scripts/reconcile-schema-after-pgschema.sql"
        ))
        .execute(&desired)
        .await
        .expect("reconcile desired-state probe database");
        let migrated = PgPool::connect(migrated_db.url())
            .await
            .expect("connect migrated probe database");
        MIGRATOR
            .run(&migrated)
            .await
            .expect("apply migrations for schema parity");

        for table in [
            "community_serving_write_leases",
            "media_uploaders",
            "audit_log",
            "media_publications",
            "relay_members",
            "relay_invites",
            "relay_admin_actions",
            "relay_admin_outbox",
            "relay_operator_audit",
            "community_auth_upgrades",
            "entity_deletion_approvals",
            "entity_deletion_requests",
            "artifact_heads",
            "artifact_revisions",
            "channel_members",
            "communities",
            "entity_deletion_stage_history",
            "user_deletion_fences",
            "workflow_runs",
            "push_gateway_installations",
            "search_outbox",
            "search_backfill",
            "search_index_generations",
        ] {
            assert_eq!(
                columns(&desired, table).await,
                columns(&migrated, table).await,
                "column parity mismatch for {table}: schema.sql desired state has drifted \
                 from the migrations; update schema/schema.sql to match"
            );
            assert_eq!(
                index_shapes(&desired, table).await,
                index_shapes(&migrated, table).await,
                "index-shape parity mismatch for {table}: the pgschema-bootstrapped desired \
                 state (including per-key indoption) has drifted from the migrations. If a \
                 migration uses a construct pgschema cannot represent (e.g. NULLS FIRST), the \
                 migration and schema.sql must both use a representable shape."
            );
        }
        // `channels` columns only: its `idx_channels_id_live` shape already
        // differs between the two bootstraps (an `INCLUDE` column in
        // schema.sql, a key column in the migrations), which predates this
        // check.
        assert_eq!(
            columns(&desired, "channels").await,
            columns(&migrated, "channels").await,
            "column parity mismatch for channels: schema.sql desired state has drifted \
             from the migrations; update schema/tables/public/channels.sql to match"
        );
        // docs/database.md Rules 1 and 2: migrations through
        // LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION dropped every trigger,
        // function and foreign key, and schema/ declares none.
        assert_eq!(
            schema_objects(&desired).await,
            Vec::<String>::new(),
            "the desired state has a trigger, function, rule or foreign key"
        );
        assert_eq!(
            schema_objects(&migrated).await,
            Vec::<String>::new(),
            "the migrations leave a trigger, function, rule or foreign key"
        );
        async fn media_edit_index(pool: &PgPool) -> (String, String, String) {
            sqlx::query_as("SELECT pg_get_indexdef(indexrelid),indoption::text,pg_get_expr(indexprs,indrelid) FROM pg_index WHERE indexrelid='public.idx_events_media_edit_target'::regclass AND indisvalid AND indisready AND indislive")
                .fetch_one(pool).await.expect("valid media edit index")
        }
        assert_eq!(
            media_edit_index(&desired).await,
            media_edit_index(&migrated).await
        );
        // `channels` columns only: pgschema re-emits `idx_channels_id_live`
        // without its `INCLUDE (community_id)`, an index drift that predates
        // this check.
        assert_eq!(
            columns(&desired, "channels").await,
            columns(&migrated, "channels").await,
            "column parity mismatch for channels: schema.sql desired state has drifted \
             from the migrations; update schema/tables/public/channels.sql to match"
        );
        // The name indexes (0083, 0116) are compared on their own for that
        // reason.
        for (index, migration) in [
            ("idx_channels_listed_name", "0083"),
            ("idx_channels_group_name", "0116"),
        ] {
            let named = |shapes: Vec<(String, String, String)>| {
                shapes
                    .into_iter()
                    .filter(|(name, _, _)| name == index)
                    .collect::<Vec<_>>()
            };
            let desired_index = named(index_shapes(&desired, "channels").await);
            assert_eq!(desired_index.len(), 1, "desired state has {index}");
            assert_eq!(
                desired_index,
                named(index_shapes(&migrated, "channels").await),
                "{index} parity mismatch: update \
                 schema/tables/public/channels.sql to match migration {migration}"
            );
        }
        assert_eq!(
            events_key_defs(&desired).await,
            events_key_defs(&migrated).await,
            "events primary-key parity mismatch: the pgschema-bootstrapped, reconciled \
             desired state has drifted from the migrations; update the events_pkey block in \
             scripts/reconcile-schema-after-pgschema.sql and scripts/repair-events-pkey.sql"
        );

        for table in [
            "communities",
            "community_auth_upgrades",
            "community_serving_write_leases",
            "entity_deletion_requests",
            "entity_deletion_stage_history",
            "user_deletion_fences",
            "entity_deletion_approvals",
            "workflow_runs",
            "push_gateway_installations",
            "push_gateway_delegations",
        ] {
            assert_eq!(
                constraints(&desired, table).await,
                constraints(&migrated, table).await,
                "constraint parity mismatch for {table}"
            );
        }

        // Compare columns and keys on the five tables 0096 unguarded.
        for table in [
            "channels",
            "communities",
            "community_deletion_requests",
            "community_deletion_approvals",
            "community_deletion_manifest_keys",
        ] {
            assert_eq!(
                columns(&desired, table).await,
                columns(&migrated, table).await,
                "single-table guard column parity: {table}"
            );
            // pgschema rewrites CHECK expressions (e.g. BETWEEN) into an
            // equivalent tree with different grouping. Compare key shapes
            // here; existing CHECK assertions above remain unchanged.
            let desired_keys: Vec<_> = constraints(&desired, table)
                .await
                .into_iter()
                .filter(|(_, definition, _)| !definition.starts_with("CHECK"))
                .collect();
            let migrated_keys: Vec<_> = constraints(&migrated, table)
                .await
                .into_iter()
                .filter(|(_, definition, _)| !definition.starts_with("CHECK"))
                .collect();
            assert_eq!(
                desired_keys, migrated_keys,
                "single-table guard key parity: {table}"
            );
        }
        // Shared with the isolated desired-template and migration regressions.
        crate::deletion::postgres_tests::assert_single_table_guards_retired(&desired).await;
        crate::deletion::postgres_tests::assert_single_table_guards_retired(&migrated).await;
    }

    /// Re-applying `schema/schema.sql` to a database bootstrapped the way every
    /// caller does it (pgschema apply, then the reconcile script) and then used
    /// by a relay plans nothing. pgschema does not compare partition bounds, so
    /// the advanced catch-alls do not show up in the plan. Two things keep the
    /// rest of it empty:
    ///
    /// - `.pgschemaignore` hides the monthlies the partition manager created
    ///   at runtime, which pgschema would otherwise drop, rows included, with
    ///   `DROP TABLE IF EXISTS ... CASCADE`.
    /// - The reconcile script rebuilds `events_pkey` in its declared order.
    ///   pgschema creates it with the partition key first, then plans to drop
    ///   and re-add it and every declared child's key, which fails once the
    ///   children are attached.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pgschema_reapply_keeps_runtime_partitions() {
        use crate::store::partition::{
            maintain_partitions, PartitionMaintenancePolicy, PARTITION_MANAGER_MONTHS_AHEAD,
        };

        let base_url = crate::test_support::database_url();
        let conn = parse_pg_url(&base_url);
        let database = ScratchDb::create(&base_url, "buzz_pgschema_reapply").await;

        let pool = PgPool::connect(database.url())
            .await
            .expect("connect probe database");
        // The bootstrap every pgschema caller runs; the reconcile script
        // attaches the declared children.
        let bootstrap = |round: &str| {
            let apply = pgschema(&conn, database.name(), &["apply", "--auto-approve"]);
            assert!(
                apply.status.success(),
                "{round} pgschema apply failed: {}\n{}",
                String::from_utf8_lossy(&apply.stdout),
                String::from_utf8_lossy(&apply.stderr),
            );
            sqlx::raw_sql(include_str!(
                "../../../../scripts/reconcile-schema-after-pgschema.sql"
            ))
            .execute(&pool)
        };
        bootstrap("first")
            .await
            .expect("first post-apply reconciliation");
        async fn catch_all_bounds(pool: &PgPool) -> Vec<(String, Option<String>)> {
            sqlx::query_as(
                "SELECT relname::text, pg_get_expr(relpartbound, oid) FROM pg_class \
                 WHERE relname IN ('events_p_future', 'delivery_log_p_future') \
                 ORDER BY relname",
            )
            .fetch_all(pool)
            .await
            .expect("read catch-all bounds")
        }
        let declared_bounds = catch_all_bounds(&pool).await;
        assert!(
            declared_bounds.len() == 2 && declared_bounds.iter().all(|(_, bound)| bound.is_some()),
            "reconcile did not attach both catch-alls: {declared_bounds:?}"
        );

        // The relay's default startup pass advances the `events` catch-all into
        // dated monthlies schema/partitions/ does not declare. `delivery_log` is
        // retired from partition management, so its catch-all stays as declared.
        maintain_partitions(
            &pool,
            PARTITION_MANAGER_MONTHS_AHEAD,
            PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: true,
            },
        )
        .await
        .expect("maintain partitions");
        let advanced_bounds = catch_all_bounds(&pool).await;
        assert!(
            advanced_bounds.len() == 2 && advanced_bounds.iter().all(|(_, bound)| bound.is_some()),
            "maintenance dropped or detached a catch-all: {advanced_bounds:?}"
        );
        for (declared, advanced) in declared_bounds.iter().zip(&advanced_bounds) {
            if declared.0 == "events_p_future" {
                assert_ne!(declared, advanced, "catch-all did not advance");
            } else {
                assert_eq!(declared, advanced, "retired table was partition-managed");
            }
        }
        let children: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.relname::text, c.relname::text FROM pg_inherits i \
             JOIN pg_class c ON c.oid = i.inhrelid \
             JOIN pg_class p ON p.oid = i.inhparent \
             WHERE p.relname = 'events'",
        )
        .fetch_all(&pool)
        .await
        .expect("list partitions");
        let declared = declared_monthlies();
        let runtime: Vec<_> = children
            .iter()
            .filter(|(parent, child)| {
                child.starts_with(&format!("{parent}_p2")) && !declared.contains(child)
            })
            .collect();
        for (catch_all, bound) in declared_bounds
            .iter()
            .filter(|(catch_all, _)| catch_all == "events_p_future")
        {
            // The first month the declared catch-all served, from its
            // `FOR VALUES FROM ('YYYY-MM-01 ...')` lower bound.
            let parent = catch_all
                .strip_suffix("_p_future")
                .expect("catch-all is named <parent>_p_future");
            let month = bound
                .as_deref()
                .and_then(|bound| bound.split_once("FROM ('"))
                .and_then(|(_, rest)| rest.get(..7))
                .expect("declared catch-all has a dated lower bound");
            let first = format!("{parent}_p{}", month.replace('-', "_"));
            assert!(
                runtime.iter().any(|(_, child)| *child == first),
                "maintenance did not advance into {first}: {children:?}"
            );
        }

        let plan = pgschema(&conn, database.name(), &["plan", "--output-sql", "stdout"]);
        let plan_sql = String::from_utf8_lossy(&plan.stdout);
        assert!(
            plan.status.success(),
            "pgschema plan failed: {plan_sql}\n{}",
            String::from_utf8_lossy(&plan.stderr),
        );
        assert!(
            plan_sql.trim().is_empty(),
            "re-applying schema.sql to a reconciled database must plan nothing; \
             runtime monthlies {runtime:?}:\n{plan_sql}"
        );
        bootstrap("second")
            .await
            .expect("second post-apply reconciliation");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn policy_receipt_expand_preserves_populated_rows_and_legacy_inserts() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 84).await.unwrap();
        let insert = "INSERT INTO community_auth_upgrades
            (operation_id,target_community_id,expected_host,actor_pubkey,expected_owner_pubkey,
             expected_issuer,operator_pubkey,policy_generation)
            VALUES ($1,$2,'team.example.org','actor','owner','https://issuer.example.org','operator',1)";
        let first = uuid::Uuid::new_v4();
        sqlx::query(insert)
            .bind(first)
            .bind(uuid::Uuid::new_v4())
            .execute(&pool)
            .await
            .unwrap();
        run_migrations(&pool).await.unwrap();
        let second = uuid::Uuid::new_v4();
        sqlx::query(insert)
            .bind(second)
            .bind(uuid::Uuid::new_v4())
            .execute(&pool)
            .await
            .unwrap();
        for id in [first, second] {
            let row: (bool, Option<i64>, Option<bool>, i64) = sqlx::query_as(
                "SELECT requested_requires_nip_fi, expected_policy_generation,
                    expected_requires_nip_fi, policy_generation
                 FROM community_auth_upgrades WHERE operation_id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(row, (true, None, None, 1));
        }
    }

    /// 0087 adds the run-cause columns and NOT VALID checks without scanning
    /// existing runs, and 0088 validates them. Runs written before the upgrade,
    /// and inserts from an older relay that omits both columns, keep no cause.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn workflow_run_cause_upgrade_preserves_populated_rows_and_legacy_inserts() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 86).await.unwrap();
        let community_id = uuid::Uuid::new_v4();
        let workflow_id = uuid::Uuid::new_v4();
        let owner = vec![7u8; 32];
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("run-cause-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users (community_id, pubkey) VALUES ($1, $2)")
            .bind(community_id)
            .bind(&owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workflows (community_id, id, name, owner_pubkey, definition, definition_hash) \
             VALUES ($1, $2, 'cause', $3, '{}', $4)",
        )
        .bind(community_id)
        .bind(workflow_id)
        .bind(&owner)
        .bind(vec![0u8; 32])
        .execute(&pool)
        .await
        .unwrap();
        let legacy_insert =
            "INSERT INTO workflow_runs (community_id, id, workflow_id) VALUES ($1, $2, $3)";
        let insert_legacy_run = |id| {
            sqlx::query(legacy_insert)
                .bind(community_id)
                .bind(id)
                .bind(workflow_id)
                .execute(&pool)
        };
        let before = uuid::Uuid::new_v4();
        insert_legacy_run(before).await.unwrap();
        run_migrations(&pool).await.unwrap();
        let after = uuid::Uuid::new_v4();
        insert_legacy_run(after).await.unwrap();

        for id in [before, after] {
            let cause: (Option<String>, Option<Vec<u8>>) = sqlx::query_as(
                "SELECT cause_source, cause_pubkey FROM workflow_runs WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(cause, (None, None));
        }
        let unvalidated: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_constraint \
             WHERE conrelid = 'public.workflow_runs'::regclass AND contype = 'c' \
               AND conname LIKE 'workflow_runs_%' AND NOT convalidated",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(unvalidated, 0, "0088 validates every cause check");
        let unknown_source = sqlx::query(
            "INSERT INTO workflow_runs (community_id, id, workflow_id, cause_source) \
             VALUES ($1, $2, $3, 'relay')",
        )
        .bind(community_id)
        .bind(uuid::Uuid::new_v4())
        .bind(workflow_id)
        .execute(&pool)
        .await;
        assert!(unknown_source.is_err(), "the trigger source check holds");
    }

    /// Migrations 0076 and 0078 refuse a populated table whose index was not
    /// prebuilt concurrently. A relay that auto-migrated through earlier
    /// releases and holds artifact data must still boot through every migration. When a
    /// bounded inline build cannot take its lock it must fail closed without
    /// recording that migration, keeping earlier migrations and each index
    /// already built in its own transaction.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn populated_artifact_tables_auto_migrate_through_every_migration() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(75, &pool)
            .await
            .expect("apply migrations 1-75");

        let community_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("artifact-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .expect("insert community");
        let channel_id = uuid::Uuid::new_v4();
        let artifact_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO artifact_revisions (community_id, event_id, artifact_id) \
             VALUES ($1, $2, $3)",
        )
        .bind(community_id)
        .bind(vec![1_u8; 32])
        .bind(artifact_id)
        .execute(&pool)
        .await
        .expect("insert artifact revision");
        sqlx::query(
            "INSERT INTO artifact_heads \
             (community_id, artifact_id, event_id, channel_id, artifact_type) \
             VALUES ($1, $2, $3, $4, 'doc')",
        )
        .bind(community_id)
        .bind(artifact_id)
        .bind(vec![1_u8; 32])
        .bind(channel_id)
        .execute(&pool)
        .await
        .expect("insert artifact head");

        let mut holder = pool.begin().await.expect("begin lock holder");
        sqlx::query("LOCK TABLE artifact_revisions IN ROW EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("hold a writer lock");
        let blocked = run_migrations(&pool)
            .await
            .expect_err("a build that cannot take its lock must fail closed")
            .to_string();
        assert!(
            blocked.contains("migration 76 blocked")
                && blocked.contains("docs/artifact-sync-deployment.md"),
            "unexpected error: {blocked}"
        );
        assert_eq!(applied_versions(&pool).await.last().copied(), Some(75));
        holder.rollback().await.expect("release writer lock");

        // A prebuilt index is skipped without requesting the build lock, so
        // the same held writer lock first blocks 0077's ALTER TABLE instead.
        sqlx::query(
            "CREATE INDEX idx_artifact_revisions_artifact \
             ON public.artifact_revisions (community_id, artifact_id)",
        )
        .execute(&pool)
        .await
        .expect("prebuild the 0076 index");
        let mut holder = pool.begin().await.expect("begin second lock holder");
        sqlx::query("LOCK TABLE artifact_revisions IN ROW EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("hold a writer lock again");
        let blocked = run_migrations(&pool)
            .await
            .expect_err("0077 cannot alter a table under a held writer lock")
            .to_string();
        assert!(
            !blocked.contains("migration 76 blocked"),
            "a prebuilt index must not be rebuilt: {blocked}"
        );
        assert_eq!(applied_versions(&pool).await.last().copied(), Some(76));
        holder.rollback().await.expect("release second writer lock");

        // Block the third 0078 build. The two artifact_heads builds before it
        // commit separately, so neither holds its lock while the third waits.
        run_migrations_through(&pool, 77)
            .await
            .expect("apply migration 77");
        let mut holder = pool.begin().await.expect("begin third lock holder");
        sqlx::query("LOCK TABLE channel_members IN ROW EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("hold a channel_members writer lock");
        let blocked = run_migrations(&pool)
            .await
            .expect_err("a blocked 0078 build must fail closed")
            .to_string();
        assert!(
            blocked.contains("migration 78 blocked"),
            "unexpected error: {blocked}"
        );
        assert_eq!(applied_versions(&pool).await.last().copied(), Some(77));
        let committed: bool =
            sqlx::query_scalar("SELECT to_regclass('public.artifact_heads_modified') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .expect("read earlier 0078 build");
        assert!(
            committed,
            "an earlier build must commit before the next one"
        );
        holder.rollback().await.expect("release third writer lock");

        run_migrations(&pool)
            .await
            .expect("populated small database auto-migrates");
        assert_boots_through_every_migration(&pool).await;
        // 0097 relaxed channel_id and 0098-0100 restore NOT NULL; the channel
        // head and revision written before both must survive unchanged.
        let head: (uuid::Uuid, Vec<u8>) = sqlx::query_as(
            "SELECT channel_id, event_id FROM artifact_heads \
             WHERE community_id = $1 AND artifact_id = $2",
        )
        .bind(community_id)
        .bind(artifact_id)
        .fetch_one(&pool)
        .await
        .expect("read surviving artifact head");
        assert_eq!(head, (channel_id, vec![1_u8; 32]));
        let revisions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM artifact_revisions \
             WHERE community_id = $1 AND event_id = $2 AND artifact_id = $3",
        )
        .bind(community_id)
        .bind(vec![1_u8; 32])
        .bind(artifact_id)
        .fetch_one(&pool)
        .await
        .expect("read surviving artifact revision");
        assert_eq!(revisions, 1, "0097-0100 keep channel artifact revisions");
        assert_eq!(
            valid_indexes(
                &pool,
                &[
                    "idx_artifact_revisions_artifact",
                    "artifact_heads_modified",
                    "artifact_heads_channel",
                    "channel_members_sync",
                    "artifact_revisions_moves",
                ]
            )
            .await,
            5
        );
    }

    /// 0099 validates the channel check while channel artifact writes
    /// continue: an open writer on `artifact_heads` must not block it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn artifact_unexpand_validates_while_channel_heads_are_written() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 98)
            .await
            .expect("apply migrations 1-98");
        let community_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("unexpand-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .expect("insert community");

        let mut writer = pool.begin().await.expect("begin channel head writer");
        sqlx::query(
            "INSERT INTO artifact_heads \
             (community_id, artifact_id, event_id, channel_id, artifact_type) \
             VALUES ($1, $2, $3, $4, 'doc')",
        )
        .bind(community_id)
        .bind(uuid::Uuid::new_v4())
        .bind(vec![2_u8; 32])
        .bind(uuid::Uuid::new_v4())
        .execute(&mut *writer)
        .await
        .expect("write a channel head");
        run_migrations_through(&pool, 99)
            .await
            .expect("0099 validates beside an open channel head writer");
        writer.commit().await.expect("commit channel head");

        run_migrations(&pool)
            .await
            .expect("apply the remaining migrations");
        assert_boots_through_every_migration(&pool).await;
        let heads: i64 =
            sqlx::query_scalar("SELECT count(*) FROM artifact_heads WHERE community_id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("count channel heads");
        assert_eq!(heads, 1);
    }

    /// 0098 refuses a database whose artifact head key is the scoped key from
    /// the removed operator contract, before any cleanup runs.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn artifact_unexpand_refuses_scoped_head_key() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 97)
            .await
            .expect("apply migrations 1-97");
        sqlx::query(
            "ALTER TABLE artifact_heads DROP CONSTRAINT artifact_heads_pkey, \
             ADD CONSTRAINT artifact_heads_pkey PRIMARY KEY USING INDEX artifact_heads_scoped_identity",
        )
        .execute(&pool)
        .await
        .expect("attach the scoped key as the contract script did");

        let refused = run_migrations(&pool)
            .await
            .expect_err("0098 must refuse the scoped key")
            .to_string();
        assert!(
            refused.contains("artifact_heads primary key is not (community_id, artifact_id)"),
            "unexpected error: {refused}"
        );
        assert_eq!(applied_versions(&pool).await.last().copied(), Some(97));
        let scope_columns: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = 'artifact_heads' \
               AND column_name = 'scope'",
        )
        .fetch_one(&pool)
        .await
        .expect("read artifact_heads columns");
        assert_eq!(scope_columns, 1, "cleanup must not run");
    }

    /// Migration 0081 refuses a populated `nip_fi_profile_heads`. A relay that
    /// has published NIP-FI verified profiles must still boot through every
    /// migration.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn populated_verified_profiles_auto_migrate_through_every_migration() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(80, &pool)
            .await
            .expect("apply migrations 1-80");
        sqlx::query(
            "INSERT INTO nip_fi_profile_heads (community_id, pubkey, issuer, issued_at, event) \
             VALUES ($1, $2, $3, 1, $4)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .bind(serde_json::json!({"tags": [["display_name", "Wes Johnson"]]}))
        .execute(&pool)
        .await
        .expect("insert verified profile head");

        run_migrations(&pool)
            .await
            .expect("database with verified profiles auto-migrates");
        assert_boots_through_every_migration(&pool).await;
        assert_eq!(
            valid_indexes(&pool, &["idx_nip_fi_profile_heads_names"]).await,
            1
        );
    }

    async fn assert_boots_through_every_migration(pool: &PgPool) {
        let embedded: Vec<i64> = MIGRATOR.iter().map(|migration| migration.version).collect();
        assert_eq!(
            applied_versions(pool).await,
            embedded,
            "a populated database must boot through every embedded migration"
        );
    }

    async fn valid_indexes(pool: &PgPool, names: &[&str]) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
             WHERE c.relname = ANY($1) AND i.indisvalid AND i.indisready AND i.indislive",
        )
        .bind(names)
        .fetch_one(pool)
        .await
        .expect("read index flags")
    }

    /// A migration that refuses a populated table crash-loops every
    /// auto-migrating relay with data. Only the frozen ones may, and each must
    /// have an inline build the startup runner applies first.
    #[test]
    fn frozen_prebuild_guards_have_inline_builds() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../migrations");
        let mut guarded: Vec<i64> = std::fs::read_dir(&dir)
            .expect("read migrations dir")
            .filter_map(|entry| {
                let path = entry.expect("read migration entry").path();
                let name = path.file_name()?.to_str()?.to_owned();
                let version: i64 = name.split('_').next()?.parse().ok()?;
                let sql = std::fs::read_to_string(&path).expect("read migration");
                sql.contains("RAISE EXCEPTION 'prebuild ")
                    .then_some(version)
            })
            .collect();
        guarded.sort_unstable();
        let inline: Vec<i64> = INLINE_INDEX_BUILDS.iter().map(|(v, _, _)| *v).collect();
        assert_eq!(
            guarded, inline,
            "a migration must build its own index instead of refusing a populated table \
             (docs/database.md Rule 6); only frozen guards listed in INLINE_INDEX_BUILDS may remain"
        );
        assert_eq!(inline, [76, 78, 81], "do not add new prebuild guards");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pre_0007_ambiguous_nip_rs_data_blocks_without_mutation_and_allows_retry() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(6, &pool)
            .await
            .expect("apply migrations 1-6");

        let community_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("pre-0007-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .expect("insert community");
        let event_id = vec![1_u8; 32];
        let pubkey = vec![2_u8; 32];
        let d_tag = format!("read-state:{}", "a".repeat(32));
        let ambiguous_tags = serde_json::json!([["d", d_tag], ["d", "other"], ["t", "read-state"]]);
        sqlx::query(
            "INSERT INTO events \
             (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, d_tag) \
             VALUES ($1, $2, $3, NOW(), 30078, $4, 'ambiguous', $5, NOW(), $6)",
        )
        .bind(community_id)
        .bind(&event_id)
        .bind(&pubkey)
        .bind(&ambiguous_tags)
        .bind(vec![3_u8; 64])
        .bind(&d_tag)
        .execute(&pool)
        .await
        .expect("insert ambiguous NIP-RS row");

        let before_versions = applied_versions(&pool).await;
        let before_row: (serde_json::Value, String) =
            sqlx::query_as("SELECT tags, content FROM events WHERE community_id=$1 AND id=$2")
                .bind(community_id)
                .bind(&event_id)
                .fetch_one(&pool)
                .await
                .expect("read ambiguous row before blocked migration");
        let blocked = run_migrations(&pool).await;
        assert!(blocked.is_err(), "ambiguous pre-0007 data must fail closed");
        assert_eq!(applied_versions(&pool).await, before_versions);
        let after_row: (serde_json::Value, String) =
            sqlx::query_as("SELECT tags, content FROM events WHERE community_id=$1 AND id=$2")
                .bind(community_id)
                .bind(&event_id)
                .fetch_one(&pool)
                .await
                .expect("blocked migration must preserve source row");
        assert_eq!(after_row, before_row);

        let repaired_tags = serde_json::json!([["d", d_tag], ["t", "read-state"]]);
        sqlx::query("UPDATE events SET tags=$1 WHERE community_id=$2 AND id=$3")
            .bind(repaired_tags)
            .bind(community_id)
            .bind(&event_id)
            .execute(&pool)
            .await
            .expect("repair ambiguous row");
        crate::test_support::prebuild_media_edit_index(&pool).await;
        run_migrations(&pool)
            .await
            .expect("retry succeeds after operator repair");
        let latest_version = MIGRATOR
            .iter()
            .map(|migration| migration.version)
            .max()
            .expect("embedded migrator is non-empty");
        assert_eq!(
            applied_versions(&pool).await.last().copied(),
            Some(latest_version)
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn populated_upgrade_preserves_search_policy_except_for_private_kinds() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(7, &pool)
            .await
            .expect("apply migrations 1-7");

        let community_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("pre-0008-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .expect("insert community");

        for (marker, kind) in [(1_u8, 1_i32), (2_u8, 30_350_i32), (3_u8, 30_179_i32)] {
            sqlx::query(
                "INSERT INTO events \
                 (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at) \
                 VALUES ($1, $2, $3, NOW(), $4, '[]'::jsonb, 'brownfield needle', $5, NOW())",
            )
            .bind(community_id)
            .bind(vec![marker; 32])
            .bind(vec![marker + 10; 32])
            .bind(kind)
            .bind(vec![marker + 20; 64])
            .execute(&pool)
            .await
            .expect("insert brownfield event");
        }

        MIGRATOR
            .run_to(11, &pool)
            .await
            .expect("apply main migrations through 11");
        let before: Vec<(i32, bool)> = sqlx::query_as(
            "SELECT kind, search_tsv @@ plainto_tsquery('simple', 'needle') \
             FROM events ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .expect("read pre-push search behavior");
        assert_eq!(before, vec![(1, true), (30_179, true), (30_350, true)]);

        // 0014 fixes 30350 only. A brownfield database that stopped here still
        // tokenized kind:30179 ciphertext — the gap 0033 closes.
        MIGRATOR
            .run_to(32, &pool)
            .await
            .expect("apply migrations through 32");
        let pre_0033: Vec<(i32, Option<bool>)> = sqlx::query_as(
            "SELECT kind, search_tsv @@ plainto_tsquery('simple', 'needle') \
             FROM events ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .expect("read pre-0033 search behavior");
        assert_eq!(
            pre_0033,
            vec![(1, Some(true)), (30_179, Some(true)), (30_350, None)]
        );

        crate::test_support::prebuild_media_edit_index(&pool).await;
        run_migrations(&pool)
            .await
            .expect("apply remaining migrations to populated database");
        let after: Vec<(i32, Option<bool>)> = sqlx::query_as(
            "SELECT kind, search_tsv @@ plainto_tsquery('simple', 'needle') \
             FROM events ORDER BY kind",
        )
        .fetch_all(&pool)
        .await
        .expect("read post-upgrade search behavior");
        assert_eq!(after, vec![(1, Some(true)), (30_179, None), (30_350, None)]);
    }

    /// Migration-upgrade half of the owner-provenance contract.
    ///
    /// The desired-state bootstrap half lives in
    /// `store::deletion::postgres_tests` and asserts the same shared case
    /// table, so `schema/schema.sql` cannot admit owner rows the migration
    /// path refuses (or the reverse).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migrated_schema_enforces_owner_provenance_contract() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations(&pool).await.expect("run migrations");

        crate::store::deletion::owner_provenance_contract::assert_contract(&pool).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn run_migrations_applies_consolidated_initial_schema_on_fresh_database() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;

        run_migrations(&pool).await.expect("run migrations");

        // Every embedded migration must apply, in order. Derive the expected
        // list from the MIGRATOR itself so this doesn't go stale as additive
        // migrations land (it previously hardcoded [1, 2, 3] and rotted).
        let expected: Vec<i64> = {
            let mut versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
            versions.sort_unstable();
            versions
        };
        assert_eq!(applied_versions(&pool).await, expected);
        let sql = migration_sql();
        let tables = create_tables(sql.as_str());
        for table in [
            "communities",
            "events",
            "channels",
            "scheduled_workflow_fires",
            "audit_log",
        ] {
            let exists = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_schema = 'public' AND table_name = $1)",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|err| panic!("check table {table}: {err}"));
            assert!(
                tables.contains(table),
                "migration parser should see {table}"
            );
            assert!(exists, "migration should create {table}");
        }

        let search_expression: String = sqlx::query_scalar(
            "SELECT pg_get_expr(adbin, adrelid) \
             FROM pg_attrdef \
             WHERE adrelid = 'events'::regclass \
               AND adnum = (SELECT attnum FROM pg_attribute \
                            WHERE attrelid = 'events'::regclass \
                              AND attname = 'search_tsv')",
        )
        .fetch_one(&pool)
        .await
        .expect("read fresh-install search expression");
        assert!(
            search_expression.contains("ARRAY[0, 9, 40002, 45001, 45003]"),
            "fresh-install search allowlist has the wrong kinds: {search_expression}"
        );
        assert!(
            search_expression.contains("ELSE NULL::tsvector"),
            "fresh installs must default non-allowlisted kinds to NULL: {search_expression}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migrated_catalog_retires_universal_fences_but_keeps_deletion_guards() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        let retirement = MIGRATOR
            .iter()
            .find(|m| m.description == "retire community write fence")
            .expect("fence retirement migration is embedded")
            .version;
        MIGRATOR
            .run_to(retirement - 1, &pool)
            .await
            .expect("apply pre-retirement migrations");
        let store = crate::deletion::DeletionStore::new(pool.clone());
        assert!(store
            .validate_serving_catalog()
            .await
            .unwrap_err()
            .to_string()
            .contains("migration 0111"));
        // Deletion needs every tenant table this binary purges, and tables
        // added after the retirement are not there yet.
        let drift = store
            .validate_catalog()
            .await
            .expect_err("deletion refuses a catalog missing later tenant tables")
            .to_string();
        assert!(
            drift.contains("(missing=search_backfill,search_outbox, unknown=)"),
            "deletion must accept the pre-retirement fences: {drift}"
        );
        run_migrations(&pool).await.expect("apply all migrations");
        store
            .validate_catalog()
            .await
            .expect("deletion accepts the migrated catalog");
        let fence_triggers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_trigger WHERE NOT tgisinternal AND tgname LIKE 'community_write_fence_%'",
        )
        .fetch_one(&pool)
        .await
        .expect("count retired triggers");
        assert_eq!(fence_triggers, 0);
        let fence_functions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_proc WHERE proname = ANY($1)")
                .bind(
                    &[
                        "attach_community_write_fence",
                        "enforce_community_write_fence",
                        "assert_community_write_allowed",
                        "community_write_allowed",
                        "community_write_fence_excluded_table",
                    ][..],
                )
                .fetch_one(&pool)
                .await
                .expect("count retired functions");
        assert_eq!(fence_functions, 0);
        let tombstone: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgname = 'communities_deletion_tombstone')",
        )
        .fetch_one(&pool)
        .await
        .expect("read retired guard");
        // 0096 retired the tombstone trigger.
        assert!(!tombstone);
        store
            .validate_serving_catalog()
            .await
            .expect("new code must boot against migrated catalog");
        store
            .validate_catalog()
            .await
            .expect("deletion catalog must accept post-retirement catalog");
    }

    /// 0094 drops both plain SQL functions, and the relay boots on either
    /// side of it: rolling deploys run new code before and after the drop.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0094_drops_plain_sql_functions() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        let retirement = MIGRATOR
            .iter()
            .find(|m| m.description == "drop plain sql functions")
            .expect("function retirement migration is embedded")
            .version;
        async fn present(pool: &PgPool) -> (bool, bool) {
            sqlx::query_as(
                "SELECT to_regprocedure('community_deletion_lock_key(uuid)') IS NOT NULL, \
                 to_regprocedure('profile_name_fields(text)') IS NOT NULL",
            )
            .fetch_one(pool)
            .await
            .expect("look up plain SQL functions")
        }
        let store = crate::deletion::DeletionStore::new(pool.clone());
        MIGRATOR
            .run_to(retirement - 1, &pool)
            .await
            .expect("apply pre-retirement migrations");
        assert_eq!(present(&pool).await, (true, true));
        assert!(store
            .validate_serving_catalog()
            .await
            .unwrap_err()
            .to_string()
            .contains("migration 0111"));
        // Deletion needs every tenant table this binary purges, and tables
        // added after the retirement are not there yet.
        let drift = store
            .validate_catalog()
            .await
            .expect_err("deletion refuses a catalog missing later tenant tables")
            .to_string();
        assert!(
            drift.contains("(missing=search_backfill,search_outbox, unknown=)"),
            "deletion must accept the catalog before the drop: {drift}"
        );
        run_migrations(&pool).await.expect("apply all migrations");
        assert_eq!(present(&pool).await, (false, false));
        store
            .validate_serving_catalog()
            .await
            .expect("new code must boot after the drop");
        store
            .validate_catalog()
            .await
            .expect("deletion must accept the catalog after the drop");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn upload_readiness_requires_migration_0111() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 110).await.unwrap();
        let store = crate::deletion::DeletionStore::new(pool.clone());
        assert!(store
            .validate_serving_catalog()
            .await
            .unwrap_err()
            .to_string()
            .contains("migration 0111"));
        run_migrations_through(&pool, 111).await.unwrap();
        store.validate_serving_catalog().await.unwrap();
    }

    /// 0112 verifies a concurrently prebuilt revoked-invite index instead of
    /// failing on it, and refuses one with the wrong definition.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0112_verifies_a_prebuilt_revoked_invite_index() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 111).await.unwrap();
        sqlx::query("CREATE INDEX relay_invites_revoked_at_idx ON relay_invites (revoked_at)")
            .execute(&pool)
            .await
            .unwrap();
        let error = run_migrations_through(&pool, 112).await.unwrap_err();
        assert!(
            error.to_string().contains("invalid or wrong definition"),
            "{error}"
        );
        sqlx::query("DROP INDEX relay_invites_revoked_at_idx")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE INDEX CONCURRENTLY relay_invites_revoked_at_idx ON relay_invites (revoked_at) WHERE revoked_at IS NOT NULL",
        )
        .execute(&pool)
        .await
        .unwrap();
        run_migrations_through(&pool, 112)
            .await
            .expect("0112 applies over a verified prebuild");
    }

    /// Verify migration 0044 applies cleanly against a DB that has rows in
    /// the NIP-FI 0041+0042 tables. The immutability guards (no_delete,
    /// no_truncate) are enforced via triggers; DROP TABLE bypasses them and
    /// must succeed even when rows are present.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0044_drops_populated_nip_fi_ledger_cleanly() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(42, &pool)
            .await
            .expect("apply migrations 1-42");

        // Seed a community and minimal rows in a selection of 0041+0042 tables.
        let community_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community_id)
            .bind(format!("drop-test-{}.example", community_id.simple()))
            .execute(&pool)
            .await
            .expect("seed community");

        // Seed a receipt (used as FK anchor for several 0042 tables).
        let operation_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO authorization_operation_receipts \
             (community_id, operation_id, request_fingerprint, operation_kind, \
              actor_fingerprint, outcome_code, result_digest) \
             VALUES ($1, $2, $3, 12, $4, 1, $5)",
        )
        .bind(community_id)
        .bind(operation_id)
        .bind(vec![0xAA_u8; 32])
        .bind(vec![0xBB_u8; 32])
        .bind(vec![0xCC_u8; 32])
        .execute(&pool)
        .await
        .expect("seed operation receipt");

        // Seed an invalidation domain (0042 table with no FK to receipts).
        sqlx::query(
            "INSERT INTO authorization_invalidation_domains \
             (community_id, current_generation) VALUES ($1, 0)",
        )
        .bind(community_id)
        .execute(&pool)
        .await
        .expect("seed invalidation domain");

        // Apply migration 0043 (dogfood profile) and 0044 (ledger removal).
        MIGRATOR
            .run_to(44, &pool)
            .await
            .expect("migration 0044 must apply cleanly against a populated NIP-FI DB");

        // All NIP-FI tables must be gone.
        let nip_fi_tables = [
            "authorization_admission_results",
            "authorization_authentication_denial_attempts",
            "authorization_authority_epochs",
            "authorization_event_capacity",
            "authorization_events",
            "authorization_invalidation_domains",
            "authorization_invalidation_floors",
            "authorization_operation_receipts",
            "authorization_operation_version_delta_manifests",
            "authorization_operation_version_deltas",
            "identity_bindings",
            "identity_enrollment_policies",
            "identity_lifecycle_history",
            "identity_lifecycle_selectors",
            "protected_object_authority",
        ];
        let present: Vec<String> = sqlx::query_scalar(
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_name = ANY($1)",
        )
        .bind(&nip_fi_tables[..])
        .fetch_all(&pool)
        .await
        .expect("catalog check after ledger removal");
        assert!(
            present.is_empty(),
            "all NIP-FI tables must be absent after migration 0044: {present:?}"
        );

        // Complete later additive migrations before comparing to the current
        // binary's complete tenant-table inventory.
        run_migrations(&pool)
            .await
            .expect("complete current migrations");
        // The deletion catalog must validate with ledger relations gone.
        crate::deletion::DeletionStore::new(pool.clone())
            .validate_catalog()
            .await
            .expect("deletion catalog validates after migration 0044");
    }

    /// Migration 0055's `relay_admin_actions_direct_shape` rejects a direct
    /// timeout carrying only one of duration and expiry on the migrated
    /// schema. The desired-state (pgschema + reconcile) path is covered by
    /// `direct_timeout_shape_check_holds_on_desired_state_schema` in buzz-relay.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0055_rejects_half_filled_direct_timeout() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        MIGRATOR
            .run_to(55, &pool)
            .await
            .expect("apply migrations 1-55");
        for (secs, until) in [(Some(60i64), None), (None, Some(chrono::Utc::now()))] {
            let err = sqlx::query(
                "INSERT INTO relay_admin_actions (report_community_id, request_id, actor_pubkey, \
                 actor_role, action, timeout_secs, timeout_until, enforcement_target_pubkey) \
                 VALUES (gen_random_uuid(), gen_random_uuid(), $1, 'operator', 'timeout', $2, $3, $1)",
            )
            .bind([9u8; 32].as_slice())
            .bind(secs)
            .bind(until)
            .execute(&pool)
            .await
            .expect_err("half-filled timeout must violate the CHECK");
            assert!(
                err.to_string().contains("relay_admin_actions_direct_shape"),
                "{err}"
            );
        }
    }
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_0060_refuses_active_legacy_leases_without_mutation() {
        let pool = connect_test_pool().await;
        reset_public_schema(&pool).await;
        run_migrations_through(&pool, 59)
            .await
            .expect("legacy schema");
        let community = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO communities(id,host) VALUES($1,'push-cutover.example')")
            .bind(community)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO push_leases(community_id,author,installation_id,source_event_id,source_created_at,generation,active,app_profile,endpoint_hash,endpoint_grant,max_class,subscriptions,expires_at) VALUES($1,$2,'legacy',$3,1,1,true,'buzz-ios-dogfood',$4,'opaque','default','[]',2000000000)")
            .bind(community).bind(vec![1_u8;32]).bind(vec![2_u8;32]).bind(vec![3_u8;32])
            .execute(&pool).await.unwrap();
        let error = run_migrations(&pool)
            .await
            .expect_err("active legacy lease blocks cutover");
        assert!(
            error.to_string().contains("no active legacy push leases"),
            "{error}"
        );
        let preserved: (bool, String) =
            sqlx::query_as("SELECT active,app_profile FROM push_leases WHERE community_id=$1")
                .bind(community)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(preserved, (true, "buzz-ios-dogfood".to_owned()));
        sqlx::query("UPDATE push_leases SET active=false,app_profile=NULL,endpoint_hash=NULL,endpoint_grant=NULL,max_class=NULL,subscriptions=NULL WHERE community_id=$1")
            .bind(community).execute(&pool).await.unwrap();
        run_migrations(&pool)
            .await
            .expect("inactive legacy lease permits cutover");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM push_leases WHERE community_id=$1 AND NOT active",
        )
        .bind(community)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        assert!(sqlx::query("SELECT app_profile FROM push_leases")
            .execute(&pool)
            .await
            .is_err());
    }
    /// Small populated upgrades build inline; contention stays bounded and a
    /// verified prebuild avoids requesting the writer-conflicting index lock.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn media_edit_index_upgrade_builds_inline_or_verifies_prebuild() {
        let pool = connect_test_pool().await;
        for prebuilt in [false, true] {
            reset_public_schema(&pool).await;
            run_migrations_through(&pool, 85).await.unwrap();
            let community = uuid::Uuid::new_v4();
            sqlx::query(
                "INSERT INTO communities(id,host) VALUES($1,'media-index-upgrade.example')",
            )
            .bind(community)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO events(community_id,id,pubkey,created_at,kind,tags,content,sig) VALUES($1,decode(repeat('a',64),'hex'),decode(repeat('b',64),'hex'),now(),9,'[]','media',decode(repeat('c',128),'hex'))")
                .bind(community).execute(&pool).await.unwrap();
            if prebuilt {
                sqlx::query("CREATE INDEX idx_events_media_edit_target ON events(community_id,id)")
                    .execute(&pool)
                    .await
                    .unwrap();
                let error = run_migrations(&pool).await.unwrap_err();
                assert!(
                    error.to_string().contains("invalid or wrong definition"),
                    "{error}"
                );
                sqlx::query("DROP INDEX idx_events_media_edit_target")
                    .execute(&pool)
                    .await
                    .unwrap();
                crate::test_support::prebuild_media_edit_index(&pool).await;
            }
            let mut writer = pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE public.events IN ROW EXCLUSIVE MODE")
                .execute(&mut *writer)
                .await
                .unwrap();
            if prebuilt {
                // Stop at 0088: later trigger retirements take ACCESS
                // EXCLUSIVE on events, which this held writer lock blocks.
                run_migrations_through(&pool, 88)
                    .await
                    .expect("verified prebuild does not request an index-build lock");
                writer.rollback().await.unwrap();
                run_migrations(&pool)
                    .await
                    .expect("later migrations apply once the writer is gone");
            } else {
                let error = run_migrations(&pool).await.unwrap_err();
                assert!(
                    error.to_string().contains("lock timeout"),
                    "index build must obey its lock budget: {error}"
                );
                let applied: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version>=86)",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                assert!(
                    !applied,
                    "failed first new migration must leave version 85 intact"
                );
                let old_migrator = sqlx::migrate::Migrator {
                    migrations: std::borrow::Cow::Owned(
                        MIGRATOR
                            .iter()
                            .filter(|migration| migration.version <= 85)
                            .cloned()
                            .collect(),
                    ),
                    ..sqlx::migrate::Migrator::DEFAULT
                };
                with_exclusive_schema_destruction_lock(&pool, |mut conn| async move {
                    let result = old_migrator
                        .run(&mut conn)
                        .await
                        .map_err(crate::DbError::from);
                    (conn, result)
                })
                .await
                .expect("old binary's migrator must still restart after the failed index build");
                let tables: bool = sqlx::query_scalar("SELECT to_regclass('public.media_uploaders') IS NOT NULL OR to_regclass('public.media_publications') IS NOT NULL")
                    .fetch_one(&pool).await.unwrap();
                assert!(
                    !tables,
                    "media table expansion must follow the fallible index build"
                );
                let recovery_column: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema='public' AND table_name='relay_members' AND column_name='auto_join_pending')")
                    .fetch_one(&pool).await.unwrap();
                assert!(recovery_column, "main's migration 84 must remain intact");
                let policy_columns: i64 = sqlx::query_scalar("SELECT count(*) FROM information_schema.columns WHERE table_schema='public' AND table_name='community_auth_upgrades' AND column_name IN ('requested_requires_nip_fi','expected_policy_generation','expected_requires_nip_fi')")
                    .fetch_one(&pool).await.unwrap();
                assert_eq!(policy_columns, 3, "base migration 85 must remain intact");
                writer.rollback().await.unwrap();
                run_migrations(&pool).await.expect(
                    "small populated database builds its index without operator intervention",
                );
            }
            run_migrations(&pool).await.unwrap();
            let valid: bool = sqlx::query_scalar("SELECT indisvalid AND indisready FROM pg_index WHERE indexrelid='public.idx_events_media_edit_target'::regclass")
                .fetch_one(&pool).await.unwrap();
            assert!(valid, "both upgrade paths must leave a valid index");
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 1, "upgrade preserves old relay rows");
        }
    }
}
