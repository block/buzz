//! Direct, user-signed integration configuration on an operator-configured HTTPS origin.
use super::{
    apply, apply_secret, delivery_url, invalid, parse_body, store_error, PutSecretBody, Reject,
    ReplaceExpressionsBody, MAX_MANAGEMENT_BODY_BYTES,
};
use crate::config::RelayScheme;
use crate::http::{error, AppState};
use crate::relay_client::NetworkRelayClient;
use crate::signer::MessageSigner;
use crate::store::Registration;
use crate::store::{
    DeliveryMode, GroupKeyAction, IntegrationConfig, IntegrationExpressions, Mutation, Operation,
    Provider, VerifiedOwner,
};
use axum::http::{header, Uri};
use axum::{
    body::Bytes,
    extract::{FromRequest, FromRequestParts, OriginalUri, Path, Query, Request, State},
    http::{header::AUTHORIZATION, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use nostr::{
    nips::nip98::{verify_auth_header, HttpMethod},
    Event, JsonUtil, PublicKey, Timestamp,
};
use nostr::{Kind, Url};
use serde::{de::DeserializeOwned, Deserialize};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Semaphore;
use tower_http::{
    cors::{Any, CorsLayer},
    limit::RequestBodyLimitLayer,
};
use uuid::Uuid;

/// Trusted management origins and the relay client used to read live ownership.
pub struct UserManagement {
    communities: HashMap<String, String>,
    relay_scheme: RelayScheme,
    signer: Arc<dyn MessageSigner>,
    relay: NetworkRelayClient,
    lookups: Semaphore,
}

impl UserManagement {
    /// Origins and relay hosts come from deployment configuration. A profile
    /// is read as the identity `signer` resolves for its agent.
    pub fn new(
        communities: HashMap<String, String>,
        relay_scheme: RelayScheme,
        signer: Arc<dyn MessageSigner>,
    ) -> Result<Self, reqwest::Error> {
        Ok(Self {
            communities,
            relay_scheme,
            signer,
            relay: NetworkRelayClient::new()?,
            lookups: Semaphore::new(32),
        })
    }

    async fn current_profile(&self, url: &Url, agent: PublicKey) -> Result<Option<Event>, ()> {
        let _permit = self.lookups.try_acquire().map_err(|_| ())?;
        let reader = self.signer.identity(Some(agent)).await.map_err(|_| ())?;
        let filter = serde_json::json!({"kinds":[0],"authors":[agent],"limit":1});
        self.relay
            .query_one(url, filter, &reader)
            .await
            .map_err(|_| ())
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/integrations", get(list).post(create))
        .route("/v1/integrations/{id}", put(configure))
        .route("/v1/integrations/{id}/secret", put(put_secret))
        .route("/v1/integrations/{id}/secret/revoke", put(revoke_secrets))
        .route("/v1/integrations/{id}/enabled", put(set_enabled))
        .route("/v1/integrations/{id}/delete", post(delete))
        .layer(RequestBodyLimitLayer::new(MAX_MANAGEMENT_BODY_BYTES))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::PUT, Method::POST])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIntegration {
    operation_id: Uuid,
    revision: i64,
    source_agent: PublicKey,
    provider: Provider,
    first_party: Option<bool>,
    secret: Option<String>,
    delivery_mode: DeliveryMode,
    message_expr: String,
    channel_expr: Option<String>,
    message_data_expr: Option<String>,
    group_key_expr: Option<String>,
    #[serde(default)]
    group_key_action: Option<GroupKeyAction>,
}

fn request_origin(uri: &Uri, headers: &HeaderMap) -> Option<String> {
    let authority = uri.authority().map(|a| a.as_str());
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = hosts.next().map(|h| h.to_str()).transpose().ok()?;
    if hosts.next().is_some()
        || matches!((authority,host), (Some(a),Some(b)) if !a.eq_ignore_ascii_case(b))
    {
        return None;
    }
    Some(format!(
        "https://{}",
        authority.or(host)?.to_ascii_lowercase()
    ))
}

fn user_proof(
    headers: &HeaderMap,
    url: &Url,
    method: HttpMethod,
    body: &[u8],
    now: Timestamp,
) -> Option<Event> {
    let header = headers.get(AUTHORIZATION)?.to_str().ok()?;
    verify_auth_header(header, url, method, now, Some(body)).ok()?;
    let event = Event::from_json(STANDARD.decode(header.strip_prefix("Nostr ")?).ok()?).ok()?;
    // URL normalization by a parser must not authorize a different wire spelling.
    let mut urls = event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t.first().is_some_and(|k| k == "u"));
    if urls.next()?.get(1)?.as_str() != url.as_str() || urls.next().is_some() {
        return None;
    }
    Some(event)
}

/// Both signatures matter: the agent publishes the profile carrying the owner's authorization.
fn individual_owner(profile: &Event, agent: PublicKey, now: Timestamp) -> Option<PublicKey> {
    if profile.kind != Kind::Metadata || profile.pubkey != agent || profile.verify().is_err() {
        return None;
    }
    let mut proofs = profile
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t.first().is_some_and(|k| k == "auth"));
    let tag = proofs.next()?;
    if proofs.next().is_some() || tag.len() != 4 {
        return None;
    }
    // The credential must authorize this kind-0 profile when it was authored and still be current.
    if tag[2]
        .split('&')
        .filter_map(|c| c.strip_prefix("kind="))
        .any(|k| k != "0")
    {
        return None;
    }
    let tag = serde_json::to_string(tag).ok()?;
    let verify = buzz_sdk::nip_oa::verify_auth_tag_for_auth_event;
    verify(&tag, &agent, profile.created_at.as_secs()).ok()?;
    verify(&tag, &agent, now.as_secs()).ok()
}

struct UserRequest<'a> {
    management: &'a UserManagement,
    community: &'a str,
    owner: PublicKey,
    now: DateTime<Utc>,
    timestamp: Timestamp,
}

async fn authorize<'a>(
    state: &'a AppState,
    uri: &Uri,
    headers: &HeaderMap,
    method: HttpMethod,
    body: &[u8],
) -> Result<UserRequest<'a>, Reject> {
    let management = state.user_management.as_ref().ok_or(Reject::NotFound)?;
    let origin = request_origin(uri, headers).ok_or(Reject::Invalid)?;
    let community = management
        .communities
        .get(&origin)
        .ok_or(Reject::NotFound)?;
    if method != HttpMethod::GET && uri.query().is_some() {
        return Err(Reject::Invalid);
    }
    let target = uri.path_and_query().ok_or(Reject::Invalid)?;
    let external_url = format!("{origin}{target}");
    let url = Url::parse(&external_url).map_err(|_| Reject::Invalid)?;
    if url.as_str() != external_url {
        return Err(Reject::Invalid);
    }
    let now = (state.now)();
    let timestamp = Timestamp::from_secs(now.timestamp().max(0) as u64);
    let proof = user_proof(headers, &url, method, body, timestamp).ok_or(Reject::Unauthorized)?;
    match state.store.consume_proof(proof.id, now).await {
        Ok(true) => Ok(UserRequest {
            management,
            community,
            owner: proof.pubkey,
            now,
            timestamp,
        }),
        Ok(false) => Err(Reject::ProofReused),
        Err(e) => Err(Reject::Store(e)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    after: Option<Uuid>,
}

async fn list(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    const PAGE_SIZE: usize = 100;
    if !body.is_empty() {
        return invalid();
    }
    let request = match authorize(&state, &uri, &headers, HttpMethod::GET, &body).await {
        Ok(request) => request,
        Err(rejection) => return rejection.into_response(),
    };
    match state
        .store
        .owned_integrations(request.community, request.owner, query.after, PAGE_SIZE + 1)
        .await
    {
        Ok(mut integrations) => {
            let more = integrations.len() > PAGE_SIZE;
            integrations.truncate(PAGE_SIZE);
            let next = integrations.last().filter(|_| more).map(|entry| entry.id);
            let integrations: Vec<_> = integrations
                .into_iter()
                .map(|entry| {
                    serde_json::json!({
                        "id": entry.id,
                        "source_agent": entry.source_agent,
                        "provider": entry.provider,
                        "delivery_url": delivery_url(&state, request.community, entry.first_party, entry.id),
                    })
                })
                .collect();
            Json(serde_json::json!({ "integrations": integrations, "next": next })).into_response()
        }
        Err(e) => store_error(e),
    }
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !body.is_empty() {
        return invalid();
    }
    let request = match authorize(&state, &uri, &headers, HttpMethod::POST, &body).await {
        Ok(request) => request,
        Err(rejection) => return rejection.into_response(),
    };
    match state
        .store
        .delete_owned_integration(id, request.community, request.owner, request.now)
        .await
    {
        Ok(true) => Json(serde_json::json!({ "deleted": true })).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(e) => store_error(e),
    }
}

async fn create(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let user = match authorize(&state, &uri, &headers, HttpMethod::POST, &body).await {
        Ok(user) => user,
        Err(err) => return err.into_response(),
    };
    let request: CreateIntegration = match parse_body(&body) {
        Ok(request) => request,
        Err(err) => return err.into_response(),
    };
    if request.revision != 1
        || (request.group_key_action.is_some() && request.group_key_expr.is_none())
    {
        return invalid();
    }
    let binding = match verify_source(&user, request.source_agent).await {
        Ok(binding) => binding,
        Err(err) => return err.into_response(),
    };
    let first_party = request
        .first_party
        .unwrap_or(request.provider == Provider::FirstPartyHmac);
    if (first_party && state.intake_hosts.is_none())
        || (request.provider == Provider::FirstPartyHmac && !first_party)
    {
        return invalid();
    }
    let config = IntegrationConfig {
        first_party,
        delivery_mode: request.delivery_mode,
        expressions: IntegrationExpressions {
            channel_expr: request.channel_expr,
            message_expr: Some(request.message_expr),
            message_data_expr: request.message_data_expr,
            group_key_expr: request.group_key_expr,
        },
        group_key_action: request.group_key_action.unwrap_or_default(),
    };
    let issued = match super::prepare_secret(&state, request.provider, request.secret.as_deref()) {
        Ok(issued) => issued,
        Err(rejection) => return rejection.into_response(),
    };
    super::apply_with_issued_secret(
        &state,
        Operation {
            operation_id: request.operation_id,
            integration_id: Uuid::new_v4(),
            revision: request.revision,
            mutation: Mutation::CreateIntegration {
                community_host: user.community.to_owned(),
                provider: request.provider,
                config,
                registration: Some(Registration {
                    owner: binding.owner,
                    agent: binding.agent,
                    secret: issued.sealed,
                }),
            },
        },
        issued.disclose,
    )
    .await
}

async fn verify_source(user: &UserRequest<'_>, agent: PublicKey) -> Result<VerifiedOwner, Reject> {
    let query = Url::parse(&format!(
        "{}/query",
        user.management.relay_scheme.origin(user.community, false)
    ))
    .map_err(|_| Reject::Invalid)?;
    let profile = user
        .management
        .current_profile(&query, agent)
        .await
        .map_err(|_| Reject::OwnershipUnavailable)?;
    let Some(profile) =
        profile.filter(|p| individual_owner(p, agent, user.timestamp) == Some(user.owner))
    else {
        return Err(Reject::NotIntegrationOwner);
    };
    if !profile.tags.iter().any(|tag| {
        let fields = tag.as_slice();
        fields.first().is_some_and(|key| key == "t")
            && fields
                .get(1)
                .is_some_and(|value| value == "buzz:integration-source")
    }) {
        return Err(Reject::InvalidSourceProfile);
    }
    Ok(VerifiedOwner {
        agent,
        owner: user.owner,
    })
}

/// An owner edit resolves the source agent from the community-scoped binding and
/// verifies its current profile even when the operation is an idempotent retry.
struct OwnedEdit<T> {
    id: Uuid,
    binding: VerifiedOwner,
    body: T,
}

impl<T: DeserializeOwned + Send> FromRequest<AppState> for OwnedEdit<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &AppState) -> Result<Self, Response> {
        let (mut parts, body) = request.into_parts();
        let Path(id) = Path::<Uuid>::from_request_parts(&mut parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let Ok(OriginalUri(uri)) = OriginalUri::from_request_parts(&mut parts, state).await;
        let headers = parts.headers.clone();
        let bytes = Bytes::from_request(Request::from_parts(parts, body), state)
            .await
            .map_err(IntoResponse::into_response)?;
        let user = authorize(state, &uri, &headers, HttpMethod::PUT, &bytes)
            .await
            .map_err(IntoResponse::into_response)?;
        let body = parse_body(&bytes).map_err(IntoResponse::into_response)?;
        let agent = state
            .store
            .individual_source_agent(id, user.community)
            .await
            .map_err(store_error)?
            .ok_or_else(|| Reject::NotFound.into_response())?;
        let binding = verify_source(&user, agent)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(Self { id, binding, body })
    }
}

async fn configure(
    State(state): State<AppState>,
    edit: OwnedEdit<ReplaceExpressionsBody>,
) -> Response {
    apply(&state, edit.body.operation(edit.id, edit.binding)).await
}

async fn put_secret(State(state): State<AppState>, edit: OwnedEdit<PutSecretBody>) -> Response {
    apply_secret(&state, edit.id, edit.body, edit.binding).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionBody {
    operation_id: Uuid,
    revision: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnabledBody {
    operation_id: Uuid,
    revision: i64,
    enabled: bool,
}

async fn revoke_secrets(State(state): State<AppState>, edit: OwnedEdit<RevisionBody>) -> Response {
    apply(
        &state,
        Operation {
            operation_id: edit.body.operation_id,
            revision: edit.body.revision,
            integration_id: edit.id,
            mutation: Mutation::RevokeSecrets(edit.binding),
        },
    )
    .await
}

async fn set_enabled(State(state): State<AppState>, edit: OwnedEdit<EnabledBody>) -> Response {
    let binding = Some(edit.binding);
    let mutation = if edit.body.enabled {
        Mutation::Enable(binding)
    } else {
        Mutation::Disable(binding)
    };
    apply(
        &state,
        Operation {
            operation_id: edit.body.operation_id,
            revision: edit.body.revision,
            integration_id: edit.id,
            mutation,
        },
    )
    .await
}

#[cfg(test)]
mod tests;
