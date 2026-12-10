//! Buzz Desktop no longer accepts agent drafts from the CLI, so the legacy
//! `agents draft-create` / `draft-update` commands must fail with a pointer to
//! the agent tools instead of reporting a publish that no one receives.

use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    let key = nostr::Keys::generate().secret_key().to_secret_hex();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BUZZ_") {
            cmd.env_remove(name);
        }
    }
    cmd.args(["--relay", "http://127.0.0.1:9", "--private-key", &key]);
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
