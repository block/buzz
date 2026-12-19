#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

use axum::{routing::post, Router};
use serde_json::{json, Value};
use std::{process::Output, time::Duration};
use tokio::process::Command;

#[tokio::test]
async fn social_reads_honor_output_format() {
    let event = json!({
        "id": "a".repeat(64),
        "pubkey": "b".repeat(64),
        "kind": 1,
        "content": "hello",
        "created_at": 123,
        "tags": [["auth", "c".repeat(64), "kind=1", "d".repeat(128)]],
        "sig": "e".repeat(128),
    });
    let response = json!([event]).to_string();
    let id = "a".repeat(64);

    for args in social_reads(&id) {
        for (format, env_format) in [
            (Some("json"), Some("agent")),
            (Some("compact"), Some("agent")),
            (Some("agent"), None),
            (None, Some("agent")),
            (None, None),
        ] {
            let output = run_social(&args, &response, format, env_format).await;
            assert!(
                output.status.success(),
                "{args:?} {format:?} {env_format:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            let expected = match format.or(env_format) {
                Some("json") | None => event.clone(),
                Some("compact") => json!({
                    "id": event["id"],
                    "content": "hello",
                    "created_at": 123,
                }),
                _ => {
                    let mut projected = event.clone();
                    projected.as_object_mut().unwrap().remove("sig");
                    projected["tags"] = json!([["auth", "c".repeat(64)]]);
                    projected
                }
            };
            assert_eq!(actual, json!([expected]), "{args:?} {format:?}");
        }
    }
}

#[tokio::test]
async fn social_reads_reject_invalid_query_responses() {
    let id = "a".repeat(64);
    for args in social_reads(&id) {
        for body in [r#"{"error":"unavailable"}"#, "["] {
            let output = run_social(&args, body, None, None).await;
            assert_eq!(output.status.code(), Some(2), "{args:?} {body}");
            assert!(output.stdout.is_empty(), "{args:?} {body}");
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["error"], "protocol_error");
            assert!(error["message"]
                .as_str()
                .unwrap()
                .contains("invalid /query response"));
        }
    }
}

#[tokio::test]
async fn social_reads_accept_an_empty_query_result() {
    let id = "a".repeat(64);
    for args in social_reads(&id) {
        let output = run_social(&args, "[]", None, None).await;
        assert!(output.status.success(), "{args:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([])
        );
    }
}

fn social_reads(id: &str) -> [Vec<&str>; 4] {
    [
        vec!["event", "--event", id],
        vec!["notes", "--pubkey", id],
        vec!["contacts", "--pubkey", id],
        vec!["list", "--pubkey", id, "--kind", "10000"],
    ]
}

async fn run_social(
    args: &[&str],
    response: &str,
    format: Option<&str>,
    env_format: Option<&str>,
) -> Output {
    let body = response.to_owned();
    let app = Router::new().route(
        "/query",
        post(move || async move { ([("content-type", "application/json")], body) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut command = Command::new(env!("CARGO_BIN_EXE_buzz"));
    command
        .env_clear()
        .args(["--relay", &relay, "--private-key", &"1".repeat(64)])
        .kill_on_drop(true);
    if let Some(format) = format {
        command.args(["--format", format]);
    }
    if let Some(env_format) = env_format {
        command.env("BUZZ_OUTPUT_FORMAT", env_format);
    }
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        command.arg("social").args(args).output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    output
}
