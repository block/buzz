//! `buzz-scope-lint [crate-root]`: lints `crates/buzz-db` by default.
//! Exits 1 when any statement fails; see the library docs for the rules.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let root = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("crates/buzz-db"));
    let report = buzz_scope_lint::lint(&root);
    for error in &report.errors {
        eprintln!("{error}");
    }
    let marks: Vec<String> = report
        .marks
        .iter()
        .map(|(mark, count)| format!("{mark} {count}"))
        .collect();
    println!(
        "scope-lint: {} statements, {} dynamic SQL sites, {} unfiltered in Scope::Fleet calls, comments: {}",
        report.statements,
        report.dynamic_sites,
        report.fleet_scope,
        if marks.is_empty() {
            "none".to_owned()
        } else {
            marks.join(", ")
        },
    );
    if report.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        eprintln!("scope-lint: {} errors", report.errors.len());
        ExitCode::FAILURE
    }
}
