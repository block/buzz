#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! `git-remote-buzz` is the `buzz` binary under another name.
#![cfg(unix)]

use std::process::Command;

/// The `buzz` binary linked as `git-remote-buzz` in a fresh directory.
fn helper() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("git-remote-buzz");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_buzz"), &link).unwrap();
    (dir, link)
}

#[test]
fn without_a_handle_the_helper_names_buzz_git() {
    let (_dir, link) = helper();
    let out = Command::new(&link)
        .env_clear()
        .args(["origin", "https://relay.example/git/o/r"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("run this through `buzz git`"), "{stderr}");
    // It is the helper that answered, not the CLI's argument parser.
    assert!(!stderr.contains("Usage"), "{stderr}");
}

#[test]
fn stock_git_reaches_the_helper_by_argv0_and_fails_closed() {
    let (dir, _link) = helper();
    let work = tempfile::tempdir().unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let out = Command::new("git")
        .current_dir(work.path())
        .env("PATH", path)
        .env_remove("BUZZ_GIT_HANDLE")
        .args(["clone", "-q", "buzz::https://relay.example/git/o/r", "out"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("git-remote-buzz: BUZZ_GIT_HANDLE is not set; run this through `buzz git`"),
        "{stderr}"
    );
}

#[test]
fn a_handle_for_another_repository_is_refused_before_any_request() {
    let (_dir, link) = helper();
    let handle = r#"{"url":"http://127.0.0.1:9/rpc","token":"git_x","repo_url":"https://relay.example/git/o/r","service":"git-upload-pack"}"#;
    let out = Command::new(&link)
        .env_clear()
        .env("BUZZ_GIT_HANDLE", handle)
        .args(["origin", "https://relay.example/git/o/other"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is for https://relay.example/git/o/r"),
        "{stderr}"
    );
}
