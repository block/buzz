//! Shared assertions for the inventory CLI and persisted workflow.

use serde_json::Value;
use std::process::Output;
use tokio::process::Command;

async fn workflow_output(url: &str, args: &[&str]) -> Output {
    workflow_output_with_identity(url, args, None).await
}

async fn workflow_output_with_identity(url: &str, args: &[&str], base: Option<&str>) -> Output {
    let mut command = Command::new(super::admin_binary());
    for (name, route) in [
        ("BLOCK", "block-access"),
        ("DELETE_ACCOUNT", "delete-account"),
    ] {
        let key = format!("BUZZ_USER_DELETION_IDENTITY_{name}_URL");
        command.env_remove(&key);
        if let Some(base) = base {
            command.env(key, format!("{base}/{route}"));
        }
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        command
            .arg("user-deletions")
            .args(args)
            .env("DATABASE_URL", url)
            .env_remove("BUZZ_RELAY_PRIVATE_KEY")
            .env("BUZZ_DB_POOL_SIZE", "1")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

pub async fn workflow_cli(url: &str, args: &[&str], success: bool) -> Value {
    let output = workflow_output(url, args).await;
    assert_eq!(
        output.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if success {
        serde_json::from_slice(&output.stdout).unwrap()
    } else {
        Value::Null
    }
}

async fn workflow_refuses(url: &str, args: &[&str], expected: &str) {
    let output = workflow_output(url, args).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
    assert!(stderr.contains(expected), "{args:?}: {stderr}");
}

pub async fn step_real_workflow_past_gate(url: &str, id: &str) -> Value {
    let approved = workflow_cli(url, &["inspect", id], true).await;
    assert_eq!(approved["status"], "approved");
    assert!(approved["stage_history"].as_array().unwrap().is_empty());
    workflow_refuses(
        url,
        &["run", id, "--next-step"],
        "workflow execution requires --delete",
    )
    .await;
    // Refusing the missing flag must happen before claiming or initializing.
    assert_eq!(workflow_cli(url, &["inspect", id], true).await, approved);

    let path = std::env::temp_dir().join(format!("buzz-cli-rows-{}.ndjson", uuid::Uuid::new_v4()));
    let report = path.to_str().unwrap();
    workflow_refuses(
        url,
        &["run", id, "--delete", "--write-row-ids", report],
        "trusted relay signer",
    )
    .await;
    assert!(!path.exists());
    let output = workflow_output(
        url,
        &[
            "run",
            id,
            "--read-only",
            "--next-step",
            "--write-row-ids",
            report,
        ],
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let preview: Value = serde_json::from_slice(&output.stdout).unwrap();
    let preview_id = preview["id"].as_str().unwrap();
    assert_ne!(preview_id, id);
    let header: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(header["request_id"], preview_id);
    assert_eq!(header["mode"], "read-only");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        workflow_cli(url, &["inspect", preview_id], true).await,
        preview
    );
    assert_eq!(preview["inventory_digest"], approved["inventory_digest"]);
    assert_eq!(preview["approvals"], serde_json::json!([]));
    assert_eq!(preview["stage_history"][0]["status"], "completed");
    let invalid_report = path.join("missing-parent.ndjson");
    let failed = workflow_output(
        url,
        &[
            "run",
            id,
            "--read-only",
            "--write-row-ids",
            invalid_report.to_str().unwrap(),
        ],
    )
    .await;
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    let (_, message) = stderr.split_once("preview request ").expect(&stderr);
    let (failed_id, cause) = message.split_once(": ").unwrap();
    assert!(!cause.trim().is_empty());
    assert_ne!(failed_id, preview_id);
    let failed_preview = workflow_cli(url, &["inspect", failed_id], true).await;
    assert_eq!(
        failed_preview["inventory_digest"],
        approved["inventory_digest"]
    );
    // A preview ID resumes that preview instead of creating another.
    let resumed = workflow_cli(
        url,
        &[
            "run",
            failed_id,
            "--read-only",
            "--next-step",
            "--write-row-ids",
            report,
        ],
        true,
    )
    .await;
    assert_eq!(resumed["id"], failed_id);
    assert_eq!(resumed["stage_history"][0]["status"], "completed");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(workflow_cli(url, &["inspect", id], true).await, approved);
    let signer = nostr::Keys::generate().public_key().to_hex();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1/identity", listener.local_addr().unwrap());
    let route = axum::Router::new().route("/v1/identity/block-access",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            axum::Json(serde_json::json!({"request_id":body["request_id"], "pubkey":body["pubkey"],
                "identity_blocked":true, "identity_revoked":true,"revoked_at":"2026-11-18T23:00:00Z"}))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, route).await.unwrap() });
    let early = workflow_output_with_identity(
        url,
        &[
            "run",
            id,
            "--delete",
            "--cleanup-verified",
            "--relay-pubkey",
            &signer,
        ],
        Some(&base),
    )
    .await;
    assert!(!early.status.success());
    assert!(String::from_utf8_lossy(&early.stderr).contains("verify cleanup after"));
    assert_eq!(workflow_cli(url, &["inspect", id], true).await, approved);
    let output = workflow_output_with_identity(
        url,
        &[
            "run",
            id,
            "--delete",
            "--next-step",
            "--relay-pubkey",
            &signer,
            "--write-row-ids",
            report,
        ],
        Some(&base),
    )
    .await;
    server.abort();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stepped: Value = serde_json::from_slice(&output.stdout).unwrap();
    let header: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(header["request_id"], id);
    std::fs::remove_file(path).unwrap();
    assert_eq!(stepped["status"], "running");
    let stages = stepped["stage_history"].as_array().unwrap();
    assert_eq!(stages.len(), 2);
    assert_eq!(stages[0]["stage"], "gate_user");
    assert_eq!(stages[0]["status"], "completed");
    assert_eq!(
        stages[0]["metadata_json"]["result"]["identity_receipt"]["pubkey"],
        approved["target"]
    );
    assert_eq!(stages[1]["stage"], "wait_for_draining");
    assert_eq!(stages[1]["status"], "pending");
    assert_eq!(stages[1]["is_current"], true);
    assert!(stepped["execution"]["lease_owner"].is_null());
    stepped
}
