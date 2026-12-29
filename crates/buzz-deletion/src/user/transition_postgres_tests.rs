use super::*;
use buzz_db::Db;
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;

// This fixture exposes the real stores and transition component. It contains
// no routing rules; each helper delegates to the production API.
const TARGET: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

struct TestStore {
    store: EntityDeletionStore,
    pool: PgPool,
}
impl std::ops::Deref for TestStore {
    type Target = EntityDeletionStore;
    fn deref(&self) -> &Self::Target {
        &self.store
    }
}
impl TestStore {
    async fn submit(
        &self,
        target: &str,
        operator: &str,
        reason: Option<&str>,
    ) -> Result<EntityRequest> {
        Db::from_pool(self.pool.clone())
            .user_deletion_store()
            .submit(target, operator, reason)
            .await
    }
    async fn get_next_stage(
        &self,
        lease: &EntityLease,
        previous: Option<Uuid>,
    ) -> Result<NextStage> {
        UserDeletionTransition::new(&self.store)
            .get_next_stage(lease, previous)
            .await
    }
}
fn inventory_digest(value: &Value) -> Result<String> {
    // Use the same public fingerprint operation as request preparation.
    buzz_db::entity_deletion::inventory_digest(value)
}

async fn fixture() -> (TestStore, Uuid) {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let store = TestStore {
        store: Db::from_pool(pool.clone()).entity_deletion_store(),
        pool,
    };
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities(id,host) VALUES ($1,'routing.example')")
        .bind(community)
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO relay_members(community_id,pubkey,role) VALUES ($1,$2,'member')")
        .bind(community)
        .bind(TARGET)
        .execute(&store.pool)
        .await
        .unwrap();
    let request = store.submit(TARGET, "submitter", None).await.unwrap();
    store
        .approve(
            request.id,
            "approver",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    (store, request.id)
}

async fn claim(store: &TestStore, id: Uuid, owner: &str) -> EntityLease {
    store
        .claim(id, owner, Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap()
}

async fn snapshot(store: &TestStore, id: Uuid) -> serde_json::Value {
    serde_json::to_value(store.inspect(id).await.unwrap()).unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claimers_have_one_owner_and_unapproved_requests_are_not_claimed() {
    let (store, id) = fixture().await;
    let unapproved = store
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "submitter",
            None,
        )
        .await
        .unwrap();
    assert!(store
        .claim(unapproved.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .is_none());
    let (a, b) = tokio::join!(
        store.claim(id, "worker-a", Duration::from_secs(60)),
        store.claim(id, "worker-b", Duration::from_secs(60)),
    );
    let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(claims.len(), 1);
    let lease = &claims[0];
    let inspection = store.inspect(id).await.unwrap();
    assert_eq!(inspection.request.status, "approved");
    assert!(inspection.stage_history.is_empty());
    assert_eq!(
        inspection.execution.lease_owner.as_deref(),
        Some(lease.owner.as_str())
    );
    assert_eq!(inspection.execution.lease_generation, 1);
    assert!(store
        .claim(id, &lease.owner, Duration::from_secs(60))
        .await
        .unwrap()
        .is_none());
    let before = snapshot(&store, id).await;
    assert!(store.claim(id, "worker", Duration::ZERO).await.is_err());
    assert_eq!(snapshot(&store, id).await, before);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn expired_and_superseded_workers_cannot_change_any_execution_state() {
    let (store, id) = fixture().await;
    let old = claim(&store, id, "worker-a").await;
    let stage = start(&store, &old).await.unwrap();
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(id).execute(&store.pool).await.unwrap();
    // Expiration alone rejects renewal, even before another worker claims.
    assert!(buzz_db::deletion::is_stale_deletion_lease(
        &store
            .heartbeat(&old, Duration::from_secs(60))
            .await
            .unwrap_err()
    ));
    assert!(!store.release(&old).await.unwrap());
    // Reusing the same executor ID isolates the generation check from owner checks.
    let new = claim(&store, id, "worker-a").await;
    assert_eq!(new.owner, old.owner);
    assert_eq!(new.generation, old.generation + 1);
    let resumed = start(&store, &new).await.unwrap();
    assert_eq!(resumed.id, stage.id);
    assert_eq!(resumed.started_at, stage.started_at);
    let before = snapshot(&store, id).await;
    for error in [
        store.get_next_stage(&old, None).await.unwrap_err(),
        start(&store, &old).await.unwrap_err(),
        store
            .heartbeat(&old, Duration::from_secs(60))
            .await
            .unwrap_err(),
        store
            .fail_stage(&old, stage.id, "stale failure", Duration::from_secs(30))
            .await
            .unwrap_err(),
        store
            .save_stage_success(&old, stage.id, serde_json::json!({}))
            .await
            .unwrap_err(),
    ] {
        assert!(
            buzz_db::deletion::is_stale_deletion_lease(&error),
            "{error}"
        );
    }
    assert!(!store.release(&old).await.unwrap());
    assert_eq!(snapshot(&store, id).await, before);
    store
        .save_stage_success(&new, stage.id, serde_json::json!({"implemented": false}))
        .await
        .unwrap();
    let next = next(&store, &new, Some(stage.id)).await;
    assert_eq!(next.stage, "wait_for_draining");
    assert_eq!(store.inspect(id).await.unwrap().stage_history.len(), 2);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn heartbeat_checks_authority_after_waiting_for_parent_lock() {
    let (store, id) = fixture().await;
    let lease = claim(&store, id, "worker").await;
    let before = store.inspect(id).await.unwrap().execution;
    store
        .heartbeat(&lease, Duration::from_secs(120))
        .await
        .unwrap();
    let renewed = store.inspect(id).await.unwrap().execution;
    assert!(renewed.lease_expires_at > before.lease_expires_at);
    assert!(renewed.heartbeat_at > before.heartbeat_at);

    let mut blocker = store.pool.begin().await.unwrap();
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(id).execute(&mut *blocker).await.unwrap();
    let renewal = store.heartbeat(&lease, Duration::from_secs(60));
    tokio::pin!(renewal);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut renewal)
            .await
            .is_err()
    );
    blocker.commit().await.unwrap();
    assert!(buzz_db::deletion::is_stale_deletion_lease(
        &renewal.await.unwrap_err()
    ));
}

async fn next(store: &TestStore, lease: &EntityLease, previous: Option<Uuid>) -> EntityStage {
    match store.get_next_stage(lease, previous).await.unwrap() {
        NextStage::Stage(row) => row,
        other => panic!("expected a stage, got {other:?}"),
    }
}

async fn start(store: &TestStore, lease: &EntityLease) -> Result<EntityStage> {
    match store.get_next_stage(lease, None).await? {
        NextStage::Stage(row) => store.start_stage(lease, row.id).await,
        _ => panic!("expected current stage"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn transition_recovers_on_both_sides_of_commit_and_repeated_previous_id_is_read_only() {
    let (store, id) = fixture().await;
    let initial_claim = claim(&store, id, "worker-before-initialization").await;
    store.release(&initial_claim).await.unwrap();
    let first = claim(&store, id, "worker-a").await;
    sqlx::query("ALTER TABLE entity_deletion_stage_history ADD CONSTRAINT reject_initial CHECK (stage <> 'gate_user') NOT VALID")
        .execute(&store.pool).await.unwrap();
    let before = snapshot(&store, id).await;
    assert!(store.get_next_stage(&first, None).await.is_err());
    assert_eq!(snapshot(&store, id).await, before);
    assert_eq!(store.get(id).await.unwrap().status, "approved");
    sqlx::query("ALTER TABLE entity_deletion_stage_history DROP CONSTRAINT reject_initial")
        .execute(&store.pool)
        .await
        .unwrap();
    let gate = start(&store, &first).await.unwrap();
    store
        .save_stage_success(&first, gate.id, serde_json::json!({"implemented": false}))
        .await
        .unwrap();
    let saved = store.inspect(id).await.unwrap();
    assert_eq!(saved.stage_history.len(), 1);
    assert_eq!(saved.stage_history[0].status, "completed");
    assert!(saved.stage_history[0].is_current);
    let result_time = saved.stage_history[0].finished_at;
    store.release(&first).await.unwrap();

    // Restart before transition: None finds the completed current row and advances.
    let second = claim(&store, id, "worker-b").await;
    let db_stage = next(&store, &second, None).await;
    assert_eq!(db_stage.stage, "wait_for_draining");
    assert_eq!(
        db_stage.metadata_json["previous_stage_id"],
        gate.id.to_string()
    );
    assert_eq!(db_stage.metadata_json["inputs"]["target"], TARGET);
    let before = snapshot(&store, id).await;
    assert_eq!(next(&store, &second, Some(gate.id)).await.id, db_stage.id);
    assert_eq!(snapshot(&store, id).await, before);
    store.release(&second).await.unwrap();

    // Restart after transition: None returns the saved successor, without replay.
    let third = claim(&store, id, "worker-c").await;
    assert_eq!(next(&store, &third, None).await.id, db_stage.id);
    let after = store.inspect(id).await.unwrap();
    assert_eq!(after.stage_history.len(), 2);
    assert_eq!(after.stage_history[0].finished_at, result_time);
    let before = snapshot(&store, id).await;
    assert!(store
        .get_next_stage(&third, Some(Uuid::new_v4()))
        .await
        .is_err());
    assert_eq!(snapshot(&store, id).await, before);
    assert!(store
        .save_stage_success(&third, gate.id, serde_json::json!({}))
        .await
        .is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_transition_keeps_completed_current_row_and_retry_creates_only_one_successor() {
    let (store, id) = fixture().await;
    let lease = claim(&store, id, "worker").await;
    let gate = start(&store, &lease).await.unwrap();
    store
        .save_stage_success(&lease, gate.id, serde_json::json!({"implemented":false}))
        .await
        .unwrap();
    sqlx::query("ALTER TABLE entity_deletion_stage_history ADD CONSTRAINT reject_successor CHECK (stage <> 'wait_for_draining') NOT VALID")
        .execute(&store.pool).await.unwrap();
    let before = snapshot(&store, id).await;
    assert!(store.get_next_stage(&lease, Some(gate.id)).await.is_err());
    assert_eq!(snapshot(&store, id).await, before);
    sqlx::query("ALTER TABLE entity_deletion_stage_history DROP CONSTRAINT reject_successor")
        .execute(&store.pool)
        .await
        .unwrap();
    let successor = next(&store, &lease, Some(gate.id)).await;
    assert_eq!(next(&store, &lease, Some(gate.id)).await.id, successor.id);
    assert_eq!(store.inspect(id).await.unwrap().stage_history.len(), 2);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_stage_waits_then_resumes_same_row_without_advancing() {
    let (store, id) = fixture().await;
    let lease = claim(&store, id, "worker-a").await;
    let stage = start(&store, &lease).await.unwrap();
    store
        .fail_stage(&lease, stage.id, "injected", Duration::from_secs(30))
        .await
        .unwrap();
    assert!(matches!(
        store.get_next_stage(&lease, Some(stage.id)).await.unwrap(),
        NextStage::WaitUntil(_)
    ));
    let failed = store.inspect(id).await.unwrap();
    assert_eq!(failed.request.status, "retry_wait");
    assert_eq!(failed.execution.retry_count, 1);
    assert_eq!(failed.stage_history.len(), 1);
    assert!(failed.stage_history[0].is_current);
    assert_eq!(failed.stage_history[0].status, "failed");
    assert!(store.start_stage(&lease, stage.id).await.is_err());
    store.release(&lease).await.unwrap();
    assert!(store
        .claim(id, "worker-b", Duration::from_secs(60))
        .await
        .unwrap()
        .is_none());
    sqlx::query("UPDATE entity_deletion_requests SET next_attempt_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(id).execute(&store.pool).await.unwrap();
    let retry = claim(&store, id, "worker-b").await;
    let resumed = start(&store, &retry).await.unwrap();
    assert_eq!(resumed.id, stage.id);
    assert_eq!(resumed.started_at, stage.started_at);
    store
        .save_stage_success(&retry, stage.id, serde_json::json!({}))
        .await
        .unwrap();
    next(&store, &retry, Some(stage.id)).await;
    let after = store.inspect(id).await.unwrap();
    assert_eq!(after.execution.retry_count, 0);
    assert!(after.execution.last_error.is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn routing_rebuilds_variable_community_progress_and_obeys_saved_branch_results() {
    let (store, _) = fixture().await;
    for count in [0, 1, 3] {
        let mut request = store
            .submit(
                &nostr::Keys::generate().public_key().to_hex(),
                "submitter",
                None,
            )
            .await
            .unwrap();
        let mut inventory = request.inventory_manifest.take().unwrap();
        let template = serde_json::json!({"label":"routing.example","relationship":"participant"});
        inventory["communities"] = (0..count)
            .map(|i| {
                let mut row = template.clone();
                row["community_id"] = Uuid::from_u128(100 + i).to_string().into();
                row
            })
            .collect::<Vec<_>>()
            .into();
        let digest = inventory_digest(&inventory).unwrap();
        sqlx::query("UPDATE entity_deletion_requests SET inventory_manifest = $2, inventory_digest = $3 WHERE id = $1")
            .bind(request.id).bind(&inventory).bind(&digest).execute(&store.pool).await.unwrap();
        store
            .approve(request.id, "approver", &digest)
            .await
            .unwrap();
        let mut lease = claim(&store, request.id, "worker").await;
        let mut stages = Vec::new();
        let mut previous = None;
        for _ in 0..20 {
            let row = match store.get_next_stage(&lease, previous).await.unwrap() {
                NextStage::Finished => break,
                NextStage::Stage(row) => row,
                other => panic!("{other:?}"),
            };
            stages.push((row.stage.clone(), row.target_community_id));
            store.start_stage(&lease, row.id).await.unwrap();
            store
                .save_stage_success(
                    &lease,
                    row.id,
                    if row.stage == "gate_user" {
                        serde_json::json!({"identity_receipt":{"request_id":request.id,"pubkey":request.target,
                            "identity_revoked":true,"identity_blocked":true,"revoked_at":"2026-11-18T23:00:00Z"}})
                    } else if row.stage == "delete_account" {
                        serde_json::json!({
                            "deletion_receipt":{"request_id":request.id,"pubkey":request.target,"account_deleted":true}
                        })
                    } else if row.stage == "wait_for_draining" {
                        serde_json::json!({"drained":true})
                    } else if row.stage == "purge_content" {
                        serde_json::json!({"content": {"record": "delete_complete"}})
                    } else {
                        serde_json::json!({})
                    },
                )
                .await
                .unwrap();
            // Rebuild from PostgreSQL after every successful action, with no previous id.
            store.release(&lease).await.unwrap();
            lease = claim(&store, request.id, "replacement").await;
            previous = None;
        }
        assert_eq!(store.get(request.id).await.unwrap().status, "completed");
        // gate, drain, media, purge_global, delete_account, wait_for_completion.
        assert_eq!(stages.len(), 6 + count as usize * 3);
        assert_eq!(
            stages.iter().filter(|(s, _)| s == "purge_profile").count(),
            count as usize
        );
        assert!(matches!(
            store.get_next_stage(&lease, None).await.unwrap(),
            NextStage::Finished
        ));
        assert!(!store
            .inspect(request.id)
            .await
            .unwrap()
            .stage_history
            .iter()
            .any(|s| s.is_current));
        store.release(&lease).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn corrupt_inventory_history_and_results_fail_without_inventing_progress() {
    let (store, id) = fixture().await;
    let lease = claim(&store, id, "worker").await;
    let gate = start(&store, &lease).await.unwrap();
    let manifest = store.get(id).await.unwrap().inventory_manifest.unwrap();
    sqlx::query("UPDATE entity_deletion_requests SET inventory_manifest = '{}' WHERE id = $1")
        .bind(id)
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store.get_next_stage(&lease, None).await.is_err());
    sqlx::query("UPDATE entity_deletion_requests SET inventory_manifest = $2 WHERE id = $1")
        .bind(id)
        .bind(manifest)
        .execute(&store.pool)
        .await
        .unwrap();
    store
        .save_stage_success(&lease, gate.id, serde_json::json!({}))
        .await
        .unwrap();
    let media = next(&store, &lease, Some(gate.id)).await;
    let saved_transition =
        store.inspect(id).await.unwrap().stage_history[0].metadata_json["transition"].clone();
    sqlx::query("UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json, '{transition}', $2) WHERE id = $1")
        .bind(gate.id).bind(serde_json::json!({"kind": "community_complete"}))
        .execute(&store.pool).await.unwrap();
    let corrupted = snapshot(&store, id).await;
    let error = store
        .get_next_stage(&lease, Some(gate.id))
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("saved transition disagrees with handler result"));
    assert_eq!(snapshot(&store, id).await, corrupted);
    sqlx::query("UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json, '{transition}', $2) WHERE id = $1")
        .bind(gate.id).bind(saved_transition).execute(&store.pool).await.unwrap();
    store.start_stage(&lease, media.id).await.unwrap();
    store
        .save_stage_success(&lease, media.id, serde_json::json!({"drained":true}))
        .await
        .unwrap();
    let media = next(&store, &lease, Some(media.id)).await;
    store.start_stage(&lease, media.id).await.unwrap();
    store
        .save_stage_success(&lease, media.id, serde_json::json!({}))
        .await
        .unwrap();
    let db = next(&store, &lease, Some(media.id)).await;
    store.start_stage(&lease, db.id).await.unwrap();
    store
        .save_stage_success(&lease, db.id, serde_json::json!({}))
        .await
        .unwrap();
    let before = snapshot(&store, id).await;
    assert!(store.get_next_stage(&lease, Some(db.id)).await.is_err());
    assert_eq!(snapshot(&store, id).await, before); // missing content result cannot advance
    sqlx::query("DELETE FROM entity_deletion_stage_history WHERE id = $1")
        .bind(db.id)
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store.get_next_stage(&lease, None).await.is_err()); // never reinitialize gate
    assert_eq!(store.inspect(id).await.unwrap().stage_history.len(), 3);
    sqlx::query("DELETE FROM entity_deletion_approvals WHERE request_id = $1")
        .bind(id)
        .execute(&store.pool)
        .await
        .unwrap();
    assert!(store.get_next_stage(&lease, None).await.is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn legacy_skipped_gate_resumes_community_cleanup_without_deleting_identity() {
    let (store, _) = fixture().await;
    let target = nostr::Keys::generate().public_key().to_hex();
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("{community}.gate.example"))
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO relay_members(community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(community)
        .bind(&target)
        .execute(&store.pool)
        .await
        .unwrap();
    let request = store.submit(&target, "operator", None).await.unwrap();
    store
        .approve(
            request.id,
            "operator",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let lease = claim(&store, request.id, "worker").await;
    let NextStage::Stage(gate) = store.get_next_stage(&lease, None).await.unwrap() else {
        panic!("expected gate");
    };
    assert_eq!(gate.stage, "gate_user");
    assert_eq!(gate.target_community_id, None);
    let options = super::super::worker::RunOptions {
        db: Db::from_pool(store.pool.clone()),
        identity: None,
        cleanup_verified: false,
        media: None,
        row_ids: None,
        relay_pubkey: Some(nostr::Keys::generate().public_key().to_hex()),
        batch_size: 100,
        max_items: 1_000_000,
        delete: true,
        next_step: true,
    };
    let options = super::super::worker::HandlerOptions {
        options: &options,
        report: None,
    };
    // Replay a successful placeholder gate journaled by the previous release.
    store.start_stage(&lease, gate.id).await.unwrap();
    store
        .save_stage_success(
            &lease,
            gate.id,
            serde_json::json!({"execution_mode":"delete","implemented":false}),
        )
        .await
        .unwrap();
    let NextStage::Stage(drain) = store.get_next_stage(&lease, Some(gate.id)).await.unwrap() else {
        panic!("expected drain");
    };
    assert_eq!(drain.stage, "wait_for_draining");
    super::super::handlers::dispatch(&store, &lease, &drain, &options)
        .await
        .unwrap();
    let NextStage::Stage(media) = store.get_next_stage(&lease, Some(drain.id)).await.unwrap()
    else {
        panic!("expected media");
    };
    assert_eq!(media.stage, "purge_media");
    assert_eq!(media.target_community_id, None);
    let NextStage::Stage(resumed) = store.get_next_stage(&lease, None).await.unwrap() else {
        panic!("expected resumed media");
    };
    assert_eq!(resumed.id, media.id);
    store.start_stage(&lease, media.id).await.unwrap();
    store
        .save_stage_success(&lease, media.id, serde_json::json!({}))
        .await
        .unwrap();
    let NextStage::Stage(next) = store.get_next_stage(&lease, Some(media.id)).await.unwrap() else {
        panic!("expected community cleanup");
    };
    assert_eq!(next.stage, "purge_content");
    assert_eq!(next.target_community_id, Some(community));

    // Advance through the community prerequisites to exercise the final handler.
    for name in ["purge_content", "purge_account", "purge_profile"] {
        let NextStage::Stage(row) = store.get_next_stage(&lease, None).await.unwrap() else {
            panic!("expected {name}");
        };
        assert_eq!(row.stage, name);
        store.start_stage(&lease, row.id).await.unwrap();
        store
            .save_stage_success(
                &lease,
                row.id,
                if name == "purge_content" {
                    serde_json::json!({"content": {"record": "delete_complete"}})
                } else {
                    serde_json::json!({})
                },
            )
            .await
            .unwrap();
    }
    let NextStage::Stage(global) = store.get_next_stage(&lease, None).await.unwrap() else {
        panic!("expected global cleanup");
    };
    assert_eq!(global.stage, "global_cleanup");
    super::super::handlers::dispatch(&store, &lease, &global, &options)
        .await
        .unwrap();
    assert!(matches!(
        store.get_next_stage(&lease, Some(global.id)).await.unwrap(),
        NextStage::Finished
    ));
    let saved = store.inspect(request.id).await.unwrap();
    assert_eq!(saved.request.status, "completed");
    let stage = saved
        .stage_history
        .iter()
        .find(|stage| stage.id == global.id)
        .unwrap();
    assert_eq!(stage.status, "completed");
    let result = &stage.metadata_json["result"];
    assert_eq!(result["implemented"], false);
    assert!(result.get("account_erasure_complete").is_none());
    assert_eq!(result["summary"]["remaining"], serde_json::json!([]));
    for name in ["gate_user", "global_cleanup"] {
        assert!(result["summary"]["skipped_unimplemented"]
            .as_array()
            .unwrap()
            .contains(&name.into()));
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn resumes_media_when_an_older_worker_committed_the_gate_transition() {
    let (store, id) = fixture().await;
    let lease = claim(&store, id, "worker").await;
    let gate = start(&store, &lease).await.unwrap();
    store
        .save_stage_success(&lease, gate.id, serde_json::json!({"implemented":false}))
        .await
        .unwrap();
    let successor = next(&store, &lease, Some(gate.id)).await;
    let mut tx = store.pool.begin().await.unwrap();
    sqlx::query("UPDATE entity_deletion_stage_history SET metadata_json = jsonb_set(metadata_json, '{transition,stage}', to_jsonb('purge_media'::text)) WHERE id=$1")
        .bind(gate.id).execute(&mut *tx).await.unwrap();
    sqlx::query("UPDATE entity_deletion_stage_history SET stage='purge_media' WHERE id=$1")
        .bind(successor.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let resumed = next(&store, &lease, None).await;
    assert_eq!(resumed.id, successor.id);
    assert_eq!(resumed.stage, "purge_media");
}

async fn insert_definition(
    pool: &PgPool,
    community: Uuid,
    signer: &nostr::Keys,
    kind: u16,
    agent: &nostr::Keys,
) -> String {
    let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), "")
        .tags([nostr::Tag::parse(["d", &agent.public_key().to_hex()]).unwrap()])
        .sign_with_keys(signer)
        .unwrap();
    sqlx::query("INSERT INTO events(community_id,id,pubkey,created_at,kind,tags,content,sig) VALUES($1,$2,$3,now(),$4,$5,'',$6)")
        .bind(community).bind(event.id.to_bytes().as_slice()).bind(signer.public_key().to_bytes().as_slice())
        .bind(i32::from(kind)).bind(serde_json::to_value(&event.tags).unwrap()).bind(event.sig.serialize().as_slice())
        .execute(pool).await.unwrap();
    event.id.to_hex()
}

/// A profile retry can no longer discover an agent whose identity an earlier
/// attempt removed, so it would not see another key's definition of that agent
/// as skipped. The stage journals skips before the first write, and again in
/// the agent removal's own commit, which also catches a definition written
/// after planning. The final list keeps only events that still exist, so a
/// definition an earlier attempt kept and a later one deleted is not reported.
/// Late definitions both naming the removed agent and signed by it count.
/// RED-on-revert: drop any of the three journal or reconcile steps and an
/// assertion below fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn profile_retry_keeps_skips_journaled_before_agent_removal() {
    use buzz_db::user_deletion::profile_batches::ProfileBatchOptions;
    use std::io::Write;
    /// Once the first batch is proposed, writes a late definition of the
    /// agent and a late definition the agent signs for an unrelated agent,
    /// then loses output after the agent's row is removed.
    struct Interrupt<'a> {
        pool: &'a PgPool,
        community: Uuid,
        late: &'a nostr::Keys,
        agent: &'a nostr::Keys,
        unrelated: &'a nostr::Keys,
        late_ids: Option<(String, String)>,
        removing_agent: bool,
    }
    impl Write for Interrupt<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            for line in buf.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                let record: Value = serde_json::from_slice(line).unwrap();
                if record["record"] == "proposed_batch" {
                    if self.late_ids.is_none() {
                        self.late_ids = Some(tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(async {
                                (
                                    insert_definition(
                                        self.pool,
                                        self.community,
                                        self.late,
                                        30177,
                                        self.agent,
                                    )
                                    .await,
                                    insert_definition(
                                        self.pool,
                                        self.community,
                                        self.agent,
                                        30177,
                                        self.unrelated,
                                    )
                                    .await,
                                )
                            })
                        }));
                    }
                    self.removing_agent = record["items"][0]["table"] == "users"
                        && record["items"][0]["key"]["pubkey"]
                            == format!("\\x{}", self.agent.public_key());
                }
                if record["record"] == "batch_committed" && self.removing_agent {
                    return Err(std::io::Error::other("lost output after agent removal"));
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let (store, _) = fixture().await;
    let human = nostr::Keys::generate();
    let agent = nostr::Keys::generate();
    let other = nostr::Keys::generate();
    let late = nostr::Keys::generate();
    let unrelated = nostr::Keys::generate();
    // An agent this community records under another owner until the retry.
    let foreign = nostr::Keys::generate();
    let target = human.public_key().to_hex();
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities(id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("{community}.profile.example"))
        .execute(&store.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO relay_members(community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(community)
        .bind(&target)
        .execute(&store.pool)
        .await
        .unwrap();
    for key in [&human, &agent, &other, &foreign] {
        sqlx::query("INSERT INTO users(community_id,pubkey,display_name) VALUES($1,$2,'fixture')")
            .bind(community)
            .bind(key.public_key().to_bytes().as_slice())
            .execute(&store.pool)
            .await
            .unwrap();
    }
    for (owned, owner) in [(&agent, &human), (&foreign, &other)] {
        sqlx::query("UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=$3")
            .bind(community)
            .bind(owner.public_key().to_bytes().as_slice())
            .bind(owned.public_key().to_bytes().as_slice())
            .execute(&store.pool)
            .await
            .unwrap();
    }
    let others = insert_definition(&store.pool, community, &other, 30179, &agent).await;
    let claimed = insert_definition(&store.pool, community, &human, 30177, &foreign).await;
    let request = store.submit(&target, "operator", None).await.unwrap();
    store
        .approve(
            request.id,
            "operator",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    // Account cleanup removes the membership before profile cleanup runs.
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1")
        .bind(community)
        .execute(&store.pool)
        .await
        .unwrap();
    let lease = claim(&store, request.id, "worker").await;
    let options = super::super::worker::RunOptions {
        db: Db::from_pool(store.pool.clone()),
        identity: None,
        cleanup_verified: false,
        media: None,
        row_ids: None,
        relay_pubkey: None,
        batch_size: 100,
        max_items: 1_000_000,
        delete: true,
        next_step: true,
    };
    let handler = super::super::worker::HandlerOptions {
        options: &options,
        report: None,
    };
    let profile = loop {
        let row = next(&store, &lease, None).await;
        if row.stage == "purge_profile" {
            break row;
        }
        if row.stage == "wait_for_draining" {
            super::super::handlers::dispatch(&store, &lease, &row, &handler)
                .await
                .unwrap();
            continue;
        }
        store.start_stage(&lease, row.id).await.unwrap();
        let result = match row.stage.as_str() {
            "gate_user" => serde_json::json!({"execution_mode":"delete","implemented":false}),
            "purge_content" => serde_json::json!({"content": {"record": "delete_complete"}}),
            _ => serde_json::json!({}),
        };
        store
            .save_stage_success(&lease, row.id, result)
            .await
            .unwrap();
        store.get_next_stage(&lease, Some(row.id)).await.unwrap();
    };
    let profiles = Db::from_pool(store.pool.clone()).user_deletion_store();
    let batch = ProfileBatchOptions {
        community,
        pubkey: target.clone(),
        relay_pubkeys: Vec::new(),
        batch_size: 1,
        max_items: 1000,
    };
    store.start_stage(&lease, profile.id).await.unwrap();
    let mut interrupt = Interrupt {
        pool: &store.pool,
        community,
        late: &late,
        agent: &agent,
        unrelated: &unrelated,
        late_ids: None,
        removing_agent: false,
    };
    assert!(profiles
        .delete_profile_stage(&batch, None, (&lease, profile.id), &mut interrupt)
        .await
        .is_err());
    let (late_id, signed_by_agent) = interrupt.late_ids.unwrap();
    store
        .fail_stage(&lease, profile.id, "lost output", Duration::from_millis(1))
        .await
        .unwrap();
    // The conflicting owner goes away, so the retry deletes the account's own
    // definition that the first attempt kept.
    sqlx::query("DELETE FROM users WHERE community_id=$1 AND pubkey=$2")
        .bind(community)
        .bind(foreign.public_key().to_bytes().as_slice())
        .execute(&store.pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    store.start_stage(&lease, profile.id).await.unwrap();
    let summary = profiles
        .delete_profile_stage(&batch, None, (&lease, profile.id), &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(summary.target_pubkeys, vec![target]);
    let events = |skipped: &Value| -> Vec<String> {
        let mut events: Vec<String> = skipped["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["event"].as_str().unwrap().to_owned())
            .collect();
        events.sort();
        events
    };
    let mut kept = vec![others.clone(), late_id.clone(), signed_by_agent.clone()];
    kept.sort();
    let mut journaled = vec![others, late_id, signed_by_agent.clone(), claimed.clone()];
    journaled.sort();
    assert_eq!(
        events(&serde_json::to_value(&summary.skipped).unwrap()),
        kept
    );
    let saved = store.inspect(request.id).await.unwrap();
    let stage = saved
        .stage_history
        .iter()
        .find(|s| s.id == profile.id)
        .unwrap();
    assert_eq!(events(&stage.metadata_json["skipped"]), kept);
    assert_eq!(events(&stage.metadata_json["skipped_journal"]), journaled);
    // The agent's own definition keeps the agent it names.
    let named = summary
        .skipped
        .definitions
        .iter()
        .find(|d| d.event == signed_by_agent)
        .unwrap();
    assert_eq!(named.signer, agent.public_key().to_hex());
    assert_eq!(named.agent, unrelated.public_key().to_hex());
    let remaining: Vec<String> = sqlx::query_scalar(
        "SELECT encode(id,'hex') FROM events WHERE community_id=$1 AND kind IN (30177,30179) ORDER BY 1",
    )
    .bind(community)
    .fetch_all(&store.pool)
    .await
    .unwrap();
    assert_eq!(remaining, kept);
}
