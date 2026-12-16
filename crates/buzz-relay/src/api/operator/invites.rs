//! Operator-mediated invite minting for a community owner or admin.
//!
//! A trusted operator vouches only for which identity its signed-in caller is
//! bound to. The relay decides that identity's authority from its own
//! membership data at mint time, exactly as `POST /api/invites` does.

use super::*;
use crate::access::AuthReason;
use crate::api::invites::{
    map_mint_error, minted_invite_json, validate_mint_request, MintInviteRequest,
    NEVER_EXPIRES_REFUSAL,
};
use buzz_db::relay_invite::InviteExpiry;
use buzz_db::Scope;

const PATH: &str = "/operator/communities/invites";

type Error = (StatusCode, Json<Value>);

/// Adds a stable `code` beside the `/api/invites` error text, so the operator
/// can tell its own misconfiguration from the actor's refusal without
/// matching on prose.
fn with_code((status, Json(mut body)): Error, code: &'static str) -> Error {
    body["code"] = code.into();
    (status, Json(body))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    community_id: Uuid,
    actor_pubkey: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    max_uses: Option<i32>,
    #[serde(default)]
    never_expires: bool,
    #[serde(default)]
    confirm_never_expires: bool,
}

/// Mint an invite as the operator-attested `actor_pubkey`, who must be an
/// owner or admin of the active community. The limits, defaults, storage and
/// response match `POST /api/invites`; errors add a stable `code`:
/// `not_operator`, `invalid_request`, `community_not_found`, `not_owner`,
/// `never_expires_not_allowed`, `restricted` or `unavailable`.
pub async fn mint_community_invite(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize_service_capable_request(&state, &slot, &headers, "POST", PATH, None, Some(&body))
        .await
        .map_err(|error| match error.0 {
            StatusCode::FORBIDDEN => with_code(error, "not_operator"),
            _ => error,
        })?;
    let request: Request = serde_json::from_slice(&body).map_err(|e| {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("invalid community-invite JSON: {e}"),
        )
    })?;
    let actor = validate_pubkey_hex(&request.actor_pubkey).ok_or_else(|| {
        coded_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid actor_pubkey: expected 64-char hex pubkey",
        )
    })?;
    let (expiry, max_uses) = validate_mint_request(&MintInviteRequest {
        ttl_secs: request.ttl_secs,
        max_uses: request.max_uses,
        never_expires: request.never_expires,
        confirm_never_expires: request.confirm_never_expires,
    })
    .map_err(|error| with_code(error, "invalid_request"))?;
    let community = CommunityId::from_uuid(request.community_id);
    // Archived, deleted and deleting communities have no host here.
    let host = state
        .db
        .lookup_community_host(Scope::Fleet, community)
        .await
        .map_err(|e| internal_error(&format!("community invite host lookup: {e}")))?
        .ok_or_else(|| {
            coded_api_error(
                StatusCode::NOT_FOUND,
                "community_not_found",
                "community not found",
            )
        })?;
    if !crate::single_community::serves_host(&state.config, &host) {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_not_served",
            "community is not served in single-community mode",
        ));
    }
    if matches!(expiry, InviteExpiry::Never)
        && !request.confirm_never_expires
        && crate::members_only::authoritative(&state, community)
            .await
            .map_err(|e| internal_error(&e))?
    {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "never_expires_not_allowed",
            NEVER_EXPIRES_REFUSAL,
        ));
    }
    slot.in_community(community);
    // The mint checks the actor's role and restriction, and the community's
    // deletion state, in one transaction. It does not re-check archiving: an
    // invite minted while an archive lands cannot be claimed while archived.
    let invite = state
        .db
        .mint_relay_invite_as_admin(Scope::Home(community), &actor, expiry, max_uses)
        .await
        .map_err(|error| match error {
            buzz_db::DbError::InviteIssuerNotAdmin => {
                slot.finish(AuthResult::Denied(AuthReason::NotRelayAdmin));
                coded_api_error(
                    StatusCode::FORBIDDEN,
                    "not_owner",
                    "only relay owners and admins can create invites",
                )
            }
            buzz_db::DbError::InviteRestricted => {
                slot.finish(AuthResult::Denied(AuthReason::Restricted));
                with_code(map_mint_error(error), "restricted")
            }
            error => {
                let error = map_mint_error(error);
                match error.0 {
                    StatusCode::SERVICE_UNAVAILABLE => with_code(error, "unavailable"),
                    StatusCode::BAD_REQUEST => with_code(error, "invalid_request"),
                    _ => error,
                }
            }
        })?;
    slot.detail(crate::access::Detail {
        invite_id: Some(invite.invite_id),
        expires_at: invite.expires_at.map(|at| at.timestamp()),
        max_uses: invite.max_uses,
        ..Default::default()
    });
    Ok(Json(minted_invite_json(&state, &host, &invite)))
}
