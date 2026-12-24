//! Exact, authorized governance-head reads, including authenticated absence.
use crate::{api::api_error, state::AppState};
use axum::{http::StatusCode, Json};
use buzz_core::{governance::DocumentId, TenantContext};
use serde_json::{json, Value};

pub(super) fn requested(filters: &[Value]) -> bool {
    filters.iter().any(|f| f.get("governance_head").is_some())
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
            "governance_head requires one exact version-1 document filter",
        )
    };
    let id: DocumentId = filters
        .first()
        .and_then(|v| v.get("document"))
        .and_then(Value::as_str)
        .ok_or_else(invalid)?
        .parse()
        .map_err(|_| invalid())?;
    if filters != [json!({"governance_head": 1, "document": id.to_string()})] {
        return Err(invalid());
    }
    let denied = |error| match error {
        buzz_db::DbError::AccessDenied(_) => {
            api_error(StatusCode::FORBIDDEN, "restricted: governance read denied")
        }
        error => {
            tracing::error!(%error, "governance read failed");
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "governance head unavailable",
            )
        }
    };
    let head = match id.repo() {
        Some(repo) => {
            read_state(state, tenant, repo, actor, async |tx, open| {
                let head = buzz_db::governance::read_head(tx, &id, actor.as_bytes(), open);
                head.await.map_err(denied)
            })
            .await?
        }
        None => {
            let open = !crate::members_only::authoritative(state, tenant.community())
                .await
                .map_err(|error| {
                    tracing::error!(%error, "governance read failed");
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "governance head unavailable",
                    )
                })?;
            state
                .db
                .governance_head(tenant.community(), &id, actor.as_bytes(), open)
                .await
                .map_err(denied)?
        }
    };
    Ok(Json(
        json!({"governance_head": 1, "community_id": tenant.community().as_uuid(), "document": id.to_string(), "head": head}),
    ))
}

/// Show `actor` the state of `repo` that `select` reads, in one transaction
/// with the read's decision and record: the decision takes the locks a land
/// holds and rechecks the actor ([`reads::decide_in`]), `select` reads under
/// them, and the record commits with it. Nothing the decision or the state
/// depends on can change before the transaction ends. Refused if the actor
/// may no longer read it, recorded if it is governed. No record, no read.
pub(super) async fn read_state<T>(
    state: &AppState,
    tenant: &TenantContext,
    repo: &buzz_core::governance::RepoCoordinate,
    actor: &nostr::PublicKey,
    select: impl AsyncFnOnce(&mut buzz_db::CommunityTx, bool) -> Result<T, (StatusCode, Json<Value>)>,
) -> Result<T, (StatusCode, Json<Value>)> {
    use crate::api::git::reads;
    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::error!(%error, "governed read record failed");
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "repository read unavailable",
        )
    };
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Community(tenant.community()))
        .await
        .map_err(|e| unavailable(&e))?;
    let open = !crate::members_only::in_tx(state, &mut tx)
        .await
        .map_err(|e| unavailable(&e))?;
    let trace = reads::ReadTrace::arm(state, repo, actor.as_bytes(), reads::Door::State);
    let decided = reads::decide_in(&mut tx, &trace, open, None)
        .await
        .map_err(|e| unavailable(&e))?;
    if decided != reads::Decision::Shown {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: repository read denied",
        ));
    }
    let shown = select(&mut tx, open).await?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::after_git_read_picked(tenant.community()).await;
    reads::record_in(&mut tx, repo, actor.as_bytes(), reads::Door::State, None)
        .await
        .map_err(|e| unavailable(&e))?;
    tx.commit().await.map_err(|e| unavailable(&e))?;
    Ok(shown)
}
