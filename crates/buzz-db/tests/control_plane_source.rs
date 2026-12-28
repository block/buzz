#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Pins which store code may name a table that lives on the control plane.
//!
//! A moved table has one owner file. Any other production code that names it
//! is tenant code reaching into the control plane. The scan is the one the
//! scope lint uses (`buzz_scope_lint::source`): it follows `mod` declarations,
//! skips test code, and reads every string literal, `concat!` text and
//! `include_str!` file, so SQL kept in its own file is found too. It also
//! reads path segments and `use` names, so calling the owner module directly
//! (`crate::store::relay_operators::...`) is found.
//!
//! The places that still reach a moved table are listed in `EXCEPTIONS`, each
//! pinned to one function or const and to an exact number of references. A
//! reference in any other place, or one more in a listed place, fails the
//! test; so does a listed reference that went away, so the list can only
//! shrink. Each entry is a cross-store call that has to become idempotent
//! steps before the control plane can sit in its own database.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use buzz_scope_lint::source::scan;

/// A place that names a moved table: the file, the function or const it is
/// in (empty for module level), and how many references it holds.
struct Exception {
    file: &'static str,
    item: &'static str,
    references: usize,
}

/// A control-plane table, its owner file, and the places outside the owner
/// that still name it.
struct Moved {
    table: &'static str,
    owner: &'static str,
    exceptions: &'static [Exception],
}

const MOVED: &[Moved] = &[
    Moved {
        table: "relay_operators",
        owner: "src/store/relay_operators.rs",
        exceptions: &[
            // The module is re-exported from the crate root.
            Exception {
                file: "src/lib.rs",
                item: "",
                references: 1,
            },
            // Removing an operator key runs through the deployment-global
            // account batches: `run_global_account_batches` passes
            // `community: None` and an explicit audit actor, and nothing in
            // the tenant batches selects this table. That path is separate
            // from the tenant deletes. Inside it, `run_batches` takes the
            // roster lock and `mutate` calls the audited removal helper, all
            // in the transaction of that one global batch. It is still a
            // tenant-store file reaching a control-plane table, so a later
            // slice moves it onto `ControlPlane`.
            //
            // `run_batches`: the table name test, and the roster lock call.
            Exception {
                file: "src/store/user_deletion/account_batches/mod.rs",
                item: "run_batches",
                references: 2,
            },
            // `mutate`: the table name test, and the removal helper call.
            Exception {
                file: "src/store/user_deletion/account_batches/mod.rs",
                item: "mutate",
                references: 2,
            },
            // The key column and cursor for the global selector.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "pagination",
                references: 1,
            },
            // The global selector itself.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "GLOBAL_OPERATIONS",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "relay_operator_audit",
        owner: "src/store/relay_operators.rs",
        exceptions: &[
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "operator_listener_pubkeys",
        owner: "src/store/operator_listener.rs",
        exceptions: &[
            // User deletion removes the registrations a deleted account made or
            // is the target of. It runs as a deployment-global account batch
            // (`GlobalCommand`), like the operator roster removal above.
            //
            // The key column and cursor for the batch selector.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "pagination",
                references: 1,
            },
            // The batch delete itself.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "GLOBAL_OPERATIONS",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "operator_listener_outbox",
        owner: "src/store/operator_listener.rs",
        exceptions: &[
            // The community-deletion catalog lists the table as one it does not
            // purge. It runs no SQL.
            Exception {
                file: "src/store/deletion.rs",
                item: "EXCLUDED_SCOPED_TABLES",
                references: 1,
            },
            // User deletion deletes and scrubs the delivery rows of a deleted
            // account, one batch family per deletion command. Each runs in the
            // tenant transaction of that batch, so these are cross-store writes.
            //
            // Account batches: the key column and cursor, and the batch delete.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "pagination",
                references: 1,
            },
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "OPERATIONS",
                references: 1,
            },
            // Content batches: the selector, the grouped checks, the owned-row
            // plan and the event rows.
            Exception {
                file: "src/store/user_deletion/content_batches/execute.rs",
                item: "SELECTIONS",
                references: 1,
            },
            Exception {
                file: "src/store/user_deletion/content_batches/grouped.rs",
                item: "active",
                references: 1,
            },
            Exception {
                file: "src/store/user_deletion/content_batches/grouped.rs",
                item: "children",
                references: 1,
            },
            Exception {
                file: "src/store/user_deletion/content_batches/grouped.rs",
                item: "remains",
                references: 1,
            },
            Exception {
                file: "src/store/user_deletion/content_batches/owned.rs",
                item: "plan",
                references: 2,
            },
            Exception {
                file: "src/store/user_deletion/content_batches/rows.rs",
                item: "event_rows",
                references: 1,
            },
            // Profile batches: the child table list.
            Exception {
                file: "src/store/user_deletion/profile_batches/rows.rs",
                item: "CHILDREN",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    // Not a table: the owner module's own name. Tenant code that calls the
    // module by path (`crate::operator_listener::...`) reaches the two tables
    // above without naming them, so this entry pins those calls too.
    // An import hides calls from this count, so `HELPERS` checks the enqueue
    // helper's calls separately.
    Moved {
        table: "operator_listener",
        owner: "src/store/operator_listener.rs",
        exceptions: &[
            // The module is re-exported from the crate root.
            Exception {
                file: "src/lib.rs",
                item: "",
                references: 1,
            },
            // The known cross-scope write: an event insert enqueues its mention
            // deliveries in the same tenant transaction as the event, so a
            // delivery is never lost or sent for a rolled-back event. The two
            // event writers that call it are listed here. Moving the enqueue
            // out of the tenant transaction means splitting it into idempotent
            // steps.
            Exception {
                file: "src/store/event.rs",
                item: "insert_event_in_transaction",
                references: 1,
            },
            Exception {
                file: "src/store/event.rs",
                item: "insert_event_with_thread_metadata_tx",
                references: 1,
            },
            // The push path reuses the module's `DeliveryAdmission` type to
            // decide whether an author may reach a target. It names no table.
            Exception {
                file: "src/store/push.rs",
                item: "author_admitted",
                references: 1,
            },
            Exception {
                file: "src/store/push.rs",
                item: "push_author_admitted",
                references: 1,
            },
        ],
    },
    Moved {
        table: "storage_accounting_snapshots",
        owner: "src/store/storage_accounting.rs",
        exceptions: &[
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "storage_taxonomy_sweeps",
        owner: "src/store/storage_accounting.rs",
        exceptions: &[
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "nip_fi_command_replays",
        owner: "src/store/nip_fi_disconnect.rs",
        exceptions: &[
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "nip_fi_disconnects",
        owner: "src/store/nip_fi_disconnect.rs",
        exceptions: &[
            // A tenant read of the disconnect record: the scheduled-send sweep predicate
            // asks whether a disconnect fenced a schedule. It is a read, and it runs
            // under the per-target shared lock the owner module exports.
            Exception {
                file: "src/store/scheduled_send.rs",
                item: "latest_disconnect_recorded",
                references: 1,
            },
            // The next four are reads of the disconnect record that build the query
            // with `concat!` from a literal and the fence macro. The scan counts the
            // literal, so each site is pinned: a fifth, or one fewer, fails.
            //
            // The check that a disconnect fences a scheduled send's admission.
            Exception {
                file: "src/store/scheduled_send.rs",
                item: "is_admission_fenced",
                references: 1,
            },
            // The sweep that cancels pending sends a disconnect fenced.
            Exception {
                file: "src/store/scheduled_send.rs",
                item: "cancel_disconnected_schedules",
                references: 1,
            },
            // Grant admission reads which grants a disconnect already covers, after it
            // takes the shared locks.
            Exception {
                file: "src/store/agent_grant/admission.rs",
                item: "lock_and_find_disabled",
                references: 1,
            },
            // The grant sweep finds the grants a disconnect covers, across communities.
            Exception {
                file: "src/store/agent_grant/admission.rs",
                item: "disable_disconnected_grants",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    // Not a table: the owner module's own name. Tenant code that calls the lock
    // helpers or the fence macro serializes with the disconnect claim without
    // naming the tables, so this entry pins those calls too.
    Moved {
        table: "nip_fi_disconnect",
        owner: "src/store/nip_fi_disconnect.rs",
        exceptions: &[
            // The module is re-exported from the crate root, and its public types are
            // re-exported by name.
            Exception {
                file: "src/lib.rs",
                item: "",
                references: 2,
            },
            // Grant admission takes the shared per-target lock before it admits, so a
            // concurrent disconnect claim waits for it. It names no table. `HELPERS`
            // checks that this is exactly one qualified call.
            Exception {
                file: "src/store/agent_grant/admission.rs",
                item: "lock_and_find_disabled",
                references: 1,
            },
            // Scheduled-send release imports the fence macro and the clock helper.
            Exception {
                file: "src/store/scheduled_send.rs",
                item: "",
                references: 1,
            },
            // Scheduled-send release takes the same shared lock, one qualified call
            // that `HELPERS` checks.
            Exception {
                file: "src/store/scheduled_send.rs",
                item: "mark_schedule_sent_in_transaction",
                references: 1,
            },
            // Channel import takes the same shared lock before it admits a
            // NIP-FI session, one qualified call that `HELPERS` checks.
            Exception {
                file: "src/store/channel_import.rs",
                item: "enforce_nip_fi_in_transaction",
                references: 1,
            },
        ],
    },
    Moved {
        table: "community_nip_fi_issuers",
        owner: "src/store/nip_fi_binding.rs",
        exceptions: &[
            // The policy receipt read joins the bound issuers to report whether the
            // receipt is still pending.
            Exception {
                file: "src/store/community_auth.rs",
                item: "RECEIPT",
                references: 1,
            },
            // The known cross-scope write: a policy change checks the bound issuer, updates
            // the community row and writes its receipt in one tenant transaction under
            // the deletion lock, the host lease and the owner row locks. Splitting it
            // means idempotent steps.
            Exception {
                file: "src/store/community_auth.rs",
                item: "set_community_nip_fi_policy",
                references: 1,
            },
            // The community-deletion catalog names the table in its expected and purge
            // lists. It deletes the community's rows in the deletion transaction.
            Exception {
                file: "src/store/deletion.rs",
                item: "EXPECTED_SCOPED_TABLES",
                references: 1,
            },
            Exception {
                file: "src/store/deletion.rs",
                item: "PURGE_SCOPED_TABLES",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    Moved {
        table: "community_auth_upgrades",
        owner: "src/store/community_auth.rs",
        exceptions: &[
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
    // Only the fleet-keyed state steps are on `ControlPlane`. The steps that
    // write an action with moderation, membership or event rows in one
    // transaction are in the owner file on `Db` (see the owner's `impl Db`).
    Moved {
        table: "relay_admin_actions",
        owner: "src/store/relay_admin_actions.rs",
        exceptions: &[
            // The module is re-exported from the crate root.
            Exception {
                file: "src/lib.rs",
                item: "",
                references: 1,
            },
            // The admin report DTO is built from the action record type.
            Exception {
                file: "src/store/admin_moderation.rs",
                item: "from_record",
                references: 1,
            },
            // The operator report detail read joins the report's active action. It is a
            // cross-community read.
            Exception {
                file: "src/store/admin_moderation.rs",
                item: "get_report",
                references: 1,
            },
            // The community-deletion catalog lists the action table and purges it with
            // the community's other rows.
            Exception {
                file: "src/store/deletion.rs",
                item: "RELAY_ADMIN_TABLES",
                references: 2,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 2,
            },
        ],
    },
    Moved {
        table: "product_feedback",
        owner: "src/store/product_feedback.rs",
        exceptions: &[
            // The module is re-exported from the crate root.
            Exception {
                file: "src/lib.rs",
                item: "",
                references: 1,
            },
            // The operator feedback list joins the community host for display.
            Exception {
                file: "src/store/admin_moderation.rs",
                item: "list_feedback",
                references: 1,
            },
            // The operator feedback read joins the community host for display.
            Exception {
                file: "src/store/admin_moderation.rs",
                item: "get_feedback",
                references: 1,
            },
            // The community-deletion catalog lists the table as not purged by community
            // id, and clears its provenance column instead.
            Exception {
                file: "src/store/deletion.rs",
                item: "EXCLUDED_SCOPED_TABLES",
                references: 1,
            },
            Exception {
                file: "src/store/deletion.rs",
                item: "PROVENANCE_TABLES",
                references: 1,
            },
            // User deletion deletes and scrubs the feedback a deleted account submitted,
            // as a deployment-global account batch (`GlobalCommand`) and a tenant
            // account batch.
            //
            // The key column and cursor for the batch selector.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "pagination",
                references: 1,
            },
            // The global batch delete.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "GLOBAL_OPERATIONS",
                references: 1,
            },
            // The tenant batch scrub.
            Exception {
                file: "src/store/user_deletion/account_batches/operations.rs",
                item: "OPERATIONS",
                references: 1,
            },
            // The user-deletion table registry names every table to record
            // its deletion policy. It runs no SQL.
            Exception {
                file: "src/store/user_deletion/table_registry.rs",
                item: "TABLE_POLICIES",
                references: 1,
            },
        ],
    },
];

/// Every place outside the owner that names a moved table, as problems:
/// places that are not listed, and listed places with a different count.
fn problems(lib: &Path, moved: &[Moved]) -> Vec<String> {
    let root = lib
        .parent()
        .and_then(Path::parent)
        .expect("lib.rs sits in <crate>/src");
    let scanned = scan(lib);
    let mut problems = scanned.errors.clone();

    for moved in moved {
        let mut found: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        for mention in &scanned.mentions {
            if !mention.names(moved.table) {
                continue;
            }
            let file = mention
                .file
                .strip_prefix(root)
                .unwrap_or(&mention.file)
                .to_string_lossy()
                .replace('\\', "/");
            if file == moved.owner {
                continue;
            }
            found
                .entry((file, mention.item.clone()))
                .or_default()
                .push(mention.line);
        }

        for ((file, item), lines) in &found {
            let allowed = moved
                .exceptions
                .iter()
                .find(|e| e.file == file && e.item == item)
                .map(|e| e.references);
            if allowed != Some(lines.len()) {
                problems.push(format!(
                    "`{}` is a control-plane table: {file} `{item}` names it {} time(s) at \
                     line(s) {lines:?}, {} allowed. Use `ControlPlane`; do not add references \
                     to a store file.",
                    moved.table,
                    lines.len(),
                    allowed.unwrap_or(0),
                ));
            }
        }
        for exception in moved.exceptions {
            let listed =
                found.contains_key(&(exception.file.to_owned(), exception.item.to_owned()));
            if !listed {
                problems.push(format!(
                    "`{}` no longer appears in {} `{}`: drop the exception",
                    moved.table, exception.file, exception.item
                ));
            }
        }
    }
    problems
}

#[test]
fn only_the_owner_and_listed_places_name_a_moved_table() {
    let lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    let problems = problems(&lib, MOVED);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A helper that tenant code calls to write a control-plane table inside its
/// own transaction, and the only functions allowed to call it.
///
/// The module-name entry in `MOVED` counts mentions of `operator_listener`,
/// but an import hides calls from it: after
/// `use crate::operator_listener::enqueue_mentions_in_transaction;` the calls
/// are single-segment paths the scan does not record, and the import alone
/// counts once, so it passes with both calls deleted. This check counts the
/// helper's own name instead and tells imports from calls.
struct Helper {
    name: &'static str,
    owner: &'static str,
    /// Each writer must make exactly one qualified call.
    writers: &'static [(&'static str, &'static str)],
}

const HELPERS: &[Helper] = &[
    Helper {
        name: "enqueue_mentions_in_transaction",
        owner: "src/store/operator_listener.rs",
        writers: &[
            ("src/store/event.rs", "insert_event_in_transaction"),
            ("src/store/event.rs", "insert_event_with_thread_metadata_tx"),
        ],
    },
    Helper {
        name: "lock_nip_fi_targets_shared",
        owner: "src/store/nip_fi_disconnect.rs",
        writers: &[
            (
                "src/store/agent_grant/admission.rs",
                "lock_and_find_disabled",
            ),
            (
                "src/store/scheduled_send.rs",
                "mark_schedule_sent_in_transaction",
            ),
            (
                "src/store/channel_import.rs",
                "enforce_nip_fi_in_transaction",
            ),
        ],
    },
];

/// Problems with how code outside the owner reaches a helper: any import of
/// it, a path to it used as a value (not called), a call from a function that
/// is not a listed writer, and a listed writer without exactly one qualified
/// call.
///
/// The scan records a path to the helper whether it is called or not, so
/// `let _ = crate::store::owner::helper;` mentions it once and takes no lock.
/// Calls are therefore counted from the scan's own list of callees, and any
/// mention outside the owner with no matching call is a value use. A helper
/// bound to a local and called through it has no qualified call, so the
/// writer fails as no longer calling it.
fn helper_problems(lib: &Path, helpers: &[Helper]) -> Vec<String> {
    let root = lib
        .parent()
        .and_then(Path::parent)
        .expect("lib.rs sits in <crate>/src");
    let scanned = scan(lib);
    let mut problems = scanned.errors.clone();
    for helper in helpers {
        let relative = |mention: &buzz_scope_lint::source::Mention| {
            mention
                .file
                .strip_prefix(root)
                .unwrap_or(&mention.file)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let mut calls: BTreeMap<(String, String), usize> = BTreeMap::new();
        for call in &scanned.calls {
            if !call.names(helper.name) {
                continue;
            }
            let file = relative(call);
            if file != helper.owner {
                *calls.entry((file, call.item.clone())).or_default() += 1;
            }
        }
        let mut mentioned: BTreeMap<(String, String), usize> = BTreeMap::new();
        for mention in &scanned.mentions {
            if !mention.names(helper.name) {
                continue;
            }
            let file = relative(mention);
            if file == helper.owner {
                continue;
            }
            if mention.import {
                problems.push(format!(
                    "`{}` is imported in {file} line {}: call it by its qualified path from a \
                     listed writer, so the guard can count the calls.",
                    helper.name, mention.line
                ));
                continue;
            }
            *mentioned.entry((file, mention.item.clone())).or_default() += 1;
        }
        for ((file, item), named) in &mentioned {
            let called = calls
                .get(&(file.clone(), item.clone()))
                .copied()
                .unwrap_or(0);
            if *named != called {
                problems.push(format!(
                    "`{}` is used as a value in {file} `{item}` ({} path(s) named, {called} \
                     called): call it by its qualified path, so the guard can count the lock.",
                    helper.name, named
                ));
            }
        }
        for ((file, item), count) in &calls {
            let listed = helper.writers.iter().any(|(f, i)| f == file && i == item);
            if !listed {
                problems.push(format!(
                    "`{}` is called in {file} `{item}`, which is not a listed writer.",
                    helper.name
                ));
            } else if *count != 1 {
                problems.push(format!(
                    "`{}` is named {count} time(s) in {file} `{item}`, exactly 1 qualified call \
                     is allowed.",
                    helper.name
                ));
            }
        }
        for (file, item) in helper.writers {
            if !calls.contains_key(&((*file).to_owned(), (*item).to_owned())) {
                problems.push(format!(
                    "`{}` is no longer called in {file} `{item}`: drop the writer.",
                    helper.name
                ));
            }
        }
    }
    problems
}

#[test]
fn only_the_listed_writers_call_the_enqueue_helper_once_by_qualified_path() {
    let lib = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs");
    let problems = helper_problems(&lib, HELPERS);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A small crate on disk, scanned from `src/lib.rs`.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "control-plane-source-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            fs::write(path, text).expect("write fixture");
        }
        Self(root)
    }

    fn problems(&self, moved: &[Moved]) -> Vec<String> {
        problems(&self.0.join("src/lib.rs"), moved)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const FIXTURE_MOVED: &[Moved] = &[Moved {
    table: "moved_table",
    owner: "src/store/owner.rs",
    exceptions: &[Exception {
        file: "src/store/allowed.rs",
        item: "allowed",
        references: 1,
    }],
}];

const LIB: &str = "mod store;\n";
const STORE: &str = "mod owner;\nmod allowed;\nmod added;\n";
const OWNER: &str = "pub fn own() -> &'static str { \"DELETE FROM moved_table\" }\n";
const ALLOWED: &str =
    "pub fn allowed() -> &'static str { \"DELETE FROM moved_table WHERE a = $1\" }\n";

#[test]
fn the_fixture_with_only_the_owner_and_the_listed_place_passes() {
    let tree = Tree::new(
        "clean",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", ALLOWED),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    assert_eq!(tree.problems(FIXTURE_MOVED), Vec::<String>::new());
}

#[test]
fn sql_pulled_in_with_include_str_from_a_new_file_fails() {
    let tree = Tree::new(
        "include",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", ALLOWED),
            (
                "src/store/added.rs",
                "pub fn added() { let _ = include_str!(\"added.sql\"); }\n",
            ),
            ("src/store/added.sql", "DELETE FROM moved_table"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/added.rs `added`"),
        "{problems:?}"
    );
}

#[test]
fn a_second_reference_inside_a_listed_function_fails() {
    let tree = Tree::new(
        "second",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            (
                "src/store/allowed.rs",
                concat!(
                    "pub fn allowed() -> (&'static str, &'static str) {\n",
                    "    (\"DELETE FROM moved_table WHERE a = $1\",\n",
                    "     \"SELECT 1 FROM moved_table\")\n",
                    "}\n",
                ),
            ),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/allowed.rs `allowed` names it 2 time(s)"),
        "{problems:?}"
    );
}

#[test]
fn a_new_function_in_a_listed_file_fails() {
    let tree = Tree::new(
        "sibling",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            (
                "src/store/allowed.rs",
                concat!(
                    "pub fn allowed() -> &'static str { \"DELETE FROM moved_table\" }\n",
                    "pub fn other() -> &'static str { \"DELETE FROM moved_table\" }\n",
                ),
            ),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/allowed.rs `other`"),
        "{problems:?}"
    );
}

#[test]
fn calling_the_owner_module_by_path_from_a_new_file_fails() {
    let tree = Tree::new(
        "path",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", ALLOWED),
            (
                "src/store/added.rs",
                "pub fn added() { crate::store::moved_table::go(); }\n",
            ),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/added.rs `added`"),
        "{problems:?}"
    );
}

#[test]
fn a_listed_reference_that_went_away_fails() {
    let tree = Tree::new(
        "stale",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            (
                "src/store/allowed.rs",
                "pub fn allowed() -> &'static str { \"SELECT 1\" }\n",
            ),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("drop the exception"), "{problems:?}");
}

#[test]
fn a_whole_identifier_match_ignores_longer_names() {
    let tree = Tree::new(
        "identifier",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", ALLOWED),
            (
                "src/store/added.rs",
                "pub fn added() { list_moved_tables(); let _ = \"moved_table_audit\"; }\n",
            ),
        ],
    );
    assert_eq!(tree.problems(FIXTURE_MOVED), Vec::<String>::new());
}

/// A query built with `concat!` from a literal and a macro, the way the
/// fence macro builds its predicate. The literal still names the table.
const MIXED_ALLOWED: &str = concat!(
    "pub fn allowed() -> String {\n",
    "    concat!(\"DELETE FROM moved_table WHERE \", fence!()).to_owned()\n",
    "}\n",
);

#[test]
fn a_listed_mixed_concat_site_passes() {
    let tree = Tree::new(
        "mixed-clean",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", MIXED_ALLOWED),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    assert_eq!(tree.problems(FIXTURE_MOVED), Vec::<String>::new());
}

#[test]
fn a_new_mixed_concat_site_fails() {
    let tree = Tree::new(
        "mixed-added",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            ("src/store/allowed.rs", MIXED_ALLOWED),
            (
                "src/store/added.rs",
                "pub fn added() -> String { concat!(\"SELECT 1 FROM moved_table WHERE \", fence!()).to_owned() }\n",
            ),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/added.rs `added` names it 1 time(s)"),
        "{problems:?}"
    );
}

#[test]
fn a_second_mixed_concat_site_in_a_listed_function_fails() {
    let tree = Tree::new(
        "mixed-second",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            (
                "src/store/allowed.rs",
                concat!(
                    "pub fn allowed() -> (String, String) {\n",
                    "    (concat!(\"DELETE FROM moved_table WHERE \", fence!()).to_owned(),\n",
                    "     concat!(\"SELECT 1 FROM moved_table WHERE \", fence!()).to_owned())\n",
                    "}\n",
                ),
            ),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("src/store/allowed.rs `allowed` names it 2 time(s)"),
        "{problems:?}"
    );
}

#[test]
fn a_listed_mixed_concat_site_that_went_away_fails() {
    let tree = Tree::new(
        "mixed-stale",
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", STORE),
            ("src/store/owner.rs", OWNER),
            (
                "src/store/allowed.rs",
                "pub fn allowed() -> String { fence!().to_owned() }\n",
            ),
            ("src/store/added.rs", "pub fn added() {}\n"),
        ],
    );
    let problems = tree.problems(FIXTURE_MOVED);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("drop the exception"), "{problems:?}");
}

const FIXTURE_HELPERS: &[Helper] = &[Helper {
    name: "helper",
    owner: "src/store/owner.rs",
    writers: &[("src/store/writer.rs", "write")],
}];
const HELPER_STORE: &str = "mod owner;\nmod writer;\n";
const HELPER_OWNER: &str = "pub(crate) fn helper() {}\n";

/// A crate whose one writer has the given source.
fn helper_tree(name: &str, writer: &str) -> Tree {
    Tree::new(
        name,
        &[
            ("src/lib.rs", LIB),
            ("src/store/mod.rs", HELPER_STORE),
            ("src/store/owner.rs", HELPER_OWNER),
            ("src/store/writer.rs", writer),
        ],
    )
}

fn helper_problems_of(tree: &Tree) -> Vec<String> {
    helper_problems(&tree.0.join("src/lib.rs"), FIXTURE_HELPERS)
}

#[test]
fn one_qualified_call_in_the_listed_writer_passes() {
    let tree = helper_tree(
        "helper-clean",
        "pub fn write() { crate::store::owner::helper(); }\n",
    );
    assert_eq!(helper_problems_of(&tree), Vec::<String>::new());
}

#[test]
fn an_imported_helper_called_twice_fails() {
    let tree = helper_tree(
        "helper-imported",
        concat!(
            "pub fn write() {\n",
            "    use crate::store::owner::helper;\n",
            "    helper();\n",
            "    helper();\n",
            "}\n",
        ),
    );
    let problems = helper_problems_of(&tree);
    assert!(
        problems
            .iter()
            .any(|p| p.contains("is imported in src/store/writer.rs")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|p| p.contains("no longer called")),
        "{problems:?}"
    );
}

#[test]
fn an_import_with_no_call_fails() {
    let tree = helper_tree(
        "helper-import-only",
        "pub fn write() { use crate::store::owner::helper; }\n",
    );
    let problems = helper_problems_of(&tree);
    assert!(
        problems.iter().any(|p| p.contains("is imported in")),
        "{problems:?}"
    );
}

#[test]
fn a_deleted_qualified_call_fails() {
    let tree = helper_tree("helper-deleted", "pub fn write() {}\n");
    let problems = helper_problems_of(&tree);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("no longer called"), "{problems:?}");
}

#[test]
fn two_qualified_calls_in_the_writer_fail() {
    let tree = helper_tree(
        "helper-twice",
        concat!(
            "pub fn write() {\n",
            "    crate::store::owner::helper();\n",
            "    crate::store::owner::helper();\n",
            "}\n",
        ),
    );
    let problems = helper_problems_of(&tree);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("2 time(s)"), "{problems:?}");
}

#[test]
fn a_value_reference_in_place_of_the_call_fails() {
    let tree = helper_tree(
        "helper-value",
        "pub fn write() { let _ = crate::store::owner::helper; }\n",
    );
    let problems = helper_problems_of(&tree);
    assert!(
        problems.iter().any(|p| p.contains("used as a value")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|p| p.contains("no longer called")),
        "{problems:?}"
    );
}

#[test]
fn a_value_reference_beside_the_call_fails() {
    let tree = helper_tree(
        "helper-value-beside",
        concat!(
            "pub fn write() {\n",
            "    crate::store::owner::helper();\n",
            "    let _ = crate::store::owner::helper;\n",
            "}\n",
        ),
    );
    let problems = helper_problems_of(&tree);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("used as a value"), "{problems:?}");
}

#[test]
fn a_helper_bound_to_a_local_and_called_twice_fails() {
    let tree = helper_tree(
        "helper-bound",
        concat!(
            "pub fn write() {\n",
            "    let lock = crate::store::owner::helper;\n",
            "    lock();\n",
            "    lock();\n",
            "}\n",
        ),
    );
    let problems = helper_problems_of(&tree);
    assert!(
        problems.iter().any(|p| p.contains("used as a value")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|p| p.contains("no longer called")),
        "{problems:?}"
    );
}

#[test]
fn a_qualified_call_from_another_function_fails() {
    let tree = helper_tree(
        "helper-other",
        concat!(
            "pub fn write() { crate::store::owner::helper(); }\n",
            "pub fn other() { crate::store::owner::helper(); }\n",
        ),
    );
    let problems = helper_problems_of(&tree);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].contains("`other`"), "{problems:?}");
}
