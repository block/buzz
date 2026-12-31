//! Runs the real `buzz` binary with no subcommand: readable help on a
//! terminal, the documented JSON error envelope when stderr is captured, and
//! exit 1 either way. An exported setting such as `BUZZ_RELAY_URL` must not
//! change that, because clap counts it as a given argument.

#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use std::process::Command;

const ENVS: [Option<(&str, &str)>; 3] = [
    None,
    Some(("BUZZ_RELAY_URL", "https://relay.example.org")),
    Some(("BUZZ_PRIVATE_KEY", "unused")),
];

fn buzz(args: &[&str], env: Option<(&str, &str)>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BUZZ_") {
            cmd.env_remove(name);
        }
    }
    cmd.args(args).envs(env);
    cmd
}

#[test]
fn captured_stderr_keeps_the_json_error() {
    for env in ENVS {
        for args in [&[][..], &["messages"][..]] {
            let output = buzz(args, env).output().unwrap();
            assert_eq!(output.status.code(), Some(1), "{args:?} {env:?}");
            let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["error"], "user_error", "{args:?} {env:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_terminal_gets_the_short_help_as_text() {
    for env in ENVS {
        for args in [&[][..], &["messages"][..]] {
            let (code, text) = run_on_a_terminal(buzz(args, env));
            assert_eq!(code, Some(1), "{args:?} {env:?}: {text}");
            let help = buzz(args, env).arg("-h").output().unwrap();
            let help = String::from_utf8(help.stdout).unwrap();
            assert!(help.contains("\nUsage: buzz"), "{help}");
            assert_eq!(text.replace("\r\n", "\n"), help, "{args:?} {env:?}");
        }
        // Other usage errors stay JSON, even where `-h` would have help to show.
        for args in [&["--bogus"][..], &["messages", "send"][..]] {
            let (code, text) = run_on_a_terminal(buzz(args, env));
            assert_eq!(code, Some(1), "{args:?} {env:?}: {text}");
            assert!(text.contains("\"user_error\""), "{args:?} {env:?}: {text}");
        }
    }
}

/// Runs `cmd` with stderr on a pseudo-terminal; returns its exit code and
/// what it wrote there.
#[cfg(unix)]
fn run_on_a_terminal(mut cmd: Command) -> (Option<i32>, String) {
    use std::io::Read;

    let pty = nix::pty::openpty(None, None).unwrap();
    let mut child = cmd.stderr(pty.slave).spawn().unwrap();
    drop(cmd); // closes our copy of the terminal, so the read below can end
    let mut bytes = Vec::new();
    // Linux reports the closed terminal as EIO rather than end of file.
    let _ = std::fs::File::from(pty.master).read_to_end(&mut bytes);
    (
        child.wait().unwrap().code(),
        String::from_utf8(bytes).unwrap(),
    )
}
