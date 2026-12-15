//! Two-operator command workflow. HTTP authenticates both decisions, then
//! execution uses the channel metadata writer with the approval in its commit.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, Method, Uri},
    Json,
};
use buzz_core::channel::{canonical_channel_name, channel_name_error, OPERATOR_COMMAND_TAG};
use buzz_core::{kind::KIND_NIP29_EDIT_METADATA, TenantContext};
use buzz_db::{
    operator_commands::{OperatorCommand, RenameChannel},
    DbError, Scope,
};
use nostr::Event;
use serde::Deserialize;
use uuid::Uuid;

use super::{
    auth::{authorize_read, authorize_write},
    error::ApiError,
    tenant_for_host, CommunityQuery,
};
use crate::{
    access::AccessSlot,
    handlers::{event::dispatch_persistent_event, side_effects::persist_channel_metadata},
    state::AppState,
};

#[derive(Deserialize)]
pub(super) enum Action {
    #[serde(rename = "propose_rename")]
    Propose,
    #[serde(rename = "approve_rename")]
    Approve,
    #[serde(rename = "run_rename")]
    Run,
}

pub(super) async fn inspect(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<CommunityQuery>,
) -> Result<Json<OperatorCommand>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .operator(&slot)?;
    let tenant = resolve_tenant(&state, &query.community_host).await?;
    Ok(Json(load(&state, &tenant, id).await?))
}

#[allow(clippy::too_many_arguments)] // One Axum extractor per argument.
pub(super) async fn mutate(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path((id, action)): Path<(Uuid, Action)>,
    Query(query): Query<CommunityQuery>,
    body: Bytes,
) -> Result<Json<OperatorCommand>, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body))
        .await?
        .operator(&slot)?;
    let actor = hex::encode(principal.pubkey);
    let tenant = resolve_tenant(&state, &query.community_host).await?;
    let scope = Scope::Home(tenant.community());
    let record = match action {
        Action::Propose => {
            let rename = parse_rename(&body)?;
            if state
                .db
                .operator_command(scope.clone(), id)
                .await?
                .is_none()
            {
                let channel = state
                    .db
                    .get_channel(Scope::Channel(tenant.community(), rename.channel_id))
                    .await
                    .map_err(|error| match error {
                        DbError::ChannelNotFound(_) => ApiError::not_found(),
                        other => other.into(),
                    })?;
                if channel.visibility != "open"
                    || channel.unlisted
                    || channel.deleted_at.is_some()
                    || !matches!(channel.channel_type.as_str(), "stream" | "forum")
                {
                    return Err(ApiError::not_found());
                }
                if channel.name != rename.expected_name {
                    return Err(ApiError::conflict(
                        "the current channel name does not match",
                    ));
                }
            }
            state
                .db
                .propose_operator_rename(scope, id, &actor, &rename)
                .await?
                .ok_or_else(|| ApiError::conflict("request ID already has a different proposal"))?
        }
        Action::Approve => {
            let rename = parse_rename(&body)?;
            state
                .db
                .approve_operator_rename(scope, id, &actor, &rename)
                .await?
                .ok_or_else(|| {
                    ApiError::conflict(
                        "approval requires the exact proposal and a different operator",
                    )
                })?
        }
        Action::Run => {
            let event: Event = serde_json::from_slice(&body)
                .map_err(|_| ApiError::bad_request("invalid_event", "expected a signed event"))?;
            run_rename(&state, &tenant, id, &actor, &event).await?
        }
    };
    Ok(Json(record))
}

async fn resolve_tenant(state: &AppState, host: &str) -> Result<TenantContext, ApiError> {
    let host = buzz_core::tenant::validate_community_host(host)
        .map_err(|reason| ApiError::bad_request("invalid_community_host", reason))?;
    tenant_for_host(state, &host).await
}

async fn load(
    state: &AppState,
    tenant: &TenantContext,
    id: Uuid,
) -> Result<OperatorCommand, ApiError> {
    state
        .db
        .operator_command(Scope::Home(tenant.community()), id)
        .await?
        .ok_or_else(ApiError::not_found)
}

fn parse_rename(body: &[u8]) -> Result<RenameChannel, ApiError> {
    let rename: RenameChannel = serde_json::from_slice(body)
        .map_err(|_| ApiError::bad_request("invalid_body", "expected channel ID and both names"))?;
    if let Some(problem) = channel_name_error(&rename.new_name) {
        return Err(ApiError::bad_request("invalid_name", problem));
    }
    if canonical_channel_name(&rename.new_name) != rename.new_name
        || rename.new_name.contains('\0')
        || rename.expected_name.contains('\0')
        || rename.expected_name.chars().count() > 255
        || rename.expected_name == rename.new_name
    {
        return Err(ApiError::bad_request(
            "invalid_name",
            "provide the existing name and a different canonical new name",
        ));
    }
    Ok(rename)
}

async fn run_rename(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    id: Uuid,
    actor: &str,
    event: &Event,
) -> Result<OperatorCommand, ApiError> {
    let record = load(state, tenant, id).await?;
    if record.kind != "rename_channel" || record.approved_by.as_deref() != Some(actor) {
        return Err(ApiError::forbidden_with_message(
            "only the operator who independently approved the rename can run it",
        ));
    }
    if record.executed_event_id.is_some() {
        return Ok(record);
    }
    validate_event(event, &record, actor)?;
    let mutation = persist_channel_metadata(tenant, event, state, Some(id)).await;
    if let Ok((stored, true)) = &mutation {
        dispatch_persistent_event(tenant, state, stored, KIND_NIP29_EDIT_METADATA, actor, None)
            .await;
    }
    // Another request may have won the channel lock, or a successful request
    // may have lost its response. Return the committed receipt in either case.
    let record = load(state, tenant, id).await?;
    if record.executed_event_id.is_some() {
        return Ok(record);
    }
    match mutation {
        Ok(_) => Err(ApiError::conflict(
            "event already exists without a command receipt",
        )),
        Err(error) => match error.downcast_ref::<DbError>() {
            Some(DbError::AccessDenied(reason)) => Err(ApiError::conflict(reason)),
            Some(DbError::ChannelNotFound(_)) => Err(ApiError::not_found()),
            Some(taken @ DbError::ChannelNameTaken(_)) => {
                Err(ApiError::conflict(&taken.to_string()))
            }
            _ => {
                tracing::error!(%error, request_id = %id, "operator command failed");
                Err(ApiError::internal())
            }
        },
    }
}

fn validate_event(event: &Event, record: &OperatorCommand, actor: &str) -> Result<(), ApiError> {
    let channel = record.channel_id.to_string();
    let id = record.id.to_string();
    let expected = [
        ["h", channel.as_str()],
        ["name", record.new_name.as_str()],
        [OPERATOR_COMMAND_TAG, id.as_str()],
    ];
    let now = chrono::Utc::now().timestamp().unsigned_abs();
    if event.kind.as_u16() != KIND_NIP29_EDIT_METADATA as u16
        || event.pubkey.to_hex() != actor
        || !event.content.is_empty()
        || event.created_at.as_secs().abs_diff(now) > 300
        || event.tags.len() != expected.len()
        || !expected
            .iter()
            .all(|tag| event.tags.iter().any(|actual| actual.as_slice() == tag))
        || event.verify().is_err()
    {
        return Err(ApiError::bad_request(
            "invalid_event",
            "signed event must match the approved rename and operator",
        ));
    }
    Ok(())
}
