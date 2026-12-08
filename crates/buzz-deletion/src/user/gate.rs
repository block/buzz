//! Request-wide identity revocation with a durable success receipt.

use anyhow::{ensure, Context, Result};
use buzz_db::entity_deletion::{EntityDeletionStore, EntityLease, EntityRequest, EntityStage};
use buzz_db::user_deletion::UserDeletionInventory;
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::worker::RunOptions;

mod transport;
pub(super) use transport::IdentityGateConfig;

#[derive(Deserialize, serde::Serialize)]
struct Receipt {
    request_id: Uuid,
    pubkey: String,
    identity_revoked: bool,
    identity_blocked: bool,
    revoked_at: DateTime<FixedOffset>,
}

fn receipt(value: &Value, request_id: Uuid, pubkey: &str) -> Result<Receipt> {
    let receipt: Receipt = serde_json::from_value(value.clone())
        .map_err(|_| anyhow::anyhow!("invalid identity revocation receipt"))?;
    ensure!(
        receipt.request_id == request_id
            && receipt.pubkey == pubkey
            && receipt.identity_revoked
            && receipt.identity_blocked,
        "identity revocation receipt does not match this request"
    );
    // Parsing the timestamp validates the protocol; it is not cleanup readiness.
    Ok(receipt)
}

pub(super) fn confirmed(value: &Value, request_id: Uuid, pubkey: &str) -> bool {
    receipt(value, request_id, pubkey).is_ok()
}

pub(super) fn skipped() -> Value {
    json!({"skipped":true,"reason":"no_identity_provider"})
}

pub(super) fn account_absent() -> Value {
    json!({"skipped":true,"reason":"account_not_found"})
}

pub(super) fn operator_skip() -> Value {
    json!({"skipped":true,"reason":"skip_account"})
}

pub(super) fn skips_account(result: &Value) -> bool {
    *result == skipped() || *result == account_absent() || *result == operator_skip()
}

pub(super) async fn handle(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    request: &EntityRequest,
    options: &RunOptions,
) -> Result<()> {
    ensure!(options.delete, "real workflow execution requires --delete");
    let inventory = UserDeletionInventory::read(request)?;
    ensure!(
        row.request_id == request.id
            && row.stage == "gate_user"
            && row.target_community_id.is_none()
            && row.metadata_json["inputs"] == inventory.inputs(&request.target, None)?,
        "identity gate differs from approved request-wide inventory"
    );
    let local_skip = if inventory.skip_account {
        operator_skip()
    } else {
        skipped()
    };
    if let Some(saved) = row.metadata_json.get("waiting") {
        if *saved == local_skip {
            ensure!(
                inventory.skip_account || options.identity.is_none(),
                "identity provider configuration changed during the block stage"
            );
            return Ok(store.save_stage_success(lease, row.id, local_skip).await?);
        }
        ensure!(
            saved["reason"] != "inspect_block_outcome",
            "inspect the previous block outcome before proceeding"
        );
        let saved_receipt = saved
            .get("identity_receipt")
            .context("missing saved identity receipt")?;
        let revoked = receipt(saved_receipt, request.id, &request.target)?;
        store
            .save_stage_success(lease, row.id, json!({"identity_receipt":revoked}))
            .await?;
        return Ok(());
    }
    ensure!(
        row.status == "pending",
        "inspect the previous block outcome before proceeding"
    );
    let Some(config) = options
        .identity
        .as_ref()
        .filter(|_| !inventory.skip_account)
    else {
        store
            .start_stage_with_waiting(lease, row.id, Some(local_skip.clone()))
            .await?;
        store.save_stage_success(lease, row.id, local_skip).await?;
        return Ok(());
    };
    let outbound =
        config.prepare_block(&json!({"request_id":request.id,"pubkey":request.target}))?;
    store
        .start_stage_with_waiting(
            lease,
            row.id,
            Some(json!({"reason":"inspect_block_outcome"})),
        )
        .await?;
    let result = match config.send(outbound, request.id, &request.target).await? {
        Some(body) => {
            json!({"identity_receipt":receipt(&body, request.id, &request.target)?,"provider_endpoint":config.provider_endpoint()})
        }
        None => account_absent(),
    };
    store.save_stage_success(lease, row.id, result).await?;
    Ok(())
}

#[cfg(test)]
#[path = "gate_postgres_tests.rs"]
mod postgres_tests;
