//! General operator policy intents and truthful current/historical readback.

use super::*;
use buzz_db::community_auth::{PolicyOutcome, PolicyRecord, PolicyRequest, UpgradeRequest};
use buzz_db::Scope;

const PATH: &str = "/operator/communities/nip-fi-policy";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation_id: Uuid,
    community_id: Uuid,
    expected_host: String,
    actor_pubkey: String,
    expected_owner_pubkey: String,
    #[serde(default)]
    expected_issuer: Option<String>,
    requires_nip_fi: bool,
    expected_policy_generation: i64,
    expected_requires_nip_fi: bool,
}

/// Exactly one of an operation receipt or a community/host current-state read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyQuery {
    operation_id: Option<Uuid>,
    community_id: Option<Uuid>,
    expected_host: Option<String>,
}

type Error = (StatusCode, Json<Value>);

fn invalid() -> Error {
    coded_api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        "invalid policy request",
    )
}

fn unavailable(error: buzz_db::DbError) -> Error {
    if matches!(error, buzz_db::DbError::DualControlRequired) {
        return crate::api::commands::dual_control_required();
    }
    tracing::warn!(%error, "community auth policy unavailable");
    coded_api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "authorization_unavailable",
        "authorization unavailable",
    )
}

fn mode_fields(state: &AppState, id: uuid::Uuid, required: Option<bool>) -> Value {
    let mode = state.config.nip_fi.mode;
    let name = crate::nip_fi_config::mode_name(mode);
    serde_json::json!({
        "mode": name,
        "effective_required": required
            .map(|r| state.config.nip_fi.effective_mode(id, r).restricts()),
    })
}

fn response(state: &AppState, mut record: PolicyRecord) -> Json<Value> {
    // Supersession is history, not a trust failure. Disable needs no issuer.
    if record.acceptance.state == "pending"
        && upgrade_configured_trust(
            state,
            &record.acceptance.expected_host,
            &record.acceptance.expected_issuer,
        )
        .is_err()
    {
        record.acceptance.state = "unavailable".into();
    }
    let fields = mode_fields(
        state,
        record.acceptance.community_id,
        record.current_requires_nip_fi,
    );
    Json(serde_json::json!({
        "receipt": record,
        "mode": fields["mode"],
        "effective_required": fields["effective_required"],
    }))
}

/// Atomically accept an owner-authorized stored requirement with CAS and replay.
pub async fn set_community_nip_fi_policy(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, Error> {
    let operator =
        authorize_operator_request(&state, &slot, &headers, "POST", PATH, None, Some(&body))
            .await?;
    crate::api::commands::require_single(&state, crate::api::commands::Action::NipFiPolicy).await?;
    let (intent, preflight) = prepare(&state, &body, operator.to_hex())?;
    let outcome = state
        .db
        .set_community_nip_fi_policy(scope(&intent), &intent, preflight)
        .await
        .map_err(unavailable)?;
    if matches!(outcome, PolicyOutcome::Accepted(_)) {
        after_commit(
            &state,
            intent.tuple.community_id,
            &intent.tuple.expected_host,
        );
    }
    accepted(&state, outcome).map(Json)
}

/// After an accepted policy commits: drop the host's cached policy so the
/// next fill reads it. Harmless to repeat.
pub(crate) fn after_commit(state: &AppState, community_id: Uuid, host: &str) {
    state.invalidate_community_host(&TenantContext::resolved(
        CommunityId::from_uuid(community_id),
        host,
    ));
}

/// The `nip_fi_policy` command: the route's body as `intent`, applied on
/// `completion`'s transaction for the proposing `operator`, who keeps the operation's readback.
pub(crate) async fn execute_command(
    state: &AppState,
    completion: &mut buzz_db::operator_commands::CommandCompletion,
    intent: &Value,
    operator: String,
) -> Result<Value, Error> {
    let body = serde_json::to_vec(intent).map_err(|_| invalid())?;
    let (intent, preflight) = prepare(state, &body, operator)?;
    let outcome = state
        .db
        .set_community_nip_fi_policy_in_transaction(
            &mut completion.tx,
            scope(&intent),
            &intent,
            preflight,
        )
        .await
        .map_err(unavailable)?;
    accepted(state, outcome)
}

/// The live readback of an executed `nip_fi_policy` command's operation, in
/// the `?operation_id=` read's shape: current generation, requirement and
/// mode, unlike the receipt saved at acceptance. `None` when unreadable.
pub(crate) async fn live_readback(
    state: &AppState,
    intent: &Value,
    operator: &str,
) -> Option<Value> {
    let operation = intent["operation_id"].as_str()?.parse::<Uuid>().ok()?;
    match state
        .db
        .community_auth_policy_status(Scope::Fleet, operation, operator)
        .await
    {
        Ok(record) => record.map(|record| response(state, record).0),
        Err(error) => {
            tracing::warn!(%error, "nip-fi policy live readback unavailable");
            None
        }
    }
}

/// The `nip_fi_policy` command's community and host, from its intent.
pub(crate) fn command_target(intent: &Value) -> Option<(Uuid, String)> {
    let request: Request = serde_json::from_value(intent.clone()).ok()?;
    Some((request.community_id, request.expected_host))
}

fn scope(intent: &PolicyRequest) -> Scope {
    Scope::Home(CommunityId::from_uuid(intent.tuple.community_id))
}

/// Validate a policy request body and its configured-trust preflight.
fn prepare(
    state: &AppState,
    body: &[u8],
    operator: String,
) -> Result<(PolicyRequest, Result<(), &'static str>), Error> {
    let request: Request = serde_json::from_slice(body).map_err(|_| invalid())?;
    let host = normalize_candidate_host(&request.expected_host).map_err(|_| invalid())?;
    if request.operation_id.is_nil()
        || request.community_id.is_nil()
        || request.expected_policy_generation < 0
        || host != request.expected_host
        || (request.requires_nip_fi
            && request
                .expected_issuer
                .as_ref()
                .is_none_or(|s| s.is_empty()))
        || (!request.requires_nip_fi && request.expected_issuer.is_some())
    {
        return Err(invalid());
    }
    let tuple = UpgradeRequest {
        operation_id: request.operation_id,
        community_id: request.community_id,
        expected_host: host,
        actor_pubkey: validate_pubkey_hex(&request.actor_pubkey).ok_or_else(invalid)?,
        expected_owner_pubkey: validate_pubkey_hex(&request.expected_owner_pubkey)
            .ok_or_else(invalid)?,
        expected_issuer: request.expected_issuer.unwrap_or_default(),
        operator_pubkey: operator,
    };
    let preflight = if !state.config.nip_fi_changes {
        Err("upgrades_disabled")
    } else if request.requires_nip_fi {
        upgrade_configured_trust(state, &tuple.expected_host, &tuple.expected_issuer)
    } else {
        Ok(())
    };
    Ok((
        PolicyRequest {
            tuple,
            requires_nip_fi: request.requires_nip_fi,
            expected_policy_generation: request.expected_policy_generation,
            expected_requires_nip_fi: request.expected_requires_nip_fi,
        },
        preflight,
    ))
}

/// The answer for `outcome`: the receipt body, or its refusal.
fn accepted(state: &AppState, outcome: PolicyOutcome) -> Result<Value, Error> {
    match outcome {
        PolicyOutcome::Accepted(record) => Ok(response(state, *record).0),
        PolicyOutcome::Refused(code) => Err(coded_api_error(
            match code {
                "community_not_found" => StatusCode::NOT_FOUND,
                "upgrades_disabled" | "authorization_unavailable" => {
                    StatusCode::SERVICE_UNAVAILABLE
                }
                _ => StatusCode::CONFLICT,
            },
            code,
            code,
        )),
    }
}

/// Read exact current preconditions or the originating operator's operation history.
pub async fn community_nip_fi_policy_status(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    Query(query): Query<PolicyQuery>,
) -> Result<Json<Value>, Error> {
    let operator = authorize_service_capable_request(
        &state,
        &slot,
        &headers,
        "GET",
        PATH,
        raw.as_deref(),
        None,
    )
    .await?;
    match (query.operation_id, query.community_id, query.expected_host) {
        (Some(id), None, None) if !id.is_nil() => {
            let record = state
                .db
                .community_auth_policy_status(Scope::Fleet, id, &operator.to_hex())
                .await
                .map_err(unavailable)?
                .ok_or_else(|| {
                    coded_api_error(
                        StatusCode::NOT_FOUND,
                        "operation_not_found",
                        "operation not found",
                    )
                })?;
            Ok(response(&state, record))
        }
        (None, Some(id), Some(host)) if !id.is_nil() => {
            if normalize_candidate_host(&host).map_err(|_| invalid())? != host {
                return Err(invalid());
            }
            let policy = state
                .db
                .community_auth_policy_for_host(Scope::Fleet, &host)
                .await
                .map_err(unavailable)?
                .filter(|p| p.community_id == id)
                .ok_or_else(|| {
                    coded_api_error(
                        StatusCode::NOT_FOUND,
                        "community_not_found",
                        "community not found",
                    )
                })?;
            let fields = mode_fields(&state, id, Some(policy.requires_nip_fi));
            Ok(Json(serde_json::json!({
                "community_id": id, "expected_host": host,
                "expected_policy_generation": policy.policy_generation,
                "expected_requires_nip_fi": policy.requires_nip_fi,
                "mode": fields["mode"], "effective_required": fields["effective_required"],
            })))
        }
        _ => Err(invalid()),
    }
}
