//! Final account deletion after an operator verifies cleanup for this request.
use super::{handlers::HandlerProgress, worker::RunOptions};
use anyhow::{ensure, Context, Result};
use buzz_db::entity_deletion::{EntityDeletionStore, EntityLease, EntityStage};
use buzz_db::user_deletion::UserDeletionInventory;
use serde_json::{json, Value};

pub(super) async fn handle(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &RunOptions,
) -> Result<HandlerProgress> {
    let inspection = store.inspect(lease.request_id).await?;
    let request = inspection.request;
    ensure!(
        options.delete
            && !request.is_user_preview()
            && super::workflow::is_final_account_stage(&row.stage)
            && row.request_id == request.id
            && row.target_community_id.is_none()
            && row.metadata_json["inputs"]
                == UserDeletionInventory::read(&request)?.inputs(&request.target, None)?,
        "finalization differs from approved request"
    );
    // A prior process may have sent a destructive request before losing its
    // response or lease. The service does not deduplicate by request ID.
    if let Some(waiting) = row.metadata_json.get("waiting") {
        ensure!(
            waiting["reason"] == "awaiting_verified_buzz_cleanup",
            "inspect the previous external deletion outcome before proceeding: {}",
            waiting["reason"]
        );
    } else {
        ensure!(
            row.status == "pending",
            "inspect the previous account deletion attempt before proceeding"
        );
    }
    let gate = inspection
        .stage_history
        .iter()
        .find(|stage| stage.stage == "gate_user")
        .context("missing access block stage")?;
    let skipped = gate.metadata_json["result"] == super::gate::skipped();
    ensure!(
        skipped == options.identity.is_none(),
        "identity provider configuration changed since the block stage"
    );
    // Earlier block receipts predate endpoint recording. Their manual verification
    // still uses the operator-configured provider.
    if let Some(endpoint) = gate.metadata_json["result"].get("provider_endpoint") {
        ensure!(
            endpoint.as_str()
                == options
                    .identity
                    .as_ref()
                    .map(|provider| provider.provider_endpoint()),
            "identity provider endpoint changed since the block stage"
        );
    }
    if !options.cleanup_verified {
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"awaiting_verified_buzz_cleanup"})),
            )
            .await?;
        return Ok(HandlerProgress::Waiting);
    }
    let result = if let Some(identity) = &options.identity {
        let body = json!({"request_id":request.id,"pubkey":request.target});
        let outbound = identity.prepare_delete_account(&body)?;
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"inspect_account_deletion_outcome"})),
            )
            .await?;
        let receipt = identity.send(outbound).await?;
        ensure!(
            matches_receipt(&receipt, request.id, &request.target, "account_deleted"),
            "account deletion unconfirmed; inspect the original account"
        );
        json!({"deletion_receipt":{"request_id":request.id,"pubkey":request.target,"account_deleted":true}})
    } else {
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"awaiting_verified_buzz_cleanup"})),
            )
            .await?;
        super::gate::skipped()
    };
    store.save_stage_success(lease, row.id, result).await?;
    Ok(HandlerProgress::Advance)
}

pub(super) fn confirmed(receipt: &Value, id: uuid::Uuid, target: &str) -> bool {
    receipt == &super::gate::skipped()
        || matches_receipt(&receipt["deletion_receipt"], id, target, "account_deleted")
        || (matches_receipt(&receipt["account_receipt"], id, target, "account_deleted")
            && matches_receipt(&receipt["login_receipt"], id, target, "auth0_deleted"))
}

fn matches_receipt(receipt: &Value, id: uuid::Uuid, target: &str, flag: &str) -> bool {
    receipt["request_id"] == json!(id) && receipt["pubkey"] == target && receipt[flag] == true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_receipt_cannot_complete_separate_deletions() {
        let id = uuid::Uuid::new_v4();
        let combined =
            json!({"request_id":id,"pubkey":"user","auth0_deleted":true,"account_deleted":true});
        assert!(!confirmed(&combined, id, "user"));
    }
}
