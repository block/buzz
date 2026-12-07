#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Static lint for the migration and schema rules in `docs/database.md`.
//!
//! The lint reads `migrations/`, `schema/`, `crates/buzz-push-gateway/migrations/`,
//! `crates/buzz-push-gateway/schema/` and `crates/buzz-webhook-gateway/migrations/`
//! as text. It needs no database and no
//! dependencies. [`lint`] returns every violation as a `path:line: message` or
//! `path: message` string. The `buzz-migration-lint` binary (`just
//! migration-lint`) prints them, and `repository_passes_migration_lint` runs
//! the same check in the unit-test lane.
//!
//! `admin_schema_parity_between_desired_state_and_migrations` in `buzz-db`
//! stays the live-catalog backstop for what text cannot show.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

mod layout;
mod rules;
pub mod sql;
#[cfg(test)]
mod tests;

use std::fs;
use std::path::Path;

use layout::Layout;
use rules::{
    forbidden_channels_community_id_mutations, forbidden_schema_objects, migration_data_writes,
    scoped_constraint_violations, scoped_tables, starts_with_bounded_lock_timeout,
    LAST_MIGRATION_WITH_DATA_WRITES, LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION,
};
use sql::{create_table_definitions, table_has_not_null_community_id};

const RULES_1_AND_2: &str = "docs/database.md Rules 1 and 2: a migration may not add a trigger, \
     function, procedure, rule or foreign key; do the work in the owning writer's transaction";
const RULE_3: &str = "docs/database.md Rule 3: a migration may not write rows; use a backfill \
     (docs/data-backfills.md); constant seed rows may use INSERT … VALUES";
const RULE_4: &str = "docs/database.md Rule 4";
const RULE_6: &str = "docs/database.md Rule 6: start each migration with \
     `SET LOCAL lock_timeout = '5s';` before any other statement";

/// The relay's migration directory.
const RELAY_MIGRATIONS: &str = "migrations";
/// The push gateway's migration directory. Its migrations follow the same
/// rules as the relay's, with their own exemption cutoffs.
const GATEWAY_MIGRATIONS: &str = "crates/buzz-push-gateway/migrations";
/// The webhook gateway's migration directory. Every one of its migrations
/// follows the rules, with no exemption cutoffs.
const WEBHOOK_GATEWAY_MIGRATIONS: &str = "crates/buzz-webhook-gateway/migrations";

/// The last relay migration that predates Rule 6 (`lock_timeout`).
const RELAY_LAST_WITHOUT_LOCK_TIMEOUT: i64 = 66;
/// The last gateway migration that predates Rule 6 (`lock_timeout`).
const GATEWAY_LAST_WITHOUT_LOCK_TIMEOUT: i64 = 6;
/// The gateway migration that dropped its last foreign key. Rules 1 and 2
/// forbid later gateway migrations from adding a trigger, function, rule or
/// foreign key.
const GATEWAY_LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION: i64 = 8;

/// Checks the repository at `repo_root` against the `docs/database.md`
/// migration and schema rules. Returns every violation as a `path:line:
/// message` (or `path: message`) string, sorted. An empty list means the
/// repository passes.
pub fn lint(repo_root: &Path) -> Vec<String> {
    let mut violations = Vec::new();

    let relay = load_migrations(repo_root, RELAY_MIGRATIONS, &mut violations);
    let gateway = load_migrations(repo_root, GATEWAY_MIGRATIONS, &mut violations);
    let webhook_gateway = load_migrations(repo_root, WEBHOOK_GATEWAY_MIGRATIONS, &mut violations);

    lock_timeout_rule(
        RELAY_MIGRATIONS,
        &relay,
        RELAY_LAST_WITHOUT_LOCK_TIMEOUT,
        &mut violations,
    );
    lock_timeout_rule(
        GATEWAY_MIGRATIONS,
        &gateway,
        GATEWAY_LAST_WITHOUT_LOCK_TIMEOUT,
        &mut violations,
    );
    schema_objects_rule(
        RELAY_MIGRATIONS,
        &relay,
        LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION,
        &mut violations,
    );
    schema_objects_rule(
        GATEWAY_MIGRATIONS,
        &gateway,
        GATEWAY_LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION,
        &mut violations,
    );
    lock_timeout_rule(
        WEBHOOK_GATEWAY_MIGRATIONS,
        &webhook_gateway,
        0,
        &mut violations,
    );
    schema_objects_rule(
        WEBHOOK_GATEWAY_MIGRATIONS,
        &webhook_gateway,
        0,
        &mut violations,
    );
    gateway_tenancy_rule(&gateway, &mut violations);
    gateway_tenancy_rule(&webhook_gateway, &mut violations);
    data_writes_rule(&relay, &mut violations);
    tenant_rules(&relay, &mut violations);

    layout::check(repo_root, "schema", Layout::Relay, &mut violations);
    layout::check(
        repo_root,
        "crates/buzz-push-gateway/schema",
        Layout::PushGateway,
        &mut violations,
    );

    // One unreadable file can fail several checks; report it once.
    violations.sort();
    violations.dedup();
    violations
}

/// One migration file.
struct Migration {
    /// The file's path from the repository root.
    path: String,
    version: i64,
    sql: String,
}

/// The `.sql` file names in `dir`, sorted. A read error is a violation.
fn sql_file_names(repo_root: &Path, dir: &str, violations: &mut Vec<String>) -> Vec<String> {
    let entries = match fs::read_dir(repo_root.join(dir)) {
        Ok(entries) => entries,
        Err(error) => {
            violations.push(format!("{dir}: cannot read directory: {error}"));
            return Vec::new();
        }
    };
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".sql"))
        .collect();
    names.sort();
    names
}

/// Every migration in `dir`, in version order. The versions must run 1..N:
/// SQLx refuses a duplicate version at startup, and a gap means a lost file.
fn load_migrations(repo_root: &Path, dir: &str, violations: &mut Vec<String>) -> Vec<Migration> {
    let mut migrations = Vec::new();
    for name in sql_file_names(repo_root, dir, violations) {
        let path = format!("{dir}/{name}");
        let Some(version) = name.split('_').next().and_then(|v| v.parse::<i64>().ok()) else {
            violations.push(format!("{path}: file name has no version prefix"));
            continue;
        };
        match fs::read_to_string(repo_root.join(&path)) {
            Ok(sql) => migrations.push(Migration { path, version, sql }),
            Err(error) => violations.push(format!("{path}: cannot read: {error}")),
        }
    }
    migrations.sort_by_key(|migration| migration.version);
    if let Some((expected, migration)) = (1..)
        .zip(&migrations)
        .find(|(expected, migration)| migration.version != *expected)
    {
        violations.push(format!(
            "{}: expected version {expected}: migration versions must run 1..N \
             with no gap or duplicate",
            migration.path
        ));
    }
    migrations
}

/// The migrations numbered after `version`. A missing `version` means the
/// exemption constant is stale, which is a violation.
fn migrations_after<'a>(
    dir: &str,
    migrations: &'a [Migration],
    version: i64,
    violations: &mut Vec<String>,
) -> Vec<&'a Migration> {
    // Version 0 exempts nothing, so it need not exist.
    if version > 0
        && !migrations
            .iter()
            .any(|migration| migration.version == version)
    {
        violations.push(format!("{dir}: migration {version} is missing"));
        return Vec::new();
    }

    migrations
        .iter()
        .filter(|migration| migration.version > version)
        .collect()
}

/// A gateway keeps its own database outside relay community tenancy, and
/// runs its own migrator outside the relay's schema/destruction lock. A
/// gateway migration that names `community_id` has started to hold relay
/// tenant data, which belongs under the relay's migrations instead.
fn gateway_tenancy_rule(migrations: &[Migration], violations: &mut Vec<String>) {
    for migration in migrations {
        for (index, line) in migration.sql.lines().enumerate() {
            if line.to_ascii_lowercase().contains("community_id") {
                violations.push(format!(
                    "{}:{}: gateway migrations must not mention community_id; community \
                     data belongs in the relay's migrations, under its schema/destruction lock",
                    migration.path,
                    index + 1,
                ));
            }
        }
    }
}

fn lock_timeout_rule(
    dir: &str,
    migrations: &[Migration],
    last_exempt: i64,
    violations: &mut Vec<String>,
) {
    for migration in migrations_after(dir, migrations, last_exempt, violations) {
        if !starts_with_bounded_lock_timeout(&migration.sql) {
            violations.push(format!("{}: {RULE_6}", migration.path));
        }
    }
}

fn schema_objects_rule(
    dir: &str,
    migrations: &[Migration],
    last_exempt: i64,
    violations: &mut Vec<String>,
) {
    for migration in migrations_after(dir, migrations, last_exempt, violations) {
        for (line, construct) in forbidden_schema_objects(&migration.sql) {
            violations.push(format!(
                "{}:{line}: {construct} ({RULES_1_AND_2})",
                migration.path
            ));
        }
    }
}

fn data_writes_rule(migrations: &[Migration], violations: &mut Vec<String>) {
    for migration in migrations_after(
        RELAY_MIGRATIONS,
        migrations,
        LAST_MIGRATION_WITH_DATA_WRITES,
        violations,
    ) {
        for (line, write) in migration_data_writes(&migration.sql) {
            violations.push(format!("{}:{line}: {write} ({RULE_3})", migration.path));
        }
    }
}

/// The tenant-isolation rules run on the SQL of every migration, in version
/// order, so they cover objects any migration introduces.
fn tenant_rules(migrations: &[Migration], violations: &mut Vec<String>) {
    if migrations.is_empty() {
        violations.push("migrations: at least the initial migration must exist".to_owned());
        return;
    }
    let sql = migrations
        .iter()
        .map(|migration| migration.sql.as_str())
        .collect::<Vec<&str>>()
        .join("\n");
    let sql = sql.as_str();

    let scoped = scoped_tables(sql);
    for (table, definitions) in create_table_definitions(sql) {
        if scoped.contains(&table) && !table_has_not_null_community_id(&definitions) {
            violations.push(format!(
                "migrations: {table}: every table not listed in _operator_global_tables must \
                 carry NOT NULL community_id ({RULE_4})"
            ));
        }
    }

    for constraint in scoped_constraint_violations(sql) {
        violations.push(format!(
            "migrations: {}: {:?} constraint must lead with community_id: {} \
             (primary key and unique constraints, and unique indexes, on tenant-scoped tables; \
             {RULE_4})",
            constraint.table, constraint.kind, constraint.description
        ));
    }

    for statement in forbidden_channels_community_id_mutations(sql) {
        violations.push(format!(
            "migrations: channels.community_id must not be re-tenanted after insert; \
             forbidden statement: {}",
            statement.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
}
