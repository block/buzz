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
    if matches!(error, buzz_db::DbError::DualControlRequired) {
        return crate::api::commands::dual_control_required();
    }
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
    crate::api::commands::require_single(&state, crate::api::commands::Action::MembershipPolicy)
        .await?;
    let request = prepare(&state, &body_bytes)?;
    let outcome = state
        .db
        .set_community_require_relay_membership(
            Scope::Home(CommunityId::from_uuid(request.community_id)),
            &request.expected_host,
            request.require_relay_membership,
        )
        .await
        .map_err(unavailable)?;
    let (receipt, changed) = applied(&state, &request, outcome)?;
    after_commit(&state, &receipt, changed, false).await?;
    Ok(Json(receipt))
}

/// The `membership_policy` command: the route's body as `intent`, applied
/// on `tx`: the receipt and whether the stored value changed. Its effects
/// run in [`after_commit`].
pub(crate) async fn execute_command(
    state: &AppState,
    completion: &mut buzz_db::operator_commands::CommandCompletion,
    intent: &Value,
) -> Result<(Value, bool), Error> {
    let body = serde_json::to_vec(intent).map_err(|_| invalid())?;
    let request = prepare(state, &body)?;
    let outcome = state
        .db
        .set_community_require_relay_membership_in_transaction(
            &mut completion.tx,
            Scope::Home(CommunityId::from_uuid(request.community_id)),
            &request.expected_host,
            request.require_relay_membership,
        )
        .await
        .map_err(unavailable)?;
    applied(state, &request, outcome)
}

/// The `membership_policy` command's community, from its intent.
pub(crate) fn command_target(intent: &Value) -> Option<Uuid> {
    serde_json::from_value::<Request>(intent.clone())
        .ok()
        .map(|request| request.community_id)
}

fn prepare(state: &AppState, body: &[u8]) -> Result<Request, Error> {
    let request: Request = serde_json::from_slice(body).map_err(|_| invalid())?;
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
    Ok(request)
}

/// The receipt for `outcome` and whether the stored value changed.
fn applied(
    state: &AppState,
    request: &Request,
    outcome: MembershipPolicyOutcome,
) -> Result<(Value, bool), Error> {
    match outcome {
        MembershipPolicyOutcome::Applied { previous, policy } => Ok((
            body(
                state,
                request.community_id,
                &request.expected_host,
                policy.require_relay_membership,
            )
            .0,
            previous != policy.require_relay_membership,
        )),
        MembershipPolicyOutcome::Refused("community_not_found") => Err(not_found()),
        MembershipPolicyOutcome::Refused(code) => {
            Err(coded_api_error(StatusCode::CONFLICT, code, code))
        }
    }
}

/// After a policy write commits, from its receipt: drop the host's cached
/// policy when it `changed`, and when closed, this pod's live non-member
/// sockets. Unconditional when closed, so a retry after a failed sweep
/// converges. A `replay` sweeps only while the community is still
/// members-only now: a later reopen supersedes the receipt.
pub(crate) async fn after_commit(
    state: &AppState,
    receipt: &Value,
    changed: bool,
    replay: bool,
) -> Result<(), Error> {
    let target = receipt["community_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .zip(receipt["expected_host"].as_str());
    let Some((id, host)) = target else {
        return Err(internal_error("membership policy receipt has no community"));
    };
    let community = CommunityId::from_uuid(id);
    if changed {
        state.invalidate_community_host(&TenantContext::resolved(community, host));
    }
    let mut closed = receipt["require_relay_membership"].as_bool() == Some(true);
    if closed && replay {
        closed = state
            .db
            .community_auth_policy_for_host(Scope::Fleet, host)
            .await
            .map_err(unavailable)?
            .is_some_and(|policy| policy.community_id == id && policy.require_relay_membership);
    }
    if closed {
        state
            .disconnect_non_members(community)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

/// Read a community's stored and effective members-only admission.
pub async fn community_membership_policy(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_service_capable_request(&state, &slot, &headers, "GET", PATH, raw.as_deref(), None)
        .await?;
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
