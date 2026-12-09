//! Exercise submit, interruption, resumption and completion through the real CLI.
use axum::{
    extract::{Query, State},
    http::{StatusCode, Uri},
    response::{IntoResponse, Response},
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

#[path = "media_backfill/continuation.rs"]
mod continuation_postgres_tests;

#[derive(Default)]
struct Bucket {
    entries: Vec<(String, String, Value)>,
    unavailable: Option<String>,
    listings: usize,
    marker_keys: HashMap<String, String>,
    stale_null_listing: bool,
    cycle_markers: bool,
    receipt_gate: Option<tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<()>>>,
}

// S3-compatible services may include opaque cache state in continuation markers.
fn page_marker(end: usize) -> String {
    format!("page-{:020}", usize::MAX - end)
}

async fn s3(
    State(state): State<Arc<Mutex<Bucket>>>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if query.contains_key("versionId") {
        let gate = state.lock().unwrap().receipt_gate.clone();
        if let Some(gate) = gate {
            let (release, wait) = tokio::sync::oneshot::channel();
            gate.try_send(release).unwrap();
            wait.await.unwrap();
        }
    }
    let mut bucket = state.lock().unwrap();
    if query.contains_key("versions") {
        bucket.listings += 1;
        if bucket.cycle_markers {
            let key = if query.get("key-marker").is_some_and(|k| k == "A") {
                "B"
            } else {
                "A"
            };
            return (StatusCode::OK, format!("<ListVersionsResult><IsTruncated>true</IsTruncated><DeleteMarker><Key>_uploads/folder/</Key><VersionId>v1</VersionId></DeleteMarker><NextKeyMarker>{key}</NextKeyMarker></ListVersionsResult>")).into_response();
        }
        let start = query
            .get("key-marker")
            .map(|key| {
                if let Some(version) = query.get("version-id-marker") {
                    let cursor_key = &bucket.marker_keys[key];
                    let first = bucket.entries.partition_point(|(k, _, _)| k < cursor_key);
                    // Silo applies the version marker to the first object at or
                    // after the cursor key, even when the cursor object is gone.
                    let Some((first_key, _, _)) = bucket.entries.get(first) else {
                        return first;
                    };
                    let mut versions = bucket.entries[first..]
                        .iter()
                        .take_while(|(k, _, _)| k == first_key);
                    first
                        + versions
                            .position(|(_, v, _)| v == version)
                            .map_or(0, |i| i + 1)
                } else {
                    bucket.entries.partition_point(|(k, _, _)| k <= key)
                }
            })
            .unwrap_or(0);
        let max: usize = query["max-keys"].parse().unwrap();
        let end = (start + max).min(bucket.entries.len());
        let more = end < bucket.entries.len();
        let mut xml = format!("<ListVersionsResult><IsTruncated>{more}</IsTruncated>");
        for (key, version, body) in &bucket.entries[start..end] {
            if body.is_null() {
                xml += &format!(
                    "<DeleteMarker><Key>{key}</Key><VersionId>{version}</VersionId></DeleteMarker>"
                );
                continue;
            }
            let etag = if bucket.stale_null_listing {
                "old"
            } else {
                "current"
            };
            xml += &format!("<Version><Key>{key}</Key><VersionId>{version}</VersionId><ETag>&quot;{etag}&quot;</ETag><Size>500</Size></Version>");
        }
        if more {
            let (actual_key, version, _) = &bucket.entries[end - 1];
            let key = page_marker(end);
            xml += &format!("<NextKeyMarker>{key}</NextKeyMarker><NextVersionIdMarker>{version}</NextVersionIdMarker>");
            let actual_key = actual_key.clone();
            bucket.marker_keys.insert(key, actual_key);
        }
        return (StatusCode::OK, xml + "</ListVersionsResult>").into_response();
    }
    let key = uri.path().strip_prefix("/records/").unwrap();
    if bucket.unavailable.as_deref() == Some(key) {
        return (
            StatusCode::NOT_FOUND,
            "<Error><Code>NoSuchVersion</Code></Error>",
        )
            .into_response();
    }
    let (_, _, body) = bucket
        .entries
        .iter()
        .find(|(k, v, _)| k == key && Some(v) == query.get("versionId"))
        .unwrap();
    assert!(!body.is_null(), "a delete marker must never be fetched");
    ([("etag", r#""current""#)], body.to_string()).into_response()
}

async fn serve_bucket(bucket: Arc<Mutex<Bucket>>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(s3).with_state(bucket);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (endpoint, server)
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

async fn test_database() -> (String, PgPool) {
    let database = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap();
    let pool = PgPool::connect(&database).await.unwrap();
    (database, pool)
}

async fn create_community(pool: &PgPool, community: Uuid) {
    sqlx::query("INSERT INTO communities(id,host) VALUES ($1,$2)")
        .bind(community)
        .bind(format!("{community}.example"))
        .execute(pool)
        .await
        .unwrap();
}

async fn state(database: &str, endpoint: &str, args: &[&str]) -> Value {
    serde_json::from_str(&stdout(invoke(database, endpoint, args).await)).unwrap()
}

fn actor() -> String {
    nostr::Keys::generate().public_key().to_hex()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn resume_at_last_committed_community_and_relist_on_retry() {
    let (database, pool) = test_database().await;
    let mut communities = [Uuid::new_v4(), Uuid::new_v4()];
    communities.sort();
    for c in communities {
        create_community(&pool, c).await;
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
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket.clone()).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    assert_eq!(bucket.lock().unwrap().listings, 0);
    let failure = invoke(&database, &endpoint, &["run", &id, "--concurrency", "3"]).await;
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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn submit_saves_the_upload_window_for_every_run() {
    let (database, pool) = test_database().await;
    let community = Uuid::new_v4();
    create_community(&pool, community).await;
    // Model running a request several days after submission.
    let cutoff = 1_700_000_000_i64;
    let start = cutoff - 2 * 86_400;
    let actor = nostr::Keys::generate().public_key().to_hex();
    let timestamps = [start - 1, start, cutoff - 1, cutoff, cutoff + 1];
    let hashes: Vec<_> = (0..timestamps.len()).map(|i| format!("{i:064x}")).collect();
    let entries = timestamps
        .iter()
        .enumerate()
        .map(|(i, &at)| record(community, i as u8, &hashes[i], &actor, at))
        .collect();
    let (endpoint, server) = serve_bucket(Arc::new(Mutex::new(Bucket {
        entries,
        unavailable: None,
        ..Bucket::default()
    })))
    .await;
    for days in ["0", "-1", "1.5", "2147483648"] {
        let invalid = invoke(&database, &endpoint, &["submit", "--last-days", days]).await;
        assert_eq!(invalid.status.code(), Some(2));
    }
    for (submit, days, expected_inserted, expected_rows) in [
        (
            vec!["submit", "--last-days", "2"],
            Some(2),
            2,
            &hashes[1..3],
        ),
        (vec!["submit"], None, 1, &hashes[..3]),
    ] {
        let id = stdout(invoke(&database, &endpoint, &submit).await);
        sqlx::query("UPDATE media_backfill_requests SET cutoff=to_timestamp($2) WHERE id=$1")
            .bind(Uuid::parse_str(&id).unwrap())
            .bind(cutoff as f64)
            .execute(&pool)
            .await
            .unwrap();
        let partial: Value = serde_json::from_str(&stdout(
            invoke(
                &database,
                &endpoint,
                &["run", &id, "--batch-size", "1", "--max-batches", "1"],
            )
            .await,
        ))
        .unwrap();
        assert_eq!(partial["completed"], false);
        assert_eq!(partial["examined"], 1);
        assert_eq!(partial["last_days"], json!(days));
        let completed: Value =
            serde_json::from_str(&stdout(invoke(&database, &endpoint, &["run", &id]).await))
                .unwrap();
        assert_eq!(completed["completed"], true);
        assert_eq!(completed["inserted"], expected_inserted);
        assert_eq!(completed["examined"], 5);
        assert_eq!(completed["cutoff"], partial["cutoff"]);
        let actual: Vec<String> = sqlx::query_scalar(
            "SELECT sha256 FROM media_uploaders WHERE community_id=$1 ORDER BY sha256",
        )
        .bind(community)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(actual, expected_rows);
    }
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn calendar_dates_limit_import_across_bounded_runs() {
    let (database, pool) = test_database().await;
    // Noon UTC on March 2. Use leap day and the midnight following the end date.
    let feb29 = 1_709_164_800_i64;
    let mar2 = feb29 + 2 * 86_400;
    let cutoff = mar2 + 43_200;
    let timestamps = [
        feb29 - 1,
        feb29,
        mar2 - 1,
        mar2,
        cutoff - 1,
        cutoff,
        cutoff + 1,
    ];
    let hashes: Vec<_> = (0..timestamps.len()).map(|i| format!("{i:064x}")).collect();
    for (start, end, expected) in [
        (Some("2024-02-29"), Some("2024-03-01"), 1..3),
        (None, Some("2024-03-01"), 0..3),
        (Some("2024-02-29"), None, 1..5),
        (Some("2024-03-02"), Some("2024-03-02"), 3..5),
    ] {
        let community = Uuid::new_v4();
        create_community(&pool, community).await;
        let owner = actor();
        let entries = timestamps
            .iter()
            .enumerate()
            .map(|(i, &at)| record(community, i as u8, &hashes[i], &owner, at))
            .collect();
        let (endpoint, server) = serve_bucket(Arc::new(Mutex::new(Bucket {
            entries,
            ..Bucket::default()
        })))
        .await;
        let mut args = vec!["submit"];
        if let Some(start) = start {
            args.extend(["--st-date", start]);
        }
        if let Some(end) = end {
            args.extend(["--end-date", end]);
        }
        let id = stdout(invoke(&database, &endpoint, &args).await);
        sqlx::query("UPDATE media_backfill_requests SET cutoff=to_timestamp($2) WHERE id=$1")
            .bind(Uuid::parse_str(&id).unwrap())
            .bind(cutoff as f64)
            .execute(&pool)
            .await
            .unwrap();
        let paused = state(
            &database,
            &endpoint,
            &["run", &id, "--max-batches", "2", "--batch-size", "1"],
        )
        .await;
        assert_eq!(paused["examined"], 2);
        assert_eq!(paused["batches"], 2);
        assert_eq!(paused["completed"], false);
        assert_eq!(state(&database, &endpoint, &["inspect", &id]).await, paused);
        let done = state(&database, &endpoint, &["run", &id]).await;
        assert_eq!(done["st_date"], json!(start));
        assert_eq!(done["end_date"], json!(end));
        assert_eq!(done["cutoff"], paused["cutoff"]);
        assert_eq!(done["completed"], true);
        let actual: Vec<String> = sqlx::query_scalar(
            "SELECT sha256 FROM media_uploaders WHERE community_id=$1 ORDER BY sha256",
        )
        .bind(community)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(actual, hashes[expected]);
        assert_eq!(state(&database, &endpoint, &["run", &id]).await, done);
        server.abort();
    }
    for (args, reason) in [
        (vec!["--st_date", "2023-02-29"], "invalid value"),
        (
            vec!["--st_date", "2024-03-01", "--end_date", "2024-02-29"],
            "st_date must be",
        ),
        (
            vec!["--last-days", "1", "--end_date", "2024-03-01"],
            "cannot be used",
        ),
        (
            vec!["--last-days", "1", "--st_date", "2024-03-01"],
            "cannot be used",
        ),
    ] {
        let mut submit = vec!["submit"];
        submit.extend(args);
        let output = invoke(&database, "http://127.0.0.1", &submit).await;
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deletion_evidence_filters_only_the_covered_uploaders() {
    let (database, pool) = test_database().await;
    let mut communities = [Uuid::new_v4(), Uuid::new_v4()];
    communities.sort();
    let [design, other] = communities;
    for community in communities {
        create_community(&pool, community).await;
    }
    let global = actor();
    let scoped = actor();
    let submitted = actor();
    let bob = actor(); // No profile. His copy must survive every deletion filter.
    let mut actors = vec![
        global.clone(),
        scoped.clone(),
        submitted.clone(),
        bob.clone(),
    ];
    let mut expected = vec![
        (design, bob.clone()),
        (other, bob),
        (design, submitted.clone()),
        (other, submitted.clone()),
        (other, scoped.clone()),
    ];
    sqlx::query(
        "INSERT INTO user_deletion_fences(pubkey,request_id,scope_community_id,source_owner_pubkey)
                 VALUES ($1,gen_random_uuid(),NULL,NULL),($2,gen_random_uuid(),$3,$4)",
    )
    .bind(global)
    .bind(scoped)
    .bind(design)
    .bind(actor())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO entity_deletion_requests(target,requested_by,status) VALUES ($1,'test','submitted')")
        .bind(&submitted).execute(&pool).await.unwrap();
    for status in ["running", "retry_wait"] {
        let owner = actor();
        let agent = actor();
        sqlx::query("INSERT INTO users(community_id,pubkey,agent_owner_pubkey) VALUES ($1,decode($2,'hex'),decode($3,'hex'))")
            .bind(design).bind(&agent).bind(&owner).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO entity_deletion_requests(target,requested_by,status) VALUES ($1,'test',$2)")
            .bind(&owner).bind(status).execute(&pool).await.unwrap();
        expected.push((other, agent.clone()));
        actors.extend([owner, agent]);
    }
    let sha = format!("{:064x}", Uuid::new_v4().as_u128());
    let mut entries = Vec::new();
    for community in communities {
        for key in &actors {
            entries.push(record(community, entries.len() as u8, &sha, key, 1));
        }
    }
    let (endpoint, server) = serve_bucket(Arc::new(Mutex::new(Bucket {
        entries,
        ..Bucket::default()
    })))
    .await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let done = state(&database, &endpoint, &["run", &id]).await;
    expected.sort();
    let actual: Vec<(Uuid,String)> = sqlx::query_as("SELECT community_id, encode(pubkey,'hex') FROM media_uploaders WHERE sha256=$1 ORDER BY 1,2")
        .bind(&sha).fetch_all(&pool).await.unwrap();
    assert_eq!(actual, expected);
    assert_eq!(done["inserted"], expected.len());
    let db = buzz_db::Db::from_pool(pool);
    let targets = db
        .user_media_targets(buzz_db::Scope::Fleet, &submitted)
        .await
        .unwrap();
    assert_eq!(
        db.user_media_candidates(buzz_db::Scope::Fleet, &targets, "", 10)
            .await
            .unwrap(),
        vec![(sha, true)]
    );
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mutable_null_version_retries_without_losing_the_retained_upload() {
    let (database, pool) = test_database().await;
    let community = Uuid::new_v4();
    create_community(&pool, community).await;
    let sha = format!("{:064x}", Uuid::new_v4().as_u128());
    let owner = actor();
    let (key, _, receipt) = record(community, 1, &sha, &owner, 1);
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![
            (key.clone(), "deleted".into(), Value::Null),
            (key.clone(), "null".into(), receipt),
        ],
        stale_null_listing: true,
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket.clone()).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let args = ["run", &id, "--batch-size", "1", "--max-batches", "1"];
    let paused = state(&database, &endpoint, &args).await;
    assert_eq!(paused["examined"], 1);
    assert_eq!(paused["inserted"], 0);
    let failure = invoke(&database, &endpoint, &args).await;
    assert!(!failure.status.success());
    assert!(
        String::from_utf8_lossy(&failure.stderr).contains(&format!("read upload record {key}")),
        "{failure:?}"
    );
    let failed = state(&database, &endpoint, &["inspect", &id]).await;
    assert!(failed["last_error"].as_str().unwrap().contains(&key));
    for field in [
        "key_marker",
        "version_marker",
        "batches",
        "examined",
        "inserted",
        "completed",
    ] {
        assert_eq!(failed[field], paused[field], "{field}");
    }
    bucket.lock().unwrap().stale_null_listing = false;
    let done = state(&database, &endpoint, &args).await;
    assert_eq!(done["completed"], true);
    assert_eq!(done["inserted"], 1);
    assert_eq!(done["examined"], 2);
    assert!(done["last_error"].is_null());
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT encode(pubkey,'hex') FROM media_uploaders WHERE community_id=$1 AND sha256=$2",
    )
    .bind(community)
    .bind(sha)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![owner]);
    server.abort();
}
