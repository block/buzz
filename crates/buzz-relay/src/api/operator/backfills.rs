//! Data backfill administration: list, detail and operator controls.
//!
//! See "Admin and client contract" in `docs/data-backfills.md`. Every read is
//! derived from PostgreSQL. Every control is audited by the store in the
//! transaction that applies it, and a repeated `request_id` replays the
//! recorded outcome.

use super::*;
use buzz_db::backfill::{
    Audited, BackfillId, BackfillRecord, BackfillState, Checked, Control, OperatorAction,
    OperatorRequest,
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

/// The read model for one row: PostgreSQL state plus this relay's catalog.
fn view(state: &AppState, record: &BackfillRecord) -> Value {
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
        "registered_at": record.registered_at,
        "started_at": record.started_at,
        "completed_at": record.completed_at,
        "updated_at": record.updated_at,
        "in_build": state.backfills.definition(&record.id).is_some(),
        "gates_readiness": state.backfills.gates_readiness(&record.id),
    })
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
            let backfills: Vec<Value> = records.iter().map(|r| view(&state, r)).collect();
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
            Ok(Json(
                serde_json::json!({ "backfill": view(&state, &record) }),
            ))
        }
    }
}

/// The typed outcome of a control, and the HTTP status it maps to.
struct Outcome<'a> {
    name: &'static str,
    record: Option<&'a BackfillRecord>,
    detail: Option<&'a str>,
}

impl Outcome<'_> {
    fn status(&self) -> (StatusCode, Option<&'static str>) {
        match self.name {
            "conflict" => (StatusCode::CONFLICT, Some("backfill_conflict")),
            "missing" => (StatusCode::NOT_FOUND, Some("backfill_not_found")),
            _ => (StatusCode::OK, None),
        }
    }
}

fn control_outcome(control: &Control) -> Outcome<'_> {
    match control {
        Control::Applied(record) => Outcome {
            name: "applied",
            record: Some(record),
            detail: None,
        },
        Control::Unchanged(record) => Outcome {
            name: "unchanged",
            record: Some(record),
            detail: None,
        },
        Control::Conflict(record) => Outcome {
            name: "conflict",
            record: Some(record),
            detail: None,
        },
        Control::Missing => Outcome {
            name: "missing",
            record: None,
            detail: None,
        },
        Control::StartFailed {
            current,
            diagnostic,
        } => Outcome {
            name: "failed",
            record: Some(current),
            detail: Some(diagnostic),
        },
    }
}

fn checked_outcome(checked: &Checked) -> Outcome<'_> {
    match checked {
        Checked::Success(record) => Outcome {
            name: "success",
            record: Some(record),
            detail: None,
        },
        Checked::Failure {
            current,
            diagnostic,
        } => Outcome {
            name: "failure",
            record: Some(current),
            detail: Some(diagnostic),
        },
        Checked::CurrentState { current, reason } => Outcome {
            name: "current_state",
            record: Some(current),
            detail: Some(reason),
        },
        Checked::Missing => Outcome {
            name: "missing",
            record: None,
            detail: None,
        },
    }
}

fn respond(
    state: &AppState,
    request: &ControlRequest,
    action: OperatorAction,
    outcome: Outcome<'_>,
    replayed: bool,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (status, code) = outcome.status();
    let mut body = serde_json::json!({
        "id": request.id,
        "action": action.as_str(),
        "request_id": request.request_id,
        "outcome": outcome.name,
        "replayed": replayed,
        "detail": outcome.detail,
        "backfill": outcome.record.map(|record| view(state, record)),
    });
    if let Some(code) = code {
        body["code"] = Value::from(code);
        body["error"] = Value::from(format!("backfill {}: {}", action.as_str(), outcome.name));
    }
    (status, Json(body)).into_response()
}

fn reused() -> Error {
    coded_api_error(
        StatusCode::CONFLICT,
        "request_id_reused",
        "request_id already settled a different action or backfill",
    )
}

/// Apply one lifecycle action or run diagnostic validation.
pub async fn control_backfill(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Result<axum::response::Response, Error> {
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
    let request: ControlRequest = serde_json::from_slice(&body_bytes).map_err(|_| invalid())?;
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
        let (checked, replayed) = match &checked {
            Audited::Fresh(checked) => (checked, false),
            Audited::Replayed(checked) => (checked, true),
            Audited::RequestReused => return Err(reused()),
        };
        return Ok(respond(
            &state,
            &request,
            action,
            checked_outcome(checked),
            replayed,
        ));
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
    // A refused start conflicts with no row change; say why.
    let refused = (action == OperatorAction::Start && definition.is_none()).then_some(NOT_IN_BUILD);
    let (control, replayed) = match &controlled {
        Audited::Fresh(control) => (control, false),
        Audited::Replayed(control) => (control, true),
        Audited::RequestReused => return Err(reused()),
    };
    let mut outcome = control_outcome(control);
    outcome.detail = outcome.detail.or(refused);
    Ok(respond(&state, &request, action, outcome, replayed))
}
