//! Data backfill administration: list, detail and controls.
//!
//! See "Relay admin API" in `docs/data-backfills.md`. Every route needs a
//! signed, explicitly granted Operator. Every read is derived from PostgreSQL. Every control is
//! audited by the store in the transaction that settles it, and a repeated
//! `requestId` replays the recorded outcome.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use buzz_db::backfill::{
    Audited, BackfillId, BackfillRecord, BackfillState, LatestCheck, OperatorAction,
    OperatorRequest, Outcome,
};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::auth::{authorize_read, authorize_write};
use super::error::ApiError;
use crate::access::AccessSlot;
use crate::state::AppState;
use buzz_db::backfill::TransactionStart;
use buzz_db::operator_commands::{CommandCompletion, Step};

/// `POST /backfills/{id}/{action}` body.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ControlBody {
    request_id: Uuid,
}

fn invalid() -> ApiError {
    ApiError::bad_request("invalid_request", "invalid backfill request")
}

fn not_found() -> ApiError {
    ApiError {
        status: StatusCode::NOT_FOUND,
        code: "backfill_not_found",
        message: "backfill not found".to_owned(),
    }
}

fn unavailable(error: buzz_db::DbError) -> ApiError {
    if matches!(error, buzz_db::DbError::DualControlRequired) {
        return ApiError::dual_control_required();
    }
    tracing::warn!(error = %error.kind(), "backfill administration unavailable");
    ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "backfills_unavailable",
        message: "backfill state unavailable".to_owned(),
    }
}

/// The read model for one row: PostgreSQL state, its latest diagnostic
/// validation from the audit, and this relay's catalog.
fn view(state: &AppState, record: &BackfillRecord, check: Option<&LatestCheck>) -> Value {
    let claim = record
        .claim_owner
        .as_ref()
        .map(|owner| serde_json::json!({ "owner": owner, "until": record.claim_until }));
    let validation = record.validation_outcome.map(|outcome| {
        serde_json::json!({
            "outcome": outcome,
            "detail": record.validation_detail,
            "at": record.validated_at,
        })
    });
    let diagnostic = check.map(|check| {
        serde_json::json!({
            "outcome": check.outcome,
            "detail": check.detail,
            "at": check.at,
            "requestId": check.request_id,
        })
    });
    serde_json::json!({
        "id": record.id,
        "description": record.description,
        "state": record.state,
        "upperBound": record.upper_bound,
        "checkpoint": record.checkpoint,
        "generation": record.generation,
        "claim": claim,
        "attempts": record.attempts,
        "retryAt": record.retry_at,
        "retryEligible": matches!(record.state, BackfillState::Blocked | BackfillState::Failed),
        "batches": record.batches,
        "items": record.items,
        "lastError": record.last_error,
        "validation": validation,
        "diagnosticValidation": diagnostic,
        "registeredAt": record.registered_at,
        "startedAt": record.started_at,
        "completedAt": record.completed_at,
        "updatedAt": record.updated_at,
        "inBuild": state.backfills.definition(&record.id).is_some(),
        "gatesReadiness": state.backfills.gates_readiness(&record.id),
    })
}

/// [`view`] of one row, with its latest diagnostic validation.
async fn view_one(state: &AppState, record: &BackfillRecord) -> Result<Value, ApiError> {
    let checks = state
        .db
        .backfill_store()
        .latest_checks(std::slice::from_ref(&record.id))
        .await
        .map_err(unavailable)?;
    Ok(view(state, record, checks.get(&record.id)))
}

/// GET /backfills
///
/// Every backfill. Requires nip98 auth + an explicit Operator grant.
pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    let store = state.db.backfill_store();
    let records = store.list().await.map_err(unavailable)?;
    let ids: Vec<BackfillId> = records.iter().map(|r| r.id.clone()).collect();
    let checks = store.latest_checks(&ids).await.map_err(unavailable)?;
    let backfills: Vec<Value> = records
        .iter()
        .map(|r| view(&state, r, checks.get(&r.id)))
        .collect();
    Ok(Json(serde_json::json!({ "backfills": backfills })))
}

/// GET /backfills/{id}
///
/// One backfill. Requires nip98 auth + an explicit Operator grant.
pub(super) async fn detail(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    let id = BackfillId::new(id).map_err(|_| invalid())?;
    let record = state
        .db
        .backfill_store()
        .get(&id)
        .await
        .map_err(unavailable)?
        .ok_or_else(not_found)?;
    let backfill = view_one(&state, &record).await?;
    Ok(Json(serde_json::json!({ "backfill": backfill })))
}

/// Answer a control with its typed outcome and the row it reports. A
/// `conflict`, `reused` or `missing` outcome also carries the admin error
/// envelope, so clients that read only `error.code` still see the refusal.
async fn respond(
    state: &AppState,
    id: &BackfillId,
    action: OperatorAction,
    request_id: Uuid,
    outcome: Audited<impl Outcome>,
) -> Result<Response, ApiError> {
    let (refusal, body) = answer(state, id, action, request_id, outcome).await?;
    Ok(match refusal {
        Some(error) => error.into_response_with(body),
        None => (StatusCode::OK, Json(body)).into_response(),
    })
}

/// The answer body for a control's `outcome`, with its refusal if it is one.
async fn answer(
    state: &AppState,
    id: &BackfillId,
    action: OperatorAction,
    request_id: Uuid,
    outcome: Audited<impl Outcome>,
) -> Result<(Option<ApiError>, serde_json::Map<String, Value>), ApiError> {
    let (name, record, detail, replayed) = match &outcome {
        Audited::Fresh(outcome) => (outcome.name(), outcome.row(), outcome.detail(), false),
        Audited::Replayed(outcome) => (outcome.name(), outcome.row(), outcome.detail(), true),
        Audited::RequestReused(current) => ("reused", current.as_deref(), None, false),
    };
    let refusal = match name {
        "conflict" => Some((
            StatusCode::CONFLICT,
            "backfill_conflict",
            format!("backfill {}: conflict", action.as_str()),
        )),
        "missing" => Some((
            StatusCode::NOT_FOUND,
            "backfill_not_found",
            "backfill not found".to_owned(),
        )),
        "reused" => Some((
            StatusCode::CONFLICT,
            "request_id_reused",
            "requestId belongs to another actor, action or backfill".to_owned(),
        )),
        _ => None,
    };
    let backfill = match record {
        Some(record) => Some(view_one(state, record).await?),
        None => None,
    };
    let mut body = serde_json::Map::new();
    body.insert("id".to_owned(), Value::from(id.as_str()));
    body.insert("action".to_owned(), Value::from(action.as_str()));
    body.insert("requestId".to_owned(), Value::from(request_id.to_string()));
    body.insert("outcome".to_owned(), Value::from(name));
    body.insert("replayed".to_owned(), Value::from(replayed));
    body.insert("detail".to_owned(), Value::from(detail));
    body.insert("backfill".to_owned(), backfill.unwrap_or(Value::Null));
    let refusal = refusal.map(|(status, code, message)| ApiError {
        status,
        code,
        message,
    });
    Ok((refusal, body))
}

/// The `backfill_start` command: start the intent's backfill on the
/// completion's transaction, audited under the command's ID for its
/// proposer. The receipt is the body `POST /backfills/{id}/start` answers;
/// a refusal leaves the command pending. An executed command is not a
/// successful start: a failed capture commits a receipt with `outcome:
/// "failed"` and its diagnostic in `detail`. A capture that times out loses the
/// completion's transaction; the attempt is then recorded as a direct start
/// records it (bounded retry and failure accounting, fenced to the row as
/// read) on a resumed completion, so the command executes with that failed
/// receipt and the backfill retries on its own schedule.
pub(crate) async fn start_for_command(
    state: &AppState,
    completion: Box<CommandCompletion>,
    intent: &Value,
) -> Result<(Box<CommandCompletion>, Value), (StatusCode, Json<Value>)> {
    let flat = |error: ApiError| {
        (
            error.status,
            Json(serde_json::json!({ "error": error.code, "message": error.message })),
        )
    };
    let id = intent["id"]
        .as_str()
        .and_then(|id| BackfillId::new(id.to_owned()).ok())
        .ok_or_else(|| flat(invalid()))?;
    let definition = state.backfills.definition(&id).ok_or_else(|| {
        flat(ApiError {
            status: StatusCode::CONFLICT,
            code: "backfill_not_in_build",
            message: "this relay build has no definition for the backfill".to_owned(),
        })
    })?;
    let CommandCompletion {
        tx,
        mut command,
        mut signers,
    } = *completion;
    let actor: [u8; 32] = command
        .proposed_by
        .as_slice()
        .try_into()
        .map_err(|_| flat(ApiError::internal()))?;
    let request = OperatorRequest {
        request_id: command.id,
        actor,
    };
    let store = state.db.backfill_store();
    let limits = state.backfills.limits();
    let (tx, outcome) = match definition
        .start_in_transaction(&store, tx, limits, &request)
        .await
        .map_err(|error| flat(unavailable(error)))?
    {
        TransactionStart::Settled(tx, outcome) => (tx, *outcome),
        TransactionStart::TimedOut(current) => {
            let resumed = state
                .db
                .control_plane()
                .resume_operator_command(&command)
                .await
                .map_err(|error| flat(unavailable(error)))?;
            let Step::Execute(resumed) = resumed else {
                // Another request settled the command meanwhile, or the
                // mode changed: a retry replays or re-proposes it.
                return Err(flat(ApiError {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    code: "start_timed_out",
                    message: "the backfill start timed out; retry the command".to_owned(),
                }));
            };
            let mut resumed = *resumed;
            // The timeout dropped the roster lock, so a signer may have been
            // removed meanwhile; a refusal rolls back, recording nothing.
            crate::api::commands::check_signers_still_eligible(state, &mut resumed).await?;
            (command, signers) = (resumed.command, resumed.signers);
            store
                .record_start_timeout_in_transaction(resumed.tx, &current, limits, &request)
                .await
                .map_err(|error| flat(unavailable(error)))?
        }
    };
    let (refusal, body) = answer(
        state,
        &id,
        OperatorAction::Start,
        request.request_id,
        outcome,
    )
    .await
    .map_err(flat)?;
    if let Some(error) = refusal {
        return Err(flat(error));
    }
    Ok((
        Box::new(CommandCompletion {
            tx,
            command,
            signers,
        }),
        Value::Object(body),
    ))
}

/// POST /backfills/{id}/{action}
///
/// Apply one lifecycle action (`start`, `pause`, `resume`, `retry`) or run
/// diagnostic validation (`validate`). Requires nip98 auth + an explicit
/// Operator grant.
pub(super) async fn control(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    body_bytes: Bytes,
) -> Result<Response, ApiError> {
    // Name the backfill and request on the access line before authorizing,
    // so a refused attempt is correlated too. Only a valid ID and UUID are
    // kept, which bounds what a caller can put in the log.
    let id = BackfillId::new(id).ok();
    let body = serde_json::from_slice::<ControlBody>(&body_bytes).ok();
    slot.detail(crate::access::Detail {
        backfill_id: id.as_ref().map(|id| id.as_str().to_owned()),
        backfill_request_id: body.as_ref().map(|body| body.request_id),
        ..Default::default()
    });
    let operator = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    let id = id.ok_or_else(invalid)?;
    let action = OperatorAction::parse(&action).ok_or_else(invalid)?;
    if action == OperatorAction::Start {
        if let Err(refusal) = crate::api::commands::require_single(
            &state,
            crate::api::commands::Action::BackfillStart,
        )
        .await
        {
            return Ok(super::error::nested(refusal));
        }
    }
    let request_id = body
        .map(|body| body.request_id)
        .filter(|request_id| !request_id.is_nil())
        .ok_or_else(invalid)?;
    let operator_request = OperatorRequest {
        request_id,
        actor: operator.pubkey,
    };
    let store = state.db.backfill_store();
    let limits = state.backfills.limits();
    let definition = state.backfills.definition(&id);
    const NOT_IN_BUILD: &str = "this relay build has no definition for the backfill";
    if action == OperatorAction::Validate {
        let checked = match definition {
            Some(definition) => definition.check(&store, limits, &operator_request).await,
            None => {
                store
                    .check_unavailable(&id, &operator_request, NOT_IN_BUILD)
                    .await
            }
        }
        .map_err(unavailable)?;
        return respond(&state, &id, action, request_id, checked).await;
    }
    let controlled = match action {
        OperatorAction::Start => match definition {
            Some(definition) => definition.start(&store, limits, &operator_request).await,
            None => {
                store
                    .refuse_start(&id, &operator_request, NOT_IN_BUILD)
                    .await
            }
        },
        OperatorAction::Pause => store.pause(&id, &operator_request).await,
        OperatorAction::Resume => store.resume(&id, &operator_request).await,
        OperatorAction::Retry => store.retry(&id, &operator_request).await,
        OperatorAction::Validate => return Err(invalid()),
    }
    .map_err(unavailable)?;
    respond(&state, &id, action, request_id, controlled).await
}

#[cfg(test)]
#[path = "backfills_tests.rs"]
mod postgres_tests;
