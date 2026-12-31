//! `POST /channel-owners`: a relay operator makes a person, named by
//! `pubkey` in the body, an owner of a channel, named by id or by name.
//!
//! Explicit relay operators only. The receiver must be a person with a user
//! record in the community, not an agent, not banned and not relay staff
//! (which includes the acting operator). Someone already in the channel is
//! promoted; anyone else is added as owner. The write, its audit row and the
//! queued roster refresh and channel notice commit together
//! ([`buzz_db::channel_owner_grant`]); a retry with the same `requestId`
//! returns the stored receipt.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use buzz_db::channel_owner_grant::{
    ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput, OwnerGrantRefusal,
};
use buzz_db::Scope;
use serde::Deserialize;
use uuid::Uuid;

use super::auth::authorize_write;
use super::direct::refuse_staff_target;
use super::error::ApiError;
use super::{decode_hex_pubkey, tenant_for_host, CommunityQuery};
use crate::state::AppState;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct GrantBody {
    pubkey: String,
    request_id: Uuid,
    channel_id: Option<Uuid>,
    channel_name: Option<String>,
    reason: Option<String>,
}

/// The status, code and message of a refused grant, shared with the
/// `channel_owner_grant` operator command.
pub(crate) fn refusal_answer(
    refusal: OwnerGrantRefusal,
) -> (StatusCode, &'static str, &'static str) {
    let conflict = StatusCode::CONFLICT;
    match refusal {
        OwnerGrantRefusal::ChannelNotGrantable => (
            conflict,
            "channel_excluded",
            "the channel is missing, archived, or a DM, group, Solo, workflow or system channel",
        ),
        OwnerGrantRefusal::ChannelNameMismatch => (
            conflict,
            "channel_name_mismatch",
            "the channel is no longer named as the command says",
        ),
        OwnerGrantRefusal::NoUserRecord => (
            StatusCode::NOT_FOUND,
            "user_not_found",
            "this key has no user record in the community",
        ),
        OwnerGrantRefusal::Agent => (conflict, "receiver_is_agent", "the receiver is an agent"),
        OwnerGrantRefusal::Banned => (conflict, "receiver_banned", "the receiver is banned"),
        OwnerGrantRefusal::AlreadyOwner => (
            conflict,
            "already_owner",
            "the receiver already owns the channel",
        ),
        OwnerGrantRefusal::Staff => (
            conflict,
            "target_is_staff",
            "target is relay staff; an operator must remove them from staff first",
        ),
    }
}

fn conflict(code: &'static str, message: &str) -> ApiError {
    ApiError {
        status: StatusCode::CONFLICT,
        code,
        message: message.into(),
    }
}

pub(super) async fn grant(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(q): Query<CommunityQuery>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body))
        .await?
        .explicit_operator(&state, &slot)
        .await?;
    let body: GrantBody = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("invalid_body", "invalid JSON body"))?;
    let receiver = decode_hex_pubkey(&body.pubkey)
        .map_err(|_| ApiError::bad_request("invalid_pubkey", "pubkey must be 64 hex characters"))?;
    let host = buzz_core::tenant::validate_community_host(&q.community_host)
        .map_err(|msg| ApiError::bad_request("invalid_community_host", msg))?;
    let community = tenant_for_host(&state, &host).await?.community();

    let selector = match (body.channel_id, body.channel_name.as_deref()) {
        (Some(id), None) => ChannelSelector::Id(id),
        (None, Some(name)) => ChannelSelector::Name(name),
        _ => {
            return Err(ApiError::bad_request(
                "invalid_channel",
                "give exactly one of channelId and channelName",
            ))
        }
    };
    let request = GrantRequest {
        community_id: community,
        request_id: body.request_id,
        actor_pubkey: &principal.pubkey,
        receiver: &receiver,
        reason: body.reason.as_deref(),
        channel: selector,
    };
    // A stored request answers before any live check, so a lost response
    // stays recoverable after a rename, archive or staff change.
    let outcome = match state
        .db
        .find_channel_owner_grant(Scope::Community(community), &request)
        .await?
    {
        Some(stored) => stored,
        None => {
            let validated: Result<Uuid, Result<Response, ApiError>> = async {
                crate::api::commands::require_single(
                    &state,
                    crate::api::commands::Action::ChannelOwnerGrant,
                )
                .await
                .map_err(|refusal| Ok(super::error::nested(refusal)))?;
                let channel_id = match selector {
                    ChannelSelector::Id(id) => id,
                    ChannelSelector::Name(name) => resolve_name(&state, community, name)
                        .await
                        .map_err(Err)?
                        .map_err(Ok)?,
                };
                refuse_staff_target(&state, &receiver).await.map_err(Err)?;
                Ok(channel_id)
            }
            .await;
            match validated {
                Ok(channel_id) => match state
                    .db
                    .grant_channel_owner(
                        Scope::Channel(community, channel_id),
                        &OwnerGrantInput {
                            request,
                            channel_id,
                        },
                    )
                    .await
                {
                    Err(buzz_db::DbError::DualControlRequired) => {
                        return Err(ApiError::dual_control_required())
                    }
                    outcome => outcome?,
                },
                // A concurrent copy of this request may have committed
                // since the first lookup; its receipt wins over the refusal.
                Err(refusal) => match state
                    .db
                    .find_channel_owner_grant(Scope::Community(community), &request)
                    .await?
                {
                    Some(stored) => stored,
                    None => return refusal,
                },
            }
        }
    };
    let (receipt, replayed) = match outcome {
        OwnerGrant::Granted(receipt) => (receipt, false),
        OwnerGrant::Replayed(receipt) => (receipt, true),
        OwnerGrant::RequestIdReused => {
            return Err(conflict(
                "request_id_conflict",
                "requestId was already used for a different request",
            ))
        }
        OwnerGrant::Refused(refusal) => {
            let (status, code, message) = refusal_answer(refusal);
            return Err(ApiError {
                status,
                code,
                message: message.into(),
            });
        }
    };
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "actionId": receipt.action_id,
            "channelId": receipt.channel_id,
            "priorRole": receipt.prior_role,
            "replayed": replayed,
        })),
    )
        .into_response())
}

/// The one grantable channel named `name`; else the 404 or the 409 that
/// lists each candidate's id, creator and creation date.
async fn resolve_name(
    state: &AppState,
    community: buzz_core::CommunityId,
    name: &str,
) -> Result<Result<Uuid, Response>, ApiError> {
    let mut named = state
        .db
        .grantable_channels_named(Scope::Community(community), name)
        .await?;
    match named.len() {
        0 => Err(ApiError {
            status: StatusCode::NOT_FOUND,
            code: "channel_not_found",
            message: "no channel that can be granted has this name".into(),
        }),
        1 => Ok(Ok(named.remove(0).id)),
        _ => {
            let candidates = named
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "channelId": c.id,
                        "createdBy": hex::encode(&c.created_by),
                        "createdAt": c.created_at,
                    })
                })
                .collect();
            let mut extra = serde_json::Map::new();
            extra.insert("candidates".into(), serde_json::Value::Array(candidates));
            Ok(Err(conflict(
                "ambiguous_channel_name",
                "several channels have this name; name one by channelId",
            )
            .into_response_with(extra)))
        }
    }
}

#[cfg(test)]
#[path = "channel_owner_tests.rs"]
mod postgres_tests;
