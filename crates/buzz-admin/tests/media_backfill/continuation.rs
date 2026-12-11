use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleted_version_cursor_does_not_skip_the_next_receipt() {
    let (database, pool) = test_database().await;
    for count in [2, 3] {
        let community = Uuid::new_v4();
        create_community(&pool, community).await;
        let owner = actor();
        let entries: Vec<_> = (1..=count)
            .map(|i| {
                let (key, _, body) = record(community, i, &format!("{i:064x}"), &owner, 1);
                (key, "null".to_owned(), body)
            })
            .collect();
        let first_key = entries[0].0.clone();
        let bucket = Arc::new(Mutex::new(Bucket {
            entries,
            ..Bucket::default()
        }));
        let (endpoint, server) = serve_bucket(bucket.clone()).await;
        let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
        let paused = state(
            &database,
            &endpoint,
            &["run", &id, "--batch-size", "1", "--max-batches", "1"],
        )
        .await;
        assert_eq!(paused["last_object_key"], first_key);
        assert_eq!(paused["key_marker"], page_marker(1));
        assert_eq!(paused["version_marker"], "null");
        assert_eq!(paused["examined"], 1);
        bucket.lock().unwrap().entries.remove(0);
        let done = state(&database, &endpoint, &["run", &id]).await;
        assert_eq!(done["completed"], true);
        assert_eq!(done["examined"], count);
        assert_eq!(done["inserted"], count);
        let rows: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM media_uploaders WHERE community_id=$1 AND pubkey=decode($2,'hex') ORDER BY sha256")
            .bind(community).bind(&owner).fetch_all(&pool).await.unwrap();
        assert_eq!(
            rows,
            (1..=count).map(|i| format!("{i:064x}")).collect::<Vec<_>>()
        );
        server.abort();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn version_cursor_keeps_remaining_versions_of_the_same_receipt() {
    let (database, pool) = test_database().await;
    let community = Uuid::new_v4();
    create_community(&pool, community).await;
    let sha = "a".repeat(64);
    let latest = record(community, 1, &sha, &actor(), 1);
    let mut original = record(community, 1, &sha, &actor(), 1);
    original.1 = "null".into();
    let (endpoint, server) = serve_bucket(Arc::new(Mutex::new(Bucket {
        entries: vec![latest, original],
        ..Bucket::default()
    })))
    .await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let args = ["run", &id, "--max-batches", "1", "--batch-size", "1"];
    assert_eq!(state(&database, &endpoint, &args).await["inserted"], 1);
    let done = state(&database, &endpoint, &args).await;
    assert_eq!(done["completed"], true);
    assert_eq!(done["examined"], 2);
    assert_eq!(done["inserted"], 2);
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn popular_file_and_later_community_import_only_uploaders() {
    let (database, pool) = test_database().await;
    let mut communities = [Uuid::new_v4(), Uuid::new_v4()];
    communities.sort();
    for community in communities {
        create_community(&pool, community).await;
    }
    let [first, second] = communities;
    let sha = "a".repeat(64);
    let picture = format!("https://{first}.example/media/{sha}.png");
    sqlx::query(
        "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
         SELECT $1, sha256(i::text::bytea), sha256(i::text::bytea), now(), 0, '[]',
                jsonb_build_object('picture',$2::text)::text, decode(repeat('00',64),'hex')
         FROM generate_series(1,1025) AS i",
    )
    .bind(first)
    .bind(picture)
    .execute(&pool)
    .await
    .unwrap();
    // A second, ordinary published file would create a marker even with a faster lookup.
    sqlx::query("UPDATE communities SET icon=$2 WHERE id=$1")
        .bind(second)
        .bind(format!("/media/{sha}.png"))
        .execute(&pool)
        .await
        .unwrap();
    let owner = actor();
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![
            record(first, 1, &sha, &owner, 1),
            record(second, 2, &sha, &owner, 1),
        ],
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let done = state(&database, &endpoint, &["run", &id]).await;
    assert_eq!(done["completed"], true);
    assert_eq!(done["inserted"], 2);
    for community in communities {
        let (uploaders, publications): (i64,i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM media_uploaders WHERE community_id=$1 AND sha256=$2 AND pubkey=decode($3,'hex')),
                    (SELECT count(*) FROM media_publications WHERE community_id=$1 AND sha256=$2)"
        ).bind(community).bind(&sha).bind(&owner).fetch_one(&pool).await.unwrap();
        assert_eq!((uploaders, publications), (1, 0));
    }
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn closed_communities_do_not_strand_active_uploaders() {
    let (database, pool) = test_database().await;
    let mut ids = std::array::from_fn(|_| Uuid::new_v4());
    ids.sort();
    let [missing, tombstoned, quiescing, fenced, active] = ids;
    for id in [tombstoned, quiescing, fenced, active] {
        create_community(&pool, id).await;
    }
    sqlx::query("UPDATE communities SET deletion_state='tombstone', deleted_at=now() WHERE id=$1")
        .bind(tombstoned)
        .execute(&pool)
        .await
        .unwrap();
    for (id, state) in [(quiescing, "quiescing"), (fenced, "fenced")] {
        sqlx::query("UPDATE communities SET deletion_state=$2 WHERE id=$1")
            .bind(id)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
    }
    // Client admission gates still permit maintenance on an active community.
    sqlx::query(
        "UPDATE communities SET require_relay_membership=true, requires_nip_fi=true WHERE id=$1",
    )
    .bind(active)
    .execute(&pool)
    .await
    .unwrap();
    let sha = format!("{:064x}", Uuid::new_v4().as_u128());
    let owner = actor();
    let mut missing_receipt = record(missing, 0, &sha, &owner, 1);
    missing_receipt.2 = json!({});
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![
            missing_receipt,
            record(tombstoned, 1, &sha, &owner, 1),
            record(quiescing, 2, &sha, &owner, 1),
            record(fenced, 3, &sha, &owner, 1),
            record(active, 4, &sha, &owner, 1),
            ("_uploads/README".into(), "v4".into(), json!("unrelated")),
        ],
        ..Bucket::default()
    }));
    bucket.lock().unwrap().entries.sort_by(|a, b| a.0.cmp(&b.0));
    let (endpoint, server) = serve_bucket(bucket).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let output = invoke(&database, &endpoint, &["run", &id]).await;
    let log = String::from_utf8(output.stderr.clone()).unwrap();
    let skips: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("Skipped "))
        .collect();
    assert_eq!(
        skips,
        [missing, tombstoned, quiescing, fenced]
            .map(|id| format!("Skipped unavailable community {id} (entries: 1)"))
    );
    let done: Value = serde_json::from_str(&stdout(output)).unwrap();
    assert_eq!(done["completed"], true);
    assert_eq!(done["examined"], 6);
    assert_eq!(done["inserted"], 1);
    assert_eq!(done["skipped_community_entries"], 4);
    assert_eq!(done["skipped_unknown_keys"], 1);
    assert_eq!(done["last_skipped_community"], json!(fenced));
    let row_ids = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT community_id FROM media_uploaders WHERE sha256=$1 ORDER BY 1",
        )
        .bind(&sha)
    };
    assert_eq!(row_ids().fetch_all(&pool).await.unwrap(), [active]);
    sqlx::query("UPDATE communities SET deletion_state='active' WHERE id=$1")
        .bind(fenced)
        .execute(&pool)
        .await
        .unwrap();
    let fresh = stdout(invoke(&database, &endpoint, &["submit"]).await);
    assert_eq!(
        state(&database, &endpoint, &["run", &fresh]).await["inserted"],
        1
    );
    assert_eq!(row_ids().fetch_all(&pool).await.unwrap(), [fenced, active]);
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn malformed_receipt_saves_key_version_and_reason_for_recovery() {
    let (database, pool) = test_database().await;
    let community = Uuid::new_v4();
    create_community(&pool, community).await;
    let original = record(community, 1, &"a".repeat(64), &actor(), 1);
    let mut corrupt = original.clone();
    corrupt.2["sha256"] = json!("b".repeat(64));
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![corrupt],
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket.clone()).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    assert!(!invoke(&database, &endpoint, &["run", &id])
        .await
        .status
        .success());
    let stopped = state(&database, &endpoint, &["inspect", &id]).await;
    let error = stopped["last_error"].as_str().unwrap();
    assert!(
        error.contains(&original.0)
            && error.contains("version v1")
            && error.contains("does not match its storage path"),
        "{error}"
    );
    assert_eq!(stopped["examined"], 0);
    {
        let mut b = bucket.lock().unwrap();
        b.entries = vec![(original.0, "recovered".into(), original.2)];
    }
    let done = state(&database, &endpoint, &["run", &id]).await;
    assert_eq!(done["inserted"], 1);
    assert!(done["last_error"].is_null());
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn detects_opaque_marker_cycle_across_bounded_runs() {
    let (database, _pool) = test_database().await;
    let bucket = Arc::new(Mutex::new(Bucket {
        cycle_markers: true,
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let args = ["run", &id, "--max-batches", "1"];
    for pages in 1..=3 {
        assert_eq!(state(&database, &endpoint, &args).await["batches"], pages);
    }
    assert!(!invoke(&database, &endpoint, &args).await.status.success());
    let stopped = state(&database, &endpoint, &["inspect", &id]).await;
    assert_eq!(stopped["batches"], 3);
    assert!(stopped["last_error"]
        .as_str()
        .unwrap()
        .contains("continuation cycle"));
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn skip_failed_reports_each_version_and_resumes_with_later_uploads() {
    let (database, pool) = test_database().await;
    let mut communities = [Uuid::new_v4(), Uuid::new_v4()];
    communities.sort();
    let [first, later] = communities;
    for community in communities {
        create_community(&pool, community).await;
    }
    let sha = "d".repeat(64);
    let owner = actor();
    let mut corrupt = record(first, 1, &sha, &owner, 1);
    corrupt.2 = json!({});
    let absent = record(first, 2, &sha, &owner, 1);
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: vec![
            corrupt.clone(),
            absent.clone(),
            record(first, 3, &sha, &owner, 1),
            record(later, 4, &sha, &owner, 1),
        ],
        unavailable: Some(absent.0.clone()),
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("failures.ndjson");
    let path = file.to_str().unwrap();
    let report_rows = || {
        std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    assert!(!invoke(&database, &endpoint, &["run", &id])
        .await
        .status
        .success());
    let unrelated = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    std::fs::write(unrelated.path(), b"{}\n").unwrap();
    let invalid_report = invoke(
        &database,
        &endpoint,
        &[
            "run",
            &id,
            "--skip-failed",
            unrelated.path().to_str().unwrap(),
        ],
    )
    .await;
    assert!(!invalid_report.status.success());
    let stderr = String::from_utf8_lossy(&invalid_report.stderr);
    assert!(
        stderr.contains("open failed-receipt report")
            && stderr.contains("report belongs to another request or has an invalid format"),
        "{stderr}"
    );
    assert_eq!(
        state(&database, &endpoint, &["inspect", &id]).await["examined"],
        0
    );
    let partial = state(
        &database,
        &endpoint,
        &[
            "run",
            &id,
            "--skip-failed",
            path,
            "--batch-size",
            "1",
            "--max-batches",
            "1",
        ],
    )
    .await;
    assert_eq!(partial["skipped_failed_receipts"], 1);
    assert_eq!(report_rows().len(), 1);
    // Skip is per invocation. A strict resume still stops on the missing version.
    assert!(!invoke(&database, &endpoint, &["run", &id])
        .await
        .status
        .success());
    let args = ["run", &id, "--skip-failed", path];
    let done = state(&database, &endpoint, &args).await;
    assert_eq!(done["completed"], true);
    assert_eq!(done["examined"], 4);
    assert_eq!(done["skipped_failed_receipts"], 2);
    assert_eq!(done["inserted"], 2);
    let records = report_rows();
    assert_eq!(records.len(), 2);
    for (row, expected) in records.iter().zip([corrupt, absent]) {
        assert_eq!(row["request_id"], id);
        assert_eq!(row["community_id"], json!(first));
        assert_eq!(row["key"], expected.0);
        assert_eq!(row["version_id"], expected.1);
        assert!(row["reason"].as_str().is_some_and(|s| !s.is_empty()));
    }
    assert_eq!(state(&database, &endpoint, &args).await, done);
    assert_eq!(report_rows(), records);
    server.abort();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn run_limits_overlapping_receipt_reads_and_can_resume_with_another_limit() {
    use tokio::time::{timeout, Duration};

    let (database, pool) = test_database().await;
    let community = Uuid::new_v4();
    create_community(&pool, community).await;
    let uploader = actor();
    let (gate, mut reads) = tokio::sync::mpsc::channel(6);
    let bucket = Arc::new(Mutex::new(Bucket {
        entries: (1..=6)
            .map(|i| record(community, i, &format!("{i:064x}"), &uploader, 1))
            .collect(),
        receipt_gate: Some(gate),
        ..Bucket::default()
    }));
    let (endpoint, server) = serve_bucket(bucket).await;
    let id = stdout(invoke(&database, &endpoint, &["submit"]).await);
    for (args, expected_limit, page_len, examined) in [
        (
            vec![
                "--batch-size",
                "4",
                "--max-batches",
                "1",
                "--concurrency",
                "2",
            ],
            2,
            4,
            4,
        ),
        (vec!["--batch-size", "4"], 1, 2, 6),
    ] {
        let mut command = vec!["run", id.as_str()];
        command.extend(args);
        let run = state(&database, &endpoint, &command);
        let release_reads = async {
            for _ in 0..page_len / expected_limit {
                let mut held = Vec::new();
                for _ in 0..expected_limit {
                    held.push(
                        timeout(Duration::from_secs(10), reads.recv())
                            .await
                            .unwrap()
                            .unwrap(),
                    );
                }
                assert!(
                    timeout(Duration::from_millis(150), reads.recv())
                        .await
                        .is_err(),
                    "more receipt reads than the configured limit"
                );
                for release in held.into_iter().rev() {
                    release.send(()).unwrap();
                }
            }
        };
        let (progress, ()) = tokio::join!(run, release_reads);
        assert_eq!(progress["examined"], examined);
        assert_eq!(progress["inserted"], examined);
        assert_eq!(progress["completed"], examined == 6);
    }
    server.abort();
}
