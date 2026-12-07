//! Exercise submit, interruption, resumption and completion through the real CLI.
use axum::{
    extract::{Query, State},
    http::{StatusCode, Uri},
    Router,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    process::Output,
    sync::{Arc, Mutex},
};
use tokio::process::Command;
use uuid::Uuid;

struct Bucket {
    entries: Vec<(String, String, Value)>,
    unavailable: Option<String>,
    listings: usize,
}

// S3-compatible services may include opaque cache state in continuation markers.
fn page_marker(end: usize) -> String {
    format!("page-{:020}", usize::MAX - end)
}

async fn s3(
    State(state): State<Arc<Mutex<Bucket>>>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> (StatusCode, String) {
    let mut bucket = state.lock().unwrap();
    if query.contains_key("versions") {
        bucket.listings += 1;
        let start = query
            .get("key-marker")
            .map(|key| {
                if let Some(version) = query.get("version-id-marker") {
                    let end = bucket
                        .entries
                        .iter()
                        .position(|(_, v, _)| v == version)
                        .unwrap()
                        + 1;
                    assert_eq!(key, &page_marker(end));
                    end
                } else {
                    bucket.entries.partition_point(|(k, _, _)| k <= key)
                }
            })
            .unwrap_or(0);
        let max: usize = query["max-keys"].parse().unwrap();
        let end = (start + max).min(bucket.entries.len());
        let more = end < bucket.entries.len();
        let mut xml = format!("<ListVersionsResult><IsTruncated>{more}</IsTruncated>");
        for (key, version, _) in &bucket.entries[start..end] {
            xml += &format!("<Version><Key>{key}</Key><VersionId>{version}</VersionId><Size>500</Size></Version>");
        }
        if more {
            let (_, version, _) = &bucket.entries[end - 1];
            let key = page_marker(end);
            xml += &format!("<NextKeyMarker>{key}</NextKeyMarker><NextVersionIdMarker>{version}</NextVersionIdMarker>");
        }
        return (StatusCode::OK, xml + "</ListVersionsResult>");
    }
    let key = uri.path().strip_prefix("/records/").unwrap();
    if bucket.unavailable.as_deref() == Some(key) {
        return (StatusCode::NOT_FOUND, String::new());
    }
    let (_, _, body) = bucket
        .entries
        .iter()
        .find(|(k, v, _)| k == key && Some(v) == query.get("versionId"))
        .unwrap();
    (StatusCode::OK, body.to_string())
}

async fn invoke(database: &str, endpoint: &str, args: &[&str]) -> Output {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_buzz_admin")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-admin").into());
    Command::new(binary)
        .arg("media-backfill")
        .args(args)
        .env("DATABASE_URL", database)
        .env("BUZZ_S3_ENDPOINT", endpoint)
        .env("BUZZ_S3_BUCKET", "records")
        .env("BUZZ_S3_ACCESS_KEY", "test")
        .env("BUZZ_S3_SECRET_KEY", "test-secret")
        .env("BUZZ_S3_ADDRESSING_STYLE", "path")
        .output()
        .await
        .unwrap()
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn record(community: Uuid, event: u8, sha: &str, actor: &str, at: i64) -> (String, String, Value) {
    let id = format!("{event:026}");
    (
        format!("_uploads/{community}/{sha}/{id}.json"),
        format!("v{event}"),
        json!({
            "version":1,"event_id":id,"sha256":sha,"ext":"png","mime_type":"image/png","size":42,
            "uploaded_at":at,"community_id":community,"community_host":"test.example","uploader_id":actor,"uploader_npub":"unused"
        }),
    )
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn resume_at_last_committed_community_and_relist_on_retry() {
    let database = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap();
    let pool = PgPool::connect(&database).await.unwrap();
    let mut communities = [Uuid::new_v4(), Uuid::new_v4()];
    communities.sort();
    for c in communities {
        sqlx::query("INSERT INTO communities(id,host) VALUES ($1,$2)")
            .bind(c)
            .bind(format!("{c}.example"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let a = nostr::Keys::generate().public_key().to_hex();
    let b = nostr::Keys::generate().public_key().to_hex();
    let sha = format!("{:064x}", Uuid::new_v4().as_u128());
    // No profile is required for historical proof. Only explicit evidence
    // of erasure excludes a claim, and agent erasure is community scoped.
    let erased = nostr::Keys::generate().public_key().to_hex();
    let deletion: Uuid = sqlx::query_scalar(
        "INSERT INTO entity_deletion_requests(target, requested_by, status)
         VALUES ($1, 'test', 'completed') RETURNING id",
    )
    .bind(&erased)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO entity_deletion_stage_history(request_id, target_community_id, stage, metadata_json)
         VALUES ($1, $2, 'purge_profile', $3)",
    )
    .bind(deletion)
    .bind(communities[1])
    .bind(json!({"result":{"record":"delete_complete","target_pubkeys":[erased,b]}}))
    .execute(&pool)
    .await
    .unwrap();
    let first = record(communities[0], 1, &sha, &a, 1);
    let second = record(communities[0], 2, &sha, &b, 1);
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![
            first,
            second.clone(),
            record(communities[0], 3, &sha, &a, 1),
            record(
                communities[0],
                4,
                &sha,
                &nostr::Keys::generate().public_key().to_hex(),
                i64::MAX,
            ),
            record(communities[1], 5, &sha, &a, 1),
            record(communities[1], 6, &sha, &erased, 1),
            record(communities[1], 7, &sha, &b, 1),
        ],
        unavailable: Some(record(communities[1], 5, &sha, &a, 1).0),
        listings: 0,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(s3).with_state(bucket.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    assert_eq!(bucket.lock().unwrap().listings, 0);
    let failure = invoke(&database, &endpoint, &["run", &id]).await;
    assert!(!failure.status.success());
    let inspect: Value = serde_json::from_str(&stdout(
        invoke(&database, &endpoint, &["inspect", &id]).await,
    ))
    .unwrap();
    assert_eq!(inspect["batches"], 0);
    assert!(inspect["last_error"]
        .as_str()
        .unwrap()
        .contains("read upload record"));
    assert_eq!(inspect["examined"], 4);
    assert_eq!(inspect["inserted"], 2);
    assert_eq!(
        inspect["key_marker"],
        record(communities[0], 4, &sha, &a, 1).0
    );
    let c = nostr::Keys::generate().public_key().to_hex();
    {
        let mut bucket = bucket.lock().unwrap();
        assert_eq!(bucket.listings, 1);
        bucket.unavailable = None;
        bucket
            .entries
            .insert(4, record(communities[1], 0, &sha, &c, 1));
    }
    let partial: Value = serde_json::from_str(&stdout(
        invoke(
            &database,
            &endpoint,
            &["run", &id, "--max-batches", "1", "--batch-size", "1"],
        )
        .await,
    ))
    .unwrap();
    assert_eq!(partial["inserted"], 3);
    assert_eq!(partial["completed"], false);
    let finished = stdout(invoke(&database, &endpoint, &["run", &id, "--batch-size", "1"]).await);
    let state: Value = serde_json::from_str(&finished).unwrap();
    assert_eq!(state["completed"], true);
    assert_eq!(state["inserted"], 4);
    assert_eq!(state["examined"], 8);
    assert_eq!(state["last_error"], Value::Null);
    let rows: Vec<(Uuid,String)> = sqlx::query_as(
        "SELECT community_id, encode(pubkey,'hex') FROM media_uploaders WHERE sha256=$1 ORDER BY 1,2")
        .bind(&sha).fetch_all(&pool).await.unwrap();
    let mut expected = vec![
        (communities[0], a.clone()),
        (communities[0], b),
        (communities[1], a),
        (communities[1], c),
    ];
    expected.sort();
    assert_eq!(rows, expected);
    assert_eq!(
        stdout(invoke(&database, &endpoint, &["run", &id]).await),
        finished
    );
    server.abort();
}
