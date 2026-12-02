use nostr::Keys;
use std::process::Command;

fn buzz(owner: &Keys, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env_clear()
        .env("BUZZ_PRIVATE_KEY", owner.secret_key().to_secret_hex())
        .args(["--relay", "http://127.0.0.1:1", "repos"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn grant_commands_refuse_a_bad_scope_or_duration_before_the_relay() {
    let owner = Keys::generate();
    let agent = Keys::generate().public_key().to_hex();
    let repo = format!("30617:{}:example", owner.public_key().to_hex());
    let grant = ["grant", "--agent", &agent, "--git", "push"];
    for (extra, says) in [
        (vec![], "--repo"),
        (vec!["--all", "--repo", &repo], "cannot be used with"),
        (
            vec!["--all", "--for", "0m"],
            "--for must be a positive duration",
        ),
        (vec!["--repo", "nope"], "invalid repository coordinate"),
    ] {
        let output = buzz(&owner, &[&grant[..], &extra[..]].concat());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{extra:?}");
        assert!(stderr.contains(says), "{extra:?}: {stderr}");
        assert!(!stderr.contains("127.0.0.1"), "{extra:?} reached the relay");
    }
    let output = buzz(&owner, &["revoke", "--all", "--grant", "not-an-id"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--grant must be"));
}
