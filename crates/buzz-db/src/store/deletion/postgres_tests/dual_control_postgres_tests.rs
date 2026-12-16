//! Deletion approval under the signer mode. Each test owns a scratch
//! database because the mode is deployment-wide.

use super::*;
use crate::store::operator_commands::{NewCommand, Step};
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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_refuses_free_text_community_approval_and_mode_one_accepts_it() {
    let (db, store, _scratch) = scratch_store("dc_m2_free").await;
    let (request, _) = inventoried_request(&db, &store).await;
    store
        .approve(request.id, "pod-operator", None)
        .await
        .unwrap();
    set_mode(&db, 2).await;
    assert!(store
        .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_none());
    set_mode(&db, 1).await;
    assert!(store
        .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .unwrap()
        .is_some());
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
    let free = submit().await;
    let digest = free.inventory_digest.clone().unwrap();
    users
        .approve(free.id, "pod-operator", &digest)
        .await
        .unwrap();
    set_mode(&db, 2).await;
    assert!(entities
        .claim(free.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .is_err());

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
