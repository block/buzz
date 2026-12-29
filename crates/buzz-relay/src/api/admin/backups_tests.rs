//! The backup admin routes and the background verify, through the
//! production router on the test database.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use super::super::backfills::postgres_tests::signed;
use super::super::postgres_tests::{
    nip98_state_with_real_pool, test_operator_keys, TrackingReplayGuard,
};
use crate::state::AppState;
use crate::test_support::database_url;

async fn state_with(backup_dir: Option<&Path>) -> Arc<AppState> {
    let pool = sqlx::PgPool::connect(&database_url())
        .await
        .expect("connect to test DB");
    let mut state = nip98_state_with_real_pool(pool).await;
    let inner = Arc::get_mut(&mut state).expect("unique state");
    let mut config = (*inner.config).clone();
    config.backup_dir = backup_dir.map(Path::to_path_buf);
    inner.config = Arc::new(config);
    inner.nip98_replay = Arc::new(TrackingReplayGuard::new());
    state
}

/// A finished-looking backup folder: a manifest and nothing it lists.
fn write_backup(root: &Path, id: &str) {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).expect("backup dir");
    let manifest = json!({
        "id": id, "format": 1, "createdAt": "2026-12-29T19:00:00Z",
        "buzzVersion": "test", "schemaVersion": 1, "migrationSet": "x", "postgresVersion": "17.2",
        "pgDumpVersion": "17.2", "objectCount": 0, "sizeBytes": 0,
        "keepSeparately": ["BUZZ_RELAY_PRIVATE_KEY"],
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).expect("manifest");
}

/// A fresh id per run, so runs sharing the test database don't collide.
fn unique_id() -> String {
    let secs = 1_000_000_000 + (Uuid::new_v4().as_u128() % 2_000_000_000) as i64;
    buzz_backup::backup_id(chrono::DateTime::from_timestamp(secs, 0).expect("time"))
}

async fn verify(state: &Arc<AppState>, id: &str, request_id: Uuid) -> (StatusCode, Value) {
    let keys = test_operator_keys();
    let body = json!({ "requestId": request_id }).to_string();
    signed(
        state,
        &keys,
        "POST",
        &format!("/backups/{id}/verify"),
        Some(body),
    )
    .await
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backup_routes_refuse_without_storage() {
    let keys = test_operator_keys();
    let state = state_with(None).await;
    let (status, body) = signed(&state, &keys, "GET", "/backups", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "backups_not_configured");

    let missing = tempfile::tempdir().expect("tempdir").path().join("gone");
    let state = state_with(Some(&missing)).await;
    for path in ["/backups", "/backups/20261229T190000Z"] {
        let (status, body) = signed(&state, &keys, "GET", path, None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(body["error"]["code"], "backup_storage_unavailable");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backup_verify_replays_refuses_and_records_results() {
    let keys = test_operator_keys();
    let root = tempfile::tempdir().expect("tempdir");
    let (id, other) = (unique_id(), unique_id());
    write_backup(root.path(), &id);
    write_backup(root.path(), &other);
    std::fs::create_dir(root.path().join(".20261229T190000Z.partial")).expect("partial");
    let state = state_with(Some(root.path())).await;

    let (status, body) = signed(&state, &keys, "GET", &format!("/backups/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["verify"]["state"], "never");
    assert_eq!(body["verify"]["findings"], json!([]));
    assert_eq!(body["verify"]["truncated"], false);
    assert_eq!(body["location"], id.as_str());
    assert_eq!(
        body["manifest"]["keepSeparately"][0],
        "BUZZ_RELAY_PRIVATE_KEY"
    );

    let first = Uuid::new_v4();
    let (status, body) = verify(&state, &id, first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (body["outcome"].clone(), body["replayed"].clone()),
        (json!("started"), json!(false))
    );
    assert_eq!(body["backup"]["verify"]["state"], "running");
    let (status, body) = verify(&state, &id, first).await;
    assert_eq!(
        (status, body["replayed"].clone()),
        (StatusCode::OK, json!(true))
    );

    let busy = Uuid::new_v4();
    let (status, body) = verify(&state, &id, busy).await;
    assert_eq!(
        (status, body["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("backup_verify_running"))
    );
    let (status, body) = verify(&state, &id, busy).await;
    assert_eq!(
        (status, body["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("backup_verify_running"))
    );
    let (status, body) = verify(&state, &other, first).await;
    assert_eq!(
        (status, body["error"]["code"].clone()),
        (StatusCode::CONFLICT, json!("request_id_reused"))
    );
    let (status, body) = verify(&state, "20000101T000000Z", Uuid::new_v4()).await;
    assert_eq!(
        (status, body["error"]["code"].clone()),
        (StatusCode::NOT_FOUND, json!("backup_not_found"))
    );
    let (status, _) = verify(&state, &id, Uuid::nil()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A crashed verifier's claim expires and the next one takes the run over;
    // the stale claim can no longer record a result.
    let stale = state
        .db
        .claim_backup_verify(Duration::ZERO)
        .await
        .expect("claim");
    let stale = stale.filter(|c| c.backup_id == id);
    let cancel = tokio_util::sync::CancellationToken::new();
    let worker = tokio::spawn(crate::backup_verify::run(
        state.db.clone(),
        root.path().to_path_buf(),
        cancel.clone(),
    ));
    let detail = loop {
        let (_, body) = signed(&state, &keys, "GET", &format!("/backups/{id}"), None).await;
        if body["verify"]["state"] != "running" {
            break body;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    cancel.cancel();
    worker.await.expect("worker");
    if let Some(stale) = stale {
        assert!(!state
            .db
            .finish_backup_verify(&stale, true, json!([]), false, None)
            .await
            .expect("finish"));
    }
    // No SHA256SUMS: the run fails with a sanitized finding, no paths.
    assert_eq!(detail["verify"]["state"], "failed");
    assert_eq!(detail["verify"]["requestId"], first.to_string());
    let findings = detail["verify"]["findings"].as_array().expect("findings");
    assert!(!findings.is_empty());
    assert!(!detail
        .to_string()
        .contains(&root.path().display().to_string()));

    let (status, body) = signed(&state, &keys, "GET", "/backups", None).await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = body["backups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    let mut expected = vec![id.as_str(), other.as_str()];
    expected.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(ids, expected);
    assert!(body.get("cursor").is_none());
}
