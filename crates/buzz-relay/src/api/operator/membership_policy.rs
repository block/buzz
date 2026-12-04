//! Per-community members-only admission: operator toggle and readback.

use super::*;
use buzz_db::community_auth::MembershipPolicyOutcome;

const PATH: &str = "/operator/communities/membership-policy";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    community_id: Uuid,
    expected_host: String,
    require_relay_membership: bool,
}

/// The community and host whose policy to read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipPolicyQuery {
    community_id: Uuid,
    expected_host: String,
}

type Error = (StatusCode, Json<Value>);

fn invalid() -> Error {
    coded_api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "invalid membership policy request",
    )
}

fn unavailable(error: buzz_db::DbError) -> Error {
    tracing::warn!(%error, "community membership policy unavailable");
    coded_api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "authorization_unavailable",
        "authorization unavailable",
    )
}

fn not_found() -> Error {
    coded_api_error(
        StatusCode::NOT_FOUND,
        "community_not_found",
        "community not found",
    )
}

fn body(state: &AppState, id: Uuid, host: &str, stored: bool) -> Json<Value> {
    Json(serde_json::json!({
        "community_id": id,
        "expected_host": host,
        "require_relay_membership": stored,
        "effective_require_relay_membership": stored || state.config.require_relay_membership,
    }))
}

/// Open or close a community to non-members. Closing drops this pod's live
/// non-member sockets now; other pods drop theirs on their next revalidation.
pub async fn set_community_membership_policy(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body_bytes: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(
        &state,
        &slot,
        &headers,
        "POST",
        PATH,
        None,
        Some(&body_bytes),
    )
    .await?;
    let request: Request = serde_json::from_slice(&body_bytes).map_err(|_| invalid())?;
    let host = normalize_candidate_host(&request.expected_host).map_err(|_| invalid())?;
    if request.community_id.is_nil() || host != request.expected_host {
        return Err(invalid());
    }
    if request.require_relay_membership && state.config.relay_private_key.is_none() {
        return Err(coded_api_error(
            StatusCode::CONFLICT,
            "relay_key_required",
            "members-only communities need a stable relay key",
        ));
    }
    let current = state
        .db
        .community_auth_policy_for_host(Scope::Fleet, &host)
        .await
        .map_err(unavailable)?;
    if current.is_none_or(|policy| policy.community_id != request.community_id) {
        return Err(not_found());
    }
    let community = CommunityId::from_uuid(request.community_id);
    match state
        .db
        .set_community_require_relay_membership(
            Scope::Home(CommunityId::from_uuid(request.community_id)),
            &host,
            request.require_relay_membership,
        )
        .await
        .map_err(unavailable)?
    {
        MembershipPolicyOutcome::Applied { previous, policy } => {
            if previous != policy.require_relay_membership {
                state.invalidate_community_host(&TenantContext::resolved(community, &host));
            }
            // Unconditional when closed, so a retry after a failed sweep converges.
            if policy.require_relay_membership {
                state
                    .disconnect_non_members(community)
                    .await
                    .map_err(unavailable)?;
            }
            Ok(body(
                &state,
                request.community_id,
                &host,
                policy.require_relay_membership,
            ))
        }
        MembershipPolicyOutcome::Refused("community_not_found") => Err(not_found()),
        MembershipPolicyOutcome::Refused(code) => {
            Err(coded_api_error(StatusCode::CONFLICT, code, code))
        }
    }
}

/// Read a community's stored and effective members-only admission.
pub async fn community_membership_policy(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(&state, &slot, &headers, "GET", PATH, raw.as_deref(), None).await?;
    let query: MembershipPolicyQuery =
        serde_urlencoded::from_str(raw.as_deref().unwrap_or_default()).map_err(|_| invalid())?;
    if query.community_id.is_nil()
        || normalize_candidate_host(&query.expected_host).map_err(|_| invalid())?
            != query.expected_host
    {
        return Err(invalid());
    }
    let policy = state
        .db
        .community_auth_policy_for_host(Scope::Fleet, &query.expected_host)
        .await
        .map_err(unavailable)?
        .filter(|policy| policy.community_id == query.community_id)
        .ok_or_else(not_found)?;
    Ok(body(
        &state,
        query.community_id,
        &query.expected_host,
        policy.require_relay_membership,
    ))
}
