//! Private, job-signed community deletion. The job has no relay or owner key.
use super::{invalid, store_error, user, Reject};
use crate::{
    channel_subscriptions::ChannelSubscriptions,
    config::{valid_community_host, DeletionAuthority},
    http::{error, AppState},
};
use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use nostr::{nips::nip98::HttpMethod, Timestamp, Url};
use serde::Deserialize;
use std::sync::Arc;
use tower_http::limit::RequestBodyLimitLayer;
use uuid::Uuid;

const PATH: &str = "/v1/communities/delete";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteCommunity {
    community_host: String,
    operation_id: Uuid,
}

pub(crate) fn routes(
    authority: DeletionAuthority,
    subscriptions: Arc<ChannelSubscriptions>,
) -> Router<AppState> {
    Router::new()
        .route(PATH, post(delete))
        .layer(Extension(authority))
        .layer(Extension(subscriptions))
        .layer(RequestBodyLimitLayer::new(1024))
}

async fn delete(
    State(state): State<AppState>,
    Extension(authority): Extension<DeletionAuthority>,
    Extension(subscriptions): Extension<Arc<ChannelSubscriptions>>,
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
    if !valid_community_host(host) || request.operation_id.is_nil() {
        return invalid();
    }
    match state.store.consume_proof(proof.id, now).await {
        Ok(true) => {}
        Ok(false) => return Reject::ProofReused.into_response(),
        Err(e) => return store_error(e),
    }
    match state
        .store
        .delete_community(host, request.operation_id)
        .await
    {
        Ok(true) => {
            subscriptions.evict(host).await;
            Json(serde_json::json!({"deleted": true})).into_response()
        }
        Ok(false) => error(StatusCode::CONFLICT, "operation_conflict"),
        Err(e) => store_error(e),
    }
}
