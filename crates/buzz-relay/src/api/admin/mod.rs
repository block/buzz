//! Private deployment moderation API.
//!
//! Every route is a view (moderation read), act (mutation) or operator
//! route; see [`auth`] for the rule. In `nip98` mode every route
//! needs a signed, rostered staff member. In `disabled` mode every moderation
//! read is served to whoever can reach the relay, and act and operator routes
//! answer 403.

mod agent_tier;
mod auth;
mod backfills;
mod direct;
mod error;
mod migration;
mod reads;

use buzz_db::Scope;
use std::sync::Arc;

use auth::{
    admin_source_str, authorize_read, authorize_write, AdminAccess, AdminRole, AdminSource,
};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, Uri},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, patch, put},
    Json, Router,
};
use chrono::{DateTime, Utc};
use error::ApiError;
use serde::{Deserialize, Serialize};
use tower_http::limit::RequestBodyLimitLayer;
use uuid::Uuid;

pub(crate) fn is_admin_host(state: &crate::state::AppState, headers: &HeaderMap) -> bool {
    auth::is_admin_host(state, headers)
}

/// Canonical admin API origin advertised in the NIP-11 document (see
/// [`auth::admin_api_origin`]). Re-exported so the NIP-11 builder can derive
/// the advertised origin without reaching into the private `auth` module.
pub(crate) use auth::admin_api_origin;
pub(crate) use auth::{
    admin_role_str, is_explicit_relay_operator, is_relay_operator, lookup_admin_principal,
};

/// Build the deployment-admin routes.
///
/// Moderation reads (GET) are served in both auth modes. Mutations and the
/// operator routes require an authenticated `nip98` principal.
pub fn router(state: Arc<crate::state::AppState>) -> Router {
    Router::new()
        .route("/probe", get(probe))
        .route("/reports", get(reports))
        .route("/reports/{id}", get(report_detail))
        .route("/reports/{id}/resolve", axum::routing::post(resolve_report))
        .route("/reports/{id}/reopen", axum::routing::post(reopen_report))
        .route("/reports/{id}/cancel", axum::routing::post(cancel_report))
        .route("/feedback", get(feedback))
        .route("/feedback/{id}", get(feedback_detail))
        .route("/feedback/{id}", patch(update_feedback_status))
        .route(
            "/feedback/{id}/attachments/{sha256}",
            get(feedback_attachment),
        )
        .route("/operators", get(list_operators))
        .route("/operators/{pubkey}", put(upsert_operator))
        .route("/operators/{pubkey}", delete(delete_operator))
        .route("/migration-write-limit", get(migration::get))
        .route("/migration-write-limit", put(migration::put))
        .route("/agents/{pubkey}/rate-tier", get(agent_tier::get))
        .route("/agents/{pubkey}/rate-tier", put(agent_tier::put))
        .route("/backfills", get(backfills::list))
        .route("/backfills/{id}", get(backfills::detail))
        .route(
            "/backfills/{id}/{action}",
            axum::routing::post(backfills::control),
        )
        .route("/communities", get(reads::communities))
        .route("/members/search", get(reads::search_members))
        .route("/members/{pubkey}", get(reads::lookup_member))
        .route("/events/{id}", get(reads::event_preview))
        .route("/members/restrictions", get(list_member_restrictions))
        .route("/members/{pubkey}/ban", delete(unban_member))
        .route("/members/{pubkey}/timeout", delete(untimeout_member))
        .route("/members/{pubkey}/ban", axum::routing::post(direct::ban))
        .route(
            "/members/{pubkey}/timeout",
            axum::routing::post(direct::timeout),
        )
        .route(
            "/events/{id}/delete",
            axum::routing::post(direct::delete_event),
        )
        .layer(middleware::from_fn(security_headers))
        // Mutation routes carry a JSON body (max ~4 KB); read-only routes have no body.
        .layer(RequestBodyLimitLayer::new(4096))
        .with_state(state)
}

async fn security_headers(request: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    response
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReportQuery {
    community_id: Option<Uuid>,
    status: Option<String>,
    /// Visibility escape hatch. Absent (or any value other than `all`) selects
    /// the escalated-only backstop default when no explicit `status` is given;
    /// `scope=all` restores full visibility across every status for
    /// platform-safety/legal review. Ignored when `status` is set explicitly.
    scope: Option<String>,
    report_type: Option<String>,
    target_kind: Option<String>,
    before: Option<DateTime<Utc>>,
    after: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

/// A page size: `default` when absent, otherwise 1 to `max`, else 400
/// `invalid_limit`.
fn limit(value: Option<i64>, default: i64, max: i64) -> Result<i64, ApiError> {
    match value.unwrap_or(default) {
        value if (1..=max).contains(&value) => Ok(value),
        _ => Err(ApiError::bad_request(
            "invalid_limit",
            &format!("limit must be between 1 and {max}"),
        )),
    }
}

fn validate(value: Option<&str>, allowed: &[&str], code: &'static str) -> Result<(), ApiError> {
    if value.is_some_and(|value| !allowed.contains(&value)) {
        Err(ApiError::bad_request(code, "filter is invalid"))
    } else {
        Ok(())
    }
}

/// Probe response — allows older clients to discover the auth mode, role, and
/// available capabilities before rendering the console UI. Newer ones ask the
/// community relay (NIP-SR); see `docs/deprecations.md`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProbeResponse {
    /// `"ok"`
    status: &'static str,
    /// Auth mode: `"nip98"` | `"disabled"`.
    auth_mode: &'static str,
    /// Role of the authenticated principal (`"operator"` | `"moderator"`),
    /// or `null` in disabled mode (no named principal).
    role: Option<&'static str>,
    /// How the role was established (`"config"` | `"owner_fallback"` | `"db"`),
    /// or `null` when role is null.
    source: Option<&'static str>,
    /// Whether mutation (report-action) endpoints are available.
    can_act: bool,
    /// Whether staffing endpoints (/operators) are available.
    can_staff: bool,
}

async fn probe(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Result<Json<ProbeResponse>, ApiError> {
    // Refused callers count too: they would also notice the route going away.
    crate::metrics::record_deprecated_request(crate::metrics::DeprecatedEndpoint::AdminProbe);
    let (auth_mode, role, source, can_act, can_staff) =
        match authorize_read(&state, &slot, &headers, &method, &uri).await? {
            AdminAccess::NetworkTrusted => ("disabled", None, None, false, false),
            AdminAccess::Staff(p) => {
                let can_staff = p.role == AdminRole::Operator;
                (
                    "nip98",
                    Some(admin_role_str(p.role)),
                    Some(admin_source_str(&p.source)),
                    true, // both Operator and Moderator can act
                    can_staff,
                )
            }
        };

    Ok(Json(ProbeResponse {
        status: "ok",
        auth_mode,
        role,
        source,
        can_act,
        can_staff,
    }))
}

async fn reports(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<ReportQuery>,
) -> Result<Json<Vec<buzz_db::admin_moderation::AdminReport>>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;
    validate(
        query.status.as_deref(),
        REPORT_STATUS_ALLOWLIST,
        "invalid_status",
    )?;
    validate(query.scope.as_deref(), &["all"], "invalid_scope")?;
    validate(
        query.target_kind.as_deref(),
        &["event", "pubkey", "blob"],
        "invalid_target_kind",
    )?;
    // Escalated-by-default backstop (VISION_MODERATION): with no explicit
    // `status`, the operator queue shows the escalation backstop only. Full
    // visibility across every status stays available for platform-safety/legal
    // review via `scope=all`; an explicit `status=` filter is honored as-is.
    let effective_status = match (query.status.as_deref(), query.scope.as_deref()) {
        (Some(status), _) => Some(status),
        (None, Some("all")) => None,
        (None, _) => Some("escalated"),
    };
    let items = state
        .db
        .admin_list_reports(
            Scope::Fleet,
            query.community_id,
            effective_status,
            query.report_type.as_deref(),
            query.target_kind.as_deref(),
            query.after,
            query.before,
            None,
            limit(query.limit, 50, 200)?,
        )
        .await?;
    Ok(Json(items))
}

async fn report_detail(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<buzz_db::admin_moderation::AdminReportDetail>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;
    state
        .db
        .admin_get_report(Scope::Fleet, id)
        .await?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedbackSummary {
    id: Uuid,
    /// `None` once the source community has been purged (provenance severed).
    community_id: Option<Uuid>,
    /// `None` when `community_id` is severed — feedback retained without origin.
    community_host: Option<String>,
    submitter_pubkey: String,
    category: Option<String>,
    body_summary: String,
    /// Operator-managed lifecycle status: `"new"` | `"reviewed"` | `"archived"`.
    status: String,
    received_at: DateTime<Utc>,
}

async fn feedback(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Result<Json<Vec<FeedbackSummary>>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;
    let items = state
        .db
        .admin_list_feedback(Scope::Fleet, 100)
        .await?
        .into_iter()
        .map(|item| {
            let body_summary = summarize_body(&item.body, &item.tags);
            FeedbackSummary {
                id: item.id,
                community_id: item.community_id,
                community_host: item.community_host,
                submitter_pubkey: item.submitter_pubkey,
                category: item.category,
                body_summary,
                status: item.status,
                received_at: item.received_at,
            }
        })
        .collect();
    Ok(Json(items))
}

async fn feedback_detail(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<Json<buzz_db::admin_moderation::AdminFeedback>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;
    state
        .db
        .admin_get_feedback(Scope::Fleet, id)
        .await?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn feedback_attachment(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Path((id, sha256)): Path<(Uuid, String)>,
) -> Result<Response, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;
    // The request's access line carries the attachment read.
    let served = serve_feedback_attachment_checked(&state, &headers, id, &sha256).await;
    if let Ok((_, community_id)) = &served {
        slot.in_community(*community_id);
        slot.detail(crate::access::Detail {
            feedback_id: Some(id),
            attachment_sha256: Some(sha256),
            ..Default::default()
        });
    }
    served.map(|(response, _)| response)
}

/// The attachment `sha256` of feedback `id`, and the community it was read from.
async fn serve_feedback_attachment_checked(
    state: &crate::state::AppState,
    headers: &HeaderMap,
    id: Uuid,
    sha256: &str,
) -> Result<(Response, buzz_core::tenant::CommunityId), ApiError> {
    if !is_sha256(sha256) {
        return Err(ApiError::not_found());
    }

    let feedback = state
        .db
        .admin_get_feedback(Scope::Fleet, id)
        .await?
        .ok_or_else(ApiError::not_found)?;

    // A severed feedback row (source community purged, community_id NULL) has no
    // tenant to bind and no tenant-scoped media to serve — its attachment bytes
    // were purged with the community. Fail closed to 404.
    let (Some(community_host), Some(community_id)) =
        (feedback.community_host.as_deref(), feedback.community_id)
    else {
        return Err(ApiError::not_found());
    };

    if !feedback_references_hash(&feedback.tags, community_host, sha256) {
        return Err(ApiError::not_found());
    }

    // Resolve the tenant from server-owned feedback provenance, then assert the
    // resolved row still agrees with the feedback FK. Client input never names
    // a community, host, object key, extension, or upstream URL.
    let tenant = crate::tenant::bind_community(state, community_host)
        .await
        .map_err(|_| ApiError::not_found())?;
    if tenant.community().as_uuid() != &community_id {
        tracing::warn!(
            feedback_id = %feedback.id,
            feedback_community_id = %community_id,
            resolved_community_id = %tenant.community(),
            "admin feedback attachment tenant provenance mismatch"
        );
        return Err(ApiError::not_found());
    }

    let response = crate::api::media::serve_feedback_attachment(state, &tenant, sha256, headers)
        .await
        .map_err(|error| match error {
            buzz_media::MediaError::NotFound => ApiError::not_found(),
            _ => ApiError::internal(),
        })?;
    Ok((response, tenant.community()))
}

// ── Phase 2: Report resolution ────────────────────────────────────────────────

/// Request body for POST /reports/{id}/resolve.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveReportBody {
    /// Action to take: delete | kick | ban | timeout | dismiss | escalate.
    action: String,
    /// Client-generated idempotency key. Required for enforcement actions.
    request_id: Option<Uuid>,
    /// Seconds until timeout expiry. Required for `timeout`, rejected otherwise.
    expiration_secs: Option<u64>,
    /// Operator-authored **public** reason. THIS TEXT IS PUBLIC: it is
    /// broadcast verbatim to the channel as the removal tombstone's public
    /// reason AND sent verbatim to the affected user in a moderation DM. It is
    /// NOT sanitized, redacted, or mapped. Do not put private, internal, or
    /// report-derived context here — only text safe for the room and the
    /// actioned user to read.
    reason: Option<String>,
}

/// Upper bound on a `timeout` action's `expiration_secs` (365 days). Anything
/// larger is rejected 4xx rather than clamped: an unbounded future expiry is a
/// client error, and the cap keeps `Utc::now() + Duration` well clear of the
/// chrono/`i64` overflow range so the computation can never panic.
const MAX_TIMEOUT_SECS: u64 = 365 * 24 * 60 * 60;

/// Allowed explicit `status=` values for the `list_reports` endpoint.
/// Mutation: remove "processing" here → `report_status_accepts_processing` goes RED.
const REPORT_STATUS_ALLOWLIST: &[&str] =
    &["open", "processing", "resolved", "dismissed", "escalated"];

/// Convert an attacker-controlled `expiration_secs` into a future timeout
/// instant, rejecting zero, the over-cap range, and any value that would
/// overflow the timestamp arithmetic. Never panics; never yields a past instant.
fn compute_timeout_until(secs: u64) -> Result<DateTime<Utc>, ApiError> {
    if secs == 0 {
        return Err(ApiError::bad_request(
            "invalid_expiration",
            "expirationSecs must be greater than zero",
        ));
    }
    if secs > MAX_TIMEOUT_SECS {
        return Err(ApiError::bad_request(
            "invalid_expiration",
            "expirationSecs exceeds the maximum timeout (365 days)",
        ));
    }
    // secs is now in 1..=MAX_TIMEOUT_SECS, which fits i64 and stays far from the
    // Duration/DateTime overflow edge, but keep the arithmetic checked so the
    // guarantee is structural rather than relying on the cap alone.
    let duration = chrono::Duration::try_seconds(secs as i64)
        .ok_or_else(|| ApiError::bad_request("invalid_expiration", "invalid expirationSecs"))?;
    Utc::now()
        .checked_add_signed(duration)
        .ok_or_else(|| ApiError::bad_request("invalid_expiration", "invalid expirationSecs"))
}

/// POST /reports/{id}/resolve
///
/// Requires nip98 auth. Both Operator and Moderator may act.
///
/// - dismiss/escalate: decision-only (no enforcement), runs in-transaction.
/// - delete/kick/ban/timeout: server-side enforcement state machine.
async fn resolve_report(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(report_id): Path<Uuid>,
    body_bytes: Bytes,
) -> Result<axum::http::Response<axum::body::Body>, ApiError> {
    use crate::handlers::report_resolution::{
        enforcement_audit_action, http_validate_and_derive_status, resolve_report_decision_only,
        resolve_report_with_enforcement, ResolutionError,
    };

    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .act(&slot)?;

    let body: ResolveReportBody = serde_json::from_slice(&body_bytes)
        .map_err(|_e| ApiError::bad_request("invalid_body", "invalid JSON body"))?;

    // Validate action name.
    let valid_actions = ["delete", "kick", "ban", "timeout", "dismiss", "escalate"];
    if !valid_actions.contains(&body.action.as_str()) {
        return Err(ApiError::bad_request("invalid_action", "unknown action"));
    }

    // Load report globally to derive target provenance. Enforcement needs the
    // real target author, so this read is unfiltered and never returned.
    let report_detail = state
        .db
        .admin_get_report_for_enforcement(Scope::Fleet, report_id)
        .await?
        .ok_or_else(ApiError::not_found)?;

    // Compute timeout_until if needed. `expiration_secs` is attacker-controlled
    // (u64 from the request body): a naive `Utc::now() + Duration::seconds(secs
    // as i64)` panics on large magnitudes (Duration::seconds / the add both
    // panic near i64::MAX) and a wrapped-negative cast would mint a *past*
    // expiry that still passes `is_some()`. Bound it explicitly: reject zero,
    // reject above MAX_TIMEOUT_SECS, and use checked arithmetic so no input can
    // panic or produce a non-future expiry.
    let timeout_until: Option<DateTime<Utc>> = match body.expiration_secs {
        None => None,
        Some(secs) => Some(compute_timeout_until(secs)?),
    };

    // Validate action/target matrix and derive HTTP terminal status.
    let _derived_status = http_validate_and_derive_status(
        &body.action,
        &report_detail.report.target_kind,
        report_detail.report.channel_id,
        timeout_until,
    )
    .map_err(|msg| ApiError::bad_request("invalid_action_for_target", &msg))?;

    let actor_pubkey: Vec<u8> = principal.pubkey.to_vec();
    let actor_role_str = admin_role_str(principal.role);
    let actor_authority = match principal.role {
        AdminRole::Operator => "relay_operator",
        AdminRole::Moderator => "relay_moderator",
    };

    // Bind tenant from server-owned report provenance (never from client input).
    let tenant = crate::tenant::bind_community(&*state, &report_detail.report.community_host)
        .await
        .map_err(|_| ApiError::internal())?;

    match body.action.as_str() {
        "dismiss" | "escalate" => {
            // Decision-only: CAS open→terminal + audit row in one transaction.
            let audit_action = enforcement_audit_action(&body.action);
            let terminal_status = if body.action == "escalate" {
                "escalated"
            } else {
                "dismissed"
            };

            // Derive target fields from the report row.
            let (target_pubkey_bytes, target_event_id_bytes) = decode_report_target_hex(
                &report_detail.report.target_kind,
                &report_detail.report.target,
            )
            .map_err(|_| ApiError::internal())?;

            let reporter_bytes = hex::decode(&report_detail.report.reporter_pubkey)
                .map_err(|_| ApiError::internal())?;

            resolve_report_decision_only(
                &state,
                &tenant,
                report_id,
                terminal_status,
                audit_action,
                &actor_pubkey,
                actor_authority,
                target_pubkey_bytes.as_deref(),
                target_event_id_bytes.as_deref(),
                report_detail.report.channel_id,
                body.reason.as_deref(),
                &reporter_bytes,
            )
            .await
            .map_err(|e| match e {
                ResolutionError::NotFound => ApiError::not_found(),
                ResolutionError::NotOpen(status) => {
                    ApiError::conflict(&format!("report is not open (current status: {status})"))
                }
                ResolutionError::InvalidAction(msg) => {
                    ApiError::bad_request("invalid_action", &msg)
                }
                _ => ApiError::internal(),
            })?;

            Ok(axum::http::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "status": terminal_status,
                        "activeAction": serde_json::Value::Null,
                    })
                    .to_string(),
                ))
                .unwrap())
        }
        _ => {
            // Enforcement actions require a request_id.
            let request_id = body.request_id.ok_or_else(|| {
                ApiError::bad_request(
                    "missing_request_id",
                    "requestId is required for enforcement actions",
                )
            })?;

            // D2: ban/timeout/kick never target staff. Checked only when the
            // action is first accepted; a retry of an accepted action replays.
            if matches!(body.action.as_str(), "ban" | "timeout" | "kick")
                && state
                    .db
                    .get_action_by_request(Scope::Home(tenant.community()), report_id, request_id)
                    .await?
                    .is_none()
            {
                let (target, _) =
                    crate::handlers::report_resolution::derive_enforcement_target_pub(
                        &report_detail,
                    )
                    .map_err(|_| ApiError::internal())?;
                if let Some(target) = target {
                    direct::refuse_staff_target(&state, &target).await?;
                }
            }

            resolve_report_with_enforcement(
                &state,
                &tenant,
                &report_detail,
                &body.action,
                body.reason.as_deref(),
                timeout_until,
                request_id,
                &actor_pubkey,
                actor_role_str,
                actor_authority,
            )
            .await
            .map_err(|e| match e {
                ResolutionError::NotFound => ApiError::not_found(),
                ResolutionError::NotOpen(status) => ApiError::conflict(&format!(
                    "report is not open (current status: {status})"
                )),
                ResolutionError::InvalidAction(msg) => ApiError::bad_request("invalid_action", &msg),
                ResolutionError::EnforcementFailed { action_id, error } => {
                    direct::enforcement_failed(action_id, &error)
                }
                ResolutionError::Internal(msg) => {
                    tracing::error!(report_id = %report_id, error = %msg, "resolve_report internal error");
                    ApiError::internal()
                }
            })?;

            // Re-read the report so the resolve response carries the same
            // `status` + `activeAction` shape a later GET /reports/{id} returns —
            // single source of truth for the enforcement DTO.
            let detail = state
                .db
                .admin_get_report(Scope::Fleet, report_id)
                .await?
                .ok_or_else(ApiError::internal)?;

            Ok(axum::http::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "status": detail.report.status,
                        "activeAction": detail.active_action,
                    })
                    .to_string(),
                ))
                .unwrap())
        }
    }
}

/// Request body for POST /reports/{id}/reopen.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReopenReportBody {
    /// Client-generated idempotency key. A retry with the same key returns the
    /// same success without re-reopening a report that has since been re-resolved.
    request_id: Uuid,
    /// Optional operator reason, recorded on the reopen audit row.
    reason: Option<String>,
}

/// POST /reports/{id}/reopen
///
/// Requires nip98 auth. Both Operator and Moderator may act.
///
/// Returns a terminal report (`resolved | dismissed | escalated`) to `open` and
/// records a durable `reopen` audit row. `409` if the report is not terminal.
async fn reopen_report(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(report_id): Path<Uuid>,
    body_bytes: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    use buzz_db::relay_admin_actions::ReopenResult;

    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .act(&slot)?;

    let body: ReopenReportBody = serde_json::from_slice(&body_bytes)
        .map_err(|_| ApiError::bad_request("invalid_body", "invalid JSON body"))?;

    // Load report globally to derive tenant provenance.
    let report_detail = state
        .db
        .admin_get_report(Scope::Fleet, report_id)
        .await?
        .ok_or_else(ApiError::not_found)?;

    // Bind tenant from server-owned report provenance (never from client input).
    let tenant = crate::tenant::bind_community(&*state, &report_detail.report.community_host)
        .await
        .map_err(|_| ApiError::internal())?;

    let actor_pubkey: Vec<u8> = principal.pubkey.to_vec();
    let actor_role_str = admin_role_str(principal.role);

    let result = state
        .db
        .reopen_report(
            Scope::Home(tenant.community()),
            report_id,
            body.request_id,
            &actor_pubkey,
            actor_role_str,
            body.reason.as_deref(),
        )
        .await?;

    match result {
        // AlreadyReopened returns the same success as the original reopen: the
        // request_id identifies the reopen outcome, not a fresh status read.
        ReopenResult::Reopened | ReopenResult::AlreadyReopened => {
            Ok(Json(serde_json::json!({"status": "open"})))
        }
        ReopenResult::NotReopenable(status) => Err(ApiError::conflict(&format!(
            "report is not reopenable (current status: {status})"
        ))),
        ReopenResult::NotFound => Err(ApiError::not_found()),
    }
}

/// Request body for POST /reports/{id}/cancel.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CancelReportBody {
    /// The failed action to cancel — the `activeAction.id` the client observed.
    /// Fences the cancel to exactly that action: a mismatch (already cancelled,
    /// superseded by a newer claim, or past the mutation point) resolves to 409.
    action_id: Uuid,
}

/// POST /reports/{id}/cancel
///
/// Requires nip98 auth. Both Operator and Moderator may act.
///
/// Cancels a pre-mutation `failed` enforcement action, returning the report to
/// `open`. Cancel is the only recovery path for a failed action (no composed
/// client-side retry). `409` if the action is not cancellable — treat as
/// "refresh detail" (someone else likely cancelled or the action advanced).
///
/// The response embeds the just-cancelled action DTO: this is the last look at
/// that record, since a subsequent detail read (report back to `open`) serves
/// `activeAction: null`.
async fn cancel_report(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(report_id): Path<Uuid>,
    body_bytes: Bytes,
) -> Result<axum::http::Response<axum::body::Body>, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .act(&slot)?;

    let body: CancelReportBody = serde_json::from_slice(&body_bytes)
        .map_err(|_| ApiError::bad_request("invalid_body", "invalid JSON body"))?;

    // Load report globally to derive tenant provenance.
    let report_detail = state
        .db
        .admin_get_report(Scope::Fleet, report_id)
        .await?
        .ok_or_else(ApiError::not_found)?;

    // Bind tenant from server-owned report provenance (never from client input).
    let tenant = crate::tenant::bind_community(&*state, &report_detail.report.community_host)
        .await
        .map_err(|_| ApiError::internal())?;

    let cancelled = state
        .db
        .cancel_admin_action(
            Scope::Home(tenant.community()),
            body.action_id,
            report_id,
            &principal.pubkey,
        )
        .await?;

    if !cancelled {
        return Err(ApiError::conflict(
            "action is not cancellable (already cancelled, superseded, or past the mutation point)",
        ));
    }

    // Re-read the just-cancelled action for the last-look DTO. The report is now
    // `open`, so a detail read serves activeAction: null — this response is the
    // only place the cancelled record surfaces.
    let record = state
        .db
        .get_admin_action(Scope::Fleet, body.action_id)
        .await?
        .ok_or_else(ApiError::internal)?;
    let dto = buzz_db::admin_moderation::AdminActionDto::from_record(&record);

    Ok(axum::http::Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            serde_json::json!({
                "status": "open",
                "activeAction": dto,
            })
            .to_string(),
        ))
        .unwrap())
}

/// PATCH /feedback/{id}
///
/// Update product_feedback status. Requires nip98 auth.
async fn update_feedback_status(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    body_bytes: Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .act(&slot)?;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct FeedbackStatusBody {
        status: String,
    }

    let body: FeedbackStatusBody = serde_json::from_slice(&body_bytes)
        .map_err(|_| ApiError::bad_request("invalid_body", "invalid JSON body"))?;

    let allowed = ["new", "reviewed", "archived"];
    if !allowed.contains(&body.status.as_str()) {
        return Err(ApiError::bad_request(
            "invalid_status",
            "status must be new|reviewed|archived",
        ));
    }

    let updated = state
        .db
        .update_feedback_status(Scope::Fleet, id, &body.status)
        .await?;
    if !updated {
        return Err(ApiError::not_found());
    }

    Ok(Json(serde_json::json!({"status": body.status})))
}

// ── Phase 2: Staffing endpoints ───────────────────────────────────────────────

/// Effective principal entry returned by GET /operators.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OperatorEntry {
    /// Hex-encoded pubkey.
    pubkey: String,
    /// Effective role: `"operator"` | `"moderator"`.
    effective_role: String,
    /// Sources contributing to this principal's grant.
    sources: Vec<String>,
}

/// GET /operators
///
/// List all effective principals (union of config and DB). Source-aware.
/// Requires nip98 auth + Operator role.
async fn list_operators(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Result<Json<Vec<OperatorEntry>>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri)
        .await?
        .operator(&slot)?;

    let config = state
        .config
        .admin
        .as_ref()
        .ok_or_else(ApiError::not_found)?;
    let _ = config; // admin config present — we already passed auth

    // Build effective principal set.
    let mut entries: Vec<OperatorEntry> = vec![];

    // 1. Config-backed operators (RELAY_OPERATOR_PUBKEYS).
    for hex_key in &state.config.relay_operator_pubkeys {
        entries.push(OperatorEntry {
            pubkey: hex_key.clone(),
            effective_role: "operator".to_string(),
            sources: vec!["config".to_string()],
        });
    }

    // 2. Owner fallback B: implicit operator when RELAY_OPERATOR_PUBKEYS is empty.
    if state.config.relay_operator_pubkeys.is_empty() {
        if let Some(owner_hex) = &state.config.relay_owner_pubkey {
            entries.push(OperatorEntry {
                pubkey: owner_hex.clone(),
                effective_role: "operator".to_string(),
                sources: vec!["owner_fallback".to_string()],
            });
        }
    }

    // 3. DB rows. Config and owner fallback both outrank DB: if a DB row's
    //    pubkey already has an effective entry (config OR owner fallback), add
    //    "db" to its sources rather than creating a duplicate. Matching against
    //    the accumulated entries — not just config — is what folds an owner
    //    whose pubkey also carries a DB row into a single combined-source entry.
    let db_rows = state.db.control_plane().list_relay_operators().await?;
    for row in db_rows {
        let hex = hex::encode(&row.pubkey);
        if let Some(e) = entries.iter_mut().find(|e| e.pubkey == hex) {
            // Higher-ranked grant already present; annotate source, don't demote.
            e.sources.push("db".to_string());
        } else {
            entries.push(OperatorEntry {
                pubkey: hex,
                effective_role: row.role.clone(),
                sources: vec!["db".to_string()],
            });
        }
    }

    Ok(Json(entries))
}

/// Request body for PUT /operators/{pubkey}.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpsertOperatorBody {
    role: String,
}

/// PUT /operators/{pubkey}
///
/// Idempotent upsert of a DB operator/moderator row.
/// Returns 409 if the target pubkey is config-backed (immutable through the API).
/// Requires nip98 auth + Operator role.
async fn upsert_operator(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
    body_bytes: Bytes,
) -> Result<Json<OperatorEntry>, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, Some(&body_bytes))
        .await?
        .operator(&slot)?;

    // Canonicalize the path param once: validate it decodes to 32 bytes, then
    // lowercase it. Config-backed pubkeys are lowercased at parse, so the 409
    // check, the DB write, and the response body must all use the canonical
    // (lowercase) form — otherwise `PUT /operators/{UPPERCASE}` of a
    // config-backed key would skip the 409 and write a shadow row for the same
    // 32 bytes.
    let target_bytes = decode_hex_pubkey(&pubkey_hex)?;
    let canonical_hex = pubkey_hex.to_ascii_lowercase();

    // Reject if config-backed (immutable through the API).
    if is_config_backed_pubkey(&state.config, &canonical_hex) {
        return Err(ApiError::conflict(
            "pubkey is backed by config (RELAY_OPERATOR_PUBKEYS or owner fallback) — immutable through the API",
        ));
    }

    let body: UpsertOperatorBody = serde_json::from_slice(&body_bytes)
        .map_err(|_| ApiError::bad_request("invalid_body", "invalid JSON body"))?;

    if !["operator", "moderator"].contains(&body.role.as_str()) {
        return Err(ApiError::bad_request(
            "invalid_role",
            "role must be operator|moderator",
        ));
    }

    state
        .db
        .control_plane()
        .upsert_relay_operator(
            &target_bytes,
            &body.role,
            &principal.pubkey,
            config_operator_exists(&state.config),
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::LastOperator => ApiError::conflict(
                "operation would remove the last relay operator — add a replacement operator first",
            ),
            _ => ApiError::internal(),
        })?;

    // Build the entry from what was just written, in the same shape
    // `list_operators` returns (the desktop `AdminOperatorDto`). The 409 guard
    // above excludes config-backed keys, so the effective grant is exactly the
    // DB row: `body.role` from source `db`. Re-reading the roster here would let
    // a concurrent DELETE turn a committed write into a 403.
    Ok(Json(OperatorEntry {
        pubkey: canonical_hex,
        effective_role: body.role,
        sources: vec![admin_source_str(&AdminSource::Db).to_string()],
    }))
}

/// DELETE /operators/{pubkey}
///
/// Remove a DB operator/moderator row.
/// Returns 409 if the target pubkey is config-backed.
/// Requires nip98 auth + Operator role.
async fn delete_operator(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, None)
        .await?
        .operator(&slot)?;

    // Canonicalize the path param once (validate + lowercase) so the 409 check
    // and the DB delete use the same form config-backed pubkeys are stored in;
    // see upsert_operator for the uppercase-bypass this closes.
    let target_bytes = decode_hex_pubkey(&pubkey_hex)?;
    let canonical_hex = pubkey_hex.to_ascii_lowercase();

    // Reject if config-backed.
    if is_config_backed_pubkey(&state.config, &canonical_hex) {
        return Err(ApiError::conflict(
            "pubkey is backed by config (RELAY_OPERATOR_PUBKEYS or owner fallback) — immutable through the API",
        ));
    }

    let removed = state
        .db
        .control_plane()
        .remove_relay_operator(
            &target_bytes,
            &principal.pubkey,
            config_operator_exists(&state.config),
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::LastOperator => ApiError::conflict(
                "operation would remove the last relay operator — add a replacement operator first",
            ),
            _ => ApiError::internal(),
        })?;
    if !removed {
        return Err(ApiError::not_found());
    }

    Ok(Json(serde_json::json!({"deleted": canonical_hex})))
}

// ── Member restriction routes ─────────────────────────────────────────────────

/// JSON response shape for one restriction record.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberRestrictionRecord {
    /// Target member pubkey as lowercase hex.
    pubkey: String,
    /// Whether the member is currently banned.
    banned: bool,
    /// Ban expiry timestamp; `null` while `banned` ⇒ permanent.
    ban_expires_at: Option<DateTime<Utc>>,
    /// Moderator-supplied ban reason (private to the admin plane).
    ban_reason: Option<String>,
    /// Write-block until this timestamp; `null` or past ⇒ not timed out.
    muted_until: Option<DateTime<Utc>>,
    /// Moderator-supplied timeout reason (private to the admin plane).
    mute_reason: Option<String>,
    /// Last-acting moderator pubkey as lowercase hex.
    actor_pubkey: String,
    /// Last modification time.
    updated_at: DateTime<Utc>,
}

impl From<buzz_db::moderation::BanRecord> for MemberRestrictionRecord {
    fn from(r: buzz_db::moderation::BanRecord) -> Self {
        Self {
            pubkey: hex::encode(&r.pubkey),
            banned: r.banned,
            ban_expires_at: r.ban_expires_at,
            ban_reason: r.ban_reason,
            muted_until: r.muted_until,
            mute_reason: r.mute_reason,
            actor_pubkey: hex::encode(&r.actor_pubkey),
            updated_at: r.updated_at,
        }
    }
}

/// Paginated response for `GET /members/restrictions`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RestrictionsPage {
    /// Restriction records for this page, newest first.
    items: Vec<MemberRestrictionRecord>,
    /// Opaque cursor for the next page, or `null` when the returned page is
    /// smaller than `limit` (i.e., all rows have been delivered). An exactly
    /// full final page emits a non-null cursor; the subsequent request returns
    /// an empty page with `null`.
    ///
    /// Encoding: `base64url(updated_at_micros_decimal + "_" + pubkey_hex)`.
    /// Treat as opaque — the format may change across releases.
    next_cursor: Option<String>,
}

/// Encode a keyset cursor as a base64url-safe opaque token.
///
/// Format: `{updated_at_micros}_{pubkey_hex}` encoded with URL_SAFE_NO_PAD.
fn encode_cursor(updated_at: DateTime<Utc>, pubkey: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let payload = format!("{}_{}", updated_at.timestamp_micros(), hex::encode(pubkey));
    URL_SAFE_NO_PAD.encode(payload.as_bytes())
}

/// Decode an opaque cursor token back to `(updated_at, pubkey_bytes)`.
fn decode_cursor(token: &str) -> Result<(DateTime<Utc>, Vec<u8>), ApiError> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let bytes = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| ApiError::bad_request("invalid_cursor", "cursor is not valid base64url"))?;
    let s = std::str::from_utf8(&bytes)
        .map_err(|_| ApiError::bad_request("invalid_cursor", "cursor is not valid UTF-8"))?;
    let (ts_str, pk_hex) = s
        .split_once('_')
        .ok_or_else(|| ApiError::bad_request("invalid_cursor", "cursor format is invalid"))?;
    let micros: i64 = ts_str
        .parse()
        .map_err(|_| ApiError::bad_request("invalid_cursor", "cursor timestamp is invalid"))?;
    let dt = DateTime::from_timestamp_micros(micros)
        .ok_or_else(|| ApiError::bad_request("invalid_cursor", "cursor timestamp out of range"))?;
    let pubkey = hex::decode(pk_hex)
        .map_err(|_| ApiError::bad_request("invalid_cursor", "cursor pubkey is invalid hex"))?;
    if pubkey.len() != 32 {
        return Err(ApiError::bad_request(
            "invalid_cursor",
            "cursor pubkey must be 32 bytes",
        ));
    }
    Ok((dt, pubkey))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommunityQuery {
    community_host: String,
}

/// Resolve a client-supplied community host to its tenant through the same
/// fail-closed binder that scopes live connections. The client's own local
/// community ids are never trusted; an unmapped host is an error, so a wrong
/// target can never masquerade as an empty result.
async fn community_for_host(
    state: &crate::state::AppState,
    host: &str,
) -> Result<buzz_core::CommunityId, ApiError> {
    Ok(tenant_for_host(state, host).await?.community())
}

async fn tenant_for_host(
    state: &crate::state::AppState,
    host: &str,
) -> Result<buzz_core::TenantContext, ApiError> {
    match crate::tenant::bind_community(state, host).await {
        Ok(tenant) => Ok(tenant),
        Err(crate::tenant::BindError::UnmappedHost) => Err(ApiError::bad_request(
            "unknown_community_host",
            "no community is served at this host",
        )),
        Err(crate::tenant::BindError::Lookup(_)) => Err(ApiError::internal()),
    }
}

/// Query params for `GET /members/restrictions`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestrictionsQuery {
    community_host: String,
    /// Maximum number of records to return (1–200, default 200).
    limit: Option<i64>,
    /// Opaque continuation cursor from a prior response's `nextCursor` field.
    cursor: Option<String>,
}

/// GET /members/restrictions?communityHost={host}[&limit={1-200}][&cursor={token}]
///
/// List currently active bans and timeouts for the given community, newest
/// first, with stable keyset pagination.
///
/// **Response shape:** `{ "items": [...], "nextCursor": "<token>"|null }`
///
/// - `limit` — page size, 1–200, default 200. Enforced as a SQL `LIMIT`.
/// - `cursor` — opaque token from a prior page's `nextCursor`. Omit for the
///   first page. Format: base64url of `{updated_at_micros}_{pubkey_hex}`.
///
/// Returns 400 if `communityHost` is absent or served by no community
/// (`unknown_community_host`), `limit` is out of range, or `cursor` is
/// malformed. Returns 401 without a valid admin credential.
async fn list_member_restrictions(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<RestrictionsQuery>,
) -> Result<Json<RestrictionsPage>, ApiError> {
    authorize_read(&state, &slot, &headers, &method, &uri).await?;

    let page_limit = limit(query.limit, 200, 200)?;
    let cursor = query.cursor.as_deref().map(decode_cursor).transpose()?;

    let community = community_for_host(&state, &query.community_host).await?;
    let records = state
        .db
        .list_community_restrictions_page(Scope::Home(community), page_limit, cursor)
        .await?;

    let next_cursor = if records.len() as i64 == page_limit {
        records
            .last()
            .map(|r| encode_cursor(r.updated_at, &r.pubkey))
    } else {
        None
    };

    Ok(Json(RestrictionsPage {
        items: records.into_iter().map(Into::into).collect(),
        next_cursor,
    }))
}

/// DELETE /members/{pubkey}/ban?communityHost={host}
///
/// Lift an active ban for the given member in the given community.
/// Returns 204 on success, 409 if no active ban exists.
/// Requires nip98 auth.
async fn unban_member(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
    Query(query): Query<CommunityQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, None)
        .await?
        .act(&slot)?;

    let target_bytes = decode_hex_pubkey(&pubkey_hex)?;
    let tenant = tenant_for_host(&state, &query.community_host).await?;

    let actor_authority = match principal.role {
        AdminRole::Operator => "relay_operator",
        AdminRole::Moderator => "relay_moderator",
    };

    let lifted = state
        .db
        .unban_community_member_with_audit(
            Scope::Home(tenant.community()),
            &target_bytes,
            &principal.pubkey,
            actor_authority,
        )
        .await?;
    if !lifted {
        return Err(ApiError::conflict("no active ban for this member"));
    }
    state.invalidate_restrictions(&tenant);

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// DELETE /members/{pubkey}/timeout?communityHost={host}
///
/// Clear an active timeout/write-block for the given member in the given
/// community. Returns 204 on success, 409 if no active timeout exists.
/// Requires nip98 auth.
async fn untimeout_member(
    State(state): State<Arc<crate::state::AppState>>,
    slot: crate::access::AccessSlot,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Path(pubkey_hex): Path<String>,
    Query(query): Query<CommunityQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    let principal = authorize_write(&state, &slot, &headers, &method, &uri, None)
        .await?
        .act(&slot)?;

    let target_bytes = decode_hex_pubkey(&pubkey_hex)?;
    let tenant = tenant_for_host(&state, &query.community_host).await?;

    let actor_authority = match principal.role {
        AdminRole::Operator => "relay_operator",
        AdminRole::Moderator => "relay_moderator",
    };

    let lifted = state
        .db
        .untimeout_community_member_with_audit(
            Scope::Home(tenant.community()),
            &target_bytes,
            &principal.pubkey,
            actor_authority,
        )
        .await?;
    if !lifted {
        return Err(ApiError::conflict("no active timeout for this member"));
    }
    state.invalidate_restrictions(&tenant);

    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// Returns true if any config-backed operator is effective — a non-empty
/// `RELAY_OPERATOR_PUBKEYS` (every entry is an operator) or, when that list is
/// empty, an owner-fallback operator. This is the request-time snapshot the
/// last-operator invariant is computed against: while it holds, the DB roster
/// can be emptied freely because config still guarantees an operator.
fn config_operator_exists(config: &crate::config::Config) -> bool {
    !config.relay_operator_pubkeys.is_empty() || config.relay_owner_pubkey.is_some()
}

/// Returns true if the hex pubkey is covered by a config-backed grant
/// (RELAY_OPERATOR_PUBKEYS or owner-fallback B).
fn is_config_backed_pubkey(config: &crate::config::Config, pubkey_hex: &str) -> bool {
    if config
        .relay_operator_pubkeys
        .iter()
        .any(|k| k == pubkey_hex)
    {
        return true;
    }
    // Owner fallback B: only when RELAY_OPERATOR_PUBKEYS is empty.
    if config.relay_operator_pubkeys.is_empty() {
        if let Some(owner) = &config.relay_owner_pubkey {
            if owner == pubkey_hex {
                return true;
            }
        }
    }
    false
}

/// Decode a 64-character hex string into 32 bytes, returning 404 on failure.
fn decode_hex_pubkey(hex_str: &str) -> Result<Vec<u8>, ApiError> {
    if hex_str.len() != 64 {
        return Err(ApiError::not_found());
    }
    hex::decode(hex_str).map_err(|_| ApiError::not_found())
}

/// Decode a hex-encoded report target into (pubkey_bytes, event_id_bytes).
type TargetPairMod = (Option<Vec<u8>>, Option<Vec<u8>>);

fn decode_report_target_hex(target_kind: &str, target_hex: &str) -> Result<TargetPairMod, String> {
    match target_kind {
        "event" => {
            let bytes = hex::decode(target_hex).map_err(|e| e.to_string())?;
            Ok((None, Some(bytes)))
        }
        "pubkey" => {
            let bytes = hex::decode(target_hex).map_err(|e| e.to_string())?;
            Ok((Some(bytes), None))
        }
        "blob" => Ok((None, None)),
        other => Err(format!("unknown target_kind: {other}")),
    }
}

fn feedback_references_hash(tags: &serde_json::Value, community_host: &str, sha256: &str) -> bool {
    tags.as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| tag.as_array())
        .filter(|tag| tag.first().and_then(|value| value.as_str()) == Some("imeta"))
        .any(|tag| {
            let fields = tag
                .iter()
                .skip(1)
                .filter_map(|value| value.as_str()?.split_once(' '))
                .collect::<std::collections::HashMap<_, _>>();
            fields.get("x") == Some(&sha256)
                && fields
                    .get("url")
                    .is_some_and(|url| attachment_url_matches(url, community_host, sha256))
        })
}

fn attachment_url_matches(url: &str, community_host: &str, sha256: &str) -> bool {
    let parsed = if url.starts_with('/') {
        url::Url::parse(&format!("https://{community_host}{url}"))
    } else {
        url::Url::parse(url)
    };
    let Ok(url) = parsed else {
        return false;
    };
    let authority = url.port().map_or_else(
        || url.host_str().unwrap_or_default().to_string(),
        |port| format!("{}:{port}", url.host_str().unwrap_or_default()),
    );
    let Some(media_name) = url.path().strip_prefix("/media/") else {
        return false;
    };
    let Some((url_hash, extension)) = media_name.split_once('.') else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && buzz_core::tenant::normalize_host(&authority)
            == buzz_core::tenant::normalize_host(community_host)
        && url_hash == sha256
        && crate::api::media::is_safe_ext(extension)
        && url.query().is_none()
        && url.fragment().is_none()
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .chars()
            .all(|character| matches!(character, '0'..='9' | 'a'..='f'))
}

fn summarize_body(body: &str, tags: &serde_json::Value) -> String {
    const MAX_CHARS: usize = 240;
    let attachment_urls = tags
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| tag.as_array())
        .filter(|tag| tag.first().and_then(|value| value.as_str()) == Some("imeta"))
        .flat_map(|tag| tag.iter().skip(1))
        .filter_map(|value| value.as_str()?.strip_prefix("url "))
        .collect::<std::collections::HashSet<_>>();
    let body = body
        .lines()
        .filter(|line| {
            let line = line.trim();
            let url = line
                .strip_suffix(')')
                .and_then(|line| line.rsplit_once("]("))
                .and_then(|(label, url)| {
                    (label.starts_with('[') || label.starts_with("![")).then_some(url)
                });
            url.is_none_or(|url| !attachment_urls.contains(url))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut chars = body.trim().chars();
    let mut summary = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use auth::ADMIN_API_PREFIX;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use buzz_db::Scope;
    use sqlx::Row as _;
    use tower::ServiceExt;
    use uuid::Uuid;

    fn database_url() -> String {
        std::env::var("BUZZ_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string() // sadscan:disable np.postgres.1 -- local test-only credentials
        })
    }

    /// Deterministic operator keypair for the default authorized test state.
    /// Rostered as a config operator in `test_state()` so `authorized()` can
    /// mint NIP-98 credentials that resolve to an Operator principal without a
    /// DB lookup.
    pub(super) fn test_operator_keys() -> nostr::Keys {
        nostr::Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
            .expect("valid test secret key")
    }

    /// The default authorized state: NIP-98 mode with `test_operator_keys()`
    /// rostered as a config operator, so both reads and mutations resolve an
    /// Operator principal. The `AlwaysFreshReplayGuard` (via `nip98_state`)
    /// lets repeated signed requests in a single test avoid tripping replay
    /// protection.
    async fn test_state() -> Arc<crate::state::AppState> {
        nip98_state(vec![test_operator_keys().public_key().to_hex()]).await
    }

    pub(super) async fn disabled_mode_state() -> Arc<crate::state::AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Disabled,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        Arc::new(state)
    }

    const HASH: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

    /// The GET (read) routes the admin API mounts. Each must reject a missing
    /// or wrong credential before any database access. Mutation and staffing
    /// routes carry their own focused credential tests (403/401 matrices and the
    /// nip98 acceptance tests), so this list is deliberately read-only.
    fn read_routes() -> Vec<String> {
        let id = Uuid::nil();
        vec![
            "/reports".to_string(),
            format!("/reports/{id}"),
            "/feedback".to_string(),
            format!("/feedback/{id}"),
            format!("/feedback/{id}/attachments/{HASH}"),
            "/communities".to_string(),
            "/members/search?communityHost=a.example&q=a".to_string(),
            format!("/members/{HASH}?communityHost=a.example"),
            format!("/events/{HASH}?communityHost=a.example"),
        ]
    }

    /// A request builder pre-authorized for `uri` in the default NIP-98
    /// `test_state()`: a GET-signed `Authorization: Nostr` credential from the
    /// rostered `test_operator_keys()`, bound to the exact `uri`. Callers that
    /// change the method (e.g. to probe 405 on a read-only route) still pass the
    /// router's method check before any auth code runs, so the GET credential is
    /// fine there.
    fn authorized(uri: &str) -> axum::http::request::Builder {
        Request::builder()
            .uri(uri)
            .header(header::HOST, "admin.example")
            .header(
                header::AUTHORIZATION,
                make_nostr_auth(&test_operator_keys(), uri),
            )
    }

    fn status_request(builder: axum::http::request::Builder) -> Request<Body> {
        builder.body(Body::empty()).expect("request")
    }

    async fn status_for(
        state: Arc<crate::state::AppState>,
        request: Request<Body>,
    ) -> axum::response::Response {
        router(state).oneshot(request).await.expect("response")
    }

    /// Sends an admin-relative request to its mounted path on the production
    /// router, whose access layer writes the request's line.
    async fn production_status_for(
        state: Arc<crate::state::AppState>,
        mut request: Request<Body>,
    ) -> axum::response::Response {
        *request.uri_mut() = format!("{ADMIN_API_PREFIX}{}", request.uri())
            .parse()
            .expect("mounted uri");
        crate::router::build_router(state)
            .oneshot(request)
            .await
            .expect("response")
    }

    #[tokio::test]
    async fn every_route_rejects_a_missing_credential_before_database_access() {
        let state = test_state().await;
        for uri in read_routes() {
            let response = status_for(
                state.clone(),
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "admin.example")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn every_route_rejects_a_wrong_credential_before_database_access() {
        let state = test_state().await;
        // A structurally-invalid `Nostr` credential (valid base64, not a signed
        // kind-27235 event) fails verification at the auth layer, so the request
        // is rejected before any route handler touches the database.
        let wrong = "Nostr aGVsbG8sIHdvcmxk";
        for uri in read_routes() {
            let response = status_for(
                state.clone(),
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, wrong)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
        }
    }

    #[tokio::test]
    async fn malformed_credentials_all_collapse_to_the_same_challenge() {
        let state = test_state().await;
        let good = make_nostr_auth(&test_operator_keys(), "/reports");
        for value in [
            // Wrong scheme, no scheme, empty payload, non-base64, valid base64
            // that is not a signed event, and the Bearer scheme (no longer
            // honored) — every malformed form must 401 with the Nostr challenge.
            format!("Basic {good}"),
            good.trim_start_matches("Nostr ").to_string(),
            "Nostr ".to_string(),
            "Nostr".to_string(),
            "Nostr !!!not-base64!!!".to_string(),
            "Nostr aGVsbG8sIHdvcmxk".to_string(),
            "Bearer 5f0e1d2c3b4a59687786958493a2b1c0decadebeefcafe0123456789abcdef01".to_string(),
        ] {
            let response = status_for(
                state.clone(),
                Request::builder()
                    .uri("/reports")
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, &value)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{value}");
            assert_eq!(
                response
                    .headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok()),
                Some("Nostr"),
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn a_valid_credential_with_a_mismatched_origin_is_forbidden() {
        let response = status_for(
            test_state().await,
            status_request(
                authorized(&format!("/reports/{}", Uuid::nil()))
                    .header(header::ORIGIN, "https://attacker.example"),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_valid_credential_on_the_admin_host_without_an_origin_is_served() {
        // Use /probe (no DB dependency) to confirm auth succeeds without an Origin header.
        let response = status_for(test_state().await, status_request(authorized("/probe"))).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unauthenticated_request_on_the_wrong_host_reveals_no_host_oracle() {
        let state = test_state().await;
        let wrong_host = status_for(
            state.clone(),
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "community.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        let right_host = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(wrong_host.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(right_host.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[ignore = "requires Postgres — DB lookup returns 500 without a database"]
    async fn report_detail_rejects_unknown_report() {
        let response = status_for(
            test_state().await,
            status_request(authorized(&format!("/reports/{}", Uuid::nil()))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    #[ignore = "requires Postgres — DB lookup returns 500 without a database"]
    async fn feedback_attachment_rejects_unknown_feedback() {
        let state = test_state().await;
        let (_guard, out) = crate::access::tests::capture_scoped();
        let response = production_status_for(
            state,
            status_request(authorized(&format!(
                "/feedback/{}/attachments/{HASH}",
                Uuid::nil()
            ))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // The read's one access line: the login and the read's status.
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["outcome"], "success", "{}", lines[0]);
        assert_eq!(lines[0]["status"], 404, "{}", lines[0]);
    }

    /// A served attachment writes one access line carrying the feedback id,
    /// attachment hash, community and final status, in both admin auth
    /// modes; a network-trusted read carries no key.
    mod external_infra_minio_tests {
        use super::*;

        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres and MinIO"]
        async fn served_attachment_writes_one_line_in_both_admin_modes() {
            let signed = nip98_state(vec![test_operator_keys().public_key().to_hex()]).await;
            let open = disabled_mode_state().await;
            for (mode, state) in [("nip98", signed), ("network_trusted", open)] {
                let host = format!("attach-{}.test", Uuid::new_v4().simple());
                state
                    .db
                    .ensure_configured_community(Scope::Fleet, &host)
                    .await
                    .expect("ensure community");
                let tenant = crate::tenant::bind_community(&state.db, &host)
                    .await
                    .expect("bind community");
                let bytes = format!("attachment bytes {}", Uuid::new_v4()).into_bytes();
                let sha256 = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
                state
                    .media_storage
                    .put(&format!("{sha256}.txt"), &bytes, "text/plain")
                    .await
                    .expect("put blob");
                let meta = buzz_media::BlobMeta {
                    dim: String::new(),
                    blurhash: String::new(),
                    thumb_url: String::new(),
                    ext: "txt".into(),
                    mime_type: "text/plain".into(),
                    size: bytes.len() as u64,
                    uploaded_at: 0,
                    duration_secs: None,
                };
                state
                    .media_storage
                    .put_sidecar(&tenant, &sha256, &meta)
                    .await
                    .expect("put sidecar");
                let feedback_id = Uuid::new_v4();
                let tags = serde_json::json!([[
                    "imeta",
                    format!("url /media/{sha256}.txt"),
                    format!("x {sha256}")
                ]]);
                sqlx::query(
                    "INSERT INTO product_feedback (id, community_id, event_id, submitter_pubkey, \
                     category, body, tags, status, event_created_at, received_at) \
                     VALUES ($1, $2, $3, $4, 'bug', 'see attachment', $5, 'new', now(), now())",
                )
                .bind(feedback_id)
                .bind(tenant.community().as_uuid())
                .bind([feedback_id.as_bytes().as_slice(), feedback_id.as_bytes()].concat())
                .bind(vec![9_u8; 32])
                .bind(&tags)
                .execute(state.db.pool())
                .await
                .expect("insert feedback");

                let uri = format!("/feedback/{feedback_id}/attachments/{sha256}");
                let request = if mode == "nip98" {
                    authorized(&uri)
                } else {
                    Request::builder()
                        .uri(&uri)
                        .header(header::HOST, "admin.example")
                };
                let (guard, out) = crate::access::tests::capture_scoped();
                let response = production_status_for(state, status_request(request)).await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("body");
                drop(guard);
                assert_eq!(status, StatusCode::OK, "{mode}");
                assert_eq!(body.as_ref(), bytes.as_slice(), "{mode}");
                let lines = out.lines();
                assert_eq!(lines.len(), 1, "{mode}: {lines:?}");
                let line = &lines[0];
                assert_eq!(line["method"], mode, "{line}");
                assert_eq!(line["status"], 200, "{line}");
                assert_eq!(line["feedback_id"], feedback_id.to_string(), "{line}");
                assert_eq!(line["attachment_sha256"], sha256.as_str(), "{line}");
                assert_eq!(line["community"], tenant.community().to_string(), "{line}");
                if mode == "network_trusted" {
                    assert!(line.get("pubkey").is_none(), "{line}");
                }
            }
        }
    }

    #[tokio::test]
    async fn feedback_attachment_rejects_write_methods() {
        let state = test_state().await;
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let response = status_for(
                state.clone(),
                status_request(
                    authorized(&format!("/feedback/{}/attachments/{HASH}", Uuid::nil()))
                        .method(method),
                ),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method}"
            );
        }
    }

    #[test]
    fn report_filters_reject_unknown_values() {
        assert!(validate(Some("open"), &["open"], "invalid_status").is_ok());
        assert!(validate(Some("unknown"), &["open"], "invalid_status").is_err());
    }

    #[test]
    fn report_status_accepts_processing() {
        // Wes P2 round-6: explicit status=processing must be accepted by the
        // allowlist used in list_reports. References the production constant so
        // removing "processing" from REPORT_STATUS_ALLOWLIST makes this RED
        // while the omitted-default and scope=all tests stay green.
        assert!(
            validate(
                Some("processing"),
                REPORT_STATUS_ALLOWLIST,
                "invalid_status"
            )
            .is_ok(),
            "status=processing must be in the production allowlist"
        );
        // Confirm the gate still rejects values outside the set.
        assert!(
            validate(
                Some("unknown_state"),
                REPORT_STATUS_ALLOWLIST,
                "invalid_status"
            )
            .is_err(),
            "status=unknown_state must be rejected by the production allowlist"
        );
    }

    #[test]
    fn feedback_summary_is_unicode_safe_and_marks_truncation() {
        let body = "🐝".repeat(241);
        let summary = summarize_body(&body, &serde_json::Value::Null);
        assert_eq!(summary.chars().count(), 241);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn feedback_summary_omits_imeta_attachment_lines() {
        let url = "http://localhost:3000/media/abc.png";
        let tags = serde_json::json!([["imeta", format!("url {url}"), "m image/png"]]);
        assert_eq!(
            summarize_body(&format!("Useful context.\n![image]({url})"), &tags),
            "Useful context."
        );
    }

    fn attachment_tags(host: &str, x: &str, url_hash: &str) -> serde_json::Value {
        serde_json::json!([[
            "imeta",
            format!("url https://{host}/media/{url_hash}.png"),
            "m image/png",
            format!("x {x}"),
            "size 100"
        ]])
    }

    #[test]
    fn feedback_attachment_requires_matching_imeta_hash_and_source_host() {
        let tags = attachment_tags("community.example", HASH, HASH);
        assert!(feedback_references_hash(&tags, "community.example", HASH));

        let unreferenced = "f".repeat(64);
        assert!(!feedback_references_hash(
            &tags,
            "community.example",
            &unreferenced
        ));
        assert!(!feedback_references_hash(
            &tags,
            "other-community.example",
            HASH
        ));
    }

    #[test]
    fn feedback_attachment_rejects_cross_field_and_path_substitution() {
        let other_hash = "f".repeat(64);
        assert!(!feedback_references_hash(
            &attachment_tags("community.example", HASH, &other_hash),
            "community.example",
            HASH
        ));

        for url in [
            format!("https://community.example/media/{HASH}.png?token=leak"),
            format!("https://community.example/media/{HASH}.thumb.jpg"),
            format!("https://community.example/media/{HASH}.png/extra"),
            format!("https://evil.example/media/{HASH}.png"),
        ] {
            assert!(!attachment_url_matches(&url, "community.example", HASH));
        }
    }

    #[test]
    fn compute_timeout_until_rejects_overflow_zero_and_cap_without_panic() {
        // Adversarial magnitudes that panicked the old `Utc::now() +
        // Duration::seconds(secs as i64)`: must be clean 4xx, never a panic.
        for secs in [u64::MAX, i64::MAX as u64, i64::MAX as u64 + 1] {
            let err = compute_timeout_until(secs).expect_err("must reject over-cap magnitude");
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
        }

        // Zero is rejected: a zero expiry is not a valid future timeout.
        assert_eq!(
            compute_timeout_until(0)
                .expect_err("zero must be rejected")
                .status,
            StatusCode::BAD_REQUEST
        );

        // Cap boundary: MAX is accepted and strictly in the future; MAX+1 is rejected.
        let before = Utc::now();
        let at_cap = compute_timeout_until(MAX_TIMEOUT_SECS).expect("cap boundary is accepted");
        assert!(at_cap > before, "accepted timeout must be in the future");
        assert_eq!(
            compute_timeout_until(MAX_TIMEOUT_SECS + 1)
                .expect_err("one past the cap must be rejected")
                .status,
            StatusCode::BAD_REQUEST
        );

        // A small, ordinary value produces a future instant.
        assert!(compute_timeout_until(3600).expect("1h is valid") > before);
    }

    #[test]
    fn feedback_attachment_accepts_valid_relative_source_url() {
        assert!(attachment_url_matches(
            &format!("/media/{HASH}.png"),
            "community.example",
            HASH
        ));
    }

    #[test]
    fn feedback_attachment_hash_is_exact_lowercase_sha256() {
        assert!(is_sha256(HASH));
        assert!(!is_sha256(&HASH.to_uppercase()));
        assert!(!is_sha256(&HASH[..63]));
        assert!(!is_sha256(&format!("{HASH}.png")));
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn disabled_mode_allows_unauthenticated_requests_on_the_admin_host() {
        let state = disabled_mode_state().await;
        for uri in read_routes() {
            let response = status_for(
                state.clone(),
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "admin.example")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            // The routes return 200 (or 404 for unknown resources) — never 401.
            // 404 is fine for unknown resources; the assertion is only that auth is skipped.
            assert_ne!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{uri} must not return 401 in disabled mode"
            );
        }
    }

    #[tokio::test]
    async fn disabled_mode_still_requires_the_correct_host() {
        let state = disabled_mode_state().await;
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "community.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "wrong host must still be rejected in disabled mode"
        );
    }

    #[tokio::test]
    async fn disabled_mode_still_requires_a_matching_origin() {
        let state = disabled_mode_state().await;
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .header(header::ORIGIN, "https://attacker.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "mismatched origin must still be rejected in disabled mode"
        );
    }

    // ── Member restriction tests ──────────────────────────────────────────

    #[test]
    fn restriction_record_converts_ban_record_pubkeys_to_hex() {
        // Pure unit test: BanRecord → MemberRestrictionRecord hex encodes the
        // Vec<u8> pubkeys. No database or state needed.
        let record = buzz_db::moderation::BanRecord {
            pubkey: vec![0xAB; 32],
            banned: true,
            ban_expires_at: None,
            ban_reason: Some("spam".to_string()),
            muted_until: None,
            mute_reason: None,
            actor_pubkey: vec![0xCD; 32],
            updated_at: chrono::Utc::now(),
        };
        let response: MemberRestrictionRecord = record.into();
        assert_eq!(response.pubkey, "ab".repeat(32));
        assert_eq!(response.actor_pubkey, "cd".repeat(32));
        assert!(response.banned);
        assert_eq!(response.ban_reason.as_deref(), Some("spam"));
    }

    #[tokio::test]
    async fn list_restrictions_rejects_missing_credential() {
        let state = test_state().await;
        let response = status_for(
            state,
            Request::builder()
                .uri("/members/restrictions?communityHost=unauth.example")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "GET /members/restrictions without credential must return 401"
        );
    }

    #[tokio::test]
    async fn unban_member_rejects_missing_credential() {
        let state = test_state().await;
        let pubkey_hex = "ab".repeat(32);
        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/members/{pubkey_hex}/ban?communityHost=unauth.example"
                ))
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "DELETE /members/{{pubkey}}/ban without credential must return 401"
        );
    }

    #[tokio::test]
    async fn untimeout_member_rejects_missing_credential() {
        let state = test_state().await;
        let pubkey_hex = "ab".repeat(32);
        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/members/{pubkey_hex}/timeout?communityHost=unauth.example"
                ))
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "DELETE /members/{{pubkey}}/timeout without credential must return 401"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unban_member_returns_409_when_no_active_ban() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        // Create an isolated community so the test doesn't clash with other rows.
        let community_uuid = Uuid::new_v4();
        let host = format!("unban-test-{}.example", community_uuid.simple());
        db.ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community");

        let state = test_state().await;
        let operator_keys = test_operator_keys();
        let pubkey_hex = "ab".repeat(32);
        let path = format!("/members/{pubkey_hex}/ban?communityHost={host}");
        let auth = make_nostr_auth_delete(&operator_keys, &path);
        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "unban with no active ban must return 409"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn untimeout_member_returns_409_when_no_active_timeout() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("untimeout-test-{}.example", community_uuid.simple());
        db.ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community");

        let state = test_state().await;
        let operator_keys = test_operator_keys();
        let pubkey_hex = "ab".repeat(32);
        let path = format!("/members/{pubkey_hex}/timeout?communityHost={host}");
        let auth = make_nostr_auth_delete(&operator_keys, &path);
        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "untimeout with no active timeout must return 409"
        );
    }

    // ── Restriction management success tests (require Postgres) ──────────

    /// Build an AppState that uses a real Postgres connection pool so HTTP
    /// routes that hit the DB can commit and read back results.
    pub(super) async fn nip98_state_with_real_pool(
        pool: sqlx::PgPool,
    ) -> Arc<crate::state::AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys = vec![test_operator_keys().public_key().to_hex()];
        config.relay_operator_api_origin = Some("https://admin.example".to_string());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Arc::new(state)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn list_restrictions_returns_active_bans_and_timeouts() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("list-restrictions-{}.example", community_uuid.simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;

        let banned_pubkey = vec![0xAAu8; 32];
        let timed_out_pubkey = vec![0xBBu8; 32];
        let actor_pubkey = test_operator_keys().public_key().to_bytes().to_vec();

        // Insert a permanent ban and a timeout in this community.
        db.ban_community_member(
            Scope::Home(community),
            &banned_pubkey,
            &actor_pubkey,
            None,
            None,
        )
        .await
        .expect("insert ban fixture");
        db.timeout_community_member(
            Scope::Home(community),
            &timed_out_pubkey,
            &actor_pubkey,
            chrono::Utc::now() + chrono::Duration::hours(1),
            None,
        )
        .await
        .expect("insert timeout fixture");

        let state = nip98_state_with_real_pool(pool).await;
        let path = format!("/members/restrictions?communityHost={host}");
        let auth = make_nostr_auth(&test_operator_keys(), &path);
        let response = status_for(
            state,
            Request::builder()
                .method("GET")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "GET restrictions must return 200"
        );

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let page: serde_json::Value = serde_json::from_slice(&body).expect("parse JSON");

        let records = page["items"].as_array().expect("items must be an array");
        assert_eq!(records.len(), 2, "must return both the ban and the timeout");

        let banned_hex = hex::encode(&banned_pubkey);
        let timed_out_hex = hex::encode(&timed_out_pubkey);
        let pubkeys: std::collections::HashSet<String> = records
            .iter()
            .filter_map(|r| r["pubkey"].as_str().map(String::from))
            .collect();
        assert!(
            pubkeys.contains(&banned_hex),
            "banned pubkey must appear in the response"
        );
        assert!(
            pubkeys.contains(&timed_out_hex),
            "timed-out pubkey must appear in the response"
        );

        // Verify the banned record has banned=true in JSON.
        let banned_rec = records
            .iter()
            .find(|r| r["pubkey"].as_str() == Some(&banned_hex))
            .expect("banned record");
        assert_eq!(
            banned_rec["banned"],
            serde_json::Value::Bool(true),
            "banned record must have banned=true"
        );

        // Two records returned with default limit=200 → no next page.
        assert_eq!(
            page["nextCursor"],
            serde_json::Value::Null,
            "nextCursor must be null when all records fit in one page"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn restrictions_endpoints_reject_an_unknown_host_instead_of_listing_nothing() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let state = nip98_state_with_real_pool(pool).await;
        let host = format!("unmapped-{}.example", Uuid::new_v4().simple());
        let target_hex = "ab".repeat(32);
        for (method, path) in [
            ("GET", format!("/members/restrictions?communityHost={host}")),
            (
                "DELETE",
                format!("/members/{target_hex}/ban?communityHost={host}"),
            ),
            (
                "DELETE",
                format!("/members/{target_hex}/timeout?communityHost={host}"),
            ),
        ] {
            let auth = if method == "GET" {
                make_nostr_auth(&test_operator_keys(), &path)
            } else {
                make_nostr_auth_delete(&test_operator_keys(), &path)
            };
            let response = status_for(
                state.clone(),
                Request::builder()
                    .method(method)
                    .uri(&path)
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "{method} {path}"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read body");
            assert!(
                String::from_utf8_lossy(&body).contains("unknown_community_host"),
                "{method} {path}"
            );
        }
    }

    /// Pagination regression: bind the default=200 cap, SQL LIMIT enforcement,
    /// keyset continuation, exactly-once coverage, and tie-breaker correctness
    /// in a single falsifiable route test.
    ///
    /// Seeding strategy:
    /// - Rows 1–199: distinct `updated_at` values, newest first (positions 1–199).
    /// - Rows 200–201: two distinct pubkeys forced to share an identical older
    ///   `updated_at` so they land at positions 200–201 in `ORDER BY updated_at
    ///   DESC, pubkey DESC`, straddling the default 200-row page boundary.
    ///   A broken tie-breaker will either duplicate or omit one of these rows.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn list_restrictions_pagination_exhaustive() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("list-restrict-pg-{}.example", community_uuid.simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;

        let actor_pubkey = test_operator_keys().public_key().to_bytes().to_vec();

        // Build 201 distinct pubkeys.  Pubkey layout:
        //   indices 0..=198 (199 rows) → [i+1, i+1, ..., i+1] where i ∈ 0..199
        //   indices 199..=200 (2 rows) → [0xE1..] and [0xE2..] (the tied pair)
        // The tied pair is pinned to positions 200/201 by their OLDER timestamp
        // (now()-1000s vs. now()-1..199s), not by pubkey ordering.  Under
        // `pubkey DESC` 0xE2 sorts above 0xE1, so 0xE2 lands at position 200
        // and 0xE1 at position 201; the default-200 page boundary splits the tie.
        let mut all_pubkeys: Vec<Vec<u8>> = Vec::new();
        for i in 1u8..=199 {
            all_pubkeys.push(vec![i; 32]);
        }
        all_pubkeys.push(vec![0xE1u8; 32]); // tied pair member A — position 201
        all_pubkeys.push(vec![0xE2u8; 32]); // tied pair member B — position 200

        // Batch-insert all 201 rows with explicit `updated_at` stamps:
        //   rows 0..198 → now() - (i+1) seconds  (distinct, newer)
        //   rows 199-200 → now() - 1000 seconds   (identical, oldest)
        // This guarantees the tied pair occupies sort positions 200–201.
        let actor_bytes = actor_pubkey;

        // Insert in two batches to keep parameter counts manageable.
        // Batch 1: rows 0..=198 (distinct timestamps).
        for (i, pk) in all_pubkeys[..199].iter().enumerate() {
            let secs_ago = (i as i64) + 1;
            sqlx::query(
                r#"
                INSERT INTO community_bans
                    (community_id, pubkey, banned, actor_pubkey, updated_at)
                VALUES ($1, $2, true, $3,
                        now() - make_interval(secs => $4))
                ON CONFLICT (community_id, pubkey) DO UPDATE SET
                    banned = true,
                    actor_pubkey = EXCLUDED.actor_pubkey,
                    updated_at = EXCLUDED.updated_at
                "#,
            )
            .bind(community.as_uuid())
            .bind(pk.as_slice())
            .bind(actor_bytes.as_slice())
            .bind(secs_ago)
            .execute(&pool)
            .await
            .expect("insert row");
        }

        // Batch 2: tied pair at an identical old timestamp.
        let tied_ts = chrono::Utc::now() - chrono::Duration::seconds(1000);
        for pk in &all_pubkeys[199..] {
            sqlx::query(
                r#"
                INSERT INTO community_bans
                    (community_id, pubkey, banned, actor_pubkey, updated_at)
                VALUES ($1, $2, true, $3, $4)
                ON CONFLICT (community_id, pubkey) DO UPDATE SET
                    banned = true,
                    actor_pubkey = EXCLUDED.actor_pubkey,
                    updated_at = EXCLUDED.updated_at
                "#,
            )
            .bind(community.as_uuid())
            .bind(pk.as_slice())
            .bind(actor_bytes.as_slice())
            .bind(tied_ts)
            .execute(&pool)
            .await
            .expect("insert tied row");
        }

        let state = nip98_state_with_real_pool(pool).await;
        let operator_keys = test_operator_keys();

        // ── assertion 1: limit=201 → 400 ─────────────────────────────────
        let bad_path = format!("/members/restrictions?communityHost={host}&limit=201");
        let bad_auth = make_nostr_auth(&operator_keys, &bad_path);
        let bad_response = status_for(
            Arc::clone(&state),
            Request::builder()
                .method("GET")
                .uri(&bad_path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, bad_auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            bad_response.status(),
            StatusCode::BAD_REQUEST,
            "limit=201 must return 400"
        );

        // ── assertion 2: default limit → exactly 200 items + non-null cursor ─
        // (This is the falsifiable binding of default=200 and max=200.)
        let first_path = format!("/members/restrictions?communityHost={host}");
        let first_auth = make_nostr_auth(&operator_keys, &first_path);
        let first_response = status_for(
            Arc::clone(&state),
            Request::builder()
                .method("GET")
                .uri(&first_path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, first_auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            first_response.status(),
            StatusCode::OK,
            "default-limit request must return 200"
        );
        let first_body = axum::body::to_bytes(first_response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let first_page: serde_json::Value =
            serde_json::from_slice(&first_body).expect("parse JSON");
        let first_items = first_page["items"].as_array().expect("items array");
        assert_eq!(
            first_items.len(),
            200,
            "default limit must return exactly 200 items (binds default=200 and SQL cap)"
        );
        assert!(
            first_page["nextCursor"].is_string(),
            "200 items from 201 seeded → nextCursor must be non-null"
        );

        // Collect pubkeys from the first page.
        let mut seen_pubkeys: std::collections::HashSet<String> = first_items
            .iter()
            .filter_map(|r| r["pubkey"].as_str().map(String::from))
            .collect();
        assert_eq!(
            seen_pubkeys.len(),
            200,
            "first page must have 200 distinct pubkeys"
        );

        // ── assertion 3: walk remaining pages to exhaustion ───────────────
        let mut cursor_token = first_page["nextCursor"].as_str().map(str::to_owned);
        let mut page_count = 1usize; // already consumed first page above

        while let Some(tok) = cursor_token.clone() {
            let path = format!("/members/restrictions?communityHost={host}&cursor={tok}");
            let auth = make_nostr_auth(&operator_keys, &path);
            let response = status_for(
                Arc::clone(&state),
                Request::builder()
                    .method("GET")
                    .uri(&path)
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "continuation page {page_count}: must return 200"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read body");
            let page: serde_json::Value = serde_json::from_slice(&body).expect("parse JSON");
            let items = page["items"].as_array().expect("items array");
            assert!(
                items.len() <= 200,
                "continuation page {page_count}: must not exceed cap; got {}",
                items.len()
            );
            for item in items {
                let pk = item["pubkey"].as_str().expect("pubkey str").to_owned();
                assert!(
                    seen_pubkeys.insert(pk.clone()),
                    "continuation page {page_count}: pubkey {pk} appeared more than once"
                );
            }
            page_count += 1;
            cursor_token = page["nextCursor"].as_str().map(str::to_owned);
            assert!(
                page_count <= 10,
                "pagination must terminate within 10 pages for 201 rows"
            );
        }

        // ── assertion 4: exactly-once coverage ───────────────────────────
        let expected: std::collections::HashSet<String> =
            all_pubkeys.iter().map(hex::encode).collect();
        assert_eq!(
            seen_pubkeys, expected,
            "every seeded pubkey must appear exactly once across all pages"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unban_member_returns_204_clears_ban_and_inserts_audit() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("unban-success-{}.example", community_uuid.simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create other community")
            .id;

        // Insert a permanent ban as the target member.
        let target_pubkey = vec![0xCCu8; 32];
        let actor_pubkey = test_operator_keys().public_key().to_bytes().to_vec();
        db.ban_community_member(
            Scope::Home(community),
            &target_pubkey,
            &actor_pubkey,
            None,
            None,
        )
        .await
        .expect("insert ban fixture");

        // Also give the same target an active timeout in the same community.
        // Restriction independence: unban must NOT clear the timeout.
        db.timeout_community_member(
            Scope::Home(community),
            &target_pubkey,
            &actor_pubkey,
            chrono::Utc::now() + chrono::Duration::hours(2),
            Some("test-timeout"),
        )
        .await
        .expect("insert timeout fixture alongside ban");

        // Tenant isolation: ban a different pubkey in a *different* community so
        // we can verify the DELETE only clears the intended restriction.
        let other_community_uuid = Uuid::new_v4();
        let other_host = format!("unban-other-{}.example", other_community_uuid.simple());
        let other_community = db
            .ensure_configured_community(Scope::Fleet, &other_host)
            .await
            .expect("create other community")
            .id;
        db.ban_community_member(
            Scope::Home(other_community),
            &target_pubkey,
            &actor_pubkey,
            None,
            None,
        )
        .await
        .expect("insert ban fixture for other community");

        let state = nip98_state_with_real_pool(pool.clone()).await;
        // Restriction rows this pod cached before the lift.
        let cached_keys = [
            (community, target_pubkey.clone()),
            (other_community, target_pubkey.clone()),
        ];
        for key in cached_keys.clone() {
            state.seed_restriction(key, buzz_db::moderation::RestrictionState::default());
        }
        let target_hex = hex::encode(&target_pubkey);
        let path = format!("/members/{target_hex}/ban?communityHost={host}");
        let auth = make_nostr_auth_delete(&test_operator_keys(), &path);
        let response = status_for(
            Arc::clone(&state),
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "unban of an active ban must return 204"
        );
        // The lift drops the community's cached rows (and, over Redis, every
        // other pod's); another community's stay.
        // Mutation: drop `invalidate_restrictions` from the handler → RED.
        let [lifted, elsewhere] = cached_keys;
        assert!(state.restriction_cache.entry(&lifted).is_none());
        assert!(state.restriction_cache.entry(&elsewhere).is_some());

        // Ban must be cleared in the target community.
        let ban = db
            .get_community_ban(Scope::Home(community), &target_pubkey)
            .await
            .expect("read ban after unban");
        assert!(
            ban.as_ref().is_none_or(|r| !r.banned),
            "ban must be cleared after successful unban"
        );

        // Timeout must survive: unban must not clear the co-existing timeout.
        // A regression that widened the unban UPDATE to also clear muted_until
        // would fail this assertion.
        assert!(
            ban.as_ref()
                .and_then(|r| r.muted_until)
                .is_some_and(|t| t > chrono::Utc::now()),
            "unban must not clear the co-existing active timeout"
        );

        // Audit row must exist in the target community.
        let actions = db
            .list_moderation_actions(Scope::Home(community), 10)
            .await
            .expect("list moderation actions");
        let unban_action = actions.iter().find(|a| a.action == "unban");
        assert!(unban_action.is_some(), "audit row for unban must exist");
        let action = unban_action.unwrap();
        assert_eq!(
            action.actor_pubkey, actor_pubkey,
            "audit actor must be the operator"
        );
        assert_eq!(
            action.target_pubkey.as_deref(),
            Some(target_pubkey.as_slice()),
            "audit target_pubkey must match"
        );
        assert_eq!(
            action.actor_authority.as_str(),
            "relay_operator",
            "audit actor_authority must be relay_operator"
        );

        // Other community's ban must be untouched (tenant isolation).
        let other_ban = db
            .get_community_ban(Scope::Home(other_community), &target_pubkey)
            .await
            .expect("read other community ban");
        assert!(
            other_ban.is_some_and(|r| r.banned),
            "unban must not affect the same pubkey in another community"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn untimeout_member_returns_204_clears_timeout_and_inserts_audit() {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("untimeout-success-{}.example", community_uuid.simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;

        let target_pubkey = vec![0xDDu8; 32];
        let actor_pubkey = test_operator_keys().public_key().to_bytes().to_vec();
        db.timeout_community_member(
            Scope::Home(community),
            &target_pubkey,
            &actor_pubkey,
            chrono::Utc::now() + chrono::Duration::hours(1),
            Some("test reason"),
        )
        .await
        .expect("insert timeout fixture");

        // Also give the same target an active ban in the same community.
        // Restriction independence: untimeout must NOT clear the ban.
        db.ban_community_member(
            Scope::Home(community),
            &target_pubkey,
            &actor_pubkey,
            None,
            None,
        )
        .await
        .expect("insert ban fixture alongside timeout");

        // Cross-community isolation: give the same target a timeout in a second
        // community. The untimeout must NOT clear it (binds community_id = $1).
        let other_community_uuid = Uuid::new_v4();
        let other_host = format!("untimeout-other-{}.example", other_community_uuid.simple());
        let other_community = db
            .ensure_configured_community(Scope::Fleet, &other_host)
            .await
            .expect("create other community")
            .id;
        db.timeout_community_member(
            Scope::Home(other_community),
            &target_pubkey,
            &actor_pubkey,
            chrono::Utc::now() + chrono::Duration::hours(1),
            Some("test reason other community"),
        )
        .await
        .expect("insert timeout fixture for other community");

        let state = nip98_state_with_real_pool(pool.clone()).await;
        // Restriction rows this pod cached before the lift.
        let cached_keys = [
            (community, target_pubkey.clone()),
            (other_community, target_pubkey.clone()),
        ];
        for key in cached_keys.clone() {
            state.seed_restriction(key, buzz_db::moderation::RestrictionState::default());
        }
        let target_hex = hex::encode(&target_pubkey);
        let path = format!("/members/{target_hex}/timeout?communityHost={host}");
        let auth = make_nostr_auth_delete(&test_operator_keys(), &path);
        let response = status_for(
            Arc::clone(&state),
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::NO_CONTENT,
            "untimeout of an active timeout must return 204"
        );
        // The lift drops the community's cached rows (and, over Redis, every
        // other pod's); another community's stay.
        // Mutation: drop `invalidate_restrictions` from the handler → RED.
        let [lifted, elsewhere] = cached_keys;
        assert!(state.restriction_cache.entry(&lifted).is_none());
        assert!(state.restriction_cache.entry(&elsewhere).is_some());

        // Timeout must be cleared in the target community.
        let restriction = db
            .get_community_ban(Scope::Home(community), &target_pubkey)
            .await
            .expect("read ban after untimeout");
        assert!(
            restriction
                .as_ref()
                .is_none_or(|r| r.muted_until.is_none_or(|t| t <= chrono::Utc::now())),
            "timeout must be cleared after successful untimeout"
        );

        // Ban must survive: untimeout must not clear the co-existing ban.
        // A regression that widened the untimeout UPDATE to also clear banned
        // would fail this assertion.
        assert!(
            restriction.as_ref().is_some_and(|r| r.banned),
            "untimeout must not clear the co-existing active ban"
        );

        // Other community's timeout must be untouched (community_id predicate).
        // A regression that dropped the community_id = $1 WHERE clause would
        // clear this timeout and fail this assertion.
        let other_restriction = db
            .get_community_ban(Scope::Home(other_community), &target_pubkey)
            .await
            .expect("read other community restriction");
        assert!(
            other_restriction
                .as_ref()
                .and_then(|r| r.muted_until)
                .is_some_and(|t| t > chrono::Utc::now()),
            "untimeout must not affect the same pubkey's timeout in another community"
        );

        // Audit row must exist.
        let actions = db
            .list_moderation_actions(Scope::Home(community), 10)
            .await
            .expect("list moderation actions");
        let untimeout_action = actions.iter().find(|a| a.action == "untimeout");
        assert!(
            untimeout_action.is_some(),
            "audit row for untimeout must exist"
        );
        let action = untimeout_action.unwrap();
        assert_eq!(action.actor_pubkey, actor_pubkey, "audit actor must match");
        assert_eq!(
            action.target_pubkey.as_deref(),
            Some(target_pubkey.as_slice()),
            "audit target_pubkey must match"
        );
        assert_eq!(
            action.actor_authority.as_str(),
            "relay_operator",
            "audit actor_authority must be relay_operator"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn unban_member_returns_409_for_expired_ban() {
        // An expired ban (banned=true, ban_expires_at <= now()) is treated as
        // inactive by all read paths; the DELETE must also return 409 rather
        // than 204 for an expired ban.
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let db = buzz_db::Db::from_pool(pool.clone());

        let community_uuid = Uuid::new_v4();
        let host = format!("unban-expired-{}.example", community_uuid.simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;

        // Insert a ban that already expired.
        let target_pubkey = vec![0xEEu8; 32];
        let actor_pubkey = test_operator_keys().public_key().to_bytes().to_vec();
        db.ban_community_member(
            Scope::Home(community),
            &target_pubkey,
            &actor_pubkey,
            None,
            // Expired 1 hour ago.
            Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        )
        .await
        .expect("insert expired ban fixture");

        let state = nip98_state_with_real_pool(pool.clone()).await;
        let target_hex = hex::encode(&target_pubkey);
        let path = format!("/members/{target_hex}/ban?communityHost={host}");
        let auth = make_nostr_auth_delete(&test_operator_keys(), &path);
        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "unban of an expired ban must return 409"
        );

        // No audit row should have been inserted (transaction rolled back).
        let actions = db
            .list_moderation_actions(Scope::Home(community), 10)
            .await
            .expect("list moderation actions");
        assert!(
            actions.is_empty(),
            "no audit row must be inserted when unban returns 409"
        );
    }

    // ── NIP-98 mode helpers and tests ─────────────────────────────────────

    /// Replay guard that always returns `true` — every event is "fresh".
    /// Used in NIP-98 tests that don't specifically test replay protection.
    struct AlwaysFreshReplayGuard;

    impl buzz_auth::Nip98ReplayGuard for AlwaysFreshReplayGuard {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            _event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            Box::pin(async { Ok(true) })
        }
    }

    /// Replay guard that rejects any event ID it has seen before.
    /// Used to test that the replay guard is actually invoked and enforced.
    pub(super) struct TrackingReplayGuard {
        seen: std::sync::Mutex<std::collections::HashSet<[u8; 32]>>,
    }

    impl TrackingReplayGuard {
        pub(super) fn new() -> Self {
            Self {
                seen: std::sync::Mutex::new(std::collections::HashSet::new()),
            }
        }

        /// Number of distinct event IDs the guard has been asked to claim.
        /// Zero proves the replay guard was never consulted.
        fn claim_count(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    impl buzz_auth::Nip98ReplayGuard for TrackingReplayGuard {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            let bytes = event_id.to_bytes();
            let is_fresh = self.seen.lock().unwrap().insert(bytes);
            Box::pin(async move { Ok(is_fresh) })
        }
    }

    /// Build a test AppState in nip98 mode with the given operator pubkeys
    /// (populated in relay_operator_pubkeys config) and an AlwaysFreshReplayGuard.
    pub(super) async fn nip98_state(pubkeys: Vec<String>) -> Arc<crate::state::AppState> {
        nip98_state_with_replay(pubkeys, Arc::new(AlwaysFreshReplayGuard)).await
    }

    async fn nip98_state_with_replay(
        pubkeys: Vec<String>,
        replay: Arc<dyn buzz_auth::Nip98ReplayGuard>,
    ) -> Arc<crate::state::AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        // Populate relay_operator_pubkeys so lookup_admin_principal can grant
        // Operator/Config to the test pubkeys without a DB lookup.
        config.relay_operator_pubkeys = pubkeys;
        // Ensure relay_operator_api_origin is set (required when pubkeys is non-empty).
        if !config.relay_operator_pubkeys.is_empty() {
            config.relay_operator_api_origin = Some("https://admin.example".to_string());
        }
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = replay;
        Arc::new(state)
    }

    /// Build a NIP-98 Authorization header value for a GET to the given path
    /// on `admin.example` (the test host). The path should be the handler-level
    /// path (e.g. `/reports`); this helper prefixes it with `ADMIN_API_PREFIX`
    /// to match the canonical URL the auth layer constructs in production.
    pub(super) fn make_nostr_auth(keys: &nostr::Keys, path: &str) -> String {
        use nostr::{EventBuilder, Kind, Tag};
        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "GET"]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    #[tokio::test]
    async fn nip98_mode_rejects_missing_credential_with_nostr_challenge() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok()),
            Some("Nostr"),
            "nip98 mode must advertise Nostr challenge"
        );
    }

    #[tokio::test]
    async fn nip98_mode_valid_event_from_operator_pubkey_is_served() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        // Use /probe (no DB dependency) — config-backed operator resolves without DB.
        let auth = make_nostr_auth(&keys, "/probe");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        // 200 from probe confirms the event was authenticated and operator was resolved.
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    #[ignore = "requires Postgres — DB lookup returns None for unknown key → 403"]
    async fn nip98_mode_valid_event_unknown_pubkey_is_403() {
        let operator = nostr::Keys::generate();
        let unknown = nostr::Keys::generate();
        let state = nip98_state(vec![operator.public_key().to_hex()]).await;
        let auth = make_nostr_auth(&unknown, "/reports");
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        // NIP-98 signature is valid but the pubkey has no operator/moderator
        // grant — that is an authorization failure (403), not an auth failure.
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn nip98_mode_duplicate_authorization_headers_are_401() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let auth = make_nostr_auth(&keys, "/reports");
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth.clone())
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn nip98_mode_wrong_url_in_event_is_401() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        // Sign for /feedback but send to /reports — u-tag mismatch.
        let auth = make_nostr_auth(&keys, "/feedback");
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn nip98_mode_replay_is_rejected() {
        let keys = nostr::Keys::generate();
        let tracking = Arc::new(TrackingReplayGuard::new());
        let state =
            nip98_state_with_replay(vec![keys.public_key().to_hex()], tracking.clone()).await;
        // Use /probe (no DB dependency) to verify first request succeeds
        // and second (same event ID) is rejected by the replay guard.
        let auth = make_nostr_auth(&keys, "/probe");
        // First request succeeds.
        let first = status_for(
            state.clone(),
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth.clone())
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        // Second request with the same event ID must be rejected.
        let second = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn nip98_mode_unrostered_signer_does_not_consume_a_replay_slot() {
        // Regression: the replay ID must be claimed only AFTER principal
        // resolution succeeds. A validly-signing but unrostered key (any
        // WARP-admitted laptop) must not be able to allocate replay slots at
        // request rate. Signer is not in the config roster, so resolution falls
        // through to the DB lookup and fails (403 with Postgres, 500 without) —
        // either way the request is rejected and the replay guard is never
        // consulted, so no slot is consumed.
        let operator = nostr::Keys::generate();
        let unrostered = nostr::Keys::generate();
        let tracking = Arc::new(TrackingReplayGuard::new());
        let state =
            nip98_state_with_replay(vec![operator.public_key().to_hex()], tracking.clone()).await;
        let auth = make_nostr_auth(&unrostered, "/probe");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_ne!(
            response.status(),
            StatusCode::OK,
            "unrostered signer must be rejected"
        );
        assert_eq!(
            tracking.claim_count(),
            0,
            "replay guard must not be consulted for an unrostered signer"
        );
    }

    // P2-1 causal tests: a wrong Host or wrong Origin must not burn the NIP-98 replay ID.
    // The caller must be able to retry the same event with the corrected header and succeed.

    #[tokio::test]
    async fn nip98_mode_wrong_host_does_not_consume_replay_slot() {
        let keys = nostr::Keys::generate();
        let tracking = Arc::new(TrackingReplayGuard::new());
        let state =
            nip98_state_with_replay(vec![keys.public_key().to_hex()], tracking.clone()).await;
        let auth = make_nostr_auth(&keys, "/probe");

        // First: correct event, wrong Host → 403.
        let bad = status_for(
            state.clone(),
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "evil.example")
                .header(header::AUTHORIZATION, auth.clone())
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            bad.status(),
            StatusCode::FORBIDDEN,
            "wrong Host must be 403"
        );
        assert_eq!(
            tracking.claim_count(),
            0,
            "replay slot must not be consumed on a wrong-Host rejection"
        );

        // Second: same event, correct Host → 200 (event ID was not burned).
        let good = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            good.status(),
            StatusCode::OK,
            "same event with correct Host must succeed after a wrong-Host rejection"
        );
        assert_eq!(
            tracking.claim_count(),
            1,
            "replay slot claimed exactly once on the successful retry"
        );
    }

    #[tokio::test]
    async fn nip98_mode_wrong_origin_does_not_consume_replay_slot() {
        let keys = nostr::Keys::generate();
        let tracking = Arc::new(TrackingReplayGuard::new());
        let state =
            nip98_state_with_replay(vec![keys.public_key().to_hex()], tracking.clone()).await;
        let auth = make_nostr_auth(&keys, "/probe");

        // First: correct event and Host, wrong Origin → 403.
        let bad = status_for(
            state.clone(),
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::ORIGIN, "https://evil.example")
                .header(header::AUTHORIZATION, auth.clone())
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            bad.status(),
            StatusCode::FORBIDDEN,
            "wrong Origin must be 403"
        );
        assert_eq!(
            tracking.claim_count(),
            0,
            "replay slot must not be consumed on a wrong-Origin rejection"
        );

        // Second: same event with correct Origin → 200 (event ID was not burned).
        let good = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::ORIGIN, "https://admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            good.status(),
            StatusCode::OK,
            "same event with correct Origin must succeed after a wrong-Origin rejection"
        );
        assert_eq!(
            tracking.claim_count(),
            1,
            "replay slot claimed exactly once on the successful retry"
        );
    }

    #[tokio::test]
    async fn nip98_mode_valid_credential_on_wrong_host_is_forbidden_not_unauthorized() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let auth = make_nostr_auth(&keys, "/reports");
        let response = status_for(
            state,
            Request::builder()
                .uri("/reports")
                .header(header::HOST, "community.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    // ── Regression pins — disabled-mode unchanged ────────────────────────

    #[tokio::test]
    async fn disabled_mode_regression_pin_unauthenticated_request_is_served() {
        let state = disabled_mode_state().await;
        // Use /probe (no DB dependency) to confirm disabled mode allows unauthenticated requests.
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn probe_requests_are_counted_whether_answered_or_refused() {
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        for (state, expected) in [
            (disabled_mode_state().await, StatusCode::OK),
            (test_state().await, StatusCode::UNAUTHORIZED),
        ] {
            let request = status_request(
                Request::builder()
                    .uri("/probe")
                    .header(header::HOST, "admin.example"),
            );
            assert_eq!(status_for(state, request).await.status(), expected);
        }

        let counted: Vec<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_deprecated_requests_total")
            .map(|(key, _, _, value)| {
                let labels: Vec<_> = key
                    .key()
                    .labels()
                    .map(|label| (label.key().to_owned(), label.value().to_owned()))
                    .collect();
                (labels, value)
            })
            .collect();
        assert_eq!(
            counted,
            [(
                vec![("endpoint".to_owned(), "admin_probe".to_owned())],
                metrics_util::debugging::DebugValue::Counter(2)
            )]
        );
    }

    // ── Query-bearing NIP-98 requests ────────────────────────────────────

    #[tokio::test]
    async fn nip98_mode_query_bearing_request_signed_with_full_url_is_served() {
        // Verify that the signed u-tag must include the query string; the relay
        // verifies against the full path-and-query, not just the path component.
        // We use /probe with a dummy query string (no DB dependency) to test the
        // URL-binding without hitting Postgres.
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let auth = make_nostr_auth(&keys, "/probe?mode=check");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe?mode=check")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        // 200 — full URL matched; not 401.
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn nip98_mode_path_only_event_for_query_bearing_request_is_401() {
        // A credential signed for just /probe must not authenticate a
        // request sent to /probe?mode=check: the u-tag would not match the
        // full canonical URL.
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let auth = make_nostr_auth(&keys, "/probe");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe?mode=check")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    // ── Phase 1 acceptance tests ─────────────────────────────────────────
    //
    // Method-substitution and payload-tag checks are exercised via
    // authorize() directly (see auth::tests) — the admin API calls
    // authorize() per-handler after routing, so a POST to a GET-only route
    // returns 405 from the router before any auth code runs. The HTTP-level
    // integration tests for mutation endpoints live in Phase 2 once those
    // routes exist.

    // ── nip98/disabled mode probe tests ──────────────────────────────────

    /// A rostered config operator authenticating with NIP-98 sees an Operator
    /// role sourced from config, with both capabilities. This is the default
    /// authenticated path a self-hoster's owner key travels.
    #[tokio::test]
    async fn probe_in_nip98_mode_with_config_operator_returns_operator_role() {
        let state = test_state().await;
        let response = status_for(state.clone(), status_request(authorized("/probe"))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(probe["authMode"], "nip98");
        assert_eq!(probe["role"], "operator");
        assert_eq!(probe["source"], "config");
        assert_eq!(probe["canAct"], true);
        assert_eq!(probe["canStaff"], true);
    }

    #[tokio::test]
    async fn probe_in_disabled_mode_returns_no_role_and_no_capabilities() {
        let state = disabled_mode_state().await;
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(probe["authMode"], "disabled");
        assert!(probe["role"].is_null(), "disabled mode has no role");
        assert_eq!(probe["canAct"], false);
        assert_eq!(probe["canStaff"], false);
    }

    /// Fallback B: when RELAY_OPERATOR_PUBKEYS is empty, RELAY_OWNER_PUBKEY is
    /// the implicit Operator and the probe returns role=operator, source=owner_fallback.
    #[tokio::test]
    async fn probe_in_nip98_mode_with_owner_fallback_b_returns_operator_role() {
        let owner_keys = nostr::Keys::generate();
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        // Empty operator list — activates fallback B.
        config.relay_operator_pubkeys = vec![];
        config.relay_owner_pubkey = Some(owner_keys.public_key().to_hex());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        let auth_header = make_nostr_auth(&owner_keys, "/probe");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(probe["authMode"], "nip98");
        assert_eq!(probe["role"], "operator");
        assert_eq!(probe["source"], "owner_fallback");
        assert_eq!(probe["canAct"], true);
        assert_eq!(probe["canStaff"], true);
    }

    /// Owner fallback active (RELAY_OPERATOR_PUBKEYS empty) AND a DB operator
    /// row exists for the same owner pubkey: GET /operators must fold both into
    /// a SINGLE entry carrying both sources, never two rows for one pubkey.
    #[tokio::test]
    #[ignore = "requires Postgres — owner fallback + DB row for the same pubkey fold to one entry"]
    async fn operators_fold_owner_fallback_and_db_row_for_same_pubkey() {
        let owner_keys = nostr::Keys::generate();
        let owner_hex = owner_keys.public_key().to_hex();
        let owner_bytes = owner_keys.public_key().to_bytes().to_vec();

        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys = vec![]; // activates owner fallback B
        config.relay_owner_pubkey = Some(owner_hex.clone());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        // Clean any prior row for this pubkey, then insert a DB grant so the
        // owner pubkey is reachable via BOTH owner fallback and a DB row.
        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(&owner_bytes)
            .execute(&pool)
            .await
            .expect("clear prior operator row");
        state
            .db
            .control_plane()
            .upsert_relay_operator(&owner_bytes, "moderator", &owner_bytes, true)
            .await
            .expect("insert DB operator row for owner");

        let response = status_for(
            state,
            Request::builder()
                .method("GET")
                .uri("/operators")
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth(&owner_keys, "/operators"),
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "GET /operators must succeed"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let entries: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();

        let owner_entries: Vec<&serde_json::Value> = entries
            .iter()
            .filter(|e| e["pubkey"] == serde_json::json!(owner_hex))
            .collect();
        assert_eq!(
            owner_entries.len(),
            1,
            "owner pubkey must appear exactly once, got {owner_entries:?}"
        );
        let entry = owner_entries[0];
        // Owner fallback must not be demoted by the moderator DB row.
        assert_eq!(
            entry["effectiveRole"], "operator",
            "owner fallback keeps operator role, never demotes to the DB moderator row"
        );
        let sources: Vec<String> = entry["sources"]
            .as_array()
            .expect("sources array")
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        assert!(
            sources.contains(&"owner_fallback".to_string()) && sources.contains(&"db".to_string()),
            "combined entry must report both sources, got {sources:?}"
        );

        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(&owner_bytes)
            .execute(&pool)
            .await
            .expect("cleanup operator row");
    }

    /// Fallback B does NOT activate when RELAY_OPERATOR_PUBKEYS is non-empty:
    /// the owner key is then treated as an unknown pubkey → DB lookup → 403.
    #[tokio::test]
    #[ignore = "requires Postgres — owner key not in config, falls to DB lookup → 403"]
    async fn probe_owner_fallback_b_disabled_when_operator_pubkeys_nonempty() {
        let owner_keys = nostr::Keys::generate();
        let other_operator = nostr::Keys::generate();
        // Non-empty RELAY_OPERATOR_PUBKEYS — owner fallback should NOT apply.
        let state = nip98_state(vec![other_operator.public_key().to_hex()]).await;

        // Inject RELAY_OWNER_PUBKEY into the state config manually.
        // We need a fresh state with both set.
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys = vec![other_operator.public_key().to_hex()];
        config.relay_operator_api_origin = Some("https://admin.example".to_string());
        config.relay_owner_pubkey = Some(owner_keys.public_key().to_hex());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        drop(state); // not used
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        // Owner key signs a valid NIP-98 credential, but fallback B is OFF.
        let auth_header = make_nostr_auth(&owner_keys, "/probe");
        let response = status_for(
            state,
            Request::builder()
                .uri("/probe")
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        // Should be 403: valid NIP-98 credential, but no grant.
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    // ── Phase 2: mutation routes require a resolved principal ─────────────

    /// Build a NIP-98 POST body-bearing Authorization header with `payload` sha256.
    fn make_nostr_auth_post(keys: &nostr::Keys, path: &str, body: &[u8]) -> String {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag};
        use sha2::{Digest, Sha256};

        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let payload_hash = hex::encode(Sha256::digest(body));
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
            Tag::parse(["payload", &payload_hash]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    fn make_nostr_auth_patch(keys: &nostr::Keys, path: &str, body: &[u8]) -> String {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag};
        use sha2::{Digest, Sha256};

        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let payload_hash = hex::encode(Sha256::digest(body));
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "PATCH"]).unwrap(),
            Tag::parse(["payload", &payload_hash]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    fn make_nostr_auth_put(keys: &nostr::Keys, path: &str, body: &[u8]) -> String {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag};
        use sha2::{Digest, Sha256};

        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let payload_hash = hex::encode(Sha256::digest(body));
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "PUT"]).unwrap(),
            Tag::parse(["payload", &payload_hash]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    fn make_nostr_auth_delete(keys: &nostr::Keys, path: &str) -> String {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag};

        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "DELETE"]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    /// Build a NIP-98 `Authorization: Nostr` header from an explicit raw tag
    /// list, so a test can inject duplicate `u`/`method`/`payload` tags that the
    /// typed helpers can't express. Signs a real kind-27235 event.
    pub(super) fn make_nostr_auth_raw_tags(keys: &nostr::Keys, tags: Vec<nostr::Tag>) -> String {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind};

        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        format!("Nostr {}", BASE64.encode(json.as_bytes()))
    }

    // P2-2 relay-seam tests: a signed event carrying a duplicate security-critical
    // tag (valid-first/invalid-second AND invalid-first/valid-second) must be
    // rejected with 401 on the relay admin path, not silently accepted via
    // `.find()`'s first-match. These exercise the shared verifier through
    // `authorize()`/`authorize_nip98`, covering the production seam Kalvin's
    // agents probed live — not just the `buzz-auth` unit layer.

    #[tokio::test]
    async fn nip98_mode_rejects_duplicate_u_tag() {
        use nostr::Tag;
        let keys = nostr::Keys::generate();
        let valid_url = format!("https://admin.example{ADMIN_API_PREFIX}/probe");
        let evil_url = "https://evil.example/other".to_string();
        for (first, second) in [
            (valid_url.as_str(), evil_url.as_str()),
            (evil_url.as_str(), valid_url.as_str()),
        ] {
            let auth = make_nostr_auth_raw_tags(
                &keys,
                vec![
                    Tag::parse(["u", first]).unwrap(),
                    Tag::parse(["u", second]).unwrap(),
                    Tag::parse(["method", "GET"]).unwrap(),
                ],
            );
            let state = nip98_state(vec![keys.public_key().to_hex()]).await;
            let response = status_for(
                state,
                Request::builder()
                    .uri("/probe")
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "duplicate `u` tag ({first}, {second}) must be rejected on the relay path"
            );
        }
    }

    #[tokio::test]
    async fn nip98_mode_rejects_duplicate_method_tag() {
        use nostr::Tag;
        let keys = nostr::Keys::generate();
        let url = format!("https://admin.example{ADMIN_API_PREFIX}/probe");
        for (first, second) in [("GET", "POST"), ("POST", "GET")] {
            let auth = make_nostr_auth_raw_tags(
                &keys,
                vec![
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", first]).unwrap(),
                    Tag::parse(["method", second]).unwrap(),
                ],
            );
            let state = nip98_state(vec![keys.public_key().to_hex()]).await;
            let response = status_for(
                state,
                Request::builder()
                    .uri("/probe")
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, auth)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "duplicate `method` tag ({first}, {second}) must be rejected on the relay path"
            );
        }
    }

    #[tokio::test]
    async fn nip98_mode_rejects_duplicate_payload_tag() {
        use nostr::Tag;
        use sha2::{Digest, Sha256};
        let keys = nostr::Keys::generate();
        let body = br#"{"action":"dismiss"}"#;
        let path = format!("/reports/{}/resolve", Uuid::nil());
        let url = format!("https://admin.example{ADMIN_API_PREFIX}{path}");
        let valid_hex = hex::encode(Sha256::digest(body));
        let wrong_hex = "deadbeef".repeat(8);
        for (first, second) in [
            (valid_hex.as_str(), wrong_hex.as_str()),
            (wrong_hex.as_str(), valid_hex.as_str()),
        ] {
            let auth = make_nostr_auth_raw_tags(
                &keys,
                vec![
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", "POST"]).unwrap(),
                    Tag::parse(["payload", first]).unwrap(),
                    Tag::parse(["payload", second]).unwrap(),
                ],
            );
            let state = nip98_state(vec![keys.public_key().to_hex()]).await;
            let response = status_for(
                state,
                Request::builder()
                    .method("POST")
                    .uri(&path)
                    .header(header::HOST, "admin.example")
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_vec()))
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "duplicate `payload` tag ({first}, {second}) must be rejected on the relay path"
            );
        }
    }

    /// POST /reports/{id}/resolve in disabled mode → 403. Disabled mode is
    /// read-only: `authorize()` returns `NetworkTrusted`, so the act check
    /// rejects every mutation with 403.
    #[tokio::test]
    async fn mutation_routes_in_disabled_mode_return_403() {
        let state = disabled_mode_state().await;
        let id = Uuid::nil();
        let body = r#"{"action":"dismiss"}"#.as_bytes().to_vec();
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(format!("/reports/{id}/resolve"))
                .header(header::HOST, "admin.example")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "disabled mode must reject mutations"
        );
    }

    /// PATCH /feedback/{id} in disabled mode → 403.
    #[tokio::test]
    async fn feedback_status_patch_in_disabled_mode_returns_403() {
        let state = disabled_mode_state().await;
        let id = Uuid::nil();
        let body = r#"{"status":"reviewed"}"#.as_bytes().to_vec();
        let response = status_for(
            state,
            Request::builder()
                .method("PATCH")
                .uri(format!("/feedback/{id}"))
                .header(header::HOST, "admin.example")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "patch must reject disabled mode"
        );
    }

    /// GET /operators in disabled mode → 403: listing the roster is a staffing
    /// capability that requires a resolved principal, which disabled mode never
    /// grants.
    #[tokio::test]
    async fn list_operators_in_disabled_mode_returns_403() {
        let state = disabled_mode_state().await;
        let response = status_for(
            state,
            Request::builder()
                .method("GET")
                .uri("/operators")
                .header(header::HOST, "admin.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "operators must reject disabled mode"
        );
    }

    /// Staffing is Operator-only for signed callers: a DB-rostered Moderator
    /// gets 403 on every `/operators` route and writes neither the target's
    /// roster row nor its audit log, while a config Operator succeeds on the
    /// same requests. This is the only
    /// test that tells `.operator()` apart from `.act()`; unsigned and
    /// disabled-mode requests are refused by both.
    #[tokio::test]
    #[ignore = "requires Postgres — moderator DB lookup"]
    async fn moderator_cannot_access_staffing_endpoints() {
        let operator_keys = nostr::Keys::generate();
        let state = nip98_state(vec![operator_keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let moderator_keys = nostr::Keys::generate();
        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        let target_bytes = target_keys.public_key().to_bytes().to_vec();
        let grant_body = r#"{"role":"moderator"}"#.as_bytes();

        let send = |keys: &nostr::Keys, method: &str, path: &str| {
            let auth = match method {
                "GET" => make_nostr_auth(keys, path),
                "PUT" => make_nostr_auth_put(keys, path, grant_body),
                "DELETE" => make_nostr_auth_delete(keys, path),
                other => unreachable!("unexpected method {other}"),
            };
            let body = if method == "PUT" {
                Body::from(grant_body.to_vec())
            } else {
                Body::empty()
            };
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .expect("request");
            status_for(state.clone(), request)
        };
        let target_rows = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM relay_operators WHERE pubkey = $1")
                .bind(&target_bytes)
                .fetch_one(&pool)
                .await
                .expect("count roster rows")
        };
        // The target's full roster row plus its audit-row count. The target is
        // a fresh key, so scoping the audit count to it ignores concurrent tests.
        let target_snapshot = || async {
            sqlx::query_as::<_, (Option<String>, i64)>(
                "SELECT (SELECT r::text FROM relay_operators r WHERE r.pubkey = $1), \
                        (SELECT COUNT(*) FROM relay_operator_audit WHERE target_pubkey = $1)",
            )
            .bind(&target_bytes)
            .fetch_one(&pool)
            .await
            .expect("snapshot target roster and audit")
        };

        // Roster the Moderator in the DB, and the target too so DELETE has a row.
        for keys in [&moderator_keys, &target_keys] {
            let path = format!("/operators/{}", keys.public_key().to_hex());
            let granted = send(&operator_keys, "PUT", &path).await;
            assert_eq!(granted.status(), StatusCode::OK, "seed grant {path}");
        }

        let target_path = format!("/operators/{target_hex}");
        for (method, path) in [
            ("GET", "/operators"),
            ("PUT", target_path.as_str()),
            ("DELETE", target_path.as_str()),
        ] {
            let before = target_snapshot().await;
            let denied = send(&moderator_keys, method, path).await;
            assert_eq!(
                denied.status(),
                StatusCode::FORBIDDEN,
                "Moderator {method} {path} must be refused"
            );
            assert_eq!(
                target_snapshot().await,
                before,
                "refused Moderator {method} {path} must not write the roster or audit log"
            );
        }

        for (method, path) in [
            ("GET", "/operators"),
            ("PUT", target_path.as_str()),
            ("DELETE", target_path.as_str()),
        ] {
            let allowed = send(&operator_keys, method, path).await;
            assert_eq!(allowed.status(), StatusCode::OK, "Operator {method} {path}");
        }
        assert_eq!(
            target_rows().await,
            0,
            "Operator DELETE must remove the row"
        );

        let moderator_path = format!("/operators/{}", moderator_keys.public_key().to_hex());
        let cleanup = send(&operator_keys, "DELETE", &moderator_path).await;
        assert_eq!(cleanup.status(), StatusCode::OK, "cleanup revoke");
    }

    /// Config-backed pubkey upsert → 409 Conflict.
    #[tokio::test]
    async fn upsert_config_backed_pubkey_returns_409() {
        let operator_keys = nostr::Keys::generate();
        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        // Put target in config — makes it config-backed and immutable.
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys =
            vec![operator_keys.public_key().to_hex(), target_hex.clone()];
        config.relay_operator_api_origin = Some("https://admin.example".to_string());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        let path = format!("/operators/{target_hex}");
        let body = r#"{"role":"moderator"}"#.as_bytes();
        let auth_header = make_nostr_auth_put(&operator_keys, &path, body);

        let response = status_for(
            state,
            Request::builder()
                .method("PUT")
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "config-backed pubkey must return 409"
        );
    }

    /// Config-backed pubkey delete → 409 Conflict.
    #[tokio::test]
    async fn delete_config_backed_pubkey_returns_409() {
        let operator_keys = nostr::Keys::generate();
        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys =
            vec![operator_keys.public_key().to_hex(), target_hex.clone()];
        config.relay_operator_api_origin = Some("https://admin.example".to_string());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        let path = format!("/operators/{target_hex}");
        let auth_header = make_nostr_auth_delete(&operator_keys, &path);

        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "config-backed pubkey delete must return 409"
        );
    }

    /// Owner-fallback B config-backed pubkey upsert → 409.
    #[tokio::test]
    async fn upsert_owner_fallback_b_pubkey_returns_409() {
        // Owner fallback B: RELAY_OPERATOR_PUBKEYS empty, owner key is implicit operator.
        let owner_keys = nostr::Keys::generate();
        let owner_hex = owner_keys.public_key().to_hex();
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.relay_operator_pubkeys = vec![]; // activates fallback B
        config.relay_owner_pubkey = Some(owner_hex.clone());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        let state = Arc::new(state);

        // Try to upsert the owner key (config-backed via fallback B) — should return 409.
        let path = format!("/operators/{owner_hex}");
        let body = r#"{"role":"moderator"}"#.as_bytes();
        let auth_header = make_nostr_auth_put(&owner_keys, &path, body);

        let response = status_for(
            state,
            Request::builder()
                .method("PUT")
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "owner fallback B key must return 409 on upsert"
        );
    }

    /// Uppercase hex of a config-backed key must still hit the 409 on PUT: the
    /// path param is canonicalized (lowercased) before the config check, so an
    /// uppercase variant cannot skip the guard and write a shadow row.
    #[tokio::test]
    async fn upsert_uppercase_config_backed_pubkey_returns_409() {
        let operator_keys = nostr::Keys::generate();
        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        // Config stores the lowercase form (parser lowercases every entry).
        let state = nip98_state(vec![
            operator_keys.public_key().to_hex(),
            target_hex.clone(),
        ])
        .await;

        // Request the UPPERCASE variant of the same 32 bytes.
        let upper_hex = target_hex.to_ascii_uppercase();
        let path = format!("/operators/{upper_hex}");
        let body = r#"{"role":"moderator"}"#.as_bytes();
        let auth_header = make_nostr_auth_put(&operator_keys, &path, body);

        let response = status_for(
            state,
            Request::builder()
                .method("PUT")
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "uppercase variant of a config-backed key must return 409 on PUT"
        );
    }

    /// Uppercase hex of a config-backed key must still hit the 409 on DELETE.
    #[tokio::test]
    async fn delete_uppercase_config_backed_pubkey_returns_409() {
        let operator_keys = nostr::Keys::generate();
        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        let state = nip98_state(vec![
            operator_keys.public_key().to_hex(),
            target_hex.clone(),
        ])
        .await;

        let upper_hex = target_hex.to_ascii_uppercase();
        let path = format!("/operators/{upper_hex}");
        let auth_header = make_nostr_auth_delete(&operator_keys, &path);

        let response = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "uppercase variant of a config-backed key must return 409 on DELETE"
        );
    }

    /// Method-substitution: a POST credential cannot authenticate a PATCH.
    #[tokio::test]
    async fn nip98_mutation_method_substitution_returns_401() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let id = Uuid::nil();
        let body = r#"{"status":"reviewed"}"#.as_bytes();

        // Sign a PATCH credential but send as POST — method mismatch → 401.
        let auth_header = make_nostr_auth_post(&keys, &format!("/feedback/{id}"), body);

        let response = status_for(
            state,
            Request::builder()
                .method("PATCH")
                .uri(format!("/feedback/{id}"))
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "method substitution must be rejected"
        );
    }

    /// Body substitution: credential signed for one body, different body sent → 401.
    #[tokio::test]
    async fn nip98_mutation_body_substitution_returns_401() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let id = Uuid::nil();
        let original_body = r#"{"status":"reviewed"}"#.as_bytes();
        let tampered_body = r#"{"status":"archived"}"#.as_bytes();

        // Credential is signed for `original_body` but we send `tampered_body`.
        let auth_header = make_nostr_auth_patch(&keys, &format!("/feedback/{id}"), original_body);

        let response = status_for(
            state,
            Request::builder()
                .method("PATCH")
                .uri(format!("/feedback/{id}"))
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(tampered_body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "body substitution must be rejected"
        );
    }

    /// Missing payload tag on a body-bearing POST → 401.
    #[tokio::test]
    async fn nip98_mutation_missing_payload_tag_returns_401() {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag};

        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let id = Uuid::nil();
        let body = r#"{"action":"dismiss"}"#.as_bytes();

        // Sign NIP-98 for the URL and method but omit the `payload` tag.
        let url = format!("https://admin.example{ADMIN_API_PREFIX}/reports/{id}/resolve");
        let tags = vec![
            Tag::parse(["u", &url]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
            // Intentionally no payload tag.
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(&keys)
            .expect("sign");
        let json = serde_json::to_string(&event).expect("serialize");
        let auth_header = format!("Nostr {}", BASE64.encode(json.as_bytes()));

        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(format!("/reports/{id}/resolve"))
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth_header)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "missing payload tag must be rejected"
        );
    }

    // ── Phase 2: DB-backed acceptance tests ───────────────────────────────
    //
    // These tests require Postgres and are tagged #[ignore]. They exercise the
    // full enforcement state machine including racing moderators, retry
    // idempotency, and community 9044 vs processing report.
    //
    // They delegate to the DB-layer tests in buzz_db::relay_admin_actions::tests
    // which directly exercise the state machine functions, proving the contracts
    // Paul's dispatch requires without needing the full HTTP stack.

    #[tokio::test]
    #[ignore = "requires Postgres — racing moderators, exactly one claim"]
    async fn racing_moderators_one_succeeds_one_gets_409() {
        // Covered by buzz_db relay_admin_actions::tests::racing_moderators_exactly_one_claim_one_conflict
        // Run: cargo test -p buzz-db relay_admin_actions::tests::racing -- --ignored
        //
        // Two concurrent POST /reports/{id}/resolve with different request_ids
        // against the same open report. Exactly one must succeed (200) and one
        // must return 409 (report not open). No orphan audit row.
        //
        // At the DB level: claim_report with two concurrent UUIDs on the same report_id.
        // FOR UPDATE row lock ensures serial execution; first commit wins, second
        // returns NotOpen. moderation_actions must have exactly 1 row.
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let community_id = {
            let id = uuid::Uuid::new_v4();
            let host = format!("admin-racing-test-{}.example", id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(id)
                .bind(host)
                .execute(&pool)
                .await
                .expect("insert community");
            id
        };
        let report_id = {
            let row = sqlx::query(
                r#"
                INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id)
                VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
                RETURNING id
                "#,
            )
            .bind(community_id)
            .bind({
                // report_event_id requires 32 bytes (Nostr event ID length).
                // Duplicate the UUID bytes to fill the 32-byte requirement.
                let uid = uuid::Uuid::new_v4();
                uid.as_bytes().iter().chain(uid.as_bytes().iter()).copied().collect::<Vec<u8>>()
            })
            .bind(vec![0u8; 32])
            .bind(vec![1u8; 32])
            .fetch_one(&pool)
            .await
            .expect("insert report");
            row.try_get::<uuid::Uuid, _>("id").expect("id")
        };

        let actor = vec![2u8; 32];
        let target = vec![1u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let req_a = uuid::Uuid::new_v4();
        let req_b = uuid::Uuid::new_v4();

        let claim = |request_id: uuid::Uuid,
                     pool: sqlx::PgPool,
                     actor: Vec<u8>,
                     target: Vec<u8>| async move {
            buzz_db::relay_admin_actions::claim_report(
                &pool,
                cid,
                report_id,
                request_id,
                &actor,
                "operator",
                "ban",
                None,
                None,
                "resolve:ban",
                "relay_operator",
                Some(&target),
                None,
                None,
            )
            .await
            .expect("claim_report")
        };

        let (ra, rb) = tokio::join!(
            claim(req_a, pool.clone(), actor.clone(), target.clone()),
            claim(req_b, pool.clone(), actor.clone(), target.clone()),
        );

        let outcomes = [&ra, &rb];
        let claimed_count = outcomes
            .iter()
            .filter(|r| matches!(r, buzz_db::relay_admin_actions::ClaimResult::Claimed(_)))
            .count();
        let conflict_count = outcomes
            .iter()
            .filter(|r| matches!(r, buzz_db::relay_admin_actions::ClaimResult::NotOpen(_)))
            .count();
        assert_eq!(claimed_count, 1, "exactly one claim must succeed");
        assert_eq!(conflict_count, 1, "exactly one must be rejected");

        let audit_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(audit_count, 1, "no orphan audit row");
    }

    #[tokio::test]
    #[ignore = "requires Postgres — same request_id retry returns existing action record"]
    async fn same_request_id_retry_returns_existing_action() {
        // Two POST /reports/{id}/resolve calls with the same requestId UUID.
        // Both should return 200 with the same actionId.
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let community_id = {
            let id = uuid::Uuid::new_v4();
            let host = format!("admin-idempotent-test-{}.example", id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(id)
                .bind(host)
                .execute(&pool)
                .await
                .expect("insert community");
            id
        };
        let report_id = {
            let row = sqlx::query(
                r#"
                INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id)
                VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
                RETURNING id
                "#,
            )
            .bind(community_id)
            .bind({
                // report_event_id requires 32 bytes (Nostr event ID length).
                // Duplicate the UUID bytes to fill the 32-byte requirement.
                let uid = uuid::Uuid::new_v4();
                uid.as_bytes().iter().chain(uid.as_bytes().iter()).copied().collect::<Vec<u8>>()
            })
            .bind(vec![0u8; 32])
            .bind(vec![1u8; 32])
            .fetch_one(&pool)
            .await
            .expect("insert report");
            row.try_get::<uuid::Uuid, _>("id").expect("id")
        };

        let actor = vec![2u8; 32];
        let target = vec![1u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let request_id = uuid::Uuid::new_v4();

        let first = buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            request_id,
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("first claim");
        let first_id = match first {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let second = buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            request_id,
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("second claim");
        let second_id = match second {
            buzz_db::relay_admin_actions::ClaimResult::AlreadyClaimed(a) => a.id,
            other => panic!("expected AlreadyClaimed, got {other:?}"),
        };

        assert_eq!(
            first_id, second_id,
            "same request_id must return same action id"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — community 9044 against processing report fails cleanly"]
    async fn community_9044_against_processing_report_fails_cleanly() {
        // A community 9044 event against a processing report must fail the CAS
        // on status='open' and return an error. The enforcement must not be duplicated.
        //
        // resolve_report_decision_atomic CASes on status='open'; if the report is
        // already 'processing', the transaction rolls back with no audit row.
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let community_id = {
            let id = uuid::Uuid::new_v4();
            let host = format!("admin-9044-test-{}.example", id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(id)
                .bind(host)
                .execute(&pool)
                .await
                .expect("insert community");
            id
        };
        let report_id = {
            let row = sqlx::query(
                r#"
                INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id)
                VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
                RETURNING id
                "#,
            )
            .bind(community_id)
            .bind({
                // report_event_id requires 32 bytes (Nostr event ID length).
                // Duplicate the UUID bytes to fill the 32-byte requirement.
                let uid = uuid::Uuid::new_v4();
                uid.as_bytes().iter().chain(uid.as_bytes().iter()).copied().collect::<Vec<u8>>()
            })
            .bind(vec![0u8; 32])
            .bind(vec![1u8; 32])
            .fetch_one(&pool)
            .await
            .expect("insert report");
            row.try_get::<uuid::Uuid, _>("id").expect("id")
        };

        let actor = vec![2u8; 32];
        let target = vec![1u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // HTTP enforcement claim moves report to 'processing'.
        let _ = buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("enforcement claim");

        // Community 9044 (decision-only) against the now-processing report must fail.
        let result = buzz_db::relay_admin_actions::resolve_report_decision_atomic(
            &pool,
            cid,
            report_id,
            "dismissed",
            "dismiss_report",
            &actor,
            "community",
            Some(&target),
            None,
            None,
            None,
        )
        .await
        .expect("decision-only attempt");

        assert!(!result, "9044 against processing report must fail the CAS");

        // Only one audit row — from the enforcement claim.
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(count, 1, "no duplicate audit rows from failed 9044");
    }

    #[tokio::test]
    #[ignore = "requires Postgres — cancel rejected after mutation success"]
    async fn cancel_after_mutation_success_is_rejected() {
        // After an enforcement action reaches mutation_committed step_marker,
        // attempting to cancel the action record must fail (cancel is only
        // legal pre-mutation).
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let community_id = {
            let id = uuid::Uuid::new_v4();
            let host = format!("admin-cancel-test-{}.example", id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(id)
                .bind(host)
                .execute(&pool)
                .await
                .expect("insert community");
            id
        };
        let report_id = {
            let row = sqlx::query(
                r#"
                INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id)
                VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
                RETURNING id
                "#,
            )
            .bind(community_id)
            .bind({
                // report_event_id requires 32 bytes (Nostr event ID length).
                // Duplicate the UUID bytes to fill the 32-byte requirement.
                let uid = uuid::Uuid::new_v4();
                uid.as_bytes().iter().chain(uid.as_bytes().iter()).copied().collect::<Vec<u8>>()
            })
            .bind(vec![0u8; 32])
            .bind(vec![1u8; 32])
            .fetch_one(&pool)
            .await
            .expect("insert report");
            row.try_get::<uuid::Uuid, _>("id").expect("id")
        };

        let actor = vec![2u8; 32];
        let target = vec![1u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let _ = buzz_db::relay_admin_actions::commit_mutation_step(&pool, action_id)
            .await
            .expect("commit_mutation_step");

        let cancelled = buzz_db::relay_admin_actions::cancel_action(
            &pool,
            action_id,
            cid,
            report_id,
            &[0_u8; 32],
        )
        .await
        .expect("cancel_action");
        assert!(
            !cancelled,
            "cancel after mutation_committed must be rejected"
        );
    }

    // ── Item 9: HTTP → DB wiring for the reopen and cancel routes ─────────────
    //
    // reopen and cancel touch only `state.db` (no enforcement stack, Redis, or
    // media), so a full `router().oneshot()` drive with nip98 auth exercises the
    // real HTTP → handler → tenant-bind → DB path and reads the durable evidence
    // back. This is the seeded action→HTTP→DB matrix for the two new routes.

    /// Seed a community whose host is `admin.example` (the nip98 test host) plus
    /// one report in the given status. Returns the report id.
    async fn seed_admin_host_report(pool: &sqlx::PgPool, status: &str) -> Uuid {
        // The nip98 test host must resolve to a community, so bind_community in
        // the handler succeeds. `communities.host` is uniquely indexed on
        // lower(host), so reuse an existing row rather than racing an insert.
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM communities WHERE lower(host) = 'admin.example'")
                .fetch_optional(pool)
                .await
                .expect("lookup admin.example community");
        let community_id = match existing {
            Some(id) => id,
            // ON CONFLICT + re-select: parallel seed callers race to insert the
            // shared admin.example community; the loser's insert is a no-op and
            // it reads the winner's row rather than hitting the unique index.
            None => {
                sqlx::query(
                    "INSERT INTO communities (id, host) VALUES (gen_random_uuid(), 'admin.example') \
                     ON CONFLICT DO NOTHING",
                )
                .execute(pool)
                .await
                .expect("seed admin.example community");
                sqlx::query_scalar("SELECT id FROM communities WHERE lower(host) = 'admin.example'")
                    .fetch_one(pool)
                    .await
                    .expect("read admin.example community")
            }
        };

        let uid = Uuid::new_v4();
        let event_id: Vec<u8> = uid
            .as_bytes()
            .iter()
            .chain(uid.as_bytes().iter())
            .copied()
            .collect();
        let report_id: Uuid = sqlx::query_scalar(
            r#"
            INSERT INTO moderation_reports (
                community_id, report_event_id, reporter_pubkey, target_kind,
                target_pubkey, report_type, status
            , channel_id) VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', $5, '00000000-0000-0000-0000-000000000000'::uuid)
            RETURNING id
            "#,
        )
        .bind(community_id)
        .bind(event_id)
        .bind(vec![0u8; 32])
        .bind(vec![1u8; 32])
        .bind(status)
        .fetch_one(pool)
        .await
        .expect("seed report");
        report_id
    }

    /// Read `GET /reports` (optionally with a query string) in NIP-98 mode and
    /// return the report ids present in the response body.
    async fn list_report_ids(
        state: Arc<crate::state::AppState>,
        keys: &nostr::Keys,
        query: &str,
    ) -> std::collections::HashSet<Uuid> {
        let path = format!("/reports{query}");
        let auth = make_nostr_auth(keys, &path);
        let response = status_for(
            state,
            Request::builder()
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "GET {path}");
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("read body");
        let reports: Vec<serde_json::Value> =
            serde_json::from_slice(&bytes).expect("parse reports");
        reports
            .into_iter()
            .map(|r| {
                r.get("id")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .expect("report id")
            })
            .collect()
    }

    /// `GET /reports` with no `status` defaults to the escalated-only backstop:
    /// an escalated report appears, an open one does not.
    #[tokio::test]
    #[ignore = "requires Postgres — report listing defaults to escalated-only"]
    async fn reports_default_lists_escalated_only() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let escalated = seed_admin_host_report(&pool, "escalated").await;
        let open = seed_admin_host_report(&pool, "open").await;

        let ids = list_report_ids(state, &keys, "").await;
        assert!(
            ids.contains(&escalated),
            "escalated report must appear in the default backstop view"
        );
        assert!(
            !ids.contains(&open),
            "open report must be hidden from the escalated-only default view"
        );
    }

    /// `scope=all` restores full visibility for platform-safety/legal review:
    /// both escalated and open reports appear.
    #[tokio::test]
    #[ignore = "requires Postgres — scope=all restores full visibility"]
    async fn reports_scope_all_lists_every_status() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let escalated = seed_admin_host_report(&pool, "escalated").await;
        let open = seed_admin_host_report(&pool, "open").await;

        let ids = list_report_ids(state, &keys, "?scope=all").await;
        assert!(
            ids.contains(&escalated) && ids.contains(&open),
            "scope=all must list reports regardless of status"
        );
    }

    /// An explicit `status=` filter is honored unchanged and overrides the
    /// escalated-only default: `status=open` shows the open report, not the
    /// escalated one.
    #[tokio::test]
    #[ignore = "requires Postgres — explicit status filter overrides the default"]
    async fn reports_explicit_status_filter_overrides_default() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let escalated = seed_admin_host_report(&pool, "escalated").await;
        let open = seed_admin_host_report(&pool, "open").await;

        let ids = list_report_ids(state, &keys, "?status=open").await;
        assert!(
            ids.contains(&open),
            "explicit status=open must return the open report"
        );
        assert!(
            !ids.contains(&escalated),
            "explicit status=open must not return escalated reports"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — reopen HTTP route drives the DB"]
    async fn reopen_route_returns_report_to_open_and_writes_audit_row() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let report_id = seed_admin_host_report(&pool, "resolved").await;

        let request_id = Uuid::new_v4();
        let body = serde_json::json!({ "requestId": request_id }).to_string();
        let path = format!("/reports/{report_id}/reopen");
        let auth = make_nostr_auth_post(&keys, &path, body.as_bytes());
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(json["status"], "open");

        // DB evidence: report is open and a succeeded reopen audit row exists.
        let status: String =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("read status");
        assert_eq!(status, "open");
        let (action, state_col): (String, String) = sqlx::query_as(
            "SELECT action, state FROM relay_admin_actions WHERE report_id = $1 AND request_id = $2",
        )
        .bind(report_id)
        .bind(request_id)
        .fetch_one(&pool)
        .await
        .expect("reopen audit row");
        assert_eq!(
            (action.as_str(), state_col.as_str()),
            ("reopen", "succeeded")
        );

        cleanup_admin_host_report(&pool, report_id).await;
    }

    /// Read-write NIP-98 acceptance: a config-rostered operator's signed dismiss
    /// succeeds (200) and attributes the decision to the operator's own key —
    /// the never-NULL actor invariant holds, now bound to a distinct human
    /// operator rather than the relay identity.
    #[tokio::test]
    #[ignore = "requires Postgres — nip98 dismiss drives the DB"]
    async fn nip98_operator_dismiss_succeeds_attributed_to_operator() {
        let operator_keys = nostr::Keys::generate();
        let operator_bytes = operator_keys.public_key().to_bytes();
        let state = nip98_state(vec![operator_keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let report_id = seed_admin_host_report(&pool, "open").await;

        // Unique per-invocation correlation: `reason` flows to the audit row's
        // `public_reason`, so it uniquely identifies THIS dismiss even on a
        // reused DB where prior runs left `moderation_actions` rows with the
        // same community + target. cleanup_admin_host_report deletes the report
        // but not its audit row, so an unfenced query is order-dependent.
        let correlation = Uuid::new_v4().to_string();
        let body = serde_json::json!({ "action": "dismiss", "reason": correlation }).to_string();
        let path = format!("/reports/{report_id}/resolve");
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_post(&operator_keys, &path, body.as_bytes()),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "nip98 operator must accept mutations"
        );

        // DB evidence: report dismissed and attributed to the operator key.
        let (status, resolved_by): (String, Option<Vec<u8>>) =
            sqlx::query_as("SELECT status, resolved_by FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("read report");
        assert_eq!(status, "dismissed");
        assert_eq!(
            resolved_by.as_deref(),
            Some(operator_bytes.as_slice()),
            "dismiss must be attributed to the authenticated operator key"
        );

        // Fence on the unique correlation so a stray row from another run can
        // never satisfy the assertion. Production writes the dismiss decision
        // as `dismiss_report` (via `enforcement_audit_action`), not `dismiss`.
        let (actor, authority): (Vec<u8>, String) = sqlx::query_as(
            "SELECT actor_pubkey, actor_authority FROM moderation_actions WHERE community_id = \
             (SELECT id FROM communities WHERE lower(host) = 'admin.example') \
             AND action = 'dismiss_report' AND public_reason = $1",
        )
        .bind(&correlation)
        .fetch_one(&pool)
        .await
        .expect("read audit row");
        assert_eq!(
            actor,
            operator_bytes.to_vec(),
            "audit row actor must be the authenticated operator key"
        );
        assert_eq!(
            authority, "relay_operator",
            "nip98 operator dismiss must record relay_operator authority"
        );

        // Remove the audit row this test left behind (cleanup_admin_host_report
        // only deletes the report), keeping the DB hermetic for repeat runs.
        sqlx::query("DELETE FROM moderation_actions WHERE public_reason = $1")
            .bind(&correlation)
            .execute(&pool)
            .await
            .expect("delete audit row");
        cleanup_admin_host_report(&pool, report_id).await;
    }

    /// Audit seam through the real HTTP handlers: an authenticated NIP-98 PUT
    /// then DELETE of a non-config target must write audit rows attributing the
    /// AUTHENTICATED operator as actor, with the correct op/pre/new, coupled to
    /// the roster state. Mutation-deleting either audit INSERT (or moving it out
    /// of the transaction) breaks these assertions — the coverage the
    /// #[ignore]d unit test could not give at the request seam.
    #[tokio::test]
    #[ignore = "requires Postgres — NIP-98 staffing writes attributed audit rows"]
    async fn nip98_staffing_put_and_delete_write_attributed_audit_rows() {
        let operator_keys = nostr::Keys::generate();
        let operator_bytes = operator_keys.public_key().to_bytes().to_vec();
        // Only the operator is config-backed (Operator role); the target is a
        // fresh, mutable, non-config key.
        let state = nip98_state(vec![operator_keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let target_keys = nostr::Keys::generate();
        let target_hex = target_keys.public_key().to_hex();
        let target_bytes = target_keys.public_key().to_bytes().to_vec();

        // PUT (grant moderator).
        let path = format!("/operators/{target_hex}");
        let put_body = r#"{"role":"moderator"}"#.as_bytes();
        let put = status_for(
            state.clone(),
            Request::builder()
                .method("PUT")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_put(&operator_keys, &path, put_body),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(put_body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(put.status(), StatusCode::OK, "grant PUT must succeed");

        // Grant audit row: actor is the authenticated operator, prev NULL.
        let grant: (Vec<u8>, String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT actor_pubkey, op, prev_role, new_role FROM relay_operator_audit \
             WHERE target_pubkey = $1 ORDER BY seq ASC",
        )
        .bind(&target_bytes)
        .fetch_one(&pool)
        .await
        .expect("read grant audit row");
        assert_eq!(
            grant.0, operator_bytes,
            "audit actor must be the authenticated operator"
        );
        assert_eq!(
            (grant.1.as_str(), grant.2.as_deref(), grant.3.as_deref()),
            ("grant", None, Some("moderator")),
            "grant audit row op/prev/new"
        );

        // DELETE (revoke), signed for the same path.
        let del = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_delete(&operator_keys, &path),
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(del.status(), StatusCode::OK, "revoke DELETE must succeed");

        // Roster row gone, and a revoke audit row attributed to the operator.
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM relay_operators WHERE pubkey = $1")
                .bind(&target_bytes)
                .fetch_one(&pool)
                .await
                .expect("count roster rows");
        assert_eq!(remaining, 0, "DELETE must remove the roster row");

        let revoke: (Vec<u8>, String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT actor_pubkey, op, prev_role, new_role FROM relay_operator_audit \
             WHERE target_pubkey = $1 AND op = 'revoke'",
        )
        .bind(&target_bytes)
        .fetch_one(&pool)
        .await
        .expect("read revoke audit row");
        assert_eq!(
            revoke.0, operator_bytes,
            "revoke audit actor must be the authenticated operator"
        );
        assert_eq!(
            (revoke.1.as_str(), revoke.2.as_deref(), revoke.3.as_deref()),
            ("revoke", Some("moderator"), None),
            "revoke audit row op/prev/new"
        );
    }

    /// Timeout bound at the HTTP seam: adversarial `expirationSecs` through the
    /// real POST /reports/{id}/resolve route must return a clean 400 and leave
    /// the report `open` — never panic, never claim it into `processing`.
    /// Bypassing `compute_timeout_until` in the handler would regress these.
    #[tokio::test]
    #[ignore = "requires Postgres — adversarial expirationSecs rejected at the resolve route"]
    async fn resolve_route_rejects_adversarial_expiration_and_leaves_report_open() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        // 0, over-cap, i64::MAX magnitude, and a value that casts to a negative
        // i64 (wrapped-past-expiry) — all must reject before any state change.
        let adversarial: [u64; 4] = [
            0,
            MAX_TIMEOUT_SECS + 1,
            i64::MAX as u64,
            (i64::MAX as u64) + 1,
        ];
        for secs in adversarial {
            let report_id = seed_admin_host_report(&pool, "open").await;
            // Kick needs a channel-scoped report.
            sqlx::query(
                "WITH ch AS (INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
                 SELECT gen_random_uuid(), community_id, 'staff-guard-' || $1::uuid::text, 'stream', 'open', $2 \
                 FROM moderation_reports WHERE id = $1 RETURNING id) \
                 UPDATE moderation_reports SET channel_id = (SELECT id FROM ch) WHERE id = $1",
            )
            .bind(report_id).bind([2u8; 32].as_slice()).execute(&pool).await.unwrap();
            let path = format!("/reports/{report_id}/resolve");
            let body = serde_json::json!({
                "action": "timeout",
                "requestId": Uuid::new_v4(),
                "expirationSecs": secs,
            })
            .to_string();
            let response = status_for(
                state.clone(),
                Request::builder()
                    .method("POST")
                    .uri(&path)
                    .header(header::HOST, "admin.example")
                    .header(
                        header::AUTHORIZATION,
                        make_nostr_auth_post(&keys, &path, body.as_bytes()),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "expirationSecs={secs} must be a clean 400"
            );

            let status: String =
                sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                    .bind(report_id)
                    .fetch_one(&pool)
                    .await
                    .expect("read report status");
            assert_eq!(
                status, "open",
                "expirationSecs={secs} must leave the report open"
            );

            cleanup_admin_host_report(&pool, report_id).await;
        }
    }

    /// Canonical persistence at the HTTP seam: a mixed-case NON-config target
    /// must persist under one canonical (lowercase) identity — lowercase in the
    /// response body, exactly one binary DB row — and a DELETE through a
    /// different casing must resolve to that same row.
    #[tokio::test]
    #[ignore = "requires Postgres — mixed-case staffing normalizes to one canonical row"]
    async fn mixed_case_non_config_staffing_normalizes_to_one_row() {
        let operator_keys = nostr::Keys::generate();
        let state = nip98_state(vec![operator_keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let target_keys = nostr::Keys::generate();
        let lower_hex = target_keys.public_key().to_hex();
        let target_bytes = target_keys.public_key().to_bytes().to_vec();
        // Mixed case: upper the first half, keep the rest lower.
        let mixed_hex = {
            let (a, b) = lower_hex.split_at(32);
            format!("{}{}", a.to_ascii_uppercase(), b)
        };

        // PUT under the mixed-case path.
        let put_path = format!("/operators/{mixed_hex}");
        let put_body = r#"{"role":"moderator"}"#.as_bytes();
        let put = status_for(
            state.clone(),
            Request::builder()
                .method("PUT")
                .uri(&put_path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_put(&operator_keys, &put_path, put_body),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(put_body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(put.status(), StatusCode::OK, "mixed-case PUT must succeed");
        let put_json: serde_json::Value = {
            let bytes = axum::body::to_bytes(put.into_body(), 4096)
                .await
                .expect("body");
            serde_json::from_slice(&bytes).expect("json")
        };
        assert_eq!(
            put_json["pubkey"], lower_hex,
            "response body must echo the canonical lowercase pubkey"
        );

        // Exactly one binary row for the 32 bytes.
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM relay_operators WHERE pubkey = $1")
                .bind(&target_bytes)
                .fetch_one(&pool)
                .await
                .expect("count roster rows");
        assert_eq!(
            rows, 1,
            "mixed-case PUT must write exactly one canonical row"
        );

        // DELETE through a DIFFERENT casing (all lowercase) resolves the same row.
        let del_path = format!("/operators/{lower_hex}");
        let del = status_for(
            state,
            Request::builder()
                .method("DELETE")
                .uri(&del_path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_delete(&operator_keys, &del_path),
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(
            del.status(),
            StatusCode::OK,
            "DELETE through a different casing must hit the same row"
        );
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM relay_operators WHERE pubkey = $1")
                .bind(&target_bytes)
                .fetch_one(&pool)
                .await
                .expect("count roster rows");
        assert_eq!(remaining, 0, "the canonical row must be removed");
    }

    /// Contract seam: PUT /operators/{pubkey} must return the effective
    /// `OperatorEntry` (camelCase `effectiveRole` + `sources`), not a bare
    /// `{pubkey, role}` — the desktop types the result as `AdminOperatorDto`.
    /// Exercises the real HTTP handler so a regression to inline `json!` would
    /// drop `effectiveRole`/`sources` and fail here. The uppercase-path PUT pins
    /// that the echoed pubkey is canonicalized to lowercase.
    #[tokio::test]
    #[ignore = "requires Postgres — PUT /operators returns the effective OperatorEntry"]
    async fn upsert_operator_returns_effective_operator_entry() {
        let operator_keys = nostr::Keys::generate();
        let state = nip98_state(vec![operator_keys.public_key().to_hex()]).await;

        let target_keys = nostr::Keys::generate();
        let lower_hex = target_keys.public_key().to_hex();

        // PUT a moderator grant on a fresh, non-config key.
        let path = format!("/operators/{lower_hex}");
        let put_body = r#"{"role":"moderator"}"#.as_bytes();
        let put = status_for(
            state.clone(),
            Request::builder()
                .method("PUT")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_put(&operator_keys, &path, put_body),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(put_body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(put.status(), StatusCode::OK, "grant PUT must succeed");
        let put_json: serde_json::Value = {
            let bytes = axum::body::to_bytes(put.into_body(), 4096)
                .await
                .expect("body");
            serde_json::from_slice(&bytes).expect("json")
        };
        assert_eq!(
            put_json["pubkey"], lower_hex,
            "response echoes the canonical lowercase pubkey"
        );
        assert_eq!(
            put_json["effectiveRole"], "moderator",
            "response carries the effective role"
        );
        assert_eq!(
            put_json["sources"],
            serde_json::json!(["db"]),
            "a non-config grant resolves to the db source only"
        );

        // Idempotent re-PUT through an uppercase path: the echoed pubkey must
        // still be lowercased even though the path param is uppercase.
        let upper_path = format!("/operators/{}", lower_hex.to_ascii_uppercase());
        let upper = status_for(
            state,
            Request::builder()
                .method("PUT")
                .uri(&upper_path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_put(&operator_keys, &upper_path, put_body),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(put_body.to_vec()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            upper.status(),
            StatusCode::OK,
            "uppercase-path PUT must succeed"
        );
        let upper_json: serde_json::Value = {
            let bytes = axum::body::to_bytes(upper.into_body(), 4096)
                .await
                .expect("body");
            serde_json::from_slice(&bytes).expect("json")
        };
        assert_eq!(
            upper_json["pubkey"], lower_hex,
            "uppercase path param must be canonicalized to lowercase in the response"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — reopen of an open report is 409"]
    async fn reopen_route_rejects_non_terminal_report_with_409() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let report_id = seed_admin_host_report(&pool, "open").await;

        let body = serde_json::json!({ "requestId": Uuid::new_v4() }).to_string();
        let path = format!("/reports/{report_id}/reopen");
        let auth = make_nostr_auth_post(&keys, &path, body.as_bytes());
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);

        cleanup_admin_host_report(&pool, report_id).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres — cancel HTTP route drives the DB"]
    async fn cancel_route_returns_open_and_embeds_the_cancelled_action_dto() {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");
        let report_id = seed_admin_host_report(&pool, "open").await;
        let community_id: Uuid =
            sqlx::query_scalar("SELECT community_id FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("community id");
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Claim → fail (pre-mutation) leaves a cancellable failed action.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            Uuid::new_v4(),
            &[2u8; 32],
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&[1u8; 32]),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        // pending → enforcing → failed (pre-mutation): the only cancellable state.
        buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire_action_lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        assert!(
            buzz_db::relay_admin_actions::record_failure(&pool, action_id, lease_token, "boom")
                .await
                .expect("record_failure"),
            "record_failure must update the row while the lease is held"
        );
        let body = serde_json::json!({ "actionId": action_id }).to_string();
        let path = format!("/reports/{report_id}/cancel");
        let auth = make_nostr_auth_post(&keys, &path, body.as_bytes());
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .expect("body");
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(json["status"], "open");
        // The last-look DTO embeds the just-cancelled action with status cancelled,
        // attributed to the signing operator.
        assert_eq!(json["activeAction"]["id"], action_id.to_string());
        assert_eq!(json["activeAction"]["status"], "cancelled");
        assert_eq!(
            json["activeAction"]["cancelledBy"],
            keys.public_key().to_hex(),
            "cancel must be attributed to the signing principal"
        );

        // DB evidence: action is cancelled, attributed, and the report is back to open.
        let (state_col, cancelled_by, report_status): (String, Option<Vec<u8>>, String) =
            sqlx::query_as(
                r#"
            SELECT a.state, a.cancelled_by, r.status
            FROM relay_admin_actions a
            JOIN moderation_reports r ON r.id = a.report_id
            WHERE a.id = $1
            "#,
            )
            .bind(action_id)
            .fetch_one(&pool)
            .await
            .expect("read action + report");
        assert_eq!(state_col, "cancelled");
        assert_eq!(
            cancelled_by.map(hex::encode),
            Some(keys.public_key().to_hex()),
            "cancelled_by must persist the acting principal"
        );
        assert_eq!(report_status, "open");

        cleanup_admin_host_report(&pool, report_id).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres — cross-report cancel is rejected without side effects"]
    async fn cancel_route_rejects_cross_report_action_id_with_409_and_no_side_effects() {
        // Ownership fence: POST /reports/A/cancel {actionId: B's action} must be
        // rejected (409) and leave BOTH reports and BOTH actions untouched. The
        // two reports share a community, so only the report_id fence — not the
        // community fence — can block this: it is the sharper negative case.
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        // Two reports on the same admin.example community, each driven to
        // `processing` with its own distinct pre-mutation `failed` action.
        let report_a = seed_admin_host_report(&pool, "open").await;
        let report_b = seed_admin_host_report(&pool, "open").await;
        let community_id: Uuid =
            sqlx::query_scalar("SELECT community_id FROM moderation_reports WHERE id = $1")
                .bind(report_a)
                .fetch_one(&pool)
                .await
                .expect("community id");
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        let seed_failed_action = |report_id: Uuid| {
            let pool = pool.clone();
            async move {
                let action_id = match buzz_db::relay_admin_actions::claim_report(
                    &pool,
                    cid,
                    report_id,
                    Uuid::new_v4(),
                    &[2u8; 32],
                    "operator",
                    "ban",
                    None,
                    None,
                    "resolve:ban",
                    "relay_operator",
                    Some(&[1u8; 32]),
                    None,
                    None,
                )
                .await
                .expect("claim")
                {
                    buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
                    other => panic!("expected Claimed, got {other:?}"),
                };
                buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
                    .await
                    .expect("begin_enforcing");
                let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
                let lease_token = match buzz_db::relay_admin_actions::acquire_action_lease(
                    &pool,
                    action_id,
                    lease_until,
                )
                .await
                .expect("acquire_action_lease")
                {
                    buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                    other => panic!("expected Acquired, got {other:?}"),
                };
                buzz_db::relay_admin_actions::record_failure(&pool, action_id, lease_token, "boom")
                    .await
                    .expect("record_failure");
                action_id
            }
        };
        let action_a = seed_failed_action(report_a).await;
        let action_b = seed_failed_action(report_b).await;

        // Cross-report cancel: cancel report A citing report B's action id.
        let body = serde_json::json!({ "actionId": action_b }).to_string();
        let path = format!("/reports/{report_a}/cancel");
        let auth = make_nostr_auth_post(&keys, &path, body.as_bytes());
        let response = status_for(
            state,
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "cross-report cancel must be 409"
        );

        // No side effects: both reports still `processing` pointing at their own
        // action, and both actions still `failed`.
        let read_state = |report_id: Uuid, action_id: Uuid| {
            let pool = pool.clone();
            async move {
                let (r_status, r_active): (String, Option<Uuid>) = sqlx::query_as(
                    "SELECT status, active_action_id FROM moderation_reports WHERE id = $1",
                )
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("read report");
                let a_state: String =
                    sqlx::query_scalar("SELECT state FROM relay_admin_actions WHERE id = $1")
                        .bind(action_id)
                        .fetch_one(&pool)
                        .await
                        .expect("read action");
                (r_status, r_active, a_state)
            }
        };
        let (a_status, a_active, a_action_state) = read_state(report_a, action_a).await;
        let (b_status, b_active, b_action_state) = read_state(report_b, action_b).await;
        assert_eq!(
            (a_status.as_str(), a_active, a_action_state.as_str()),
            ("processing", Some(action_a), "failed"),
            "report A and its action must be unchanged"
        );
        assert_eq!(
            (b_status.as_str(), b_active, b_action_state.as_str()),
            ("processing", Some(action_b), "failed"),
            "report B and its action must be unchanged — B is the cancel victim guarded against"
        );

        cleanup_admin_host_report(&pool, report_a).await;
        cleanup_admin_host_report(&pool, report_b).await;
    }

    async fn cleanup_admin_host_report(pool: &sqlx::PgPool, report_id: Uuid) {
        sqlx::query("DELETE FROM relay_admin_actions WHERE report_id = $1")
            .bind(report_id)
            .execute(pool)
            .await
            .expect("delete actions");
        sqlx::query("DELETE FROM moderation_reports WHERE id = $1")
            .bind(report_id)
            .execute(pool)
            .await
            .expect("delete report");
    }

    #[tokio::test]
    #[ignore = "requires Postgres — worker crash re-drive convergence"]
    async fn worker_crash_redrive_converges_to_exactly_one_enforcement() {
        // Simulate a crash after mutation_committed but before finalization.
        // Re-drive from persisted step state must produce exactly one
        // enforcement, one report transition, one audit chain, one reporter notice.
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect to test DB");

        let community_id = {
            let id = uuid::Uuid::new_v4();
            let host = format!("admin-redrive-test-{}.example", id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(id)
                .bind(host)
                .execute(&pool)
                .await
                .expect("insert community");
            id
        };
        let report_id = {
            let row = sqlx::query(
                r#"
                INSERT INTO moderation_reports (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type, channel_id)
                VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
                RETURNING id
                "#,
            )
            .bind(community_id)
            .bind({
                // report_event_id requires 32 bytes (Nostr event ID length).
                // Duplicate the UUID bytes to fill the 32-byte requirement.
                let uid = uuid::Uuid::new_v4();
                uid.as_bytes().iter().chain(uid.as_bytes().iter()).copied().collect::<Vec<u8>>()
            })
            .bind(vec![0u8; 32])
            .bind(vec![1u8; 32])
            .fetch_one(&pool)
            .await
            .expect("insert report");
            row.try_get::<uuid::Uuid, _>("id").expect("id")
        };

        let actor = vec![2u8; 32];
        let target = vec![1u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let _ = buzz_db::relay_admin_actions::commit_mutation_step(&pool, action_id)
            .await
            .expect("commit_mutation_step");

        // Simulate crash-before-finalization: re-load action.
        let reloaded = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(reloaded.step_marker.as_deref(), Some("mutation_committed"));
        assert_eq!(reloaded.state, "enforcing");

        // Re-drive: finalize from persisted state (step_marker present → skip mutation).
        let finalized = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&actor),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize_success");
        assert!(finalized, "re-drive must finalize to succeeded");

        // Second finalize call must be idempotent (CAS fails but action is succeeded).
        let second_finalize = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&actor),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("second finalize_success");
        assert!(
            !second_finalize,
            "second finalize must return false (already succeeded)"
        );

        // Report is resolved.
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_optional(&pool)
                .await
                .expect("fetch report");
        assert_eq!(status.as_deref(), Some("resolved"));

        // Deliveries are queued in the finalize_success transaction (success-gated delivery).
        // They stay pending until the worker runs; they must exist so it can deliver them.
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' \
             AND state = 'pending' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count queued deliveries");
        assert!(
            queued > 0,
            "outbox must have rows for reporter_notice delivery"
        );

        // Exactly one audit row.
        let audit_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("count audit");
        assert_eq!(audit_count, 1, "exactly one audit row after re-drive");
    }

    // ── E2E state-machine tests through the production driver/workers ─────────
    //
    // These tests drive through the actual production code paths:
    // `resolve_report_with_enforcement` (claim + drive_enforcement + finalize),
    // `drive_enforcement_pub` (action recovery worker re-drive path), and the
    // outbox retry mechanics. They require a live Postgres instance.

    /// Build an AppState wired to the given pool. Used by the e2e driver tests so
    /// they share the same DB connection the test fixtures wrote to.
    async fn state_from_pool(pool: sqlx::PgPool) -> Arc<crate::state::AppState> {
        state_from_pool_with_redis(pool, "redis://127.0.0.1:1").await
    }

    /// [`state_from_pool`] publishing to the Redis at `redis_url`, for tests
    /// that read what a delivery fans out.
    async fn state_from_pool_with_redis(
        pool: sqlx::PgPool,
        redis_url: &str,
    ) -> Arc<crate::state::AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = redis_url.to_string();
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Disabled,
            web_dir: None,
        });
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            nostr::Keys::generate(),
            media_storage,
        );
        Arc::new(state)
    }

    /// Claim every due delivery of `community`, one scope at a time, and run
    /// each through the production [`AdminDeliveryHandler`], recording its
    /// outcome the way the worker does (a done item is kept, a retry is due
    /// again at once). Scoped to one community so tests that share a database
    /// do not take each other's items. Returns each item's task type, its
    /// outcome and its claim.
    ///
    /// [`AdminDeliveryHandler`]: crate::handlers::admin_outbox_worker::AdminDeliveryHandler
    async fn deliver_queued(
        state: &Arc<crate::state::AppState>,
        community_id: uuid::Uuid,
    ) -> Vec<(String, buzz_outbox::Outcome, buzz_outbox::ClaimedItem)> {
        use buzz_outbox::{Finish, Handler, Outcome};
        let store = state.db.outbox_store();
        let handler = crate::handlers::admin_outbox_worker::handler(state);
        let channels: Vec<uuid::Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT channel_id FROM outbox WHERE community_id = $1 AND kind = $2",
        )
        .bind(community_id)
        .bind(crate::handlers::admin_outbox_worker::KIND)
        .fetch_all(state.db.pool())
        .await
        .expect("list scopes");
        let mut results = Vec::new();
        for channel in channels {
            let scope = Scope::channel_or_home(
                buzz_core::CommunityId::from_uuid(community_id),
                (channel != buzz_db::HOME_CHANNEL_ID).then_some(channel),
            );
            let claim = store
                .claim_due(
                    &scope,
                    &[crate::handlers::admin_outbox_worker::KIND],
                    100,
                    std::time::Duration::from_secs(30),
                )
                .await
                .expect("claim deliveries");
            for item in claim.items {
                let outcome = handler.handle(&item).await;
                let finish = match outcome.clone() {
                    Outcome::Done => Finish::Done { keep: true },
                    Outcome::Retry { error, .. } => Finish::Retry {
                        after: std::time::Duration::ZERO,
                        error,
                    },
                    Outcome::Fail { error } => Finish::Fail { error },
                    Outcome::Defer { after } => Finish::Release { after },
                };
                store.finish(&item, finish).await.expect("finish delivery");
                let task_type = item.payload["task_type"].as_str().unwrap_or("").to_owned();
                results.push((task_type, outcome, item));
            }
        }
        results
    }

    /// Queue a delivery in the legacy table, as a relay that predates the
    /// generic outbox did. The legacy drain still delivers such rows.
    async fn insert_legacy_delivery(
        pool: &sqlx::PgPool,
        action_id: uuid::Uuid,
        task_type: &str,
        payload: serde_json::Value,
    ) -> uuid::Uuid {
        sqlx::query_scalar(
            "INSERT INTO relay_admin_outbox (action_id, task_type, payload, dedup_key) \
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(action_id)
        .bind(task_type)
        .bind(payload)
        .bind(format!("legacy-{task_type}:{action_id}"))
        .fetch_one(pool)
        .await
        .expect("insert legacy outbox row")
    }

    async fn e2e_pool() -> sqlx::PgPool {
        let url = database_url();
        sqlx::PgPool::connect(&url)
            .await
            .expect("connect to test DB")
    }

    async fn e2e_community(pool: &sqlx::PgPool, label: &str) -> (uuid::Uuid, String) {
        let id = uuid::Uuid::new_v4();
        let host = format!("e2e-{label}-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(&host)
            .execute(pool)
            .await
            .expect("insert community");
        (id, host)
    }

    async fn e2e_report_pubkey(
        pool: &sqlx::PgPool,
        community_id: uuid::Uuid,
        target: &[u8],
    ) -> uuid::Uuid {
        let reporter = vec![0u8; 32];
        let uid = uuid::Uuid::new_v4();
        let event_id: Vec<u8> = uid
            .as_bytes()
            .iter()
            .chain(uid.as_bytes().iter())
            .copied()
            .collect();
        sqlx::query_scalar(
            r#"
            INSERT INTO moderation_reports (
                community_id, report_event_id, reporter_pubkey, target_kind,
                target_pubkey, report_type
            , channel_id) VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid)
            RETURNING id
            "#,
        )
        .bind(community_id)
        .bind(event_id)
        .bind(&reporter)
        .bind(target)
        .fetch_one(pool)
        .await
        .expect("insert report")
    }

    fn e2e_tenant(community_id: uuid::Uuid, host: &str) -> buzz_core::tenant::TenantContext {
        buzz_core::tenant::TenantContext::resolved(
            buzz_core::CommunityId::from_uuid(community_id),
            host.to_string(),
        )
    }

    fn e2e_admin_report(
        report_id: uuid::Uuid,
        community_id: uuid::Uuid,
        target: &[u8],
    ) -> buzz_db::admin_moderation::AdminReportDetail {
        // Minimal AdminReportDetail sufficient to drive enforcement (ban action).
        // target_kind = "pubkey", target = hex of target bytes.
        buzz_db::admin_moderation::AdminReportDetail {
            report: buzz_db::admin_moderation::AdminReport {
                id: report_id,
                community_id,
                community_host: "e2e.example".to_string(),
                report_event_id: "0".repeat(64),
                reporter_pubkey: "0".repeat(64),
                target_kind: "pubkey".to_string(),
                target: hex::encode(target),
                target_author_pubkey: None,
                channel_id: None,
                report_type: "harassment".to_string(),
                note: None,
                status: "open".to_string(),
                resolved_by: None,
                resolved_at: None,
                action_id: None,
                created_at: chrono::Utc::now(),
            },
            message: None,
            active_action: None,
        }
    }

    // ── 0. a report's delete reads the thread rows of the report's channel ─────

    /// What a report's delete left behind.
    struct ReportDeleteOutcome {
        /// The delete enforcement succeeded.
        succeeded: bool,
        /// The root's `(reply_count, descendant_count)`.
        root_counters: (i32, i32),
        /// The reply row is soft-deleted.
        reply_deleted: bool,
    }

    /// A reply under a root, both in one channel, and an event report on the
    /// reply that names that channel, or another one when `wrong_channel`.
    /// Returns what the report's delete left behind.
    async fn run_report_delete(label: &str, wrong_channel: bool) -> ReportDeleteOutcome {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, label).await;
        let actor = vec![5u8; 32];
        let channel_id = uuid::Uuid::new_v4();
        let report_channel = if wrong_channel {
            let other = uuid::Uuid::new_v4();
            sqlx::query(
                r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
                   VALUES ($1, $2, 'report-other-ch', 'stream', 'open', $3)"#,
            )
            .bind(other)
            .bind(community_id)
            .bind(&actor)
            .execute(&pool)
            .await
            .expect("create other channel");
            other
        } else {
            channel_id
        };
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'report-thread-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        let root_id = vec![0x31u8; 32];
        let reply_id = vec![0x32u8; 32];
        let created = chrono::Utc::now();
        for (id, content) in [(&root_id, "root"), (&reply_id, "reply")] {
            sqlx::query(
                r#"INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id)
                   VALUES ($1, $2, $3, $4, 9, '[]', $5, $6, now(), $7)"#,
            )
            .bind(community_id)
            .bind(id.as_slice())
            .bind(&actor)
            .bind(created)
            .bind(content)
            .bind(vec![0u8; 64])
            .bind(channel_id)
            .execute(&pool)
            .await
            .expect("insert event");
        }
        for (id, parent, depth, replies) in
            [(&root_id, None, 0, 1), (&reply_id, Some(&root_id), 1, 0)]
        {
            sqlx::query(
                r#"INSERT INTO thread_metadata
                   (community_id, event_created_at, event_id, channel_id, parent_event_id,
                    parent_event_created_at, root_event_id, root_event_created_at, depth,
                    reply_count, descendant_count, broadcast)
                   VALUES ($1, $2, $3, $4, $5, $6, $5, $6, $7, $8, $8, true)"#,
            )
            .bind(community_id)
            .bind(created)
            .bind(id.as_slice())
            .bind(channel_id)
            .bind(parent.map(|p| p.as_slice()))
            .bind(parent.map(|_| created))
            .bind(depth)
            .bind(replies)
            .execute(&pool)
            .await
            .expect("insert thread metadata");
        }
        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_event_id,
                channel_id, report_type)
               VALUES ($1, $2, $3, 'event', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id)
        .bind(vec![0x33u8; 32])
        .bind(vec![0u8; 32])
        .bind(reply_id.as_slice())
        .bind(report_channel)
        .fetch_one(&pool)
        .await
        .expect("insert event report");

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");
        let resolved = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "delete",
            Some("thread counters"),
            None,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await;
        let root_counters: (i32, i32) = sqlx::query_as(
            "SELECT reply_count, descendant_count FROM thread_metadata \
             WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_id)
        .bind(root_id.as_slice())
        .fetch_one(&pool)
        .await
        .expect("root counters");
        let reply_deleted: bool = sqlx::query_scalar(
            "SELECT deleted_at IS NOT NULL FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community_id)
        .bind(reply_id.as_slice())
        .fetch_one(&pool)
        .await
        .expect("reply row");
        ReportDeleteOutcome {
            succeeded: resolved.is_ok(),
            root_counters,
            reply_deleted,
        }
    }

    /// The report names the target's channel: the delete runs and both of the
    /// root's counters go down.
    #[tokio::test]
    #[ignore = "requires Postgres — report delete reads the report channel's thread rows"]
    async fn report_delete_updates_both_parent_counters_in_the_report_channel() {
        let out = run_report_delete("report-delete-counters", false).await;
        assert!(out.succeeded, "the delete must succeed");
        assert!(out.reply_deleted, "the reply must be deleted");
        assert_eq!(out.root_counters, (0, 0));
    }

    /// The report names another channel than the one the target is stored in:
    /// the delete is refused before it deletes anything, so the reply stays
    /// live and neither counter moves. (A later delete could not repair the
    /// counters, which move only on the first deletion.) Without the channel
    /// guard in `execute_delete_with_marker` the reply is deleted with both
    /// counters left at 1.
    #[tokio::test]
    #[ignore = "requires Postgres — report delete refuses a target in another channel"]
    async fn report_delete_refuses_a_target_stored_in_another_channel() {
        let out = run_report_delete("report-delete-other-ch", true).await;
        assert!(!out.succeeded, "a mismatched target must be refused");
        assert!(!out.reply_deleted, "the reply must stay live");
        assert_eq!(out.root_counters, (1, 1));
    }

    // ── 1. delete-then-crash-before-tombstone re-drive ────────────────────────

    #[tokio::test]
    #[ignore = "requires Postgres — delete crash-before-tombstone re-drive"]
    async fn delete_then_crash_before_tombstone_redrive() {
        // Simulate: DELETE action with atomic mutation+marker committed, crash
        // before finalization. Re-drive via `recover_one` (the actual action
        // recovery worker entry point) must finalize and create the tombstone +
        // reporter_notice outbox rows.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "crash-before-tombstone").await;
        let target_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let actor = vec![5u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Create a channel and insert the target event into it.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'crash-tombstone-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");

        // Insert a minimal event row (sig = 64 zero bytes, all required fields).
        let sig = vec![0u8; 64];
        sqlx::query(
            r#"INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id)
               VALUES ($1, $2, $3, now(), 1, '[]', 'test', $4, now(), $5)"#,
        )
        .bind(community_id)
        .bind(target_event_id.as_slice())
        .bind(&actor)
        .bind(sig.as_slice())
        .bind(channel_id)
        .execute(&pool).await.expect("insert event");

        // Create a target_kind='event' report that includes channel_id (so the
        // finalization creates a tombstone outbox row).
        let reporter = vec![0u8; 32];
        let report_event_raw: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_event_id,
                channel_id, report_type)
               VALUES ($1, $2, $3, 'event', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id)
        .bind(report_event_raw.as_slice())
        .bind(&reporter)
        .bind(target_event_id.as_slice())
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .expect("insert event report");

        // Step 1: claim DELETE action, advance to enforcing, acquire lease,
        // atomically execute delete mutation + step_marker.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "delete",
            Some("e2e test"),
            None,
            "resolve:delete",
            "relay_operator",
            None,
            Some(target_event_id.as_slice()),
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };

        // Execute the delete mutation + step_marker atomically (simulates normal
        // execution; crash happens before finalization below).
        let committed = buzz_db::relay_admin_actions::execute_delete_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            target_event_id.as_slice(),
            Some(channel_id),
            None, // no parent
            None,
            &nostr::Keys::generate(),
        )
        .await
        .expect("execute_delete_with_marker")
        .0;
        assert!(committed, "delete mutation+marker must commit");

        // Crash point: step_marker is set but action not yet finalized.
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(rec.step_marker.as_deref(), Some("mutation_committed"));
        assert_eq!(
            rec.state, "enforcing",
            "must still be enforcing (not yet finalized)"
        );

        // No outbox rows yet (success-gated delivery).
        let outbox_before: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count outbox before");
        assert_eq!(outbox_before, 0, "no outbox rows before finalization");

        // Step 2: re-drive via recover_one — the actual action recovery worker
        // entry point. Expire the lease so the worker can re-claim it.
        let expired = chrono::Utc::now() - chrono::Duration::seconds(300);
        sqlx::query("UPDATE relay_admin_actions SET action_lease_expires_at = $2 WHERE id = $1")
            .bind(action_id)
            .bind(expired)
            .execute(&pool)
            .await
            .expect("expire lease");

        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-crash-worker",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");

        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");

        let state = state_from_pool(pool.clone()).await;
        // Call through recover_one — the real production worker entry point.
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // Verify: action succeeded, report resolved, tombstone + reporter_notice created.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action after recover_one")
            .expect("action still exists");
        assert_eq!(
            final_rec.state, "succeeded",
            "action must be succeeded after recover_one"
        );

        let report_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_optional(&pool)
                .await
                .expect("fetch report status");
        assert_eq!(
            report_status.as_deref(),
            Some("resolved"),
            "report must be resolved"
        );

        // Both tombstone (for 'delete' + channel_id) and reporter_notice must exist.
        let outbox_rows: Vec<String> = sqlx::query_scalar(
            "SELECT payload->>'task_type' FROM outbox \
             WHERE kind = 'relay_admin' AND payload->>'action_id' = $1 ORDER BY 1",
        )
        .bind(action_id.to_string())
        .fetch_all(&pool)
        .await
        .expect("fetch outbox rows");

        assert!(
            outbox_rows.iter().any(|t| t == "tombstone"),
            "tombstone outbox row must exist after delete finalization; got: {outbox_rows:?}"
        );
        assert!(
            outbox_rows.iter().any(|t| t == "reporter_notice"),
            "reporter_notice outbox row must exist; got: {outbox_rows:?}"
        );

        // Idempotent re-drive: a second recover_one must not double-finalize.
        // Expire the lease again so the stranded batch can pick it up (but action is now
        // 'succeeded' so it won't be returned by claim_stranded_action_batch).
        let batch2 = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-crash-worker-2",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("second claim_stranded_action_batch");
        assert!(
            !batch2.iter().any(|c| c.record.id == action_id),
            "succeeded action must not appear in stranded batch (idempotent)"
        );

        let outbox_after_idempotent: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count outbox stable");
        assert_eq!(
            outbox_after_idempotent,
            outbox_rows.len() as i64,
            "idempotent re-drive must not create duplicate outbox rows"
        );

        // Step 3: deliver the queued tombstone through the production handler,
        // the way the outbox worker runs it. Requirement: DELETE with tombstone delivery.
        let tombstone_outbox_id: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM outbox WHERE kind = 'relay_admin' \
             AND payload->>'action_id' = $1 AND payload->>'task_type' = 'tombstone'",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("fetch tombstone outbox row");
        let delivered = deliver_queued(&state, community_id).await;
        assert!(
            delivered
                .iter()
                .any(|(task, outcome, item)| task == "tombstone"
                    && item.id == tombstone_outbox_id
                    && *outcome == buzz_outbox::Outcome::Done),
            "tombstone must be delivered: {delivered:?}"
        );

        // Assert: tombstone system message event is durably persisted with the
        // complete channel-moderation `message_deleted` schema. This pins the
        // worker's emitted content (Carl's requested worker regression) — it must
        // carry `type`, `actor` (the acting operator hex), `target_event_id`,
        // `action_id`, and the operator-authored public reason under both
        // `reason_code` and `public_reason`.
        let tombstone_content: String = sqlx::query_scalar(
            "SELECT content FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 40099",
        )
        .bind(community_id)
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .expect("fetch tombstone event content");
        let parsed: serde_json::Value =
            serde_json::from_str(&tombstone_content).expect("tombstone content is JSON");
        assert_eq!(parsed["type"].as_str(), Some("message_deleted"));
        assert_eq!(
            parsed["actor"].as_str(),
            Some(hex::encode([5u8; 32]).as_str()),
            "tombstone must carry the acting operator pubkey hex as `actor`"
        );
        assert_eq!(
            parsed["target_event_id"].as_str(),
            Some(hex::encode(&target_event_id).as_str()),
            "tombstone must name the removed event"
        );
        assert_eq!(
            parsed["action_id"].as_str(),
            Some(action_id.to_string().as_str())
        );
        assert_eq!(
            parsed["reason_code"].as_str(),
            Some("e2e test"),
            "tombstone must forward the operator reason"
        );
        assert_eq!(
            parsed["public_reason"].as_str(),
            Some("e2e test"),
            "tombstone public_reason mirrors the operator reason"
        );

        // Assert: tombstone outbox row is now delivered.
        let tombstone_state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id = $1")
            .bind(tombstone_outbox_id)
            .fetch_one(&pool)
            .await
            .expect("tombstone outbox state");
        assert_eq!(
            tombstone_state, "done",
            "tombstone outbox row must be done after delivery"
        );

        // Assert: target event has deleted_at set (the delete mutation committed
        // it when execute_delete_with_marker ran).
        // `deleted_at` is a nullable column — fetch_optional on a nullable column
        // yields Option<Option<T>>: outer None = row not found, inner None = NULL.
        let deleted_at: Option<Option<chrono::DateTime<chrono::Utc>>> =
            sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_id)
                .bind(target_event_id.as_slice())
                .fetch_optional(&pool)
                .await
                .expect("fetch deleted_at");
        assert!(
            deleted_at.flatten().is_some(),
            "target event must have deleted_at set after DELETE action"
        );
    }

    // ── 1c. pre-marker stranded delete: crash before mutation, recovery re-drives ──

    /// Stranded delete: crash BEFORE the mutation+marker committed.
    ///
    /// Recovery worker must re-run the delete mutation, commit the step marker,
    /// and finalize — resulting in the event being soft-deleted and both tombstone
    /// and reporter_notice outbox rows created.
    ///
    /// This test guards against the Finding-2 regression introduced at ba34fb292:
    /// if the persisted-context branch (`enforcement_target_pubkey` / `channel_id`
    /// set) forces `target_event_id = None` for non-kick actions, delete recovery
    /// fails pre-mutation with "delete requires target_event_id". Gate on action=="kick"
    /// ensures non-kick actions always re-derive from the report.
    #[tokio::test]
    #[ignore = "requires Postgres — pre-marker stranded delete recovers correctly"]
    async fn stranded_delete_pre_marker_recovers_via_worker() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "stranded-delete-pre-marker").await;
        let target_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let actor = vec![6u8; 32];
        let author = vec![7u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Create a channel and seed the target event.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'stranded-del-pre-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");

        let sig = vec![0u8; 64];
        sqlx::query(
            r#"INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id)
               VALUES ($1, $2, $3, now(), 1, '[]', 'test', $4, now(), $5)"#,
        )
        .bind(community_id)
        .bind(target_event_id.as_slice())
        .bind(&author)
        .bind(sig.as_slice())
        .bind(channel_id)
        .execute(&pool)
        .await
        .expect("insert event");

        // Create an event report.
        let reporter = vec![0u8; 32];
        let report_event_raw: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_event_id,
                channel_id, report_type)
               VALUES ($1, $2, $3, 'event', $4, $5, 'spam') RETURNING id"#,
        )
        .bind(community_id)
        .bind(report_event_raw.as_slice())
        .bind(&reporter)
        .bind(target_event_id.as_slice())
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .expect("insert event report");

        // Claim DELETE action but do NOT run the mutation or commit the step marker.
        // This simulates a crash immediately after claim — pre-mutation state.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "delete",
            None,
            None,
            "resolve:delete",
            "relay_operator",
            None,
            Some(target_event_id.as_slice()),
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        // Advance to enforcing but do not run mutation (crash point = post-claim, pre-mutation).
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        // Action is in enforcing state with no step_marker — stranded pre-mutation.
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(rec.state, "enforcing");
        assert!(rec.step_marker.is_none(), "must have no step_marker yet");

        // Also verify the event is NOT yet deleted.
        let deleted_before: Option<Option<chrono::DateTime<chrono::Utc>>> =
            sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_id)
                .bind(target_event_id.as_slice())
                .fetch_optional(&pool)
                .await
                .expect("fetch deleted_at before");
        assert!(
            deleted_before.flatten().is_none(),
            "event must not be deleted before recovery"
        );

        // Expire the lease so the stranded batch can claim it.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Re-drive via the real recovery worker.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-stranded-del-pre",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");

        let state = state_from_pool(pool.clone()).await;
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // Action must have converged to succeeded.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("exists");
        assert_eq!(
            final_rec.state, "succeeded",
            "stranded pre-marker delete must converge to succeeded"
        );

        // Event must now be soft-deleted.
        let deleted_after: Option<Option<chrono::DateTime<chrono::Utc>>> =
            sqlx::query_scalar("SELECT deleted_at FROM events WHERE community_id = $1 AND id = $2")
                .bind(community_id)
                .bind(target_event_id.as_slice())
                .fetch_optional(&pool)
                .await
                .expect("fetch deleted_at after");
        assert!(
            deleted_after.flatten().is_some(),
            "event must be soft-deleted after stranded pre-marker delete recovery"
        );

        // Tombstone + reporter_notice outbox rows must exist.
        let outbox_rows: Vec<String> = sqlx::query_scalar(
            "SELECT payload->>'task_type' FROM outbox \
             WHERE kind = 'relay_admin' AND payload->>'action_id' = $1 ORDER BY 1",
        )
        .bind(action_id.to_string())
        .fetch_all(&pool)
        .await
        .expect("fetch outbox rows");
        assert!(
            outbox_rows.iter().any(|t| t == "tombstone"),
            "tombstone outbox row must exist after delete recovery; got: {outbox_rows:?}"
        );
        assert!(
            outbox_rows.iter().any(|t| t == "reporter_notice"),
            "reporter_notice outbox row must exist; got: {outbox_rows:?}"
        );
    }

    // ── 1b. timeout affected-user notice: worker renders the authoritative term ─

    #[tokio::test]
    #[ignore = "requires Postgres — timeout affected_user_notice worker delivery renders the expiry"]
    async fn timeout_affected_user_notice_worker_renders_expiry_term() {
        // The seam this pins: an authoritative `timeout_until` must survive from
        // the persisted action row, through the `affected_user_notice` outbox
        // payload, into the recipient-facing kind-9 DM the worker delivers. Drives
        // the FULL path — HTTP resolve → finalize → the production delivery handler — then reads
        // the persisted recipient event and asserts its body carries the actual
        // expiry timestamp. Replacing the worker's `timeout_until` parse with `None`
        // (Thufir's mutation) drops the term and fails this test.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "timeout-notice-worker").await;
        let target = vec![0x71u8; 32];
        let actor = vec![0x72u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");

        // A fixed, sub-second-free expiry so the rendered RFC3339 string is exact.
        let until = chrono::DateTime::parse_from_rfc3339("2099-01-02T03:04:05+00:00")
            .expect("parse expiry")
            .with_timezone(&chrono::Utc);

        let resolved = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "timeout",
            Some("Cooling-off period."),
            Some(until),
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await
        .expect("timeout enforcement must succeed");
        let action_id = resolved.action_id;

        // Fetch the affected_user_notice outbox row finalization enqueued.
        let notice_outbox_id: uuid::Uuid = sqlx::query_scalar(
            "SELECT id FROM outbox WHERE kind = 'relay_admin' \
             AND payload->>'action_id' = $1 AND payload->>'task_type' = 'affected_user_notice'",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("timeout must enqueue an affected_user_notice outbox row");

        // Deliver it through the production handler, the way the worker runs it.
        let delivered = deliver_queued(&state, community_id).await;
        assert!(
            delivered
                .iter()
                .any(|(task, outcome, item)| task == "affected_user_notice"
                    && item.id == notice_outbox_id
                    && *outcome == buzz_outbox::Outcome::Done),
            "affected_user_notice must be delivered: {delivered:?}"
        );

        // The row must be done (a delivery failure would leave it pending).
        let notice_state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id = $1")
            .bind(notice_outbox_id)
            .fetch_one(&pool)
            .await
            .expect("notice outbox state");
        assert_eq!(
            notice_state, "done",
            "affected_user_notice must be done after delivery"
        );

        // The persisted recipient kind-9 DM body must carry the authoritative
        // expiry term. `moderation_source` = action_id links the notice to its
        // action, so we can find exactly this event.
        let body: String = sqlx::query_scalar(
            r#"SELECT content FROM events
               WHERE community_id = $1 AND kind = 9
                 AND tags @> $2::jsonb"#,
        )
        .bind(community_id)
        .bind(serde_json::json!([[
            "moderation_source",
            action_id.to_string()
        ]]))
        .fetch_one(&pool)
        .await
        .expect("recipient timeout notice event must be persisted");
        assert!(
            body.contains(&until.to_rfc3339()),
            "timeout notice body must carry the authoritative expiry term; body was: {body}"
        );
        assert!(
            body.contains("timed out"),
            "timeout notice body must name the restriction; body was: {body}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — kick retry provenance: Removed vs AlreadyGone"]
    async fn kick_retry_after_this_action_removed_member() {
        // Action 1 kicks a member (Removed + marker committed). A re-drive of
        // action 1 must see AlreadyMarked (skip mutation) and succeed via finalize.
        // A second kick action (new report) must see AlreadyGone (enforcement failure).
        let pool = e2e_pool().await;
        let actor = vec![6u8; 32];
        let target = vec![7u8; 32];

        // Create community and channel.
        let (community_id, host) = e2e_community(&pool, "kick-provenance").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'test-kick-e2e', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id).bind(channel_id).bind(&target)
        .execute(&pool).await.expect("add member");

        // Create report1 with channel_id.
        let report_event1: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id1: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, channel_id, report_type)
               VALUES ($1, $2, $3, 'pubkey', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id).bind(&report_event1).bind(vec![0u8; 32])
        .bind(&target).bind(channel_id)
        .fetch_one(&pool).await.expect("insert report1");

        // Claim action1 for kick.
        let action_id1 = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id1,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim1")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id1)
            .await
            .expect("begin_enforcing1");

        // Acquire lease for action_id1 (required by execute_kick_with_marker).
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token1 = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id1,
            lease_until,
        )
        .await
        .expect("acquire lease1")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("expected Acquired for action1, got {other:?}"),
        };

        // Kick: member is present → Removed + step_marker committed.
        let r1 = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id1,
            lease_token1,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("kick1");
        assert!(
            matches!(
                r1,
                buzz_db::relay_admin_actions::KickWithMarkerResult::Removed
            ),
            "first kick must be Removed"
        );

        // Re-drive action1 via drive_enforcement_pub: sees marker set, skips kick,
        // goes to finalize → succeeded.
        let rec1 = buzz_db::relay_admin_actions::get_action(&pool, action_id1)
            .await
            .expect("get_action1")
            .expect("exists");
        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let result1 = crate::handlers::report_resolution::drive_enforcement_pub(
            &state,
            &tenant,
            cid,
            report_id1,
            "kick",
            None,
            None,
            &actor,
            Some(&target),
            None,
            Some(channel_id),
            &rec1,
            None,
        )
        .await;
        assert!(
            result1.is_ok(),
            "re-drive of action1 must succeed: {result1:?}"
        );

        let final_rec1 = buzz_db::relay_admin_actions::get_action(&pool, action_id1)
            .await
            .expect("get_action1 final")
            .expect("exists");
        assert_eq!(final_rec1.state, "succeeded", "action1 must succeed");

        // Create report2 and action2 for the same target (now absent).
        let report_event2: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id2: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, channel_id, report_type)
               VALUES ($1, $2, $3, 'pubkey', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id).bind(&report_event2).bind(vec![0u8; 32])
        .bind(&target).bind(channel_id)
        .fetch_one(&pool).await.expect("insert report2");

        let action_id2 = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id2,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim2")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id2)
            .await
            .expect("begin_enforcing2");

        // Acquire lease for action_id2.
        let lease_token2 = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id2,
            lease_until,
        )
        .await
        .expect("acquire lease2")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("expected Acquired for action2, got {other:?}"),
        };

        // Second kick: target already gone → AlreadyGone; step_marker NOT committed.
        let r2 = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id2,
            lease_token2,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("kick2");
        assert!(
            matches!(
                r2,
                buzz_db::relay_admin_actions::KickWithMarkerResult::AlreadyGone
            ),
            "second kick must return AlreadyGone (pre-existing absence)"
        );

        // step_marker must NOT be set on action2 — the marker-fence prevented commit.
        let rec2 = buzz_db::relay_admin_actions::get_action(&pool, action_id2)
            .await
            .expect("get_action2")
            .expect("exists");
        assert!(
            rec2.step_marker.is_none(),
            "AlreadyGone must not commit step_marker; got: {:?}",
            rec2.step_marker
        );

        // Expire action2's lease so the production driver can re-acquire it.
        // (In production this happens when the original worker's lease times out.)
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id2)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire action2 lease");

        // Drive enforcement via production driver: AlreadyGone → enforcement failure.
        let result2 = crate::handlers::report_resolution::drive_enforcement_pub(
            &state,
            &tenant,
            cid,
            report_id2,
            "kick",
            None,
            None,
            &actor,
            Some(&target),
            None,
            Some(channel_id),
            &rec2,
            None,
        )
        .await;
        assert!(
            matches!(
                result2,
                Err(crate::handlers::report_resolution::ResolutionError::EnforcementFailed { .. })
            ),
            "AlreadyGone kick via driver must return EnforcementFailed: {result2:?}"
        );
    }

    // ── 2b. event-report enforcement targets the stored event author ──────────

    /// Seed an `event`-kind report backed by a real stored event whose author is
    /// `author`, in a fresh channel the author is a member of. Returns
    /// `(report_id, channel_id, target_event_id)`. This is the HTTP-matrix shape
    /// the pass-6 gap never exercised: kick/ban/timeout permitted on `event`
    /// reports, but the target user comes from the stored event row, not the
    /// report's `target` column.
    async fn e2e_event_report_with_author(
        pool: &sqlx::PgPool,
        community_id: uuid::Uuid,
        author: &[u8],
    ) -> (uuid::Uuid, uuid::Uuid, Vec<u8>) {
        let target_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'event-report-ch-' || $1::uuid::text, 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(author)
        .execute(pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(author)
        .execute(pool)
        .await
        .expect("add member");
        // The stored event: its `pubkey` is the author the enforcement must target.
        sqlx::query(
            r#"INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at, channel_id)
               VALUES ($1, $2, $3, now(), 9, '[]', 'offending message', $4, now(), $5)"#,
        )
        .bind(community_id)
        .bind(target_event_id.as_slice())
        .bind(author)
        .bind(vec![0u8; 64])
        .bind(channel_id)
        .execute(pool)
        .await
        .expect("insert event");
        let reporter = vec![0u8; 32];
        let report_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_event_id,
                channel_id, report_type)
               VALUES ($1, $2, $3, 'event', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id)
        .bind(report_event_id.as_slice())
        .bind(&reporter)
        .bind(target_event_id.as_slice())
        .bind(channel_id)
        .fetch_one(pool)
        .await
        .expect("insert event report");
        (report_id, channel_id, target_event_id)
    }

    #[tokio::test]
    #[ignore = "requires Postgres — HTTP kick on an event report enforces against the stored author"]
    async fn http_kick_on_event_report_succeeds_against_stored_author() {
        // Regression for the pass-6 dead path: an `event`-kind report resolved
        // with `kick` through the FULL HTTP driver (resolve_report_with_enforcement,
        // not a DB-layer insert) must derive the target user from the stored event
        // row and genuinely remove them, resolving the report and enqueuing the
        // system_message + reporter_notice outbox rows.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "http-kick-event").await;
        let author = vec![0x41u8; 32];
        let (report_id, channel_id, _eid) =
            e2e_event_report_with_author(&pool, community_id, &author).await;
        let actor = vec![0x42u8; 32];

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");

        let result = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "kick",
            None,
            None,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await;
        assert!(
            result.is_ok(),
            "kick on an event report must succeed end-to-end: {result:?}"
        );

        // Member removed.
        let removed_at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT removed_at FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&author)
        .fetch_one(&pool)
        .await
        .expect("member row");
        assert!(removed_at.is_some(), "the stored author must be kicked");

        // Report resolved, action succeeded.
        let detail = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("reload report")
            .expect("exists");
        assert_eq!(detail.report.status, "resolved");
        let action = detail.active_action.expect("action DTO");
        assert_eq!(action.status, "succeeded");

        // system_message + reporter_notice outbox rows exist (kick artifacts).
        let outbox: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action.id.to_string())
        .fetch_one(&pool)
        .await
        .expect("outbox count");
        assert!(
            outbox >= 2,
            "kick must enqueue system_message + notice: got {outbox}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — HTTP ban on an event report enforces against the stored author"]
    async fn http_ban_on_event_report_succeeds_against_stored_author() {
        // ban on an `event` report: the community_bans row must be written for the
        // stored event's author, not skipped for want of a target pubkey.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "http-ban-event").await;
        let author = vec![0x51u8; 32];
        let (report_id, _channel_id, _eid) =
            e2e_event_report_with_author(&pool, community_id, &author).await;
        let actor = vec![0x52u8; 32];

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");

        let result = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "ban",
            None,
            None,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await;
        assert!(
            result.is_ok(),
            "ban on an event report must succeed: {result:?}"
        );

        let banned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM community_bans WHERE community_id = $1 AND pubkey = $2)",
        )
        .bind(community_id)
        .bind(&author)
        .fetch_one(&pool)
        .await
        .expect("ban existence");
        assert!(banned, "the stored author must be banned");
    }

    /// Targets admin reads must hide but enforcement must still reach: a
    /// hidden (shared-gated) kind, and a deletion of an author-only event,
    /// which is private by its `k` tag alone.
    fn hidden_targets() -> [(i32, serde_json::Value); 2] {
        [
            (
                buzz_core::kind::SHARED_GATED_KINDS[0] as i32,
                serde_json::json!([["shared", "true"]]),
            ),
            (
                buzz_core::kind::KIND_DELETION as i32,
                serde_json::json!([["k", buzz_core::kind::KIND_EVENT_REMINDER.to_string()]]),
            ),
        ]
    }

    /// Seed an event report in the `admin.example` community whose target is
    /// authored by `author` and stored with `kind` and `tags`. Returns the
    /// report id.
    async fn seed_hidden_kind_event_report(
        pool: &sqlx::PgPool,
        author: &[u8],
        (kind, tags): &(i32, serde_json::Value),
    ) -> Uuid {
        let host_report = seed_admin_host_report(pool, "open").await;
        let community_id: Uuid =
            sqlx::query_scalar("SELECT community_id FROM moderation_reports WHERE id = $1")
                .bind(host_report)
                .fetch_one(pool)
                .await
                .expect("admin.example community");
        cleanup_admin_host_report(pool, host_report).await;
        let (report_id, _channel_id, target_event_id) =
            e2e_event_report_with_author(pool, community_id, author).await;
        sqlx::query("UPDATE events SET kind = $3, tags = $4 WHERE community_id = $1 AND id = $2")
            .bind(community_id)
            .bind(target_event_id.as_slice())
            .bind(kind)
            .bind(tags)
            .execute(pool)
            .await
            .expect("make target a hidden kind");
        report_id
    }

    /// Ban through the real resolve route on a report whose target is a hidden
    /// kind: the real author is banned, and report detail still hides it.
    #[tokio::test]
    #[ignore = "requires Postgres — resolve ban on a hidden-kind target bans the author, detail stays hidden"]
    async fn resolve_ban_on_hidden_kind_target_bans_author_without_revealing_it() {
        for target in hidden_targets() {
            resolve_ban_on_hidden_target(&target).await;
        }
    }

    async fn resolve_ban_on_hidden_target(target: &(i32, serde_json::Value)) {
        let keys = nostr::Keys::generate();
        let state = nip98_state(vec![keys.public_key().to_hex()]).await;
        let pool = e2e_pool().await;
        let author = nostr::Keys::generate().public_key().to_bytes().to_vec();
        let report_id = seed_hidden_kind_event_report(&pool, &author, target).await;

        let path = format!("/reports/{report_id}/resolve");
        let body = serde_json::json!({ "action": "ban", "requestId": Uuid::new_v4() }).to_string();
        let response = status_for(
            state.clone(),
            Request::builder()
                .method("POST")
                .uri(&path)
                .header(header::HOST, "admin.example")
                .header(
                    header::AUTHORIZATION,
                    make_nostr_auth_post(&keys, &path, body.as_bytes()),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "ban must be accepted");
        let resolved: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body"),
        )
        .expect("json");
        let mut keys_seen: Vec<&str> = resolved
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys_seen.sort_unstable();
        assert_eq!(
            keys_seen,
            ["activeAction", "status"],
            "resolve returns only status/action"
        );
        assert!(
            !resolved.to_string().contains(&hex::encode(&author)),
            "resolve response must not reveal the hidden target's author"
        );

        let banned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM community_bans b JOIN moderation_reports r \
             ON r.community_id = b.community_id WHERE r.id = $1 AND b.pubkey = $2)",
        )
        .bind(report_id)
        .bind(&author)
        .fetch_one(&pool)
        .await
        .expect("ban existence");
        assert!(banned, "the hidden target's author must be banned");

        let detail_path = format!("/reports/{report_id}");
        let response = status_for(
            state,
            Request::builder()
                .uri(&detail_path)
                .header(header::HOST, "admin.example")
                .header(header::AUTHORIZATION, make_nostr_auth(&keys, &detail_path))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let detail: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body"),
        )
        .expect("json");
        assert!(detail["message"].is_null(), "detail must hide the target");
        assert!(detail["targetAuthorPubkey"].is_null());
    }

    /// An accepted-but-unfinished ban on a hidden-kind target converges in the
    /// recovery worker, which re-derives the author from the report.
    #[tokio::test]
    #[ignore = "requires Postgres — stranded ban on a hidden-kind target recovers"]
    async fn stranded_ban_on_hidden_kind_target_recovers_via_worker() {
        for target in hidden_targets() {
            stranded_ban_on_hidden_target_recovers(&target).await;
        }
    }

    async fn stranded_ban_on_hidden_target_recovers(target: &(i32, serde_json::Value)) {
        let pool = e2e_pool().await;
        let author = nostr::Keys::generate().public_key().to_bytes().to_vec();
        let report_id = seed_hidden_kind_event_report(&pool, &author, target).await;
        let (community_id, channel_id): (Uuid, Option<Uuid>) =
            sqlx::query_as("SELECT community_id, channel_id FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("report row");
        let actor = vec![0x61u8; 32];

        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            buzz_core::CommunityId::from_uuid(community_id),
            report_id,
            Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(author.as_slice()),
            None,
            channel_id,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        let claim = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-stranded-ban-hidden",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch")
        .into_iter()
        .find(|c| c.record.id == action_id)
        .expect("stranded action must appear in batch");
        let state = state_from_pool(pool.clone()).await;
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("exists");
        assert_eq!(final_rec.state, "succeeded", "stranded ban must converge");
        let banned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM community_bans WHERE community_id = $1 AND pubkey = $2)",
        )
        .bind(community_id)
        .bind(&author)
        .fetch_one(&pool)
        .await
        .expect("ban existence");
        assert!(banned, "the hidden target's author must be banned");
    }

    #[tokio::test]
    #[ignore = "requires Postgres — HTTP kick on a purged event report fails pre-claim without dirtying the report"]
    async fn http_kick_on_event_report_with_missing_event_rejects_pre_claim() {
        // Criterion 2: the reported event is absent (purged before resolution).
        // Person-directed enforcement must reject BEFORE claiming, leaving the
        // report `open` with no action row to cancel — a clean, deterministic
        // failure, not a stranded `processing` report.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "http-kick-missing").await;
        // An event report whose target event id has no stored row.
        let missing_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'missing-ev-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(vec![0u8; 32])
        .execute(&pool)
        .await
        .expect("create channel");
        let report_event_id: Vec<u8> = {
            let u = uuid::Uuid::new_v4();
            u.as_bytes()
                .iter()
                .chain(u.as_bytes().iter())
                .copied()
                .collect()
        };
        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind, target_event_id,
                channel_id, report_type)
               VALUES ($1, $2, $3, 'event', $4, $5, 'harassment') RETURNING id"#,
        )
        .bind(community_id)
        .bind(report_event_id.as_slice())
        .bind(vec![0u8; 32])
        .bind(missing_event_id.as_slice())
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .expect("insert report");
        let actor = vec![0x62u8; 32];

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");

        let result = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "kick",
            None,
            None,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await;
        assert!(
            matches!(
                result,
                Err(crate::handlers::report_resolution::ResolutionError::InvalidAction(_))
            ),
            "missing event author must reject pre-claim as InvalidAction: {result:?}"
        );

        // The report must be untouched: still open, no action row claimed.
        let detail = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("reload report")
            .expect("exists");
        assert_eq!(
            detail.report.status, "open",
            "report must stay open (never claimed)"
        );
        let action_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM relay_admin_actions WHERE report_id = $1")
                .bind(report_id)
                .fetch_one(&pool)
                .await
                .expect("action count");
        assert_eq!(
            action_count, 0,
            "no action row may exist for a pre-claim rejection"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — same-request_id retry with a changed body drives from the persisted claim"]
    async fn same_request_id_retry_with_changed_body_uses_persisted_claim() {
        // Idempotency contract: a retry that reuses the request_id but changes the
        // action/reason/timeout must converge to the FIRST claim's outcome. The
        // divergence window is a report still `processing` — the first request
        // claimed a `ban` but has not yet finalized (a crash or concurrent retry).
        // A same-request_id retry saying `timeout` with an expiry and a different
        // reason then reaches `AlreadyClaimed`; the executed mutation, the outbox
        // payloads, and the audit record must ALL reflect the persisted `ban`,
        // never the retry's `timeout`.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "retry-changed-body").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0x81u8; 32];
        let actor = vec![0x82u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        let request_id = uuid::Uuid::new_v4();

        // Seed the first claim (report open→processing, action row persisted as a
        // `ban`) WITHOUT driving it to completion — the report stays `processing`,
        // reproducing a first request that has not yet finalized.
        let claimed = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            request_id,
            &actor,
            "operator",
            "ban",
            Some("Repeated spam."),
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("first claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let action_id = claimed.id;

        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("report exists");

        // Retry with the SAME request_id but a changed body: timeout + expiry +
        // different reason. The resolver must reach AlreadyClaimed, drive from the
        // persisted ban, and converge to the first outcome.
        let retry_until = chrono::DateTime::parse_from_rfc3339("2099-06-07T08:09:10+00:00")
            .expect("parse expiry")
            .with_timezone(&chrono::Utc);
        let retry = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant,
            &report,
            "timeout",
            Some("Different reason entirely."),
            Some(retry_until),
            request_id,
            &actor,
            "operator",
            "relay_operator",
        )
        .await
        .expect("retry must converge idempotently");
        assert_eq!(
            action_id, retry.action_id,
            "same request_id must return the same action"
        );

        // Persisted action row still describes the FIRST ban — not the retry.
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(
            rec.action, "ban",
            "persisted action must remain the first ban"
        );
        assert_eq!(rec.reason.as_deref(), Some("Repeated spam."));
        assert!(
            rec.timeout_until.is_none(),
            "a ban is indefinite; the retry's expiry must not have been written"
        );
        assert_eq!(
            rec.state, "succeeded",
            "the ban must have been driven to success"
        );

        // Executed mutation: an indefinite ban row (banned=TRUE), NOT a timeout
        // mute (muted_until set). The retry's `timeout` never ran.
        let (banned, muted_until): (bool, Option<chrono::DateTime<chrono::Utc>>) =
            sqlx::query_as(
                "SELECT banned, muted_until FROM community_bans WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(community_id)
            .bind(&target)
            .fetch_one(&pool)
            .await
            .expect("community_bans row");
        assert!(banned, "the persisted ban must have executed (banned=TRUE)");
        assert!(
            muted_until.is_none(),
            "the retry's timeout must not have muted the user"
        );

        // Outbox affected_user_notice payload reflects the ban restriction, with
        // no timeout expiry from the retry.
        let notice_payload: serde_json::Value = sqlx::query_scalar(
            "SELECT payload FROM outbox WHERE kind = 'relay_admin' \
             AND payload->>'action_id' = $1 AND payload->>'task_type' = 'affected_user_notice'",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("affected_user_notice row");
        assert_eq!(
            notice_payload["restriction_kind"].as_str(),
            Some("ban"),
            "notice must describe the persisted ban"
        );
        assert!(
            notice_payload.get("timeout_until").is_none(),
            "ban notice must carry no expiry from the retry"
        );
        assert_eq!(
            notice_payload["public_reason"].as_str(),
            Some("Repeated spam."),
            "notice reason must be the first claim's reason"
        );

        // Audit record: exactly one row, describing the ban.
        let audit_actions: Vec<String> = sqlx::query_scalar(
            "SELECT action FROM moderation_actions WHERE community_id = $1 ORDER BY created_at",
        )
        .bind(community_id)
        .fetch_all(&pool)
        .await
        .expect("audit rows");
        assert_eq!(
            audit_actions,
            vec!["resolve:ban".to_string()],
            "exactly one audit row, describing the first ban"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — stranded kick re-drive converges and fires live side effects after mid-flight event purge"]
    async fn worker_redrive_of_event_kick_converges_after_event_purged_mid_flight() {
        // Criterion 3 + Paul's mid-flight edge: a kick on an event report claims,
        // commits its mutation+marker, then the event row is HARD-purged before a
        // stranded re-drive. Because target_pubkey and channel_id are now persisted
        // in relay_admin_actions at claim time (migration 0047), recovery no longer
        // re-derives them from the mutable event/report rows. All three live side
        // effects fire on re-drive: cache invalidation, subscription eviction, and
        // workflow disablement. The action converges to succeeded and report → resolved.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "worker-midflight-purge").await;
        let author = vec![0x71u8; 32];
        let (report_id, channel_id, target_event_id) =
            e2e_event_report_with_author(&pool, community_id, &author).await;
        let actor = vec![0x72u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Claim + enforcing + lease + kick mutation & marker (author derived from
        // the still-present event row).
        let state = state_from_pool(pool.clone()).await;
        let report = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("load report")
            .expect("exists");
        let (target_pubkey, _eid) =
            crate::handlers::report_resolution::derive_enforcement_target(&report).expect("derive");
        assert_eq!(
            target_pubkey.as_deref(),
            Some(author.as_slice()),
            "author derived while event present"
        );

        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            target_pubkey.as_deref(),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        let committed = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            author.as_slice(),
            &actor,
        )
        .await
        .expect("kick");
        assert!(
            matches!(
                committed,
                buzz_db::relay_admin_actions::KickWithMarkerResult::Removed
            ),
            "kick must commit its mutation + marker before the crash"
        );

        // Seed in-process state that simulates a live session after the crash:
        // a stale membership cache entry and an active channel subscription.
        // These are what the crash-recovery live side effects must clear.
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let _tenant = e2e_tenant(community_id, "worker-midflight-purge.example");
        state
            .membership_cache
            .seed_member((cid, channel_id, author.clone()), true);
        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, author.clone());
        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "purge-test-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        // Seed an enabled workflow owned by the kicked user so we can verify disable.
        // Seed a user row first: required by the workflows FK
        // (community_id, owner_pubkey) → users (community_id, pubkey).
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&author)
        .execute(&pool)
        .await
        .expect("seed user row for workflow owner");
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &author,
                "purge-test-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Mid-flight disappearance: HARD-purge the stored event (community purge),
        // then expire the lease so the recovery worker can re-claim.
        sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
            .bind(community_id)
            .bind(target_event_id.as_slice())
            .execute(&pool)
            .await
            .expect("purge event");
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Verify: re-deriving from the now-author-less report yields None (event
        // is purged), but recovery does NOT depend on re-derivation — it reads
        // the persisted enforcement_target_pubkey / enforcement_channel_id columns.
        let report_after = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("reload report")
            .expect("exists");
        let (target_after, _e) =
            crate::handlers::report_resolution::derive_enforcement_target(&report_after)
                .expect("derive after purge");
        assert_eq!(
            target_after, None,
            "confirm: re-derivation path yields None after purge (recovery must NOT use this path)"
        );

        // Re-drive through the REAL recovery worker entry point.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-midflight-worker",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // ── Assertions: all three live side effects fired ─────────────────────
        // Convergence: action succeeded (marker was already committed), report
        // resolved. Persisted target context means the event purge no longer
        // prevents live side effects from firing.

        // 1. Membership cache cleared.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, author.clone()))
                .is_none(),
            "crash-recovery must clear membership cache after purged-event kick re-drive"
        );

        // 2. Channel subscription evicted.
        assert!(
            !state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "crash-recovery must evict channel subscription after purged-event kick re-drive"
        );

        // 3. Workflow disabled.
        let wf = state
            .db
            .get_workflow(Scope::Community(cid), workflow_id)
            .await
            .expect("get_workflow");
        assert!(
            !wf.enabled,
            "crash-recovery must disable target's workflows after purged-event kick re-drive"
        );

        // 4. DB state.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("exists");
        assert_eq!(
            final_rec.state, "succeeded",
            "post-marker re-drive must finalize even with the event purged, not strand"
        );
        let detail = state
            .db
            .admin_get_report(Scope::Fleet, report_id)
            .await
            .expect("reload report")
            .expect("exists");
        assert_eq!(detail.report.status, "resolved");
    }

    // ── 3. delivery failure: report resolved but delivery retryable ───────────

    #[tokio::test]
    #[ignore = "requires Postgres — delivery failure leaves report resolved with retryable delivery"]
    async fn delivery_failure_leaves_report_resolved_with_retryable_delivery_state() {
        // Fully finalize a ban, then simulate delivery failures via the outbox
        // worker path (`deliver_one`). The outbox row must use retryable backoff
        // state; terminal `failed` only after exhausting the attempt limit.
        // The report must remain `resolved` throughout.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "delivery-failure").await;
        let target = vec![8u8; 32];
        let actor = vec![9u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Full enforcement cycle: claim → enforcing → ban+marker → finalize.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };

        let _ = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban_with_marker");

        let finalized = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize_success");
        assert!(finalized, "finalize must succeed");

        // Report is resolved.
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_optional(&pool)
                .await
                .expect("status");
        assert_eq!(status.as_deref(), Some("resolved"));

        // Insert a tombstone row with a bogus community UUID so delivery predictably
        // fails (community not found → resolve_tenant fails). This lets us exercise
        // claim-token-fenced retry logic through the real outbox worker path.
        let bogus_community = uuid::Uuid::new_v4(); // not in communities table
        let bogus_channel = uuid::Uuid::new_v4();
        let tombstone_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO relay_admin_outbox (action_id, task_type, payload, dedup_key)
               VALUES ($1, 'tombstone', $2, $3) RETURNING id"#,
        )
        .bind(action_id)
        .bind(serde_json::json!({
            "community_id": bogus_community.to_string(),
            "channel_id": bogus_channel.to_string(),
            "target_event_id": hex::encode(vec![0u8; 32]),
            "action_id": action_id.to_string(),
        }))
        .bind(format!("tombstone-failure-test:{action_id}"))
        .fetch_one(&pool)
        .await
        .expect("insert tombstone outbox row");

        let state = state_from_pool(pool.clone()).await;

        // Run deliver_one through OUTBOX_MAX_ATTEMPTS iterations.
        // Each iteration: claim the pending row, call deliver_one (which fails →
        // calls fail_outbox_row with the claim token internally), verify state.
        for attempt in 1..=buzz_db::relay_admin_actions::OUTBOX_MAX_ATTEMPTS {
            // Reset retry_after and lease so the row is immediately re-claimable.
            sqlx::query(
                "UPDATE relay_admin_outbox \
                 SET retry_after = NULL, held_by = NULL, lease_expires_at = NULL, \
                     outbox_claim_token = NULL WHERE id = $1",
            )
            .bind(tombstone_id)
            .execute(&pool)
            .await
            .expect("reset retry_after");

            let lease_until = chrono::Utc::now() + chrono::Duration::seconds(30);
            let mut batch = state
                .db
                .claim_pending_admin_outbox_batch(
                    Scope::Fleet,
                    "e2e-delivery-fail-worker",
                    lease_until,
                    100,
                )
                .await
                .expect("claim_pending_admin_outbox_batch");

            let row_idx = batch
                .iter()
                .position(|r| r.id == tombstone_id)
                .unwrap_or_else(|| panic!("tombstone row must be in batch on attempt {attempt}"));
            let row = batch.remove(row_idx);

            // deliver_one calls the delivery primitive, which fails (bogus community),
            // then calls fail_outbox_row(row.id, row.claim_token, error) — exercising
            // the full claim-token-fenced failure path.
            crate::handlers::admin_outbox_worker::deliver_one(&state, &row).await;

            let (row_state, row_attempt): (String, i32) =
                sqlx::query_as("SELECT state, attempt_count FROM relay_admin_outbox WHERE id = $1")
                    .bind(tombstone_id)
                    .fetch_one(&pool)
                    .await
                    .expect("fetch row");

            assert_eq!(row_attempt, attempt, "attempt_count must be {attempt}");
            if attempt < buzz_db::relay_admin_actions::OUTBOX_MAX_ATTEMPTS {
                assert_eq!(
                    row_state, "pending",
                    "after {attempt} failures, row must remain pending (retryable)"
                );
            } else {
                assert_eq!(
                    row_state,
                    "failed",
                    "after {} failures, row must be terminal failed",
                    buzz_db::relay_admin_actions::OUTBOX_MAX_ATTEMPTS
                );
            }
        }

        // Report stays resolved even though delivery is exhausted.
        let final_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_optional(&pool)
                .await
                .expect("final status");
        assert_eq!(
            final_status.as_deref(),
            Some("resolved"),
            "report must remain resolved even when delivery is exhausted"
        );
    }

    // ── 4. lease-expiry action takeover by the worker ─────────────────────────

    #[tokio::test]
    #[ignore = "requires Postgres — lease-expiry action takeover"]
    async fn lease_expiry_action_takeover_by_worker() {
        // Two-phase test for the C1-liveness fix:
        //
        // Phase 1: `drive_enforcement_pub` is called with an expired lease token
        //   (simulating a worker whose lease expired mid-mutation). The new
        //   `LeaseLost` path must terminate — not loop — and return an Err.
        //   The action stays in `enforcing` with no step_marker so the recovery
        //   worker can pick it up.
        //
        // Phase 2: `recover_one` (the actual production worker entry point) is
        //   called with a freshly-claimed live token. It must converge the action
        //   to `succeeded`.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "lease-expiry").await;
        let target = vec![10u8; 32];
        let actor = vec![11u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Claim: creates pending action.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        // Advance to enforcing so drive_enforcement_pub sees the right state.
        buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        // Assign an expired lease token: simulates a worker that acquired a lease
        // but it has since expired (e.g. pod stalled for > 60 s).
        let expired_token = uuid::Uuid::new_v4();
        let expired_at = chrono::Utc::now() - chrono::Duration::seconds(300);
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_token = $2, action_lease_expires_at = $3 WHERE id = $1",
        )
        .bind(action_id)
        .bind(expired_token)
        .bind(expired_at)
        .execute(&pool)
        .await
        .expect("install expired lease");

        // Phase 1: call drive_enforcement_pub with the expired token.
        // With the C1-liveness fix, this must return an error (LeaseLost) rather
        // than spinning in a tight loop with the expired token.
        let state = state_from_pool(pool.clone()).await;
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get")
            .expect("exists");
        let host = state
            .db
            .lookup_community_host(Scope::Fleet, cid)
            .await
            .expect("lookup")
            .expect("host");
        let tenant = buzz_core::tenant::TenantContext::resolved(cid, host);
        let result = crate::handlers::report_resolution::drive_enforcement_pub(
            &state,
            &tenant,
            cid,
            report_id,
            &rec.action.clone(),
            rec.reason.as_deref(),
            rec.timeout_until,
            &rec.actor_pubkey.clone(),
            Some(target.as_slice()),
            None,
            None,
            &rec,
            Some(expired_token), // expired caller-supplied token
        )
        .await;
        assert!(
            result.is_err(),
            "drive_enforcement_pub with an expired token must return Err (LeaseLost), not loop"
        );
        let err_msg = format!("{:?}", result.unwrap_err());
        assert!(
            err_msg.contains("lease lost")
                || err_msg.contains("lease_lost")
                || err_msg.contains("LeaseLost"),
            "error must name the lease-lost cause; got: {err_msg}"
        );

        // Action must still be in `enforcing` with step_marker NULL — nothing was committed.
        let after_phase1 = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get after phase1")
            .expect("exists");
        assert_eq!(
            after_phase1.state, "enforcing",
            "action must still be enforcing after LeaseLost"
        );
        assert!(
            after_phase1.step_marker.is_none(),
            "step_marker must be NULL after LeaseLost"
        );

        // Phase 2: recovery worker re-claims and converges the action.
        // Expire the DB-side lease so claim_stranded_action_batch can pick it up.
        sqlx::query("UPDATE relay_admin_actions SET action_lease_expires_at = $2 WHERE id = $1")
            .bind(action_id)
            .bind(chrono::Utc::now() - chrono::Duration::seconds(1))
            .execute(&pool)
            .await
            .expect("expire lease for batch");

        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(120);
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-worker",
            lease_until,
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch after lease expiry");

        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // Action must be succeeded and report resolved.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("final get_action")
            .expect("exists");
        assert_eq!(final_rec.state, "succeeded");

        let report_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                .bind(report_id)
                .fetch_optional(&pool)
                .await
                .expect("report status");
        assert_eq!(report_status.as_deref(), Some("resolved"));

        // Second claim attempt must find nothing (action is now succeeded).
        let batch2 = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-worker-2",
            lease_until,
            10,
        )
        .await
        .expect("second claim_stranded");
        assert!(
            !batch2.iter().any(|c| c.record.id == action_id),
            "succeeded action must not appear in stranded batch"
        );
    }

    // ── 5. success-gated artifacts: nothing published before enforcement ───────

    #[tokio::test]
    #[ignore = "requires Postgres — success-gated delivery: no artifacts before enforcement"]
    async fn success_gated_artifacts_nothing_published_before_enforcement_succeeds() {
        // Verify the key invariant: no outbox rows exist until finalize_success
        // commits. Steps: claim → (check no outbox) → advance+marker → (check no
        // outbox) → finalize → (check outbox rows exist).
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "success-gated").await;
        let target = vec![12u8; 32];
        let actor = vec![13u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        // After claim: no outbox rows.
        let after_claim: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count after claim");
        assert_eq!(after_claim, 0, "no outbox rows after claim (success-gated)");

        // After begin_enforcing + execute_ban_with_marker: still no outbox rows.
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };

        let _ = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban_with_marker");

        let after_mutation: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count after mutation");
        assert_eq!(
            after_mutation, 0,
            "no outbox rows after mutation (before finalize)"
        );

        // After finalize_success: outbox rows must exist.
        let finalized = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize_success");
        assert!(finalized);

        let after_finalize: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("count after finalize");
        assert!(
            after_finalize > 0,
            "outbox rows must exist only after finalization (success-gated)"
        );

        // Full e2e via resolve_report_with_enforcement: same invariant through the
        // production driver entry point.
        let (community_id2, host2) = e2e_community(&pool, "success-gated-e2e").await;
        let target2 = vec![14u8; 32];
        let report_id2 = e2e_report_pubkey(&pool, community_id2, &target2).await;
        let report2 = e2e_admin_report(report_id2, community_id2, &target2);
        let state = state_from_pool(pool.clone()).await;
        let tenant2 = e2e_tenant(community_id2, &host2);

        let result = crate::handlers::report_resolution::resolve_report_with_enforcement(
            &state,
            &tenant2,
            &report2,
            "ban",
            None,
            None,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "relay_operator",
        )
        .await;
        assert!(
            result.is_ok(),
            "full enforcement via production driver must succeed: {result:?}"
        );

        let action_id2 = result.unwrap().action_id;
        let outbox_e2e: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'relay_admin' AND payload->>'action_id' = $1",
        )
        .bind(action_id2.to_string())
        .fetch_one(&pool)
        .await
        .expect("e2e outbox count");
        assert!(
            outbox_e2e > 0,
            "production driver must create outbox rows on success"
        );
    }

    // ── 6. 9044 vs processing through the actual 9044 adapter ─────────────────

    #[tokio::test]
    #[ignore = "requires Postgres — 9044 adapter against processing report fails cleanly"]
    async fn community_9044_through_actual_adapter_against_processing_report() {
        // Drive through `handle_moderation_command` — the production dispatch boundary
        // that performs ban checks, freshness checks, kind routing, and actor derivation —
        // against a report already in 'processing'. The CAS must fail cleanly —
        // no orphan audit row.
        use nostr::{EventBuilder, Kind, Tag};

        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "9044-adapter").await;
        let target = vec![15u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);

        // Generate actor keys and register as community owner (authorize_moderation_action
        // checks relay_members before dispatching).
        let actor_keys = nostr::Keys::generate();
        let actor_pubkey = actor_keys.public_key().to_bytes().to_vec();
        let actor_hex = hex::encode(&actor_pubkey);
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'owner')",
        )
        .bind(community_id)
        .bind(&actor_hex)
        .execute(&pool)
        .await
        .expect("insert owner");

        // Create a report with a known report_event_id (needed for the `report` tag).
        let uid = uuid::Uuid::new_v4();
        let report_event_id_bytes: Vec<u8> = uid
            .as_bytes()
            .iter()
            .chain(uid.as_bytes().iter())
            .copied()
            .collect();
        let report_event_id_hex = hex::encode(&report_event_id_bytes);

        let report_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO moderation_reports
               (community_id, report_event_id, reporter_pubkey, target_kind,
                target_pubkey, report_type, channel_id)
               VALUES ($1, $2, $3, 'pubkey', $4, 'harassment', '00000000-0000-0000-0000-000000000000'::uuid) RETURNING id"#,
        )
        .bind(community_id)
        .bind(report_event_id_bytes.as_slice())
        .bind(vec![0u8; 32])
        .bind(&target)
        .fetch_one(&pool)
        .await
        .expect("insert report");

        // HTTP enforcement: move report to 'processing'.
        let _ = buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor_pubkey,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("enforcement claim");

        // Community 9044 path — drive through handle_moderation_command, which
        // performs ban checks, freshness validation, kind dispatch, actor derivation,
        // and ultimately resolves via resolve_report_decision_only →
        // resolve_report_decision_atomic. Construct a kind-9044 event signed with
        // current time so the freshness check passes (±120 s window).
        let event = EventBuilder::new(Kind::Custom(9044), "")
            .tags([
                Tag::parse(["report", &report_event_id_hex]).unwrap(),
                Tag::parse(["status", "dismissed"]).unwrap(),
                Tag::parse(["action", "dismiss"]).unwrap(),
            ])
            .sign_with_keys(&actor_keys)
            .expect("sign 9044 event");

        let result = crate::handlers::moderation_commands::handle_moderation_command(
            &tenant, &state, &event,
        )
        .await;

        // The CAS must fail because the report is in 'processing', not 'open'.
        assert!(
            result.is_err(),
            "9044 adapter against processing report must return error: {result:?}"
        );

        // Exactly one audit row (from the enforcement claim); the 9044 attempt
        // must not have inserted an orphan.
        let audit_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1")
                .bind(community_id)
                .fetch_one(&pool)
                .await
                .expect("audit count");
        assert_eq!(
            audit_count, 1,
            "no orphan audit row from failed 9044 adapter call"
        );
    }

    // ── Race C1: stale action lease token rejected at mutation boundary ───────

    #[tokio::test]
    #[ignore = "requires Postgres — stale action lease token cannot commit mutation"]
    async fn stale_action_lease_token_rejected_at_mutation() {
        // Two concurrent workers claim the same action batch.  Simulate: worker A
        // holds token A, its lease expires, worker B re-claims (token B).  Worker A
        // must NOT be able to commit the domain mutation — `execute_ban_with_marker`
        // returns `false` when the token no longer matches the live row.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "race-c1").await;
        let target = vec![20u8; 32];
        let actor = vec![21u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Claim and advance to enforcing.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        // Worker A acquires lease.
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let stale_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease A")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };

        // Simulate lease expiry by back-dating the expiry in the DB.
        let expired = chrono::Utc::now() - chrono::Duration::seconds(300);
        sqlx::query("UPDATE relay_admin_actions SET action_lease_expires_at = $2 WHERE id = $1")
            .bind(action_id)
            .bind(expired)
            .execute(&pool)
            .await
            .expect("expire lease");

        // Worker B re-claims (new token, fresh expiry).
        let valid_token = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id,
            chrono::Utc::now() + chrono::Duration::seconds(60),
        )
        .await
        .expect("acquire lease B")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("expected Acquired for B, got {other:?}"),
        };

        // Worker A attempts mutation with stale token — must be rejected.
        let stale_result = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            stale_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban stale");
        assert!(
            !stale_result,
            "stale token must not commit mutation (execute_ban_with_marker returned true)"
        );

        // Domain row must be untouched (no ban entry written by stale worker).
        let ban_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM community_bans WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(community_id)
        .bind(&target)
        .fetch_one(&pool)
        .await
        .expect("ban count");
        assert_eq!(
            ban_count, 0,
            "stale worker must not have written community_bans row"
        );

        // step_marker must still be NULL (mutation was rolled back).
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert!(
            rec.step_marker.is_none(),
            "step_marker must be NULL after stale token rejection; got {:?}",
            rec.step_marker
        );

        // Worker B commits successfully with its valid token.
        let valid_result = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            valid_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban valid");
        assert!(valid_result, "valid token must commit mutation");

        let rec2 = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action after valid")
            .expect("action exists");
        assert_eq!(
            rec2.step_marker.as_deref(),
            Some("mutation_committed"),
            "step_marker must be set after valid commit"
        );
    }

    // ── Race C2: stale outbox claim token cannot overwrite newer worker's result

    #[tokio::test]
    #[ignore = "requires Postgres — stale outbox claim token rejected on completion"]
    async fn stale_outbox_claim_token_rejected_on_completion() {
        // Worker A claims an outbox row (token A), its lease expires, worker B
        // re-claims (token B) and marks it delivered.  Worker A then tries to
        // record a failure with its stale token — must be rejected (zero rows
        // updated), so the delivered row is not rewritten to pending/failed.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "race-c2").await;
        let target = vec![22u8; 32];
        let actor = vec![23u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Full finalization to produce an outbox row.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");

        let lease_token = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id,
            chrono::Utc::now() + chrono::Duration::seconds(60),
        )
        .await
        .expect("acquire lease")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("expected Acquired, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban");

        let finalized = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize");
        assert!(finalized, "finalize must succeed");

        // Queue a legacy row, as a relay that predates the generic outbox did;
        // the claim-token fence is the legacy drain's.
        let outbox_id = insert_legacy_delivery(
            &pool,
            action_id,
            "reporter_notice",
            serde_json::json!({
                "action_id": action_id.to_string(),
                "community_id": community_id.to_string(),
            }),
        )
        .await;

        // Worker A claims the row (token A).
        let state = state_from_pool(pool.clone()).await;
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(30);
        let batch_a = state
            .db
            .claim_pending_admin_outbox_batch(Scope::Fleet, "race-c2-worker-a", lease_until, 100)
            .await
            .expect("claim batch A");
        let row_a = batch_a
            .iter()
            .find(|r| r.id == outbox_id)
            .expect("outbox row must be in batch A");
        let stale_claim_token = row_a.claim_token;

        // Expire worker A's lease.
        sqlx::query("UPDATE relay_admin_outbox SET lease_expires_at = $2 WHERE id = $1")
            .bind(outbox_id)
            .bind(chrono::Utc::now() - chrono::Duration::seconds(60))
            .execute(&pool)
            .await
            .expect("expire outbox lease");

        // Worker B re-claims (token B) and marks delivered.
        let batch_b = state
            .db
            .claim_pending_admin_outbox_batch(
                Scope::Fleet,
                "race-c2-worker-b",
                chrono::Utc::now() + chrono::Duration::seconds(30),
                100,
            )
            .await
            .expect("claim batch B");
        let row_b = batch_b
            .iter()
            .find(|r| r.id == outbox_id)
            .expect("outbox row must be in batch B");
        let valid_claim_token = row_b.claim_token;
        assert_ne!(
            stale_claim_token, valid_claim_token,
            "claim tokens must differ"
        );

        let delivered = buzz_db::relay_admin_actions::mark_outbox_delivered(
            &pool,
            outbox_id,
            valid_claim_token,
        )
        .await
        .expect("mark_delivered B");
        assert!(delivered, "worker B must mark delivered");

        // Verify delivered.
        let state_after_b: String =
            sqlx::query_scalar("SELECT state FROM relay_admin_outbox WHERE id = $1")
                .bind(outbox_id)
                .fetch_one(&pool)
                .await
                .expect("state after B");
        assert_eq!(
            state_after_b, "delivered",
            "row must be delivered after worker B"
        );

        // Worker A tries to record a failure with stale token — must fail (0 rows updated).
        let stale_fail = buzz_db::relay_admin_actions::fail_outbox_row(
            &pool,
            outbox_id,
            stale_claim_token,
            "stale error",
        )
        .await
        .expect("fail_outbox_row stale");
        assert!(
            !stale_fail,
            "stale claim token must not update already-delivered row"
        );

        // Row must still be delivered, not rewritten.
        let state_after_stale: String =
            sqlx::query_scalar("SELECT state FROM relay_admin_outbox WHERE id = $1")
                .bind(outbox_id)
                .fetch_one(&pool)
                .await
                .expect("state after stale fail");
        assert_eq!(
            state_after_stale, "delivered",
            "stale worker fail must not rewrite delivered row to failed/pending"
        );

        // mark_outbox_delivered with stale token on a non-pending row also returns false.
        let stale_delivered = buzz_db::relay_admin_actions::mark_outbox_delivered(
            &pool,
            outbox_id,
            stale_claim_token,
        )
        .await
        .expect("mark_delivered stale");
        assert!(
            !stale_delivered,
            "stale mark_delivered on already-delivered row must return false"
        );
    }

    // ── Race C3: failed durable system-message insert is not marked delivered ─

    #[tokio::test]
    #[ignore = "requires Postgres — failed emit_system_message insert is not marked delivered"]
    async fn failed_system_message_insert_not_marked_delivered() {
        // `emit_system_message` propagates durable event insert failures (previously
        // it swallowed them). This test verifies that `deliver_one` correctly calls
        // `fail_outbox_row` (not `mark_outbox_delivered`) when the insert itself
        // fails — so nothing is durably persisted, and the row is NOT marked delivered.
        //
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "race-c3").await;
        let target = vec![24u8; 32];
        let actor = vec![25u8; 32];
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Build a real community + channel so resolve_tenant succeeds and
        // deliver_tombstone has a channel_id to pass to emit_system_message.
        let channel_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO channels (community_id, name, channel_type, created_by)
               VALUES ($1, 'c3-test', 'stream', $2) RETURNING id"#,
        )
        .bind(community_id)
        .bind(actor.as_slice())
        .fetch_one(&pool)
        .await
        .expect("create test channel");

        // Finalize an action so we have a real action_id to attach the outbox row to.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_token = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id,
            chrono::Utc::now() + chrono::Duration::seconds(60),
        )
        .await
        .expect("acquire lease")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("expected Acquired, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            &target,
            &actor,
            None,
        )
        .await
        .expect("execute_ban");
        let _ = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize");

        // Insert a tombstone outbox row with a real channel_id so resolve_tenant
        // and all payload parsing succeed; deliver_tombstone reaches emit_system_message.
        let fail_outbox_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO relay_admin_outbox (action_id, task_type, payload, dedup_key)
               VALUES ($1, 'tombstone', $2, $3) RETURNING id"#,
        )
        .bind(action_id)
        .bind(serde_json::json!({
            "community_id": community_id.to_string(),
            "channel_id": channel_id.to_string(),
            "target_event_id": hex::encode(vec![0u8; 32]),
            "action_id": action_id.to_string(),
        }))
        .bind(format!("c3-test:{action_id}"))
        .fetch_one(&pool)
        .await
        .expect("insert fail-outbox row");

        // Inject a durable insert failure only in this per-test database. This
        // exercises error propagation and retry state independently of the floor.
        sqlx::raw_sql(
            "CREATE FUNCTION reject_c3_system_message() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN IF NEW.kind = 40099 THEN \
             RAISE EXCEPTION 'injected system-message insert failure' USING ERRCODE = '23514'; \
             END IF; RETURN NEW; END $$; \
             CREATE TRIGGER reject_c3_system_message BEFORE INSERT ON events \
             FOR EACH ROW EXECUTE FUNCTION reject_c3_system_message();",
        )
        .execute(&pool)
        .await
        .expect("install isolated insert failure");
        let fresh_state = state_from_pool(pool.clone()).await;

        // Claim the row so deliver_one has a real claim token.
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(30);
        let mut batch = fresh_state
            .db
            .claim_pending_admin_outbox_batch(Scope::Fleet, "race-c3-worker", lease_until, 100)
            .await
            .expect("claim outbox batch");
        let row_idx = batch
            .iter()
            .position(|r| r.id == fail_outbox_id)
            .expect("fail_outbox_id must be in batch");
        let row = batch.remove(row_idx);

        // deliver_one fails inside emit_system_message at insert_event and
        // must call fail_outbox_row —
        // NOT mark_outbox_delivered.
        crate::handlers::admin_outbox_worker::deliver_one(&fresh_state, &row).await;

        sqlx::raw_sql(
            "DROP TRIGGER reject_c3_system_message ON events; \
             DROP FUNCTION reject_c3_system_message();",
        )
        .execute(&pool)
        .await
        .expect("remove isolated insert failure");

        // No tombstone event was persisted — the failure was inside insert_event.
        let post_event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE community_id = $1 AND channel_id = $2 AND kind = 40099",
        )
        .bind(community_id)
        .bind(channel_id)
        .fetch_one(&pool)
        .await
        .expect("post-delivery event count");
        assert_eq!(
            post_event_count, 0,
            "no tombstone event must be persisted when insert_event failed"
        );

        // Row must be `pending` (retryable), not `delivered` (nothing was persisted).
        let (row_state, attempt): (String, i32) =
            sqlx::query_as("SELECT state, attempt_count FROM relay_admin_outbox WHERE id = $1")
                .bind(fail_outbox_id)
                .fetch_one(&pool)
                .await
                .expect("fetch row state");

        assert_ne!(
            row_state, "delivered",
            "row must not be marked delivered when durable insert failed"
        );
        assert_eq!(
            row_state, "pending",
            "failed delivery must leave row pending (retryable), not delivered"
        );
        assert_eq!(attempt, 1, "attempt_count must be 1 after one failure");
    }

    // ── Generic outbox delivery: retries and the legacy drain ─────────────────

    /// Queue an admin delivery in the generic outbox for `community_id`, in
    /// the community's home, in its own transaction.
    async fn queue_delivery(
        state: &Arc<crate::state::AppState>,
        community_id: uuid::Uuid,
        action_id: uuid::Uuid,
        task_type: &str,
        payload: serde_json::Value,
    ) -> uuid::Uuid {
        queue_delivery_with_attempts(
            state,
            community_id,
            action_id,
            task_type,
            payload,
            buzz_db::relay_admin_actions::OUTBOX_MAX_ATTEMPTS,
        )
        .await
    }

    /// [`queue_delivery`] with an attempt limit of `max_attempts`.
    async fn queue_delivery_with_attempts(
        state: &Arc<crate::state::AppState>,
        community_id: uuid::Uuid,
        action_id: uuid::Uuid,
        task_type: &str,
        payload: serde_json::Value,
        max_attempts: i32,
    ) -> uuid::Uuid {
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let mut tx = state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(cid))
            .await
            .expect("begin write transaction");
        let mut payload = payload;
        payload["action_id"] = action_id.to_string().into();
        payload["task_type"] = task_type.into();
        let dedup_key = format!("{task_type}:{action_id}");
        let queued = buzz_db::outbox::enqueue_in_transaction(
            &mut tx,
            &buzz_db::outbox::NewOutboxItem {
                channel_id: None,
                kind: crate::handlers::admin_outbox_worker::KIND,
                dedup_key: Some(&dedup_key),
                payload: &payload,
                max_attempts,
                run_after: std::time::Duration::ZERO,
                expires_after: None,
            },
        )
        .await
        .expect("enqueue delivery");
        assert!(queued, "a new dedup key queues an item");
        tx.commit().await.expect("commit");
        sqlx::query_scalar("SELECT id FROM outbox WHERE community_id = $1 AND dedup_key = $2")
            .bind(community_id)
            .bind(dedup_key)
            .fetch_one(state.db.pool())
            .await
            .expect("queued item id")
    }

    #[tokio::test]
    #[ignore = "requires Postgres — a failing admin delivery retries to the attempt limit"]
    async fn failing_delivery_retries_until_its_attempts_are_used() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "delivery-retry").await;
        let state = state_from_pool(pool.clone()).await;

        // The payload names a community that does not exist, so the tenant
        // lookup fails on every attempt and the delivery cannot succeed.
        let item_id = queue_delivery(
            &state,
            community_id,
            uuid::Uuid::new_v4(),
            "tombstone",
            serde_json::json!({
                "community_id": uuid::Uuid::new_v4().to_string(),
                "channel_id": uuid::Uuid::new_v4().to_string(),
                "target_event_id": hex::encode([0u8; 32]),
                "actor": hex::encode([1u8; 32]),
            }),
        )
        .await;

        let limit = buzz_db::relay_admin_actions::OUTBOX_MAX_ATTEMPTS;
        for attempt in 1..=limit {
            let delivered = deliver_queued(&state, community_id).await;
            assert_eq!(delivered.len(), 1, "attempt {attempt} claims the item");
            assert!(
                matches!(delivered[0].1, buzz_outbox::Outcome::Retry { .. }),
                "attempt {attempt} fails: {delivered:?}"
            );
            assert_eq!(delivered[0].2.attempt, attempt);
            let (row_state, attempts): (String, i32) =
                sqlx::query_as("SELECT state, attempts FROM outbox WHERE id = $1")
                    .bind(item_id)
                    .fetch_one(&pool)
                    .await
                    .expect("fetch item");
            assert_eq!(attempts, attempt, "attempts count claims");
            let want = if attempt < limit { "pending" } else { "failed" };
            assert_eq!(row_state, want, "after {attempt} failures");
        }
        assert!(
            deliver_queued(&state, community_id).await.is_empty(),
            "an exhausted item is not claimed again"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres — the legacy drain and the outbox worker both deliver"]
    async fn legacy_rows_and_outbox_items_are_both_delivered() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "delivery-both").await;
        let actor = vec![0x41u8; 32];
        let channel_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO channels (community_id, name, channel_type, created_by)
               VALUES ($1, 'both-queues', 'stream', $2) RETURNING id"#,
        )
        .bind(community_id)
        .bind(actor.as_slice())
        .fetch_one(&pool)
        .await
        .expect("create test channel");
        let state = state_from_pool(pool.clone()).await;
        let payload = |target: u8| {
            serde_json::json!({
                "community_id": community_id.to_string(),
                "channel_id": channel_id.to_string(),
                "target_event_id": hex::encode([target; 32]),
                "actor": hex::encode(&actor),
            })
        };

        // One tombstone queued before the upgrade, in the old table, and one
        // after it, in the generic outbox.
        let legacy_action = uuid::Uuid::new_v4();
        let legacy_id =
            insert_legacy_delivery(&pool, legacy_action, "tombstone", payload(0x51)).await;
        let queued_action = uuid::Uuid::new_v4();
        let queued_id = queue_delivery(
            &state,
            community_id,
            queued_action,
            "tombstone",
            payload(0x52),
        )
        .await;

        // The drain's batch, narrowed to this test's row: another test's
        // claim may hold any other due row of the shared table.
        park_legacy_rows(&pool, &[legacy_id]).await;
        let batch = claim_legacy_rows(&pool, &[legacy_id], "both".to_owned()).await;
        assert_eq!(batch.len(), 1, "the drain claims the legacy row");
        crate::handlers::admin_outbox_worker::deliver_claimed(
            &state,
            batch,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await;
        let delivered = deliver_queued(&state, community_id).await;
        assert!(
            delivered
                .iter()
                .any(|(_, outcome, item)| item.id == queued_id
                    && *outcome == buzz_outbox::Outcome::Done),
            "the worker delivers the queued item: {delivered:?}"
        );

        let legacy_state: String =
            sqlx::query_scalar("SELECT state FROM relay_admin_outbox WHERE id = $1")
                .bind(legacy_id)
                .fetch_one(&pool)
                .await
                .expect("legacy state");
        assert_eq!(legacy_state, "delivered");
        let queued_state: String = sqlx::query_scalar("SELECT state FROM outbox WHERE id = $1")
            .bind(queued_id)
            .fetch_one(&pool)
            .await
            .expect("queued state");
        assert_eq!(queued_state, "done");
        let tombstones: Vec<String> = sqlx::query_scalar(
            "SELECT content FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND kind = 40099 ORDER BY content",
        )
        .bind(community_id)
        .bind(channel_id)
        .fetch_all(&pool)
        .await
        .expect("tombstone events");
        assert_eq!(tombstones.len(), 2, "both deliveries emitted a tombstone");
    }

    // ── Generic outbox worker: lost finishes, shutdown, mixed versions ────────

    /// The production outbox store narrowed to one community's home scope, so
    /// a worker under test claims only that community's items however many
    /// tests share the database. `lose_finishes` finishes are dropped, as if
    /// the worker had lost its connection after the handler ran: the item
    /// stays leased until its lease ends.
    #[derive(Clone)]
    struct HomeQueue {
        store: buzz_outbox::OutboxStore,
        scope: Scope,
        lose_finishes: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl HomeQueue {
        fn new(state: &Arc<crate::state::AppState>, community_id: uuid::Uuid) -> Self {
            Self {
                store: state.db.outbox_store(),
                scope: Scope::channel_or_home(
                    buzz_core::CommunityId::from_uuid(community_id),
                    None,
                ),
                lose_finishes: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }
    }

    impl buzz_outbox::Queue for HomeQueue {
        async fn due_scopes(
            &self,
            _kind: &'static str,
            _skip: &[buzz_core::CommunityId],
            _limit: i64,
        ) -> Result<Vec<Scope>, buzz_outbox::DbError> {
            Ok(vec![self.scope.clone()])
        }

        async fn claim(
            &self,
            scope: &Scope,
            kind: &'static str,
            limit: i64,
            lease: std::time::Duration,
        ) -> Result<buzz_outbox::Claim, buzz_outbox::DbError> {
            self.store.claim_due(scope, &[kind], limit, lease).await
        }

        async fn finish(
            &self,
            item: &buzz_outbox::ClaimedItem,
            finish: buzz_outbox::Finish,
        ) -> Result<buzz_outbox::Finished, buzz_outbox::DbError> {
            use std::sync::atomic::Ordering;
            let lose = self
                .lose_finishes
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if lose {
                return Ok(buzz_outbox::Finished::Lost);
            }
            self.store.finish(item, finish).await
        }

        async fn finished_scopes(
            &self,
            _kind: &'static str,
            _done_age: std::time::Duration,
            _failed_age: std::time::Duration,
            _skip: &[buzz_core::CommunityId],
            _limit: i64,
        ) -> Result<Vec<Scope>, buzz_outbox::DbError> {
            Ok(Vec::new())
        }

        async fn prune(
            &self,
            _scope: &Scope,
            _kind: &'static str,
            _done_age: std::time::Duration,
            _failed_age: std::time::Duration,
            _limit: i64,
        ) -> Result<u64, buzz_outbox::DbError> {
            Ok(0)
        }
    }

    /// The production handler, cancelling `shutdown` as the first item of a
    /// batch starts, so the rest of the claimed batch is not yet started.
    struct StopWithFirstItem {
        inner: crate::handlers::admin_outbox_worker::AdminDeliveryHandler,
        shutdown: tokio_util::sync::CancellationToken,
        started: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl buzz_outbox::Handler for StopWithFirstItem {
        async fn handle(&self, item: &buzz_outbox::ClaimedItem) -> buzz_outbox::Outcome {
            use std::sync::atomic::Ordering;
            if self.started.fetch_add(1, Ordering::SeqCst) == 0 {
                self.shutdown.cancel();
            }
            self.inner.handle(item).await
        }
    }

    /// A community with a stream channel, for tombstone deliveries.
    async fn community_with_channel(
        pool: &sqlx::PgPool,
        label: &str,
    ) -> (uuid::Uuid, uuid::Uuid, Vec<u8>) {
        let (community_id, _host) = e2e_community(pool, label).await;
        let actor = vec![0x61u8; 32];
        let channel_id: uuid::Uuid = sqlx::query_scalar(
            r#"INSERT INTO channels (community_id, name, channel_type, created_by)
               VALUES ($1, $2, 'stream', $3) RETURNING id"#,
        )
        .bind(community_id)
        .bind(label)
        .bind(actor.as_slice())
        .fetch_one(pool)
        .await
        .expect("create test channel");
        (community_id, channel_id, actor)
    }

    fn tombstone_payload(
        community_id: uuid::Uuid,
        channel_id: uuid::Uuid,
        actor: &[u8],
        target: u8,
    ) -> serde_json::Value {
        serde_json::json!({
            "community_id": community_id.to_string(),
            "channel_id": channel_id.to_string(),
            "target_event_id": hex::encode([target; 32]),
            "actor": hex::encode(actor),
        })
    }

    async fn system_message_ids(
        pool: &sqlx::PgPool,
        community_id: uuid::Uuid,
        channel_id: uuid::Uuid,
    ) -> Vec<Vec<u8>> {
        sqlx::query_scalar(
            "SELECT id FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND kind = 40099 ORDER BY id",
        )
        .bind(community_id)
        .bind(channel_id)
        .fetch_all(pool)
        .await
        .expect("system message ids")
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis — a delivery whose finish is lost stores one event and publishes again"]
    async fn a_redelivery_after_a_lost_finish_stores_one_event_and_publishes_again() {
        use futures::StreamExt;
        let pool = e2e_pool().await;
        let (community_id, channel_id, actor) = community_with_channel(&pool, "lost-finish").await;
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        let state = state_from_pool_with_redis(pool.clone(), &redis_url).await;
        let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
            .bind(community_id)
            .fetch_one(&pool)
            .await
            .expect("community host");
        let tenant = buzz_core::tenant::TenantContext::resolved(
            buzz_core::CommunityId::from_uuid(community_id),
            host,
        );
        let topic = buzz_pubsub::EventTopicKey::from_context(
            &tenant,
            buzz_pubsub::EventTopic::Channel(channel_id),
        )
        .redis_channel();
        let mut subscription = redis::Client::open(redis_url.as_str())
            .expect("redis client")
            .get_async_pubsub()
            .await
            .expect("redis pubsub");
        subscription.subscribe(&topic).await.expect("subscribe");

        let item_id = queue_delivery(
            &state,
            community_id,
            uuid::Uuid::new_v4(),
            "tombstone",
            tombstone_payload(community_id, channel_id, &actor, 0x71),
        )
        .await;
        let queue = HomeQueue::new(&state, community_id);
        queue
            .lose_finishes
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let mut worker = buzz_outbox::Worker::new(
            queue.clone(),
            crate::handlers::admin_outbox_worker::handler(&state),
            crate::handlers::admin_outbox_worker::policy(),
        );
        let shutdown = tokio_util::sync::CancellationToken::new();

        // The handler stores and publishes the event, then the finish write
        // is lost: the item stays leased.
        let first = worker.tick(&shutdown).await.expect("first tick");
        assert_eq!((first.claimed, first.lost), (1, 1), "{first:?}");
        let stored = system_message_ids(&pool, community_id, channel_id).await;
        assert_eq!(stored.len(), 1, "the first run stores the tombstone");
        let (row_state, attempts): (String, i32) =
            sqlx::query_as("SELECT state, attempts FROM outbox WHERE id = $1")
                .bind(item_id)
                .fetch_one(&pool)
                .await
                .expect("item after a lost finish");
        assert_eq!((row_state.as_str(), attempts), ("pending", 1));
        let idle = worker.tick(&shutdown).await.expect("tick inside the lease");
        assert_eq!(idle.claimed, 0, "a leased item is not claimed again");

        // The lease ends and the item is claimed again.
        sqlx::query(
            "UPDATE outbox SET next_attempt_at = now() - interval '1 second' WHERE id = $1",
        )
        .bind(item_id)
        .execute(&pool)
        .await
        .expect("end the lease");
        let second = worker.tick(&shutdown).await.expect("second tick");
        assert_eq!((second.claimed, second.done), (1, 1), "{second:?}");

        // One durable event, the same id as the first run's; the item is done
        // on its second attempt.
        assert_eq!(
            system_message_ids(&pool, community_id, channel_id).await,
            stored,
            "the retry stores the same event id, not a second event"
        );
        let (row_state, attempts): (String, i32) =
            sqlx::query_as("SELECT state, attempts FROM outbox WHERE id = $1")
                .bind(item_id)
                .fetch_one(&pool)
                .await
                .expect("item after the retry");
        assert_eq!((row_state.as_str(), attempts), ("done", 2));

        // Live fan-out is not deduplicated: both runs published the event.
        let mut messages = subscription.on_message();
        for run in 1..=2 {
            let message = tokio::time::timeout(std::time::Duration::from_secs(5), messages.next())
                .await
                .unwrap_or_else(|_| panic!("run {run} published the tombstone"))
                .expect("subscription open");
            let published: nostr::Event =
                serde_json::from_str(&message.get_payload::<String>().expect("payload"))
                    .expect("published event");
            assert_eq!(published.id.as_bytes().as_slice(), stored[0].as_slice());
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres — shutdown during a claimed batch releases the unstarted items without spending an attempt"]
    async fn shutdown_during_a_claimed_batch_releases_unstarted_items_free() {
        let pool = e2e_pool().await;
        let (community_id, channel_id, actor) = community_with_channel(&pool, "stop-batch").await;
        let state = state_from_pool(pool.clone()).await;
        let mut item_ids = Vec::new();
        for target in 0x81u8..0x84 {
            item_ids.push(
                queue_delivery(
                    &state,
                    community_id,
                    uuid::Uuid::new_v4(),
                    "tombstone",
                    tombstone_payload(community_id, channel_id, &actor, target),
                )
                .await,
            );
        }
        let queue = HomeQueue::new(&state, community_id);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut worker = buzz_outbox::Worker::new(
            queue.clone(),
            StopWithFirstItem {
                inner: crate::handlers::admin_outbox_worker::handler(&state),
                shutdown: shutdown.clone(),
                started: Arc::clone(&started),
            },
            crate::handlers::admin_outbox_worker::policy(),
        );

        // All three are claimed in one batch; the shutdown arrives as the
        // first starts.
        let report = worker.tick(&shutdown).await.expect("tick");
        assert_eq!(
            (report.claimed, report.done, report.released),
            (3, 1, 2),
            "{report:?}"
        );
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            system_message_ids(&pool, community_id, channel_id)
                .await
                .len(),
            1,
            "only the started item delivered"
        );
        let rows: Vec<(String, i32, bool)> = sqlx::query_as(
            "SELECT state, attempts, claim_id IS NULL FROM outbox \
             WHERE community_id = $1 AND kind = $2 ORDER BY state",
        )
        .bind(community_id)
        .bind(crate::handlers::admin_outbox_worker::KIND)
        .fetch_all(&pool)
        .await
        .expect("items after shutdown");
        assert_eq!(
            rows,
            vec![
                ("done".to_owned(), 1, true),
                ("pending".to_owned(), 0, true),
                ("pending".to_owned(), 0, true),
            ],
            "unstarted items are pending again, unclaimed, with no attempt spent"
        );

        // The next worker takes the released items at once.
        let restart = tokio_util::sync::CancellationToken::new();
        let mut next = buzz_outbox::Worker::new(
            queue.clone(),
            crate::handlers::admin_outbox_worker::handler(&state),
            crate::handlers::admin_outbox_worker::policy(),
        );
        let report = next.tick(&restart).await.expect("restart tick");
        assert_eq!((report.claimed, report.done), (2, 2), "{report:?}");
    }

    /// The production handler, but the first item to start cancels `shutdown`
    /// and never finishes, as a delivery hung on a dead connection would.
    struct HangWithFirstItem {
        shutdown: tokio_util::sync::CancellationToken,
        started: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl buzz_outbox::Handler for HangWithFirstItem {
        async fn handle(&self, _item: &buzz_outbox::ClaimedItem) -> buzz_outbox::Outcome {
            use std::sync::atomic::Ordering;
            self.started.fetch_add(1, Ordering::SeqCst);
            self.shutdown.cancel();
            std::future::pending().await
        }
    }

    /// A batch whose handler hangs, with every item on its last attempt: the
    /// worker is stopped through the shutdown deadline (a timed join, then an
    /// abort, as `join_workers` does), and a fresh worker must still deliver
    /// the items that never started. If their release waited for the whole
    /// batch, the abort would leave them claimed with their one attempt
    /// charged, and the next claim would fail them without a handler run.
    #[tokio::test]
    #[ignore = "requires Postgres — an aborted worker leaves its unstarted last-attempt items deliverable"]
    async fn a_deadline_abort_leaves_unstarted_last_attempt_items_deliverable() {
        let pool = e2e_pool().await;
        let (community_id, channel_id, actor) = community_with_channel(&pool, "abort-batch").await;
        let state = state_from_pool(pool.clone()).await;
        for target in 0xa1u8..0xa4 {
            queue_delivery_with_attempts(
                &state,
                community_id,
                uuid::Uuid::new_v4(),
                "tombstone",
                tombstone_payload(community_id, channel_id, &actor, target),
                1,
            )
            .await;
        }
        let queue = HomeQueue::new(&state, community_id);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker = buzz_outbox::Worker::new(
            queue.clone(),
            HangWithFirstItem {
                shutdown: shutdown.clone(),
                started: Arc::clone(&started),
            },
            crate::handlers::admin_outbox_worker::policy(),
        );
        let mut handle = tokio::spawn(worker.run(shutdown.clone()));

        // The first handler hangs after cancelling; the join then waits for
        // the deadline and aborts, the same two steps as `join_workers`.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let joined = tokio::time::timeout_at(deadline, &mut handle).await;
        assert!(joined.is_err(), "the hung handler holds the worker");
        handle.abort();
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);

        let rows: Vec<(String, i32, bool)> = sqlx::query_as(
            "SELECT state, attempts, claim_id IS NULL FROM outbox \
             WHERE community_id = $1 AND kind = $2 ORDER BY attempts DESC",
        )
        .bind(community_id)
        .bind(crate::handlers::admin_outbox_worker::KIND)
        .fetch_all(&pool)
        .await
        .expect("items after the abort");
        assert_eq!(
            rows,
            vec![
                ("pending".to_owned(), 1, false),
                ("pending".to_owned(), 0, true),
                ("pending".to_owned(), 0, true),
            ],
            "the hung item stays leased; the unstarted two were released, attempts refunded"
        );

        // A fresh worker delivers the two that never started.
        let restart = tokio_util::sync::CancellationToken::new();
        let mut next = buzz_outbox::Worker::new(
            queue,
            crate::handlers::admin_outbox_worker::handler(&state),
            crate::handlers::admin_outbox_worker::policy(),
        );
        let report = next.tick(&restart).await.expect("fresh worker tick");
        assert_eq!(
            (report.claimed, report.done, report.abandoned),
            (2, 2, 0),
            "{report:?}"
        );
    }

    /// Push legacy rows out of the reach of other tests' claims, which take
    /// any due row of the shared table.
    async fn park_legacy_rows(pool: &sqlx::PgPool, ids: &[uuid::Uuid]) {
        sqlx::query(
            "UPDATE relay_admin_outbox SET retry_after = now() + interval '1 hour' \
             WHERE id = ANY($1)",
        )
        .bind(ids)
        .execute(pool)
        .await
        .expect("park rows");
    }

    /// Lease exactly the legacy rows `ids` to `worker`, the way the production
    /// claim does, with a fresh claim token each.
    async fn claim_legacy_rows(
        pool: &sqlx::PgPool,
        ids: &[uuid::Uuid],
        worker: String,
    ) -> Vec<buzz_db::relay_admin_actions::OutboxRecord> {
        use sqlx::Row;
        sqlx::query(
            "UPDATE relay_admin_outbox \
             SET held_by = $2, lease_expires_at = now() + interval '30 seconds', \
                 outbox_claim_token = gen_random_uuid() \
             WHERE id = ANY($1) AND state = 'pending' \
             RETURNING id, action_id, task_type, payload, state, dedup_key, \
                       error_message, attempt_count, created_at, outbox_claim_token",
        )
        .bind(ids)
        .bind(&worker)
        .fetch_all(pool)
        .await
        .expect("claim this test's rows")
        .into_iter()
        .map(|row| buzz_db::relay_admin_actions::OutboxRecord {
            id: row.get("id"),
            action_id: row.get("action_id"),
            task_type: row.get("task_type"),
            payload: row.get("payload"),
            state: row.get("state"),
            dedup_key: row.get("dedup_key"),
            error_message: row.get("error_message"),
            attempt_count: row.get("attempt_count"),
            claim_token: row.get("outbox_claim_token"),
            created_at: row.get("created_at"),
        })
        .collect()
    }

    #[tokio::test]
    #[ignore = "requires Postgres — the legacy drain stops claiming on shutdown and gives back its unstarted rows"]
    async fn shutdown_gives_back_legacy_rows_it_claimed_but_did_not_start() {
        let pool = e2e_pool().await;
        let (community_id, channel_id, actor) = community_with_channel(&pool, "stop-legacy").await;
        let state = state_from_pool(pool.clone()).await;
        let mut row_ids = Vec::new();
        for target in 0x91u8..0x94 {
            row_ids.push(
                insert_legacy_delivery(
                    &pool,
                    uuid::Uuid::new_v4(),
                    "tombstone",
                    tombstone_payload(community_id, channel_id, &actor, target),
                )
                .await,
            );
        }
        // Rows of other tests share this table, and a claim takes any due row:
        // park these out of every other test's reach.
        park_legacy_rows(&pool, &row_ids).await;
        let claim_mine = |worker: &str| claim_legacy_rows(&pool, &row_ids, worker.to_owned());

        // A cancelled drain claims nothing.
        let shutdown = tokio_util::sync::CancellationToken::new();
        shutdown.cancel();
        assert_eq!(
            crate::handlers::admin_outbox_worker::drain_legacy_batch(&state, "stopped", &shutdown)
                .await,
            Ok(0)
        );
        let claimed_by_stopped: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM relay_admin_outbox WHERE held_by = 'stopped'")
                .fetch_one(&pool)
                .await
                .expect("rows held by the stopped drain");
        assert_eq!(claimed_by_stopped, 0);

        // A batch claimed before the shutdown is given back unstarted.
        let batch = claim_mine("stopping").await;
        assert_eq!(batch.len(), 3, "the drain claimed all three rows");
        crate::handlers::admin_outbox_worker::deliver_claimed(&state, batch, &shutdown).await;
        let rows: Vec<(String, i32, bool, bool)> = sqlx::query_as(
            "SELECT state, attempt_count, held_by IS NULL, outbox_claim_token IS NULL \
             FROM relay_admin_outbox WHERE id = ANY($1)",
        )
        .bind(&row_ids)
        .fetch_all(&pool)
        .await
        .expect("legacy rows after shutdown");
        assert_eq!(rows.len(), 3);
        for row in &rows {
            assert_eq!(
                row,
                &("pending".to_owned(), 0, true, true),
                "given back: pending, unheld, no attempt spent"
            );
        }
        assert!(
            system_message_ids(&pool, community_id, channel_id)
                .await
                .is_empty(),
            "nothing was delivered after the shutdown"
        );

        // They are claimable again at once and deliver.
        let restart = tokio_util::sync::CancellationToken::new();
        let batch = claim_mine("restarted").await;
        assert_eq!(batch.len(), 3, "no lease wait before the rows are claimed");
        crate::handlers::admin_outbox_worker::deliver_claimed(&state, batch, &restart).await;
        let delivered: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM relay_admin_outbox WHERE id = ANY($1) AND state = 'delivered'",
        )
        .bind(&row_ids)
        .fetch_one(&pool)
        .await
        .expect("delivered rows");
        assert_eq!(delivered, 3);
    }

    /// A ban whose mutation has committed and awaits finalization, with its
    /// report. Returns the action and report ids.
    async fn committed_ban(
        pool: &sqlx::PgPool,
        community_id: uuid::Uuid,
        seed: u8,
    ) -> (uuid::Uuid, uuid::Uuid, Vec<u8>, Vec<u8>) {
        let target = vec![seed; 32];
        let actor = vec![seed.wrapping_add(1); 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let report_id = e2e_report_pubkey(pool, community_id, &target).await;
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        buzz_db::relay_admin_actions::begin_enforcing(pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease = match buzz_db::relay_admin_actions::acquire_action_lease(
            pool,
            action_id,
            chrono::Utc::now() + chrono::Duration::seconds(60),
        )
        .await
        .expect("lease")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("{other:?}"),
        };
        buzz_db::relay_admin_actions::execute_ban_with_marker(
            pool, action_id, lease, cid, &target, &actor, None,
        )
        .await
        .expect("execute_ban");
        (action_id, report_id, target, actor)
    }

    /// The new finalization of a committed ban.
    async fn finalize_new(
        pool: &sqlx::PgPool,
        community_id: uuid::Uuid,
        action_id: uuid::Uuid,
        report_id: uuid::Uuid,
        target: &[u8],
        actor: &[u8],
    ) -> bool {
        buzz_db::relay_admin_actions::finalize_success(
            pool,
            action_id,
            buzz_core::CommunityId::from_uuid(community_id),
            Some(report_id),
            "resolved",
            actor,
            "ban",
            Some(target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize_success")
    }

    /// The first step of the finalization a relay that predates the generic
    /// outbox runs: the action-row fence, in a transaction left open. Returns
    /// `None` when the fence fails, as it did there.
    async fn begin_old_action_fence(
        pool: &sqlx::PgPool,
        action_id: uuid::Uuid,
    ) -> Option<sqlx::Transaction<'_, sqlx::Postgres>> {
        let mut tx = pool.begin().await.expect("begin old finalization");
        let action = sqlx::query(
            "UPDATE relay_admin_actions SET state = 'succeeded', step_marker = 'artifacts_done', \
             updated_at = now() \
             WHERE id = $1 AND state = 'enforcing' AND step_marker = 'mutation_committed'",
        )
        .bind(action_id)
        .execute(&mut *tx)
        .await
        .expect("old action fence");
        if action.rows_affected() == 0 {
            tx.rollback().await.expect("rollback");
            return None;
        }
        Some(tx)
    }

    /// The rest of that finalization, up to but not including its commit: the
    /// report fence, then the deliveries queued in `relay_admin_outbox`.
    /// Returns `None` when the report fence fails.
    async fn finish_old_finalization<'p>(
        mut tx: sqlx::Transaction<'p, sqlx::Postgres>,
        community_id: uuid::Uuid,
        action_id: uuid::Uuid,
        report_id: uuid::Uuid,
        target: &[u8],
        actor: &[u8],
    ) -> Option<sqlx::Transaction<'p, sqlx::Postgres>> {
        let report = sqlx::query(
            "UPDATE moderation_reports SET status = 'resolved', resolved_by = $3, \
             resolved_at = now(), active_action_id = NULL \
             WHERE community_id = $1 AND id = $2 AND status = 'processing' \
             AND active_action_id = $4",
        )
        .bind(community_id)
        .bind(report_id)
        .bind(actor)
        .bind(action_id)
        .execute(&mut *tx)
        .await
        .expect("old report fence");
        if report.rows_affected() == 0 {
            tx.rollback().await.expect("rollback");
            return None;
        }
        for (task_type, payload) in [
            (
                "reporter_notice",
                serde_json::json!({
                    "action_id": action_id.to_string(),
                    "community_id": community_id.to_string(),
                }),
            ),
            (
                "affected_user_notice",
                serde_json::json!({
                    "community_id": community_id.to_string(),
                    "recipient": hex::encode(target),
                    "notice_kind": "restriction",
                    "restriction_kind": "ban",
                    "public_reason": "",
                }),
            ),
        ] {
            sqlx::query(
                "INSERT INTO relay_admin_outbox (action_id, task_type, payload, dedup_key) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (dedup_key) DO NOTHING",
            )
            .bind(action_id)
            .bind(task_type)
            .bind(payload)
            .bind(format!("{task_type}:{action_id}"))
            .execute(&mut *tx)
            .await
            .expect("old queue");
        }
        Some(tx)
    }

    /// Open the whole finalization a relay that predates the generic outbox
    /// runs, up to but not including its commit: the same two fences as
    /// `finalize_success`, with the deliveries queued in `relay_admin_outbox`.
    /// Returns `None` when a fence fails, as it did there.
    async fn begin_finalize_old<'p>(
        pool: &'p sqlx::PgPool,
        community_id: uuid::Uuid,
        action_id: uuid::Uuid,
        report_id: uuid::Uuid,
        target: &[u8],
        actor: &[u8],
    ) -> Option<sqlx::Transaction<'p, sqlx::Postgres>> {
        let tx = begin_old_action_fence(pool, action_id).await?;
        finish_old_finalization(tx, community_id, action_id, report_id, target, actor).await
    }

    /// How many deliveries of `task_type` for `action_id` the legacy table
    /// and the generic outbox hold.
    async fn queued_for_action(
        pool: &sqlx::PgPool,
        action_id: uuid::Uuid,
        task_type: &str,
    ) -> (i64, i64) {
        let legacy = sqlx::query_scalar(
            "SELECT COUNT(*) FROM relay_admin_outbox WHERE action_id = $1 AND task_type = $2",
        )
        .bind(action_id)
        .bind(task_type)
        .fetch_one(pool)
        .await
        .expect("legacy count");
        let generic = sqlx::query_scalar(
            "SELECT COUNT(*) FROM outbox WHERE kind = $1 \
             AND payload->>'action_id' = $2 AND payload->>'task_type' = $3",
        )
        .bind(crate::handlers::admin_outbox_worker::KIND)
        .bind(action_id.to_string())
        .bind(task_type)
        .fetch_one(pool)
        .await
        .expect("generic count");
        (legacy, generic)
    }

    /// During a rolling deploy an old and a new relay can finalize the same
    /// action. Both finalizations fence on the action row, so exactly one
    /// wins and only its queue gets the deliveries, whichever relay is first
    /// and whether the other races it or replays after it.
    #[tokio::test]
    #[ignore = "requires Postgres — old and new finalization of one action queue its deliveries once"]
    async fn old_and_new_finalization_of_one_action_queue_each_delivery_once() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "mixed-finalize").await;
        let tasks = ["reporter_notice", "affected_user_notice"];

        // New relay first, the old one replays after it.
        let (action, report, target, actor) = committed_ban(&pool, community_id, 0x11).await;
        assert!(finalize_new(&pool, community_id, action, report, &target, &actor).await);
        assert!(
            begin_finalize_old(&pool, community_id, action, report, &target, &actor)
                .await
                .is_none(),
            "the old finalization loses to a committed new one"
        );
        for task in tasks {
            assert_eq!(
                queued_for_action(&pool, action, task).await,
                (0, 1),
                "{task}"
            );
        }

        // Old relay first, the new one replays after it.
        let (action, report, target, actor) = committed_ban(&pool, community_id, 0x21).await;
        let old = begin_finalize_old(&pool, community_id, action, report, &target, &actor)
            .await
            .expect("the old finalization wins an untouched action");
        old.commit().await.expect("commit old finalization");
        assert!(
            !finalize_new(&pool, community_id, action, report, &target, &actor).await,
            "the new finalization loses to a committed old one"
        );
        for task in tasks {
            assert_eq!(
                queued_for_action(&pool, action, task).await,
                (1, 0),
                "{task}"
            );
        }

        // The new relay arrives while the old one's finalization is open. The
        // old transaction holds only the action row, so the new finalization
        // can wait for nothing else: it must block on the action-row fence,
        // and lose once the old one commits.
        let (action, report, target, actor) = committed_ban(&pool, community_id, 0x31).await;
        let mut old = begin_old_action_fence(&pool, action)
            .await
            .expect("the old finalization wins an untouched action");
        let old_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *old)
            .await
            .expect("old finalization backend pid");
        let racing = {
            let (pool, target, actor) = (pool.clone(), target.clone(), actor.clone());
            tokio::spawn(async move {
                finalize_new(&pool, community_id, action, report, &target, &actor).await
            })
        };
        // Wait, bounded, until the database reports a backend blocked behind
        // the old transaction. Without the action-row fence the new
        // finalization runs to its end instead, and the wait stops at once.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                assert!(
                    !racing.is_finished(),
                    "the new finalization finished without waiting on the old one's action row"
                );
                let blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                       AND $1 = ANY(pg_blocking_pids(pid)))",
                )
                .bind(old_pid)
                .fetch_one(&pool)
                .await
                .expect("observe the new finalization blocked");
                if blocked {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the new finalization must block behind the old one within 10 s");
        assert!(
            !racing.is_finished(),
            "the new finalization waits on the old one's row lock"
        );
        let old = finish_old_finalization(old, community_id, action, report, &target, &actor)
            .await
            .expect("the old finalization completes");
        old.commit().await.expect("commit old finalization");
        assert!(
            !racing.await.expect("new finalization task"),
            "the new finalization loses once the old one commits"
        );
        for task in tasks {
            assert_eq!(
                queued_for_action(&pool, action, task).await,
                (1, 0),
                "{task}"
            );
        }

        // Neither is first: both start together, many times. Exactly one
        // wins each action and exactly one queue holds each task.
        for round in 0u8..8 {
            let (action, report, target, actor) =
                committed_ban(&pool, community_id, 0x41 + round * 2).await;
            let new = {
                let (pool, target, actor) = (pool.clone(), target.clone(), actor.clone());
                tokio::spawn(async move {
                    finalize_new(&pool, community_id, action, report, &target, &actor).await
                })
            };
            let old = async {
                match begin_finalize_old(&pool, community_id, action, report, &target, &actor).await
                {
                    Some(tx) => {
                        tx.commit().await.expect("commit old finalization");
                        true
                    }
                    None => false,
                }
            };
            let (old_won, new_won) = tokio::join!(old, async { new.await.expect("new task") });
            assert!(
                old_won ^ new_won,
                "round {round}: exactly one finalization wins (old {old_won}, new {new_won})"
            );
            let want = if new_won { (0, 1) } else { (1, 0) };
            for task in tasks {
                assert_eq!(
                    queued_for_action(&pool, action, task).await,
                    want,
                    "round {round}: {task} is queued once, by the winner"
                );
            }
        }
    }

    // ── 10. reporter notice overlap: concurrent deliveries persist exactly one ─

    #[tokio::test]
    #[ignore = "requires Postgres — reporter notice idempotency under concurrent delivery"]
    async fn reporter_notice_duplicate_delivery_persists_exactly_one() {
        // Two workers race to deliver the same reporter_notice outbox row.
        // Worker A holds a stale (expired) token; worker B holds the current
        // (reclaimed) token. Both derive the same Nostr event from the row's
        // immutable `created_at`, so both insert_event calls produce the same
        // event ID → ON CONFLICT DO NOTHING ensures exactly one durable notice.
        // Worker A's mark_outbox_delivered fails the claim-token fence (C2);
        // worker B's succeeds. The row ends delivered and owned only by B's token.
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "notice-overlap").await;
        let target = vec![31u8; 32];
        let actor = vec![32u8; 32];
        let cid = buzz_core::CommunityId::from_uuid(community_id);

        // Insert a report using the standard helper (handles correct column names
        // and types for `moderation_reports`).
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        // Finalize an action so we have an action_id.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "ban",
            None,
            None,
            "resolve:ban",
            "relay_operator",
            Some(&target),
            None,
            None,
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lt = match buzz_db::relay_admin_actions::acquire_action_lease(
            &pool,
            action_id,
            chrono::Utc::now() + chrono::Duration::seconds(60),
        )
        .await
        .expect("lease")
        {
            buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
            other => panic!("{other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::execute_ban_with_marker(
            &pool, action_id, lt, cid, &target, &actor, None,
        )
        .await
        .expect("execute_ban");
        let _ = buzz_db::relay_admin_actions::finalize_success(
            &pool,
            action_id,
            cid,
            Some(report_id),
            "resolved",
            &actor,
            "ban",
            Some(&target),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("finalize");

        // Queue a legacy reporter_notice row, as a relay that predates the
        // generic outbox did; the claim-token fence is the legacy drain's.
        let notice_outbox_id = insert_legacy_delivery(
            &pool,
            action_id,
            "reporter_notice",
            serde_json::json!({
                "action_id": action_id.to_string(),
                "community_id": community_id.to_string(),
            }),
        )
        .await;

        // Pre-warm: deliver once through the full production path so the DM channel
        // is created (open_dm is check-then-insert; concurrent creation races on the
        // unique participant_hash index). After this delivery the DM channel exists,
        // so both concurrent workers will hit the idempotent fast path. Delete the
        // resulting events and reset the outbox row so the actual overlap test starts
        // from a clean state.
        let state = state_from_pool(pool.clone()).await;
        {
            let lease_until = chrono::Utc::now() + chrono::Duration::seconds(30);
            let warm_batch = state
                .db
                .claim_pending_admin_outbox_batch(Scope::Fleet, "notice-warmup", lease_until, 100)
                .await
                .expect("warmup claim batch");
            let warm_row = warm_batch
                .into_iter()
                .find(|r| r.id == notice_outbox_id)
                .expect("notice row in warmup batch");
            crate::handlers::admin_outbox_worker::deliver_one(&state, &warm_row).await;
        }
        // Delete the events produced by the warm-up (kind:9 notice + discovery/profile
        // events) so the concurrent test proves fresh insertion, not dedup against
        // warm-up artefacts.
        sqlx::query("DELETE FROM events WHERE community_id = $1")
            .bind(community_id)
            .execute(&pool)
            .await
            .expect("delete warmup events");
        // Reset outbox row to pending so it can be re-claimed.
        sqlx::query(
            "UPDATE relay_admin_outbox SET state = 'pending', outbox_claim_token = NULL, \
             held_by = NULL, lease_expires_at = NULL, attempt_count = 0 WHERE id = $1",
        )
        .bind(notice_outbox_id)
        .execute(&pool)
        .await
        .expect("reset outbox row for overlap test");

        // Worker A claims the outbox row and captures the stable created_at.
        let lease_until_a = chrono::Utc::now() + chrono::Duration::seconds(30);
        let record_a: buzz_db::relay_admin_actions::OutboxRecord = {
            let state_a = state_from_pool(pool.clone()).await;
            let batch = state_a
                .db
                .claim_pending_admin_outbox_batch(
                    Scope::Fleet,
                    "notice-worker-a",
                    lease_until_a,
                    100,
                )
                .await
                .expect("claim batch a");
            batch
                .into_iter()
                .find(|r| r.id == notice_outbox_id)
                .expect("notice row in batch a")
        };
        // Capture the immutable idempotency timestamp — both workers will derive
        // the same Nostr event ID from this.
        let idempotency_ts = record_a.created_at;

        // Simulate worker A's lease expiring and worker B reclaiming the row:
        // assign a fresh token_b. This does NOT change created_at (the immutable
        // idempotency anchor), so both workers still produce the same Nostr event.
        let token_b = uuid::Uuid::new_v4();
        sqlx::query(
            "UPDATE relay_admin_outbox \
             SET outbox_claim_token = $2, held_by = 'notice-worker-b', \
                 lease_expires_at = now() + interval '30 seconds' \
             WHERE id = $1",
        )
        .bind(notice_outbox_id)
        .bind(token_b)
        .execute(&pool)
        .await
        .expect("reassign token to worker b");

        // Build record_b directly from the same immutable row fields but with the
        // current (B) token. record_a keeps the stale (A) token — it is now a
        // "ghost" delivery from the expired worker.
        let record_b = buzz_db::relay_admin_actions::OutboxRecord {
            id: record_a.id,
            action_id: record_a.action_id,
            task_type: record_a.task_type.clone(),
            payload: record_a.payload.clone(),
            state: record_a.state.clone(),
            dedup_key: record_a.dedup_key.clone(),
            error_message: None,
            attempt_count: record_a.attempt_count,
            claim_token: token_b,
            created_at: idempotency_ts, // same as record_a — same Nostr event ID
        };

        // Run both deliveries concurrently. Both call insert_event with the same
        // event ID → ON CONFLICT DO NOTHING. Worker A's mark_outbox_delivered is
        // rejected by the C2 token fence (token_a ≠ token_b in DB). Worker B's
        // mark_outbox_delivered succeeds.
        let (_, _) = tokio::join!(
            crate::handlers::admin_outbox_worker::deliver_one(&state, &record_a),
            crate::handlers::admin_outbox_worker::deliver_one(&state, &record_b),
        );

        // Assert: exactly one notice event (kind:9) with the specific report_id
        // source tag is persisted. The moderation_source tag carries report_id
        // (from ModerationNotice::ReportResolved). Filter by kind and tag to
        // isolate the notice from profile/discovery events emitted by the same worker.
        let report_id_str = report_id.to_string();
        let relay_pubkey_bytes = state.relay_keypair.public_key().to_bytes();
        let total_notices: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM events
               WHERE community_id = $1
                 AND kind = 9
                 AND pubkey = $2
                 AND tags @> jsonb_build_array(jsonb_build_array('moderation_source', $3::text))"#,
        )
        .bind(community_id)
        .bind(relay_pubkey_bytes.as_slice())
        .bind(&report_id_str)
        .fetch_one(&pool)
        .await
        .expect("count notice events");
        assert_eq!(
            total_notices, 1,
            "exactly one notice event must be persisted after two concurrent deliveries (ON CONFLICT DO NOTHING dedup)"
        );

        // Assert: row is delivered and owned only by token_b (worker B).
        let (row_state, row_token): (String, uuid::Uuid) = sqlx::query_as(
            "SELECT state, outbox_claim_token FROM relay_admin_outbox WHERE id = $1",
        )
        .bind(notice_outbox_id)
        .fetch_one(&pool)
        .await
        .expect("fetch row state");
        assert_eq!(
            row_state, "delivered",
            "row must be delivered after worker B completes"
        );
        assert_eq!(
            row_token, token_b,
            "row claim token must belong to worker B (stale A token must not rewrite)"
        );
    }

    // ── Kick live side effects: crash-recovery and re-add race ────────────────

    /// A channel deleted between a committed kick and its recovery leaves no
    /// roster to refresh. Recovery must treat that as convergence and finalize,
    /// without running the removal again.
    #[tokio::test]
    #[ignore = "requires Postgres — a deleted channel does not strand a committed kick"]
    async fn crash_recovery_finalizes_kick_after_channel_deleted() {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "kick-recovery-deleted").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xAAu8; 32];
        let actor = vec![0xBBu8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'recovery-deleted-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        // Claim → enforcing → lease → kick + commit marker (simulates process
        // that committed the kick but crashed before live side effects ran).
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        let kick_result = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");
        assert!(
            matches!(
                kick_result,
                buzz_db::relay_admin_actions::KickWithMarkerResult::Removed
            ),
            "kick must commit before the simulated crash"
        );

        // Expire the lease so the recovery worker can re-claim.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        let removed_at = || async {
            sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                "SELECT removed_at FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
            )
            .bind(community_id)
            .bind(channel_id)
            .bind(&target)
            .fetch_one(&pool)
            .await
            .expect("member row")
        };
        let removed_before = removed_at().await.expect("kick removed the member");

        // Discovery published before the delete, which is stale once the
        // channel is gone; recovery must clean it up before the notice.
        let state = state_from_pool(pool.clone()).await;
        let tenant = e2e_tenant(community_id, &host);
        crate::handlers::side_effects::emit_group_discovery_events(&tenant, &state, channel_id)
            .await
            .expect("seed discovery");
        let live_discovery = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 \
                 AND kind IN (39000, 39001, 39002) AND deleted_at IS NULL",
            )
            .bind(community_id)
            .bind(channel_id)
            .fetch_one(&pool)
            .await
            .expect("count discovery")
        };
        assert!(live_discovery().await > 0, "stale discovery seeded");
        assert!(
            buzz_db::channel::soft_delete_channel(&pool, cid, channel_id)
                .await
                .expect("delete channel")
        );
        let mut barrier = crate::handlers::side_effects::notice_barrier::install(&target);
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-kick-recovery-deleted",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        let recovery = tokio::spawn({
            let state = state.clone();
            async move { crate::handlers::admin_action_worker::recover_one(&state, claim).await }
        });
        let (noticed, release) =
            tokio::time::timeout(std::time::Duration::from_secs(10), barrier.next())
                .await
                .expect("recovery sent no removal notice")
                .expect("barrier open");
        assert_eq!(noticed, channel_id);
        assert_eq!(
            live_discovery().await,
            0,
            "removal notice sent before discovery cleanup"
        );
        release.send(()).expect("recovery waiting");
        recovery.await.expect("recovery task");

        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("record must still exist");
        assert_eq!(
            final_rec.state, "succeeded",
            "recovery must finalize the kick"
        );
        assert_eq!(
            removed_at().await,
            Some(removed_before),
            "recovery must not run the removal again"
        );
    }

    /// Recovery seam: commit kick marker, simulate crash, re-drive via the real
    /// recovery worker entry point and assert all three live side effects fire:
    /// membership cache cleared, channel subscription evicted, workflow disabled.
    ///
    /// The test is falsifiable: deleting the convergence-point call to
    /// `apply_kick_live_side_effects` in `drive_enforcement` would leave the
    /// helper-direct test green but fail this test (recovery would finalize
    /// without clearing cache, evicting, or disabling).
    #[tokio::test]
    #[ignore = "requires Postgres — crash recovery re-drive fires all three kick live side effects"]
    async fn crash_recovery_redrive_fires_kick_live_side_effects() {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "kick-crash-recovery").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xAAu8; 32];
        let actor = vec![0xBBu8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'recovery-test-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        // Claim → enforcing → lease → kick + commit marker (simulates process
        // that committed the kick but crashed before live side effects ran).
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        let kick_result = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");
        assert!(
            matches!(
                kick_result,
                buzz_db::relay_admin_actions::KickWithMarkerResult::Removed
            ),
            "kick must commit before the simulated crash"
        );

        // Expire the lease so the recovery worker can re-claim.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Build state with real DB. Seed stale in-process entries.
        let state = state_from_pool(pool.clone()).await;
        let _tenant = e2e_tenant(community_id, &host);

        state
            .membership_cache
            .seed_member((cid, channel_id, target.clone()), true);

        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, target.clone());
        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "recovery-seam-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        // Seed a user row for the target: required by the workflows FK
        // (community_id, owner_pubkey) → users (community_id, pubkey).
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user row for workflow owner");

        // Seed an enabled owned workflow; disable must be asserted after recovery.
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "recovery-test-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Pre-conditions.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target.clone()))
                .is_some(),
            "pre-condition: membership cache entry must exist before recovery"
        );
        assert!(
            state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "pre-condition: subscription must be registered before recovery"
        );
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "pre-condition: workflow must be enabled before recovery"
        );

        // Re-drive via the real recovery worker path.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-kick-recovery",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // ── Assertions ───────────────────────────────────────────────────────

        // 1. Membership cache cleared.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target.clone()))
                .is_none(),
            "crash-recovery re-drive must clear the membership cache"
        );

        // 2. Channel subscription evicted.
        assert!(
            !state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "crash-recovery re-drive must evict the kicked user's channel subscription"
        );

        // 3. Workflow disabled.
        assert!(
            !state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "crash-recovery re-drive must disable the kicked user's workflows"
        );

        // 4. Action reached succeeded.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("record must still exist");
        assert_eq!(
            final_rec.state, "succeeded",
            "action must reach succeeded after crash-recovery re-drive"
        );
    }

    /// Re-add race: kick commits → crash → `add_member` re-adds → recovery fires.
    ///
    /// Scenario: the member was legitimately re-added (via `add_member`) BEFORE
    /// the recovery worker acquires the membership fence. When the fence is
    /// acquired, `removed_at IS NULL` — the re-add already committed. Recovery
    /// must NOT evict subscriptions or disable workflows for the now-valid member.
    ///
    /// This test is falsifiable: removing the `membership_removal_fence` check
    /// from `apply_kick_live_side_effects` would cause the recovery to always
    /// fire effects, wrongly evicting the re-added member's subscription and
    /// disabling their workflow.
    ///
    /// Uses real `add_member` (not direct SQL) to exercise the advisory-lock
    /// serialization: `add_member` sets `removed_at = NULL` inside the lock and
    /// commits before the fence is acquired, so the fence observes the re-add.
    #[tokio::test]
    #[ignore = "requires Postgres — post-kick re-add survives crash recovery"]
    async fn crash_recovery_after_readd_preserves_membership_subscriptions_and_workflows() {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "kick-readd-race").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xCCu8; 32];
        let actor = vec![0xDDu8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'readd-race-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        // Claim → enforcing → kick + commit marker.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");

        // Expire lease so recovery worker can reclaim.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Re-add the member via the real `add_member` (not direct SQL).
        // This acquires and releases the membership advisory lock, setting
        // removed_at = NULL before the recovery worker's fence is acquired.
        buzz_db::channel_members::add_member(
            &pool,
            cid,
            channel_id,
            &target,
            buzz_db::channel::MemberRole::Member,
            None,
        )
        .await
        .expect("re-add member via add_member");

        // Verify pre-condition: member is active again.
        let still_member = buzz_db::channel_members::is_member(&pool, cid, channel_id, &target)
            .await
            .expect("is_member");
        assert!(
            still_member,
            "pre-condition: member must be active after re-add"
        );

        // Build state with real DB. Register a live subscription and workflow
        // for the re-added member — recovery must NOT revoke these.
        let state = state_from_pool(pool.clone()).await;
        let _tenant = e2e_tenant(community_id, &host);

        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, target.clone());
        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "readd-race-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        // Seed a user row for the target: required by the workflows FK
        // (community_id, owner_pubkey) → users (community_id, pubkey).
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user row for workflow owner");

        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "readd-race-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Re-drive via the real recovery worker.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-readd-race",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // ── Assertions: re-added member's live session must survive ──────────

        // 1. Subscription NOT evicted: fence observed re-add, skipped eviction.
        assert!(
            state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "recovery must NOT evict the subscription of a re-added member"
        );

        // 2. Workflow NOT disabled: fence observed re-add, skipped disable.
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "recovery must NOT disable workflows of a re-added member"
        );

        // 3. DB membership active after re-add (not further altered by recovery).
        assert!(
            state
                .db
                .is_member(Scope::Channel(cid, channel_id), &target)
                .await
                .expect("is_member"),
            "recovery must NOT remove the re-added membership row"
        );

        // 4. Action still converges to succeeded (the kick itself already landed).
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("exists");
        assert_eq!(
            final_rec.state, "succeeded",
            "action must reach succeeded even when re-add fence suppresses eviction"
        );
    }

    /// Fence ordering: the membership advisory lock is held through eviction and
    /// workflow-disable, so `add_member` cannot commit between the removed-at
    /// check and the destructive effects.
    ///
    /// This test verifies the other direction of the race: the fence is acquired
    /// BEFORE any concurrent `add_member`. While the fence is held, an `add_member`
    /// in a separate task must block and cannot commit until the fence is released.
    ///
    /// This is falsifiable: if `membership_removal_fence` released the transaction
    /// lock before returning (as the old `verify_member_still_removed` did), the
    /// `add_member` task would complete while effects are still running.
    #[tokio::test]
    #[ignore = "requires Postgres — membership_removal_fence holds advisory lock through effects"]
    async fn membership_removal_fence_blocks_concurrent_add_member() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "fence-ordering").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xEEu8; 32];
        let actor = vec![0xFFu8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'fence-ordering-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        // Kick: set removed_at (simulate kick committed).
        sqlx::query(
            "UPDATE channel_members SET removed_at = now(), removed_by = $4 \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("kick member");

        // Acquire the fence — this holds the membership advisory lock.
        let fence =
            buzz_db::channel_members::membership_removal_fence(&pool, cid, channel_id, &target)
                .await
                .expect("acquire fence");
        assert!(fence.still_removed, "pre-condition: member must be removed");

        // Spawn `add_member` in a separate task. It must NOT complete while the
        // fence is held — the advisory lock blocks it.
        let pool2 = pool.clone();
        let target_clone = target.clone();
        let mut add_task = tokio::spawn(async move {
            buzz_db::channel_members::add_member(
                &pool2,
                cid,
                channel_id,
                &target_clone,
                buzz_db::channel::MemberRole::Member,
                None,
            )
            .await
        });

        // `add_member` must block: the fence holds the same advisory lock.
        let blocked =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut add_task).await;
        assert!(
            blocked.is_err(),
            "add_member must not complete while the membership fence is held"
        );

        // Release the fence — the advisory lock is dropped when `fence` is dropped.
        drop(fence);

        // Now `add_member` can proceed.
        tokio::time::timeout(std::time::Duration::from_secs(5), add_task)
            .await
            .expect("add_member must proceed after fence is released")
            .expect("add_member task panicked")
            .expect("add_member must succeed after fence is released");

        // Confirm member is active again.
        assert!(
            buzz_db::channel_members::is_member(&pool, cid, channel_id, &target)
                .await
                .expect("is_member"),
            "member must be active after add_member succeeds"
        );
    }

    /// Pool-size-1 regression: `commit_disabling_workflows` runs the UPDATE on
    /// the fence's own connection so no second pool connection is needed.
    ///
    /// This test would deadlock (or time out and skip the disable) on the
    /// previous two-connection implementation: the fence holds the one available
    /// connection while `disable_workflows_for_owner_in_channel(&pool, …)` waits
    /// for another. With the fix, only the fence's connection is used for both
    /// the lock and the UPDATE, so the test must complete and the workflow row
    /// must be durably disabled.
    #[tokio::test]
    #[ignore = "requires Postgres — pool-size-1 fence workflow-disable does not self-deadlock"]
    async fn pool_size_1_fence_commit_disabling_workflows_completes_without_deadlock() {
        // Single-connection pool: every additional acquire blocks until the
        // current holder releases. This makes the old two-connection path
        // deterministically self-deadlock.
        let url = database_url();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect with pool-size-1");

        let (community_id, host) = e2e_community(&pool, "fence-pool1").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0x11u8; 32];
        let actor = vec![0x22u8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'fence-pool1-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        // Simulate kick committed: set removed_at.
        sqlx::query(
            "UPDATE channel_members SET removed_at = now(), removed_by = $4 \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("kick member");

        // Seed a user row and an enabled workflow for the target.
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user");
        let state = state_from_pool(pool.clone()).await;
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "pool1-fence-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Pre-condition: workflow is enabled.
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "pre-condition: workflow must be enabled"
        );

        // The pool has max_connections=1. The fence acquires that one connection.
        // On the old code, commit_disabling_workflows would try to acquire a
        // SECOND connection from the pool here and deadlock (the fence still holds
        // the first). With the fix, the UPDATE runs on the fence's own connection.
        let tenant = buzz_core::tenant::TenantContext::resolved(cid, host.clone());
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::handlers::side_effects::apply_kick_live_side_effects(
                &tenant, &state, channel_id, &target,
            ),
        )
        .await
        .expect("apply_kick_live_side_effects must complete without deadlock on pool-size-1")
        .expect("apply_kick_live_side_effects must succeed on pool-size-1");

        // Post-condition: workflow is disabled — the UPDATE committed.
        assert!(
            !state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow after effects")
                .enabled,
            "workflow must be durably disabled after kick live effects"
        );
    }

    /// Workflow-disable transaction failure regression: the specific seam that
    /// SEC-006 protects.
    ///
    /// A `BEFORE UPDATE` trigger on `workflows` is installed to raise an
    /// exception when the workflow-disable UPDATE fires (after fence acquisition
    /// and member eviction have already succeeded).  The trigger is scoped to
    /// one workflow row so it cannot affect unrelated tests running concurrently.
    ///
    /// Phase 1 — fault injected:
    ///   `drive_enforcement_pub` must return `Err` and leave the action at
    ///   `enforcing / mutation_committed`.  The workflow must remain enabled
    ///   (disable rolled back).
    ///
    /// Phase 2 — fault removed, lease expired, recovery worker re-drives:
    ///   `claim_stranded_action_batch` must surface the action, `recover_one`
    ///   must drive it to `succeeded`, and the workflow must be durably disabled.
    ///
    /// This test was introduced because the original failure-path test only
    /// exercised the fence-acquisition arm (closed pool, pre-effects).  The
    /// transaction-failure arm — the actual finding — was structurally correct
    /// but unbound.
    #[tokio::test]
    #[ignore = "requires Postgres — workflow-disable tx failure must not finalize kick as succeeded, and recovery worker must converge"]
    async fn kick_live_effects_disable_tx_failure_does_not_finalize_and_retries_to_success() {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "wf-tx-fail").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xEEu8; 32];
        let actor = vec![0xFFu8; 32];

        // Seed channel + member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'wf-tx-fail-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        // Seed user + enabled workflow owned by the kick target.
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user");
        let state = state_from_pool(pool.clone()).await;
        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "wf-tx-fail-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Confirm pre-condition: workflow enabled.
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "pre-condition: workflow must be enabled"
        );

        // Claim → enforcing → lease → execute kick mutation + marker.
        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(120);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");

        // Pre-condition: mutation_committed set, action still enforcing.
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(rec.step_marker.as_deref(), Some("mutation_committed"));
        assert_eq!(rec.state, "enforcing");

        // ── Phase 1: inject a trigger that raises on workflow-disable UPDATE ──
        //
        // The trigger function raises immediately for the seeded workflow row so
        // the UPDATE inside `commit_disabling_workflows` fails after the fence
        // acquires its connection and the member row is already removed.  It is
        // DROP-ped before the retry, so recovery sees a clean database.
        let fn_name = format!("raise_for_wf_{}", workflow_id.simple());
        let trigger_name = format!("trg_raise_for_wf_{}", workflow_id.simple());

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            CREATE OR REPLACE FUNCTION {fn_name}()
            RETURNS TRIGGER LANGUAGE plpgsql AS $$
            BEGIN
                IF NEW.id = '{workflow_id}' THEN
                    RAISE EXCEPTION 'injected fault: workflow-disable tx failure for test';
                END IF;
                RETURN NEW;
            END;
            $$
            "#
        )))
        .execute(&pool)
        .await
        .expect("create fault-injection function");

        sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"
            CREATE TRIGGER {trigger_name}
            BEFORE UPDATE ON workflows
            FOR EACH ROW EXECUTE FUNCTION {fn_name}()
            "#
        )))
        .execute(&pool)
        .await
        .expect("create fault-injection trigger");

        // Drive enforcement — the workflow-disable UPDATE will raise, which
        // means `commit_disabling_workflows` returns Err, which propagates
        // through `apply_kick_live_side_effects` and out of `drive_enforcement`
        // BEFORE `finalize_action_success`.
        let tenant = e2e_tenant(community_id, &host);
        let result = crate::handlers::report_resolution::drive_enforcement_pub(
            &state,
            &tenant,
            cid,
            report_id,
            "kick",
            None,
            None,
            &actor,
            Some(&target),
            None,
            Some(channel_id),
            &rec,
            None,
        )
        .await;

        assert!(
            result.is_err(),
            "drive_enforcement_pub must return Err when workflow-disable tx fails, got Ok"
        );

        // Action must remain enforcing / mutation_committed — not succeeded.
        let after_fault = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action after fault")
            .expect("record must still exist");
        assert_eq!(
            after_fault.state, "enforcing",
            "action must remain enforcing when disable tx fails, not finalize as succeeded"
        );
        assert_eq!(
            after_fault.step_marker.as_deref(),
            Some("mutation_committed"),
            "mutation_committed marker must be preserved for retry"
        );

        // Workflow must still be enabled — the UPDATE rolled back.
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow after fault")
                .enabled,
            "workflow must remain enabled after rolled-back disable tx"
        );

        // ── Phase 2: remove fault, expire lease, recovery worker converges ────

        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TRIGGER IF EXISTS {trigger_name} ON workflows"
        )))
        .execute(&pool)
        .await
        .expect("drop fault trigger");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP FUNCTION IF EXISTS {fn_name}()"
        )))
        .execute(&pool)
        .await
        .expect("drop fault function");

        // Expire the lease so claim_stranded_action_batch can reclaim it.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = $2, action_lease_token = NULL WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-wf-tx-fail-worker",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch after lease expiry");

        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // Recovery must have succeeded and disabled the workflow durably.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action after recover_one")
            .expect("record still exists");
        assert_eq!(
            final_rec.state, "succeeded",
            "action must be succeeded after recovery worker re-drives with fault removed"
        );

        let wf_after = state
            .db
            .get_workflow(Scope::Community(cid), workflow_id)
            .await
            .expect("get workflow after recovery");
        assert!(
            !wf_after.enabled,
            "workflow must be durably disabled after successful recovery re-drive"
        );
    }

    /// Failure-path regression (fence-acquire arm): when `apply_kick_live_side_effects`
    /// fails because fence acquisition itself fails, the action must NOT be
    /// finalized as `succeeded`.
    ///
    /// This test closes the pool before `drive_enforcement_pub` so the fence
    /// acquire fails immediately, binding the propagation arm for that failure
    /// mode.  For the disable-UPDATE/commit-failure arm, see
    /// `kick_live_effects_disable_tx_failure_does_not_finalize_and_retries_to_success`.
    #[tokio::test]
    #[ignore = "requires Postgres — live-effects failure must not finalize action as succeeded"]
    async fn kick_live_effects_failure_does_not_finalize_as_succeeded() {
        // Use a separate pool to pre-stage the DB rows, then build the state
        // from a pool that is immediately closed to force the fence to fail.
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "kick-effects-fail").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xCCu8; 32];
        let actor = vec![0xDDu8; 32];

        // Seed channel + kicked member.
        let channel_id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'effects-fail-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("add member");

        let report_id = e2e_report_pubkey(&pool, community_id, &target).await;

        // Claim → enforcing → lease → execute kick (commits removal + marker).
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };
        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(120);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };
        buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");

        // Verify pre-condition: mutation_committed set, action still enforcing.
        let rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("action exists");
        assert_eq!(rec.step_marker.as_deref(), Some("mutation_committed"));
        assert_eq!(rec.state, "enforcing");

        // Build state from a pool that is immediately closed so every DB
        // operation in the live-effects path will fail — specifically the
        // membership_removal_fence acquire.
        let dying_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&database_url())
            .await
            .expect("connect dying pool");
        let state = state_from_pool(dying_pool.clone()).await;
        dying_pool.close().await;

        let tenant = e2e_tenant(community_id, &host);
        let result = crate::handlers::report_resolution::drive_enforcement_pub(
            &state,
            &tenant,
            cid,
            report_id,
            "kick",
            None,
            None,
            &actor,
            Some(&target),
            None,
            Some(channel_id),
            &rec,
            None,
        )
        .await;

        // drive_enforcement_pub must return Err, not Ok.
        assert!(
            result.is_err(),
            "drive_enforcement_pub must return Err when live effects fail, got Ok"
        );

        // Action must NOT have been finalized as succeeded — it must remain
        // in enforcing with mutation_committed so the worker can retry.
        // (Use the original pool, which is still open, to check.)
        let after_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action after")
            .expect("record must still exist");
        assert_eq!(
            after_rec.state, "enforcing",
            "action must remain in enforcing state, not succeeded, when live effects fail"
        );
        assert_eq!(
            after_rec.step_marker.as_deref(),
            Some("mutation_committed"),
            "mutation_committed marker must be preserved for retry when live effects fail"
        );
    }

    // ── Pre-migration kick row upgrade-recovery (pre-marker) ─────────────────

    /// A kick action created by the old writer (before migration 0047 applied)
    /// has NULL enforcement_target_pubkey and enforcement_channel_id. After the
    /// migration the recovery worker finds this row pre-marker (no mutation
    /// committed yet), re-derives the target from the report, and drives the full
    /// state machine: kick executes, marker is set, live side effects fire, and
    /// the action finalizes to succeeded.
    ///
    /// This test is falsifiable: reverting the convergence-gate fallback in
    /// `drive_enforcement` (removing the `.or(target_pubkey)` / `.or(channel_id)`
    /// lines) causes the gate to return the "unresolvable target" error instead
    /// of calling `apply_kick_live_side_effects`, leaving the action stuck in
    /// enforcing/mutation_committed.
    #[tokio::test]
    #[ignore = "requires Postgres — pre-migration NULL kick row converges via recovery worker (pre-marker path)"]
    async fn legacy_kick_row_pre_marker_recovers_via_worker() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "legacy-kick-pre-marker").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xE1u8; 32];
        let actor = vec![0xE2u8; 32];

        // Seed an event report with author=target so:
        //   1. report.report.channel_id is non-NULL (kick requires it)
        //   2. derive_enforcement_target_pub returns Some(target) via the event
        //      author join, giving the convergence gate a real pubkey fallback
        //   3. target is already a channel member (helper seeds it)
        let (report_id, channel_id, _) =
            e2e_event_report_with_author(&pool, community_id, &target).await;

        // Claim via the normal path (populates enforcement columns), then clear
        // them to simulate the old writer that did not know about migration 0047.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        // Simulate old-writer shape: NULL out the persisted columns.
        sqlx::query(
            "UPDATE relay_admin_actions \
             SET enforcement_target_pubkey = NULL, enforcement_channel_id = NULL \
             WHERE id = $1",
        )
        .bind(action_id)
        .execute(&pool)
        .await
        .expect("null out enforcement columns (old-writer simulation)");

        // No step_marker — pre-marker crash path. Expire the lease.
        sqlx::query(
            "UPDATE relay_admin_actions \
             SET action_lease_expires_at = $2, action_lease_token = NULL \
             WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Seed user row for workflow FK.
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user row");

        // Build state with real DB; seed stale in-process entries.
        let state = state_from_pool(pool.clone()).await;

        state
            .membership_cache
            .seed_member((cid, channel_id, target.clone()), true);

        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, target.clone());
        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "legacy-pre-marker-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "legacy-pre-marker-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Pre-conditions.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target.clone()))
                .is_some(),
            "pre-condition: membership cache entry must exist"
        );
        assert!(
            state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "pre-condition: subscription must be registered"
        );
        assert!(
            state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "pre-condition: workflow must be enabled"
        );

        // Verify that the row has NULL enforcement columns before recovery.
        let before = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action before")
            .expect("row must exist");
        assert!(
            before.enforcement_target_pubkey.is_none(),
            "pre-condition: enforcement_target_pubkey must be NULL (old-writer simulation)"
        );
        assert!(
            before.enforcement_channel_id.is_none(),
            "pre-condition: enforcement_channel_id must be NULL (old-writer simulation)"
        );

        // Re-drive via the recovery worker.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-legacy-kick-pre-marker",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // ── Assertions ───────────────────────────────────────────────────────

        // 1. Action converged to succeeded.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("record must still exist");
        assert_eq!(
            final_rec.state, "succeeded",
            "legacy kick row (pre-marker) must converge to succeeded via recovery worker"
        );

        // 2. Membership cache cleared.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target.clone()))
                .is_none(),
            "recovery must clear the membership cache for legacy kick row"
        );

        // 3. Channel subscription evicted.
        assert!(
            !state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "recovery must evict the kicked user's channel subscription for legacy kick row"
        );

        // 4. Workflow disabled.
        assert!(
            !state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "recovery must disable the kicked user's workflows for legacy kick row"
        );
    }

    // ── Pre-migration kick row upgrade-recovery (post-marker) ────────────────

    /// Same scenario as the pre-marker test, but the old writer committed both
    /// the kick mutation AND the step_marker before crashing. After migration 0047
    /// the recovery worker picks up the stranded post-marker row, falls back to
    /// the re-derived target, fires live side effects, and finalizes to succeeded.
    ///
    /// This test is falsifiable: reverting the convergence-gate fallback causes
    /// the gate to see NULL persisted columns with no function-parameter fallback
    /// and return the "unresolvable target" error, leaving the action stuck
    /// forever in enforcing/mutation_committed.
    #[tokio::test]
    #[ignore = "requires Postgres — pre-migration NULL kick row converges via recovery worker (post-marker path)"]
    async fn legacy_kick_row_post_marker_recovers_via_worker() {
        let pool = e2e_pool().await;
        let (community_id, _host) = e2e_community(&pool, "legacy-kick-post-marker").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let target = vec![0xE3u8; 32];
        let actor = vec![0xE4u8; 32];

        // Seed an event report with author=target so:
        //   1. report.report.channel_id is non-NULL (kick requires it)
        //   2. derive_enforcement_target_pub returns Some(target) via the event
        //      author join, giving the convergence gate a real pubkey fallback
        //   3. target is already a channel member (helper seeds it)
        let (report_id, channel_id, _) =
            e2e_event_report_with_author(&pool, community_id, &target).await;

        // Claim and execute the kick (mutation + marker), then NULL out the
        // enforcement columns to simulate the old-writer shape.
        let action_id = match buzz_db::relay_admin_actions::claim_report(
            &pool,
            cid,
            report_id,
            uuid::Uuid::new_v4(),
            &actor,
            "operator",
            "kick",
            None,
            None,
            "resolve:kick",
            "relay_operator",
            Some(&target),
            None,
            Some(channel_id),
        )
        .await
        .expect("claim")
        {
            buzz_db::relay_admin_actions::ClaimResult::Claimed(a) => a.id,
            other => panic!("expected Claimed, got {other:?}"),
        };

        let _ = buzz_db::relay_admin_actions::begin_enforcing(&pool, action_id)
            .await
            .expect("begin_enforcing");
        let lease_until = chrono::Utc::now() + chrono::Duration::seconds(60);
        let lease_token =
            match buzz_db::relay_admin_actions::acquire_action_lease(&pool, action_id, lease_until)
                .await
                .expect("acquire lease")
            {
                buzz_db::relay_admin_actions::LeaseResult::Acquired(t) => t,
                other => panic!("expected Acquired, got {other:?}"),
            };

        // Commit kick + step_marker — the post-marker crash point.
        let kick_result = buzz_db::relay_admin_actions::execute_kick_with_marker(
            &pool,
            action_id,
            lease_token,
            cid,
            channel_id,
            &target,
            &actor,
        )
        .await
        .expect("execute_kick_with_marker");
        assert!(
            matches!(
                kick_result,
                buzz_db::relay_admin_actions::KickWithMarkerResult::Removed
            ),
            "kick must commit before simulated crash"
        );

        // Simulate old-writer shape: NULL out the enforcement columns.
        sqlx::query(
            "UPDATE relay_admin_actions \
             SET enforcement_target_pubkey = NULL, enforcement_channel_id = NULL \
             WHERE id = $1",
        )
        .bind(action_id)
        .execute(&pool)
        .await
        .expect("null out enforcement columns (old-writer simulation)");

        // Expire the lease so the recovery worker can re-claim.
        sqlx::query(
            "UPDATE relay_admin_actions \
             SET action_lease_expires_at = $2, action_lease_token = NULL \
             WHERE id = $1",
        )
        .bind(action_id)
        .bind(chrono::Utc::now() - chrono::Duration::seconds(300))
        .execute(&pool)
        .await
        .expect("expire lease");

        // Seed user row for workflow FK.
        sqlx::query(
            "INSERT INTO users (community_id, pubkey) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(community_id)
        .bind(&target)
        .execute(&pool)
        .await
        .expect("seed user row");

        // Build state with real DB; seed stale in-process entries.
        let state = state_from_pool(pool.clone()).await;

        state
            .membership_cache
            .seed_member((cid, channel_id, target.clone()), true);

        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, target.clone());
        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "legacy-post-marker-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        let workflow_id = state
            .db
            .create_workflow(
                Scope::Channel(cid, channel_id),
                &target,
                "legacy-post-marker-workflow",
                r#"{"kind":"workflow"}"#,
                &[0u8; 32],
            )
            .await
            .expect("create workflow");

        // Verify that the row is post-marker with NULL enforcement columns.
        let before = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action before")
            .expect("row must exist");
        assert_eq!(
            before.step_marker.as_deref(),
            Some("mutation_committed"),
            "pre-condition: step_marker must be set (post-marker path)"
        );
        assert!(
            before.enforcement_target_pubkey.is_none(),
            "pre-condition: enforcement_target_pubkey must be NULL (old-writer simulation)"
        );
        assert!(
            before.enforcement_channel_id.is_none(),
            "pre-condition: enforcement_channel_id must be NULL (old-writer simulation)"
        );

        // Re-drive via the recovery worker.
        let batch = buzz_db::relay_admin_actions::claim_stranded_action_batch(
            &pool,
            "e2e-legacy-kick-post-marker",
            chrono::Utc::now() + chrono::Duration::seconds(120),
            1000,
        )
        .await
        .expect("claim_stranded_action_batch");
        let claim = batch
            .into_iter()
            .find(|c| c.record.id == action_id)
            .expect("stranded action must appear in batch");
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        // ── Assertions ───────────────────────────────────────────────────────

        // 1. Action converged to succeeded.
        let final_rec = buzz_db::relay_admin_actions::get_action(&pool, action_id)
            .await
            .expect("get_action")
            .expect("record must still exist");
        assert_eq!(
            final_rec.state, "succeeded",
            "legacy kick row (post-marker) must converge to succeeded via recovery worker"
        );

        // 2. Membership cache cleared.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target.clone()))
                .is_none(),
            "recovery must clear the membership cache for legacy kick row"
        );

        // 3. Channel subscription evicted.
        assert!(
            !state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "recovery must evict the kicked user's channel subscription for legacy kick row"
        );

        // 4. Workflow disabled.
        assert!(
            !state
                .db
                .get_workflow(Scope::Community(cid), workflow_id)
                .await
                .expect("get workflow")
                .enabled,
            "recovery must disable the kicked user's workflows for legacy kick row"
        );
    }

    // ── kick_live_side_effects: membership cache + subscription eviction ──────

    /// Verify that `apply_kick_live_side_effects` clears the membership cache
    /// entry and evicts the live channel subscription for the kicked user.
    ///
    /// Moved from `handlers::report_resolution` tests (which used `test_state()`
    /// with a lazy PG pool) to the PG fixture lane, because
    /// `apply_kick_live_side_effects` → `membership_removal_fence` requires a
    /// real Postgres connection.
    ///
    /// Setup:
    ///   1. Seed the membership cache with `true` so the cache claims the target
    ///      is still a member.
    ///   2. Register a connection authenticated as the target pubkey and add a
    ///      channel-scoped subscription for them.
    ///   3. Call `apply_kick_live_side_effects`.
    ///
    /// Assertions:
    ///   - The membership cache entry is gone (cache returns `None`).
    ///   - The channel subscription index no longer lists the connection.
    ///
    /// Redis-dependent work inside the helper (cross-pod cache invalidation
    /// publish, pubsub topic release) hits an intentionally unreachable endpoint
    /// and is silently dropped — this mirrors the production "best-effort"
    /// contract and does not affect the in-process assertions.
    ///
    /// This test is falsifiable: replacing `membership_removal_fence` with an
    /// always-fire eviction path (bypassing the `still_removed` gate) would
    /// leave this test green, but
    /// `crash_recovery_after_readd_preserves_membership_subscriptions_and_workflows`
    /// covers the fence semantics.
    #[tokio::test]
    #[ignore = "requires Postgres — kick live side effects clear cache and evict subscription"]
    async fn kick_live_side_effects_clears_membership_cache_and_evicts_subscription() {
        let pool = e2e_pool().await;
        let (community_id, host) = e2e_community(&pool, "kick-side-effects-unit").await;
        let cid = buzz_core::CommunityId::from_uuid(community_id);
        let channel_id = uuid::Uuid::new_v4();
        let target_pubkey: Vec<u8> = vec![0xABu8; 32];
        let actor: Vec<u8> = vec![0xACu8; 32];
        let tenant = buzz_core::tenant::TenantContext::resolved(cid, host);

        // Create channel and seed the target as a member so the fence query
        // finds a removed_at IS NULL row (kick has already committed in DB but
        // we need a member row for the fence to read).
        sqlx::query(
            r#"INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by)
               VALUES ($1, $2, 'side-effects-unit-ch', 'stream', 'open', $3)"#,
        )
        .bind(channel_id)
        .bind(community_id)
        .bind(&actor)
        .execute(&pool)
        .await
        .expect("create channel");
        // Insert already-removed member row (removed_at set) — simulates state
        // after a kick mutation committed but before side effects ran.
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, removed_at) \
             VALUES ($1, $2, $3, 'member', now())",
        )
        .bind(community_id)
        .bind(channel_id)
        .bind(&target_pubkey)
        .execute(&pool)
        .await
        .expect("insert removed member row");

        let state = state_from_pool(pool.clone()).await;

        // 1. Seed the membership cache.
        state
            .membership_cache
            .seed_member((cid, channel_id, target_pubkey.clone()), true);

        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target_pubkey.clone()))
                .is_some(),
            "pre-condition: membership cache entry must exist before kick side effects"
        );

        // 2. Register a connection and a channel-scoped subscription.
        let conn_id = uuid::Uuid::new_v4();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            tokio_util::sync::CancellationToken::new(),
            cid,
            std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            std::sync::Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, target_pubkey.clone());

        state.sub_registry.register_channels_scoped(
            cid,
            conn_id,
            "kick-side-effects-sub".to_string(),
            vec![nostr::Filter::new()],
            vec![channel_id],
        );

        assert!(
            state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "pre-condition: subscription must be registered before kick side effects"
        );

        // 3. Fire kick live side effects.
        crate::handlers::side_effects::apply_kick_live_side_effects(
            &tenant,
            &state,
            channel_id,
            &target_pubkey,
        )
        .await
        .expect("kick live side effects must succeed in test");

        // Assert: membership cache entry is gone.
        assert!(
            state
                .membership_cache
                .cached_member(&(cid, channel_id, target_pubkey.clone()))
                .is_none(),
            "membership cache must not contain a stale entry after kick side effects"
        );

        // Assert: channel subscription is no longer indexed for this connection.
        assert!(
            !state
                .sub_registry
                .channel_subscriber_conns_scoped(cid, channel_id)
                .contains(&conn_id),
            "kicked user's channel subscription must be evicted after kick side effects"
        );
    }

    // ── Direct (report-less) staff actions ────────────────────────────────

    /// Fresh community on a unique host plus a real-pool NIP-98 state.
    async fn direct_fixture() -> (
        sqlx::PgPool,
        buzz_core::CommunityId,
        String,
        Arc<crate::state::AppState>,
    ) {
        let pool = sqlx::PgPool::connect(&database_url())
            .await
            .expect("connect test database");
        let host = format!("direct-{}.example", Uuid::new_v4().simple());
        let community = buzz_db::Db::from_pool(pool.clone())
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create community")
            .id;
        let state = nip98_state_with_real_pool(pool.clone()).await;
        (pool, community, host, state)
    }

    /// The desired-state schema (pgschema + reconcile script) keeps
    /// `relay_admin_actions_direct_shape`: a half-filled direct timeout fails.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_timeout_shape_check_holds_on_desired_state_schema() {
        let (pool, community, _, _) = direct_fixture().await;
        for (secs, until) in [(Some(60i64), None), (None, Some(chrono::Utc::now()))] {
            let err = sqlx::query(
                "INSERT INTO relay_admin_actions (report_community_id, request_id, actor_pubkey, \
                 actor_role, action, timeout_secs, timeout_until, enforcement_target_pubkey) \
                 VALUES ($1, gen_random_uuid(), $2, 'operator', 'timeout', $3, $4, $2)",
            )
            .bind(community.as_uuid())
            .bind([9u8; 32].as_slice())
            .bind(secs)
            .bind(until)
            .execute(&pool)
            .await
            .expect_err("half-filled timeout must violate the CHECK");
            assert!(
                err.to_string().contains("relay_admin_actions_direct_shape"),
                "{err}"
            );
        }
    }

    /// POST on the admin API where the NIP-98 credential (`signed` path and
    /// body) may differ from what is sent; `keys: None` sends no credential.
    async fn direct_send(
        state: &Arc<crate::state::AppState>,
        keys: Option<&nostr::Keys>,
        host: &str,
        signed: (&str, &serde_json::Value),
        sent: (&str, &serde_json::Value),
    ) -> (StatusCode, serde_json::Value) {
        let bytes = serde_json::to_vec(sent.1).unwrap();
        let mut request = Request::builder()
            .method("POST")
            .uri(sent.0)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(keys) = keys {
            let signed_bytes = serde_json::to_vec(signed.1).unwrap();
            request = request.header(
                header::AUTHORIZATION,
                make_nostr_auth_post(keys, signed.0, &signed_bytes),
            );
        }
        let response = status_for(state.clone(), request.body(Body::from(bytes)).unwrap()).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn direct_post(
        state: &Arc<crate::state::AppState>,
        path: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let keys = test_operator_keys();
        direct_send(
            state,
            Some(&keys),
            "admin.example",
            (path, &body),
            (path, &body),
        )
        .await
    }

    /// Everything a direct action can change in `community`: row counts
    /// (actions, audit, restrictions, outbox, live events) and the full values
    /// of every restriction, so a rejection that rewrites one is caught.
    #[derive(Debug, PartialEq)]
    struct DirectEffects {
        counts: (i64, i64, i64, i64, i64),
        restrictions: String,
    }

    async fn direct_effects(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
    ) -> DirectEffects {
        let (a, b, c, d, e, restrictions) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM relay_admin_actions WHERE report_community_id = $1), \
             (SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1), \
             (SELECT COUNT(*) FROM community_bans WHERE community_id = $1), \
             (SELECT COUNT(*) FROM outbox WHERE community_id = $1 AND kind = 'relay_admin'), \
             (SELECT COUNT(*) FROM events WHERE community_id = $1 AND deleted_at IS NULL), \
             (SELECT COALESCE(jsonb_agg(to_jsonb(r) ORDER BY r.pubkey), '[]')::text \
                FROM community_bans r WHERE r.community_id = $1)",
        )
        .bind(community.as_uuid())
        .fetch_one(pool)
        .await
        .expect("direct effects");
        DirectEffects {
            counts: (a, b, c, d, e),
            restrictions,
        }
    }

    /// A rejection leaves `community` exactly as `before`: no new rows and no
    /// restriction value changed.
    async fn assert_no_effects(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
        before: &DirectEffects,
        what: &str,
    ) {
        assert_eq!(&direct_effects(pool, community).await, before, "{what}");
    }

    /// Seed an existing restriction (timed ban + mute) whose values a
    /// rejection must not touch.
    async fn seed_restriction(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
        target: &[u8],
    ) {
        sqlx::query(
            "INSERT INTO community_bans (community_id, pubkey, banned, ban_expires_at, ban_reason, \
             muted_until, mute_reason, actor_pubkey) VALUES ($1, $2, true, now() + interval '1 day', \
             'seeded ban', now() + interval '1 hour', 'seeded mute', $3) \
             ON CONFLICT (community_id, pubkey) DO NOTHING",
        )
        .bind(community.as_uuid())
        .bind(target)
        .bind([0x5eu8; 32].as_slice())
        .execute(pool)
        .await
        .expect("seed restriction");
    }

    fn direct_input<'a>(
        community: buzz_core::CommunityId,
        request_id: Uuid,
        actor: &'a [u8],
        target: &'a [u8],
        reason: Option<&'a str>,
    ) -> buzz_db::relay_admin_actions::DirectActionInput<'a> {
        buzz_db::relay_admin_actions::DirectActionInput {
            community_id: community,
            request_id,
            actor_pubkey: actor,
            actor_role: "operator",
            actor_authority: "relay_operator",
            action: "ban",
            reason,
            timeout_secs: None,
            timeout_until: None,
            target_pubkey: Some(target),
            target_event_id: None,
            channel_id: None,
        }
    }

    async fn count_where(
        pool: &sqlx::PgPool,
        sql: &'static str,
        community: buzz_core::CommunityId,
    ) -> i64 {
        sqlx::query_scalar(sql)
            .bind(community.as_uuid())
            .fetch_one(pool)
            .await
            .expect(sql)
    }

    const ACTIONS_IN: &str =
        "SELECT COUNT(*) FROM relay_admin_actions WHERE report_community_id = $1";
    const AUDIT_IN: &str = "SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1";

    /// Insert a real signed kind-1 event (no channel) authored by `keys`.
    async fn seed_signed_event(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
        keys: &nostr::Keys,
    ) -> String {
        let event = nostr::EventBuilder::text_note(format!("direct {}", Uuid::new_v4()))
            .sign_with_keys(keys)
            .unwrap();
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, received_at) \
             VALUES ($1, $2, $3, to_timestamp($4), 1, '[]', $5, $6, now())",
        )
        .bind(community.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(event.pubkey.to_bytes().as_slice())
        .bind(event.created_at.as_secs() as f64)
        .bind(&event.content)
        .bind(event.sig.serialize().as_slice())
        .execute(pool)
        .await
        .expect("insert event");
        event.id.to_hex()
    }

    /// Accept, replay, conflict; host grammar; decision audit and outbox shape.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_ban_replays_same_request_and_conflicts_on_changed_intent() {
        let (pool, community, host, state) = direct_fixture().await;
        let target = hex::encode([0x5au8; 32]);
        let path = format!("/members/{target}/ban?communityHost={host}");
        let rid = Uuid::new_v4();
        let body = serde_json::json!({ "requestId": rid, "reason": "spam" });

        let (status, first) = direct_post(&state, &path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["replayed"], false);
        let (status, again) = direct_post(&state, &path, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (again["actionId"].clone(), again["replayed"].clone()),
            (first["actionId"].clone(), true.into())
        );

        let applied = direct_effects(&pool, community).await;
        let changed = serde_json::json!({ "requestId": rid, "reason": "other" });
        let (status, err) = direct_post(&state, &path, changed).await;
        assert_eq!(
            (status, err["error"]["code"].as_str()),
            (StatusCode::CONFLICT, Some("request_id_conflict")),
            "{err}"
        );
        assert_no_effects(&pool, community, &applied, "changed reason").await;
        let label: String = sqlx::query_scalar("SELECT action || ':' || actor_authority FROM moderation_actions WHERE community_id = $1")
            .bind(community.as_uuid()).fetch_one(&pool).await.unwrap();
        assert_eq!(label, "ban:relay_operator");
        let kinds: Vec<String> = sqlx::query_scalar(
            "SELECT payload->>'task_type' FROM outbox \
             WHERE community_id = $1 AND kind = 'relay_admin' ORDER BY 1",
        )
        .bind(community.as_uuid())
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            !kinds.iter().any(|k| k == "reporter_notice"),
            "direct action has no reporter: {kinds:?}"
        );
        assert!(
            kinds.iter().any(|k| k == "affected_user_notice"),
            "{kinds:?}"
        );

        let bad = format!("/members/{target}/ban?communityHost=https://{host}");
        let (status, err) = direct_post(
            &state,
            &bad,
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(
            (status, err["error"]["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_community_host"))
        );
        assert_no_effects(&pool, community, &applied, "malformed host").await;
    }

    /// A permanent direct ban over an active or expired timed ban clears the
    /// old expiry, is in effect for admission, and leaves the timeout alone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_ban_clears_prior_ban_expiry() {
        for prior in ["1 day", "-1 day"] {
            let (pool, community, host, state) = direct_fixture().await;
            let target = [0x7cu8; 32];
            seed_restriction(&pool, community, &target).await;
            sqlx::query(
                "UPDATE community_bans SET ban_expires_at = now() + $2::interval \
                 WHERE community_id = $1",
            )
            .bind(community.as_uuid())
            .bind(prior)
            .execute(&pool)
            .await
            .unwrap();
            let mute: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
                "SELECT muted_until FROM community_bans WHERE community_id = $1",
            )
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();

            let path = format!("/members/{}/ban?communityHost={host}", hex::encode(target));
            let body = serde_json::json!({ "requestId": Uuid::new_v4() });
            let (status, resp) = direct_post(&state, &path, body).await;
            assert_eq!(status, StatusCode::OK, "{prior}: {resp}");

            let (expiry, after): (
                Option<chrono::DateTime<chrono::Utc>>,
                Option<chrono::DateTime<chrono::Utc>>,
            ) = sqlx::query_as(
                "SELECT ban_expires_at, muted_until FROM community_bans WHERE community_id = $1",
            )
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!((expiry, after), (None, mute), "{prior}");
            let restriction = state
                .db
                .moderation_restriction_state(Scope::Home(community), &target)
                .await
                .unwrap();
            assert!(restriction.banned, "{prior}: ban must be in effect");
        }
    }

    /// D2: config staff (the actor itself) and DB staff are refused for ban and
    /// timeout with no rows written; owner-fallback staff likewise.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_ban_and_timeout_refuse_staff_targets() {
        let (pool, community, host, state) = direct_fixture().await;
        let db_staff = [0x6bu8; 32];
        state
            .db
            .control_plane()
            .upsert_relay_operator(&db_staff, "moderator", &[1u8; 32], true)
            .await
            .unwrap();
        let targets = [test_operator_keys().public_key().to_bytes(), db_staff];
        for target in &targets {
            seed_restriction(&pool, community, target).await;
        }
        let before = direct_effects(&pool, community).await;
        for target in targets {
            let t = hex::encode(target);
            for (verb, extra) in [("ban", None), ("timeout", Some(60))] {
                let path = format!("/members/{t}/{verb}?communityHost={host}");
                let (status, err) = direct_post(
                    &state,
                    &path,
                    serde_json::json!({ "requestId": Uuid::new_v4(), "expirationSecs": extra }),
                )
                .await;
                assert_eq!(
                    (status, err["error"]["code"].as_str()),
                    (StatusCode::CONFLICT, Some("target_is_staff")),
                    "{verb} {t}"
                );
                assert_no_effects(&pool, community, &before, verb).await;
            }
        }
        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(db_staff.as_slice())
            .execute(&pool)
            .await
            .unwrap();

        let mut owner_state = nip98_state_with_real_pool(pool.clone()).await;
        let owner = [0x7cu8; 32];
        let cfg = Arc::make_mut(&mut Arc::get_mut(&mut owner_state).unwrap().config);
        cfg.relay_operator_pubkeys.clear();
        cfg.relay_owner_pubkey = Some(hex::encode(owner));
        let err = direct::refuse_staff_target(&owner_state, &owner)
            .await
            .unwrap_err();
        assert_eq!(err.code, "target_is_staff");
    }

    /// F2: a roster lookup failure is 500 (fail closed), never "not staff".
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn staff_lookup_failure_fails_closed() {
        let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
        let state = nip98_state_with_real_pool(pool.clone()).await;
        pool.close().await;
        let err = direct::refuse_staff_target(&state, &[0x11u8; 32])
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// Delete is not staff-guarded: a staff-authored message is removable.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_delete_removes_staff_authored_event() {
        let (pool, community, host, state) = direct_fixture().await;
        let id = seed_signed_event(&pool, community, &test_operator_keys()).await;
        let path = format!("/events/{id}/delete?communityHost={host}");
        let (status, body) = direct_post(
            &state,
            &path,
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE community_id = $1 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live, 0);
    }

    /// An artifact revision is not admin-deletable: open NIP-AR syncs would
    /// get no live signal (they see `op=delete` and kind 9005). The action
    /// fails terminally and the head stays. Mutation: drop the kind check in
    /// `execute_delete_with_marker` → 200 and the head is gone → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_delete_refuses_artifact_revisions() {
        let (pool, community, host, state) = direct_fixture().await;
        let id = seed_signed_event(&pool, community, &test_operator_keys()).await;
        sqlx::query("UPDATE events SET kind = 45010 WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        let path = format!("/events/{id}/delete?communityHost={host}");
        let (status, body) = direct_post(
            &state,
            &path,
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body.to_string()
                .contains("artifact revisions cannot be deleted"),
            "{body}"
        );
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM events WHERE community_id = $1 AND deleted_at IS NULL",
        )
        .bind(community.as_uuid())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live, 1);
    }

    /// F1: attempt B passes the stored-action lookup, attempt A (same request)
    /// accepts and deletes, then B validates against a gone event. B must
    /// replay A (200), and a B carrying a different intent must get 409 —
    /// never 404.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_delete_retry_racing_first_attempt_replays_not_404() {
        for (b_reason, want) in [
            (None, StatusCode::OK),
            (Some("different"), StatusCode::CONFLICT),
        ] {
            let (pool, community, host, state) = direct_fixture().await;
            let author = nostr::Keys::generate();
            let id = seed_signed_event(&pool, community, &author).await;
            seed_restriction(&pool, community, &author.public_key().to_bytes()).await;
            let path = format!("/events/{id}/delete?communityHost={host}");
            let rid = Uuid::new_v4();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            direct::test_hook::PAUSE
                .lock()
                .unwrap()
                .get_or_insert_with(Default::default)
                .insert(rid, barrier.clone());

            let b_state = state.clone();
            let b_path = path.clone();
            let b = tokio::spawn(async move {
                direct_post(
                    &b_state,
                    &b_path,
                    serde_json::json!({ "requestId": rid, "reason": b_reason }),
                )
                .await
            });
            while direct::test_hook::PAUSE
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|m| m.contains_key(&rid))
            {
                tokio::task::yield_now().await;
            }
            let (status, a) = direct_post(
                &state,
                &path,
                serde_json::json!({ "requestId": rid, "reason": null }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{a}");
            let after_a = direct_effects(&pool, community).await;
            barrier.wait().await;
            let (status, b) = b.await.unwrap();
            assert_eq!(status, want, "{b}");
            assert_no_effects(&pool, community, &after_a, "raced retry").await;
            if want == StatusCode::OK {
                assert_eq!(
                    (b["actionId"].clone(), b["replayed"].clone()),
                    (a["actionId"].clone(), true.into())
                );
            }
        }
    }

    /// The staff check runs only at acceptance: an accepted ban whose target
    /// became staff afterwards is still completed by crash recovery.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn recovery_completes_accepted_ban_after_target_became_staff() {
        let (pool, community, _host, state) = direct_fixture().await;
        let target = [0x3du8; 32];
        let actor = test_operator_keys().public_key().to_bytes();
        let input = direct_input(community, Uuid::new_v4(), &actor, &target, None);
        let buzz_db::relay_admin_actions::DirectClaim::Claimed(rec) = state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .unwrap()
        else {
            panic!("fresh request must be claimed");
        };
        state
            .db
            .control_plane()
            .upsert_relay_operator(&target, "moderator", &actor, true)
            .await
            .unwrap();

        let claim = claim_stranded(&pool, rec.id).await;
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        let done = buzz_db::relay_admin_actions::get_action(&pool, rec.id)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("DELETE FROM relay_operators WHERE pubkey = $1")
            .bind(target.as_slice())
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(done.state, "succeeded");
        assert!(state
            .db
            .get_community_ban(Scope::Home(community), &target)
            .await
            .unwrap()
            .is_some());
    }

    /// D2 on the report path: kick or ban of a message authored by staff (here
    /// the config operator, i.e. the actor) is refused before claim, leaving
    /// the report open with no action.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn resolve_report_refuses_kick_and_ban_of_staff_target() {
        let pool = sqlx::PgPool::connect(&database_url()).await.unwrap();
        let state = nip98_state_with_real_pool(pool.clone()).await;
        for action in ["ban", "kick"] {
            let report_id = seed_admin_host_report(&pool, "open").await;
            let community: Uuid =
                sqlx::query_scalar("SELECT community_id FROM moderation_reports WHERE id = $1")
                    .bind(report_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let event = seed_signed_event(
                &pool,
                buzz_core::CommunityId::from_uuid(community),
                &test_operator_keys(),
            )
            .await;
            // Retarget to the staff-authored event, channel-scoped so kick is valid.
            sqlx::query(
                "WITH ch AS (INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
                 VALUES (gen_random_uuid(), $2, 'staff-guard-' || $1::uuid::text, 'stream', 'open', $3) RETURNING id) \
                 UPDATE moderation_reports SET channel_id = (SELECT id FROM ch), target_kind = 'event', \
                 target_pubkey = NULL, target_event_id = $4 WHERE id = $1",
            )
            .bind(report_id).bind(community).bind([2u8; 32].as_slice()).bind(hex::decode(&event).unwrap())
            .execute(&pool).await.unwrap();
            let community = buzz_core::CommunityId::from_uuid(community);
            seed_restriction(
                &pool,
                community,
                &test_operator_keys().public_key().to_bytes(),
            )
            .await;
            let before = direct_effects(&pool, community).await;
            let path = format!("/reports/{report_id}/resolve");
            let (status, err) = direct_post(
                &state,
                &path,
                serde_json::json!({ "action": action, "requestId": Uuid::new_v4() }),
            )
            .await;
            let report_status: String =
                sqlx::query_scalar("SELECT status FROM moderation_reports WHERE id = $1")
                    .bind(report_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                (status, err["error"]["code"].as_str()),
                (StatusCode::CONFLICT, Some("target_is_staff")),
                "{action} {err}"
            );
            assert_eq!(report_status, "open");
            assert_no_effects(&pool, community, &before, action).await;
            cleanup_admin_host_report(&pool, report_id).await;
        }
    }

    /// §8 1–5, 11: nonstaff, community owner, disabled auth, wrong Host, a
    /// credential for another URL, and an altered body are all refused on every
    /// direct route with no row written and no restriction or event changed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_routes_refuse_unauthorized_requests_without_effects() {
        let (pool, community, host, state) = direct_fixture().await;
        let author = nostr::Keys::generate();
        let event = seed_signed_event(&pool, community, &author).await;
        seed_restriction(&pool, community, &author.public_key().to_bytes()).await;
        let owner = nostr::Keys::generate();
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'owner')",
        )
        .bind(community.as_uuid())
        .bind(owner.public_key().to_hex())
        .execute(&pool)
        .await
        .unwrap();
        let disabled = disabled_mode_state().await;
        let (op, outsider) = (test_operator_keys(), nostr::Keys::generate());
        seed_restriction(&pool, community, &[0x4eu8; 32]).await;
        let before = direct_effects(&pool, community).await;
        let member = hex::encode([0x4eu8; 32]);
        for path in [
            format!("/members/{member}/ban?communityHost={host}"),
            format!("/members/{member}/timeout?communityHost={host}"),
            format!("/events/{event}/delete?communityHost={host}"),
        ] {
            let secs = path.contains("/timeout").then_some(60);
            let body = serde_json::json!({ "requestId": Uuid::new_v4(), "expirationSecs": secs });
            let altered = serde_json::json!({ "requestId": body["requestId"], "reason": "x", "expirationSecs": secs });
            let other = path.replace(&host, "other.example");
            let cases = [
                (
                    "nonstaff",
                    &state,
                    Some(&outsider),
                    "admin.example",
                    (&path, &body),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "community owner",
                    &state,
                    Some(&owner),
                    "admin.example",
                    (&path, &body),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "disabled auth",
                    &disabled,
                    None,
                    "admin.example",
                    (&path, &body),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "wrong host",
                    &state,
                    Some(&op),
                    "community.example",
                    (&path, &body),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "other url",
                    &state,
                    Some(&op),
                    "admin.example",
                    (&other, &body),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "altered body",
                    &state,
                    Some(&op),
                    "admin.example",
                    (&path, &altered),
                    StatusCode::UNAUTHORIZED,
                ),
            ];
            for (name, st, keys, host_header, signed, want) in cases {
                let (status, err) =
                    direct_send(st, keys, host_header, (signed.0, signed.1), (&path, &body)).await;
                assert_eq!(status, want, "{name} {path}: {err}");
                assert_no_effects(&pool, community, &before, name).await;
            }
        }
    }

    /// §8 6: a delete naming another community's event is 404 and neither
    /// community changes.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_delete_of_foreign_community_event_has_no_effect() {
        let (pool, community, host, state) = direct_fixture().await;
        let foreign = buzz_db::Db::from_pool(pool.clone())
            .ensure_configured_community(
                Scope::Fleet,
                &format!("foreign-{}.example", Uuid::new_v4().simple()),
            )
            .await
            .unwrap()
            .id;
        let author = nostr::Keys::generate();
        let id = seed_signed_event(&pool, foreign, &author).await;
        for c in [community, foreign] {
            seed_restriction(&pool, c, &author.public_key().to_bytes()).await;
        }
        let before = [
            direct_effects(&pool, community).await,
            direct_effects(&pool, foreign).await,
        ];
        let path = format!("/events/{id}/delete?communityHost={host}");
        let (status, err) = direct_post(
            &state,
            &path,
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(
            (status, err["error"]["code"].as_str()),
            (StatusCode::NOT_FOUND, Some("event_not_in_community"))
        );
        assert_no_effects(&pool, community, &before[0], "home community").await;
        assert_no_effects(&pool, foreign, &before[1], "foreign community").await;
    }

    /// Staff authority is relay-level: a staff actor banned in the community
    /// still acts with membership enforcement on.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn community_banned_staff_actor_still_acts_under_membership_enforcement() {
        let (pool, community, host, mut state) = direct_fixture().await;
        Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).require_relay_membership =
            true;
        let actor = test_operator_keys().public_key().to_bytes();
        sqlx::query("INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) VALUES ($1, $2, true, $2)")
            .bind(community.as_uuid())
            .bind(actor.as_slice())
            .execute(&pool)
            .await
            .unwrap();
        let target = [0x2fu8; 32];
        let path = format!("/members/{}/ban?communityHost={host}", hex::encode(target));
        let (status, body) = direct_post(
            &state,
            &path,
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(state
            .db
            .get_community_ban(Scope::Home(community), &target)
            .await
            .unwrap()
            .is_some());
    }

    /// §8 13, 17: a timeout applies once; its retry keeps the stored expiry, and
    /// the same requestId with a changed duration, reason, verb, or target is 409.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_timeout_keeps_expiry_on_retry_and_conflicts_on_changed_intent() {
        let (pool, community, host, state) = direct_fixture().await;
        let (target, other) = (hex::encode([0x61u8; 32]), hex::encode([0x62u8; 32]));
        let path = format!("/members/{target}/timeout?communityHost={host}");
        let rid = Uuid::new_v4();
        let body =
            serde_json::json!({ "requestId": rid, "reason": "cool off", "expirationSecs": 600 });
        let expiry = || async {
            sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>(
                "SELECT a.timeout_until, b.muted_until FROM relay_admin_actions a \
                 JOIN community_bans b ON b.community_id = a.report_community_id \
                 AND b.pubkey = a.enforcement_target_pubkey WHERE a.report_community_id = $1",
            )
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        let (status, first) = direct_post(&state, &path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let applied = expiry().await;
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let (status, again) = direct_post(&state, &path, body).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(
            (&again["actionId"], &again["replayed"]),
            (&first["actionId"], &true.into())
        );
        assert_eq!(expiry().await, applied, "a retry must not move the expiry");

        seed_restriction(&pool, community, &[0x62u8; 32]).await;
        let before = direct_effects(&pool, community).await;
        let ban = format!("/members/{target}/ban?communityHost={host}");
        let moved = format!("/members/{other}/timeout?communityHost={host}");
        for (p, changed) in [
            (
                &path,
                serde_json::json!({ "requestId": rid, "reason": "cool off", "expirationSecs": 60 }),
            ),
            (
                &path,
                serde_json::json!({ "requestId": rid, "reason": "other", "expirationSecs": 600 }),
            ),
            (
                &ban,
                serde_json::json!({ "requestId": rid, "reason": "cool off" }),
            ),
            (
                &moved,
                serde_json::json!({ "requestId": rid, "reason": "cool off", "expirationSecs": 600 }),
            ),
        ] {
            let (status, err) = direct_post(&state, p, changed).await;
            assert_eq!(
                err["error"]["code"].as_str(),
                Some("request_id_conflict"),
                "{p}: {err}"
            );
            assert_eq!(status, StatusCode::CONFLICT);
            assert_no_effects(&pool, community, &before, p).await;
        }
        assert_eq!(expiry().await, applied);
    }

    /// §8 14–15: competing claims for one requestId accept exactly once; the
    /// loser joins an identical intent and conflicts on a different one.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn competing_direct_claims_accept_once() {
        use buzz_db::relay_admin_actions::DirectClaim;
        let (pool, community, _host, state) = direct_fixture().await;
        let (actor, target) = (test_operator_keys().public_key().to_bytes(), [0x71u8; 32]);
        for loser_reason in [Some("spam"), Some("different")] {
            let rid = Uuid::new_v4();
            let a = direct_input(community, rid, &actor, &target, Some("spam"));
            let b = direct_input(community, rid, &actor, &target, loser_reason);
            let (ra, rb) = tokio::join!(
                state
                    .db
                    .claim_direct_action(Scope::Home(a.community_id), &a),
                state
                    .db
                    .claim_direct_action(Scope::Home(b.community_id), &b)
            );
            let ids = |c: &DirectClaim| match c {
                DirectClaim::Claimed(r) => ("claimed", Some(r.id)),
                DirectClaim::Existing(r) => ("existing", Some(r.id)),
                DirectClaim::Conflict => ("conflict", None),
            };
            let (mut got, same) = (
                [ids(&ra.unwrap()), ids(&rb.unwrap())],
                loser_reason == Some("spam"),
            );
            got.sort();
            let loser = if same { "existing" } else { "conflict" };
            assert_eq!([got[0].0, got[1].0], ["claimed", loser], "{got:?}");
            if same {
                assert_eq!(
                    got[0].1, got[1].1,
                    "the join must return the winner's action"
                );
            }
        }
        assert_eq!(count_where(&pool, ACTIONS_IN, community).await, 2);
        assert_eq!(count_where(&pool, AUDIT_IN, community).await, 2);
    }

    /// An acceptance whose audit insert fails leaves no action row behind.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn aborted_direct_acceptance_rolls_back() {
        let (pool, community, _host, state) = direct_fixture().await;
        let (actor, target) = (test_operator_keys().public_key().to_bytes(), [0x72u8; 32]);
        let mut input = direct_input(community, Uuid::new_v4(), &actor, &target, None);
        input.actor_authority = "not_an_authority";
        assert!(state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .is_err());
        assert_eq!(
            direct_effects(&pool, community).await.counts,
            (0, 0, 0, 0, 0)
        );
    }

    /// §8 22: the ban committed with its marker, then the driver crashed. Recovery
    /// finalizes it once; a second sweep finds nothing and adds no outbox rows.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn recovery_after_committed_mutation_finalizes_exactly_once() {
        use buzz_db::relay_admin_actions as ra;
        let (pool, community, _host, state) = direct_fixture().await;
        let (actor, target) = (test_operator_keys().public_key().to_bytes(), [0x73u8; 32]);
        let input = direct_input(community, Uuid::new_v4(), &actor, &target, Some("spam"));
        let ra::DirectClaim::Claimed(rec) = state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .unwrap()
        else {
            panic!("fresh request must be claimed");
        };
        let lease = chrono::Utc::now() + chrono::Duration::seconds(120);
        let ra::LeaseResult::Acquired(token) = ra::acquire_action_lease(&pool, rec.id, lease)
            .await
            .unwrap()
        else {
            panic!("fresh action must be leasable");
        };
        assert!(ra::begin_enforcing(&pool, rec.id).await.unwrap());
        assert!(ra::execute_ban_with_marker(
            &pool,
            rec.id,
            token,
            community,
            &target,
            &actor,
            Some("spam")
        )
        .await
        .unwrap());
        sqlx::query("UPDATE relay_admin_actions SET action_lease_expires_at = now() - interval '1 second' WHERE id = $1")
            .bind(rec.id)
            .execute(&pool)
            .await
            .unwrap();

        let mut recovered = 0;
        for _ in 0..2 {
            let claims = ra::claim_stranded_action_batch(&pool, "direct-recovery", lease, 1000)
                .await
                .unwrap();
            for claim in claims.into_iter().filter(|c| c.record.id == rec.id) {
                tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    crate::handlers::admin_action_worker::recover_one(&state, claim),
                )
                .await
                .expect("recovery did not converge");
                recovered += 1;
            }
        }
        let done = ra::get_action(&pool, rec.id).await.unwrap().unwrap();
        let outbox: Vec<(String, i64)> = sqlx::query_as(
            "SELECT payload->>'task_type', COUNT(*) FROM outbox \
             WHERE kind = 'relay_admin' AND payload->>'action_id' = $1 GROUP BY 1 ORDER BY 1",
        )
        .bind(rec.id.to_string())
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!((recovered, done.state.as_str()), (1, "succeeded"));
        assert_eq!(outbox, vec![("affected_user_notice".to_string(), 1)]);
        assert_eq!(
            direct_effects(&pool, community).await.counts,
            (1, 1, 1, 1, 0)
        );
    }

    /// Claim one stranded action the way the recovery worker's batch claim
    /// does (non-terminal, lease free or expired), without leasing other
    /// tests' rows as the global batch would.
    async fn claim_stranded(
        pool: &sqlx::PgPool,
        action_id: Uuid,
    ) -> buzz_db::relay_admin_actions::StrandedActionClaim {
        let buzz_db::relay_admin_actions::LeaseResult::Acquired(lease_token) =
            buzz_db::relay_admin_actions::acquire_action_lease(
                pool,
                action_id,
                chrono::Utc::now() + chrono::Duration::seconds(120),
            )
            .await
            .unwrap()
        else {
            panic!("action {action_id} is not stranded");
        };
        buzz_db::relay_admin_actions::StrandedActionClaim {
            record: buzz_db::relay_admin_actions::get_action(pool, action_id)
                .await
                .unwrap()
                .expect("stranded action"),
            lease_token,
        }
    }

    /// Register a live socket for `pubkey` in `community`; the returned token
    /// is cancelled when the relay closes it.
    fn live_socket(
        state: &Arc<crate::state::AppState>,
        community: buzz_core::CommunityId,
        pubkey: &[u8],
    ) -> tokio_util::sync::CancellationToken {
        let conn_id = Uuid::new_v4();
        let cancel = tokio_util::sync::CancellationToken::new();
        let (tx, _) = tokio::sync::mpsc::channel(1);
        let (ctrl_tx, _) = tokio::sync::mpsc::channel(1);
        state.conn_manager.register(
            conn_id,
            tx,
            ctrl_tx,
            tokio::sync::mpsc::channel(1).0,
            None,
            cancel.clone(),
            community,
            Arc::new(std::sync::atomic::AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            3,
            crate::state::CommunityConnectionControl::new(cancel.clone()),
        );
        state
            .conn_manager
            .set_authenticated_pubkey(conn_id, pubkey.to_vec());
        cancel
    }

    /// A staff ban closes the target's open socket like a kind-9040 ban; a
    /// staff timeout leaves the target connected. Both drop the community's
    /// cached restriction rows, so the next request rereads the restriction.
    /// Mutation: drop `invalidate_restrictions` from the enforcement
    /// convergence point → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_ban_disconnects_target_and_timeout_does_not() {
        let (_pool, community, host, state) = direct_fixture().await;
        let (banned, timed_out) = ([0x41u8; 32], [0x42u8; 32]);
        let banned_socket = live_socket(&state, community, &banned);
        let timed_out_socket = live_socket(&state, community, &timed_out);
        let cached = |target: [u8; 32]| {
            state
                .restriction_cache
                .entry(&(community, target.to_vec()))
                .is_some()
        };
        let seed = |target: [u8; 32]| {
            state.seed_restriction(
                (community, target.to_vec()),
                buzz_db::moderation::RestrictionState::default(),
            )
        };
        seed(timed_out);

        let (status, body) = direct_post(
            &state,
            &format!(
                "/members/{}/timeout?communityHost={host}",
                hex::encode(timed_out)
            ),
            serde_json::json!({ "requestId": Uuid::new_v4(), "expirationSecs": 600 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            !timed_out_socket.is_cancelled(),
            "timeout must not disconnect"
        );
        assert!(!cached(timed_out), "timeout must drop the cached row");
        seed(banned);

        let (status, body) = direct_post(
            &state,
            &format!("/members/{}/ban?communityHost={host}", hex::encode(banned)),
            serde_json::json!({ "requestId": Uuid::new_v4() }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            banned_socket.is_cancelled(),
            "ban must close the target's socket"
        );
        assert!(!cached(banned), "ban must drop the cached row");
        assert!(
            !timed_out_socket.is_cancelled(),
            "ban is scoped to its target"
        );
    }

    /// A ban whose mutation committed before a crash still disconnects the
    /// target when recovery resumes past the ban step.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn recovery_past_ban_step_still_disconnects_target() {
        let (pool, community, _host, state) = direct_fixture().await;
        let target = [0x43u8; 32];
        let actor = test_operator_keys().public_key().to_bytes();
        let input = direct_input(community, Uuid::new_v4(), &actor, &target, None);
        let buzz_db::relay_admin_actions::DirectClaim::Claimed(rec) = state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .unwrap()
        else {
            panic!("fresh request must be claimed");
        };
        assert!(state
            .db
            .begin_enforcing_action(Scope::Fleet, rec.id)
            .await
            .unwrap());
        let buzz_db::relay_admin_actions::LeaseResult::Acquired(lease) = state
            .db
            .acquire_admin_action_lease(
                Scope::Fleet,
                rec.id,
                chrono::Utc::now() + chrono::Duration::seconds(60),
            )
            .await
            .unwrap()
        else {
            panic!("lease must be acquired");
        };
        assert!(state
            .db
            .execute_ban_with_marker(Scope::Home(community), rec.id, lease, &target, &actor, None)
            .await
            .unwrap());
        // The driver "crashes" here: marker committed, lease left to expire.
        sqlx::query(
            "UPDATE relay_admin_actions SET action_lease_expires_at = now() - interval '1 second' \
             WHERE id = $1",
        )
        .bind(rec.id)
        .execute(&pool)
        .await
        .unwrap();
        let socket = live_socket(&state, community, &target);

        let claim = claim_stranded(&pool, rec.id).await;
        assert_eq!(
            claim.record.step_marker.as_deref(),
            Some("mutation_committed")
        );
        crate::handlers::admin_action_worker::recover_one(&state, claim).await;

        let done = buzz_db::relay_admin_actions::get_action(&pool, rec.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.state, "succeeded");
        assert!(
            socket.is_cancelled(),
            "recovery must disconnect the banned target"
        );
    }

    /// A replay of a request whose enforcement already failed returns the
    /// same `422 enforcement_failed` and changes nothing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_replay_of_failed_action_returns_422_without_effects() {
        let (pool, community, host, state) = direct_fixture().await;
        let target = [0x44u8; 32];
        let actor = test_operator_keys().public_key().to_bytes();
        let rid = Uuid::new_v4();
        let input = direct_input(community, rid, &actor, &target, None);
        let buzz_db::relay_admin_actions::DirectClaim::Claimed(rec) = state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .unwrap()
        else {
            panic!("fresh request must be claimed");
        };
        sqlx::query(
            "UPDATE relay_admin_actions SET state = 'failed', error_message = 'boom' WHERE id = $1",
        )
        .bind(rec.id)
        .execute(&pool)
        .await
        .unwrap();
        let before = direct_effects(&pool, community).await;

        let (status, err) = direct_post(
            &state,
            &format!("/members/{}/ban?communityHost={host}", hex::encode(target)),
            serde_json::json!({ "requestId": rid }),
        )
        .await;
        assert_eq!(
            (status, err["error"]["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("enforcement_failed")),
            "{err}"
        );
        let message = err["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&rec.id.to_string()) && message.contains("boom"),
            "{err}"
        );
        assert_no_effects(&pool, community, &before, "failed replay").await;
    }

    /// An accepted action another driver is still enforcing answers
    /// `202 pending` with the action id, and replays once it converges.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn direct_action_under_contention_returns_202_pending() {
        let (_pool, community, host, state) = direct_fixture().await;
        let target = [0x45u8; 32];
        let actor = test_operator_keys().public_key().to_bytes();
        let rid = Uuid::new_v4();
        let input = direct_input(community, rid, &actor, &target, None);
        let buzz_db::relay_admin_actions::DirectClaim::Claimed(rec) = state
            .db
            .claim_direct_action(Scope::Home(input.community_id), &input)
            .await
            .unwrap()
        else {
            panic!("fresh request must be claimed");
        };
        assert!(state
            .db
            .begin_enforcing_action(Scope::Fleet, rec.id)
            .await
            .unwrap());
        let buzz_db::relay_admin_actions::LeaseResult::Acquired(lease) = state
            .db
            .acquire_admin_action_lease(
                Scope::Fleet,
                rec.id,
                chrono::Utc::now() + chrono::Duration::seconds(60),
            )
            .await
            .unwrap()
        else {
            panic!("lease must be acquired");
        };
        let path = format!("/members/{}/ban?communityHost={host}", hex::encode(target));
        let body = serde_json::json!({ "requestId": rid });

        let (status, pending) = direct_post(&state, &path, body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
        assert_eq!(
            (
                &pending["actionId"],
                &pending["state"],
                &pending["replayed"]
            ),
            (&serde_json::json!(rec.id), &"pending".into(), &true.into())
        );
        assert!(state
            .db
            .get_community_ban(Scope::Home(community), &target)
            .await
            .unwrap()
            .is_none());

        state
            .db
            .release_admin_action_lease(Scope::Fleet, rec.id, lease)
            .await
            .unwrap();
        let (status, done) = direct_post(&state, &path, body).await;
        assert_eq!(
            (status, &done["state"]),
            (StatusCode::OK, &"succeeded".into()),
            "{done}"
        );
    }

    /// Recovery converges accepted direct timeouts and deletes, not just bans.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn recovery_completes_accepted_direct_timeout_and_delete() {
        let (pool, community, _host, state) = direct_fixture().await;
        let actor = test_operator_keys().public_key().to_bytes();
        let target = [0x46u8; 32];
        let until = chrono::Utc::now() + chrono::Duration::seconds(600);
        let author = nostr::Keys::generate();
        let event = hex::decode(seed_signed_event(&pool, community, &author).await).unwrap();
        let author_pubkey = author.public_key().to_bytes();

        let mut timeout = direct_input(community, Uuid::new_v4(), &actor, &target, None);
        timeout.action = "timeout";
        timeout.timeout_secs = Some(600);
        timeout.timeout_until = Some(until);
        let mut delete = direct_input(community, Uuid::new_v4(), &actor, &author_pubkey, None);
        delete.action = "delete";
        delete.target_event_id = Some(&event);

        for input in [&timeout, &delete] {
            let buzz_db::relay_admin_actions::DirectClaim::Claimed(rec) = state
                .db
                .claim_direct_action(Scope::Home(input.community_id), input)
                .await
                .unwrap()
            else {
                panic!("fresh {} request must be claimed", input.action);
            };
            let claim = claim_stranded(&pool, rec.id).await;
            crate::handlers::admin_action_worker::recover_one(&state, claim).await;
            let done = buzz_db::relay_admin_actions::get_action(&pool, rec.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(done.state, "succeeded", "{}", input.action);
        }

        let muted_until: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
            "SELECT muted_until FROM community_bans WHERE community_id = $1 AND pubkey = $2",
        )
        .bind(community.as_uuid())
        .bind(target.as_slice())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(muted_until.timestamp(), until.timestamp());
        let deleted: bool = sqlx::query_scalar(
            "SELECT deleted_at IS NOT NULL FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(event.as_slice())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(deleted, "recovered delete must remove the event");
    }
}
