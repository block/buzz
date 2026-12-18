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
    let inventory = UserDeletionInventory::read(&request)?;
    ensure!(
        options.delete
            && !request.is_user_preview()
            && row.stage == "delete_account"
            && row.request_id == request.id
            && row.target_community_id.is_none()
            && row.metadata_json["inputs"] == inventory.inputs(&request.target, None)?,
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
    let gate_result = &gate.metadata_json["result"];
    ensure!(
        inventory.skip_account == (*gate_result == super::gate::operator_skip()),
        "account choice differs from approved request"
    );
    let identity = if inventory.skip_account || *gate_result == super::gate::account_absent() {
        None
    } else {
        ensure!(
            (*gate_result == super::gate::skipped()) == options.identity.is_none(),
            "identity provider configuration changed since the block stage"
        );
        options.identity.as_ref()
    };
    if let Some(provider) = identity {
        let endpoint = gate_result["provider_endpoint"].as_str().context(
            "inspect the original provider: the block receipt predates endpoint recording",
        )?;
        ensure!(
            endpoint == provider.provider_endpoint(),
            "identity provider endpoint changed since the block stage"
        );
    }
    if !inventory.skip_account && !options.cleanup_verified {
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"awaiting_verified_buzz_cleanup"})),
            )
            .await?;
        return Ok(HandlerProgress::Waiting);
    }
    let result = if let Some(identity) = identity {
        let body = json!({"request_id":request.id,"pubkey":request.target});
        let outbound = identity.prepare_delete_account(&body)?;
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"inspect_account_deletion_outcome"})),
            )
            .await?;
        match identity.send(outbound, request.id, &request.target).await? {
            None => super::gate::account_absent(),
            Some(receipt) => {
                ensure!(
                    matches_receipt(&receipt, request.id, &request.target),
                    "account deletion unconfirmed; inspect the original account"
                );
                json!({"deletion_receipt":{"request_id":request.id,"pubkey":request.target,"account_deleted":true}})
            }
        }
    } else {
        store
            .start_stage_with_waiting(
                lease,
                row.id,
                Some(json!({"reason":"awaiting_verified_buzz_cleanup"})),
            )
            .await?;
        gate_result.clone()
    };
    store.save_stage_success(lease, row.id, result).await?;
    Ok(HandlerProgress::Advance)
}

pub(super) fn confirmed(receipt: &Value, id: uuid::Uuid, target: &str) -> bool {
    super::gate::skips_account(receipt) || matches_receipt(&receipt["deletion_receipt"], id, target)
}

fn matches_receipt(receipt: &Value, id: uuid::Uuid, target: &str) -> bool {
    receipt["request_id"] == json!(id)
        && receipt["pubkey"] == target
        && receipt["account_deleted"] == true
}

/// Print a stage's saved operator warning: the tables automated cleanup does
/// not fully cover, and what the operator must confirm before verifying
/// cleanup. It never blocks deletion.
pub(super) fn print_warning(warning: &Value) {
    let tables: Vec<&str> = warning["tables"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|gap| gap["table"].as_str())
        .collect();
    eprintln!(
        "Warning: {} {}",
        warning["message"].as_str().unwrap_or_default(),
        tables.join(", ")
    );
    for gap in warning["tables"].as_array().into_iter().flatten() {
        if gap["status"] == "not_in_plan" {
            eprintln!(
                "Warning: {}: {}",
                gap["table"].as_str().unwrap_or_default(),
                gap["note"].as_str().unwrap_or_default()
            );
        }
    }
    for check in warning["checks"].as_array().into_iter().flatten() {
        eprintln!("Check: {}", check.as_str().unwrap_or_default());
    }
}

/// Account deletion, and only account deletion, carries the coverage warning,
/// and it outlives the stage's temporary waiting data.
#[cfg(test)]
pub(super) fn assert_saved_warning(history: &[buzz_db::entity_deletion::EntityStage]) {
    for stage in history {
        let expected = (stage.stage == "delete_account")
            .then(buzz_db::user_deletion::table_registry::coverage_gaps);
        assert_eq!(
            stage.metadata_json.get("warning"),
            expected.as_ref(),
            "{}",
            stage.stage
        );
    }
    assert!(history.iter().any(|stage| stage.stage == "delete_account"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_confirmation_requires_a_matching_deletion_receipt() {
        let id = uuid::Uuid::new_v4();
        let receipt = json!({"request_id":id,"pubkey":"user","account_deleted":true});
        assert!(!confirmed(&receipt, id, "user"));
        let result = json!({"deletion_receipt":receipt});
        assert!(confirmed(&result, id, "user"));
        assert!(!confirmed(&result, id, "other"));
        assert!(!confirmed(&result, uuid::Uuid::new_v4(), "user"));
    }
}
