//! Data backfill administration: list, detail and operator controls.
//!
//! See "Relay admin API" in `docs/data-backfills.md`. Every read is derived
//! from PostgreSQL. Every control is audited by the store in the transaction
//! that settles it, and a repeated `request_id` replays the recorded outcome.

use super::*;
use buzz_db::backfill::{
    Audited, BackfillId, BackfillRecord, BackfillState, LatestCheck, OperatorAction,
    OperatorRequest, Outcome,
};

const PATH: &str = "/operator/backfills";

/// `GET /operator/backfills`: every backfill, or the one named by `id`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadQuery {
    id: Option<String>,
}

/// `POST /operator/backfills`: one control.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlRequest {
    id: String,
    action: String,
    request_id: Uuid,
}

type Error = (StatusCode, Json<Value>);

fn invalid() -> Error {
    coded_api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "invalid backfill request",
    )
}

fn unavailable(error: buzz_db::DbError) -> Error {
    tracing::warn!(error = %error.kind(), "backfill administration unavailable");
    coded_api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "backfills_unavailable",
        "backfill state unavailable",
    )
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
            "request_id": check.request_id,
        })
    });
    serde_json::json!({
        "id": record.id,
        "description": record.description,
        "state": record.state,
        "upper_bound": record.upper_bound,
        "checkpoint": record.checkpoint,
        "generation": record.generation,
        "claim": claim,
        "attempts": record.attempts,
        "retry_at": record.retry_at,
        "retry_eligible": matches!(record.state, BackfillState::Blocked | BackfillState::Failed),
        "batches": record.batches,
        "items": record.items,
        "last_error": record.last_error,
        "validation": validation,
        "diagnostic_validation": diagnostic,
        "registered_at": record.registered_at,
        "started_at": record.started_at,
        "completed_at": record.completed_at,
        "updated_at": record.updated_at,
        "in_build": state.backfills.definition(&record.id).is_some(),
        "gates_readiness": state.backfills.gates_readiness(&record.id),
    })
}

/// [`view`] of one row, with its latest diagnostic validation.
async fn view_one(state: &AppState, record: &BackfillRecord) -> Result<Value, Error> {
    let checks = state
        .db
        .backfill_store()
        .latest_checks(std::slice::from_ref(&record.id))
        .await
        .map_err(unavailable)?;
    Ok(view(state, record, checks.get(&record.id)))
}

/// List every backfill, or read one with `?id=`.
pub async fn read_backfills(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(&state, &slot, &headers, "GET", PATH, raw.as_deref(), None).await?;
    let query: ReadQuery =
        serde_urlencoded::from_str(raw.as_deref().unwrap_or_default()).map_err(|_| invalid())?;
    let store = state.db.backfill_store();
    match query.id {
        None => {
            let records = store.list().await.map_err(unavailable)?;
            let ids: Vec<BackfillId> = records.iter().map(|r| r.id.clone()).collect();
            let checks = store.latest_checks(&ids).await.map_err(unavailable)?;
            let backfills: Vec<Value> = records
                .iter()
                .map(|r| view(&state, r, checks.get(&r.id)))
                .collect();
            Ok(Json(serde_json::json!({ "backfills": backfills })))
        }
        Some(id) => {
            let id = BackfillId::new(id).map_err(|_| invalid())?;
            let record = store.get(&id).await.map_err(unavailable)?.ok_or_else(|| {
                coded_api_error(
                    StatusCode::NOT_FOUND,
                    "backfill_not_found",
                    "backfill not found",
                )
            })?;
            let backfill = view_one(&state, &record).await?;
            Ok(Json(serde_json::json!({ "backfill": backfill })))
        }
    }
}

/// Answer a control with its typed outcome and the row it reports.
async fn respond(
    state: &AppState,
    request: &ControlRequest,
    action: OperatorAction,
    outcome: Audited<impl Outcome>,
) -> Result<axum::response::Response, Error> {
    use axum::response::IntoResponse;
    let (name, record, detail, replayed) = match &outcome {
        Audited::Fresh(outcome) => (outcome.name(), outcome.row(), outcome.detail(), false),
        Audited::Replayed(outcome) => (outcome.name(), outcome.row(), outcome.detail(), true),
        Audited::RequestReused(current) => ("reused", current.as_deref(), None, false),
    };
    let (status, code, error) = match name {
        "conflict" => (StatusCode::CONFLICT, Some("backfill_conflict"), None),
        "missing" => (StatusCode::NOT_FOUND, Some("backfill_not_found"), None),
        "reused" => (
            StatusCode::CONFLICT,
            Some("request_id_reused"),
            Some("request_id belongs to another actor, action or backfill".to_owned()),
        ),
        _ => (StatusCode::OK, None, None),
    };
    let backfill = match record {
        Some(record) => Some(view_one(state, record).await?),
        None => None,
    };
    let mut body = serde_json::json!({
        "id": request.id,
        "action": action.as_str(),
        "request_id": request.request_id,
        "outcome": name,
        "replayed": replayed,
        "detail": detail,
        "backfill": backfill,
    });
    if let Some(code) = code {
        body["code"] = Value::from(code);
        let error = error.unwrap_or_else(|| format!("backfill {}: {name}", action.as_str()));
        body["error"] = Value::from(error);
    }
    Ok((status, Json(body)).into_response())
}

/// Apply one lifecycle action or run diagnostic validation.
pub async fn control_backfill(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Result<axum::response::Response, Error> {
    // Name the backfill and request on the access line before authorizing,
    // so a refused attempt is correlated too. Only a valid ID and UUID are
    // kept, which bounds what a caller can put in the log.
    let claimed = serde_json::from_slice::<ControlRequest>(&body_bytes).ok();
    slot.detail(crate::access::Detail {
        backfill_id: claimed
            .as_ref()
            .and_then(|request| BackfillId::new(request.id.clone()).ok())
            .map(|id| id.as_str().to_owned()),
        backfill_request_id: claimed.as_ref().map(|request| request.request_id),
        ..Default::default()
    });
    let operator = authorize_operator_request(
        &state,
        &slot,
        &headers,
        "POST",
        PATH,
        None,
        Some(&body_bytes),
    )
    .await?;
    let request = claimed.ok_or_else(invalid)?;
    let id = BackfillId::new(request.id.clone()).map_err(|_| invalid())?;
    let action = OperatorAction::parse(&request.action).ok_or_else(invalid)?;
    if request.request_id.is_nil() {
        return Err(invalid());
    }
    let operator_request = OperatorRequest {
        request_id: request.request_id,
        actor: operator.to_bytes(),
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
        return respond(&state, &request, action, checked).await;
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
    respond(&state, &request, action, controlled).await
}
