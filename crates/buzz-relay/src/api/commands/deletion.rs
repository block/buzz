//! The `community_deletion_approve` and `user_deletion_approve` operator
//! commands. Executing one records the approval of one exact frozen
//! inventory, linked to the command; the deletion workers still delete. In
//! two-signer mode only such a linked approval lets a worker claim the
//! deletion.

use axum::{http::StatusCode, Json};
use buzz_db::operator_commands::CommandCompletion;
use buzz_db::DbError;
use nostr::PublicKey;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::state::AppState;

type Refusal = (StatusCode, Json<Value>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    request_id: Uuid,
    inventory_digest: String,
}

fn refuse(status: StatusCode, error: &str, message: impl Into<String>) -> Refusal {
    (
        status,
        Json(json!({ "error": error, "message": message.into() })),
    )
}

fn parse(intent: &Value) -> Result<Intent, Refusal> {
    let intent: Intent = serde_json::from_value(intent.clone())
        .map_err(|error| refuse(StatusCode::BAD_REQUEST, "invalid_intent", error.to_string()))?;
    let hex64 = intent.inventory_digest.len() == 64
        && intent
            .inventory_digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !hex64 {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "invalid_intent",
            "inventory_digest must be 64 lowercase hex characters",
        ));
    }
    Ok(intent)
}

/// The answer for a refused approval: the request no longer matches what
/// was proposed, so the command cannot execute.
fn deletion_error(error: DbError) -> Refusal {
    match error {
        DbError::NotFound(message) => refuse(StatusCode::NOT_FOUND, "deletion_not_found", message),
        DbError::DeletionSafety(message) => refuse(
            StatusCode::CONFLICT,
            "deletion_precondition_failed",
            message,
        ),
        DbError::InvalidData(message) => refuse(StatusCode::BAD_REQUEST, "invalid_intent", message),
        error => {
            tracing::error!(%error, "deletion approval command failed");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "request failed",
            )
        }
    }
}

/// Approve an `inventoried` community deletion with exactly this digest;
/// owner intake must still be archived, active and solely owned by its
/// requester.
pub(super) async fn approve_community(
    _state: &AppState,
    completion: &mut CommandCompletion,
    intent: &Value,
    approver: &PublicKey,
) -> Result<Value, Refusal> {
    let intent = parse(intent)?;
    let request = completion
        .approve_community_deletion(
            intent.request_id,
            &intent.inventory_digest,
            &approver.to_hex(),
        )
        .await
        .map_err(deletion_error)?;
    Ok(json!({
        "request_id": request.id,
        "inventory_digest": intent.inventory_digest,
        "stage": request.stage.to_string(),
        "approved_by": approver.to_hex(),
    }))
}

/// Approve an `inventoried` user deletion with exactly this digest.
pub(super) async fn approve_user(
    _state: &AppState,
    completion: &mut CommandCompletion,
    intent: &Value,
    approver: &PublicKey,
) -> Result<Value, Refusal> {
    let intent = parse(intent)?;
    let request = completion
        .approve_user_deletion(
            intent.request_id,
            &intent.inventory_digest,
            &approver.to_hex(),
        )
        .await
        .map_err(deletion_error)?;
    Ok(json!({
        "request_id": request.id,
        "inventory_digest": intent.inventory_digest,
        "status": request.status,
        "approved_by": approver.to_hex(),
    }))
}
