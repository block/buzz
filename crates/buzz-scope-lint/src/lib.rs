//! Lint: every `buzz-db` statement on a tenant table filters on its
//! community key.
//!
//! Every tenant row is keyed by `community_id`, so a statement that does not
//! filter on it reads or writes across every community, and on a sharded
//! backend it would go to every shard. The lint finds the SQL the crate
//! sends (see [`source`]) and checks each statement (see [`sql`]).
//!
//! A store call that takes `Scope::Fleet` (its function starts with
//! `scope.fleet_key()?;`) works across communities by design, so its
//! statements after that line need no filter.
//!
//! Two comments let other statements through, each with a reason:
//!
//! - `// scope-lint: fleet: <reason>` — the statement works across
//!   communities by design, in a function that takes no `Scope` (background
//!   sweeps, startup checks).
//! - `// scope-lint: manual: <reason>` — SQL the lint cannot check: built
//!   at run time (`AssertSqlSafe`, `QueryBuilder`), text the parser cannot
//!   read, or a fragment that gets its filter elsewhere. The author checked
//!   by hand that the final statement filters on the key.
//!
//! - `// scope-lint: roster: <reason>` — see the membership rule below.
//!
//! A second rule keeps `writer` members from reading. A `writer` row is an
//! active `channel_members` row that grants no read access, so a statement
//! that reads active membership rows (`removed_at IS NULL`) must also say
//! which roles it means, for example `role <> 'writer'`. A statement that
//! wants every member, writers included (rosters, write authority, DMs,
//! counts), carries `// scope-lint: roster: <reason>` instead. Each `roster`
//! comment covers one such statement in its block, so every further one
//! needs its own comment. The rule sees static SQL only; dynamic SQL is checked by hand
//! under its `manual` comment.
//!
//! A comment covers the rest of the block it sits in, or the next item when
//! it sits outside any block. Inside a block or above a function, a
//! `manual` comment covers only SQL the lint cannot check, so a checkable
//! statement added there later is still checked, and only the first dynamic
//! site after it, so a second builder needs its own comment. Above a
//! `const`, `static` or macro it covers the whole item. A comment that
//! covers nothing it is needed for fails, so stale ones do not pile up.

mod expand;
pub mod source;
pub mod sql;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use source::{Mark, Scan, Site, SiteKind};
use sql::Verdict;
use syn::visit::Visit;

/// The deletion catalog lists every tenant table (see `docs/database.md`).
const TENANT_LISTS: [&str; 2] = ["EXPECTED_SCOPED_TABLES", "PENDING_SCOPED_TABLES"];

/// The result of a lint run.
#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<String>,
    pub statements: usize,
    pub dynamic_sites: usize,
    /// Unfiltered statements let through by a `Scope::Fleet` call.
    pub fleet_scope: usize,
    pub marks: BTreeMap<&'static str, usize>,
}

/// Lints the crate at `crate_root` (the directory that holds `src/`).
///
/// The walk starts at `src/lib.rs` and, when the crate has one, at
/// `src/main.rs`. Tenant tables come from `buzz-db`'s deletion catalog, a
/// sibling of `crate_root`.
pub fn lint(crate_root: &Path) -> Report {
    let catalog = crate_root.join("../buzz-db/src/store/deletion.rs");
    let tenant = match tenant_tables(&catalog) {
        Ok(tenant) => tenant,
        Err(error) => {
            return Report {
                errors: vec![error],
                ..Report::default()
            }
        }
    };
    let mut scan = source::scan(&crate_root.join("src/lib.rs"));
    let main = crate_root.join("src/main.rs");
    if main.exists() {
        let binary = source::scan(&main);
        scan.sites.extend(binary.sites);
        scan.annotations.extend(binary.annotations);
        scan.errors.extend(binary.errors);
    }
    check(scan, &tenant)
}

/// Reads the tenant table names from the deletion catalog constants.
pub fn tenant_tables(catalog: &Path) -> Result<HashSet<String>, String> {
    let text = fs::read_to_string(catalog)
        .map_err(|error| format!("{}: cannot read: {error}", catalog.display()))?;
    let file = syn::parse_file(&text)
        .map_err(|error| format!("{}: cannot parse Rust: {error}", catalog.display()))?;
    let mut tables = HashSet::new();
    let mut found = HashSet::new();
    for item in &file.items {
        let syn::Item::Const(constant) = item else {
            continue;
        };
        let name = constant.ident.to_string();
        if !TENANT_LISTS.contains(&name.as_str()) {
            continue;
        }
        found.insert(name);
        let mut strings = Strings(Vec::new());
        strings.visit_expr(&constant.expr);
        tables.extend(strings.0);
    }
    for list in TENANT_LISTS {
        if !found.contains(list) {
            return Err(format!(
                "{}: no `{list}` constant; update the lint's TENANT_LISTS",
                catalog.display()
            ));
        }
    }
    Ok(tables)
}

struct Strings(Vec<String>);

impl<'ast> Visit<'ast> for Strings {
    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.0.push(literal.value());
    }
}

/// Applies the rules to a finished scan.
pub fn check(scan: Scan, tenant: &HashSet<String>) -> Report {
    let mut report = Report {
        errors: scan.errors,
        ..Report::default()
    };
    let mut used = vec![false; scan.annotations.len()];
    // Narrow `manual` comments that already cover a dynamic site.
    let mut claimed = vec![false; scan.annotations.len()];
    for site in &scan.sites {
        if let SiteKind::Sql(text) = &site.kind {
            if reads_membership_for_access(text) {
                // Each `roster` comment covers one membership read, so a
                // read added later in its block needs its own.
                let roster = scan
                    .annotations
                    .iter()
                    .enumerate()
                    .filter(|(index, annotation)| {
                        annotation.mark == Mark::Roster && annotation.covers(site) && !used[*index]
                    })
                    .max_by_key(|(_, annotation)| annotation.line);
                match roster {
                    Some((index, _)) => used[index] = true,
                    None => report.errors.push(format!(
                        "{}: reads active channel_members rows without a role filter, so \
                         `writer` members would pass. Add `role <> 'writer'` (or the roles \
                         it means), or mark it `// scope-lint: roster: <reason>`",
                        location(site),
                    )),
                }
            }
        }
        // The innermost community comment wins.
        let cover = scan
            .annotations
            .iter()
            .enumerate()
            .filter(|(_, annotation)| annotation.mark != Mark::Roster && annotation.covers(site))
            .max_by_key(|(_, annotation)| annotation.line);
        // A narrow `manual` comment does not cover checkable SQL.
        let checkable_cover =
            cover.filter(|(_, annotation)| annotation.mark == Mark::Fleet || !annotation.narrow);
        match &site.kind {
            SiteKind::Sql(text) => {
                report.statements += 1;
                match sql::check(text, tenant) {
                    Verdict::Filtered => {}
                    Verdict::Unfiltered(_) if site.fleet => report.fleet_scope += 1,
                    Verdict::Unfiltered(tables) => match checkable_cover {
                        Some((index, _)) => used[index] = true,
                        _ => report.errors.push(format!(
                            "{}: {} not filtered on {}. Add the filter, or mark the statement \
                             `// scope-lint: fleet|manual: <reason>`",
                            location(site),
                            tables.join(", "),
                            sql::KEY,
                        )),
                    },
                    Verdict::Unparsed(error) => match cover {
                        Some((index, _)) => used[index] = true,
                        None => report.errors.push(format!(
                            "{}: cannot parse this SQL ({error}). Check by hand that it filters \
                             on {} and add `// scope-lint: manual: <how>`",
                            location(site),
                            sql::KEY,
                        )),
                    },
                }
            }
            SiteKind::Dynamic(kind) => {
                report.dynamic_sites += 1;
                // A narrow `manual` comment covers one dynamic site.
                let cover = cover.filter(|(index, annotation)| {
                    let once = annotation.mark == Mark::Manual && annotation.narrow;
                    !(once && std::mem::replace(&mut claimed[*index], true))
                });
                match cover {
                    Some((index, _)) => used[index] = true,
                    None => report.errors.push(format!(
                        "{}: {kind} builds SQL the lint cannot see. Check by hand that it \
                         filters on {} and add `// scope-lint: manual: <how>`",
                        location(site),
                        sql::KEY,
                    )),
                }
            }
        }
    }
    for (annotation, used) in scan.annotations.iter().zip(used) {
        *report.marks.entry(annotation.mark.name()).or_default() += 1;
        if !used {
            report.errors.push(format!(
                "{}:{}: this `scope-lint: {}` comment covers no statement that needs it; remove it",
                annotation.file.display(),
                annotation.line,
                annotation.mark.name(),
            ));
        }
    }
    report
}

/// Whether `sql` reads active `channel_members` rows (`removed_at IS NULL`)
/// without a role predicate. Such a statement treats a `writer`, who may
/// post but not read, like any other member.
///
/// Each mention of `channel_members` starts an arm that runs to the next
/// one, so a filter in one subquery or `UNION` arm does not count for
/// another, and `role` in a SELECT list (before the table) is not a filter.
/// An arm passes when `role` is compared (`<>`, `!=`, `=`, `IN`, `NOT IN`).
pub fn reads_membership_for_access(sql: &str) -> bool {
    static TABLE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static ACTIVE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static ROLE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| regex::Regex::new(r"(?i)\bchannel_members\b").expect("valid"));
    let active = ACTIVE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:\b(\w+)\.)?\bremoved_at\s+is\s+null\b").expect("valid")
    });
    let role = ROLE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:\b(\w+)\.)?\brole\s*(?:::\s*\w+\s*)?(?:<>|!=|=|\bin\b|\bnot\s+in\b)",
        )
        .expect("valid")
    });
    table.split(sql).skip(1).any(|arm| {
        active.captures_iter(arm).any(|filter| {
            // A qualified `cm.removed_at IS NULL` needs `cm.role …`.
            let alias = filter.get(1).map(|m| m.as_str().to_ascii_lowercase());
            !role.captures_iter(arm).any(|compare| {
                let other = compare.get(1).map(|m| m.as_str().to_ascii_lowercase());
                alias.is_none() || other == alias
            })
        })
    })
}

fn location(site: &Site) -> String {
    format!("{}:{}", site.file.display(), site.line)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::source::Annotation;
    use super::*;

    fn tenant() -> HashSet<String> {
        ["events".to_owned()].into_iter().collect()
    }

    fn site(line: usize, kind: SiteKind) -> Site {
        Site {
            file: PathBuf::from("lib.rs"),
            line,
            kind,
            fleet: false,
        }
    }

    fn sql(line: usize, text: &str) -> Site {
        site(line, SiteKind::Sql(text.to_owned()))
    }

    fn mark(line: usize, mark: Mark, end_line: usize) -> Annotation {
        Annotation {
            file: PathBuf::from("lib.rs"),
            line,
            mark,
            reason: "because".to_owned(),
            end_line,
            narrow: false,
        }
    }

    fn run(sites: Vec<Site>, annotations: Vec<Annotation>) -> Vec<String> {
        let scan = Scan {
            sites,
            annotations,
            errors: Vec::new(),
            ..Scan::default()
        };
        check(scan, &tenant()).errors
    }

    const UNFILTERED: &str = "SELECT id FROM events WHERE id = $1";

    /// A ratchet on the production inventory: `buzz-db` has no lint errors,
    /// no more dynamic sites (sites that need a hand-checked `manual` or
    /// `fleet` comment) than the ceiling, and at least as many checked
    /// statements as the floor.
    ///
    /// Lower the ceiling when the count drops, and justify any raise in
    /// review: a raise means SQL the lint can no longer see. Lower the floor
    /// only when you delete SQL on purpose. A PR that adds SQL never touches
    /// the floor. The floor catches what the ceiling cannot: a site the
    /// expander silently stops emitting lowers `statements` without raising
    /// `dynamic_sites`.
    #[test]
    fn the_buzz_db_inventory_does_not_shrink_or_go_dynamic() {
        let report = lint(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../buzz-db"));
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            report.dynamic_sites <= MAX_DYNAMIC_SITES,
            "buzz-db has {} dynamic sites, over the ceiling of {MAX_DYNAMIC_SITES}. Lower the \
             ceiling when the count drops, and justify any raise in review.",
            report.dynamic_sites,
        );
        assert!(
            report.statements >= MIN_STATEMENTS,
            "buzz-db has {} checked statements, under the floor of {MIN_STATEMENTS}. The lint \
             may have stopped seeing a statement. Lower the floor only when you delete SQL on \
             purpose; a PR that adds SQL never touches it.",
            report.statements,
        );
    }

    /// The most dynamic sites `crates/buzz-db` may have.
    const MAX_DYNAMIC_SITES: usize = 133;
    /// The fewest statements the lint must check in `crates/buzz-db`.
    const MIN_STATEMENTS: usize = 1261;

    #[test]
    fn a_filtered_statement_needs_no_comment() {
        let errors = run(
            vec![sql(1, "SELECT id FROM events WHERE community_id = $1")],
            vec![],
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn an_unfiltered_statement_fails_until_marked() {
        let errors = run(vec![sql(2, UNFILTERED)], vec![]);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("lib.rs:2: events not filtered on community_id"));

        for marked in [Mark::Fleet, Mark::Manual] {
            let errors = run(vec![sql(2, UNFILTERED)], vec![mark(1, marked, 3)]);
            assert!(errors.is_empty(), "{marked:?}: {errors:?}");
        }
    }

    #[test]
    fn a_fleet_scope_call_needs_no_comment() {
        let mut fleet = sql(2, UNFILTERED);
        fleet.fleet = true;
        let scan = Scan {
            sites: vec![fleet],
            annotations: vec![],
            errors: Vec::new(),
            ..Scan::default()
        };
        let report = check(scan, &tenant());
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.fleet_scope, 1);
    }

    #[test]
    fn dynamic_and_unparseable_sql_needs_a_comment() {
        let sites = || {
            vec![
                site(2, SiteKind::Dynamic("AssertSqlSafe")),
                sql(3, "SELECT id FROM events WHERE {predicate}"),
            ]
        };
        let errors = run(sites(), vec![]);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("AssertSqlSafe builds SQL"));
        assert!(errors[1].contains("cannot parse"));

        let errors = run(sites(), vec![mark(1, Mark::Manual, 4)]);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_manual_comment_in_a_block_does_not_cover_checkable_sql() {
        let sites = || {
            vec![
                site(2, SiteKind::Dynamic("AssertSqlSafe")),
                sql(3, UNFILTERED),
            ]
        };
        let mut manual = mark(1, Mark::Manual, 9);
        manual.narrow = true;
        let errors = run(sites(), vec![manual.clone()]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("lib.rs:3: events not filtered"),
            "{errors:?}"
        );
        let mut fleet = mark(1, Mark::Fleet, 9);
        fleet.narrow = true;
        assert!(run(sites(), vec![fleet]).is_empty());
        manual.narrow = false;
        assert!(run(sites(), vec![manual]).is_empty());
    }

    #[test]
    fn a_manual_comment_in_a_block_covers_one_dynamic_site() {
        let sites = vec![
            site(2, SiteKind::Dynamic("QueryBuilder")),
            site(5, SiteKind::Dynamic("QueryBuilder")),
        ];
        let mut manual = mark(1, Mark::Manual, 9);
        manual.narrow = true;
        let errors = run(sites.clone(), vec![manual.clone()]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("lib.rs:5: QueryBuilder builds SQL"),
            "{errors:?}"
        );
        let mut second = mark(4, Mark::Manual, 9);
        second.narrow = true;
        assert!(run(sites, vec![manual, second]).is_empty());
    }

    #[test]
    fn a_comment_reaches_only_its_lines() {
        let errors = run(vec![sql(5, UNFILTERED)], vec![mark(1, Mark::Fleet, 4)]);
        assert_eq!(errors.len(), 2, "{errors:?}");
    }

    #[test]
    fn reads_the_tenant_tables_from_the_deletion_catalog() {
        let dir =
            std::env::temp_dir().join(format!("buzz-scope-lint-catalog-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("create dir");
        let catalog = dir.join("deletion.rs");
        fs::write(
            &catalog,
            "pub const EXPECTED_SCOPED_TABLES: &[&str] = &[\"events\", \"reactions\"];\n\
             pub const PENDING_SCOPED_TABLES: &[&str] = &[\"thread_heads\"];\n\
             pub const DROPPED_SCOPED_TABLES: &[&str] = &[\"delivery_log\"];\n\
             pub const EXCLUDED_SCOPED_TABLES: &[&str] = &[\"audit\"];\n",
        )
        .expect("write catalog");
        let mut tables: Vec<String> = tenant_tables(&catalog)
            .expect("tables")
            .into_iter()
            .collect();
        tables.sort();
        assert_eq!(tables, ["events", "reactions", "thread_heads"]);

        fs::write(
            &catalog,
            "pub const EXPECTED_SCOPED_TABLES: &[&str] = &[];\n",
        )
        .expect("write");
        let error = tenant_tables(&catalog).expect_err("missing lists fail");
        assert!(error.contains("PENDING_SCOPED_TABLES"), "{error}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_active_membership_read_needs_a_role_filter_or_a_roster_comment() {
        let unfiltered = "SELECT channel_id FROM channel_members \
                          WHERE community_id = $1 AND pubkey = $2 AND removed_at IS NULL";
        let filtered = "SELECT channel_id FROM channel_members \
                        WHERE community_id = $1 AND pubkey = $2 AND removed_at IS NULL \
                        AND role::text <> 'writer'";
        let removed = "SELECT channel_id FROM channel_members \
                       WHERE community_id = $1 AND removed_at IS NOT NULL";

        let errors = run(vec![sql(2, unfiltered)], vec![]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("lib.rs:2: reads active channel_members rows"));

        // `role` only in the SELECT list is not a filter.
        let selected = "SELECT cm.channel_id, cm.role::text AS role FROM channel_members cm \
                        WHERE cm.community_id = $1 AND cm.removed_at IS NULL";
        // One arm filters and the other does not.
        let one_arm = "SELECT channel_id FROM channel_members \
                       WHERE community_id = $1 AND removed_at IS NULL AND role <> 'writer' \
                       UNION SELECT channel_id FROM channel_members \
                       WHERE community_id = $1 AND removed_at IS NULL";
        // A role comparison on another alias does not filter `cm`.
        let other_alias = "SELECT cm.channel_id FROM channel_members cm \
                           JOIN relay_members rm ON rm.community_id = cm.community_id \
                           WHERE cm.community_id = $1 AND cm.removed_at IS NULL \
                           AND rm.role = 'admin'";
        for text in [selected, one_arm, other_alias] {
            let errors = run(vec![sql(2, text)], vec![]);
            assert_eq!(errors.len(), 1, "{text}: {errors:?}");
        }
        let in_list = "SELECT channel_id FROM channel_members WHERE community_id = $1 \
                       AND removed_at IS NULL AND role IN ('owner', 'admin')";

        for text in [filtered, removed, in_list] {
            let errors = run(vec![sql(2, text)], vec![]);
            assert!(errors.is_empty(), "{text}: {errors:?}");
        }

        let errors = run(vec![sql(2, unfiltered)], vec![mark(1, Mark::Roster, 4)]);
        assert!(errors.is_empty(), "{errors:?}");

        // A community comment does not stand in for a roster one.
        for other in [Mark::Fleet, Mark::Manual] {
            let errors = run(vec![sql(2, unfiltered)], vec![mark(1, other, 4)]);
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("reads active channel_members rows")),
                "{other:?}: {errors:?}"
            );
        }
    }

    #[test]
    fn a_roster_comment_covers_only_the_next_membership_read() {
        let unfiltered = "SELECT channel_id FROM channel_members \
                          WHERE community_id = $1 AND pubkey = $2 AND removed_at IS NULL";
        let errors = run(
            vec![sql(2, unfiltered), sql(3, unfiltered)],
            vec![mark(1, Mark::Roster, 6)],
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].starts_with("lib.rs:3: reads active channel_members rows"),
            "{errors:?}"
        );
        let errors = run(
            vec![sql(2, unfiltered), sql(4, unfiltered)],
            vec![mark(1, Mark::Roster, 6), mark(3, Mark::Roster, 6)],
        );
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn a_roster_comment_does_not_cover_the_community_filter() {
        let unscoped = "SELECT pubkey FROM events, channel_members WHERE removed_at IS NULL";
        let errors = run(vec![sql(2, unscoped)], vec![mark(1, Mark::Roster, 4)]);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("not filtered on community_id"),
            "{errors:?}"
        );
    }

    #[test]
    fn a_roster_comment_that_covers_no_membership_read_fails() {
        let errors = run(
            vec![sql(2, "SELECT id FROM events WHERE community_id = $1")],
            vec![mark(1, Mark::Roster, 4)],
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("`scope-lint: roster` comment covers no statement"));
    }
}
