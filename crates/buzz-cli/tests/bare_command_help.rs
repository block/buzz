//! Runs the real `buzz` binary with no subcommand and stderr captured, as a
//! script does: the documented JSON error envelope and exit 1 must hold.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::process::Command;

#[test]
fn bare_commands_keep_the_json_error_when_stderr_is_captured() {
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
        let error: serde_json::Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(error["error"], "user_error", "args {args:?}");
    }
}
