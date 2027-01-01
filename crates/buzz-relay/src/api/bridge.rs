//! Nostr HTTP bridge — POST /events, /query, /count with NIP-98 auth.
//!
//! These endpoints provide HTTP access to the relay's Nostr protocol,
//! authenticated via NIP-98 signed events.

mod effective_edit;
mod git_effective;
mod git_grants;
mod git_receipts;
mod governance;
mod membership_snapshot;
mod read_state_snapshot;
pub(crate) mod search_slots;
mod staff_role;

use buzz_db::Scope;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
};
use base64::Engine;
use serde_json::Value;

use buzz_auth::{LimitType, Nip98ReplayGuard, DEFAULT_REPLAY_TTL_SECS};
use buzz_core::TenantContext;

use crate::access::{AccessSlot, AuthResult};
use crate::handlers::ingest::{IngestAuth, IngestError};
use crate::nip_fi_http::{admit_nip_fi_http_on_state, Nip98Proof};
use crate::state::AppState;

use super::{
    api_error, db_read_error, internal_error, not_found, parse_query_or_400, search_read_error,
};

mod thread_roots;
mod thread_window;

#[cfg(test)]
#[path = "bridge/workflow_webhook_postgres_tests.rs"]
mod workflow_webhook_postgres_tests;

/// Authenticate a relay-owned JSON `POST` endpoint for a community member.
///
/// Binds the community from the request host, runs NIP-FI admission over a
/// NIP-98 proof with a required payload hash, then applies the shared API rate
/// limit, replay guard and relay membership check, in that order.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub(crate) async fn authenticate_member_post(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    path: &str,
    body: &[u8],
) -> Result<(TenantContext, nostr::PublicKey), Response> {
    let tenant = crate::nip_fi_shadow::bind_tenant(state, headers)
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
            .into_response()
        })?;

    let expected_url = nip98_expected_url(&state.config.relay_url, &tenant, path);

    // NIP-FI admission. [FI-TRACE-AUTHORITY-UNIFORM]
    let admission = admit_nip_fi_http_on_state(
        state,
        headers,
        slot,
        make_nip98_closure_for_admission(
            slot.clone(),
            headers.clone(),
            "POST",
            expected_url,
            Some(body.to_vec()),
            true,
            true,
        ),
    )
    .await?;
    let mut caller = ProvenCaller::new(admission, slot, &tenant);
    caller
        .rate_limit_and_replay(state, &tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let membership = super::relay_members::enforce_relay_membership(
        state,
        &tenant,
        &caller.pubkey.to_bytes(),
        super::relay_members::extract_auth_tag_header(headers),
        caller.signed_at,
        caller.token_owner,
    )
    .await;
    caller
        .admit_member(membership)
        .map_err(IntoResponse::into_response)?;
    let pubkey = caller.pubkey;

    Ok((tenant, pubkey))
}

/// A caller whose NIP-98 proof (and enterprise assertion, when enforced)
/// passed, before the shared rate limit, replay guard and relay membership
/// decide whether it is admitted, recorded on the request's access note.
pub(crate) struct ProvenCaller {
    pub(crate) pubkey: nostr::PublicKey,
    event_id_bytes: [u8; 32],
    pub(crate) signed_at: Option<u64>,
    /// The owner named by a verified agent token (Enforce only).
    pub(crate) token_owner: Option<crate::nip_fi_http::TokenOwner>,
    /// The class the verified assertion states (Enforce only).
    pub(crate) issuer: Option<buzz_auth::ActorClass>,
    /// Verified NIP-FI assertion + admission timestamps moved from admission so
    /// `DeferredNipFi` is built lazily for events that need deferred-action fences.
    deferred_nip_fi_inputs: Option<crate::nip_fi_http::DeferredNipFiInputs>,
    slot: AccessSlot,
    /// Set on admission: whether the request proved an agent owner.
    admitted_agent: Option<bool>,
    /// Set on admission: the caller is no community member but the named
    /// membership authority of a channel, admitted for that channel's authority
    /// events only (NIP-MA).
    pub(crate) authority_only: bool,
}

impl ProvenCaller {
    /// The caller from a NIP-98 admission whose proof closure returned the
    /// proof's event id and its signed `created_at`.
    pub(crate) fn new(
        admission: crate::nip_fi_http::NipFiAdmission<([u8; 32], Option<u64>)>,
        slot: &AccessSlot,
        tenant: &TenantContext,
    ) -> Self {
        slot.in_community(tenant.community());
        let (pubkey, token_owner) = (*admission.proven_pubkey(), admission.token_owner());
        let issuer = admission
            .assertion()
            .map(buzz_auth::VerifiedAssertion::actor_class);
        let ((event_id_bytes, signed_at), deferred_nip_fi_inputs) = admission.into_deferred_parts();
        Self {
            pubkey,
            event_id_bytes,
            signed_at,
            token_owner,
            issuer,
            deferred_nip_fi_inputs,
            slot: slot.clone(),
            admitted_agent: None,
            authority_only: false,
        }
    }

    /// Build `DeferredNipFi` lazily for deferred-action acceptance.
    pub(crate) fn deferred_nip_fi(&self) -> Option<crate::handlers::ingest::DeferredNipFi> {
        self.deferred_nip_fi_inputs.as_ref().map(|inputs| {
            crate::handlers::ingest::DeferredNipFi::from_assertion(
                &inputs.assertion,
                inputs.admitted_at_mono,
                inputs.admitted_at_storage,
            )
        })
    }

    fn deferred_event_admission(
        &self,
        kind: u32,
        auth_tag: Option<&str>,
    ) -> Option<crate::handlers::ingest::DeferredActionAdmission> {
        use crate::handlers::ingest::DeferredActionAdmission;
        use buzz_core::kind::{KIND_AGENT_ROLE_GRANT, KIND_SCHEDULE_INSTRUCTION};

        if kind == KIND_AGENT_ROLE_GRANT {
            return Some(DeferredActionAdmission {
                nip_fi: self.deferred_nip_fi(),
                ..Default::default()
            });
        }
        if kind != KIND_SCHEDULE_INSTRUCTION {
            return None;
        }

        // Only schedules need the deferred NIP-OA credential. NIP-FI proof takes
        // precedence when it verified the admitting request's owner.
        let (admitted_owner, nip_oa_auth_tag) = if let Some(owner) = self.token_owner {
            (Some(owner.key.to_bytes()), None)
        } else if let Some(tag) = auth_tag {
            let owner = super::relay_members::extract_nip_oa_owner(
                self.pubkey.as_bytes(),
                Some(tag),
                self.signed_at,
            );
            match owner {
                Some(owner) => (Some(owner.to_bytes()), Some(tag.to_owned())),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        Some(DeferredActionAdmission {
            nip_fi: self.deferred_nip_fi(),
            nip_oa_auth_tag,
            admitted_owner,
        })
    }

    /// Count this read in `buzz_reads_total` by the caller's actor type.
    fn count_read(&self, shape: crate::metrics::ReadShape) {
        crate::metrics::record_read(
            "http",
            crate::metrics::actor_type(self.admitted_agent),
            shape,
        );
    }

    /// Record and count the parsed filters the request reads, with the
    /// same shape a WebSocket REQ or COUNT of these filters gets.
    pub(crate) fn read(&self, filters: &[nostr::Filter]) {
        self.count_read(crate::metrics::ReadShape::of_filters(filters));
        self.slot.read(filters);
    }

    /// Record what an artifact read covered. Only the standard dimensions
    /// of each raw filter are summarized; every other predicate (artifact
    /// or client-defined tags) only narrows the read, so it is dropped
    /// before parsing and cannot cancel the summary. A filter whose standard
    /// dimensions do not parse leaves the line without a summary. An
    /// incremental read is summarized by the query it wraps. Skipped below
    /// WARN, the level a failed or aborted request logs at.
    /// The read is counted once routed, by the tags of the predicates it
    /// selects on (the wrapped query for summary and incremental reads).
    fn read_artifact(&self, raw: &[Value]) {
        const SUMMARIZED: [&str; 9] = [
            "kinds", "authors", "ids", "#h", "#p", "since", "until", "limit", "search",
        ];
        fn predicates(v: &Value) -> &Value {
            match v.get("artifact").and_then(Value::as_str) {
                Some("incremental" | "summary") => v.get("query").unwrap_or(v),
                _ => v,
            }
        }
        self.count_read(crate::metrics::ReadShape::of_raw(
            raw.iter().map(predicates),
        ));
        if !tracing::enabled!(target: crate::access::TARGET, tracing::Level::WARN) {
            return;
        }
        let standard = |v: &Value| -> Value {
            let v = predicates(v);
            let mut kept = serde_json::Map::new();
            if let Some(obj) = v.as_object() {
                for key in SUMMARIZED {
                    if let Some(x) = obj.get(key) {
                        kept.insert(key.to_owned(), x.clone());
                    }
                }
            }
            Value::Object(kept)
        };
        if let Ok(filters) = raw
            .iter()
            .map(|v| serde_json::from_value::<nostr::Filter>(standard(v)))
            .collect::<Result<Vec<_>, _>>()
        {
            self.slot.read(&filters);
        }
    }

    /// Record what the request did.
    pub(crate) fn complete(&self, detail: crate::access::Detail) {
        self.slot.detail(detail);
    }

    /// The shared API rate limit, then the replay guard. A refusal is logged.
    pub(crate) async fn rate_limit_and_replay(
        &mut self,
        state: &AppState,
        tenant: &TenantContext,
    ) -> Result<(), (StatusCode, Json<Value>)> {
        self.slot.gate(
            enforce_http_admission(state, tenant, &self.pubkey).await,
            admission_refusal,
        )?;
        self.replay(state, tenant).await
    }

    /// The replay guard alone, for routes outside the shared rate limit.
    pub(crate) async fn replay(
        &mut self,
        state: &AppState,
        tenant: &TenantContext,
    ) -> Result<(), (StatusCode, Json<Value>)> {
        self.slot
            .gate(
                check_nip98_replay(state, tenant, self.event_id_bytes).await,
                ReplayRejection::auth_result,
            )
            .map_err(Into::into)
    }

    /// The result of an intermediate admission step: logs only a refusal.
    pub(crate) fn check<T, E>(
        &mut self,
        step: Result<T, E>,
        refusal: impl FnOnce(&E) -> AuthResult,
    ) -> Result<T, E> {
        self.slot.gate(step, refusal)
    }

    /// The result of the route's last admission step (relay membership and
    /// ban): logs the request's final auth decision either way.
    pub(crate) fn admit<T, E>(
        &mut self,
        last_step: Result<T, E>,
        refusal: impl FnOnce(&E) -> AuthResult,
    ) -> Result<T, E> {
        let admitted = self.slot.gate(last_step, refusal)?;
        self.slot.finish(AuthResult::Success);
        Ok(admitted)
    }

    /// [`Self::admit`] for the relay membership and ban check. An admitted
    /// caller that proved an agent owner is noted as an agent.
    pub(crate) fn admit_member(
        &mut self,
        membership: Result<Option<nostr::PublicKey>, super::relay_members::MembershipRefusal>,
    ) -> Result<Option<nostr::PublicKey>, super::relay_members::MembershipRefusal> {
        let owner = self.admit(
            membership,
            super::relay_members::MembershipRefusal::auth_result,
        )?;
        self.admitted_agent = Some(owner.is_some());
        Ok(owner)
    }

    /// [`Self::admit_member`] for a route where a channel's named membership
    /// authority may act without being a member: the second value of an `Ok`
    /// membership says the caller is admitted only as that (NIP-MA).
    pub(crate) fn admit_member_or_authority(
        &mut self,
        membership: Result<
            (Option<nostr::PublicKey>, bool),
            super::relay_members::MembershipRefusal,
        >,
    ) -> Result<Option<nostr::PublicKey>, super::relay_members::MembershipRefusal> {
        let authority_only = matches!(membership, Ok((_, true)));
        let owner = self.admit_member(membership.map(|(owner, _)| owner))?;
        self.authority_only = authority_only;
        Ok(owner)
    }
}

pub(crate) async fn enforce_http_admission(
    state: &AppState,
    tenant: &TenantContext,
    pubkey: &nostr::PublicKey,
) -> Result<(), (StatusCode, Json<Value>)> {
    let limit = state.feature_flags.for_community(
        &crate::settings::HUMAN_API_CALLS_PER_MIN,
        tenant.community(),
    );
    match crate::admission::check_principal(
        state.admission_rate_limiter.as_ref(),
        tenant,
        pubkey,
        LimitType::ApiCalls,
        60,
        limit,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(crate::admission::AdmissionError::Exceeded { reset_in_secs }) => {
            metrics::counter!("buzz_admission_rejections_total", "transport" => "http", "reason" => "quota", "bucket" => "api_calls").increment(1);
            Err(api_error(
                StatusCode::TOO_MANY_REQUESTS,
                &format!("rate-limited: quota exceeded; retry in {reset_in_secs}s"),
            ))
        }
        Err(crate::admission::AdmissionError::Unavailable) => {
            metrics::counter!("buzz_admission_rejections_total", "transport" => "http", "reason" => "unavailable", "bucket" => "api_calls").increment(1);
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "rate-limited: shared admission unavailable",
            ))
        }
    }
}

/// Values retained from an already-verified bridge authentication event.
#[derive(Debug)]
pub(crate) struct VerifiedBridgeAuth {
    pub(crate) pubkey: nostr::PublicKey,
    pub(crate) event_id_bytes: [u8; 32],
    pub(crate) signed_created_at: Option<u64>,
}

impl VerifiedBridgeAuth {
    /// The admission proof; the dev-mode `X-Pubkey` zero event ID is unsigned.
    pub(crate) fn proof<X>(&self, extra: X) -> Nip98Proof<X> {
        if self.event_id_bytes == [0; 32] {
            Nip98Proof::unsigned(self.pubkey, extra)
        } else {
            Nip98Proof::new(self.pubkey, extra)
        }
    }
}

type BridgeAuthResult = Result<VerifiedBridgeAuth, (StatusCode, Json<Value>)>;

/// Verify bridge auth: NIP-98 (production) or X-Pubkey (dev mode).
///
/// Returns the authenticated public key, an event ID for replay detection, and
/// the verified signed auth timestamp. For X-Pubkey dev mode, the event ID is
/// a zero hash and the timestamp is absent.
///
/// Most callers use [`make_nip98_closure_for_admission`] (admitted surfaces),
/// [`verify_nip98_exempt_invite_claim`] / [`verify_nip98_exempt_operator`]
/// (explicitly-named exempt paths), or the `pub(crate)` form below for
/// git-settings and other crate-local specialized handlers.
pub(crate) fn verify_bridge_auth(
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    require_auth_token: bool,
) -> BridgeAuthResult {
    verify_bridge_auth_with_options(slot, headers, method, url, body, require_auth_token, false)
}

pub(crate) fn verify_bridge_auth_with_options(
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    require_auth_token: bool,
    require_payload: bool,
) -> BridgeAuthResult {
    check_bridge_proof(
        headers,
        method,
        url,
        body,
        require_auth_token,
        require_payload,
    )
    .map_err(|rejected| {
        slot.attempt(crate::access::AuthMethod::Nip98, rejected.claimed, false);
        slot.finish(crate::access::AuthResult::Failed(rejected.reason));
        api_error(StatusCode::UNAUTHORIZED, &rejected.message)
    })
}

/// [`verify_bridge_auth_with_options`] without the access line, for shadow
/// observation re-checking a proof the request's real admission also checks.
pub(crate) fn bridge_strict_proof(
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    require_payload: bool,
) -> Result<(), ()> {
    check_bridge_proof(headers, method, url, body, true, require_payload)
        .map(drop)
        .map_err(drop)
}

/// Why a bridge proof was rejected: a fixed `reason` code for the access log,
/// the pubkey the proof claimed (unverified), and the client-facing message.
struct BridgeRejection {
    reason: &'static str,
    claimed: Option<nostr::PublicKey>,
    message: String,
}

fn rejected(
    reason: &'static str,
    claimed: Option<nostr::PublicKey>,
    message: impl Into<String>,
) -> BridgeRejection {
    BridgeRejection {
        reason,
        claimed,
        message: message.into(),
    }
}

fn check_bridge_proof(
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    require_auth_token: bool,
    require_payload: bool,
) -> Result<VerifiedBridgeAuth, BridgeRejection> {
    // Try NIP-98 first (Authorization: Nostr <base64>)
    //
    // Cardinality is enforced at the NIP-FI admission boundary
    // (`admit_nip_fi_http`) for Enforce mode. Off-mode passes
    // through legacy first-value behavior per [FI-INV-15].

    if let Some(auth_str) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Nostr "))
    {
        let event_json = {
            use base64::engine::general_purpose::STANDARD as BASE64;
            let bytes = BASE64
                .decode(auth_str)
                .map_err(|_| rejected("invalid_encoding", None, "invalid base64 in Nostr auth"))?;
            String::from_utf8(bytes)
                .map_err(|_| rejected("invalid_encoding", None, "invalid UTF-8 in Nostr auth"))?
        };

        let event: nostr::Event = serde_json::from_str(&event_json)
            .map_err(|_| rejected("invalid_event", None, "invalid NIP-98 event JSON"))?;
        let event_id_bytes = event.id.to_bytes();
        let claimed = Some(event.pubkey);

        if require_payload
            && !event
                .tags
                .iter()
                .any(|tag| tag.kind() == nostr::TagKind::Payload)
        {
            return Err(rejected(
                "missing_payload",
                claimed,
                "NIP-98: missing payload tag",
            ));
        }

        let pubkey =
            buzz_auth::verify_nip98_event(&event_json, url, method, body).map_err(|e| {
                rejected(
                    crate::access::auth_error_code(&e),
                    claimed,
                    format!("NIP-98: {e}"),
                )
            })?;

        return Ok(VerifiedBridgeAuth {
            pubkey,
            event_id_bytes,
            signed_created_at: Some(event.created_at.as_secs()),
        });
    }

    // Dev-mode fallback: X-Pubkey header (only when require_auth_token is false)
    if !require_auth_token {
        if let Some(hex_val) = headers.get("x-pubkey").and_then(|v| v.to_str().ok()) {
            let pubkey = nostr::PublicKey::from_hex(hex_val)
                .map_err(|_| rejected("invalid_x_pubkey", None, "invalid X-Pubkey hex"))?;
            // Zero event ID — no replay detection needed for dev mode
            return Ok(VerifiedBridgeAuth {
                pubkey,
                event_id_bytes: [0u8; 32],
                signed_created_at: None,
            });
        }
    }

    Err(rejected("missing_auth", None, "missing Nostr auth"))
}

// ── NIP-FI Authority boundary ─────────────────────────────────────────────────
//
// The two functions below are the ONLY `pub(crate)` entry points to the raw
// NIP-98 verifier.  All other callers must use one of:
//
//   • `make_nip98_closure_for_admission` — for HTTP surfaces under NIP-FI
//     admission. The closure is passed directly to `admit_nip_fi_http_on_state`
//     and its result is never projected outside a `NipFiAdmission`.
//
//   • `verify_nip98_exempt_invite_claim` / `verify_nip98_exempt_operator` —
//     for the two explicitly NIP-FI-exempt paths that pre-date NIP-FI and must
//     continue to run independently of the NIP-FI state machine.
//
// [FI-TRACE-AUTHORITY-EXEMPT]: grep this tag to audit all exempt call sites.

/// Build a NIP-98 extraction closure suitable for passing directly to
/// [`crate::nip_fi_http::admit_nip_fi_http_on_state`].
///
/// The closure captures all needed parameters by value and, when called,
/// runs the full NIP-98 verification (including optional payload-tag check and
/// X-Pubkey dev-mode fallback) with the same semantics as the private
/// `verify_bridge_auth_with_options`.
///
/// Callers outside `bridge.rs` MUST use this instead of calling the private
/// verifier directly. The pubkey in the closure's result is only accessible
/// through the `NipFiAdmission` produced by `admit_nip_fi_http_on_state` —
/// it cannot be projected without completing the mode-appropriate admission
/// path (pairing and deny-map run only in Enforce).
///
/// [FI-TRACE-AUTHORITY-UNIFORM]
// Response<Body> is intentionally large (axum's design); see nip_fi_http.rs allow blocks.
#[allow(clippy::result_large_err)]
#[allow(clippy::type_complexity)] // The return type IS the admission closure contract; a type alias cannot name impl Trait
pub(crate) fn make_nip98_closure_for_admission(
    slot: AccessSlot,
    headers: HeaderMap,
    method: &'static str,
    url: String,
    body: Option<Vec<u8>>,
    require_auth_token: bool,
    require_payload: bool,
) -> impl FnOnce() -> Result<Nip98Proof<([u8; 32], Option<u64>)>, axum::http::Response<axum::body::Body>>
{
    move || {
        verify_bridge_auth_with_options(
            &slot,
            &headers,
            method,
            &url,
            body.as_deref(),
            require_auth_token,
            require_payload,
        )
        .map(|auth| auth.proof((auth.event_id_bytes, auth.signed_created_at)))
        .map_err(|e| e.into_response())
    }
}

/// NIP-FI-exempt NIP-98 verifier for the invite-claim path.
///
/// Invite claims run before a tenant's NIP-FI config is consulted and are
/// structurally outside the NIP-FI state machine. This function makes the
/// exemption nameable and greppable. [FI-TRACE-AUTHORITY-EXEMPT]
pub(crate) fn verify_nip98_exempt_invite_claim(
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
) -> BridgeAuthResult {
    verify_bridge_auth_with_options(
        slot, headers, method, url, body,
        true, // invite-claim always requires NIP-98; no X-Pubkey dev fallback
        true, // POST bodies must be covered by a payload tag
    )
}

/// NIP-FI-exempt NIP-98 verifier for operator-management endpoints.
///
/// Operator endpoints use a separate auth origin and are structurally outside
/// the per-tenant NIP-FI state machine. [FI-TRACE-AUTHORITY-EXEMPT]
pub(crate) fn verify_nip98_exempt_operator(
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    url: &str,
    body: Option<&[u8]>,
) -> BridgeAuthResult {
    verify_bridge_auth_with_options(
        slot,
        headers,
        method,
        url,
        body,
        true, // operator endpoints always require NIP-98; no X-Pubkey dev fallback
        body.is_some(),
    )
}

/// Check NIP-98 replay and record the event ID atomically. Logs nothing:
/// replay is never the last admission step on its own, so the caller records
/// the request's final decision on its [`AccessSlot`](crate::access::AccessSlot).
///
/// The correctness boundary is the shared, community-scoped Redis seen-set on
/// `AppState`, not process-local memory. Any Redis/guard error fails closed:
/// without the shared `SET NX EX` proof, a stateless worker cannot admit the
/// NIP-98 request safely.
pub(crate) async fn check_nip98_replay(
    state: &AppState,
    tenant: &TenantContext,
    event_id_bytes: [u8; 32],
) -> Result<(), ReplayRejection> {
    check_nip98_replay_with_guard(state.nip98_replay.as_ref(), tenant, event_id_bytes).await
}

/// Why the replay check refused a proof.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplayRejection {
    Replayed,
    Unavailable,
}

impl ReplayRejection {
    /// The access-log result for this refusal.
    pub(crate) fn auth_result(&self) -> crate::access::AuthResult {
        match self {
            Self::Replayed => crate::access::AuthResult::Failed("nip98_replay"),
            Self::Unavailable => {
                crate::access::AuthResult::Denied(crate::access::AuthReason::ReplayCheckUnavailable)
            }
        }
    }
}

impl From<ReplayRejection> for (StatusCode, Json<Value>) {
    fn from(rejection: ReplayRejection) -> Self {
        let message = match rejection {
            ReplayRejection::Replayed => "NIP-98: replay detected",
            ReplayRejection::Unavailable => "NIP-98: replay check unavailable",
        };
        api_error(StatusCode::UNAUTHORIZED, message)
    }
}

impl IntoResponse for ReplayRejection {
    fn into_response(self) -> Response {
        <(StatusCode, Json<Value>)>::from(self).into_response()
    }
}

/// The access-log result for a refusal from [`enforce_http_admission`].
pub(crate) fn admission_refusal(e: &(StatusCode, Json<Value>)) -> crate::access::AuthResult {
    crate::access::AuthResult::Denied(match e.0 {
        StatusCode::TOO_MANY_REQUESTS => crate::access::AuthReason::QuotaExceeded,
        _ => crate::access::AuthReason::AdmissionUnavailable,
    })
}

async fn check_nip98_replay_with_guard(
    replay_guard: &dyn Nip98ReplayGuard,
    tenant: &TenantContext,
    event_id_bytes: [u8; 32],
) -> Result<(), ReplayRejection> {
    // Skip replay detection for dev-mode X-Pubkey auth (zero hash).
    if event_id_bytes == [0u8; 32] {
        return Ok(());
    }

    let event_id = nostr::EventId::from_byte_array(event_id_bytes);
    match replay_guard
        .try_mark(tenant, &event_id, DEFAULT_REPLAY_TTL_SECS)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(ReplayRejection::Replayed),
        Err(e) => {
            tracing::warn!(
                community = %tenant.community(),
                error = %e,
                "NIP-98 replay guard failed; rejecting request fail-closed"
            );
            Err(ReplayRejection::Unavailable)
        }
    }
}

/// Construct the NIP-98 `u`-tag expected URL for a request bound to `tenant`.
///
/// Conformance row 44 obligation: "NIP-98 `u` URL host must match
/// `req.community`." Host comes from the resolved [`TenantContext`] — the
/// same host the row-zero seam already bound from the request `Host` header —
/// and the scheme comes from the deployment's configured relay URL so
/// `ws`/`wss` deployments map to `http`/`https` consistently with how the
/// client signs the URL it is actually hitting.
///
/// Critically, this does NOT use `config_relay_url`'s host. `config.relay_url`
/// is one static string per deployment; under multi-tenant a relay serves many
/// hosts, only one of which would match. Using it as the URL match key would
/// (a) accept a NIP-98 event signed for community A's host when the request
/// arrives at community B's host (host-binding side door — verify_nip98 would
/// pass and the relay would proceed against the wrong tenant's auth context),
/// and (b) reject every legitimate request whose community host isn't the
/// single configured one. Substituting `tenant.host()` closes both directions.
pub(crate) fn nip98_expected_url(
    config_relay_url: &str,
    tenant: &TenantContext,
    path: &str,
) -> String {
    let scheme = if config_relay_url.trim_start().starts_with("wss://") {
        "https"
    } else {
        "http"
    };
    format!("{scheme}://{}{path}", tenant.host())
}

/// Construct the NIP-42 expected `relay` URL for a connection bound to `tenant`.
///
/// NIP-42 (WebSocket AUTH) sibling of [`nip98_expected_url`]. Conformance row 44
/// obligation extends to the WS auth side: the AUTH event's `relay` tag must
/// match the per-tenant host the connection arrived on, not the deployment-wide
/// `config.relay_url`. Same hole the NIP-98 fix closed for HTTP — `config.relay_url`
/// is one static string per deployment, so verifying against it (a) admits an
/// AUTH event signed against community A's host on a connection bound to
/// community B (cross-host token reuse), and (b) rejects every legitimate AUTH
/// whose tenant host isn't the single configured one.
///
/// Scheme is `ws`/`wss` (not `http`/`https`) because the value being matched is
/// the client's connect URL embedded in the signed AUTH event; the helper
/// preserves the deployment's TLS posture from `config_relay_url`'s prefix so
/// `wss://` deployments stay `wss://` and `ws://` dev/test stays `ws://`.
/// Path is empty — clients put the bare WS origin (`ws://host[:port]`) in the
/// `relay` tag, matching how `EventBuilder::auth` accepts a [`nostr::RelayUrl`].
pub(crate) fn nip42_expected_relay_url(config_relay_url: &str, tenant: &TenantContext) -> String {
    let scheme = if config_relay_url.trim_start().starts_with("wss://") {
        "wss"
    } else {
        "ws"
    };
    format!("{scheme}://{}", tenant.host())
}

/// Extract a channel UUID from a single filter's `#h` tag.
fn extract_channel_from_filter(filter: &nostr::Filter) -> Option<uuid::Uuid> {
    let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
    filter.generic_tags.get(&h_tag).and_then(|vs| {
        if vs.len() == 1 {
            vs.iter().next()?.parse::<uuid::Uuid>().ok()
        } else {
            None
        }
    })
}

//
// The CLI injects extension fields (before_id, depth_limit, feed_types) into
// Nostr filter JSON. nostr::Filter silently drops unknown fields during
// deserialization, so we extract them from the raw JSON Value first.

const BRIDGE_FEED_MAX_LIMIT: u32 = 100;
const BRIDGE_THREAD_MAX_LIMIT: u32 = 500;

/// The `before_id` extension field, with "present but malformed" kept distinct
/// from "absent": NIP-CW's cursor grammar says a malformed value MUST reject
/// the request, never silently demote it to a half cursor or a head request.
enum BeforeId {
    Absent,
    Valid(Vec<u8>),
    Malformed,
}

fn extract_before_id(raw: &Value) -> BeforeId {
    let Some(value) = raw.get("before_id") else {
        return BeforeId::Absent;
    };
    match value
        .as_str()
        .filter(|hex_str| hex_str.len() == 64)
        .and_then(|hex_str| hex::decode(hex_str).ok())
    {
        Some(id) => BeforeId::Valid(id),
        None => BeforeId::Malformed,
    }
}

/// The `consistency` extension field: a read-your-writes opt-in. A
/// write-influencing read (a canvas save's head precondition or its post-write
/// ancestry verification) sets `"consistency": "strong"` so the relay serves it
/// from the writer pool, never a replica that may lag behind the caller's own
/// just-accepted write. Absent = the default routed path (replica-eligible when
/// `BUZZ_REPLICA_READ_MAX_AGE_MS` is set).
///
/// This only ever forces the *writer*, which is always the sound direction (a
/// replica can be stale, the writer never is), so it cannot be abused to skip
/// data — there is deliberately no inverse "force replica" value. Any value
/// other than the single accepted `"strong"` is rejected, so a typo fails loud
/// rather than silently degrading to routed.
enum Consistency {
    /// Absent: route normally (replica-eligible under the read budget).
    Default,
    /// `"strong"`: pin this filter's read to the writer pool.
    Strong,
    /// Present but not `"strong"`: reject the request.
    Malformed,
}

/// Whether a strong query reads the caller's member half fresh before it
/// answers, instead of taking the cached one (the cached open half is kept):
///
/// - a strong read that needs named-only channels, or names a channel outside
///   the cached implicit set, because the cache cannot answer for that name;
/// - a strong filter that lists kind:39000 with no channel named, whose grants
///   (NIP-MA, [`buzz_db::channel_members::ChannelSet::metadata_grants`]) come
///   with that half and may predate a channel created on another pod.
///
/// A strong metadata filter that names only channels the cache holds (a listed
/// open channel, say) is answered by it, and any other filter that asks for
/// strong consistency never triggers the reload: it is a serial writer read.
fn strong_read_needs_member_refresh(
    raw_filters: &[Value],
    filters: &[nostr::Filter],
    implicit: &[uuid::Uuid],
) -> bool {
    let strong = |raw: &Value| matches!(extract_consistency(raw), Consistency::Strong);
    (raw_filters.iter().any(strong)
        && crate::handlers::system_channels::filters_need_named_only_channels(filters, implicit))
        || raw_filters.iter().zip(filters).any(|(raw, filter)| {
            strong(raw)
                && crate::handlers::req::filter_reads_group_metadata(filter)
                && crate::handlers::system_channels::named_channels(filter)
                    .next()
                    .is_none()
        })
}

fn extract_consistency(raw: &Value) -> Consistency {
    let Some(value) = raw.get("consistency") else {
        return Consistency::Default;
    };
    match value.as_str() {
        Some("strong") => Consistency::Strong,
        _ => Consistency::Malformed,
    }
}

/// Before a strong read of a channel's member list (kind:39002) is answered,
/// compare the relay's own list with `channel_members` for every channel the
/// filter names
/// ([`crate::handlers::side_effects::stale_member_lists`], one batched read for
/// all of them) and re-sign, with the refresh the outbox worker retries, each
/// list that no longer says what the table does. The fact itself is the signal,
/// not any queued item: a membership write of any kind leaves the table ahead
/// of the list, whether or not it queued a retry, or its retries ran out. A
/// failed comparison or refresh fails the whole read: it never serves a roster
/// that is out of step, a base a client would build its next list from. A
/// channel whose roster is an authority's own lists (an authority, handoff or
/// upgrade list) is left alone, and other reads are unchanged.
///
/// There is no cap on the channels a filter names: the comparison is batched,
/// and what bounds it is the relay's own request limits, the aggregate
/// `#h` budget (`MAX_EXPLICIT_CHANNEL_VALUES`, 2048, checked before this is
/// reached) and, for the `#d` values of a group-state filter, the request body
/// bound (1 MiB) and the ten filters of a request. Only the lists that differ
/// are re-signed.
async fn refresh_stale_member_lists(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    filter: &nostr::Filter,
) -> Result<(), (StatusCode, Json<Value>)> {
    if !filter
        .kinds
        .as_ref()
        .is_some_and(|kinds| kinds.contains(&nostr::Kind::Custom(39002)))
    {
        return Ok(());
    }
    let unavailable = |error: &dyn std::fmt::Display| {
        tracing::warn!(%error, "strong member list read: roster check or refresh failed");
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "the channel's member list could not be refreshed; retry",
        )
    };
    let channels: Vec<uuid::Uuid> = crate::handlers::system_channels::named_channels(filter)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    if channels.is_empty() {
        return Ok(());
    }
    let stale = crate::handlers::side_effects::stale_member_lists(tenant, state, &channels)
        .await
        .map_err(|e| unavailable(&e))?;
    for channel in stale {
        crate::handlers::side_effects::refresh_group_discovery_events(tenant, state, channel)
            .await
            .map_err(|e| unavailable(&e))?;
    }
    Ok(())
}

/// Which pool a catchall filter's read is dispatched to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadRoute {
    /// The default replica-eligible path (`query_events_routed`).
    Routed,
    /// The writer pool (`query_events`), pinned by `"consistency": "strong"`.
    Writer,
}

/// Resolve the pool a filter reads from, folding the `consistency` extension
/// into a routing direction. `"strong"` pins the writer; absent routes
/// normally; any other value is a client error (`Err`), rejected before any DB
/// work. This is the single seam that maps client-carried intent to a pool, so
/// a refactor that drops the field flips the mapping this function returns and
/// its tests fail.
fn resolve_read_route(raw: &Value) -> Result<ReadRoute, ()> {
    match extract_consistency(raw) {
        Consistency::Default => Ok(ReadRoute::Routed),
        Consistency::Strong => Ok(ReadRoute::Writer),
        Consistency::Malformed => Err(()),
    }
}

fn extract_buzz_channel(raw: &Value) -> Option<&str> {
    raw.get("#buzz-channel")
        .and_then(Value::as_array)
        .filter(|values| values.len() == 1)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
}

/// True when the raw filter opts into a bridge extension flag (`top_level`,
/// `include_summaries`, `include_aux`). Absent or non-boolean = false.
fn extension_flag(raw: &Value, key: &str) -> bool {
    raw.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn extract_depth_limit(raw: &Value) -> Option<u32> {
    raw.get("depth_limit")?
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
}

/// Extract a thread pagination cursor from the raw filter JSON.
///
/// The desktop pages `get_thread_replies` forward with a keyset cursor derived
/// transparently from the last reply it has already loaded — no server-issued
/// token. The cursor is a composite of that reply's `created_at` (Unix seconds,
/// field `thread_cursor`/`threadCursor`) and its hex event id (field
/// `thread_cursor_id`/`threadCursorId`). The event id is the tiebreak that lets
/// pagination cross replies sharing the same `created_at` second — without it,
/// a timestamp-only cursor silently drops every tied reply past the page limit
/// (the exact "missed messages" bug this work exists to fix).
///
/// Wire → DB encoding: 8-byte big-endian i64 seconds, followed by the raw
/// event-id bytes when present. `get_thread_replies` decodes this layout back
/// into its `(timestamp, event_id)` keyset. A bare timestamp (no id) is still
/// accepted and paginates on time alone (unsafe across same-second ties).
fn extract_thread_cursor(raw: &Value) -> Option<Vec<u8>> {
    let secs = raw
        .get("thread_cursor")
        .or_else(|| raw.get("threadCursor"))?
        .as_i64()?;
    let mut bytes = secs.to_be_bytes().to_vec();

    if let Some(id_hex) = raw
        .get("thread_cursor_id")
        .or_else(|| raw.get("threadCursorId"))
        .and_then(Value::as_str)
    {
        if let Ok(id_bytes) = hex::decode(id_hex) {
            bytes.extend_from_slice(&id_bytes);
        }
    }

    Some(bytes)
}

fn extract_feed_types(raw: &Value) -> Option<Vec<String>> {
    let arr = raw.get("feed_types")?.as_array()?;
    let types: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    if types.is_empty() {
        None
    } else {
        Some(types)
    }
}

fn extract_search_mode(raw: &Value) -> buzz_search::SearchMode {
    match raw
        .get("search_mode")
        .or_else(|| raw.get("searchMode"))
        .and_then(Value::as_str)
    {
        Some("prefix") => buzz_search::SearchMode::Prefix,
        _ => buzz_search::SearchMode::FullText,
    }
}

/// Bridge-only `search_sort` extension, advertised as `buzz-search-sort`.
/// Absent or unrecognized values keep relevance order.
fn extract_search_sort(raw: &Value) -> buzz_search::SearchSort {
    match raw.get("search_sort").and_then(Value::as_str) {
        Some("newest") => buzz_search::SearchSort::Newest,
        _ => buzz_search::SearchSort::Relevance,
    }
}

/// Bridge-only `search_has` extension, advertised as `buzz-search-has` when
/// OpenSearch with mapping v6+ is serving: keeps messages carrying every
/// listed content or attachment facet (ANDed). Unknown values are refused with
/// `400 Bad Request` rather than silently ignored.
fn extract_search_has(raw: &Value) -> Result<Vec<buzz_search::SearchHas>, &'static str> {
    let items = match raw.get("search_has") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("search_has must be an array of strings"),
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let facet = match item.as_str() {
            Some("link") => buzz_search::SearchHas::Link,
            Some("media") => buzz_search::SearchHas::Media,
            Some("image") => buzz_search::SearchHas::Image,
            Some("video") => buzz_search::SearchHas::Video,
            Some("file") => buzz_search::SearchHas::File,
            Some("code") => buzz_search::SearchHas::Code,
            _ => {
                return Err(
                    "search_has values must be \"link\", \"media\", \"image\", \"video\", \"file\", or \"code\"",
                );
            }
        };
        if !out.contains(&facet) {
            out.push(facet);
        }
    }
    Ok(out)
}

/// Bridge-only `search_from` extension, advertised as `buzz-search-from`:
/// `"people"` keeps messages people wrote, `"agents"` messages agents wrote.
/// It is refused when unknown or on a filter without search text (or
/// `search_has`), which would otherwise drop it, so a client never gets
/// unfiltered results it asked to filter.
fn extract_search_from(
    raw: &Value,
    filter: &nostr::Filter,
) -> Result<Option<buzz_search::AuthorKind>, &'static str> {
    let kind = match raw.get("search_from") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(value)) if value == "people" => buzz_search::AuthorKind::Person,
        Some(Value::String(value)) if value == "agents" => buzz_search::AuthorKind::Agent,
        Some(_) => return Err("search_from must be \"people\" or \"agents\""),
    };
    let has_facets = extract_search_has(raw).is_ok_and(|facets| !facets.is_empty());
    if filter.search.as_deref().is_none_or(str::is_empty) && !has_facets {
        return Err("search_from needs search text");
    }
    Ok(Some(kind))
}

fn extract_search_page(raw: &Value) -> u32 {
    raw.get("page")
        .or_else(|| raw.get("search_page"))
        .or_else(|| raw.get("searchPage"))
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(1)
}

/// Compute the SQL `OFFSET` for a raw `page` extension on a non-search general
/// query, or `None` if paging shouldn't apply.
///
/// `page` is 1-based: page 1 → offset 0 (no change), page N → `(N-1) * limit`.
/// Returns `None` when `page` is absent or ≤ 1 (so unrelated general queries
/// keep their default offset) and when `limit` is missing (can't size a page).
/// This mirrors the FTS path's `page`/`per_page` for the non-search directory
/// listing (empty-query kind:0), whose deterministic `created_at DESC, id ASC`
/// ordering in `query_events` makes offset paging stable.
fn extract_page_offset(raw: &Value, limit: Option<i64>) -> Option<i64> {
    let page = raw
        .get("page")
        .and_then(Value::as_u64)
        .and_then(|value| i64::try_from(value).ok())
        .filter(|value| *value > 1)?;
    let per_page = limit.filter(|l| *l > 0)?;
    page.checked_sub(1)?.checked_mul(per_page)
}

/// Default and maximum row budget for a channel-window request. The budget
/// counts row events only; summary/bounds overlays and the aux closure never
/// consume it (docs/bridge-channel-window.md).
const BRIDGE_WINDOW_DEFAULT_LIMIT: u32 = 50;
const BRIDGE_WINDOW_MAX_LIMIT: u32 = 200;

/// Aux closure kinds: reactions, deletions (NIP-09 + NIP-29), edits.
const WINDOW_AUX_KINDS: [u32; 4] = [
    buzz_core::kind::KIND_DELETION,
    buzz_core::kind::KIND_REACTION,
    buzz_core::kind::KIND_NIP29_DELETE_EVENT,
    buzz_core::kind::KIND_STREAM_MESSAGE_EDIT,
];

/// Page size for the aux-closure lookup. Matches the DB clamp
/// (`buzz_db::DEFAULT_MAX_PAGE_LIMIT`) so each page is one full query.
const AUX_PAGE_LIMIT: i64 = buzz_db::DEFAULT_MAX_PAGE_LIMIT;
/// Upper bound on pages drained per lookup: 64k aux events referencing one page
/// of rows is far past any real thread; past it we log and stop rather than
/// loop forever against a pathological write pattern.
const AUX_MAX_PAGES: usize = 64;

/// How far before the oldest retained window row the aux lookup still looks.
/// Ingest rejects any event more than 900 s from the relay clock
/// (`MAX_TIMESTAMP_DRIFT_SECS` in `handlers/ingest.rs`), so an aux event can
/// predate its target by at most ~30 min; a day covers that with room for
/// data that reached the store another way. The bound lets the `#e` GIN
/// probes prune older `events` partitions instead of scanning the
/// community's whole history.
const WINDOW_AUX_SINCE_MARGIN_SECS: i64 = 24 * 60 * 60;

/// Lower `created_at` bound for window aux lookups: the oldest aux target
/// (Unix seconds) minus [`WINDOW_AUX_SINCE_MARGIN_SECS`]. Every aux event
/// really happened after the row it chains back to, so its timestamp is at
/// most twice the ingest drift before that row's. The same bound covers the
/// NIP-CW thread window's second hop (deletions of aux events).
/// `None` when there are no targets (no lookup runs).
fn window_aux_since(
    target_created_at: impl IntoIterator<Item = i64>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let oldest = target_created_at.into_iter().min()?;
    let since = oldest.saturating_sub(WINDOW_AUX_SINCE_MARGIN_SECS).max(0);
    chrono::DateTime::from_timestamp(since, 0)
}

/// Unix seconds of a stored event, for [`window_aux_since`].
fn stored_event_secs(event: &buzz_core::StoredEvent) -> i64 {
    i64::try_from(event.event.created_at.as_secs()).unwrap_or(i64::MAX)
}

/// The aux closure of a channel window or legacy thread page: live events of
/// [`WINDOW_AUX_KINDS`] that tag `target_ids`.
///
/// There is no second lookup for deletions of those aux events. A stored
/// deletion soft-deletes its target in the same transaction
/// (`Db::insert_deletion_event`), so a deleted aux event is not returned here,
/// and one that is returned has no deletion to report.
fn build_aux_query(
    community: buzz_core::CommunityId,
    target_ids: Vec<String>,
) -> buzz_db::EventQuery {
    let mut query = buzz_db::EventQuery::for_community(community);
    query.kinds = Some(WINDOW_AUX_KINDS.iter().map(|kind| *kind as i32).collect());
    query.e_tags = Some(target_ids);
    query
}

/// Where an aux lookup reads from: the window path pins the request's proved
/// read session; the thread path takes the routed display-read fast path.
enum AuxReader<'a> {
    Session(&'a mut buzz_db::ReadSession),
    Routed(&'a buzz_db::Db, &'static str),
    #[cfg(test)]
    Fake(&'a mut (dyn FnMut(&buzz_db::EventQuery) -> Vec<buzz_core::StoredEvent> + Send)),
}

impl AuxReader<'_> {
    async fn fetch(
        &mut self,
        query: &buzz_db::EventQuery,
    ) -> buzz_db::Result<Vec<buzz_core::StoredEvent>> {
        match self {
            AuxReader::Session(session) => session.query_events(query).await,
            AuxReader::Routed(db, path) => db.query_events_routed(query.scope(), path, query).await,
            #[cfg(test)]
            AuxReader::Fake(fetch) => Ok(fetch(query)),
        }
    }
}

/// Drain every event matching `query`, walking the `(created_at, id)` keyset
/// cursor `query_events` already orders by until a short page. An aux lookup
/// over a reaction-heavy page can exceed a single page clamp, and because
/// results are newest-first a one-shot query silently drops the *oldest*
/// edits and deletions — rendering original or deleted content, not merely
/// losing decoration.
async fn query_all_pages(
    mut query: buzz_db::EventQuery,
    page_limit: i64,
    reader: &mut AuxReader<'_>,
) -> buzz_db::Result<Vec<buzz_core::StoredEvent>> {
    query.limit = Some(page_limit);
    let mut events = Vec::new();
    for _ in 0..AUX_MAX_PAGES {
        let page = reader.fetch(&query).await?;
        let next = if page.len() as i64 >= page_limit {
            page.last().map(|se| (se.event.created_at, se.event.id))
        } else {
            None
        };
        events.extend(page);
        let Some((created_at, id)) = next else {
            return Ok(events);
        };
        query.until = chrono::DateTime::from_timestamp(created_at.as_secs() as i64, 0);
        query.before_id = Some(id.to_bytes().to_vec());
    }
    tracing::warn!(
        pages = AUX_MAX_PAGES,
        events = events.len(),
        "aux closure lookup exceeded page cap; returning truncated closure"
    );
    Ok(events)
}

/// Serve one `top_level: true` channel-window filter on the bridge `/query`
/// path (docs/bridge-channel-window.md). Appends, in order: row events, the
/// aux closure (`include_aux`), `39005` thread-summary overlays
/// (`include_summaries`), and exactly one `39006` window-bounds overlay.
///
/// Validation errors (missing `#h`, half a cursor) are deterministic client
/// mistakes and return `400`; an inaccessible channel is an access-scope skip
/// that still emits nothing, matching every other read path here.
async fn handle_channel_window_filter(
    state: &AppState,
    tenant: &buzz_core::TenantContext,
    raw: &Value,
    filter: &nostr::Filter,
    accessible_channels: &[uuid::Uuid],
    reader_pubkey_bytes: &[u8],
    events: &mut Vec<Value>,
) -> Result<(), (StatusCode, Json<Value>)> {
    use buzz_core::kind::{KIND_THREAD_SUMMARY, KIND_WINDOW_BOUNDS};

    let Some(ch_id) = extract_channel_from_filter(filter) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "top_level requires exactly one #h channel",
        ));
    };
    if !accessible_channels.contains(&ch_id) {
        return Ok(());
    }

    // Composite request cursor: `until` + `before_id`, both or neither. The
    // window path has no timestamp-only fallback — that ambiguity is the
    // dense-second dup/loss bug this surface exists to kill. A malformed
    // `before_id` is likewise rejected outright (NIP-CW cursor grammar),
    // never demoted to a half cursor or a head request.
    let before_id = match extract_before_id(raw) {
        BeforeId::Malformed => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "top_level: before_id must be a 64-hex event id",
            ));
        }
        BeforeId::Valid(id) => Some(id),
        BeforeId::Absent => None,
    };
    let cursor = match (filter.until, before_id) {
        (Some(ts), Some(id)) => {
            let ts = chrono::DateTime::from_timestamp(ts.as_secs() as i64, 0).ok_or_else(|| {
                api_error(StatusCode::BAD_REQUEST, "top_level: until is out of range")
            })?;
            Some((ts, id))
        }
        (None, None) => None,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "top_level cursor requires both until and before_id, or neither",
            ));
        }
    };

    let limit = buzz_core::filter::clamp_limit(
        filter.limit,
        BRIDGE_WINDOW_DEFAULT_LIMIT,
        BRIDGE_WINDOW_MAX_LIMIT,
    )
    .max(1);
    let kind_filter: Option<Vec<u32>> = filter
        .kinds
        .as_ref()
        .map(|ks| ks.iter().map(|k| k.as_u16() as u32).collect());

    let (window, mut session) = state
        .db
        .get_channel_window_with_session(
            Scope::Channel(tenant.community(), ch_id),
            limit,
            cursor.clone(),
            kind_filter.as_deref(),
        )
        .await
        .map_err(|e| db_read_error("channel window error", &e))?;

    // 1. Rows, in keyset order.
    let mut row_ids_hex = Vec::with_capacity(window.rows.len());
    for row in &window.rows {
        row_ids_hex.push(row.stored_event.event.id.to_hex());
        let v = serde_json::to_value(&row.stored_event.event)
            .map_err(|e| internal_error(&format!("window row serialize: {e}")))?;
        events.push(v);
    }

    // 2. Aux closure: reactions/deletions/edits targeting retained rows.
    //    One round trip for the client instead of an #e fan-out. Runs in the
    //    SAME request transaction that served the window: when the page came
    //    from a proved replica session, the heartbeat observation anchored a
    //    REPEATABLE READ snapshot, so the aux lookup sees exactly the state
    //    the proof covered — another pooled session (or even another
    //    autocommit statement) could sit at a different replay position.
    if extension_flag(raw, "include_aux") && !row_ids_hex.is_empty() {
        let mut aux_query = build_aux_query(tenant.community(), row_ids_hex);
        aux_query.since = window_aux_since(
            window
                .rows
                .iter()
                .map(|row| stored_event_secs(&row.stored_event)),
        );
        let aux_events = query_all_pages(
            aux_query,
            AUX_PAGE_LIMIT,
            &mut AuxReader::Session(&mut session),
        )
        .await
        .map_err(|e| db_read_error("window aux error", &e))?;
        for se in aux_events {
            // Deletions can be stored channel-less; access-check instead
            // of channel-constraining so they aren't silently dropped.
            if !event_in_accessible_channel(&se, accessible_channels)
                || !crate::handlers::req::event_visible_to_reader(&se.event, reader_pubkey_bytes)
            {
                continue;
            }
            let v = serde_json::to_value(&se.event)
                .map_err(|e| internal_error(&format!("window aux serialize: {e}")))?;
            events.push(v);
        }
    }

    let sign_overlay = |kind: u32, tags: Vec<nostr::Tag>, content: String| {
        nostr::EventBuilder::new(nostr::Kind::Custom(kind as u16), content)
            .tags(tags)
            .sign_with_keys(&state.relay_keypair)
            .map_err(|e| internal_error(&format!("window overlay sign: {e}")))
    };
    let parse_tag = |parts: [&str; 2]| {
        nostr::Tag::parse(parts).map_err(|e| internal_error(&format!("window overlay tag: {e}")))
    };
    let ch_hex = ch_id.to_string();

    // 3. Thread-summary overlays: one relay-signed 39005 per row with replies.
    if extension_flag(raw, "include_summaries") {
        for row in &window.rows {
            let Some(summary) = &row.thread_summary else {
                continue;
            };
            let root_hex = row.stored_event.event.id.to_hex();
            let content = serde_json::json!({
                "reply_count": summary.reply_count,
                "descendant_count": summary.descendant_count,
                "last_reply_at": summary.last_reply_at.map(|t| t.timestamp()),
                "participants": summary.participants.iter().map(hex::encode).collect::<Vec<_>>(),
            });
            let tags = vec![
                parse_tag(["e", &root_hex])?,
                parse_tag(["d", &root_hex])?,
                parse_tag(["h", &ch_hex])?,
            ];
            let overlay = sign_overlay(KIND_THREAD_SUMMARY, tags, content.to_string())?;
            let v = serde_json::to_value(&overlay)
                .map_err(|e| internal_error(&format!("window overlay serialize: {e}")))?;
            events.push(v);
        }
    }

    // 4. Window bounds: exactly one 39006 per window response — the only
    //    authority on exhaustion. `rows < limit` proves nothing on an
    //    exact-multiple final page.
    let cursor_suffix = match &cursor {
        Some((ts, id)) => format!("{}:{}", ts.timestamp(), hex::encode(id)),
        None => "head".to_owned(),
    };
    let d_val = format!("{ch_hex}:{cursor_suffix}");
    let content = serde_json::json!({
        "has_more": window.has_more,
        "next_cursor": window.next_cursor.as_ref().map(|(ts, id)| serde_json::json!({
            "created_at": ts.timestamp(),
            "id": hex::encode(id),
        })),
    });
    let tags = vec![parse_tag(["d", &d_val])?, parse_tag(["h", &ch_hex])?];
    let overlay = sign_overlay(KIND_WINDOW_BOUNDS, tags, content.to_string())?;
    let v = serde_json::to_value(&overlay)
        .map_err(|e| internal_error(&format!("window overlay serialize: {e}")))?;
    events.push(v);

    Ok(())
}

fn event_in_accessible_channel(se: &buzz_core::StoredEvent, accessible: &[uuid::Uuid]) -> bool {
    match se.channel_id {
        Some(ch_id) => accessible.contains(&ch_id),
        None => true,
    }
}

/// Whether `se` is a row the query's SQL admitted from a channel outside its
/// scope (`admitted` is the query's [`buzz_db::EventQuery::outside_scope`]): a
/// private authority channel's kind:39000, an authority-signed member list, or a
/// membership request or decision, that the reader may read without reading the
/// channel. The SQL already decided who
/// may read the row, so this needs no database access; every other row keeps
/// the channel post-filter. Mirrors the check in `handlers/req.rs`.
fn outside_scope_admits(se: &buzz_core::StoredEvent, admitted: buzz_db::OutsideScope) -> bool {
    admitted.admits(u32::from(se.event.kind.as_u16()))
}

/// The fixed code logged for a rejected `/events` write: the NIP-01 prefix
/// that leads the rejection message (`invalid`, `blocked`, ...), never the
/// text after it, which can quote event-controlled tag values.
fn reject_code(msg: &str) -> &'static str {
    const PREFIXES: [&str; 8] = [
        "invalid",
        "blocked",
        "restricted",
        "duplicate",
        "pow",
        "rate-limited",
        "auth-required",
        "error",
    ];
    let prefix = msg.split([':', ' ']).next().unwrap_or_default();
    PREFIXES
        .into_iter()
        .find(|p| *p == prefix)
        .unwrap_or("rejected")
}

/// Submit a signed Nostr event via HTTP bridge (NIP-98 auth).
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub async fn submit_event(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    event_type: Option<axum::Extension<crate::metrics::EventMetricType>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, axum::response::Response> {
    use axum::response::IntoResponse as _;
    // Row zero: bind this HTTP request to its community from the request host
    // before any tenant-scoped write, identical to the WS door in `router.rs`.
    // Unmapped host or lookup failure fails closed with a generic 404 — never a
    // default tenant, never echoing the host.
    let tenant = crate::nip_fi_shadow::bind_tenant(&state, &headers)
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
            .into_response()
        })?;

    let url = nip98_expected_url(&state.config.relay_url, &tenant, "/events");
    // In NIP-FI enforce/deny-protected mode, a real NIP-98 event is mandatory —
    // the X-Pubkey dev-mode fallback must never satisfy the pairing requirement.
    // [NIP-FI.md:594-607, FI-TRACE-HTTP-INGRESS]
    let nip_fi_active = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .restricts();
    // POST /events carries an authorization-relevant body (the event determines
    // resource, effect, and state change), so a payload tag is required in
    // NIP-FI enforce mode. [NIP-FI.md:619-637]
    let nip_fi_enforce = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .enforces();

    // NIP-FI admission: NIP-98 extraction runs inside the closure, followed by
    // assertion verify → pair → deny-map in fixed order. The proven pubkey is
    // only available through the returned NipFiAdmission. [FI-TRACE-AUTHORITY-UNIFORM]
    let proof = crate::nip_fi_shadow::EnforcedProof::new(&state, &headers, "bridge");
    crate::nip_fi_shadow::observe_strict_proof(&state, &headers, "bridge", || {
        bridge_strict_proof(&headers, "POST", &url, Some(&body), true)
    })
    .await;
    let admission = admit_nip_fi_http_on_state(&state, &headers, &slot, || {
        proof
            .record(verify_bridge_auth_with_options(
                &slot,
                &headers,
                "POST",
                &url,
                Some(&body),
                state.config.require_auth_token || nip_fi_active,
                nip_fi_enforce,
            ))
            .map(|auth| auth.proof((auth.event_id_bytes, auth.signed_created_at)))
            .map_err(|e| e.into_response())
    })
    .await?;
    let mut caller = ProvenCaller::new(admission, &slot, &tenant);

    // Everything after auth — admission, replay, membership, parse, ingest —
    // runs inside the helper; the caller's access line is the request's one
    // line, covering every outcome including a refused login.
    let outcome = submit_event_authed(
        &state,
        &tenant,
        &headers,
        &body,
        &mut caller,
        event_type.as_ref().map(|extension| &extension.0),
    )
    .await;
    caller.complete(outcome.fields());
    Ok(outcome.into_response().into_response())
}

/// Log-context outcome for a single [`submit_event`] call.
///
/// Carries enough structured data for the terminal attribution log while also
/// holding the HTTP response so the thin wrapper can return it unchanged.
enum SubmitOutcome {
    /// Ingest pipeline ran and returned a result (accepted or not).
    Ok {
        accepted: bool,
        kind: u32,
        event_id: String,
        response: Json<Value>,
    },
    /// JSON parse failure before ingest — log category/line/column, not msg.
    ParseFail {
        category: &'static str,
        line: usize,
        column: usize,
        response: (StatusCode, Json<Value>),
    },
    /// IngestError::Rejected or IngestError::CanvasConflict — log kind + truncated reason.
    ///
    /// Generic rejections yield HTTP 400; canvas CAS conflicts yield HTTP 409.
    /// The logged `status` reflects the actual response status carried in `response`.
    Rejected {
        kind: u32,
        reason: &'static str,
        response: (StatusCode, Json<Value>),
    },
    /// Any other error (admission, replay, membership, auth, internal) —
    /// only the HTTP status is logged; the response body is returned as-is.
    Err { response: Response },
}

impl SubmitOutcome {
    /// What the request's access line records about this outcome.
    fn fields(&self) -> crate::access::Detail {
        use crate::access::Detail;
        match self {
            SubmitOutcome::Ok {
                accepted,
                kind,
                event_id,
                ..
            } => Detail {
                accepted: Some(*accepted),
                kind: Some(*kind),
                event_id: Some(event_id.clone()),
                ..Detail::default()
            },
            SubmitOutcome::ParseFail {
                category,
                line,
                column,
                ..
            } => Detail {
                accepted: Some(false),
                category: Some(category),
                line: Some(*line),
                column: Some(*column),
                ..Detail::default()
            },
            SubmitOutcome::Rejected { kind, reason, .. } => Detail {
                accepted: Some(false),
                kind: Some(*kind),
                reject_reason: Some(reason),
                ..Detail::default()
            },
            SubmitOutcome::Err { .. } => Detail {
                accepted: Some(false),
                ..Detail::default()
            },
        }
    }

    #[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
    fn into_response(self) -> Result<Json<Value>, Response> {
        match self {
            SubmitOutcome::Ok { response, .. } => Ok(response),
            SubmitOutcome::ParseFail { response, .. } => Err(response.into_response()),
            SubmitOutcome::Rejected { response, .. } => Err(response.into_response()),
            SubmitOutcome::Err { response, .. } => Err(response),
        }
    }
}

/// Post-auth execution for [`submit_event`]: admission, replay, membership,
/// parse, and ingest.  Returns a [`SubmitOutcome`] that carries both the log
/// fields and the HTTP response so the thin wrapper can emit exactly one
/// terminal attribution line covering every outcome.
#[allow(clippy::too_many_arguments)]
async fn submit_event_authed(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    headers: &HeaderMap,
    body: &[u8],
    caller: &mut ProvenCaller,
    event_type: Option<&crate::metrics::EventMetricType>,
) -> SubmitOutcome {
    // Admission and replay checks fire before body parse — a 429 or replay
    // reject on a malformed body must still be attributed.
    if let Err(e) = caller.rate_limit_and_replay(state, tenant).await {
        return SubmitOutcome::Err {
            response: e.into_response(),
        };
    }
    let (pubkey, signed_auth_created_at, token_owner) =
        (caller.pubkey, caller.signed_at, caller.token_owner);
    let pubkey_bytes = pubkey.to_bytes().to_vec();

    let event: nostr::Event = match serde_json::from_slice(body) {
        Ok(ev) => ev,
        Err(e) => {
            if let Some(event_type) = event_type {
                event_type.invalid();
            }
            // Never log `e`'s Display string: serde_json embeds the offending
            // input verbatim in its error message, so a malformed field of
            // arbitrary size (the router allows 1 MiB bodies) would otherwise
            // reflect attacker-controlled text into a log line at full size.
            // `category`/`line`/`column` are bounded, structured, and still
            // enough to tell "which parse failure" apart at a glance.
            crate::handlers::ingest::reject_with_transport("http", "invalid");
            return SubmitOutcome::ParseFail {
                category: match e.classify() {
                    serde_json::error::Category::Io => "io",
                    serde_json::error::Category::Syntax => "syntax",
                    serde_json::error::Category::Data => "data",
                    serde_json::error::Category::Eof => "eof",
                },
                line: e.line(),
                column: e.column(),
                response: api_error(StatusCode::BAD_REQUEST, &format!("invalid event JSON: {e}")),
            };
        }
    };

    let kind_u32 = buzz_core::kind::event_kind_u32(&event);
    if let Some(event_type) = event_type {
        event_type.parsed(kind_u32);
    }
    let is_typing = kind_u32 == buzz_core::kind::KIND_TYPING_INDICATOR;

    // Enforce relay membership (with plain NIP-OA fallback via x-auth-tag header).
    let auth_tag = super::relay_members::extract_auth_tag_header(headers);
    let membership = super::relay_members::enforce_relay_membership_or_authority(
        state,
        tenant,
        &pubkey_bytes,
        auth_tag,
        signed_auth_created_at,
        token_owner,
    )
    .await;
    // A key that is no member but is a channel's named membership authority is
    // admitted for that channel's authority events only (NIP-MA).
    if let Err(e) = caller.admit_member_or_authority(membership) {
        return SubmitOutcome::Err {
            response: e.into_response(),
        };
    }
    let authority_only = caller.authority_only;

    if let Err(message) = crate::admission::migration::validate_kind(&event) {
        return SubmitOutcome::Err {
            response: api_error(StatusCode::BAD_REQUEST, message).into_response(),
        };
    }

    let auth = IngestAuth::Http {
        pubkey,
        scopes: if authority_only {
            super::relay_members::authority_only_scopes()
        } else {
            buzz_auth::Scope::all_known() // Pure Nostr: full scopes, channel access via membership
        },
        auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
        issuer: caller.issuer,
    };
    if authority_only
        && (is_typing
            || kind_u32 == buzz_core::kind::KIND_AGENT_OBSERVER_FRAME
            || !crate::handlers::membership_authority::authority_only_may_write(kind_u32))
    {
        return SubmitOutcome::Err {
            response: api_error(
                StatusCode::FORBIDDEN,
                crate::handlers::membership_authority::NOT_A_RELAY_MEMBER,
            )
            .into_response(),
        };
    }

    // Typing indicators and observer frames are ephemeral: fanned out, never
    // stored.
    let event_id = event.id.to_hex();
    let published = move |published: Result<(), IngestError>| {
        published.map(|()| crate::handlers::ingest::IngestResult {
            event_id,
            accepted: true,
            message: String::new(),
        })
    };
    let result = if is_typing {
        published(crate::handlers::event::publish_http_typing(state, tenant, event, pubkey).await)
    } else if kind_u32 == buzz_core::kind::KIND_AGENT_OBSERVER_FRAME {
        published(
            crate::handlers::event::publish_http_agent_observer(state, tenant, event, pubkey).await,
        )
    } else {
        let deferred = caller.deferred_event_admission(kind_u32, auth_tag);
        crate::handlers::ingest::ingest_event_with_deferred_admission(
            state, tenant, event, auth, deferred,
        )
        .await
    };

    // A ban caught after admission is still an admission refusal: a verified
    // agent token gets only NIP-FI's fixed denial. Everything else, and every
    // token-less request, keeps its existing response.
    let result = match result {
        Err(IngestError::Ban { refusal, .. }) if token_owner.is_some() => {
            use crate::handlers::{auth::BanSource, ingest::BanRefusal};
            crate::handlers::ingest::reject_with_transport("http", "auth");
            let class = match refusal {
                BanRefusal::Banned(_) => buzz_auth::DenialClass::AuthorizationDenied,
                BanRefusal::Unavailable => buzz_auth::DenialClass::AuthorizationUnavailable,
            };
            // An owner-decided late refusal is the request's verdict, not its
            // earlier admit. The agent's own ban is not its owner's, as at
            // every other seam.
            match refusal {
                BanRefusal::Banned(BanSource::Owner) => {
                    crate::nip_fi_http::owner_refused(class, "owner_banned");
                }
                BanRefusal::Unavailable => {
                    crate::nip_fi_http::owner_refused(class, "owner_ban_unavailable");
                }
                BanRefusal::Banned(BanSource::Own) => {}
            }
            return SubmitOutcome::Err {
                response: crate::nip_fi_core::http_denial(class),
            };
        }
        Err(IngestError::NipFiDenied(_)) => {
            crate::handlers::ingest::reject_with_transport("http", "auth");
            return SubmitOutcome::Err {
                response: crate::nip_fi_core::http_denial(
                    buzz_auth::DenialClass::AuthorizationDenied,
                ),
            };
        }
        other => other.map_err(IngestError::into_legacy),
    };

    match result {
        Ok(result) => {
            let response = Json(serde_json::json!({
                "event_id": &result.event_id,
                "accepted": result.accepted,
                "message": result.message,
            }));
            SubmitOutcome::Ok {
                accepted: result.accepted,
                kind: kind_u32,
                event_id: result.event_id,
                response,
            }
        }
        Err(IngestError::Rejected(msg)) => {
            // `msg` can quote event-controlled tag values: the log gets only
            // its fixed prefix code, the response body the full message.
            let reason = reject_code(&msg);
            crate::handlers::ingest::reject_with_transport("http", "invalid");
            SubmitOutcome::Rejected {
                kind: kind_u32,
                reason,
                response: api_error(StatusCode::BAD_REQUEST, &msg),
            }
        }
        Err(IngestError::CanvasConflict(msg)) => {
            // Canvas CAS precondition failures are a distinct HTTP 409 so the
            // CLI's reconciliation branch (which gates on `status == 409`) is
            // reachable against the live relay.  The message body is unchanged;
            // the desktop TypeScript layer matches on message text, not status.
            let reason = "canvas_conflict";
            crate::handlers::ingest::reject_with_transport("http", "invalid");
            SubmitOutcome::Rejected {
                kind: kind_u32,
                reason,
                response: api_error(StatusCode::CONFLICT, &msg),
            }
        }
        Err(IngestError::AuthFailed(msg)) => {
            crate::handlers::ingest::reject_with_transport("http", "auth");
            let e = api_error(StatusCode::FORBIDDEN, &msg);
            SubmitOutcome::Err {
                response: e.into_response(),
            }
        }
        Err(IngestError::Migration(refusal)) => SubmitOutcome::Err {
            response: migration_refusal_response(refusal),
        },
        // `into_legacy` never returns `Ban` or `NipFiDenied`; fail closed here.
        Err(IngestError::Ban { .. } | IngestError::NipFiDenied(_)) => {
            crate::handlers::ingest::reject_with_transport("http", "error");
            let e = internal_error("ban/nip-fi refusal reached the legacy mapping");
            SubmitOutcome::Err {
                response: e.into_response(),
            }
        }
        Err(IngestError::Internal(msg)) => {
            crate::handlers::ingest::reject_with_transport("http", "error");
            let e = internal_error(&msg);
            SubmitOutcome::Err {
                response: e.into_response(),
            }
        }
    }
}

fn migration_refusal_response(refusal: crate::admission::migration::Refusal) -> Response {
    use crate::admission::migration::Refusal;

    let message = refusal.message();
    let mut response = match refusal {
        // Admission always runs before event application. Make the refusal
        // definitive for publishers that treat other HTTP 503s as ambiguous.
        Refusal::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": message, "sent": false})),
        )
            .into_response(),
        Refusal::Throttled(_) | Refusal::Paused => {
            api_error(StatusCode::TOO_MANY_REQUESTS, &message).into_response()
        }
    };
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from(refusal.retry_after()),
    );
    response
}

/// Query events via HTTP bridge (NIP-98 auth). Returns JSON array of events.
///
/// Enforces channel access: results are filtered to channels the user can access.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub async fn query_events(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, axum::response::Response> {
    use axum::response::IntoResponse as _;
    // Row zero: bind this HTTP request to its community from the request host
    // before any tenant-scoped read, identical to the WS door in `router.rs`.
    // An unmapped host or lookup failure fails closed with a generic 404 — never
    // a default tenant, never echoing the host (so an unauthenticated caller
    // cannot probe which communities exist on this deployment).
    let tenant = crate::nip_fi_shadow::bind_tenant(&state, &headers)
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
            .into_response()
        })?;

    let url = nip98_expected_url(&state.config.relay_url, &tenant, "/query");
    // In NIP-FI enforce/deny-protected mode, a real NIP-98 event is mandatory.
    // [NIP-FI.md:594-607, FI-TRACE-HTTP-INGRESS]
    let nip_fi_active = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .restricts();
    // POST /query carries an authorization-relevant body (filter selects the
    // resources returned), so a payload tag is required in enforce mode.
    // [NIP-FI.md:619-637]
    let nip_fi_enforce = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .enforces();

    // This authority surface always needs payload-bound NIP-98, including dev.
    // Detect before admission, and before Filter can drop the extension key.
    let compact_membership = serde_json::from_slice::<Vec<Value>>(&body)
        .is_ok_and(|filters| membership_snapshot::requested(&filters));

    // NIP-FI admission. [FI-TRACE-AUTHORITY-UNIFORM]
    let proof = crate::nip_fi_shadow::EnforcedProof::new(&state, &headers, "bridge");
    crate::nip_fi_shadow::observe_strict_proof(&state, &headers, "bridge", || {
        bridge_strict_proof(&headers, "POST", &url, Some(&body), true)
    })
    .await;
    let admission = admit_nip_fi_http_on_state(&state, &headers, &slot, || {
        proof
            .record(verify_bridge_auth_with_options(
                &slot,
                &headers,
                "POST",
                &url,
                Some(&body),
                state.config.require_auth_token || nip_fi_active || compact_membership,
                nip_fi_enforce || compact_membership,
            ))
            .map(|auth| auth.proof((auth.event_id_bytes, auth.signed_created_at)))
            .map_err(|e| e.into_response())
    })
    .await?;
    let mut caller = ProvenCaller::new(admission, &slot, &tenant);

    // Admission, replay, membership, and filter execution all run inside the
    // helper; the caller's access line is the request's one line, covering
    // every outcome including a refused login.
    let result = query_events_authed(&state, &tenant, &headers, &body, &mut caller).await;
    // Ordinary reads return events. Incremental and summary reads wrap rows.
    let returned = match &result {
        Ok(Json(Value::Array(events))) => Some(events.len()),
        Ok(Json(value)) => value
            .get("changes")
            .or_else(|| value.get("summaries"))
            .and_then(Value::as_array)
            .map(Vec::len),
        Err(_) => None,
    };
    if let Some(n) = returned {
        caller.complete(crate::access::Detail {
            result_count: Some(n as u64),
            ..Default::default()
        });
    }
    Ok(result.into_response())
}

/// Filter execution for [`query_events`], run once NIP-98 auth succeeds.
/// Handles admission, replay, membership, and all filter paths so the thin
/// wrapper above can emit exactly one terminal attribution line from the Result.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
async fn query_events_authed(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    headers: &HeaderMap,
    body: &[u8],
    caller: &mut ProvenCaller,
) -> Result<Json<Value>, Response> {
    caller
        .rate_limit_and_replay(state, tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let pubkey = caller.pubkey;
    let pubkey_bytes = pubkey.to_bytes().to_vec();

    let auth_tag = super::relay_members::extract_auth_tag_header(headers);
    let membership = super::relay_members::enforce_relay_membership_or_authority(
        state,
        tenant,
        &pubkey_bytes,
        auth_tag,
        caller.signed_at,
        caller.token_owner,
    )
    .await;
    caller
        .admit_member_or_authority(membership)
        .map_err(IntoResponse::into_response)?;

    query_member_events(state, tenant, body, caller)
        .await
        .map_err(IntoResponse::into_response)
}

/// A caller already past authentication and admission, for tests of the read
/// paths that run the production handler bodies.
#[cfg(test)]
fn admitted_caller(pubkey: nostr::PublicKey) -> Result<ProvenCaller, StatusCode> {
    let proof = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
        .sign_with_keys(&nostr::Keys::generate())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(ProvenCaller {
        pubkey,
        event_id_bytes: proof.id.to_bytes(),
        signed_at: None,
        token_owner: None,
        issuer: None,
        slot: AccessSlot::default(),
        deferred_nip_fi_inputs: None,
        admitted_agent: None,
        authority_only: false,
    })
}

/// [`admitted_caller`] for a key admitted only as a channel's named membership
/// authority (NIP-MA).
#[cfg(test)]
fn admitted_authority_caller(pubkey: nostr::PublicKey) -> Result<ProvenCaller, StatusCode> {
    let mut caller = admitted_caller(pubkey)?;
    caller.authority_only = true;
    Ok(caller)
}

/// `POST /query` as `pubkey` admitted only as a channel's named membership
/// authority: the rows the filters return as JSON, or the refusal status.
#[cfg(test)]
pub(crate) async fn query_member_events_as_authority(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    pubkey: nostr::PublicKey,
    filters: &Value,
) -> Result<Vec<Value>, StatusCode> {
    let caller = admitted_authority_caller(pubkey)?;
    let body = serde_json::to_vec(filters).map_err(|_| StatusCode::BAD_REQUEST)?;
    match query_member_events(state, tenant, &body, &caller).await {
        Ok(Json(Value::Array(events))) => Ok(events),
        Ok(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        Err((status, _)) => Err(status),
    }
}

/// `POST /count` as `pubkey` admitted only as a channel's named membership
/// authority: the count, or the refusal status.
#[cfg(test)]
pub(crate) async fn count_member_events_as_authority(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    pubkey: nostr::PublicKey,
    filters: &Value,
) -> Result<u64, StatusCode> {
    let caller = admitted_authority_caller(pubkey)?;
    let body = serde_json::to_vec(filters).map_err(|_| StatusCode::BAD_REQUEST)?;
    match count_member_events(state, tenant, &body, &caller).await {
        Ok(Json(value)) => value["count"]
            .as_u64()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR),
        Err((status, _)) => Err(status),
    }
}

/// `POST /query` as `pubkey`, past authentication and admission: the rows the
/// filters return as JSON, or the refusal status.
#[cfg(test)]
pub(crate) async fn query_member_events_as(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    pubkey: nostr::PublicKey,
    filters: &Value,
) -> Result<Vec<Value>, StatusCode> {
    let caller = admitted_caller(pubkey)?;
    let body = serde_json::to_vec(filters).map_err(|_| StatusCode::BAD_REQUEST)?;
    match query_member_events(state, tenant, &body, &caller).await {
        Ok(Json(Value::Array(events))) => Ok(events),
        Ok(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        Err((status, _)) => Err(status),
    }
}

/// `POST /count` as `pubkey`, past authentication and admission: the count,
/// or the refusal status.
#[cfg(test)]
pub(crate) async fn count_member_events_as(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    pubkey: nostr::PublicKey,
    filters: &Value,
) -> Result<u64, StatusCode> {
    let caller = admitted_caller(pubkey)?;
    let body = serde_json::to_vec(filters).map_err(|_| StatusCode::BAD_REQUEST)?;
    match count_member_events(state, tenant, &body, &caller).await {
        Ok(Json(value)) => value["count"]
            .as_u64()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR),
        Err((status, _)) => Err(status),
    }
}

/// The rest of [`query_events_authed`], once the caller is admitted as a relay member.
async fn query_member_events(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    body: &[u8],
    caller: &ProvenCaller,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pubkey = caller.pubkey;
    let pubkey_bytes = pubkey.to_bytes().to_vec();
    // Two-pass parse: preserve raw JSON for custom extension fields (before_id,
    // depth_limit, feed_types) that nostr::Filter silently drops.
    let raw_filters: Vec<Value> = serde_json::from_slice(body)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid filters: {e}")))?;
    // A key admitted only as a channel's named membership authority (NIP-MA)
    // reads that channel's metadata and member list, through the grants, and
    // nothing else, whatever route the filter would take.
    if caller.authority_only
        && !raw_filters
            .iter()
            .all(crate::handlers::membership_authority::authority_only_may_read_raw)
    {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            crate::handlers::membership_authority::AUTHORITY_READS_PLAIN_ONLY,
        ));
    }
    // First of the special queries, so that it refuses a batch another one
    // would answer.
    if staff_role::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return staff_role::query(state, &pubkey, caller.event_id_bytes, &raw_filters).await;
    }
    if git_effective::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return git_effective::query(state, tenant, &pubkey, &raw_filters).await;
    }
    if git_grants::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return git_grants::query(state, tenant, &pubkey, &raw_filters).await;
    }
    if git_receipts::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return git_receipts::query(state, tenant, &pubkey, &raw_filters).await;
    }
    if governance::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return governance::query(state, tenant, &pubkey, &raw_filters).await;
    }
    if membership_snapshot::requested(&raw_filters) {
        caller.read_artifact(&raw_filters);
        return membership_snapshot::query(
            state,
            tenant,
            &pubkey,
            caller.event_id_bytes,
            &raw_filters,
        )
        .await;
    }
    let routed = || caller.read_artifact(&raw_filters);
    if let Some(result) =
        super::artifact::query(state, tenant, &pubkey, &raw_filters, false, routed).await
    {
        return result;
    }
    let thread_windows = thread_window::parse(&raw_filters)?;
    let filters: Vec<nostr::Filter> = raw_filters
        .iter()
        .map(|v| serde_json::from_value(v.clone()))
        .collect::<Result<_, _>>()
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid filters: {e}")))?;
    caller.read(&filters);
    crate::handlers::req::extract_channel_ids_from_filters_limited(&filters)
        .map_err(|()| api_error(StatusCode::BAD_REQUEST, "too many explicit channels"))?;

    // P-gated kinds (gift wraps, member notifications, observer frames) require
    // the caller's own pubkey in the #p tag — same enforcement as WS REQ handler.
    let authed_pubkey_hex = pubkey.to_hex();
    if !crate::handlers::req::p_gated_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: p-gated kinds require #p tag matching your pubkey",
        ));
    }
    if !crate::handlers::req::engram_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: agent-engram reads require authors=[self] or #p=[self]",
        ));
    }
    if !crate::handlers::req::author_only_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: author-only kinds require authors=[self]",
        ));
    }

    if thread_windows.iter().any(Option::is_some) {
        if thread_windows.iter().any(Option::is_none) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "thread_window cannot mix with other query modes",
            ));
        }
        return tokio::time::timeout(
            thread_window::DEADLINE,
            thread_window::query_batch(state, tenant, &pubkey, thread_windows.iter().flatten()),
        )
        .await
        .map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "thread window deadline exceeded",
            )
        })?
        .map(|events| Json(Value::Array(events)));
    }
    if effective_edit::requested(&raw_filters) {
        return effective_edit::query(state, tenant, &pubkey, &raw_filters).await;
    }
    if read_state_snapshot::requested(&raw_filters) {
        return read_state_snapshot::query(state, tenant, &pubkey, &raw_filters).await;
    }

    // Get channels this user can access — same enforcement as WS REQ handler.
    let mut access = state
        .get_channel_access_cached(tenant.community(), &pubkey_bytes)
        .await
        .map_err(|e| internal_error(&format!("channel access lookup: {e}")))?;
    // A strong read must see the caller's own just-accepted write, such as a
    // system channel it just created, even on a pod that has not yet received
    // the write's invalidation: see [`strong_read_needs_member_refresh`].
    if strong_read_needs_member_refresh(&raw_filters, &filters, &access.implicit) {
        state
            .refresh_member_channels(tenant.community(), &pubkey_bytes, &mut access)
            .await
            .map_err(|e| internal_error(&format!("channel access lookup: {e}")))?;
    }
    let mut accessible_channels = std::mem::take(&mut access.implicit);
    // Named-only channels (system, and types added later) are outside
    // `accessible_channels`; a filter that names one reads it in its own
    // scope only (see `handlers::system_channels`).
    let mut named_only =
        crate::handlers::system_channels::readable_named_only_channels_for_filters(
            state,
            tenant.community(),
            &pubkey_bytes,
            &filters,
            &accessible_channels,
            &access,
            None,
        )
        .await
        .map_err(|e| internal_error(&format!("named-only channel access lookup: {e}")))?;
    repair_requested_channel_access(
        state,
        tenant,
        &filters,
        &pubkey_bytes,
        &mut accessible_channels,
        &mut named_only,
    )
    .await?;

    let mut any_search_has = false;
    for (raw, filter) in raw_filters.iter().zip(&filters) {
        let has = extract_search_has(raw)
            .map_err(|message| api_error(StatusCode::BAD_REQUEST, message))?;
        if !has.is_empty() {
            any_search_has = true;
        }
        extract_search_from(raw, filter)
            .map_err(|message| api_error(StatusCode::BAD_REQUEST, message))?;
    }
    if any_search_has {
        state
            .search
            .ensure_search_has_supported()
            .await
            .map_err(|e| search_read_error("search error", &e))?;
    }
    if raw_filters
        .iter()
        .zip(&filters)
        .any(|(raw, f)| is_search_filter(raw, f))
    {
        if has_mixed_search_filters(&raw_filters, &filters) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "mixed search and non-search filters not supported",
            ));
        }
        let search_pubkey = pubkey.to_bytes();
        let search = handle_bridge_search(
            state,
            &raw_filters,
            &filters,
            &accessible_channels,
            &named_only,
            tenant,
            &authed_pubkey_hex,
            &search_pubkey,
        );
        return state
            .search_slots
            .run(tenant.community(), pubkey.to_bytes(), search)
            .await
            .unwrap_or_else(|superseded| Err(superseded.into()));
    }

    if let Some(presence_result) =
        synthesize_presence(&state.pubsub, &state.relay_keypair, tenant, &filters).await
    {
        return presence_result.map(|events| Json(Value::Array(events)));
    }

    let mut events: Vec<Value> = Vec::new();
    let mut handled: std::collections::HashSet<usize> = std::collections::HashSet::new();

    let ownership_targets: usize = raw_filters
        .iter()
        .zip(&filters)
        .filter(|(raw, _)| extension_flag(raw, "resolve_thread_roots"))
        .map(|(_, filter)| filter.ids.as_ref().map_or(0, |ids| ids.len()))
        .sum();
    if ownership_targets > 100 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "resolve_thread_roots permits at most 100 targets per request",
        ));
    }
    // Resolve reply owners from retained thread metadata, including tombstones.
    for (idx, (raw, filter)) in raw_filters.iter().zip(filters.iter()).enumerate() {
        if extension_flag(raw, "resolve_thread_roots") {
            let scope = crate::handlers::system_channels::filter_channel_scope(
                filter,
                &accessible_channels,
                &named_only,
            );
            events.extend(thread_roots::query(state, tenant, filter, &scope).await?);
            handled.insert(idx);
        }
    }

    // Channel-window filters (`top_level: true`) — the GUI read-model surface.
    // Dispatched first: a window filter is never a feed/thread/catchall query.
    for (idx, (raw, filter)) in raw_filters.iter().zip(filters.iter()).enumerate() {
        if handled.contains(&idx) || !extension_flag(raw, "top_level") {
            continue;
        }
        handle_channel_window_filter(
            state,
            tenant,
            raw,
            filter,
            &crate::handlers::system_channels::filter_channel_scope(
                filter,
                &accessible_channels,
                &named_only,
            ),
            &pubkey_bytes,
            &mut events,
        )
        .await?;
        handled.insert(idx);
    }

    for (idx, (raw, filter)) in raw_filters.iter().zip(filters.iter()).enumerate() {
        if handled.contains(&idx) {
            continue;
        }
        let feed_types = match extract_feed_types(raw) {
            Some(t) => t,
            None => continue,
        };

        let limit = i64::from(buzz_core::filter::clamp_limit(
            filter.limit,
            20,
            BRIDGE_FEED_MAX_LIMIT,
        ));
        let since = filter
            .since
            .and_then(|s| chrono::DateTime::from_timestamp(s.as_secs() as i64, 0));

        let mut seen_types = std::collections::HashSet::new();
        let mut seen = std::collections::HashSet::new();
        let mut feed_count = 0i64;
        for feed_type in &feed_types {
            let canonical = if feed_type == "agent_activity" {
                "activity"
            } else {
                feed_type.as_str()
            };
            if !seen_types.insert(canonical) {
                continue;
            }
            if feed_count >= limit {
                break;
            }
            let remaining = limit - feed_count;
            let type_events = match canonical {
                "mentions" => state
                    .db
                    .query_feed_mentions_routed(
                        Scope::User(tenant.community(), pubkey),
                        "bridge_feed",
                        &accessible_channels,
                        since,
                        remaining,
                    )
                    .await
                    .map_err(|e| db_read_error("feed mentions error", &e))?,
                "needs_action" => state
                    .db
                    .query_feed_needs_action_routed(
                        Scope::User(tenant.community(), pubkey),
                        "bridge_feed",
                        &accessible_channels,
                        since,
                        remaining,
                    )
                    .await
                    .map_err(|e| db_read_error("feed needs_action error", &e))?,
                "activity" => state
                    .db
                    .query_feed_activity_routed(
                        // The feed also reads rows with no channel. The SQL binds
                        // this list and always ORs in the channel-less test (NULL
                        // or HOME_CHANNEL_ID), so the home id in the list adds
                        // nothing: no channel can have the zero id, and the rows
                        // that store it are channel-less rows the filter already
                        // keeps.
                        Scope::Channels(
                            tenant.community(),
                            accessible_channels
                                .iter()
                                .copied()
                                .chain([buzz_db::HOME_CHANNEL_ID])
                                .collect(),
                        ),
                        "bridge_feed",
                        since,
                        remaining,
                    )
                    .await
                    .map_err(|e| db_read_error("feed activity error", &e))?,
                _ => continue,
            };
            for se in type_events {
                if !seen.insert(se.event.id) {
                    continue;
                }
                if !event_in_accessible_channel(&se, &accessible_channels) {
                    continue;
                }
                // Defense-in-depth: never deliver a result-gated event (e.g. kind:44200
                // or kind:30622) to a non-owner via the feed path, even though feed SQL
                // kind allowlists already exclude these kinds.
                if !buzz_core::filter::reader_authorized_for_event(&se.event, &authed_pubkey_hex) {
                    continue;
                }
                if let Ok(v) = serde_json::to_value(&se.event) {
                    events.push(v);
                    feed_count += 1;
                }
            }
        }
        handled.insert(idx);
    }

    let e_tag_key = nostr::SingleLetterTag::lowercase(nostr::Alphabet::E);
    for (idx, (raw, filter)) in raw_filters.iter().zip(filters.iter()).enumerate() {
        if handled.contains(&idx) {
            continue;
        }
        let depth = match extract_depth_limit(raw) {
            Some(d) => d,
            None => continue,
        };
        let e_values = match filter.generic_tags.get(&e_tag_key) {
            Some(vs) if vs.len() == 1 => vs,
            _ => continue,
        };
        let root_hex = match e_values.iter().next() {
            Some(h) => h,
            None => continue,
        };
        let root_bytes = match hex::decode(root_hex) {
            Ok(b) if b.len() == 32 => b,
            _ => continue,
        };
        let accessible_channels = crate::handlers::system_channels::filter_channel_scope(
            filter,
            &accessible_channels,
            &named_only,
        );

        let filter_channel = extract_channel_from_filter(filter);
        if let Some(ch_id) = filter_channel {
            if !accessible_channels.contains(&ch_id) {
                handled.insert(idx);
                continue;
            }
        }

        let limit = buzz_core::filter::clamp_limit(filter.limit, 100, BRIDGE_THREAD_MAX_LIMIT);
        let thread_cursor = extract_thread_cursor(raw);
        let thread_replies = state
            .db
            .get_thread_replies(
                Scope::channel_or_home(tenant.community(), filter_channel),
                &root_bytes,
                Some(depth),
                limit,
                thread_cursor.as_deref(),
            )
            .await
            .map_err(|e| db_read_error("thread query error", &e))?;

        let mut thread_row_ids = Vec::with_capacity(thread_replies.len() + 1);
        thread_row_ids.push(root_hex.to_string());
        for reply in thread_replies {
            let se = reply.stored_event;
            if !event_in_accessible_channel(&se, &accessible_channels) {
                continue;
            }
            // Defense-in-depth: never deliver a result-gated event (e.g. kind:44200
            // or kind:30622) to a non-owner via the thread path, even though
            // requires_h_channel_scope already excludes these kinds from thread metadata.
            if !buzz_core::filter::reader_authorized_for_event(&se.event, &authed_pubkey_hex) {
                continue;
            }
            thread_row_ids.push(se.event.id.to_hex());
            if let Ok(v) = serde_json::to_value(&se.event) {
                events.push(v);
            }
        }

        if extension_flag(raw, "include_aux") && !thread_row_ids.is_empty() {
            let aux_events = query_all_pages(
                build_aux_query(tenant.community(), thread_row_ids),
                AUX_PAGE_LIMIT,
                &mut AuxReader::Routed(&state.db, "bridge_thread_aux"),
            )
            .await
            .map_err(|e| db_read_error("thread aux query error", &e))?;
            for se in aux_events {
                if !event_in_accessible_channel(&se, &accessible_channels)
                    || !buzz_core::filter::reader_authorized_for_event(
                        &se.event,
                        &authed_pubkey_hex,
                    )
                {
                    continue;
                }
                if let Ok(value) = serde_json::to_value(&se.event) {
                    events.push(value);
                }
            }
        }
        handled.insert(idx);
    }

    // Phase 1 — pure construction + validation, in filter order. Access-scope
    // skips and the `before_id` BAD_REQUEST are decided here, before any DB
    // work is issued (validation errors are deterministic client mistakes, so
    // surfacing them ahead of transient DB errors is strictly more predictable).
    // The metadata and lists this reader may read without the channel (NIP-MA),
    // looked up once, before an authority-only key's ordinary access is
    // dropped (the order every read path takes).
    let read_grants = crate::handlers::req::resolve_read_grants(
        state,
        tenant.community(),
        &pubkey_bytes,
        &filters,
        &access,
        &mut accessible_channels,
        &mut named_only,
        caller.authority_only,
    )
    .await
    .map_err(|e| db_read_error("group metadata lookup error", &e))?;
    let group_metadata_channels = read_grants.metadata;
    let member_list_grants = read_grants.lists;
    let grants = crate::handlers::req::Grants {
        metadata: &group_metadata_channels,
        lists: member_list_grants.channels(),
        ..Default::default()
    };
    // The requests and decisions it may read without the channel, looked up
    // once when any filter reads them.
    let request_reads = crate::handlers::req::resolve_request_reads(
        state,
        tenant.community(),
        &pubkey_bytes,
        filters.iter(),
        caller.authority_only,
    )
    .await
    .map_err(|e| db_read_error("request read lookup error", &e))?;
    let mut catchall_queries: Vec<(usize, buzz_db::EventQuery, ReadRoute)> = Vec::new();
    for (idx, (raw, filter)) in raw_filters.iter().zip(filters.iter()).enumerate() {
        if handled.contains(&idx) {
            continue;
        }
        let accessible_channels = crate::handlers::system_channels::filter_channel_scope(
            filter,
            &accessible_channels,
            &named_only,
        );

        if let Some(ch_id) = extract_channel_from_filter(filter) {
            // A channel whose kind:39000 or kind:39002 this reader may read
            // without reading the channel (NIP-MA) is authorized for that kind
            // only.
            if !accessible_channels.contains(&ch_id)
                && !grants.covers(filter, &ch_id)
                && !(crate::handlers::req::filter_reads_requests(filter)
                    && crate::handlers::req::reads_channel(&request_reads, ch_id))
            {
                continue;
            }
        }

        // Read-your-writes opt-in: a write-influencing read pins to the writer
        // pool so a lagging replica cannot hide the caller's own just-accepted
        // write. Rejected before any DB work, like the `before_id` grammar
        // error below — a malformed value is a deterministic client mistake.
        let read_route = resolve_read_route(raw).map_err(|()| {
            api_error(
                StatusCode::BAD_REQUEST,
                "consistency must be \"strong\" when present",
            )
        })?;

        if read_route == ReadRoute::Writer {
            refresh_stale_member_lists(state, tenant, filter).await?;
        }

        let mut query = crate::handlers::req::build_event_query_from_filter(
            filter,
            &pubkey.to_bytes(),
            None,
            state,
            tenant.community(),
        )
        .await;
        crate::handlers::req::apply_channel_scope_to_query(
            &mut query,
            filter,
            extract_channel_from_filter(filter),
            &accessible_channels,
        );
        crate::handlers::system_channels::narrow_system_discovery(&mut query, filter, &named_only);
        if let Some(channel) = extract_buzz_channel(raw) {
            query.custom_tag = Some(("buzz-channel".into(), channel.into()));
        }
        // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
        query.reader = Some(pubkey_bytes.clone());
        crate::handlers::req::grant_group_metadata(
            &mut query,
            filter,
            &group_metadata_channels,
            &accessible_channels,
        );
        crate::handlers::req::grant_member_lists(
            &mut query,
            filter,
            &member_list_grants,
            &accessible_channels,
        );
        crate::handlers::req::grant_request_reads(
            &mut query,
            filter,
            &request_reads,
            &accessible_channels,
        );

        match extract_before_id(raw) {
            BeforeId::Malformed => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "before_id must be a 64-char hex event id",
                ));
            }
            BeforeId::Valid(bid) => {
                if query.until.is_none() {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "before_id requires until to be set",
                    ));
                }
                query.before_id = Some(bid);
            }
            BeforeId::Absent => {}
        }

        // Honor `page` on non-search general queries so offset paging works for
        // the empty-query people directory (kind:0 listing). The FTS path
        // (`handle_bridge_search`) has its own `page`/`per_page`; a filter with
        // no `search` field lands here instead, where paging would otherwise be
        // dropped and the directory would terminate at its first page. Deterministic
        // ordering in `query_events` (`created_at DESC, id ASC`) makes offset paging
        // stable. `page` defaults to 1 → offset 0, so unrelated general queries are
        // unaffected.
        if let Some(offset) = extract_page_offset(raw, query.limit) {
            query.offset = Some(offset);
        }

        catchall_queries.push((idx, query, read_route));
    }

    // Phase 2 — DB reads, bounded-concurrent, order-preserving (`buffered`).
    // Phase 3 consumes results in original filter order, so response ordering
    // and error semantics match the previous serial loop.
    use futures_util::stream::{self, StreamExt};
    let db = state.db.clone();
    let lookups = &state.shared_lookups;
    // What each query's SQL admits from channels outside its scope for this
    // reader (kind:39000 metadata, an authority-signed member list, requests
    // and decisions). Taken before the queries move into the stream, like
    // `req.rs`.
    let outside_scope: std::collections::HashMap<usize, buzz_db::OutsideScope> = catchall_queries
        .iter()
        .map(|(idx, query, _)| (*idx, query.outside_scope()))
        .collect();
    let mut catchall_results = stream::iter(catchall_queries.into_iter().map(
        |(idx, query, read_route)| {
            let db = db.clone();
            async move {
                // The route was resolved from client-carried `consistency`
                // intent in phase 1 (`resolve_read_route`). `Writer` pins the
                // read to the writer pool under the per-pod strong-read cap,
                // one permit per filter (`query_events_strong`); `Routed` takes the
                // replica-eligible path. Only these two directions exist — the
                // inverse "force replica" is deliberately unrepresentable.
                // A routed latest-state author lookup shares its rows with
                // identical concurrent ones; phase 3 still scopes them per
                // request.
                let result = match read_route {
                    ReadRoute::Writer => db
                        .query_events_strong("bridge_query", query.scope(), &query)
                        .await
                        .map(Arc::new),
                    ReadRoute::Routed => match crate::shared_lookups::lookup_key(&query) {
                        Some(key) => {
                            lookups
                                .read(key, || {
                                    db.query_events_routed(query.scope(), "bridge_query", &query)
                                })
                                .await
                        }
                        None => db
                            .query_events_routed(query.scope(), "bridge_query", &query)
                            .await
                            .map(Arc::new),
                    },
                };
                (idx, result)
            }
        },
    ))
    .buffered(crate::handlers::req::FILTER_QUERY_CONCURRENCY);

    // Phase 3 — post-processing, strictly in filter order.
    while let Some((idx, filter_events)) = catchall_results.next().await {
        let filter = &filters[idx];
        let accessible_channels = crate::handlers::system_channels::filter_channel_scope(
            filter,
            &accessible_channels,
            &named_only,
        );
        match filter_events {
            Ok(stored_events) => {
                let admitted = outside_scope.get(&idx).copied();
                for se in stored_events.iter() {
                    if !event_in_accessible_channel(se, &accessible_channels)
                        && !admitted.is_some_and(|admitted| outside_scope_admits(se, admitted))
                    {
                        continue;
                    }
                    if !buzz_core::filter::filters_match(std::slice::from_ref(filter), se) {
                        continue;
                    }
                    // Result-level read auth: never hand a viewer-private snapshot
                    // (kind:30622) to anyone but its owner, even via kindless `ids`.
                    // Also enforces author-only kinds (30300/30350) and the persona
                    // shared-gate (kind:30175 without ["shared","true"]). Single call
                    // covers all three gated event classes.
                    if !crate::handlers::req::event_visible_to_reader(&se.event, &pubkey_bytes) {
                        continue;
                    }
                    if let Ok(v) = serde_json::to_value(&se.event) {
                        events.push(v);
                    }
                }
            }
            Err(e) => {
                // Names the caller of a strong read the writer could not serve
                // by its filter shape (no tag values) and actor type. The cause,
                // a full strong-read cap or a writer acquire timeout, is told
                // apart by `buzz_db_route_decision`.
                if e.is_connection_unavailable()
                    && matches!(extract_consistency(&raw_filters[idx]), Consistency::Strong)
                {
                    let kinds: Vec<u16> =
                        filter.kinds.iter().flatten().map(|k| k.as_u16()).collect();
                    let tag_keys: String =
                        filter.generic_tags.keys().map(|t| t.as_char()).collect();
                    tracing::warn!(
                        ?kinds,
                        tag_keys,
                        actor = crate::metrics::actor_type(caller.admitted_agent),
                        "strong read failed: database unavailable"
                    );
                }
                return Err(db_read_error("query error", &e));
            }
        }
    }

    Ok(Json(Value::Array(events)))
}

pub(crate) async fn repair_requested_channel_access(
    state: &AppState,
    tenant: &TenantContext,
    filters: &[nostr::Filter],
    pubkey_bytes: &[u8],
    accessible_channels: &mut Vec<uuid::Uuid>,
    named_only: &mut crate::handlers::system_channels::NamedOnlyChannels,
) -> Result<(), (StatusCode, Json<Value>)> {
    let repaired_from = accessible_channels.len();
    let requested: Vec<uuid::Uuid> = filters
        .iter()
        .filter_map(|filter| {
            crate::handlers::req::extract_channel_ids_from_filters(std::slice::from_ref(filter))
        })
        .flatten()
        .collect();
    crate::handlers::req::confirm_requested_channel_access(
        state,
        tenant.community(),
        pubkey_bytes,
        &requested,
        None,
        accessible_channels,
        named_only.ids(),
    )
    .await
    .map_err(|e| internal_error(&format!("channel membership confirmation: {e}")))?;
    crate::handlers::system_channels::keep_repaired_named_only_channels_named(
        state,
        tenant.community(),
        accessible_channels,
        repaired_from,
        named_only,
    )
    .await
    .map_err(|e| internal_error(&format!("named-only channel access lookup: {e}")))
}

/// Count events via HTTP bridge (NIP-98 auth). Returns `{"count": N}`.
///
/// Enforces channel access: only counts events in channels the user can access.
/// For filters without a `#h` tag, falls back to per-event counting with access checks.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub async fn count_events(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::response::Response, axum::response::Response> {
    use axum::response::IntoResponse as _;
    // Row zero: bind this HTTP request to its community from the request host
    // before any tenant-scoped read, identical to the WS door in `router.rs`
    // and `query_events`/`submit_event` above. Fail-closed; never a default
    // tenant, never echoing the host.
    let tenant = crate::nip_fi_shadow::bind_tenant(&state, &headers)
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
            .into_response()
        })?;

    let url = nip98_expected_url(&state.config.relay_url, &tenant, "/count");
    // In NIP-FI enforce/deny-protected mode, a real NIP-98 event is mandatory.
    // [NIP-FI.md:594-607, FI-TRACE-HTTP-INGRESS]
    let nip_fi_active = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .restricts();
    // POST /count carries an authorization-relevant body (filter selects what
    // is counted), so a payload tag is required in enforce mode.
    // [NIP-FI.md:619-637]
    let nip_fi_enforce = crate::nip_fi_policy::mode(&state, &headers)
        .await
        .enforces();

    // NIP-FI admission. [FI-TRACE-AUTHORITY-UNIFORM]
    let proof = crate::nip_fi_shadow::EnforcedProof::new(&state, &headers, "bridge");
    crate::nip_fi_shadow::observe_strict_proof(&state, &headers, "bridge", || {
        bridge_strict_proof(&headers, "POST", &url, Some(&body), true)
    })
    .await;
    let admission = admit_nip_fi_http_on_state(&state, &headers, &slot, || {
        proof
            .record(verify_bridge_auth_with_options(
                &slot,
                &headers,
                "POST",
                &url,
                Some(&body),
                state.config.require_auth_token || nip_fi_active,
                nip_fi_enforce,
            ))
            .map(|auth| auth.proof((auth.event_id_bytes, auth.signed_created_at)))
            .map_err(|e| e.into_response())
    })
    .await?;
    let mut caller = ProvenCaller::new(admission, &slot, &tenant);

    // Admission, replay, membership, and count execution all run inside the
    // helper; the caller's access line is the request's one line, covering
    // every outcome including a refused login.
    let result = count_events_authed(&state, &tenant, &headers, &body, &mut caller).await;
    if let Ok(Json(value)) = &result {
        caller.complete(crate::access::Detail {
            result_count: value.get("count").and_then(Value::as_u64),
            ..Default::default()
        });
    }
    Ok(result.into_response())
}

/// Filter execution for [`count_events`], run once NIP-98 auth succeeds.
/// Handles admission, replay, membership, and count execution so the thin
/// wrapper above can emit exactly one terminal attribution line from the Result.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
async fn count_events_authed(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    headers: &HeaderMap,
    body: &[u8],
    caller: &mut ProvenCaller,
) -> Result<Json<Value>, Response> {
    caller
        .rate_limit_and_replay(state, tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let pubkey = caller.pubkey;
    let pubkey_bytes = pubkey.to_bytes().to_vec();

    let auth_tag = super::relay_members::extract_auth_tag_header(headers);
    let membership = super::relay_members::enforce_relay_membership_or_authority(
        state,
        tenant,
        &pubkey_bytes,
        auth_tag,
        caller.signed_at,
        caller.token_owner,
    )
    .await;
    caller
        .admit_member_or_authority(membership)
        .map_err(IntoResponse::into_response)?;

    count_member_events(state, tenant, body, caller)
        .await
        .map_err(IntoResponse::into_response)
}

/// The rest of [`count_events_authed`], once the caller is admitted as a relay member.
async fn count_member_events(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    body: &[u8],
    caller: &ProvenCaller,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let pubkey = caller.pubkey;
    let pubkey_bytes = pubkey.to_bytes().to_vec();
    let raw: Vec<Value> = serde_json::from_slice(body)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid filters: {e}")))?;
    if caller.authority_only
        && !raw
            .iter()
            .all(crate::handlers::membership_authority::authority_only_may_read_raw)
    {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            crate::handlers::membership_authority::AUTHORITY_READS_PLAIN_ONLY,
        ));
    }
    let routed = || caller.read_artifact(&raw);
    if let Some(result) = super::artifact::query(state, tenant, &pubkey, &raw, true, routed).await {
        return result;
    }
    let filters: Vec<nostr::Filter> = serde_json::from_slice(body)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid filters: {e}")))?;
    caller.read(&filters);
    crate::handlers::req::extract_channel_ids_from_filters_limited(&filters)
        .map_err(|()| api_error(StatusCode::BAD_REQUEST, "too many explicit channels"))?;

    // P-gated kinds enforcement — same as WS REQ and /query.
    let authed_pubkey_hex = pubkey.to_hex();
    if !crate::handlers::req::p_gated_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: p-gated kinds require #p tag matching your pubkey",
        ));
    }
    if !crate::handlers::req::engram_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: agent-engram reads require authors=[self] or #p=[self]",
        ));
    }
    if !crate::handlers::req::author_only_filters_authorized(&filters, &authed_pubkey_hex) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "restricted: author-only kinds require authors=[self]",
        ));
    }

    // Get channels this user can access.
    let mut access = state
        .get_channel_access_cached(tenant.community(), &pubkey_bytes)
        .await
        .map_err(|e| internal_error(&format!("channel access lookup: {e}")))?;
    let mut accessible_channels = std::mem::take(&mut access.implicit);
    // Named-only channels (system, and types added later) are outside
    // `accessible_channels`; a filter that names one reads it in its own
    // scope only (see `handlers::system_channels`).
    let mut named_only =
        crate::handlers::system_channels::readable_named_only_channels_for_filters(
            state,
            tenant.community(),
            &pubkey_bytes,
            &filters,
            &accessible_channels,
            &access,
            None,
        )
        .await
        .map_err(|e| internal_error(&format!("named-only channel access lookup: {e}")))?;
    repair_requested_channel_access(
        state,
        tenant,
        &filters,
        &pubkey_bytes,
        &mut accessible_channels,
        &mut named_only,
    )
    .await?;

    // The metadata and lists this reader may read without the channel (NIP-MA),
    // looked up once, before an authority-only key's ordinary access is
    // dropped (the order every read path takes).
    let read_grants = crate::handlers::req::resolve_read_grants(
        state,
        tenant.community(),
        &pubkey_bytes,
        &filters,
        &access,
        &mut accessible_channels,
        &mut named_only,
        caller.authority_only,
    )
    .await
    .map_err(|e| db_read_error("group metadata lookup error", &e))?;
    let group_metadata_channels = read_grants.metadata;
    let member_list_grants = read_grants.lists;
    let grants = crate::handlers::req::Grants {
        metadata: &group_metadata_channels,
        lists: member_list_grants.channels(),
        ..Default::default()
    };
    let request_reads = crate::handlers::req::resolve_request_reads(
        state,
        tenant.community(),
        &pubkey_bytes,
        filters.iter(),
        caller.authority_only,
    )
    .await
    .map_err(|e| db_read_error("request read lookup error", &e))?;
    let mut total: u64 = 0;
    for (raw, filter) in raw.iter().zip(&filters) {
        if let Some(channel) =
            crate::handlers::count::self_membership_channel(filter, &authed_pubkey_hex)
        {
            let n = crate::handlers::count::self_membership_count(
                state,
                tenant.community(),
                channel,
                &pubkey_bytes,
            )
            .await
            .map_err(|e| internal_error(&format!("self membership lookup: {e}")))?;
            if n > 0 {
                total += n;
                continue;
            }
        }
        let accessible_channels = crate::handlers::system_channels::filter_channel_scope(
            filter,
            &accessible_channels,
            &named_only,
        );
        // Same result-gated guard as the WS COUNT handler: force the per-event
        // fallback for filters that can match 44200 or 30622 unless #p=[self]
        // is safely pushed down (existence leak otherwise).
        let needs_result_gated_filtering =
            crate::handlers::req::filter_can_match_result_gated_kinds(filter)
                && !crate::handlers::req::result_gated_count_safe_for_pushdown(
                    filter,
                    &authed_pubkey_hex,
                );
        // Force per-event fallback for filters that can match a shared-gated
        // kind — the fast SQL count_events() path has no per-event gate and
        // would over-count foreign unshared events (existence leak).
        let needs_shared_gate_filtering =
            crate::handlers::req::filter_can_match_shared_gated_kinds(filter);

        // If filter targets a specific channel, verify access.
        if crate::handlers::req::extract_channel_ids_from_filters(std::slice::from_ref(filter))
            .is_some()
        {
            let ch_id = extract_channel_from_filter(filter);
            let requested = crate::handlers::req::extract_channel_ids_from_filters(
                std::slice::from_ref(filter),
            )
            .unwrap_or_default();
            // One lookup per grant test, and the requested names indexed once
            // against the readable scope: neither side is scanned per name.
            let reads_requests = crate::handlers::req::filter_reads_requests(filter);
            if !(grants.any_covers(filter, &requested)
                || buzz_db::grant_set::any_named_in(&requested, &accessible_channels)
                || (reads_requests
                    && requested.iter().any(|channel_id| {
                        crate::handlers::req::reads_channel(&request_reads, *channel_id)
                    })))
            {
                continue;
            }
            // Channel is accessible — count with pushability check.
            let mut query = crate::handlers::req::build_event_query_from_filter(
                filter,
                &pubkey.to_bytes(),
                None,
                state,
                tenant.community(),
            )
            .await;
            crate::handlers::req::apply_channel_scope_to_query(
                &mut query,
                filter,
                ch_id,
                &accessible_channels,
            );
            if let Some(channel) = extract_buzz_channel(raw) {
                query.custom_tag = Some(("buzz-channel".into(), channel.into()));
            }
            // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
            query.reader = Some(pubkey_bytes.clone());
            crate::handlers::req::grant_group_metadata(
                &mut query,
                filter,
                &group_metadata_channels,
                &accessible_channels,
            );
            crate::handlers::req::grant_member_lists(
                &mut query,
                filter,
                &member_list_grants,
                &accessible_channels,
            );
            crate::handlers::req::grant_request_reads(
                &mut query,
                filter,
                &request_reads,
                &accessible_channels,
            );
            if crate::handlers::req::filter_fully_pushable(filter)
                && !needs_result_gated_filtering
                && !needs_shared_gate_filtering
            {
                match state
                    .db
                    .count_events_routed(query.scope(), "bridge_count", &query)
                    .await
                {
                    Ok(n) => total += n as u64,
                    Err(e) => {
                        return Err(db_read_error("count error", &e));
                    }
                }
            } else {
                // Fallback: query + post-filter for non-pushable constraints.
                let mut q = query;
                crate::handlers::req::prepare_count_fallback(&mut q);
                match state
                    .db
                    .query_events_routed_bounded(q.scope(), "bridge_count_fallback", &q)
                    .await
                {
                    Ok(stored_events) => {
                        if crate::handlers::req::count_fallback_exceeded(stored_events.len()) {
                            metrics::counter!("buzz_count_fallback_rejections_total").increment(1);
                            return Err(api_error(
                                StatusCode::BAD_REQUEST,
                                "count filter requires narrower constraints",
                            ));
                        }
                        for se in stored_events {
                            if !buzz_core::filter::filters_match(std::slice::from_ref(filter), &se)
                            {
                                continue;
                            }
                            if !crate::handlers::req::event_visible_to_reader(
                                &se.event,
                                &pubkey_bytes,
                            ) {
                                continue;
                            }
                            total += 1;
                        }
                    }
                    Err(e) => {
                        return Err(db_read_error("count error", &e));
                    }
                }
            }
        } else {
            // No channel filter — use SQL-level channel_ids pushdown to count
            // only events in accessible channels (+ global events).
            let mut query = crate::handlers::req::build_event_query_from_filter(
                filter,
                &pubkey.to_bytes(),
                None,
                state,
                tenant.community(),
            )
            .await;
            query.channel_ids = Some(accessible_channels.to_vec());
            crate::handlers::system_channels::narrow_system_discovery(
                &mut query,
                filter,
                &named_only,
            );
            if let Some(channel) = extract_buzz_channel(raw) {
                query.custom_tag = Some(("buzz-channel".into(), channel.into()));
            }
            // SQL visibility pushdown (author-only and shared-gated kinds) before ORDER/LIMIT.
            query.reader = Some(pubkey_bytes.clone());
            crate::handlers::req::grant_group_metadata(
                &mut query,
                filter,
                &group_metadata_channels,
                &accessible_channels,
            );
            crate::handlers::req::grant_member_lists(
                &mut query,
                filter,
                &member_list_grants,
                &accessible_channels,
            );
            crate::handlers::req::grant_request_reads(
                &mut query,
                filter,
                &request_reads,
                &accessible_channels,
            );

            if crate::handlers::req::filter_fully_pushable(filter)
                && !needs_result_gated_filtering
                && !needs_shared_gate_filtering
            {
                query.limit = None;
                match state
                    .db
                    .count_events_routed(query.scope(), "bridge_count", &query)
                    .await
                {
                    Ok(n) => total += n as u64,
                    Err(e) => {
                        return Err(db_read_error("count error", &e));
                    }
                }
            } else {
                // Fallback: query a bounded candidate set + post-filter.
                crate::handlers::req::prepare_count_fallback(&mut query);
                match state
                    .db
                    .query_events_routed_bounded(query.scope(), "bridge_count_fallback", &query)
                    .await
                {
                    Ok(stored_events) => {
                        if crate::handlers::req::count_fallback_exceeded(stored_events.len()) {
                            metrics::counter!("buzz_count_fallback_rejections_total").increment(1);
                            return Err(api_error(
                                StatusCode::BAD_REQUEST,
                                "count filter requires narrower constraints",
                            ));
                        }
                        for se in stored_events {
                            if !buzz_core::filter::filters_match(std::slice::from_ref(filter), &se)
                            {
                                continue;
                            }
                            if !crate::handlers::req::event_visible_to_reader(
                                &se.event,
                                &pubkey_bytes,
                            ) {
                                continue;
                            }
                            total += 1;
                        }
                    }
                    Err(e) => {
                        return Err(db_read_error("count error", &e));
                    }
                }
            }
        }
    }

    Ok(Json(serde_json::json!({ "count": total })))
}

fn is_search_filter(raw: &Value, filter: &nostr::Filter) -> bool {
    filter.search.is_some() || extract_search_has(raw).is_ok_and(|facets| !facets.is_empty())
}

fn has_mixed_search_filters(raw_filters: &[Value], filters: &[nostr::Filter]) -> bool {
    let any_search = raw_filters
        .iter()
        .zip(filters)
        .any(|(raw, f)| is_search_filter(raw, f));
    let any_non_search = raw_filters
        .iter()
        .zip(filters)
        .any(|(raw, f)| !is_search_filter(raw, f));
    any_search && any_non_search
}

/// Decide whether a search hit should be returned to the caller.
///
/// Mirrors the WS NIP-50 path's post-filter step in `handlers/req.rs`:
/// the FTS backend receives only the kind/authors/time pushdown, so any other filter
/// constraint (`#p`, `#h`, `#e`, `#d`, `ids`, …) must be enforced here against
/// the full stored event. Without this, an authorized engram search such as
/// `{"kinds":[30174],"#p":[self]}` would leak text-matching envelopes whose
/// `#p` belongs to a different owner — the NIP-AE read gate at the filter
/// layer would be bypassed for `/query`.
///
/// `accessible_channels` is the caller's channel scope; channel-scoped hits
/// outside that set are rejected regardless of NIP-01 match.
fn search_hit_accepted(
    filter: &nostr::Filter,
    stored: &buzz_core::StoredEvent,
    accessible_channels: &[uuid::Uuid],
    reader_pubkey_hex: &str,
) -> bool {
    if !buzz_core::filter::filters_match(std::slice::from_ref(filter), stored) {
        return false;
    }
    if let Some(ch_id) = stored.channel_id {
        if !accessible_channels.contains(&ch_id) {
            return false;
        }
    }
    if !buzz_core::filter::reader_authorized_for_event(&stored.event, reader_pubkey_hex) {
        return false;
    }
    true
}

/// Later pages one search filter may read to replace the hits it drops. Each
/// is another search, so this bounds what a filter that drops nearly every hit
/// can cost; past it the page is returned short.
const MAX_SEARCH_REFILLS: u32 = 4;

/// How long after the request starts a refill may still begin. One read can
/// take as long as a whole search may (15 seconds on OpenSearch, 20 on
/// Postgres), so this keeps the relay answering before the desktop's 30
/// second request timeout; past it the page is returned short.
const SEARCH_REFILL_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

/// Handle search filters by routing to Postgres FTS, then fetching full events
/// from DB. Supports a bridge-only `page` extension over the FTS result set.
///
/// Clients take a page shorter than `limit` as the last one, so hits dropped
/// here (deleted since they were indexed, or refused by a check below) are
/// replaced from the pages that follow. A later page still returns the hits
/// taken from it, so clients drop repeats by event id.
#[allow(clippy::too_many_arguments)]
async fn handle_bridge_search(
    state: &AppState,
    raw_filters: &[Value],
    filters: &[nostr::Filter],
    implicit_channels: &[uuid::Uuid],
    named_only: &crate::handlers::system_channels::NamedOnlyChannels,
    tenant: &buzz_core::tenant::TenantContext,
    reader_pubkey_hex: &str,
    pubkey_bytes: &[u8; 32],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let started = tokio::time::Instant::now();
    let mut events: Vec<Value> = Vec::new();
    let mut seen_ids: std::collections::HashSet<[u8; 32]> = std::collections::HashSet::new();

    for (raw, filter) in raw_filters.iter().zip(filters) {
        let search_mode = extract_search_mode(raw);
        let search_page = extract_search_page(raw);
        let search_has = extract_search_has(raw)
            .map_err(|message| api_error(StatusCode::BAD_REQUEST, message))?;
        let search_text = match &filter.search {
            Some(s) if !s.is_empty() => s.clone(),
            _ if !search_has.is_empty() => String::new(),
            _ => continue,
        };

        let kinds = filter.kinds.as_ref().and_then(|ks| {
            if ks.is_empty() {
                None
            } else {
                Some(ks.iter().map(|k| k.as_u16() as i32).collect::<Vec<_>>())
            }
        });
        if !search_has.is_empty() {
            buzz_search::validate_search_has_filter(kinds.as_deref(), &search_text, search_mode)
                .map_err(|e| search_read_error("search error", &e))?;
        }

        let limit = buzz_core::filter::clamp_limit(filter.limit, 100, 500);
        if limit == 0 {
            continue;
        }
        // Implicit channels plus the readable named-only channels this filter
        // names; never another filter's.
        let accessible_channels = &*crate::handlers::system_channels::filter_channel_scope(
            filter,
            implicit_channels,
            named_only,
        );

        // Scope by channel — push the #h tag (intersected with accessible
        // channels) if present, else the community-wide scope.
        let h_tag = nostr::SingleLetterTag::lowercase(nostr::Alphabet::H);
        let filter_channel_scope =
            if let Some(vs) = filter.generic_tags.get(&h_tag).filter(|vs| !vs.is_empty()) {
                let valid: Vec<uuid::Uuid> = vs
                    .iter()
                    .filter_map(|v| v.parse::<uuid::Uuid>().ok())
                    .filter(|id| accessible_channels.contains(id))
                    .collect();
                if valid.is_empty() {
                    continue; // All #h values inaccessible — skip filter.
                }
                buzz_search::ChannelScope::Channels(valid)
            } else {
                // Bridge always includes global (channel-less) events — same
                // as WS with full scopes.
                match crate::handlers::req::build_search_channel_scope_filter(
                    accessible_channels,
                    true, // include_global
                ) {
                    Some(scope) => scope,
                    None => continue,
                }
            };

        let authors = filter.authors.as_ref().and_then(|au| {
            if au.is_empty() {
                None
            } else {
                Some(au.iter().map(|a| a.to_bytes().to_vec()).collect::<Vec<_>>())
            }
        });
        let since = filter.since.map(|s| s.as_secs() as i64);
        let until = filter.until.map(|u| u.as_secs() as i64);

        let git_reader =
            crate::handlers::req::git_metadata_reader(kinds.as_deref(), pubkey_bytes, None);
        let mut search_query = buzz_search::SearchQuery {
            community: tenant.community(),
            q: search_text,
            channel_scope: filter_channel_scope,
            kinds,
            authors,
            since,
            until,
            page: search_page,
            per_page: limit,
            mode: search_mode,
            sort: extract_search_sort(raw),
            from: extract_search_from(raw, filter)
                .map_err(|message| api_error(StatusCode::BAD_REQUEST, message))?
                .map(|kind| buzz_search::AuthorFilter {
                    kind,
                    relay: state.relay_keypair.public_key().to_bytes(),
                }),
            has: search_has,
        };

        let mut emitted: u32 = 0;
        for _ in 0..=MAX_SEARCH_REFILLS {
            let search_result = state
                .search
                .search_with_git_reader(&search_query, git_reader.clone())
                .await
                .map_err(|e| search_read_error("search error", &e))?;

            // Fetch full events by exact hit keys. Hit ids are already raw 32-byte
            // arrays from the FTS layer — no hex decode.
            let hit_keys: Vec<_> = search_result
                .hits
                .iter()
                .map(|h| (h.event_id, h.created_at))
                .collect();

            if hit_keys.is_empty() {
                break;
            }

            let stored_events = state
                .search
                .hydrate_hits(
                    &state.db,
                    Scope::Community(tenant.community()),
                    "bridge_search_hydrate",
                    &hit_keys,
                    git_reader.clone(),
                    &search_result,
                )
                .await
                .map_err(|e| db_read_error("search fetch error", &e))?;

            // Build lookup map to preserve FTS ordering.
            let event_map: std::collections::HashMap<[u8; 32], &buzz_core::StoredEvent> =
                stored_events
                    .iter()
                    .map(|ev| (ev.event.id.to_bytes(), ev))
                    .collect();

            for (id_array, _) in &hit_keys {
                if emitted >= limit {
                    break;
                }
                let stored = match event_map.get(id_array) {
                    Some(ev) => ev,
                    None => continue,
                };
                if !search_hit_accepted(filter, stored, accessible_channels, reader_pubkey_hex) {
                    continue;
                }
                // Defense-in-depth: apply the full per-event visibility gate, which
                // covers author-only kinds, the persona shared-gate (kind:30175), and
                // result-gated kinds, so no search backend's choice of kinds can
                // return an event the reader may not see.
                if !crate::handlers::req::event_visible_to_reader(&stored.event, pubkey_bytes) {
                    continue;
                }
                // Dedup across filters.
                if !seen_ids.insert(*id_array) {
                    continue;
                }
                if let Ok(v) = serde_json::to_value(&stored.event) {
                    events.push(v);
                    emitted += 1;
                }
            }

            // A short page of hits is the last one.
            if emitted >= limit
                || hit_keys.len() < limit as usize
                || started.elapsed() >= SEARCH_REFILL_WINDOW
            {
                break;
            }
            search_query.page = search_query.page.saturating_add(1);
        }
    }

    Ok(Json(Value::Array(events)))
}

/// Query parameters for the webhook trigger endpoint.
#[derive(serde::Deserialize)]
pub struct WebhookQuery {
    /// Webhook secret for authentication. Prefer the `X-Webhook-Secret` header instead.
    pub secret: Option<String>,
}

/// Webhook trigger endpoint. No user auth — the webhook secret authenticates the caller.
///
/// Prefers `X-Webhook-Secret` header over `?secret=` query param (headers aren't logged
/// by most proxies). Returns 202 Accepted; execution is async. Immediately
/// before the `workflow_runs` insert, the owner authority gate also rejects an
/// owner banned from the host-bound community.
pub async fn workflow_webhook(
    State(state): State<Arc<AppState>>,
    Path(id_str): Path<String>,
    Query(query): Query<WebhookQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let id = uuid::Uuid::parse_str(&id_str)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid workflow UUID"))?;

    // Row zero: bind this webhook to its community from the request host before
    // any tenant-scoped lookup or write. The host — not the workflow row —
    // determines the tenant: a request for community A's host may only reach
    // community A's workflows, even when the same workflow UUID also exists in
    // community B. Unmapped host, lookup failure, and a workflow that does not
    // exist in *this* community all fail closed with the same generic 404, so a
    // caller cannot probe which hosts or workflow ids exist on other tenants.
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let tenant = crate::tenant::bind_community(&*state, raw_host)
        .await
        .map_err(|_| not_found("workflow not found"))?;
    let community_id = tenant.community();

    let workflow = state
        .db
        .get_workflow(Scope::Community(community_id), id)
        .await
        .map_err(|_| not_found("workflow not found"))?;

    // Verify webhook secret. Prefer header (not logged by proxies); fall back to query param.
    // Until the caller proves the secret, every failure answers like a missing
    // workflow, so the response never reveals that the workflow exists, its
    // trigger type, or whether a secret was configured.
    let stored_secret = crate::webhook_secret::extract_secret(&workflow.definition);
    let provided_secret = headers
        .get("x-webhook-secret")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| query.secret.clone())
        .unwrap_or_default();
    if !stored_secret
        .is_some_and(|secret| crate::webhook_secret::verify_secret(&provided_secret, &secret))
    {
        tracing::warn!("webhook: missing or invalid secret for workflow {id}");
        return Err(not_found("workflow not found"));
    }

    let def: buzz_workflow::WorkflowDef = serde_json::from_value(workflow.definition.clone())
        .map_err(|e| super::internal_error(&format!("corrupt workflow definition: {e}")))?;

    if !matches!(def.trigger, buzz_workflow::TriggerDef::Webhook) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "workflow does not have a webhook trigger",
        ));
    }

    // Parse optional JSON body as trigger context.
    let body_json: Option<Value> =
        if body.is_empty() {
            None
        } else {
            Some(serde_json::from_slice(&body).map_err(|e| {
                api_error(StatusCode::BAD_REQUEST, &format!("invalid JSON body: {e}"))
            })?)
        };

    // Build trigger context from webhook body fields.
    let mut trigger_ctx = buzz_workflow::executor::TriggerContext {
        channel_id: workflow
            .channel_id
            .map(|ch| ch.to_string())
            .unwrap_or_default(),
        ..Default::default()
    };
    if let Some(Value::Object(ref map)) = body_json {
        for (k, v) in map {
            let val_str = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            trigger_ctx.webhook_fields.insert(k.clone(), val_str);
        }
    }
    let trigger_ctx_json = serde_json::to_value(&trigger_ctx).ok();

    // SEC-006: the webhook secret authenticates the *caller*, but the run
    // executes with the workflow **owner's** standing authority — so the
    // secret alone is insufficient. Immediately before run creation, reject
    // disabled/inactive workflows and recheck the owner's current channel
    // membership (and role, for exfiltration-capable definitions) and that
    // the owner is not banned. Fail closed with the same generic 404 as the
    // lookups above so a revoked-owner workflow is indistinguishable from a
    // nonexistent one.
    if !workflow.enabled || workflow.status != buzz_db::workflow::WorkflowStatus::Active {
        return Err(not_found("workflow not found"));
    }
    let Some(wf_channel_id) = workflow.channel_id else {
        // No channel scope means no channel authority to verify — fail closed.
        return Err(not_found("workflow not found"));
    };
    state
        .workflow_engine
        .check_owner_authority(community_id, wf_channel_id, &workflow.owner_pubkey, &def)
        .await
        .map_err(|_| not_found("workflow not found"))?;

    let run_id = state
        .db
        .create_workflow_run(
            workflow.scope(),
            id,
            None,
            trigger_ctx_json.as_ref(),
            &buzz_db::workflow::RunCause::Webhook,
        )
        .await
        .map_err(|e| super::internal_error(&format!("db error: {e}")))?;

    // Spawn workflow execution asynchronously.
    let engine = Arc::clone(&state.workflow_engine);
    let db = state.db.clone();
    let def_value = workflow.definition.clone();
    let workflow_scope = workflow.scope();
    let trigger_ctx_clone = trigger_ctx.clone();
    tokio::spawn(async move {
        let def: buzz_workflow::WorkflowDef = match serde_json::from_value(def_value) {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("webhook: failed to parse definition: {e}");
                if let Err(db_err) = db
                    .update_workflow_run(
                        workflow_scope,
                        run_id,
                        buzz_db::workflow::RunStatus::Failed,
                        0,
                        &serde_json::json!([]),
                        Some(buzz_db::workflow::WorkflowRunFailure {
                            code: "invalid_definition",
                            message: &format!("definition parse error: {e}"),
                        }),
                    )
                    .await
                {
                    tracing::error!("webhook: failed to mark run as failed: {db_err}");
                }
                return;
            }
        };

        let result = buzz_workflow::executor::execute_run(
            &engine,
            community_id,
            run_id,
            &def,
            &trigger_ctx_clone,
        )
        .await;
        engine
            .finalize_run(community_id, run_id, result, None)
            .await;
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "run_id": run_id.to_string(),
            "workflow_id": id.to_string(),
            "status": "pending",
        })),
    ))
}

/// If all filters target kind:20001 or kind:40902 with authors, synthesize
/// presence from Redis instead of querying the DB (ephemeral events are never
/// stored, and kind:40902 snapshots are relay-generated on demand).
///
/// Returns `None` when the filters are not a presence query (fall through to
/// the normal query path). Returns `Some(Ok(events))` when a presence snapshot
/// was produced — an empty vec is an authoritative "all offline" answer.
/// Returns `Some(Err(_))` when the backing Redis lookup failed: callers must
/// propagate that as an error response rather than a fake-empty success, so a
/// consumer cannot mistake a backend outage for an authoritative snapshot.
#[allow(clippy::type_complexity)]
async fn synthesize_presence(
    pubsub: &buzz_pubsub::PubSubManager,
    relay_keypair: &nostr::Keys,
    tenant: &buzz_core::tenant::TenantContext,
    filters: &[nostr::Filter],
) -> Option<Result<Vec<Value>, (StatusCode, Json<Value>)>> {
    use buzz_core::kind::{KIND_PRESENCE_SNAPSHOT, KIND_PRESENCE_UPDATE};

    // Only intercept if every filter targets kind:20001 or 40902 with authors.
    let mut all_pubkeys: Vec<nostr::PublicKey> = Vec::new();
    for filter in filters {
        let kinds = filter.kinds.as_ref()?;
        let only_kind = kinds.iter().next()?;
        let k = only_kind.as_u16() as u32;
        if kinds.len() != 1 || (k != KIND_PRESENCE_UPDATE && k != KIND_PRESENCE_SNAPSHOT) {
            return None;
        }
        let authors = filter.authors.as_ref()?;
        if authors.is_empty() {
            return None;
        }
        all_pubkeys.extend(authors.iter().copied());
    }

    if all_pubkeys.is_empty() {
        return Some(Ok(Vec::new()));
    }

    // Dedup pubkeys.
    all_pubkeys.sort_by_key(|pk| pk.to_hex());
    all_pubkeys.dedup();

    // Look up Redis. A lookup failure must surface as an error, not a
    // fake-empty success — otherwise a Redis outage is indistinguishable from
    // an authoritative all-offline snapshot to the consumer.
    let presence_map = match pubsub.get_presence_bulk(tenant, &all_pubkeys).await {
        Ok(map) => map,
        Err(e) => return Some(Err(internal_error(&format!("presence lookup: {e}")))),
    };

    if presence_map.is_empty() {
        return Some(Ok(Vec::new()));
    }

    // Synthesize kind:20001 events signed by the relay.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut events = Vec::with_capacity(presence_map.len());
    for (pubkey_hex, status) in &presence_map {
        // Build a synthetic event: relay-signed, content = status, p-tag = subject.
        // A build/sign failure here is an internal fault, not a "not a presence
        // query" signal, so surface it as an error rather than falling through.
        let tags = match nostr::Tag::parse(["p", pubkey_hex]) {
            Ok(tag) => vec![tag],
            Err(e) => return Some(Err(internal_error(&format!("presence tag: {e}")))),
        };
        let event = match nostr::EventBuilder::new(
            nostr::Kind::Custom(KIND_PRESENCE_UPDATE as u16),
            status,
        )
        .tags(tags)
        .custom_created_at(nostr::Timestamp::from(now))
        .sign_with_keys(relay_keypair)
        {
            Ok(event) => event,
            Err(e) => return Some(Err(internal_error(&format!("presence sign: {e}")))),
        };

        if let Ok(v) = serde_json::to_value(&event) {
            events.push(v);
        }
    }

    Some(Ok(events))
}

// ── Moderation queue reads (L6 — Quinn) ───────────────────────────────────────
//
// Mod-only structured rows (`moderation_reports`/`moderation_actions`/
// `community_bans`) are not nostr events, so they are served over dedicated
// NIP-98-authed GET endpoints rather than the REQ/`/query` path (which would
// force a synthetic event shape and thread a privileged branch onto the shared
// read hot path). Gated on `ModerationAction::ViewQueue` via the one capability
// helper — never an inline role check. Host-scoped: community from the request
// host, no channel context (queue reads are community-wide).

/// Shared prelude for a moderation read: bind tenant, verify NIP-98 GET auth,
/// replay-check, and confirm the caller may view the queue.
///
/// `raw_query` is the request's raw query string (from [`axum::extract::RawQuery`]),
/// e.g. `Some("limit=20&status=open")`. NIP-98 signs the *full* request URL, so the
/// client's `u` tag includes any query string; the expected URL reconstructed here
/// must therefore append the same query verbatim or query-bearing reads
/// (`reports?limit=…`, `audit?limit=…`) 401 on a URL mismatch. Query-less reads
/// (`restricted`) pass `None` and keep the bare-path expectation. The verbatim
/// request query is used (not a re-serialized parse) so the match stays byte-exact
/// with what the client signed regardless of param order or encoding.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
async fn authorize_moderation_read(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    path: &str,
    raw_query: Option<&str>,
) -> Result<TenantContext, Response> {
    let tenant = crate::nip_fi_shadow::bind_tenant(state, headers)
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
            .into_response()
        })?;

    let path_with_query = match raw_query {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path.to_string(),
    };
    let url = nip98_expected_url(&state.config.relay_url, &tenant, &path_with_query);
    // In NIP-FI enforce/deny-protected mode a real NIP-98 event is mandatory —
    // the X-Pubkey dev-mode fallback must never satisfy the pairing requirement.
    // [NIP-FI.md:594-607, FI-TRACE-HTTP-INGRESS]
    let nip_fi_active = crate::nip_fi_policy::mode(state, headers).await.restricts();

    // NIP-FI admission. [FI-TRACE-AUTHORITY-UNIFORM]
    let proof = crate::nip_fi_shadow::EnforcedProof::new(state, headers, "bridge");
    crate::nip_fi_shadow::observe_strict_proof(state, headers, "bridge", || {
        bridge_strict_proof(headers, "GET", &url, None, false)
    })
    .await;
    let admission = admit_nip_fi_http_on_state(state, headers, slot, || {
        proof
            .record(verify_bridge_auth(
                slot,
                headers,
                "GET",
                &url,
                None,
                state.config.require_auth_token || nip_fi_active,
            ))
            .map(|auth| auth.proof((auth.event_id_bytes, None)))
            .map_err(|e| e.into_response())
    })
    .await?;
    let mut caller = ProvenCaller::new(admission, slot, &tenant);
    caller
        .replay(state, &tenant)
        .await
        .map_err(IntoResponse::into_response)?;
    let pubkey_bytes = caller.pubkey.to_bytes().to_vec();

    // Membership and community ban, same step as the other NIP-98 routes.
    let membership = super::relay_members::enforce_relay_membership(
        state,
        &tenant,
        &pubkey_bytes,
        super::relay_members::extract_auth_tag_header(headers),
        None,
        caller.token_owner,
    )
    .await;
    caller
        .check(
            membership,
            super::relay_members::MembershipRefusal::auth_result,
        )
        .map_err(IntoResponse::into_response)?;

    // Moderator authority is this route's last admission step.
    let moderator = crate::handlers::moderation_authz::authorize_moderation_action(
        &tenant,
        state,
        &pubkey_bytes,
        None,
        crate::handlers::moderation_authz::ModerationTarget::None,
        crate::handlers::moderation_authz::ModerationAction::ViewQueue,
    )
    .await;
    caller.admit(moderator, moderation_refusal).map_err(|_| {
        api_error(
            StatusCode::FORBIDDEN,
            "restricted: moderator access required",
        )
        .into_response()
    })?;

    Ok(tenant)
}

/// A moderation authority refusal: a failed role lookup is unavailable,
/// anything else is a real role refusal.
fn moderation_refusal(e: &anyhow::Error) -> AuthResult {
    AuthResult::Denied(if e.is::<buzz_db::DbError>() {
        crate::access::AuthReason::AuthorizationUnavailable
    } else {
        crate::access::AuthReason::NotModerator
    })
}

/// Cap on rows returned by a single moderation read.
const MODERATION_READ_LIMIT: i64 = 500;

/// Optional `?status=` and `?limit=` query for moderation reads.
#[derive(serde::Deserialize, Default)]
pub struct ModerationReadQuery {
    status: Option<String>,
    limit: Option<i64>,
}

fn clamp_limit(requested: Option<i64>) -> i64 {
    requested
        .filter(|n| *n > 0)
        .map(|n| n.min(MODERATION_READ_LIMIT))
        .unwrap_or(MODERATION_READ_LIMIT)
}

/// `GET /moderation/reports` — the moderation queue (NIP-98 + mod-authz).
pub async fn moderation_reports(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let tenant = match authorize_moderation_read(
        &state,
        &slot,
        &headers,
        "/moderation/reports",
        raw_query.as_deref(),
    )
    .await
    {
        Ok(t) => t,
        Err(r) => return r,
    };
    // Parse query after admission so malformed params cannot 400 before the
    // NIP-FI gate fires.  A parse failure after admission is a caller error
    // (400), not an auth failure; defaulting silently would change query
    // semantics (e.g. drop a valid `status=` together with a bad `limit=`).
    // [FI-TRACE-HTTP-INGRESS]
    let q: ModerationReadQuery = match parse_query_or_400(raw_query.as_deref()) {
        Ok(q) => q,
        Err(e) => return e.into_response(),
    };
    match state
        .db
        .list_moderation_reports(
            Scope::Home(tenant.community()),
            q.status.as_deref(),
            clamp_limit(q.limit),
        )
        .await
    {
        Ok(rows) => Json(Value::Array(rows.iter().map(report_json).collect())).into_response(),
        Err(e) => internal_error(&format!("list reports: {e}")).into_response(),
    }
}

/// `GET /moderation/audit` — the moderation audit log (NIP-98 + mod-authz).
pub async fn moderation_audit(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let tenant = match authorize_moderation_read(
        &state,
        &slot,
        &headers,
        "/moderation/audit",
        raw_query.as_deref(),
    )
    .await
    {
        Ok(t) => t,
        Err(r) => return r,
    };
    // Parse query after admission so malformed params cannot 400 before the
    // NIP-FI gate fires.  A parse failure after admission is a caller error
    // (400), not an auth failure; defaulting silently would change query
    // semantics.  [FI-TRACE-HTTP-INGRESS]
    let q: ModerationReadQuery = match parse_query_or_400(raw_query.as_deref()) {
        Ok(q) => q,
        Err(e) => return e.into_response(),
    };
    match state
        .db
        .list_moderation_actions(Scope::Home(tenant.community()), clamp_limit(q.limit))
        .await
    {
        Ok(rows) => Json(Value::Array(rows.iter().map(action_json).collect())).into_response(),
        Err(e) => internal_error(&format!("list actions: {e}")).into_response(),
    }
}

/// `GET /moderation/restricted` — currently banned/timed-out members.
pub async fn moderation_restricted(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
) -> Response {
    let tenant =
        match authorize_moderation_read(&state, &slot, &headers, "/moderation/restricted", None)
            .await
        {
            Ok(t) => t,
            Err(r) => return r,
        };
    match state
        .db
        .list_community_restrictions(Scope::Home(tenant.community()))
        .await
    {
        Ok(rows) => Json(Value::Array(rows.iter().map(ban_json).collect())).into_response(),
        Err(e) => internal_error(&format!("list restrictions: {e}")).into_response(),
    }
}

fn report_json(r: &buzz_db::moderation::ReportRecord) -> Value {
    let (target_kind, target) = match &r.target {
        buzz_db::moderation::ReportTarget::Event(id) => ("event", hex::encode(id)),
        buzz_db::moderation::ReportTarget::Pubkey(pk) => ("pubkey", hex::encode(pk)),
        buzz_db::moderation::ReportTarget::Blob(sha) => ("blob", hex::encode(sha)),
    };
    serde_json::json!({
        "id": r.id,
        "report_event_id": hex::encode(&r.report_event_id),
        "reporter_pubkey": hex::encode(&r.reporter_pubkey),
        "target_kind": target_kind,
        "target": target,
        "channel_id": r.channel_id,
        "report_type": r.report_type,
        "note": r.note,
        "status": r.status,
        "resolved_by": r.resolved_by.as_ref().map(hex::encode),
        "resolved_at": r.resolved_at,
        "action_id": r.action_id,
        "created_at": r.created_at,
    })
}

fn action_json(a: &buzz_db::moderation::ActionRecord) -> Value {
    serde_json::json!({
        "id": a.id,
        "actor_pubkey": hex::encode(&a.actor_pubkey),
        "action": a.action,
        "target_pubkey": a.target_pubkey.as_ref().map(hex::encode),
        "target_event_id": a.target_event_id.as_ref().map(hex::encode),
        "channel_id": a.channel_id,
        "reason_code": a.reason_code,
        "public_reason": a.public_reason,
        "private_reason": a.private_reason,
        "matched_principal": a.matched_principal,
        "created_at": a.created_at,
    })
}

fn ban_json(b: &buzz_db::moderation::BanRecord) -> Value {
    serde_json::json!({
        "pubkey": hex::encode(&b.pubkey),
        "banned": b.banned,
        "ban_expires_at": b.ban_expires_at,
        "ban_reason": b.ban_reason,
        "muted_until": b.muted_until,
        "mute_reason": b.mute_reason,
        "actor_pubkey": hex::encode(&b.actor_pubkey),
        "updated_at": b.updated_at,
    })
}

#[cfg(test)]
mod moderation_refusal_tests {
    // A failed role lookup logs `authorization_unavailable`; a real role
    // refusal logs `not_moderator`.
    #[test]
    fn moderation_lookup_failure_is_unavailable() {
        use crate::access::{AuthReason, AuthResult};
        let lookup = anyhow::Error::from(buzz_db::DbError::NotFound("pool".into()));
        assert_eq!(
            super::moderation_refusal(&lookup),
            AuthResult::Denied(AuthReason::AuthorizationUnavailable)
        );
        let refused = anyhow::anyhow!("moderator access required");
        assert_eq!(
            super::moderation_refusal(&refused),
            AuthResult::Denied(AuthReason::NotModerator)
        );
    }
}

#[cfg(test)]
#[path = "artifact_postgres_tests.rs"]
mod artifact_postgres_tests;

#[cfg(test)]
#[path = "typing_postgres_tests.rs"]
mod typing_postgres_tests;

#[cfg(test)]
pub(crate) mod postgres_tests {
    use super::*;
    use nostr::{Alphabet, EventBuilder, Keys, Kind, SingleLetterTag, Tag};
    use std::sync::Mutex;

    fn redis_pool() -> buzz_pubsub::RedisConnection {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        buzz_pubsub::redis_connection(&url).expect("create redis pool")
    }

    fn fresh_tenant(host: &str) -> TenantContext {
        TenantContext::resolved(
            buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4()),
            host,
        )
    }

    /// An artifact read's summary survives a WARN-only filter on a failed
    /// request, without the search text or the artifact-only predicates.
    #[test]
    fn warn_only_artifact_read_lines_keep_the_filter_summary() {
        let raw = [serde_json::json!({
            "kinds": [9], "#h": [uuid::Uuid::nil().to_string()], "since": 10,
            "search": "secret words", "#x": ["artifact"],
        })];
        let (_, out) = crate::access::tests::capture_warn(|| {
            let caller = ProvenCaller {
                pubkey: Keys::generate().public_key(),
                event_id_bytes: fresh_nip98_event_id_bytes(),
                signed_at: None,
                token_owner: None,
                issuer: None,
                deferred_nip_fi_inputs: None,
                slot: AccessSlot::default(),
                admitted_agent: None,
                authority_only: false,
            };
            caller.read_artifact(&raw);
            caller.slot.emit("/query", 500);
        });
        assert!(!out.raw().contains("secret"), "{}", out.raw());
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert_eq!(line["level"], "WARN", "{line}");
        assert_eq!(line["filters"], 1, "{line}");
        assert_eq!(line["kinds"], "9", "{line}");
        assert!(
            line["channel_ids"].is_string() && line.get("channel_count").is_none(),
            "{line}"
        );
        assert_eq!(line["since"], 10, "{line}");
        assert_eq!(line["search"], true, "{line}");
    }

    fn fresh_nip98_event_id_bytes() -> [u8; 32] {
        EventBuilder::new(Kind::HttpAuth, "")
            .sign_with_keys(&Keys::generate())
            .expect("sign auth event")
            .id
            .to_bytes()
    }

    #[test]
    fn bridge_detects_mixed_search_and_non_search_filters() {
        let raw = vec![
            serde_json::json!({ "search": "hello" }),
            serde_json::json!({ "kinds": [1] }),
        ];
        let filters = vec![
            nostr::Filter::new().search("hello"),
            nostr::Filter::new().kind(Kind::TextNote),
        ];

        assert!(has_mixed_search_filters(&raw, &filters));

        // Standalone `search_has` (no `search` field) mixed with a non-search filter is also mixed.
        let raw_has_mixed = vec![
            serde_json::json!({ "kinds": [9], "search_has": ["link"] }),
            serde_json::json!({ "kinds": [1] }),
        ];
        let filters_has_mixed = vec![
            nostr::Filter::new().kind(Kind::Custom(9)),
            nostr::Filter::new().kind(Kind::TextNote),
        ];
        assert!(has_mixed_search_filters(&raw_has_mixed, &filters_has_mixed));
    }

    #[test]
    fn bridge_accepts_all_search_filters() {
        let raw = vec![
            serde_json::json!({ "search": "hello" }),
            serde_json::json!({ "search": "world" }),
        ];
        let filters = vec![
            nostr::Filter::new().search("hello"),
            nostr::Filter::new().search("world"),
        ];

        assert!(!has_mixed_search_filters(&raw, &filters));

        let raw_has = vec![
            serde_json::json!({ "search": "hello" }),
            serde_json::json!({ "kinds": [9], "search_has": ["code"] }),
        ];
        let filters_has = vec![
            nostr::Filter::new().search("hello"),
            nostr::Filter::new().kind(Kind::Custom(9)),
        ];
        assert!(!has_mixed_search_filters(&raw_has, &filters_has));
    }

    #[test]
    fn bridge_accepts_all_non_search_filters() {
        let raw = vec![
            serde_json::json!({ "kinds": [1] }),
            serde_json::json!({ "kinds": [0] }),
        ];
        let filters = vec![
            nostr::Filter::new().kind(Kind::TextNote),
            nostr::Filter::new().kind(Kind::Metadata),
        ];

        assert!(!has_mixed_search_filters(&raw, &filters));
    }

    /// Production-wiring seam for the Redis-outage boundary. Drives the real
    /// `synthesize_presence` with a `PubSubManager` whose pool points at a
    /// closed port, so the `get_presence_bulk` lookup fails. A presence-snapshot
    /// filter must yield `Some(Err(500))` — never `Some(Ok([]))`, which would
    /// let a consumer mistake a backend outage for an authoritative all-offline
    /// snapshot. Restoring `unwrap_or_default()` inside `synthesize_presence`
    /// turns this red (it would return `Some(Ok([]))`), which is what protects
    /// the error-mapping seam Thufir found otherwise mutation-unprotected.
    #[tokio::test]
    async fn synthesize_presence_surfaces_redis_failure_as_error_response() {
        use buzz_core::kind::KIND_PRESENCE_SNAPSHOT;

        // Pool at a closed port: get_presence_bulk's connection attempt fails.
        let dead_pool =
            buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("pool builds lazily");
        let pubsub = buzz_pubsub::PubSubManager::new("redis://127.0.0.1:1", dead_pool)
            .await
            .expect("PubSubManager::new performs no IO");
        let relay_keypair = Keys::generate();
        let tenant = fresh_tenant("relay.example");

        // A presence-snapshot query for a concrete author reaches the Redis
        // lookup (an empty author set would short-circuit to an empty snapshot).
        let filters = vec![nostr::Filter::new()
            .kind(Kind::Custom(KIND_PRESENCE_SNAPSHOT as u16))
            .author(Keys::generate().public_key())];

        let result = synthesize_presence(&pubsub, &relay_keypair, &tenant, &filters).await;

        match result {
            Some(Err((status, _))) => assert_eq!(
                status,
                StatusCode::INTERNAL_SERVER_ERROR,
                "a Redis lookup failure must surface as HTTP 500"
            ),
            other => panic!(
                "a Redis outage must yield Some(Err(500)), not a fake-empty success: {other:?}"
            ),
        }
    }

    #[test]
    fn thread_aux_query_targets_root_and_replies() {
        let tenant = fresh_tenant("relay.example");
        let targets = vec!["root".to_string(), "reply".to_string()];
        let query = build_aux_query(tenant.community(), targets.clone());

        assert_eq!(query.e_tags, Some(targets));
        assert_eq!(
            query.kinds,
            Some(WINDOW_AUX_KINDS.iter().map(|kind| *kind as i32).collect())
        );
        assert_eq!(query.limit, None);
        assert_eq!(query.until, None);
        assert_eq!(query.before_id, None);
    }

    fn aux_event(keys: &Keys, created_at: u64, content: &str) -> buzz_core::StoredEvent {
        let ev = EventBuilder::new(Kind::Custom(7), content)
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .unwrap();
        buzz_core::StoredEvent::new(ev, None)
    }

    /// Carl/#6572: a one-shot `limit=1000` aux query is newest-first, so the
    /// oldest reactions/edits/deletions past the clamp vanished. The paged
    /// drain must walk the keyset cursor until a short page and return every
    /// event exactly once.
    #[tokio::test]
    async fn query_all_pages_drains_past_the_page_clamp() {
        let keys = Keys::generate();
        // Newest-first store: 5 events, two sharing a second so the id
        // tiebreak is exercised.
        let mut store = [
            aux_event(&keys, 50, "e"),
            aux_event(&keys, 40, "d1"),
            aux_event(&keys, 40, "d2"),
            aux_event(&keys, 30, "c"),
            aux_event(&keys, 10, "a"),
        ];
        store.sort_by(|l, r| {
            r.event
                .created_at
                .cmp(&l.event.created_at)
                .then(l.event.id.cmp(&r.event.id))
        });
        let expected: Vec<_> = store.iter().map(|se| se.event.id).collect();
        let mut calls = Vec::new();

        let tenant = fresh_tenant("relay.example");
        let query = build_aux_query(tenant.community(), vec!["root".into()]);
        let mut fetch = |q: &buzz_db::EventQuery| {
            calls.push((q.limit, q.until, q.before_id.clone()));
            // Emulate `query_events_on`: `created_at < until OR
            // (created_at = until AND id > before_id)`, newest-first, limit.
            let page: Vec<_> = store
                .iter()
                .filter(|se| match (q.until, q.before_id.as_deref()) {
                    (Some(until), Some(before)) => {
                        let ts = se.event.created_at.as_secs() as i64;
                        ts < until.timestamp()
                            || (ts == until.timestamp()
                                && se.event.id.as_bytes().as_slice() > before)
                    }
                    _ => true,
                })
                .take(q.limit.unwrap() as usize)
                .cloned()
                .collect();
            page
        };
        let events = query_all_pages(query, 2, &mut AuxReader::Fake(&mut fetch))
            .await
            .unwrap();

        assert_eq!(
            events.iter().map(|se| se.event.id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(calls.len(), 3, "2 full pages + 1 short page");
        assert!(calls.iter().all(|(limit, _, _)| *limit == Some(2)));
        assert_eq!(calls[0].1, None);
        // Second page resumes from the last row of the first (ts 40, larger id).
        assert_eq!(calls[1].1.unwrap().timestamp(), 40);
        assert_eq!(
            calls[1].2.as_deref(),
            Some(store[1].event.id.as_bytes().as_slice())
        );
        assert_eq!(calls[2].1.unwrap().timestamp(), 30);
    }

    #[tokio::test]
    async fn query_all_pages_stops_at_one_short_page() {
        let tenant = fresh_tenant("relay.example");
        let query = build_aux_query(tenant.community(), vec!["root".into()]);
        let mut calls = 0;
        let mut fetch = |_q: &buzz_db::EventQuery| {
            calls += 1;
            Vec::new()
        };
        let events = query_all_pages(query, 1000, &mut AuxReader::Fake(&mut fetch))
            .await
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(calls, 1);
    }

    #[test]
    fn bridge_search_mode_extension_defaults_to_full_text() {
        assert_eq!(
            extract_search_mode(&serde_json::json!({ "search": "pro" })),
            buzz_search::SearchMode::FullText
        );
        assert_eq!(
            extract_search_mode(&serde_json::json!({ "search": "pro", "search_mode": "word" })),
            buzz_search::SearchMode::FullText
        );
    }

    #[test]
    fn bridge_search_sort_extension_selects_newest_only_when_named() {
        for (raw, expected) in [
            (
                serde_json::json!({ "search": "pro" }),
                buzz_search::SearchSort::Relevance,
            ),
            (
                serde_json::json!({ "search": "pro", "search_sort": "oldest" }),
                buzz_search::SearchSort::Relevance,
            ),
            (
                serde_json::json!({ "search": "pro", "search_sort": "newest" }),
                buzz_search::SearchSort::Newest,
            ),
        ] {
            assert_eq!(extract_search_sort(&raw), expected);
        }
    }

    #[test]
    fn bridge_search_from_extension_is_refused_rather_than_dropped() {
        use buzz_search::AuthorKind::{Agent, Person};
        for (raw, expected) in [
            (serde_json::json!({ "search": "pro" }), Ok(None)),
            (
                serde_json::json!({ "search": "pro", "search_from": "people" }),
                Ok(Some(Person)),
            ),
            (
                serde_json::json!({ "search": "pro", "search_from": "agents" }),
                Ok(Some(Agent)),
            ),
            (
                serde_json::json!({ "search": "pro", "search_from": "humans" }),
                Err("search_from must be \"people\" or \"agents\""),
            ),
            (
                serde_json::json!({ "search": "pro", "search_from": true }),
                Err("search_from must be \"people\" or \"agents\""),
            ),
            (
                serde_json::json!({ "kinds": [9], "search_from": "people" }),
                Err("search_from needs search text"),
            ),
            (
                serde_json::json!({ "search": "", "search_from": "people" }),
                Err("search_from needs search text"),
            ),
            (
                serde_json::json!({ "kinds": [9], "search_has": ["link"], "search_from": "people" }),
                Ok(Some(Person)),
            ),
        ] {
            let filter: nostr::Filter = serde_json::from_value(raw.clone()).expect("filter");
            assert_eq!(extract_search_from(&raw, &filter), expected, "{raw}");
        }
    }

    #[test]
    fn bridge_search_has_extension_validates_and_deduplicates() {
        use buzz_search::SearchHas::{Code, File, Image, Link, Media, Video};
        for (raw, expected) in [
            (serde_json::json!({ "search": "pro" }), Ok(vec![])),
            (
                serde_json::json!({ "search": "pro", "search_has": null }),
                Ok(vec![]),
            ),
            (
                serde_json::json!({ "search": "pro", "search_has": [] }),
                Ok(vec![]),
            ),
            (
                serde_json::json!({
                    "kinds": [9],
                    "search_has": ["link", "media", "image", "video", "file", "code", "link"]
                }),
                Ok(vec![Link, Media, Image, Video, File, Code]),
            ),
            (
                serde_json::json!({ "kinds": [9], "search_has": "link" }),
                Err("search_has must be an array of strings"),
            ),
            (
                serde_json::json!({ "kinds": [9], "search_has": ["audio"] }),
                Err(
                    "search_has values must be \"link\", \"media\", \"image\", \"video\", \"file\", or \"code\"",
                ),
            ),
            (
                serde_json::json!({ "kinds": [9], "search_has": [123] }),
                Err(
                    "search_has values must be \"link\", \"media\", \"image\", \"video\", \"file\", or \"code\"",
                ),
            ),
        ] {
            assert_eq!(extract_search_has(&raw), expected, "{raw}");
        }
    }

    #[test]
    fn bridge_search_mode_extension_accepts_prefix_snake_or_camel_case() {
        assert_eq!(
            extract_search_mode(&serde_json::json!({ "search": "pro", "search_mode": "prefix" })),
            buzz_search::SearchMode::Prefix
        );
        assert_eq!(
            extract_search_mode(&serde_json::json!({ "search": "pro", "searchMode": "prefix" })),
            buzz_search::SearchMode::Prefix
        );
    }

    /// Attack 3 proof: two stateless relay pods sharing Redis must share one
    /// community-scoped NIP-98 seen-set. Pod A's first claim succeeds; pod B's
    /// replay of the same event id in the same community is rejected. The same
    /// id in a different community still succeeds, proving the key is scoped by
    /// server-resolved tenant rather than global process memory.
    async fn nip98_replay_guard_rejects_cross_pod_replay_on_bridge_path() {
        let pool = redis_pool();
        let pod_a = buzz_pubsub::RedisNip98ReplayGuard::new(pool.clone());
        let pod_b = buzz_pubsub::RedisNip98ReplayGuard::new(pool);
        let tenant_a = fresh_tenant("relay-a.example");
        let tenant_b = fresh_tenant("relay-b.example");
        let event_id_bytes = fresh_nip98_event_id_bytes();

        check_nip98_replay_with_guard(&pod_a, &tenant_a, event_id_bytes)
            .await
            .expect("first pod should claim fresh NIP-98 event id");

        let rejection = check_nip98_replay_with_guard(&pod_b, &tenant_a, event_id_bytes)
            .await
            .expect_err("second pod must reject same-community replay");
        assert_eq!(rejection, ReplayRejection::Replayed);

        check_nip98_replay_with_guard(&pod_b, &tenant_b, event_id_bytes)
            .await
            .expect("same event id in a different community uses a distinct seen-set");
    }

    /// Attack 3 same-pod regression guard: replacing the process-local moka
    /// cache with a shared Redis seen-set must not weaken same-pod replay
    /// rejection. A single guard instance, called twice with the same
    /// `TenantContext` and the same event id, MUST reject the second call.
    /// Bites if `try_mark`'s admit/reject mapping is reversed or no-op'd.
    async fn nip98_replay_guard_rejects_same_pod_same_community_replay() {
        let pool = redis_pool();
        let pod = buzz_pubsub::RedisNip98ReplayGuard::new(pool);
        let tenant = fresh_tenant("relay-a.example");
        let event_id_bytes = fresh_nip98_event_id_bytes();

        check_nip98_replay_with_guard(&pod, &tenant, event_id_bytes)
            .await
            .expect("first claim on a fresh event id must succeed");

        let rejection = check_nip98_replay_with_guard(&pod, &tenant, event_id_bytes)
            .await
            .expect_err("same-pod replay of the same id+community must reject");
        assert_eq!(rejection, ReplayRejection::Replayed);
    }

    /// Replay guard returning a fixed answer, for access-line tests.
    struct FixedReplayGuard(Option<bool>);

    impl Nip98ReplayGuard for FixedReplayGuard {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            _event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            let answer = self.0;
            Box::pin(async move {
                answer.ok_or_else(|| buzz_auth::AuthError::Internal("simulated outage".into()))
            })
        }
    }

    /// Drive one request's note through the replay step the way
    /// [`ProvenCaller`] does, then write its line as the layer would.
    async fn replay_auth_lines(answer: Option<bool>) -> Vec<serde_json::Value> {
        let (_guard, out) = crate::access::tests::capture_scoped();
        let tenant = fresh_tenant("relay-a.example");
        let slot = AccessSlot::default();
        slot.attempt(
            crate::access::AuthMethod::Nip98,
            Some(Keys::generate().public_key()),
            true,
        );
        slot.in_community(tenant.community());
        let checked = slot.gate(
            check_nip98_replay_with_guard(
                &FixedReplayGuard(answer),
                &tenant,
                fresh_nip98_event_id_bytes(),
            )
            .await,
            ReplayRejection::auth_result,
        );
        assert!(out.lines().is_empty(), "only the layer writes the line");
        slot.emit("/query", if checked.is_ok() { 200 } else { 401 });
        out.lines()
    }

    /// Replay never decides success on its own: a refusal is final, and a
    /// pass leaves the decision to the later admission steps (here none
    /// run, so the line stays `undecided`).
    #[tokio::test(flavor = "current_thread")]
    async fn nip98_replay_check_logs_only_its_refusal() {
        for (answer, outcome, reason) in [
            (Some(true), "undecided", None),
            (Some(false), "failed", Some("nip98_replay")),
            (None, "denied", Some("replay_check_unavailable")),
        ] {
            let lines = replay_auth_lines(answer).await;
            assert_eq!(lines.len(), 1, "{answer:?}: {lines:?}");
            let line = &lines[0];
            assert_eq!(line["event"], "http");
            assert_eq!(line["method"], "nip98");
            assert_eq!(line["outcome"], outcome);
            assert_eq!(line["reason"].as_str(), reason);
            assert_eq!(line["route"], "/query");
            assert!(line["community"].is_string());
            assert!(!line.to_string().contains("simulated outage"));
        }
    }

    mod external_infra_redis_tests {
        #[tokio::test]
        #[ignore = "requires Redis"]
        async fn nip98_replay_guard_rejects_cross_pod_replay_on_bridge_path() {
            super::nip98_replay_guard_rejects_cross_pod_replay_on_bridge_path().await;
        }

        #[tokio::test]
        #[ignore = "requires Redis"]
        async fn nip98_replay_guard_rejects_same_pod_same_community_replay() {
            super::nip98_replay_guard_rejects_same_pod_same_community_replay().await;
        }
    }

    /// Attack 3 fail-closed guard: a stateless worker that loses Redis MUST
    /// reject the request, never admit it. The shared seen-set is the
    /// freshness fence; degrading to "best effort, allow on error" forfeits
    /// the proof (per the `Nip98ReplayGuard` trait contract,
    /// `buzz-auth/src/nip98_replay.rs:70-73`).
    ///
    /// This test does not require Redis — it injects a guard that always
    /// returns `Err`, exercising the `Err =>` arm in
    /// `check_nip98_replay_with_guard` directly. Bites if the arm is changed
    /// to admit (`Ok(())` / `Ok(true)`) instead of returning 401.
    #[tokio::test]
    async fn nip98_replay_check_fails_closed_when_guard_errors() {
        use buzz_auth::AuthError;
        use nostr::EventId;
        use std::future::Future;
        use std::pin::Pin;

        struct AlwaysErrGuard;
        impl Nip98ReplayGuard for AlwaysErrGuard {
            fn try_mark_in_scope<'a>(
                &'a self,
                _scope: &'a str,
                _event_id: &'a EventId,
                _ttl_secs: u64,
            ) -> Pin<Box<dyn Future<Output = Result<bool, AuthError>> + Send + 'a>> {
                Box::pin(async {
                    Err(AuthError::Internal(
                        "simulated Redis pool acquire failure".into(),
                    ))
                })
            }
        }

        let guard = AlwaysErrGuard;
        let tenant = fresh_tenant("relay-a.example");
        let event_id_bytes = fresh_nip98_event_id_bytes();

        let rejection = check_nip98_replay_with_guard(&guard, &tenant, event_id_bytes)
            .await
            .expect_err("guard error MUST fail closed, never admit");
        assert_eq!(rejection, ReplayRejection::Unavailable);
        let (status, body) = <(StatusCode, Json<Value>)>::from(rejection);
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "fail-closed must return 401"
        );
        let msg = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            msg.contains("replay check unavailable"),
            "fail-closed body must carry the unavailable signal so callers can \
             distinguish unavailability from replay; got body = {body:?}"
        );
    }

    /// Build a signed NIP-98 event JSON string for `url` + `method`, mirroring
    /// `buzz_auth::nip98::tests::make_nip98_event` so the bridge tests don't
    /// reach into buzz-auth's test scope.
    fn build_nip98_event_json(keys: &Keys, url: &str, method: &str) -> String {
        let tags = vec![
            Tag::parse(["u", url]).expect("u tag"),
            Tag::parse(["method", method]).expect("method tag"),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign NIP-98 event");
        serde_json::to_string(&event).expect("serialize")
    }

    /// Build a `HeaderMap` with the NIP-98 event base64-encoded in
    /// `Authorization: Nostr <base64>`, matching the production bridge auth
    /// header shape.
    fn nip98_auth_headers(event_json: &str) -> axum::http::HeaderMap {
        use base64::engine::general_purpose::STANDARD as BASE64;
        let mut headers = axum::http::HeaderMap::new();
        let value = format!("Nostr {}", BASE64.encode(event_json.as_bytes()));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            value.parse().expect("valid header value"),
        );
        headers
    }

    /// Row 44 obligation: a NIP-98 event signed against community A's host
    /// MUST be rejected at the bridge when the request resolves to community
    /// B's host. The conformance text in `docs/multi-tenant-conformance.md`
    /// states: "NIP-98 `u` URL host must match `req.community`". Before this
    /// gap closed, `expected_url` was derived from `state.config.relay_url`
    /// (one static string per deployment), so any request to *any* host on a
    /// multi-tenant deployment would verify against community A's URL — both
    /// admitting cross-host forgeries (event signed for A presented at B) and
    /// rejecting every legitimate request whose community host wasn't the
    /// single configured one.
    ///
    /// This test bites if `nip98_expected_url` is reverted to use
    /// `config.relay_url`'s host (the original `canonical_url` behavior).
    #[test]
    fn verify_bridge_auth_rejects_nip98_event_signed_for_wrong_communitys_host() {
        let keys = Keys::generate();
        // Client signs an event for community A's host, then presents it at a
        // request whose `Host` header resolved to community B.
        let signed_url = "https://host-a.example/events";
        let event_json = build_nip98_event_json(&keys, signed_url, "POST");
        let headers = nip98_auth_headers(&event_json);

        let config_relay_url = "wss://host-a.example"; // doesn't matter — only used for scheme.
        let tenant_b = fresh_tenant("host-b.example");
        let expected_url = nip98_expected_url(config_relay_url, &tenant_b, "/events");

        let (status, body) = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "POST",
            &expected_url,
            Some(b""),
            true,
        )
        .expect_err(
            "cross-host NIP-98 event MUST be rejected — row 44: `u` URL host \
                 must match req.community",
        );
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "cross-host rejection must be a 401, not silently admitted"
        );
        let msg = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            msg.contains("URL mismatch"),
            "rejection must carry the URL-mismatch signal so callers can \
             distinguish it from other auth failures; got body = {body:?}"
        );
    }

    #[test]
    fn verify_bridge_auth_can_require_payload_tag_for_json_body_endpoints() {
        let keys = Keys::generate();
        let signed_url = "https://host-a.example/operator/communities";
        let event_json = build_nip98_event_json(&keys, signed_url, "POST");
        let headers = nip98_auth_headers(&event_json);

        let (status, body) = verify_bridge_auth_with_options(
            &crate::access::AccessSlot::default(),
            &headers,
            "POST",
            signed_url,
            Some(br#"{"host":"created.example"}"#),
            true,
            true,
        )
        .expect_err("body-bearing operator requests must require a payload tag");

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let msg = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            msg.contains("missing payload tag"),
            "rejection should explain the payload binding failure; got body = {body:?}"
        );
    }

    /// Positive control for the cross-host test: a NIP-98 event signed for
    /// host A MUST be accepted at a request whose tenant resolved to host A.
    /// Without this, the cross-host test could be passing vacuously (e.g. if
    /// `nip98_expected_url` always produced a URL no event could match).
    #[test]
    fn verify_bridge_auth_accepts_nip98_event_signed_for_matching_host() {
        let keys = Keys::generate();
        let signed_url = "https://host-a.example/events";
        let event_json = build_nip98_event_json(&keys, signed_url, "POST");
        let headers = nip98_auth_headers(&event_json);

        // Configured relay URL deliberately differs in host from the request's
        // tenant host — proving the helper uses `tenant.host()`, not the config.
        let config_relay_url = "wss://other-config-host.example";
        let tenant_a = fresh_tenant("host-a.example");
        let expected_url = nip98_expected_url(config_relay_url, &tenant_a, "/events");

        let VerifiedBridgeAuth {
            pubkey,
            signed_created_at,
            ..
        } = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "POST",
            &expected_url,
            Some(b""),
            true,
        )
        .expect("matching-host NIP-98 event must verify");
        assert_eq!(
            pubkey,
            keys.public_key(),
            "returned pubkey must be the signer's"
        );
        assert!(
            signed_created_at.is_some(),
            "verified NIP-98 auth must retain its signed timestamp"
        );
    }

    /// Mirror of the query-reconstruction `authorize_moderation_read` performs
    /// before calling [`nip98_expected_url`], so the tests below pin the exact
    /// seam without a DB harness. Kept in lockstep with the production match arm.
    fn moderation_read_expected_url(
        config_relay_url: &str,
        tenant: &TenantContext,
        path: &str,
        raw_query: Option<&str>,
    ) -> String {
        let path_with_query = match raw_query {
            Some(q) if !q.is_empty() => format!("{path}?{q}"),
            _ => path.to_string(),
        };
        nip98_expected_url(config_relay_url, tenant, &path_with_query)
    }

    /// L7 read-auth blocker (Wren, #1591 sweep): the CLI signs the *full*
    /// request URL — including `?limit=…&status=…` — but the relay used to
    /// reconstruct the expected URL from the bare path only, so
    /// `buzz moderation reports` / `audit` 401'd on a NIP-98 URL mismatch in
    /// normal use. This pins that a query-bearing GET verifies iff the expected
    /// URL carries the same query verbatim. Bites if the query is ever dropped
    /// from `authorize_moderation_read`'s expected-URL reconstruction.
    #[test]
    fn moderation_read_query_bearing_nip98_event_verifies_with_matching_query() {
        let keys = Keys::generate();
        // CLI signs the URL it actually requests, query and all.
        let signed_url = "https://host-a.example/moderation/reports?limit=20&status=open";
        let event_json = build_nip98_event_json(&keys, signed_url, "GET");
        let headers = nip98_auth_headers(&event_json);

        let tenant_a = fresh_tenant("host-a.example");
        let expected_url = moderation_read_expected_url(
            "wss://config-host.example",
            &tenant_a,
            "/moderation/reports",
            Some("limit=20&status=open"),
        );

        let VerifiedBridgeAuth { pubkey, .. } = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "GET",
            &expected_url,
            None,
            true,
        )
        .expect("query-bearing moderation read must verify against the same query");
        assert_eq!(pubkey, keys.public_key());
    }

    /// Anti-regression control proving the fix is load-bearing: the same
    /// query-bearing event MUST be rejected when the expected URL omits the
    /// query — the pre-fix behavior. If this ever passes, the relay has
    /// silently reverted to bare-path reconstruction.
    #[test]
    fn moderation_read_query_bearing_nip98_event_rejected_against_bare_path() {
        let keys = Keys::generate();
        let signed_url = "https://host-a.example/moderation/reports?limit=20&status=open";
        let event_json = build_nip98_event_json(&keys, signed_url, "GET");
        let headers = nip98_auth_headers(&event_json);

        let tenant_a = fresh_tenant("host-a.example");
        // No query — the broken pre-fix reconstruction.
        let bare_url = moderation_read_expected_url(
            "wss://config-host.example",
            &tenant_a,
            "/moderation/reports",
            None,
        );

        let (status, body) = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "GET",
            &bare_url,
            None,
            true,
        )
        .expect_err("query-signed event MUST NOT match a bare-path expected URL");
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let msg = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(
            msg.contains("URL mismatch"),
            "rejection must be a URL mismatch; got body = {body:?}"
        );
    }

    /// `audit?limit=20` — the second query-bearing read path — verifies the
    /// same way. Pins that the reconstruction is generic over the path, not
    /// special-cased to `reports`.
    #[test]
    fn moderation_read_audit_query_bearing_nip98_event_verifies() {
        let keys = Keys::generate();
        let signed_url = "https://host-a.example/moderation/audit?limit=20";
        let event_json = build_nip98_event_json(&keys, signed_url, "GET");
        let headers = nip98_auth_headers(&event_json);

        let tenant_a = fresh_tenant("host-a.example");
        let expected_url = moderation_read_expected_url(
            "wss://config-host.example",
            &tenant_a,
            "/moderation/audit",
            Some("limit=20"),
        );

        let VerifiedBridgeAuth { pubkey, .. } = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "GET",
            &expected_url,
            None,
            true,
        )
        .expect("audit query-bearing read must verify");
        assert_eq!(pubkey, keys.public_key());
    }

    /// `restricted` has no query and passes `None`, so its expected URL stays
    /// the bare path — a query-less signed event verifies. Pins Wren's
    /// "preserve restricted no-query behavior" checklist item.
    #[test]
    fn moderation_read_restricted_no_query_still_verifies() {
        let keys = Keys::generate();
        let signed_url = "https://host-a.example/moderation/restricted";
        let event_json = build_nip98_event_json(&keys, signed_url, "GET");
        let headers = nip98_auth_headers(&event_json);

        let tenant_a = fresh_tenant("host-a.example");
        let expected_url = moderation_read_expected_url(
            "wss://config-host.example",
            &tenant_a,
            "/moderation/restricted",
            None,
        );
        assert_eq!(expected_url, "https://host-a.example/moderation/restricted");

        let VerifiedBridgeAuth { pubkey, .. } = verify_bridge_auth(
            &crate::access::AccessSlot::default(),
            &headers,
            "GET",
            &expected_url,
            None,
            true,
        )
        .expect("query-less restricted read must verify against the bare path");
        assert_eq!(pubkey, keys.public_key());
    }

    /// `nip98_expected_url` derives host from `tenant`, not from
    /// `config_relay_url`. Pin both directions: changing the tenant's host
    /// changes the output; changing the config's host does NOT.
    #[test]
    fn nip98_expected_url_uses_tenant_host_not_config_host() {
        let tenant_a = fresh_tenant("host-a.example");
        let tenant_b = fresh_tenant("host-b.example");

        let url_a = nip98_expected_url("wss://config-host.example", &tenant_a, "/events");
        let url_b = nip98_expected_url("wss://config-host.example", &tenant_b, "/events");
        assert_eq!(url_a, "https://host-a.example/events");
        assert_eq!(url_b, "https://host-b.example/events");

        // Same tenant, two different config hosts → output is identical.
        // (If config-host ever leaked into the URL, this assertion would bite.)
        let url_a_alt_config =
            nip98_expected_url("wss://different-config.example", &tenant_a, "/events");
        assert_eq!(
            url_a, url_a_alt_config,
            "config-relay-url's host MUST NOT influence the NIP-98 expected URL — \
             only its scheme contributes"
        );
    }

    /// `nip98_expected_url` derives scheme from `config_relay_url`'s prefix:
    /// `wss://` → `https`, everything else → `http`. Deployments that run
    /// `ws://` in dev/test still need a NIP-98 URL the client can sign against.
    #[test]
    fn nip98_expected_url_derives_scheme_from_config() {
        let tenant = fresh_tenant("host-a.example");
        assert_eq!(
            nip98_expected_url("wss://config.example", &tenant, "/events"),
            "https://host-a.example/events",
            "wss:// production config → https:// URL"
        );
        assert_eq!(
            nip98_expected_url("ws://config.example", &tenant, "/events"),
            "http://host-a.example/events",
            "ws:// dev config → http:// URL"
        );
    }

    // ----- NIP-42 host-binding tests (sibling of NIP-98 row 44 obligation) -----

    /// Sign a NIP-42 AUTH event with `relay` tag = `relay_url`, then verify
    /// it against `expected_relay_url`. Returns the `verify_nip42_event` result.
    fn verify_nip42_with_urls(
        challenge: &str,
        signed_relay_url: &str,
        expected_relay_url: &str,
    ) -> Result<(), buzz_auth::AuthError> {
        let keys = Keys::generate();
        let parsed = nostr::RelayUrl::parse(signed_relay_url).expect("valid relay url");
        let event = EventBuilder::auth(challenge, parsed)
            .sign_with_keys(&keys)
            .expect("sign auth event");
        buzz_auth::nip42::verify_nip42_event(&event, challenge, expected_relay_url)
    }

    /// Row 44 obligation (WS side): a NIP-42 AUTH event signed against
    /// community A's host MUST be rejected on a connection whose tenant
    /// resolved to community B's host. Before this gap closed, `handle_auth`
    /// verified against `state.config.relay_url` (one static string per
    /// deployment), so a token-of-A presented on B's connection would pass —
    /// the cross-host hole `nip98_expected_url` already closed on the HTTP
    /// side, mirrored here on the WS side.
    ///
    /// Scenario: a multi-tenant deployment whose `config.relay_url` is set to
    /// community A's host (a realistic accident — config can only hold one
    /// host). An attacker on a B-bound connection signs an AUTH event matching
    /// that config URL (publicly knowable). Pre-fix: expected = config = A's
    /// URL = the signed URL → ACCEPT (cross-host hole). Post-fix: expected
    /// derives from `tenant.host() = B` ≠ signed (A) → REJECT.
    ///
    /// This test bites if `nip42_expected_relay_url` is reverted to return
    /// `config.relay_url` verbatim — the exact regression the helper guards.
    #[test]
    fn verify_nip42_rejects_event_signed_for_wrong_communitys_host() {
        let challenge = "fixed-challenge-for-test";
        // Config URL is A's host (deployment-wide static), and the attacker
        // signs an AUTH event with that same URL. Both are knowable to the
        // attacker. Connection arrived at community B.
        let config_relay_url = "ws://host-a.example:3100";
        let signed_relay_url = "ws://host-a.example:3100";
        let tenant_b = fresh_tenant("host-b.example:3100");
        let expected = nip42_expected_relay_url(config_relay_url, &tenant_b);

        let err = verify_nip42_with_urls(challenge, signed_relay_url, &expected).expect_err(
            "cross-host NIP-42 AUTH event MUST be rejected — row 44 sibling: \
             `relay` URL host must match the per-tenant host, NOT the \
             deployment-wide config URL",
        );
        assert!(
            matches!(err, buzz_auth::AuthError::RelayUrlMismatch),
            "rejection must carry RelayUrlMismatch (not a generic failure) so \
             callers can distinguish it from other auth failures; got {err:?}"
        );
    }

    /// Positive control: a NIP-42 AUTH event signed for host A MUST be
    /// accepted on a connection whose tenant resolved to host A. Without
    /// this, the cross-host test could be passing vacuously (e.g. if
    /// `nip42_expected_relay_url` always produced a URL no event could match).
    #[test]
    fn verify_nip42_accepts_event_signed_for_matching_host() {
        let challenge = "fixed-challenge-for-test";
        let signed_relay_url = "ws://host-a.example:3100";
        // Configured relay URL deliberately differs in host from the tenant's
        // host — proving the helper uses `tenant.host()`, not the config.
        let config_relay_url = "ws://other-config-host.example";
        let tenant_a = fresh_tenant("host-a.example:3100");
        let expected = nip42_expected_relay_url(config_relay_url, &tenant_a);

        verify_nip42_with_urls(challenge, signed_relay_url, &expected)
            .expect("matching-host NIP-42 AUTH event must verify");
    }

    /// `nip42_expected_relay_url` derives host from `tenant`, not from
    /// `config_relay_url`. Pin both directions: changing the tenant's host
    /// changes the output; changing the config's host does NOT.
    #[test]
    fn nip42_expected_relay_url_uses_tenant_host_not_config_host() {
        let tenant_a = fresh_tenant("host-a.example:3100");
        let tenant_b = fresh_tenant("host-b.example:3100");

        let url_a = nip42_expected_relay_url("ws://config-host.example", &tenant_a);
        let url_b = nip42_expected_relay_url("ws://config-host.example", &tenant_b);
        assert_eq!(url_a, "ws://host-a.example:3100");
        assert_eq!(url_b, "ws://host-b.example:3100");

        // Same tenant, two different config hosts → output is identical.
        // (If config-host ever leaked into the URL, this assertion would bite —
        // catches the exact "reverted to config host" regression.)
        let url_a_alt_config = nip42_expected_relay_url("ws://different-config.example", &tenant_a);
        assert_eq!(
            url_a, url_a_alt_config,
            "config-relay-url's host MUST NOT influence the NIP-42 expected URL — \
             only its scheme contributes"
        );
    }

    /// `nip42_expected_relay_url` derives scheme from `config_relay_url`'s
    /// prefix: `wss://` → `wss`, everything else → `ws`. Deployments that run
    /// `ws://` in dev/test must produce a `ws://` URL that matches what
    /// tungstenite clients put in the AUTH event's `relay` tag.
    #[test]
    fn nip42_expected_relay_url_derives_scheme_from_config() {
        let tenant = fresh_tenant("host-a.example:3100");
        assert_eq!(
            nip42_expected_relay_url("wss://config.example", &tenant),
            "wss://host-a.example:3100",
            "wss:// production config → wss:// URL"
        );
        assert_eq!(
            nip42_expected_relay_url("ws://config.example", &tenant),
            "ws://host-a.example:3100",
            "ws:// dev config → ws:// URL"
        );
    }

    /// Build a kind:30174 engram envelope authored by `agent`, tagged with `owner`.
    fn engram_envelope(agent: &Keys, owner_hex: &str) -> buzz_core::StoredEvent {
        let d_tag = Tag::custom(
            nostr::TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::D)),
            ["abcd1234"],
        );
        let p_tag = Tag::custom(
            nostr::TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::P)),
            [owner_hex],
        );
        let ev = EventBuilder::new(Kind::Custom(30174), "engram body")
            .tags([d_tag, p_tag])
            .sign_with_keys(agent)
            .expect("sign engram");
        buzz_core::StoredEvent::new(ev, None)
    }

    /// Regression test for the NIP-AE `/query` search leak (PR #593 review).
    ///
    /// Setup: two engram envelopes by different agents for different owners.
    /// An authorized search for `{kinds:[30174], #p:[owner_a]}` would be
    /// approved by the engram gate (owner_a is querying engrams addressed to
    /// them). The FTS pushdown only carries `kind:=[30174]`, so the
    /// envelope for owner_b can come back as a text-match hit. The post-filter
    /// in `search_hit_accepted` must reject it.
    #[test]
    fn search_hit_rejects_envelope_with_mismatched_p_tag() {
        let agent_a = Keys::generate();
        let agent_b = Keys::generate();
        let owner_a = Keys::generate().public_key().to_hex();
        let owner_b = Keys::generate().public_key().to_hex();

        let env_for_a = engram_envelope(&agent_a, &owner_a);
        let env_for_b = engram_envelope(&agent_b, &owner_b);

        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let filter = nostr::Filter::new()
            .kind(Kind::Custom(30174))
            .custom_tags(p_tag, [&owner_a]);

        // 30174 is not owner-gated, so any reader hex is fine here.
        let reader = Keys::generate().public_key().to_hex();
        assert!(
            search_hit_accepted(&filter, &env_for_a, &[], &reader),
            "envelope addressed to owner_a must be returned"
        );
        assert!(
            !search_hit_accepted(&filter, &env_for_b, &[], &reader),
            "envelope addressed to owner_b must NOT be returned for a #p=[owner_a] search"
        );
    }

    /// `authors=[agent_a]` search must not return an envelope authored by agent_b,
    /// even if the FTS text match would otherwise surface it. (The FTS query does
    /// carry an `authors` pushdown today, so this is defence-in-depth; mirroring
    /// the WS contract.)
    #[test]
    fn search_hit_rejects_event_with_mismatched_author() {
        let agent_a = Keys::generate();
        let agent_b = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();

        let env_a = engram_envelope(&agent_a, &owner);
        let env_b = engram_envelope(&agent_b, &owner);

        let filter = nostr::Filter::new()
            .kind(Kind::Custom(30174))
            .author(agent_a.public_key());

        let reader = Keys::generate().public_key().to_hex();
        assert!(search_hit_accepted(&filter, &env_a, &[], &reader));
        assert!(
            !search_hit_accepted(&filter, &env_b, &[], &reader),
            "authors=[agent_a] search must not return events authored by agent_b"
        );
    }

    /// Channel-scoped events outside the caller's accessible-channel set are
    /// rejected by the post-filter regardless of NIP-01 match.
    #[test]
    fn search_hit_rejects_inaccessible_channel() {
        let agent = Keys::generate();
        let owner = Keys::generate().public_key().to_hex();
        let mut stored = engram_envelope(&agent, &owner);
        let scoped_channel = uuid::Uuid::new_v4();
        stored.channel_id = Some(scoped_channel);

        let p_tag = SingleLetterTag::lowercase(Alphabet::P);
        let filter = nostr::Filter::new()
            .kind(Kind::Custom(30174))
            .custom_tags(p_tag, [&owner]);

        let reader = Keys::generate().public_key().to_hex();
        assert!(
            !search_hit_accepted(&filter, &stored, &[], &reader),
            "channel-scoped hit must be rejected when caller has no channel access"
        );
        assert!(
            search_hit_accepted(&filter, &stored, &[scoped_channel], &reader),
            "channel-scoped hit must be accepted when caller has access to that channel"
        );
    }

    #[test]
    fn extract_buzz_channel_requires_one_string_value() {
        assert_eq!(
            extract_buzz_channel(&serde_json::json!({"#buzz-channel": ["channel-a"]})),
            Some("channel-a")
        );
        assert_eq!(
            extract_buzz_channel(&serde_json::json!({"#buzz-channel": ["channel-a", "channel-b"]})),
            None
        );
        assert_eq!(
            extract_buzz_channel(&serde_json::json!({"#buzz-channel": [42]})),
            None
        );
    }

    #[test]
    fn extract_before_id_valid_hex() {
        let hex = "a".repeat(64);
        let raw = serde_json::json!({ "before_id": hex });
        match extract_before_id(&raw) {
            BeforeId::Valid(id) => assert_eq!(id.len(), 32),
            _ => panic!("64-char hex must parse as Valid"),
        }
    }

    #[test]
    fn extract_before_id_short_hex() {
        let raw = serde_json::json!({ "before_id": "a".repeat(63) });
        assert!(matches!(extract_before_id(&raw), BeforeId::Malformed));
    }

    #[test]
    fn extract_before_id_long_hex() {
        let raw = serde_json::json!({ "before_id": "a".repeat(65) });
        assert!(matches!(extract_before_id(&raw), BeforeId::Malformed));
    }

    #[test]
    fn extract_before_id_invalid_hex_chars() {
        let raw = serde_json::json!({ "before_id": "z".repeat(64) });
        assert!(matches!(extract_before_id(&raw), BeforeId::Malformed));
    }

    #[test]
    fn extract_before_id_absent() {
        let raw = serde_json::json!({});
        assert!(matches!(extract_before_id(&raw), BeforeId::Absent));
    }

    #[test]
    fn extract_before_id_non_string() {
        let raw = serde_json::json!({ "before_id": 12345 });
        assert!(matches!(extract_before_id(&raw), BeforeId::Malformed));
    }

    /// A strong query reloads the caller's memberships only when the cache
    /// cannot answer: a strong list of kind:39000 (its grants come with them)
    /// or a name outside the cached access. A strong filter that names a
    /// channel the cache holds (a listed open channel), one for another kind,
    /// and a metadata filter that is not strong do not.
    /// Mutation: refresh for any strong filter, or for any filter that reads
    /// kind:39000 → a case below that expects no reload fails (RED); never
    /// refresh a strong list → the list case fails (RED).
    #[test]
    fn a_strong_read_reloads_memberships_only_when_the_cache_cannot_answer() {
        let open = uuid::Uuid::new_v4();
        let stale = uuid::Uuid::new_v4();
        let needs = |raw: serde_json::Value| {
            let filters: Vec<nostr::Filter> = vec![serde_json::from_value(raw.clone()).unwrap()];
            strong_read_needs_member_refresh(&[raw], &filters, &[open])
        };
        let strong = |mut raw: serde_json::Value| {
            raw["consistency"] = "strong".into();
            raw
        };
        // A listed open channel the cache holds: answered, no reload.
        assert!(!needs(strong(
            serde_json::json!({"kinds": [39000], "#d": [open.to_string()]})
        )));
        assert!(!needs(strong(
            serde_json::json!({"kinds": [39000], "#h": [open.to_string()]})
        )));
        // Another kind asking for strong consistency never triggers it.
        assert!(!needs(strong(serde_json::json!({"kinds": [9]}))));
        assert!(!needs(strong(
            serde_json::json!({"kinds": [9], "#h": [open.to_string()]})
        )));
        // A list that is not strong is served from the cache.
        assert!(!needs(serde_json::json!({"kinds": [39000]})));
        // A strong list, or a name the cache cannot answer, reloads.
        assert!(needs(strong(serde_json::json!({"kinds": [39000]}))));
        assert!(needs(strong(
            serde_json::json!({"kinds": [39000], "#d": [stale.to_string()]})
        )));
    }

    #[test]
    fn extract_consistency_strong_pins_to_writer() {
        let raw = serde_json::json!({ "consistency": "strong" });
        assert!(matches!(extract_consistency(&raw), Consistency::Strong));
    }

    #[test]
    fn extract_consistency_absent_is_default_routed() {
        let raw = serde_json::json!({ "kinds": [40100] });
        assert!(matches!(extract_consistency(&raw), Consistency::Default));
    }

    #[test]
    fn extract_consistency_unknown_value_is_malformed() {
        // A typo or an attempt to name the inverse "force replica" direction
        // must reject the request, never silently degrade to routed.
        for bad in [
            serde_json::json!({ "consistency": "weak" }),
            serde_json::json!({ "consistency": "replica" }),
            serde_json::json!({ "consistency": "eventual" }),
            serde_json::json!({ "consistency": "STRONG" }),
            serde_json::json!({ "consistency": true }),
            serde_json::json!({ "consistency": 1 }),
        ] {
            assert!(
                matches!(extract_consistency(&bad), Consistency::Malformed),
                "{bad} must be rejected as malformed"
            );
        }
    }

    /// The routing direction the catchall loop dispatches on. A filter carrying
    /// `"consistency": "strong"` MUST resolve to the writer pool
    /// (`ReadRoute::Writer` → `query_events`); one without MUST resolve to the
    /// replica-eligible path (`ReadRoute::Routed` → `query_events_routed`).
    /// Both directions are pinned here so a refactor that drops the field on
    /// the floor — reading every filter from one pool — flips one of these and
    /// fails. The writer-vs-replica pool divergence itself is exercised by the
    /// two-pool `routed_reads_are_confined_to_the_requested_community` test in
    /// buzz-db (`#[ignore]`, requires Postgres).
    #[test]
    fn resolve_read_route_pins_strong_to_writer() {
        let strong = serde_json::json!({ "consistency": "strong" });
        assert_eq!(resolve_read_route(&strong), Ok(ReadRoute::Writer));
    }

    #[test]
    fn resolve_read_route_defaults_to_routed_replica() {
        let absent = serde_json::json!({ "kinds": [40100], "limit": 1 });
        assert_eq!(resolve_read_route(&absent), Ok(ReadRoute::Routed));
    }

    #[test]
    fn resolve_read_route_rejects_unknown_values() {
        // Malformed never degrades to a pool — it is a client error, so the
        // catchall loop turns this `Err` into a BAD_REQUEST before any DB work.
        for bad in [
            serde_json::json!({ "consistency": "weak" }),
            serde_json::json!({ "consistency": "replica" }),
            serde_json::json!({ "consistency": "STRONG" }),
            serde_json::json!({ "consistency": true }),
        ] {
            assert_eq!(
                resolve_read_route(&bad),
                Err(()),
                "{bad} must be a client error, never a pool"
            );
        }
    }

    /// Extension flags opt in only on a literal JSON `true` — absent,
    /// non-boolean, and truthy-but-not-bool values all read as false, so a
    /// malformed filter degrades to a normal query instead of a wrong window.
    #[test]
    fn extension_flag_only_true_on_literal_bool() {
        assert!(extension_flag(
            &serde_json::json!({ "top_level": true }),
            "top_level"
        ));
        assert!(!extension_flag(
            &serde_json::json!({ "top_level": false }),
            "top_level"
        ));
        assert!(!extension_flag(&serde_json::json!({}), "top_level"));
        assert!(!extension_flag(
            &serde_json::json!({ "top_level": "true" }),
            "top_level"
        ));
        assert!(!extension_flag(
            &serde_json::json!({ "top_level": 1 }),
            "top_level"
        ));
    }

    #[test]
    fn extract_page_offset_absent_is_none() {
        // No `page` → default offset (unrelated general queries untouched).
        let raw = serde_json::json!({ "kinds": [0], "limit": 50 });
        assert_eq!(extract_page_offset(&raw, Some(50)), None);
    }

    #[test]
    fn extract_page_offset_page_one_is_none() {
        // Page 1 is the first page → offset 0, expressed as no override.
        let raw = serde_json::json!({ "kinds": [0], "limit": 50, "page": 1 });
        assert_eq!(extract_page_offset(&raw, Some(50)), None);
    }

    #[test]
    fn extract_page_offset_computes_offset_from_page_and_limit() {
        // Empty people-directory contract: page N → (N-1) * limit.
        let raw = serde_json::json!({ "kinds": [0], "limit": 50, "page": 3 });
        assert_eq!(extract_page_offset(&raw, Some(50)), Some(100));
    }

    #[test]
    fn extract_page_offset_missing_limit_is_none() {
        // Can't size a page without a limit.
        let raw = serde_json::json!({ "kinds": [0], "page": 2 });
        assert_eq!(extract_page_offset(&raw, None), None);
    }

    /// Offsets are sized from the *clamped* limit the DB will honor, not from
    /// what the client asked for. `filter_to_query_params` clamps an absent or
    /// over-ceiling `limit` to `DEFAULT_MAX_PAGE_LIMIT` (guarded in
    /// `handlers::req::tests::req_filter_limit_clamps_to_advertised_nip11_max_limit`)
    /// and that clamped value is what arrives here — so page N starts exactly
    /// N-1 full pages in. Sizing from an unclamped limit would step past rows
    /// the previous page never returned.
    #[test]
    fn extract_page_offset_sizes_pages_from_clamped_limit() {
        let clamped = buzz_db::DEFAULT_MAX_PAGE_LIMIT;

        assert_eq!(
            extract_page_offset(&serde_json::json!({ "page": 2 }), Some(clamped)),
            Some(clamped)
        );
        assert_eq!(
            extract_page_offset(&serde_json::json!({ "page": 3 }), Some(clamped)),
            Some(clamped * 2)
        );
    }

    #[test]
    fn extract_depth_limit_valid() {
        let raw = serde_json::json!({ "depth_limit": 3 });
        assert_eq!(extract_depth_limit(&raw), Some(3));
    }

    #[test]
    fn extract_thread_cursor_valid() {
        // Timestamp-only cursor: 8-byte BE seconds, no tiebreak id.
        let raw = serde_json::json!({ "thread_cursor": 1_782_866_946_i64 });
        assert_eq!(
            extract_thread_cursor(&raw),
            Some(1_782_866_946_i64.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn extract_thread_cursor_camel_case() {
        let raw = serde_json::json!({ "threadCursor": 42_i64 });
        assert_eq!(
            extract_thread_cursor(&raw),
            Some(42_i64.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn extract_thread_cursor_composite() {
        // Composite cursor: 8-byte BE seconds followed by the raw event-id bytes.
        let id_hex = "aa".repeat(32);
        let raw = serde_json::json!({
            "thread_cursor": 1_782_866_946_i64,
            "thread_cursor_id": id_hex,
        });
        let mut expected = 1_782_866_946_i64.to_be_bytes().to_vec();
        expected.extend_from_slice(&[0xaa; 32]);
        assert_eq!(extract_thread_cursor(&raw), Some(expected));
    }

    #[test]
    fn extract_thread_cursor_composite_camel_case() {
        let id_hex = "bb".repeat(32);
        let raw = serde_json::json!({
            "threadCursor": 7_i64,
            "threadCursorId": id_hex,
        });
        let mut expected = 7_i64.to_be_bytes().to_vec();
        expected.extend_from_slice(&[0xbb; 32]);
        assert_eq!(extract_thread_cursor(&raw), Some(expected));
    }

    #[test]
    fn extract_thread_cursor_ignores_bad_id_hex() {
        // A malformed id falls back to timestamp-only rather than erroring.
        let raw = serde_json::json!({
            "thread_cursor": 5_i64,
            "thread_cursor_id": "not-hex",
        });
        assert_eq!(
            extract_thread_cursor(&raw),
            Some(5_i64.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn extract_thread_cursor_absent() {
        let raw = serde_json::json!({ "depth_limit": 3 });
        assert!(extract_thread_cursor(&raw).is_none());
    }

    #[test]
    fn extract_depth_limit_zero() {
        let raw = serde_json::json!({ "depth_limit": 0 });
        assert_eq!(extract_depth_limit(&raw), Some(0));
    }

    #[test]
    fn extract_depth_limit_u32_max() {
        let raw = serde_json::json!({ "depth_limit": u32::MAX });
        assert_eq!(extract_depth_limit(&raw), Some(u32::MAX));
    }

    #[test]
    fn extract_depth_limit_overflow() {
        let raw = serde_json::json!({ "depth_limit": (u32::MAX as u64) + 1 });
        assert!(extract_depth_limit(&raw).is_none());
    }

    #[test]
    fn extract_depth_limit_negative() {
        let raw = serde_json::json!({ "depth_limit": -1 });
        assert!(extract_depth_limit(&raw).is_none());
    }

    #[test]
    fn extract_depth_limit_absent() {
        let raw = serde_json::json!({});
        assert!(extract_depth_limit(&raw).is_none());
    }

    #[test]
    fn extract_depth_limit_float() {
        let raw = serde_json::json!({ "depth_limit": 3.5 });
        assert!(extract_depth_limit(&raw).is_none());
    }

    #[test]
    fn extract_feed_types_valid() {
        let raw = serde_json::json!({ "feed_types": ["mentions", "activity"] });
        assert_eq!(
            extract_feed_types(&raw),
            Some(vec!["mentions".to_string(), "activity".to_string()])
        );
    }

    #[test]
    fn extract_feed_types_empty_array() {
        let raw = serde_json::json!({ "feed_types": [] });
        assert!(extract_feed_types(&raw).is_none());
    }

    #[test]
    fn extract_feed_types_mixed_types() {
        let raw = serde_json::json!({ "feed_types": ["mentions", 42, "activity"] });
        assert_eq!(
            extract_feed_types(&raw),
            Some(vec!["mentions".to_string(), "activity".to_string()])
        );
    }

    #[test]
    fn extract_feed_types_absent() {
        let raw = serde_json::json!({});
        assert!(extract_feed_types(&raw).is_none());
    }

    #[test]
    fn extract_feed_types_non_array() {
        let raw = serde_json::json!({ "feed_types": "mentions" });
        assert!(extract_feed_types(&raw).is_none());
    }

    #[test]
    fn event_accessible_no_channel() {
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(1), "test")
            .sign_with_keys(&keys)
            .unwrap();
        let se = buzz_core::StoredEvent::new(ev, None);
        assert!(event_in_accessible_channel(&se, &[]));
    }

    #[test]
    fn event_accessible_matching_channel() {
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(1), "test")
            .sign_with_keys(&keys)
            .unwrap();
        let ch = uuid::Uuid::new_v4();
        let mut se = buzz_core::StoredEvent::new(ev, None);
        se.channel_id = Some(ch);
        assert!(event_in_accessible_channel(&se, &[ch]));
    }

    #[test]
    fn event_inaccessible_channel() {
        let keys = Keys::generate();
        let ev = EventBuilder::new(Kind::Custom(1), "test")
            .sign_with_keys(&keys)
            .unwrap();
        let ch = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let mut se = buzz_core::StoredEvent::new(ev, None);
        se.channel_id = Some(ch);
        assert!(!event_in_accessible_channel(&se, &[other]));
    }

    /// NIP-DV regression: a relay-signed kind:30622 snapshot must not leak via
    /// search through a kindless `ids:[snapshot_id]` filter that carries no #p.
    /// `filters_match` passes (id matches), channel check passes (channel_id =
    /// None), so only the result-level `reader_authorized_for_event` check
    /// stands between a third party and the owner's private hide set.
    #[test]
    fn search_hit_rejects_dm_visibility_for_kindless_ids_third_party() {
        let relay = Keys::generate();
        let viewer = Keys::generate().public_key().to_hex();
        let third_party = Keys::generate().public_key().to_hex();

        let d_tag = Tag::custom(
            nostr::TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::D)),
            [&viewer],
        );
        let p_tag = Tag::custom(
            nostr::TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::P)),
            [&viewer],
        );
        let ev = EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_DM_VISIBILITY as u16), "")
            .tags([d_tag, p_tag])
            .sign_with_keys(&relay)
            .expect("sign snapshot");
        let stored = buzz_core::StoredEvent::new(ev.clone(), None);

        // Kindless filter — the exact bypass shape: no #p, just the id.
        let filter = nostr::Filter::new().id(ev.id);

        assert!(
            !search_hit_accepted(&filter, &stored, &[], &third_party),
            "third party must not receive a DM-visibility snapshot via kindless ids search"
        );
        assert!(
            search_hit_accepted(&filter, &stored, &[], &viewer),
            "owner must still receive their own snapshot"
        );
    }

    #[test]
    fn reject_code_keeps_only_a_known_prefix() {
        assert_eq!(reject_code("invalid: visibility SECRET"), "invalid");
        assert_eq!(reject_code("invalid visibility: SECRET"), "invalid");
        assert_eq!(
            reject_code("restricted: community writes are fenced"),
            "restricted"
        );
        assert_eq!(reject_code("SECRET: invalid"), "rejected");
        assert_eq!(reject_code("no prefix SECRET"), "rejected");
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Handler-level tests: submit_event HTTP-counter seam
    //
    // These tests drive real HTTP requests through the axum router to prove
    // that the bridge code path (not just the shared helper) actually
    // increments buzz_events_rejected_total{transport="http"}.  They are
    // discriminating: removing either bridge call site causes the corresponding
    // test to fail.
    //
    // Why `#[ignore = "requires Postgres"]`: submit_event calls bind_community
    // (needs a real communities row) and enforce_http_admission (needs Redis).
    // Both services run locally in dev.  The admission check succeeds for a
    // freshly generated pubkey (first request, far below quota), so no Redis
    // seeding is required beyond the default local instance.
    //
    // Why `#[test]` + manual runtime instead of `#[tokio::test]`:
    // metrics::with_local_recorder stores the recorder in a thread-local.  An
    // async test uses a multi-thread scheduler by default; when submit_event
    // runs, it may land on a different thread and miss the recorder entirely.
    // Using a current_thread runtime with rt.block_on() inside the recorder
    // closure guarantees the handler runs on the same thread as the recorder.
    // ──────────────────────────────────────────────────────────────────────────

    struct AlwaysFreshReplayGuard;

    impl Nip98ReplayGuard for AlwaysFreshReplayGuard {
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

    /// Build an AppState suitable for handler-level bridge tests.
    ///
    /// - `require_auth_token = false` → X-Pubkey dev-mode fallback active.
    /// - `require_relay_membership = false` → membership check short-circuits to
    ///   OpenRelay without a DB lookup.
    /// - `nip98_replay` replaced with an always-fresh guard → no Redis needed
    ///   for replay detection.
    /// - Redis pool points at the local dev instance for the admission check.
    ///
    /// Returns `None` when local Postgres is not reachable.
    pub(crate) async fn bridge_handler_test_state() -> Option<Arc<crate::state::AppState>> {
        bridge_handler_test_state_on(&crate::test_support::database_url()).await
    }

    /// [`bridge_handler_test_state`] on the database at `database_url`.
    pub(crate) async fn bridge_handler_test_state_on(
        database_url: &str,
    ) -> Option<Arc<crate::state::AppState>> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.database_url = database_url.to_string();
        // Use the real local Redis so enforce_http_admission can pass.
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "wss://bridge-test.local".to_string();
        config.require_auth_token = false;
        config.require_relay_membership = false;

        let pool = sqlx::PgPool::connect(database_url).await.ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Some(Arc::new(state))
    }

    /// Drive a single POST /events request through the router and return the
    /// HTTP status code.
    async fn post_events(
        state: Arc<crate::state::AppState>,
        host: &str,
        pubkey_hex: &str,
        body: &[u8],
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        crate::router::build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header(header::HOST, host)
                    .header("x-pubkey", pubkey_hex)
                    .body(Body::from(body.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot")
            .status()
    }

    /// Like `post_events` but also returns the UTF-8 response body.
    async fn post_events_with_body(
        state: Arc<crate::state::AppState>,
        host: &str,
        pubkey_hex: &str,
        body: &[u8],
    ) -> (axum::http::StatusCode, String) {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let resp = crate::router::build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/events")
                    .header(header::HOST, host)
                    .header("x-pubkey", pubkey_hex)
                    .body(Body::from(body.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read response body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres and Redis"]
    async fn event_type_metrics_cover_real_bridge_success_and_rejections() {
        let state = bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = with_community(&state).await;
        let keys = Keys::generate();
        let profile = EventBuilder::new(Kind::Metadata, r#"{"name":"Example"}"#)
            .sign_with_keys(&keys)
            .expect("sign profile");
        let archive = EventBuilder::new(Kind::Custom(9035), "")
            .sign_with_keys(&keys)
            .expect("sign archive without required tags");
        let contacts = EventBuilder::new(Kind::ContactList, "")
            .sign_with_keys(&keys)
            .expect("sign registered contact list");
        let cases = [
            (
                serde_json::to_vec(&contacts).expect("contact list JSON"),
                true,
                StatusCode::OK,
                "kind_3",
            ),
            (
                serde_json::to_vec(&profile).expect("profile JSON"),
                true,
                StatusCode::OK,
                "profile_update",
            ),
            (
                serde_json::to_vec(&archive).expect("archive JSON"),
                true,
                StatusCode::BAD_REQUEST,
                "identity_archive",
            ),
            (
                b"not JSON".to_vec(),
                true,
                StatusCode::BAD_REQUEST,
                "invalid",
            ),
            (
                b"not JSON".to_vec(),
                false,
                StatusCode::UNAUTHORIZED,
                "unknown",
            ),
        ];
        let (recorder, handle) = crate::metrics::readiness_test_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        for (body, authenticated, status, event_type) in cases {
            let mut headers = HeaderMap::new();
            if authenticated {
                headers.insert(
                    "x-pubkey",
                    keys.public_key().to_hex().parse().expect("pubkey header"),
                );
            }
            assert_eq!(
                oneshot_request(state.clone(), "POST", "/events", &host, headers, &body).await,
                status,
                "{event_type}"
            );
            let exported = handle.render();
            for metric in ["http_requests_total{", "http_request_latency_ms_count{"] {
                assert!(
                    exported.lines().any(|line| line.starts_with(metric)
                        && line.contains("action=\"/events\"")
                        && line.contains(&format!("code=\"{}\"", status.as_u16()))
                        && line.contains(&format!("event_type=\"{event_type}\""))
                        && line.ends_with(" 1")),
                    "{exported}"
                );
            }
        }
    }

    /// A workflow row without a channel has no readers, so even its owner
    /// reads its runs exactly like a workflow that does not exist. Ingest
    /// refuses channelless definitions, so the row is seeded directly.
    /// Mutation: let a `None` channel through `authorize_workflow_read` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn channelless_workflow_runs_read_as_missing() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let state = bridge_handler_test_state()
            .await
            .expect("local Postgres not reachable");
        let host = format!("channelless-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let owner = Keys::generate();
        state
            .db
            .ensure_user(Scope::Home(community), owner.public_key().as_bytes())
            .await
            .expect("ensure user");
        let workflow = state
            .db
            .create_workflow(
                Scope::Home(community),
                owner.public_key().as_bytes(),
                "channelless",
                "{}",
                &[0u8; 32],
            )
            .await
            .expect("seed workflow");
        let read = |id: uuid::Uuid| {
            let state = state.clone();
            let host = host.clone();
            let owner = owner.public_key().to_hex();
            async move {
                let resp = crate::router::build_router(state)
                    .oneshot(
                        Request::builder()
                            .uri(format!("/workflows/{id}/runs"))
                            .header(header::HOST, host)
                            .header("x-pubkey", owner)
                            .body(Body::empty())
                            .expect("request"),
                    )
                    .await
                    .expect("oneshot");
                let status = resp.status();
                let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .expect("body");
                (status, body)
            }
        };
        let missing = read(uuid::Uuid::new_v4()).await;
        assert_eq!(missing.0, axum::http::StatusCode::NOT_FOUND, "{missing:?}");
        assert_eq!(read(workflow).await, missing);
    }

    /// Collect buzz_events_rejected_total with (transport, reason) labels from
    /// a DebuggingRecorder snapshot.
    fn http_reject_counts(
        snapshotter: &metrics_util::debugging::Snapshotter,
    ) -> std::collections::HashMap<(String, String), u64> {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_events_rejected_total")
            .map(|(key, _, _, value)| {
                let metrics_util::debugging::DebugValue::Counter(n) = value else {
                    panic!("buzz_events_rejected_total must be a counter");
                };
                let labels: Vec<_> = key.key().labels().collect();
                let transport = labels
                    .iter()
                    .find(|l| l.key() == "transport")
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default();
                let reason = labels
                    .iter()
                    .find(|l| l.key() == "reason")
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default();
                ((transport, reason), n)
            })
            .collect()
    }

    /// T2a — pre-parse 400 arm: a POST /events with an invalid JSON body must
    /// increment buzz_events_rejected_total{transport="http",reason="invalid"}.
    ///
    /// Discriminating: if the `reject_with_transport` call in bridge.rs's
    /// `serde_json::from_slice` map_err closure is removed, this test fails.
    #[test]
    #[ignore = "requires Postgres"]
    fn submit_event_invalid_json_body_increments_http_transport_counter() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(bridge_handler_test_state()) else {
            panic!("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");
        };

        // Provision a fresh community so bind_community succeeds.
        let host = {
            let h = format!("bridge-test-{}.local", uuid::Uuid::new_v4().simple());
            rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &h))
                .expect("ensure community");
            h
        };

        let pubkey_hex = Keys::generate().public_key().to_hex();

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            let status = rt.block_on(post_events(
                state.clone(),
                &host,
                &pubkey_hex,
                b"not valid json at all",
            ));
            assert_eq!(
                status,
                axum::http::StatusCode::BAD_REQUEST,
                "malformed body must yield 400"
            );
        });

        let counts = http_reject_counts(&snapshotter);
        assert_eq!(
            counts.get(&("http".to_owned(), "invalid".to_owned())),
            Some(&1),
            "pre-parse 400 arm must increment transport=http,reason=invalid"
        );
    }

    /// T2b — post-parse IngestError::Rejected arm: a POST /events with a
    /// valid but relay-only-kind event (kind 13534 = membership snapshot) must
    /// increment buzz_events_rejected_total{transport="http",reason="invalid"}.
    ///
    /// Kind 13534 is rejected in ingest_event before signature verification,
    /// so any properly signed Nostr event of this kind triggers the arm.
    ///
    /// Discriminating: if the `reject_with_transport` call in bridge.rs's
    /// IngestError::Rejected match arm is removed, this test fails.
    #[test]
    #[ignore = "requires Postgres"]
    fn submit_event_relay_only_kind_increments_http_transport_counter() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(bridge_handler_test_state()) else {
            panic!("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");
        };

        let host = {
            let h = format!("bridge-test-{}.local", uuid::Uuid::new_v4().simple());
            rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &h))
                .expect("ensure community");
            h
        };

        let client_keys = Keys::generate();
        let pubkey_hex = client_keys.public_key().to_hex();

        // Kind 13534 (membership snapshot) is relay-only; ingest_event rejects
        // it before reaching signature verification.
        let relay_only_event = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as u16),
            "",
        )
        .sign_with_keys(&client_keys)
        .expect("sign relay-only event");
        let event_json = serde_json::to_vec(&relay_only_event).expect("serialize event");

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            let status = rt.block_on(post_events(state.clone(), &host, &pubkey_hex, &event_json));
            assert_eq!(
                status,
                axum::http::StatusCode::BAD_REQUEST,
                "relay-only-kind event must yield 400"
            );
        });

        let counts = http_reject_counts(&snapshotter);
        assert_eq!(
            counts.get(&("http".to_owned(), "invalid".to_owned())),
            Some(&1),
            "IngestError::Rejected arm must increment transport=http,reason=invalid"
        );
    }

    /// Canvas ingest wiring regression: the kind-40100-specific future-timestamp
    /// guard in `ingest_event_inner` is actually wired to the shipping call path.
    ///
    /// Calls `post_events_with_body` → router → `submit_event` → `ingest_event_inner`:
    /// - A canvas event with `created_at = relay_now + 600` is rejected 400 with
    ///   the canvas-specific error "canvas event timestamp too far in the future".
    ///
    /// The +600 offset sits 300 s above the canvas ceiling (300 s) and 300 s
    /// below the general drift bound (900 s). Scheduler latency between test
    /// setup and production's independent `Utc::now()` re-sample would need to
    /// exceed 300 s to erode the margin — not possible under any realistic load.
    /// Exact 300/301 boundary coverage lives in the pure `validate_canvas_future_timestamp`
    /// tests (`canvas_ingest_numeric_contract`, `canvas_ingest_future_timestamp_boundary`),
    /// which pass fixed arguments and have no clock race.
    ///
    /// Discriminating: deleting the `if kind_u32 == KIND_CANVAS { … }` call in
    /// `ingest_event_inner` removes the guard. The event then passes the general
    /// ±900 s drift check (600 s < 900 s) and reaches the channel membership
    /// check (no h-tag channel exists → "restricted: not a channel member"),
    /// making the message assertion below fail with a different body.
    #[test]
    #[ignore = "requires Postgres"]
    fn canvas_ingest_future_timestamp_guard_is_wired() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(bridge_handler_test_state()) else {
            panic!("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");
        };

        let host = {
            let h = format!(
                "canvas-ingest-wiring-{}.local",
                uuid::Uuid::new_v4().simple()
            );
            rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &h))
                .expect("ensure community");
            h
        };

        let client_keys = Keys::generate();
        let pubkey_hex = client_keys.public_key().to_hex();

        // A canvas event 600 s in the future. The +600 offset sits 300 s above
        // the canvas ceiling and 300 s below the general ±900 s drift bound, so
        // only the canvas guard can produce a rejection here. Scheduler latency
        // between this Utc::now() call and production's independent re-sample
        // would need to exceed 300 s to erode the margin — impossible in practice.
        // Exact 300/301 boundary assertions live in the pure fixed-literal tests.
        let relay_now = chrono::Utc::now().timestamp();
        // Use a random channel UUID that does NOT exist in the DB. If the canvas
        // guard is correctly wired, it fires first; if deleted, the event passes
        // the general ±900 s check (600 < 900) and reaches the membership check,
        // producing "not a channel member" instead of the canvas rejection.
        let channel_id = uuid::Uuid::new_v4().to_string();
        let event_past_ceiling =
            EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_CANVAS as u16), "")
                .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
                .custom_created_at(nostr::Timestamp::from(
                    (relay_now + 600).try_into().unwrap_or(0u64),
                ))
                .sign_with_keys(&client_keys)
                .expect("sign canvas event past ceiling");
        let body_bytes =
            serde_json::to_vec(&event_past_ceiling).expect("serialize event past ceiling");

        let (status, body) = rt.block_on(post_events_with_body(
            state.clone(),
            &host,
            &pubkey_hex,
            &body_bytes,
        ));

        // Must be 400 AND the body must name the canvas guard (not the membership check).
        // Mutation oracle: deleting the `if kind_u32 == KIND_CANVAS { … }` guard
        // makes the body say "not a channel member" instead, failing both assertions.
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "canvas event at relay_now+600 must be rejected 400; body: {body}",
        );
        assert!(
            body.contains("canvas event timestamp too far in the future"),
            "rejection body must name the canvas guard (not the membership check). \
             Got: {body}; mutation oracle: delete the guard call site → body becomes \
             'not a channel member'",
        );
    }

    /// Wire-pinning test: a canvas CAS conflict must reach the HTTP client as
    /// **409 CONFLICT**, not 400.
    ///
    /// The relay's `IngestError::CanvasConflict` variant maps to `409` via the
    /// `bridge.rs` HTTP handler.  The CLI reconciliation branch gates on
    /// `status == 409`; if the bridge emits `400` instead the reconciliation
    /// path is dead code against the live relay.
    ///
    /// Scenario:
    /// 1. POST canvas event A (no `expected-revision` tag) → 200, head = A.
    /// 2. POST canvas event B with `expected-revision: <A-id>` → 200, head = B.
    /// 3. POST canvas event C with `expected-revision: <A-id>` (stale, A ≠ B)
    ///    → 409 with a body containing `"canvas changed since it was loaded"`.
    ///
    /// Mutation oracle: mapping `IngestError::CanvasConflict` to
    /// `StatusCode::BAD_REQUEST` (reverting the fix) makes step 3 return 400
    /// and fails the status assertion. The body assertion separately pins the
    /// exact `error` envelope value.
    #[test]
    #[ignore = "requires Postgres"]
    fn canvas_cas_conflict_yields_409_through_http_bridge() {
        use buzz_core::kind::KIND_CANVAS;
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use uuid::Uuid;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(bridge_handler_test_state()) else {
            panic!("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");
        };

        let (host, channel_id) = rt.block_on(async {
            let h = format!("canvas-cas-409-wiring-{}.local", Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &h)
                .await
                .expect("ensure community");
            let creator_keys = Keys::generate();
            let (channel, _) = state
                .db
                .create_channel_with_id(
                    Scope::Channel(community.id, Uuid::new_v4()),
                    &format!("canvas-cas-409-{}", Uuid::new_v4().simple()),
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    creator_keys.public_key().to_bytes().as_slice(),
                    None,
                )
                .await
                .expect("create test channel");
            (h, channel.id.to_string())
        });

        let author_keys = Keys::generate();
        let pubkey_hex = author_keys.public_key().to_hex();

        let relay_now = chrono::Utc::now().timestamp() as u64;

        // Step 1: unconditional first write — establishes head A.
        let event_a = EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# first canvas")
            .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
            .custom_created_at(nostr::Timestamp::from(relay_now))
            .sign_with_keys(&author_keys)
            .expect("sign canvas event A");
        let event_a_id = event_a.id.to_hex();
        let body_a = serde_json::to_vec(&event_a).expect("serialize event A");

        let (status_a, _) = rt.block_on(post_events_with_body(
            state.clone(),
            &host,
            &pubkey_hex,
            &body_a,
        ));
        assert_eq!(
            status_a,
            axum::http::StatusCode::OK,
            "first canvas write must be accepted"
        );

        // Step 2: write B on top of A — advances head so A is no longer current.
        let event_b = EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# second canvas (on A)")
            .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
            .tag(
                Tag::parse(["expected-revision", event_a_id.as_str()])
                    .expect("expected-revision tag"),
            )
            .custom_created_at(nostr::Timestamp::from(relay_now + 1))
            .sign_with_keys(&author_keys)
            .expect("sign canvas event B");
        let body_b = serde_json::to_vec(&event_b).expect("serialize event B");

        let (status_b, _) = rt.block_on(post_events_with_body(
            state.clone(),
            &host,
            &pubkey_hex,
            &body_b,
        ));
        assert_eq!(
            status_b,
            axum::http::StatusCode::OK,
            "second canvas write (B on A) must be accepted"
        );

        // Step 3: stale write C with the same `expected-revision: A` — A is no
        // longer the head (B is), so this must be a CAS conflict → HTTP 409.
        // Mutation oracle: reverting IngestError::CanvasConflict → BAD_REQUEST
        // in bridge.rs makes this return 400 and fails the status assertion.
        let event_c = EventBuilder::new(
            Kind::Custom(KIND_CANVAS as u16),
            "# stale write (still on A)",
        )
        .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
        .tag(Tag::parse(["expected-revision", event_a_id.as_str()]).expect("expected-revision tag"))
        .custom_created_at(nostr::Timestamp::from(relay_now + 2))
        .sign_with_keys(&author_keys)
        .expect("sign canvas event C");
        let body_c = serde_json::to_vec(&event_c).expect("serialize event C");

        let (status_c, body_text) = rt.block_on(post_events_with_body(
            state.clone(),
            &host,
            &pubkey_hex,
            &body_c,
        ));

        assert_eq!(
            status_c,
            axum::http::StatusCode::CONFLICT,
            "stale canvas CAS write must yield 409 CONFLICT (not 400); body: {body_text}"
        );
        // Parse the response body and assert the exact canonical `error` value to
        // pin the byte-preservation contract. A substring check would pass even if
        // the message were embedded elsewhere; this ensures the envelope is intact.
        let body_json: serde_json::Value =
            serde_json::from_str(&body_text).expect("response body must be valid JSON");
        assert_eq!(
            body_json.get("error").and_then(|v| v.as_str()),
            Some("conflict: canvas changed since it was loaded"),
            "409 body must carry the exact canonical error value. Got: {body_text}"
        );
    }

    /// The channel-window aux closure is one lookup, from one day before the
    /// oldest retained row, not before the newest row or the wall clock. The
    /// window holds a row from now and one from 40 days ago; aux on the old
    /// row inside that bound still comes back, on the two-row page and on the
    /// cursor page holding only the old row, and aux dated more than a day
    /// before the old row is not read. A deletion of the reaction is not looked
    /// up: here it is stored without removing the reaction, which only
    /// `insert_deletion_event` does. Mutations: drop `aux_query.since`, or
    /// widen the margin by more than a minute → the out-of-bound reaction
    /// returns → RED; anchor on the newest row (`.max()`) or on `Utc::now()` →
    /// the in-bound events vanish → RED; look up deletions of the aux events
    /// again → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn channel_window_aux_is_one_lookup_from_a_day_before_the_oldest_row() {
        use buzz_core::kind::{KIND_DELETION, KIND_REACTION};
        use buzz_db::channel::{ChannelType, ChannelVisibility};

        let state = bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("window-aux-bound-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community");
        let author = Keys::generate();
        let (channel, _) = state
            .db
            .create_channel_with_id(
                Scope::Channel(community.id, uuid::Uuid::new_v4()),
                &format!("window-aux-bound-{}", uuid::Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                author.public_key().to_bytes().as_slice(),
                None,
            )
            .await
            .expect("create channel");
        let ch = channel.id.to_string();

        // Ingest's ±900 s clock check and the store's channel-event floor
        // both refuse backdated events, so the backdated aux events are
        // stored channel-less, as a NIP-09 deletion may be; the aux lookup is
        // a community-wide `#e` match and still finds them. The old row must
        // be in the channel, so it is written as historical data would be.
        let now = chrono::Utc::now().timestamp() as u64;
        let day = 86_400;
        let build = |kind: u32, at: u64, target: Option<&nostr::EventId>| {
            let mut builder = EventBuilder::new(Kind::Custom(kind as u16), "+")
                .tag(Tag::parse(["h", ch.as_str()]).expect("h"));
            if let Some(target) = target {
                builder = builder.tag(Tag::parse(["e", &target.to_hex()]).expect("e"));
            }
            builder
                .custom_created_at(nostr::Timestamp::from(at))
                .sign_with_keys(&author)
                .expect("sign")
        };
        let store = |kind: u32, at: u64, target: &nostr::EventId| {
            let event = build(kind, at, Some(target));
            let state = state.clone();
            async move {
                state
                    .db
                    .insert_event(Scope::Home(community.id), &event)
                    .await
                    .expect("insert");
                event.id
            }
        };
        let new_row = build(9, now, None);
        state
            .db
            .insert_event(Scope::Channel(community.id, channel.id), &new_row)
            .await
            .expect("insert new row");
        let old_at = now - 40 * day;
        let old_row = build(9, old_at, None);
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("pool");
        sqlx::query(
            "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,received_at,channel_id) \
             VALUES ($1,$2,$3,to_timestamp($4),$5,$6,$7,$8,now(),$9)",
        )
        .bind(community.id.as_uuid())
        .bind(old_row.id.to_bytes().to_vec())
        .bind(old_row.pubkey.to_bytes().to_vec())
        .bind(old_at as f64)
        .bind(9_i32)
        .bind(serde_json::to_value(&old_row.tags).expect("tags"))
        .bind(&old_row.content)
        .bind(old_row.sig.serialize().to_vec())
        .bind(channel.id)
        .execute(&pool)
        .await
        .expect("insert old row");
        let reaction_in = store(KIND_REACTION, old_at - day + 60, &old_row.id).await;
        let reaction_out = store(KIND_REACTION, old_at - day - 60, &old_row.id).await;
        let row_delete_in = store(KIND_DELETION, old_at - day + 120, &old_row.id).await;
        let reaction_delete = store(KIND_DELETION, old_at - day + 120, &reaction_in).await;

        let query = |filter: Value| {
            let state = state.clone();
            let host = host.clone();
            let pubkey = author.public_key().to_hex();
            async move {
                let body = serde_json::to_vec(&[filter]).expect("json");
                let (status, bytes) = post_query(state, &host, &pubkey, &body).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{}",
                    String::from_utf8_lossy(&bytes)
                );
                serde_json::from_slice::<Vec<Value>>(&bytes).expect("event array")
            }
        };
        let assert_old_row_aux = |events: &[Value], page: &str| {
            let has = |id: &nostr::EventId| {
                events
                    .iter()
                    .any(|e| e["id"].as_str() == Some(id.to_hex().as_str()))
            };
            assert!(has(&old_row.id), "{page}: old row: {events:?}");
            assert!(has(&reaction_in), "{page}: reaction in bound: {events:?}");
            assert!(
                has(&row_delete_in),
                "{page}: row deletion in bound: {events:?}"
            );
            assert!(
                !has(&reaction_out),
                "{page}: reaction past the bound: {events:?}"
            );
            assert!(
                !has(&reaction_delete),
                "{page}: deletion of an aux event: {events:?}"
            );
        };

        let filter = serde_json::json!({
            "kinds": [9], "#h": [&ch], "top_level": true, "include_aux": true,
        });
        assert_old_row_aux(&query(filter.clone()).await, "two-row page");

        let mut paged = filter;
        paged["limit"] = serde_json::json!(1);
        let first = query(paged.clone()).await;
        let bounds: Value = first
            .iter()
            .find(|e| e["kind"] == 39006)
            .and_then(|e| e["content"].as_str())
            .map(|content| serde_json::from_str(content).expect("bounds content"))
            .expect("window bounds");
        assert_eq!(bounds["has_more"], true, "{first:?}");
        paged["until"] = bounds["next_cursor"]["created_at"].clone();
        paged["before_id"] = bounds["next_cursor"]["id"].clone();
        assert_old_row_aux(&query(paged).await, "cursor page");
    }

    // ──────────────────────────────────────────────────────────────────────────
    // Log-capture helpers and attribution-invariant tests
    //
    // These tests assert that exactly ONE access line, carrying both the
    // login and the request's outcome, appears per authed request.
    //
    // Infrastructure: same `#[ignore = "requires Postgres"]` + current_thread
    // runtime discipline as the HTTP-counter tests above.
    // ──────────────────────────────────────────────────────────────────────────

    /// Shared buffer that collects all bytes written by the tracing fmt layer.
    #[derive(Clone)]
    struct CapturingMakeWriter {
        buf: Arc<Mutex<Vec<u8>>>,
    }

    struct CapturingWriter {
        buf: Arc<Mutex<Vec<u8>>>,
    }

    impl std::io::Write for CapturingWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingMakeWriter {
        type Writer = CapturingWriter;
        fn make_writer(&'a self) -> Self::Writer {
            CapturingWriter {
                buf: Arc::clone(&self.buf),
            }
        }
    }

    /// Run `post_events` with a capturing subscriber and return `(status_code, captured_log)`.
    fn run_and_capture(
        rt: &tokio::runtime::Runtime,
        state: Arc<crate::state::AppState>,
        host: &str,
        pubkey_hex: &str,
        body: &[u8],
    ) -> (axum::http::StatusCode, String) {
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let make_writer = CapturingMakeWriter {
            buf: Arc::clone(&buf),
        };
        let subscriber = tracing_subscriber::fmt()
            .with_writer(make_writer)
            .with_ansi(false)
            .finish();

        let status = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(post_events(state, host, pubkey_hex, body))
        });

        let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap_or_default();
        (status, captured)
    }

    /// The access lines in `log`; each must carry the login and a status.
    fn count_attribution_lines(log: &str) -> usize {
        let lines: Vec<_> = log
            .lines()
            .filter(|l| l.contains(crate::access::TARGET))
            .collect();
        for line in &lines {
            assert!(
                line.contains("event=\"http\"") && line.contains("status="),
                "the request's one line carries its login and status: {line}"
            );
        }
        lines.len()
    }

    /// T3a — exactly-once invariant, pre-parse 400 arm (invalid JSON).
    ///
    /// An authenticated client that submits a non-JSON body must produce
    /// exactly ONE access line, carrying its login and its 400 status.
    ///
    /// Discriminating: if `submit_event` stops completing the caller's line
    /// with the outcome, or logs the login separately, this test fails.
    #[test]
    #[ignore = "requires Postgres"]
    fn submit_event_invalid_json_emits_exactly_one_attribution_line() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let state = rt
            .block_on(bridge_handler_test_state())
            .expect("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");

        let host = {
            let h = format!("bridge-attr-{}.local", uuid::Uuid::new_v4().simple());
            rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &h))
                .expect("ensure community");
            h
        };

        let pubkey_hex = Keys::generate().public_key().to_hex();

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let (status, log) = metrics::with_local_recorder(&recorder, || {
            run_and_capture(&rt, state, &host, &pubkey_hex, b"not valid json at all")
        });

        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "invalid JSON must yield 400"
        );

        let n = count_attribution_lines(&log);
        assert_eq!(
            n, 1,
            "expected exactly 1 attribution line for invalid-JSON arm, got {n};\nlog:\n{log}"
        );
        assert!(log.contains("status=400"), "log:\n{log}");
        assert!(
            log.contains(&pubkey_hex[..16]),
            "attribution line must carry the pubkey;\nlog:\n{log}"
        );
    }

    /// T3b — exactly-once invariant, post-parse IngestError::Rejected arm (relay-only kind).
    ///
    /// An authenticated client that submits a relay-only-kind event (kind 13534)
    /// must produce exactly ONE access line, carrying its login and its 400
    /// status, not a separate login line and request line.
    ///
    /// Discriminating: if two log lines are emitted (old double-log bug), this
    /// test fails.
    #[test]
    #[ignore = "requires Postgres"]
    fn submit_event_relay_only_kind_emits_exactly_one_attribution_line() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let state = rt
            .block_on(bridge_handler_test_state())
            .expect("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");

        let host = {
            let h = format!("bridge-attr-{}.local", uuid::Uuid::new_v4().simple());
            rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &h))
                .expect("ensure community");
            h
        };

        let client_keys = Keys::generate();
        let pubkey_hex = client_keys.public_key().to_hex();

        let relay_only_event = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as u16),
            "",
        )
        .sign_with_keys(&client_keys)
        .expect("sign relay-only event");
        let event_json = serde_json::to_vec(&relay_only_event).expect("serialize event");

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let (status, log) = metrics::with_local_recorder(&recorder, || {
            run_and_capture(&rt, state, &host, &pubkey_hex, &event_json)
        });

        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "relay-only-kind event must yield 400"
        );

        let n = count_attribution_lines(&log);
        assert_eq!(
            n, 1,
            "expected exactly 1 attribution line for IngestError::Rejected arm, got {n};\nlog:\n{log}"
        );
        assert!(log.contains("status=400"), "log:\n{log}");
        assert!(
            log.contains(&pubkey_hex[..16]),
            "attribution line must carry the pubkey;\nlog:\n{log}"
        );
    }

    // ── NIP-FI production-seam tests (F4) ────────────────────────────────────
    //
    // These tests drive real HTTP requests through the axum router with NIP-FI
    // in Enforce mode and a valid NIP-98 event but NO assertion header.  Each
    // test must go red if the `admit_nip_fi_http_on_state` call is deleted or
    // inverted at the corresponding production call site.
    //
    // Falsifiability: a request with valid NIP-98 + no assertion in Enforce
    // mode → NIP-FI gate fires → 401 (MissingEvidence). If the gate is removed,
    // the request proceeds past NIP-FI to community lookup → succeeds (community
    // is provisioned) → further processing → some other status (200, 400, etc.)
    // that is NOT 401.  The assert_eq fires.
    //
    // Why `#[ignore = "requires Postgres"]`: the handlers call bind_community
    // before the NIP-FI gate; the community must exist for the NIP-98 URL to
    // match. All four protected surfaces need Postgres for the NIP-FI seam test
    // to be exercised (vs. bailing at community lookup with 404 before NIP-FI).
    //
    // ## NIP-FI route classification
    //
    // Route classification (PROTECTED vs. EXEMPT) is now owned by
    // `router.rs::NIP_FI_EXEMPT_PREFIXES` and enforced by the
    // `nip_fi_assertion_guard` middleware layer.  See the comment block at the
    // top of `router.rs` for the complete classification and the rationale.
    //
    // The tests below exercise the *outer* assertion guard in `router.rs`
    // (router.rs:232-234): in Enforce mode, a missing or crypto-invalid
    // `Nostr-Federated-Identity` token is rejected BEFORE the handler runs.
    //
    // These tests do NOT prove per-handler `admit_nip_fi_http_on_state` wiring
    // — deleting a handler's admission call would not change these results.
    // The cardinality test (`r3_cardinality_actual_caller_query_off_passes_enforce_denies`)
    // exercises the handler-level gate with a valid assertion.  Per-handler
    // key-pairing and deny-map are tested in `settings_tests.rs` and the
    // crypto-seam test above.

    /// Build an AppState with NIP-FI in Enforce mode for production-seam tests.
    ///
    /// Sets `nip_fi.mode = Enforce` while leaving `nip_fi_verifier = None`
    /// (startup race: no issuers configured → verifier not built).  This is
    /// sufficient for the seam test because the NIP-FI gate fires with 401
    /// (MissingEvidence) when the assertion header is absent, BEFORE any
    /// verifier lookup.  `require_auth_token = true` forces real NIP-98.
    ///
    /// Returns `None` when local Postgres is not reachable.
    async fn nip_fi_enforce_test_state() -> Option<Arc<crate::state::AppState>> {
        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "wss://nip-fi-test.local".to_string();
        config.require_auth_token = true;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.communities =
            crate::nip_fi_core::test_support::any_host("https://relay.example");
        // Pin the GIF provider absent: `Config::from_env()` imports
        // `BUZZ_KLIPY_API_KEY`, and the GIF positive control's exact 404
        // (`gifs.rs` "GIF search is not configured") depends on `klipy = None`.
        config.klipy = None;
        // No issuers configured → nip_fi_verifier = None (startup-race path).
        // The seam test fires before verifier is needed (missing assertion → 401).

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Some(Arc::new(state))
    }

    use crate::nip_fi_core::test_support::{
        assertion_signing_key as handler_test_key, assertion_verifier as handler_test_verifier_for,
        sign_assertion as sign_typed_assertion, TEST_ISSUER as HANDLER_TEST_ISSUER,
    };

    /// Build a NIP-FI Enforce AppState with a real injected P-256 verifier.
    ///
    /// Used by positive-control tests (same-key admission proves the handler
    /// was reached, not just deny-all).  Same key material as used in the
    /// cardinality test and the `signed_assertion_for_pubkey` helper below.
    async fn nip_fi_enforce_test_state_with_verifier() -> Option<Arc<crate::state::AppState>> {
        let mut state = (*nip_fi_enforce_test_state().await?).clone();
        state.nip_fi_verifier = Some(Arc::new(handler_test_verifier()));
        Some(Arc::new(state))
    }

    /// The real verifier trusting the shared HANDLER_TEST_* key material.
    fn handler_test_verifier(
    ) -> buzz_auth::FederatedAssertionVerifier<buzz_auth::StaticIssuerKeySource> {
        handler_test_verifier_for(buzz_auth::TokenClass::DedicatedNipFi)
    }

    /// Mint a signed NIP-FI assertion whose `nostr_pubkey` = `pubkey_hex`,
    /// using the shared HANDLER_TEST_* key material.
    fn signed_assertion_for_pubkey(pubkey_hex: &str) -> String {
        sign_test_assertion(pubkey_hex, None)
    }

    /// An agent assertion for `agent` naming `owner` as its owner.
    fn signed_agent_assertion(agent: &Keys, owner: &Keys) -> String {
        sign_test_assertion(
            &agent.public_key().to_hex(),
            Some(&owner.public_key().to_hex()),
        )
    }

    fn sign_test_assertion(pubkey_hex: &str, owner_hex: Option<&str>) -> String {
        let typ = if owner_hex.is_some() {
            "nip-fi-agent+jwt"
        } else {
            "nip-fi+jwt"
        };
        sign_typed_assertion(typ, pubkey_hex, owner_hex.map(serde_json::Value::from))
    }

    /// Build a HeaderMap containing a valid NIP-98 Authorization header +
    /// a valid NIP-FI assertion for the same key.
    fn same_key_nip98_and_assertion_headers(
        keys: &Keys,
        url: &str,
        method: &str,
        body: &[u8],
    ) -> axum::http::HeaderMap {
        let mut headers = make_nip98_headers(keys, url, method, body);
        let assertion = signed_assertion_for_pubkey(&keys.public_key().to_hex());
        headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {assertion}").parse().expect("valid header"),
        );
        headers
    }

    /// Build an AppState with NIP-FI in Off mode for production-seam regression tests.
    ///
    /// `require_auth_token = false` so requests without NIP-98 auth still reach
    /// the application logic rather than rejecting at the NIP-98 layer.
    async fn nip_fi_off_test_state() -> Option<Arc<crate::state::AppState>> {
        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "wss://nip-fi-test.local".to_string();
        config.require_auth_token = false;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::Off;

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Some(Arc::new(state))
    }

    /// Build an AppState with NIP-FI in DenyProtected mode.
    async fn nip_fi_deny_protected_test_state() -> Option<Arc<crate::state::AppState>> {
        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "wss://nip-fi-test.local".to_string();
        config.require_auth_token = true;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::DenyProtected;

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Some(Arc::new(state))
    }

    /// Sign a NIP-98 event for a given URL and method, returning a valid
    /// `Authorization: Nostr <base64>` header map.
    ///
    /// Includes a `payload` tag for the given body bytes so the event passes
    /// the payload-binding check in NIP-FI Enforce mode. For GET or empty
    /// bodies pass `b""` — the SHA-256 of an empty body is included regardless,
    /// keeping the event unconditionally valid through `verify_bridge_auth_with_options`.
    fn make_nip98_headers(
        keys: &Keys,
        url: &str,
        method: &str,
        body: &[u8],
    ) -> axum::http::HeaderMap {
        use base64::engine::general_purpose::STANDARD as BASE64;
        use sha2::{Digest, Sha256};
        let payload_hex = hex::encode(Sha256::digest(body));
        let tags = vec![
            Tag::parse(["u", url]).expect("u tag"),
            Tag::parse(["method", method]).expect("method tag"),
            Tag::parse(["payload", &payload_hex]).expect("payload tag"),
        ];
        let event = EventBuilder::new(Kind::HttpAuth, "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign NIP-98 event");
        let event_json = serde_json::to_string(&event).expect("serialize NIP-98 event");
        let value = format!("Nostr {}", BASE64.encode(event_json.as_bytes()));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            value.parse().expect("valid header"),
        );
        headers
    }

    /// Drive a single oneshot request through the full relay router and return
    /// the HTTP status.
    async fn oneshot_request(
        state: Arc<crate::state::AppState>,
        method: &str,
        uri: &str,
        host: &str,
        headers: axum::http::HeaderMap,
        body: &[u8],
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host);
        for (name, value) in &headers {
            builder = builder.header(name, value);
        }
        crate::router::build_router(state)
            .oneshot(
                builder
                    .body(Body::from(body.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot")
            .status()
    }

    /// Drive a single oneshot request through the full relay router and return
    /// `(status, response_headers, body_bytes)` for exact-byte assertions.
    async fn oneshot_request_full(
        state: Arc<crate::state::AppState>,
        method: &str,
        uri: &str,
        host: &str,
        headers: axum::http::HeaderMap,
        body: &[u8],
    ) -> (axum::http::StatusCode, axum::http::HeaderMap, bytes::Bytes) {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;

        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", host);
        for (name, value) in &headers {
            builder = builder.header(name, value);
        }
        let resp = crate::router::build_router(state)
            .oneshot(
                builder
                    .body(Body::from(body.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot");
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let resp_body = to_bytes(resp.into_body(), 8192).await.unwrap_or_default();
        (status, resp_headers, resp_body)
    }

    // ── HTTP auth access lines: one line, at the final decision ─────────────

    const QUERY_BODY: &[u8] = br#"[{"kinds":[1],"limit":1}]"#;

    /// `state` with a community at a fresh host, and that host.
    async fn with_community(state: &crate::state::AppState) -> String {
        let host = format!("auth-line-{}.local", uuid::Uuid::new_v4().simple());
        state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community");
        host
    }

    /// POST a NIP-98-signed `/query` through the full router; returns the
    /// status and the request's access auth lines.
    async fn signed_query_auth_lines(
        state: Arc<crate::state::AppState>,
        host: &str,
        keys: &Keys,
    ) -> (axum::http::StatusCode, Vec<serde_json::Value>) {
        let headers =
            make_nip98_headers(keys, &format!("https://{host}/query"), "POST", QUERY_BODY);
        let (_guard, out) = crate::access::tests::capture_scoped();
        let status = oneshot_request(state, "POST", "/query", host, headers, QUERY_BODY).await;
        let lines = out
            .lines()
            .into_iter()
            .filter(|line| line["event"] == "http")
            .collect();
        (status, lines)
    }

    /// Full NIP-98 sign-in on a closed relay with NIP-OA admission off: an
    /// ownerless member agent's signed `/query` with a NIP-OA tag records its
    /// owner; removing the owner removes the agent, whose next `/query` is
    /// refused as a non-member. A tag naming another owner than the stored one
    /// is refused as a mismatch, not as storage trouble.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn signed_query_records_owner_and_cascades_on_closed_relay() {
        let mut state = (*nip_fi_off_test_state().await.expect("local Postgres")).clone();
        {
            let config = Arc::make_mut(&mut state.config);
            config.require_relay_membership = true;
            config.allow_nip_oa_auth = false;
        }
        let state = Arc::new(state);
        let host = format!("owner-query-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let (owner, agent, conflicted, other_owner) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        for keys in [&owner, &agent, &conflicted] {
            buzz_db::relay_members::add_relay_member(
                state.db.pool(),
                community,
                &keys.public_key().to_hex(),
                "member",
                None,
                &Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("add member");
        }
        let query = |keys: &Keys| {
            let (state, host, keys) = (state.clone(), host.clone(), keys.clone());
            let owner = owner.clone();
            async move {
                let mut headers =
                    make_nip98_headers(&keys, &format!("https://{host}/query"), "POST", QUERY_BODY);
                let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &keys.public_key(), "")
                    .expect("sign NIP-OA credential");
                headers.insert("x-auth-tag", tag.parse().expect("header value"));
                let (_guard, out) = crate::access::tests::capture_scoped();
                let (status, _, body) =
                    oneshot_request_full(state, "POST", "/query", &host, headers, QUERY_BODY).await;
                let reason = out
                    .lines()
                    .into_iter()
                    .find(|line| line["event"] == "http")
                    .and_then(|line| line["reason"].as_str().map(str::to_owned));
                (status, reason, String::from_utf8_lossy(&body).into_owned())
            }
        };

        let (status, _, _) = query(&agent).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(state
            .db
            .is_agent_owner(
                Scope::Home(community),
                agent.public_key().as_bytes(),
                owner.public_key().as_bytes()
            )
            .await
            .expect("owner lookup"));

        buzz_db::relay_members::remove_relay_member(
            state.db.pool(),
            community,
            &owner.public_key().to_hex(),
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("remove owner");
        let (status, reason, _) = query(&agent).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(reason.as_deref(), Some("not_relay_member"));

        for keys in [&conflicted, &other_owner] {
            state
                .db
                .ensure_user(Scope::Home(community), keys.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                Scope::Home(community),
                conflicted.public_key().as_bytes(),
                other_owner.public_key().as_bytes(),
            )
            .await
            .expect("seed other owner"));
        let (status, reason, body) = query(&conflicted).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(reason.as_deref(), Some("owner_mismatch"));
        assert!(
            body.contains(crate::api::relay_members::OWNER_MISMATCH),
            "{body}"
        );
    }

    fn assert_one_auth_line(
        lines: &[serde_json::Value],
        outcome: &str,
        reason: Option<&str>,
    ) -> serde_json::Value {
        assert_eq!(lines.len(), 1, "exactly one access line: {lines:?}");
        let line = &lines[0];
        assert_eq!(line["outcome"], outcome, "{line}");
        match reason {
            Some(reason) => assert_eq!(line["reason"], reason, "{line}"),
            None => assert!(line.get("reason").is_none(), "{line}"),
        }
        assert_eq!(line["route"], "/query");
        line.clone()
    }

    /// The same signed `/query` sent twice: the second is refused by the
    /// replay check inside `ProvenCaller`, and that refusal is its one line.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn replayed_query_logs_one_failed_line() {
        /// Admits each event id once, like the Redis guard.
        struct SeenOnce(std::sync::Mutex<std::collections::HashSet<String>>);
        impl Nip98ReplayGuard for SeenOnce {
            fn try_mark_in_scope<'a>(
                &'a self,
                scope: &'a str,
                event_id: &'a nostr::EventId,
                _ttl_secs: u64,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>>
                        + Send
                        + 'a,
                >,
            > {
                let fresh = self
                    .0
                    .lock()
                    .expect("seen set")
                    .insert(format!("{scope}:{event_id}"));
                Box::pin(async move { Ok(fresh) })
            }
        }
        let mut state = (*nip_fi_off_test_state().await.expect("local Postgres")).clone();
        state.nip98_replay = Arc::new(SeenOnce(Default::default()));
        let state = Arc::new(state);
        let host = with_community(&state).await;
        let keys = Keys::generate();
        let headers =
            make_nip98_headers(&keys, &format!("https://{host}/query"), "POST", QUERY_BODY);
        let (_guard, out) = crate::access::tests::capture_scoped();
        for expected in [
            axum::http::StatusCode::OK,
            axum::http::StatusCode::UNAUTHORIZED,
        ] {
            let status = oneshot_request(
                Arc::clone(&state),
                "POST",
                "/query",
                &host,
                headers.clone(),
                QUERY_BODY,
            )
            .await;
            assert_eq!(status, expected);
        }
        let lines: Vec<_> = out
            .lines()
            .into_iter()
            .filter(|line| line["event"] == "http")
            .collect();
        assert_eq!(lines.len(), 2, "one line per request: {lines:?}");
        assert_eq!(lines[0]["outcome"], "success", "{lines:?}");
        assert_one_auth_line(&lines[1..], "failed", Some("nip98_replay"));
        assert_eq!(
            lines[1]["status"], 401,
            "a refused login keeps its status: {lines:?}"
        );
    }

    /// A served `/query` that returns nothing writes one DEBUG access line: the login, the route's
    /// status and result count, and the filter summary, and no separate
    /// bridge line.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn query_writes_one_line_with_login_outcome_and_filters() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let keys = Keys::generate();
        let headers =
            make_nip98_headers(&keys, &format!("https://{host}/query"), "POST", QUERY_BODY);
        let (_guard, out) = crate::access::tests::capture_scoped();
        let status = oneshot_request(state, "POST", "/query", &host, headers, QUERY_BODY).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(!out.raw().contains("HTTP bridge request"), "{}", out.raw());
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "one line per request: {lines:?}");
        let line = &lines[0];
        assert_eq!(line["level"], "DEBUG", "{line}");
        assert_eq!(line["event"], "http", "{line}");
        assert_eq!(line["outcome"], "success", "{line}");
        assert!(line.get("reason").is_none(), "{line}");
        assert_eq!(line["method"], "nip98", "{line}");
        assert_eq!(line["pubkey"], keys.public_key().to_hex(), "{line}");
        assert_eq!(line["pubkey_verified"], true, "{line}");
        assert_eq!(line["route"], "/query", "{line}");
        assert_eq!(line["status"], 200, "{line}");
        assert_eq!(line["result_count"], 0, "{line}");
        assert_eq!(
            (&line["kinds"], &line["limit"]),
            (&"1".into(), &1.into()),
            "{line}"
        );
        assert_eq!(line["authors"], "*", "an open dimension is `*`: {line}");
    }

    /// Every HTTP line names its verb itself, since the `http.request` span
    /// is absent under an access-only filter and when a request is dropped
    /// (Tower enters the span only while polling).
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn http_lines_carry_the_verb_without_the_span() {
        use crate::access::tests::{assert_one_aborted_line, capture_access_only};
        use tracing::Level;
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let community = crate::tenant::bind_community(&state.db, &host)
            .await
            .expect("bind community")
            .community();
        let keys = Keys::generate();

        // A served, non-empty read under an access-only INFO filter.
        let event = EventBuilder::new(Kind::TextNote, "")
            .sign_with_keys(&keys)
            .expect("sign event");
        state
            .db
            .insert_event(Scope::Home(community), &event)
            .await
            .expect("insert event");
        let body = format!(
            r#"[{{"kinds":[1],"authors":["{}"]}}]"#,
            keys.public_key().to_hex()
        );
        let headers = make_nip98_headers(
            &keys,
            &format!("https://{host}/query"),
            "POST",
            body.as_bytes(),
        );
        let (guard, out) = capture_access_only(Level::INFO);
        let status = oneshot_request(
            Arc::clone(&state),
            "POST",
            "/query",
            &host,
            headers,
            body.as_bytes(),
        )
        .await;
        drop(guard);
        assert_eq!(status, axum::http::StatusCode::OK);
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "exactly one access line: {lines:?}");
        let line = &lines[0];
        assert_eq!(
            (&line["level"], &line["result_count"]),
            (&"INFO".into(), &1.into()),
            "{line}"
        );
        assert_eq!(line["http_method"], "POST", "{line}");
        assert_eq!(line["pubkey"], keys.public_key().to_hex(), "{line}");
        assert!(!out.raw().contains("http.request"), "{}", out.raw());

        // A refusal under an access-only WARN filter.
        let mut members_only = (*state).clone();
        Arc::make_mut(&mut members_only.config).require_relay_membership = true;
        let outsider = Keys::generate();
        let headers = make_nip98_headers(
            &outsider,
            &format!("https://{host}/query"),
            "POST",
            QUERY_BODY,
        );
        let (guard, out) = capture_access_only(Level::WARN);
        let status = oneshot_request(
            Arc::new(members_only),
            "POST",
            "/query",
            &host,
            headers,
            QUERY_BODY,
        )
        .await;
        drop(guard);
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        let line = assert_one_auth_line(&out.lines(), "denied", Some("not_relay_member"));
        assert_eq!(line["level"], "WARN", "{line}");
        assert_eq!(line["http_method"], "POST", "{line}");
        assert_eq!(line["pubkey"], outsider.public_key().to_hex(), "{line}");

        // A request dropped mid-replay, with every target on.
        let mut stalled = (*state).clone();
        let replay = Arc::new(crate::access::tests::StallingReplayGuard::default());
        stalled.nip98_replay = replay.clone();
        let headers =
            make_nip98_headers(&keys, &format!("https://{host}/query"), "POST", QUERY_BODY);
        let (guard, out) = crate::access::tests::capture_scoped();
        tokio::select! {
            _ = oneshot_request(Arc::new(stalled), "POST", "/query", &host, headers, QUERY_BODY) => {
                panic!("the replay check must stall");
            }
            () = replay.arrived.notified() => {}
        }
        drop(guard);
        let line = assert_one_aborted_line(&out, &keys.public_key());
        assert_eq!(line["http_method"], "POST", "{line}");
        assert_eq!(line["route"], "/query", "{line}");
    }

    /// POST `body` to `route` signed by `keys` for `signed_url`, and return
    /// the status and every access line the request wrote.
    async fn post_access_lines(
        state: Arc<crate::state::AppState>,
        host: &str,
        route: &str,
        signed_url: &str,
        keys: &Keys,
        body: &[u8],
    ) -> (axum::http::StatusCode, Vec<serde_json::Value>, String) {
        let headers = make_nip98_headers(keys, signed_url, "POST", body);
        let (_guard, out) = crate::access::tests::capture_scoped();
        let status = oneshot_request(state, "POST", route, host, headers, body).await;
        (status, out.lines(), out.raw())
    }

    /// A refused `/events` write logs a fixed code; the event's own tag
    /// values, which the rejection message quotes, appear nowhere.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn rejected_write_logs_a_fixed_code_never_tag_text() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let keys = Keys::generate();
        for (tag, marker) in [
            ("visibility", "LEAKMARKERVISIBILITY7f3a"),
            ("channel_type", "LEAKMARKERCHANNELTYPE9c1d"),
        ] {
            let event = nostr::EventBuilder::new(nostr::Kind::Custom(9007), "")
                .tags([
                    nostr::Tag::parse(["name", "marker-test"]).unwrap(),
                    nostr::Tag::parse([tag, marker]).unwrap(),
                ])
                .sign_with_keys(&keys)
                .unwrap();
            let body = serde_json::to_vec(&event).unwrap();
            let url = format!("https://{host}/events");
            let (status, lines, raw) =
                post_access_lines(Arc::clone(&state), &host, "/events", &url, &keys, &body).await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{raw}");
            assert!(!raw.contains(marker), "tag text leaked into logs: {raw}");
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0]["reject_reason"], "invalid", "{}", lines[0]);
            assert_eq!(lines[0]["accepted"], false, "{}", lines[0]);
        }
    }

    /// A served artifact `/query` and `/count` record which kinds, channel
    /// and limit they read, like any other read. A client-defined tag the
    /// plain filter parser rejects (`#1`) narrows the read but must not cancel
    /// its summary, and its value is never logged.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn artifact_reads_log_their_filter_summary() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let keys = Keys::generate();
        let channel = uuid::Uuid::new_v4().to_string();
        let marker = "CUSTOMTAGMARKER4b2e";
        let plain = serde_json::json!({"artifact": "current", "kinds": [45010], "#h": [channel], "limit": 1});
        let mut custom = plain.clone();
        custom["#1"] = serde_json::json!([marker]);
        for filter in [plain, custom] {
            let body = serde_json::to_vec(&[filter]).unwrap();
            for route in ["/query", "/count"] {
                let url = format!("https://{host}{route}");
                let (status, lines, raw) =
                    post_access_lines(Arc::clone(&state), &host, route, &url, &keys, &body).await;
                assert_eq!(status, axum::http::StatusCode::OK, "{raw}");
                assert_eq!(lines.len(), 1, "{lines:?}");
                let line = &lines[0];
                assert_eq!(line["route"], route, "{line}");
                assert_eq!(line["kinds"], "45010", "{line}");
                assert_eq!(line["channel_ids"], channel.as_str(), "{line}");
                assert_eq!(line["limit"], 1, "{line}");
                assert_eq!(line["filters"], 1, "{line}");
                assert!(!raw.contains(marker), "custom tag value logged: {raw}");
            }
        }
    }

    /// `/query` and `/count` count each admitted read in `buzz_reads_total` by
    /// actor and filter shape. A signed read with a valid NIP-OA tag is
    /// `agent`. The proof is per request: the same agent key, already linked
    /// to its owner, is `human` on a later read without the tag. A refused
    /// read, or one whose filters fail to parse, counts nothing. A NIP-AR read
    /// is shaped by the predicates it selects on, also inside a summary or
    /// incremental wrapper, as the same sync over WebSocket is.
    /// Mutations: drop `admitted_agent` from `ProvenCaller::admit_member`,
    /// return the delegation-only owner from the membership gate, classify by
    /// the stored owner, drop either `count_read` call, count before the
    /// filter parse, or shape the wrapper instead of its query → RED.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn bridge_reads_are_counted_by_actor_and_shape() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let (owner, agent, human) = (Keys::generate(), Keys::generate(), Keys::generate());
        let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "")
            .expect("sign NIP-OA credential");
        let mentions = serde_json::to_vec(&serde_json::json!([
            {"kinds": [1], "#p": [agent.public_key().to_hex()], "limit": 1}
        ]))
        .expect("mentions filter");
        // A different body gives the untagged agent read its own NIP-98
        // event, so the replay guard does not refuse it.
        let untagged = br#"[{"kinds":[1],"limit":2}]"#.as_slice();
        let (recorder, handle) = crate::metrics::readiness_test_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let channel = uuid::Uuid::new_v4().to_string();
        let current = serde_json::json!({"artifact": "current", "#h": [channel], "#d": [channel]});
        let artifact_reads = [
            ("/query", serde_json::json!([current])),
            ("/count", serde_json::json!([current])),
            (
                "/query",
                serde_json::json!([{"artifact": "summary", "query": current, "bodyContains": "x"}]),
            ),
            (
                "/query",
                serde_json::json!([{"artifact": "incremental", "query": current}]),
            ),
        ];
        for (route, filters) in artifact_reads {
            let body = serde_json::to_vec(&filters).expect("artifact filters");
            let url = format!("https://{host}{route}");
            let status = oneshot_request(
                state.clone(),
                "POST",
                route,
                &host,
                make_nip98_headers(&human, &url, "POST", &body),
                &body,
            )
            .await;
            assert_ne!(status, StatusCode::UNAUTHORIZED, "{route} {filters}");
        }
        for route in ["/query", "/count"] {
            let url = format!("https://{host}{route}");
            // Admitted, but the filter does not parse.
            let invalid = br##"[{"kinds":[1],"#p":null}]"##.as_slice();
            assert_eq!(
                oneshot_request(
                    state.clone(),
                    "POST",
                    route,
                    &host,
                    make_nip98_headers(&human, &url, "POST", invalid),
                    invalid,
                )
                .await,
                StatusCode::BAD_REQUEST,
                "{route}"
            );
            let mut tagged = make_nip98_headers(&agent, &url, "POST", &mentions);
            tagged.insert("x-auth-tag", tag.parse().expect("header value"));
            let cases = [
                (tagged, mentions.as_slice(), StatusCode::OK),
                (
                    make_nip98_headers(&agent, &url, "POST", untagged),
                    untagged,
                    StatusCode::OK,
                ),
                (
                    make_nip98_headers(&human, &url, "POST", QUERY_BODY),
                    QUERY_BODY,
                    StatusCode::OK,
                ),
                (HeaderMap::new(), QUERY_BODY, StatusCode::UNAUTHORIZED),
            ];
            for (headers, body, status) in cases {
                assert_eq!(
                    oneshot_request(state.clone(), "POST", route, &host, headers, body).await,
                    status,
                    "{route}"
                );
            }
        }

        assert_eq!(
            counted_http_reads(&handle.render()),
            [
                r#"buzz_reads_total{transport="http",actor_type="agent",shape="mentions"} 2"#,
                r#"buzz_reads_total{transport="http",actor_type="human",shape="dtag"} 4"#,
                r#"buzz_reads_total{transport="http",actor_type="human",shape="other"} 4"#,
            ]
        );
    }

    /// The nonzero `buzz_reads_total` lines for HTTP reads, sorted.
    fn counted_http_reads(exported: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = exported
            .lines()
            .filter(|line| {
                line.starts_with(r#"buzz_reads_total{transport="http""#) && !line.ends_with(" 0")
            })
            .collect();
        lines.sort_unstable();
        lines
    }

    /// Assert `lines` is one refusal for `route` carrying `status`, the
    /// status the client actually received.
    fn assert_one_refusal(
        lines: &[serde_json::Value],
        route: &str,
        status: axum::http::StatusCode,
    ) {
        assert_eq!(lines.len(), 1, "one line per refused request: {lines:?}");
        let line = &lines[0];
        assert_eq!(line["route"], route, "{line}");
        assert_eq!(line["status"], status.as_u16(), "{line}");
        assert_eq!(line["level"], "WARN", "{line}");
        assert_ne!(line["outcome"], "success", "{line}");
    }

    /// Off mode: a proof signed for another URL is refused 401, and its one
    /// line says so.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn off_mode_bad_proof_logs_route_and_status() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let wrong = format!("https://{host}/elsewhere");
        let (status, lines, _) = post_access_lines(
            state,
            &host,
            "/query",
            &wrong,
            &Keys::generate(),
            QUERY_BODY,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        assert_one_refusal(&lines, "/query", status);
    }

    /// Enforce mode: a missing assertion (refused by the router guard) and a
    /// bad proof beside a valid assertion (refused by the handler's
    /// admission, which remaps the proof's 401) each log the status sent.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn enforce_mode_refusals_log_route_and_final_status() {
        let keys = Keys::generate();

        let state = nip_fi_enforce_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let url = format!("https://{host}/query");
        let (status, lines, _) =
            post_access_lines(state, &host, "/query", &url, &keys, QUERY_BODY).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        assert_one_refusal(&lines, "/query", status);
        assert_eq!(lines[0]["reason"], "assertion_missing", "{}", lines[0]);

        let state = nip_fi_enforce_test_state_with_verifier()
            .await
            .expect("local Postgres");
        let host = with_community(&state).await;
        let headers = same_key_nip98_and_assertion_headers(
            &keys,
            &format!("https://{host}/elsewhere"),
            "POST",
            QUERY_BODY,
        );
        let (_guard, out) = crate::access::tests::capture_scoped();
        let status = oneshot_request(state, "POST", "/query", &host, headers, QUERY_BODY).await;
        assert!(status.is_client_error(), "{status}");
        let lines = out.lines();
        assert_one_refusal(&lines, "/query", status);
        assert_eq!(lines[0]["method"], "nip98", "{}", lines[0]);
    }

    /// DenyProtected: the unconditional 503 logs its route and status.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn deny_protected_refusal_logs_route_and_status() {
        let state = nip_fi_deny_protected_test_state()
            .await
            .expect("local Postgres");
        let host = with_community(&state).await;
        let url = format!("https://{host}/query");
        let (status, lines, _) =
            post_access_lines(state, &host, "/query", &url, &Keys::generate(), QUERY_BODY).await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_one_refusal(&lines, "/query", status);
    }

    /// A valid proof from a banned identity is refused by the ban check
    /// after replay: one `denied` line, never a `success`.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn banned_query_logs_one_denied_line() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let tenant = crate::tenant::bind_community(&state.db, &host)
            .await
            .expect("bind community");
        let keys = Keys::generate();
        sqlx::query(
            "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
             VALUES ($1, $2, true, $2)",
        )
        .bind(tenant.community().as_uuid())
        .bind(keys.public_key().to_bytes().as_slice())
        .execute(state.db.pool())
        .await
        .expect("ban");
        let (status, lines) = signed_query_auth_lines(state, &host, &keys).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        assert_one_auth_line(&lines, "denied", Some("banned"));
    }

    /// On a members-only relay a valid proof from a nonmember is refused by
    /// the membership check: one `denied` line.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn nonmember_query_logs_one_denied_line() {
        let mut state = (*nip_fi_off_test_state().await.expect("local Postgres")).clone();
        Arc::make_mut(&mut state.config).require_relay_membership = true;
        let host = with_community(&state).await;
        let (status, lines) =
            signed_query_auth_lines(Arc::new(state), &host, &Keys::generate()).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        assert_one_auth_line(&lines, "denied", Some("not_relay_member"));
    }

    /// The shared API rate limit refuses before replay: one `denied` line
    /// for an exhausted quota and for an unreachable limiter.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres and Redis"]
    async fn rate_limited_query_logs_one_denied_line() {
        let base = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&base).await;

        let mut quota = (*base).clone();
        quota.feature_flags = Arc::new(crate::settings::provider::FeatureFlags::fixed([(
            crate::settings::HUMAN_API_CALLS_PER_MIN.key,
            crate::settings::flags::Value::Int(1),
        )]));
        // A limit of one: the first query spends it, the second is refused.
        let quota = Arc::new(quota);
        let keys = Keys::generate();
        signed_query_auth_lines(Arc::clone(&quota), &host, &keys).await;
        let (status, lines) = signed_query_auth_lines(quota, &host, &keys).await;
        assert_eq!(status, axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert_one_auth_line(&lines, "denied", Some("quota_exceeded"));

        let mut unavailable = (*base).clone();
        let dead = buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("redis pool");
        unavailable.admission_rate_limiter =
            Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(dead));
        let (status, lines) =
            signed_query_auth_lines(Arc::new(unavailable), &host, &Keys::generate()).await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_one_auth_line(&lines, "denied", Some("admission_unavailable"));
    }

    /// The outer assertion guard refuses before any handler runs, so it logs
    /// the refusal itself: a missing assertion in Enforce and every request
    /// in DenyProtected. In Shadow it refuses nothing and logs nothing, so the
    /// handler's own line is the request's only one.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn assertion_guard_logs_its_refusals_and_shadow_logs_nothing() {
        let enforce = nip_fi_enforce_test_state().await.expect("local Postgres");
        let host = with_community(&enforce).await;
        let keys = Keys::generate();

        let (status, lines) = signed_query_auth_lines(enforce.clone(), &host, &keys).await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
        let line = assert_one_auth_line(&lines, "failed", Some("assertion_missing"));
        assert_eq!(line["method"], "nip_fi");

        let mut deny = (*enforce).clone();
        Arc::make_mut(&mut deny.config).nip_fi.mode = buzz_auth::NipFiMode::DenyProtected;
        let (status, lines) = signed_query_auth_lines(Arc::new(deny), &host, &keys).await;
        assert_eq!(status, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_one_auth_line(&lines, "denied", Some("authorization_unavailable"));

        let mut shadow = (*enforce).clone();
        Arc::make_mut(&mut shadow.config).nip_fi.mode = buzz_auth::NipFiMode::Shadow;
        let (status, lines) = signed_query_auth_lines(Arc::new(shadow), &host, &keys).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let line = assert_one_auth_line(&lines, "success", None);
        assert_eq!(line["method"], "nip98");
    }

    /// A failed workflow-deletion write reaches the HTTP ERROR log as a fixed
    /// kind: a database error quoting the event's content never appears.
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "requires Postgres"]
    async fn failed_workflow_deletion_logs_no_database_error_text() {
        let state = nip_fi_off_test_state().await.expect("local Postgres");
        let host = with_community(&state).await;
        let marker = format!("wfdel-marker-{}", uuid::Uuid::new_v4().simple());
        // A row trigger that fails with the inserted content as its message,
        // for marker events only.
        for sql in [
            "CREATE OR REPLACE FUNCTION access_log_test_fail() RETURNS trigger \
             LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION '%', NEW.content; END$$",
            "DROP TRIGGER IF EXISTS access_log_test_fail ON events",
            "CREATE TRIGGER access_log_test_fail BEFORE INSERT ON events FOR EACH ROW \
             WHEN (NEW.content LIKE 'wfdel-marker-%') EXECUTE FUNCTION access_log_test_fail()",
        ] {
            sqlx::query(sql)
                .execute(state.db.pool())
                .await
                .expect("install trigger");
        }

        let keys = Keys::generate();
        let coordinate = format!(
            "30620:{}:{}",
            keys.public_key().to_hex(),
            uuid::Uuid::new_v4()
        );
        let event = nostr::EventBuilder::new(nostr::Kind::EventDeletion, &marker)
            .tag(nostr::Tag::parse(["a", &coordinate]).unwrap())
            .sign_with_keys(&keys)
            .unwrap();
        let body = nostr::JsonUtil::as_json(&event).into_bytes();
        let headers = make_nip98_headers(&keys, &format!("https://{host}/events"), "POST", &body);
        let (guard, out) = crate::access::tests::capture_scoped();
        // Catch a panic in the request so the shared trigger is removed first.
        let status = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
            oneshot_request(Arc::clone(&state), "POST", "/events", &host, headers, &body),
        ))
        .await;
        drop(guard);
        sqlx::query("DROP TRIGGER IF EXISTS access_log_test_fail ON events")
            .execute(state.db.pool())
            .await
            .expect("remove trigger");
        let status = status.unwrap_or_else(|panic| std::panic::resume_unwind(panic));

        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let raw = out.raw();
        let error = raw
            .lines()
            .find(|line| line.contains("\"level\":\"ERROR\""))
            .unwrap_or_else(|| panic!("an ERROR line: {raw}"));
        assert!(error.contains("workflow deletion write failed"), "{error}");
        assert!(!raw.contains(&marker), "marker leaked: {raw}");
    }

    // ── F4: bridge POST /events — enforce mode, no assertion → 401 ──────────
    //
    // Exercises the OUTER assertion guard in `router.rs` (not the per-handler
    // gate): build_router with no Nostr-Federated-Identity header → guard fires
    // before the handler runs → 401 `authentication required\n`.
    //
    // Falsifying mutation: removing the outer `nip_fi_assertion_guard` layer
    // from `build_router` does NOT change this test — the per-handler
    // `admit_nip_fi_http_on_state` call in `submit_event` also denies 401
    // `authentication required\n` when no assertion is present. This test
    // proves the outer guard fires (and its error path is exercised), not
    // that it is the sole denial point for missing-assertion requests.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_bridge_events_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}/events");
        let auth_headers = make_nip98_headers(&keys, &url, "POST", b"{}");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            "/events",
            &host,
            auth_headers,
            b"{}",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: POST /events with valid NIP-98 + no assertion MUST deny 401 \
             [FI-TRACE-HTTP-INGRESS]; if this fails the admit_nip_fi_http_on_state gate was \
             removed from submit_event"
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "/events: exact MissingEvidence body must be 'authentication required\\n'"
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "/events: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "/events: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── F4: bridge POST /query — enforce mode, no assertion → 401 ───────────
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_bridge_query_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}/query");
        let auth_headers = make_nip98_headers(&keys, &url, "POST", b"[]");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            "/query",
            &host,
            auth_headers,
            b"[]",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: POST /query with valid NIP-98 + no assertion MUST deny 401 \
             [FI-TRACE-HTTP-INGRESS]; if this fails the admit_nip_fi_http_on_state gate was \
             removed from query_events"
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "/query: exact MissingEvidence body must be 'authentication required\\n'"
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "/query: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "/query: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── F4: bridge POST /count — enforce mode, no assertion → 401 ───────────
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_bridge_count_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}/count");
        let auth_headers = make_nip98_headers(&keys, &url, "POST", b"[]");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            "/count",
            &host,
            auth_headers,
            b"[]",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: POST /count with valid NIP-98 + no assertion MUST deny 401 \
             [FI-TRACE-HTTP-INGRESS]; if this fails the admit_nip_fi_http_on_state gate was \
             removed from count_events"
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "/count: exact MissingEvidence body must be 'authentication required\\n'"
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "/count: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "/count: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── F4: moderation GET — enforce mode, no assertion → 401 ───────────────
    //
    // Shared witness for all three moderation routes: they share
    // `authorize_moderation_read` which calls `admit_nip_fi_http_on_state`.
    //
    // The 401 is produced by the OUTER `nip_fi_assertion_guard` layer in
    // `build_router`: no `Nostr-Federated-Identity` header → MissingEvidence →
    // 401 `authentication required\n`.
    //
    // Note: removing only the outer guard does NOT change this test — the
    // handler's own `admit_nip_fi_http_on_state` also fires 401 on missing
    // assertion.  This test witnesses the outer guard fires first and its
    // error path is exercised; it does not claim the outer guard is the sole
    // denial point.  The same-key positive (below) is the complement witness.
    //
    // The exact body/CT/challenge oracles discriminate any implementation that
    // returns a different status or body (e.g. application-level 403 if both
    // admission layers were removed).
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_moderation_reports_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}/moderation/reports");
        let auth_headers = make_nip98_headers(&keys, &url, "GET", b"");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "GET",
            "/moderation/reports",
            &host,
            auth_headers,
            b"",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: GET /moderation/reports with valid NIP-98 + no assertion MUST \
             deny 401 [FI-TRACE-HTTP-INGRESS]; outer nip_fi_assertion_guard fires on missing \
             Nostr-Federated-Identity header → MissingEvidence → 401."
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "/moderation/reports: exact MissingEvidence body must be 'authentication required\\n'"
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "/moderation/reports: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "/moderation/reports: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── F4: GIF search — enforce mode, no assertion → 401 ───────────────────
    //
    // Shared witness for both GIF routes (search + share both go through
    // `authenticate` which calls `admit_nip_fi_http_on_state`).
    //
    // The 401 is produced by the OUTER `nip_fi_assertion_guard` layer in
    // `build_router`: no `Nostr-Federated-Identity` header → MissingEvidence →
    // 401 `authentication required\n`.
    //
    // Note: removing only the outer guard does NOT change this test — the
    // handler's own `admit_nip_fi_http_on_state` in `authenticate_member_post` also
    // fires 401 on missing assertion.  This test witnesses the outer guard fires
    // first and its error path is exercised; it does not claim the outer guard is
    // the sole denial point.  The same-key positive (below) is the complement witness.
    //
    // The exact body/CT/challenge oracles discriminate any implementation that
    // returns a different status or body (e.g. 404 if BOTH admission layers were
    // removed and Klipy config was absent).
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_gif_search_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}{}", crate::api::gifs::SEARCH_PATH);
        let auth_headers = make_nip98_headers(&keys, &url, "POST", b"{}");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            crate::api::gifs::SEARCH_PATH,
            &host,
            auth_headers,
            b"{}",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: POST {} with valid NIP-98 + no assertion MUST deny 401 \
             [FI-TRACE-HTTP-INGRESS]; outer nip_fi_assertion_guard fires on missing \
             Nostr-Federated-Identity header → MissingEvidence → 401.",
            crate::api::gifs::SEARCH_PATH
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "GIF search: exact MissingEvidence body must be 'authentication required\\n'. \
             Note: GIF 404 → NIP-FI 401 is a known exception (gifs.rs → bridge → api_error() \
             for the Off path); Enforce must still produce exact NIP-FI bytes."
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "GIF search: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "GIF search: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── F4: workflow runs — enforce mode, no assertion → 401 ────────────────
    //
    // Shared witness for both workflow routes (`authorize_workflow_read`
    // calls `admit_nip_fi_http_on_state`).
    //
    // The 401 is produced by the OUTER `nip_fi_assertion_guard` layer in
    // `build_router`: no `Nostr-Federated-Identity` header → MissingEvidence →
    // 401 `authentication required\n`.  The per-handler gate is unreachable.
    //
    // Removing only the outer guard does not change this 401: the request then
    // reaches `authorize_workflow_read`, whose `admit_nip_fi_http_on_state`
    // (workflows.rs) denies the same missing assertion with the same
    // MissingEvidence bytes.  The handler-level gate is witnessed separately by
    // the same-key positive and mismatched-key controls below.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_workflow_runs_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let workflow_id = uuid::Uuid::new_v4();
        let keys = Keys::generate();
        let path = format!("/workflows/{workflow_id}/runs");
        let url = format!("https://{host}{path}");
        let auth_headers = make_nip98_headers(&keys, &url, "GET", b"");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "GET",
            &path,
            &host,
            auth_headers,
            b"",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI enforce mode: GET {path} with valid NIP-98 + no assertion MUST deny 401 \
             [FI-TRACE-HTTP-INGRESS]; outer nip_fi_assertion_guard fires on missing \
             Nostr-Federated-Identity header → MissingEvidence → 401."
        );
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "{path}: exact MissingEvidence body must be 'authentication required\\n'"
        );
        let ct = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            ct, "text/plain; charset=utf-8",
            "{path}: 401 content-type must be text/plain; charset=utf-8"
        );
        let www_auth = resp_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            www_auth, "Nostr",
            "{path}: 401 must carry WWW-Authenticate: Nostr"
        );
    }

    // ── GIF search — Enforce mode, same-key admission → reaches handler ───────
    //
    // Positive control for `nip_fi_enforce_gif_search_no_assertion_is_401`:
    // a valid NIP-FI assertion + valid same-key NIP-98 MUST pass admission and
    // reach the GIF handler.  The handler returns 404 (GIF search not configured)
    // — which is NOT 401/403, proving the NIP-FI gate did not deny the request.
    //
    // Falsifying mutation: make the NIP-FI verifier always-deny → same-key
    // request returns 403 AuthorizationDenied → 404 assertion fires.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_gif_search_same_key_admission_succeeds() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-gif-positive-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // `nip_fi_enforce_test_state` pins `config.klipy = None`.
        let keys = Keys::generate();
        let url = format!("https://{host}{}", crate::api::gifs::SEARCH_PATH);
        let headers = same_key_nip98_and_assertion_headers(&keys, &url, "POST", b"{}");

        let (status, _resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            crate::api::gifs::SEARCH_PATH,
            &host,
            headers,
            b"{}",
        ));

        // Admission passes → handler fires → GIF config absent → exact 404.
        // Falsifying mutation: make verifier always-deny → 403 AuthorizationDenied.
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "GIF search same-key positive: NIP-FI MUST admit and handler MUST return 404 \
             (GIF provider not configured). \
             If 401: NIP-FI MissingEvidence — outer guard or assertion check denying. \
             If 403: NIP-FI AuthorizationDenied — verifier or pairing denying. \
             Body: {body:?}"
        );
        // Verify exact body: api_error(NOT_FOUND, "GIF search is not configured") → JSON.
        let body_json: serde_json::Value =
            serde_json::from_slice(&body).expect("404 body must be valid JSON");
        assert_eq!(
            body_json.get("error").and_then(|v| v.as_str()),
            Some("GIF search is not configured"),
            "GIF search same-key positive: exact 404 body must be JSON \
             {{\"error\":\"GIF search is not configured\"}}. \
             Falsifying mutation: make handler always-deny → 403 body differs."
        );
    }

    // ── Profile name search — Enforce mode, end to end ─────────────────────
    //
    // An admitted member gets signed kind:0 events whose `name` or
    // `display_name` matches. A profile that carries the query only in its
    // avatar data URL, `about` or `nip05` is not returned.
    #[test]
    #[ignore = "requires Postgres"]
    fn profile_search_same_key_returns_only_name_matches() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-profile-search-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        let community = rt
            .block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community")
            .id;

        let store = |content: &str| {
            let event = nostr::EventBuilder::new(nostr::Kind::Metadata, content)
                .sign_with_keys(&Keys::generate())
                .expect("sign profile");
            rt.block_on(
                state
                    .db
                    .replace_addressable_event(Scope::Home(community), &event),
            )
            .expect("store profile");
            event
        };
        let named = store(r#"{"name":"wes","display_name":"Wes Anderson"}"#);
        store(r#"{"name":"pollen","picture":"data:image/png;base64,P7+Wes+dYL"}"#);
        store(r#"{"name":"pollen","about":"Wes' bestie","nip05":"wes@example.com"}"#);

        let keys = Keys::generate();
        let body = br#"{"query":"WES"}"#;
        let url = format!("https://{host}{}", crate::api::profiles::SEARCH_PATH);
        let headers = same_key_nip98_and_assertion_headers(&keys, &url, "POST", body);

        let (status, _resp_headers, resp) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            crate::api::profiles::SEARCH_PATH,
            &host,
            headers,
            body,
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "body: {:?}",
            String::from_utf8_lossy(&resp)
        );
        let events: Vec<nostr::Event> =
            serde_json::from_slice(&resp).expect("response is a JSON array of events");
        assert_eq!(events, vec![named]);
        assert!(
            events[0].verify().is_ok(),
            "returned event keeps its signature"
        );
    }

    // ── Profile name search — verified names, end to end ───────────────────
    //
    // Where the community advertises verified profiles, a member finds a
    // person by a name only their relay-signed kind:30382 carries, and gets
    // their kind:0 and that kind:30382. Without the advertisement, the same
    // query finds nobody.
    #[test]
    #[ignore = "requires Postgres"]
    fn profile_search_matches_verified_names_where_advertised() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(unadvertised) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let mut advertised = (*unadvertised).clone();
        let mut config = (*advertised.config).clone();
        config.relay_private_key = Some(advertised.relay_keypair.secret_key().to_secret_hex());
        config.nip_fi.profile_policies = vec![buzz_db::verified_profiles::ProfilePolicy {
            issuer: "https://issuer.test".to_owned(),
            label: Some("Example".to_owned()),
            refresh_seconds: 3600,
        }];
        advertised.config = Arc::new(config);
        let advertised = Arc::new(advertised);

        let host = format!(
            "nip-fi-verified-search-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        let community = rt
            .block_on(
                advertised
                    .db
                    .ensure_configured_community(Scope::Fleet, &host),
            )
            .expect("ensure community")
            .id;
        let subject = Keys::generate();
        let profile = nostr::EventBuilder::new(nostr::Kind::Metadata, r#"{"name":"Fake"}"#)
            .sign_with_keys(&subject)
            .expect("sign profile");
        rt.block_on(
            advertised
                .db
                .replace_addressable_event(Scope::Home(community), &profile),
        )
        .expect("store profile");
        let now = chrono::Utc::now();
        let verified = rt
            .block_on(advertised.db.publish_verified_profile(
                buzz_db::Scope::Home(community),
                buzz_db::verified_profiles::ProfileAdmission {
                    community,
                    issuer: "https://issuer.test",
                    pubkey: &subject.public_key().to_hex(),
                    issued_at: now,
                    admitted_at: now,
                    display_name: "fname",
                    username: "fname",
                    full_name: Some("Fake Name"),
                    label: "Example",
                    refresh_seconds: 3600,
                    membership_required: false,
                },
                &advertised.relay_keypair,
            ))
            .expect("publish verified profile")
            .expect("verified profile written");

        let search = |state: &Arc<crate::state::AppState>| {
            let keys = Keys::generate();
            let body = br#"{"query":"name"}"#;
            let url = format!("https://{host}{}", crate::api::profiles::SEARCH_PATH);
            let headers = same_key_nip98_and_assertion_headers(&keys, &url, "POST", body);
            let (status, _resp_headers, resp) = rt.block_on(oneshot_request_full(
                Arc::clone(state),
                "POST",
                crate::api::profiles::SEARCH_PATH,
                &host,
                headers,
                body,
            ));
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "body: {:?}",
                String::from_utf8_lossy(&resp)
            );
            serde_json::from_slice::<Vec<nostr::Event>>(&resp)
                .expect("response is a JSON array of events")
        };

        let events = search(&advertised);
        assert_eq!(events, vec![profile, verified]);
        assert_eq!(events[1].pubkey, advertised.relay_keypair.public_key());
        assert!(events.iter().all(|event| event.verify().is_ok()));
        assert!(search(&unadvertised).is_empty());
    }

    // ── Moderation reports — Enforce mode, same-key admission → reaches handler ─
    //
    // Positive control: a valid NIP-FI assertion + same-key NIP-98 on the
    // registered `/moderation/reports` route passes admission and reaches
    // `authorize_moderation_action`.  The unprivileged caller gets the
    // application 403 JSON `{"error":"restricted: moderator access required"}`
    // (`authorize_moderation_read` → `api_error`), which is distinguishable
    // from the NIP-FI text/plain `authorization denied\n` denial.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_moderation_reports_same_key_admission_succeeds() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-mod-positive-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // The caller holds no moderation role (`ensure_user` creates a member
        // row only), so `authorize_moderation_action(ViewQueue)` fails and
        // `authorize_moderation_read` maps it to an application JSON 403.
        let keys = Keys::generate();
        rt.block_on(async {
            state
                .db
                .ensure_user(
                    Scope::Home(
                        state
                            .db
                            .ensure_configured_community(Scope::Fleet, &host)
                            .await
                            .expect("community")
                            .id,
                    ),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure_user");
        });

        let path = "/moderation/reports";
        let url = format!("https://{host}{path}");
        let headers = same_key_nip98_and_assertion_headers(&keys, &url, "GET", b"");

        let (status, resp_headers, body) = rt.block_on(oneshot_request_full(
            state, "GET", path, &host, headers, b"",
        ));

        // Admission passes — the caller is NOT a moderator so moderation returns
        // 403 with exact application body "restricted: moderator access required".
        // This is an application-level 403, not a NIP-FI denial.
        //
        // Distinguishing mutations:
        // - NIP-FI always-deny → "authorization denied\n" (text/plain) ≠ JSON body.
        // - Remove moderation authz check → 200 with empty results ≠ 403.
        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "Moderation same-key positive: handler MUST reach moderation authz → \
             403 (caller is not a moderator). \
             If 401: NIP-FI MissingEvidence — assertion check denying. \
             If 200: moderation authz check was removed."
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "Moderation same-key positive: application 403 must be JSON"
        );
        assert!(
            resp_headers.get("www-authenticate").is_none(),
            "Moderation same-key positive: application 403 carries no challenge"
        );
        assert_eq!(
            body.as_ref(),
            br#"{"error":"restricted: moderator access required"}"#,
            "Moderation same-key positive: exact 403 body must be JSON \
             {{\"error\":\"restricted: moderator access required\"}}. \
             If 'authorization denied\\n': NIP-FI AuthDenied — verifier or pairing denying. \
             Falsifying mutation: make verifier always-deny → text/plain body."
        );
    }

    // ── Workflow runs — Enforce mode, same-key admission → reaches handler ────
    //
    // Positive control for `nip_fi_enforce_workflow_runs_no_assertion_is_401`:
    // valid NIP-FI assertion + same-key NIP-98 passes admission and reaches the
    // workflow handler.  The handler returns 404 (no workflow with this UUID).
    //
    // Falsifying mutation: make the NIP-FI verifier always-deny → 403 instead
    // of 404 → assertion fires.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_workflow_runs_same_key_admission_succeeds() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-wf-positive-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let workflow_id = uuid::Uuid::new_v4();
        let keys = Keys::generate();
        let path = format!("/workflows/{workflow_id}/runs");
        let url = format!("https://{host}{path}");
        let headers = same_key_nip98_and_assertion_headers(&keys, &url, "GET", b"");

        let (status, _resp_headers, _body) = rt.block_on(oneshot_request_full(
            state, "GET", &path, &host, headers, b"",
        ));

        // Admission passes → workflow not found → 404.
        // NIP-FI denial would return 401 or 403 — neither is expected here.
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "Workflow runs same-key positive: admission MUST pass and handler MUST \
             return 404 (workflow not found). \
             401 = NIP-FI MissingEvidence; 403 = NIP-FI AuthDenied/Cardinality. \
             Falsifying mutation: make verifier always-deny → 403 instead of 404."
        );
    }

    // ── Caller key-pairing witness: GIF mismatched key → 403 AuthorizationDenied ─
    //
    // Valid assertion signed for key_a, NIP-98 signed by key_b.  The key-pairing
    // check in `admit_nip_fi_http_on_state` fires → 403 `authorization denied\n`.
    //
    // This is the handler-level denial witness: the same-key positive above proves
    // admission passes when keys match; this proves the pairing check fires when
    // they don't.  Together they bound removing the pairing check from both sides.
    //
    // Falsifying mutation: remove key-pairing check from `admit_nip_fi_http` →
    // mismatched keys pass admission → 404 (GIF not configured) ≠ 403.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_gif_search_mismatched_key_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-gif-mismatch-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // key_nip98: signs the NIP-98 Authorization header.
        // key_assertion: signs the NIP-FI assertion (different pubkey → pairing mismatch).
        let key_nip98 = Keys::generate();
        let key_assertion = Keys::generate();
        let url = format!("https://{host}{}", crate::api::gifs::SEARCH_PATH);
        let assertion = signed_assertion_for_pubkey(&key_assertion.public_key().to_hex());

        let mut headers = make_nip98_headers(&key_nip98, &url, "POST", b"{}");
        headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {assertion}").parse().expect("valid header"),
        );

        let (status, _resp_headers, body) = rt.block_on(oneshot_request_full(
            state,
            "POST",
            crate::api::gifs::SEARCH_PATH,
            &host,
            headers,
            b"{}",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "GIF mismatched key MUST return 403 AuthorizationDenied. \
             Falsifying mutation: remove key-pairing check → admission passes \
             → 404 (GIF not configured) returned instead."
        );
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "GIF mismatched key 403 MUST carry exact body 'authorization denied\\n'."
        );
    }

    // All accessory methods must preserve the shared admission wire contract.
    // Keep each route independent so the unfixed adapter fails both tests.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip_fi_buzz_v1_activity_wire_contract() {
        buzz_v1_wire_contract("GET", "/buzz/v1/me/activity?limit=1", b"").await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip_fi_buzz_v1_mentions_wire_contract() {
        buzz_v1_wire_contract("GET", "/buzz/v1/me/mentions?limit=1", b"").await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip_fi_buzz_v1_follows_wire_contract() {
        buzz_v1_wire_contract("GET", "/buzz/v1/me/follows?limit=1", b"").await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn nip_fi_buzz_v1_write_wire_contract() {
        let body = serde_json::to_vec(&serde_json::json!({"intents":[{
            "type":"mark_through", "target":{"channel_id":uuid::Uuid::new_v4()},
            "message_id":"ab".repeat(32)
        }]}))
        .expect("serialize intent");
        buzz_v1_wire_contract("POST", "/buzz/v1/me/read-state", &body).await;
    }

    /// HTTP admission binds `nostr_owner_pubkey` to the token type: an agent
    /// token with a valid owner is admitted, while an agent token without
    /// one, a human token carrying one (valid or null), an agent token under
    /// an `at+jwt` policy and an unknown type are refused before any route.
    /// Every token carries valid `at+jwt` claims, so the `at+jwt` case is
    /// refused only for its type. Mutations: accept `nip-fi-agent+jwt` under
    /// `at+jwt`, skip the owner rule, or accept any `nip-fi*` type in
    /// `enforce_token_type` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn agent_token_type_binds_the_owner_claim_on_http() {
        use axum::http::StatusCode;

        let fixture = nip_fi_enforce_test_state().await.expect("local Postgres");
        let (agent, owner) = (Keys::generate(), Keys::generate());
        let (agent_hex, owner_hex) = (agent.public_key().to_hex(), owner.public_key().to_hex());
        let dedicated = buzz_auth::TokenClass::DedicatedNipFi;
        let access_token = crate::nip_fi_core::test_support::at_jwt_class;
        let cases = [
            (
                "agent with owner",
                dedicated.clone(),
                "nip-fi-agent+jwt",
                Some(owner_hex.clone().into()),
                StatusCode::OK,
            ),
            (
                "agent without owner",
                dedicated.clone(),
                "nip-fi-agent+jwt",
                None,
                StatusCode::FORBIDDEN,
            ),
            (
                "human with owner",
                dedicated.clone(),
                "nip-fi+jwt",
                Some(owner_hex.clone().into()),
                StatusCode::FORBIDDEN,
            ),
            (
                "human with null owner",
                dedicated.clone(),
                "nip-fi+jwt",
                Some(serde_json::Value::Null),
                StatusCode::FORBIDDEN,
            ),
            (
                "agent under at+jwt",
                access_token(),
                "nip-fi-agent+jwt",
                Some(owner_hex.clone().into()),
                StatusCode::FORBIDDEN,
            ),
            (
                "unknown type",
                dedicated,
                "nip-fi-agent",
                Some(owner_hex.into()),
                StatusCode::FORBIDDEN,
            ),
        ];
        for (case, token_class, typ, owner_claim, expected) in cases {
            let mut state = (*fixture).clone();
            state.nip_fi_verifier = Some(Arc::new(handler_test_verifier_for(token_class)));
            let state = Arc::new(state);
            let host = format!("agent-typ-{}.local", uuid::Uuid::new_v4().simple());
            state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community");
            let body = br#"[{"kinds":[1],"limit":1}]"#.as_slice();
            let mut headers =
                make_nip98_headers(&agent, &format!("https://{host}/query"), "POST", body);
            headers.insert(
                buzz_auth::CLIENT_ATTACHED_HEADER,
                format!(
                    "Bearer {}",
                    sign_typed_assertion(typ, &agent_hex, owner_claim)
                )
                .parse()
                .expect("assertion header"),
            );
            let (status, _, body) =
                oneshot_request_full(state, "POST", "/query", &host, headers, body).await;
            assert_eq!(status, expected, "{case}: {body:?}");
        }
    }

    /// The owner of an agent's verified token decides HTTP admission, and
    /// every refusal is NIP-FI's fixed denial on `/query` (bridge),
    /// `/buzz/v1/me/activity` and git `info/refs`: an owner other than the stored one, a banned
    /// owner, and a failed owner-link write. The body never shows which step
    /// refused or that a stored owner exists.
    /// The admitted token-only `/query` counts as an `agent` read, and the
    /// refused ones count nothing.
    /// Mutations: return the relay's own body for token-owner refusals in
    /// `enforce_membership`, git's mismatch body for `OwnerLink::Conflict`,
    /// or drop the token owner from the membership gate's return → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_refusals_are_the_fixed_nip_fi_denial_on_http() {
        use axum::http::{header, StatusCode};

        let (recorder, handle) = crate::metrics::readiness_test_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let fixture = nip_fi_enforce_test_state().await.expect("local Postgres");
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.require_relay_membership = true;
        config.buzz_v1_enabled = true;
        state.nip_fi_verifier = Some(Arc::new(handler_test_verifier()));
        let state = Arc::new(state);

        for case in ["admitted", "conflict", "banned", "link_failure"] {
            let host = format!("token-owner-{case}-{}.local", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let (agent, owner) = (Keys::generate(), Keys::generate());
            state
                .db
                .add_relay_member(
                    Scope::Home(community),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("add owner");
            let suffix = uuid::Uuid::new_v4().simple().to_string();
            match case {
                "conflict" => {
                    let prior = Keys::generate();
                    for key in [&agent, &prior] {
                        state
                            .db
                            .ensure_user(Scope::Home(community), key.public_key().as_bytes())
                            .await
                            .expect("ensure user");
                    }
                    assert!(state
                        .db
                        .set_agent_owner(
                            Scope::Home(community),
                            agent.public_key().as_bytes(),
                            prior.public_key().as_bytes(),
                        )
                        .await
                        .expect("seed prior owner"));
                }
                "banned" => {
                    let owner_bytes = owner.public_key().to_bytes();
                    state
                        .db
                        .ban_community_member(
                            Scope::Home(community),
                            &owner_bytes,
                            &owner_bytes,
                            None,
                            None,
                        )
                        .await
                        .expect("ban owner");
                }
                "link_failure" => {
                    // Owner-link writes fail for this community only.
                    let community = *community.as_uuid();
                    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                        "CREATE FUNCTION fail_owner_link_{suffix}() RETURNS trigger AS $$ BEGIN \
                           IF NEW.community_id = '{community}' THEN \
                             RAISE EXCEPTION 'owner link unavailable'; END IF; \
                           RETURN NEW; END $$ LANGUAGE plpgsql; \
                         CREATE TRIGGER fail_owner_link_{suffix} \
                           BEFORE UPDATE OF agent_owner_pubkey ON users \
                           FOR EACH ROW EXECUTE FUNCTION fail_owner_link_{suffix}();"
                    )))
                    .execute(state.db.pool())
                    .await
                    .expect("install owner-link failure trigger");
                }
                _ => {}
            }

            let repo_root = format!("/git/{}/repo", owner.public_key().to_hex());
            let git_path = format!("{repo_root}/info/refs?service=git-upload-pack");
            let mut outcomes = Vec::new();
            for (method, path, signed_path, body) in [
                (
                    "POST",
                    "/query",
                    "/query",
                    br#"[{"kinds":[1],"limit":1}]"#.as_slice(),
                ),
                (
                    "GET",
                    "/buzz/v1/me/activity",
                    "/buzz/v1/me/activity",
                    b"".as_slice(),
                ),
                // In Enforce mode Git signs the exact smart-HTTP endpoint URL.
                ("GET", git_path.as_str(), git_path.as_str(), b"".as_slice()),
            ] {
                let url = format!("https://{host}{signed_path}");
                let mut headers = make_nip98_headers(&agent, &url, method, body);
                headers.insert(
                    buzz_auth::CLIENT_ATTACHED_HEADER,
                    format!("Bearer {}", signed_agent_assertion(&agent, &owner))
                        .parse()
                        .expect("assertion header"),
                );
                let (status, headers, body) =
                    oneshot_request_full(state.clone(), method, path, &host, headers, body).await;
                outcomes.push((path, status, headers, body));
            }

            if case == "link_failure" {
                let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "DROP TRIGGER fail_owner_link_{suffix} ON users; \
                     DROP FUNCTION fail_owner_link_{suffix}();"
                )))
                .execute(state.db.pool())
                .await;
            }

            for (path, status, headers, body) in outcomes {
                let (expected_status, expected_body) = match case {
                    "admitted" => {
                        // Admitted past auth: git finds no such repository.
                        let expected = if path.starts_with("/git/") {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::OK
                        };
                        assert_eq!(status, expected, "{case} {path}: {body:?}");
                        continue;
                    }
                    "link_failure" => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authorization unavailable\n",
                    ),
                    _ => (StatusCode::FORBIDDEN, "authorization denied\n"),
                };
                assert_eq!(
                    (
                        status,
                        headers[header::CONTENT_TYPE].to_str().unwrap_or_default(),
                        body.as_ref()
                    ),
                    (
                        expected_status,
                        "text/plain; charset=utf-8",
                        expected_body.as_bytes()
                    ),
                    "{case} {path}: {body:?}"
                );
            }
        }

        assert_eq!(
            counted_http_reads(&handle.render()),
            [r#"buzz_reads_total{transport="http",actor_type="agent",shape="other"} 1"#]
        );
    }

    /// Every HTTP route that admits a NIP-FI agent token passes the token's
    /// owner to the membership step: an agent that is itself a relay member
    /// but whose token owner is banned gets NIP-FI's fixed denial on each one.
    /// With the owner clear, the same requests get past admission. Mutation:
    /// pass `None` instead of the token owner on any route (for example
    /// media upload) → that row admits → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_reaches_membership_on_every_nip_fi_http_route() {
        use axum::http::{header, StatusCode};
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
        use nostr::JsonUtil as _;
        use sha2::{Digest, Sha256};

        let fixture = nip_fi_enforce_test_state().await.expect("local Postgres");
        let mut state = (*fixture).clone();
        let config = Arc::make_mut(&mut state.config);
        config.require_relay_membership = true;
        config.buzz_v1_enabled = true;
        state.nip_fi_verifier = Some(Arc::new(handler_test_verifier()));
        let state = Arc::new(state);

        let blossom = |keys: &Keys, verb: &str, host: &str, sha: &str| {
            let exp = (nostr::Timestamp::now().as_secs() + 55).to_string();
            let event = EventBuilder::new(Kind::from(24242), "Blossom auth")
                .tags([
                    Tag::parse(["t", verb]).unwrap(),
                    Tag::parse(["expiration", exp.as_str()]).unwrap(),
                    Tag::parse(["server", host]).unwrap(),
                    Tag::parse(["x", sha]).unwrap(),
                ])
                .sign_with_keys(keys)
                .expect("sign blossom auth");
            format!("Nostr {}", B64.encode(event.as_json().as_bytes()))
        };

        // (case, the owner refusal reason it gives every route)
        for (case, reason) in [
            ("owner_banned", Some("owner_banned")),
            ("conflict", Some("not_stored_owner")),
            ("clear", None),
        ] {
            let owner_banned = reason.is_some();
            let host = format!("owner-routes-{}.local", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let (agent, owner) = (Keys::generate(), Keys::generate());
            for key in [&agent, &owner] {
                state
                    .db
                    .add_relay_member(
                        Scope::Home(community),
                        &key.public_key().to_hex(),
                        "member",
                        None,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
                    .expect("add member");
            }
            if case == "conflict" {
                let other = Keys::generate().public_key();
                for key in [agent.public_key(), other] {
                    state
                        .db
                        .ensure_user(Scope::Home(community), key.as_bytes())
                        .await
                        .expect("ensure user");
                }
                assert!(state
                    .db
                    .set_agent_owner(
                        Scope::Home(community),
                        agent.public_key().as_bytes(),
                        other.as_bytes()
                    )
                    .await
                    .expect("seed another stored owner"));
            }
            if case == "owner_banned" {
                let owner_bytes = owner.public_key().to_bytes();
                state
                    .db
                    .ban_community_member(
                        Scope::Home(community),
                        &owner_bytes,
                        &owner_bytes,
                        None,
                        None,
                    )
                    .await
                    .expect("ban owner");
            }

            let event = EventBuilder::new(Kind::TextNote, "hi")
                .sign_with_keys(&agent)
                .expect("sign event")
                .as_json();
            let filter = br#"[{"kinds":[1],"limit":1}]"#.to_vec();
            let blob = b"blob".to_vec();
            let sha = hex::encode(Sha256::digest(&blob));
            let workflow = uuid::Uuid::new_v4();
            let repo = format!("/git/{}/repo", agent.public_key().to_hex());
            // (method, path, NIP-98 signed path or None for Blossom, body)
            let routes: Vec<(&str, String, Option<String>, Vec<u8>)> = vec![
                (
                    "POST",
                    "/events".into(),
                    Some("/events".into()),
                    event.into_bytes(),
                ),
                (
                    "POST",
                    "/query".into(),
                    Some("/query".into()),
                    filter.clone(),
                ),
                ("POST", "/count".into(), Some("/count".into()), filter),
                (
                    "POST",
                    crate::api::gifs::SEARCH_PATH.into(),
                    Some(crate::api::gifs::SEARCH_PATH.into()),
                    br#"{"query":"cat"}"#.to_vec(),
                ),
                (
                    "POST",
                    crate::api::gifs::SHARE_PATH.into(),
                    Some(crate::api::gifs::SHARE_PATH.into()),
                    br#"{"id":"x"}"#.to_vec(),
                ),
                (
                    "POST",
                    crate::api::profiles::SEARCH_PATH.into(),
                    Some(crate::api::profiles::SEARCH_PATH.into()),
                    br#"{"query":"a"}"#.to_vec(),
                ),
                (
                    "GET",
                    format!("/workflows/{workflow}/runs"),
                    Some(format!("/workflows/{workflow}/runs")),
                    vec![],
                ),
                (
                    "GET",
                    format!("/workflows/{workflow}/runs/{workflow}/approvals"),
                    Some(format!("/workflows/{workflow}/runs/{workflow}/approvals")),
                    vec![],
                ),
                (
                    "POST",
                    "/api/invites".into(),
                    Some("/api/invites".into()),
                    b"{}".to_vec(),
                ),
                (
                    "GET",
                    "/moderation/reports".into(),
                    Some("/moderation/reports".into()),
                    vec![],
                ),
                (
                    "GET",
                    "/moderation/audit".into(),
                    Some("/moderation/audit".into()),
                    vec![],
                ),
                (
                    "GET",
                    "/moderation/restricted".into(),
                    Some("/moderation/restricted".into()),
                    vec![],
                ),
                ("PUT", "/upload".into(), None, blob.clone()),
                ("PUT", "/media/upload".into(), None, blob),
                ("GET", format!("/media/{sha}.png"), None, vec![]),
                ("HEAD", format!("/media/{sha}.png"), None, vec![]),
                (
                    "GET",
                    "/buzz/v1/me/activity".into(),
                    Some("/buzz/v1/me/activity".into()),
                    vec![],
                ),
                (
                    "POST",
                    "/buzz/v1/me/read-state".into(),
                    Some("/buzz/v1/me/read-state".into()),
                    br#"{"intents":[]}"#.to_vec(),
                ),
                // In Enforce mode Git signs the exact smart-HTTP endpoint URL.
                (
                    "GET",
                    format!("{repo}/info/refs?service=git-upload-pack"),
                    Some(format!("{repo}/info/refs?service=git-upload-pack")),
                    vec![],
                ),
                (
                    "POST",
                    format!("{repo}/git-upload-pack"),
                    Some(format!("{repo}/git-upload-pack")),
                    vec![],
                ),
                (
                    "POST",
                    format!("{repo}/git-receive-pack"),
                    Some(format!("{repo}/git-receive-pack")),
                    vec![],
                ),
                (
                    "GET",
                    format!("{repo}/default-branch"),
                    Some(format!("{repo}/default-branch")),
                    vec![],
                ),
                (
                    "POST",
                    format!("{repo}/default-branch"),
                    Some(format!("{repo}/default-branch")),
                    br#"{"branch":"main"}"#.to_vec(),
                ),
            ];
            for (method, path, signed, body) in routes {
                let mut headers = match signed {
                    Some(signed) => make_nip98_headers(
                        &agent,
                        &format!("https://{host}{signed}"),
                        method,
                        &body,
                    ),
                    None => {
                        let verb = if method == "PUT" { "upload" } else { "get" };
                        let mut headers = axum::http::HeaderMap::new();
                        headers.insert(
                            header::AUTHORIZATION,
                            blossom(&agent, verb, &host, &sha).parse().unwrap(),
                        );
                        if method == "PUT" {
                            headers.insert("x-sha-256", sha.parse().unwrap());
                            headers.insert(header::CONTENT_TYPE, "image/png".parse().unwrap());
                        }
                        headers
                    }
                };
                headers.insert(
                    buzz_auth::CLIENT_ATTACHED_HEADER,
                    format!("Bearer {}", signed_agent_assertion(&agent, &owner))
                        .parse()
                        .expect("assertion header"),
                );
                let ((status, headers, body), records, lines) =
                    crate::nip_fi_shadow::tests::enforce_records_during(oneshot_request_full(
                        state.clone(),
                        method,
                        &path,
                        &host,
                        headers,
                        &body,
                    ))
                    .await;
                // One request, one enforce verdict, whatever its path and
                // however many owner rechecks it runs.
                let expected = if owner_banned {
                    "http owner/denied"
                } else {
                    "http admit/admit"
                };
                assert_eq!(records, [expected], "{case} {method} {path}: {lines:?}");
                if let Some(reason) = reason {
                    assert!(
                        lines.len() == 1 && lines[0].contains(&format!("reason=\"{reason}\"")),
                        "{case} {method} {path}: {lines:?}"
                    );
                }
                let denied = status == StatusCode::FORBIDDEN
                    && headers
                        .get(header::CONTENT_TYPE)
                        .is_some_and(|v| v == "text/plain; charset=utf-8")
                    && (method == "HEAD" || body.as_ref() == b"authorization denied\n");
                assert_eq!(
                    denied, owner_banned,
                    "{method} {path} owner_banned={owner_banned}: {status} {body:?}"
                );
            }
        }
    }

    /// The fresh ban reread after the shared membership check also answers a
    /// verified agent token with NIP-FI's fixed denial, on `/buzz/v1/me/activity`
    /// and git `default-branch` settings. The shared check passes; then, at
    /// the reread, the agent is banned or the pool is closed.
    /// Mutations: return the legacy response for token-bearing requests from
    /// `buzz_v1::auth::recheck` or Git settings' `deny_banned_git_principal`
    /// → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_ban_reread_is_the_fixed_nip_fi_denial_on_http() {
        use crate::nip_fi_test_hooks::http_ban_recheck_hook::arm;
        use axum::http::{header, StatusCode};

        for case in ["banned", "owner_banned", "unavailable", "timeout"] {
            let routes: &[&str] = if case == "timeout" {
                &["preview"]
            } else {
                &["buzz_v1", "git_settings"]
            };
            for &route in routes {
                let fixture = nip_fi_enforce_test_state().await.expect("local Postgres");
                let mut state = (*fixture).clone();
                let config = Arc::make_mut(&mut state.config);
                config.require_relay_membership = true;
                config.buzz_v1_enabled = true;
                config.push_enabled = route == "preview";
                state.nip_fi_verifier = Some(Arc::new(handler_test_verifier()));
                let state = Arc::new(state);
                let host = format!("ban-reread-{}.local", uuid::Uuid::new_v4().simple());
                let community = state
                    .db
                    .ensure_configured_community(Scope::Fleet, &host)
                    .await
                    .expect("ensure community")
                    .id;
                let (agent, owner) = (Keys::generate(), Keys::generate());
                state
                    .db
                    .add_relay_member(
                        Scope::Home(community),
                        &owner.public_key().to_hex(),
                        "member",
                        None,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
                    .expect("add owner");

                let (arrived, release) = arm(community);
                let db = state.db.clone();
                let agent_bytes = agent.public_key().to_bytes();
                let owner_bytes = owner.public_key().to_bytes();
                let refuse = tokio::spawn(async move {
                    arrived.await.expect("ban reread reached");
                    if case == "timeout" {
                        // Hold the owner check until the outer preview deadline fires.
                        return;
                    } else if case == "banned" {
                        db.ban_community_member(
                            Scope::Home(community),
                            &agent_bytes,
                            &owner_bytes,
                            None,
                            None,
                        )
                        .await
                        .expect("ban agent");
                    } else if case == "owner_banned" {
                        db.ban_community_member(
                            Scope::Home(community),
                            &owner_bytes,
                            &owner_bytes,
                            None,
                            None,
                        )
                        .await
                        .expect("ban owner");
                    } else {
                        db.pool().close().await;
                    }
                    release.notify_one();
                });

                let path = match route {
                    "buzz_v1" => "/buzz/v1/me/activity".to_owned(),
                    "preview" => "/buzz/v1/push/eligible".to_owned(),
                    _ => format!("/git/{}/repo/default-branch", owner.public_key().to_hex()),
                };
                let url = format!("https://{host}{path}");
                let (method, payload): (&str, &[u8]) = if route == "preview" {
                    ("POST", b"{}")
                } else {
                    ("GET", b"")
                };
                let mut headers = make_nip98_headers(&agent, &url, method, payload);
                headers.insert(
                    buzz_auth::CLIENT_ATTACHED_HEADER,
                    format!("Bearer {}", signed_agent_assertion(&agent, &owner))
                        .parse()
                        .expect("assertion header"),
                );
                let ((status, headers, body), records, lines) =
                    crate::nip_fi_shadow::tests::enforce_records_during(oneshot_request_full(
                        state.clone(),
                        method,
                        &path,
                        &host,
                        headers,
                        payload,
                    ))
                    .await;
                refuse.await.expect("refusal task");
                // The reread's refusal is the request's one verdict: an
                // unreadable ban state is the owner step's, as shadow records
                // it; the agent's own ban is not an owner refusal.
                let (expected, reason) = match case {
                    "banned" => ("http admit/admit", None),
                    "owner_banned" => ("http owner/denied", Some("owner_banned")),
                    "timeout" => ("", None),
                    _ => ("http owner/unavailable", Some("owner_ban_unavailable")),
                };
                if case == "timeout" {
                    assert!(!headers.contains_key(header::RETRY_AFTER));
                } else {
                    assert_eq!(records, [expected], "{case} {route}: {lines:?}");
                }
                if let Some(reason) = reason {
                    assert!(
                        lines.len() == 1 && lines[0].contains(&format!("reason=\"{reason}\"")),
                        "{case} {route}: {lines:?}"
                    );
                }

                let (expected_status, expected_body) = match case {
                    "banned" | "owner_banned" => (StatusCode::FORBIDDEN, "authorization denied\n"),
                    _ => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authorization unavailable\n",
                    ),
                };
                assert_eq!(
                    (
                        status,
                        headers[header::CONTENT_TYPE].to_str().unwrap_or_default(),
                        body.as_ref()
                    ),
                    (
                        expected_status,
                        "text/plain; charset=utf-8",
                        expected_body.as_bytes()
                    ),
                    "{case} {route}: {body:?}"
                );
            }
        }
    }

    /// A ban caught while publishing over `POST /events`, after the shared
    /// membership check passed, answers a verified agent token with NIP-FI's
    /// fixed denial at all four checks: ingest's write gate, the HTTP typing
    /// indicator's cached gate, and the moderation and relay-admin command
    /// handlers' own rereads. At each check the agent is banned or the pool
    /// is closed. Controls: the same ban on a token-less request keeps its
    /// legacy response (NIP-FI off, since enforce refuses it at admission),
    /// and a timed-out agent keeps its timeout response.
    /// Mutation: return the legacy error for token requests in
    /// `submit_event_authed`, or drop `IngestError::ban` at any check → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn token_owner_publish_ban_is_the_fixed_nip_fi_denial_on_http() {
        use crate::nip_fi_test_hooks::{command_ban_check_hook, write_ban_check_hook};
        use axum::http::{header, StatusCode};

        let json = "application/json";
        let text = "text/plain; charset=utf-8";
        let banned_json = r#"{"error":"blocked: you are banned from this community"}"#;
        // (check, kind, refusal, token): refusal is "banned", "unavailable"
        // or "timeout"; token-less rows publish as the member owner.
        let mut cases = Vec::new();
        // `who`: whose row a ban lands on, the agent's, its owner's or both.
        for check in ["write", "typing", "moderation", "relay_admin"] {
            for who in ["agent", "owner", "both"] {
                cases.push((check, "banned", who, true));
            }
            cases.push((check, "unavailable", "agent", true));
            cases.push((check, "banned", "agent", false));
        }
        cases.push(("write", "timeout", "agent", true));

        for (check, refusal, who, token) in cases {
            let fixture = nip_fi_enforce_test_state().await.expect("local Postgres");
            let mut state = (*fixture).clone();
            let config = Arc::make_mut(&mut state.config);
            config.require_relay_membership = true;
            if !token {
                // Enforce refuses a request without a token at admission.
                config.nip_fi.mode = buzz_auth::NipFiMode::Off;
            }
            state.nip_fi_verifier = Some(Arc::new(handler_test_verifier()));
            let state = Arc::new(state);
            let host = format!("publish-ban-{}.local", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let (agent, owner) = (Keys::generate(), Keys::generate());
            state
                .db
                .add_relay_member(
                    Scope::Home(community),
                    &owner.public_key().to_hex(),
                    "member",
                    None,
                    &nostr::Keys::generate(),
                )
                .await
                .map(|write| write.outcome)
                .expect("add owner");
            let author = if token { &agent } else { &owner };

            if refusal == "timeout" {
                let owner_bytes = owner.public_key().to_bytes();
                state
                    .db
                    .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
                    .await
                    .expect("ensure agent");
                state
                    .db
                    .timeout_community_member(
                        Scope::Home(community),
                        agent.public_key().as_bytes(),
                        &owner_bytes,
                        chrono::Utc::now() + chrono::Duration::hours(1),
                        None,
                    )
                    .await
                    .expect("time out agent");
            }

            let refuse = (refusal != "timeout").then(|| {
                let (arrived, release) = match check {
                    "moderation" | "relay_admin" => command_ban_check_hook::arm(community),
                    _ => write_ban_check_hook::arm(community),
                };
                let state = state.clone();
                let target = author.public_key().to_bytes();
                let actor = owner.public_key().to_bytes();
                // Without a token the author is the owner, so `agent` bans it.
                let banned = match who {
                    "agent" => vec![target],
                    "owner" => vec![actor],
                    _ => vec![target, actor],
                };
                tokio::spawn(async move {
                    arrived.await.expect("ban check reached");
                    if refusal == "banned" {
                        for key in banned {
                            state
                                .db
                                .ban_community_member(
                                    Scope::Home(community),
                                    &key,
                                    &actor,
                                    None,
                                    None,
                                )
                                .await
                                .expect("ban");
                        }
                        state.invalidate_restrictions_local(community);
                    } else {
                        state.invalidate_restrictions_local(community);
                        state.db.pool().close().await;
                    }
                    release.notify_one();
                })
            });

            let channel = uuid::Uuid::new_v4().to_string();
            let target = Keys::generate().public_key().to_hex();
            let (kind, tags) = match check {
                "typing" => (
                    buzz_core::kind::KIND_TYPING_INDICATOR,
                    vec![["h", &channel]],
                ),
                "moderation" => (buzz_core::kind::KIND_MODERATION_BAN, vec![["p", &target]]),
                "relay_admin" => (
                    buzz_core::kind::RELAY_ADMIN_ADD_MEMBER,
                    vec![["p", &target]],
                ),
                _ => (1, vec![["h", &channel]]),
            };
            let event = EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags(tags.into_iter().map(|t| Tag::parse(t).expect("tag")))
                .sign_with_keys(author)
                .expect("sign event");
            let body = nostr::JsonUtil::as_json(&event).into_bytes();
            let url = format!("https://{host}/events");
            let mut headers = make_nip98_headers(author, &url, "POST", &body);
            if token {
                headers.insert(
                    buzz_auth::CLIENT_ATTACHED_HEADER,
                    format!("Bearer {}", signed_agent_assertion(&agent, &owner))
                        .parse()
                        .expect("assertion header"),
                );
            }
            let ((status, headers, body), records, _) =
                crate::nip_fi_shadow::tests::enforce_records_during(oneshot_request_full(
                    state.clone(),
                    "POST",
                    "/events",
                    &host,
                    headers,
                    &body,
                ))
                .await;
            if let Some(refuse) = refuse {
                tokio::time::timeout(std::time::Duration::from_secs(10), refuse)
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{check} {refusal}: ban check never reached: {status} {body:?}")
                    })
                    .expect("refusal task");
            }

            let content_type = headers[header::CONTENT_TYPE].to_str().unwrap_or_default();
            let body = std::str::from_utf8(&body).expect("utf-8 body");
            let case = format!("{check} {refusal} {who} token={token}");
            // A late owner-decided token refusal is the request's one verdict,
            // never an admit. The agent's own ban, alone or with its owner's,
            // is not its owner's refusal, as at every other seam.
            let expected = match (refusal, who, token) {
                ("banned", "owner", true) => Some("http owner/denied"),
                ("banned", _, true) => Some("http admit/admit"),
                ("unavailable", _, true) => Some("http owner/unavailable"),
                _ => None,
            };
            if let Some(expected) = expected {
                assert_eq!(records, [expected], "{case}");
            }
            match (refusal, token) {
                ("banned", true) => assert_eq!(
                    (status, content_type, body),
                    (StatusCode::FORBIDDEN, text, "authorization denied\n"),
                    "{case}"
                ),
                ("unavailable", _) => assert_eq!(
                    (status, content_type, body),
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        text,
                        "authorization unavailable\n"
                    ),
                    "{case}"
                ),
                // Legacy: moderation commands answer a ban as a 400 rejection.
                ("banned", false) if check == "moderation" => {
                    assert_eq!(
                        (status, content_type),
                        (StatusCode::BAD_REQUEST, json),
                        "{case}"
                    );
                    assert!(body.contains("banned"), "{case}: {body}");
                }
                ("banned", false) => assert_eq!(
                    (status, content_type, body),
                    (StatusCode::FORBIDDEN, json, banned_json),
                    "{case}"
                ),
                _ => {
                    assert_eq!(
                        (status, content_type),
                        (StatusCode::FORBIDDEN, json),
                        "{case}"
                    );
                    assert!(
                        body.starts_with(r#"{"error":"restricted: you are timed out until "#),
                        "{case}: {body}"
                    );
                }
            }
        }
    }

    async fn buzz_v1_wire_contract(method: &str, path: &str, request_body: &[u8]) {
        use axum::http::{header, StatusCode};
        use buzz_auth::{CrossPodMergeResult, IssuerCapacity, NipFiDenyMap, NipFiMode};

        let fixture = nip_fi_enforce_test_state_with_verifier()
            .await
            .expect("local Postgres");
        let mut state = (*fixture).clone();
        Arc::make_mut(&mut state.config).buzz_v1_enabled = true;
        let deny_map = Arc::new(NipFiDenyMap::new(
            10,
            vec![IssuerCapacity {
                issuer: HANDLER_TEST_ISSUER.to_owned(),
                capacity: 10,
            }],
        ));
        state.nip_fi_deny_map = Some(deny_map.clone());
        let state = Arc::new(state);
        let host = format!("bffv1-{}.local", uuid::Uuid::new_v4().simple());
        state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community");
        let url = format!("https://{host}{path}");
        let actor = Keys::generate();
        let other = Keys::generate();
        let paired = same_key_nip98_and_assertion_headers(&actor, &url, method, request_body);
        let (status, headers, body) = oneshot_request_full(
            state.clone(),
            method,
            path,
            &host,
            paired.clone(),
            request_body,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "admitted control: {body:?}");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("control JSON");
        if method == "POST" {
            // A blocked intent applies to no channel, so no row is refreshed.
            assert_eq!(
                body.as_ref(),
                br#"{"outcomes":[{"status":"blocked"}],"rows":[]}"#
            );
        } else if path.starts_with("/buzz/v1/me/mentions") {
            // The feed carries only rows and where they continue.
            assert_eq!(value, serde_json::json!({"rows": [], "next": null}));
        } else if path.starts_with("/buzz/v1/me/follows") {
            assert_eq!(
                value,
                serde_json::json!({"follows": [], "next": 0, "more": false, "reset": false})
            );
        } else {
            assert_eq!(value["rows"], serde_json::json!([]));
            assert_eq!(value["removed"], serde_json::json!([]));
            assert_eq!(value["next"], serde_json::Value::Null);
            assert_eq!(value["reset"], false);
        }

        for case in [
            "mismatch",
            "denied",
            "missing_nip98",
            "invalid_nip98",
            "missing_assertion",
            "invalid_assertion",
        ] {
            let mut request_headers = paired.clone();
            match case {
                "mismatch" => {
                    let assertion = signed_assertion_for_pubkey(&other.public_key().to_hex());
                    request_headers.insert(
                        buzz_auth::CLIENT_ATTACHED_HEADER,
                        format!("Bearer {assertion}")
                            .parse()
                            .expect("assertion header"),
                    );
                }
                "denied" => {
                    let now = chrono::Utc::now();
                    assert_eq!(
                        deny_map.merge_cross_pod_deny(
                            HANDLER_TEST_ISSUER,
                            &actor.public_key(),
                            now + chrono::Duration::minutes(5),
                            || now
                        ),
                        CrossPodMergeResult::Merged
                    );
                }
                "missing_nip98" => {
                    request_headers.remove(header::AUTHORIZATION);
                }
                "invalid_nip98" => {
                    request_headers.insert(header::AUTHORIZATION, "Nostr invalid".parse().unwrap());
                }
                "missing_assertion" => {
                    request_headers.remove(buzz_auth::CLIENT_ATTACHED_HEADER);
                }
                "invalid_assertion" => {
                    request_headers.insert(
                        buzz_auth::CLIENT_ATTACHED_HEADER,
                        "Bearer invalid".parse().unwrap(),
                    );
                }
                _ => unreachable!(),
            }
            let (status, headers, body) = oneshot_request_full(
                state.clone(),
                method,
                path,
                &host,
                request_headers,
                request_body,
            )
            .await;
            let missing = case.starts_with("missing_");
            assert_eq!(
                status,
                if missing {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                },
                "{case}"
            );
            assert_eq!(
                headers[header::CONTENT_TYPE],
                "text/plain; charset=utf-8",
                "{case}"
            );
            assert_eq!(
                body.as_ref(),
                if missing {
                    b"authentication required\n".as_slice()
                } else if case.starts_with("invalid_") {
                    b"evidence rejected\n".as_slice()
                } else {
                    b"authorization denied\n".as_slice()
                },
                "{case}"
            );
            assert_eq!(
                headers
                    .get(header::WWW_AUTHENTICATE)
                    .map(|v| v.to_str().unwrap()),
                missing.then_some("Nostr"),
                "{case}"
            );
            // Outer assertion middleware owns its own cache policy.
            if !case.ends_with("assertion") {
                assert_eq!(
                    headers[header::CACHE_CONTROL],
                    "private, no-store",
                    "{case}"
                );
            }
        }

        // Off ignores the same real deny entry, and retains application JSON for
        // missing request auth rather than leaking the bridge's error envelope.
        let mut off = (*state).clone();
        Arc::make_mut(&mut off.config).nip_fi.mode = NipFiMode::Off;
        let off = Arc::new(off);
        assert_eq!(
            oneshot_request_full(off.clone(), method, path, &host, paired, request_body)
                .await
                .0,
            StatusCode::OK
        );
        let (status, headers, body) = oneshot_request_full(
            off,
            method,
            path,
            &host,
            axum::http::HeaderMap::new(),
            request_body,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
        assert!(!headers.contains_key(header::WWW_AUTHENTICATE));
        let error: serde_json::Value = serde_json::from_slice(&body).expect("Off JSON");
        assert_eq!(error["error"]["code"], "unauthorized");
        assert!(uuid::Uuid::parse_str(error["error"]["request_id"].as_str().unwrap()).is_ok());
    }

    // ── Caller key-pairing witness: moderation mismatched key → 403 ─────────
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_moderation_mismatched_key_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-mod-mismatch-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key_nip98 = Keys::generate();
        let key_assertion = Keys::generate();
        let path = "/moderation/reports";
        let url = format!("https://{host}{path}");
        let assertion = signed_assertion_for_pubkey(&key_assertion.public_key().to_hex());

        let mut headers = make_nip98_headers(&key_nip98, &url, "GET", b"");
        headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {assertion}").parse().expect("valid header"),
        );

        let (status, _resp_headers, body) = rt.block_on(oneshot_request_full(
            state, "GET", path, &host, headers, b"",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "Moderation mismatched key MUST return 403 AuthorizationDenied. \
             Falsifying mutation: remove key-pairing check → admission passes \
             → 403 from moderation authz (different JSON body)."
        );
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "Moderation mismatched key 403 MUST carry exact body 'authorization denied\\n'. \
             If JSON 403: key-pairing was skipped, moderation authz fired instead."
        );
    }

    // ── Caller key-pairing witness: workflow mismatched key → 403 ───────────
    //
    // Mirror of the GIF/moderation cases through the workflow route.
    // Falsifying mutation: remove key-pairing check → admission passes → 404 (no
    // such workflow) rather than 403 AuthorizationDenied.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_workflow_mismatched_key_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-wf-mismatch-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key_nip98 = Keys::generate();
        let key_assertion = Keys::generate();
        let workflow_id = uuid::Uuid::new_v4();
        let path = format!("/workflows/{workflow_id}/runs");
        let url = format!("https://{host}{path}");
        let assertion = signed_assertion_for_pubkey(&key_assertion.public_key().to_hex());

        let mut headers = make_nip98_headers(&key_nip98, &url, "GET", b"");
        headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {assertion}").parse().expect("valid header"),
        );

        let (status, _resp_headers, body) = rt.block_on(oneshot_request_full(
            state, "GET", &path, &host, headers, b"",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "Workflow mismatched key MUST return 403 AuthorizationDenied. \
             Falsifying mutation: remove key-pairing check → admission passes \
             → 404 (workflow not found) returned instead."
        );
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "Workflow mismatched key 403 MUST carry exact body 'authorization denied\\n'."
        );
    }

    // ── F4: bridge POST /query — off mode, no assertion → reaches application ─
    //
    // Regression guard [FI-INV-15]: in Off mode the NIP-FI gate MUST be
    // transparent. The request has no assertion header and no auth at all
    // (require_auth_token=false in off state). It MUST NOT produce a NIP-FI
    // denial (401/403/503). Any application-level response (even 404 or 500) is
    // acceptable — the gate was not the source.
    //
    // Falsifying mutation: enabling NIP-FI mode in the Off state would cause the
    // gate to fire; the response would be 401, not the downstream 401 from
    // missing auth. Wait — Off state has require_auth_token=false, so an
    // anonymous /query without any assertion would reach the application layer
    // and produce a non-NIP-FI response (could be 200 [] on an open relay). The
    // key observable: the status MUST NOT be produced by the NIP-FI gate in Off
    // mode. We verify by checking the response body is NOT the NIP-FI contract
    // text ("authentication required\n").
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_off_bridge_query_no_assertion_is_not_nip_fi_denied() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_off_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // X-Pubkey dev-mode auth: passes verify_bridge_auth (require_auth_token=false
        // in Off state) and reaches admit_nip_fi_http_on_state, which MUST admit
        // unconditionally in Off mode.
        //
        // We cannot use no-auth-at-all because verify_bridge_auth returns 401
        // ("missing Nostr auth") before the NIP-FI gate is reached, making the
        // assert_ne!(_, UNAUTHORIZED) trivially falsifiable for the wrong reason.
        // X-Pubkey is the correct dev-mode bypass when require_auth_token=false.
        let keys = nostr::Keys::generate();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-pubkey",
            keys.public_key().to_hex().parse().expect("valid header"),
        );

        let status = rt.block_on(oneshot_request(
            state, "POST", "/query", &host, headers, b"[]",
        ));

        // In Off mode the NIP-FI gate is transparent — any downstream status
        // (200, 400, 500) is acceptable.  The forbidden outcomes are NIP-FI
        // gate denials: 401 (Enforce missing_evidence) and 503 (DenyProtected).
        //
        // Mutation evidence: changing the test state to Enforce mode causes the
        // gate to fire (no Nostr-Federated-Identity header) returning 401, which
        // falsifies the first assert_ne.
        assert_ne!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI Off mode MUST NOT produce 401 from the gate [FI-INV-15]"
        );
        assert_ne!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NIP-FI Off mode MUST NOT produce 503 from the gate [FI-INV-15]"
        );
    }

    // ── T2-seam: admitted malformed query through real handler → 400 ─────────
    //
    // Thufir's required seam test: one admitted malformed-query request through
    // a real affected handler (`moderation_reports`) asserting 400.
    //
    // ## What this proves
    //
    // With the old `.ok().unwrap_or_default()` behavior: `?status=open&limit=abc`
    // silently discarded ALL query fields (the entire `ModerationReadQuery`
    // became `Default`) and the handler returned 200 with all reports.
    // With `parse_query_or_400`: the handler returns 400 after admission.
    //
    // The test would fail against the old code because the handler would return
    // 200 (list all reports) rather than 400.
    //
    // ## Setup
    //
    // NIP-FI Off mode + `require_auth_token = false` allows X-Pubkey dev-mode
    // auth to bypass NIP-98 and NIP-FI gates, admitting the request to the
    // application layer.  The actor is seeded as community "owner" so the
    // moderation authz check passes without requiring real relay member rows.
    //
    // ## Falsifying mutation
    //
    // Revert `parse_query_or_400` to `.ok().unwrap_or_default()` in
    // `moderation_reports`.  The handler returns 200 (all reports for the
    // freshly created community — an empty array `[]`) instead of 400.
    // The `assert_eq!(status, BAD_REQUEST)` assertion panics.
    #[test]
    #[ignore = "requires Postgres"]
    fn t2_admitted_malformed_query_through_moderation_reports_is_400() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        // Off mode: NIP-FI gate is transparent; require_auth_token=false allows
        // X-Pubkey dev-mode auth to admit the request.
        let Some(state) = rt.block_on(nip_fi_off_test_state()) else {
            panic!("local Postgres not reachable");
        };

        let host = format!("t2-seam-{}.local", uuid::Uuid::new_v4().simple());
        let community = rt
            .block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // Seed the test actor as "owner" so moderation authz passes.
        let actor_keys = Keys::generate();
        let actor_hex = actor_keys.public_key().to_hex();
        rt.block_on(state.db.add_relay_member(
            Scope::Home(community.id),
            &actor_hex,
            "owner",
            None,
            &nostr::Keys::generate(),
        ))
        .map(|write| write.outcome)
        .expect("seed actor as owner");

        // Build headers: X-Pubkey dev-mode admission (require_auth_token=false).
        // No Nostr-Federated-Identity header — NIP-FI is Off, so the guard is
        // transparent and the per-handler check admits unconditionally.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-pubkey", actor_hex.parse().expect("valid header"));

        // Malformed query: `status=open` is valid but `limit=abc` is not.
        // Old behavior: `.ok().unwrap_or_default()` → status=None, limit=None
        //   (all fields dropped), handler returns 200.
        // New behavior: `parse_query_or_400` → 400 BAD_REQUEST.
        let status = rt.block_on(oneshot_request(
            state,
            "GET",
            "/moderation/reports?status=open&limit=abc",
            &host,
            headers,
            b"",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "T2 seam: GET /moderation/reports?status=open&limit=abc after admission MUST \
             return 400; if this returns 200 the handler is still using .ok().unwrap_or_default() \
             which silently discards all query fields on parse error [FI-TRACE-HTTP-INGRESS T2]"
        );
    }

    // ── T1-IMP2: POST /internal/git/policy — Enforce mode → NOT 401 ─────────
    //
    // Verifies that `/internal/git/policy` is exempt from the NIP-FI guard in
    // Enforce mode.  The pre-receive hook callback carries no
    // Nostr-Federated-Identity assertion and must reach the policy handler's
    // own authorization layer, not be rejected by the guard.
    //
    // ## What this proves
    //
    // In Enforce mode, every non-exempt route without an assertion header gets
    // 401 (MissingEvidence) from `nip_fi_assertion_guard`.  `/internal/git/policy`
    // appears in `NIP_FI_EXEMPT_PREFIXES`, so the guard forwards it instead.
    // `require_localhost` then rejects (403) because Tower's `oneshot` does not
    // inject `ConnectInfo`.  A 403 proves the NIP-FI guard was NOT the rejector;
    // a 401 would mean the guard fired and the exempt entry is broken.
    //
    // ## Falsifying mutation
    //
    // Remove `"/internal/git/policy"` from `NIP_FI_EXEMPT_PREFIXES` in
    // `router.rs`.  The guard fires, returns 401, and the `assert_ne!(401)`
    // assertion panics.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_git_policy_callback_reaches_own_auth_not_nip_fi_guard() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_enforce_test_state()) else {
            panic!("local Postgres not reachable");
        };

        // Minimal syntactically-valid payload — the HMAC will fail (no real
        // hook secret), so the policy handler returns 403.  We only care that
        // the NIP-FI guard does NOT produce a 401 first.
        let body = br#"{
            "repo_id": "test-repo",
            "repo_owner": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "community_id": "test",
            "pusher_pubkey": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "ref_updates": [],
            "timestamp": 1234567890,
            "signature": "0000000000000000000000000000000000000000000000000000000000000000"
        }"#;

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().expect("valid header"),
        );
        // No Nostr-Federated-Identity header — the guard must pass this through.

        let status = rt.block_on(oneshot_request(
            state,
            "POST",
            "/internal/git/policy",
            "test.local",
            headers,
            body,
        ));

        assert_ne!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "NIP-FI Enforce mode: POST /internal/git/policy with no assertion must NOT \
             be denied by the NIP-FI guard (401); the pre-receive hook does not carry an \
             assertion and must reach the policy handler's own auth layer \
             [FI-TRACE-HTTP-INGRESS T1-IMP2]"
        );
        // The policy handler returns 403 (require_localhost check, since
        // Tower's oneshot does not inject ConnectInfo) — not 401 from the guard.
        // 403 proves the NIP-FI guard was not the rejector.
        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "POST /internal/git/policy must reach its own authorization layer (403), \
             not be blocked at the NIP-FI guard layer (which would return 401)"
        );
    }

    // ── F4: bridge POST /query — deny_protected mode → 503 ──────────────────
    //
    // DenyProtected fires the gate unconditionally before any NIP-98 check,
    // returning 503 authorization_unavailable.
    //
    // Falsifying mutation: switching DenyProtected to Off or Enforce changes the
    // status — Off admits (non-401), Enforce needs assertion (401). Either way
    // this assert fails.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_deny_protected_bridge_query_is_503() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(nip_fi_deny_protected_test_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // The request carries a valid NIP-98 event signed for the community's
        // actual URL (https://{host}/query), so the 503 cannot be attributed to
        // a proof failure.
        //
        // In DenyProtected the router's `nip_fi_assertion_guard` returns 503 for
        // this non-exempt route before the handler runs; `admit_nip_fi_http`
        // would also return 503 as its first step, before NIP-98 or the
        // assertion verifier.  Neither path runs NIP-98 first.
        let keys = Keys::generate();
        let url = format!("https://{host}/query");
        let auth_headers = make_nip98_headers(&keys, &url, "POST", b"[]");

        let status = rt.block_on(oneshot_request(
            state,
            "POST",
            "/query",
            &host,
            auth_headers,
            b"[]",
        ));

        // Mutation evidence: switching DenyProtected to Enforce causes the gate
        // to return 401 (no Nostr-Federated-Identity header present); switching
        // to Off causes the gate to admit and return a downstream status.  Either
        // change falsifies this assert_eq.
        assert_eq!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "NIP-FI DenyProtected mode: POST /query MUST deny 503 authorization_unavailable \
             [FI-TRACE-HTTP-INGRESS]; if this fails the admit_nip_fi_http_on_state gate was \
             removed or mode was changed"
        );
    }

    // ── T1-IMP1 (final): guard performs crypto verification, not just transport ──
    //
    // ## What this proves
    //
    // `nip_fi_assertion_guard` now performs the full offline assertion
    // verification — not just transport-level shape validation.  A structurally
    // valid but cryptographically invalid assertion (wrong signature) MUST be
    // denied by the guard with 403 `evidence_rejected`, before the handler fires.
    //
    // ## Why the test distinguishes guard vs per-handler
    //
    // The request carries a bad-sig assertion token but NO NIP-98
    // `Authorization: Nostr ...` header.  With `require_auth_token = true`:
    //
    //   • Guard intact: `verifier.verify_assertion(bad_token)` → EvidenceRejected
    //     → 403 (guard denies before handler fires).
    //
    //   • Guard mutated (step 2 removed): guard forwards.  Handler's NIP-98
    //     auth layer fires first → missing auth → 401.
    //
    // 403 ≠ 401, so the mutation turns this test RED.
    //
    // ## What "mandatory wiring" means
    //
    // The removed wiring in the falsifying mutation is the
    // `verifier.verify_assertion(token)` call in `nip_fi_assertion_guard`
    // (`router.rs`).  Removing it restores the old transport-only guard, which
    // forwards any structurally valid token to the handler.  That is the
    // "forgotten-gate" failure class: a handler that omits
    // `admit_nip_fi_http_on_state` would admit with an invalidly-signed
    // assertion if the guard doesn't verify.
    //
    // ## Verifier construction
    //
    // To get a distinguishable outcome, this test injects a real
    // `StaticIssuerKeySource`-backed verifier into the state (rather than
    // `nip_fi_verifier = None`), so that a bad-sig token produces a definite
    // 403 (not a startup-race 503 that a handler check would also produce).
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_guard_rejects_crypto_invalid_assertion_before_handler_fires() {
        use buzz_auth::{
            AssertionKeySet, FederatedAssertionVerifier, FreshnessClass, IssuerPolicy,
            IssuerRegistry, StaticIssuerKeySource, TokenClass, VerifyAssertion,
        };
        use jsonwebtoken::Algorithm;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        // ── 1. Build the test state with a real injected verifier ─────────────

        let Some(mut state) = rt.block_on(async {
            // Clone nip_fi_enforce_test_state setup, but return the state
            // before Arc-wrapping so we can inject the verifier.
            let mut config = crate::config::Config::for_test();
            config.database_url = crate::test_support::database_url();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.relay_url = "wss://nip-fi-test.local".to_string();
            config.require_auth_token = true;
            config.require_relay_membership = false;
            config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://relay.example");

            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .ok()?;
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .ok()?,
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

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
            Some(state)
        }) else {
            panic!("local Postgres not reachable");
        };

        // ── 2. Build the verifier with StaticIssuerKeySource + test key ───────
        //
        // The verifier is seeded with an ephemeral P-256 public key. Tokens that
        // claim `iss=https://issuer.example` will be verified against this key.
        // A token with an all-zero signature will fail `InvalidSignatureOrClaims`
        // → DenialClass::EvidenceRejected → 403.
        //
        const TEST_ISSUER: &str = "https://issuer.example";
        const TEST_AUDIENCE: &str = "https://relay.example";

        let jwks = handler_test_key().1.clone();

        let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let key_set = AssertionKeySet::new_for_test(TEST_ISSUER.to_owned(), 1, jwks, hard_deadline)
            .expect("valid test key set");

        let jwks_contract = buzz_auth::JwksSourceContract::new(
            format!("{TEST_ISSUER}/.well-known/jwks.json"),
            300,
            3600,
        )
        .expect("valid jwks contract");

        let policy = IssuerPolicy::new(
            TEST_ISSUER.to_owned(),
            vec![TEST_AUDIENCE.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            60,   // skew_seconds
            3600, // max_assertion_age_seconds
            None,
            jwks_contract,
        )
        .expect("valid issuer policy");

        let mut registry = IssuerRegistry::new();
        registry.insert(policy);

        let verifier: Arc<dyn VerifyAssertion> = Arc::new(FederatedAssertionVerifier::new(
            registry,
            StaticIssuerKeySource::new([key_set]),
        ));

        state.nip_fi_verifier = Some(verifier);
        let state = Arc::new(state);

        let host = format!("nip-fi-seam-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // ── 3. Build a structurally valid but cryptographically invalid token ─
        //
        // Header and claims match the verifier's expectations (correct issuer,
        // audience, exp, nostr_pubkey).  The signature is 64 zero bytes —
        // structurally valid base64url for an ES256 DER signature, but
        // cryptographically invalid.  The verifier will parse through to the
        // signature check and fail with EvidenceRejected (403).
        const BAD_SIG_TOKEN: &str = concat!(
            // Header: {"alg":"ES256","kid":"test-key-1"}
            "eyJhbGciOiJFUzI1NiIsImtpZCI6InRlc3Qta2V5LTEifQ",
            ".",
            // Claims: {"iss":"https://issuer.example","aud":"https://relay.example",
            //          "iat":1700000000,"exp":9999999999,
            //          "nostr_pubkey":"1234...cdef","sub":"test-subject"}
            "eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiaHR0cHM6Ly9yZWxheS5leGFtcGxlIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjk5OTk5OTk5OTksIm5vc3RyX3B1YmtleSI6IjEyMzQ1Njc4OTBhYmNkZWYxMjM0NTY3ODkwYWJjZGVmMTIzNDU2Nzg5MGFiY2RlZjEyMzQ1Njc4OTBhYmNkZWYiLCJzdWIiOiJ0ZXN0LXN1YmplY3QifQ",
            ".",
            // Signature: 64 zero bytes (invalid)
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        );

        // Verify the token is structurally valid (3 dots, valid base64url segments)
        // but is actually rejected by the verifier:
        let verifier_check = state
            .nip_fi_verifier
            .as_deref()
            .expect("verifier injected")
            .verify_assertion(
                BAD_SIG_TOKEN,
                &crate::nip_fi_core::test_support::binding(TEST_AUDIENCE),
            );
        assert!(
            verifier_check.is_err(),
            "pre-condition: the bad-sig token MUST be rejected by the verifier; \
             if it passes, the test cannot distinguish guard-deny from handler-deny"
        );

        // ── 4. Send the request through the production router ─────────────────
        //
        // The request carries:
        //   • Nostr-Federated-Identity: Bearer <bad-sig token>  (structurally valid, bad sig)
        //   • NO Authorization: Nostr ...  (no NIP-98)
        //
        // Expected with guard verifying (current code):
        //   Guard calls verifier.verify_assertion(bad_token) → EvidenceRejected
        //   → 403 evidence_rejected before handler fires.
        //
        // Falsifying mutation (remove verifier.verify_assertion from guard):
        //   Guard forwards (step 2 removed) → handler's NIP-98 auth fires first
        //   → missing NIP-98 → 401.  403 ≠ 401 → test fails.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {BAD_SIG_TOKEN}")
                .parse()
                .expect("valid header"),
        );
        // Deliberately NO Authorization header (no NIP-98).

        let status = rt.block_on(oneshot_request(
            state, "POST", "/events", &host, headers, b"{}",
        ));

        assert_eq!(
            status,
            axum::http::StatusCode::FORBIDDEN,
            "NIP-FI enforce mode: POST /events with cryptographically invalid assertion \
             (bad sig) MUST deny 403 evidence_rejected from the guard before the handler \
             fires [FI-TRACE-AUTHORITY-UNIFORM, T1-IMP1]. \
             Falsifying mutation: remove verifier.verify_assertion from nip_fi_assertion_guard \
             → guard forwards → missing NIP-98 → 401 ≠ 403 → test fails."
        );
    }

    // ── R3 cardinality regression: actual-caller (/query) ────────────────────
    //
    // Proves that the cardinality gate in `admit_nip_fi_http` fires on actual
    // HTTP routes, not just the unit-level `admit_nip_fi_http` tests.
    //
    // The unit tests in nip_fi_http.rs prove the gate logic; this test proves
    // the gate is actually wired into the `/query` route through the full router.
    //
    // ## Off-mode auth-required compatibility control
    //
    // Off mode must NOT reject duplicate Authorization headers — `verify_bridge_auth`
    // used `.get()` (first-value) before NIP-FI.  FI-INV-15 requires that Off mode
    // preserves this behavior.  The state is built with `require_auth_token = true`
    // so the NIP-98 layer is active; single valid NIP-98 succeeds (200 []); a
    // valid-first / malformed-second duplicate also uses the first value and
    // succeeds (same 200 []).  The cardinality gate is bypassed in Off mode:
    // neither the single nor the duplicate case returns 403.
    //
    // Falsifying mutation: add a cardinality check before legacy auth in Off
    // mode → duplicate case returns 403 EvidenceRejected → assertion fires.
    //
    // ## Enforce-mode cardinality denial
    //
    // Enforce mode + a valid assertion + two Authorization headers must return
    // 403 EvidenceRejected from the cardinality gate BEFORE NIP-98 is parsed.
    // The assertion guard passes with a valid signed token; the cardinality check
    // inside `admit_nip_fi_http` then fires because `auth_count == 2`.
    //
    // Negative control: without a valid assertion the middleware 401s first and
    // the cardinality gate is never reached — the old test exercised the wrong path.
    //
    // Falsifying mutation: remove the cardinality gate in Enforce mode → the
    // two-header request passes cardinality, NIP-98 proceeds with keys2/url2
    // matching → pairing succeeds → handler returns 200 [] (same as single-header
    // positive control) → body "evidence rejected\n" assertion fires.
    //
    // ## Single-header same-key positive control
    //
    // A single Authorization header with the same valid assertion must NOT produce
    // a cardinality denial.  Without this, an always-denying implementation passes
    // the two-header test.  Exact success: status 200, body [].
    #[test]
    #[ignore = "requires Postgres and Redis"]
    fn r3_cardinality_actual_caller_query_off_passes_enforce_denies() {
        use buzz_auth::{
            AssertionKeySet, FederatedAssertionVerifier, FreshnessClass, IssuerPolicy,
            IssuerRegistry, StaticIssuerKeySource, TokenClass, VerifyAssertion,
        };
        use jsonwebtoken::Algorithm;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        // ── Off mode: require_auth_token=true, first-value semantics ─────────
        //
        // Build an Off state with `require_auth_token = true` so the NIP-98 gate
        // is active and can actually validate the token.  This differs from the
        // shared `nip_fi_off_test_state()` helper which uses `require_auth_token=false`.
        //
        // With auth required:
        //   Case 1: single valid NIP-98 → auth passes → handler → 200 [].
        //   Case 2: valid-first + malformed-second ("Nostr AAAA") → Off mode uses
        //           first-value semantics (.get() on Authorization) → same 200 [].
        //
        // Identity of the two results proves first-value semantics preserved.
        // Neither is 403: proves cardinality gate is not applied in Off mode.
        let Some(off_state) = rt.block_on(async {
            let mut config = crate::config::Config::for_test();
            config.database_url = crate::test_support::database_url();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.relay_url = "wss://nip-fi-test.local".to_string();
            config.require_auth_token = true;
            config.require_relay_membership = false;
            config.nip_fi.mode = buzz_auth::NipFiMode::Off;

            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .ok()?;
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .ok()?,
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;
            let (mut state, _) = crate::state::AppState::new(
                config,
                db,
                redis_pool,
                audit,
                pubsub,
                auth,
                search,
                workflow_engine,
                Keys::generate(),
                media_storage,
            );
            state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
            Some(Arc::new(state))
        }) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-cardinality-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(
            off_state
                .db
                .ensure_configured_community(Scope::Fleet, &host),
        )
        .expect("ensure community");

        let keys = Keys::generate();
        let url = format!("https://{host}/query");
        // Build a valid single NIP-98 header value.
        let nip98_header_value = {
            let mut h = make_nip98_headers(&keys, &url, "POST", b"[]");
            h.remove(axum::http::header::AUTHORIZATION)
                .expect("authorization header")
        };
        // Malformed second header: valid Nostr scheme prefix, invalid payload.
        // "Nostr AAAA" decodes as 3 zero bytes — not a valid JSON Nostr event.
        let malformed_nostr_header: axum::http::HeaderValue =
            "Nostr AAAA".parse().expect("valid header bytes");

        // Case 1: single valid NIP-98 → auth passes → 200 [].
        let (single_off_status, _, single_off_body) = rt.block_on(oneshot_request_full(
            Arc::clone(&off_state),
            "POST",
            "/query",
            &host,
            {
                let mut h = axum::http::HeaderMap::new();
                h.append(
                    axum::http::header::AUTHORIZATION,
                    nip98_header_value.clone(),
                );
                h
            },
            b"[]",
        ));
        assert_eq!(
            single_off_status,
            axum::http::StatusCode::OK,
            "Off mode: single valid NIP-98 MUST reach the handler and return 200. \
             [FI-INV-15]"
        );
        assert_eq!(
            single_off_body.as_ref(),
            b"[]",
            "Off mode: single valid NIP-98 MUST return empty events array for empty filter set."
        );

        // Case 2: valid-first + malformed-second → Off uses first-value → same 200 [].
        // Identical values cannot distinguish first-value from last-value selection —
        // valid-first/invalid-second proves the first value is used, not the last.
        let (dup_off_status, _, dup_off_body) = rt.block_on(oneshot_request_full(
            off_state,
            "POST",
            "/query",
            &host,
            {
                let mut h = axum::http::HeaderMap::new();
                h.append(
                    axum::http::header::AUTHORIZATION,
                    nip98_header_value.clone(),
                );
                h.append(
                    axum::http::header::AUTHORIZATION,
                    malformed_nostr_header.clone(),
                );
                h
            },
            b"[]",
        ));
        assert_ne!(
            dup_off_status,
            axum::http::StatusCode::FORBIDDEN,
            "Off mode: duplicate Authorization headers MUST NOT produce 403 EvidenceRejected \
             from the cardinality gate [FI-INV-15]. Off mode must preserve first-value legacy \
             behavior — cardinality denial is an Enforce-only contract. \
             Falsifying mutation: add cardinality check in Off mode → 403 → assertion fires."
        );
        assert_eq!(
            single_off_status, dup_off_status,
            "Off mode: duplicate-header result must equal single-header result — \
             the first valid header is used (first-value semantics), \
             not treated as a cardinality violation."
        );
        assert_eq!(
            single_off_body, dup_off_body,
            "Off mode: single and dup bodies must match — first-value semantics \
             means the malformed second header is silently discarded."
        );

        // ── Enforce mode: build a state with a real injected verifier ─────────
        //
        // The verifier is required so the assertion guard can validate the signed
        // token and forward the request.  Without a verifier, the middleware 401s
        // before the cardinality gate inside `admit_nip_fi_http` can fire.
        let Some(mut enforce_state) = rt.block_on(async {
            let mut config = crate::config::Config::for_test();
            config.database_url = crate::test_support::database_url();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.relay_url = "wss://nip-fi-test.local".to_string();
            config.require_auth_token = true;
            config.require_relay_membership = false;
            config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://relay.example");

            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .ok()?;
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .ok()?,
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;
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
            Some(state)
        }) else {
            panic!("local Postgres not reachable (enforce)");
        };

        // Inject the real verifier with the ephemeral test key.
        const TEST_ISSUER: &str = "https://issuer.example";
        const TEST_AUDIENCE: &str = "https://relay.example";
        const TEST_KID: &str = "test-key-1";

        let jwks = handler_test_key().1.clone();

        let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let key_set = AssertionKeySet::new_for_test(TEST_ISSUER.to_owned(), 1, jwks, hard_deadline)
            .expect("valid test key set");
        let jwks_contract = buzz_auth::JwksSourceContract::new(
            format!("{TEST_ISSUER}/.well-known/jwks.json"),
            300,
            3600,
        )
        .expect("valid jwks contract");
        let policy = IssuerPolicy::new(
            TEST_ISSUER.to_owned(),
            vec![TEST_AUDIENCE.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            60,
            3600,
            None,
            jwks_contract,
        )
        .expect("valid issuer policy");
        let mut registry = IssuerRegistry::new();
        registry.insert(policy);
        let verifier: Arc<dyn VerifyAssertion> = Arc::new(FederatedAssertionVerifier::new(
            registry,
            StaticIssuerKeySource::new([key_set]),
        ));
        enforce_state.nip_fi_verifier = Some(verifier);
        let enforce_state = Arc::new(enforce_state);

        let host2 = format!(
            "nip-fi-cardinality-enf-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(
            enforce_state
                .db
                .ensure_configured_community(Scope::Fleet, &host2),
        )
        .expect("ensure community");

        // Mint a valid signed assertion for an arbitrary test pubkey.
        let assertion_pubkey_hex = nostr::Keys::generate().public_key().to_hex();
        let valid_assertion = {
            use jsonwebtoken::{Algorithm, Header};
            let now = chrono::Utc::now().timestamp();
            let claims = serde_json::json!({
                "iss": TEST_ISSUER,
                "aud": TEST_AUDIENCE,
                "iat": now,
                "exp": now + 600,
                "sub": "test-subject",
                "nostr_pubkey": assertion_pubkey_hex,
            });
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some(TEST_KID.to_owned());
            header.typ = Some("nip-fi+jwt".to_owned());
            let key = &handler_test_key().0;
            jsonwebtoken::encode(&header, &claims, key).expect("sign assertion")
        };

        // Pre-condition: verifier accepts the token.
        assert!(
            enforce_state
                .nip_fi_verifier
                .as_deref()
                .expect("verifier injected")
                .verify_assertion(
                    &valid_assertion,
                    &crate::nip_fi_core::test_support::binding(TEST_AUDIENCE)
                )
                .is_ok(),
            "pre-condition: valid assertion must be accepted by the verifier"
        );

        // Use the same key for both NIP-98 and the assertion's nostr_pubkey so
        // the pairing check succeeds and the request reaches the query handler.
        let keys2 = Keys::generate();
        let url2 = format!("https://{host2}/query");
        let nip98_val2 = {
            let mut h = make_nip98_headers(&keys2, &url2, "POST", b"[]");
            h.remove(axum::http::header::AUTHORIZATION)
                .expect("authorization header")
        };

        // Mint a same-key assertion: nostr_pubkey = keys2's public key.
        let same_key_assertion = {
            use jsonwebtoken::{Algorithm, Header};
            let now = chrono::Utc::now().timestamp();
            let claims = serde_json::json!({
                "iss": TEST_ISSUER,
                "aud": TEST_AUDIENCE,
                "iat": now,
                "exp": now + 600,
                "sub": "test-subject",
                "nostr_pubkey": keys2.public_key().to_hex(),
            });
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some(TEST_KID.to_owned());
            header.typ = Some("nip-fi+jwt".to_owned());
            let key = &handler_test_key().0;
            jsonwebtoken::encode(&header, &claims, key).expect("sign same-key assertion")
        };
        // Pre-condition: same-key assertion is accepted.
        assert!(
            enforce_state
                .nip_fi_verifier
                .as_deref()
                .expect("verifier injected")
                .verify_assertion(
                    &same_key_assertion,
                    &crate::nip_fi_core::test_support::binding(TEST_AUDIENCE)
                )
                .is_ok(),
            "pre-condition: same-key assertion must be accepted"
        );

        // ── Same-key positive control: 1 Authorization header + same-key assertion ─
        //
        // One Authorization header passes the cardinality gate; the NIP-98 key
        // matches the assertion's nostr_pubkey → pairing succeeds → handler reached.
        //
        // Falsifying mutation: always return 403 from cardinality → this test
        // returns 403 EvidenceRejected → assertion fires.
        let mut single_headers = axum::http::HeaderMap::new();
        single_headers.append(axum::http::header::AUTHORIZATION, nip98_val2.clone());
        single_headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {same_key_assertion}")
                .parse()
                .expect("valid header"),
        );

        let single_resp = rt.block_on(async {
            use axum::body::{to_bytes, Body};
            use tower::ServiceExt;
            let mut builder = axum::http::Request::builder()
                .method("POST")
                .uri("/query")
                .header("host", &host2);
            for (name, value) in &single_headers {
                builder = builder.header(name, value);
            }
            let resp = crate::router::build_router(Arc::clone(&enforce_state))
                .oneshot(
                    builder
                        .body(Body::from(b"[]".to_vec()))
                        .expect("build request"),
                )
                .await
                .expect("router oneshot");
            let status = resp.status();
            let body = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
            (status, body)
        });

        // Single same-key: cardinality passes, pairing passes; handler reached.
        // Exact success: 200 [] (empty filter set on fresh community has no events).
        // Falsifying mutation: always-denying cardinality → 403 EvidenceRejected.
        assert_eq!(
            single_resp.0,
            axum::http::StatusCode::OK,
            "Single Authorization header + same-key assertion MUST return 200. \
             Falsifying mutation: lower the gate threshold to 1 → 403 EvidenceRejected."
        );
        assert_eq!(
            single_resp.1.as_ref(),
            b"[]",
            "Single Authorization header + same-key assertion MUST return empty events array \
             for empty filter set on a fresh community."
        );

        // ── Enforce mode: duplicate header + same-key assertion → cardinality 403 ─
        let mut enforce_headers = axum::http::HeaderMap::new();
        enforce_headers.append(axum::http::header::AUTHORIZATION, nip98_val2.clone());
        enforce_headers.append(axum::http::header::AUTHORIZATION, nip98_val2.clone());
        enforce_headers.insert(
            buzz_auth::CLIENT_ATTACHED_HEADER,
            format!("Bearer {same_key_assertion}")
                .parse()
                .expect("valid header"),
        );

        let (enforce_status, enforce_resp_headers, enforce_body) =
            rt.block_on(oneshot_request_full(
                Arc::clone(&enforce_state),
                "POST",
                "/query",
                &host2,
                enforce_headers,
                b"[]",
            ));

        assert_eq!(
            enforce_status,
            axum::http::StatusCode::FORBIDDEN,
            "Enforce mode: duplicate Authorization headers must yield 403 EvidenceRejected \
             from cardinality gate [FI-TRACE-DENIAL-ORACLE]. \
             Falsifying mutation: remove cardinality gate → NIP-98 closure runs → \
             handler returns 200 [] (same as single-header positive control)."
        );
        assert_eq!(
            enforce_body.as_ref(),
            b"evidence rejected\n",
            "Enforce mode: cardinality denial body must be exact contract bytes 'evidence rejected\\n'"
        );
        let enforce_ct = enforce_resp_headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(
            enforce_ct, "text/plain; charset=utf-8",
            "Enforce mode: cardinality 403 Content-Type must be 'text/plain; charset=utf-8'. \
             [FI-TRACE-DENIAL-ORACLE]"
        );
        assert!(
            enforce_resp_headers
                .get(axum::http::header::WWW_AUTHENTICATE)
                .is_none(),
            "Enforce mode: cardinality 403 MUST NOT emit WWW-Authenticate — \
             the client has a token but it is malformed, not absent. \
             [FI-TRACE-DENIAL-ORACLE]"
        );
    }

    /// T3c — log fidelity for canvas CAS conflict: the terminal attribution line
    /// must log `status=409`, not 400, when the relay emits a canvas CAS 409.
    ///
    /// Before the fix, `SubmitOutcome::Rejected` hardcoded `status = 400u16` in
    /// its logging arm, so every canvas CAS conflict — which now correctly
    /// returns HTTP 409 to the client — was misattributed as 400 in the relay
    /// log.  This test pins both the log fidelity and the 400 control so the
    /// distinction is exercised in the same run.
    ///
    /// - **CAS branch:** a stale canvas write (RevisionMismatch) must log `status=409`.
    /// - **Generic-rejection control:** a relay-only-kind event must log `status=400`.
    ///
    /// Discriminating: restoring `status = 400u16` in bridge.rs's `Rejected` logging
    /// arm causes the CAS `status=409` assertion to fail while the 400 control
    /// continues to pass — the test is split so the regression direction is unambiguous.
    #[test]
    #[ignore = "requires Postgres"]
    fn canvas_cas_conflict_logs_status_409_not_400() {
        use buzz_core::kind::KIND_CANVAS;
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use uuid::Uuid;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let state = rt
            .block_on(bridge_handler_test_state())
            .expect("local Postgres not reachable — start Postgres on 127.0.0.1:5432 before running ignored bridge handler tests");

        let (host, channel_id) = rt.block_on(async {
            let h = format!("canvas-cas-log-{}.local", Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &h)
                .await
                .expect("ensure community");
            let creator_keys = nostr::Keys::generate();
            let (channel, _) = state
                .db
                .create_channel_with_id(
                    Scope::Channel(community.id, Uuid::new_v4()),
                    &format!("log-test-{}", Uuid::new_v4().simple()),
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    creator_keys.public_key().to_bytes().as_slice(),
                    None,
                )
                .await
                .expect("create test channel");
            (h, channel.id.to_string())
        });

        let author_keys = Keys::generate();
        let pubkey_hex = author_keys.public_key().to_hex();
        let relay_now = chrono::Utc::now().timestamp() as u64;

        // Establish head A with an unconditional write.
        let event_a = EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# head")
            .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
            .custom_created_at(nostr::Timestamp::from(relay_now))
            .sign_with_keys(&author_keys)
            .expect("sign event A");
        let event_a_id = event_a.id.to_hex();
        let body_a = serde_json::to_vec(&event_a).expect("serialize event A");
        // Accept A silently (no log assertion here).
        rt.block_on(post_events(state.clone(), &host, &pubkey_hex, &body_a));

        // Advance head to B.
        let event_b = EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# head B")
            .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
            .tag(
                Tag::parse(["expected-revision", event_a_id.as_str()])
                    .expect("expected-revision tag"),
            )
            .custom_created_at(nostr::Timestamp::from(relay_now + 1))
            .sign_with_keys(&author_keys)
            .expect("sign event B");
        let body_b = serde_json::to_vec(&event_b).expect("serialize event B");
        rt.block_on(post_events(state.clone(), &host, &pubkey_hex, &body_b));

        // Stale write C: still expects A, but B is now head → RevisionMismatch → 409.
        // Capture the log to assert the logged status.
        let event_c = EventBuilder::new(Kind::Custom(KIND_CANVAS as u16), "# stale")
            .tag(Tag::parse(["h", channel_id.as_str()]).expect("h tag"))
            .tag(
                Tag::parse(["expected-revision", event_a_id.as_str()])
                    .expect("expected-revision tag"),
            )
            .custom_created_at(nostr::Timestamp::from(relay_now + 2))
            .sign_with_keys(&author_keys)
            .expect("sign event C");
        let body_c = serde_json::to_vec(&event_c).expect("serialize event C");

        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let (status_cas, log_cas) = metrics::with_local_recorder(&recorder, || {
            run_and_capture(&rt, state.clone(), &host, &pubkey_hex, &body_c)
        });

        assert_eq!(
            status_cas,
            axum::http::StatusCode::CONFLICT,
            "canvas CAS conflict must yield HTTP 409"
        );
        // The log must record the real response status, not the former hardcoded 400.
        // Discriminating: restoring `status = 400u16` in the Rejected logging arm
        // makes this assertion fail while the generic-rejection control below still passes.
        assert!(
            log_cas.contains("status=409"),
            "terminal attribution line must log status=409 for canvas CAS conflict;\nlog:\n{log_cas}"
        );
        assert_eq!(
            count_attribution_lines(&log_cas),
            1,
            "exactly one attribution line for canvas CAS conflict;\nlog:\n{log_cas}"
        );

        // ── Generic-rejection control ────────────────────────────────────────
        // A relay-only-kind event is still a Rejected outcome → HTTP 400.
        // This control confirms the fix does not break generic-rejection logging.
        let relay_only_event = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_NIP43_MEMBERSHIP_LIST as u16),
            "",
        )
        .sign_with_keys(&author_keys)
        .expect("sign relay-only event");
        let relay_only_json = serde_json::to_vec(&relay_only_event).expect("serialize");

        let recorder2 = metrics_util::debugging::DebuggingRecorder::new();
        let (status_generic, log_generic) = metrics::with_local_recorder(&recorder2, || {
            run_and_capture(&rt, state.clone(), &host, &pubkey_hex, &relay_only_json)
        });

        assert_eq!(
            status_generic,
            axum::http::StatusCode::BAD_REQUEST,
            "generic rejection must still yield HTTP 400"
        );
        assert!(
            log_generic.contains("status=400"),
            "generic rejection must log status=400;\nlog:\n{log_generic}"
        );
        assert_eq!(
            count_attribution_lines(&log_generic),
            1,
            "exactly one attribution line for generic rejection;\nlog:\n{log_generic}"
        );
    }

    /// Drive a single POST /query request through the router and return the
    /// HTTP status code + body bytes.
    async fn post_query(
        state: Arc<crate::state::AppState>,
        host: &str,
        pubkey_hex: &str,
        body: &[u8],
    ) -> (axum::http::StatusCode, axum::body::Bytes) {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;

        let resp = crate::router::build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/query")
                    .header(header::HOST, host)
                    .header("x-pubkey", pubkey_hex)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        (status, bytes)
    }

    // ── Bridge dispatch test: writer-pin routes to the writer pool ────────────
    //
    // Exercises the catchall dispatch loop's `ReadRoute` match at the shipping
    // seam — the production `match read_route { Writer => db.query_events(...),
    // Routed => db.query_events_routed(...) }` block.
    //
    // The test stages divergent data: a kind-40100 canvas event is inserted into
    // the writer pool only. The replica pool starts empty for that channel. With
    // the fence open and a bounded-staleness budget set, `query_events_routed`
    // routes to the replica and sees nothing. `query_events` reads the writer
    // and sees the event.
    //
    // DoD sequence:
    //   1. Routed read (no consistency field) → replica → event absent. This
    //      proves the replica path is genuinely live in this harness; otherwise
    //      the strong-read probe proves nothing.
    //   2. Strong read (consistency=strong) → writer → event present.
    //   3. Malformed consistency value → 400.
    //
    // Mutation oracle: changing the `ReadRoute::Writer` arm to call
    // `db.query_events_routed` makes probe 2 return empty (same as probe 1) →
    // the `assert_eq!(strong_events.len(), 1)` assertion fails. This is the
    // direct evidence Thufir required: the dispatch IS the seam, and breaking
    // the arm breaks this test.
    //
    // Infrastructure: two scratch Postgres databases on the local instance.
    // Requires the same local Postgres as the other `#[ignore]` bridge tests.
    #[test]
    #[ignore = "requires Postgres"]
    fn strong_consistency_dispatches_to_writer_pool_not_replica() {
        use buzz_core::CommunityId;
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        use sqlx::PgPool;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let admin_url = std::env::var("TEST_DATABASE_URL")
            .unwrap_or_else(|_| crate::test_support::database_url());

        // Create a scratch database and run migrations on it.
        async fn scratch_db(admin: &PgPool, admin_url: &str, suffix: &str) -> (PgPool, String) {
            let name = format!(
                "bridge_dispatch_{}_{}",
                suffix,
                uuid::Uuid::new_v4().simple()
            );
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(admin)
                .await
                .unwrap_or_else(|e| panic!("create scratch db {name}: {e}"));
            let slash = admin_url
                .rfind('/')
                .expect("URL must have a path component");
            let url = format!("{}/{name}", &admin_url[..slash]);
            let pool = PgPool::connect(&url)
                .await
                .unwrap_or_else(|e| panic!("connect scratch db {name}: {e}"));
            buzz_db::migration::run_migrations(&pool)
                .await
                .unwrap_or_else(|e| panic!("migrate scratch db {name}: {e}"));
            (pool, name)
        }

        async fn drop_scratch(admin: &PgPool, pool: PgPool, name: &str) {
            drop(pool);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
            )))
            .execute(admin)
            .await;
        }

        // --- setup -----------------------------------------------------------
        let admin = rt.block_on(PgPool::connect(&admin_url)).expect(
            "connect admin pool — start local Postgres before running ignored bridge tests",
        );

        let (writer_pool, writer_name) = rt.block_on(scratch_db(&admin, &admin_url, "w"));
        let (replica_pool, replica_name) = rt.block_on(scratch_db(&admin, &admin_url, "r"));

        let community = uuid::Uuid::new_v4();
        let channel_id = uuid::Uuid::new_v4();
        let host = format!("dispatch-test-{}.local", community.simple());
        let author = Keys::generate();

        // Seed community + open channel on both writer and replica.
        rt.block_on(async {
            for pool in [&writer_pool, &replica_pool] {
                sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                    .bind(community)
                    .bind(&host)
                    .execute(pool)
                    .await
                    .expect("seed community");
                buzz_db::channel::create_channel_with_id(
                    pool,
                    CommunityId::from_uuid(community),
                    channel_id,
                    &format!("canvas-{}", channel_id.simple()),
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    None,
                    author.public_key().to_bytes().as_slice(),
                    None,
                    &[],
                )
                .await
                .expect("create channel");
            }
        });

        // Writer-only canvas event: inserted on writer, NOT replicated.
        let canvas_ev = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_CANVAS as u16),
            "writer-only canvas content",
        )
        .tag(Tag::custom(
            nostr::TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
            [channel_id.to_string()],
        ))
        .sign_with_keys(&author)
        .expect("sign canvas event");

        rt.block_on(async {
            let db_w = buzz_db::Db::from_pool(writer_pool.clone());
            db_w.insert_event(
                Scope::Channel(CommunityId::from_uuid(community), channel_id),
                &canvas_ev,
            )
            .await
            .expect("insert canvas event on writer");
            // replica_pool deliberately receives no canvas events.
        });

        // --- build AppState with two-pool Db ---------------------------------
        let state = rt.block_on(async {
            let mut config = crate::config::Config::for_test();
            config.database_url = crate::test_support::database_url();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.relay_url = "wss://dispatch-test.local".to_string();
            config.require_auth_token = false;
            config.require_relay_membership = false;

            let mut db = buzz_db::Db::from_pools(writer_pool.clone(), replica_pool.clone());
            // Open the freshness fence and set a bounded-staleness budget so
            // `query_events_routed` actually routes to the replica pool.
            db.fence().force_open_for_tests(chrono::Utc::now());
            db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));

            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub manager"),
            );
            let audit =
                buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(writer_pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(
                writer_pool.clone(),
            ));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");

            let (mut state, _audit_shutdown) = crate::state::AppState::new(
                config,
                db,
                redis_pool,
                audit,
                pubsub,
                auth,
                search,
                workflow_engine,
                Keys::generate(),
                media_storage,
            );
            state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
            Arc::new(state)
        });

        let pubkey_hex = author.public_key().to_hex();
        let channel_str = channel_id.to_string();

        // Probe 1: routed read (no consistency) → replica → event absent.
        // This proves the replica path is genuinely live in this harness.
        let body = serde_json::to_vec(&serde_json::json!([{
            "kinds": [buzz_core::kind::KIND_CANVAS as u64],
            "#h": [&channel_str],
            "limit": 10,
        }]))
        .expect("serialize routed filter");
        let (status, resp_body) = rt.block_on(post_query(state.clone(), &host, &pubkey_hex, &body));
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "Probe 1: routed query must return 200: {}",
            String::from_utf8_lossy(&resp_body)
        );
        let routed_events: Vec<serde_json::Value> =
            serde_json::from_slice(&resp_body).expect("parse routed response");
        assert!(
            routed_events.is_empty(),
            "Probe 1 FAIL — routed read must NOT see writer-only canvas event \
             (replica pool is empty for this channel): {routed_events:?}"
        );

        // Probe 2: writer-pinned read (consistency=strong) → writer pool → event present.
        // Mutation oracle: changing Writer arm to query_events_routed → probe 2 returns
        // empty → assertion fails.
        let body = serde_json::to_vec(&serde_json::json!([{
            "kinds": [buzz_core::kind::KIND_CANVAS as u64],
            "#h": [&channel_str],
            "limit": 10,
            "consistency": "strong",
        }]))
        .expect("serialize strong filter");
        let (status, resp_body) = rt.block_on(post_query(state.clone(), &host, &pubkey_hex, &body));
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "Probe 2: strong query must return 200: {}",
            String::from_utf8_lossy(&resp_body)
        );
        let strong_events: Vec<serde_json::Value> =
            serde_json::from_slice(&resp_body).expect("parse strong response");
        assert_eq!(
            strong_events.len(),
            1,
            "Probe 2 FAIL — strong-consistency read MUST see the writer-only canvas event. \
             Mutation oracle: if ReadRoute::Writer dispatches to query_events_routed instead \
             of query_events, this returns empty and this assertion fails: {strong_events:?}"
        );
        assert_eq!(
            strong_events[0].get("content").and_then(|v| v.as_str()),
            Some("writer-only canvas content"),
            "strong read must return the canvas event inserted into the writer pool"
        );

        // Probe 3: malformed consistency value must 400.
        let body = serde_json::to_vec(&serde_json::json!([{
            "kinds": [buzz_core::kind::KIND_CANVAS as u64],
            "#h": [&channel_str],
            "consistency": "weak",
        }]))
        .expect("serialize bad filter");
        let (status, _) = rt.block_on(post_query(state.clone(), &host, &pubkey_hex, &body));
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "Probe 3 FAIL — unknown consistency value must be rejected with 400"
        );

        // --- teardown --------------------------------------------------------
        rt.block_on(async {
            let admin2 = PgPool::connect(&admin_url)
                .await
                .expect("reconnect admin for teardown");
            drop_scratch(&admin2, writer_pool, &writer_name).await;
            drop_scratch(&admin2, replica_pool, &replica_name).await;
        });
    }

    // ── Statement-cancel propagation through every routed-read caller ─────────
    //
    // A replica whose `events` table is locked past its 300ms operator
    // `statement_timeout` cancels every routed read with 57014, which the
    // routed helpers now propagate instead of re-running on the writer. Every
    // COUNT arm (fast/fallback × with/without `#h`) and search hydrate must
    // then answer with the stable timeout contract on both transports:
    // HTTP 503 `query timed out`, WS CLOSED `error: query timed out`. The
    // ordinary-error controls rename `events` so reads fail with 42P01 and
    // must stay a generic 500 / raw WS error.

    struct CancelFixture {
        admin: sqlx::PgPool,
        writer: sqlx::PgPool,
        replica: sqlx::PgPool,
        /// The production search pool options on the writer, with a 300ms
        /// session `statement_timeout` they must keep (it is tighter).
        search: sqlx::PgPool,
        names: [String; 2],
        state: Arc<crate::state::AppState>,
        host: String,
        community: buzz_core::CommunityId,
        channel: String,
        root: String,
        reader: Keys,
    }

    async fn cancel_fixture() -> CancelFixture {
        cancel_fixture_with_reader_budget(None).await
    }

    /// `reader_budget` gives the state's replica pool a short acquire
    /// timeout, like production's reader pool, so a read against a replica
    /// held full sheds fast instead of waiting out sqlx's 30s default. Only a
    /// test that holds the replica full needs it.
    async fn cancel_fixture_with_reader_budget(
        reader_budget: Option<std::time::Duration>,
    ) -> CancelFixture {
        use buzz_db::channel::{ChannelType, ChannelVisibility};
        let admin_url = crate::test_support::database_url();
        let admin = sqlx::PgPool::connect(&admin_url).await.expect("admin pool");
        let base = &admin_url[..admin_url.rfind('/').expect("db path")];
        let community = uuid::Uuid::new_v4();
        let channel = uuid::Uuid::new_v4();
        let host = format!("cancel-{}.local", community.simple());
        let author = Keys::generate();
        let root = EventBuilder::new(Kind::Custom(9), "root needle")
            .tag(Tag::parse(["h", &channel.to_string()]).expect("h"))
            .sign_with_keys(&author)
            .expect("sign root");
        let mut pools = Vec::new();
        let mut names = Vec::new();
        for role in ["w", "r"] {
            let name = format!("cancel_{role}_{}", uuid::Uuid::new_v4().simple());
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .execute(&admin)
                .await
                .expect("create scratch db");
            let pool = sqlx::PgPool::connect(&format!("{base}/{name}"))
                .await
                .expect("connect scratch");
            buzz_db::migration::run_migrations(&pool)
                .await
                .expect("migrate");
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("seed community");
            let cid = buzz_core::CommunityId::from_uuid(community);
            buzz_db::channel::create_channel_with_id(
                &pool,
                cid,
                channel,
                &format!("cancel-{}", channel.simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                author.public_key().to_bytes().as_slice(),
                None,
                &[],
            )
            .await
            .expect("create channel");
            buzz_db::Db::from_pool(pool.clone())
                .insert_event(Scope::Channel(cid, channel), &root)
                .await
                .expect("insert root");
            pools.push(pool);
            names.push(name);
        }
        let [writer, setup_replica]: [sqlx::PgPool; 2] =
            pools.try_into().expect("writer and replica");
        // The replica's 300ms `statement_timeout` is the budget its reads are
        // tested against, not one for migrating and seeding it, so it is set
        // after setup and the replica is reopened: sessions read
        // database-level settings when they start.
        setup_replica.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER DATABASE {} SET statement_timeout = '300ms'",
            names[1]
        )))
        .execute(&admin)
        .await
        .expect("replica statement_timeout");
        let replica_url = format!("{base}/{}", names[1]);
        let replica = match reader_budget {
            Some(budget) => budgeted_reader(&replica_url, budget).await,
            None => sqlx::PgPool::connect(&replica_url)
                .await
                .expect("connect replica"),
        };
        let search_url = format!("{base}/{}", names[0]);
        let search = buzz_db::search::test_pool_options()
            .connect_with(
                search_url
                    .parse::<sqlx::postgres::PgConnectOptions>()
                    .expect("search url")
                    .options([("statement_timeout", "300ms")]),
            )
            .await
            .expect("search pool");

        let mut config = crate::config::Config::from_env().expect("config");
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "wss://cancel-test.local".to_string();
        config.require_auth_token = false;
        config.require_relay_membership = false;
        let mut db = buzz_db::Db::from_pools(writer.clone(), replica.clone());
        db.fence().force_open_for_tests(chrono::Utc::now());
        db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub"),
        );
        let (mut state, _audit_shutdown) = crate::state::AppState::new(
            config.clone(),
            db.clone(),
            redis_pool,
            buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(writer.clone())),
            pubsub,
            buzz_auth::AuthService::new(),
            buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(search.clone())),
            Arc::new(buzz_workflow::WorkflowEngine::new(
                db,
                buzz_workflow::WorkflowConfig::default(),
            )),
            Keys::generate(),
            buzz_media::MediaStorage::new(&config.media).expect("media storage"),
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        CancelFixture {
            admin,
            writer,
            replica,
            search,
            names: [names[0].clone(), names[1].clone()],
            state: Arc::new(state),
            host,
            community: buzz_core::CommunityId::from_uuid(community),
            channel: channel.to_string(),
            root: root.id.to_hex(),
            reader: Keys::generate(),
        }
    }

    /// A pool whose acquires give up after `budget`, with every connection
    /// already open and idle. sqlx bounds connection establishment by the
    /// same deadline as the wait for a free connection, so a pool that still
    /// had to connect would fail on any server stall longer than `budget`.
    /// The pool does not ping on acquire, but sqlx still pings a connection
    /// when it is released (`return_to_pool`) and closes it if that ping
    /// fails. So, under one 30s deadline, this fills the pool (retrying each
    /// timed-out connect), drops the connections, and waits for every one to
    /// be idle again; whenever a release closed one and the pool is short, it
    /// fills again. Afterwards an acquire waits only for a free connection,
    /// the wait the budget is meant to bound.
    async fn budgeted_reader(url: &str, budget: std::time::Duration) -> sqlx::PgPool {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(budget)
            .test_before_acquire(false)
            .connect_lazy(url)
            .expect("reader pool");
        let max = pool.options().get_max_connections();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            if pool.size() < max {
                let mut open = Vec::new();
                while open.len() < max as usize {
                    match pool.acquire().await {
                        Ok(conn) => open.push(conn),
                        Err(sqlx::Error::PoolTimedOut)
                            if tokio::time::Instant::now() < deadline => {}
                        Err(e) => panic!("open reader connection: {e}"),
                    }
                }
                drop(open);
            }
            if pool.num_idle() == max as usize {
                return pool;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "reader connections returned idle: {} of {max}",
                pool.num_idle()
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    impl CancelFixture {
        /// The four COUNT arms: fast (fully pushable) and fallback (`#t` is
        /// not pushable, `#e` still reaches SQL), each with and without `#h`.
        fn count_cases(&self) -> Vec<(&'static str, serde_json::Value)> {
            let e = [&self.root];
            let h = [&self.channel];
            vec![
                (
                    "fast #h",
                    serde_json::json!({"kinds": [9], "#h": h, "#e": e}),
                ),
                (
                    "fallback #h",
                    serde_json::json!({"kinds": [9], "#h": h, "#e": e, "#t": ["x"]}),
                ),
                ("fast no-#h", serde_json::json!({"kinds": [9], "#e": e})),
                (
                    "fallback no-#h",
                    serde_json::json!({"kinds": [9], "#e": e, "#t": ["x"]}),
                ),
            ]
        }

        fn search_filter(&self) -> serde_json::Value {
            serde_json::json!({"kinds": [9], "#h": [&self.channel], "search": "needle"})
        }

        async fn http(&self, uri: &str, filter: &serde_json::Value) -> (StatusCode, Value) {
            let body = serde_json::to_vec(&[filter]).expect("json");
            self.post(uri, body, axum::http::HeaderMap::new()).await
        }

        /// `POST /profiles/search` for `needle`, NIP-98 signed by the reader.
        async fn profile_search(&self) -> (StatusCode, Value) {
            let path = super::super::profiles::SEARCH_PATH;
            let body = serde_json::to_vec(&serde_json::json!({"query": "needle"})).expect("json");
            let url = super::nip98_expected_url(
                &self.state.config.relay_url,
                &TenantContext::resolved(self.community, self.host.clone()),
                path,
            );
            let auth = make_nip98_headers(&self.reader, &url, "POST", &body);
            self.post(path, body, auth).await
        }

        async fn post(
            &self,
            uri: &str,
            body: Vec<u8>,
            headers: axum::http::HeaderMap,
        ) -> (StatusCode, Value) {
            use axum::body::Body;
            use axum::http::{header, Request};
            use tower::ServiceExt;
            // Keep the deliberately divergent replica selected for each
            // cancellation probe, independent of earlier probes' elapsed time.
            self.state
                .db
                .fence()
                .force_open_for_tests(chrono::Utc::now());
            let mut request = Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, &self.host)
                .header("x-pubkey", self.reader.public_key().to_hex())
                .header("content-type", "application/json");
            if let Some(map) = request.headers_mut() {
                map.extend(headers);
            }
            let resp = crate::router::build_router(self.state.clone())
                .oneshot(request.body(Body::from(body)).expect("request"))
                .await
                .expect("oneshot");
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("body");
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }

        /// Drive a WS frame handler and return the first frame it sends.
        async fn ws<F, Fut>(&self, drive: F) -> String
        where
            F: FnOnce(Arc<crate::connection::ConnectionState>) -> Fut,
            Fut: std::future::Future<Output = ()>,
        {
            self.state
                .db
                .fence()
                .force_open_for_tests(chrono::Utc::now());
            let (conn, mut send_rx) = self.ws_conn();
            drive(conn).await;
            match send_rx.try_recv().expect("handler sent a frame") {
                axum::extract::ws::Message::Text(t) => t.to_string(),
                other => panic!("expected text frame, got {other:?}"),
            }
        }

        /// An authenticated reader connection and its outbound frame queue.
        fn ws_conn(
            &self,
        ) -> (
            Arc<crate::connection::ConnectionState>,
            tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
        ) {
            self.ws_conn_with_capacity(64)
        }

        /// A connection whose writer queue holds `capacity` frames.
        fn ws_conn_with_capacity(
            &self,
            capacity: usize,
        ) -> (
            Arc<crate::connection::ConnectionState>,
            tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
        ) {
            let (send_tx, send_rx) = tokio::sync::mpsc::channel(capacity);
            let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
            let cancel = tokio_util::sync::CancellationToken::new();
            let conn = Arc::new(crate::connection::ConnectionState {
                refusal_budget: Default::default(),
                conn_id: uuid::Uuid::new_v4(),
                tenant: TenantContext::resolved(self.community, self.host.clone()),
                remote_addr: "127.0.0.1:1234".parse().expect("addr"),
                auth_state: std::sync::Mutex::new(crate::connection::AuthState::Authenticated(
                    buzz_auth::AuthContext {
                        pubkey: self.reader.public_key(),
                        scopes: Vec::new(),
                        channel_ids: None,
                        auth_method: buzz_auth::AuthMethod::Nip42,
                        agent_owner_pubkey: None,
                    },
                )),
                subscriptions: Arc::new(tokio::sync::Mutex::new(Default::default())),
                send_tx,
                ctrl_tx,
                terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
                cancel: cancel.clone(),
                backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                grace_limit: 3,
                nip_fi_assertion: None,
                session_deadline: None,
                nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
                community_control: crate::state::CommunityConnectionControl::new(cancel.clone()),
            });
            (conn, send_rx)
        }

        async fn ws_count(&self, filter: &serde_json::Value) -> String {
            let filter: nostr::Filter = serde_json::from_value(filter.clone()).expect("filter");
            let state = self.state.clone();
            self.ws(|conn| {
                crate::handlers::count::handle_count("c".into(), vec![filter], conn, state)
            })
            .await
        }

        async fn ws_search(&self) -> String {
            let filter: nostr::Filter =
                serde_json::from_value(self.search_filter()).expect("filter");
            let state = self.state.clone();
            self.ws(|conn| {
                crate::handlers::req::handle_req("s".into(), vec![filter], vec![None], conn, state)
            })
            .await
        }

        async fn drop(self) {
            drop(self.state);
            self.search.close().await;
            for (pool, name) in [
                (self.writer, &self.names[0]),
                (self.replica, &self.names[1]),
            ] {
                pool.close().await;
                let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                )))
                .execute(&self.admin)
                .await;
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn routed_read_cancel_maps_to_timeout_contract_on_count_and_search() {
        let fx = cancel_fixture().await;

        // Healthy controls: every arm and search hydrate serve before the lock.
        for (arm, filter) in fx.count_cases() {
            let (status, body) = fx.http("/count", &filter).await;
            assert_eq!(status, StatusCode::OK, "healthy HTTP COUNT {arm}: {body}");
            let frame = fx.ws_count(&filter).await;
            assert!(
                frame.starts_with(r#"["COUNT""#),
                "healthy WS COUNT {arm}: {frame}"
            );
        }
        let (status, body) = fx.http("/query", &fx.search_filter()).await;
        assert_eq!(status, StatusCode::OK, "healthy HTTP search: {body}");
        assert!(
            body.to_string().contains("root needle"),
            "search hit: {body}"
        );
        let frame = fx.ws_search().await;
        assert!(frame.contains("root needle"), "healthy WS search: {frame}");

        let mut locker = fx.replica.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock replica events");

        let closed = |sub: &str| {
            format!(
                r#"["CLOSED","{sub}","{}"]"#,
                crate::handlers::req::QUERY_TIMED_OUT_CLOSED
            )
        };
        for (arm, filter) in fx.count_cases() {
            let (status, body) = fx.http("/count", &filter).await;
            assert_eq!(
                (status, body["error"].as_str()),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(super::super::QUERY_TIMED_OUT)
                ),
                "HTTP COUNT {arm}"
            );
            assert_eq!(fx.ws_count(&filter).await, closed("c"), "WS COUNT {arm}");
        }
        let (status, body) = fx.http("/query", &fx.search_filter()).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some(super::super::QUERY_TIMED_OUT)
            ),
            "HTTP search hydrate"
        );
        assert_eq!(fx.ws_search().await, closed("s"), "WS search hydrate");
        locker.rollback().await.expect("unlock");

        // Ordinary-error controls: `events` gone on both pools → 42P01 on the
        // replica, writer re-run, 42P01 again. Not a timeout.
        for pool in [&fx.writer, &fx.replica] {
            sqlx::query("ALTER TABLE events RENAME TO events_gone")
                .execute(pool)
                .await
                .expect("rename events");
        }
        let (arm, filter) = fx.count_cases().swap_remove(0);
        let (status, body) = fx.http("/count", &filter).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("internal server error")
            ),
            "HTTP COUNT {arm} ordinary error"
        );
        let frame = fx.ws_count(&filter).await;
        assert!(
            frame.starts_with(r#"["CLOSED","c","error: "#) && !frame.contains("query timed out"),
            "WS COUNT {arm} ordinary error: {frame}"
        );

        fx.drop().await;
    }

    /// A shed history read answers 503 `database unavailable` on every
    /// bridge `/query` branch that serves one: channel window, the three
    /// feeds, legacy thread replies and search hydration. A WS search whose
    /// hydration is shed closes with the retryable `error: database error`
    /// instead of an EOSE that would read as "no matches". A saturated reader
    /// (every connection checked out, none idle) rejects history reads
    /// instead of moving them to the writer, the same `PoolTimedOut` as a
    /// full history gate. Mutations: map any of these branches through
    /// `internal_error`, or let a failed WS hydration fall through to EOSE
    /// → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn shed_history_read_maps_to_503_on_every_bridge_branch() {
        let fx = cancel_fixture_with_reader_budget(Some(std::time::Duration::from_secs(1))).await;
        let h = [&fx.channel];
        let cases = [
            (
                "channel window",
                serde_json::json!({"kinds": [9], "#h": h, "top_level": true}),
            ),
            (
                "feed mentions",
                serde_json::json!({"kinds": [9], "feed_types": ["mentions"]}),
            ),
            (
                "feed needs_action",
                serde_json::json!({"kinds": [9], "feed_types": ["needs_action"]}),
            ),
            (
                "feed activity",
                serde_json::json!({"kinds": [9], "feed_types": ["activity"]}),
            ),
            (
                "thread replies",
                serde_json::json!({"kinds": [9], "#e": [&fx.root], "depth_limit": 1}),
            ),
            ("search hydrate", fx.search_filter()),
        ];
        for (branch, filter) in &cases {
            let (status, body) = fx.http("/query", filter).await;
            assert_eq!(status, StatusCode::OK, "healthy {branch}: {body}");
        }
        let frame = fx.ws_search().await;
        assert!(frame.contains("root needle"), "healthy WS search: {frame}");

        let mut held = Vec::new();
        for _ in 0..fx.replica.options().get_max_connections() {
            held.push(fx.replica.acquire().await.expect("hold reader connection"));
        }
        for (branch, filter) in &cases {
            let started = std::time::Instant::now();
            let (status, body) = fx.http("/query", filter).await;
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "shed {branch} took {:?}, not the 1s reader budget",
                started.elapsed()
            );
            assert_eq!(
                (status, body["error"].as_str()),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(super::super::DATABASE_UNAVAILABLE)
                ),
                "shed {branch}: {body}"
            );
        }
        assert_eq!(
            fx.ws_search().await,
            format!(
                r#"["CLOSED","s","{}"]"#,
                crate::handlers::req::DATABASE_ERROR_CLOSED
            ),
            "shed WS search hydration"
        );

        drop(held);
        fx.drop().await;
    }

    /// `"consistency": "strong"` filters read the writer under the per-pod
    /// strong-read cap, one permit per filter. A two-filter strong request
    /// holds both permits of a cap of two at once, so filter fan-out cannot
    /// slip past the cap. With every permit taken, a strong filter answers
    /// 503 `database unavailable` within the permit wait, even beside a
    /// routed filter, while routed reads and other writer reads still serve
    /// and an empty strong filter (`limit: 0`) is answered without a permit.
    /// A strong read whose caller goes away holds its permit until its
    /// statement ends. Mutations: count the cap once per request, call
    /// `query_events` in the `Writer` arm, release the permit with the
    /// caller's future, or admit before the empty-query check → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn strong_reads_are_capped_per_filter_and_shed_as_retryable() {
        use std::time::{Duration, Instant};
        let fx = cancel_fixture().await;
        let gate = fx.state.db.strong_read_gate().clone();
        let strong =
            serde_json::json!({"kinds": [9], "#h": [&fx.channel], "consistency": "strong"});
        let routed = serde_json::json!({"kinds": [9], "#h": [&fx.channel]});
        let empty_strong = serde_json::json!(
            {"kinds": [9], "#h": [&fx.channel], "limit": 0, "consistency": "strong"}
        );
        let mut writer_query = buzz_db::EventQuery::for_community(fx.community);
        writer_query.channel_id = Some(fx.channel.parse().expect("channel uuid"));
        writer_query.kinds = Some(vec![9]);
        let query = |filters: &[&Value]| {
            fx.post(
                "/query",
                serde_json::to_vec(filters).expect("json"),
                axum::http::HeaderMap::new(),
            )
        };

        let (status, body) = query(&[&strong, &strong]).await;
        assert_eq!(status, StatusCode::OK, "healthy strong read: {body}");
        assert!(
            body.to_string().contains("root needle"),
            "strong hit: {body}"
        );

        // Both strong filters block on a locked `events` table; the request
        // must hold both permits while they wait.
        assert_eq!(gate.set_limit(2), 2);
        let mut locker = fx.writer.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock writer events");
        let probe = async {
            let deadline = Instant::now() + Duration::from_secs(5);
            let saturated = loop {
                match gate.admit(Duration::ZERO).await {
                    None => break true,
                    Some(_) if Instant::now() >= deadline => break false,
                    Some(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            };
            locker.rollback().await.expect("unlock");
            saturated
        };
        let ((status, body), saturated) = tokio::join!(query(&[&strong, &strong]), probe);
        assert!(
            saturated,
            "one two-filter strong request must hold both permits"
        );
        assert_eq!(
            status,
            StatusCode::OK,
            "strong reads finish once unlocked: {body}"
        );

        // A strong read whose caller goes away keeps its permit until its
        // statement ends: sqlx leaves a dropped read running on the writer.
        assert_eq!(gate.set_limit(1), 1);
        let mut locker = fx.writer.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock writer events");
        let abandoned = tokio::time::timeout(
            Duration::from_millis(300),
            fx.state
                .db
                .query_events_strong("test", writer_query.scope(), &writer_query),
        )
        .await;
        assert!(abandoned.is_err(), "the strong read blocks on the lock");
        assert!(
            gate.admit(Duration::ZERO).await.is_none(),
            "an abandoned strong read holds its permit while its statement runs"
        );
        locker.rollback().await.expect("unlock");
        drop(
            gate.admit(Duration::from_secs(5))
                .await
                .expect("the permit returns once the statement ends"),
        );
        assert_eq!(gate.set_limit(gate.ceiling()), gate.ceiling());

        // Every permit taken: strong filters shed fast as retryable; routed
        // and other writer reads keep serving.
        let mut held = Vec::new();
        while let Some(permit) = gate.admit(Duration::ZERO).await {
            held.push(permit);
        }
        for filters in [&[&strong][..], &[&routed, &strong][..]] {
            let started = Instant::now();
            let (status, body) = query(filters).await;
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "shed took {:?}",
                started.elapsed()
            );
            assert_eq!(
                (status, body["error"].as_str()),
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Some(super::super::DATABASE_UNAVAILABLE)
                ),
                "capped strong read: {body}"
            );
        }
        let (status, body) = query(&[&routed]).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "routed read under a full strong cap: {body}"
        );
        let (status, body) = query(&[&routed, &empty_strong]).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "an empty strong filter needs no permit: {body}"
        );
        assert!(
            body.to_string().contains("root needle"),
            "routed rows kept: {body}"
        );
        let rows = fx
            .state
            .db
            .query_events(writer_query.scope(), &writer_query)
            .await
            .expect("other writer reads still serve under a full strong cap");
        assert_eq!(rows.len(), 1, "writer read sees the root");

        drop(held);
        let (status, body) = query(&[&strong]).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "released permits admit strong reads: {body}"
        );

        fx.drop().await;
    }

    /// The search itself (not its hydrate) cancelled by the search pool's
    /// statement timeout answers with the timeout contract on every search
    /// caller: HTTP `/query` and `/profiles/search` 503 `query timed out`, WS
    /// CLOSED `error: query timed out`. The ordinary-error control (42P01)
    /// keeps the generic 500 and the retryable `error: search failed`.
    /// Mutations: drop the 57014 check in any caller, or map every search
    /// error to the timeout → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn search_statement_timeout_maps_to_timeout_contract() {
        use crate::handlers::req::{QUERY_TIMED_OUT_CLOSED, SEARCH_FAILED_CLOSED};
        let fx = cancel_fixture().await;
        let closed = |reason: &str| format!(r#"["CLOSED","s","{reason}"]"#);

        // Healthy controls.
        let (status, body) = fx.http("/query", &fx.search_filter()).await;
        assert_eq!(status, StatusCode::OK, "healthy HTTP search: {body}");
        assert!(
            body.to_string().contains("root needle"),
            "search hit: {body}"
        );
        let (status, body) = fx.profile_search().await;
        assert_eq!(status, StatusCode::OK, "healthy profile search: {body}");
        let frame = fx.ws_search().await;
        assert!(frame.contains("root needle"), "healthy WS search: {frame}");

        // `events` locked on the search pool's database: the search waits past
        // its 300ms `statement_timeout` and is cancelled with 57014.
        let mut locker = fx.writer.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock search events");
        let timed_out = (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(super::super::QUERY_TIMED_OUT),
        );
        let (status, body) = fx.http("/query", &fx.search_filter()).await;
        assert_eq!((status, body["error"].as_str()), timed_out, "HTTP search");
        let (status, body) = fx.profile_search().await;
        assert_eq!(
            (status, body["error"].as_str()),
            timed_out,
            "HTTP profile search"
        );
        assert_eq!(
            fx.ws_search().await,
            closed(QUERY_TIMED_OUT_CLOSED),
            "WS search"
        );
        locker.rollback().await.expect("unlock");

        // Ordinary-error controls: `events` gone → 42P01. Not a timeout.
        for pool in [&fx.writer, &fx.replica] {
            sqlx::query("ALTER TABLE events RENAME TO events_gone")
                .execute(pool)
                .await
                .expect("rename events");
        }
        let failed = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Some("internal server error"),
        );
        let (status, body) = fx.http("/query", &fx.search_filter()).await;
        assert_eq!(
            (status, body["error"].as_str()),
            failed,
            "HTTP search ordinary error"
        );
        let (status, body) = fx.profile_search().await;
        assert_eq!(
            (status, body["error"].as_str()),
            failed,
            "HTTP profile search ordinary error"
        );
        assert_eq!(
            fx.ws_search().await,
            closed(SEARCH_FAILED_CLOSED),
            "WS search ordinary error"
        );

        fx.drop().await;
    }

    /// A history read that queues one event and then fails to enqueue the
    /// next logs `aborted` with the event it already queued, not zero.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn aborted_history_read_logs_events_already_queued() {
        let fx = cancel_fixture().await;
        let channel: uuid::Uuid = fx.channel.parse().expect("channel uuid");
        let author = Keys::generate();
        for text in ["second", "third"] {
            let event = EventBuilder::new(Kind::Custom(9), text)
                .tag(Tag::parse(["h", &fx.channel]).expect("h"))
                .sign_with_keys(&author)
                .expect("sign");
            for pool in [&fx.writer, &fx.replica] {
                buzz_db::Db::from_pool(pool.clone())
                    .insert_event(Scope::Channel(fx.community, channel), &event)
                    .await
                    .expect("insert event");
            }
        }
        // The queue holds one frame and nobody drains it: the first EVENT is
        // queued and the second enqueue fails, ending the read.
        let (conn, _rx) = fx.ws_conn_with_capacity(1);
        let filter: nostr::Filter =
            serde_json::from_value(serde_json::json!({"kinds": [9], "#h": [&fx.channel]}))
                .expect("filter");
        let (guard, out) = crate::access::tests::capture_scoped();
        crate::handlers::req::handle_req(
            "p".into(),
            vec![filter],
            vec![None],
            conn,
            fx.state.clone(),
        )
        .await;
        drop(guard);
        let lines = out.lines();
        let reads: Vec<_> = lines.iter().filter(|l| l["event"] == "req").collect();
        assert_eq!(reads.len(), 1, "one access line per REQ: {lines:?}");
        assert_eq!(reads[0]["outcome"], "aborted");
        assert_eq!(reads[0]["events_queued"], 1);
        fx.drop().await;
    }

    /// A search REQ reusing a live subscription's ID retires it (NIP-01
    /// replacement) before its hydrate is cancelled, so the timeout CLOSED
    /// leaves nothing registered under the ID.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn search_reusing_live_id_retires_it_before_timeout_closed() {
        use crate::handlers::req::handle_req;
        let fx = cancel_fixture().await;
        let (conn, mut rx) = fx.ws_conn();
        let frames = |rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|msg| match msg {
                    axum::extract::ws::Message::Text(t) => t.to_string(),
                    other => panic!("expected text frame, got {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let channel: uuid::Uuid = fx.channel.parse().expect("channel uuid");
        let topic = buzz_pubsub::EventTopic::Channel(channel);
        let tenant = TenantContext::resolved(fx.community, fx.host.clone());
        let live: nostr::Filter =
            serde_json::from_value(serde_json::json!({"kinds": [9], "#h": [&fx.channel]}))
                .expect("live filter");
        handle_req(
            "x".into(),
            vec![live],
            vec![None],
            conn.clone(),
            fx.state.clone(),
        )
        .await;
        assert!(
            frames(&mut rx)
                .last()
                .is_some_and(|f| f == r#"["EOSE","x"]"#),
            "live x served"
        );
        assert!(conn.subscriptions.lock().await.contains_key("x"));
        assert!(fx
            .state
            .sub_registry
            .get_filters(conn.conn_id, "x")
            .is_some());
        assert_eq!(fx.state.pubsub.topic_refcount(&tenant, topic).await, 1);

        let mut locker = fx.replica.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock replica events");
        let search: nostr::Filter =
            serde_json::from_value(fx.search_filter()).expect("search filter");
        // `before_search_query` runs after the claim and before the query, so
        // the live entry must already be gone there: the timeout CLOSED,
        // which also retires it, has not happened yet.
        let (arrived, release) = crate::nip_fi_test_hooks::search_query_hook::arm(fx.community);
        let task = tokio::spawn(handle_req(
            "x".into(),
            vec![search],
            vec![None],
            conn.clone(),
            fx.state.clone(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(10), arrived)
            .await
            .expect("search reaches its query")
            .expect("hook armed");
        assert!(
            fx.state
                .sub_registry
                .get_filters(conn.conn_id, "x")
                .is_none(),
            "accepting search must retire live fan-out"
        );
        assert_eq!(fx.state.pubsub.topic_refcount(&tenant, topic).await, 0);
        assert!(rx.is_empty(), "nothing sent before the query");
        release.notify_one();
        task.await.expect("search task");
        locker.rollback().await.expect("unlock");

        assert_eq!(
            frames(&mut rx),
            vec![format!(
                r#"["CLOSED","x","{}"]"#,
                crate::handlers::req::QUERY_TIMED_OUT_CLOSED
            )]
        );
        assert!(conn.subscriptions.lock().await.is_empty(), "conn map");
        assert!(
            fx.state
                .sub_registry
                .get_filters(conn.conn_id, "x")
                .is_none(),
            "fan-out registration must be retired"
        );
        assert_eq!(fx.state.pubsub.topic_refcount(&tenant, topic).await, 0);

        drop(conn);
        fx.drop().await;
    }

    /// A failed history read ends the REQ with CLOSED, never EOSE: EOSE would
    /// tell a resuming client it holds every stored event, so its next REQ would
    /// skip the history that failed. A statement timeout keeps its terminal
    /// `query timed out` reason; any other DB error gets the retryable
    /// `database error`. Either CLOSED retires the subscription, and once the DB
    /// recovers a reconnect with the same REQ replays the missed event.
    /// Mutations: send EOSE on the non-timeout error again, or map every error
    /// to `database error` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn failed_history_read_closes_and_reconnect_replays_the_history() {
        use crate::handlers::req::handle_req;
        let fx = cancel_fixture().await;
        let frames = |rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|msg| match msg {
                    axum::extract::ws::Message::Text(t) => t.to_string(),
                    other => panic!("expected text frame, got {other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let req = || -> nostr::Filter {
            serde_json::from_value(serde_json::json!({"kinds": [9], "#h": [&fx.channel]}))
                .expect("history filter")
        };
        let channel: uuid::Uuid = fx.channel.parse().expect("channel uuid");
        let topic = buzz_pubsub::EventTopic::Channel(channel);
        let tenant = TenantContext::resolved(fx.community, fx.host.clone());
        let fails_and_retires = |sub: &'static str, reason: &'static str, logged: &'static str| {
            let state = fx.state.clone();
            let (conn, mut rx) = fx.ws_conn();
            let tenant = tenant.clone();
            let channel = fx.channel.clone();
            async move {
                let (_guard, out) = crate::access::tests::capture_scoped();
                handle_req(
                    sub.into(),
                    vec![req()],
                    vec![None],
                    conn.clone(),
                    state.clone(),
                )
                .await;
                // The read line is a WARN error that keeps its filter summary.
                let lines = out.lines();
                let line = lines
                    .iter()
                    .find(|l| l["event"] == "req")
                    .unwrap_or_else(|| panic!("no req line: {lines:?}"));
                assert_eq!(line["level"], "WARN", "{line}");
                assert_eq!(line["outcome"], "error", "{line}");
                assert_eq!(line["reason"], logged, "{line}");
                assert_eq!(line["kinds"], "9", "{line}");
                assert_eq!(line["channel_ids"], channel, "{line}");
                assert_eq!(
                    frames(&mut rx),
                    vec![format!(r#"["CLOSED","{sub}","{reason}"]"#)],
                    "a failed history read must CLOSE with {reason:?}, not EOSE"
                );
                assert!(conn.subscriptions.lock().await.is_empty(), "conn map");
                assert!(
                    state.sub_registry.get_filters(conn.conn_id, sub).is_none(),
                    "CLOSED must retire the fan-out registration"
                );
                assert_eq!(state.pubsub.topic_refcount(&tenant, topic).await, 0);
            }
        };

        // A replica lock outlasting its 300ms `statement_timeout`: the read is
        // cancelled with 57014, which keeps the terminal timeout reason.
        let mut locker = fx.replica.begin().await.expect("begin locker");
        sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locker)
            .await
            .expect("lock replica events");
        fails_and_retires(
            "t",
            crate::handlers::req::QUERY_TIMED_OUT_CLOSED,
            "query_timed_out",
        )
        .await;
        locker.rollback().await.expect("unlock");

        // `events` gone on both pools: the history read fails with 42P01 on the
        // replica and again on the writer re-run. Not a statement timeout.
        let rename = |from: &'static str, to: &'static str| {
            let pools = [fx.writer.clone(), fx.replica.clone()];
            async move {
                for pool in pools {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "ALTER TABLE {from} RENAME TO {to}"
                    )))
                    .execute(&pool)
                    .await
                    .expect("rename events");
                }
            }
        };
        rename("events", "events_gone").await;
        fails_and_retires(
            "h",
            crate::handlers::req::DATABASE_ERROR_CLOSED,
            "database_error",
        )
        .await;

        // The DB recovers and the client reconnects with the same REQ.
        rename("events_gone", "events").await;
        let (conn, mut rx) = fx.ws_conn();
        handle_req(
            "h".into(),
            vec![req()],
            vec![None],
            conn.clone(),
            fx.state.clone(),
        )
        .await;
        let replay = frames(&mut rx);
        assert_eq!(replay.len(), 2, "event then EOSE: {replay:?}");
        assert!(
            replay[0].starts_with(r#"["EVENT","h","#) && replay[0].contains(&fx.root),
            "the reconnect must replay the missed event: {replay:?}"
        );
        assert_eq!(replay[1], r#"["EOSE","h"]"#);

        drop(conn);
        fx.drop().await;
    }

    /// HTTP agents reach `materialize_nip_oa_owner` on every request. Once the
    /// owner link is confirmed in `observer_owner_cache` the call writes
    /// nothing: the link is set once and never cleared.
    /// Mutation: drop the cache short-circuit → the agent row is recreated → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn known_owner_link_skips_materialize_writes() {
        let state = bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("owner-link-{}.local", uuid::Uuid::new_v4());
        state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap();
        let tenant = crate::tenant::bind_community(&state.db, &host)
            .await
            .unwrap();
        let (owner, agent_key) = (Keys::generate().public_key(), Keys::generate().public_key());
        let materialize = || {
            super::super::relay_members::materialize_nip_oa_owner(
                &state, &tenant, &agent_key, &owner,
            )
        };
        let agent_rows = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM users WHERE community_id = $1 AND pubkey = $2",
            )
            .bind(tenant.community().as_uuid())
            .bind(agent_key.to_bytes().as_slice())
            .fetch_one(state.db.pool())
            .await
            .unwrap()
        };

        assert!(materialize().await, "first call records the link");
        assert_eq!(agent_rows().await, 1);

        // Remove the row behind the cache's back: a call that still wrote
        // would recreate it.
        sqlx::query("DELETE FROM users WHERE community_id = $1 AND pubkey = $2")
            .bind(tenant.community().as_uuid())
            .bind(agent_key.to_bytes().as_slice())
            .execute(state.db.pool())
            .await
            .unwrap();
        assert!(materialize().await, "a known link is still confirmed");
        assert_eq!(agent_rows().await, 0, "a known link writes nothing");
    }

    /// On a closed relay with NIP-OA admission off, an ownerless member agent's
    /// `POST /events` with a NIP-OA tag records its owner; removing the owner
    /// then removes the agent, and its next request is refused. A tag naming
    /// another owner than the stored one cannot be recorded, so that request
    /// is refused and its event is not stored.
    /// Mutation: drop the recording step from the shared HTTP admission →
    /// the owner stays unrecorded → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn closed_relay_http_records_owner_and_refuses_on_link_failure() {
        let mut state = bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        {
            let config = Arc::make_mut(&mut Arc::get_mut(&mut state).expect("unique").config);
            config.require_relay_membership = true;
            config.allow_nip_oa_auth = false;
        }
        let tenant = fresh_tenant("http-owner-record.test");
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(tenant.community().as_uuid())
            .bind(format!(
                "http-owner-{}.example",
                tenant.community().as_uuid().simple()
            ))
            .execute(state.db.pool())
            .await
            .expect("insert community");
        let (owner, agent, other_owner, conflicted) = (
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
            Keys::generate(),
        );
        for keys in [&owner, &agent, &conflicted] {
            buzz_db::relay_members::add_relay_member(
                state.db.pool(),
                tenant.community(),
                &keys.public_key().to_hex(),
                "member",
                None,
                &Keys::generate(),
            )
            .await
            .map(|write| write.outcome)
            .expect("add member");
        }
        let submit = |keys: &Keys, tag_owner: &Keys| {
            let state = state.clone();
            let tenant = tenant.clone();
            let (keys, tag_owner) = (keys.clone(), tag_owner.clone());
            async move {
                let tag = buzz_sdk::nip_oa::compute_auth_tag(&tag_owner, &keys.public_key(), "")
                    .expect("sign NIP-OA credential");
                let mut headers = HeaderMap::new();
                headers.insert("x-auth-tag", tag.parse().expect("header value"));
                let event = EventBuilder::new(Kind::TextNote, "owner-record")
                    .sign_with_keys(&keys)
                    .expect("sign event");
                let outcome = submit_event_authed(
                    &state,
                    &tenant,
                    &headers,
                    serde_json::to_vec(&event).expect("event json").as_slice(),
                    &mut ProvenCaller {
                        pubkey: keys.public_key(),
                        event_id_bytes: fresh_nip98_event_id_bytes(),
                        signed_at: Some(nostr::Timestamp::now().as_secs()),
                        token_owner: None,
                        issuer: None,
                        deferred_nip_fi_inputs: None,
                        slot: AccessSlot::default(),
                        admitted_agent: None,
                        authority_only: false,
                    },
                    None,
                )
                .await;
                matches!(outcome, SubmitOutcome::Ok { accepted: true, .. })
            }
        };
        let owns = |agent: &Keys, owner: &Keys| {
            let (state, community) = (state.clone(), tenant.community());
            let (agent, owner) = (agent.public_key(), owner.public_key());
            async move {
                state
                    .db
                    .is_agent_owner(Scope::Home(community), agent.as_bytes(), owner.as_bytes())
                    .await
                    .expect("owner lookup")
            }
        };

        assert!(submit(&agent, &owner).await, "the member agent is admitted");
        assert!(owns(&agent, &owner).await, "its owner is recorded");
        buzz_db::relay_members::remove_relay_member(
            state.db.pool(),
            tenant.community(),
            &owner.public_key().to_hex(),
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("remove owner");
        assert!(
            !submit(&agent, &owner).await,
            "the agent is refused after removal"
        );

        for keys in [&conflicted, &other_owner] {
            state
                .db
                .ensure_user(
                    Scope::Home(tenant.community()),
                    keys.public_key().as_bytes(),
                )
                .await
                .expect("ensure user");
        }
        assert!(state
            .db
            .set_agent_owner(
                Scope::Home(tenant.community()),
                conflicted.public_key().as_bytes(),
                other_owner.public_key().as_bytes(),
            )
            .await
            .expect("seed other owner"));
        assert!(
            !submit(&conflicted, &owner).await,
            "a different stored owner refuses the request"
        );
    }

    /// An agent socket admitted with no owner, then linked to its owner by a
    /// later `POST /events` carrying NIP-OA, closes when the owner is banned
    /// or removed even though the owner-to-agent lookup fails: recording the
    /// owner made the ownerless sockets reconnect. The same agent's socket in
    /// another community stays up.
    /// Mutation: drop `disconnect_unowned_agent_clusterwide` from
    /// `materialize_nip_oa_owner` → the agent's sockets stay open → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn late_owner_link_closes_ownerless_agent_sockets_on_owner_revoke() {
        use crate::state::CommunityConnectionControl;
        use sqlx::postgres::PgConnectOptions;
        use tokio_util::sync::CancellationToken;

        for action in ["ban", "removal"] {
            let mut state = bridge_handler_test_state()
                .await
                .expect("local Postgres and Redis");
            // A schema whose `users` table can be taken away after the link,
            // so only the owner-to-agent lookup fails at revoke time. It
            // carries `communities` so writes pass community write admission,
            // and `events` and `event_mentions` for the member list each
            // membership change writes and the superseded list it deletes.
            let db_url = crate::test_support::database_url();
            let schema = format!("late_owner_{}", uuid::Uuid::new_v4().simple());
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE SCHEMA {schema}; \
                 CREATE TABLE {schema}.users (LIKE public.users INCLUDING ALL); \
                 CREATE TABLE {schema}.community_bans (LIKE public.community_bans INCLUDING ALL); \
                 CREATE TABLE {schema}.relay_invites (LIKE public.relay_invites INCLUDING ALL); \
                 CREATE TABLE {schema}.relay_members (LIKE public.relay_members INCLUDING ALL); \
                 CREATE TABLE {schema}.join_policy_acceptances \
                     (LIKE public.join_policy_acceptances INCLUDING ALL); \
                 CREATE TABLE {schema}.communities (LIKE public.communities INCLUDING ALL); \
                 CREATE TABLE {schema}.events (LIKE public.events INCLUDING ALL); \
                 CREATE TABLE {schema}.event_mentions (LIKE public.event_mentions INCLUDING ALL); \
                 CREATE TABLE {schema}.scheduled_sends (LIKE public.scheduled_sends INCLUDING ALL);"
            )))
            .execute(state.db.pool())
            .await
            .expect("create schema");
            let admin = state.db.pool().clone();
            let pool = sqlx::PgPool::connect_with(
                db_url
                    .parse::<PgConnectOptions>()
                    .expect("database url")
                    .options([("search_path", schema.as_str())]),
            )
            .await
            .expect("schema pool");
            Arc::get_mut(&mut state).expect("unique state").db = buzz_db::Db::from_pool(pool);

            let tenant = fresh_tenant("late-owner.test");
            let other = fresh_tenant("late-owner-other.test");
            // Both tenants pass community write admission in the schema.
            for community in [&tenant, &other] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {schema}.communities (id, host) VALUES ($1, $2)"
                )))
                .bind(community.community().as_uuid())
                .bind(community.host())
                .execute(&admin)
                .await
                .expect("seed admitted community");
            }
            let (owner, agent) = (Keys::generate(), Keys::generate());
            let agent_bytes = agent.public_key().to_bytes();

            // The agent's ownerless main and audio sockets, plus its socket in
            // another community.
            let root = CancellationToken::new();
            let root_id = uuid::Uuid::new_v4();
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let (ctrl, _ctrl_rx) = tokio::sync::mpsc::channel(4);
            let (terminal, _terminal_rx) = tokio::sync::mpsc::channel(1);
            state.conn_manager.register(
                root_id,
                tx,
                ctrl,
                terminal,
                None,
                root.clone(),
                tenant.community(),
                Arc::new(std::sync::atomic::AtomicU8::new(0)),
                Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
                3,
                crate::state::CommunityConnectionControl::new(root.clone()),
            );
            state
                .conn_manager
                .set_authenticated_pubkey(root_id, agent_bytes.to_vec());
            let bound = |community| {
                let control = CommunityConnectionControl::new(CancellationToken::new());
                control.bind_pubkey(agent_bytes);
                let guard = state.community_connections.register(
                    uuid::Uuid::new_v4(),
                    community,
                    control.clone(),
                );
                (control, guard)
            };
            let (audio, _g1) = bound(tenant.community());
            let (elsewhere, _g2) = bound(other.community());

            // The real HTTP submit path records the owner from `x-auth-tag`.
            let auth_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "")
                .expect("sign NIP-OA credential");
            let mut headers = HeaderMap::new();
            headers.insert("x-auth-tag", auth_tag.parse().expect("header value"));
            let event = EventBuilder::new(Kind::TextNote, "linked")
                .sign_with_keys(&agent)
                .expect("sign event");
            let _ = submit_event_authed(
                &state,
                &tenant,
                &headers,
                serde_json::to_vec(&event).expect("event json").as_slice(),
                &mut ProvenCaller {
                    pubkey: agent.public_key(),
                    event_id_bytes: fresh_nip98_event_id_bytes(),
                    signed_at: Some(nostr::Timestamp::now().as_secs()),
                    token_owner: None,
                    issuer: None,
                    deferred_nip_fi_inputs: None,
                    slot: AccessSlot::default(),
                    admitted_agent: None,
                    authority_only: false,
                },
                None,
            )
            .await;
            assert!(
                state
                    .db
                    .is_agent_owner(
                        Scope::Home(tenant.community()),
                        agent.public_key().as_bytes(),
                        owner.public_key().as_bytes(),
                    )
                    .await
                    .expect("owner lookup"),
                "{action}: the HTTP request recorded the owner"
            );

            let owner_hex = owner.public_key().to_hex();
            match action {
                "ban" => state
                    .db
                    .ban_community_member(
                        Scope::Home(tenant.community()),
                        owner.public_key().as_bytes(),
                        &[9u8; 32],
                        None,
                        None,
                    )
                    .await
                    .map(|_| ())
                    .expect("ban commits"),
                _ => {
                    buzz_db::relay_members::add_relay_member(
                        state.db.pool(),
                        tenant.community(),
                        &owner_hex,
                        "member",
                        None,
                        &nostr::Keys::generate(),
                    )
                    .await
                    .map(|write| write.outcome)
                    .expect("seed member");
                    state
                        .db
                        .remove_relay_member(
                            Scope::Home(tenant.community()),
                            &owner_hex,
                            &nostr::Keys::generate(),
                        )
                        .await
                        .map(|write| write.outcome)
                        .map(|_| ())
                        .expect("removal commits");
                }
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE {schema}.users RENAME TO users_unavailable"
            )))
            .execute(&admin)
            .await
            .expect("break the owner-to-agent lookup");
            let revoked = state
                .revoke_live_access(
                    &tenant,
                    owner.public_key().as_bytes(),
                    "owner-revoke",
                    "blocked: you are banned from this community",
                )
                .await;
            assert!(revoked.is_err(), "{action}: the failed lookup is reported");
            assert!(
                root.is_cancelled(),
                "{action}: the agent's main socket closes"
            );
            assert!(
                audio.cancellation_token().is_cancelled(),
                "{action}: the agent's audio socket closes"
            );
            assert!(
                !elsewhere.cancellation_token().is_cancelled(),
                "{action}: the agent's socket in another community stays"
            );
            let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&admin)
                .await;
        }
    }

    /// Two members' identical profile lookups on `POST /query` take the rows
    /// of one in-flight read instead of each reading the database.
    /// Mutation: read straight from the database in phase 2 → each lookup
    /// finds no stored profile → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn identical_profile_lookups_share_one_in_flight_read() {
        let state = bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let tenant = fresh_tenant("shared-lookup.test");
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(tenant.community().as_uuid())
            .bind(format!(
                "shared-lookup-{}.example",
                tenant.community().as_uuid().simple()
            ))
            .execute(state.db.pool())
            .await
            .expect("insert community");
        let joiner = Keys::generate();
        let profile = EventBuilder::new(Kind::Metadata, r#"{"name":"joiner"}"#)
            .sign_with_keys(&joiner)
            .expect("sign profile");
        let raw = serde_json::json!([{ "kinds": [0], "authors": [joiner.public_key().to_hex()] }]);
        let filter: nostr::Filter = serde_json::from_value(raw[0].clone()).expect("filter");
        let mut query = crate::handlers::req::build_event_query_from_filter(
            &filter,
            &[0; 32],
            None,
            &state,
            tenant.community(),
        )
        .await;
        crate::handlers::req::apply_channel_scope_to_query(&mut query, &filter, None, &[]);
        let key = crate::shared_lookups::lookup_key(&query).expect("a shareable lookup");

        // Stand in for a read already in flight; the profile is never stored.
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let leader = {
            let (state, profile) = (state.clone(), profile.clone());
            tokio::spawn(async move {
                state
                    .shared_lookups
                    .read(key, || async move {
                        released.await.ok();
                        Ok(vec![buzz_core::StoredEvent::new(profile, None)])
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        let body = serde_json::to_vec(&raw).expect("body");
        let lookups: Vec<_> = (0..2)
            .map(|_| {
                let (state, tenant, body) = (state.clone(), tenant.clone(), body.clone());
                tokio::spawn(async move {
                    let caller = ProvenCaller {
                        pubkey: Keys::generate().public_key(),
                        event_id_bytes: fresh_nip98_event_id_bytes(),
                        signed_at: None,
                        token_owner: None,
                        issuer: None,
                        slot: AccessSlot::default(),
                        deferred_nip_fi_inputs: None,
                        admitted_agent: None,
                        authority_only: false,
                    };
                    query_member_events(&state, &tenant, &body, &caller)
                        .await
                        .map(|Json(events)| events)
                        .map_err(|(status, _)| status)
                })
            })
            .collect();
        // Waiters hold for the pool acquire timeout plus 1 s, far past this.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        release.send(()).expect("leader waits");
        leader.await.expect("join").expect("leader rows");
        for lookup in lookups {
            let events = lookup.await.expect("join").expect("lookup succeeds");
            let ids: Vec<_> = events
                .as_array()
                .expect("event array")
                .iter()
                .filter_map(|event| event["id"].as_str())
                .collect();
            assert_eq!(ids, [profile.id.to_hex()], "{events}");
        }
    }
}
