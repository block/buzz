//! Active relay-side repository grant query (`{"git_grants": 1, "repo": "..."}`).
use crate::{api::api_error, state::AppState};
use axum::{http::StatusCode, Json};
use buzz_core::{governance::RepoCoordinate, TenantContext};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    git_grants: u32,
    repo: String,
}

pub(super) fn requested(filters: &[Value]) -> bool {
    filters
        .iter()
        .any(|filter| filter.get("git_grants").is_some())
}

pub(super) async fn query(
    state: &AppState,
    tenant: &TenantContext,
    actor: &nostr::PublicKey,
    filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let invalid = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "git_grants requires one exact version-1 repo filter",
        )
    };
    if filters.len() != 1 {
        return Err(invalid());
    }
    let request: Request = serde_json::from_value(filters[0].clone()).map_err(|_| invalid())?;
    if request.git_grants != 1 {
        return Err(invalid());
    }
    let repo: RepoCoordinate = request.repo.parse().map_err(|_| invalid())?;
    let mut grants =
        super::governance::read_state(state, tenant, &repo, actor, async |tx, open| {
            buzz_db::git_grants::list(tx, &repo, actor.as_bytes(), open)
                .await
                .map_err(|error| match error {
                    buzz_db::DbError::AccessDenied(_) => {
                        api_error(StatusCode::FORBIDDEN, "restricted: repository read denied")
                    }
                    error => {
                        tracing::error!(%error, "Git grant query failed");
                        api_error(StatusCode::SERVICE_UNAVAILABLE, "Git grants unavailable")
                    }
                })
        })
        .await?;
    let truncated = grants.len() > buzz_db::git_grants::LIST_LIMIT;
    grants.truncate(buzz_db::git_grants::LIST_LIMIT);
    Ok(Json(json!({
        "git_grants": 1,
        "community_id": tenant.community().as_uuid(),
        "repo": repo.to_string(),
        "grants": grants,
        "truncated": truncated,
    })))
}
