//! Runs the real `buzz` binary against a fake admin host to check what
//! `operator backfill` prints and how it exits when a control is refused or
//! a validation fails.
//!
//! The child gets none of the caller's `BUZZ_*` variables.

use std::process::{Command, Output};

use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

/// An admin host whose `resume` answers a typed 409 conflict with the current
/// state, whose `validate` answers a typed `failure`, and whose `retry`
/// answers for another request ID.
async fn admin_host() -> String {
    let app = Router::new().route(
        "/api/admin/v1/backfills/{id}/{action}",
        post(
            |Path((id, action)): Path<(String, String)>, Json(body): Json<Value>| async move {
                let request_id = body["requestId"].clone();
                match action.as_str() {
                    "resume" => (
                        StatusCode::CONFLICT,
                        Json(json!({
                            "requestId": request_id,
                            "outcome": "conflict",
                            "backfill": { "id": id, "state": "completed" },
                        })),
                    ),
                    "validate" => (
                        StatusCode::OK,
                        Json(json!({
                            "requestId": request_id,
                            "outcome": "failure",
                            "detail": "row count mismatch",
                            "backfill": { "id": id, "validation": { "outcome": "failure" } },
                        })),
                    ),
                    _ => (
                        StatusCode::OK,
                        Json(json!({
                            "requestId": "00000000-0000-4000-8000-000000000000",
                            "outcome": "applied",
                        })),
                    ),
                }
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn run(origin: &str, action: &str) -> Output {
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
        "backfill",
        action,
        "example.backfill",
    ]);
    tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_or_failed_control_prints_the_current_state_and_exits_5() {
    let origin = admin_host().await;
    for (action, outcome) in [("resume", "conflict"), ("validate", "failure")] {
        let output = run(&origin, action).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(5), "{action}; stderr: {stderr}");
        let printed: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{action} printed no JSON ({e}); stderr: {stderr}"));
        assert_eq!(printed["outcome"], outcome, "{action}");
        assert_eq!(printed["backfill"]["id"], "example.backfill", "{action}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_for_another_request_prints_nothing_and_exits_2() {
    let origin = admin_host().await;
    let output = run(&origin, "retry").await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        output.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_never_connects_stays_retryable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let output = run(&origin, "show").await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let error: Value = serde_json::from_str(stderr.lines().last().unwrap_or_default())
        .unwrap_or_else(|e| panic!("no JSON error ({e}); stderr: {stderr}"));
    assert_eq!(error["retryable"], true, "stderr: {stderr}");
    assert!(output.stdout.is_empty());
}
