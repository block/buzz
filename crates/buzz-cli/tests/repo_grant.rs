use nostr::Keys;
use std::process::Command;

fn buzz(owner: &Keys, args: &[&str]) -> std::process::Output {
    buzz_at("http://127.0.0.1:1", owner, args)
}

fn buzz_at(relay: &str, owner: &Keys, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_buzz"))
        .env_clear()
        .env("BUZZ_PRIVATE_KEY", owner.secret_key().to_secret_hex())
        .args(["--relay", relay, "repos"])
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn grants_command_requires_an_authoritative_query_response() {
    use axum::{routing::post, Json, Router};
    use serde_json::json;

    let owner = Keys::generate();
    let repo = format!("30617:{}:example", owner.public_key().to_hex());
    let note = nostr::EventBuilder::new(nostr::Kind::TextNote, "hello")
        .sign_with_keys(&owner)
        .unwrap();
    let community_id = uuid::Uuid::new_v4();
    let mut valid = json!({
        "git_grants": 1, "community_id": community_id, "repo": repo, "grants": []
    });
    let legacy_empty = valid.clone();
    valid["truncated"] = json!(false);
    let mut wrong_truncated = valid.clone();
    wrong_truncated["truncated"] = json!("true");
    let mut wrong_repo = valid.clone();
    wrong_repo["repo"] = json!(format!("{repo}-other"));
    let mut wrong_version = valid.clone();
    wrong_version["git_grants"] = json!(2);
    let mut invalid_rows = valid.clone();
    invalid_rows["grants"] = json!([note]);
    let empty = valid.clone();
    valid["grants"] = json!([{
        "id": "a".repeat(64),
        "scope": "*",
        "owner": owner.public_key().to_hex(),
        "agent": Keys::generate().public_key().to_hex(),
        "level": "push",
        "expires_at": null,
        "created_at": "2026-01-01T00:00:00Z"
    }]);

    let mut truncated = valid.clone();
    truncated["truncated"] = json!(true);

    for (response, success) in [
        (json!([note]), false),
        (wrong_repo, false),
        (wrong_version, false),
        (invalid_rows, false),
        (wrong_truncated, false),
        (legacy_empty, true),
        (empty, true),
        (valid, true),
        (truncated, true),
    ] {
        let expected = response.clone();
        let app = Router::new().route("/query", post(move || async move { Json(response) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let output = buzz_at(&url, &owner, &["grants", "--repo", &repo]);
        server.abort();
        assert_eq!(
            output.status.success(),
            success,
            "response={expected}, stdout={:?}, stderr={:?}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        if success {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
                expected
            );
        } else {
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["error"], "protocol_error");
            assert_eq!(error["retryable"], false);
        }
    }
}
