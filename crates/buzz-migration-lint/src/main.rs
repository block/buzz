//! `buzz-migration-lint [REPO_ROOT]`: check the migration and desired-state
//! schema rules in `docs/database.md`. Prints each violation to stderr and
//! exits 1 if there is any. `REPO_ROOT` defaults to this checkout.

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let root = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")));
    if args.next().is_some() {
        eprintln!("usage: buzz-migration-lint [REPO_ROOT]");
        return ExitCode::from(2);
    }

    let violations = buzz_migration_lint::lint(&root);
    if violations.is_empty() {
        println!("migration lint: ok");
        return ExitCode::SUCCESS;
    }
    for violation in &violations {
        eprintln!("{violation}");
    }
    eprintln!(
        "migration lint: {} violation(s); see docs/database.md",
        violations.len()
    );
    ExitCode::FAILURE
}
