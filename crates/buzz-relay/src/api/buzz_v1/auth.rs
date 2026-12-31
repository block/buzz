use crate::{
    api::{bridge, relay_members},
    state::AppState,
};
use axum::{
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use buzz_auth::DenialClass;
use buzz_core::TenantContext;
use buzz_db::Scope;
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) enum Error {
    Application {
        status: StatusCode,
        code: &'static str,
    },
    Admission(Box<Response>),
}
impl Error {
    pub(crate) fn new(status: StatusCode, code: &'static str) -> Self {
        Self::Application { status, code }
    }
    pub(crate) fn unavailable() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    }
    pub(super) fn terminal_denial(&self) -> bool {
        let status = match self {
            Self::Application { status, .. } => *status,
            Self::Admission(response) => response.status(),
        };
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    }
    pub(crate) fn invalid() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request")
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = match self {
            Self::Admission(response) => *response,
            Self::Application { status, code } => {
                let mut response = (
                    status,
                    Json(json!({"error":{"code":code,
                    "request_id":uuid::Uuid::new_v4().to_string()}})),
                )
                    .into_response();
                if status == StatusCode::TOO_MANY_REQUESTS
                    || status == StatusCode::SERVICE_UNAVAILABLE
                {
                    response
                        .headers_mut()
                        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
                }
                response
            }
        };
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("private, no-store"),
        );
        response
    }
}

pub(super) fn bridge_error((status, _): (StatusCode, Json<Value>)) -> Error {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        _ => "unavailable",
    };
    Error::new(status, code)
}

pub(crate) struct Principal {
    pub(crate) tenant: TenantContext,
    pub(crate) actor: nostr::PublicKey,
    pub(crate) signed_at: Option<u64>,
    pub(crate) token_owner: Option<crate::nip_fi_http::TokenOwner>,
}

pub(super) async fn authorize(
    state: &Arc<AppState>,
    slot: &crate::access::AccessSlot,
    headers: &HeaderMap,
    uri: &Uri,
    method: &'static str,
    body: Option<&[u8]>,
) -> Result<Principal, Error> {
    authorize_with_evidence(state, slot, headers, uri, method, body)
        .await
        .map(|(principal, _)| principal)
}

/// Verified material retained by long-lived huddle leases, never reconstructed
/// from untrusted HTTP headers after admission.
pub(crate) struct Evidence {
    pub(crate) assertion: Option<buzz_auth::VerifiedAssertion>,
    pub(crate) request: [u8; 32],
}

pub(crate) async fn authorize_with_evidence(
    state: &Arc<AppState>,
    slot: &crate::access::AccessSlot,
    headers: &HeaderMap,
    uri: &Uri,
    method: &'static str,
    body: Option<&[u8]>,
) -> Result<(Principal, Evidence), Error> {
    let tenant = match crate::nip_fi_shadow::bind_tenant_result(state, headers).await {
        Ok(Some(tenant)) => tenant,
        Err(error)
            if buzz_db::has_request_deadline()
                && (error.is_statement_cancelled()
                    || error.is_lock_timeout()
                    || error.is_connection_unavailable()) =>
        {
            return Err(Error::unavailable())
        }
        _ => return Err(Error::new(StatusCode::NOT_FOUND, "not_found")),
    };
    let path = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(uri.path());
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, path);
    // Private state always requires cryptographic identity, even on a dev relay.
    // NIP-FI admission owns NIP-98 extraction, assertion pairing and deny map.
    let mode = crate::nip_fi_policy::mode(state, headers).await;
    let admission = crate::nip_fi_http::admit_nip_fi_http_on_state(
        state,
        headers,
        slot,
        bridge::make_nip98_closure_for_admission(
            slot.clone(),
            headers.clone(),
            method,
            url,
            body.map(<[u8]>::to_vec),
            true,
            body.is_some(),
        ),
    )
    .await
    .map_err(|response| {
        if mode.restricts() {
            // Preserve the shared NIP-FI wire contract, not just its status.
            Error::Admission(Box::new(response))
        } else {
            bridge_error((response.status(), Json(Value::Null)))
        }
    })?;
    let evidence = Evidence {
        assertion: admission.assertion().cloned(),
        request: admission.extra().0,
    };
    let mut caller = bridge::ProvenCaller::new(admission, slot, &tenant);
    caller
        .rate_limit_and_replay(state, &tenant)
        .await
        .map_err(bridge_error)?;
    let principal = Principal {
        tenant,
        actor: caller.pubkey,
        signed_at: caller.signed_at,
        token_owner: caller.token_owner,
    };
    caller
        .admit(
            admission_checks(state, headers, &principal).await,
            |(_, refusal)| *refusal,
        )
        .map_err(|(error, _)| error)?;
    Ok((principal, evidence))
}

/// Re-run the per-request admission checks for an authorized principal.
pub(crate) async fn recheck(
    state: &AppState,
    headers: &HeaderMap,
    principal: &Principal,
) -> Result<(), Error> {
    admission_checks(state, headers, principal)
        .await
        .map_err(|(error, _)| error)
}

/// Relay membership, then community ban. A refusal carries its access-log
/// result alongside the response error.
async fn admission_checks(
    state: &AppState,
    headers: &HeaderMap,
    principal: &Principal,
) -> Result<(), (Error, crate::access::AuthResult)> {
    relay_members::enforce_relay_membership(
        state,
        &principal.tenant,
        &principal.actor.to_bytes(),
        relay_members::extract_auth_tag_header(headers),
        principal.signed_at,
        principal.token_owner,
    )
    .await
    .map_err(|refusal| {
        let result = refusal.auth_result();
        let error = match refusal {
            relay_members::MembershipRefusal::Api(
                crate::access::AuthReason::MembershipUnavailable,
                _,
            ) if buzz_db::has_request_deadline() => Error::unavailable(),
            relay_members::MembershipRefusal::Api(_, refusal) => bridge_error(refusal),
            // Preserve the shared NIP-FI wire contract, as admission does.
            refusal => Error::Admission(Box::new(refusal.into_response())),
        };
        (error, result)
    })?;
    // A verified agent token gets only NIP-FI's fixed denial here too, so a
    // ban or outage between the two reads never shows which step refused it.
    let refuse = |class, legacy: Error, reason| {
        let error = match principal.token_owner {
            Some(_) => Error::Admission(Box::new(crate::nip_fi_core::http_denial(class))),
            None => legacy,
        };
        (error, crate::access::AuthResult::Denied(reason))
    };
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_http_ban_recheck(principal.tenant.community()).await;
    let restrictions = state
        .db
        .moderation_restriction_state(
            Scope::Home(principal.tenant.community()),
            &principal.actor.to_bytes(),
        )
        .await
        .map_err(|_| {
            crate::nip_fi_http::owner_refused(
                DenialClass::AuthorizationUnavailable,
                "owner_ban_unavailable",
            );
            refuse(
                DenialClass::AuthorizationUnavailable,
                Error::unavailable(),
                crate::access::AuthReason::BanCheckUnavailable,
            )
        })?;
    if restrictions.banned {
        if !restrictions.own_banned {
            crate::nip_fi_http::owner_refused(DenialClass::AuthorizationDenied, "owner_banned");
        }
        return Err(refuse(
            DenialClass::AuthorizationDenied,
            Error::new(StatusCode::FORBIDDEN, "forbidden"),
            crate::access::AuthReason::Banned,
        ));
    }
    // Timeouts block posting conversation content, not personal reading.
    Ok(())
}

/// Largest serialized API response, except a `since` read; a larger one is
/// a 503.
pub(super) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub(crate) fn response(value: impl serde::Serialize) -> Result<Response, Error> {
    json_response(
        serde_json::to_vec(&value).map_err(|_| Error::unavailable())?,
        MAX_RESPONSE_BYTES,
    )
}

/// A response of JSON already serialized; a 503 when longer than `limit`.
pub(super) fn json_response(bytes: Vec<u8>, limit: usize) -> Result<Response, Error> {
    if bytes.len() > limit {
        return Err(Error::unavailable());
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        bytes,
    )
        .into_response())
}
