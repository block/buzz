//! Postgres tests for operator commands, the signer mode and its quorum.
//! Each test owns a scratch database: the signer mode is deployment-wide.

use super::operator_commands::{CommandRefusal, CommandStatus, NewCommand, Step};
use crate::error::DbError;
use crate::test_support::{database_url, ScratchDb};
use crate::ControlPlane;
use serde_json::{json, Value};
use uuid::Uuid;

const A: [u8; 32] = [1; 32];
const B: [u8; 32] = [2; 32];
const C: [u8; 32] = [3; 32];

async fn fixture(prefix: &str) -> (ControlPlane, sqlx::PgPool, ScratchDb) {
    let (pool, scratch) = ScratchDb::migrated(&database_url(), prefix).await;
    (
        crate::Db::from_pool(pool.clone()).control_plane(),
        pool,
        scratch,
    )
}

async fn operator(pool: &sqlx::PgPool, key: [u8; 32]) {
    sqlx::query("INSERT INTO relay_operators (pubkey, role, added_by) VALUES ($1, 'operator', $1)")
        .bind(key.as_slice())
        .execute(pool)
        .await
        .unwrap();
}

fn new<'a>(id: Uuid, kind: &'a str, intent: &'a Value, by: &'a [u8]) -> NewCommand<'a> {
    NewCommand {
        id,
        kind,
        intent,
        target_community: None,
        proposed_by: by,
    }
}

/// Propose and, when the quorum completes, run `set_signer_mode`.
async fn switch(
    cp: &ControlPlane,
    id: Uuid,
    by: &[u8],
    approver: Option<&[u8]>,
    to: u8,
) -> crate::Result<()> {
    let intent = json!({ "signers": to });
    let mut step = cp
        .propose_operator_command(new(id, "signer_mode", &intent, by))
        .await?;
    if let (Step::Pending(_), Some(approver)) = (&step, approver) {
        step = cp.approve_operator_command(id, approver).await?;
    }
    match step {
        Step::Execute(mut completion) => {
            completion.set_signer_mode(to, &[]).await?;
            completion.finish(&json!({ "signers": to })).await?;
            Ok(())
        }
        Step::Pending(_) => panic!("expected the quorum to complete"),
        Step::Done(_) => Ok(()),
    }
}

fn refusal(result: crate::Result<impl Sized>) -> CommandRefusal {
    match result {
        Err(DbError::OperatorCommand(refusal)) => refusal,
        Err(other) => panic!("expected a refusal, got {other}"),
        Ok(_) => panic!("expected a refusal"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_one_executes_on_proposal_and_a_retry_replays_the_receipt() {
    let (cp, _pool, _db) = fixture("opcmd_m1").await;
    let id = Uuid::new_v4();
    let intent = json!({ "id": "b1" });
    let Step::Execute(completion) = cp
        .propose_operator_command(new(id, "backfill_start", &intent, &A))
        .await
        .unwrap()
    else {
        panic!("mode 1 executes on proposal");
    };
    completion
        .finish(&json!({ "started": true }))
        .await
        .unwrap();

    let Step::Done(replayed) = cp
        .propose_operator_command(new(id, "backfill_start", &intent, &A))
        .await
        .unwrap()
    else {
        panic!("a lost response is replayed");
    };
    assert_eq!(replayed.receipt, Some(json!({ "started": true })));

    let other = json!({ "id": "b2" });
    assert_eq!(
        refusal(
            cp.propose_operator_command(new(id, "backfill_start", &other, &A))
                .await
        ),
        CommandRefusal::IdReused
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_needs_a_different_approver_and_one_concurrent_approval_executes() {
    let (cp, pool, _db) = fixture("opcmd_m2").await;
    operator(&pool, A).await;
    operator(&pool, B).await;
    operator(&pool, C).await;
    switch(&cp, Uuid::new_v4(), &A, None, 2).await.unwrap();

    let id = Uuid::new_v4();
    let intent = json!({ "id": "b1" });
    assert!(matches!(
        cp.propose_operator_command(new(id, "backfill_start", &intent, &A))
            .await
            .unwrap(),
        Step::Pending(_)
    ));
    assert_eq!(
        refusal(cp.approve_operator_command(id, &A).await),
        CommandRefusal::SameSigner
    );

    // B holds the row lock; C's approval waits and then sees the receipt.
    let Step::Execute(first) = cp.approve_operator_command(id, &B).await.unwrap() else {
        panic!("B completes the quorum");
    };
    let racing = tokio::spawn({
        let cp = cp.clone();
        async move { cp.approve_operator_command(id, &C).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !racing.is_finished(),
        "the second approval waits on the row lock"
    );
    first.finish(&json!({ "started": true })).await.unwrap();
    let Step::Done(done) = racing.await.unwrap().unwrap() else {
        panic!("the late approval replays the receipt");
    };
    assert_eq!(done.approved_by.as_deref(), Some(B.as_slice()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn raising_the_mode_needs_two_eligible_keys() {
    let (cp, pool, _db) = fixture("opcmd_quorum").await;
    operator(&pool, A).await;
    sqlx::query("INSERT INTO service_operators (pubkey, command_id) VALUES ($1, $2)")
        .bind(C.as_slice())
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();
    // A service identity earns no quorum credit.
    assert_eq!(
        refusal(switch(&cp, Uuid::new_v4(), &A, None, 2).await),
        CommandRefusal::Quorum
    );
    operator(&pool, B).await;
    switch(&cp, Uuid::new_v4(), &A, None, 2).await.unwrap();
    assert_eq!(cp.operator_signer_mode().await.unwrap(), 2);
    // In mode 2 a removal that would leave one key is refused.
    let removal = json!({ "pubkey": hex::encode(B) });
    let id = Uuid::new_v4();
    cp.propose_operator_command(new(id, "operator_remove", &removal, &A))
        .await
        .unwrap();
    let Step::Execute(mut completion) = cp.approve_operator_command(id, &B).await.unwrap() else {
        panic!("B completes the quorum");
    };
    assert_eq!(
        refusal(completion.remove_operator(&B, false, &[]).await),
        CommandRefusal::Quorum
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn raising_the_mode_serializes_with_a_concurrent_removal() {
    let (cp, pool, _db) = fixture("opcmd_race").await;
    operator(&pool, A).await;
    operator(&pool, B).await;
    // A mode-1 removal holds the roster lock while the raise waits for it.
    let id = Uuid::new_v4();
    let removal = json!({ "pubkey": hex::encode(B) });
    let Step::Execute(mut remove) = cp
        .propose_operator_command(new(id, "operator_remove", &removal, &A))
        .await
        .unwrap()
    else {
        panic!("mode 1 executes on proposal");
    };
    assert!(remove.remove_operator(&B, false, &[]).await.unwrap());
    let raise = tokio::spawn({
        let cp = cp.clone();
        async move { switch(&cp, Uuid::new_v4(), &A, None, 2).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !raise.is_finished(),
        "the raise waits on the removal's locks"
    );
    remove.finish(&json!({ "removed": true })).await.unwrap();
    // The raise counts the committed roster: one key left.
    assert_eq!(refusal(raise.await.unwrap()), CommandRefusal::Quorum);
    assert_eq!(cp.operator_signer_mode().await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_changes_need_a_quiet_state_but_ignore_their_own_proposal_and_unapproved_inventories()
{
    let (cp, pool, _db) = fixture("opcmd_quiet").await;
    operator(&pool, A).await;
    operator(&pool, B).await;
    switch(&cp, Uuid::new_v4(), &A, None, 2).await.unwrap();

    // A superseded, unapproved user inventory and a read-only preview don't block.
    for (target, status) in [("npub-old", "inventoried"), ("read-only:npub", "approved")] {
        sqlx::query("INSERT INTO entity_deletion_requests (target, status, requested_by) VALUES ($1, $2, 'op')")
            .bind(target)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
    }
    // The downgrade's own pending proposal doesn't block it.
    switch(&cp, Uuid::new_v4(), &A, Some(&B), 1).await.unwrap();
    assert_eq!(cp.operator_signer_mode().await.unwrap(), 1);

    // Another pending command does block, in either direction.
    switch(&cp, Uuid::new_v4(), &A, None, 2).await.unwrap();
    let other = json!({ "id": "b1" });
    cp.propose_operator_command(new(Uuid::new_v4(), "backfill_start", &other, &A))
        .await
        .unwrap();
    assert_eq!(
        refusal(switch(&cp, Uuid::new_v4(), &A, Some(&B), 1).await),
        CommandRefusal::NotQuiet
    );

    // So does approved deletion work that hasn't finished.
    let pending = cp.list_pending_operator_commands().await.unwrap();
    for command in pending {
        cp.cancel_operator_command(command.id, &B).await.unwrap();
    }
    sqlx::query("INSERT INTO entity_deletion_requests (target, status, requested_by) VALUES ('npub-live', 'running', 'op')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        refusal(switch(&cp, Uuid::new_v4(), &A, Some(&B), 1).await),
        CommandRefusal::NotQuiet
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn any_operator_cancels_a_pending_command_and_it_never_executes() {
    let (cp, pool, _db) = fixture("opcmd_cancel").await;
    operator(&pool, A).await;
    operator(&pool, B).await;
    switch(&cp, Uuid::new_v4(), &A, None, 2).await.unwrap();
    let id = Uuid::new_v4();
    let intent = json!({ "id": "b1" });
    cp.propose_operator_command(new(id, "backfill_start", &intent, &A))
        .await
        .unwrap();
    let cancelled = cp.cancel_operator_command(id, &B).await.unwrap();
    assert_eq!(cancelled.status(), CommandStatus::Cancelled);
    assert_eq!(
        refusal(cp.approve_operator_command(id, &B).await),
        CommandRefusal::Cancelled
    );
}

async fn set_mode_two(pool: &sqlx::PgPool) {
    sqlx::query(
        "INSERT INTO operator_signer_mode (singleton, signers, command_id) \
         VALUES (true, 2, gen_random_uuid())",
    )
    .execute(pool)
    .await
    .expect("set signer mode");
}

fn dual_control_required(result: crate::Result<impl Sized>) {
    match result {
        Err(DbError::DualControlRequired) => {}
        Err(other) => panic!("expected dual_control_required, got {other}"),
        Ok(_) => panic!("expected dual_control_required"),
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_refuses_direct_roster_writes_inside_their_transaction() {
    let (cp, pool, _scratch) = fixture("oc_direct_roster").await;
    operator(&pool, A).await;
    operator(&pool, B).await;
    set_mode_two(&pool).await;
    dual_control_required(cp.upsert_relay_operator(&C, "operator", &A, false).await);
    dual_control_required(cp.upsert_relay_operator(&B, "moderator", &A, false).await);
    dual_control_required(cp.remove_relay_operator(&B, &A, false).await);
    let roster: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT pubkey, role FROM relay_operators ORDER BY pubkey")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        roster,
        vec![
            (A.to_vec(), "operator".to_string()),
            (B.to_vec(), "operator".to_string())
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mode_two_refuses_direct_policy_and_transfer_writes() {
    let (_cp, pool, _scratch) = fixture("oc_direct_policy").await;
    let db = crate::Db::from_pool(pool.clone());
    set_mode_two(&pool).await;
    let community = buzz_core::CommunityId::from_uuid(Uuid::new_v4());
    let scope = || crate::Scope::Home(community);
    dual_control_required(
        db.set_community_require_relay_membership(scope(), "a.example.org", true)
            .await,
    );
    let owner = "11".repeat(32);
    let request = crate::community_auth::PolicyRequest {
        tuple: crate::community_auth::UpgradeRequest {
            operation_id: Uuid::new_v4(),
            community_id: *community.as_uuid(),
            expected_host: "a.example.org".into(),
            actor_pubkey: owner.clone(),
            expected_owner_pubkey: owner.clone(),
            expected_issuer: "issuer.example.org".into(),
            operator_pubkey: "22".repeat(32),
        },
        requires_nip_fi: true,
        expected_policy_generation: 0,
        expected_requires_nip_fi: false,
    };
    dual_control_required(
        db.set_community_nip_fi_policy(scope(), &request, Ok(()))
            .await,
    );
    dual_control_required(
        db.set_nip_fi_allowlist_enabled(scope(), "a.example.org", true)
            .await,
    );
    let keys = nostr::Keys::generate();
    dual_control_required(
        db.transfer_ownership_single_signer(scope(), &"33".repeat(32), &owner, &keys)
            .await,
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_signer_mode_changes_serialize_without_deadlock() {
    let (cp, pool, _scratch) = fixture("oc_mode_race").await;
    operator(&pool, A).await;
    for _ in 0..5 {
        let (first, second) = tokio::join!(
            switch(&cp, Uuid::new_v4(), &A, None, 1),
            switch(&cp, Uuid::new_v4(), &A, None, 1),
        );
        // Each completion takes the mode lock exclusively before anything
        // else, so the second waits for the first instead of deadlocking.
        for result in [first, second] {
            match result {
                Ok(()) | Err(DbError::OperatorCommand(CommandRefusal::NotQuiet)) => {}
                Err(other) => panic!("a concurrent mode change failed: {other}"),
            }
        }
    }
}
