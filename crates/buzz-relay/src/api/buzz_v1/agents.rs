use super::auth::{self, Error};
use crate::{
    access::{AccessSlot, AuthReason, AuthResult},
    state::AppState,
};
use axum::{
    extract::{rejection::QueryRejection, OriginalUri, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use buzz_auth::DenialClass;
use buzz_db::{relay_members::OwnerLinkedAgent, Scope};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DirectoryQuery {
    limit: Option<i64>,
    after: Option<String>,
}

#[derive(Serialize)]
struct Page {
    agents: Vec<OwnerLinkedAgent>,
    next_cursor: Option<String>,
}

pub(super) async fn list(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    query: Result<Query<DirectoryQuery>, QueryRejection>,
) -> Result<Response, Error> {
    tokio::time::timeout(Duration::from_secs(8), async {
        let method = if method == Method::HEAD {
            "HEAD"
        } else {
            "GET"
        };
        let principal = auth::authorize(&state, &slot, &headers, &uri, method, None).await?;
        let Query(DirectoryQuery { limit, after }) = query.map_err(|_| Error::invalid())?;
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(Error::invalid());
        }
        let after = after
            .as_deref()
            .map(|cursor| {
                let mut bytes = [0; 32];
                hex::decode_to_slice(cursor, &mut bytes).map_err(|_| Error::invalid())?;
                Ok::<_, Error>(bytes)
            })
            .transpose()?;
        // A verified NIP-FI agent assertion supplies an owner independently of
        // NIP-OA. Shadow mode does not use assertion owners for admission.
        let delegation_enabled = principal.has_enforced_assertion || state.config.allow_nip_oa_auth;
        let mut agents = state
            .db
            .list_owner_linked_agents(
                Scope::Home(principal.tenant.community()),
                principal.actor.as_bytes(),
                state.config.require_relay_membership,
                delegation_enabled,
                after.as_ref().map(|bytes| bytes.as_slice()),
                limit + 1,
            )
            .await
            .map_err(|error| {
                tracing::warn!(%error, "owner-linked agent directory read failed");
                slot.finish(AuthResult::Denied(AuthReason::AuthorizationUnavailable));
                principal.authorization_failure(
                    DenialClass::AuthorizationUnavailable,
                    Error::unavailable(),
                )
            })?
            .ok_or_else(|| {
                slot.finish(AuthResult::Denied(AuthReason::NotRelayAdmin));
                principal.authorization_failure(
                    DenialClass::AuthorizationDenied,
                    Error::new(StatusCode::FORBIDDEN, "forbidden"),
                )
            })?;
        let next_cursor = if agents.len() > limit as usize {
            agents.truncate(limit as usize);
            agents.last().map(|agent| agent.pubkey.clone())
        } else {
            None
        };
        auth::response(Page {
            agents,
            next_cursor,
        })
    })
    .await
    .map_err(|_| Error::unavailable())?
}
