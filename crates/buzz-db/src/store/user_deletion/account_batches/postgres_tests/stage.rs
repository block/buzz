use super::*;
use crate::entity_deletion::{EntityLease, NewEntityStage, NextStage, StageTransition};
use std::time::Duration;

async fn prepare(f: &Fixture) -> (EntityLease, Uuid) {
    let db = Db::from_pool(f.pool.clone());
    let request = f.store().submit(TARGET, "submitter", None).await.unwrap();
    f.store()
        .approve(
            request.id,
            "approver",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let store = db.entity_deletion_store();
    let lease = store
        .claim(request.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let inputs = crate::user_deletion::UserDeletionInventory::read(&request)
        .unwrap()
        .inputs(TARGET, Some(f.options.community))
        .unwrap();
    // Gate/content are outside this handler's scope; initialize an approved
    // account stage through the real transition/start APIs to exercise its guard.
    let next = store
        .transition_stage(&lease, None, |_, _| {
            Ok(StageTransition::Initialize(NewEntityStage {
                stage: "purge_account".into(),
                community: Some(f.options.community),
                inputs,
                warning: None,
            }))
        })
        .await
        .unwrap();
    let NextStage::Stage(row) = next else {
        panic!("expected stage")
    };
    store.start_stage(&lease, row.id).await.unwrap();
    (lease, row.id)
}

async fn refused(f: &Fixture, lease: &EntityLease, id: Uuid) {
    let before = f.snapshot().await;
    assert!(f
        .store()
        .run_account_batches(
            &f.options,
            ExecutionMode::Delete,
            &mut Vec::new(),
            Some((lease, id))
        )
        .await
        .is_err());
    assert_eq!(f.snapshot().await, before);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn approved_account_stage_runs_same_operations_without_advancing_workflow() {
    let f = Fixture::new().await;
    let (lease, id) = prepare(&f).await;
    let before = f.snapshot().await;
    let summary = f
        .store()
        .run_account_batches(
            &f.options,
            ExecutionMode::Delete,
            &mut Vec::new(),
            Some((&lease, id)),
        )
        .await
        .unwrap();
    assert_eq!(summary.items, 35);
    assert!(summary.supported_scope_exhausted);
    f.assert_cleaned(&before, &[f.options.community]).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn stale_expired_wrong_scope_or_unapproved_stages_cannot_mutate() {
    let mut f = Fixture::new().await;
    let (lease, id) = prepare(&f).await;
    let stale = EntityLease {
        generation: lease.generation - 1,
        ..lease.clone()
    };
    refused(&f, &stale, id).await;
    refused(&f, &lease, Uuid::new_v4()).await;
    let community = f.options.community;
    f.options.community = f.other;
    refused(&f, &lease, id).await;
    f.options.community = community;
    f.options.pubkey = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5".into();
    refused(&f, &lease, id).await;
    f.options.pubkey = TARGET.into();
    for assignment in [
        "status='pending'",
        "is_current=false",
        "stage='purge_content'",
        "metadata_json='{}'::jsonb",
    ] {
        let original: Value = sqlx::query_scalar(
            "SELECT to_jsonb(r) FROM entity_deletion_stage_history r WHERE id=$1",
        )
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE entity_deletion_stage_history SET {assignment} WHERE id=$1"
        )))
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
        refused(&f, &lease, id).await;
        sqlx::query("UPDATE entity_deletion_stage_history SET status=$2,is_current=$3,stage=$4,metadata_json=$5 WHERE id=$1")
            .bind(id).bind(original["status"].as_str().unwrap()).bind(original["is_current"].as_bool().unwrap())
            .bind(original["stage"].as_str().unwrap()).bind(&original["metadata_json"]).execute(&f.pool).await.unwrap();
    }
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(lease.request_id).execute(&f.pool).await.unwrap();
    refused(&f, &lease, id).await;
    let renewed = Db::from_pool(f.pool.clone())
        .entity_deletion_store()
        .claim(lease.request_id, "replacement", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    refused(&f, &lease, id).await;
    sqlx::query("DELETE FROM entity_deletion_approvals WHERE request_id=$1")
        .bind(lease.request_id)
        .execute(&f.pool)
        .await
        .unwrap();
    refused(&f, &renewed, id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn lease_expiring_after_selection_rolls_back_current_batch() {
    let f = Fixture::new().await;
    let (lease, id) = prepare(&f).await;
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at=clock_timestamp()+interval '2 seconds' WHERE id=$1")
        .bind(lease.request_id).execute(&f.pool).await.unwrap();
    let before = f.snapshot().await;
    let (selected_tx, selected_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let store = f.store();
    let community = f.options.community;
    let request_id = lease.request_id;
    let task = tokio::spawn(async move {
        let mut selected = Some(selected_tx);
        let mut writer = failures_postgres_tests::RecordWriter::new(move |r: &Value| {
            if r["record"] == "proposed_batch" {
                if let Some(tx) = selected.take() {
                    let _ = tx.send(());
                    // Write is synchronous; let Tokio keep driving database
                    // I/O and the expiry observer while this barrier waits.
                    tokio::task::block_in_place(|| {
                        release_rx.recv_timeout(Duration::from_secs(10))
                    })
                    .map_err(std::io::Error::other)?;
                }
            }
            Ok(())
        });
        let options = AccountBatchOptions {
            community,
            pubkey: TARGET.into(),
            batch_size: 2,
            max_items: 1000,
        };
        store
            .run_account_batches(
                &options,
                ExecutionMode::Delete,
                &mut writer,
                Some((&lease, id)),
            )
            .await
    });
    let selected = tokio::time::timeout(Duration::from_secs(5), selected_rx).await;
    // Observe the actual DB-clock deadline, rather than assuming a sleep won a race.
    let expired = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let expired: bool = sqlx::query_scalar("SELECT lease_expires_at <= clock_timestamp() FROM entity_deletion_requests WHERE id=$1")
                .bind(request_id).fetch_one(&f.pool).await.unwrap();
            if expired { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await;
    let _ = release_tx.send(());
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    selected.unwrap().unwrap();
    expired.unwrap();
    assert!(result.unwrap_err().to_string().contains("lease"));
    assert_eq!(f.snapshot().await, before);
}

const GLOBAL_TABLES: &[&str] = &[
    "relay_operators",
    "relay_operator_audit",
    "operator_listener_pubkeys",
    "product_feedback",
];
const KEEPER: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

/// Start a request-wide `purge_global` stage on an approved plan saved with
/// `version`, and give the target a role, a listener and feedback to lose.
async fn prepare_global(f: &Fixture, version: u64) -> (EntityLease, Uuid) {
    sqlx::query("INSERT INTO relay_operators(pubkey,role,added_by) VALUES (decode($1,'hex'),'operator',decode($2,'hex')),(decode($2,'hex'),'operator',decode($2,'hex'))")
        .bind(TARGET).bind(KEEPER).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO operator_listener_pubkeys(listener_pubkey,target_pubkey) VALUES (decode($1,'hex'),decode($2,'hex'))")
        .bind(TARGET).bind(KEEPER).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO product_feedback(event_id,submitter_pubkey,body,event_created_at) VALUES (decode(repeat('ab',32),'hex'),decode($1,'hex'),'feedback',now())")
        .bind(TARGET).execute(&f.pool).await.unwrap();
    let request = f.store().submit(TARGET, "submitter", None).await.unwrap();
    let mut manifest = request.inventory_manifest.clone().unwrap();
    manifest["workflow_version"] = version.into();
    let digest = crate::entity_deletion::inventory_digest(&manifest).unwrap();
    sqlx::query(
        "UPDATE entity_deletion_requests SET inventory_manifest=$2,inventory_digest=$3 WHERE id=$1",
    )
    .bind(request.id)
    .bind(&manifest)
    .bind(&digest)
    .execute(&f.pool)
    .await
    .unwrap();
    f.store()
        .approve(request.id, "approver", &digest)
        .await
        .unwrap();
    let store = Db::from_pool(f.pool.clone()).entity_deletion_store();
    let lease = store
        .claim(request.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let inputs = crate::user_deletion::UserDeletionInventory::read(&request)
        .unwrap()
        .inputs(TARGET, None)
        .unwrap();
    let next = store
        .transition_stage(&lease, None, |_, _| {
            Ok(StageTransition::Initialize(NewEntityStage {
                stage: "purge_global".into(),
                community: None,
                inputs,
                warning: None,
            }))
        })
        .await
        .unwrap();
    let NextStage::Stage(row) = next else {
        panic!("expected stage")
    };
    store.start_stage(&lease, row.id).await.unwrap();
    (lease, row.id)
}

async fn run_global(
    f: &Fixture,
    pubkey: &str,
    lease: &EntityLease,
    id: Uuid,
) -> crate::Result<AccountBatchSummary> {
    f.store()
        .run_global_account_batches(
            &GlobalAccountBatchOptions {
                pubkey: pubkey.into(),
                actor: Some(KEEPER.into()),
                batch_size: 2,
                max_items: 100,
                preview_skip_communities: Vec::new(),
            },
            ExecutionMode::Delete,
            &mut Vec::new(),
            Some((lease, id)),
        )
        .await
}

/// The guard itself refuses, and no role, audit or other global row changes.
async fn global_refused(f: &Fixture, pubkey: &str, lease: &EntityLease, id: Uuid, why: &str) {
    let before = expansion_postgres_tests::snapshot(&f.pool, GLOBAL_TABLES).await;
    let error = run_global(f, pubkey, lease, id).await.unwrap_err();
    assert!(error.to_string().contains(why), "want {why:?}, got {error}");
    assert_eq!(
        expansion_postgres_tests::snapshot(&f.pool, GLOBAL_TABLES).await,
        before,
        "{why}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_cleanup_refuses_a_stale_lease_or_stage_outside_the_approved_plan() {
    let f = Fixture::new().await;
    let (lease, id) = prepare_global(&f, 4).await;
    let stale = EntityLease {
        generation: lease.generation - 1,
        ..lease.clone()
    };
    global_refused(&f, TARGET, &stale, id, "lease").await;
    let outside = "purge_global is not current or outside approved scope";
    global_refused(&f, TARGET, &lease, Uuid::new_v4(), outside).await;
    global_refused(&f, KEEPER, &lease, id, "target or status changed").await;
    let community = format!("target_community_id='{}'", f.options.community);
    for assignment in [
        community.as_str(),
        "status='pending'",
        "is_current=false",
        "stage='purge_account'",
        "metadata_json='{}'::jsonb",
    ] {
        sqlx::query("CREATE TABLE saved_stage AS SELECT * FROM entity_deletion_stage_history")
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE entity_deletion_stage_history SET {assignment} WHERE id=$1"
        )))
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
        global_refused(&f, TARGET, &lease, id, outside).await;
        sqlx::raw_sql(
            "UPDATE entity_deletion_stage_history h SET target_community_id=s.target_community_id,
             status=s.status,is_current=s.is_current,stage=s.stage,metadata_json=s.metadata_json
             FROM saved_stage s WHERE s.id=h.id; DROP TABLE saved_stage",
        )
        .execute(&f.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at=clock_timestamp()-interval '1 second' WHERE id=$1")
        .bind(lease.request_id).execute(&f.pool).await.unwrap();
    global_refused(&f, TARGET, &lease, id, "lease").await;
    let renewed = Db::from_pool(f.pool.clone())
        .entity_deletion_store()
        .claim(lease.request_id, "replacement", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    global_refused(&f, TARGET, &lease, id, "lease").await;
    // Control: the restored stage and current lease do remove the rows.
    assert_eq!(run_global(&f, TARGET, &renewed, id).await.unwrap().items, 3);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_cleanup_refuses_an_unapproved_plan() {
    let f = Fixture::new().await;
    let (lease, id) = prepare_global(&f, 4).await;
    sqlx::query("DELETE FROM entity_deletion_approvals WHERE request_id=$1")
        .bind(lease.request_id)
        .execute(&f.pool)
        .await
        .unwrap();
    global_refused(&f, TARGET, &lease, id, "approv").await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn global_cleanup_refuses_an_approved_plan_without_purge_global() {
    let f = Fixture::new().await;
    let (lease, id) = prepare_global(&f, 2).await;
    global_refused(&f, TARGET, &lease, id, "predates purge_global").await;
}
