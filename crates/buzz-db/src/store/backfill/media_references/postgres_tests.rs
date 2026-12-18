use super::*;
use crate::backfill::{
    BackfillState, BackfillStore, BatchOutcome, ExecutionLimits, OperatorRequest, ValidationOutcome,
};
use crate::{test_support::database_url, Db};
use sqlx::PgPool;

async fn setup() -> (PgPool, BackfillStore, MediaReferences) {
    crate::set_media_reference_writer_enabled(true);
    let pool = PgPool::connect(&database_url()).await.unwrap();
    let store = Db::from_pool(pool.clone()).backfill_store();
    let definition = MediaReferences::new().unwrap();
    store
        .register(definition.id(), definition.description())
        .await
        .unwrap();
    (pool, store, definition)
}

fn operator() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn empty_media_backfill_completes_only_through_the_engine() {
    let (_, store, definition) = setup().await;
    let limits = ExecutionLimits::default();
    let id = definition.id();
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Pending
    );
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Validating
    );
    let claim = store
        .claim(std::slice::from_ref(id), "empty", limits.lease)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap(),
        ValidationOutcome::Completed
    );
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Completed
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_backfill_keyset_payload_projection_and_authoritative_validation() {
    let (pool, store, definition) = setup().await;
    let community = Uuid::from_u128(1);
    sqlx::query("INSERT INTO communities (id,host) VALUES ($1,'repair.example.org')")
        .bind(community)
        .execute(&pool)
        .await
        .unwrap();
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    let c = "c".repeat(64);
    let d = "d".repeat(64);
    let stamp = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
         SELECT $1,decode(lpad(to_hex(n),64,'0'),'hex'),decode(repeat('00',32),'hex'),$2,9,'[]','',decode(repeat('00',64),'hex')
         FROM generate_series(1,5000) n")
        .bind(community).bind(stamp).execute(&pool).await.unwrap();
    let insert = |n: i32, kind: i32, tags: serde_json::Value, content: String, deleted: bool| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,deleted_at)
                VALUES ($1,decode(lpad(to_hex($2::int),64,'0'),'hex'),decode(repeat('00',32),'hex'),$3,$4,$5,$6,
                       decode(repeat('00',64),'hex'),CASE WHEN $7 THEN now() END)")
                .bind(community).bind(n).bind(stamp).bind(kind).bind(tags).bind(content).bind(deleted)
                .execute(&pool).await.unwrap();
        }
    };
    insert(
        5001,
        0,
        serde_json::json!([]),
        format!(r#"{{"picture":"\/media\/{a}.jpg"}}"#),
        false,
    )
    .await;
    insert(5002, 30175, serde_json::json!([]), format!(r#"{{"avatar_url":"https://repair.example.org/media/{b}.jpg#buzz-anim=https%3A%2F%2Frepair.example.org%2Fmedia%2F{c}.gif"}}"#), false).await;
    insert(
        5003,
        9,
        serde_json::json!([["imeta", format!("url /media/{d}.jpg")]]),
        String::new(),
        true,
    )
    .await;
    sqlx::query("INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask)
        VALUES ($1,$2,'',$3,decode(lpad(to_hex(5001),64,'0'),'hex'),2)")
        .bind(community).bind(&a).bind(stamp).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask)
        SELECT $1,$2,'',$3,decode(lpad(to_hex(n),64,'0'),'hex'),1 FROM unnest(ARRAY[5003,9999]) n")
        .bind(community).bind(&d).bind(stamp).execute(&pool).await.unwrap();
    let id = definition.id();
    let limits = ExecutionLimits::default();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Running
    );
    insert(
        5004,
        9,
        serde_json::json!([["imeta", format!("url /media/{d}.jpg")]]),
        String::new(),
        false,
    )
    .await;
    let claim = store
        .claim(std::slice::from_ref(id), "repair", limits.lease)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.run_batch(&definition, &claim, &limits).await.unwrap(),
        BatchOutcome::Advanced { items: 5_000 }
    );
    let keys = || async {
        sqlx::query_as::<_, (String,String,i16)>("SELECT sha256,url_base,source_mask FROM media_references WHERE community_id=$1 ORDER BY sha256")
            .bind(community).fetch_all(&pool).await.unwrap()
    };
    assert_eq!(keys().await[0], (a.clone(), String::new(), 2));
    assert_eq!(keys().await.len(), 3);
    assert_eq!(
        store.run_batch(&definition, &claim, &limits).await.unwrap(),
        BatchOutcome::Advanced { items: 2 }
    );
    for expected in [
        BatchOutcome::Advanced { items: 0 },
        BatchOutcome::Advanced { items: 4 },
        BatchOutcome::ReachedBound { items: 0 },
    ] {
        assert_eq!(
            store.run_batch(&definition, &claim, &limits).await.unwrap(),
            expected
        );
    }
    assert_eq!(
        keys().await,
        [
            (a, String::new(), 3),
            (b.clone(), "repair.example.org".into(), 1),
            (c, "repair.example.org".into(), 1)
        ]
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap(),
        ValidationOutcome::Advanced
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap(),
        ValidationOutcome::Completed
    );
    let consistent = keys().await;
    // Re-registering and re-starting the stable ID neither rewinds nor rewrites.
    store.register(id, definition.description()).await.unwrap();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    assert_eq!(keys().await, consistent);
    // Diagnostic validation checks PostgreSQL, not just the immutable checkpoint.
    sqlx::query("DELETE FROM media_references WHERE community_id=$1 AND sha256=$2")
        .bind(community)
        .bind(&b)
        .execute(&pool)
        .await
        .unwrap();
    let checked = store
        .check(&definition, &limits, &operator())
        .await
        .unwrap();
    assert!(matches!(
        &checked,
        crate::backfill::Audited::Fresh(crate::backfill::Checked::Failure { .. })
    ));
    assert!(
        format!("{checked:?}").contains("missing projected media keys"),
        "{checked:?}"
    );
    // Restore the missing expected row, then prove validation independently
    // rejects an orphan introduced inside the captured reference range.
    sqlx::query("INSERT INTO media_references (community_id,sha256,url_base,event_created_at,event_id,source_mask) VALUES
      ($1,$2,'repair.example.org',$3,decode(lpad(to_hex(5002),64,'0'),'hex'),1),
      ($1,$4,'',$3,decode(lpad(to_hex(9999),64,'0'),'hex'),1)")
        .bind(community).bind(&b).bind(stamp).bind(&d).execute(&pool).await.unwrap();
    let checked = store
        .check(&definition, &limits, &operator())
        .await
        .unwrap();
    assert!(
        matches!(checked, crate::backfill::Audited::Fresh(crate::backfill::Checked::Failure { diagnostic, .. }) if diagnostic.contains("without stored parent events"))
    );
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Completed
    );
}
#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_backfill_rechecks_live_source_after_waiting_for_delete() {
    let (pool, store, definition) = setup().await;
    let community = Uuid::from_u128(1);
    sqlx::query("INSERT INTO communities (id,host) VALUES ($1,'racing-delete.example.org')")
        .bind(community)
        .execute(&pool)
        .await
        .unwrap();
    let hash = "a".repeat(64);
    sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
         VALUES ($1,decode(repeat('00',32),'hex'),decode(repeat('11',32),'hex'),now(),9,$2,'',decode(repeat('00',64),'hex'))")
         .bind(community).bind(serde_json::json!([["imeta",format!("url /media/{hash}.jpg")]])).execute(&pool).await.unwrap();
    let limits = ExecutionLimits {
        batch_timeout: std::time::Duration::from_secs(8),
        lock_timeout: std::time::Duration::from_secs(4),
        ..ExecutionLimits::default()
    };
    let id = definition.id();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    let claim = store
        .claim(std::slice::from_ref(id), "race", limits.lease)
        .await
        .unwrap()
        .unwrap();
    let mut deletion = pool.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *deletion)
        .await
        .unwrap();
    sqlx::query("DELETE FROM events WHERE community_id=$1")
        .bind(community)
        .execute(&mut *deletion)
        .await
        .unwrap();
    let worker = tokio::spawn(async move { store.run_batch(&definition, &claim, &limits).await });
    let observed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity
              WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE '%FOR SHARE OF source%')")
              .bind(blocker).fetch_one(&pool).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await;
    deletion.commit().await.unwrap();
    observed.expect("backfill must lock the source before deriving media rows");
    assert!(matches!(
        worker.await.unwrap().unwrap(),
        BatchOutcome::Advanced { .. } | BatchOutcome::ReachedBound { .. }
    ));
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM media_references WHERE community_id=$1")
            .bind(community)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows, 0,
        "an event erased during the batch cannot leave a derived row"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_backfill_batch_first_real_eraser_observes_committed_projection() {
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    let (pool, store, definition) = setup().await;
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community(crate::Scope::Fleet, "batch-first.example.org")
        .await
        .unwrap()
        .id;
    let author = Keys::generate();
    let ts = Timestamp::now();
    let event = EventBuilder::new(Kind::Custom(30078), "read state")
        .tags([
            Tag::parse(["d", &format!("read-state:{}", "b".repeat(32))]).unwrap(),
            Tag::parse(["t", "read-state"]).unwrap(),
            Tag::parse(["imeta", &format!("url /media/{}.jpg", "a".repeat(64))]).unwrap(),
        ])
        .custom_created_at(ts)
        .sign_with_keys(&author)
        .unwrap();
    crate::set_media_reference_writer_enabled(false);
    db.insert_event(crate::Scope::Home(community), &event)
        .await
        .unwrap();
    assert_eq!(
        crate::test_support::media_reference_count(&pool, community, &event).await,
        0
    );
    crate::set_media_reference_writer_enabled(true);
    let limits = ExecutionLimits {
        lock_timeout: std::time::Duration::from_secs(8),
        ..ExecutionLimits::default()
    };
    let id = definition.id();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    let claim = store
        .claim(std::slice::from_ref(id), "batch-first", limits.lease)
        .await
        .unwrap()
        .unwrap();
    let mut gate = pool.begin().await.unwrap();
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .unwrap();
    sqlx::query("LOCK TABLE media_references IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .unwrap();
    let worker = tokio::spawn(async move { store.run_batch(&definition, &claim, &limits).await });
    let worker_pid = wait_for_blocked(&pool, gate_pid, "%INSERT INTO media_references%").await;
    let eraser = tokio::spawn({
        let event = event.clone();
        let db = db.clone();
        async move {
            let deletion = EventBuilder::new(Kind::Custom(5), "erase")
                .sign_with_keys(&author)
                .unwrap();
            let target = crate::event::DeletionTarget {
                event_id: event.id.as_bytes(),
                created_at: DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).unwrap(),
                parent_event_id: None,
                root_event_id: None,
            };
            db.insert_deletion_event(
                crate::Scope::Home(community),
                &deletion,
                None,
                &[target],
                &Keys::generate(),
            )
            .await
            .unwrap()
            .2
        }
    });
    wait_for_blocked(&pool, worker_pid, "%WITH purged AS%").await;
    gate.commit().await.unwrap();
    assert_eq!(
        worker.await.unwrap().unwrap(),
        BatchOutcome::Advanced { items: 1 }
    );
    assert_eq!(eraser.await.unwrap(), [true]);
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(events, 0);
    assert_eq!(
        crate::test_support::media_reference_count(&pool, community, &event).await,
        0
    );
}

async fn wait_for_blocked(pool: &PgPool, blocker: i32, statement: &str) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(pid) = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE datname=current_database()
                      AND $1=ANY(pg_blocking_pids(pid)) AND query LIKE $2 LIMIT 1",
            )
            .bind(blocker)
            .bind(statement)
            .fetch_optional(pool)
            .await
            .unwrap()
            {
                return pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected a waiter for {statement}"))
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_validation_resumes_across_claims_with_many_small_communities() {
    let (pool, store, definition) = setup().await;
    // Set to 20000 for the explicit fleet-shape rehearsal; CI keeps the same
    // pagination/takeover witness without a long-running benchmark.
    let communities = std::env::var("BUZZ_TEST_MEDIA_VALIDATION_COMMUNITIES")
        .map_or(137, |n| n.parse::<i32>().unwrap());
    assert!((137..=20000).contains(&communities));
    sqlx::query("INSERT INTO communities (id,host)
        SELECT lpad(to_hex(n),32,'0')::uuid, format('tenant-%s.example.org',n) FROM generate_series(1,$1) n")
        .bind(communities).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig)
         SELECT c.id,decode(lpad(to_hex(n),64,'0'),'hex'),decode(repeat('00',32),'hex'),
                '2026-03-01'::timestamptz,9,'[]','',decode(repeat('00',64),'hex')
         FROM communities c CROSS JOIN generate_series(1,5) n WHERE c.host LIKE 'tenant-%.example.org'")
        .execute(&pool).await.unwrap();
    let limits = ExecutionLimits {
        validation_timeout: std::time::Duration::from_secs(5),
        ..ExecutionLimits::default()
    };
    let id = definition.id();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    // Fixture already satisfies the projection: enter validation without
    // making the scale test execute 20k unrelated mutation transactions.
    sqlx::query("UPDATE backfills SET state='validating',checkpoint=upper_bound WHERE id=$1")
        .bind(id.as_str())
        .execute(&pool)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    let mut max_slice = std::time::Duration::ZERO;
    let mut previous = None;
    for slices in 1..=usize::try_from(communities).unwrap() {
        let claim = store
            .claim(
                std::slice::from_ref(id),
                &format!("validator-{slices}"),
                limits.lease,
            )
            .await
            .unwrap()
            .unwrap();
        let slice = std::time::Instant::now();
        let result = store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap();
        max_slice = max_slice.max(slice.elapsed());
        match result {
            ValidationOutcome::Advanced => {
                assert_eq!(
                    store.get(id).await.unwrap().unwrap().state,
                    BackfillState::Validating
                );
                let cursor: serde_json::Value =
                    sqlx::query_scalar("SELECT validation_checkpoint FROM backfills WHERE id=$1")
                        .bind(id.as_str())
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_ne!(previous.as_ref(), Some(&cursor));
                previous = Some(cursor);
                assert!(
                    slices
                        <= usize::try_from(communities)
                            .unwrap()
                            .div_ceil(VALIDATION_PAGES_PER_SLICE)
                );
                if slices == 1 {
                    let fail_once = ExecutionLimits {
                        retry: crate::backfill::RetryPolicy {
                            max_attempts: 1,
                            ..limits.retry
                        },
                        ..limits
                    };
                    assert_eq!(
                        store
                            .record_failure(
                                &claim,
                                BackfillState::Validating,
                                &StepError::retryable("test failure after first committed page"),
                                &fail_once
                            )
                            .await
                            .unwrap(),
                        crate::backfill::Disposition::Failed
                    );
                    store.retry(id, &operator()).await.unwrap();
                    let retained: Option<serde_json::Value> = sqlx::query_scalar(
                        "SELECT validation_checkpoint FROM backfills WHERE id=$1",
                    )
                    .bind(id.as_str())
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    assert_eq!(retained, previous, "retry retains the last verified page");
                } else {
                    store.release(&claim).await.unwrap();
                }
            }
            ValidationOutcome::Completed => {
                assert!(slices > 2, "must not certify partial validation");
                let retained: Option<serde_json::Value> =
                    sqlx::query_scalar("SELECT validation_checkpoint FROM backfills WHERE id=$1")
                        .bind(id.as_str())
                        .fetch_one(&pool)
                        .await
                        .unwrap();
                assert_eq!(
                    retained, previous,
                    "terminal completion leaves the cursor for diagnostics"
                );
                println!("validated {communities} communities x 5 events in {slices} claims: elapsed={:?}, longest slice={max_slice:?}",start.elapsed());
                return;
            }
            other => panic!("unexpected validation outcome: {other:?}"),
        }
    }
    panic!("all validation pages should finish");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_backfill_writer_off_blocks_start_and_completion() {
    let (_, store, definition) = setup().await;
    let id = definition.id();
    let limits = ExecutionLimits::default();
    crate::set_media_reference_writer_enabled(false);
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    let blocked = store.get(id).await.unwrap().unwrap();
    assert_eq!(blocked.state, BackfillState::Blocked);
    assert!(blocked.started_at.is_none());
    crate::set_media_reference_writer_enabled(true);
    store.retry(id, &operator()).await.unwrap();
    store
        .start(&definition, &limits, &operator())
        .await
        .unwrap();
    let claim = store
        .claim(std::slice::from_ref(id), "writer-off", limits.lease)
        .await
        .unwrap()
        .unwrap();
    crate::set_media_reference_writer_enabled(false);
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .unwrap(),
        ValidationOutcome::Failed(crate::backfill::Disposition::Blocked)
    );
    assert_eq!(
        store.get(id).await.unwrap().unwrap().state,
        BackfillState::Blocked
    );
}
