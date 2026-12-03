//! Direct, user-signed integration configuration on an operator-configured HTTPS origin.
mod registration;

use super::{apply, invalid, parse_body, store_error, Reject, MAX_MANAGEMENT_BODY_BYTES};
use crate::http::{error, AppState};
use crate::relay_client::ProfileReader;
use axum::http::{header, Uri};
use axum::{
    body::Bytes,
    extract::{FromRequest, FromRequestParts, OriginalUri, Path, Request, State},
    http::{header::AUTHORIZATION, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::put,
    Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use nostr::{
    nips::nip98::{verify_auth_header, HttpMethod},
    Event, JsonUtil, Timestamp, Url,
};
use registration::{prepare_registration, Configure, RegistrationError, VerifiedOwner};
use std::{collections::HashMap, sync::Arc};
use tower_http::{
    cors::{Any, CorsLayer},
    limit::RequestBodyLimitLayer,
};
use uuid::Uuid;

/// Trusted management origins and the reader used to verify live ownership.
pub struct UserManagement {
    communities: HashMap<String, String>,
    profiles: Arc<dyn ProfileReader>,
}

impl UserManagement {
    /// Configure the external origin to community mapping and its live profile reader.
    pub fn new(communities: HashMap<String, String>, profiles: Arc<dyn ProfileReader>) -> Self {
        Self {
            communities,
            profiles,
        }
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

fn user_proof(header: &str, url: &Url, body: &[u8], now: Timestamp) -> Option<Event> {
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

struct OwnerRequest {
    management: Arc<UserManagement>,
    owner: VerifiedOwner,
    command: Configure,
}

impl FromRequest<AppState> for OwnerRequest {
    type Rejection = Response;

    async fn from_request(request: Request, state: &AppState) -> Result<Self, Response> {
        let management = state
            .user_management
            .clone()
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?;
        let (mut parts, body) = request.into_parts();
        let Ok(OriginalUri(uri)) = OriginalUri::from_request_parts(&mut parts, state).await;
        let origin = request_origin(&uri, &parts.headers).ok_or_else(invalid)?;
        let community = management
            .communities
            .get(&origin)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "not_found"))?
            .clone();
        let url = management_url(&uri, &origin).ok_or_else(invalid)?;
        let authorization = parts.headers.get(AUTHORIZATION).cloned();
        let request = Request::from_parts(parts, body);
        let body = Bytes::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        let now = (state.now)();
        let timestamp = Timestamp::from_secs(now.timestamp().max(0) as u64);
        let proof = authorization
            .as_ref()
            .and_then(|value| value.to_str().ok())
            .and_then(|header| user_proof(header, &url, &body, timestamp))
            .ok_or_else(|| Reject::Unauthorized.into_response())?;
        if !state
            .store
            .consume_proof(proof.id, now)
            .await
            .map_err(store_error)?
        {
            return Err(error(StatusCode::UNAUTHORIZED, "proof_reused"));
        }
        let command = parse_body(&body).map_err(IntoResponse::into_response)?;
        Ok(Self {
            management,
            owner: VerifiedOwner {
                community,
                pubkey: proof.pubkey,
                timestamp,
            },
            command,
        })
    }
}

fn management_url(uri: &Uri, origin: &str) -> Option<Url> {
    if uri.query().is_some() {
        return None;
    }
    let external_url = format!("{origin}{}", uri.path());
    let url = Url::parse(&external_url).ok()?;
    (url.as_str() == external_url).then_some(url)
}

impl IntoResponse for RegistrationError {
    fn into_response(self) -> Response {
        match self {
            Self::Invalid => invalid(),
            Self::OwnershipUnavailable => {
                error(StatusCode::SERVICE_UNAVAILABLE, "ownership_unavailable")
            }
            Self::NotOwner => error(StatusCode::FORBIDDEN, "not_integration_owner"),
            Self::InvalidProfile => error(StatusCode::CONFLICT, "invalid_source_profile"),
        }
    }
}

async fn configure(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    request: OwnerRequest,
) -> Response {
    match prepare_registration(
        request.management.profiles.as_ref(),
        &state.secrets,
        id,
        request.owner,
        request.command,
    )
    .await
    {
        Ok(operation) => apply(&state, operation).await,
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests;
