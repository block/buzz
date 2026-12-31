//! Deployment-operator control of the per-community Nostr issuer switch.

use super::*;
use buzz_db::Scope;

const PATH: &str = "/operator/communities/nip-fi-allowlist";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    community_id: Uuid,
    expected_host: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    community_id: Uuid,
    expected_host: String,
    enabled: bool,
}

type Error = (StatusCode, Json<Value>);

fn invalid() -> Error {
    coded_api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "invalid allowlist request",
    )
}

fn target_scope(id: Uuid, host: &str) -> Result<Scope, Error> {
    if id.is_nil() || normalize_candidate_host(host).map_err(|_| invalid())? != host {
        return Err(invalid());
    }
    Ok(Scope::Home(CommunityId::from_uuid(id)))
}

fn response(
    target: Target,
    result: Result<Option<bool>, buzz_db::DbError>,
) -> Result<Json<Value>, Error> {
    match result {
        Ok(Some(enabled)) => Ok(Json(serde_json::json!({
            "community_id": target.community_id,
            "expected_host": target.expected_host,
            "enabled": enabled,
        }))),
        Ok(None) => Err(coded_api_error(
            StatusCode::NOT_FOUND,
            "community_not_found",
            "community not found",
        )),
        Err(error) => {
            tracing::warn!(error_kind = %error.kind(), "community allowlist switch unavailable");
            Err(coded_api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authorization_unavailable",
                "authorization unavailable",
            ))
        }
    }
}

/// Read the operator-controlled switch for an exact community and host.
pub async fn read_community_nip_fi_allowlist(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(&state, &slot, &headers, "GET", PATH, raw.as_deref(), None).await?;
    let target: Target =
        serde_urlencoded::from_str(raw.as_deref().unwrap_or_default()).map_err(|_| invalid())?;
    let scope = target_scope(target.community_id, &target.expected_host)?;
    let result = state
        .db
        .nip_fi_allowlist_enabled(scope, &target.expected_host)
        .await;
    response(target, result)
}

/// Change the switch. Only the community management endpoint can edit keys.
pub async fn set_community_nip_fi_allowlist(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    authorize_operator_request(&state, &slot, &headers, "POST", PATH, None, Some(&body)).await?;
    crate::api::commands::require_single(&state, crate::api::commands::Action::NipFiAllowlist)
        .await?;
    let change: Change = serde_json::from_slice(&body).map_err(|_| invalid())?;
    let scope = target_scope(change.community_id, &change.expected_host)?;
    let result = state
        .db
        .set_nip_fi_allowlist_enabled(scope, &change.expected_host, change.enabled)
        .await;
    if let Ok(Some(switch)) = &result {
        after_commit(&state, &change.expected_host, switch, true);
    } else if let Ok(None) = &result {
        trace_switch(&state, &change, false);
    }
    respond(change, result)
}

/// The `nip_fi_allowlist` command: the route's body as `intent`, applied on
/// `completion`'s transaction. Its effects run in [`after_commit`].
pub(crate) async fn execute_command(
    state: &AppState,
    completion: &mut buzz_db::operator_commands::CommandCompletion,
    intent: &Value,
) -> Result<(Value, buzz_db::nip_fi_virtual::AllowlistSwitch), Error> {
    let change: Change = serde_json::from_value(intent.clone()).map_err(|_| invalid())?;
    let scope = target_scope(change.community_id, &change.expected_host)?;
    let result = state
        .db
        .set_nip_fi_allowlist_enabled_in_transaction(
            &mut completion.tx,
            scope,
            &change.expected_host,
            change.enabled,
        )
        .await;
    let switch = match result {
        Ok(Some(switch)) => switch,
        other => return Err(respond(change, other).expect_err("only a stored switch succeeds")),
    };
    let receipt = respond(change, Ok(Some(switch.clone())))?.0;
    Ok((receipt, switch))
}

/// The `nip_fi_allowlist` command's community and host, from its intent.
pub(crate) fn command_target(intent: &Value) -> Option<(Uuid, String)> {
    serde_json::from_value::<Change>(intent.clone())
        .ok()
        .map(|change| (change.community_id, change.expected_host))
}

/// After a switch commits: trace it when `fresh`, and close the retired
/// issuer's sockets. Only the socket close is safe to repeat: a replayed
/// trace could record a switch the community has since reversed.
pub(crate) fn after_commit(
    state: &Arc<AppState>,
    host: &str,
    switch: &buzz_db::nip_fi_virtual::AllowlistSwitch,
    fresh: bool,
) {
    if fresh {
        crate::conformance::nip_fi::switch(state.fi_tracer.as_ref(), host, switch.enabled, true);
    }
    if let Some(retired) = &switch.retired {
        crate::nip_fi_virtual_trust::revoke_virtual_issuer(state, retired);
    }
}

fn trace_switch(state: &AppState, change: &Change, committed: bool) {
    crate::conformance::nip_fi::switch(
        state.fi_tracer.as_ref(),
        &change.expected_host,
        change.enabled,
        committed,
    );
}

fn respond(
    change: Change,
    result: Result<Option<buzz_db::nip_fi_virtual::AllowlistSwitch>, buzz_db::DbError>,
) -> Result<Json<Value>, Error> {
    if let Err(buzz_db::DbError::DualControlRequired) = &result {
        return Err(crate::api::commands::dual_control_required());
    }
    response(
        Target {
            community_id: change.community_id,
            expected_host: change.expected_host,
        },
        result.map(|stored| stored.map(|switch| switch.enabled)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_request_cannot_supply_allowlist_entries() {
        let id = Uuid::from_u128(1);
        let mut request = serde_json::json!({
            "community_id": id,
            "expected_host": "team.example.org",
            "enabled": true,
        });
        let change: Change = serde_json::from_value(request.clone()).unwrap();
        assert!(target_scope(change.community_id, &change.expected_host).is_ok());
        assert!(target_scope(change.community_id, "Team.Example.org").is_err());
        request["keys"] = serde_json::json!([]);
        assert!(serde_json::from_value::<Change>(request).is_err());
    }
}
