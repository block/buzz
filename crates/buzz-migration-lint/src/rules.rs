//! The pure-text rules behind `docs/database.md`. Each function takes SQL
//! text and returns what it found, so the rules run on fixtures as well as on
//! the repository.

use std::collections::BTreeSet;

use crate::sql::{
    column_definition_name, create_table_definitions, create_tables, first_parenthesized_columns,
    identifier_after_keyword, normalize_sql, split_sql_statements, sql_words, BODY_END, BODY_START,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstraintKind {
    PrimaryKey,
    Unique,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConstraintLint {
    pub(crate) table: String,
    pub(crate) kind: ConstraintKind,
    pub(crate) description: String,
    pub(crate) columns: Vec<String>,
}

pub(crate) fn operator_global_tables(sql: &str) -> BTreeSet<String> {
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
        "media_backfill_requests",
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
        // Dropped by 20261216150616. The lint reads every migration, so 0036
        // still needs this entry.
        "relay_admin_outbox",
        "relay_operator_audit",
        "storage_accounting_snapshots",
        "operator_listener_pubkeys",
        "operator_listener_outbox",
        "community_auth_upgrades",
        "search_index_generations",
        "nip_fi_command_replays",
        "nip_fi_disconnects",
        "backfills",
        "backfill_audit",
        "user_mentions_activation",
    ] {
        if normalized[insert_pos..].contains(&format!("'{value}'")) {
            globals.insert(value.to_owned());
        }
    }

    globals
}

pub(crate) fn scoped_tables(sql: &str) -> BTreeSet<String> {
    let globals = operator_global_tables(sql);
    create_tables(sql)
        .into_iter()
        .filter(|table| !globals.contains(table))
        .collect()
}

pub(crate) fn constraint_lint_for_definition(
    table: &str,
    definition: &str,
) -> Option<ConstraintLint> {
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

pub(crate) fn table_constraints(
    sql: &str,
    scoped_tables: &BTreeSet<String>,
) -> Vec<ConstraintLint> {
    create_table_definitions(sql)
        .into_iter()
        .filter(|(table, _)| scoped_tables.contains(table))
        .flat_map(|(table, definitions)| {
            definitions
                .into_iter()
                .filter_map(move |definition| constraint_lint_for_definition(&table, &definition))
        })
        .collect()
}

pub(crate) fn alter_table_constraints(
    sql: &str,
    scoped_tables: &BTreeSet<String>,
) -> Vec<ConstraintLint> {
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

pub(crate) fn unique_indexes(sql: &str, scoped_tables: &BTreeSet<String>) -> Vec<ConstraintLint> {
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

pub(crate) fn scoped_constraint_lints(
    sql: &str,
    scoped_tables: &BTreeSet<String>,
) -> Vec<ConstraintLint> {
    let mut constraints = table_constraints(sql, scoped_tables);
    constraints.extend(alter_table_constraints(sql, scoped_tables));
    constraints.extend(unique_indexes(sql, scoped_tables));
    constraints
}

pub(crate) fn is_allowed_partition_primary_key_exception(constraint: &ConstraintLint) -> bool {
    constraint.table == "delivery_log"
        && constraint.kind == ConstraintKind::PrimaryKey
        && constraint.columns == ["delivered_at", "id"]
}

pub(crate) fn scoped_constraint_violations(sql: &str) -> Vec<ConstraintLint> {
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

pub(crate) fn forbidden_channels_community_id_mutations(sql: &str) -> Vec<String> {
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
            let alters_channels =
                identifier_after_keyword(statement, "alter table").as_deref() == Some("channels");
            let drops_channels =
                identifier_after_keyword(statement, "drop table").as_deref() == Some("channels");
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
pub(crate) const LAST_SCHEMA_OBJECT_RETIREMENT_MIGRATION: i64 = 104;

/// The last migration that writes rows. docs/database.md Rule 3 forbids
/// later migrations from writing any.
pub(crate) const LAST_MIGRATION_WITH_DATA_WRITES: i64 = 55;

/// Each `(line, construct)` in `sql` that creates a trigger, function,
/// procedure, rule or foreign key.
pub(crate) fn forbidden_schema_objects(sql: &str) -> Vec<(usize, String)> {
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
                    rest.take_while(|t| matches!(*t, "OR" | "REPLACE" | "CONSTRAINT" | "EVENT")),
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
pub(crate) fn migration_data_writes(sql: &str) -> Vec<(usize, String)> {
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

/// Where `file`, a path under `schema/`, breaks docs/database.md Rules 1,
/// 2 and 4: only `tables/public/`, `types/`, `sequences/`, `partitions/`
/// and `seeds/` hold schema files, and no file declares a trigger, function,
/// procedure, rule or foreign key.
pub(crate) fn desired_state_file_violations(file: &str, text: &str) -> Vec<String> {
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

/// Returns `true` when the first SQL statement in `sql` is
/// `SET LOCAL lock_timeout = <bounded>` (or `TO <bounded>`), ignoring
/// leading/interspersed `--` and nested `/* ... */` comments. Rejects
/// `-- no-transaction` migrations (where `SET LOCAL` is a no-op), `0`,
/// `'0ms'`, `DEFAULT`, sub-millisecond values that PostgreSQL rounds down
/// to `0` (unbounded), and any non-positive or malformed value.
pub(crate) fn starts_with_bounded_lock_timeout(sql: &str) -> bool {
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
