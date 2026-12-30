//! The `community_deletion_approve` and `user_deletion_approve` operator
//! commands. Executing one records the approval of one exact frozen
//! inventory, linked to the command; the deletion workers still delete. In
//! two-signer mode only such a linked approval lets a worker claim the
//! deletion.

use std::collections::HashMap;

use axum::{http::StatusCode, Json};
use buzz_db::operator_commands::{CommandCompletion, OperatorCommand};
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

use super::refuse;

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

/// What each pending deletion approval among `commands` would delete, keyed
/// by command id: only when its request is still `inventoried` with exactly
/// the command's digest. Settled commands and unreadable intents get none.
pub(super) async fn pending_targets(
    state: &AppState,
    commands: &[&OperatorCommand],
) -> HashMap<Uuid, Value> {
    let (mut community, mut user) = (Vec::new(), Vec::new());
    for command in commands {
        if command.status() != buzz_db::operator_commands::CommandStatus::Pending {
            continue;
        }
        let Ok(intent) = parse(&command.intent) else {
            continue;
        };
        let wanted = (command.id, intent.request_id, intent.inventory_digest);
        match command.kind.as_str() {
            "community_deletion_approve" => community.push(wanted),
            "user_deletion_approve" => user.push(wanted),
            _ => {}
        }
    }
    let cp = state.db.control_plane();
    let mut targets = HashMap::new();
    if !community.is_empty() {
        let (commands, ids, digests) = columns(community);
        let found = cp
            .inventoried_community_deletion_targets(&commands, &ids, &digests)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "community deletion target lookup failed");
                Vec::new()
            });
        for (command, community_id, host) in found {
            let target = json!({ "community_id": community_id, "community_host": host });
            targets.insert(command, target);
        }
    }
    if !user.is_empty() {
        let (commands, ids, digests) = columns(user);
        let found = cp
            .inventoried_user_deletion_targets(&commands, &ids, &digests)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "user deletion target lookup failed");
                Vec::new()
            });
        for (command, pubkey) in found {
            targets.insert(command, json!({ "pubkey": pubkey }));
        }
    }
    targets
}

/// `(command id, request id, digest)` rows as the lookup's parallel columns.
fn columns(wanted: Vec<(Uuid, Uuid, String)>) -> (Vec<Uuid>, Vec<Uuid>, Vec<String>) {
    let (mut commands, mut ids, mut digests) = (Vec::new(), Vec::new(), Vec::new());
    for (command, id, digest) in wanted {
        commands.push(command);
        ids.push(id);
        digests.push(digest);
    }
    (commands, ids, digests)
}
