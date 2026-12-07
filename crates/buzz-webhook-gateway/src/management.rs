//! Configuration and validation for individually owned integrations.
mod cel_validator;
pub mod user;

use cel_validator::{invalid_expression, refuse_expressions};

use crate::config::intake_host;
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
    secret: Option<String>,
    #[serde(default)]
    grace_seconds: u32,
}

fn delivery_url(state: &AppState, community: &str, first_party: bool, id: Uuid) -> Option<String> {
    let host = intake_host(state.intake_hosts.as_ref(), first_party, community)?;
    Some(format!(
        "{}://{host}/v1/webhooks/{id}",
        state.public_scheme.as_str()
    ))
}

fn integration_json(
    state: &AppState,
    view: IntegrationView,
) -> Result<serde_json::Value, StoreError> {
    let delivery_url = delivery_url(
        state,
        &view.community_host,
        view.config.first_party,
        view.id,
    );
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
    apply_with_issued_secret(state, operation, None).await
}

async fn apply_with_issued_secret(
    state: &AppState,
    operation: Operation,
    issued: Option<String>,
) -> Response {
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
        Ok(ApplyOutcome::Applied(applied)) => applied_response(state, applied.response, issued),
        Ok(ApplyOutcome::Replayed(applied)) => applied_response(state, applied.response, None),
        Ok(ApplyOutcome::Conflict) => error(StatusCode::CONFLICT, "operation_conflict"),
        Ok(ApplyOutcome::StaleRevision { current }) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "error": "stale_revision", "current": current })),
        )
            .into_response(),
        Ok(ApplyOutcome::NotFound) => error(StatusCode::NOT_FOUND, "not_found"),
        Ok(ApplyOutcome::BindingConflict) => error(StatusCode::CONFLICT, "registration_conflict"),
        Ok(ApplyOutcome::MissingChannelExpression) => invalid_expression(
            "channel_expr",
            "required when delivery_mode is caller_selects_channel",
        ),
        Ok(ApplyOutcome::RotationInProgress) => error(StatusCode::CONFLICT, "rotation_in_progress"),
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
    if request.grace_seconds > 86_400 {
        return invalid();
    }
    let provider = match state.store.integration(id).await {
        Ok(Some(integration)) => integration.provider,
        Ok(None) => return Reject::NotFound.into_response(),
        Err(err) => return store_error(err),
    };
    let issued = match prepare_secret(state, provider, request.secret.as_deref()) {
        Ok(issued) => issued,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(ciphertext) = issued.sealed else {
        return invalid();
    };
    apply_with_issued_secret(
        state,
        Operation {
            operation_id: request.operation_id,
            integration_id: id,
            revision: request.revision,
            mutation: Mutation::PutSecret {
                binding: Some(binding),
                ciphertext,
                grace: chrono::Duration::seconds(i64::from(request.grace_seconds)),
            },
        },
        issued.disclose,
    )
    .await
}

struct IssuedSecret {
    sealed: Option<Vec<u8>>,
    disclose: Option<String>,
}

fn prepare_secret(
    state: &AppState,
    provider: crate::store::Provider,
    supplied: Option<&str>,
) -> Result<IssuedSecret, Reject> {
    use aes_gcm::aead::{rand_core::RngCore, OsRng};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    if provider == crate::store::Provider::FirstPartyHmac {
        if supplied.is_some() {
            return Err(Reject::Invalid);
        }
        let mut key = [0_u8; 32];
        OsRng.fill_bytes(&mut key);
        let sealed = state.secrets.seal(&key).map_err(|_| Reject::Invalid)?;
        return Ok(IssuedSecret {
            sealed: Some(sealed),
            disclose: Some(format!("whsec_{}", STANDARD.encode(key))),
        });
    }
    let sealed = supplied
        .map(|key| state.secrets.seal(key.as_bytes()))
        .transpose()
        .map_err(|_| Reject::Invalid)?;
    Ok(IssuedSecret {
        sealed,
        disclose: None,
    })
}

fn applied_response(
    state: &AppState,
    response: serde_json::Value,
    issued: Option<String>,
) -> Response {
    match stored_integration_json(state, response) {
        Ok(mut body) => {
            if let Some(secret) = issued {
                body["secret"] = secret.into();
                return (
                    [(axum::http::header::CACHE_CONTROL, "no-store")],
                    Json(body),
                )
                    .into_response();
            }
            Json(body).into_response()
        }
        Err(e) => store_error(e),
    }
}
