#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Pins the shard boundary of `user_mentions` by source: only
//! `src/store/user_mentions.rs` writes the table.
//!
//! The event transaction and the removal paths are keyed by a channel (or the
//! community), and a row of this table is keyed by a user. Those paths queue
//! outbox items; the worker writes the row in that user's own transaction. A
//! statement that writes the table anywhere else would put a user's key in
//! another shard key's transaction.
//!
//! The scan is the one the scope lint uses (`buzz_scope_lint::source`). It
//! follows `mod` declarations, skips test code, and reads every SQL string
//! literal, `concat!` text and `include_str!` file, whatever its case or line
//! breaks. The deletion catalog names the table as a plain string, which is
//! not SQL, so it is not a write.

use std::path::{Path, PathBuf};

use buzz_scope_lint::source::{scan, SiteKind};

const TABLE: &str = "user_mentions";
const OWNER: &str = "src/store/user_mentions.rs";

/// Words that may sit between a write verb and the table name.
const NOISE: [&str; 4] = ["only", "table", "public", "if"];

/// True when `sql` writes [`TABLE`]: `INSERT INTO`, `UPDATE`, `DELETE FROM`,
/// `MERGE INTO`, `TRUNCATE` or `COPY`, in any case, over any whitespace, with
/// an optional schema or quotes, also inside a CTE.
fn writes_table(sql: &str) -> bool {
    let lowered = sql.to_ascii_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .filter(|word| !word.is_empty())
        .collect();
    let names_table = |after: usize| {
        words[after..]
            .iter()
            .find(|word| !NOISE.contains(word))
            .is_some_and(|word| word.trim_matches('"').rsplit('.').next() == Some(TABLE))
    };
    words.iter().enumerate().any(|(at, word)| match *word {
        "insert" => words.get(at + 1) == Some(&"into") && names_table(at + 2),
        "delete" => words.get(at + 1) == Some(&"from") && names_table(at + 2),
        "merge" => words.get(at + 1) == Some(&"into") && names_table(at + 2),
        "update" | "truncate" | "copy" => names_table(at + 1),
        _ => false,
    })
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
                "{file}:{} writes {TABLE}; only {OWNER} may, in a user's own transaction",
                site.line
            ));
        }
    }
    problems
}

fn crate_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(name)
}

#[test]
fn only_the_user_mentions_module_writes_the_table() {
    for name in ["buzz-db", "buzz-relay"] {
        let lib = crate_dir(name).join("src/lib.rs");
        let problems = offenders(&lib);
        assert!(problems.is_empty(), "{name}: {problems:#?}");
    }
}

#[test]
fn the_owner_does_write_the_table() {
    // The guard must see the owner's own statements, or it sees nothing.
    let scanned = scan(&crate_dir("buzz-db").join("src/lib.rs"));
    let owner_writes = scanned
        .sites
        .iter()
        .filter(|site| site.file.ends_with(OWNER))
        .filter(|site| matches!(&site.kind, SiteKind::Sql(sql) if writes_table(sql)))
        .count();
    assert!(owner_writes >= 3, "found {owner_writes} writes in {OWNER}");
}

#[test]
fn statements_are_recognised_in_any_spelling() {
    for sql in [
        "INSERT INTO user_mentions (a) VALUES ($1)",
        "insert into\n    user_mentions (a)\n    values ($1)",
        "insert  into public.user_mentions(a) values ($1)",
        "insert into \"user_mentions\" (a) values ($1)",
        "UPDATE user_mentions SET channel_id = $1",
        "update\tonly user_mentions set channel_id = $1",
        "delete from user_mentions where a = $1",
        "WITH gone AS (DELETE FROM user_mentions RETURNING 1) SELECT * FROM gone",
        "merge into user_mentions using x on true when matched then delete",
        "truncate table user_mentions",
    ] {
        assert!(writes_table(sql), "{sql}");
    }
    for sql in [
        "SELECT * FROM user_mentions WHERE pubkey_hex = $1",
        "SELECT count(*) FROM user_mentions",
        "insert into user_mentions_archive (a) values ($1)",
        "delete from event_mentions where a = $1",
        "update events set a = 1 where b in (select event_id from user_mentions)",
    ] {
        assert!(!writes_table(sql), "{sql}");
    }
}

/// A scratch crate under the temp dir, removed on drop.
struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "user-mentions-source-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, text).expect("write fixture");
        }
        Self(root)
    }

    fn offenders(&self) -> Vec<String> {
        offenders(&self.0.join("src/lib.rs"))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sql_in_an_included_file_is_found() {
    let fixture = Fixture::new(
        "include",
        &[
            (
                "src/lib.rs",
                "mod other;\n#[allow(dead_code)]\nfn f() { let _ = sqlx::query(include_str!(\"w.sql\")); }\n",
            ),
            ("src/w.sql", "INSERT INTO user_mentions (a) VALUES ($1)\n"),
            ("src/other.rs", "pub fn g() {}\n"),
        ],
    );
    let found = fixture.offenders();
    assert_eq!(found.len(), 1, "{found:?}");
    // The statement is reported where the file is included.
    assert!(found[0].contains("src/lib.rs:3"), "{found:?}");
}

#[test]
fn a_multiline_lowercase_statement_is_found() {
    let fixture = Fixture::new(
        "lowercase",
        &[(
            "src/lib.rs",
            "mod other;\n",
        ),
        (
            "src/other.rs",
            "pub fn f() {\n    let _ = sqlx::query(\n        \"delete\\n         from user_mentions\\n         where a = $1\",\n    );\n}\n",
        )],
    );
    let found = fixture.offenders();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("src/other.rs"), "{found:?}");
}

#[test]
fn reads_the_owner_and_catalog_names_are_not_writes() {
    let fixture = Fixture::new(
        "clean",
        &[
            ("src/lib.rs", "mod store;\npub const CATALOG: &[&str] = &[\"user_mentions\"];\n"),
            ("src/store.rs", "pub mod user_mentions;\npub fn r() { let _ = sqlx::query(\"SELECT 1 FROM user_mentions\"); }\n"),
            (
                "src/store/user_mentions.rs",
                "pub fn w() { let _ = sqlx::query(\"INSERT INTO user_mentions (a) VALUES ($1)\"); }\n",
            ),
        ],
    );
    assert_eq!(fixture.offenders(), Vec::<String>::new());
}
