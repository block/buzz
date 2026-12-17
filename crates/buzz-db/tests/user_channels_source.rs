#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Pins the writers of the per-user channel index by source.
//!
//! Only `src/store/user_channels.rs` writes `user_channels`: a row belongs to a
//! user key and is written in that user's own transaction. And every statement
//! that writes `channel_members` either queues the index's work in the same
//! transaction or is listed here with the reason it need not. A new writer
//! fails the inventory until someone decides which it is.
//!
//! The scan is the one the scope lint uses (`buzz_scope_lint::source`): it
//! follows `mod` declarations, skips test code and reads every SQL string.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use buzz_scope_lint::source::{scan, SiteKind};

const OWNER: &str = "src/store/user_channels.rs";

/// Words that may sit between a write verb and the table name.
const NOISE: [&str; 4] = ["only", "table", "public", "if"];

/// True when `sql` writes `table`: `INSERT INTO`, `UPDATE`, `DELETE FROM`,
/// `MERGE INTO`, `TRUNCATE` or `COPY`, in any case, also inside a CTE.
fn writes_table(sql: &str, table: &str) -> bool {
    let lowered = sql.to_ascii_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '"'))
        .filter(|word| !word.is_empty())
        .collect();
    let names_table = |after: usize| {
        words[after..]
            .iter()
            .find(|word| !NOISE.contains(word))
            .is_some_and(|word| word.trim_matches('"').rsplit('.').next() == Some(table))
    };
    words.iter().enumerate().any(|(at, word)| match *word {
        "insert" | "delete" | "merge" => {
            words
                .get(at + 1)
                .is_some_and(|w| ["into", "from"].contains(w))
                && names_table(at + 2)
        }
        "update" | "truncate" | "copy" => names_table(at + 1),
        _ => false,
    })
}

/// The files (relative to the crate) with a statement that writes `table`,
/// each with its number of statements.
fn writers(lib: &Path, table: &str) -> BTreeMap<String, usize> {
    let root = lib.parent().and_then(Path::parent).expect("src/lib.rs");
    let scanned = scan(lib);
    assert!(scanned.errors.is_empty(), "{:#?}", scanned.errors);
    let mut found = BTreeMap::new();
    for site in &scanned.sites {
        let SiteKind::Sql(sql) = &site.kind else {
            continue;
        };
        if writes_table(sql, table) {
            let file = site.file.strip_prefix(root).unwrap_or(&site.file);
            *found
                .entry(file.to_string_lossy().replace('\\', "/"))
                .or_default() += 1;
        }
    }
    found
}

fn lib(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(name)
        .join("src/lib.rs")
}

#[test]
fn only_the_user_channels_module_writes_the_table() {
    assert_eq!(
        writers(&lib("buzz-db"), "user_channels")
            .keys()
            .collect::<Vec<_>>(),
        [OWNER]
    );
    assert!(writers(&lib("buzz-relay"), "user_channels").is_empty());
}

/// Every production statement that writes `channel_members`, by file. Each one
/// that changes whether a user is an active member, or the role they hold,
/// calls `user_channels::stage` for the same pubkeys in the same transaction;
/// the rest touch columns the index does not copy.
#[test]
fn every_membership_writer_is_accounted_for() {
    let expected: BTreeMap<String, usize> = [
        // create_channel and the initial owner and members: staged.
        ("src/store/channel.rs", 3),
        // auto membership, put_members_on, remove_member_on and the Solo
        // role change: staged.
        ("src/store/channel_members.rs", 4),
        // A new DM and DM growth: staged. Hide, unhide and re-open change
        // `hidden_at`, which the index does not copy.
        ("src/store/dm.rs", 6),
        // The two kick paths: staged.
        ("src/store/relay_admin_actions.rs", 2),
        // The account batch deletes the row and stages; the operations table
        // clears `invited_by` and `removed_by`, which the index does not copy.
        ("src/store/user_deletion/account_batches/memberships.rs", 1),
        ("src/store/user_deletion/account_batches/operations.rs", 2),
    ]
    .into_iter()
    .map(|(file, count)| (file.to_owned(), count))
    .collect();
    assert_eq!(writers(&lib("buzz-db"), "channel_members"), expected);
    assert!(writers(&lib("buzz-relay"), "channel_members").is_empty());
}

#[test]
fn statements_are_recognised_in_any_spelling() {
    for sql in [
        "INSERT INTO channel_members (a) VALUES ($1)",
        "insert into\n    channel_members (a)\n    values ($1)",
        "UPDATE channel_members SET role = $1",
        "update\tonly channel_members set role = $1",
        "WITH gone AS (DELETE FROM channel_members RETURNING 1) SELECT * FROM gone",
    ] {
        assert!(writes_table(sql, "channel_members"), "{sql}");
    }
    for sql in [
        "SELECT * FROM channel_members WHERE pubkey = $1",
        "insert into channel_members_archive (a) values ($1)",
        "update events set a = 1 where b in (select 1 from channel_members)",
    ] {
        assert!(!writes_table(sql, "channel_members"), "{sql}");
    }
}
