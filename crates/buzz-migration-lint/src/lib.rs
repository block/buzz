#![deny(unsafe_code)]
#![warn(missing_docs)]
//! Static lint for the migration and schema rules in `docs/database.md`.
//!
//! The lint reads `migrations/`, `schema/`, `crates/buzz-push-gateway/migrations/`
//! and `crates/buzz-push-gateway/schema/` as text. It needs no database and no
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

/// Migration directories that must start with a bounded `lock_timeout`, with
/// the last version that predates the rule. The push gateway's migrations
/// follow the same rules.
const LOCK_TIMEOUT_ROOTS: [(&str, u32); 2] = [
    ("migrations", 66),
    ("crates/buzz-push-gateway/migrations", 6),
];

/// Checks the repository at `repo_root` against the `docs/database.md`
/// migration and schema rules. Returns every violation as a `path:line:
/// message` (or `path: message`) string, sorted. An empty list means the
/// repository passes.
pub fn lint(repo_root: &Path) -> Vec<String> {
    let mut violations = Vec::new();

    lock_timeout_rule(repo_root, &mut violations);

    let migrations = load_migrations(repo_root, &mut violations);
    schema_objects_rule(&migrations, &mut violations);
    data_writes_rule(&migrations, &mut violations);
    tenant_rules(&migrations, &mut violations);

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

/// One file of `migrations/`.
struct Migration {
    name: String,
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

/// Every migration in `migrations/`, in version order.
fn load_migrations(repo_root: &Path, violations: &mut Vec<String>) -> Vec<Migration> {
    let mut migrations = Vec::new();
    for name in sql_file_names(repo_root, "migrations", violations) {
        let Some(version) = name.split('_').next().and_then(|v| v.parse::<i64>().ok()) else {
            violations.push(format!(
                "migrations/{name}: file name has no version prefix"
            ));
            continue;
        };
        match fs::read_to_string(repo_root.join("migrations").join(&name)) {
            Ok(sql) => migrations.push(Migration { name, version, sql }),
            Err(error) => violations.push(format!("migrations/{name}: cannot read: {error}")),
        }
    }
    migrations.sort_by_key(|migration| migration.version);
    migrations
}

/// The migrations numbered after `version`. A missing `version` means the
/// exemption constant is stale, which is a violation.
fn migrations_after<'a>(
    migrations: &'a [Migration],
    version: i64,
    violations: &mut Vec<String>,
) -> Vec<&'a Migration> {
    if !migrations
        .iter()
        .any(|migration| migration.version == version)
    {
        violations.push(format!("migrations: migration {version} is missing"));
        return Vec::new();
    }
    migrations
        .iter()
        .filter(|migration| migration.version > version)
        .collect()
}

fn lock_timeout_rule(repo_root: &Path, violations: &mut Vec<String>) {
    for (dir, last_exempt) in LOCK_TIMEOUT_ROOTS {
        for name in sql_file_names(repo_root, dir, violations) {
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
            match fs::read_to_string(repo_root.join(dir).join(&name)) {
                Ok(sql) if starts_with_bounded_lock_timeout(&sql) => {}
                Ok(_) => violations.push(format!("{dir}/{name}: {RULE_6}")),
                Err(error) => violations.push(format!("{dir}/{name}: cannot read: {error}")),
            }
        }
    }
}

fn schema_objects_rule(migrations: &[Migration], violations: &mut Vec<String>) {
    for migration in migrations_after(
        migrations,
        LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION,
        violations,
    ) {
        for (line, construct) in forbidden_schema_objects(&migration.sql) {
            violations.push(format!(
                "migrations/{}:{line}: {construct} ({RULES_1_AND_2})",
                migration.name
            ));
        }
    }
}

fn data_writes_rule(migrations: &[Migration], violations: &mut Vec<String>) {
    for migration in migrations_after(migrations, LAST_MIGRATION_WITH_DATA_WRITES, violations) {
        for (line, write) in migration_data_writes(&migration.sql) {
            violations.push(format!(
                "migrations/{}:{line}: {write} ({RULE_3})",
                migration.name
            ));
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
