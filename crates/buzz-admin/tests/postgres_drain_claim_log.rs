//! The scheduled deletion drain reports, on stderr, a request it blocks at
//! claim, and keeps stdout and its exit code unchanged.

use std::time::Duration;

use buzz_db::deletion::{FrozenInventory, KeyStreamDigest, PrefixManifest, StorageManifest};
use buzz_db::{Db, DbConfig, Scope};
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use tokio::process::Command;
use tokio::time::timeout;
use uuid::Uuid;

fn empty_prefix(prefix: String) -> PrefixManifest {
    PrefixManifest {
        prefix,
        object_count: 0,
        total_bytes: 0,
        keys_digest: KeyStreamDigest::new().finish().0,
    }
}

/// Catalog drift blocks the drain's claim. The real binary still exits 0 and
/// prints nothing on stdout, and its stderr carries one JSON warning that
/// names the request and the reason it now records.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn drain_reports_a_request_it_blocks_at_claim_on_stderr() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("run through scripts/postgres-test-run.sh for an isolated database");
    let db = Db::new(&DbConfig {
        database_url: url.clone(),
        max_connections: 2,
        min_connections: 0,
        ..DbConfig::default()
    })
    .await
    .expect("connect");
    let store = db.deletion_store();
    let host = format!("deletion-{}.example", Uuid::new_v4().simple());
    let community = db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("create community");
    let submitted = store
        .submit(Some(&host), "test-operator", Some("drain log test"), None)
        .await
        .expect("submit");
    let inventory = FrozenInventory {
        schema: store
            .inventory_schema(community.id)
            .await
            .expect("schema inventory"),
        storage: StorageManifest {
            version: 4,
            prefixes: vec![
                empty_prefix(format!("_meta/{}/", community.id)),
                empty_prefix(format!("_uploads/{}/", community.id)),
                empty_prefix(format!("repos/{}/", community.id)),
            ],
        },
    };
    let request = store
        .freeze_inventory(submitted.id, &inventory)
        .await
        .expect("freeze inventory");
    store
        .approve(request.id, "approver", None)
        .await
        .expect("approve");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("test DB");
    sqlx::query("DROP TABLE search_backfill")
        .execute(&pool)
        .await
        .expect("drop a listed table");

    // nextest relocates executables when extracting a test archive. Keep the
    // compile-time Cargo path only as the fallback for local cargo test runs.
    let binary = std::env::var_os("NEXTEST_BIN_EXE_buzz_admin")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-admin").into());
    // An idle or blocked drain never reaches Redis or S3, so neither endpoint
    // needs to exist.
    let output = timeout(
        Duration::from_secs(60),
        Command::new(binary)
            .args(["deletions", "drain", "--executor-id", "drain-log-test"])
            .env_clear()
            .env("DATABASE_URL", &url)
            .env("BUZZ_S3_ENDPOINT", "http://127.0.0.1:9")
            .env("REDIS_URL", "redis://127.0.0.1:9")
            .env("BUZZ_S3_BUCKET", "test-bucket")
            .env("BUZZ_S3_REGION", "us-east-1")
            .env("BUZZ_S3_ACCESS_KEY", "test-access-key")
            .env("BUZZ_S3_SECRET_KEY", "test-secret-key")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("drain finishes")
    .expect("run drain");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.trim().is_empty(), "stdout stays clean: {stdout}");
    let reason = store
        .get(request.id)
        .await
        .expect("load request")
        .blocked_reason
        .expect("the drain blocked the request");
    let warnings: Vec<Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["target"] == "buzz_db::store::deletion")
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    let fields = &warnings[0]["fields"];
    assert_eq!(warnings[0]["level"], "WARN");
    assert_eq!(
        fields["message"],
        "community deletion request blocked at claim"
    );
    assert_eq!(fields["request_id"], request.id.to_string());
    assert_eq!(fields["blocked_reason"], reason.as_str());
}
