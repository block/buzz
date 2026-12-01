//! Direct, user-signed integration configuration on an operator-configured HTTPS origin.
use super::{
    apply, cel_validator::refuse_config, invalid, parse_body, store_error, Reject,
    MAX_MANAGEMENT_BODY_BYTES,
};
use crate::config::RelayScheme;
use crate::http::{error, AppState};
use crate::relay_client::{authorization, bounded_body};
use crate::store::Registration;
use crate::store::{
    DeliveryMode, GroupKeyAction, IntegrationConfig, Mutation, Operation, Provider,
};
use axum::http::{header, Uri};
use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, State},
    http::{header::AUTHORIZATION, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::put,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use nostr::{
    nips::nip98::{verify_auth_header, HttpMethod},
    Event, JsonUtil, PublicKey, Timestamp,
};
use nostr::{Keys, Kind, NostrSigner, Url};
use serde::Deserialize;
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
    reader: ProfileReader,
    lookups: Semaphore,
}

enum ProfileReader {
    Local {
        signer: Arc<dyn NostrSigner>,
        client: reqwest::Client,
    },
    Remote(crate::remote_signer::RemoteSigner),
}

impl UserManagement {
    /// Construct the profile reader. Origins and relay hosts come from deployment configuration.
    pub fn new(
        communities: HashMap<String, String>,
        relay_scheme: RelayScheme,
        keys: Keys,
    ) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self::with_reader(
            communities,
            relay_scheme,
            ProfileReader::Local {
                signer: Arc::new(keys),
                client,
            },
        ))
    }

    /// Read the signed profile as the source agent over an admitted WebSocket.
    pub fn with_remote(
        communities: HashMap<String, String>,
        relay_scheme: RelayScheme,
        remote: crate::remote_signer::RemoteSigner,
    ) -> Self {
        Self::with_reader(communities, relay_scheme, ProfileReader::Remote(remote))
    }

    fn with_reader(
        communities: HashMap<String, String>,
        relay_scheme: RelayScheme,
        reader: ProfileReader,
    ) -> Self {
        Self {
            communities,
            relay_scheme,
            reader,
            lookups: Semaphore::new(32),
        }
    }

    async fn current_profile(&self, url: &Url, agent: PublicKey) -> Result<Option<Event>, ()> {
        let _permit = self.lookups.try_acquire().map_err(|_| ())?;
        let filter = serde_json::json!({"kinds":[0],"authors":[agent],"limit":1});
        let (reader, client) = match &self.reader {
            ProfileReader::Local { signer, client } => (signer, client),
            ProfileReader::Remote(remote) => {
                let host = url.host_str().ok_or(())?;
                return remote
                    .query(&self.relay_scheme.origin(host, true), agent, filter)
                    .await
                    .map_err(|_| ());
            }
        };
        let body = serde_json::to_vec(&[filter]).map_err(|_| ())?;
        let proof = authorization(url, &body, reader).await.map_err(|_| ())?;
        let response = client
            .post(url.clone())
            .header(header::AUTHORIZATION, proof)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|_| ())?;
        if response.status() != StatusCode::OK {
            return Err(());
        }
        const MAX: usize = 256 * 1024;
        let body = bounded_body(response, MAX + 1).await.map_err(|_| ())?;
        if body.len() > MAX {
            return Err(());
        }
        let mut events: Vec<Event> = serde_json::from_str(&body).map_err(|_| ())?;
        if events.len() > 1 {
            return Err(());
        }
        Ok(events.pop())
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/integrations/{id}", put(configure))
        .layer(RequestBodyLimitLayer::new(MAX_MANAGEMENT_BODY_BYTES))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::PUT])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configure {
    operation_id: Uuid,
    revision: i64,
    source_agent: PublicKey,
    provider: Provider,
    secret: Option<String>,
    delivery_mode: DeliveryMode,
    message_expr: String,
    channel_expr: Option<String>,
    message_data_expr: Option<String>,
    #[serde(alias = "group_id_expr")]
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

fn user_proof(headers: &HeaderMap, url: &Url, body: &[u8], now: Timestamp) -> Option<Event> {
    let header = headers.get(AUTHORIZATION)?.to_str().ok()?;
    verify_auth_header(header, url, HttpMethod::PUT, now, Some(body)).ok()?;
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

async fn configure(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(management) = state.user_management.as_ref() else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let Some(origin) = request_origin(&uri, &headers) else {
        return invalid();
    };
    let Some(community) = management.communities.get(&origin) else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    if uri.query().is_some() {
        return invalid();
    }
    let external_url = format!("{origin}{}", uri.path());
    let Ok(url) = Url::parse(&external_url) else {
        return invalid();
    };
    if url.as_str() != external_url {
        return invalid();
    }
    let now = (state.now)();
    let timestamp = Timestamp::from_secs(now.timestamp().max(0) as u64);
    let Some(proof) = user_proof(&headers, &url, &body, timestamp) else {
        return Reject::Unauthorized.into_response();
    };
    match state.store.consume_proof(proof.id, now).await {
        Ok(true) => {}
        Ok(false) => return error(StatusCode::UNAUTHORIZED, "proof_reused"),
        Err(e) => return store_error(e),
    }
    let request: Configure = match parse_body(&body) {
        Ok(request) => request,
        Err(err) => return err.into_response(),
    };
    if request.revision <= 0
        || crate::providers::adapter(request.provider).is_none()
        || (request.group_key_action.is_some() && request.group_key_expr.is_none())
    {
        return invalid();
    }
    let Ok(query) = Url::parse(&format!(
        "{}/query",
        management.relay_scheme.origin(community, false)
    )) else {
        return invalid();
    };
    let profile = match management
        .current_profile(&query, request.source_agent)
        .await
    {
        Ok(profile) => profile,
        Err(()) => return error(StatusCode::SERVICE_UNAVAILABLE, "ownership_unavailable"),
    };
    let Some(profile) = profile
        .filter(|p| individual_owner(p, request.source_agent, timestamp) == Some(proof.pubkey))
    else {
        return error(StatusCode::FORBIDDEN, "not_integration_owner");
    };
    if !profile.tags.iter().any(|tag| {
        let fields = tag.as_slice();
        fields.first().is_some_and(|key| key == "t")
            && fields
                .get(1)
                .is_some_and(|value| value == "buzz:integration-source")
    }) {
        return error(StatusCode::CONFLICT, "invalid_source_profile");
    }
    let config = IntegrationConfig {
        delivery_mode: request.delivery_mode,
        channel_expr: request.channel_expr,
        message_expr: Some(request.message_expr),
        message_data_expr: request.message_data_expr,
        group_key_expr: request.group_key_expr,
        group_key_action: request.group_key_action.unwrap_or_default(),
    };
    if let Some(refusal) = refuse_config(&config).await {
        return refusal;
    }
    let secret = match request.secret {
        Some(value) => match state.secrets.seal(value.as_bytes()) {
            Ok(sealed) => Some((state.secrets.current_id().to_owned(), sealed)),
            Err(_) => return invalid(),
        },
        None => None,
    };
    apply(
        &state,
        Operation {
            operation_id: request.operation_id,
            integration_id: id,
            revision: request.revision,
            mutation: Mutation::PutIntegration {
                community_host: community.clone(),
                provider: request.provider,
                config,
                registration: Some(Registration {
                    owner: proof.pubkey,
                    agent: request.source_agent,
                    secret,
                }),
            },
        },
    )
    .await
}

#[cfg(test)]
mod tests;
