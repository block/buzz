//! Runs the real `buzz` binary with no subcommand to check that it prints
//! help as text rather than a JSON usage error.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::process::Command;

#[test]
fn bare_commands_print_help_as_text() {
    for args in [&[][..], &["messages"][..]] {
        let output = Command::new(env!("CARGO_BIN_EXE_buzz"))
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "args {args:?}; stderr: {stderr}"
        );
        assert!(
            !stderr.starts_with('{') && stderr.contains("\nUsage: buzz"),
            "args {args:?} should print help as text; stderr: {stderr}"
        );
    }
}
