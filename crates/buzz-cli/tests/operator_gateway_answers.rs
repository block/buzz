//! Runs the real `buzz` binary against a fake gateway that answers every
//! request with a non-JSON body, to check how each request type classifies it.
//!
//! The child gets none of the caller's `BUZZ_*` variables.

use std::process::Command;

use axum::http::StatusCode;
use axum::Router;
use serde_json::Value;
use tokio::net::TcpListener;

const ID: &str = "0b5f4e43-58c4-4a33-9d0e-3c8a3f1f2b6a";

/// A gateway that answers everything with `status` and a plain-text body.
async fn gateway(status: StatusCode) -> String {
    let app = Router::new().fallback(move || async move { (status, "upstream unavailable") });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The error JSON the CLI wrote on its last stderr line.
async fn error(origin: &str, args: &[&str]) -> Value {
    let key = nostr::Keys::generate().secret_key().to_secret_hex();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_buzz"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("BUZZ_") {
            cmd.env_remove(name);
        }
    }
    cmd.args([
        "--private-key",
        key.as_str(),
        "operator",
        "--api",
        "admin",
        "--origin",
        origin,
    ]);
    cmd.args(args);
    let output = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_str(stderr.lines().last().unwrap_or_default())
        .unwrap_or_else(|e| panic!("no JSON error ({e}); stderr: {stderr}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_json_502_is_retryable_only_for_reads() {
    let origin = gateway(StatusCode::BAD_GATEWAY).await;
    for args in [&["backfill", "show", "example.backfill"][..], &["show", ID]] {
        let error = error(&origin, args).await;
        assert_eq!(error["retryable"], true, "{args:?}: {error}");
    }
    for (args, id) in [
        (
            &["backfill", "pause", "example.backfill", "--request-id", ID][..],
            "--request-id",
        ),
        (&["cancel", ID], "command id"),
    ] {
        let error = error(&origin, args).await;
        assert_eq!(error["retryable"], false, "{args:?}: {error}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("{id} {ID}")),
            "{args:?}: {message}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_non_json_success_on_a_backfill_read_is_not_retryable() {
    let origin = gateway(StatusCode::OK).await;
    let error = error(&origin, &["backfill", "show", "example.backfill"]).await;
    assert_eq!(error["retryable"], false, "{error}");
}
