#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Pins which store code may name a table that lives on the control plane.
//!
//! A moved table has one owner file. Any other production file that names it
//! is tenant code reaching into the control plane. The files that still do are
//! listed in `CROSS_STORE`, so the list can only shrink. Each entry is a
//! cross-store write or read that has to become idempotent steps before the
//! control plane can sit in its own database.

use std::fs;
use std::path::{Path, PathBuf};

/// A control-plane table, its owner file, and the other production files that
/// still name it.
struct Moved {
    table: &'static str,
    owner: &'static str,
    cross_store: &'static [&'static str],
}

const MOVED: &[Moved] = &[
    Moved {
        table: "relay_operators",
        owner: "src/store/relay_operators.rs",
        // User deletion removes the operator row in the same transaction as
        // the user's tenant rows.
        cross_store: &[
            "src/store/user_deletion/account_batches/mod.rs",
            "src/store/user_deletion/account_batches/operations.rs",
        ],
    },
    Moved {
        table: "relay_operator_audit",
        owner: "src/store/relay_operators.rs",
        cross_store: &[],
    },
];

/// Files that name tables without querying them: the module list and
/// re-exports, the `ControlPlane` rustdoc, and the migration tests' catalog
/// of schema objects.
const NOT_QUERIES: &[&str] = &[
    "src/lib.rs",
    "src/store/mod.rs",
    "src/runtime/control_plane.rs",
    "src/runtime/migration.rs",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Test code seeds and inspects tables directly; only production code counts.
fn is_test_file(relative: &str) -> bool {
    relative
        .split('/')
        .any(|part| part.contains("tests") || part.contains("test_support"))
}

/// True when `table` appears in `source` as a whole identifier.
fn names_table(source: &str, table: &str) -> bool {
    source.match_indices(table).any(|(at, _)| {
        let before = source[..at].chars().next_back();
        let after = source[at + table.len()..].chars().next();
        let part_of_name = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        !part_of_name(before) && !part_of_name(after)
    })
}

fn production_source(path: &Path) -> String {
    let text = fs::read_to_string(path).expect("read source file");
    // An inline test module (`#[cfg(test)] mod x {`) follows the production
    // code in this crate. A `mod x;` declaration does not end it.
    let mut production = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim() == "#[cfg(test)]"
            && lines
                .peek()
                .is_some_and(|next| next.trim_end().ends_with('{'))
        {
            break;
        }
        production.push_str(line);
        production.push('\n');
    }
    production
}

#[test]
fn only_the_owner_and_listed_cross_store_files_name_a_moved_table() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);

    for moved in MOVED {
        let mut found = Vec::new();
        for path in &files {
            let relative = path
                .strip_prefix(root)
                .expect("under crate root")
                .to_string_lossy()
                .replace('\\', "/");
            if is_test_file(&relative) || NOT_QUERIES.contains(&relative.as_str()) {
                continue;
            }
            if names_table(&production_source(path), moved.table) {
                found.push(relative);
            }
        }
        found.sort();

        let mut expected: Vec<String> = std::iter::once(moved.owner)
            .chain(moved.cross_store.iter().copied())
            .map(str::to_owned)
            .collect();
        expected.sort();

        assert_eq!(
            found, expected,
            "`{}` is a control-plane table: add tenant code only through \
             `ControlPlane`, and drop an entry from CROSS_STORE when its \
             write is split",
            moved.table
        );
    }
}

#[test]
fn the_table_name_matcher_reads_whole_identifiers() {
    assert!(names_table(
        "DELETE FROM relay_operators WHERE",
        "relay_operators"
    ));
    assert!(names_table("\"relay_operators\" =>", "relay_operators"));
    assert!(!names_table("list_relay_operators(", "relay_operators"));
    assert!(!names_table("relay_operators_audit", "relay_operators"));
}
