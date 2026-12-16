//! Deletion approval under the signer mode. Each test owns a scratch
//! database because the mode is deployment-wide.

use super::postgres_tests::{
    archived_owned_community, empty_storage_manifest, inventoried_request, scratch_store,
};
use super::*;
use crate::store::operator_commands::{NewCommand, Step};
use crate::Db;
use serde_json::json;

const PROPOSER: [u8; 32] = [7; 32];
const APPROVER: [u8; 32] = [8; 32];

async fn set_mode(db: &Db, signers: i16) {
    sqlx::query(
        "INSERT INTO operator_signer_mode (singleton, signers, command_id) \
         VALUES (true, $1, gen_random_uuid()) \
         ON CONFLICT (singleton) DO UPDATE SET signers = EXCLUDED.signers",
    )
    .bind(signers)
    .execute(&db.pool)
    .await
    .expect("set signer mode");
}

/// Propose a deletion approval as `PROPOSER` and approve it as `APPROVER`,
/// running `user` or community approval when the quorum completes. Returns
/// whether this call executed it (false: replayed a committed receipt).
async fn approve_by_command(
    db: &Db,
    command_id: Uuid,
    user: bool,
    request_id: Uuid,
    digest: &str,
) -> Result<bool> {
    let cp = db.control_plane();
    let kind = if user {
        "user_deletion_approve"
    } else {
        "community_deletion_approve"
    };
    let intent = json!({ "request_id": request_id, "inventory_digest": digest });
    let mut step = cp
        .propose_operator_command(NewCommand {
            id: command_id,
            kind,
            intent: &intent,
            target_community: None,
            proposed_by: &PROPOSER,
        })
        .await?;
    if let Step::Pending(_) = step {
        step = cp.approve_operator_command(command_id, &APPROVER).await?;
    }
    let Step::Execute(mut completion) = step else {
        return Ok(false);
    };
    let approver = hex::encode(APPROVER);
    if user {
        completion
            .approve_user_deletion(request_id, digest, &approver)
            .await?;
    } else {
        completion
            .approve_community_deletion(request_id, digest, &approver)
            .await?;
    }
    completion
        .finish(&json!({ "request_id": request_id }))
        .await?;
    Ok(true)
}

async fn admitted_owner_request(db: &Db, store: &DeletionStore) -> (Uuid, FrozenInventory) {
    let (host, owner, community) = archived_owned_community(db).await;
    let request_id = Uuid::new_v4();
    store
        .admit_owner_request(&host, &owner, &hex::encode(PROPOSER), 1, request_id, None)
        .await
        .expect("admit owner request");
    let inventory = FrozenInventory {
        schema: store.inventory_schema(community).await.expect("schema"),
        storage: empty_storage_manifest(community),
    };
    (request_id, inventory)
}

async fn prepare(
    store: &DeletionStore,
    request_id: Uuid,
    inventory: &FrozenInventory,
) -> DeletionRequest {
    let claim = store
        .claim_specific_owner_submission(request_id, "drain", DEFAULT_LEASE_DURATION)
        .await
        .expect("claim owner submission")
        .expect("owner submission is preparable");
    store
        .complete_owner_preparation(&claim.lease, inventory)
        .await
        .expect("complete owner preparation")
}

async fn approval_command(db: &Db, request_id: Uuid) -> Option<Option<Uuid>> {
    sqlx::query_scalar("SELECT command_id FROM community_deletion_approvals WHERE request_id = $1")
        .bind(request_id)
        .fetch_optional(&db.pool)
        .await
        .expect("read approval")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_one_owner_preparation_still_approves_automatically() {
    let (db, store, _scratch) = scratch_store("dc_m1_owner").await;
    let (request_id, inventory) = admitted_owner_request(&db, &store).await;
    let prepared = prepare(&store, request_id, &inventory).await;
    assert_eq!(prepared.stage, DeletionStage::Approved);
    assert_eq!(approval_command(&db, request_id).await, Some(None));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_owner_preparation_stops_at_inventoried_and_command_approval_runs() {
    let (db, store, _scratch) = scratch_store("dc_m2_owner").await;
    set_mode(&db, 2).await;
    let (request_id, inventory) = admitted_owner_request(&db, &store).await;
    let prepared = prepare(&store, request_id, &inventory).await;
    assert_eq!(prepared.stage, DeletionStage::Inventoried);
    assert_eq!(prepared.lease_owner, None);
    assert_eq!(approval_command(&db, request_id).await, None);
    assert!(store
        .claim_next_owner_submission("drain", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_none());
    assert!(store
        .claim_specific(request_id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_none());

    let digest = prepared.inventory_digest.clone().expect("frozen digest");
    let command = Uuid::new_v4();
    assert!(approve_by_command(&db, command, false, request_id, &digest)
        .await
        .expect("approve"));
    assert!(
        !approve_by_command(&db, command, false, request_id, &digest)
            .await
            .expect("retry replays")
    );
    assert_eq!(approval_command(&db, request_id).await, Some(Some(command)));
    let claim = store
        .claim_specific(request_id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .expect("command-approved request is claimable");

    // An interrupted run resumes against the same recorded approval.
    sqlx::query("UPDATE community_deletion_requests SET lease_until = now() - interval '1 second' WHERE id = $1")
        .bind(request_id)
        .execute(&db.pool)
        .await
        .unwrap();
    let resumed = store
        .claim_specific(request_id, "executor-2", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .expect("resume");
    assert_eq!(resumed.lease.generation, claim.lease.generation + 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_command_approval_rechecks_owner_archive_state_and_digest() {
    let (db, store, _scratch) = scratch_store("dc_m2_recheck").await;
    set_mode(&db, 2).await;
    let (request_id, inventory) = admitted_owner_request(&db, &store).await;
    let digest = prepare(&store, request_id, &inventory)
        .await
        .inventory_digest
        .unwrap();
    let wrong = "00".repeat(32);
    assert!(
        approve_by_command(&db, Uuid::new_v4(), false, request_id, &wrong)
            .await
            .is_err()
    );
    let community: Uuid =
        sqlx::query_scalar("SELECT community_id FROM community_deletion_requests WHERE id = $1")
            .bind(request_id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
        .bind(community)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(
        approve_by_command(&db, Uuid::new_v4(), false, request_id, &digest)
            .await
            .is_err()
    );
    assert_eq!(approval_command(&db, request_id).await, None);
}

/// Raise the mode to 2 through the real command path: two operators, then
/// a `signer_mode` command executed with `set_signer_mode`.
async fn raise_to_two(db: &Db) -> Result<()> {
    for key in [PROPOSER, APPROVER] {
        sqlx::query(
            "INSERT INTO relay_operators (pubkey, role, added_by) VALUES ($1, 'operator', $1) \
             ON CONFLICT DO NOTHING",
        )
        .bind(key.as_slice())
        .execute(&db.pool)
        .await?;
    }
    let cp = db.control_plane();
    let id = Uuid::new_v4();
    let intent = json!({ "signers": 2 });
    let mut step = cp
        .propose_operator_command(NewCommand {
            id,
            kind: "signer_mode",
            intent: &intent,
            target_community: None,
            proposed_by: &PROPOSER,
        })
        .await?;
    if let Step::Pending(_) = step {
        step = cp.approve_operator_command(id, &APPROVER).await?;
    }
    if let Step::Execute(mut completion) = step {
        completion.set_signer_mode(2, &[]).await?;
        completion.finish(&json!({ "signers": 2 })).await?;
    }
    Ok(())
}

async fn signer_mode(db: &Db) -> i16 {
    sqlx::query_scalar("SELECT signers FROM operator_signer_mode")
        .fetch_optional(&db.pool)
        .await
        .unwrap()
        .unwrap_or(1)
}

fn refused_as_free_text(result: Result<impl Sized>) {
    match result {
        Err(DbError::DeletionSafety(message)) => assert!(
            message.contains("two-signer mode") && message.contains("buzz operator propose"),
            "{message}"
        ),
        Err(other) => panic!("expected a two-signer refusal, got {other}"),
        Ok(_) => panic!("free-text approval must be refused in mode 2"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_refuses_free_text_community_approval_before_writing() {
    let (db, store, _scratch) = scratch_store("dc_m2_free").await;
    raise_to_two(&db).await.expect("raise mode");
    assert_eq!(signer_mode(&db).await, 2);
    let (request, _) = inventoried_request(&db, &store).await;
    refused_as_free_text(store.approve(request.id, "pod-operator", None).await);
    let after = store.inspect(request.id).await.unwrap();
    assert_eq!(after.request.stage, DeletionStage::Inventoried);
    assert_eq!(approval_command(&db, request.id).await, None);

    let digest = after
        .request
        .inventory_digest
        .clone()
        .expect("frozen digest");
    let command = Uuid::new_v4();
    assert!(approve_by_command(&db, command, false, request.id, &digest)
        .await
        .expect("command approval"));
    assert_eq!(approval_command(&db, request.id).await, Some(Some(command)));
    assert!(store
        .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_refuses_free_text_user_approval_before_writing() {
    let (db, _store, _scratch) = scratch_store("dc_m2_free_user").await;
    raise_to_two(&db).await.expect("raise mode");
    let users = db.user_deletion_store();
    let request = users
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "operator",
            None,
        )
        .await
        .expect("submit");
    let digest = request.inventory_digest.clone().unwrap();
    refused_as_free_text(users.approve(request.id, "pod-operator", &digest).await);
    let after = db
        .entity_deletion_store()
        .inspect(request.id)
        .await
        .unwrap();
    assert_eq!(after.request.status, "inventoried");
    assert!(after.approvals.is_empty());
    assert!(
        approve_by_command(&db, Uuid::new_v4(), true, request.id, &digest)
            .await
            .expect("command approval")
    );
    assert!(db
        .entity_deletion_store()
        .claim(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_some());
}

/// A mode-1 free-text approval holds the shared mode lock until it commits,
/// so a concurrent raise to mode 2 waits for it and then sees the approved
/// request: the raise is refused and no free-text approval exists in mode 2.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_raise_waits_for_an_inflight_free_text_approval() {
    let (db, _store, _scratch) = scratch_store("dc_race").await;
    let users = db.user_deletion_store();
    let request = users
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "operator",
            None,
        )
        .await
        .expect("submit");
    let digest = request.inventory_digest.clone().unwrap();

    // Hold the request row so the approval stops after taking the mode lock.
    let mut holder = db.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM entity_deletion_requests WHERE id = $1 FOR UPDATE")
        .bind(request.id)
        .execute(&mut *holder)
        .await
        .unwrap();
    let waiters = |n: i64| {
        let pool = db.pool.clone();
        async move {
            for _ in 0..200 {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                )
                .fetch_one(&pool)
                .await
                .unwrap();
                if waiting >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            panic!("expected {n} lock waiters");
        }
    };
    let approval = {
        let users = users.clone();
        let digest = digest.clone();
        tokio::spawn(async move { users.approve(request.id, "pod-operator", &digest).await })
    };
    waiters(1).await;
    let raise = {
        let db = db.clone();
        tokio::spawn(async move { raise_to_two(&db).await })
    };
    waiters(2).await;
    holder.commit().await.unwrap();

    approval.await.unwrap().expect("mode-1 approval commits");
    assert!(
        raise.await.unwrap().is_err(),
        "raise must see the approved request"
    );
    assert_eq!(signer_mode(&db).await, 1);
    let unclaimable_in_mode_two: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM operator_signer_mode WHERE signers >= 2) \
         AND EXISTS (SELECT 1 FROM entity_deletion_approvals WHERE command_id IS NULL)",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert!(!unclaimable_in_mode_two);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_user_claim_needs_a_command_approval() {
    let (db, _store, _scratch) = scratch_store("dc_m2_user").await;
    let users = db.user_deletion_store();
    let entities = db.entity_deletion_store();
    let submit = || async {
        users
            .submit(
                &nostr::Keys::generate().public_key().to_hex(),
                "operator",
                None,
            )
            .await
            .expect("submit user deletion")
    };
    raise_to_two(&db).await.expect("raise mode");

    let signed = submit().await;
    let digest = signed.inventory_digest.clone().unwrap();
    let command = Uuid::new_v4();
    assert!(approve_by_command(&db, command, true, signed.id, &digest)
        .await
        .expect("approve"));
    assert!(!approve_by_command(&db, command, true, signed.id, &digest)
        .await
        .expect("retry replays"));
    let lease = entities
        .claim(signed.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .expect("command-approved user deletion is claimable");
    sqlx::query("UPDATE entity_deletion_requests SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE id = $1")
        .bind(signed.id)
        .execute(&db.pool)
        .await
        .unwrap();
    let resumed = entities
        .claim(signed.id, "executor-2", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .expect("resume");
    assert_eq!(resumed.generation, lease.generation + 1);
}

/// A command still pending when its community is purged is cancelled by the
/// purge, so a later approval is refused instead of executing a redacted
/// intent, and the deployment is not left with an approvable orphan.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn purge_cancels_a_pending_command_for_the_community() {
    let (db, store, _scratch) = scratch_store("dc_m2_purge_pending").await;
    raise_to_two(&db).await.expect("raise mode");
    let (request, inventory) = inventoried_request(&db, &store).await;
    let community = *request.community_id.as_uuid();
    let cp = db.control_plane();
    let pending = Uuid::new_v4();
    let intent = json!({ "channel": "old-name", "new_name": "new-name" });
    let step = cp
        .propose_operator_command(NewCommand {
            id: pending,
            kind: "channel_rename",
            intent: &intent,
            target_community: Some(community),
            proposed_by: &PROPOSER,
        })
        .await
        .expect("propose");
    assert!(matches!(step, Step::Pending(_)));

    let digest = store
        .inspect(request.id)
        .await
        .unwrap()
        .request
        .inventory_digest
        .expect("frozen digest");
    assert!(
        approve_by_command(&db, Uuid::new_v4(), false, request.id, &digest)
            .await
            .expect("approve deletion")
    );
    let claim = store
        .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .expect("claim")
        .expect("won claim");
    store.begin_quiescing(&claim.lease).await.expect("quiesce");
    let generation = store.fence(&claim.lease).await.expect("fence");
    let token = LeaseToken {
        fence_generation: Some(generation),
        ..claim.lease
    };
    store
        .freeze_destructive_storage_manifest(&token, &inventory.storage)
        .await
        .expect("freeze destructive storage");
    store.mark_drained(&token).await.expect("drain");
    store
        .mark_bindings_removed(&token, json!({"keys": 0}))
        .await
        .expect("bindings");
    store.purge_postgres(&token).await.expect("purge postgres");

    let command = cp
        .get_operator_command(pending)
        .await
        .unwrap()
        .expect("audit row survives");
    assert_eq!(command.target_community, None);
    assert_eq!(command.intent, json!({ "redacted": true }));
    assert!(command.cancelled_at.is_some(), "purge cancels it");
    assert_eq!(command.cancelled_by, None, "a purge names no canceller");
    assert!(command.executed_at.is_none() && command.receipt.is_none());
    assert!(matches!(
        cp.approve_operator_command(pending, &APPROVER).await,
        Err(DbError::OperatorCommand(
            crate::store::operator_commands::CommandRefusal::Cancelled
        ))
    ));
    let after = cp.get_operator_command(pending).await.unwrap().unwrap();
    assert!(after.approved_by.is_none() && after.executed_at.is_none());
    assert_eq!(after.cancelled_by, None);

    // A manual cancel, unlike the purge, records who cancelled.
    let manual = Uuid::new_v4();
    cp.propose_operator_command(NewCommand {
        id: manual,
        kind: "channel_rename",
        intent: &intent,
        target_community: None,
        proposed_by: &PROPOSER,
    })
    .await
    .expect("propose manual");
    let cancelled = cp
        .cancel_operator_command(manual, &APPROVER)
        .await
        .expect("manual cancel");
    assert_eq!(cancelled.cancelled_by.as_deref(), Some(APPROVER.as_slice()));
    assert!(cancelled.cancelled_at.is_some());
}
