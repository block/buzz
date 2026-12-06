//! Private management API called by relays over NIP-98 signed HTTP.
//!
//! ```text
//! relay ──POST /v1/integrations──▶ RelayJson (NIP-98, relay allowlist)
//!        Authorization: Nostr …              │
//!                                            ▼
//!                               Store::apply(operation_id, revision, mutation)
//!                                 ├─ Applied  ──▶ 200 integration view
//!                                 ├─ Replayed ──▶ 200 stored response
//!                                 ├─ Conflict ──▶ 409 operation_conflict
//!                                 ├─ Stale    ──▶ 409 { current }
//!                                 └─ NotFound ──▶ 404
//! ```
//!
//! Every mutation carries a caller-chosen `operation_id` and the integration
//! `revision` it produces, so a relay can retry blindly: a replay returns the
//! original response and an out-of-date relay learns the current revision.
mod cel_validator;
pub mod user;

use cel_validator::{invalid_expression, refuse_expressions};

use crate::config::RelayScheme;
use crate::http::{error, AppState};
use crate::store::{
    ApplyOutcome, DeliveryCursor, DeliveryMode, DeliveryPage, DeliveryState, GroupKeyAction,
    IntegrationConfig, IntegrationExpressions, IntegrationView, Mutation, Operation, Provider,
    StoreError, VerifiedOwner,
};
use axum::{
    body::Bytes,
    extract::{
        rejection::QueryRejection, FromRequest, FromRequestParts, OriginalUri, Path, Query,
        Request, State,
    },
    http::{header::AUTHORIZATION, request::Parts, Method, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post, put},
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::Duration;
use nostr::{
    nips::nip98::{verify_auth_header, HttpMethod},
    Event, JsonUtil, PublicKey, TagKind, TagStandard, Timestamp,
};
use serde::{de::DeserializeOwned, Deserialize};
use uuid::Uuid;

/// Upper bound on a management request body; integration descriptors and
/// provider secrets are small, so anything larger is a malformed client.
pub const MAX_MANAGEMENT_BODY_BYTES: usize = 64 * 1024;
const MAX_COMMUNITY_HOST_BYTES: usize = 253;
const MAX_GRACE_SECONDS: u64 = 30 * 24 * 3600;
const DEFAULT_DELIVERY_PAGE: usize = 50;
const MAX_DELIVERY_PAGE: usize = 200;

/// Management routes, mounted on the private router only.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/integrations", post(create_integration))
        .route(
            "/v1/integrations/{id}",
            put(put_integration).get(get_integration),
        )
        .route("/v1/integrations/{id}/secret", put(put_secret))
        .route("/v1/integrations/{id}/disable", post(disable))
        .route("/v1/integrations/{id}/enable", post(enable))
        .route("/v1/integrations/{id}/deliveries", get(list_deliveries))
        .route("/v1/operations/{operation_id}", get(get_operation))
}

/// Verify a NIP-98 header against the request method, path, and body, and
/// require the signer to be a configured relay. The signed URL's origin is not
/// bound: the gateway sits behind a proxy and relays address it by service
/// name, so method, path, and body hash are the authenticated facts.
fn relay_auth(
    header: &str,
    method: HttpMethod,
    path: &str,
    body: Option<&[u8]>,
    relays: &[PublicKey],
) -> Option<PublicKey> {
    let (prefix, encoded) = header.split_once(' ')?;
    const MAX_EVENT_BYTES: usize = 64 * 1024;
    const MAX_ENCODED_BYTES: usize = MAX_EVENT_BYTES.div_ceil(3) * 4;
    if prefix != "Nostr" || encoded.len() > MAX_ENCODED_BYTES {
        return None;
    }
    let decoded = STANDARD.decode(encoded).ok()?;
    if decoded.len() > MAX_EVENT_BYTES {
        return None;
    }
    let event = Event::from_json(decoded).ok()?;
    let signed_url = match event.tags.find_standardized(TagKind::u())? {
        TagStandard::AbsoluteURL(url) => url,
        _ => return None,
    };
    if !matches!(signed_url.scheme(), "http" | "https")
        || signed_url.path() != path
        || signed_url.query().is_some()
        || signed_url.fragment().is_some()
        || !signed_url.username().is_empty()
        || signed_url.password().is_some()
    {
        return None;
    }
    let signer = verify_auth_header(header, signed_url, method, Timestamp::now(), body).ok()?;
    relays.contains(&signer).then_some(signer)
}

fn http_method(method: &Method) -> Option<HttpMethod> {
    match *method {
        Method::GET => Some(HttpMethod::GET),
        Method::POST => Some(HttpMethod::POST),
        Method::PUT => Some(HttpMethod::PUT),
        Method::PATCH => Some(HttpMethod::PATCH),
        _ => None,
    }
}

async fn authenticate(
    state: &AppState,
    parts: &mut Parts,
    body: Option<&[u8]>,
) -> Result<PublicKey, Reject> {
    let Ok(OriginalUri(uri)) = OriginalUri::from_request_parts(parts, state).await;
    let header = parts
        .headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(Reject::Unauthorized)?;
    let method = http_method(&parts.method).ok_or(Reject::Unauthorized)?;
    relay_auth(header, method, uri.path(), body, &state.relay_pubkeys).ok_or(Reject::Unauthorized)
}

/// A request without a body that a configured relay signed.
struct Relay;

impl FromRequestParts<AppState> for Relay {
    type Rejection = Reject;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Reject> {
        authenticate(state, parts, None).await.map(|_| Self)
    }
}

/// The JSON body of a request that a configured relay signed. The signature
/// covers the body, and it is checked before the body is parsed.
struct RelayJson<T>(T);

impl<T: DeserializeOwned> FromRequest<AppState> for RelayJson<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &AppState) -> Result<Self, Response> {
        let (mut parts, body) = request.into_parts();
        let body = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        authenticate(state, &mut parts, Some(&body))
            .await
            .and_then(|_| parse_body(&body))
            .map(Self)
            .map_err(IntoResponse::into_response)
    }
}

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

pub(crate) fn valid_community_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_COMMUNITY_HOST_BYTES
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && !host.contains("..")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationEnvelope {
    operation_id: Uuid,
    revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIntegrationBody {
    operation_id: Uuid,
    revision: i64,
    community_host: String,
    provider: Provider,
    #[serde(default)]
    delivery_mode: DeliveryMode,
    #[serde(flatten)]
    expressions: IntegrationExpressions,
    #[serde(default)]
    group_key_action: GroupKeyAction,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RelaySecretBody {
    #[serde(flatten)]
    update: PutSecretBody,
    grace_seconds: u64,
}

/// Serialises an integration view with the `delivery_url` the provider must
/// call. It depends on this deployment's public scheme, so it is derived for
/// each response rather than stored with the operation.
fn integration_response(state: &AppState, view: IntegrationView) -> Response {
    match integration_json(state, view) {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(e) => store_error(e),
    }
}

fn delivery_url(scheme: RelayScheme, community_host: &str, id: Uuid) -> String {
    format!("{}://{community_host}/v1/webhooks/{id}", scheme.as_str())
}

fn integration_json(
    state: &AppState,
    view: IntegrationView,
) -> Result<serde_json::Value, StoreError> {
    let delivery_url = delivery_url(state.public_scheme, &view.community_host, view.id);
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
        Ok(ApplyOutcome::MissingSecret) => error(StatusCode::BAD_REQUEST, "secret_required"),
        Err(e) => store_error(e),
    }
}

async fn create_integration(
    State(state): State<AppState>,
    RelayJson(request): RelayJson<CreateIntegrationBody>,
) -> Response {
    if !valid_community_host(&request.community_host) {
        return invalid();
    }
    let config = IntegrationConfig {
        delivery_mode: request.delivery_mode,
        expressions: request.expressions,
        group_key_action: request.group_key_action,
    };
    apply(
        &state,
        Operation {
            operation_id: request.operation_id,
            integration_id: Uuid::new_v4(),
            revision: request.revision,
            mutation: Mutation::CreateIntegration {
                registration: None,
                community_host: request.community_host,
                provider: request.provider,
                config,
            },
        },
    )
    .await
}

async fn put_integration(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    RelayJson(request): RelayJson<ReplaceExpressionsBody>,
) -> Response {
    apply(&state, request.operation(id, None)).await
}

impl ReplaceExpressionsBody {
    fn operation(self, id: Uuid, binding: Option<VerifiedOwner>) -> Operation {
        Operation {
            operation_id: self.operation_id,
            integration_id: id,
            revision: self.revision,
            mutation: Mutation::ReplaceExpressions {
                binding,
                expressions: self.expressions,
            },
        }
    }
}

async fn put_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    RelayJson(request): RelayJson<RelaySecretBody>,
) -> Response {
    if request.grace_seconds > MAX_GRACE_SECONDS {
        return invalid();
    }
    apply_secret(
        &state,
        id,
        request.update,
        Duration::seconds(request.grace_seconds as i64),
        None,
    )
    .await
}

async fn apply_secret(
    state: &AppState,
    id: Uuid,
    request: PutSecretBody,
    grace: Duration,
    binding: Option<VerifiedOwner>,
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
                binding,
                key_id: state.secrets.current_id().to_owned(),
                ciphertext,
                grace,
            },
        },
    )
    .await
}

async fn toggle(
    state: AppState,
    id: Uuid,
    request: OperationEnvelope,
    mutation: Mutation,
) -> Response {
    apply(
        &state,
        Operation {
            operation_id: request.operation_id,
            integration_id: id,
            revision: request.revision,
            mutation,
        },
    )
    .await
}

async fn disable(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    RelayJson(request): RelayJson<OperationEnvelope>,
) -> Response {
    toggle(state, id, request, Mutation::Disable).await
}

async fn enable(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    RelayJson(request): RelayJson<OperationEnvelope>,
) -> Response {
    toggle(state, id, request, Mutation::Enable).await
}

async fn get_integration(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    _: Relay,
) -> Response {
    let now = (state.now)();
    match state.store.integration_with_secrets(id, now).await {
        Ok(Some((integration, secrets))) => {
            integration_response(&state, IntegrationView::new(&integration, &secrets, now))
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => store_error(e),
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DeliveriesQuery {
    since: Option<chrono::DateTime<chrono::Utc>>,
    cursor: Option<String>,
    state: Option<DeliveryState>,
    limit: Option<usize>,
}

/// Delivery timeline for the admin UI, proxied by the relay. Payloads are
/// never returned. The signed URL binds the path only, so query parameters
/// are read from the request; they select a page, not a security boundary.
/// `next` is a keyset cursor over `(received_at, delivery_id)`, so rows that
/// share a timestamp across a page boundary are neither skipped nor repeated.
async fn list_deliveries(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    _: Relay,
    query: Result<Query<DeliveriesQuery>, QueryRejection>,
) -> Response {
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let limit = query.limit.unwrap_or(DEFAULT_DELIVERY_PAGE);
    if limit == 0 || limit > MAX_DELIVERY_PAGE {
        return invalid();
    }
    match state.store.integration(id).await {
        Ok(Some(_)) => {}
        Ok(None) => return error(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => return store_error(e),
    }
    let before = match query.cursor.as_deref().map(DeliveryCursor::parse) {
        None => None,
        Some(Some(cursor)) => Some(cursor),
        Some(None) => return invalid(),
    };
    let page = DeliveryPage {
        since: query.since,
        before,
        state: query.state,
        limit,
    };
    match state.store.list_deliveries(id, page).await {
        Ok(deliveries) => {
            let next = (deliveries.len() == limit)
                .then(|| deliveries.last())
                .flatten()
                .map(|last| {
                    DeliveryCursor {
                        received_at: last.received_at,
                        delivery_id: last.delivery_id.clone(),
                    }
                    .encode()
                });
            Json(serde_json::json!({ "deliveries": deliveries, "next": next })).into_response()
        }
        Err(e) => store_error(e),
    }
}

async fn get_operation(
    State(state): State<AppState>,
    Path(operation_id): Path<Uuid>,
    _: Relay,
) -> Response {
    match state.store.applied_operation(operation_id).await {
        Ok(Some(applied)) => match stored_integration_json(&state, applied.response) {
            Ok(response) => Json(serde_json::json!({
                "operation_id": applied.operation_id,
                "integration_id": applied.integration_id,
                "revision": applied.revision,
                "applied_at": applied.applied_at,
                "response": response,
            }))
            .into_response(),
            Err(e) => store_error(e),
        },
        Ok(None) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => store_error(e),
    }
}

#[cfg(test)]
mod tests;
