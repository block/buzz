//! NIP-FI HTTP ingress enforcement.
//!
//! Every protected HTTP surface in enforce mode MUST call
//! [`admit_nip_fi_http`] (or its state-convenience wrapper
//! [`admit_nip_fi_http_on_state`]) which is the single authority for the
//! complete NIP-FI admission decision for one HTTP request:
//!
//! 1. Run the caller's NIP-98 extraction closure → `proven_pubkey`.
//! 2. Extract the `Nostr-Federated-Identity: Bearer <JWS>` assertion.
//! 3. Verify it offline against the configured issuer JWKS.
//! 4. Confirm the assertion's `nostr_pubkey` equals `proven_pubkey`. [FI-INV-05]
//! 5. Check the deny map for the proven pubkey. [FI-INV-14]
//!
//! HTTP is sessionless: every request re-verifies.  There is no lifetime-
//! partition concept — the session-bounds section of NIP-FI.md is WS-only.
//!
//! ## Structural authority
//!
//! [`NipFiAdmission`] has a private constructor.  The only way to produce
//! one is via [`admit_nip_fi_http`].  This does not force a handler to call
//! it.  In Enforce, a handler that skips the call and does its own NIP-98 is
//! still subject to the router's assertion guard, but a request with a valid
//! assertion passes without key pairing or a deny-map check.  (Off skips the
//! guard entirely; DenyProtected denies without verifying.)
//!
//! ## Carrier / precedence
//!
//! Per NIP-FI.md §Client-attached transport:
//! - Assertion: `Nostr-Federated-Identity: Bearer <compact-JWS>` (extracted
//!   and verified by [`crate::nip_fi_core`]).
//! - Nostr proof: `Authorization: Nostr <base64-event>` (NIP-98, owned by
//!   the NIP-98 closure passed to `admit_nip_fi_http`).
//! - `Authorization` is RESERVED for NIP-98; the assertion MUST NOT appear
//!   there.  Mixing the two fields is an `EvidenceRejected` (403) denial.
//!
//! ## Deny map
//!
//! HTTP admission reads the relay's single shared [`buzz_auth::NipFiDenyMap`]
//! (`AppState::nip_fi_deny_map`) — the same `Arc` the admin disconnect endpoint
//! writes and WebSocket admission reads — so one deny is enforced on every
//! ingress.
//!
//! ## Off-mode regression
//!
//! When `NipFiMode::Off`, `admit_nip_fi_http` still calls the NIP-98 closure
//! (preserving whatever auth the surface required before NIP-FI), then returns
//! `Ok(NipFiAdmission { assertion: None, ... })` immediately without the
//! assertion/pairing/deny steps.  Pre-NIP-FI behavior is fully preserved for
//! OSS deployments.
//!
//! [FI-TRACE-DENIAL-ORACLE]: exact HTTP response bytes are fixed in NIP-FI.md.
//! [FI-TRACE-TRANSPORT-CLOSED]: assertion transport is exactly one header.
//! [FI-TRACE-AUTHORITY-UNIFORM]: all protected surfaces call this function.

use axum::{
    body::Body,
    http::{HeaderMap, Response},
};
use buzz_auth::{DenialClass, NipFiMode, VerifiedAssertion, VerifyAssertion};
use chrono::{DateTime, Utc};
use nostr::PublicKey;
use std::fmt;

use crate::access::{AccessSlot, AuthMethod, AuthResult};
use crate::conformance::nip_fi::AdmitTrace;
use crate::nip_fi_core::ResolvedCommunity;
use crate::nip_fi_core::{
    asserted_key_matches, assertion_denied, evaluate_attached_assertion, http_denial, Communities,
};

/// One resolution of the request `Host`, shared by every step of a request.
pub(crate) type Resolution = Result<ResolvedCommunity, DenialClass>;

tokio::task_local! {
    /// The community the router guard resolved for this request.
    static GUARD_COMMUNITY: Resolution;
}

/// Run `next` with the guard's resolution, so the handler's admission and
/// every shadow record reuse it instead of resolving the Host again.
pub(crate) async fn with_resolved_community<F: std::future::Future>(
    community: Resolution,
    next: F,
) -> F::Output {
    GUARD_COMMUNITY.scope(community, next).await
}

tokio::task_local! {
    /// Enforce: the one verdict of the guarded request in flight.
    static ENFORCE_VERDICT: RequestVerdict;
}

/// An enforced HTTP request's single NIP-FI verdict. An agent token's
/// admission ends at its owner step, which may run in several rechecks (or
/// none, on an early exit or Git success): the first owner-decided refusal
/// is the verdict, else the request was admitted. Recorded once, when the
/// request ends.
#[derive(Default)]
struct RequestVerdict(std::sync::Mutex<Option<AgentVerdict>>);

struct AgentVerdict {
    trace: Option<AdmitTrace>,
    community: metrics::SharedString,
    pubkey: PublicKey,
    refusal: Option<(DenialClass, &'static str)>,
    pending_owner_check: Option<&'static str>,
}

/// Run an enforced, guarded request inside its verdict.
pub(crate) async fn with_enforce_verdict<F: std::future::Future>(next: F) -> F::Output {
    ENFORCE_VERDICT.scope(RequestVerdict::default(), next).await
}

/// Defer an admitted agent token's verdict to the end of its request.
/// `false` outside a guarded request: the caller records the admit now.
fn defer_agent_verdict(
    community: &metrics::SharedString,
    pubkey: PublicKey,
    trace: &mut Option<AdmitTrace>,
) -> bool {
    ENFORCE_VERDICT
        .try_with(|verdict| {
            *verdict.lock() = Some(AgentVerdict {
                trace: trace.take(),
                community: community.clone(),
                pubkey,
                refusal: None,
                pending_owner_check: None,
            });
        })
        .is_ok()
}

/// A preview can be cancelled before its owner check returns a result.
/// Keep the in-flight reason on the verdict itself, which outlives the
/// request deadline scope. A completed check leaves no provisional denial.
pub(crate) fn pending_owner_check(reason: Option<&'static str>) {
    if buzz_db::has_request_deadline() {
        let _ = ENFORCE_VERDICT.try_with(|verdict| {
            if let Some(agent) = verdict.lock().as_mut() {
                agent.pending_owner_check = reason;
            }
        });
    }
}

/// An owner-decided refusal of the request's agent token, with shadow's
/// `owner` reason. Only the first refusal of a request is its verdict; a
/// request with no deferred agent verdict records nothing.
pub(crate) fn owner_refused(class: DenialClass, reason: &'static str) {
    let _ = ENFORCE_VERDICT.try_with(|verdict| {
        if let Some(agent) = verdict.lock().as_mut() {
            agent.refusal.get_or_insert((class, reason));
        }
    });
}

impl RequestVerdict {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<AgentVerdict>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for RequestVerdict {
    fn drop(&mut self) {
        let Some(agent) = self.lock().take() else {
            return;
        };
        let cancelled = agent
            .pending_owner_check
            .map(|reason| (DenialClass::AuthorizationUnavailable, reason));
        match agent.refusal.or(cancelled) {
            Some((class, reason)) => crate::nip_fi_shadow::record_denial(
                "http",
                agent.community,
                WouldDeny::new(Stage::Owner, class, reason).by(Some(agent.pubkey)),
            ),
            None => {
                if let Some(trace) = agent.trace {
                    trace.admit();
                }
                crate::nip_fi_shadow::record_admit("http", &agent.community);
            }
        }
    }
}

/// Enforce step 1 for one HTTP admission: the guard's resolution when the
/// request passed through the guard, else one resolution (guard-exempt routes).
pub(crate) async fn resolve_for_admission(
    communities: Communities<'_>,
    headers: &HeaderMap,
) -> Resolution {
    match GUARD_COMMUNITY.try_with(Resolution::clone) {
        Ok(community) => community,
        Err(_) => communities.resolve(headers).await,
    }
}
use crate::nip_fi_shadow::{Stage, WouldDeny};

// ── Deny-map seam ─────────────────────────────────────────────────────────────

/// Narrow interface consumed by HTTP enforcement.  Production implements it
/// for the shared [`buzz_auth::NipFiDenyMap`]; tests may substitute fixtures.
///
/// `(issuer, pubkey, now)` are required because the deny set is issuer-
/// scoped per `NIP-FI.md:624-627`.  Passing only pubkey would collide
/// across issuers — a deny for `(iss-A, k)` must not block `(iss-B, k)`.
///
/// Sealed: only implementations in this crate are accepted.
pub(crate) trait HttpDenyMap: sealed::Sealed {
    /// Returns `true` when an entry for `(issuer, pubkey)` active at `now`
    /// (`now < until`) covers an assertion whose verified signed `iat` is
    /// `issued_at`.  Implementations fail closed: a poisoned or unavailable
    /// backing store returns `true` (deny).
    fn is_denied(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> bool;

    /// The verdict for `(issuer, pubkey)` and `issued_at` from one read, so a
    /// refusal keeps its cause: unavailable while the deny set is restoring,
    /// else denied or allowed.
    fn deny_status(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> buzz_auth::DenyStatus {
        if self.is_denied(issuer, pubkey, issued_at, now) {
            buzz_auth::DenyStatus::Denied
        } else {
            buzz_auth::DenyStatus::Allowed
        }
    }
}

pub(crate) mod sealed {
    pub(crate) trait Sealed {}
}

impl sealed::Sealed for buzz_auth::NipFiDenyMap {}
impl HttpDenyMap for buzz_auth::NipFiDenyMap {
    /// Delegates to [`buzz_auth::NipFiDenyMap::denies`], which is issuer-
    /// scoped and returns `true` on a poisoned shard.
    fn is_denied(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> bool {
        self.denies(issuer, pubkey, issued_at, now)
    }

    fn deny_status(
        &self,
        issuer: &str,
        pubkey: &PublicKey,
        issued_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> buzz_auth::DenyStatus {
        buzz_auth::NipFiDenyMap::deny_status(self, issuer, pubkey, issued_at, now)
    }
}

/// The deny map for a relay that has no `nip_fi_deny_map`.
///
/// A serving `Enforce` relay always has the map: validated config requires a
/// command-capable issuer for every enforce issuer, and startup installs the
/// map (with the command verifier) before the router is built, aborting on
/// failure.  `Off` bypasses the map and `DenyProtected` rejects before it is
/// consulted, so `None` is reached only in `Off`, before install, or in
/// hand-built test states.  Deny entries are written solely into that map, by
/// the admin disconnect endpoint and the cross-pod consumer; startup installs
/// the map and the command verifier together, so no writer exists without it.
/// No entry can exist, and admitting is exact, not fail-open.
struct NoDenyMapConfigured;
impl sealed::Sealed for NoDenyMapConfigured {}
impl HttpDenyMap for NoDenyMapConfigured {
    fn is_denied(&self, _: &str, _: &PublicKey, _: DateTime<Utc>, _: DateTime<Utc>) -> bool {
        false
    }
}

// ── Admission type ────────────────────────────────────────────────────────────

/// Opaque NIP-98 proof produced by a NIP-98 extraction closure.
///
/// The `pubkey` field is private to this module.  Code that calls
/// `bridge::make_nip98_closure_for_admission`—or any other closure that yields
/// this type—cannot read the proven key directly; it must pass the closure to
/// [`admit_nip_fi_http`], which opens the proof internally and returns the key
/// only through the private-constructor `NipFiAdmission`.
///
/// ## Falsifier
///
/// Invoking the closure directly (`make_nip98_closure_for_admission(...)()`)
/// returns `Ok(Nip98Proof { .. })`.  Without the private `pubkey` accessor,
/// the call site cannot project the key — any attempt to destructure or call
/// `.pubkey` fails to compile.
///
/// `X` is caller-supplied side-data (e.g. replay-detection fields).
pub(crate) struct Nip98Proof<X = ()> {
    /// Private: only `admit_nip_fi_http` may read this field.
    pubkey: PublicKey,
    /// Side-data threaded through from the extraction closure.
    pub(crate) extra: X,
    /// Git also accepts delegation on the signed NIP-98 event.
    pub(crate) event_has_auth_tag: bool,
    /// False for a dev-mode `X-Pubkey` identity, which is never an enforce proof.
    signed: bool,
}

impl<X> Nip98Proof<X> {
    /// Construct a proof.  `pub(crate)` so that both bridge-internal closures
    /// and the media/git surfaces (which already hold a proven pubkey from a
    /// prior extractor) can build the token without leaking the key.
    pub(crate) fn new(pubkey: PublicKey, extra: X) -> Self {
        Self {
            pubkey,
            extra,
            signed: true,
            event_has_auth_tag: false,
        }
    }

    /// A dev-mode `X-Pubkey` identity: admitted where legacy allows it.
    pub(crate) fn unsigned(pubkey: PublicKey, extra: X) -> Self {
        Self {
            signed: false,
            ..Self::new(pubkey, extra)
        }
    }
}

/// Proof that the mode-appropriate NIP-FI admission path completed for one
/// HTTP request.
///
/// Construction is private to [`admit_nip_fi_http`].  **No other code path
/// produces this type.**  A value means the path for the configured mode ran:
///
///   Off:     NIP-98 extraction → admit (`assertion: None`, no pairing)
///   Enforce: NIP-98 extraction → assertion extraction → verify → pair →
///            deny-map → admit
///
/// DenyProtected never produces one.  Key pairing is guaranteed only in
/// Enforce.
///
/// `X` is caller-supplied side-data returned by the NIP-98 extraction closure
/// (e.g. replay-detection fields).  Use `()` when no side-data is needed.
///
/// [FI-TRACE-AUTHORITY-UNIFORM] Every protected HTTP surface produces this
/// type via `admit_nip_fi_http`; there is no other source.
#[must_use]
pub(crate) struct NipFiAdmission<X = ()> {
    /// The pubkey proven by NIP-98 (and, in Enforce, confirmed by assertion
    /// pairing).
    ///
    /// Private: obtain via [`NipFiAdmission::proven_pubkey`].
    /// Only set from within [`admit_nip_fi_http`].
    proven_pubkey: PublicKey,
    /// The verified federation assertion (Some in Enforce mode, None in Off).
    assertion: Option<VerifiedAssertion>,
    /// Local monotonic instant captured no later than the deny-set check.
    admitted_at_mono: Option<std::time::Instant>,
    /// Frozen calibrated storage-clock timestamp projected at admission, if fresh.
    admitted_at_storage: Option<(i64, i32)>,
    /// Caller-supplied side-data from the NIP-98 extraction closure.
    extra: X,
    /// False for a dev-mode `X-Pubkey` identity, which nothing signed.
    signed: bool,
}

/// Membership must retain the grant through the first durable owner link.
/// Only an admitted request can supply this proof in production.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TokenOwner {
    pub(crate) key: PublicKey,
    pub(crate) grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
}

impl<X> fmt::Debug for NipFiAdmission<X> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NipFiAdmission")
            .field("proven_pubkey", &self.proven_pubkey)
            .field("assertion", &self.assertion)
            .finish_non_exhaustive()
    }
}

/// Verified NIP-FI assertion and admission timestamps moved out of
/// [`NipFiAdmission`] without cloning so callers can construct
/// [`crate::handlers::ingest::DeferredNipFi`] lazily only for `kind:30360`.
pub(crate) struct DeferredNipFiInputs {
    pub(crate) assertion: VerifiedAssertion,
    pub(crate) admitted_at_mono: Option<std::time::Instant>,
    pub(crate) admitted_at_storage: Option<(i64, i32)>,
}

impl<X> NipFiAdmission<X> {
    /// The pubkey proven by NIP-98 (and, in Enforce, by assertion pairing).
    ///
    /// This is the only way to obtain an authoritative pubkey for downstream
    /// authorization checks.  It is equal to the NIP-98 `pubkey` (what the
    /// request proved); in Enforce it also equals the assertion's
    /// `nostr_pubkey` (what the federation identity bound).
    pub(crate) fn proven_pubkey(&self) -> &PublicKey {
        &self.proven_pubkey
    }

    /// The verified federation assertion, if NIP-FI was in Enforce mode.
    ///
    /// `None` in Off mode — the assertion was not required.
    #[allow(dead_code)]
    pub(crate) fn assertion(&self) -> Option<&VerifiedAssertion> {
        self.assertion.as_ref()
    }

    /// Local monotonic instant captured no later than the deny-set check.
    #[cfg(test)]
    pub(crate) fn admitted_at_mono(&self) -> Option<std::time::Instant> {
        self.admitted_at_mono
    }

    /// The owner named by a verified agent assertion (Enforce only). It
    /// takes the place of a NIP-OA owner in the relay-membership step.
    pub(crate) fn token_owner(&self) -> Option<TokenOwner> {
        let assertion = self.assertion()?;
        // virtual_http_denial already refused virtual assertions without a grant.
        Some(TokenOwner {
            key: assertion.owner()?,
            grant: crate::nip_fi_core::captured_grant(assertion),
        })
    }

    /// Caller-supplied side-data from the NIP-98 extraction closure.
    #[allow(dead_code)]
    pub(crate) fn extra(&self) -> &X {
        &self.extra
    }

    /// Record this admitted request's identity: an enterprise assertion in
    /// Enforce, the unsigned dev-mode `X-Pubkey` identity, or `proof_method`
    /// (NIP-98 or Blossom) otherwise.
    pub(crate) fn record(&self, slot: &AccessSlot, proof_method: AuthMethod) {
        let method = match (&self.assertion, self.signed) {
            (Some(_), _) => AuthMethod::NipFi,
            (None, false) => AuthMethod::XPubkey,
            (None, true) => proof_method,
        };
        slot.attempt(method, Some(self.proven_pubkey), self.signed);
    }

    /// Consume the admission, returning ownership of the side-data.
    pub(crate) fn into_extra(self) -> X {
        self.extra
    }

    /// Consume the admission, returning the side-data plus the verified
    /// assertion and admission timestamps (moved without cloning) so callers
    /// can build `DeferredNipFi` lazily for deferred-action acceptance.
    pub(crate) fn into_deferred_parts(self) -> (X, Option<DeferredNipFiInputs>) {
        let inputs = self.assertion.map(|assertion| DeferredNipFiInputs {
            assertion,
            admitted_at_mono: self.admitted_at_mono,
            admitted_at_storage: self.admitted_at_storage,
        });
        (self.extra, inputs)
    }
}

// ── Main admission function ───────────────────────────────────────────────────

/// Run the full NIP-FI admission sequence for one HTTP request.
///
/// ## Sequence (per NIP-FI.md §Admission procedure)
///
/// 1. DenyProtected mode: unconditional 503, before the `Authorization`
///    cardinality check, the NIP-98 closure, or the verifier run.
/// 2. Enforce mode: reject more than one `Authorization` field (403).
/// 3. Run `extract_nip98` — the caller's NIP-98 extraction closure.  Returns
///    `(proven_pubkey, X)` on success, or a `Response` to emit on failure.
///    Off and Shadow return `Ok(NipFiAdmission { proven_pubkey, assertion:
///    None, extra: X })` here, identical to pre-NIP-FI (no assertion
///    requirement); Shadow first records the verdict steps 4-7 would reach,
///    then, given `owner_state`, the token-owner refusal every admitted route
///    applies after admission.
///    [FI-INV-15]
/// 4. Enforce mode: extract `Nostr-Federated-Identity: Bearer <JWS>`.
/// 5. Verify assertion (signature, issuer, expiry, claims).
/// 6. Assert `assertion.asserted_key == proven_pubkey`.  [FI-INV-05]
/// 7. Check deny map for `(iss, proven_pubkey)`.  [FI-INV-14]
/// 8. Return `Ok(NipFiAdmission { proven_pubkey, assertion: Some(...), extra: X })`.
///
/// ## NIP-98 failure remapping in Enforce mode
///
/// When the NIP-98 closure fails in Enforce mode, the closure typically returns
/// a legacy JSON 401/403 (`api_error`).  NIP-FI.md §Admission procedure step 3
/// requires NIP-FI DenialClass responses instead:
/// - Absent `Authorization` header → `MissingEvidence` (401 "authentication required")
/// - Present but malformed/invalid `Authorization` → `EvidenceRejected` (403)
///
/// In Off and Shadow the legacy response is returned unchanged ([FI-INV-15]).
/// [FI-TRACE-DENIAL-ORACLE]
///
/// ## What the private constructor guarantees
///
/// [`NipFiAdmission`] has a private constructor, so the only source of a
/// `NipFiAdmission` value is this function.  It does not force a handler to
/// call this function.  In Enforce, a handler that skips it and runs its own
/// NIP-98 is still subject to the router's assertion guard, but a request with
/// a valid assertion passes without key pairing or a deny-map check.  Off and
/// Shadow pass the guard unchanged; DenyProtected denies without verifying.
///
/// ## Off and Shadow semantics
///
/// In Off and Shadow the NIP-98 closure is always called (step 3) and its
/// result still gates entry — if NIP-98 auth is required for non-NIP-FI
/// reasons (e.g. `require_auth_token`), the closure encodes that.  The NIP-FI
/// layers (assertion/pairing/deny) never deny: Off skips them, Shadow
/// evaluates them only to record the would-be verdict.
///
/// [FI-TRACE-AUTHORITY-UNIFORM]
// Response<Body> is intentionally large (axum's design); boxing it here
// would add allocation without architectural benefit. The large Err variant
// is load-bearing: it IS the HTTP response, returned directly by handlers.
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub(crate) async fn admit_nip_fi_http<'a, D, X, F>(
    slot: &AccessSlot,
    headers: &HeaderMap,
    extract_nip98: F,
    communities: impl Into<Communities<'a>>,
    verifier: Option<&dyn VerifyAssertion>,
    mode: NipFiMode,
    deny_map: &D,
    owner_state: Option<&crate::state::AppState>,
) -> Result<NipFiAdmission<X>, Response<Body>>
where
    D: HttpDenyMap,
    F: FnOnce() -> Result<Nip98Proof<X>, Response<Body>>,
{
    // Step 1 — DenyProtected mode: unconditional 503.  Checked first so no
    // request shape (duplicate, missing, or invalid `Authorization`) can turn
    // it into a 401/403, and so neither NIP-98 nor the verifier runs.
    if mode.denies_unconditionally() {
        slot.method(AuthMethod::NipFi);
        slot.finish(AuthResult::Denied(
            crate::access::AuthReason::AuthorizationUnavailable,
        ));
        return Err(http_denial(DenialClass::AuthorizationUnavailable));
    }
    let communities = communities.into();

    // Off and Shadow: the NIP-98 result passes through unchanged (legacy
    // behavior); shadow only records the enforce verdict.  [FI-INV-15 exemption]
    if !mode.restricts() {
        let proof = extract_nip98();
        if mode.observes_only() {
            let signed = proof.as_ref().ok().filter(|p| p.signed).map(|p| p.pubkey);
            crate::nip_fi_shadow::prove_guard(signed);
            observe_shadow_verdict(
                headers,
                communities,
                verifier,
                deny_map,
                signed,
                owner_state,
            )
            .await;
        }
        let proof = proof?;
        return Ok(NipFiAdmission {
            proven_pubkey: proof.pubkey,
            assertion: None,
            admitted_at_mono: None,
            admitted_at_storage: None,
            extra: proof.extra,
            signed: proof.signed,
        });
    }

    let community = resolve_for_admission(communities, headers).await;
    // Every denial names the verified NIP-98 key, as shadow's does. The
    // block ends the `Cell` borrow before the virtual issuer's awaits.
    let (proof, assertion, now_mono, mut trace) = {
        let signed = std::cell::Cell::new(None);
        let extract_nip98 = || {
            let proof = extract_nip98();
            signed.set(proof.as_ref().ok().filter(|p| p.signed).map(|p| p.pubkey));
            proof
        };
        let record = |deny: WouldDeny| {
            let label = crate::nip_fi_shadow::label(&community);
            crate::nip_fi_shadow::record_denial("http", label, deny.by(signed.get()));
        };
        // Verifier success owes one terminal admission: the trace records
        // the allow below, or the denial when dropped on any other exit.
        evaluate_enforce_steps(
            headers,
            community.as_ref(),
            verifier,
            deny_map,
            extract_nip98,
            |assertion| virtual_trace(owner_state, &community, assertion),
        )
        .map_err(
            |EnforceDenial {
                 deny,
                 pubkey,
                 result,
             }| {
                record(deny);
                if let Some(result) = result {
                    slot.attempt(AuthMethod::NipFi, pubkey, pubkey.is_some());
                    slot.finish(result);
                }
                let reason = match deny.stage {
                    Stage::Pairing => Some("nip_fi_http_key_mismatch"),
                    Stage::DenySet if deny.class == DenialClass::AuthorizationDenied => {
                        Some("nip_fi_http_denied_pubkey")
                    }
                    _ => None,
                };
                if let Some(reason) = reason {
                    metrics::counter!("buzz_auth_failures_total", "reason" => reason).increment(1);
                }
                if deny.stage == Stage::Community {
                    crate::nip_fi_core::community_denial(communities, headers, deny.class)
                } else {
                    http_denial(deny.class)
                }
            },
        )?
    };

    // The virtual issuer's last checks: agent-key exclusivity and a grant
    // still current in shared storage. A denial is terminal, like any above.
    let label = crate::nip_fi_shadow::label(&community);
    #[cfg(test)]
    if let Ok(Ok(Some(virtual_community))) =
        community.as_ref().map(ResolvedCommunity::virtual_issuer)
    {
        crate::nip_fi_test_hooks::after_virtual_verify(virtual_community.community).await;
    }
    let owner_denial =
        virtual_http_denial(owner_state, &community, &assertion, &proof, headers).await;
    // The last storage read can outlive either the resolver snapshot or
    // the delegation. No awaits between these checks and admission.
    let now = Utc::now();
    #[cfg(test)]
    let now = FINAL_HTTP_TIME.try_with(|at| *at).unwrap_or(now);
    let refusal = if let Some(class) = owner_denial {
        let reason = match class {
            DenialClass::AuthorizationDenied => crate::access::AuthReason::Restricted,
            _ => crate::access::AuthReason::AuthorizationUnavailable,
        };
        Some((
            WouldDeny::new(Stage::Owner, class, "virtual_grant"),
            AuthResult::Denied(reason),
        ))
    } else if let Some(class) = community
        .as_ref()
        .ok()
        .and_then(|c| c.deadline().check().err())
    {
        Some((
            WouldDeny::new(Stage::Deadline, class, crate::nip_fi_shadow::STALE),
            AuthResult::Denied(crate::access::AuthReason::AuthorizationUnavailable),
        ))
    } else if now >= assertion.upstream_authority_deadline() {
        let expired =
            crate::nip_fi_core::AssertionRejection::Verifier(buzz_auth::VerifierError::Expired);
        Some((WouldDeny::assertion(expired), expired.auth_result()))
    } else {
        None
    };
    if let Some((deny, result)) = refusal {
        crate::nip_fi_shadow::record_denial("http", label, deny.by(Some(proof.pubkey)));
        slot.attempt(AuthMethod::NipFi, Some(proof.pubkey), true);
        slot.finish(result);
        return Err(http_denial(deny.class));
    }

    // Step 8: admit. An agent token's admission ends at its owner step, so
    // its verdict is recorded when the request ends.
    if assertion.owner().is_none() || !defer_agent_verdict(&label, proof.pubkey, &mut trace) {
        if let Some(trace) = trace {
            trace.admit();
        }
        crate::nip_fi_shadow::record_admit("http", &label);
    }
    let admitted_at_storage = owner_state.and_then(|s| s.project_storage_admission_time(now_mono));
    Ok(NipFiAdmission {
        proven_pubkey: proof.pubkey,
        assertion: Some(assertion),
        admitted_at_mono: Some(now_mono),
        admitted_at_storage,
        extra: proof.extra,
        signed: proof.signed,
    })
}

/// The replay trace of a verified virtual-issuer request, in the community
/// its Host bound to.
fn virtual_trace(
    state: Option<&crate::state::AppState>,
    community: &Resolution,
    assertion: &VerifiedAssertion,
) -> Option<AdmitTrace> {
    let Ok(Ok(Some(virtual_community))) = community.as_ref().map(ResolvedCommunity::virtual_issuer)
    else {
        return None;
    };
    AdmitTrace::verified(
        &state?.fi_tracer,
        buzz_conformance::nip_fi::FiTransport::Http,
        &virtual_community.audience,
        assertion,
    )
}

/// [`crate::nip_fi_core::virtual_admission_denial`] for an HTTP request: the
/// stored owner of the proven key decides self-evidence exclusivity. Without
/// relay state a virtual assertion cannot be checked, so it is unavailable.
async fn virtual_http_denial<X>(
    state: Option<&crate::state::AppState>,
    community: &Result<ResolvedCommunity, DenialClass>,
    assertion: &VerifiedAssertion,
    proof: &Nip98Proof<X>,
    headers: &HeaderMap,
) -> Option<DenialClass> {
    if !assertion.is_virtual_issuer() {
        return None;
    }
    let (Some(state), Ok(Ok(Some(virtual_community)))) = (
        state,
        community.as_ref().map(ResolvedCommunity::virtual_issuer),
    ) else {
        return Some(DenialClass::AuthorizationUnavailable);
    };
    // An independent owner credential cannot convert Client evidence into
    // Agent evidence, even before the first durable link.
    let owner = match assertion.owner() {
        Some(_) => None,
        None if proof.event_has_auth_tag || headers.contains_key("x-auth-tag") => {
            return Some(DenialClass::AuthorizationDenied);
        }
        None => match crate::handlers::auth::admitted_owner(
            state,
            virtual_community.community,
            proof.pubkey,
            None,
        )
        .await
        {
            Ok(owner) => owner,
            Err(denial) => return Some(denial.class),
        },
    };
    crate::nip_fi_core::virtual_admission_denial(
        state,
        virtual_community.community,
        assertion,
        owner,
    )
    .await
}

/// Record the verdict enforce would reach for a request whose NIP-98 step
/// proved `signed` (`None`: missing, rejected or unsigned). With
/// `owner_state`, an agent assertion that passes admission is also judged by
/// the token-owner rules every admitted route applies after it.
async fn observe_shadow_verdict<D: HttpDenyMap>(
    headers: &HeaderMap,
    communities: Communities<'_>,
    verifier: Option<&dyn VerifyAssertion>,
    deny_map: &D,
    signed: Option<PublicKey>,
    owner_state: Option<&crate::state::AppState>,
) {
    let community = resolve_for_admission(communities, headers).await;
    let mut verdict = evaluate_enforce_steps(
        headers,
        community.as_ref(),
        verifier,
        deny_map,
        || signed.map(|key| Nip98Proof::new(key, ())).ok_or(()),
        |_| None,
    )
    .map_err(|d| d.deny)
    .and_then(|(proof, assertion, ..)| match &community {
        // Enforce's final re-check, after the handler's awaits.
        Ok(community) => community
            .deadline()
            .check()
            .map(|()| (proof.pubkey, assertion.owner()))
            .map_err(|class| WouldDeny::new(Stage::Deadline, class, crate::nip_fi_shadow::STALE)),
        Err(_) => Ok((proof.pubkey, assertion.owner())),
    });
    // Every step names the verified proof key, if any, including community
    // and cardinality, which enforce decides before reaching it.
    verdict = verdict.map_err(|deny| deny.by(signed));
    if let (Ok((agent, Some(owner))), Some(state)) = (verdict, owner_state) {
        if let Some((class, reason)) = observe_owner(state, headers, agent, owner).await {
            verdict = Err(WouldDeny::new(Stage::Owner, class, reason).by(Some(agent)));
        }
    }
    crate::nip_fi_shadow::record("http", &community, verdict.map(|_| ()));
}

/// The token-owner refusal for `agent` in the request's tenant. A Host that
/// binds no tenant is refused by the route itself, so it has none; a failed
/// tenant read leaves the owner unchecked, so it is unavailable.
async fn observe_owner(
    state: &crate::state::AppState,
    headers: &HeaderMap,
    agent: PublicKey,
    owner: PublicKey,
) -> Option<(DenialClass, &'static str)> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let tenant = match crate::tenant::bind_community(state, host).await {
        Ok(tenant) => tenant,
        Err(crate::tenant::BindError::UnmappedHost) => return None,
        Err(crate::tenant::BindError::Lookup(_)) => {
            return Some((DenialClass::AuthorizationUnavailable, "tenant_unavailable"))
        }
    };
    crate::handlers::auth::token_owner_denial(state, tenant.community(), agent, owner).await
}

/// Shadow only: record the enforce verdict for a request whose NIP-98 proof
/// already failed. Off and enforce are untouched.
pub(crate) async fn observe_failed_proof(state: &crate::state::AppState, headers: &HeaderMap) {
    let nip_fi = &state.config.nip_fi;
    if nip_fi.mode.observes_only() {
        let verifier = state.nip_fi_verifier.as_deref();
        observe_shadow_verdict(
            headers,
            state.nip_fi_communities(),
            verifier,
            &NoDenyMapConfigured,
            None,
            None,
        )
        .await;
    }
}

/// An enforce-step denial: the shadow would-deny, plus the access key and
/// result the enforcing caller logs. `result` is `None` when the NIP-98
/// extraction closure already logged its own rejection.
struct EnforceDenial {
    deny: WouldDeny,
    pubkey: Option<PublicKey>,
    result: Option<AuthResult>,
}

impl EnforceDenial {
    fn new(deny: WouldDeny, pubkey: Option<PublicKey>, result: Option<AuthResult>) -> Self {
        Self {
            deny,
            pubkey,
            result,
        }
    }
}

/// Enforce admission steps 1–7 in normative order. Pure: no access-log side
/// effects, so shadow observation can share it. Only the enforcing caller logs.
/// `verified` starts the replay trace the moment the verifier accepts the
/// assertion; it is returned on success and records any later refusal.
fn evaluate_enforce_steps<D, X, E, F>(
    headers: &HeaderMap,
    community: Result<&ResolvedCommunity, &DenialClass>,
    verifier: Option<&dyn VerifyAssertion>,
    deny_map: &D,
    extract_nip98: F,
    verified: impl FnOnce(&VerifiedAssertion) -> Option<AdmitTrace>,
) -> Result<
    (
        Nip98Proof<X>,
        VerifiedAssertion,
        std::time::Instant,
        Option<AdmitTrace>,
    ),
    EnforceDenial,
>
where
    D: HttpDenyMap,
    F: FnOnce() -> Result<Nip98Proof<X>, E>,
{
    // Step 1 — the Host must map to a configured community, before any
    // evidence (`Authorization`, NIP-98, assertion) is examined. Explicit
    // here because some admitted routes are exempt from the router guard.
    // [NIP-FI.md:266-268]
    let community = community.map_err(|c| {
        EnforceDenial::new(
            WouldDeny::new(Stage::Community, *c, crate::nip_fi_shadow::UNRESOLVED),
            None,
            Some(AuthResult::Failed("community_unresolved")),
        )
    })?;

    // Step 2 — cardinality gate: exactly one Authorization field per
    // NIP-FI.md:695-700.
    //
    // Axum / hyper de-duplicates most header fields during HTTP/1.1 parsing, but
    // RFC 7230 permits comma-separated combining or multiple header lines;
    // `HeaderMap::get` silently takes only the FIRST value.  Rejecting duplicates
    // closes the attack where a relay-aware adversary slips a second credential
    // past the NIP-98 verifier.  [FI-INV-15]
    if headers.get_all("authorization").iter().count() > 1 {
        return Err(EnforceDenial::new(
            WouldDeny::new(
                Stage::Cardinality,
                DenialClass::EvidenceRejected,
                "duplicate_authorization",
            ),
            None,
            Some(AuthResult::Failed("duplicate_authorization")),
        ));
    }

    // Step 3: NIP-98.  Failure is a NIP-FI DenialClass, not a legacy error.
    // The extraction closure owns the access line for its own rejection.
    // [NIP-FI.md §Admission procedure step 3; FI-TRACE-DENIAL-ORACLE]
    let proof = extract_nip98().map_err(|_legacy| {
        let deny = if headers.contains_key("authorization") {
            WouldDeny::new(Stage::Nip98, DenialClass::EvidenceRejected, "invalid_proof")
        } else {
            WouldDeny::new(Stage::Nip98, DenialClass::MissingEvidence, "missing_proof")
        };
        EnforceDenial::new(deny, None, None)
    })?;
    let key = Some(proof.pubkey);

    // A legacy dev header is an identity hint, never proof of key possession.
    // Required rows must reject it even if a caller accidentally returns one.
    if !proof.signed {
        return Err(EnforceDenial::new(
            WouldDeny::new(
                Stage::Nip98,
                if headers.contains_key("authorization") {
                    DenialClass::EvidenceRejected
                } else {
                    DenialClass::MissingEvidence
                },
                "unsigned_proof",
            ),
            None,
            Some(AuthResult::Failed("unsigned_proof")),
        ));
    }

    // Steps 4–5: extract and verify the assertion.
    let assertion =
        evaluate_attached_assertion(headers, community, verifier).map_err(|rejection| {
            EnforceDenial::new(
                WouldDeny::assertion(rejection),
                key,
                Some(rejection.auth_result()),
            )
        })?;
    let mut trace = verified(&assertion);

    // Step 6: key pairing — assertion.asserted_key MUST equal proven NIP-98 key.
    // A claimless assertion (no nostr_pubkey) is also a denial; key mismatch
    // is a private-state denial (403).  [FI-INV-05] [FI-TRACE-DENIAL-ORACLE]
    let denied = |deny, reason| EnforceDenial::new(deny, key, Some(AuthResult::Denied(reason)));
    if !asserted_key_matches(&assertion, proof.pubkey) {
        if let Some(trace) = &mut trace {
            trace.mispaired();
        }
        let reason = if assertion.asserted_key().is_some() {
            "key_mismatch"
        } else {
            "no_asserted_key"
        };
        return Err(denied(
            WouldDeny::new(Stage::Pairing, DenialClass::AuthorizationDenied, reason),
            crate::access::AuthReason::KeyMismatch,
        ));
    }

    // Capture local monotonic admission instant no later than the deny-set check
    // (~20 ns, zero DB queries) for NIP-FI §Deferred actions.
    let admitted_at_mono = std::time::Instant::now();

    // Step 7: deny-map check — (iss, pubkey) and, for an agent assertion,
    // (iss, owner) must not be in an active deny window.  Private-state
    // denial.  [FI-INV-14] [NIP-FI.md:624-627]
    if let Some(refusal) = assertion_denied(deny_map, &assertion, Utc::now()) {
        let reason = match refusal.class {
            DenialClass::AuthorizationDenied => crate::access::AuthReason::DenySet,
            _ => crate::access::AuthReason::AuthorizationUnavailable,
        };
        return Err(denied(refusal, reason));
    }

    Ok((proof, assertion, admitted_at_mono, trace))
}

// ── State-convenience wrapper ─────────────────────────────────────────────────

/// Convenience wrapper: pull mode, verifier, and the shared deny map from
/// `AppState` and call [`admit_nip_fi_http`].
///
/// `extract_nip98` is a closure that performs NIP-98 authentication and
/// returns `(proven_pubkey, X)`.  The deny map is `state.nip_fi_deny_map` —
/// the same `Arc` the disconnect endpoint writes and WS admission reads.
///
/// This is the single entry-point every NIP-FI-protected surface calls.  It
/// delegates to [`admit_nip_fi_http`], which alone constructs a
/// [`NipFiAdmission`].
///
/// [FI-TRACE-AUTHORITY-UNIFORM]
// Response<Body> is intentionally large (axum's design); see admit_nip_fi_http.
#[allow(clippy::result_large_err)]
pub(crate) async fn admit_nip_fi_http_on_state<X, F>(
    state: &crate::state::AppState,
    headers: &HeaderMap,
    slot: &AccessSlot,
    extract_nip98: F,
) -> Result<NipFiAdmission<X>, Response<Body>>
where
    F: FnOnce() -> Result<Nip98Proof<X>, Response<Body>>,
{
    let mode = crate::nip_fi_policy::admission_mode(state, headers)
        .await
        .inspect_err(|_| {
            slot.method(AuthMethod::NipFi);
            slot.finish(AuthResult::Denied(
                crate::access::AuthReason::AuthorizationUnavailable,
            ));
        })?;
    let verifier = state.nip_fi_verifier.as_deref();
    let communities = state.nip_fi_communities();
    let admission = match state.nip_fi_deny_map.as_deref() {
        Some(deny_map) => {
            admit_nip_fi_http(
                slot,
                headers,
                extract_nip98,
                communities,
                verifier,
                mode,
                deny_map,
                Some(state),
            )
            .await
        }
        None => {
            admit_nip_fi_http(
                slot,
                headers,
                extract_nip98,
                communities,
                verifier,
                mode,
                &NoDenyMapConfigured,
                Some(state),
            )
            .await
        }
    }?;
    admission.record(slot, AuthMethod::Nip98);
    Ok(admission)
}

#[cfg(test)]
tokio::task_local! {
    static FINAL_HTTP_TIME: DateTime<Utc>;
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // Response<Body> is 128 bytes by axum's design; the large Err is intentional
    // throughout this module — it IS the HTTP response returned from tests.
    #![allow(clippy::result_large_err)]
    use super::*;

    /// [`admit_nip_fi_http`] with no state, so shadow skips its owner step.
    async fn admit_stateless<'a, D, X, F>(
        headers: &HeaderMap,
        extract_nip98: F,
        communities: impl Into<Communities<'a>>,
        verifier: Option<&dyn VerifyAssertion>,
        mode: NipFiMode,
        deny_map: &D,
    ) -> Result<NipFiAdmission<X>, Response<Body>>
    where
        D: HttpDenyMap,
        F: FnOnce() -> Result<Nip98Proof<X>, Response<Body>>,
    {
        admit_nip_fi_http(
            &AccessSlot::default(),
            headers,
            extract_nip98,
            communities,
            verifier,
            mode,
            deny_map,
            None,
        )
        .await
    }
    use crate::nip_fi_core::extract_bearer_token;
    use crate::nip_fi_core::test_support::{communities, host_headers};
    use crate::nip_fi_core::tests::ScriptedVerifier;
    use axum::http::StatusCode;
    use buzz_auth::CLIENT_ATTACHED_HEADER;
    use futures_util::FutureExt as _;

    /// Test fixture: a deny map with no entries.
    struct AlwaysAdmitStubDenyMap;
    impl sealed::Sealed for AlwaysAdmitStubDenyMap {}
    impl HttpDenyMap for AlwaysAdmitStubDenyMap {
        fn is_denied(&self, _: &str, _: &PublicKey, _: DateTime<Utc>, _: DateTime<Utc>) -> bool {
            false
        }
    }
    use axum::http::HeaderValue;
    use buzz_auth::{NipFiMode, VerifyAssertion};
    use chrono::Utc;

    // Helper: read the body bytes synchronously (tests only).
    fn body_bytes(resp: Response<Body>) -> Vec<u8> {
        use http_body_util::BodyExt as _;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                resp.into_body()
                    .collect()
                    .await
                    .expect("body")
                    .to_bytes()
                    .to_vec()
            })
    }

    fn any_pubkey() -> PublicKey {
        nostr::Keys::generate().public_key()
    }

    /// An unsigned dev-mode `X-Pubkey` identity never logs as a verified
    /// signature; a signed NIP-98 proof does.
    #[test]
    fn unsigned_x_pubkey_logs_as_unverified_x_pubkey() {
        for (signed, method) in [(false, "x_pubkey"), (true, "nip98")] {
            let admission = NipFiAdmission {
                proven_pubkey: any_pubkey(),
                assertion: None,
                admitted_at_mono: None,
                admitted_at_storage: None,
                extra: (),
                signed,
            };
            let slot = AccessSlot::default();
            admission.record(&slot, AuthMethod::Nip98);
            slot.finish(AuthResult::Success);
            let ((), out) = crate::access::tests::capture(|| slot.emit("/query", 200));
            let lines = out.lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(lines[0]["method"], method);
            assert_eq!(lines[0]["pubkey_verified"], signed);
        }
    }

    // ── extract_bearer_token ─────────────────────────────────────────────────

    // Absent header → MissingEvidence (401).
    //
    // Mutation evidence: returning EvidenceRejected instead makes the
    // `assert_eq!(class, DenialClass::MissingEvidence)` assertion panic.
    #[test]
    fn missing_header_is_missing_evidence() {
        let headers = host_headers();
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::MissingEvidence);
    }

    // Repeated header → EvidenceRejected (403).
    //
    // Mutation evidence: keeping the first value instead of rejecting makes
    // `unwrap_err()` panic.
    #[test]
    fn repeated_header_is_evidence_rejected() {
        let mut headers = host_headers();
        headers.append(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer token1"),
        );
        headers.append(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer token2"),
        );
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::EvidenceRejected);
    }

    // Comma-combined → EvidenceRejected.
    #[test]
    fn comma_combined_is_evidence_rejected() {
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer a, Bearer b"),
        );
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::EvidenceRejected);
    }

    // Empty token after Bearer prefix → EvidenceRejected.
    #[test]
    fn empty_token_is_evidence_rejected() {
        let mut headers = host_headers();
        headers.insert(CLIENT_ATTACHED_HEADER, HeaderValue::from_static("Bearer "));
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::EvidenceRejected);
    }

    // Wrong prefix (non-Bearer) → EvidenceRejected.
    #[test]
    fn wrong_prefix_is_evidence_rejected() {
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Token xyz"),
        );
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::EvidenceRejected);
    }

    // Whitespace in token → EvidenceRejected.
    #[test]
    fn whitespace_in_token_is_evidence_rejected() {
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer foo bar"),
        );
        let class = extract_bearer_token(&headers).unwrap_err();
        assert_eq!(class, DenialClass::EvidenceRejected);
    }

    // Valid Bearer token → extracted.
    #[test]
    fn valid_bearer_token_extracted() {
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer a.b.c"),
        );
        let token = extract_bearer_token(&headers).unwrap();
        assert_eq!(token, "a.b.c");
    }

    // ── http_denial ──────────────────────────────────────────────────────────

    // MissingEvidence → 401, exact body, WWW-Authenticate: Nostr.
    //
    // Mutation evidence: changing status to 403 makes the status assert panic.
    #[test]
    fn missing_evidence_denial_is_401_with_nostr_challenge() {
        let resp = http_denial(DenialClass::MissingEvidence);
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("WWW-Authenticate")
                .and_then(|v| v.to_str().ok()),
            Some("Nostr"),
            "MissingEvidence MUST carry WWW-Authenticate: Nostr"
        );
        assert_eq!(body_bytes(resp), b"authentication required\n");
    }

    // EvidenceRejected → 403, exact body, no WWW-Authenticate.
    //
    // Mutation evidence: changing status to 401 or body to "denied" makes
    // corresponding assertions panic.
    #[test]
    fn evidence_rejected_denial_is_403_exact_bytes() {
        let resp = http_denial(DenialClass::EvidenceRejected);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(
            resp.headers().get("WWW-Authenticate").is_none(),
            "EvidenceRejected must not carry a WWW-Authenticate header"
        );
        assert_eq!(body_bytes(resp), b"evidence rejected\n");
    }

    // AuthorizationDenied → 403, exact body.
    //
    // Mutation evidence: body check.
    #[test]
    fn authorization_denied_is_403_exact_bytes() {
        let resp = http_denial(DenialClass::AuthorizationDenied);
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_bytes(resp), b"authorization denied\n");
    }

    // AuthorizationUnavailable → 503, exact body.
    //
    // Mutation evidence: status and body checks.
    #[test]
    fn authorization_unavailable_is_503_exact_bytes() {
        let resp = http_denial(DenialClass::AuthorizationUnavailable);
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_bytes(resp), b"authorization unavailable\n");
    }

    // Private-state conditions are byte-identical at the admission boundary:
    // a key-pairing mismatch and a deny-map hit must produce the same status,
    // headers and body, so a client cannot tell which private state denied it.
    // A matching-key request with a non-denying map is admitted, proving the
    // deny-map fixture is what produced the second denial.
    // [FI-TRACE-DENIAL-ORACLE]
    //
    // Mutation evidence: changing the deny-map branch to any other denial
    // class makes the status/body equality assertion fail.
    #[test]
    fn authorization_denied_rows_are_byte_identical() {
        use buzz_auth::VerifiedAssertion;

        struct FixedKeyVerifier(PublicKey);
        impl VerifyAssertion for FixedKeyVerifier {
            fn verify_assertion(
                &self,
                _token: &str,
                _community: &buzz_auth::CommunityBinding,
            ) -> Result<VerifiedAssertion, buzz_auth::VerifierError> {
                Ok(VerifiedAssertion::new_for_test(self.0))
            }
        }
        struct FixedDenyMap(bool);
        impl sealed::Sealed for FixedDenyMap {}
        impl HttpDenyMap for FixedDenyMap {
            fn is_denied(
                &self,
                _: &str,
                _: &PublicKey,
                _: DateTime<Utc>,
                _: DateTime<Utc>,
            ) -> bool {
                self.0
            }
        }

        let pubkey_a = any_pubkey();
        let pubkey_b = any_pubkey();
        let verifier = FixedKeyVerifier(pubkey_a);
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer any.valid.looking.token"),
        );
        let admit = |proven: PublicKey, deny_map: &FixedDenyMap| {
            admit_stateless(
                &headers,
                || Ok(Nip98Proof::new(proven, ())),
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                NipFiMode::Enforce,
                deny_map,
            )
            .now_or_never()
            .expect("env resolution never waits")
        };
        let snapshot = |resp: Response<Body>| {
            let status = resp.status();
            let headers = resp.headers().clone();
            (status, headers, body_bytes(resp))
        };

        let Err(mismatch) = admit(pubkey_b, &FixedDenyMap(false)) else {
            panic!("key mismatch must be denied");
        };
        let Err(denied) = admit(pubkey_a, &FixedDenyMap(true)) else {
            panic!("deny-map hit must be denied");
        };
        let mismatch = snapshot(mismatch);
        assert_eq!(mismatch.0, StatusCode::FORBIDDEN);
        assert_eq!(mismatch.2, b"authorization denied\n");
        assert_eq!(
            mismatch,
            snapshot(denied),
            "key-mismatch and deny-map denials must be byte-identical (status, headers, body)"
        );

        assert!(
            admit(pubkey_a, &FixedDenyMap(false)).is_ok(),
            "matching keys with a non-denying map must be admitted"
        );
    }

    // ── admit_nip_fi_http — off mode ─────────────────────────────────────────

    // Off mode → Ok(NipFiAdmission) with assertion=None regardless of headers.
    // The NIP-98 closure is still called; its pubkey is forwarded.
    //
    // Mutation evidence: returning Err from off mode makes `unwrap()` panic.
    #[test]
    fn off_mode_admits_unconditionally() {
        let headers = host_headers(); // no assertion
        let expected_pubkey = any_pubkey();
        let ep = expected_pubkey;
        let outcome = admit_stateless(
            &headers,
            || Ok(Nip98Proof::new(ep, ())),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Off,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let admission =
            outcome.expect("Off mode MUST not require NIP-FI assertion — OSS default regression");
        assert_eq!(*admission.proven_pubkey(), expected_pubkey);
        assert!(admission.assertion().is_none());
    }

    // Off mode: NIP-98 closure failure propagates even in off mode.
    //
    // Mutation evidence: if off-mode short-circuits before the closure, the
    // returned Err is swallowed → `unwrap_err()` panics.
    #[test]
    fn off_mode_propagates_nip98_closure_failure() {
        let headers = host_headers();
        let deny_resp = http_denial(DenialClass::MissingEvidence);
        let deny_status = deny_resp.status();
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || Err(deny_resp),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Off,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(resp.status(), deny_status);
    }

    // ── F3: NIP-98 failure remapping in Enforce mode ─────────────────────────
    //
    // In Enforce mode, NIP-98 closure failure MUST produce NIP-FI DenialClass
    // responses (not legacy JSON).  The class depends on whether the
    // Authorization header was present:
    //   - Absent header → MissingEvidence (401)
    //   - Present-but-invalid → EvidenceRejected (403)
    //
    // In Off mode the legacy response is propagated unchanged.
    //
    // Mutation evidence (absent-header path): replacing MissingEvidence with
    // EvidenceRejected makes the `assert_eq!(status, 401)` assertion panic.
    // Mutation evidence (present-header path): replacing EvidenceRejected with
    // MissingEvidence makes the `assert_eq!(status, 403)` assertion panic.

    #[test]
    fn enforce_nip98_failure_absent_auth_yields_missing_evidence() {
        // Authorization header absent → NIP-98 closure fails → MissingEvidence (401).
        let headers = host_headers(); // no Authorization header
        let legacy_resp = http_denial(DenialClass::EvidenceRejected); // would be 403 if propagated
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || Err(legacy_resp),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "absent-header NIP-98 failure MUST yield 401 MissingEvidence in Enforce mode"
        );
        assert_eq!(body_bytes(resp), b"authentication required\n");
    }

    #[test]
    fn enforce_nip98_failure_present_auth_yields_evidence_rejected() {
        // Authorization header present (but NIP-98 fails) → EvidenceRejected (403).
        let mut headers = host_headers();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Nostr invalid_base64!!!"),
        );
        let legacy_resp = http_denial(DenialClass::MissingEvidence); // would be 401 if propagated
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || Err(legacy_resp),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "present-but-invalid Authorization MUST yield 403 EvidenceRejected in Enforce mode"
        );
        assert_eq!(body_bytes(resp), b"evidence rejected\n");
    }

    #[test]
    fn off_mode_nip98_failure_propagates_legacy_response() {
        // Off mode: legacy response is returned unchanged ([FI-INV-15]).
        // If this test breaks, Off mode is remapping errors it should leave alone.
        let headers = host_headers(); // no Authorization header
        let legacy_status = StatusCode::UNAUTHORIZED;
        let legacy_resp = http_denial(DenialClass::MissingEvidence);
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || Err(legacy_resp),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Off,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(
            resp.status(),
            legacy_status,
            "Off mode MUST propagate legacy NIP-98 failure response unchanged"
        );
    }

    // ── R6(a) regression: Off-mode preserves exact legacy JSON bytes / content-type ──
    //
    // Thufir R6 / Carl F3: the Off test in the existing suite checks only status,
    // so it cannot establish that Off mode preserves the JSON body bytes and
    // content-type header that the pre-NIP-FI paths produce.  This test uses a
    // synthetic "legacy JSON 401" response (matching what `api_error` in bridge.rs
    // produces) and verifies the exact body bytes and content-type survive Off mode.
    //
    // Mutation evidence: if Off mode remapped the error to `http_denial()` format
    // (`text/plain; charset=utf-8`), the content-type assertion fires.  If it
    // remapped the body to NIP-FI denial bytes, the body assertion fires.
    #[test]
    fn off_mode_preserves_exact_legacy_json_body_and_content_type() {
        use axum::http::header::CONTENT_TYPE;
        // Build a synthetic legacy JSON error response, as `api_error` does.
        let legacy_body = b"{\"error\":\"NIP-98: missing Authorization\"}";
        let legacy_resp = axum::http::Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(legacy_body.as_ref()))
            .unwrap();
        let headers = host_headers();
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || Err(legacy_resp),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Off,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "Off mode MUST preserve the legacy application/json content-type"
        );
        assert_eq!(
            body_bytes(resp),
            legacy_body,
            "Off mode MUST preserve exact legacy JSON error body bytes"
        );
    }

    // ── admit_nip_fi_http — deny_protected ───────────────────────────────────

    // DenyProtected → Err(503 authorization unavailable) for every request
    // shape, without running the NIP-98 closure or the verifier.  Every case
    // carries a syntactically valid assertion bearer so the verifier would be
    // reachable if the mode check moved below token extraction.
    //
    // Mutation evidence: moving the DenyProtected check below the cardinality
    // gate makes the duplicate case return 403 (status assertion fails).
    // Moving it below the closure makes the closure counter non-zero; moving
    // it below the closure *and* the error remap also turns the failed-closure
    // cases into 401/403.  Moving it below verification makes the verifier
    // counter non-zero on the successful-closure case.
    #[test]
    fn deny_protected_returns_503_before_nip98_or_verifier() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingVerifier(AtomicUsize);
        impl VerifyAssertion for CountingVerifier {
            fn verify_assertion(
                &self,
                _token: &str,
                _community: &buzz_auth::CommunityBinding,
            ) -> Result<VerifiedAssertion, buzz_auth::VerifierError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(VerifiedAssertion::new_for_test(any_pubkey()))
            }
        }

        let auth = |headers: &mut HeaderMap, value: &'static str| {
            headers.append("authorization", HeaderValue::from_static(value));
        };
        let with_bearer = || {
            let mut headers = host_headers();
            headers.insert(
                CLIENT_ATTACHED_HEADER,
                HeaderValue::from_static("Bearer header.payload.signature"),
            );
            headers
        };
        let mut duplicate = with_bearer();
        auth(&mut duplicate, "Nostr first");
        auth(&mut duplicate, "Nostr second");
        let missing = with_bearer();
        let mut present = with_bearer();
        auth(&mut present, "Nostr invalid");

        // (case, headers, closure succeeds)
        let cases: [(&str, &HeaderMap, bool); 4] = [
            ("duplicate Authorization", &duplicate, true),
            ("missing Authorization", &missing, false),
            ("failed NIP-98 closure", &present, false),
            ("successful NIP-98 closure", &present, true),
        ];
        for (case, headers, closure_ok) in cases {
            let closure_calls = Cell::new(0u32);
            let verifier = CountingVerifier(AtomicUsize::new(0));
            let outcome = admit_stateless::<_, (), _>(
                headers,
                || {
                    closure_calls.set(closure_calls.get() + 1);
                    if closure_ok {
                        Ok(Nip98Proof::new(any_pubkey(), ()))
                    } else {
                        Err(Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .body(Body::from("legacy"))
                            .unwrap())
                    }
                },
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                NipFiMode::DenyProtected,
                &AlwaysAdmitStubDenyMap,
            )
            .now_or_never()
            .expect("env resolution never waits");
            let Err(resp) = outcome else {
                panic!("{case}: DenyProtected must deny with 503");
            };
            assert_eq!(
                resp.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{case}: DenyProtected status"
            );
            assert_eq!(
                body_bytes(resp),
                b"authorization unavailable\n",
                "{case}: DenyProtected body"
            );
            assert_eq!(
                closure_calls.get(),
                0,
                "{case}: NIP-98 closure must not run"
            );
            assert_eq!(
                verifier.0.load(Ordering::SeqCst),
                0,
                "{case}: verifier must not run"
            );
        }
    }

    // ── admit_nip_fi_http — enforce, missing assertion ───────────────────────

    // Enforce + missing assertion header → Err(401).
    //
    // Mutation evidence: the status assertion on the response panics if the
    // missing-header path returns 403 instead of 401.
    #[test]
    fn enforce_missing_assertion_is_401() {
        let headers = host_headers();
        let pubkey = any_pubkey();
        let outcome = admit_stateless(
            &headers,
            || Ok(Nip98Proof::new(pubkey, ())),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        // Missing header → MissingEvidence before verifier check.
        match outcome {
            Err(resp) => {
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(body_bytes(resp), b"authentication required\n");
            }
            _ => panic!("Missing assertion must deny with 401"),
        }
    }

    // ── admit_nip_fi_http — enforce, no verifier (startup race) ─────────────

    // Enforce + valid-looking header but no verifier (startup race) → Err(503).
    //
    // Mutation evidence: returning 403 from the None-verifier path makes the
    // status assertion panic.
    #[test]
    fn enforce_no_verifier_returns_503() {
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer eyJhbGciOiJFUzI1NiJ9.e30.sig"),
        );
        let pubkey = any_pubkey();
        let outcome = admit_stateless(
            &headers,
            || Ok(Nip98Proof::new(pubkey, ())),
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        match outcome {
            Err(resp) => {
                assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(body_bytes(resp), b"authorization unavailable\n");
            }
            _ => panic!("Missing verifier must deny with 503"),
        }
    }

    // ── admit_nip_fi_http — key pairing falsifier ────────────────────────────

    // Enforce mode: valid assertion for key-A + NIP-98 proving key-B → Err(403
    // authorization_denied).
    //
    // This is the **pairing-wiring falsifier** Thufir required (Round 4).
    // The test uses a mock verifier that returns a VerifiedAssertion whose
    // asserted_key is key-A, while the NIP-98 closure returns key-B.
    //
    // Mutation evidence (pairing branch):
    //   Remove the `Some(k) if k == proven_pubkey` branch (replace with
    //   `Some(_)`) → function admits instead of denying → `unwrap_err()` panics.
    //
    // [FI-INV-05] [FI-TRACE-ASSERTION-KEY-MISMATCH]
    #[test]
    fn enforce_key_mismatch_is_denied() {
        use buzz_auth::{VerifiedAssertion, VerifyAssertion};

        let key_a = nostr::Keys::generate();
        let key_b = nostr::Keys::generate();
        let pubkey_a = key_a.public_key();
        let pubkey_b = key_b.public_key();

        // Mock verifier: always succeeds, always claims pubkey_a as asserted_key.
        struct PairingMockVerifier(nostr::PublicKey);
        impl VerifyAssertion for PairingMockVerifier {
            fn verify_assertion(
                &self,
                _token: &str,
                _community: &buzz_auth::CommunityBinding,
            ) -> Result<VerifiedAssertion, buzz_auth::VerifierError> {
                Ok(VerifiedAssertion::new_for_test(self.0))
            }
        }
        let verifier = PairingMockVerifier(pubkey_a);

        // NIP-98 closure returns key-B; assertion claims key-A → mismatch.
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer any.valid.looking.token"),
        );

        let outcome = admit_stateless(
            &headers,
            || Ok(Nip98Proof::new(pubkey_b, ())),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        match outcome {
            Err(resp) => {
                assert_eq!(
                    resp.status(),
                    StatusCode::FORBIDDEN,
                    "key mismatch MUST deny with 403 authorization_denied"
                );
                assert_eq!(body_bytes(resp), b"authorization denied\n");
            }
            Ok(_) => panic!(
                "assertion-for-A + NIP-98-for-B MUST be denied; \
                 pairing branch removal would cause this panic"
            ),
        }
    }

    // HTTP admission records enforce's refusal once, naming the verified
    // NIP-98 key, else `absent`. Mutations: dropping the `record` call, or
    // attributing an unsigned proof → RED.
    #[tokio::test(flavor = "current_thread")]
    async fn enforce_http_denial_is_recorded_with_the_signed_key() {
        use crate::nip_fi_core::test_support::TEST_COMMUNITY_URI;
        use crate::nip_fi_shadow::tests::{enforce_count, enforce_records};
        let signer = nostr::Keys::generate().public_key();
        let verifier = ScriptedVerifier::new(Ok(Some(nostr::Keys::generate().public_key())));
        let mut headers = host_headers();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer any.valid.looking.token"),
        );
        let ((), lines, counts) = enforce_records(async {
            let map = communities();
            let verifier = Some(&verifier as &dyn VerifyAssertion);
            let mode = NipFiMode::Enforce;
            let deny = &AlwaysAdmitStubDenyMap;
            let signed = || Ok(Nip98Proof::new(signer, ()));
            let unsigned = || Ok(Nip98Proof::unsigned(signer, ()));
            let _ = admit_stateless(&headers, signed, &map, verifier, mode, deny).await;
            let _ = admit_stateless(&headers, unsigned, &map, verifier, mode, deny).await;
        })
        .await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains(&format!("pubkey=\"{}\"", signer.to_hex())),
            "{lines:?}"
        );
        assert!(lines[1].contains("pubkey=\"absent\""), "{lines:?}");
        let unsigned = enforce_count(["http", "nip98", "missing", TEST_COMMUNITY_URI]);
        let pairing = enforce_count(["http", "pairing", "denied", TEST_COMMUNITY_URI]);
        assert_eq!(counts, [unsigned, pairing]);
    }

    // ── R3 regression: Authorization cardinality ─────────────────────────────
    //
    // Thufir R3 / Carl F2: duplicate Authorization headers must be rejected in
    // Enforce mode, and must be ACCEPTED in Off mode (FI-INV-15:
    // Off behavior must match pre-NIP-FI base, which used `.get()` first-value).
    //
    // The cardinality gate is now in `admit_nip_fi_http`, not in
    // `verify_bridge_auth_with_options`, ensuring Off-mode callers are never
    // affected regardless of their `require_auth_token` flag.
    //
    // Mutation evidence (enforce branch): removing the cardinality gate makes
    // a duplicate-header request proceed to NIP-98 extraction, which either
    // succeeds (if both tokens are valid — impossible in these tests with a
    // None verifier) or fails with a different status code.  The test would
    // still 403 in Enforce (extraction failure) but for the wrong reason; in
    // DenyProtected it would 503; in Off it would either 401 (missing NIP-98)
    // or pass.  The combination uniquely identifies the gate.
    //
    // Mutation evidence (Off branch): if Off-mode also checked cardinality, the
    // Off duplicate test would receive 403 instead of the legacy NIP-98 closure
    // result (401 from the always-failing closure below).  The assert fires.

    /// Enforce's strict proof is the deciding check's own result, counted
    /// once where admission runs it: a pass and a rejection each record their
    /// outcome and pass the result through unchanged, and a request refused
    /// at cardinality, before its proof, records none. Mutation: recording
    /// in `EnforcedProof::new` instead (a side check) counts the duplicate.
    #[tokio::test]
    async fn enforce_strict_proof_records_the_deciding_check_once() {
        use crate::nip_fi_shadow::EnforcedProof;
        let mut state = (*crate::state::tests::test_state().await).clone();
        for global in [NipFiMode::Off, NipFiMode::Shadow, NipFiMode::Enforce] {
            for policy_required in [false, true] {
                std::sync::Arc::make_mut(&mut state.config).nip_fi.mode = global;
                let mode = global.with_requirement(policy_required);
                let policy = crate::nip_fi_policy::Policy {
                    community_id: uuid::Uuid::new_v4(),
                    mode,
                    required: mode.enforces(),
                    policy_required,
                    mapped: true,
                };
                let recorder = metrics_util::debugging::DebuggingRecorder::new();
                metrics::with_local_recorder(&recorder, || {
                    crate::nip_fi_policy::with_policy(policy, async {
                        let proof = EnforcedProof::new(&state, &host_headers(), "bridge");
                        assert_eq!(proof.record(Ok::<_, ()>(7)), Ok(7));
                        assert_eq!(proof.record(Err::<(), _>("bad")), Err("bad"));
                        let mut headers = host_headers();
                        for token in ["Nostr first.token", "Nostr second.token"] {
                            headers.append(
                                axum::http::header::AUTHORIZATION,
                                HeaderValue::from_static(token),
                            );
                        }
                        let pubkey = any_pubkey();
                        let outcome = admit_stateless::<_, (), _>(
                            &headers,
                            || proof.record(Ok(Nip98Proof::new(pubkey, ()))),
                            &communities(),
                            None::<&dyn VerifyAssertion>,
                            NipFiMode::Enforce,
                            &AlwaysAdmitStubDenyMap,
                        )
                        .now_or_never()
                        .expect("env resolution never waits");
                        // This Enforce probe refuses cardinality before proof.
                        assert!(outcome.is_err(), "invalid evidence is refused");
                    })
                    .now_or_never()
                    .expect("scoped proof check never waits");
                });
                let mut strict: Vec<String> = recorder
                    .snapshotter()
                    .snapshot()
                    .into_vec()
                    .into_iter()
                    .filter(|(key, ..)| {
                        key.key().name() == "buzz_nip_fi_enforce_strict_proof_total"
                    })
                    .map(|(key, _, _, value)| {
                        let outcome = key
                            .key()
                            .labels()
                            .find(|l| l.key() == "outcome")
                            .map(|l| l.value().to_owned())
                            .unwrap_or_default();
                        format!("{outcome}={value:?}")
                    })
                    .collect();
                strict.sort();
                if mode.enforces() {
                    assert_eq!(strict, ["pass=Counter(1)", "rejected=Counter(1)"]);
                } else {
                    assert!(
                        strict.is_empty(),
                        "{global:?} stored={policy_required}: {strict:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn enforce_duplicate_authorization_header_denied_403() {
        // Enforce mode + two Authorization fields → 403 EvidenceRejected before
        // NIP-98 extraction runs.
        //
        // Mutation: removing the `auth_count > 1` gate means the closure runs,
        // extraction fails (invalid token), and admission maps the failure to
        // 403 EvidenceRejected (header is present).  Status is the same (403)
        // but the body is different — the gate produces the standard
        // `evidence rejected\n` bytes; NIP-98 failure in Enforce mode also
        // produces `evidence rejected\n`.  To distinguish, we verify the body
        // comes from cardinality (gate fires before closure) rather than from
        // the NIP-98 path: the closure must NEVER be called.
        use std::sync::atomic::{AtomicBool, Ordering};
        let closure_ran = std::sync::Arc::new(AtomicBool::new(false));
        let closure_ran_clone = closure_ran.clone();
        let pubkey = any_pubkey();
        let mut headers = host_headers();
        headers.append(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Nostr first.token"),
        );
        headers.append(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Nostr second.token"),
        );

        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || {
                closure_ran_clone.store(true, Ordering::SeqCst);
                Ok(Nip98Proof::new(pubkey, ()))
            },
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let resp = outcome.unwrap_err();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "duplicate Authorization in Enforce MUST yield 403 EvidenceRejected"
        );
        assert_eq!(body_bytes(resp), b"evidence rejected\n");
        assert!(
            !closure_ran.load(Ordering::SeqCst),
            "NIP-98 closure must NOT run when cardinality gate fires"
        );
    }

    #[test]
    fn off_mode_duplicate_authorization_header_passes_to_closure() {
        // Off mode + two Authorization fields → closure runs, legacy behavior.
        //
        // FI-INV-15: Off mode must preserve pre-NIP-FI base behavior exactly.
        // The base parser used `.get()` which silently accepted the first
        // value from a multi-value header map.  Off mode must NOT reject on
        // cardinality — that would be a behavioral regression.
        //
        // Mutation evidence: adding a cardinality check in Off mode makes the
        // closure never run and returns 403.  The `closure_ran` assert fires.
        use std::sync::atomic::{AtomicBool, Ordering};
        let closure_ran = std::sync::Arc::new(AtomicBool::new(false));
        let closure_ran_clone = closure_ran.clone();
        let pubkey = any_pubkey();
        let mut headers = host_headers();
        headers.append(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Nostr first.token"),
        );
        headers.append(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Nostr second.token"),
        );

        // Closure succeeds → Off mode should admit.
        let outcome = admit_stateless::<_, (), _>(
            &headers,
            || {
                closure_ran_clone.store(true, Ordering::SeqCst);
                Ok(Nip98Proof::new(pubkey, ()))
            },
            &communities(),
            None::<&dyn VerifyAssertion>,
            NipFiMode::Off,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let admission = match outcome {
            Ok(a) => a,
            Err(resp) => panic!(
                "Off mode MUST admit when closure succeeds, even with duplicate auth header; \
                 got {} response",
                resp.status()
            ),
        };
        assert!(
            closure_ran.load(Ordering::SeqCst),
            "NIP-98 closure MUST run in Off mode; cardinality gate must not fire"
        );
        assert_eq!(
            *admission.proven_pubkey(),
            pubkey,
            "proven_pubkey must be the one returned by the closure"
        );
    }

    // ── Characterization: assertion evaluation and key equality ──────────────
    //
    // These pin the HTTP admission half of the shared evaluator contract, so a
    // refactor that moves evaluation or pairing elsewhere cannot change a
    // status, a body, or which step runs first.

    fn bearer_headers(value: &'static str) -> HeaderMap {
        let mut headers = host_headers();
        headers.insert(CLIENT_ATTACHED_HEADER, HeaderValue::from_static(value));
        headers
    }

    fn enforce_outcome(
        headers: &HeaderMap,
        proven: PublicKey,
        verifier: Option<&dyn VerifyAssertion>,
    ) -> Result<NipFiAdmission<()>, Response<Body>> {
        admit_stateless(
            headers,
            || Ok(Nip98Proof::new(proven, ())),
            &communities(),
            verifier,
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits")
    }

    fn denial_parts(outcome: Result<NipFiAdmission<()>, Response<Body>>) -> (StatusCode, Vec<u8>) {
        match outcome {
            Err(resp) => (resp.status(), body_bytes(resp)),
            Ok(_) => panic!("expected a denial"),
        }
    }

    // Pins: verifier errors map through `VerifierError::denial_class` —
    // dependency-unavailable → 503, everything else → 403 evidence rejected.
    // Mutation: mapping every verifier error to EvidenceRejected fails the
    // 503 row.
    #[test]
    fn characterize_http_verifier_error_classes() {
        use buzz_auth::VerifierError;
        let headers = bearer_headers("Bearer a.b.c");
        let rows = [
            (
                VerifierError::KeySourceUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                &b"authorization unavailable\n"[..],
            ),
            (
                VerifierError::StatusWitnessUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                &b"authorization unavailable\n"[..],
            ),
            (
                VerifierError::InvalidSignatureOrClaims,
                StatusCode::FORBIDDEN,
                &b"evidence rejected\n"[..],
            ),
            (
                VerifierError::Expired,
                StatusCode::FORBIDDEN,
                &b"evidence rejected\n"[..],
            ),
        ];
        for (err, status, body) in rows {
            let verifier = ScriptedVerifier::new(Err(err));
            let (got_status, got_body) =
                denial_parts(enforce_outcome(&headers, any_pubkey(), Some(&verifier)));
            assert_eq!(got_status, status, "{err:?}");
            assert_eq!(got_body, body, "{err:?}");
        }
    }

    // Pins: transport extraction runs before the verifier-presence check, so a
    // malformed header with no verifier is 403, not 503.
    // Mutation: checking `verifier.is_none()` before `extract_bearer_token`
    // turns this into 503.
    #[test]
    fn characterize_http_transport_precedes_verifier_presence() {
        let (status, body) =
            denial_parts(enforce_outcome(&bearer_headers("junk"), any_pubkey(), None));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, b"evidence rejected\n");
    }

    // Pins: a claimless assertion (no `nostr_pubkey`) is a pairing denial —
    // 403 authorization denied, byte-identical to a key mismatch. [FI-INV-05]
    // Mutation: treating `None` as a match admits instead.
    #[test]
    fn characterize_http_claimless_assertion_is_authorization_denied() {
        let verifier = ScriptedVerifier::new(Ok(None));
        let (status, body) = denial_parts(enforce_outcome(
            &bearer_headers("Bearer a.b.c"),
            any_pubkey(),
            Some(&verifier),
        ));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, b"authorization denied\n");
    }

    // Pins: a matching assertion is admitted, verified exactly once, and the
    // admission carries the proven key and the verified assertion.
    // Mutation: dropping the assertion from the admission, or verifying twice
    // in the handler path, fails the assertions.
    #[test]
    fn characterize_http_matching_assertion_admits_after_one_verify() {
        let proven = any_pubkey();
        let verifier = ScriptedVerifier::new(Ok(Some(proven)));
        let admission =
            match enforce_outcome(&bearer_headers("Bearer a.b.c"), proven, Some(&verifier)) {
                Ok(a) => a,
                Err(resp) => panic!("matching assertion must admit, got {}", resp.status()),
            };
        assert_eq!(verifier.calls(), 1);
        assert_eq!(*admission.proven_pubkey(), proven);
        assert_eq!(
            admission.assertion().and_then(|a| a.asserted_key()),
            Some(proven)
        );
    }

    /// Verifier answering every call with one fixed assertion.
    struct AgentVerifier(buzz_auth::VerifiedAssertion);

    impl VerifyAssertion for AgentVerifier {
        fn verify_assertion(
            &self,
            _token: &str,
            _community: &buzz_auth::CommunityBinding,
        ) -> Result<buzz_auth::VerifiedAssertion, buzz_auth::VerifierError> {
            Ok(self.0.clone())
        }
    }

    /// One shadow HTTP admission of `agent`, acting for `owner`, judged
    /// against `state`; asserts shadow still admits.
    async fn admit_owned_in_shadow(
        state: &crate::state::AppState,
        agent: PublicKey,
        owner: PublicKey,
    ) {
        let verifier = AgentVerifier(crate::nip_fi_shadow_session::tests::owned_assertion(
            agent, owner,
        ));
        let admission = admit_nip_fi_http::<_, (), _>(
            &AccessSlot::default(),
            &bearer_headers("Bearer a.b.c"),
            || Ok(Nip98Proof::new(agent, ())),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Shadow,
            &AlwaysAdmitStubDenyMap,
            Some(state),
        )
        .await;
        assert!(admission.is_ok(), "shadow admits");
    }

    mod postgres_tests {
        use super::*;
        use buzz_db::Scope;

        // Shadow judges an admitted agent assertion by its token owner, as
        // `enforce_relay_membership` does after admission: a banned token owner
        // or a stored owner other than the token owner records `owner/denied`,
        // a clean owner `admit/admit`, and shadow admits each. A tenant read that
        // fails before the owner is checked records `owner/unavailable`.
        // Mutations: deleting the owner step in `observe_shadow_verdict` records
        // `admit/admit` for every case; collapsing the read failure in
        // `observe_owner` to `None` records `admit/admit` for `TenantReadFails`.
        #[test]
        #[ignore = "requires Postgres"]
        fn shadow_records_token_owner_refusals() {
            #[derive(Clone, Copy, Debug)]
            enum Case {
                CleanOwner,
                BannedOwner,
                OtherStoredOwner,
                TenantReadFails,
            }
            for (case, expected) in [
                (Case::CleanOwner, "admit/admit"),
                (Case::BannedOwner, "owner/denied"),
                (Case::OtherStoredOwner, "owner/denied"),
                (Case::TenantReadFails, "owner/unavailable"),
            ] {
                let records = crate::nip_fi_shadow_session::tests::shadow_records(async {
                    let state = crate::state::tests::test_state_with_database_pool(
                        sqlx::PgPool::connect(&crate::test_support::database_url())
                            .await
                            .expect("connect test database"),
                    )
                    .await;
                    let community = state
                        .db
                        .ensure_configured_community(
                            Scope::Fleet,
                            crate::nip_fi_core::test_support::TEST_HOST,
                        )
                        .await
                        .expect("ensure community")
                        .id;
                    let (agent, owner) = (any_pubkey(), any_pubkey());
                    match case {
                        Case::BannedOwner => state
                            .db
                            .ban_community_member(
                                Scope::Home(community),
                                &owner.to_bytes(),
                                &owner.to_bytes(),
                                None,
                                None,
                            )
                            .await
                            .expect("ban owner"),
                        Case::OtherStoredOwner => {
                            let prior = any_pubkey();
                            for key in [agent, prior] {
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
                                    agent.as_bytes(),
                                    prior.as_bytes()
                                )
                                .await
                                .expect("seed stored owner"));
                        }
                        Case::TenantReadFails => state.db.pool().close().await,
                        Case::CleanOwner => {}
                    }
                    admit_owned_in_shadow(&state, agent, owner).await;
                });
                assert_eq!(records, [expected], "{case:?}");
            }
        }
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn http_final_check_expires_at_delegation_equality_with_live_grant() {
            use crate::nip_fi_core::tests::postgres_tests::Fixture;
            let f = Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .unwrap(),
            )
            .await;
            let agent = nostr::Keys::generate();
            let owner = nostr::Keys::generate();
            f.edit(&owner, true).await;
            let now = Utc::now().timestamp() as u64;
            let end = now + 30;
            let event = buzz_auth::build_delegated_virtual_assertion_event(
                &agent,
                &owner,
                &format!("https://{}", f.host()),
                now,
                now + 60,
                &buzz_auth::default_delegation_conditions(end),
            )
            .unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(
                buzz_auth::CLIENT_ATTACHED_HEADER,
                buzz_auth::encode_virtual_assertion_header(&event)
                    .unwrap()
                    .parse()
                    .unwrap(),
            );
            let deadline = DateTime::from_timestamp(end as i64, 0).unwrap();
            for (at, expected) in [
                (deadline - chrono::Duration::milliseconds(1), Ok(())),
                (deadline, Err(StatusCode::FORBIDDEN)),
            ] {
                let slot = AccessSlot::default();
                let admission = admit_nip_fi_http(
                    &slot,
                    &headers,
                    || Ok(Nip98Proof::new(agent.public_key(), ())),
                    Communities::Relay(&f.state),
                    None,
                    NipFiMode::Enforce,
                    &NoDenyMapConfigured,
                    Some(&f.state),
                );
                let result = FINAL_HTTP_TIME
                    .scope(
                        at,
                        with_resolved_community(Ok(f.resolved(&headers).await), admission),
                    )
                    .await;
                assert_eq!(result.map(drop).map_err(|r| r.status()), expected);
            }
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn http_first_owner_link_requires_the_admitted_generation() {
            use crate::api::relay_members::{
                enforce_relay_membership, stored_owner_link, OwnerLink,
            };
            use crate::nip_fi_core::tests::postgres_tests::Fixture;
            let f = Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .unwrap(),
            )
            .await;
            let tenant = buzz_core::TenantContext::resolved(f.community, f.host());
            let agent = nostr::Keys::generate();
            let key = agent.public_key();
            let owner = f.owner.public_key();
            f.edit(&f.owner, true).await;
            for stale in [true, false] {
                let headers = f.carrier(&agent, Some(&f.owner));
                let slot = AccessSlot::default();
                let admission = with_resolved_community(
                    Ok(f.resolved(&headers).await),
                    admit_nip_fi_http(
                        &slot,
                        &headers,
                        || Ok(Nip98Proof::new(key, ())),
                        Communities::Relay(&f.state),
                        None,
                        NipFiMode::Enforce,
                        &NoDenyMapConfigured,
                        Some(&f.state),
                    ),
                )
                .await
                .map_err(|r| r.status())
                .unwrap();
                if stale {
                    f.edit(&f.owner, false).await;
                    f.edit(&f.owner, true).await;
                }
                let result = enforce_relay_membership(
                    &f.state,
                    &tenant,
                    key.as_bytes(),
                    None,
                    None,
                    admission.token_owner(),
                )
                .await;
                let stored = stored_owner_link(&f.state, f.community, &key, &owner).await;
                if stale {
                    assert_eq!(stored, None);
                    let refusal = result.unwrap_err();
                    assert_eq!(refusal.status(), StatusCode::FORBIDDEN);
                    assert_eq!(
                        refusal.auth_result(),
                        AuthResult::Denied(crate::access::AuthReason::Restricted)
                    );
                } else {
                    assert_eq!(result.ok(), Some(Some(owner)));
                    assert_eq!(stored, Some(OwnerLink::Linked));
                }
            }
        }

        /// HTTP admission replays: verifier success opens a session that ends
        /// in exactly one admission, and a grant removed after verification
        /// but before the shared-storage recheck ends it in a denial.
        /// Mutations: a recheck that ignores storage (`virtual_http_denial`
        /// returning `None`) admits the removed key, which replay rejects;
        /// dropping the allow's record or the drop guard leaves a session
        /// pending; recording no verification loses the session.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn http_admission_replays_and_rechecks_the_grant_after_verification() {
            use crate::nip_fi_core::tests::postgres_tests::Fixture;
            use buzz_conformance::nip_fi::{
                check_fi_trace, Expect, FiAction, FiEvidence, FiStep,
                FiTransport::Http,
                FiVerdict::{Allow, Deny},
            };
            let mut f = Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .expect("connect test database"),
            )
            .await;
            let tracer = f.trace();
            let (client, agent, owner, other) = (
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
            );
            for key in [&client, &owner] {
                f.edit(key, true).await;
            }
            async fn admit(
                f: &Fixture,
                signer: &nostr::Keys,
                owner: Option<&nostr::Keys>,
                proven: &nostr::Keys,
            ) -> Result<(), StatusCode> {
                let (headers, proven) = (f.carrier(signer, owner), proven.public_key());
                let slot = AccessSlot::default();
                let admission = admit_nip_fi_http(
                    &slot,
                    &headers,
                    || Ok(Nip98Proof::new(proven, ())),
                    Communities::Relay(&f.state),
                    None,
                    NipFiMode::Enforce,
                    &NoDenyMapConfigured,
                    Some(&f.state),
                );
                with_resolved_community(Ok(f.resolved(&headers).await), admission)
                    .await
                    .map(drop)
                    .map_err(|response| response.status())
            }
            assert_eq!(
                admit(&f, &client, None, &client).await,
                Ok(()),
                "listed self"
            );
            assert_eq!(
                admit(&f, &agent, Some(&owner), &agent).await,
                Ok(()),
                "listed owner"
            );
            assert_eq!(
                admit(&f, &client, None, &other).await,
                Err(StatusCode::FORBIDDEN),
                "another key's proof"
            );

            // The grant goes between verification and the recheck.
            let (arrived, release) =
                crate::nip_fi_test_hooks::virtual_verify_hook::arm(f.community);
            let (refused, ()) = tokio::join!(admit(&f, &client, None, &client), async {
                arrived.await.expect("verified before the recheck");
                f.edit(&client, false).await;
                release.notify_one();
            });
            assert_eq!(refused, Err(StatusCode::FORBIDDEN), "removed after verify");

            let jsonl: String = tracer
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|step| serde_json::to_string(step).expect("serialize FI step") + "\n")
                .collect();
            println!("\n{jsonl}");
            let trace: Vec<FiStep> = jsonl
                .lines()
                .map(|line| serde_json::from_str(line).expect("decode FI step"))
                .collect();
            let community = format!("https://{}", f.host());
            let verified = Expect {
                kind: "verified",
                verdict: None,
                community: Some(buzz_conformance::OpaqueId(community.clone())),
                transport: Some(Http),
            };
            let admits = |verdict| Expect::at("admit", verdict, &community).on(Http);
            let mut required = vec![verified; 4];
            required.extend([admits(Allow), admits(Allow), admits(Deny), admits(Deny)]);
            check_fi_trace(&trace, &required).expect("HTTP admission trace replays");

            // Each verification is answered once, in order; the mismatched
            // proof is invalid evidence; the removal lands inside the last
            // session.
            let shape: Vec<_> = trace
                .iter()
                .map(|step| match &step.action {
                    FiAction::Admit {
                        verdict, evidence, ..
                    } => format!("admit/{verdict:?}/{evidence:?}"),
                    action => action.kind().to_owned(),
                })
                .collect();
            let valid = |v: &str| format!("admit/{v}/{:?}", FiEvidence::Valid);
            assert_eq!(
                shape,
                [
                    "enable".to_owned(),
                    "grant".into(),
                    "grant".into(),
                    "verified".into(),
                    valid("Allow"),
                    "verified".into(),
                    valid("Allow"),
                    "verified".into(),
                    format!("admit/Deny/{:?}", FiEvidence::Invalid),
                    "verified".into(),
                    "remove".into(),
                    valid("Deny"),
                ]
            );

            // Verifier success alone is not an admission.
            let err = check_fi_trace(&trace[..trace.len() - 1], &[])
                .expect_err("a verified session without an admission");
            assert!(
                format!("{err:?}").contains("never reached a terminal admission"),
                "{err:?}"
            );
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn virtual_client_http_refuses_separate_owner() {
            let f = crate::nip_fi_core::tests::postgres_tests::Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .unwrap(),
            )
            .await;
            let client = nostr::Keys::generate();
            f.edit(&client, true).await;
            let key = client.public_key();
            let tag = buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &key, "").unwrap();
            let mut headers = f.carrier(&client, None);
            headers.insert("x-auth-tag", tag.parse().unwrap());
            let slot = AccessSlot::default();
            let result = with_resolved_community(
                Ok(f.resolved(&headers).await),
                admit_nip_fi_http(
                    &slot,
                    &headers,
                    || Ok(Nip98Proof::new(key, ())),
                    Communities::Relay(&f.state),
                    None,
                    NipFiMode::Enforce,
                    &NoDenyMapConfigured,
                    Some(&f.state),
                ),
            )
            .await;
            assert_eq!(
                result.err().map(|r| r.status()),
                Some(StatusCode::FORBIDDEN)
            );
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn virtual_client_trace_waits_for_agent_owner_verdict() {
            let mut f = crate::nip_fi_core::tests::postgres_tests::Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .unwrap(),
            )
            .await;
            let tracer = f.trace();
            let agent = nostr::Keys::generate();
            f.edit(&f.owner, true).await;
            let headers = f.carrier(&agent, Some(&f.owner));
            with_enforce_verdict(async {
                let slot = AccessSlot::default();
                let _ = with_resolved_community(
                    Ok(f.resolved(&headers).await),
                    admit_nip_fi_http(
                        &slot,
                        &headers,
                        || Ok(Nip98Proof::new(agent.public_key(), ())),
                        Communities::Relay(&f.state),
                        None,
                        NipFiMode::Enforce,
                        &NoDenyMapConfigured,
                        Some(&f.state),
                    ),
                )
                .await
                .map_err(|r| r.status())
                .unwrap();
                owner_refused(DenialClass::AuthorizationDenied, "owner");
            })
            .await;
            use buzz_conformance::nip_fi::{FiAction, FiVerdict};
            assert!(matches!(
                tracer.0.lock().unwrap().last().unwrap().action,
                FiAction::Admit {
                    verdict: FiVerdict::Deny,
                    ..
                }
            ));
        }

        /// A database handle on which only `users` reads fail: its
        /// `search_path` puts a schema first whose `users` is a view that
        /// errors when read, so grant and community reads resolve to
        /// `public`. Returns the pool, an admin pool and the schema.
        async fn owner_read_failing_pool() -> (sqlx::PgPool, sqlx::PgPool, String) {
            let url = crate::test_support::database_url();
            let admin = sqlx::PgPool::connect(&url).await.expect("admin pool");
            let schema = format!("owner_read_fails_{}", uuid::Uuid::new_v4().simple());
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE SCHEMA {schema}; \
                 CREATE VIEW {schema}.users AS \
                 SELECT * FROM public.users WHERE 1 / (SELECT count(*) * 0 FROM public.communities) = 1;"
            )))
            .execute(&admin)
            .await
            .expect("create failing users schema");
            let options = url
                .parse::<sqlx::postgres::PgConnectOptions>()
                .expect("database url")
                .options([("search_path", format!("{schema}, public"))]);
            let pool = sqlx::PgPool::connect_with(options)
                .await
                .expect("failing users pool");
            (pool, admin, schema)
        }

        // HTTP admission reads the proven key's stored owner only for self
        // evidence: a stored owner refuses it, and a failed owner read is
        // `authorization unavailable` while grant reads still succeed. A
        // delegated assertion carries its owner and skips the read.
        // Mutations: passing `None` instead of the stored owner admits the
        // owned self signer; mapping the owner read's `Err` to `Ok(None)`
        // admits on the failing database; reading the owner for delegated
        // assertions too makes the delegated agent unavailable.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn http_virtual_admission_reads_the_stored_owner_for_self_evidence() {
            use crate::nip_fi_core::tests::postgres_tests::Fixture;
            use DenialClass::{AuthorizationDenied, AuthorizationUnavailable};
            let f = Fixture::new(
                sqlx::PgPool::connect(&crate::test_support::database_url())
                    .await
                    .expect("connect test database"),
            )
            .await;
            let (client, owned, agent, owner) = (
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
            );
            for key in [&client, &owned, &owner] {
                f.edit(key, true).await;
            }
            let scope = || Scope::Home(f.community);
            for key in [&owned, &owner] {
                f.state
                    .db
                    .ensure_user(scope(), key.public_key().as_bytes())
                    .await
                    .expect("ensure user");
            }
            assert!(f
                .state
                .db
                .set_agent_owner(
                    scope(),
                    owned.public_key().as_bytes(),
                    owner.public_key().as_bytes()
                )
                .await
                .expect("seed stored owner"));
            let community = Ok(f.resolved(&f.carrier(&client, None)).await);
            let (self_signed, owned_self, delegated) = (
                f.assertion(&client, None).await,
                f.assertion(&owned, None).await,
                f.assertion(&agent, Some(&owner)).await,
            );
            async fn deny(
                state: &crate::state::AppState,
                community: &Result<ResolvedCommunity, DenialClass>,
                assertion: &VerifiedAssertion,
                key: &nostr::Keys,
            ) -> Option<DenialClass> {
                let proof = Nip98Proof::new(key.public_key(), ());
                virtual_http_denial(Some(state), community, assertion, &proof, &HeaderMap::new())
                    .await
            }

            assert_eq!(
                deny(&f.state, &community, &self_signed, &client).await,
                None,
                "unowned self admits"
            );
            assert_eq!(
                deny(&f.state, &community, &owned_self, &owned).await,
                Some(AuthorizationDenied),
                "self evidence from a key with a stored owner is refused"
            );

            let (pool, admin, schema) = owner_read_failing_pool().await;
            let failing = crate::state::tests::test_state_with_database_pool(pool).await;
            assert_eq!(
                deny(&failing, &community, &self_signed, &client).await,
                Some(AuthorizationUnavailable),
                "a failed owner read is unavailable"
            );
            assert_eq!(
                deny(&failing, &community, &delegated, &agent).await,
                None,
                "a delegated assertion skips the owner read"
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                .execute(&admin)
                .await
                .expect("drop failing users schema");
        }
    }

    /// A restoring deny map refuses protected HTTP 503
    /// `authorization unavailable`, never 403 `authorization denied`.
    #[test]
    fn restoring_deny_map_refuses_http_as_unavailable() {
        use buzz_auth::{IssuerCapacity, NipFiDenyMap};
        let (agent, owner) = (any_pubkey(), any_pubkey());
        let verifier = AgentVerifier(crate::nip_fi_shadow_session::tests::owned_assertion(
            agent, owner,
        ));
        let map = NipFiDenyMap::new(
            8,
            vec![IssuerCapacity {
                issuer: "test-issuer".to_owned(),
                capacity: 8,
            }],
        );
        let now = Utc::now();
        map.merge_cross_pod_deny(
            "test-issuer",
            &owner,
            now + chrono::Duration::hours(1),
            || now,
        );
        map.begin_restore();
        let headers = bearer_headers("Bearer a.b.c");
        let refused = admit_stateless(
            &headers,
            || Ok(Nip98Proof::new(agent, ())),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Enforce,
            &map,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let (status, body) = denial_parts(refused);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, b"authorization unavailable\n");
    }

    // Pins: step 7 reads the owner of an agent assertion. With the owner's
    // deny entry live, enforce denies the agent with the deny-map row and
    // shadow records the would-deny; without it, enforce admits and the
    // admission carries the owner. Mutation: dropping the owner arm of
    // `assertion_denied` admits the agent and records an admit.
    #[test]
    fn owner_deny_entry_denies_agent_assertion() {
        use buzz_auth::{IssuerCapacity, NipFiDenyMap};
        let (agent, owner) = (any_pubkey(), any_pubkey());
        let verifier = AgentVerifier(crate::nip_fi_shadow_session::tests::owned_assertion(
            agent, owner,
        ));
        let map = NipFiDenyMap::new(
            8,
            vec![IssuerCapacity {
                issuer: "test-issuer".to_owned(),
                capacity: 8,
            }],
        );
        let headers = bearer_headers("Bearer a.b.c");
        let admit = |mode, map: &NipFiDenyMap| {
            admit_stateless(
                &headers,
                || Ok(Nip98Proof::new(agent, ())),
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                mode,
                map,
            )
            .now_or_never()
            .expect("env resolution never waits")
        };

        let admission = match admit(NipFiMode::Enforce, &map) {
            Ok(admission) => admission,
            Err(resp) => panic!("a clean owner admits its agent, got {}", resp.status()),
        };
        assert_eq!(admission.assertion().and_then(|a| a.owner()), Some(owner));

        let now = Utc::now();
        map.merge_cross_pod_deny(
            "test-issuer",
            &owner,
            now + chrono::Duration::hours(1),
            || now,
        );
        let (status, body) = denial_parts(admit(NipFiMode::Enforce, &map));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, b"authorization denied\n");
        let records = crate::nip_fi_shadow_session::tests::shadow_records(async {
            assert!(admit(NipFiMode::Shadow, &map).is_ok(), "shadow admits");
        });
        assert_eq!(records, ["deny_set/denied"]);
    }

    // Pins: NIP-98 proof runs before assertion extraction. A failed NIP-98
    // proof with a missing assertion header is 401 from the NIP-98 step and
    // the verifier never runs. This is the reverse of NIP-FI.md §Admission
    // procedure. On guarded routes clients still see the spec order, because
    // the router's assertion guard verifies the assertion before the handler.
    // Mutation: moving assertion evaluation ahead of the NIP-98 closure makes
    // the verifier run (call count 1) for a valid-looking header.
    #[test]
    fn characterize_http_nip98_precedes_assertion_evaluation() {
        let verifier = ScriptedVerifier::new(Ok(Some(any_pubkey())));
        let outcome = admit_stateless::<_, (), _>(
            &bearer_headers("Bearer a.b.c"),
            || Err(http_denial(DenialClass::MissingEvidence)),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let (status, body) = denial_parts(outcome);
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, b"authentication required\n");
        assert_eq!(verifier.calls(), 0, "verifier must not run before NIP-98");
    }

    // Pins ruling: in enforce, Host resolution runs before NIP-98 and the
    // assertion. An unmapped or absent Host is 503 with neither step run.
    // Mutation: resolving after the NIP-98 closure makes the closure run.
    #[test]
    fn enforce_unmapped_host_is_503_before_nip98_and_verifier() {
        let mut unmapped = bearer_headers("Bearer a.b.c");
        unmapped.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("other.example"),
        );
        let mut absent = bearer_headers("Bearer a.b.c");
        absent.remove(axum::http::header::HOST);
        for headers in [unmapped, absent] {
            let verifier = ScriptedVerifier::new(Ok(Some(any_pubkey())));
            let closure_ran = std::cell::Cell::new(false);
            let outcome = admit_stateless::<_, (), _>(
                &headers,
                || {
                    closure_ran.set(true);
                    Ok(Nip98Proof::new(any_pubkey(), ()))
                },
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                NipFiMode::Enforce,
                &AlwaysAdmitStubDenyMap,
            )
            .now_or_never()
            .expect("env resolution never waits");
            let Err(resp) = outcome else {
                panic!("expected a denial")
            };
            assert!(
                resp.extensions()
                    .get::<crate::nip_fi_core::UnresolvedHost>()
                    .is_some(),
                "unmapped-host denial must be marked for the trace classifier"
            );
            let (status, body) = denial_parts(Err(resp));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body, b"authorization unavailable\n");
            assert!(
                !closure_ran.get(),
                "NIP-98 must not run for an unmapped Host"
            );
            assert_eq!(verifier.calls(), 0);
        }
    }

    // Pins D8: in shadow, an unmapped or absent Host is admitted exactly as
    // Off — the NIP-98 result passes through and no assertion is attached.
    // Mutation: routing shadow through the enforce path makes this a 503.
    #[test]
    fn shadow_unmapped_host_admits_like_off() {
        let mut unmapped = bearer_headers("Bearer a.b.c");
        unmapped.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("other.example"),
        );
        let mut absent = bearer_headers("Bearer a.b.c");
        absent.remove(axum::http::header::HOST);
        let key = any_pubkey();
        for headers in [unmapped, absent] {
            let admission = admit_stateless::<_, (), _>(
                &headers,
                || Ok(Nip98Proof::new(key, ())),
                &communities(),
                None,
                NipFiMode::Shadow,
                &AlwaysAdmitStubDenyMap,
            )
            .now_or_never()
            .expect("env resolution never waits")
            .expect("shadow admits an unmapped Host");
            assert_eq!(admission.proven_pubkey, key);
            assert!(admission.assertion.is_none());
        }
    }

    // A shadow would-deny names the proven NIP-98 key even when it refuses
    // before the proof step, and `absent` when nothing was proven; an
    // unsigned `X-Pubkey` never counts as proven. Mutation: dropping the
    // proof-key attribution logs `absent` for the unmapped Host.
    #[test]
    fn shadow_would_deny_logs_the_proven_key_or_absent() {
        let key = any_pubkey();
        let mut unmapped = bearer_headers("Bearer a.b.c");
        unmapped.insert(
            axum::http::header::HOST,
            HeaderValue::from_static("other.example"),
        );
        let mut unsigned = axum::http::HeaderMap::new();
        unsigned.insert(
            axum::http::header::HOST,
            HeaderValue::from_static(crate::nip_fi_core::test_support::TEST_HOST),
        );
        unsigned.insert("x-pubkey", HeaderValue::from_str(&key.to_hex()).unwrap());
        let cases = [
            (unmapped, true, "community_unresolved", key.to_hex()),
            (unsigned, false, "missing_proof", "absent".to_owned()),
        ];
        for (headers, proven, reason, pubkey) in cases {
            let ((), lines) = crate::nip_fi_shadow::tests::would_deny_lines(|| {
                let _ = admit_stateless::<_, (), _>(
                    &headers,
                    || {
                        if proven {
                            Ok(Nip98Proof::new(key, ()))
                        } else {
                            crate::api::bridge::verify_bridge_auth_with_options(
                                &crate::access::AccessSlot::default(),
                                &headers,
                                "GET",
                                "u",
                                None,
                                false,
                                false,
                            )
                            .map(|auth| auth.proof(()))
                            .map_err(axum::response::IntoResponse::into_response)
                        }
                    },
                    &communities(),
                    None,
                    NipFiMode::Shadow,
                    &AlwaysAdmitStubDenyMap,
                )
                .now_or_never()
                .expect("env resolution never waits");
            });
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].contains(&format!("reason=\"{reason}\"")),
                "{lines:?}"
            );
            assert!(
                lines[0].contains(&format!("pubkey=\"{pubkey}\"")),
                "{lines:?}"
            );
        }
    }

    // Pins: shadow runs the verifier on a mapped Host yet keeps Off's
    // admission — a verified assertion is never attached, and a NIP-98
    // failure is the legacy error, not a NIP-FI denial. Mutation: attaching
    // the verdict's assertion fails `is_none`; skipping evaluation fails the
    // call count.
    // Pins: with the dev fallback allowed, shadow admits an `X-Pubkey`
    // identity as Off does but records it as a NIP-98 would-deny, never an
    // admit. Mutation: feeding the unsigned proof to the enforce steps
    // records `admit` and calls the verifier.
    #[test]
    fn shadow_never_counts_x_pubkey_as_an_enforce_proof() {
        let key = any_pubkey();
        let verifier = ScriptedVerifier::new(Ok(Some(key)));
        let mut headers = bearer_headers("Bearer a.b.c");
        headers.insert("x-pubkey", HeaderValue::from_str(&key.to_hex()).unwrap());
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let admission = metrics::with_local_recorder(&recorder, || {
            admit_stateless(
                &headers,
                || {
                    crate::api::bridge::verify_bridge_auth_with_options(
                        &crate::access::AccessSlot::default(),
                        &headers,
                        "GET",
                        "u",
                        None,
                        false,
                        false,
                    )
                    .map(|auth| auth.proof(()))
                    .map_err(axum::response::IntoResponse::into_response)
                },
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                NipFiMode::Shadow,
                &AlwaysAdmitStubDenyMap,
            )
            .now_or_never()
            .expect("env resolution never waits")
        })
        .expect("shadow admits the dev fallback like Off");
        assert_eq!(admission.proven_pubkey, key);
        let stages: Vec<String> = recorder
            .snapshotter()
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(k, ..)| {
                k.key()
                    .labels()
                    .find(|l| l.key() == "stage")
                    .map(|l| l.value().to_owned())
            })
            .collect();
        assert_eq!((stages, verifier.calls()), (vec!["nip98".to_owned()], 0));
    }

    #[test]
    fn shadow_evaluates_assertion_without_changing_admission() {
        let key = any_pubkey();
        let verifier = ScriptedVerifier::new(Ok(Some(key)));
        let admission = admit_stateless::<_, (), _>(
            &bearer_headers("Bearer a.b.c"),
            || Ok(Nip98Proof::new(key, ())),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Shadow,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits")
        .expect("shadow admits");
        assert!(admission.assertion.is_none());
        assert_eq!(verifier.calls(), 1);

        let legacy = admit_stateless::<_, (), _>(
            &bearer_headers("Bearer a.b.c"),
            || Err(Response::new(Body::from("legacy"))),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Shadow,
            &AlwaysAdmitStubDenyMap,
        )
        .now_or_never()
        .expect("env resolution never waits");
        let Err(resp) = legacy else {
            panic!("NIP-98 failure must propagate")
        };
        assert_eq!(body_bytes(resp), b"legacy");
    }

    /// Run admission, check it wrote no line itself, and render the line its
    /// note would log.
    fn admit_logged(
        mode: NipFiMode,
        asserted: PublicKey,
        proven: PublicKey,
    ) -> (bool, serde_json::Value) {
        let verifier = ScriptedVerifier::new(Ok(Some(asserted)));
        let slot = AccessSlot::default();
        let (admitted, early) = crate::access::tests::capture(|| {
            admit_nip_fi_http::<_, (), _>(
                &slot,
                &bearer_headers("Bearer a.b.c"),
                || Ok(Nip98Proof::new(proven, ())),
                &communities(),
                Some(&verifier as &dyn VerifyAssertion),
                mode,
                &AlwaysAdmitStubDenyMap,
                None,
            )
            .now_or_never()
            .expect("env resolution never waits")
            .is_ok()
        });
        assert!(early.lines().is_empty(), "admission writes no access line");
        let ((), out) = crate::access::tests::capture(|| slot.emit("/test", 200));
        let mut lines = out.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        (admitted, lines.remove(0))
    }

    // Shadow evaluation of a would-deny (key mismatch) admits and leaves the
    // decision to the caller.
    #[test]
    fn shadow_would_deny_leaves_the_request_undecided() {
        let (admitted, line) = admit_logged(NipFiMode::Shadow, any_pubkey(), any_pubkey());
        assert!(admitted);
        assert_eq!(line["outcome"], "undecided", "{line}");
    }

    // Enforce records a denial, and no decision for an admission (the caller
    // records success once its last check passes).
    #[test]
    fn enforce_records_a_denial_and_leaves_an_admission_undecided() {
        let (admitted, line) = admit_logged(NipFiMode::Enforce, any_pubkey(), any_pubkey());
        assert!(!admitted);
        assert_eq!(line["method"], "nip_fi");
        assert_eq!(line["outcome"], "denied");
        assert_eq!(line["reason"], "key_mismatch");

        let key = any_pubkey();
        let (admitted, line) = admit_logged(NipFiMode::Enforce, key, key);
        assert!(admitted);
        assert_eq!(line["outcome"], "undecided", "{line}");
    }

    /// HTTP NIP-FI admission must capture a monotonic instant without touching
    /// Postgres so a closed writer pool never 503s ordinary HTTP ingress.
    #[tokio::test]
    async fn http_admission_records_monotonic_instant_without_touching_database() {
        let mut state = (*crate::state::tests::test_state().await).clone();
        let closed_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://buzz:buzz@127.0.0.1:1/unused") // sadscan:disable np.postgres.1 -- closed-port test pool
            .expect("lazy pool");
        closed_pool.close().await;
        state.db = buzz_db::Db::from_pool(closed_pool);

        let key = any_pubkey();
        let verifier = ScriptedVerifier::new(Ok(Some(key)));
        let headers = bearer_headers("Bearer a.b.c");
        let admitted = admit_nip_fi_http(
            &crate::access::AccessSlot::default(),
            &headers,
            || Ok(Nip98Proof::new(key, ())),
            &communities(),
            Some(&verifier as &dyn VerifyAssertion),
            NipFiMode::Enforce,
            &AlwaysAdmitStubDenyMap,
            Some(&state),
        )
        .await
        .expect("HTTP admission must never query Postgres");
        assert!(admitted.admitted_at_mono().is_some());
    }
}
