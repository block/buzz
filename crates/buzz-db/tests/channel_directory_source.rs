#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Pins the writers of `channel_directory` by source: only
//! `src/store/channel_directory.rs` writes the table.
//!
//! Every channel writer updates `channels` and then calls the owner's
//! `sync_channel`, which copies the channel row into the directory. A writer
//! that set directory columns from its own inputs could leave the copy
//! different from the channel. The scan is the scope lint's
//! (`buzz_scope_lint::source`): it follows `mod` declarations, skips test
//! code and reads every SQL literal, whatever its case or line breaks.

use std::path::{Path, PathBuf};

use buzz_scope_lint::source::{scan, SiteKind};

const TABLE: &str = "channel_directory";
const OWNER: &str = "src/store/channel_directory.rs";

/// Words that may sit between a write verb and the table name.
const NOISE: [&str; 4] = ["only", "table", "public", "if"];

/// True when `sql` writes [`TABLE`]: `INSERT INTO`, `UPDATE`, `DELETE FROM`,
/// `MERGE INTO`, `TRUNCATE` or `COPY`, in any case, over any whitespace, with
/// an optional schema or quotes, also inside a CTE.
fn writes_table(sql: &str) -> bool {
    let lowered = sql.to_ascii_lowercase();
    // Split on anything that cannot be part of a (quoted, qualified) name,
    // then trim each identifier part, so `"public"."channel_directory"` and
    // `public."channel_directory"` both end in the table name.
    let words: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .filter(|word| !word.is_empty())
        .collect();
    let bare = |word: &str| {
        word.rsplit('.')
            .next()
            .map(|part| part.trim_matches('"').to_owned())
    };
    let names_table = |after: usize| {
        words[after..]
            .iter()
            .find(|word| !NOISE.contains(&word.trim_matches('"')))
            .is_some_and(|word| bare(word).as_deref() == Some(TABLE))
    };
    words.iter().enumerate().any(|(at, word)| match *word {
        "insert" | "merge" => words.get(at + 1) == Some(&"into") && names_table(at + 2),
        "delete" => words.get(at + 1) == Some(&"from") && names_table(at + 2),
        "update" | "truncate" | "copy" => names_table(at + 1),
        _ => false,
    })
}

fn crate_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(name)
}

/// Every place outside the owner whose SQL writes the table.
fn offenders(lib: &Path) -> Vec<String> {
    let root = lib
        .parent()
        .and_then(Path::parent)
        .expect("lib.rs sits in <crate>/src");
    let scanned = scan(lib);
    let mut problems = scanned.errors.clone();
    for site in &scanned.sites {
        let SiteKind::Sql(sql) = &site.kind else {
            continue;
        };
        let file = site
            .file
            .strip_prefix(root)
            .unwrap_or(&site.file)
            .to_string_lossy()
            .replace('\\', "/");
        if file != OWNER && writes_table(sql) {
            problems.push(format!(
                "{file}:{} writes {TABLE}; only {OWNER} may, through sync_channel",
                site.line
            ));
        }
    }
    problems
}

#[test]
fn only_the_channel_directory_module_writes_the_table() {
    for name in ["buzz-db", "buzz-relay"] {
        let problems = offenders(&crate_dir(name).join("src/lib.rs"));
        assert!(problems.is_empty(), "{name}: {problems:#?}");
    }
}

#[test]
fn the_owner_does_write_the_table() {
    // The guard must see the owner's own statement, or it sees nothing.
    let scanned = scan(&crate_dir("buzz-db").join("src/lib.rs"));
    let owner_writes = scanned
        .sites
        .iter()
        .filter(|site| site.file.ends_with(OWNER))
        .filter(|site| matches!(&site.kind, SiteKind::Sql(sql) if writes_table(sql)))
        .count();
    assert_eq!(owner_writes, 1, "found {owner_writes} writes in {OWNER}");
}

#[test]
fn statements_are_recognised_in_any_spelling() {
    for sql in [
        "INSERT INTO channel_directory (a) VALUES ($1)",
        "insert\n   into public.channel_directory(a) values ($1)",
        "UPDATE ONLY \"channel_directory\" SET a = 1",
        "UPDATE \"public\".\"channel_directory\" SET a = 1",
        "INSERT INTO \"public\".\"channel_directory\" (a) VALUES ($1)",
        "DELETE FROM public.\"channel_directory\" WHERE a = 1",
        "WITH d AS (DELETE FROM channel_directory RETURNING 1) SELECT 1",
        "TRUNCATE TABLE channel_directory",
        "MERGE INTO channel_directory USING x ON true WHEN MATCHED THEN DELETE",
    ] {
        assert!(writes_table(sql), "{sql}");
    }
    for sql in [
        "SELECT * FROM channel_directory",
        "INSERT INTO channels (a) SELECT a FROM channel_directory",
        "UPDATE channels SET name = 'channel_directory'",
        "UPDATE \"public\".\"channel_directory_archive\" SET a = 1",
        "INSERT INTO \"public\".\"my_channel_directory\" (a) VALUES ($1)",
    ] {
        assert!(!writes_table(sql), "{sql}");
    }
}
