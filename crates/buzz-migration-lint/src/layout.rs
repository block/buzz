//! The desired-state schema layout rule: a `schema/` directory that
//! `schema/schema.sql` includes completely, in the one-table-per-file shape
//! SchemaBot reads.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::rules::{desired_state_file_violations, forbidden_schema_objects};
use crate::sql::strip_sql_comments;

/// Which `schema/` directory is being checked. The two share the layout rule;
/// the relay's also holds types, sequences, partitions and seeds, and the push
/// gateway's holds tables only.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `schema/`.
    Relay,
    /// `crates/buzz-push-gateway/schema/`.
    PushGateway,
}

/// Reads `file`, a path under `rel_dir`, and reports why it cannot. A file
/// missing from `on_disk` was already reported against the manifest, so it is
/// not reported twice. A listed file that cannot be opened, such as a dangling
/// symlink, is reported: a clean checkout could not load it.
fn read_file(
    repo_root: &Path,
    rel_dir: &str,
    file: &str,
    on_disk: &BTreeSet<String>,
    out: &mut Vec<String>,
) -> Option<String> {
    match fs::read_to_string(repo_root.join(rel_dir).join(file)) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound && !on_disk.contains(file) => None,
        Err(error) => {
            out.push(format!("{rel_dir}/{file}: cannot read: {error}"));
            None
        }
    }
}

fn sql_files(
    dir: &Path,
    root: &Path,
    layout: Layout,
    out: &mut BTreeSet<String>,
    violations: &mut Vec<String>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            violations.push(format!("{}: cannot read directory: {error}", dir.display()));
            return;
        }
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if path.is_dir() {
            sql_files(&path, root, layout, out, violations);
        } else if layout == Layout::PushGateway || path.extension().is_some_and(|ext| ext == "sql")
        {
            if let Some(relative) = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .map(|relative| relative.replace('\\', "/"))
            {
                out.insert(relative);
            }
        }
    }
}

/// `schema.sql` includes every file under `rel_dir` exactly once, and
/// `tables/public/` (the SchemaBot schema directory's `public` namespace)
/// holds only one table per file: its CREATE TABLE plus the CREATE INDEX
/// statements on it. In the relay's directory, types, partitions and seed rows
/// belong in the sibling directories SchemaBot never reads, and no file
/// declares a trigger, function, procedure, rule or foreign key.
pub(crate) fn check(repo_root: &Path, rel_dir: &str, layout: Layout, out: &mut Vec<String>) {
    let dir = repo_root.join(rel_dir);
    let manifest_path = format!("{rel_dir}/schema.sql");
    let manifest = match fs::read_to_string(dir.join("schema.sql")) {
        Ok(manifest) => manifest,
        Err(error) => {
            out.push(format!("{manifest_path}: cannot read: {error}"));
            return;
        }
    };

    let mut included = Vec::new();
    match layout {
        Layout::Relay => {
            for line in manifest.lines() {
                if let Some(include) = line.strip_prefix("\\i ") {
                    included.push(include.trim().to_owned());
                }
            }
        }
        Layout::PushGateway => {
            for line in strip_sql_comments(&manifest).lines().map(str::trim) {
                if line.is_empty() {
                    continue;
                }
                match line.strip_prefix("\\i ") {
                    Some(include) => included.push(include.trim().to_owned()),
                    None => out.push(format!(
                        "{manifest_path}: may only hold \\i includes; \
                         put table DDL in tables/public/<table>.sql: {line:.80}"
                    )),
                }
            }
        }
    }
    let included_set: BTreeSet<_> = included.iter().cloned().collect();
    if included.len() != included_set.len() {
        out.push(format!("{manifest_path}: includes a file twice"));
    }

    let mut on_disk = BTreeSet::new();
    sql_files(&dir, &dir, layout, &mut on_disk, out);
    on_disk.remove("schema.sql");
    for file in on_disk.difference(&included_set) {
        out.push(format!(
            "{rel_dir}/{file}: every {rel_dir}/ file must be included by {manifest_path} exactly once"
        ));
    }
    for file in included_set.difference(&on_disk) {
        out.push(format!(
            "{manifest_path}: includes {file}, which is not a file under {rel_dir}/"
        ));
    }

    if layout == Layout::Relay {
        relay_only_checks(repo_root, rel_dir, &manifest, &included, &on_disk, out);
    }

    let table_files: Vec<&String> = match layout {
        Layout::Relay => included
            .iter()
            .filter(|file| file.starts_with("tables/public/"))
            .collect(),
        Layout::PushGateway => included.iter().collect(),
    };
    let mut tables = 0;
    for file in table_files {
        let Some(table) = file
            .strip_prefix("tables/public/")
            .and_then(|name| name.strip_suffix(".sql"))
        else {
            out.push(format!(
                "{rel_dir}/{file}: a table file must be tables/public/<table>.sql"
            ));
            continue;
        };
        if let Some(text) = read_file(repo_root, rel_dir, file, &on_disk, out) {
            table_file_checks(rel_dir, file, table, &text, layout, out);
        }
        tables += 1;
    }
    if tables == 0 {
        out.push(format!("{rel_dir}/tables/public: declares no tables"));
    }
}

/// The checks only the relay's `schema/` directory has: forbidden objects, a
/// manifest of includes alone, and no table or index DDL outside
/// `tables/public/`.
fn relay_only_checks(
    repo_root: &Path,
    rel_dir: &str,
    manifest: &str,
    included: &[String],
    on_disk: &BTreeSet<String>,
    out: &mut Vec<String>,
) {
    for file in std::iter::once("schema.sql").chain(included.iter().map(String::as_str)) {
        if let Some(text) = read_file(repo_root, rel_dir, file, on_disk, out) {
            out.extend(
                desired_state_file_violations(file, &text)
                    .into_iter()
                    .map(|violation| format!("{violation} (docs/database.md Rules 1, 2 and 4)")),
            );
        }
    }

    // Table and index DDL must live in its table file, where SchemaBot
    // reads it. A merge conflict resolved by pasting DDL into the manifest,
    // or DDL in a sibling directory, would still build and pass CI.
    for line in strip_sql_comments(manifest).lines().map(str::trim) {
        if !(line.is_empty()
            || line.starts_with("\\i ")
            || line.to_ascii_uppercase().starts_with("CREATE EXTENSION "))
        {
            out.push(format!(
                "{rel_dir}/schema.sql: may only hold \\i includes and CREATE EXTENSION; \
                 put table DDL in tables/public/<table>.sql: {line:.80}"
            ));
        }
    }
    let non_table_files = std::iter::once("schema.sql").chain(
        included
            .iter()
            .map(String::as_str)
            .filter(|f| !f.starts_with("tables/public/")),
    );
    for file in non_table_files {
        let Some(text) = read_file(repo_root, rel_dir, file, on_disk, out) else {
            continue;
        };
        for statement in strip_sql_comments(&text).to_ascii_uppercase().split(';') {
            let tokens: Vec<_> = statement.split_whitespace().collect();
            if tokens.windows(2).any(|pair| {
                matches!(
                    pair,
                    ["CREATE" | "UNIQUE", "INDEX"] | ["DROP" | "ALTER", "TABLE" | "INDEX"]
                )
            }) {
                out.push(format!(
                    "{rel_dir}/{file}: may not create, alter or drop tables or indexes; \
                     change tables/public/<table>.sql instead"
                ));
            }
            let creates_table = tokens.iter().enumerate().any(|(i, token)| {
                *token == "CREATE"
                    && tokens[i + 1..].iter().find(|t| {
                        !matches!(**t, "UNLOGGED" | "TEMP" | "TEMPORARY" | "GLOBAL" | "LOCAL")
                    }) == Some(&"TABLE")
            });
            if creates_table
                && !(file.starts_with("partitions/")
                    && tokens.windows(2).any(|pair| pair == ["PARTITION", "OF"]))
            {
                out.push(format!(
                    "{rel_dir}/{file}: may not CREATE TABLE; only partitions/ may, and only \
                     PARTITION OF. Declare tables in tables/public/<table>.sql"
                ));
            }
        }
    }

    let tables_dir = format!("{rel_dir}/tables");
    match fs::read_dir(repo_root.join(&tables_dir)) {
        Ok(entries) => {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let path = entry.path();
                if !(path.is_dir() && path.file_name().is_some_and(|name| name == "public")) {
                    out.push(format!(
                        "{tables_dir}/{}: {tables_dir} may contain only the `public` namespace",
                        entry.file_name().to_string_lossy()
                    ));
                }
            }
        }
        Err(error) => out.push(format!("{tables_dir}: cannot read directory: {error}")),
    }
}

/// `file` is the table file for `table`: it creates exactly that table and
/// plain indexes on it. SchemaBot refuses `IF NOT EXISTS` and `CONCURRENTLY`.
/// A push gateway table file also may not declare a foreign key.
fn table_file_checks(
    rel_dir: &str,
    file: &str,
    table: &str,
    text: &str,
    layout: Layout,
    out: &mut Vec<String>,
) {
    let path = format!("{rel_dir}/{file}");
    // `relay_only_checks` already scans every relay schema file.
    if layout == Layout::PushGateway {
        for (line, construct) in forbidden_schema_objects(text) {
            out.push(format!("{path}:{line}: {construct}"));
        }
    }
    let mut creates = 0;
    for statement in strip_sql_comments(text)
        .split(';')
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
    {
        if let Some(rest) = statement.strip_prefix("CREATE TABLE ") {
            if !rest.starts_with(&format!("{table} ("))
                || (layout == Layout::Relay && rest.contains(" PARTITION OF "))
            {
                out.push(format!(
                    "{path}: may only create table {table}: {statement:.80}"
                ));
            }
            creates += 1;
            continue;
        }
        let Some(index) = statement
            .strip_prefix("CREATE INDEX ")
            .or_else(|| statement.strip_prefix("CREATE UNIQUE INDEX "))
        else {
            out.push(format!(
                "{path}: may only hold CREATE TABLE/INDEX: {statement:.80}"
            ));
            continue;
        };
        if index.starts_with("IF NOT EXISTS ") || index.starts_with("CONCURRENTLY ") {
            out.push(format!(
                "{path}: must use a plain CREATE INDEX (SchemaBot refuses IF NOT EXISTS and \
                 CONCURRENTLY): {statement:.80}"
            ));
        }
        if !index.contains(&format!(" ON {table} ")) {
            out.push(format!("{path}: may only index {table}: {statement:.80}"));
        }
    }
    if creates != 1 {
        out.push(format!("{path}: must create exactly one table"));
    }
}
