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

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// The last legacy sequential migration in each directory. Existing
/// migrations `1..=LAST_SEQUENTIAL` stay frozen with no gaps or duplicates;
/// every migration added after this cutoff must use a 14-digit UTC timestamp
/// prefix (`YYYYMMDDHHMMSS_<name>.sql`) so concurrent PRs do not collide on
/// the next sequential number.
const RELAY_LAST_SEQUENTIAL_MIGRATION: i64 = 125;
/// The last legacy sequential push-gateway migration.
const GATEWAY_LAST_SEQUENTIAL_MIGRATION: i64 = 9;
/// The last legacy sequential webhook-gateway migration.
const WEBHOOK_GATEWAY_LAST_SEQUENTIAL_MIGRATION: i64 = 2;

/// Earliest UTC year accepted for timestamp-versioned migrations (the year
/// the scheme was adopted). Rejects zero-padded sequential numbers disguised
/// as 14 digits (for example `00000000000125`) and obvious typos.
const MIN_TIMESTAMP_YEAR: u32 = 2026;
/// Clock-skew allowance above current UTC time when validating migration
/// timestamps (1 day). Rejects future-dated timestamps (for example
/// `20261231235959`) that would otherwise sort after every real migration
/// until that date.
const MAX_FUTURE_SKEW_SECS: u64 = 86_400;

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
    let max_timestamp = max_allowed_utc_timestamp();

    let relay = load_migrations(
        repo_root,
        RELAY_MIGRATIONS,
        RELAY_LAST_SEQUENTIAL_MIGRATION,
        max_timestamp,
        &mut violations,
    );
    let gateway = load_migrations(
        repo_root,
        GATEWAY_MIGRATIONS,
        GATEWAY_LAST_SEQUENTIAL_MIGRATION,
        max_timestamp,
        &mut violations,
    );
    let webhook_gateway = load_migrations(
        repo_root,
        WEBHOOK_GATEWAY_MIGRATIONS,
        WEBHOOK_GATEWAY_LAST_SEQUENTIAL_MIGRATION,
        max_timestamp,
        &mut violations,
    );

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

/// Every migration in `dir`, in version order.
///
/// Legacy sequential migrations `1..=last_sequential` stay frozen with 4-digit
/// zero-padded prefixes and no gaps or duplicates. Every migration outside
/// that historical range must use a unique 14-digit UTC timestamp prefix
/// (`YYYYMMDDHHMMSS_<name>.sql`, from `MIN_TIMESTAMP_YEAR` through
/// `max_timestamp`) and a lowercase `snake_case` description.
fn load_migrations(
    repo_root: &Path,
    dir: &str,
    last_sequential: i64,
    max_timestamp: u64,
    violations: &mut Vec<String>,
) -> Vec<Migration> {
    let hint = new_migration_command(dir);
    let mut migrations = Vec::new();
    for name in sql_file_names(repo_root, dir, violations) {
        let path = format!("{dir}/{name}");
        let Some((prefix, rest)) = name.split_once('_') else {
            violations.push(format!(
                "{path}: migration file name must be <YYYYMMDDHHMMSS>_<name>.sql \
                 (use `{hint}`)"
            ));
            continue;
        };
        let Some(description) = rest.strip_suffix(".sql") else {
            continue;
        };
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
            violations.push(format!(
                "{path}: migration file name must start with a 14-digit UTC timestamp \
                 <YYYYMMDDHHMMSS>_<name>.sql (use `{hint}`)"
            ));
            continue;
        }
        let Ok(version) = prefix.parse::<i64>() else {
            violations.push(format!(
                "{path}: migration version prefix {prefix:?} is out of range; \
                 expected <YYYYMMDDHHMMSS>_<name>.sql"
            ));
            continue;
        };

        if (1..=last_sequential).contains(&version) {
            if prefix.len() != 4 {
                violations.push(format!(
                    "{path}: frozen sequential migration {version} must use a 4-digit \
                     zero-padded prefix ({version:04}_<name>.sql)"
                ));
            }
        } else {
            validate_new_migration_name(
                &path,
                prefix,
                description,
                max_timestamp,
                hint,
                violations,
            );
        }

        match fs::read_to_string(repo_root.join(&path)) {
            Ok(sql) => migrations.push(Migration { path, version, sql }),
            Err(error) => violations.push(format!("{path}: cannot read: {error}")),
        }
    }

    migrations.sort_by(|a, b| a.version.cmp(&b.version).then_with(|| a.path.cmp(&b.path)));

    for pair in migrations.windows(2) {
        if pair[0].version == pair[1].version {
            violations.push(format!(
                "{}: duplicate migration version {} (also in {}); SQLx requires unique versions",
                pair[1].path, pair[1].version, pair[0].path
            ));
        }
    }

    let present: BTreeSet<i64> = migrations.iter().map(|m| m.version).collect();
    for expected in 1..=last_sequential {
        if !present.contains(&expected) {
            violations.push(format!(
                "{dir}: missing frozen sequential migration {expected:04} \
                 (historical migrations 1..={last_sequential} must stay intact)"
            ));
        }
    }

    migrations
}

fn new_migration_command(dir: &str) -> &'static str {
    match dir {
        GATEWAY_MIGRATIONS => "just new-migration <name> push-gateway",
        WEBHOOK_GATEWAY_MIGRATIONS => "just new-migration <name> webhook-gateway",
        _ => "just new-migration <name>",
    }
}

fn validate_new_migration_name(
    path: &str,
    prefix: &str,
    description: &str,
    max_timestamp: u64,
    hint: &str,
    violations: &mut Vec<String>,
) {
    if prefix.len() != 14 {
        violations.push(format!(
            "{path}: new migrations must use a 14-digit UTC timestamp prefix \
             <YYYYMMDDHHMMSS>_<name>.sql, not sequential numbering \
             (use `{hint}`)"
        ));
    } else if !is_valid_utc_timestamp(prefix, max_timestamp) {
        violations.push(format!(
            "{path}: invalid UTC timestamp prefix {prefix:?}; expected a valid \
             YYYYMMDDHHMMSS date/time from {MIN_TIMESTAMP_YEAR}0101000000 through \
             {max_timestamp:014} (current UTC time + 1 day)"
        ));
    }

    if !is_valid_migration_description(description) {
        violations.push(format!(
            "{path}: migration description {description:?} must be lowercase snake_case \
             ([a-z0-9_], containing a letter, with no leading, trailing or consecutive underscores)"
        ));
    }
}

pub(crate) fn current_utc_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(crate) fn max_allowed_utc_timestamp() -> u64 {
    utc_timestamp_from_unix_secs(current_utc_unix_secs().saturating_add(MAX_FUTURE_SKEW_SECS))
}

/// 14-digit UTC timestamp (`YYYYMMDDHHMMSS`) for `secs` seconds after
/// `1970-01-01T00:00:00Z` (Howard Hinnant's civil-from-days algorithm).
pub(crate) fn utc_timestamp_from_unix_secs(secs: u64) -> u64 {
    let days = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u64;
    let year = (y + i64::from(month <= 2)) as u64;

    year * 10_000_000_000
        + month * 100_000_000
        + day * 1_000_000
        + hour * 10_000
        + minute * 100
        + second
}

pub(crate) fn is_valid_utc_timestamp(prefix: &str, max_timestamp: u64) -> bool {
    if prefix.len() != 14 || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(year) = prefix[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = prefix[4..6].parse::<u32>() else {
        return false;
    };
    let Ok(day) = prefix[6..8].parse::<u32>() else {
        return false;
    };
    let Ok(hour) = prefix[8..10].parse::<u32>() else {
        return false;
    };
    let Ok(minute) = prefix[10..12].parse::<u32>() else {
        return false;
    };
    let Ok(second) = prefix[12..14].parse::<u32>() else {
        return false;
    };
    let Ok(timestamp) = prefix.parse::<u64>() else {
        return false;
    };

    year >= MIN_TIMESTAMP_YEAR
        && (1..=12).contains(&month)
        && (1..=days_in_month(year, month)).contains(&day)
        && hour <= 23
        && minute <= 59
        && second <= 59
        && timestamp <= max_timestamp
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

pub(crate) fn is_valid_migration_description(description: &str) -> bool {
    !description.is_empty()
        && !description.starts_with('_')
        && !description.ends_with('_')
        && !description.contains("__")
        && description
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && description.bytes().any(|b| b.is_ascii_lowercase())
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
