const ALICE: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const BOB: &str = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
use super::*;
use std::time::Duration;

async fn store() -> EntityDeletionStore {
    EntityDeletionStore {
        pool: PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect isolated database"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_submissions_have_independent_ids_and_inputs() {
    let store = store().await;
    let submissions = users(&store);
    let (first, second) = tokio::join!(
        submissions.submit(ALICE, "operator-a", Some("manual test")),
        submissions.submit(ALICE, "operator-a", Some("manual test")),
    );
    let first = first.expect("first submission");
    let second = second.expect("concurrent submission");
    assert_ne!(first.id, second.id);
    assert_eq!(first.target, second.target);
    assert_eq!(first.inventory_digest, second.inventory_digest);
    assert_eq!(first.status, "inventoried");
    let third = submissions.submit(ALICE, "operator-b", None).await.unwrap();
    assert_eq!(third.requested_by, "operator-b");
    assert_eq!(third.reason, None);
    let saved = store.get(first.id).await.expect("saved request");
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        serde_json::to_value(first).unwrap()
    );
    assert_eq!(store.list(100).await.expect("list").len(), 3);
    users(&store)
        .submit(BOB, "operator-a", None)
        .await
        .expect("second target");
    let recent = store.list(1).await.expect("bounded newest first");
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].target, BOB);
    assert!(matches!(
        store.get(Uuid::new_v4()).await,
        Err(DbError::NotFound(_))
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_allow_one_deletion_per_user_until_completion() {
    let store = store().await;
    let users = users(&store);
    let a = users.submit(ALICE, "submitter", None).await.unwrap();
    let b = users.submit(ALICE, "submitter", None).await.unwrap();
    for request in [&a, &b] {
        users
            .approve(
                request.id,
                "approver",
                request.inventory_digest.as_deref().unwrap(),
            )
            .await
            .unwrap();
    }
    let ttl = Duration::from_secs(60);
    let (one, two) = tokio::join!(store.claim(a.id, "one", ttl), store.claim(b.id, "two", ttl));
    let (winner, other, error) = match (one, two) {
        (Ok(Some(lease)), Err(err)) => (lease, b.id, err),
        (Err(err), Ok(Some(lease))) => (lease, a.id, err),
        pair => panic!("expected exactly one successful claim: {pair:?}"),
    };
    assert!(error
        .to_string()
        .contains("another deletion is in progress"));
    let preview = users.create_preview(other).await.unwrap();
    assert!(store
        .claim_for_mode(
            preview.id,
            "reader",
            ttl,
            crate::user_deletion::ExecutionMode::ReadOnly
        )
        .await
        .unwrap()
        .is_some());
    for status in ["running", "retry_wait"] {
        sqlx::query("UPDATE entity_deletion_requests SET status=$2, lease_owner=NULL, lease_expires_at=NULL WHERE id=$1")
            .bind(winner.request_id).bind(status).execute(&store.pool).await.unwrap();
        assert!(store
            .claim(other, "other", ttl)
            .await
            .unwrap_err()
            .to_string()
            .contains("another deletion is in progress"));
    }
    sqlx::query(
        "UPDATE entity_deletion_requests SET status='completed', completed_at=now() WHERE id=$1",
    )
    .bind(winner.request_id)
    .execute(&store.pool)
    .await
    .unwrap();
    assert!(store.claim(other, "other", ttl).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_submissions_do_not_create_rows() {
    let store = store().await;
    for target in [
        "alice",
        "demo:",
        "demo:Alice",
        "demo:-alice",
        "demo:alice@example.com",
    ] {
        assert!(
            users(&store)
                .submit(target, "operator-a", None)
                .await
                .is_err(),
            "{target}"
        );
    }
    assert!(users(&store)
        .submit(&format!("demo:{}", "a".repeat(65)), "operator-a", None)
        .await
        .is_err());
    for actor in ["", " operator-a", "operator-a "] {
        assert!(users(&store).submit(ALICE, actor, None).await.is_err());
    }
    assert!(users(&store)
        .submit(ALICE, &"a".repeat(257), None)
        .await
        .is_err());
    assert!(users(&store)
        .submit(ALICE, "operator-a", Some(&"a".repeat(4097)))
        .await
        .is_err());
    assert!(store.list(100).await.expect("empty list").is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn desired_schema_has_plain_intake_without_database_guards() {
    let store = store().await;
    crate::Db::from_pool(store.pool.clone())
        .validate_deletion_catalog()
        .await
        .expect("community catalog");
    assert!(sqlx::query(
        "INSERT INTO entity_deletion_requests (target, requested_by)
         VALUES ('', 'operator-a')",
    )
    .execute(&store.pool)
    .await
    .is_err());
    assert!(sqlx::query(
        "INSERT INTO entity_deletion_requests (target, requested_by, status)
         VALUES ('demo:alice', 'operator-a', 'unsupported')",
    )
    .execute(&store.pool)
    .await
    .is_err());
    users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .expect("valid submission");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_entity_intake_preserves_existing_data() {
    let store = store().await;
    crate::migration::run_migrations_through(&store.pool, 67)
        .await
        .expect("previous schema");
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'intake-upgrade.invalid')")
        .bind(community)
        .execute(&store.pool)
        .await
        .expect("existing community");
    crate::migration::run_migrations(&store.pool)
        .await
        .expect("upgrade");
    let registered: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM _operator_global_tables
         WHERE table_name = 'entity_deletion_requests')",
    )
    .fetch_one(&store.pool)
    .await
    .expect("registry");
    assert!(registered);
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .expect("submit");
    crate::migration::run_migrations(&store.pool)
        .await
        .expect("rerun");
    assert_eq!(
        store
            .get(request.id)
            .await
            .expect("preserved request")
            .target,
        ALICE
    );
    let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
        .bind(community)
        .fetch_one(&store.pool)
        .await
        .expect("preserved community");
    assert_eq!(host, "intake-upgrade.invalid");
    crate::Db::from_pool(store.pool.clone())
        .validate_deletion_catalog()
        .await
        .expect("community catalog");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_is_atomic_idempotent_and_bound_to_inventory() {
    let store = store().await;
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    let digest = request.inventory_digest.as_deref().unwrap();
    let before = store.inspect(request.id).await.unwrap();
    assert!(before.stage_history.is_empty());
    assert!(before.approvals.is_empty());
    let inventory = before.request.inventory_manifest.as_ref().unwrap();
    assert_eq!(inventory["communities"], serde_json::json!([]));
    for (actor, hash) in [("operator-b", "wrong"), (" operator-b", digest)] {
        assert!(store.approve(request.id, actor, hash).await.is_err());
        assert_eq!(
            serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
    }
    let (a, b) = tokio::join!(
        store.approve(request.id, "operator-b", digest),
        store.approve(request.id, "operator-b", digest),
    );
    let approved = a.unwrap();
    assert_eq!(approved.status, "approved");
    assert_eq!(approved.updated_at, b.unwrap().updated_at);
    let after = store.inspect(request.id).await.unwrap();
    assert_eq!(after.approvals.len(), 1);
    assert_eq!(after.approvals[0].request_id, request.id);
    assert_eq!(after.approvals[0].approved_by, "operator-b");
    assert_eq!(after.approvals[0].inventory_digest, digest);
    assert!(after.stage_history.is_empty());
    store
        .approve(request.id, "operator-b", digest)
        .await
        .unwrap();
    users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
    // A different operator adds evidence without replacing the first approval
    // or recreating the starting stage. Concurrent retries still add one row.
    let (a, b) = tokio::join!(
        store.approve(request.id, "operator-c", digest),
        store.approve(request.id, "operator-c", digest),
    );
    a.unwrap();
    b.unwrap();
    let multiple = store.inspect(request.id).await.unwrap();
    assert_eq!(multiple.approvals.len(), 2);
    assert_eq!(multiple.approvals[1].approved_by, "operator-c");
    assert_ne!(multiple.approvals[0].id, multiple.approvals[1].id);
    assert!(multiple.approvals[1].approved_at > multiple.approvals[0].approved_at);
    assert_eq!(
        serde_json::to_value(&multiple.approvals[0]).unwrap(),
        serde_json::to_value(&after.approvals[0]).unwrap()
    );
    assert_eq!(
        serde_json::to_value(&multiple.stage_history).unwrap(),
        serde_json::to_value(&after.stage_history).unwrap()
    );
    assert_eq!(multiple.request.updated_at, after.request.updated_at);
    assert!(store
        .approve(request.id, "operator-d", "wrong")
        .await
        .is_err());
    assert_eq!(store.inspect(request.id).await.unwrap().approvals.len(), 2);
    // The invariant is enforced by the live partial unique index.
    sqlx::query(
        "INSERT INTO entity_deletion_stage_history (request_id, stage) VALUES ($1, 'first')",
    )
    .bind(request.id)
    .execute(&store.pool)
    .await
    .unwrap();
    assert!(sqlx::query(
        "INSERT INTO entity_deletion_stage_history (request_id, stage) VALUES ($1, 'drain')"
    )
    .bind(request.id)
    .execute(&store.pool)
    .await
    .is_err());
    // A missing parent is rejected by application code, without a foreign key.
    assert!(matches!(
        store.approve(Uuid::new_v4(), "operator-b", digest).await,
        Err(DbError::NotFound(_))
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_rolls_back_when_evidence_cannot_be_saved() {
    let store = store().await;
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    // Force approval evidence to fail after the parent status update.
    sqlx::query("ALTER TABLE entity_deletion_approvals ADD CONSTRAINT reject_approval CHECK (approved_by <> 'operator-b') NOT VALID")
        .execute(&store.pool).await.unwrap();
    let before = store.inspect(request.id).await.unwrap();
    assert!(store
        .approve(
            request.id,
            "operator-b",
            request.inventory_digest.as_deref().unwrap()
        )
        .await
        .is_err());
    assert_eq!(
        serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_refuses_changed_inventory_and_unexpected_stage_history() {
    let store = store().await;
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    let digest = request.inventory_digest.as_deref().unwrap();
    let mut inventory = request.inventory_manifest.clone().unwrap();
    inventory["communities"] =
        serde_json::json!([{"community_id":Uuid::new_v4(), "relationship":"participant"}]);
    sqlx::query("UPDATE entity_deletion_requests SET inventory_manifest = $2 WHERE id = $1")
        .bind(request.id)
        .bind(&inventory)
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store
        .approve(request.id, "operator-b", digest)
        .await
        .is_err());
    assert_eq!(store.get(request.id).await.unwrap().status, "inventoried");
    sqlx::query("UPDATE entity_deletion_requests SET inventory_manifest = $2 WHERE id = $1")
        .bind(request.id)
        .bind(&request.inventory_manifest)
        .execute(&store.pool)
        .await
        .unwrap();
    store
        .approve(request.id, "operator-b", digest)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO entity_deletion_stage_history (request_id, stage) VALUES ($1, 'unexpected')",
    )
    .bind(request.id)
    .execute(&store.pool)
    .await
    .unwrap();
    assert!(store
        .approve(request.id, "operator-b", digest)
        .await
        .is_err());
    assert_eq!(
        store.inspect(request.id).await.unwrap().stage_history.len(),
        1
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_approval_preserves_historical_intake_and_accepts_public_keys() {
    let store = store().await;
    crate::migration::run_migrations_through(&store.pool, 68)
        .await
        .unwrap();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO entity_deletion_requests (target, requested_by) VALUES ('demo:legacy', 'operator-a') RETURNING id")
        .fetch_one(&store.pool).await.unwrap();
    crate::migration::run_migrations(&store.pool).await.unwrap();
    let before = store.inspect(id).await.unwrap();
    assert_eq!(before.request.status, "submitted");
    assert!(before.request.inventory_manifest.is_none());
    assert!(before.stage_history.is_empty());
    assert!(before.approvals.is_empty());
    assert!(store.approve(id, "operator-b", "unknown").await.is_err());
    let prepared = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    assert_ne!(prepared.id, id);
    let id = prepared.id;
    store
        .approve(
            id,
            "operator-b",
            prepared.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let registered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM _operator_global_tables WHERE table_name IN
         ('entity_deletion_stage_history', 'entity_deletion_approvals')",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(registered, 2);
    let approved = store.inspect(id).await.unwrap();
    assert_eq!(approved.approvals.len(), 1);
    assert_eq!(approved.approvals[0].approved_by, "operator-b");
    // The previous CLI's INSERT remains valid after the upgrade.
    sqlx::query("INSERT INTO entity_deletion_requests (target, requested_by) VALUES ('demo:old-cli', 'operator-a')")
        .execute(&store.pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approval_refuses_to_repair_missing_evidence() {
    let store = store().await;
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    let digest = request.inventory_digest.as_deref().unwrap();
    store
        .approve(request.id, "operator-b", digest)
        .await
        .unwrap();
    sqlx::query("DELETE FROM entity_deletion_approvals WHERE request_id = $1")
        .bind(request.id)
        .execute(&store.pool)
        .await
        .unwrap();
    let before = store.inspect(request.id).await.unwrap();
    assert!(store
        .approve(request.id, "operator-c", digest)
        .await
        .is_err());
    assert_eq!(
        serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dropped_heartbeat_leaves_no_open_transaction_for_the_release() {
    let store = store().await;
    let request = users(&store)
        .submit(ALICE, "operator-a", None)
        .await
        .unwrap();
    store
        .approve(
            request.id,
            "operator-b",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let lease = store
        .claim(request.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .expect("claim approved request");

    let direct = store.pool.connect_options();
    let proxy =
        crate::test_support::PausingProxy::spawn(direct.get_host().to_owned(), direct.get_port())
            .await;
    // One connection, so the release reuses the heartbeat's. No acquire ping,
    // so the heartbeat's first statement is the one in flight when it drops.
    let proxied = EntityDeletionStore {
        pool: sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .test_before_acquire(false)
            .connect_with((*direct).clone().host("127.0.0.1").port(proxy.port))
            .await
            .expect("connect through proxy"),
    };
    sqlx::query("SELECT 1")
        .execute(&proxied.pool)
        .await
        .expect("warm proxied connection");
    // sqlx returns the connection from a spawned task after a ping; pausing
    // before it lands would stall the heartbeat in `acquire` instead.
    tokio::time::timeout(Duration::from_secs(5), async {
        while proxied.pool.num_idle() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("warm connection returned to the pool");

    // The worker's stage `select!` drops the heartbeat whenever the handler
    // wins. Holding the bytes drops it with its first round trip in flight.
    proxy.set_paused(true);
    assert!(tokio::time::timeout(
        Duration::from_millis(100),
        proxied.heartbeat(&lease, Duration::from_secs(60)),
    )
    .await
    .is_err());
    proxy.set_paused(false);
    assert!(proxied.release(&lease).await.unwrap());

    let lease_owner: Option<String> =
        sqlx::query_scalar("SELECT lease_owner FROM entity_deletion_requests WHERE id = $1")
            .bind(request.id)
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(lease_owner, None, "the reported release must be committed");
    let open: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND state = 'idle in transaction'",
    )
    .fetch_one(&store.pool)
    .await
    .unwrap();
    assert_eq!(open, 0, "no pooled session may sit inside a transaction");
}

fn users(store: &EntityDeletionStore) -> crate::user_deletion::UserDeletionStore {
    Db::from_pool(store.pool.clone()).user_deletion_store()
}
