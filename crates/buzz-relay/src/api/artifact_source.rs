use super::api_error;
use crate::state::AppState;
use axum::{http::StatusCode, Json};
use buzz_core::{
    artifact::canonical_uuid,
    artifact_source::{Proof, MAX_INVENTORY, MAX_INVENTORY_BYTES, PROOF_SECONDS},
    kind::KIND_ARTIFACT_SOURCE,
    TenantContext,
};
use buzz_db::artifact_source::SourceScope;
use nostr::{EventBuilder, Kind, PublicKey};
use serde_json::{json, Value};
use std::time::Duration;

const READ_BUDGET: Duration = Duration::from_secs(5);
pub(crate) static SOURCE_WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub(crate) fn capability(enrollment_enabled: bool) -> Value {
    json!({
        "version": 1,
        "command_kind": KIND_ARTIFACT_SOURCE,
        "enrollment_enabled": enrollment_enabled,
        "max_inventory": MAX_INVENTORY,
        "max_inventory_row_bytes": MAX_INVENTORY_BYTES,
        "proof_seconds": PROOF_SECONDS,
    })
}

pub(super) async fn query(
    state: &AppState,
    tenant: &TenantContext,
    owner: &PublicKey,
    filter: &Value,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let object = filter
        .as_object()
        .filter(|value| {
            value
                .keys()
                .all(|key| matches!(key.as_str(), "artifact" | "scope" | "#h" | "operation"))
        })
        .ok_or_else(invalid)?;
    let scope = object
        .get("scope")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let channels = object
        .get("#h")
        .and_then(Value::as_array)
        .filter(|ids| ids.len() == 1)
        .ok_or_else(invalid)?;
    let channel = channels[0].as_str().ok_or_else(invalid)?;
    let scope = SourceScope {
        community: tenant.community(),
        owner: *owner,
        id: canonical_uuid(scope).map_err(|_| invalid())?,
        channel: canonical_uuid(channel).map_err(|_| invalid())?,
        epoch: state.config.artifact_source_epoch,
    };
    if let Some(operation) = object.get("operation") {
        let operation = operation
            .as_str()
            .and_then(|id| canonical_uuid(id).ok())
            .ok_or_else(invalid)?;
        let result = tokio::time::timeout(
            READ_BUDGET,
            state.db.artifact_source_operation(scope, operation),
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
        return Ok(Json(json!({"operation":result})));
    }
    inventory(state, scope).await
}

async fn inventory(
    state: &AppState,
    scope: SourceScope,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let Ok(permit) = SOURCE_WORK.try_acquire() else {
        return Ok(incomplete());
    };
    let started_at = chrono::Utc::now().timestamp() as u64;
    let deadline = tokio::time::Instant::now() + READ_BUDGET;
    let db = state.db.clone();
    let worker = tokio::spawn(async move {
        let _permit = permit;
        db.artifact_source_inventory(scope, deadline).await
    });
    let Ok(Ok(Ok(Some(inventory)))) = tokio::time::timeout_at(deadline, worker).await else {
        return Ok(incomplete());
    };
    let Some(generation) = inventory.complete_generation else {
        return Ok(Json(json!({
            "rows":inventory.rows,"generation":inventory.generation,"coverage":"incomplete"
        })));
    };
    let proof = Proof {
        community: *scope.community.as_uuid(),
        owner: scope.owner,
        channel: scope.channel,
        scope: scope.id,
        generation,
        started_at,
    };
    let payload = serde_json::to_string(&proof).map_err(|_| unavailable())?;
    let proof = EventBuilder::new(Kind::Custom(KIND_ARTIFACT_SOURCE as u16), payload)
        .sign_with_keys(&state.relay_keypair)
        .map_err(|_| unavailable())?;
    Ok(Json(json!({
        "rows":inventory.rows,"generation":inventory.generation,"coverage":"complete","proof":proof,
    })))
}

fn incomplete() -> Json<Value> {
    Json(json!({"rows":[],"coverage":"incomplete"}))
}

fn invalid() -> (StatusCode, Json<Value>) {
    api_error(StatusCode::BAD_REQUEST, "invalid artifact source filter")
}

fn unavailable() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "artifact source read unavailable",
    )
}
