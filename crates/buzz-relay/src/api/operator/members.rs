//! Operator-managed community membership, for identity servers that sync a
//! community's roster from a directory group.
//!
//! An add or remove has the effect of a kind:9030 or kind:9031 command from
//! the community owner and runs the same code. The list pages the roster so
//! the caller can reconcile against its group.

use super::*;
use crate::handlers::relay_admin::{
    add_member, remove_member, revoke_member_access, MemberWriteError, RemoveAs,
};
use buzz_db::relay_members::RemoveResult;

const PATH: &str = "/operator/communities/members";
const DEFAULT_PAGE: i64 = 200;
const MAX_PAGE: i64 = 500;

type Error = (StatusCode, Json<Value>);

fn invalid(message: &str) -> Error {
    coded_api_error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn unavailable(error: impl std::fmt::Display) -> Error {
    tracing::warn!(%error, "community membership unavailable");
    coded_api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "membership unavailable",
    )
}

fn database(error: buzz_db::DbError) -> Error {
    match error {
        // The community began deleting after the host lookup.
        buzz_db::DbError::AccessDenied(_) => community_not_found(),
        error => unavailable(error),
    }
}

fn community_not_found() -> Error {
    coded_api_error(
        StatusCode::NOT_FOUND,
        "community_not_found",
        "community not found",
    )
}

fn revoke_incomplete(error: MemberWriteError) -> Error {
    match error {
        MemberWriteError::Database(error) => database(error),
        MemberWriteError::RevokeIncomplete(error) => {
            tracing::warn!(%error, "member removed but live revoke incomplete");
            coded_api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "revoke_incomplete",
                "member removed but live access not fully revoked; retry the removal",
            )
        }
    }
}

/// Authorize a members call: the read admits a service operator, the
/// write takes an explicit operator.
async fn authorize(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    query: Option<&str>,
    body: Option<&[u8]>,
) -> Result<super::AuthorizedOperator, Error> {
    let authorized = if method == "GET" {
        authorize_service_capable_request(state, slot, headers, method, PATH, query, body).await
    } else {
        authorize_operator_request(state, slot, headers, method, PATH, query, body).await
    };
    authorized
        .map_err(|(status, Json(mut body))| {
            if status == StatusCode::FORBIDDEN {
                body["code"] = "not_operator".into();
            }
            (status, Json(body))
        })
}

/// The served tenant for an active community, recorded on the access slot.
async fn tenant(
    state: &AppState,
    slot: &AccessSlot,
    community_id: Uuid,
) -> Result<TenantContext, Error> {
    let community = CommunityId::from_uuid(community_id);
    // Archived, deleted and deleting communities have no host here.
    let host = state
        .db
        .lookup_community_host(buzz_db::Scope::Fleet, community)
        .await
        .map_err(unavailable)?
        .ok_or_else(community_not_found)?;
    if !crate::single_community::serves_host(&state.config, &host) {
        return Err(coded_api_error(
            StatusCode::FORBIDDEN,
            "community_not_served",
            "community is not served in single-community mode",
        ));
    }
    slot.in_community(community);
    Ok(TenantContext::resolved(community, host))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Add,
    Remove,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteRequest {
    community_id: Uuid,
    pubkey: String,
    action: Action,
}

/// Add or remove one member. Both are idempotent and report `changed`. A
/// remove refuses the owner, and always re-runs the live revoke, so a retry
/// after `revoke_incomplete` finishes closing the member's agents.
pub async fn write_community_member(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator = authorize(&state, &slot, &headers, "POST", None, Some(&body)).await?;
    let request: WriteRequest = serde_json::from_slice(&body)
        .map_err(|e| invalid(&format!("invalid community-member JSON: {e}")))?;
    let pubkey = validate_pubkey_hex(&request.pubkey)
        .ok_or_else(|| invalid("invalid pubkey: expected 64-char hex pubkey"))?;
    let tenant = tenant(&state, &slot, request.community_id).await?;
    let changed = match request.action {
        Action::Add => add_member(&tenant, &state, &pubkey, "member", &operator.to_hex())
            .await
            .map_err(database)?,
        Action::Remove => {
            // No event caused this removal, so the close frame's OK carries
            // the all-zero event ID, as other server-initiated disconnects do.
            let cause_id = "0".repeat(64);
            match remove_member(
                &tenant,
                &state,
                &pubkey,
                RemoveAs::Owner,
                &operator.to_hex(),
                &cause_id,
                true,
            )
            .await
            .map_err(revoke_incomplete)?
            {
                RemoveResult::Removed => true,
                RemoveResult::NotFound => {
                    revoke_member_access(&tenant, &state, &pubkey, &cause_id, true)
                        .await
                        .map_err(revoke_incomplete)?;
                    false
                }
                RemoveResult::IsOwner | RemoveResult::RoleMismatch => {
                    return Err(coded_api_error(
                        StatusCode::CONFLICT,
                        "is_owner",
                        "cannot remove the community owner",
                    ));
                }
            }
        }
    };
    Ok(Json(serde_json::json!({
        "community_id": request.community_id,
        "pubkey": pubkey,
        "changed": changed,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    community_id: Uuid,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

/// One page of a community's members, ordered by pubkey. `next_after` is the
/// cursor for the next page, or null on the last one.
pub async fn list_community_members(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize(&state, &slot, &headers, "GET", raw.as_deref(), None).await?;
    // Parsed after authorization, so an unsigned caller learns nothing and a
    // malformed query gets a coded error.
    let query: ListQuery = serde_urlencoded::from_str(raw.as_deref().unwrap_or(""))
        .map_err(|e| invalid(&format!("invalid query: {e}")))?;
    let limit = query.limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(invalid("limit must be between 1 and 500"));
    }
    let after = query
        .after
        .map(|after| {
            validate_pubkey_hex(&after)
                .ok_or_else(|| invalid("invalid after: expected 64-char hex pubkey"))
        })
        .transpose()?;
    let tenant = tenant(&state, &slot, query.community_id).await?;
    let mut members = state
        .db
        .list_relay_members_page(
            buzz_db::Scope::Home(tenant.community()),
            after.as_deref(),
            limit + 1,
        )
        .await
        .map_err(database)?;
    let more = members.len() as i64 > limit;
    members.truncate(limit as usize);
    let next_after = more
        .then(|| members.last().map(|m| m.pubkey.clone()))
        .flatten();
    Ok(Json(serde_json::json!({
        "members": members
            .iter()
            .map(|m| serde_json::json!({ "pubkey": m.pubkey, "role": m.role }))
            .collect::<Vec<_>>(),
        "next_after": next_after,
    })))
}
