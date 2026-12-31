//! Direct, user-signed integration configuration on an operator-configured HTTPS origin.
use super::{
    apply, apply_secret, delivery_url, invalid, parse_body, store_error, PutSecretBody, Reject,
    ReplaceExpressionsBody, MAX_MANAGEMENT_BODY_BYTES,
};
use crate::config::{RelayScheme, SharedSources};
use crate::http::{error, AppState};
use crate::providers::{adapter, SecretPolicy};
use crate::relay_client::NetworkRelayClient;
use crate::signer::MessageSigner;
use crate::store::Registration;
use crate::store::{
    DeliveryMode, GroupKeyAction, IntegrationConfig, IntegrationExpressions, Mutation, Operation,
    OwnedIntegration, OwnerEdit, Provider, StoreError, VerifiedOwner,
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
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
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
    shared_sources: HashMap<String, SharedSources>,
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
            shared_sources: HashMap::new(),
        })
    }

    /// Let listed admins register a community's shared agents, which no individual owns.
    pub fn with_shared_sources(mut self, shared: HashMap<String, SharedSources>) -> Self {
        self.shared_sources = shared;
        self
    }

    fn shared_admin(&self, community: &str, agent: PublicKey, caller: PublicKey) -> bool {
        self.shared_sources
            .get(community)
            .is_some_and(|s| s.agents.contains(&agent) && s.admins.contains(&caller))
    }

    /// Override the scheme used for signed relay addresses.
    pub fn with_auth_scheme(mut self, scheme: Option<RelayScheme>) -> Self {
        self.relay = self.relay.with_auth_scheme(scheme);
        self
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
        .route("/v1/providers", get(providers))
        .route("/v1/integrations", get(list).post(create))
        .route("/v1/integrations/{id}", put(configure))
        .route("/v1/integrations/{id}/secret", put(put_secret))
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
    secret: Option<String>,
    delivery_mode: DeliveryMode,
    message_expr: String,
    channel_expr: Option<String>,
    message_data_expr: Option<String>,
    group_key_expr: Option<String>,
    mentions_expr: Option<String>,
    thread_key_expr: Option<String>,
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

fn agent_profile(profile: &Event, agent: PublicKey) -> bool {
    profile.kind == Kind::Metadata && profile.pubkey == agent && profile.verify().is_ok()
}

/// Both signatures matter: the agent publishes the profile carrying the owner's authorization.
fn individual_owner(profile: &Event, agent: PublicKey, now: Timestamp) -> Option<PublicKey> {
    if !agent_profile(profile, agent) {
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

async fn providers(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, Reject> {
    if !body.is_empty() || uri.query().is_some() {
        return Err(Reject::Invalid);
    }
    authorize(&state, &uri, &headers, HttpMethod::GET, &body).await?;
    let providers = Provider::ALL.map(|id| {
        serde_json::json!({
            "id": id,
            "secret_required_on_create": adapter(id).secret_policy() == SecretPolicy::Required,
        })
    });
    Ok(Json(serde_json::json!({ "providers": providers })))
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
    if !body.is_empty() {
        return invalid();
    }
    let request = match authorize(&state, &uri, &headers, HttpMethod::GET, &body).await {
        Ok(request) => request,
        Err(rejection) => return rejection.into_response(),
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        list_current(&state, &request, query.after),
    )
    .await
    {
        Ok(Ok(page)) => Json(page).into_response(),
        Ok(Err(err)) => err.into_response(),
        Err(_) => Reject::OwnershipUnavailable.into_response(),
    }
}

async fn list_current(
    state: &AppState,
    request: &UserRequest<'_>,
    mut after: Option<Uuid>,
) -> Result<serde_json::Value, Reject> {
    const PAGE_SIZE: usize = 100;
    loop {
        let mut candidates = state
            .store
            .owned_integrations(request.community, request.owner, after, PAGE_SIZE + 1)
            .await
            .map_err(Reject::Store)?;
        let more = candidates.len() > PAGE_SIZE;
        candidates.truncate(PAGE_SIZE);
        after = candidates.last().map(|entry| entry.id);
        let verified = stream::iter(candidates)
            .map(|entry| async move {
                match verify_source(request, entry.source_agent, Some(request.owner)).await {
                    Ok(_) => Ok(Some(entry)),
                    Err(Reject::NotIntegrationOwner | Reject::InvalidSourceProfile) => Ok(None),
                    Err(err) => Err(err),
                }
            })
            .buffered(4)
            .try_filter_map(|entry| async move { Ok(entry) });
        // A revoked entry's UUID would disclose its delivery URL even as a cursor.
        if let Some(page) = owned_page(verified, more, |id, provider| {
            delivery_url(state, provider, request.community, id)
        })
        .await?
        {
            return Ok(page);
        }
    }
}

async fn owned_page(
    entries: impl Stream<Item = Result<OwnedIntegration, Reject>>,
    mut more: bool,
    url: impl Fn(Uuid, Provider) -> String,
) -> Result<Option<serde_json::Value>, Reject> {
    // Buzz's native client caps responses at 64 KiB. Reserve room for the page envelope.
    const PAGE_BYTES: usize = 64 * 1024 - 128;
    let mut bytes = 0;
    let mut last = None;
    let mut integrations = Vec::new();
    let mut entries = std::pin::pin!(entries);
    while let Some(entry) = entries.try_next().await? {
        let mut summary = serde_json::json!({
            "id": entry.id,
            "source_agent": entry.source_agent,
            "provider": entry.provider,
            "delivery_url": url(entry.id, entry.provider),
        });
        summary["settings"] =
            serde_json::json!({ "revision": entry.revision, "config": entry.config });
        let size = serde_json::to_vec(&summary)
            .map_err(|_| {
                Reject::Store(StoreError::Invalid(
                    "integration summary is not serializable",
                ))
            })?
            .len()
            + 1;
        if bytes + size > PAGE_BYTES {
            if last.is_some() {
                more = true;
                break;
            }
            // Keep a single unusually large configuration listable by older clients.
            summary["settings"] = serde_json::Value::Null;
        }
        bytes += size;
        last = Some(entry.id);
        integrations.push(summary);
    }
    if integrations.is_empty() && more {
        return Ok(None);
    }
    let next = last.filter(|_| more);
    Ok(Some(
        serde_json::json!({ "integrations": integrations, "next": next }),
    ))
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
    // A verified caller may not be the recorded owner yet, such as a listed admin taking
    // over from a removed one; the store deletes only if that record is unchanged.
    let recorded = match verify_bound_source(&state, id, &request).await {
        Ok(edit) => edit.recorded,
        Err(Reject::NotIntegrationOwner | Reject::InvalidSourceProfile) => {
            return Reject::NotFound.into_response();
        }
        Err(err) => return err.into_response(),
    };
    match state
        .store
        .delete_owned_integration(id, request.community, recorded, request.now)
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
    let binding = match verify_source(&user, request.source_agent, None).await {
        Ok(binding) => binding,
        Err(err) => return err.into_response(),
    };
    let config = IntegrationConfig {
        delivery_mode: request.delivery_mode,
        expressions: IntegrationExpressions {
            channel_expr: request.channel_expr,
            message_expr: Some(request.message_expr),
            message_data_expr: request.message_data_expr,
            group_key_expr: request.group_key_expr,
            mentions_expr: request.mentions_expr,
            thread_key_expr: request.thread_key_expr,
        },
        group_key_action: request.group_key_action.unwrap_or_default(),
    };
    let secret = match request.secret {
        Some(value) => match state.secrets.seal(value.as_bytes()) {
            Ok(sealed) => Some(sealed),
            Err(_) => return invalid(),
        },
        None => None,
    };
    apply(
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
                    secret,
                }),
            },
        },
    )
    .await
}

/// `registered` is the owner already recorded for an existing integration.
async fn verify_source(
    user: &UserRequest<'_>,
    agent: PublicKey,
    registered: Option<PublicKey>,
) -> Result<VerifiedOwner, Reject> {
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
    let personal = profile
        .as_ref()
        .and_then(|p| individual_owner(p, agent, user.timestamp));
    // The agent's current NIP-OA owner always wins, whoever registered it. A listed
    // admin registers a shared agent without owning it and is recorded as its owner;
    // another listed admin takes over only once that owner is neither listed nor the
    // agent's NIP-OA owner, so a removed admin's registration isn't stranded.
    let listed = |owner| user.management.shared_admin(user.community, agent, owner);
    let shared = || {
        listed(user.owner)
            && registered.is_none_or(|o| o == user.owner || (personal != Some(o) && !listed(o)))
    };
    let Some(profile) =
        profile.filter(|p| personal == Some(user.owner) || (agent_profile(p, agent) && shared()))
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

async fn verify_bound_source(
    state: &AppState,
    id: Uuid,
    user: &UserRequest<'_>,
) -> Result<OwnerEdit, Reject> {
    let bound = state
        .store
        .individual_binding(id, user.community)
        .await
        .map_err(Reject::Store)?
        .ok_or(Reject::NotFound)?;
    Ok(OwnerEdit {
        verified: verify_source(user, bound.agent, Some(bound.owner)).await?,
        recorded: bound.owner,
    })
}

/// An owner edit resolves the source agent from the community-scoped binding and
/// verifies its current profile even when the operation is an idempotent retry.
struct OwnedEdit<T> {
    id: Uuid,
    binding: OwnerEdit,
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
        let binding = verify_bound_source(state, id, &user)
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

#[cfg(test)]
mod tests;
