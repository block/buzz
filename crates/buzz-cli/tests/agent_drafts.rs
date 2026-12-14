//! Buzz Desktop no longer accepts agent drafts from the CLI, so the legacy
//! `agents draft-create` / `draft-update` commands must fail with a pointer to
//! the agent tools instead of reporting a publish that no one receives.
//!
//! The child runs with no credentials, relay or `BUZZ_*` variables and an empty
//! home, so an auth or pairing error would surface instead of the guidance.

use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BUZZ_") {
            cmd.env_remove(name);
        }
    }
    cmd.env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path());
    cmd.args(args);
    cmd.output().unwrap()
}

#[test]
fn agent_draft_commands_fail_and_point_to_the_agent_tools() {
    for args in [
        &[
            "agents",
            "draft-create",
            "--channel",
            "00000000-0000-0000-0000-000000000000",
            "--display-name",
            "Research helper",
            "--system-prompt",
            "Summarize sources.",
        ][..],
        &[
            "agents",
            "draft-update",
            "--channel",
            "00000000-0000-0000-0000-000000000000",
            "--agent-name",
            "Research helper",
            "--respond-to",
            "anyone",
        ][..],
        &["agents", "draft-create", "--help"][..],
        &["agents", "draft-update", "--help"][..],
    ] {
        let output = run(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}; stderr: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?} printed a result");
        assert!(
            stderr.contains("nothing was sent")
                && stderr.contains("agent_create")
                && stderr.contains("agent_update"),
            "{args:?}; stderr: {stderr}"
        );
    }
}
