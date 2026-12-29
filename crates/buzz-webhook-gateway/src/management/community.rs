//! Private, job-signed community deletion. The job has no relay or owner key.
use super::{invalid, store_error, user, Reject};
use crate::{
    config::{valid_community_host, DeletionAuthority},
    http::AppState,
};
use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use nostr::{nips::nip98::HttpMethod, Timestamp, Url};
use serde::Deserialize;
use tower_http::limit::RequestBodyLimitLayer;
use uuid::Uuid;

const PATH: &str = "/v1/communities/delete";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteCommunity {
    community_host: String,
    operation_id: Option<Uuid>,
}

pub(crate) fn routes(authority: DeletionAuthority) -> Router<AppState> {
    Router::new()
        .route(PATH, post(delete))
        .layer(Extension(authority))
        .layer(RequestBodyLimitLayer::new(1024))
}

async fn delete(
    State(state): State<AppState>,
    Extension(authority): Extension<DeletionAuthority>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some()
        || user::request_origin(&uri, &headers).as_deref() != Some(&authority.origin)
    {
        return Reject::Unauthorized.into_response();
    }
    let Ok(url) = Url::parse(&format!("{}{PATH}", authority.origin)) else {
        return invalid();
    };
    let now = (state.now)();
    let timestamp = Timestamp::from_secs(now.timestamp().max(0) as u64);
    let Some(proof) = user::user_proof(&headers, &url, HttpMethod::POST, &body, timestamp)
        .filter(|event| event.pubkey == authority.pubkey)
    else {
        return Reject::Unauthorized.into_response();
    };
    let Ok(request) = serde_json::from_slice::<DeleteCommunity>(&body) else {
        return invalid();
    };
    let host = &request.community_host;
    if !valid_community_host(host) || request.operation_id.is_some_and(|id| id.is_nil()) {
        return invalid();
    }
    match state.store.consume_proof(proof.id, now).await {
        Ok(true) => {}
        Ok(false) => return Reject::ProofReused.into_response(),
        Err(e) => return store_error(e),
    }
    let counts = match state.store.delete_community(host).await {
        Ok(counts) => counts,
        Err(e) => return store_error(e),
    };
    tracing::info!(
        target: "buzz_webhook_gateway::audit",
        community_host = %host,
        signer_pubkey = %proof.pubkey,
        proof_event_id = %proof.id,
        operation_id = request.operation_id.map(tracing::field::display),
        integrations = counts.integrations,
        integration_secrets = counts.integration_secrets,
        agent_bindings = counts.agent_bindings,
        applied_operations = counts.applied_operations,
        deliveries = counts.deliveries,
        messages = counts.messages,
        message_groups = counts.message_groups,
        "webhook gateway community deletion committed"
    );
    Json(serde_json::json!({"deleted": true})).into_response()
}
