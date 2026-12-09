//! Configuration and validation for individually owned integrations.
mod cel_validator;
pub mod user;

use cel_validator::{invalid_expression, refuse_expressions};

use crate::http::{error, AppState};
use crate::store::{
    ApplyOutcome, IntegrationExpressions, IntegrationView, Mutation, Operation, StoreError,
    VerifiedOwner,
};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Json, Response},
};
use serde::Deserialize;
use uuid::Uuid;

const MAX_MANAGEMENT_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug)]
enum Reject {
    Unauthorized,
    Invalid,
    NotFound,
    ProofReused,
    OwnershipUnavailable,
    NotIntegrationOwner,
    InvalidSourceProfile,
    Store(StoreError),
}

impl IntoResponse for Reject {
    fn into_response(self) -> Response {
        match self {
            Reject::Unauthorized => error(StatusCode::UNAUTHORIZED, "unauthorized"),
            Reject::Invalid => invalid(),
            Reject::NotFound => error(StatusCode::NOT_FOUND, "not_found"),
            Reject::ProofReused => error(StatusCode::UNAUTHORIZED, "proof_reused"),
            Reject::OwnershipUnavailable => {
                error(StatusCode::SERVICE_UNAVAILABLE, "ownership_unavailable")
            }
            Reject::NotIntegrationOwner => error(StatusCode::FORBIDDEN, "not_integration_owner"),
            Reject::InvalidSourceProfile => error(StatusCode::CONFLICT, "invalid_source_profile"),
            Reject::Store(e) => store_error(e),
        }
    }
}

fn store_error(e: StoreError) -> Response {
    tracing::warn!(error = %e, "management store call failed");
    error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable")
}

fn invalid() -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request")
}

fn parse_body<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, Reject> {
    serde_json::from_slice(body).map_err(|_| Reject::Invalid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceExpressionsBody {
    operation_id: Uuid,
    revision: i64,
    #[serde(flatten)]
    expressions: IntegrationExpressions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutSecretBody {
    operation_id: Uuid,
    revision: i64,
    secret: String,
}

fn delivery_url(state: &AppState, community_host: &str, id: Uuid) -> String {
    let host = state.delivery_host(community_host);
    format!("{}://{host}/v1/webhooks/{id}", state.public_scheme.as_str())
}

fn integration_json(
    state: &AppState,
    view: IntegrationView,
) -> Result<serde_json::Value, StoreError> {
    let delivery_url = delivery_url(state, &view.community_host, view.id);
    let mut body = match serde_json::to_value(view) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => return Err(StoreError::Invalid("integration view is not serializable")),
    };
    body.insert("delivery_url".to_owned(), delivery_url.into());
    Ok(serde_json::Value::Object(body))
}

fn stored_integration_json(
    state: &AppState,
    response: serde_json::Value,
) -> Result<serde_json::Value, StoreError> {
    let view = serde_json::from_value::<IntegrationView>(response)
        .map_err(|_| StoreError::Invalid("stored operation response"))?;
    integration_json(state, view)
}

/// The one path every mutation takes to the store. An integration's
/// expressions are checked here, so no caller can store a config unchecked.
async fn apply(state: &AppState, operation: Operation) -> Response {
    if operation.revision <= 0 || (operation.creates_integration() && operation.revision != 1) {
        return invalid();
    }
    let expressions = match &operation.mutation {
        Mutation::CreateIntegration { config, .. } => Some(&config.expressions),
        Mutation::ReplaceExpressions { expressions, .. } => Some(expressions),
        _ => None,
    };
    if let Some(expressions) = expressions {
        if let Some(refusal) = refuse_expressions(expressions).await {
            return refusal;
        }
    }
    match state.store.apply(operation, (state.now)()).await {
        Ok(ApplyOutcome::Applied(applied) | ApplyOutcome::Replayed(applied)) => {
            match stored_integration_json(state, applied.response) {
                Ok(body) => (StatusCode::OK, Json(body)).into_response(),
                Err(e) => store_error(e),
            }
        }
        Ok(ApplyOutcome::Conflict) => error(StatusCode::CONFLICT, "operation_conflict"),
        Ok(ApplyOutcome::StaleRevision { current }) => crate::http::error_with_details(
            StatusCode::CONFLICT,
            "stale_revision",
            serde_json::json!({ "current": current }),
        ),
        Ok(ApplyOutcome::NotFound) => error(StatusCode::NOT_FOUND, "not_found"),
        Ok(ApplyOutcome::BindingConflict) => error(StatusCode::CONFLICT, "registration_conflict"),
        Ok(ApplyOutcome::MissingChannelExpression) => invalid_expression(
            "channel_expr",
            "required when delivery_mode is caller_selects_channel",
        ),
        Ok(ApplyOutcome::InvalidRoutingExpression(field, message)) => {
            invalid_expression(field, message)
        }
        Ok(ApplyOutcome::MissingSecret) => error(StatusCode::BAD_REQUEST, "secret_required"),
        Err(e) => store_error(e),
    }
}

impl ReplaceExpressionsBody {
    fn operation(self, id: Uuid, binding: VerifiedOwner) -> Operation {
        Operation {
            operation_id: self.operation_id,
            integration_id: id,
            revision: self.revision,
            mutation: Mutation::ReplaceExpressions {
                binding: Some(binding),
                expressions: self.expressions,
            },
        }
    }
}

async fn apply_secret(
    state: &AppState,
    id: Uuid,
    request: PutSecretBody,
    binding: VerifiedOwner,
) -> Response {
    let ciphertext = match state.secrets.seal(request.secret.as_bytes()) {
        Ok(ciphertext) => ciphertext,
        Err(_) => return invalid(),
    };
    apply(
        state,
        Operation {
            operation_id: request.operation_id,
            integration_id: id,
            revision: request.revision,
            mutation: Mutation::PutSecret {
                binding: Some(binding),
                ciphertext,
                grace: chrono::Duration::zero(),
            },
        },
    )
    .await
}
