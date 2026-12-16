//! The operator command API on the admin host: `/api/admin/v1/commands`.
//! Each route authenticates with the admin NIP-98 check, requires an explicit
//! operator, and hands the signer to the shared handlers in
//! [`crate::api::commands`]; their refusals answer in the admin envelope.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method, Uri},
    response::{IntoResponse, Response},
};

use super::auth::{authorize_read, authorize_write, AdminPrincipal};
use super::error::{nested, ApiError};
use crate::access::AccessSlot;
use crate::api::commands;
use crate::state::AppState;

fn signer(principal: &AdminPrincipal) -> Result<nostr::PublicKey, ApiError> {
    nostr::PublicKey::from_slice(&principal.pubkey).map_err(|_| ApiError::internal())
}

/// GET /commands?status=pending
pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let principal = authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    Ok(
        commands::list(&state, &signer(&principal)?, query.as_deref())
            .await
            .map_or_else(nested, IntoResponse::into_response),
    )
}

/// GET /commands/{id}
pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let principal = authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    Ok(commands::get(&state, &signer(&principal)?, &id)
        .await
        .map_or_else(nested, IntoResponse::into_response))
}

/// POST /commands/{id}/{propose|approve|cancel}
pub(super) async fn act(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body))
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    Ok(
        commands::act(&state, &signer(&principal)?, &id, &action, &body)
            .await
            .map_or_else(nested, IntoResponse::into_response),
    )
}
