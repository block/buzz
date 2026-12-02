//! axum routers — app (WebSocket + REST), health (K8s probes), metrics (Prometheus).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{ConnectInfo, FromRequest, State, WebSocketUpgrade},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    middleware,
    response::{IntoResponse, Json},
    routing::{get, post, put},
    Router,
};
use serde_json::json;
use tower::ServiceExt;
use tower_http::classify::{
    ClassifiedResponse, ClassifyResponse, NeverClassifyEos, ServerErrorsAsFailures,
    ServerErrorsFailureClass, SharedClassifier,
};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::services::ServeDir;
use tower_http::timeout::{RequestBodyTimeoutLayer, TimeoutBody, TimeoutLayer};
use tower_http::trace::TraceLayer;

use crate::access::{AuthMethod, AuthResult};
use crate::api;
use crate::audio;
use crate::connection::handle_connection;
use crate::metrics::track_metrics;
use crate::nip11::{nip11_response, relay_info_handler};
use crate::nip_fi_core::http_denial;
use crate::readiness::{self, DependencySnapshot, ReadinessReason};
use crate::state::AppState;

// ── NIP-FI fail-closed assertion guard ───────────────────────────────────────
//
// ## Purpose
//
// This middleware is the crypto backstop for NIP-FI route classification.
// It runs *over the entire merged router*: in Enforce or DenyProtected mode,
// any request whose path does not start with a prefix in
// `NIP_FI_EXEMPT_PREFIXES` must carry the
// `Nostr-Federated-Identity: Bearer …` assertion header with a
// cryptographically valid signature — or it is denied before reaching the
// handler.
//
// The handler-level admission authority is `admit_nip_fi_http_on_state` in
// `nip_fi_http.rs`.  Protected handlers call it with a NIP-98 extraction
// closure and it delegates to `admit_nip_fi_http`, which runs NIP-98
// extraction → assertion verify → pairing → deny-map (Enforce) and alone
// constructs a `NipFiAdmission`.  The private constructor does not force a
// handler to make the call.
//
// What is guaranteed: in Enforce, this guard rejects a missing or invalid
// assertion on every non-exempt route; in DenyProtected it returns 503
// without verifying; in Off and Shadow it is transparent.  Key pairing
// (`asserted_key == proven_pubkey`) and the deny map run only in handlers
// that call `admit_nip_fi_http_on_state`.  In Enforce, a handler that omits
// the call and does its own NIP-98 is still subject to the assertion guard,
// but a request with a valid assertion passes without pairing or a deny check.
//
// ## Adding a new route
//
// * **Protected (NIP-98-authenticated):** call `admit_nip_fi_http_on_state`
//   with a NIP-98 extraction closure.  No action needed here.
//
// * **Public / exempt (no NIP-FI requirement):** add the path or prefix to
//   `NIP_FI_EXEMPT_PREFIXES` below.  Failure to do so will deny the route in
//   Enforce mode, which is intentional: the default is DENY; public status is
//   explicit.
//
// ## Relationship to Off and Shadow
//
// Off skips FI policy reads and enforcement. Shadow preserves admission for
// communities whose effective policy is optional and enforces those stored
// Required or inside the enforce-percent cohort. Enforce requires FI everywhere.
//
// ## What this guard checks (and does NOT check)
//
// The guard performs the full offline assertion verification (transport
// extraction + JWT signature + issuer + expiry + claims).  This means:
//
//   • Absent header                         → 401 MissingEvidence
//   • Junk / non-Bearer value               → 403 EvidenceRejected
//   • Repeated / comma-combined fields      → 403 EvidenceRejected
//   • Structurally malformed / bad sig      → 403 EvidenceRejected
//   • Unknown issuer / expired / bad claims → 403 EvidenceRejected
//   • No verifier yet (startup race)        → 503 AuthorizationUnavailable
//   • Cryptographically valid assertion     → forward to handler
//
// The guard does NOT check key pairing or deny-map: those require the NIP-98
// `proven_pubkey` from each handler's closure, which is not available in
// middleware.  `admit_nip_fi_http_on_state` performs the full sequence.
//
// [FI-TRACE-AUTHORITY-UNIFORM] Both the guard and `admit_nip_fi_http_on_state`
// evaluate the assertion through `nip_fi_core.rs`; the guard fires first.

/// Path prefixes that are exempt from NIP-FI assertion enforcement.
///
/// Every route in this relay is NIP-FI-protected by default.  Routes that
/// should NOT require the `Nostr-Federated-Identity` header in Enforce mode
/// MUST appear in this list; omission means the guard denies the route.
///
/// **Matching rules:**
/// - Entries ending with `/` match any path with that prefix (subtree match).
/// - All other entries match exactly (the request path must equal the entry
///   or start with the entry followed by `/`, `?`, or `#`).
///
/// When adding a new public or pre-auth route, add its path or prefix here
/// and include the NIP-FI classification comment in `build_router`.
const NIP_FI_EXEMPT_PREFIXES: &[&str] = &[
    // WebSocket upgrade + NIP-11 relay info (public; WS-NIP-FI governs WS)
    "/",
    // NIP-11 relay info — exact path
    "/info",
    // NIP-05 — exact path
    "/.well-known/nostr.json",
    // K8s / health probes (no auth) — exact paths
    "/health",
    "/_liveness",
    "/_readiness",
    // Pre-membership enrollment door — identity not yet issued
    "/api/invites/claim",
    // Pre-membership policy gate — no NIP-98 principal yet
    "/api/invites/accept-policy",
    // Public policy documents — exact path + subtree
    "/api/join-policy",
    // Webhook trigger — secret-header auth; subtree for /hooks/{id}
    "/hooks/",
    // Huddle audio WebSocket — WS-NIP-FI governs WebSocket; subtree
    "/huddle/",
    // Testbed-only mesh probe — no auth; subtree
    "/_mesh/",
    // Operator admin plane — keypair-in-config auth; subtree
    "/operator/",
    // Admin SPA backend — operator-credential gated; subtree
    "/api/admin/",
    // NIP-FI admin disconnect — authenticated by its own command JWT
    // (`nip-fi-command+jwt` in the same header), which the assertion verifier
    // would reject.  No trailing slash, so the matcher exempts the exact path
    // and its subtree (not `/api/nip-fi/disconnect-extra`); sub-paths are
    // harmless since no routes exist beneath it.
    "/api/nip-fi/disconnect",
    // Static assets served by the SPA fallback; subtree
    "/assets/",
    "/favicon.svg",
    // Invite landing page (SPA) — subtree
    "/invite/",
    // Git web GUI (SPA) — exact + subtree
    "/repos",
    // Internal HMAC/localhost control-plane endpoint for the pre-receive hook.
    // Already protected by `require_localhost` middleware + signed operation
    // payload; does not carry a NIP-FI assertion.  Listed by exact path —
    // sub-paths (if any) are equally harmless since no routes exist there.
    "/internal/git/policy",
];

fn nip_fi_unavailable(slot: &crate::access::AccessSlot) -> axum::response::Response {
    slot.method(AuthMethod::NipFi);
    slot.finish(AuthResult::Denied(
        crate::access::AuthReason::AuthorizationUnavailable,
    ));
    http_denial(buzz_auth::DenialClass::AuthorizationUnavailable)
}

/// Middleware: full offline assertion guard for NIP-FI protected paths.
///
/// Fires before any handler.  In Enforce mode, if the request path is not
/// covered by [`NIP_FI_EXEMPT_PREFIXES`] the guard performs the full offline
/// NIP-FI assertion verification (transport extraction + JWT signature +
/// issuer + expiry + claims) via the relay's `FederatedAssertionVerifier`:
///
/// - Absent header               → 401 `authentication required\n`
/// - Junk / non-Bearer value     → 403 `evidence rejected\n`
/// - Repeated / comma-combined   → 403 `evidence rejected\n`
/// - Bad signature / claims      → 403 `evidence rejected\n`
/// - No verifier (startup race)  → 503 `authorization unavailable\n`
/// - Cryptographically valid     → forward to handler
///
/// A "forgotten gate" handler — one that omits its own
/// `admit_nip_fi_http_on_state` call — cannot admit with an invalidly signed
/// assertion because the guard rejects it here before the handler fires.
/// Only a cryptographically verified assertion reaches the handler; the
/// handler then performs the key pairing and deny-map checks via
/// `admit_nip_fi_http_on_state`.
async fn nip_fi_assertion_guard(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    request: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    if state.config.nip_fi.mode.is_off() || nip_fi_guard_exempts(&state, &request) {
        return next.run(request).await;
    }
    if state.config.nip_fi.mode.denies_unconditionally() {
        return nip_fi_unavailable(&slot);
    }
    let policy = match crate::nip_fi_policy::resolve(&state, request.headers()).await {
        Ok(policy) => policy,
        Err(response) if response.status() == StatusCode::NOT_FOUND => {
            // The authoritative read found no serving policy. Let the route
            // retain its legacy rejection (e.g. Git's credential challenge).
            // The shared admission gate refuses this scope unconditionally;
            // this is never an optional-policy fallback or a data admission.
            let mode = state.config.nip_fi.mode;
            let policy = crate::nip_fi_policy::Policy {
                community_id: uuid::Uuid::nil(),
                mode,
                required: mode.enforces(),
                policy_required: false,

                mapped: false,
            };
            return crate::nip_fi_policy::with_policy(
                policy,
                nip_fi_assertion_guard_with_policy(state, slot, request, next, mode),
            )
            .await;
        }
        Err(response) => {
            slot.method(AuthMethod::NipFi);
            slot.finish(AuthResult::Denied(
                crate::access::AuthReason::AuthorizationUnavailable,
            ));
            if state.config.nip_fi.mode.observes_only() {
                crate::nip_fi_shadow::record_for(
                    "http",
                    crate::nip_fi_shadow::label(&Err(
                        buzz_auth::DenialClass::AuthorizationUnavailable,
                    )),
                    Err(crate::nip_fi_shadow::WouldDeny::new(
                        crate::nip_fi_shadow::Stage::Community,
                        buzz_auth::DenialClass::AuthorizationUnavailable,
                        crate::nip_fi_shadow::UNRESOLVED,
                    )),
                );
            }
            return response;
        }
    };
    if policy.policy_required && state.nip_fi_deny_map.is_none() {
        return nip_fi_unavailable(&slot);
    }
    crate::nip_fi_policy::with_policy(
        policy,
        nip_fi_assertion_guard_with_policy(state, slot, request, next, policy.mode),
    )
    .await
}

async fn nip_fi_assertion_guard_with_policy(
    state: Arc<AppState>,
    slot: crate::access::AccessSlot,
    request: Request<Body>,
    next: middleware::Next,
    mode: buzz_auth::NipFiMode,
) -> axum::response::Response {
    if mode.is_off() {
        return next.run(request).await;
    }

    // DenyProtected: unconditional 503 regardless of assertion presence.
    // (`admit_nip_fi_http_on_state` also does this; the guard is the backstop.)
    // Refusals here end the request before any handler, so the guard logs
    // them; shadow mode refuses nothing and logs nothing.
    if mode.denies_unconditionally() {
        let denial = http_denial(buzz_auth::DenialClass::AuthorizationUnavailable);
        slot.method(AuthMethod::NipFi);
        slot.finish(AuthResult::Denied(
            crate::access::AuthReason::AuthorizationUnavailable,
        ));
        return denial;
    }

    // Shadow resolves exactly as enforce does; enforce hands the binding to
    // the handler's admission, so a request costs one resolution.
    let community = state.nip_fi_communities().resolve(request.headers()).await;
    let verdict = nip_fi_guard_steps(&state, request.headers(), community.as_deref());
    // Shadow: transparent, but the guard's verdict is recorded in enforce's
    // order, ahead of any handler step.
    // The resolved binding rides along so the handler's observed admission
    // rechecks the same deadline enforce does.
    if mode.observes_only() {
        let label = crate::nip_fi_shadow::label(&community);
        let verdict = verdict.map_err(|(would_deny, _)| would_deny);
        let run = crate::nip_fi_http::with_resolved_community(community, next.run(request));
        return crate::nip_fi_shadow::observe_guard(label, verdict, run).await;
    }
    match (verdict, community) {
        (Ok(()), Ok(community)) => {
            let run = crate::nip_fi_http::with_resolved_community(Ok(community), next.run(request));
            crate::nip_fi_http::with_enforce_verdict(run).await
        }
        (Err((deny, result)), community) => {
            let label = crate::nip_fi_shadow::label(&community);
            crate::nip_fi_shadow::record_denial("http", label, deny);
            let denial = if community.is_err() {
                crate::nip_fi_core::community_denial(
                    state.nip_fi_communities(),
                    request.headers(),
                    deny.class,
                )
            } else {
                http_denial(deny.class)
            };
            slot.method(AuthMethod::NipFi);
            slot.finish(guard_result(&request, result));
            denial
        }
        (Ok(()), Err(class)) => {
            let denial = crate::nip_fi_core::community_denial(
                state.nip_fi_communities(),
                request.headers(),
                class,
            );
            slot.method(AuthMethod::NipFi);
            slot.finish(AuthResult::Failed("community_unresolved"));
            denial
        }
    }
}

/// A git request with no credentials at all is git's normal first step,
/// asking for the challenge, so it is logged as `challenged`, not a failure.
fn guard_result(request: &Request<Body>, result: AuthResult) -> AuthResult {
    let bare = !request
        .headers()
        .contains_key(axum::http::header::AUTHORIZATION);
    match result {
        AuthResult::Failed("assertion_missing")
            if bare && request.uri().path().starts_with("/git/") =>
        {
            AuthResult::Challenged
        }
        other => other,
    }
}

/// The guard's enforce steps: the Host must map to a configured community,
/// then the attached assertion must verify offline (transport, then
/// signature, issuer, community, expiry and claims).  A forgotten-gate
/// handler that omits `admit_nip_fi_http_on_state` can only be reached with a
/// cryptographically valid assertion.  Key pairing and deny-map are performed
/// by `admit_nip_fi_http_on_state` in the handler, not here.
/// [FI-TRACE-TRANSPORT-CLOSED] [FI-TRACE-AUTHORITY-UNIFORM]
fn nip_fi_guard_steps(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    community: Result<&buzz_auth::CommunityBinding, &buzz_auth::DenialClass>,
) -> Result<(), (crate::nip_fi_shadow::WouldDeny, AuthResult)> {
    let community = community.map_err(|class| {
        (
            crate::nip_fi_shadow::WouldDeny::new(
                crate::nip_fi_shadow::Stage::Community,
                *class,
                crate::nip_fi_shadow::UNRESOLVED,
            ),
            AuthResult::Failed("community_unresolved"),
        )
    })?;
    crate::nip_fi_core::evaluate_attached_assertion(
        headers,
        community,
        state.nip_fi_verifier.as_deref(),
    )
    .map(drop)
    .map_err(|rejection| {
        (
            crate::nip_fi_shadow::WouldDeny::assertion(rejection),
            rejection.auth_result(),
        )
    })
}

/// Paths the assertion guard never checks.
fn nip_fi_guard_exempts(state: &AppState, request: &Request<Body>) -> bool {
    let path = request.uri().path();

    // Exempt paths bypass the assertion-token check.
    let exempt = NIP_FI_EXEMPT_PREFIXES.iter().any(|pattern| {
        if *pattern == "/" {
            // Exact root match only.
            return path == "/";
        }
        if pattern.ends_with('/') {
            // Subtree match: path must start with this prefix.
            return path.starts_with(pattern);
        }
        // Exact-or-subtree match: path equals the pattern, or path starts
        // with the pattern followed by a path separator or query character.
        // This prevents "/info" from matching "/info-extra".
        if path == *pattern {
            return true;
        }
        if let Some(rest) = path.strip_prefix(pattern) {
            return rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#');
        }
        false
    });

    if exempt {
        return true;
    }

    // Admin SPA document routes are exempt when the request is on the admin
    // host.  The admin SPA serves its own documents at bare paths (`/reports`,
    // `/reports/<id>`, `/feedback`) — the browser navigates there directly.
    // These paths carry no NIP-FI-protected tenant data; the actual data calls
    // go to `/api/admin/v1/...` (already exempt via the `/api/admin/` prefix).
    //
    // The exemption is host-qualified: `/reports` on a tenant host is NOT
    // exempt and stays protected.
    // [FI-TRACE-AUTHORITY-UNIFORM]
    is_admin_spa_path(path) && api::admin::is_admin_host(state, request.headers())
}

/// Idle deadline for an API request body: the longest the relay waits for the
/// *next* body byte before answering `408` and freeing the task. This bounds
/// reception only. Once the whole body has arrived the handler runs with no
/// deadline at all, on purpose: the API write handlers commit to the database
/// and then publish (audit enqueue, fanout, workflow scheduling) inside the
/// same future, and a wall-clock timeout around that future can drop it
/// between the commit and the publish. A replay of the same event is then
/// answered `duplicate:` and the lost audit entry and delivery are never
/// repaired. See `dispatch_persistent_event` in `handlers/event.rs`.
/// API bodies are small JSON documents (≤1 MiB), so a 60s idle bound cannot
/// misfire on a legitimate client; only a withheld body trips it.
const API_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Wall-clock ceiling on receiving an API request body. The idle bound
/// alone leaves one shape open: a client that trickles a byte inside every
/// idle window keeps the pre-auth task and its growing buffer alive for as
/// long as it likes. This ceiling closes that: reception as a whole must
/// finish within it or the request is answered `408`. It covers body
/// reception only; the handler still runs with no deadline (see above). At
/// 1 MiB, 300s means a client slower than about 3.5 KiB/s is refused, which
/// no legitimate API client is.
const API_BODY_RECEPTION_CEILING: Duration = Duration::from_secs(300);

/// Idle deadline for a media request body: the longest the relay waits for
/// the *next* body byte, not a bound on the whole upload. Large uploads over
/// slow links are legitimate (the video auth window is 3600s precisely so
/// they can finish), so media must NOT get a tight wall-clock deadline: a
/// 500 MiB body under such a bound would require a minimum sustained uplink
/// and cut off real slow uploads. A progressing upload delivers a byte well
/// inside 60s and completes as long as its body arrives within
/// [`MEDIA_UPLOAD_CEILING`]; only a withheld body (the parked-task attack)
/// trips this bound.
const MEDIA_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Wall-clock ceiling on receiving a media *upload* body, measured from
/// request arrival. It is enforced only while the handler is still reading
/// body frames: once the last frame is in, the storage writes, upload
/// record, sidecar publish and audit enqueue run with no deadline, so no
/// timer can drop the upload future between a durable write and its
/// publication. 3600s matches the Blossom auth window: an upload still
/// receiving its body past its own auth expiry was dead anyway.
///
/// Named cost: an authed client trickling one byte per <60s never trips the
/// idle bound and holds an upload permit for up to this ceiling, 12x longer
/// than the 300s wall-clock main had before the upload/read split. It is
/// still bounded, and it sits behind Blossom auth, relay membership, 30/min
/// rate limiting and the 2-per-pubkey concurrency cap, so exhausting the
/// global permit pool of 8 requires 4 distinct authorized pubkeys. A hung
/// storage write after the body is complete is not bounded here, as on main;
/// that is a storage-client concern, not a request-reception one.
const MEDIA_UPLOAD_CEILING: Duration = Duration::from_secs(3600);

/// Deadline for media *read* routes (`GET`/`HEAD /media/{sha256_ext}`).
/// These carry no request body, so the idle body timeout is inapplicable —
/// without their own bound, a hung storage read would park a task forever
/// (the same shape as #4424, on the read side). Wall-clock is the correct
/// instrument here: it only covers until response headers are produced — a
/// streaming blob download escapes it once headers are sent, so large/slow
/// downloads are never truncated.
///
/// 300s preserves the read bound these routes already had when the previous
/// shared media deadline shipped — splitting uploads off must not silently
/// tighten reads. It also covers the multi-call pre-header path: the read
/// handler awaits several *sequential* storage calls before headers (sidecar
/// MIME read, ext cross-check, HEAD, then GET/range), each independently
/// allowed up to 60s by rust-s3's per-call default, so a 60s request
/// deadline could cancel a sequence whose individual calls are all within
/// their own dependency budgets.
const MEDIA_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// Apply a sub-router's request-body limit with a wall-clock deadline
/// **outside** it. On expiry the client receives an empty `504 Gateway
/// Timeout` ([`TimeoutLayer::with_status_code`]) and the service future is
/// dropped wherever it is. `504`, not `408`: nothing here waits on the
/// client, so a stall is the relay's storage dependency not answering, and
/// `408` is reserved for a client that did not deliver its body in time.
///
/// Because the future is dropped, this is only safe for routes that mutate
/// nothing: it wraps the media *read* routes, whose handlers await storage
/// reads and nothing else. Do NOT put it around a router that commits and
/// then publishes (the API router uses [`with_body_reception_guard`]) or
/// around media uploads (see [`with_media_body_guards`]). The admin router,
/// git policy router, SPA fallback, and health listener are not routed
/// through any of these helpers, and header-read deadlines before routing
/// remain open (#4424).
fn with_request_deadline<S>(router: Router<S>, body_limit: usize, timeout: Duration) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(RequestBodyLimitLayer::new(body_limit))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            timeout,
        ))
}

/// Wrap a request body so that a wall-clock `ceiling`, measured from now,
/// bounds its *reception*: if the ceiling elapses while a frame is still
/// being awaited, the next poll yields a [`buzz_media::BodyDeadlineError`]
/// (classified as `408` at every consumption path). The deadline is checked
/// only when the body is polled, so once a handler has read the last frame
/// nothing can interrupt it. This is the one timing primitive both the API
/// guard and the media upload guard use for their ceilings, precisely
/// because it can never cancel a handler future.
///
/// Implemented over `into_data_stream`, so trailers are dropped; no request
/// body the relay reads carries trailers. Frame-level data and errors pass
/// through unchanged.
fn with_reception_deadline(body: Body, ceiling: Duration) -> Body {
    Body::from_stream(ReceptionDeadlineStream {
        inner: body.into_data_stream(),
        deadline: Box::pin(tokio::time::sleep(ceiling)),
    })
}

/// The stream behind [`with_reception_deadline`].
struct ReceptionDeadlineStream {
    inner: axum::body::BodyDataStream,
    deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
}

impl futures_util::Stream for ReceptionDeadlineStream {
    type Item = Result<bytes::Bytes, axum::BoxError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        if self.deadline.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Some(Err(Box::new(buzz_media::BodyDeadlineError))));
        }
        std::pin::Pin::new(&mut self.inner)
            .poll_next(cx)
            .map(|next| next.map(|result| result.map_err(Into::into)))
    }
}

/// Bound the API router's request-body *reception* without ever bounding its
/// handlers. The middleware collects the whole body up front under an idle
/// deadline ([`TimeoutBody`], reset on every frame), a wall-clock reception
/// `ceiling` ([`with_reception_deadline`]) and a byte limit; it answers `408`
/// for a body that does not arrive in time and `413` for an oversized one
/// before any handler runs, and hands a fully buffered body to the handler.
/// A `Content-Length` over the limit is refused without reading a byte, as
/// [`RequestBodyLimitLayer`] did before this guard replaced it. Every API
/// write handler extracts its body in full (`Bytes`, or `Json` for the mesh
/// demo echo), so this changes nothing about what they see; what it changes
/// is that no future holding a committed-but-unpublished event can be
/// dropped by a timer (see [`API_BODY_IDLE_TIMEOUT`]).
///
/// The parked-socket attack from #4424 (valid headers, body never sent) is
/// closed here for the API router: the task is freed at the idle bound, and
/// a trickled body is freed at the ceiling. A slow handler after a complete
/// body is left alone, which is the property the tests below pin.
fn with_body_reception_guard<S>(
    router: Router<S>,
    body_limit: usize,
    idle_timeout: Duration,
    ceiling: Duration,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.layer(middleware::from_fn(
        move |request: Request<Body>, next: middleware::Next| {
            receive_request_body(idle_timeout, ceiling, body_limit, request, next)
        },
    ))
}

/// The body of [`with_body_reception_guard`]: refuse a declared oversize,
/// buffer under both deadlines, classify, then run.
async fn receive_request_body(
    idle_timeout: Duration,
    ceiling: Duration,
    body_limit: usize,
    request: Request<Body>,
    next: middleware::Next,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let declared_oversize = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|declared| declared > body_limit);
    if declared_oversize {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let guarded = Body::new(TimeoutBody::new(
        idle_timeout,
        with_reception_deadline(body, ceiling),
    ));
    match axum::body::to_bytes(guarded, body_limit).await {
        Ok(bytes) => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
        Err(error) => match buzz_media::classify_body_error(&error) {
            buzz_media::BodyErrorKind::Timeout => StatusCode::REQUEST_TIMEOUT.into_response(),
            buzz_media::BodyErrorKind::LengthLimit => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            buzz_media::BodyErrorKind::Other => StatusCode::BAD_REQUEST.into_response(),
        },
    }
}

/// Apply the media *upload* sub-router's request-body limit plus two
/// reception deadlines: an **idle-based** body timeout
/// ([`RequestBodyTimeoutLayer`]) that resets on every body frame, so a
/// slow-but-progressing upload completes while a withheld body fails closed,
/// and a wall-clock reception `ceiling` ([`with_reception_deadline`]) that
/// bounds how long a trickling client can hold the upload permit. Neither
/// synthesizes a response or drops the handler: both surface as a body read
/// error ([`tower_http::timeout::TimeoutError`] or
/// [`buzz_media::BodyDeadlineError`] in the source chain), which
/// `upload_blob` maps to `408 Request Timeout` at every body-consumption path
/// (see [`buzz_media::classify_body_error`]). Once the handler has read the
/// last frame no timer exists, so the storage writes, upload record, sidecar
/// publish and audit enqueue cannot be cancelled mid-way.
///
/// Uploads and reads are two different timeout semantics: media *read* routes
/// take a separate, tight [`with_request_deadline`] instead — do not route
/// them through this helper, whose ceiling is sized for a 500 MiB slow
/// upload.
///
/// Layer order (outermost first): reception ceiling, idle body timeout, body
/// limit — so the handler polls `Limited<TimeoutBody<DeadlineBody>>`. All
/// three guards apply to the body the handler actually reads, and an
/// oversized `Content-Length` is still rejected up front with `413` by the
/// limit layer.
pub(crate) fn with_media_body_guards<S>(
    router: Router<S>,
    body_limit: usize,
    idle_timeout: Duration,
    ceiling: Duration,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router
        .layer(RequestBodyLimitLayer::new(body_limit))
        .layer(RequestBodyTimeoutLayer::new(idle_timeout))
        .layer(middleware::from_fn(
            move |request: Request<Body>, next: middleware::Next| async move {
                next.run(request.map(|body| with_reception_deadline(body, ceiling)))
                    .await
            },
        ))
}

/// Build the axum [`Router`] with all relay routes, middleware, and CORS configuration.
///
/// Pure Nostr protocol: WebSocket (NIP-01), HTTP bridge (NIP-98), media (Blossom),
/// git (smart HTTP), NIP-05, and health probes.
pub fn build_router(state: Arc<AppState>) -> Router {
    build_router_with_api_body_budgets(state, API_BODY_IDLE_TIMEOUT, API_BODY_RECEPTION_CEILING)
}

/// [`build_router`] with the API router's body-reception budgets injected, so
/// tests can drive the production route table and guard attachment with
/// millisecond deadlines instead of sleeping for the production constants.
/// Every other layer, route and limit is identical to [`build_router`].
fn build_router_with_api_body_budgets(
    state: Arc<AppState>,
    api_body_idle_timeout: Duration,
    api_body_reception_ceiling: Duration,
) -> Router {
    let media_body_limit = state
        .config
        .media
        .max_image_bytes
        .max(state.config.media.max_video_bytes) as usize;
    // Uploads and reads carry different timeout semantics, so the media
    // router is split by route class before merging: uploads get body
    // guards + a generous ceiling; body-less reads get a tight wall-clock
    // deadline (see the constants above for why neither fits the other).
    let media_upload_router = Router::new()
        .route("/upload", put(api::media::upload_blob))
        .route("/media/upload", put(api::media::upload_blob));
    let media_upload_router = with_media_body_guards(
        media_upload_router,
        media_body_limit,
        MEDIA_BODY_IDLE_TIMEOUT,
        MEDIA_UPLOAD_CEILING,
    );
    let media_read_router = Router::new().route(
        "/media/{sha256_ext}",
        get(api::media::get_blob).head(api::media::head_blob),
    );
    let media_read_router =
        with_request_deadline(media_read_router, media_body_limit, MEDIA_READ_TIMEOUT);
    let media_router = media_upload_router
        .merge(media_read_router)
        .with_state(state.clone());

    let git_router = api::git::git_router(state.clone());

    let git_policy_router = api::git::git_policy_router(state.clone());

    let admin_enabled = state.config.admin.is_some();
    let admin_web_dir = state
        .config
        .admin
        .as_ref()
        .and_then(|config| config.web_dir.clone());
    let admin_router = admin_enabled
        .then(|| Router::new().nest("/api/admin/v1", api::admin::router(state.clone())));

    // Unmounted when disabled, so every /buzz/v1 path answers exactly as it
    // did before the accessory API existed.
    let accessory_router = state
        .config
        .buzz_v1_enabled
        .then(|| Router::new().nest(api::buzz_v1::BASE_PATH, api::buzz_v1::router(state.clone())));

    let api_router = Router::new()
        // WebSocket + NIP-11
        .route("/", get(nip11_or_ws_handler))
        .route("/info", get(relay_info_handler))
        .route("/.well-known/nostr.json", get(api::nip05::nostr_nip05))
        // Health endpoints
        .route("/health", get(health_handler))
        .route("/_liveness", get(liveness_handler))
        .route("/_readiness", get(public_readiness_handler))
        // Nostr HTTP bridge (NIP-98 auth)
        .route("/events", post(api::bridge::submit_event))
        .route("/query", post(api::bridge::query_events))
        .route("/count", post(api::bridge::count_events))
        // Relay-owned third-party GIF metadata proxy (NIP-98 auth).
        .route(api::gifs::SEARCH_PATH, post(api::gifs::search))
        .route(api::gifs::SHARE_PATH, post(api::gifs::share))
        // Profile search over `name` and `display_name` only (NIP-98 auth).
        .route(api::profiles::SEARCH_PATH, post(api::profiles::search))
        .route(
            "/workflows/{workflow_id}/runs",
            get(api::workflows::workflow_runs),
        )
        .route(
            "/workflows/{workflow_id}/runs/{run_id}/approvals",
            get(api::workflows::run_approvals),
        )
        .route(
            "/operator/communities",
            get(api::operator::list_owned_communities).post(api::operator::provision_community),
        )
        .route(
            "/operator/communities/joined",
            get(api::operator::list_joined_communities),
        )
        .route(
            "/operator/listener/pubkeys",
            post(api::operator::register_listener_pubkeys)
                .delete(api::operator::remove_listener_pubkeys),
        )
        .route(
            "/operator/communities/archive",
            post(api::operator::archive_community),
        )
        .route(
            "/operator/communities/unarchive",
            post(api::operator::unarchive_community),
        )
        .route(
            "/operator/communities/delete",
            post(api::operator::delete_community),
        )
        .route(
            "/operator/communities/availability",
            get(api::operator::community_availability),
        )
        .route(
            "/operator/communities/nip-fi-binding",
            get(api::operator::community_nip_fi_binding),
        )
        .route(
            "/operator/communities/nip-fi-policy",
            get(api::operator::community_nip_fi_policy_status)
                .post(api::operator::set_community_nip_fi_policy),
        )
        .route(
            "/operator/communities/transfer",
            post(api::operator::transfer_community),
        )
        .route(
            "/operator/communities/invites",
            post(api::operator::mint_community_invite),
        )
        // Relay invites: mint/list (owner/admin), revoke (admin or creator) + claim (membership-gate exempt)
        .route(
            "/api/invites",
            post(api::invites::mint_invite).get(api::invites::list_invites),
        )
        .route("/api/invites/revoke", post(api::invites::revoke_invite))
        .route("/api/join-policy", get(api::invites::join_policy))
        // Policy documents as standalone pages — desktop opens these in the
        // system browser instead of rendering the Markdown in-app.
        .route(
            "/api/join-policy/terms",
            get(api::invites::join_policy_terms),
        )
        .route(
            "/api/join-policy/privacy",
            get(api::invites::join_policy_privacy),
        )
        .route(
            "/api/invites/accept-policy",
            post(api::invites::accept_policy),
        )
        .route("/api/invites/claim", post(api::invites::claim_invite))
        // NIP-FI admin command API — authenticated by signed command JWT,
        // NOT by NIP-98.  Self-contained auth inside the handler.
        .route("/api/nip-fi/disconnect", post(api::nip_fi::disconnect))
        // Moderation queue reads (NIP-98 auth + mod-authz gate, L6)
        .route("/moderation/reports", get(api::bridge::moderation_reports))
        .route("/moderation/audit", get(api::bridge::moderation_audit))
        .route(
            "/moderation/restricted",
            get(api::bridge::moderation_restricted),
        )
        // Webhook trigger (secret-authenticated, no NIP-98)
        .route("/hooks/{id}", post(api::bridge::workflow_webhook))
        // Mesh demo echo probe — testbed-only; 404 unless BUZZ_MESH=on and
        // BUZZ_MESH_DEMO_ECHO=on (see api::mesh_demo).
        .route("/_mesh/demo/echo", post(api::mesh_demo::demo_echo))
        // Huddle audio WebSocket route
        .route(
            "/huddle/{channel_id}/audio",
            get(audio::handler::ws_audio_handler),
        );
    // Reject request bodies larger than 1 MB to prevent resource exhaustion,
    // and bound body *reception* so a withheld body cannot park a task. Only
    // reception is bounded: once the body is buffered, the handler (and a
    // WebSocket upgrade or established session) runs with no deadline.
    let api_router = with_body_reception_guard(
        api_router,
        1024 * 1024,
        api_body_idle_timeout,
        api_body_reception_ceiling,
    )
    .with_state(state.clone());

    // Merge — each sub-router carries its own body limit.
    // Metrics → Trace → CORS applied once over the combined router.
    let mut merged = api_router
        .merge(media_router)
        .merge(git_router)
        .merge(git_policy_router);
    for optional in [accessory_router, admin_router].into_iter().flatten() {
        merged = merged.merge(optional);
    }

    // Serve both bundles from one fallback. The admin host is checked first so
    // it can never fall through to the public web bundle.
    let web_dir = state.config.web_dir.clone();
    if admin_web_dir.is_some() || web_dir.is_some() {
        let admin_index = admin_web_dir.as_ref().map(|dir| dir.join("index.html"));
        let admin_files = admin_web_dir.map(ServeDir::new);
        let web_index = web_dir.as_ref().map(|dir| dir.join("index.html"));
        let web_files = web_dir.map(ServeDir::new);
        let serve_git_web_gui = state.config.serve_git_web_gui;
        let fallback_state = state.clone();
        let spa_fallback = tower::service_fn(move |req: axum::extract::Request| {
            let admin_index = admin_index.clone();
            let admin_files = admin_files.clone();
            let web_index = web_index.clone();
            let web_files = web_files.clone();
            let state = fallback_state.clone();
            async move {
                let path = req.uri().path();
                let admin_host = api::admin::is_admin_host(&state, req.headers());
                if admin_host {
                    if let (Some(index), Some(files)) = (admin_index, admin_files) {
                        if is_admin_static_path(path) {
                            return files
                                .oneshot(req)
                                .await
                                .map(|response| with_admin_csp(response.into_response()));
                        }
                        if is_admin_spa_path(path) {
                            return Ok(with_admin_csp(read_spa_index(&index).await));
                        }
                    }
                    return Ok(with_admin_csp(StatusCode::NOT_FOUND.into_response()));
                }

                if let (Some(index), Some(files)) = (web_index, web_files) {
                    if path.starts_with("/assets/") {
                        return files.oneshot(req).await.map(IntoResponse::into_response);
                    }
                    if is_invite_landing_path(path) {
                        return Ok(crate::invite_preview::response(
                            &index,
                            &state.config.relay_url,
                            state.as_ref(),
                            req.headers()
                                .get(axum::http::header::HOST)
                                .and_then(|host| host.to_str().ok())
                                .unwrap_or(""),
                        )
                        .await);
                    }
                    if should_serve_spa(path, serve_git_web_gui) {
                        return Ok(read_spa_index(&index).await);
                    }
                }
                Ok(StatusCode::NOT_FOUND.into_response())
            }
        });
        merged = merged.fallback_service(spa_fallback);
    }

    merged
        .layer(middleware::from_fn_with_state(
            state.clone(),
            nip_fi_assertion_guard,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::single_community::admit_request,
        ))
        .layer(middleware::from_fn(track_metrics))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::access::http_access_log,
        ))
        .layer(http_trace_layer())
        .layer(build_cors_layer(&state.config.cors_origins))
        // Outside all rejection-producing layers, including the API body limit.
        .layer(middleware::from_fn(api::operator::no_store_policy_response))
}

type MakeHttpSpan = fn(&Request<Body>) -> tracing::Span;

fn http_trace_layer() -> TraceLayer<SharedClassifier<RelayResponseClassifier>, MakeHttpSpan> {
    TraceLayer::new(SharedClassifier::new(RelayResponseClassifier))
        .make_span_with(make_http_span as MakeHttpSpan)
}

/// tower-http's server-errors-as-failures rule, except that an enforce
/// denial for a Host that maps to no community is not a failure. Probes of
/// unserved hosts (for example an external scanner) would otherwise log one
/// `tower_http::trace::on_failure` error per request.
#[derive(Clone, Copy, Debug)]
struct RelayResponseClassifier;

impl ClassifyResponse for RelayResponseClassifier {
    type FailureClass = ServerErrorsFailureClass;
    type ClassifyEos = NeverClassifyEos<ServerErrorsFailureClass>;

    fn classify_response<B>(
        self,
        res: &axum::http::Response<B>,
    ) -> ClassifiedResponse<Self::FailureClass, Self::ClassifyEos> {
        if res
            .extensions()
            .get::<crate::nip_fi_core::UnresolvedHost>()
            .is_some()
        {
            return ClassifiedResponse::Ready(Ok(()));
        }
        ServerErrorsAsFailures::new().classify_response(res)
    }

    fn classify_error<E>(self, error: &E) -> Self::FailureClass
    where
        E: std::fmt::Display + 'static,
    {
        ServerErrorsAsFailures::new().classify_error(error)
    }
}

fn make_http_span(request: &Request<Body>) -> tracing::Span {
    tracing::info_span!(
        target: "buzz_relay",
        "http.request",
        otel.kind = "server",
        http.request.method = %request.method(),
    )
}

/// Whether the SPA fallback answers `req` with a document or static file
/// (whatever the status), under the same host and config conditions it
/// serves them. Only meaningful for a request that matched no route.
pub(crate) fn is_document_request(state: &AppState, req: &Request<Body>) -> bool {
    let path = req.uri().path();
    if api::admin::is_admin_host(state, req.headers()) {
        let admin_bundle = state
            .config
            .admin
            .as_ref()
            .is_some_and(|config| config.web_dir.is_some());
        return admin_bundle && (is_admin_static_path(path) || is_admin_spa_path(path));
    }
    state.config.web_dir.is_some()
        && (path.starts_with("/assets/") || should_serve_spa(path, state.config.serve_git_web_gui))
}

pub(crate) fn is_admin_spa_path(path: &str) -> bool {
    path == "/"
        || path == "/reports"
        || path.starts_with("/reports/")
        || path == "/feedback"
        || path.starts_with("/feedback/")
}

/// Files served from the admin bundle directory verbatim. `/assets/*` is the
/// hashed Vite output; `/favicon.svg` is the one root-level file the bundle
/// emits and the document links. Everything else on the admin host is a 404 —
/// the directory is not browsable.
pub(crate) fn is_admin_static_path(path: &str) -> bool {
    path.starts_with("/assets/") || path == "/favicon.svg"
}

fn is_invite_landing_path(path: &str) -> bool {
    path.strip_prefix("/invite/")
        .is_some_and(|code| !code.is_empty() && !code.contains('/'))
}

fn should_serve_spa(path: &str, serve_git_web_gui: bool) -> bool {
    is_invite_landing_path(path) || (serve_git_web_gui && is_git_web_gui_path(path))
}

fn is_git_web_gui_path(path: &str) -> bool {
    path == "/" || path == "/repos" || path.starts_with("/repos/")
}

async fn read_spa_index(index: &std::path::Path) -> axum::response::Response {
    match tokio::fs::read(index).await {
        Ok(body) => axum::response::Html(body).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The admin dashboard holds the operator token in `sessionStorage`, so its
/// documents and assets are locked to same-origin code with no framing. `blob:`
/// images are required: attachments are fetched with the token and rendered
/// from object URLs. Applied only to the admin host — the public bundle keeps
/// its own headers.
#[rustfmt::skip]
const ADMIN_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

fn with_admin_csp(mut response: axum::response::Response) -> axum::response::Response {
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(ADMIN_CSP),
    );
    response
}

/// Serve the admin bundle's `index.html` for a browser request to `/`. Any
/// non-HTML request to the admin authority is a 404: the relay protocol is not
/// exposed there.
async fn admin_spa_document(state: &AppState, accept: &str) -> axum::response::Response {
    let index = state
        .config
        .admin
        .as_ref()
        .and_then(|config| config.web_dir.as_ref())
        .filter(|_| accept.contains("text/html"))
        .map(|dir| dir.join("index.html"));
    match index {
        Some(index) => read_spa_index(&index).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Build the health-only router for K8s probes (port 8080 in CAKE).
///
/// No metrics middleware, no auth, no CORS, no body limit.
pub fn build_health_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/_liveness", get(liveness_handler))
        .route("/_readiness", get(kubernetes_readiness_handler))
        .route("/_status", get(status_handler))
        .route("/_mesh", get(mesh_status_handler))
        .with_state(state)
}

/// Content-negotiated: NIP-11 JSON for plain HTTP, WebSocket upgrade otherwise.
async fn nip11_or_ws_handler(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> impl IntoResponse {
    let addr = req
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0)
        .unwrap_or_else(|| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
    let client_ip = crate::access::client_ip(&headers, state.config.client_ip_header.as_ref());

    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // `/` is an explicit relay route, so it never reaches the SPA fallback.
    // Short-circuit the exact admin authority here and never let it serve the
    // public web bundle, NIP-11 document, or WebSocket endpoint.
    if api::admin::is_admin_host(&state, &headers) {
        return with_admin_csp(admin_spa_document(&state, accept).await);
    }

    if accept.contains("application/nostr+json") {
        return nip11_response(&state, raw_host).await;
    }

    // NIP-FI assertion gate at WebSocket upgrade.
    //
    // Strategy: belt-and-suspenders. Two fire-points cover the two ways an
    // HTTP request can become a WebSocket upgrade request on this handler:
    //
    // HTTP/1.1 path (RFC 6455, currently the only live WebSocket path):
    // detected by the `Upgrade: websocket` + `Connection: Upgrade` header pair.
    // The gate fires BEFORE `WebSocketUpgrade::from_request` so denial is
    // returned on the raw HTTP connection. This also keeps the gate independently
    // testable via tower `oneshot` (which provides no real hyper `OnUpgrade`
    // extension and would cause the extractor to return
    // `ConnectionNotUpgradable`).
    //
    // HTTP/2 extended-CONNECT (latent — workspace Axum does not enable
    // `http2`; the `/` route uses `get()` and Axum requires CONNECT routing
    // for h2 WebSockets): gated by the same pre-bind predicate. The gate inside
    // `Ok(ws)` below is a backstop for any shape the predicate misses. [F3-H2-GATE]
    //
    // Together these two fire-points ensure that every shape the extractor
    // accepts is also gated — no hand-rolled predicate can diverge from the
    // extractor's accepted shapes when `http2` is eventually enabled.
    //
    // No-tenant-lookup invariant: the active HTTP/1.1 fire-point runs before
    // `bind_community`, so denied h1 upgrades skip the tenant lookup (a
    // resolver cache miss still costs one bounded binding lookup)
    // [FI-TRACE-TRANSPORT-CLOSED], and tests that assert 401/503 are not
    // pre-empted by a 404 from an unseeded DB. The `Ok(ws)` backstop runs after
    // `bind_community`; it is unreachable until `http2` is enabled.
    //
    // Keying on the header pair (not on `Accept`) means an HTML Accept header
    // on a real WS upgrade is still gated correctly.
    let (
        upgrade_checked,
        mut nip_fi_assertion,
        shadow_assertion,
        mut nip_fi_deadline,
        mut shadow_line,
    ) = {
        let is_h1_ws_upgrade = headers
            .get(axum::http::header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false)
            && headers
                .get(axum::http::header::CONNECTION)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    // Connection header is a comma-separated token list; per RFC 7230
                    // each token is case-insensitive. A genuine WS upgrade carries
                    // "Upgrade" (or "keep-alive, Upgrade") as a Connection token.
                    v.split(',')
                        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
                })
                .unwrap_or(false);
        // HTTP/2 extended-CONNECT (RFC 8441), latent until Axum's `http2` is
        // enabled. Gated here too so an unmapped Host gets 503 before the
        // tenant lookup's 404, matching h1 and audio. [F3-H2-GATE]
        let is_h2_ws_connect = req.version() == axum::http::Version::HTTP_2
            && req.method() == axum::http::Method::CONNECT;
        if is_h1_ws_upgrade || is_h2_ws_connect {
            use crate::nip_fi_session::NipFiWsRoute::Root;
            use crate::nip_fi_upgrade::check_nip_fi_at_upgrade;
            let mode = crate::nip_fi_policy::mode(&state, &headers).await;
            let verifier = state.nip_fi_verifier.as_deref();
            let communities = state.nip_fi_communities();
            match check_nip_fi_at_upgrade(&slot, Root, &headers, communities, verifier, mode)
                .await
                .into_assertions()
            {
                Ok((assertion, shadow, deadline, line)) => {
                    (true, assertion, shadow, deadline, line)
                }
                Err(resp) => return (*resp).into_response(),
            }
        } else {
            // Not a WS upgrade shape — a NIP-11 request or a plain browser GET.
            // The `Ok(ws)` arm below backstops any extractor-accepted shape this
            // predicate misses. [F3-H2-GATE]
            (false, None, None, Default::default(), None)
        }
    };

    // S4 deny-map early-bounce check: runs after assertion validation, before bind_community.
    //
    // This is an OPTIMIZATION (early HTTP bounce), not the correctness mechanism.
    // Correctness is enforced in step 6 of the spec (NIP-FI.md:217-233):
    // NIP-42 proof → key equality → register proven k → deny check → admit.
    // That normative sequence runs in handlers/auth.rs after set_authenticated_pubkey.
    //
    // This pre-upgrade check provides a cheap bounce for keys already in the deny
    // map before the connection is upgraded — needs no DB read and rejects before
    // tungstenite hands the socket to the application. It is NOT race-free against
    // a concurrent disconnect (the session isn't registered yet), which is why the
    // normative post-registration check in auth.rs is the correctness gate.
    //
    // Off-mode: `nip_fi_deny_map` is `None` → the entire block is a no-op;
    // `asserted_key` is `None` → no key to check → pass through.
    // [FI-TRACE-DENY-SET]
    if let Some(assertion) = &nip_fi_assertion {
        if let Some(deny_map) = state.nip_fi_deny_map.as_deref() {
            if let Some(refusal) =
                crate::nip_fi_core::assertion_denied(deny_map, assertion, chrono::Utc::now())
            {
                crate::nip_fi_shadow::record_denial(
                    "ws",
                    crate::nip_fi_shadow::enforce_label(&state, raw_host),
                    refusal,
                );
                return http_denial(refusal.class).into_response();
            }
        }
    }
    let mut shadow_assertion = shadow_assertion.filter(|(a, c)| {
        !crate::nip_fi_shadow_session::upgrade_denied(&state, &c.shadow_label(), a)
    });

    // Row zero: bind the connection to its community from the request host
    // BEFORE the WebSocket upgrade, so no frame is ever read on an unbound
    // connection. The host is the authoritative selector; an unmapped host or a
    // lookup failure fails closed with a generic rejection — never a default
    // tenant. NIP-11 above resolves host policy independently and fails closed
    // when that policy cannot be loaded.
    //
    // The NIP-FI upgrade gate runs above (before bind_community) so denied
    // upgrades skip the tenant lookup; the `Ok(ws)` backstop runs below.
    let (tenant, bound_mode) = match crate::nip_fi_policy::bind_for_upgrade(&state, raw_host).await
    {
        Ok(binding) => binding,
        Err(response) => return response,
    };
    // An initially missing/optional host may have become required while the
    // early gate awaited. Only the policy read with the bound row authorizes
    // this socket; a shadow observation is not an enforced admission.
    if upgrade_checked
        && bound_mode.restricts()
        && (nip_fi_assertion.is_none() || bound_mode.denies_unconditionally())
    {
        match crate::nip_fi_upgrade::check_nip_fi_at_upgrade(
            &slot,
            crate::nip_fi_session::NipFiWsRoute::Root,
            &headers,
            state.nip_fi_communities(),
            state.nip_fi_verifier.as_deref(),
            bound_mode,
        )
        .await
        .into_assertions()
        {
            Ok(assertions) => {
                (
                    nip_fi_assertion,
                    shadow_assertion,
                    nip_fi_deadline,
                    shadow_line,
                ) = assertions
            }
            Err(response) => return (*response).into_response(),
        }
    }
    // The tenant lookup awaited since the community resolved; a snapshot
    // that went stale meanwhile accepts no socket.
    if let Err(class) = nip_fi_deadline.check() {
        crate::nip_fi_upgrade::record_stale(
            crate::nip_fi_session::NipFiWsRoute::Root,
            crate::nip_fi_shadow::enforce_label(&state, raw_host),
            nip_fi_assertion.as_ref(),
            class,
        );
        return http_denial(class).into_response();
    }
    let shadow_assertion = crate::nip_fi_upgrade::observe_deadline(
        crate::nip_fi_session::NipFiWsRoute::Root,
        shadow_assertion,
    );

    let max_frame_bytes = state.config.max_frame_bytes;

    match WebSocketUpgrade::from_request(req, &state).await {
        Ok(ws) => {
            // [F3-H2-GATE] Structural hardening for HTTP/2 extended-CONNECT
            // WebSocket upgrades. H2 CONNECT is currently latent (workspace
            // Axum does not enable `http2` and the route uses `get()` rather
            // than CONNECT routing), but the gate here future-proofs against
            // enabling h2: if the extractor ever accepts an h2 shape that the
            // pre-extractor predicate missed (no `Upgrade` header on CONNECT),
            // the gate fires here instead of admitting the upgrade silently.
            // For HTTP/1.1 requests, `nip_fi_assertion` was already set above
            // and this block is unreachable (the h1 denial is returned before
            // we get here).
            let (nip_fi_assertion, shadow_assertion, shadow_line) = if !upgrade_checked {
                // Only re-check if the pre-extractor gate did not fire (h2 path).
                use crate::nip_fi_session::NipFiWsRoute::Root;
                use crate::nip_fi_upgrade::check_nip_fi_at_upgrade;
                let mode = bound_mode;
                let verifier = state.nip_fi_verifier.as_deref();
                let communities = state.nip_fi_communities();
                // Resolved after every await of this upgrade: nothing to re-check.
                match check_nip_fi_at_upgrade(&slot, Root, &headers, communities, verifier, mode)
                    .await
                    .into_assertions()
                {
                    Ok((assertion, shadow, _deadline, line)) => {
                        (assertion, shadow.map(|(a, c)| (a, c.shadow_label())), line)
                    }
                    Err(resp) => return (*resp).into_response(),
                }
            } else {
                (nip_fi_assertion, shadow_assertion, shadow_line)
            };

            // Shutting down: refuse new sockets instead of accepting a
            // connection onto a dying pod. Readiness already returns 503, but
            // that only stops K8s routing — direct and in-flight upgrades
            // still reach here during the pre-drain grace window. Clients
            // treat the refusal as a normal dial failure and retry, landing
            // on a healthy pod.
            if state.shutting_down.load(Ordering::Relaxed) {
                return (StatusCode::SERVICE_UNAVAILABLE, "relay restarting").into_response();
            }
            // Capture the upgrade instant here — before the on_upgrade callback
            // fires — so the NIP-FI session partition is rooted at the HTTP
            // handshake, not the post-community-active-check instant.
            // [FI-TRACE-LEASE-BOUND]
            let connection_time = chrono::Utc::now();
            let shadow = shadow_assertion.map(|(a, community)| {
                crate::nip_fi_shadow_session::ShadowSession::start(
                    &state,
                    "ws",
                    community,
                    a,
                    connection_time,
                )
            });
            limit_relay_websocket(ws, max_frame_bytes)
                .on_upgrade(move |socket| {
                    handle_connection(
                        socket,
                        state,
                        addr,
                        client_ip,
                        tenant,
                        nip_fi_assertion,
                        shadow,
                        shadow_line,
                        connection_time,
                    )
                })
                .into_response()
        }
        Err(_) => {
            // Browser requesting HTML and Git web GUI is enabled → serve SPA.
            if state.config.serve_git_web_gui {
                if let Some(ref dir) = state.config.web_dir {
                    if accept.contains("text/html") {
                        let index = dir.join("index.html");
                        if let Ok(body) = tokio::fs::read(&index).await {
                            return axum::response::Html(body).into_response();
                        }
                    }
                }
            }
            // Not a WS upgrade request — serve NIP-11 as fallback.
            nip11_response(&state, raw_host).await
        }
    }
}

fn limit_relay_websocket<F>(
    ws: WebSocketUpgrade<F>,
    max_frame_bytes: usize,
) -> WebSocketUpgrade<F> {
    // recv_loop keeps the application-level check as defense in depth, but
    // parser limits must be set before tungstenite assembles the message.
    ws.max_message_size(max_frame_bytes)
        .max_frame_size(max_frame_bytes)
}

async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

async fn liveness_handler() -> impl IntoResponse {
    (StatusCode::OK, "ok")
}

/// Compatibility endpoint on the public listener. Same lifecycle answer as the
/// probe, but public traffic must never move rollout telemetry.
async fn public_readiness_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    readiness_response(readiness_reason(&state))
}

/// Kubernetes health-listener endpoint — the only source of rollout readiness
/// telemetry. Its single lifecycle sample determines every observable result
/// of this request: counter, gauge, HTTP status, and body.
async fn kubernetes_readiness_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let reason = readiness_reason(&state);
    readiness::record_readiness_probe(reason);
    readiness_response(reason)
}

/// Readiness answers for this process only.
///
/// Shared Postgres, Redis, and deletion-catalog health used to gate this
/// answer, which meant one shared outage removed every replica from the load
/// balancer simultaneously and left a reconnect burst with nowhere to land.
/// Those checks now report on `/_status`. The health listener does not bind
/// until the database, migrations, Redis, and pub/sub are up (see
/// `buzz-relay/src/main.rs`), so an answering process is a booted process and
/// needs no separate startup state.
fn readiness_reason(state: &AppState) -> ReadinessReason {
    if state.shutting_down.load(Ordering::Acquire) {
        ReadinessReason::ShuttingDown
    } else {
        ReadinessReason::Ready
    }
}

fn readiness_response(reason: ReadinessReason) -> axum::response::Response {
    match reason {
        ReadinessReason::Ready => {
            (StatusCode::OK, Json(json!({"status": "ready"}))).into_response()
        }
        ReadinessReason::ShuttingDown => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "shutting_down"})),
        )
            .into_response(),
    }
}

fn status_payload(uptime_secs: u64) -> serde_json::Value {
    json!({
        "service": "buzz-relay",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_seconds": uptime_secs,
        "build": {
            "source_sha": crate::build_info::source_sha(),
            "id": crate::build_info::build_id(),
            "url": crate::build_info::build_url(),
        },
    })
}

/// The dependency fields the readiness body used to carry, now a diagnostic
/// read of the sampler's cache.
///
/// `sample` is always present so a reader can never mistake a cached verdict
/// for a current one: `not_yet_sampled` before the sampler's first evaluation
/// completes, then `fresh` or `stale` alongside the report's own age.
fn dependency_diagnostics_payload(snapshot: DependencySnapshot) -> serde_json::Value {
    let interval_seconds = readiness::DEPENDENCY_SAMPLE_INTERVAL.as_secs();
    match snapshot {
        DependencySnapshot::NotYetSampled => json!({
            "sample": "not_yet_sampled",
            "sample_interval_seconds": interval_seconds,
        }),
        DependencySnapshot::Sampled { report, age, stale } => json!({
            "sample": if stale { "stale" } else { "fresh" },
            "sample_interval_seconds": interval_seconds,
            "sample_age_seconds": age.as_secs(),
            "postgres": report.postgres_ready(),
            "redis": report.redis_ready(),
            "deletion_catalog": report.deletion_catalog_ready(),
            "reason": report.reason.label(),
        }),
    }
}

/// Cached partition diagnostics only; a missing or stale audit never changes probes.
fn partition_diagnostics_payload(
    audit: Option<&buzz_db::partition::PartitionAudit>,
    now: chrono::DateTime<chrono::Utc>,
    interval: std::time::Duration,
) -> serde_json::Value {
    match audit {
        None => json!({
            "sample": "not_yet_sampled",
            "sample_interval_seconds": interval.as_secs(),
        }),
        Some(audit) => {
            let age = (now - audit.audited_at).to_std().unwrap_or_default();
            json!({
                "sample": if age > interval.saturating_mul(2) { "stale" } else { "fresh" },
                "sample_interval_seconds": interval.as_secs(),
                "sample_age_seconds": age.as_secs(),
                "audited_at": audit.audited_at,
                "serving_safe": audit.serving_safe_at(now),
            })
        }
    }
}

/// Status endpoint — service name, version, uptime, intrinsic build identity,
/// and the cached shared-dependency diagnostics.
///
/// Health-listener only, and never wired to a Kubernetes probe: this is where
/// an operator looks to tell "the pod is fine, Postgres is not" apart from "the
/// pod is broken". It reads only what
/// [`readiness::run_dependency_sampler`] has already cached, so however often
/// it is polled it adds no load to the shared pools.
async fn status_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let mut payload = status_payload(state.started_at.elapsed().as_secs());
    payload["dependencies"] =
        dependency_diagnostics_payload(state.dependency_diagnostics.snapshot());
    payload["partition_catalog"] = partition_diagnostics_payload(
        state.partition_audit_snapshot().as_ref(),
        chrono::Utc::now(),
        state.config.partition_audit_interval,
    );
    Json(payload)
}

/// `/_mesh` — live mesh status: peer table, connection/phi state, per-peer
/// counters, fence-rejection totals. Mesh-off reports `{"enabled": false}` so
/// operators can distinguish "off" from "on with zero peers".
async fn mesh_status_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.mesh() {
        Some(handle) => Json(serde_json::to_value(handle.status()).unwrap_or_else(
            |e| json!({"enabled": true, "error": format!("status serialize: {e}")}),
        )),
        None => Json(json!({"enabled": false})),
    }
}

/// Build a CORS layer from the configured origins list.
fn build_cors_layer(cors_origins: &[String]) -> CorsLayer {
    if cors_origins.is_empty() {
        return CorsLayer::permissive();
    }

    let origins: Vec<axum::http::HeaderValue> = cors_origins
        .iter()
        .filter_map(|o| o.parse::<axum::http::HeaderValue>().ok())
        .collect();

    if origins.is_empty() {
        tracing::error!(
            "BUZZ_CORS_ORIGINS set but no valid origins could be parsed — \
             refusing to fall back to permissive CORS. Fix the origins or unset \
             the variable for development mode."
        );
        return CorsLayer::new();
    }

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods(tower_http::cors::Any)
        .allow_headers(tower_http::cors::Any)
}

#[cfg(test)]
mod tests {
    mod single_community_tests {
        include!("single_community_tests.rs");
    }

    use std::collections::VecDeque;
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use axum::{routing::get, Router};
    use futures_util::SinkExt;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    use tower::ServiceBuilder;
    use tracing::Instrument as _;
    use tracing_subscriber::prelude::*;

    use super::*;
    use crate::nip_fi_core::tests::ScriptedVerifier;
    use crate::readiness::DependencyReport;

    struct ScriptedDependencyEvaluator {
        evaluations: Mutex<VecDeque<DependencyReport>>,
        evaluations_started: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedDependencyEvaluator {
        fn new(evaluations: impl IntoIterator<Item = DependencyReport>) -> Self {
            Self {
                evaluations: Mutex::new(evaluations.into_iter().collect()),
                evaluations_started: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn push(&self, evaluation: DependencyReport) {
            self.evaluations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(evaluation);
        }

        /// How many times a caller actually reached the shared dependencies.
        fn evaluations_started(&self) -> usize {
            self.evaluations_started.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl readiness::DependencyEvaluator for ScriptedDependencyEvaluator {
        async fn evaluate(
            &self,
            _db: &buzz_db::Db,
            _redis_pool: &buzz_pubsub::RedisConnection,
        ) -> DependencyReport {
            self.evaluations_started.fetch_add(1, Ordering::SeqCst);
            self.evaluations
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .expect("scripted dependency report")
        }
    }

    fn dependency_report(
        postgres: readiness::PostgresOutcome,
        redis: readiness::RedisOutcome,
        deletion_catalog: readiness::DeletionCatalogOutcome,
    ) -> DependencyReport {
        DependencyReport::from_results(
            readiness::TimedOutcome::new(postgres, Duration::from_millis(35)),
            readiness::TimedOutcome::new(redis, Duration::from_millis(20)),
            readiness::TimedOutcome::new(deletion_catalog, Duration::from_millis(15)),
            Duration::from_millis(35),
        )
    }

    fn ready_report() -> DependencyReport {
        dependency_report(
            readiness::PostgresOutcome::Success,
            readiness::RedisOutcome::Success,
            readiness::DeletionCatalogOutcome::Success,
        )
    }

    #[test]
    fn invite_landing_path_requires_exactly_one_nonempty_code_segment() {
        assert!(is_invite_landing_path("/invite/payload.mac"));
        assert!(!is_invite_landing_path("/invite/"));
        assert!(!is_invite_landing_path("/invite/code/extra"));
        assert!(!is_invite_landing_path("/repos"));
        assert!(!is_invite_landing_path("/"));
    }

    #[test]
    fn git_web_gui_paths_are_explicit() {
        assert!(is_git_web_gui_path("/"));
        assert!(is_git_web_gui_path("/repos"));
        assert!(is_git_web_gui_path("/repos/example"));
        assert!(!is_git_web_gui_path("/repository"));
        assert!(!is_git_web_gui_path("/arbitrary"));
        assert!(!is_git_web_gui_path("/api/invites"));
    }

    #[test]
    fn invite_is_always_served_but_git_gui_requires_opt_in() {
        assert!(should_serve_spa("/invite/payload.mac", false));
        assert!(should_serve_spa("/invite/payload.mac", true));
        assert!(!should_serve_spa("/", false));
        assert!(!should_serve_spa("/repos/example", false));
        assert!(should_serve_spa("/", true));
        assert!(should_serve_spa("/repos/example", true));
        assert!(!should_serve_spa("/arbitrary", true));
    }

    /// Relay state serving both bundles: the admin SPA on `admin.example` and
    /// the public SPA on any other host.
    async fn spa_state(admin_dir: &std::path::Path, web_dir: &std::path::Path) -> Arc<AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.web_dir = Some(web_dir.to_path_buf());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Disabled,
            web_dir: Some(admin_dir.to_path_buf()),
        });
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(pool.clone());
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(pool.clone());
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = AppState::new(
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
        state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
        Arc::new(state)
    }

    async fn readiness_state(evaluator: Arc<dyn readiness::DependencyEvaluator>) -> Arc<AppState> {
        let mut state = unreachable_dependency_state().await;
        Arc::get_mut(&mut state)
            .expect("sole reference")
            .set_dependency_evaluator(evaluator);
        state
    }

    /// A relay process whose shared Postgres and Redis are both unroutable.
    async fn unreachable_dependency_state() -> Arc<AppState> {
        offline_state(|_| {}).await
    }

    /// Relay state whose Postgres and Redis point at closed loopback ports and
    /// are only ever connected lazily, so routes that never touch them (health,
    /// readiness with a scripted evaluator, requests refused before a handler)
    /// run with no infrastructure. `configure` adjusts the default config.
    async fn offline_state(configure: impl FnOnce(&mut crate::config::Config)) -> Arc<AppState> {
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.database_url = "postgres://buzz:buzz_dev@127.0.0.1:1/buzz".to_string(); // sadscan:disable np.postgres.1 -- local test-only credentials on a closed port
        config.redis_url = "redis://127.0.0.1:1".to_string();
        configure(&mut config);
        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(pool.clone());
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(pool.clone());
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = AppState::new(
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

    async fn readiness_request(router: Router) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(
                Request::get("/_readiness")
                    .body(Body::empty())
                    .expect("readiness request"),
            )
            .await
            .expect("readiness response");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("readiness response body");
        let payload = serde_json::from_slice(&body).expect("readiness JSON");
        (status, payload)
    }

    async fn status_request(router: Router) -> (StatusCode, serde_json::Value) {
        let response = router
            .oneshot(
                Request::get("/_status")
                    .body(Body::empty())
                    .expect("status request"),
            )
            .await
            .expect("status response");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("status response body");
        let payload = serde_json::from_slice(&body).expect("status JSON");
        (status, payload)
    }

    /// The incident regression. Shared Postgres and Redis pressure took every
    /// replica out of the load balancer at once, so a reconnect burst had
    /// nowhere to land. Readiness answers for this process only: a pod whose
    /// shared dependencies are unreachable is still a healthy pod, and only a
    /// local shutdown may withdraw it.
    #[tokio::test]
    async fn readiness_answers_from_local_lifecycle_not_shared_dependencies() {
        let state = unreachable_dependency_state().await;

        for router in [
            build_health_router(state.clone()),
            build_router(state.clone()),
        ] {
            assert_eq!(
                readiness_request(router).await,
                (StatusCode::OK, json!({"status": "ready"})),
                "unreachable shared dependencies must not deroute a healthy pod"
            );
        }

        state.begin_shutdown();

        for router in [
            build_health_router(state.clone()),
            build_router(state.clone()),
        ] {
            assert_eq!(
                readiness_request(router).await,
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"status": "shutting_down"})
                ),
                "a draining pod must still withdraw itself"
            );
        }
    }

    #[tokio::test]
    async fn partition_diagnostics_never_gate_readiness() {
        use buzz_db::partition::{PartitionAudit, PartitionTableAudit};

        let state = unreachable_dependency_state().await;
        let health = build_health_router(state.clone());
        let (_, payload) = status_request(health.clone()).await;
        assert_eq!(payload["partition_catalog"]["sample"], "not_yet_sampled");
        let now = chrono::Utc::now();
        let mut audit = PartitionAudit {
            audited_at: now,
            tables: vec![PartitionTableAudit {
                table: "events",
                partition_key: None,
                expected_partition_key: "RANGE (created_at)",
                partition_key_valid: false,
                children: vec![],
                coverage_leaves: vec![],
                months: vec![],
                serving_safe: false,
            }],
        };
        state.record_partition_audit(audit.clone());
        let (_, payload) = status_request(health.clone()).await;
        assert_eq!(payload["partition_catalog"]["sample"], "fresh");
        assert_eq!(payload["partition_catalog"]["serving_safe"], false);
        for router in [health, build_router(state.clone())] {
            assert_eq!(
                readiness_request(router).await,
                (StatusCode::OK, json!({"status": "ready"})),
            );
        }
        let period = state.config.partition_audit_interval;
        audit.audited_at = now - chrono::Duration::seconds((period.as_secs() * 2 + 1) as i64);
        let payload = partition_diagnostics_payload(Some(&audit), now, period);
        assert_eq!(payload["sample"], "stale");
        assert_eq!(payload["serving_safe"], false);
        assert_eq!(payload["sample_age_seconds"], period.as_secs() * 2 + 1);
        assert_eq!(payload["audited_at"], json!(audit.audited_at));
    }

    /// Dependency health did not disappear with the probe — it moved to the
    /// diagnostic endpoint, which is never wired to a Kubernetes probe. The
    /// fields the readiness body used to carry are still there, now qualified
    /// by how old the sample behind them is.
    #[tokio::test]
    async fn status_retains_dependency_diagnostics_off_the_probe_path() {
        let evaluator = Arc::new(ScriptedDependencyEvaluator::new([dependency_report(
            readiness::PostgresOutcome::Success,
            readiness::RedisOutcome::PoolTimeout,
            readiness::DeletionCatalogOutcome::Success,
        )]));
        let state = readiness_state(evaluator).await;
        state
            .dependency_diagnostics
            .sample(&state.db, &state.redis_pool)
            .await;

        let (status, payload) = status_request(build_health_router(state)).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["service"], "buzz-relay");
        assert_eq!(
            payload["dependencies"],
            json!({
                "sample": "fresh",
                "sample_interval_seconds": 30,
                "sample_age_seconds": 0,
                "postgres": true,
                "redis": false,
                "deletion_catalog": true,
                "reason": "redis_pool_timeout"
            })
        );
    }

    /// `/_status` is an operator diagnostic, not a dependency driver. Evaluating
    /// per request let operator curiosity — and anything that polls the
    /// endpoint — add Postgres, Redis, and deletion-catalog work to a shared
    /// dependency that is already under pressure, with no bound on how many
    /// evaluations could be in flight at once. The endpoint reads the cached
    /// report the per-pod sampler owns and starts nothing.
    #[tokio::test]
    async fn status_reads_the_cached_report_and_never_starts_a_dependency_check() {
        let evaluator = Arc::new(ScriptedDependencyEvaluator::new([ready_report()]));
        let state = readiness_state(evaluator.clone()).await;
        let health = build_health_router(state.clone());

        for _ in 0..3 {
            let (status, payload) = status_request(health.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                payload["dependencies"],
                json!({
                    "sample": "not_yet_sampled",
                    "sample_interval_seconds": 30,
                }),
                "before the first sample completes there is no report to serve"
            );
        }

        assert_eq!(
            evaluator.evaluations_started(),
            0,
            "a status request must never reach the shared dependencies"
        );

        // Once the sampler has a report, and only then, the endpoint serves it.
        state
            .dependency_diagnostics
            .sample(&state.db, &state.redis_pool)
            .await;
        let (status, payload) = status_request(health).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(payload["dependencies"]["sample"], json!("fresh"));
        assert_eq!(payload["dependencies"]["reason"], json!("ready"));
        assert_eq!(
            evaluator.evaluations_started(),
            1,
            "the sampler is the only caller that evaluates"
        );
    }

    /// Always answers, recording how many evaluations started and the peak
    /// number in flight, so a loop test can assert cadence and single-flight
    /// without a scripted queue to exhaust.
    struct ObservedDependencyEvaluator {
        report: DependencyReport,
        duration: Duration,
        started: std::sync::atomic::AtomicUsize,
        in_flight: std::sync::atomic::AtomicUsize,
        peak_in_flight: std::sync::atomic::AtomicUsize,
    }

    impl ObservedDependencyEvaluator {
        fn new(report: DependencyReport, duration: Duration) -> Self {
            Self {
                report,
                duration,
                started: std::sync::atomic::AtomicUsize::new(0),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                peak_in_flight: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }

        fn peak_in_flight(&self) -> usize {
            self.peak_in_flight.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl readiness::DependencyEvaluator for ObservedDependencyEvaluator {
        async fn evaluate(
            &self,
            _db: &buzz_db::Db,
            _redis_pool: &buzz_pubsub::RedisConnection,
        ) -> DependencyReport {
            self.started.fetch_add(1, Ordering::SeqCst);
            let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(in_flight, Ordering::SeqCst);
            if !self.duration.is_zero() {
                tokio::time::sleep(self.duration).await;
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.report
        }
    }

    /// Runs the production sampler on a paused clock for `window`, then cancels
    /// it and returns the evaluator's observations.
    async fn run_sampler_for(
        evaluator: Arc<ObservedDependencyEvaluator>,
        window: Duration,
    ) -> Arc<ObservedDependencyEvaluator> {
        let state = readiness_state(evaluator.clone()).await;
        let cancel = state.dependency_sampler_cancel.clone();
        let sampler = tokio::spawn(readiness::run_dependency_sampler(
            state.clone(),
            cancel.clone(),
        ));
        tokio::time::sleep(window).await;
        cancel.cancel();
        sampler.await.expect("sampler task");
        evaluator
    }

    /// Dependency telemetry must keep describing the shared dependencies whether
    /// or not anyone reads `/_status`. Request-driven evaluation meant a quiet
    /// endpoint produced a flat dashboard during the exact outage it existed to
    /// explain.
    #[test]
    fn the_dependency_sampler_emits_telemetry_without_any_request() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("paused current-thread runtime");
        let (recorder, handle) = crate::metrics::readiness_test_recorder();

        metrics::with_local_recorder(&recorder, || {
            crate::metrics::describe_readiness_metrics();
            runtime.block_on(async {
                // The first tick fires immediately, then one per cadence.
                let evaluator = run_sampler_for(
                    Arc::new(ObservedDependencyEvaluator::new(
                        ready_report(),
                        Duration::ZERO,
                    )),
                    readiness::DEPENDENCY_SAMPLE_INTERVAL * 3 + Duration::from_secs(1),
                )
                .await;

                assert_eq!(evaluator.started(), 4);
                let rendered = handle.render();
                assert_eq!(
                    metric_value(
                        &rendered,
                        "buzz_readiness_dependency_checks_total{dependency=\"postgres\",outcome=\"success\"}"
                    ),
                    4.0,
                    "every sampling cycle must publish its dependency outcomes"
                );
                assert_eq!(
                    metric_value(
                        &rendered,
                        "buzz_readiness_check_duration_seconds_count{check=\"overall\"}"
                    ),
                    4.0
                );
                assert!(
                    !rendered.contains("buzz_readiness_checks_total{"),
                    "sampling is not a readiness probe and must not move probe telemetry"
                );
            });
        });
    }

    /// The bound that replaces the request-driven design's lack of one. The
    /// sampler awaits each evaluation before taking the next tick, so a
    /// dependency slower than the cadence lowers the sampling rate instead of
    /// stacking probes on top of the slowness that caused it.
    #[test]
    fn the_dependency_sampler_never_runs_two_evaluations_at_once() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("paused current-thread runtime");

        runtime.block_on(async {
            let slow = readiness::DEPENDENCY_SAMPLE_INTERVAL * 2 + Duration::from_secs(1);
            let window = readiness::DEPENDENCY_SAMPLE_INTERVAL * 10;
            let evaluator = run_sampler_for(
                Arc::new(ObservedDependencyEvaluator::new(ready_report(), slow)),
                window,
            )
            .await;

            assert_eq!(
                evaluator.peak_in_flight(),
                1,
                "the sampler must own the only in-flight evaluation"
            );
            // 61-second evaluations run back to back from t=0 in a 300-second
            // window: five, not the ten ticks the cadence offered. An
            // evaluation started per tick regardless of the last one would
            // have started ten and held several open at once.
            assert_eq!(evaluator.started(), 5);
            assert!(
                evaluator.started()
                    < (window.as_secs() / readiness::DEPENDENCY_SAMPLE_INTERVAL.as_secs()) as usize,
                "a slow dependency must throttle sampling, not be sampled on every tick"
            );
        });
    }

    fn readiness_metric_lines(rendered: &str) -> Vec<&str> {
        rendered
            .lines()
            .filter(|line| line.starts_with("buzz_readiness"))
            .collect()
    }

    fn metric_value(rendered: &str, exact_prefix: &str) -> f64 {
        rendered
            .lines()
            .find_map(|line| {
                line.strip_prefix(exact_prefix)
                    .and_then(|value| value.strip_prefix(' '))
                    .and_then(|value| value.parse().ok())
            })
            .unwrap_or_else(|| panic!("missing metric line: {exact_prefix}"))
    }

    /// The frozen telemetry contract for the health listener.
    ///
    /// Readiness is lifecycle-only: its counter carries exactly two reasons and
    /// its gauge is the latest private readiness-probe observation, never a
    /// dependency or a transition-owned lifecycle mirror. Dependency families
    /// are still exported, but only by the per-pod sampler, and neither
    /// public-listener traffic nor an `/_status` request moves anything.
    #[test]
    fn production_health_routes_export_the_frozen_telemetry_contract() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        // Seeded with the first sampling cycle only; the coverage loop below
        // pushes the rest, one per cycle, so the evaluator never serves a
        // report the assertions did not choose.
        let evaluator = Arc::new(ScriptedDependencyEvaluator::new([ready_report()]));
        let (recorder, handle) = crate::metrics::readiness_test_recorder();

        metrics::with_local_recorder(&recorder, || {
            crate::metrics::describe_readiness_metrics();
            runtime.block_on(async {
                let state = readiness_state(evaluator.clone()).await;
                let public = build_router(state.clone());
                let health = build_health_router(state.clone());

                for _ in 0..3 {
                    assert_eq!(
                        readiness_request(public.clone()).await,
                        (StatusCode::OK, json!({"status": "ready"}))
                    );
                }
                assert!(
                    readiness_metric_lines(&handle.render()).is_empty(),
                    "public compatibility requests must emit no readiness series"
                );

                assert_eq!(
                    readiness_request(health.clone()).await,
                    (StatusCode::OK, json!({"status": "ready"}))
                );
                let after_probe = handle.render();

                assert!(after_probe.contains("# TYPE buzz_readiness_checks_total counter"));
                assert!(after_probe.contains("# TYPE buzz_readiness_state gauge"));
                assert_eq!(
                    metric_value(&after_probe, "buzz_readiness_checks_total{reason=\"ready\"}"),
                    1.0
                );
                assert_eq!(
                    metric_value(&after_probe, "buzz_readiness_state{check=\"overall\"}"),
                    1.0
                );
                assert!(
                    !after_probe.contains("buzz_readiness_dependency_checks_total{"),
                    "the probe must not touch a shared dependency"
                );
                assert!(
                    !after_probe.contains("buzz_readiness_check_duration_seconds_count"),
                    "the probe must not record a dependency latency sample"
                );

                // Dependency telemetry now belongs to the sampler; the
                // endpoint only reads what the sampler cached.
                state
                    .dependency_diagnostics
                    .sample(&state.db, &state.redis_pool)
                    .await;
                let (status, payload) = status_request(health.clone()).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(payload["dependencies"]["sample"], json!("fresh"));
                assert_eq!(payload["dependencies"]["reason"], json!("ready"));
                let after_status = handle.render();
                assert!(
                    after_status.contains("# TYPE buzz_readiness_dependency_checks_total counter")
                );
                assert!(
                    after_status.contains("# TYPE buzz_readiness_check_duration_seconds histogram")
                );
                assert_eq!(
                    metric_value(
                        &after_status,
                        "buzz_readiness_dependency_checks_total{dependency=\"postgres\",outcome=\"success\"}"
                    ),
                    1.0
                );
                for bucket in ["2", "2.5", "+Inf"] {
                    assert!(after_status.contains(&format!(
                        "buzz_readiness_check_duration_seconds_bucket{{check=\"overall\",le=\"{bucket}\"}}"
                    )));
                }
                assert!(!after_status.contains("result="));
                assert!(!after_status
                    .lines()
                    .filter(|line| line.starts_with("buzz_readiness_check_duration_seconds"))
                    .any(|line| line.contains("outcome=")));
                for dependency in ["postgres", "redis", "deletion_catalog"] {
                    assert!(
                        !after_status
                            .contains(&format!("buzz_readiness_state{{check=\"{dependency}\"}}")),
                        "dependency health has no publishable readiness gauge"
                    );
                }

                // A failing dependency is reported and changes nothing about
                // whether this pod stays in the load balancer. This set also
                // covers every valid dependency/outcome pair, so the series
                // total below is exact rather than merely bounded.
                let coverage = [
                    (
                        readiness::PostgresOutcome::PoolTimeout,
                        readiness::RedisOutcome::PoolTimeout,
                        readiness::DeletionCatalogOutcome::OperationTimeout,
                    ),
                    (
                        readiness::PostgresOutcome::PoolError,
                        readiness::RedisOutcome::PoolError,
                        readiness::DeletionCatalogOutcome::OperationError,
                    ),
                    (
                        readiness::PostgresOutcome::QueryTimeout,
                        readiness::RedisOutcome::Success,
                        readiness::DeletionCatalogOutcome::Success,
                    ),
                    (
                        readiness::PostgresOutcome::QueryError,
                        readiness::RedisOutcome::Success,
                        readiness::DeletionCatalogOutcome::Success,
                    ),
                ];
                for (index, (postgres, redis, deletion_catalog)) in
                    coverage.into_iter().enumerate()
                {
                    evaluator.push(dependency_report(postgres, redis, deletion_catalog));
                    state
                        .dependency_diagnostics
                        .sample(&state.db, &state.redis_pool)
                        .await;
                    let (status, degraded) = status_request(health.clone()).await;
                    assert_eq!(status, StatusCode::OK);
                    if index == 0 {
                        assert_eq!(
                            degraded["dependencies"],
                            json!({
                                "sample": "fresh",
                                "sample_interval_seconds": 30,
                                "sample_age_seconds": 0,
                                "postgres": false,
                                "redis": false,
                                "deletion_catalog": false,
                                "reason": "overall_timeout"
                            })
                        );
                    }
                    assert_eq!(
                        readiness_request(health.clone()).await,
                        (StatusCode::OK, json!({"status": "ready"})),
                        "a failing dependency must never deroute this pod"
                    );
                }

                let histogram_count_before = metric_value(
                    &handle.render(),
                    "buzz_readiness_check_duration_seconds_count{check=\"overall\"}",
                );
                state.begin_shutdown();
                assert_eq!(
                    readiness_request(public).await,
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"status": "shutting_down"})
                    )
                );
                assert!(handle
                    .render()
                    .lines()
                    .all(|line| !line.contains("reason=\"shutting_down\"")));
                assert_eq!(
                    metric_value(
                        &handle.render(),
                        "buzz_readiness_state{check=\"overall\"}"
                    ),
                    1.0,
                    "shutdown and public traffic must not update the private probe gauge"
                );

                assert_eq!(
                    readiness_request(health).await,
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"status": "shutting_down"})
                    )
                );
                let final_scrape = handle.render();
                assert_eq!(
                    metric_value(
                        &final_scrape,
                        "buzz_readiness_check_duration_seconds_count{check=\"overall\"}"
                    ),
                    histogram_count_before,
                    "shutdown must not fabricate a dependency latency sample"
                );
                assert_eq!(
                    metric_value(
                        &final_scrape,
                        "buzz_readiness_checks_total{reason=\"shutting_down\"}"
                    ),
                    1.0
                );
                assert_eq!(
                    metric_value(&final_scrape, "buzz_readiness_state{check=\"overall\"}"),
                    0.0
                );
                assert!(!final_scrape.contains("sensitive-sql-or-url"));
                // Freshness is part of the frozen contract: one unlabelled
                // gauge carrying when the cached report completed. The sampler
                // advances it and the publisher re-emits it, so
                // `time() - <gauge>` ages a stalled sampler out from a scrape
                // alone.
                assert!(final_scrape.contains(
                    "# TYPE buzz_readiness_dependency_sample_completed_timestamp_seconds gauge"
                ));
                assert_eq!(
                    final_scrape
                        .lines()
                        .filter(|line| line.starts_with(
                            "buzz_readiness_dependency_sample_completed_timestamp_seconds"
                        ))
                        .count(),
                    1
                );

                let exported_reasons = final_scrape
                    .lines()
                    .filter(|line| line.starts_with("buzz_readiness_checks_total{"))
                    .count();
                assert_eq!(exported_reasons, readiness::READINESS_REASON_LABELS.len());
                assert_eq!(
                    readiness_metric_lines(&final_scrape).len(),
                    readiness::READINESS_RAW_SERIES_PER_POD,
                    "readiness series contract must stay at or below its 87-series cap"
                );
            });
        });
    }

    /// A minimal built SPA: an index document, one hashed asset, and the
    /// root-level favicon Vite copies out of `public/`.
    fn write_bundle(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
        std::fs::write(dir.join("index.html"), "<!doctype html>").expect("index.html");
        std::fs::write(dir.join("assets/app.js"), "export {};").expect("bundle asset");
        std::fs::write(dir.join("favicon.svg"), "<svg/>").expect("favicon");
    }

    /// Write a distinct admin bundle with a unique sentinel so tests can
    /// assert the exact expected bytes and distinguish admin from public HTML.
    fn write_admin_bundle(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
        std::fs::write(
            dir.join("index.html"),
            "<!doctype html><html data-bundle=\"admin\"></html>",
        )
        .expect("admin index.html");
        std::fs::write(dir.join("assets/app.js"), "export {};").expect("bundle asset");
        std::fs::write(dir.join("favicon.svg"), "<svg/>").expect("favicon");
    }

    async fn spa_response(
        state: Arc<AppState>,
        host: &str,
        path: &str,
    ) -> axum::response::Response {
        build_router(state)
            .oneshot(
                Request::get(path)
                    .header(axum::http::header::HOST, host)
                    .header(axum::http::header::ACCEPT, "text/html")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response")
    }

    #[tokio::test]
    async fn invite_preview_is_public_and_media_supports_range_requests() {
        let admin_dir = tempfile::tempdir().unwrap();
        let web_dir = tempfile::tempdir().unwrap();
        write_admin_bundle(admin_dir.path());
        write_bundle(web_dir.path());
        std::fs::write(
            web_dir.path().join("index.html"),
            "<html><head></head><body>invite app</body></html>",
        )
        .unwrap();
        let media_dir = web_dir.path().join("assets/invite-preview");
        std::fs::create_dir_all(&media_dir).unwrap();
        for (name, bytes) in [
            (
                "buzz-invite-loop-v1.mp4",
                include_bytes!("../../../previews/invite-video/buzz-invite-loop.mp4").as_slice(),
            ),
            (
                "buzz-invite-poster-v1.png",
                include_bytes!("../../../previews/invite-video/buzz-invite-poster.png").as_slice(),
            ),
        ] {
            std::fs::write(media_dir.join(name), bytes).unwrap();
        }
        let state = spa_state(admin_dir.path(), web_dir.path()).await;
        for (host, id) in [("alpha.example", 1), ("beta.example", 2)] {
            state.tenant_host_cache.insert(
                host.into(),
                (
                    buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::from_u128(id)),
                    std::time::Instant::now(),
                ),
            );
        }
        // Also exercise the production router over a real HTTP connection.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = build_router(state.clone());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let fetched = client
            .get(format!("http://{address}/invite/unused-token"))
            .header("host", "alpha.example")
            .send()
            .await
            .unwrap();
        assert_eq!(fetched.status(), StatusCode::OK);
        assert!(fetched.text().await.unwrap().contains("og:video"));
        let fetched = client
            .get(format!(
                "http://{address}/assets/invite-preview/buzz-invite-loop-v1.mp4"
            ))
            .header("range", "bytes=0-31")
            .send()
            .await
            .unwrap();
        assert_eq!(fetched.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(fetched.bytes().await.unwrap().len(), 32);
        server.abort();
        for host in ["alpha.example", "beta.example", ""] {
            let response = spa_response(state.clone(), host, "/invite/unused-token").await;
            assert_eq!(response.status(), StatusCode::OK);
            let html = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let html = std::str::from_utf8(&html).unwrap();
            if host.is_empty() {
                assert!(!html.contains("og:video"));
                assert!(!html.contains("og:image"));
                continue;
            }
            assert!(html.contains(&format!("http://{host}/assets/invite-preview/")));
            assert!(!html.contains(if host == "alpha.example" {
                "beta.example"
            } else {
                "alpha.example"
            }));
            assert!(html.contains("og:video"));
            assert!(html.contains("og:image"));
            assert!(!html.contains("untrusted.example"));
            assert!(!html.contains("unused-token"));
        }
        for path in ["/repos", "/invite/"] {
            let response = spa_response(state.clone(), "public.example", path).await;
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("og:video"));
        }
        let response = spa_response(state.clone(), "admin.example", "/invite/unused-token").await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("og:video"));
        for (name, mime) in [
            ("buzz-invite-loop-v1.mp4", "video/mp4"),
            ("buzz-invite-poster-v1.png", "image/png"),
        ] {
            let path = format!("/assets/invite-preview/{name}");
            for method in ["GET", "HEAD"] {
                let response = build_router(state.clone())
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(&path)
                            .header("host", "public.example")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()["content-type"], mime);
                assert!(
                    response.headers()["content-length"]
                        .to_str()
                        .unwrap()
                        .parse::<usize>()
                        .unwrap()
                        > 1000
                );
            }
            let response = build_router(state.clone())
                .oneshot(
                    Request::get(&path)
                        .header("host", "public.example")
                        .header("range", "bytes=0-31")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(bytes.len(), 32);
        }
    }

    #[tokio::test]
    async fn admin_spa_documents_and_assets_carry_the_admin_csp() {
        let admin_dir = tempfile::tempdir().expect("admin bundle dir");
        let web_dir = tempfile::tempdir().expect("public bundle dir");
        write_bundle(admin_dir.path());
        write_bundle(web_dir.path());
        let state = spa_state(admin_dir.path(), web_dir.path()).await;

        for path in [
            "/",
            "/reports",
            "/feedback/abc",
            "/assets/app.js",
            "/favicon.svg",
        ] {
            let response = spa_response(state.clone(), "admin.example", path).await;
            assert_eq!(
                response
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .and_then(|value| value.to_str().ok()),
                Some(ADMIN_CSP),
                "{path} must carry the admin CSP"
            );
        }
    }

    #[tokio::test]
    async fn the_admin_host_serves_the_favicon_the_document_links() {
        let admin_dir = tempfile::tempdir().expect("admin bundle dir");
        let web_dir = tempfile::tempdir().expect("public bundle dir");
        write_bundle(admin_dir.path());
        write_bundle(web_dir.path());
        let state = spa_state(admin_dir.path(), web_dir.path()).await;

        let response = spa_response(state.clone(), "admin.example", "/favicon.svg").await;
        assert_eq!(response.status(), StatusCode::OK);

        // The bundle directory is not browsable: only the assets Vite emits at
        // the root are reachable, never arbitrary files beside them.
        for path in ["/index.html", "/nope.svg"] {
            let response = spa_response(state.clone(), "admin.example", path).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[test]
    fn the_admin_csp_never_allows_inline_or_eval() {
        assert!(
            !ADMIN_CSP.contains("unsafe-inline") && !ADMIN_CSP.contains("unsafe-eval"),
            "the dashboard performs signed admin requests — inline script or style must stay blocked"
        );
    }

    #[tokio::test]
    async fn the_public_spa_is_untouched_by_the_admin_csp() {
        let admin_dir = tempfile::tempdir().expect("admin bundle dir");
        let web_dir = tempfile::tempdir().expect("public bundle dir");
        write_bundle(admin_dir.path());
        write_bundle(web_dir.path());
        let state = spa_state(admin_dir.path(), web_dir.path()).await;

        for path in ["/invite/payload.mac", "/assets/app.js"] {
            let response = spa_response(state.clone(), "public.example", path).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(
                response
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .is_none(),
                "{path} on the public host must keep its own headers"
            );
        }
    }

    #[test]
    fn status_payload_exposes_source_and_build_identity() {
        let payload = status_payload(42);

        assert_eq!(payload["service"], "buzz-relay");
        assert_eq!(payload["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(payload["uptime_seconds"], 42);
        for field in ["source_sha", "id", "url"] {
            assert!(
                payload["build"][field]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()),
                "build.{field} must be a non-empty string"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_and_datastore_spans_are_exported_in_the_same_trace() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer("test"))
                .with_filter(crate::telemetry::otel_filter(None)),
        );
        let _subscriber_guard = tracing::subscriber::set_default(subscriber);
        let service = ServiceBuilder::new()
            .layer(http_trace_layer())
            .service(tower::service_fn(
                |_: axum::http::Request<axum::body::Body>| async {
                    async {}
                        .instrument(tracing::info_span!(
                            target: "buzz_datastore",
                            "SELECT",
                            otel.kind = "client",
                            db.system.name = "postgresql",
                        ))
                        .await;
                    Ok::<_, std::convert::Infallible>(axum::response::Response::new(
                        axum::body::Body::empty(),
                    ))
                },
            ));

        service
            .oneshot(
                axum::http::Request::get("/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        let http = spans
            .iter()
            .find(|span| span.name == "http.request")
            .unwrap();
        let datastore = spans.iter().find(|span| span.name == "SELECT").unwrap();

        assert_eq!(
            datastore.span_context.trace_id(),
            http.span_context.trace_id()
        );
        assert_eq!(datastore.parent_span_id, http.span_context.span_id());
    }

    async fn handler_receives_message_with_limit(limit: usize, size: usize) -> bool {
        let (received_tx, mut received_rx) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let received_tx = received_tx.clone();
                async move {
                    limit_relay_websocket(ws, limit).on_upgrade(move |mut socket| async move {
                        let _ = received_tx.send(matches!(socket.recv().await, Some(Ok(_))));
                    })
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test WebSocket listener");
        let addr = listener.local_addr().expect("test listener address");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("test WebSocket server");
        });

        let (mut client, _) = connect_async(format!("ws://{addr}/"))
            .await
            .expect("connect test WebSocket client");
        client
            .send(Message::Text("x".repeat(size).into()))
            .await
            .expect("send test WebSocket message");

        let received = tokio::time::timeout(std::time::Duration::from_secs(2), received_rx.recv())
            .await
            .expect("server should process the test message")
            .expect("server should report whether it received the message");

        server.abort();
        let _ = server.await;

        received
    }

    #[tokio::test]
    async fn relay_websocket_parser_rejects_oversized_messages_before_handler_reads_them() {
        let limit = 64;

        assert!(
            handler_receives_message_with_limit(limit, limit).await,
            "messages at the relay limit should still reach the handler"
        );
        assert!(
            !handler_receives_message_with_limit(limit, limit + 1).await,
            "oversized messages must be rejected by the WebSocket parser before the handler sees them"
        );
    }

    // ── NIP-FI built-router gate: both WS ingresses ───────────────────────────
    //
    // Drive the REAL built router (via tower `oneshot`) for both the root `/`
    // and the huddle audio `/huddle/{id}/audio` WebSocket ingresses in NIP-FI
    // enforce mode. These tests prove that both gate call sites live in
    // production: deleting either gate call (the pre-extractor h1 block in
    // `nip11_or_ws_handler`, or at the top of `ws_audio_handler` in
    // `audio/handler.rs`) causes the request to proceed past the pre-101 check
    // and receive a 404 (tenant not found) instead of the expected denial,
    // turning these tests red.
    //
    // ## F3 structural proof
    //
    // The NIP-FI gate uses a belt-and-suspenders approach. The HTTP/1.1
    // path is the only currently live WebSocket upgrade shape (workspace
    // Axum does not enable `http2`; the route uses `get()` not CONNECT routing):
    //
    // HTTP/1.1 WebSocket (RFC 6455, currently live): the gate fires BEFORE
    // `WebSocketUpgrade::from_request` using the `Upgrade: websocket` +
    // `Connection: Upgrade` header predicate. These tests drive this path via
    // tower `oneshot` — `oneshot` provides no real hyper `OnUpgrade` extension
    // so the extractor would return `ConnectionNotUpgradable`; the pre-extractor
    // gate catches the denial first and returns it before the extractor runs.
    //
    // HTTP/2 extended-CONNECT (latent, future-proofing): Axum's `http2`
    // feature is NOT currently enabled (workspace `axum = { features = ["ws",
    // "macros"] }` — no `http2`). The `[F3-H2-GATE]` backstop inside `Ok(ws)`
    // is structural hardening: if `http2` is ever enabled, any h2 CONNECT that
    // the extractor accepts but the pre-extractor predicate misses (no `Upgrade`
    // header) is caught at the backstop. A live integration test for h2 CONNECT
    // is not provided because the path is currently latent.
    //
    // Mutation evidence:
    //   A) Delete the pre-extractor gate call in `nip11_or_ws_handler` → root
    //      request returns 404 (no community) instead of 401/503 → assert_eq
    //      panics.
    //   B) Delete the [F3-H2-GATE] backstop in the `Ok(ws)` arm → h2 extended-
    //      CONNECT upgrades would bypass the gate when `http2` is eventually
    //      enabled; h1 tests still pass but the latent path loses its safety net.
    //   C) Delete the gate call in `ws_audio_handler` → audio request returns
    //      404 (no community) instead of 401/503 → assert_eq panics.
    //   D) Switch `Enforce` to `Off` in the test state → both ingresses skip
    //      the gate and return 404 (no community) → status assertions panic.

    /// Build AppState with NIP-FI enforce mode and no verifier (simulates
    /// startup with no JWKS yet warmed). The verifier is `None` because
    /// `jwks_configs` is empty and `ProductionJwksSource::new` returns `None`
    /// for an empty list; the mode field is set directly so no env is needed.
    ///
    /// The NIP-FI gate fires in the pre-extractor h1 block (before
    /// `bind_community`), so these tests exercise the gate seam independently
    /// of DB / host-resolution state. The lazy PG pool is kept so
    /// `AppState::new` compiles; it is never queried by any of these router
    /// tests.
    async fn nip_fi_enforce_state() -> Arc<AppState> {
        nip_fi_state(buzz_auth::NipFiMode::Enforce).await
    }

    /// Off-mode twin of [`nip_fi_enforce_state`]: the mode is set directly on
    /// `config.nip_fi`, so no env is involved.
    async fn nip_fi_off_state() -> Arc<AppState> {
        nip_fi_state(buzz_auth::NipFiMode::Off).await
    }

    #[tokio::test]
    async fn git_policy_guards_preserve_unmatched_routes() {
        use axum::{body::to_bytes, extract::ConnectInfo, http::Request};
        use std::net::SocketAddr;
        use tower::ServiceExt;

        let app = build_router(nip_fi_off_state().await);
        let localhost: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let remote: SocketAddr = "192.0.2.1:12345".parse().unwrap();
        // Exercise the merged production router, including its default fallback.
        for peer in [None, Some(remote), Some(localhost)] {
            for method in ["GET", "POST"] {
                for path in ["/operator/communities/nip-fi-upgrade", "/unknown-route"] {
                    let mut req = Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .header("content-length", 1024 * 1024 + 1)
                        .body(Body::from(vec![b' '; 1024 * 1024 + 1]))
                        .unwrap();
                    if let Some(peer) = peer {
                        req.extensions_mut().insert(ConnectInfo(peer));
                    }
                    let res = app.clone().oneshot(req).await.unwrap();
                    let status = res.status();
                    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
                    assert_eq!(
                        status,
                        StatusCode::NOT_FOUND,
                        "{method} {path}, peer={peer:?}, body={body:?}"
                    );
                }
            }
        }
        for (peer, size, expected) in [
            (None, 2, StatusCode::FORBIDDEN),
            (Some(remote), 1024 * 1024 + 1, StatusCode::FORBIDDEN),
            (
                Some(localhost),
                1024 * 1024 + 1,
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            // A small JSON object reaches the real handler's JSON extractor.
            (Some(localhost), 2, StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let mut payload = b"{}".to_vec();
            payload.resize(size, b' ');
            let mut req = Request::builder()
                .method("POST")
                .uri("/internal/git/policy")
                .header("content-type", "application/json")
                .header("content-length", size)
                .body(Body::from(payload))
                .unwrap();
            if let Some(peer) = peer {
                req.extensions_mut().insert(ConnectInfo(peer));
            }
            let res = app.clone().oneshot(req).await.unwrap();
            let status = res.status();
            let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            assert_eq!(
                status, expected,
                "peer={peer:?}, size={size}, body={body:?}"
            );
            if expected == StatusCode::FORBIDDEN {
                assert_eq!(&body[..], b"internal endpoint: localhost only");
            }
        }
        // The path's method fallback remains protected, too.
        for (peer, expected) in [
            (None, StatusCode::FORBIDDEN),
            (Some(remote), StatusCode::FORBIDDEN),
            (Some(localhost), StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let mut req = Request::builder()
                .uri("/internal/git/policy")
                .body(Body::empty())
                .unwrap();
            if let Some(peer) = peer {
                req.extensions_mut().insert(ConnectInfo(peer));
            }
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), expected, "GET policy, peer={peer:?}");
        }
    }

    async fn nip_fi_state(mode: buzz_auth::NipFiMode) -> Arc<AppState> {
        use crate::nip_fi_config::NipFiRelayConfig;
        use buzz_auth::IssuerRegistry;

        // Fix 5: use Config::for_test() which holds NIP_FI_ENV_LOCK internally,
        // so this fixture never races nip_fi_config's own tests. [FI-TRACE-ENV-RACE]
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        // No issuers configured — the verifier is None (no JWKS source). In
        // Enforce that is the startup-race condition that must return 503 for
        // a token-carrying request.
        config.nip_fi = NipFiRelayConfig {
            enforce_percent: 0,
            profile_policies: Vec::new(),
            accept_shadow_disconnects: false,
            source: Default::default(),
            mode,
            registry: IssuerRegistry::new(),
            jwks_configs: vec![],
            max_connection_lifetime_secs: 3600,
            command_configs: Vec::new(),
            communities: crate::nip_fi_core::test_support::any_host("https://relay.example"),
        };

        // Unreachable database: port 1 refuses every connection, so each
        // request that reaches `bind_community` fails the same way (generic
        // 404) regardless of local database contents or host load. sqlx
        // retries refused connects until the acquire timeout, so keep it short.
        config.database_url = "postgres://buzz:buzz_dev@127.0.0.1:1/buzz".to_string();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy(&config.database_url)
            .expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(pool.clone());
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(pool.clone());
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = AppState::new(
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
        state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
        Arc::new(state)
    }

    /// Drive a request through the real built router. Returns the HTTP status code.
    /// For WebSocket upgrade paths, sends proper upgrade headers so axum's
    /// WebSocketUpgrade extractor doesn't reject with 400 before the handler runs.
    async fn nip_fi_gate_status(
        state: Arc<AppState>,
        path: &str,
        extra_header_name: Option<&str>,
        extra_header_value: Option<&str>,
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let mut builder = Request::get(path)
            .header(axum::http::header::HOST, "relay.example")
            // WebSocket upgrade headers so axum's WebSocketUpgrade extractor
            // doesn't reject with 400/426 before the handler body runs.
            .header("Upgrade", "websocket")
            .header("Connection", "Upgrade")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        if let (Some(name), Some(value)) = (extra_header_name, extra_header_value) {
            builder = builder.header(name, value);
        }
        let req = builder.body(Body::empty()).expect("request");
        build_router(state)
            .oneshot(req)
            .await
            .expect("router response")
            .status()
    }

    /// Off mode reads no identity header: an upgrade with no header and one
    /// with a malformed header get the same status, outside {401, 403, 503}.
    /// This proves the NIP-FI gate is bypassed, not that the upgrade succeeds:
    /// without a database the request can stop later (e.g. tenant lookup 404).
    async fn assert_off_mode_ignores_header(path: &str, malformed: bool) {
        let absent = nip_fi_gate_status(nip_fi_off_state().await, path, None, None).await;
        let status = if malformed {
            nip_fi_gate_status(
                nip_fi_off_state().await,
                path,
                Some("Nostr-Federated-Identity"),
                Some("Basic not-a-bearer-token"),
            )
            .await
        } else {
            absent
        };
        for s in [absent, status] {
            assert!(
                !matches!(s.as_u16(), 401 | 403 | 503),
                "Off mode must not gate {path} (malformed={malformed}); got {s}"
            );
        }
        assert_eq!(status, absent, "Off mode must ignore the header on {path}");
    }

    #[tokio::test]
    async fn nip_fi_off_root_passes_without_header() {
        assert_off_mode_ignores_header("/", false).await;
    }

    #[tokio::test]
    async fn nip_fi_off_root_ignores_malformed_header() {
        assert_off_mode_ignores_header("/", true).await;
    }

    #[tokio::test]
    async fn nip_fi_off_audio_passes_without_header() {
        let path = format!("/huddle/{}/audio", uuid::Uuid::new_v4());
        assert_off_mode_ignores_header(&path, false).await;
    }

    #[tokio::test]
    async fn nip_fi_off_audio_ignores_malformed_header() {
        let path = format!("/huddle/{}/audio", uuid::Uuid::new_v4());
        assert_off_mode_ignores_header(&path, true).await;
    }

    #[tokio::test]
    async fn nip_fi_enforce_root_denies_missing_assertion_401() {
        let state = nip_fi_enforce_state().await;
        let status = nip_fi_gate_status(state, "/", None, None).await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "root WebSocket upgrade without assertion must be denied 401 in enforce mode"
        );
    }

    #[tokio::test]
    async fn nip_fi_enforce_audio_denies_missing_assertion_401() {
        let state = nip_fi_enforce_state().await;
        let channel_id = uuid::Uuid::new_v4();
        let path = format!("/huddle/{channel_id}/audio");
        let status = nip_fi_gate_status(state, &path, None, None).await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "audio WebSocket upgrade without assertion must be denied 401 in enforce mode"
        );
    }

    #[tokio::test]
    async fn nip_fi_enforce_root_denies_token_when_no_verifier_503() {
        let state = nip_fi_enforce_state().await;
        // A plausible but unverifiable bearer token on the correct header —
        // verifier is None (no JWKS). Expect 503 authorization unavailable.
        let status = nip_fi_gate_status(
            state,
            "/",
            Some("Nostr-Federated-Identity"),
            Some("Bearer eyJhbGciOiJFUzI1NiJ9.e30.sig"),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "root WebSocket upgrade with token but no verifier must be denied 503 in enforce mode"
        );
    }

    #[tokio::test]
    async fn nip_fi_enforce_audio_denies_token_when_no_verifier_503() {
        let state = nip_fi_enforce_state().await;
        let channel_id = uuid::Uuid::new_v4();
        let path = format!("/huddle/{channel_id}/audio");
        let status = nip_fi_gate_status(
            state,
            &path,
            Some("Nostr-Federated-Identity"),
            Some("Bearer eyJhbGciOiJFUzI1NiJ9.e30.sig"),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "audio WebSocket upgrade with token but no verifier must be denied 503 in enforce mode"
        );
    }

    // ── B4: non-upgrade document requests bypass the NIP-FI gate ─────────────
    //
    // A plain browser GET / or a NIP-11 content-negotiated request must reach
    // the NIP-11 fallback path, never the enforcement gate. The gate fires only
    // on genuine WebSocket upgrades (Connection/Upgrade headers present).
    //
    // Because the gate runs before bind_community, the WS-upgrade 401/503 tests
    // above are DB-free. Plain-GET requests, however, do reach bind_community
    // (the gate's non-upgrade else-branch skips the gate and falls through).
    // With an unseeded lazy pool, bind_community returns 404 — but that is NOT
    // a gate denial. These tests assert that the response is neither 401 nor 503
    // (gate denial codes), which holds regardless of host resolution state.
    //
    // Fix 6: corrected the DB-free comment (bind_community is reached by plain
    // GETs; only WS-upgrade requests skip the tenant lookup via the pre-gate path).
    //
    // Mutation evidence:
    //   A) Move the NIP-FI gate to fire on plain GETs too → response becomes
    //      401/503 → assertion `status != 401 && status != 503` panics.
    //   B) Key the gate on the Accept header → a WS request with Accept:
    //      text/html bypasses it → the 401/503 test below returns 101 → panics.

    /// Drive a plain (non-WS) GET request through the built router. Returns
    /// the HTTP status and, for NIP-11 responses, validates the JSON content.
    async fn nip_fi_non_upgrade_status(
        state: Arc<AppState>,
        path: &str,
        accept: Option<&str>,
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let mut builder = Request::get(path).header(axum::http::header::HOST, "relay.example");
        if let Some(accept_value) = accept {
            builder = builder.header("Accept", accept_value);
        }
        let req = builder.body(Body::empty()).expect("request");
        build_router(state)
            .oneshot(req)
            .await
            .expect("router response")
            .status()
    }

    #[tokio::test]
    async fn nip_fi_enforce_plain_get_not_gated_401_or_503() {
        let state = nip_fi_enforce_state().await;
        // A plain GET / without WS upgrade headers is not a WebSocket upgrade.
        // In enforce mode the NIP-FI gate must NOT intercept it — the response
        // must not be a gate denial (401/503). It may be a 404 from bind_community
        // (unseeded host) or 200 (NIP-11) with a seeded host; the gate invariant
        // holds either way.
        let status = nip_fi_non_upgrade_status(state, "/", None).await;
        assert_ne!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "plain GET / in enforce mode must not be gated 401"
        );
        assert_ne!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "plain GET / in enforce mode must not be gated 503"
        );
    }

    #[tokio::test]
    async fn nip_fi_enforce_nip11_content_negotiation_serves_200_not_401() {
        let state = nip_fi_enforce_state().await;
        // application/nostr+json short-circuits before the WS check; the
        // NIP-FI gate must never intercept it regardless of mode.
        let status = nip_fi_non_upgrade_status(state, "/", Some("application/nostr+json")).await;
        assert_eq!(
            status,
            axum::http::StatusCode::OK,
            "NIP-11 content-negotiated GET in enforce mode must return 200"
        );
    }

    #[tokio::test]
    async fn nip_fi_enforce_ws_upgrade_with_html_accept_is_gated_401() {
        let state = nip_fi_enforce_state().await;
        // A genuine WS upgrade request that also carries Accept: text/html
        // must still be gated. The gate must NOT key on Accept — it must key
        // on the Connection/Upgrade headers that make it a real WS upgrade.
        let status = nip_fi_gate_status(state, "/", Some("Accept"), Some("text/html")).await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "WS upgrade with Accept: text/html in enforce mode must still be denied 401"
        );
    }

    // ── B4 negative: single-header requests bypass the NIP-FI gate ───────────
    //
    // The gate fires ONLY when BOTH `Upgrade: websocket` AND a `Connection`
    // header carrying the `upgrade` token are present. A request with only one
    // of the two headers is not a valid WebSocket upgrade and must not be
    // intercepted by the NIP-FI enforcement gate.
    //
    // Mutation evidence:
    //   A) Change the gate to key on `Upgrade: websocket` alone (drop the
    //      Connection check) → the Upgrade-only test gets denied 401 instead of
    //      passing through → the assertion panics.
    //   B) Change the gate to key on `Connection: Upgrade` alone (drop the
    //      Upgrade check) → the Connection-only test gets denied 401 → panics.

    /// Drive a request that carries exactly `Upgrade: websocket` but no
    /// `Connection` header. Must not be gated — returns whatever the NIP-11
    /// or HTTP handler produces (not 401/503 from the NIP-FI gate).
    async fn nip_fi_upgrade_only_status(
        state: Arc<AppState>,
        path: &str,
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let req = Request::get(path)
            .header(axum::http::header::HOST, "relay.example")
            .header("Upgrade", "websocket")
            // Deliberately omit Connection header.
            .body(Body::empty())
            .expect("request");
        build_router(state)
            .oneshot(req)
            .await
            .expect("router response")
            .status()
    }

    /// Drive a request that carries `Connection: Upgrade` but no `Upgrade`
    /// header. Must not be gated by the NIP-FI enforcement logic.
    async fn nip_fi_connection_only_status(
        state: Arc<AppState>,
        path: &str,
    ) -> axum::http::StatusCode {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let req = Request::get(path)
            .header(axum::http::header::HOST, "relay.example")
            .header("Connection", "Upgrade")
            // Deliberately omit Upgrade header.
            .body(Body::empty())
            .expect("request");
        build_router(state)
            .oneshot(req)
            .await
            .expect("router response")
            .status()
    }

    #[tokio::test]
    async fn b4_upgrade_only_no_connection_header_not_gated() {
        let state = nip_fi_enforce_state().await;
        // Upgrade: websocket present, Connection absent → not a valid WS
        // upgrade handshake → must NOT be denied by the NIP-FI gate.
        // The request falls through to the NIP-11 / HTTP handler, which
        // returns 200 (NIP-11 JSON) or 426 (Upgrade Required) — not 401/503.
        let status = nip_fi_upgrade_only_status(state, "/").await;
        assert_ne!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "B4: Upgrade-only request (no Connection header) must not be denied 401 by NIP-FI gate"
        );
        assert_ne!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "B4: Upgrade-only request (no Connection header) must not be denied 503 by NIP-FI gate"
        );
    }

    #[tokio::test]
    async fn b4_connection_upgrade_only_no_upgrade_header_not_gated() {
        let state = nip_fi_enforce_state().await;
        // Connection: Upgrade present, Upgrade absent → not a valid WS
        // upgrade handshake → must NOT be denied by the NIP-FI gate.
        let status = nip_fi_connection_only_status(state, "/").await;
        assert_ne!(
            status,
            axum::http::StatusCode::UNAUTHORIZED,
            "B4: Connection-only request (no Upgrade header) must not be denied 401 by NIP-FI gate"
        );
        assert_ne!(
            status,
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "B4: Connection-only request (no Upgrade header) must not be denied 503 by NIP-FI gate"
        );
    }

    #[path = "policy_sweep_postgres_tests.rs"]
    mod policy_sweep;

    // ── F6: document fallback (postgres-only) ───────────────────────────────────
    //
    // A no-`Accept` plain GET / to a successfully mapped host must bypass the
    // NIP-FI gate, pass `bind_community`, and reach the NIP-11 document fallback
    // at `router.rs:493`. The test seeds a community, fires a plain GET with the
    // community's host, and asserts 200 + NIP-11 JSON content.
    //
    // A lazy-pool state cannot seed the community — this test belongs in the
    // isolated postgres lane so it has a real DB. It is gated `#[ignore]` so it
    // does not run in the unit-test lane where no DB is available.
    mod postgres_tests {
        use super::*;
        use std::sync::Arc;

        // Pins: a real shadow root handshake runs the upgrade check once, and
        // a passing assertion closed before AUTH records no verdict.
        // Mutation: re-running the fallback whenever no assertion is held
        // doubles the verifier call; recording at upgrade adds a record.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_root_handshake_is_checked_once() {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);

            let base = real_db_state().await.expect("PostgreSQL must be available");
            let community_id = uuid::Uuid::new_v4();
            let host = format!("shadow-ws-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(base.db.pool())
                .await
                .expect("seed community");
            let verifier = Arc::new(ScriptedVerifier::new(Ok(Some(
                nostr::Keys::generate().public_key(),
            ))));
            let mut state = (*base).clone();
            let config = Arc::make_mut(&mut state.config);
            config.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
            config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                &format!("https://{host}"),
                &["https://issuer.test"],
            );
            state.nip_fi_verifier = Some(verifier.clone());

            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let app = build_router(Arc::new(state))
                .into_make_service_with_connect_info::<std::net::SocketAddr>();
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let mut req = format!("ws://{addr}/")
                .into_client_request()
                .expect("request");
            req.headers_mut().insert("host", host.parse().unwrap());
            req.headers_mut()
                .insert("nostr-federated-identity", "Bearer a.b.c".parse().unwrap());
            let (client, resp) = connect_async(req)
                .await
                .expect("shadow admits the handshake");
            assert_eq!(resp.status(), axum::http::StatusCode::SWITCHING_PROTOCOLS);
            drop(client);
            server.abort();

            let records: u64 = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "buzz_nip_fi_shadow_total")
                .map(|(.., value)| match value {
                    metrics_util::debugging::DebugValue::Counter(n) => n,
                    _ => 0,
                })
                .sum();
            assert_eq!((verifier.calls(), records), (1, 0));
        }

        // Pins the guard order for a Host mapped in config but absent from the
        // communities table: Off's rejection is unchanged and shadow records
        // the verdict enforce's guard reaches first — `assertion/missing`
        // without one (enforce: 401), an admit with a valid one (enforce:
        // the guard passes and the handler's 404 is no NIP-FI denial).
        // Mutation: recording `community` in `observe_unbound` whenever the
        // Host is unbound, or replaying the handler order, fails both rows.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_db_unmapped_host_records_the_guard_verdict() {
            let base = real_db_state().await.expect("PostgreSQL must be available");
            let host = format!("unmapped-{}.example", uuid::Uuid::new_v4().simple());
            let with_mode = |mode| {
                let mut state = (*base).clone();
                let config = Arc::make_mut(&mut state.config);
                config.nip_fi.mode = mode;
                config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                    &format!("https://{host}"),
                    &["https://issuer.test"],
                );
                state.nip_fi_verifier = Some(Arc::new(ScriptedVerifier::new(Ok(Some(
                    nostr::Keys::generate().public_key(),
                )))));
                Arc::new(state)
            };
            for (assertion, stage, outcome) in [
                (None, "assertion", "missing"),
                (Some("Bearer a.b.c"), "admit", "admit"),
            ] {
                let labels = shadow_matches_off_with_one_record(
                    with_mode(buzz_auth::NipFiMode::Off),
                    with_mode(buzz_auth::NipFiMode::Shadow),
                    || {
                        let mut req =
                            axum::http::Request::post("/api/invites").header("host", &host);
                        if let Some(token) = assertion {
                            req = req.header(buzz_auth::CLIENT_ATTACHED_HEADER, token);
                        }
                        req.body(axum::body::Body::empty()).unwrap()
                    },
                )
                .await
                .0;
                for label in [
                    format!("\"stage\", \"{stage}\""),
                    format!("\"outcome\", \"{outcome}\""),
                    format!("\"community\", \"https://{host}\""),
                ] {
                    assert!(labels.contains(&label), "{assertion:?}: {labels}");
                }
            }
        }

        // Pins: the workflow handler's shared NIP-98 closure keeps the dev
        // `X-Pubkey` proof unsigned, so shadow admits it as Off does but
        // records a NIP-98 would-deny; only the guard verifies, as in enforce.
        // Mutation: dropping the unsigned marker records `admit`.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_workflow_never_counts_x_pubkey_as_an_enforce_proof() {
            use tower::ServiceExt;
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);

            let base = real_db_state().await.expect("PostgreSQL must be available");
            let community_id = uuid::Uuid::new_v4();
            let host = format!("shadow-wf-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(base.db.pool())
                .await
                .expect("seed community");
            let key = nostr::Keys::generate().public_key();
            let verifier = Arc::new(ScriptedVerifier::new(Ok(Some(key))));
            let mut state = (*base).clone();
            let config = Arc::make_mut(&mut state.config);
            config.require_auth_token = false;
            config.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
            config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                &format!("https://{host}"),
                &["https://issuer.test"],
            );
            state.nip_fi_verifier = Some(verifier.clone());

            let req = axum::http::Request::get(format!("/workflows/{}/runs", uuid::Uuid::nil()))
                .header("host", &host)
                .header("x-pubkey", key.to_hex())
                .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer a.b.c")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = build_router(Arc::new(state)).oneshot(req).await.unwrap();
            assert_ne!(
                resp.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "admitted"
            );

            let stages: Vec<String> = snapshotter
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(k, ..)| k.key().name() == "buzz_nip_fi_shadow_total")
                .filter_map(|(k, ..)| {
                    let stage = k.key().labels().find(|l| l.key() == "stage")?;
                    Some(stage.value().to_owned())
                })
                .collect();
            assert_eq!((stages, verifier.calls()), (vec!["nip98".to_owned()], 1));
        }

        fn nip98(keys: &nostr::Keys, url: &str, method: &str) -> String {
            use base64::Engine as _;
            let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
                .tags([
                    nostr::Tag::parse(["u", url]).unwrap(),
                    nostr::Tag::parse(["method", method]).unwrap(),
                    // A distinct event per call: Off and Shadow share Redis.
                    nostr::Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
                ])
                .sign_with_keys(keys)
                .unwrap();
            let json = serde_json::to_string(&event).unwrap();
            format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD.encode(json)
            )
        }

        /// Off and Shadow states on a seeded, mapped Host whose assertion
        /// names `key`; each gets its own pool so a row may close it.
        async fn seeded_pair(
            key: nostr::PublicKey,
        ) -> (String, buzz_core::CommunityId, [Arc<AppState>; 2]) {
            let probe = real_db_state().await.expect("PostgreSQL must be available");
            let community_id = uuid::Uuid::new_v4();
            let host = format!("shadow-row-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(probe.db.pool())
                .await
                .expect("seed community");
            let mut states = Vec::new();
            for mode in [buzz_auth::NipFiMode::Off, buzz_auth::NipFiMode::Shadow] {
                let mut state = (*real_db_state().await.unwrap()).clone();
                let config = Arc::make_mut(&mut state.config);
                config.relay_url = "wss://relay.example".to_owned();
                config.require_relay_membership = true;
                config.nip_fi.mode = mode;
                config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                    &format!("https://{host}"),
                    &["https://issuer.test"],
                );
                // Real Redis so admission reaches the handler, not the
                // fail-closed rate limiter.
                let redis = buzz_pubsub::redis_connection(
                    &std::env::var("REDIS_URL").unwrap_or("redis://127.0.0.1:6379".into()),
                )
                .unwrap();
                state.admission_rate_limiter = Arc::new(
                    buzz_pubsub::rate_limiter::RedisRateLimiter::new(redis.clone()),
                );
                state.nip98_replay =
                    Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(redis.clone()));
                state.redis_pool = redis;
                state.nip_fi_verifier = Some(Arc::new(ScriptedVerifier::new(Ok(Some(key)))));
                states.push(Arc::new(state));
            }
            let community = buzz_core::CommunityId::from_uuid(community_id);
            (host, community, states.try_into().ok().unwrap())
        }

        // Pins Off parity on a seeded Host for the bridge's payload strictness
        // and junk proofs, Blossom reads, and the Git membership lookup
        // failure. Each row matches Off byte for byte, leaves exactly one
        // shadow verdict, and the expected strict-proof side checks.
        // Mutation: recording the bridge strict proof twice, requiring the
        // payload tag in shadow, or answering the Git lookup failure with the
        // NIP-FI 503 in shadow each fails a row.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_seeded_host_rows_match_off() {
            let keys = nostr::Keys::generate();
            let sha = "a".repeat(64);
            let body = serde_json::to_vec(
                &nostr::EventBuilder::new(nostr::Kind::TextNote, "hi")
                    .sign_with_keys(&keys)
                    .unwrap(),
            )
            .unwrap();
            let git = "/git/o/r.git/info/refs?service=git-upload-pack";
            // (method, path, proof, body, strict-proof outcomes, close the pool)
            type Row<'a> = (
                &'a str,
                String,
                Option<&'a str>,
                Vec<u8>,
                Vec<&'a str>,
                bool,
            );
            let rows: Vec<Row> = vec![
                (
                    "POST",
                    "/events".into(),
                    None,
                    body.clone(),
                    vec!["rejected"],
                    false,
                ),
                (
                    "POST",
                    "/events".into(),
                    Some("Nostr !!junk!!"),
                    body,
                    vec!["rejected"],
                    false,
                ),
                (
                    "GET",
                    format!("/media/{sha}"),
                    None,
                    Vec::new(),
                    vec!["rejected"],
                    false,
                ),
                ("GET", git.into(), None, Vec::new(), vec![], true),
            ];
            for (method, path, proof, body, strict, close) in rows {
                let (host, community, [off, shadow]) = seeded_pair(keys.public_key()).await;
                let signed_path = path.split("/info/refs").next().unwrap();
                let url = format!("https://{host}{signed_path}");
                if close {
                    // Fail the membership lookup after the tenant bound: Off
                    // runs first, then Shadow, each against its own pool.
                    use crate::nip_fi_test_hooks::git_membership_hook::arm;
                    let (off_pool, shadow_pool) = (off.db.pool().clone(), shadow.db.pool().clone());
                    let mut gate = arm(community);
                    tokio::spawn(async move {
                        for pool in [off_pool, shadow_pool] {
                            let (arrived, release) = gate;
                            arrived.await.unwrap();
                            pool.close().await;
                            // Re-arm before releasing, so Shadow's request
                            // cannot reach the hook unarmed.
                            gate = arm(community);
                            release.notify_one();
                        }
                    });
                }
                let (_, outcomes) = shadow_matches_off_with_one_record(off, shadow, || {
                    axum::http::Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("host", &host)
                        .header(
                            "authorization",
                            proof.map_or_else(|| nip98(&keys, &url, method), str::to_owned),
                        )
                        .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer a.b.c")
                        .body(axum::body::Body::from(body.clone()))
                        .unwrap()
                })
                .await;
                assert_eq!(outcomes, strict, "{method} {path} {proof:?}");
            }
        }

        // Pins Off parity on a seeded Host for the remaining NIP-FI routes:
        // a signed NIP-98 proof and an attached assertion leave Off's exact
        // response and exactly one shadow verdict.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_seeded_host_remaining_routes_match_off() {
            let keys = nostr::Keys::generate();
            let sha = "a".repeat(64);
            let branch = format!("/git/{sha}/r/default-branch");
            let filter = br#"{"kinds":[1],"limit":1}"#.to_vec();
            let rows = [
                ("POST", "/query".to_owned(), filter.clone()),
                ("POST", "/count".to_owned(), filter),
                ("GET", "/moderation/reports".to_owned(), Vec::new()),
                ("HEAD", format!("/media/{sha}"), Vec::new()),
                ("GET", format!("/media/{sha}"), Vec::new()),
                ("GET", branch.clone(), Vec::new()),
                ("POST", branch, br#"{"branch":"main"}"#.to_vec()),
                (
                    "POST",
                    "/gifs/search".to_owned(),
                    br#"{"q":"cat"}"#.to_vec(),
                ),
                ("POST", "/gifs/share".to_owned(), br#"{"id":"x"}"#.to_vec()),
                (
                    "POST",
                    "/profiles/search".to_owned(),
                    br#"{"query":"wes"}"#.to_vec(),
                ),
                ("POST", "/api/invites".to_owned(), b"{}".to_vec()),
                (
                    "GET",
                    format!("/workflows/{}/runs", uuid::Uuid::nil()),
                    Vec::new(),
                ),
            ];
            for (method, path, body) in rows {
                let (host, _, [off, shadow]) = seeded_pair(keys.public_key()).await;
                let url = format!("https://{host}{path}");
                shadow_matches_off_with_one_record(off, shadow, || {
                    axum::http::Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("host", &host)
                        .header("content-type", "application/json")
                        .header("authorization", nip98(&keys, &url, method))
                        .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer a.b.c")
                        .body(axum::body::Body::from(body.clone()))
                        .unwrap()
                })
                .await;
            }
        }

        pub(super) async fn real_db_state() -> Option<Arc<AppState>> {
            let db_url = crate::test_support::database_url();
            let pool = sqlx::PgPool::connect(&db_url).await.ok()?;

            let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
            config.require_relay_membership = false;
            config.redis_url = "redis://127.0.0.1:1".to_string();
            config.database_url = db_url;
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub manager"),
            );
            let auth = buzz_auth::AuthService::new(config.auth.clone());
            let audit = buzz_audit::AuditService::new(pool.clone());
            let search = buzz_search::SearchService::new(pool.clone());
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");
            let (state, _shutdown) = AppState::new(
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
            Some(Arc::new(state))
        }

        /// F6: a no-Accept plain GET to a mapped host returns 200 + NIP-11 JSON.
        ///
        /// The test seeds a community, sends a plain GET with the community's
        /// host (no Accept header), and asserts 200. This proves the no-Accept
        /// path reaches the NIP-11 document fallback (`router.rs:493`) and that
        /// the NIP-FI gate does not intercept plain GET traffic.
        ///
        /// ## Mutation oracle
        ///
        /// A) Move the document fallback behind an additional NIP-FI gate check →
        ///    plain GET is denied (401/503) → assertion panics.
        ///
        /// B) Remove `bind_community` from the router path → every plain GET
        ///    returns 404 regardless of the host → 200 assertion panics.
        ///
        /// C) Serve plain GET from a different code path (e.g., gate fires before
        ///    `bind_community`) → 401 is returned → 200 assertion panics.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn f6_plain_get_mapped_host_returns_nip11_200() {
            use axum::body::Body;
            use axum::http::Request;
            use tower::ServiceExt;
            use uuid::Uuid;

            let state = real_db_state()
                .await
                .expect("F6: PostgreSQL must be available — set BUZZ_TEST_DATABASE_URL or start local postgres");
            let pool = state.db.pool().clone();

            // Seed a community with a unique host.
            let community_id = Uuid::new_v4();
            let host = format!("f6-test-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("F6: seed community");

            // Plain GET / with the community's host — no Accept header.
            let req = Request::get("/")
                .header(axum::http::header::HOST, &host)
                .body(Body::empty())
                .expect("F6: build request");

            let response = build_router(state)
                .oneshot(req)
                .await
                .expect("F6: router response");

            assert_eq!(
                response.status(),
                axum::http::StatusCode::OK,
                "F6: plain GET to a mapped host must return 200 (NIP-11 document fallback);\n                 Mutation oracle A: gate intercepts plain GET → 401/503 → panics.\n                 Mutation oracle B: bind_community removed → 404 → panics."
            );

            // Assert the body is NIP-11 JSON (has `supported_nips` field).
            let body_bytes = axum::body::to_bytes(response.into_body(), 1024 * 64)
                .await
                .expect("F6: read body");
            let body: serde_json::Value =
                serde_json::from_slice(&body_bytes).expect("F6: body must be valid JSON");
            assert!(
                body.get("supported_nips").is_some(),
                "F6: response body must be NIP-11 JSON with `supported_nips` field; got {body}"
            );
        }

        /// Verifier whose first call admits `key` and whose second call
        /// returns `second`. Counts every call.
        struct TwoStepVerifier {
            key: nostr::PublicKey,
            second: Result<(), buzz_auth::VerifierError>,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl buzz_auth::VerifyAssertion for TwoStepVerifier {
            fn verify_assertion(
                &self,
                _token: &str,
                _community: &buzz_auth::CommunityBinding,
            ) -> Result<buzz_auth::VerifiedAssertion, buzz_auth::VerifierError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n >= 1 {
                    self.second?;
                }
                Ok(buzz_auth::VerifiedAssertion::for_test(
                    Some(self.key),
                    vec![chrono::Utc::now() + chrono::Duration::hours(1)],
                ))
            }
        }

        /// Send a NIP-98-signed, assertion-carrying GET for a workflow's runs
        /// through the real router on a seeded Host. Returns the response and
        /// the verifier call count.
        async fn routed_workflow_runs(
            second: Result<(), buzz_auth::VerifierError>,
        ) -> (axum::http::StatusCode, Vec<u8>, usize) {
            use axum::body::Body;
            use axum::http::Request;
            use base64::Engine as _;
            use tower::ServiceExt;
            use uuid::Uuid;

            let base = real_db_state()
                .await
                .expect("PostgreSQL must be available — set BUZZ_TEST_DATABASE_URL");
            let pool = base.db.pool().clone();
            let community_id = Uuid::new_v4();
            let host = format!("reverify-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(&pool)
                .await
                .expect("seed community");

            let keys = nostr::Keys::generate();
            let verifier = Arc::new(TwoStepVerifier {
                key: keys.public_key(),
                second,
                calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://relay.example");
            state.config = Arc::new(config);
            state.nip_fi_verifier = Some(verifier.clone());

            let path = format!("/workflows/{}/runs", Uuid::new_v4());
            let scheme = if state.config.relay_url.trim_start().starts_with("wss://") {
                "https"
            } else {
                "http"
            };
            let url = format!("{scheme}://{host}{path}");
            let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
                .tags([
                    nostr::Tag::parse(["u", url.as_str()]).expect("u tag"),
                    nostr::Tag::parse(["method", "GET"]).expect("method tag"),
                ])
                .sign_with_keys(&keys)
                .expect("sign NIP-98");
            let auth = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&event).expect("event json"))
            );

            let req = Request::get(&path)
                .header(axum::http::header::HOST, &host)
                .header(axum::http::header::AUTHORIZATION, auth)
                .header("Nostr-Federated-Identity", "Bearer a.b.c")
                .body(Body::empty())
                .expect("request");
            let resp = build_router(Arc::new(state))
                .oneshot(req)
                .await
                .expect("router response");
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .expect("body")
                .to_vec();
            let calls = verifier.calls.load(std::sync::atomic::Ordering::SeqCst);
            (status, body, calls)
        }

        // Pins guard + handler double verification on one routed request: the
        // guard's verify succeeds, handler admission re-verifies and its
        // failure decides the response.
        // Mutation: reusing the guard's verdict in admission (skipping the
        // second verify) admits the request and the count is 1.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn characterize_routed_request_reverifies_in_admission() {
            use buzz_auth::VerifierError;
            let rows = [
                (
                    VerifierError::Expired,
                    axum::http::StatusCode::FORBIDDEN,
                    &b"evidence rejected\n"[..],
                ),
                (
                    VerifierError::KeySourceUnavailable,
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    &b"authorization unavailable\n"[..],
                ),
            ];
            for (err, status, body) in rows {
                let (got_status, got_body, calls) = routed_workflow_runs(Err(err)).await;
                assert_eq!(calls, 2, "guard and admission each verify once: {err:?}");
                assert_eq!(got_status, status, "{err:?}");
                assert_eq!(got_body, body, "{err:?}");
            }
        }

        // Control: both verifies succeed, so the request passes NIP-FI
        // admission with two verifies and is answered by the handler's next
        // step, rate-limit admission, which fails closed because this
        // fixture's Redis is unreachable.
        #[tokio::test]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn characterize_routed_request_passes_after_two_verifies() {
            let (status, body, calls) = routed_workflow_runs(Ok(())).await;
            assert_eq!(calls, 2);
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            let body: serde_json::Value =
                serde_json::from_slice(&body).expect("rate-limit response is JSON");
            assert_eq!(
                body,
                serde_json::json!({"error": "rate-limited: shared admission unavailable"})
            );
        }

        /// Through `build_router`, a root upgrade without an assertion hands
        /// its shadow line to the socket, which writes it at the verified AUTH
        /// with that key while the socket stays open. Mutation: passing `None`
        /// instead of `shadow_line` to `handle_connection` writes the line as
        /// `absent` at upgrade.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres — runs in postgres-ci nextest lane"]
        async fn shadow_root_router_writes_line_at_auth_while_open() {
            use futures_util::{SinkExt as _, StreamExt as _};
            use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
            let log = crate::nip_fi_shadow::tests::WouldDenyLog::capture();
            let base = real_db_state().await.expect("PostgreSQL must be available");
            let community_id = uuid::Uuid::new_v4();
            let host = format!("shadow-router-{}.example", community_id.simple());
            sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
                .bind(community_id)
                .bind(&host)
                .execute(base.db.pool())
                .await
                .expect("seed community");
            let mut state = (*base).clone();
            let config = Arc::make_mut(&mut state.config);
            config.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
            config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test(
                &format!("https://{host}"),
                &["https://issuer.test"],
            );
            let tenant = buzz_core::tenant::TenantContext::resolved(
                buzz_core::tenant::CommunityId::from_uuid(community_id),
                host.clone(),
            );
            let relay_url: nostr::RelayUrl =
                crate::api::bridge::nip42_expected_relay_url(&state.config.relay_url, &tenant)
                    .parse()
                    .expect("expected NIP-42 relay URL");

            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let app = build_router(Arc::new(state))
                .into_make_service_with_connect_info::<std::net::SocketAddr>();
            let server = tokio::spawn(async move { axum::serve(listener, app).await });
            let mut req = format!("ws://{addr}/")
                .into_client_request()
                .expect("request");
            req.headers_mut().insert("host", host.parse().unwrap());
            let (mut client, _) = connect_async(req).await.expect("shadow admits the upgrade");

            let Some(Ok(Message::Text(challenge))) = client.next().await else {
                panic!("expected AUTH challenge")
            };
            let challenge: serde_json::Value =
                serde_json::from_str(&challenge).expect("challenge json");
            let key = nostr::Keys::generate();
            let auth =
                nostr::EventBuilder::auth(challenge[1].as_str().expect("challenge"), relay_url)
                    .sign_with_keys(&key)
                    .expect("sign AUTH");
            client
                .send(Message::Text(
                    serde_json::json!(["AUTH", auth]).to_string().into(),
                ))
                .await
                .expect("send AUTH");
            let ok = loop {
                match client.next().await {
                    Some(Ok(Message::Text(ok))) => break ok,
                    Some(Ok(Message::Ping(_))) => {}
                    other => panic!("expected AUTH OK, got {other:?}"),
                }
            };
            assert!(ok.contains("true"), "AUTH must succeed: {ok}");

            let lines = log.lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            let proven = format!("pubkey=\"{}\"", key.public_key().to_hex());
            assert!(lines[0].contains(&proven), "{lines:?}");
            drop(client);
            server.abort();
        }
    }

    // ── nip_fi_assertion_guard: fail-closed classification tests ─────────────
    //
    // ## What these tests prove
    //
    // `nip_fi_assertion_guard` is the crypto backstop for NIP-FI route
    // classification.  These unit tests directly verify the exempt-prefix
    // matching logic that determines whether a request is guarded or not.
    //
    // The key property: a non-exempt path with no assertion header must be
    // denied in Enforce mode, even if the handler does NOT call
    // `admit_nip_fi_http_on_state`.  This is the belt — a handler that omits
    // its gate cannot bypass the missing/invalid-assertion rejection.
    // Key pairing and the deny map are NOT covered by this guard: they run
    // only in handlers that call `admit_nip_fi_http_on_state`.
    //
    // ## Dummy-route failure-mode demonstration (for code review)
    //
    // To confirm the failure mode is dead:
    //   1. In `build_router` add a handler with no NIP-FI gate:
    //      `.route("/dummy-unclassified", get(|| async { "hello" }))`
    //      (Do NOT add "/dummy-unclassified" to NIP_FI_EXEMPT_PREFIXES.)
    //   2. Deploy with NIP-FI in Enforce mode.
    //   3. Send `GET /dummy-unclassified` with valid NIP-98 but no assertion.
    //   4. Response: 401 `authentication required\n` from the guard.
    //   5. Revert the dummy route.
    //
    // This is the mechanism the tests below exercise at the unit level.

    /// Returns true when `path` is exempt per `NIP_FI_EXEMPT_PREFIXES`.
    /// Mirrors the matching logic in `nip_fi_assertion_guard`.
    fn is_exempt(path: &str) -> bool {
        NIP_FI_EXEMPT_PREFIXES.iter().any(|pattern| {
            if *pattern == "/" {
                return path == "/";
            }
            if pattern.ends_with('/') {
                return path.starts_with(pattern);
            }
            if path == *pattern {
                return true;
            }
            if let Some(rest) = path.strip_prefix(pattern) {
                return rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#');
            }
            false
        })
    }

    // Exempt paths — guard must pass these through in Enforce mode.
    #[test]
    fn exempt_paths_are_recognized() {
        // Root exact match
        assert!(is_exempt("/"), "/ must be exempt (WS + NIP-11)");
        assert!(!is_exempt("/events"), "POST /events must NOT be exempt");
        // Exact-match entries must not bleed into adjacent paths
        assert!(
            !is_exempt("/info-extra"),
            "/info-extra must NOT match /info"
        );
        assert!(!is_exempt("/healthz"), "/healthz must NOT match /health");

        // Probes
        assert!(is_exempt("/health"));
        assert!(is_exempt("/_liveness"));
        assert!(is_exempt("/_readiness"));

        // Pre-membership
        assert!(is_exempt("/api/invites/claim"));
        assert!(is_exempt("/api/invites/accept-policy"));

        // Public docs
        assert!(is_exempt("/api/join-policy"));
        assert!(is_exempt("/api/join-policy/terms"));
        assert!(is_exempt("/api/join-policy/privacy"));

        // Webhook (prefix)
        assert!(is_exempt("/hooks/abc123"));
        assert!(!is_exempt("/hooksnot"), "/hooksnot must not match /hooks/");

        // Operator / admin subtrees
        assert!(is_exempt("/operator/communities"));
        assert!(is_exempt("/api/admin/v1/something"));

        // SPA / assets
        assert!(is_exempt("/assets/main.js"));
        assert!(is_exempt("/invite/abc"));
        assert!(is_exempt("/repos"));
        assert!(is_exempt("/repos/owner/name"));
    }

    // Protected paths — guard must deny these in Enforce mode.
    #[test]
    fn protected_paths_are_not_exempt() {
        assert!(!is_exempt("/events"), "POST /events must be protected");
        assert!(!is_exempt("/query"), "POST /query must be protected");
        assert!(!is_exempt("/count"), "POST /count must be protected");
        assert!(
            !is_exempt("/gifs/search"),
            "POST /gifs/search must be protected"
        );
        assert!(
            !is_exempt("/gifs/share"),
            "POST /gifs/share must be protected"
        );
        assert!(
            !is_exempt("/profiles/search"),
            "POST /profiles/search must be protected"
        );
        assert!(
            !is_exempt("/workflows/abc/runs"),
            "GET /workflows must be protected"
        );
        assert!(
            !is_exempt("/moderation/reports"),
            "GET /moderation/reports must be protected"
        );
        assert!(
            !is_exempt("/moderation/audit"),
            "GET /moderation/audit must be protected"
        );
        assert!(
            !is_exempt("/moderation/restricted"),
            "GET /moderation/restricted must be protected"
        );
        assert!(
            !is_exempt("/api/invites"),
            "POST /api/invites (mint) must be protected"
        );
        assert!(!is_exempt("/upload"), "PUT /upload must be protected");
        assert!(
            !is_exempt("/media/upload"),
            "PUT /media/upload must be protected"
        );
        assert!(
            !is_exempt("/media/deadbeef.bin"),
            "GET /media/{{sha}} must be protected"
        );
    }

    // Regression: a newly added unclassified path must NOT be exempt by default.
    // If a developer adds a route and forgets to add it to NIP_FI_EXEMPT_PREFIXES,
    // `is_exempt` returns false → the guard denies in Enforce mode.
    // This test proves that the default is DENY, not ADMIT.
    #[test]
    fn unclassified_path_is_not_exempt_by_default() {
        // A path that looks plausibly authenticated but was just added:
        assert!(
            !is_exempt("/api/new-feature/data"),
            "newly added unclassified path must default to NOT exempt; \
             if this fails, NIP_FI_EXEMPT_PREFIXES has an overly broad entry"
        );
        assert!(
            !is_exempt("/api/invites/revoke"),
            "POST /api/invites/revoke must be protected"
        );
        assert!(
            !is_exempt("/api/invites/new-endpoint"),
            "a new invite sub-path must not be exempt just because /api/invites/ exists; \
             only /api/invites/claim and /api/invites/accept-policy are explicitly exempt"
        );
    }

    // ── F6: admin SPA document paths are NOT broadly exempt ─────────────────
    //
    // Admin SPA document routes (`/reports`, `/reports/<id>`, `/feedback`) are
    // served by the SPA fallback on the admin host.  They are NOT in
    // `NIP_FI_EXEMPT_PREFIXES` — the broad exempt list would make `/reports`
    // exempt on tenant hosts too, which is unintentional.  Instead, the guard
    // exempts them conditionally via a host-qualified `is_admin_spa_path` +
    // `is_admin_host` check (see `nip_fi_assertion_guard`).
    //
    // This test proves two things:
    // 1. `is_admin_spa_path` recognises the admin document routes.
    // 2. These paths are NOT broadly exempt (no entry in NIP_FI_EXEMPT_PREFIXES)
    //    so tenant hosts remain protected.
    //
    // Mutation evidence: adding "/reports" to NIP_FI_EXEMPT_PREFIXES makes
    // `is_exempt("/reports")` return true and the assertion below panics.
    #[test]
    fn admin_spa_paths_are_not_broadly_exempt_but_are_admin_spa_paths() {
        // /reports and /feedback ARE admin SPA document paths.
        assert!(
            is_admin_spa_path("/reports"),
            "/reports must be an admin SPA path (for host-qualified exemption)"
        );
        assert!(
            is_admin_spa_path("/reports/abc-123"),
            "/reports/<id> must be an admin SPA path"
        );
        assert!(
            is_admin_spa_path("/feedback"),
            "/feedback must be an admin SPA path"
        );
        assert!(
            is_admin_spa_path("/feedback/abc"),
            "/feedback/<id> must be an admin SPA path"
        );

        // But they are NOT in NIP_FI_EXEMPT_PREFIXES (not broadly exempt).
        // The guard exempts them only when the request is on the admin host.
        assert!(
            !is_exempt("/reports"),
            "/reports must NOT be broadly exempt; exemption is host-qualified in the guard"
        );
        assert!(
            !is_exempt("/reports/abc-123"),
            "/reports/<id> must NOT be broadly exempt"
        );
        assert!(
            !is_exempt("/feedback"),
            "/feedback must NOT be broadly exempt"
        );
        assert!(
            !is_exempt("/feedback/abc"),
            "/feedback/<id> must NOT be broadly exempt"
        );
    }

    // ── F6: build_router guard navigation — host-qualified admin exemption ───
    //
    // Proves that the `is_admin_spa_path(path) && is_admin_host(...)` check in
    // `nip_fi_assertion_guard` (router.rs:215-217) does exactly what it says:
    //
    //   • `/reports` on the admin host → HTML (guard exempts it, SPA fallback serves it)
    //   • `/reports` on a tenant host → 503 (guard NOT exempted; DenyProtected denies it)
    //
    // Falsifying mutation: remove the `is_admin_spa_path(path) && ...` branch at
    // router.rs:215-217.  The admin-host request then reaches the DenyProtected
    // branch and returns 503 — the assertion below panics instead of returning
    // HTML.  The path-classification tests (`admin_spa_paths_are_not_broadly_exempt_*`)
    // would still pass because they only test the helper functions, not the guard.
    //
    // DenyProtected is used here because it denies unconditionally without
    // needing a verifier, making the test self-contained and infrastructure-free.
    #[tokio::test]
    async fn build_router_admin_spa_path_exempt_on_admin_host_denied_on_tenant_host() {
        use buzz_auth::NipFiMode;

        let admin_dir = tempfile::tempdir().expect("admin bundle dir");
        let web_dir = tempfile::tempdir().expect("public bundle dir");
        write_bundle(admin_dir.path());
        write_bundle(web_dir.path());

        // Build a DenyProtected-mode state using the same SPA helper, but with
        // the NIP-FI mode overridden after config construction.
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;
        config.redis_url = "redis://127.0.0.1:1".to_string();
        config.web_dir = Some(web_dir.path().to_path_buf());
        config.admin = Some(crate::config::AdminConfig {
            host: "admin.example".to_string(),
            auth: crate::config::AdminAuth::Disabled,
            web_dir: Some(admin_dir.path().to_path_buf()),
        });
        config.nip_fi.mode = NipFiMode::DenyProtected;

        let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(pool.clone());
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(pool.clone());
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (state, _audit_shutdown) = AppState::new(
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
        let state = Arc::new(state);

        // Admin host: /reports must be exempted (guard lets it through → SPA serves HTML).
        let admin_response = spa_response(state.clone(), "admin.example", "/reports").await;
        assert_ne!(
            admin_response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "/reports on the admin host must NOT be denied 503 in DenyProtected mode; \
             the host-qualified admin SPA exemption in nip_fi_assertion_guard must fire. \
             Falsifying mutation: remove `is_admin_spa_path(path) && is_admin_host(...)` at router.rs:215-217"
        );
        // The SPA fallback serves the index document.
        assert_eq!(
            admin_response.status(),
            axum::http::StatusCode::OK,
            "/reports on the admin host must be served as an SPA document"
        );

        // Tenant host: /reports is NOT exempt (guard denies it with 503 DenyProtected).
        let tenant_response = spa_response(state.clone(), "tenant.example", "/reports").await;
        assert_eq!(
            tenant_response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "/reports on a tenant host must be denied 503 in DenyProtected mode; \
             the guard exemption must NOT fire for non-admin hosts. \
             Falsifying mutation: remove the is_admin_host check — tenant host would \
             then match is_admin_spa_path and bypass the guard"
        );
    }

    // ── F6 (extended): complete admin SPA matrix ─────────────────────────────
    //
    // Proves that the `is_admin_spa_path(path) && is_admin_host(...)` exemption
    // covers all admin document routes (`/reports`, `/reports/<id>`, `/feedback`)
    // in both Enforce and DenyProtected modes, and that none of these are
    // accidentally exempted on tenant hosts.
    //
    // The existing `build_router_admin_spa_path_exempt_on_admin_host_denied_on_tenant_host`
    // test covers `/reports` in DenyProtected.  This test fills the matrix.
    //
    // Falsifying mutation (coverage of all paths): replacing `is_admin_spa_path`
    // with a hardcoded `/reports`-only check would cause the `/reports/<id>` and
    // `/feedback` rows to return 503 on the admin host → assertions fire.
    #[tokio::test]
    async fn build_router_admin_spa_full_matrix() {
        use buzz_auth::NipFiMode;

        // Helper: build a state with a given mode.
        // Returns (state, _admin_dir, _web_dir) — callers must keep the TempDirs
        // alive for the lifetime of the test; they are dropped at end of scope.
        async fn state_with_mode(
            mode: NipFiMode,
            admin_dir: &std::path::Path,
            web_dir: &std::path::Path,
        ) -> Arc<AppState> {
            write_admin_bundle(admin_dir);
            write_bundle(web_dir);

            let mut config = crate::config::Config::for_test();
            config.require_relay_membership = false;
            config.redis_url = "redis://127.0.0.1:1".to_string();
            config.web_dir = Some(web_dir.to_path_buf());
            config.admin = Some(crate::config::AdminConfig {
                host: "admin.matrix.example".to_string(),
                auth: crate::config::AdminAuth::Disabled,
                web_dir: Some(admin_dir.to_path_buf()),
            });
            config.nip_fi.mode = mode;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://relay.example");

            let pool = sqlx::PgPool::connect_lazy(&config.database_url).expect("lazy pg pool");
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub manager"),
            );
            let audit = buzz_audit::AuditService::new(pool.clone());
            let auth = buzz_auth::AuthService::new(config.auth.clone());
            let search = buzz_search::SearchService::new(pool.clone());
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");
            let (mut state, _audit_shutdown) = AppState::new(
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
            state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
            Arc::new(state)
        }

        // Admin SPA paths to test.
        let admin_paths = ["/reports", "/reports/abc-123-id", "/feedback"];

        // ── DenyProtected matrix ──────────────────────────────────────────────
        //
        // Admin host + DenyProtected: guard exempts admin SPA paths → 200 HTML.
        // Tenant host + DenyProtected: guard NOT exempted → 503 + exact body.
        let deny_admin_dir = tempfile::tempdir().expect("deny admin bundle dir");
        let deny_web_dir = tempfile::tempdir().expect("deny public bundle dir");
        let deny_state = state_with_mode(
            NipFiMode::DenyProtected,
            deny_admin_dir.path(),
            deny_web_dir.path(),
        )
        .await;
        for path in &admin_paths {
            let admin_resp = spa_response(deny_state.clone(), "admin.matrix.example", path).await;
            let admin_status = admin_resp.status();
            let admin_ct = admin_resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let admin_body = axum::body::to_bytes(admin_resp.into_body(), 8192)
                .await
                .unwrap_or_default();
            assert_eq!(
                admin_status,
                axum::http::StatusCode::OK,
                "DenyProtected: {path} on admin host must be 200 (SPA exemption). \
                 Falsifying mutation: remove is_admin_spa_path || restrict to /reports only → 503"
            );
            assert_eq!(
                admin_body.as_ref(),
                b"<!doctype html><html data-bundle=\"admin\"></html>",
                "DenyProtected: {path} on admin host 200 must serve the exact admin HTML body; \
                 distinct content distinguishes admin bundle from public bundle."
            );
            assert_eq!(
                admin_ct, "text/html; charset=utf-8",
                "DenyProtected: {path} on admin host 200 Content-Type must be \
                 'text/html; charset=utf-8'; got '{admin_ct}'"
            );

            let tenant_resp = spa_response(deny_state.clone(), "tenant.matrix.example", path).await;
            let tenant_status = tenant_resp.status();
            let tenant_resp_headers = tenant_resp.headers().clone();
            let tenant_body = axum::body::to_bytes(tenant_resp.into_body(), 8192)
                .await
                .unwrap_or_default();
            assert_eq!(
                tenant_status,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "DenyProtected: {path} on tenant host must be 503. \
                 Exemption must not apply to non-admin hosts."
            );
            assert_eq!(
                tenant_body.as_ref(),
                b"authorization unavailable\n",
                "DenyProtected: {path} on tenant host 503 must have exact body \
                 'authorization unavailable\\n' (AuthorizationUnavailable contract)."
            );
            let tenant_ct = tenant_resp_headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                tenant_ct, "text/plain; charset=utf-8",
                "DenyProtected: {path} on tenant host 503 Content-Type must be \
                 'text/plain; charset=utf-8'; got '{tenant_ct}'"
            );
            assert!(
                tenant_resp_headers.get("www-authenticate").is_none(),
                "DenyProtected: {path} on tenant host 503 MUST NOT carry WWW-Authenticate \
                 (DenyProtected unconditionally denies; challenge absent)"
            );
        }

        // ── Enforce matrix ────────────────────────────────────────────────────
        //
        // Admin host + Enforce + no verifier (None) → NIP-FI admission guard
        // fires for non-exempt paths.  Admin SPA paths are host-qualified exempt
        // → 200 HTML.  Tenant host → 401 (missing assertion, no verifier configured)
        // with exact body "authentication required\n" and WWW-Authenticate: Nostr.
        //
        // Important: asserting only `!= 200` for the tenant case is insufficient —
        // the fallthrough public 404 path also returns non-200.  Exact 401 + header
        // + body distinguishes the NIP-FI guard from a public 404 fallback.
        let enforce_admin_dir = tempfile::tempdir().expect("enforce admin bundle dir");
        let enforce_web_dir = tempfile::tempdir().expect("enforce public bundle dir");
        let enforce_state = state_with_mode(
            NipFiMode::Enforce,
            enforce_admin_dir.path(),
            enforce_web_dir.path(),
        )
        .await;
        for path in &admin_paths {
            let admin_resp =
                spa_response(enforce_state.clone(), "admin.matrix.example", path).await;
            let admin_status = admin_resp.status();
            let admin_ct = admin_resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let admin_body = axum::body::to_bytes(admin_resp.into_body(), 8192)
                .await
                .unwrap_or_default();
            assert_eq!(
                admin_status,
                axum::http::StatusCode::OK,
                "Enforce: {path} on admin host must be 200 (SPA exemption active in Enforce too). \
                 Falsifying mutation: remove is_admin_spa_path exemption from Enforce branch → non-200"
            );
            assert_eq!(
                admin_body.as_ref(),
                b"<!doctype html><html data-bundle=\"admin\"></html>",
                "Enforce: {path} on admin host 200 must serve the exact admin HTML body."
            );
            assert_eq!(
                admin_ct, "text/html; charset=utf-8",
                "Enforce: {path} on admin host 200 Content-Type must be \
                 'text/html; charset=utf-8'; got '{admin_ct}'"
            );

            let tenant_resp =
                spa_response(enforce_state.clone(), "tenant.matrix.example", path).await;
            let tenant_status = tenant_resp.status();
            let tenant_headers = tenant_resp.headers().clone();
            let tenant_body = axum::body::to_bytes(tenant_resp.into_body(), 8192)
                .await
                .unwrap_or_default();
            // Must be 401, not just != 200.  A 404 fallback would also satisfy != 200
            // but would indicate the NIP-FI guard was bypassed.
            assert_eq!(
                tenant_status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Enforce: {path} on tenant host must be 401 MissingEvidence (not 200, not 404). \
                 The NIP-FI guard must fire and produce an exact denial, not fall through to \
                 the public 404 route. \
                 Falsifying mutation: remove the guard call → 404 → assertion fires."
            );
            assert_eq!(
                tenant_body.as_ref(),
                b"authentication required\n",
                "Enforce: {path} on tenant host 401 must have exact body \
                 'authentication required\\n' (MissingEvidence contract)."
            );
            let www_auth = tenant_headers
                .get("WWW-Authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                www_auth,
                "Nostr",
                "Enforce: {path} on tenant host 401 must have WWW-Authenticate: Nostr header. \
                 Falsifying mutation: remove challenge from MissingEvidence denial → assertion fires."
            );
            let tenant_ct = tenant_headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                tenant_ct, "text/plain; charset=utf-8",
                "Enforce: {path} on tenant host 401 Content-Type must be \
                 'text/plain; charset=utf-8'; got '{tenant_ct}'"
            );
        }
    }

    // ── T1-IMP1: adversarial guard — junk/non-Bearer assertion is denied ──────
    //
    // Before this fix the guard called `headers.contains_key(CLIENT_ATTACHED_HEADER)`,
    // so `Nostr-Federated-Identity: junk` would pass because the header is
    // present.  After the fix the guard performs full offline assertion
    // verification (transport extraction + JWT signature + issuer + expiry):
    //
    //   • Junk / non-Bearer value      → transport extraction fails → 403
    //   • Empty Bearer token           → transport extraction fails → 403
    //   • Structurally valid token     → transport extraction passes → crypto verify → 403 if bad sig
    //
    // This test proves the transport-extraction cases.  The crypto-verification
    // case (structurally valid but bad signature) is proven by the production-
    // router test `nip_fi_guard_rejects_crypto_invalid_assertion_before_handler_fires`
    // in bridge.rs, which has a falsifying mutation: removing
    // `verifier.verify_assertion(token)` from the guard turns the expected
    // 403 into 401 (handler's NIP-98 auth fires instead).
    #[test]
    fn guard_rejects_junk_assertion_not_just_absent_header() {
        use crate::nip_fi_core::extract_bearer_token;
        use axum::http::HeaderMap;
        use buzz_auth::CLIENT_ATTACHED_HEADER;

        // Case 1: bare junk value (not Bearer-prefixed).
        let mut headers = HeaderMap::new();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            "junk".parse().expect("valid header value"),
        );
        assert!(
            extract_bearer_token(&headers).is_err(),
            "guard calls extract_bearer_token: bare 'junk' must be rejected (EvidenceRejected)"
        );

        // Case 2: valid-looking Bearer prefix but empty token.
        let mut headers = HeaderMap::new();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            "Bearer ".parse().expect("valid header value"),
        );
        assert!(
            extract_bearer_token(&headers).is_err(),
            "guard calls extract_bearer_token: 'Bearer ' with empty token must be rejected"
        );

        // Case 3: structurally valid compact JWS (three Base64url-separated dots)
        // passes transport extraction.  The guard then calls
        // `verifier.verify_assertion()` which would reject it as
        // InvalidSignatureOrClaims → EvidenceRejected (403) in the full guard.
        // This test only exercises transport extraction; the full-guard crypto
        // falsifier is in bridge.rs::nip_fi_guard_rejects_crypto_invalid_assertion_before_handler_fires.
        let mut headers = HeaderMap::new();
        headers.insert(
            CLIENT_ATTACHED_HEADER,
            "Bearer a.b.c".parse().expect("valid header value"),
        );
        assert!(
            extract_bearer_token(&headers).is_ok(),
            "structurally-valid compact JWS passes transport extraction; \
             guard then proceeds to crypto verification"
        );
    }

    // ── T1-IMP2 exemption classification ─────────────────────────────────────
    //
    // `/internal/git/policy` must be exempt so the pre-receive hook callback
    // reaches its own `require_localhost` + HMAC authorization layer in active
    // NIP-FI mode.  Only the exact path and sub-paths are exempt — the broader
    // `/internal/` subtree is NOT exempted (no catch-all entry exists).
    //
    // Matching semantics: a non-`/`-ending pattern matches exact OR sub-paths
    // (path equals pattern, or path starts with `pattern/`).  This is safe
    // because no routes exist under `/internal/git/policy/*` — any sub-path
    // passes through the guard to Axum, which returns 404.
    //
    // Falsifying mutation: remove the "/internal/git/policy" entry from
    // NIP_FI_EXEMPT_PREFIXES.  `is_exempt("/internal/git/policy")` returns
    // false, and the guard would return 401 in Enforce mode (every git push
    // would be rejected by the hook callback failing).
    #[test]
    fn internal_git_policy_is_exempt_but_internal_subtree_is_not() {
        assert!(
            is_exempt("/internal/git/policy"),
            "/internal/git/policy must be exempt: pre-receive hook calls it without \
             a NIP-FI assertion; blocking it breaks git push in Enforce/DenyProtected mode"
        );
        // No catch-all /internal/ entry exists — only the specific path is
        // listed, so unrelated /internal/* paths are not exempt.
        assert!(
            !is_exempt("/internal/"),
            "the /internal/ subtree must NOT be broadly exempt; \
             only the specific hook-callback path is exempted"
        );
        assert!(
            !is_exempt("/internal/other"),
            "/internal/other must NOT be exempt (no /internal/ subtree entry)"
        );
    }

    // ── NIP-FI S4 deny witnesses ──
    // ES256 key pair — same as command.rs / api/nip_fi.rs test material.
    const DENY_TEST_PRIVATE_KEY_PEM: &str =
        "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgcnxDM4EiirH9dHUE\nWZc759TX4s5PAn8kO5ovXSnGxCWhRANCAARFb6ZnsfkqOOXyEhj3KBQphGKF4vTa\nzhebbavbZ1ZoklqkF1cGg+jTO7rONAVEzXvXUWtV6CdDV+rybiVmFP2w\n-----END PRIVATE KEY-----\n"; // sadscan:disable np.pem.1 kingfisher.privkey.2 -- public ES256 test fixture

    const DENY_TEST_ISS: &str = "https://nip-fi-deny-test.example.com";
    const DENY_TEST_AUD: &str = "https://relay.example";
    const DENY_TEST_KID: &str = "deny-test-key-1";

    fn deny_test_public_jwk() -> jsonwebtoken::jwk::Jwk {
        serde_json::from_value(serde_json::json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "RW-mZ7H5Kjjl8hIY9ygUKYRiheL02s4Xm22r22dWaJI",
            "y": "WqQXVwaD6NM7us40BUTNe9dRa1XoJ0NX6vJuJWYU_bA",
            "alg": "ES256",
            "use": "sig",
            "kid": DENY_TEST_KID
        }))
        .expect("valid deny-test JWK")
    }

    /// Mint a valid ES256 `nip-fi+jwt` assertion for `nostr_pubkey = key_hex`,
    /// signed by the deny-test key pair.
    fn mint_deny_test_token(key_hex: &str) -> String {
        use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
        let now = chrono::Utc::now().timestamp();
        let claims = serde_json::json!({
            "iss": DENY_TEST_ISS,
            "aud": DENY_TEST_AUD,
            "sub": "test-subject",
            "iat": now,
            "exp": now + 600,
            "nostr_pubkey": key_hex,
        });
        let mut header = Header::new(Algorithm::ES256);
        header.typ = Some("nip-fi+jwt".to_owned());
        header.kid = Some(DENY_TEST_KID.to_owned());
        let key = EncodingKey::from_ec_pem(DENY_TEST_PRIVATE_KEY_PEM.as_bytes())
            .expect("valid test EC key");
        encode(&header, &claims, &key).expect("sign deny-test token")
    }

    /// Build an AppState with a seeded NIP-FI assertion verifier (`Enforce`
    /// mode, test issuer) and a populated deny map containing `denied_key`.
    async fn nip_fi_deny_state(denied_key: &nostr::PublicKey) -> Arc<AppState> {
        use crate::nip_fi_config::NipFiRelayConfig;
        use buzz_auth::{
            FederatedAssertionVerifier, FreshnessClass, HttpJwksFetcher, IssuerCapacity,
            IssuerRegistry, JwksSourceContract, NipFiDenyMap, NipFiMode, ProductionJwksSource,
            TokenClass,
        };

        // Build config in enforce mode.
        let mut config = crate::config::Config::for_test();
        config.require_relay_membership = false;

        let jwks_contract =
            JwksSourceContract::new(format!("{DENY_TEST_ISS}/.well-known/jwks.json"), 300, 86400)
                .expect("valid JWKS contract");
        let issuer_policy = buzz_auth::IssuerPolicy::new(
            DENY_TEST_ISS.to_owned(),
            vec![DENY_TEST_AUD.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![jsonwebtoken::Algorithm::ES256],
            30,
            3600,
            None,
            jwks_contract.clone(),
        )
        .expect("valid test issuer policy");

        let jwks_config = buzz_auth::IssuerJwksConfig {
            issuer: DENY_TEST_ISS.to_owned(),
            contract: jwks_contract,
        };

        config.nip_fi = NipFiRelayConfig {
            enforce_percent: 0,
            profile_policies: Vec::new(),
            accept_shadow_disconnects: false,
            source: Default::default(),
            mode: NipFiMode::Enforce,
            registry: {
                let mut r = IssuerRegistry::new();
                r.insert(issuer_policy);
                r
            },
            jwks_configs: vec![jwks_config],
            command_configs: vec![],
            communities: crate::nip_fi_core::test_support::any_host(DENY_TEST_AUD),
            max_connection_lifetime_secs: 3600,
        };

        // 100ms acquire timeout: the port-1 stub must fail fast instead of
        // waiting out sqlx's 30s default, keeping the unit lane quick.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(100))
            .connect_lazy(&config.database_url)
            .expect("lazy pg pool");
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .expect("pubsub manager"),
        );
        let audit = buzz_audit::AuditService::new(pool.clone());
        let auth = buzz_auth::AuthService::new(config.auth.clone());
        let search = buzz_search::SearchService::new(pool.clone());
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
        let (mut state, _audit_shutdown) = AppState::new(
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

        // Wire the NIP-FI assertion verifier with a seeded JWKS snapshot so the
        // full JWT pipeline runs without any HTTP call. The seeded JWKS contains
        // the test public key that signs tokens in `mint_deny_test_token`.
        let jwks = jsonwebtoken::jwk::JwkSet {
            keys: vec![deny_test_public_jwk()],
        };
        let key_source = Arc::new(
            ProductionJwksSource::new(
                vec![buzz_auth::IssuerJwksConfig {
                    issuer: DENY_TEST_ISS.to_owned(),
                    contract: buzz_auth::JwksSourceContract::new(
                        format!("{DENY_TEST_ISS}/.well-known/jwks.json"),
                        300,
                        86400,
                    )
                    .expect("valid contract"),
                }],
                HttpJwksFetcher::new(),
            )
            .expect("key source"),
        );
        key_source.seed_snapshot_for_test(DENY_TEST_ISS, jwks).await;
        let verifier = Arc::new(FederatedAssertionVerifier::new(
            state.config.nip_fi.registry.clone(),
            Arc::clone(&key_source),
        ));
        state.nip_fi_verifier = Some(verifier);
        state.nip_fi_jwks_source = Some(Arc::clone(&key_source));

        // Populate the deny map with a live entry for the denied key.
        let deny_map = Arc::new(NipFiDenyMap::new(
            16,
            vec![IssuerCapacity {
                issuer: DENY_TEST_ISS.to_owned(),
                capacity: 16,
            }],
        ));
        let until = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let merge_result =
            deny_map.merge_cross_pod_deny(DENY_TEST_ISS, denied_key, until, chrono::Utc::now);
        assert!(
            matches!(merge_result, buzz_auth::CrossPodMergeResult::Merged),
            "deny entry must be inserted for test setup"
        );
        state.nip_fi_deny_map = Some(deny_map);

        state.nip_fi_policy = Arc::new(crate::nip_fi_policy::OptionalPolicy);
        Arc::new(state)
    }

    /// Drive a request through the real built router. Returns the full response.
    async fn nip_fi_gate_response(
        state: Arc<AppState>,
        path: &str,
        extra_header_name: Option<&str>,
        extra_header_value: Option<&str>,
    ) -> axum::response::Response {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

        let mut builder = Request::get(path)
            .header(axum::http::header::HOST, "relay.example")
            // WebSocket upgrade headers so axum's WebSocketUpgrade extractor
            // doesn't reject with 400/426 before the handler body runs.
            .header("Upgrade", "websocket")
            .header("Connection", "Upgrade")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        if let (Some(name), Some(value)) = (extra_header_name, extra_header_value) {
            builder = builder.header(name, value);
        }
        let req = builder.body(Body::empty()).expect("request");
        build_router(state)
            .oneshot(req)
            .await
            .expect("router response")
    }

    #[tokio::test]
    async fn deny_map_admits_key_not_in_map() {
        // A key NOT in the deny map passes the check and gets exactly the
        // downstream outcome of the same request with no deny map installed.
        // What lies past the gate (host binding, extractor) depends on the
        // local DB, so the no-map baseline is the known outcome; a 403 means
        // the deny check fired for a non-denied key (inverted condition).
        let clean_key = nostr::Keys::generate().public_key();
        // Build state with a DIFFERENT denied key so clean_key is not in the map.
        let other_key = nostr::Keys::generate().public_key();
        let state = nip_fi_deny_state(&other_key).await;
        let mut baseline = (*state).clone();
        baseline.nip_fi_deny_map = None;
        let token = mint_deny_test_token(&clean_key.to_hex());
        let bearer = format!("Bearer {token}");

        let status =
            nip_fi_gate_status(state, "/", Some("Nostr-Federated-Identity"), Some(&bearer)).await;
        let expected = nip_fi_gate_status(
            Arc::new(baseline),
            "/",
            Some("Nostr-Federated-Identity"),
            Some(&bearer),
        )
        .await;

        // Unbound host → 404; bound host → NIP-11 fallback → 200. Anything
        // else means an upstream failure that could mask the comparison.
        assert!(
            matches!(
                expected,
                axum::http::StatusCode::OK | axum::http::StatusCode::NOT_FOUND
            ),
            "no-map baseline must be 200 or 404, got {expected}"
        );
        assert_eq!(
            status, expected,
            "WS admission for a key NOT in the deny map must reach the no-map downstream outcome"
        );
    }

    /// While the deny map restores, the upgrade is refused
    /// 503 `authorization unavailable`, for a revoked key and an unknown one.
    #[tokio::test]
    async fn restoring_deny_map_refuses_ws_admission_as_unavailable() {
        let denied_key = nostr::Keys::generate().public_key();
        for key in [denied_key, nostr::Keys::generate().public_key()] {
            let state = nip_fi_deny_state(&denied_key).await;
            state
                .nip_fi_deny_map
                .as_deref()
                .expect("deny map")
                .begin_restore();
            let bearer = format!("Bearer {}", mint_deny_test_token(&key.to_hex()));
            let resp =
                nip_fi_gate_response(state, "/", Some("Nostr-Federated-Identity"), Some(&bearer))
                    .await;
            assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(resp.into_body(), 64)
                .await
                .expect("body");
            assert_eq!(body.as_ref(), b"authorization unavailable\n");
        }
    }

    #[tokio::test]
    async fn deny_map_blocks_ws_admission_for_live_entry() {
        // A key with a live deny entry is refused 403 `authorization_denied`
        // at WS admission even when the bearer JWT is otherwise valid.
        //
        // Full wire contract assertion: status 403, Content-Type text/plain,
        // exact body "authorization denied\n", no WWW-Authenticate header.
        // This distinguishes AuthorizationDenied from EvidenceRejected (also 403)
        // and from AuthorizationUnavailable (503). [FI-TRACE-DENIAL-ORACLE]
        //
        // Mutation evidence (A–C in build comments above):
        //   A) Delete the deny-map check → 404 not 403 → status assert panics.
        //   B) Use DenialClass::EvidenceRejected → body is "evidence rejected\n"
        //      → body assert panics.
        //   C) Remove nip_fi_deny_map from state → map None → 404 → status panics.
        let denied_key = nostr::Keys::generate().public_key();
        let state = nip_fi_deny_state(&denied_key).await;
        let token = mint_deny_test_token(&denied_key.to_hex());
        let bearer = format!("Bearer {token}");

        let resp =
            nip_fi_gate_response(state, "/", Some("Nostr-Federated-Identity"), Some(&bearer)).await;

        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "WS admission for a key with a live deny entry must be refused 403 \
             authorization_denied [FI-TRACE-DENY-SET]"
        );
        assert_eq!(
            resp.headers()
                .get("Content-Type")
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8"),
            "authorization_denied response must carry text/plain; charset=utf-8"
        );
        assert!(
            resp.headers().get("WWW-Authenticate").is_none(),
            "authorization_denied must NOT carry WWW-Authenticate (that is MissingEvidence only)"
        );
        let body = axum::body::to_bytes(resp.into_body(), 64)
            .await
            .expect("body bytes");
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "authorization_denied wire body must be exactly 'authorization denied\\n' \
             [FI-TRACE-DENIAL-ORACLE]"
        );
    }

    /// Sends one request through the built router in Off and in Shadow.
    /// Asserts identical status, challenge and body, no Off record, and one
    /// Shadow record; returns that record's labels and the shadow
    /// strict-proof outcomes.
    async fn shadow_matches_off_with_one_record(
        off: Arc<AppState>,
        shadow: Arc<AppState>,
        request: impl Fn() -> axum::http::Request<axum::body::Body>,
    ) -> (String, Vec<String>) {
        use tower::ServiceExt;
        let mut outcomes = Vec::new();
        for state in [off, shadow] {
            let recorder = metrics_util::debugging::DebuggingRecorder::new();
            let snapshotter = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            let resp = build_router(state).oneshot(request()).await.unwrap();
            let challenge = resp.headers().get("WWW-Authenticate").cloned();
            let snapshot = snapshotter.snapshot().into_vec();
            let records: Vec<_> = snapshot
                .iter()
                .filter(|(key, ..)| key.key().name() == "buzz_nip_fi_shadow_total")
                .map(|(key, .., value)| {
                    let labels = format!("{:?}", key.key().labels().collect::<Vec<_>>());
                    (labels, counter(value))
                })
                .collect();
            let strict: Vec<String> = snapshot
                .iter()
                .filter(|(key, ..)| key.key().name() == "buzz_nip_fi_shadow_strict_proof_total")
                .flat_map(|(key, .., value)| {
                    let outcome = key.key().labels().find(|l| l.key() == "outcome");
                    let outcome = outcome.map_or("-", |l| l.value()).to_owned();
                    std::iter::repeat_n(outcome, counter(value) as usize)
                })
                .collect();
            outcomes.push(((challenge, status_and_body(resp).await), records, strict));
        }
        let (shadow, off) = (outcomes.pop().unwrap(), outcomes.pop().unwrap());
        assert_eq!(shadow.0, off.0, "rejection unchanged");
        assert!(off.1.is_empty() && off.2.is_empty(), "off records nothing");
        let [(labels, value)] = <[_; 1]>::try_from(shadow.1).expect("exactly one shadow record");
        assert_eq!(value, 1);
        (labels, shadow.2)
    }

    fn counter(value: &metrics_util::debugging::DebugValue) -> u64 {
        match value {
            metrics_util::debugging::DebugValue::Counter(n) => *n,
            _ => 0,
        }
    }

    // Pins D8 on every handler that returns before NIP-FI admission: an empty
    // Host keeps Off's exact rejection and leaves one `community` record.
    // Mutation: dropping the record at any site leaves no shadow record.
    #[tokio::test(flavor = "current_thread")]
    async fn shadow_empty_host_keeps_off_rejection_and_records_community() {
        use axum::body::Body;
        use base64::Engine as _;
        let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let signed = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_string(&event).unwrap())
        );
        let sha = "a".repeat(64);
        let git = "/git/o/r.git/info/refs?service=git-upload-pack".to_owned();
        let branch = format!("/git/{sha}/r/default-branch");
        let rows = [
            ("POST", "/events".to_owned(), Some(signed.as_str())),
            ("PUT", "/upload".to_owned(), Some(&signed)),
            ("GET", format!("/media/{sha}"), Some(&signed)),
            ("GET", "/moderation/reports".to_owned(), Some(&signed)),
            (
                "GET",
                format!("/workflows/{}/runs", uuid::Uuid::nil()),
                Some(&signed),
            ),
            ("GET", git.clone(), Some(&signed)),
            ("GET", git.clone(), None),
            ("GET", git, Some("Nostr !!not-base64!!")),
            ("POST", "/gifs/search".to_owned(), Some(&signed)),
            ("POST", "/gifs/share".to_owned(), Some(&signed)),
            ("POST", "/profiles/search".to_owned(), Some(&signed)),
            ("GET", branch.clone(), Some(&signed)),
            ("POST", branch, Some(&signed)),
            ("POST", "/api/invites".to_owned(), Some(&signed)),
        ];
        for (method, path, auth) in rows {
            let request = || {
                let mut req = axum::http::Request::builder().method(method).uri(&path);
                if let Some(auth) = auth {
                    req = req.header("authorization", auth);
                }
                req.body(Body::empty()).unwrap()
            };
            let labels = shadow_matches_off_with_one_record(
                nip_fi_state(buzz_auth::NipFiMode::Off).await,
                nip_fi_state(buzz_auth::NipFiMode::Shadow).await,
                request,
            )
            .await
            .0;
            for label in [
                "\"stage\", \"community\"",
                "\"outcome\", \"unavailable\"",
                "\"community\", \"unmapped\"",
            ] {
                assert!(labels.contains(label), "{method} {path} {auth:?}: {labels}");
            }
        }
    }

    // ── Characterization: HTTP guard evaluation contract ─────────────────────

    const GUARD_PROTECTED_PATH: &str = "/workflows/wf/runs";

    async fn guard_state_with(
        result: Result<Option<nostr::PublicKey>, buzz_auth::VerifierError>,
    ) -> (Arc<AppState>, Arc<ScriptedVerifier>) {
        let verifier = Arc::new(ScriptedVerifier::new(result));
        let mut state = (*nip_fi_enforce_state().await).clone();
        state.nip_fi_verifier = Some(verifier.clone());
        (Arc::new(state), verifier)
    }

    async fn status_and_body(resp: axum::response::Response) -> (axum::http::StatusCode, Vec<u8>) {
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 4096)
            .await
            .expect("body bytes");
        (status, body.to_vec())
    }

    // Pins: the guard maps verifier errors through
    // `VerifierError::denial_class` — 503 for an unavailable dependency, 403
    // evidence rejected otherwise — before any handler runs.
    // Mutation: mapping every verifier error to EvidenceRejected fails the 503
    // row; deleting the guard's verify call lets the handler answer instead.
    #[tokio::test]
    async fn characterize_guard_verifier_error_classes() {
        use buzz_auth::VerifierError;
        let rows = [
            (
                VerifierError::KeySourceUnavailable,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                &b"authorization unavailable\n"[..],
            ),
            (
                VerifierError::InvalidSignatureOrClaims,
                axum::http::StatusCode::FORBIDDEN,
                &b"evidence rejected\n"[..],
            ),
        ];
        for (err, status, body) in rows {
            let (state, verifier) = guard_state_with(Err(err)).await;
            let resp = nip_fi_gate_response(
                state,
                GUARD_PROTECTED_PATH,
                Some("Nostr-Federated-Identity"),
                Some("Bearer a.b.c"),
            )
            .await;
            assert_eq!(
                status_and_body(resp).await,
                (status, body.to_vec()),
                "{err:?}"
            );
            assert_eq!(
                verifier.calls(),
                1,
                "guard verifies exactly once and the handler never runs: {err:?}"
            );
        }
    }

    // The guard records its refusal once, as `absent`: no handler runs to
    // prove a key. Mutation: dropping the guard's `record_denial` → RED.
    #[tokio::test(flavor = "current_thread")]
    async fn enforce_guard_denial_is_recorded_once() {
        use crate::nip_fi_shadow::tests::enforce_records;
        let (state, _verifier) =
            guard_state_with(Err(buzz_auth::VerifierError::InvalidSignatureOrClaims)).await;
        let (_resp, lines, counts) = enforce_records(nip_fi_gate_response(
            state,
            GUARD_PROTECTED_PATH,
            Some("Nostr-Federated-Identity"),
            Some("Bearer a.b.c"),
        ))
        .await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("pubkey=\"absent\""), "{lines:?}");
        assert_eq!(counts.len(), 1, "{counts:?}");
        assert_eq!(counts[0][..3], ["http", "assertion", "rejected"]);
    }

    // Pins ruling: in enforce, an unmapped Host is 503 at the router guard
    // (protected HTTP) and at the upgrade (root and audio WS) — with or
    // without an assertion, and before any verification.
    // Mutation: dropping `resolve_community` at either site lets the
    // verifier run (or a 401 through).
    #[tokio::test]
    async fn nip_fi_enforce_unmapped_host_is_503_before_verification() {
        let audio = format!("/huddle/{}/audio", uuid::Uuid::new_v4());
        for path in [GUARD_PROTECTED_PATH, "/", audio.as_str()] {
            for token in [None, Some("Bearer a.b.c")] {
                let (state, verifier) = guard_state_with(Ok(None)).await;
                let mut state = (*state).clone();
                // The gate helpers send Host `relay.example`; map another one.
                Arc::make_mut(&mut state.config).nip_fi.communities =
                    crate::nip_fi_config::NipFiCommunities::for_test(
                        "https://other.example",
                        &["https://issuer.test"],
                    );
                let resp = nip_fi_gate_response(
                    Arc::new(state),
                    path,
                    token.map(|_| "Nostr-Federated-Identity"),
                    token,
                )
                .await;
                assert!(
                    resp.extensions()
                        .get::<crate::nip_fi_core::UnresolvedHost>()
                        .is_some(),
                    "unmapped-host denial must be marked for the trace classifier: {path} token={token:?}"
                );
                assert_eq!(
                    status_and_body(resp).await,
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        b"authorization unavailable\n".to_vec()
                    ),
                    "{path} token={token:?}"
                );
                assert_eq!(verifier.calls(), 0, "{path} token={token:?}");
            }
        }
    }

    // Pins: a 503 from a mapped Host (here the verifier's key source is
    // unavailable) is not marked as an unresolved Host, so the trace layer
    // still logs it as a server failure.
    // Mutation: marking every guard denial hides this dependency outage.
    #[tokio::test]
    async fn nip_fi_mapped_host_dependency_503_is_not_marked_unresolved() {
        let (state, _verifier) =
            guard_state_with(Err(buzz_auth::VerifierError::KeySourceUnavailable)).await;
        let resp = nip_fi_gate_response(
            state,
            GUARD_PROTECTED_PATH,
            Some("Nostr-Federated-Identity"),
            Some("Bearer a.b.c"),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp
            .extensions()
            .get::<crate::nip_fi_core::UnresolvedHost>()
            .is_none());
        assert!(matches!(
            RelayResponseClassifier.classify_response(&resp),
            ClassifiedResponse::Ready(Err(_))
        ));
    }

    // Pins: the trace classifier treats a marked unresolved-Host denial as
    // success and keeps tower-http's rule (5xx fails) for everything else.
    // Mutation: dropping the extension check logs every scanner probe of an
    // unserved Host as an `on_failure` error.
    #[test]
    fn relay_response_classifier_skips_only_unresolved_host_denials() {
        use buzz_auth::DenialClass;
        let classify = |resp: &axum::response::Response| {
            matches!(
                RelayResponseClassifier.classify_response(resp),
                ClassifiedResponse::Ready(Ok(()))
            )
        };
        let mut marked = http_denial(DenialClass::AuthorizationUnavailable);
        marked
            .extensions_mut()
            .insert(crate::nip_fi_core::UnresolvedHost);
        assert!(classify(&marked));
        assert!(!classify(&http_denial(
            DenialClass::AuthorizationUnavailable
        )));
        assert!(!classify(
            &StatusCode::INTERNAL_SERVER_ERROR.into_response()
        ));
        assert!(classify(&StatusCode::OK.into_response()));
        assert!(classify(&http_denial(DenialClass::MissingEvidence)));
    }

    // Pins: Off mode never consults the community map. With the production
    // Off default (no communities) every NIP-FI site answers exactly as
    // before: the upgrades reach the tenant lookup's exact 404, header or not.
    // Mutation: resolving the Host before the Off early-return turns these
    // into 503.
    #[tokio::test]
    async fn nip_fi_off_unmapped_host_is_byte_identical_404() {
        let audio = format!("/huddle/{}/audio", uuid::Uuid::new_v4());
        for path in ["/", audio.as_str()] {
            for token in [None, Some("Bearer a.b.c")] {
                let mut state = (*nip_fi_off_state().await).clone();
                Arc::make_mut(&mut state.config).nip_fi.communities = Default::default();
                let resp = nip_fi_gate_response(
                    Arc::new(state),
                    path,
                    token.map(|_| "Nostr-Federated-Identity"),
                    token,
                )
                .await;
                assert_eq!(
                    status_and_body(resp).await,
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        b"relay: no community is configured for this host".to_vec()
                    ),
                    "{path} token={token:?}"
                );
            }
        }
    }

    // Pins: transport extraction precedes the verifier-presence check in the
    // guard (the enforce fixture has no verifier).
    // Mutation: checking the verifier first turns this 403 into 503.
    #[tokio::test]
    async fn characterize_guard_transport_precedes_verifier_presence() {
        let resp = nip_fi_gate_response(
            nip_fi_enforce_state().await,
            GUARD_PROTECTED_PATH,
            Some("Nostr-Federated-Identity"),
            Some("junk"),
        )
        .await;
        assert_eq!(
            status_and_body(resp).await,
            (
                axum::http::StatusCode::FORBIDDEN,
                b"evidence rejected\n".to_vec()
            )
        );
    }

    // Pins the guard's remaining enforce rows before shadow replays them: a
    // mapped Host with no assertion is 401 before verification, and an exempt
    // path passes the guard untouched.
    // Mutation: dropping the guard's assertion step lets the handler answer;
    // guarding `/health` turns its 200 into 401.
    #[tokio::test]
    async fn characterize_guard_missing_assertion_is_401_and_exempt_passes() {
        let (state, verifier) = guard_state_with(Ok(None)).await;
        let resp = nip_fi_gate_response(state.clone(), GUARD_PROTECTED_PATH, None, None).await;
        assert_eq!(
            status_and_body(resp).await,
            (
                axum::http::StatusCode::UNAUTHORIZED,
                b"authentication required\n".to_vec()
            )
        );
        let resp = nip_fi_gate_response(state, "/health", None, None).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert_eq!(verifier.calls(), 0);
    }

    // Pins: the guard verifies but does not pair keys. A claimless assertion
    // passes the guard (one verify) and reaches the handler, whose path
    // extractor rejects the non-UUID workflow id with 400 before any NIP-98
    // or handler-side assertion work.
    // Mutation: adding key pairing to the guard turns this into 403
    // authorization denied.
    #[tokio::test]
    async fn characterize_guard_does_not_pair_keys() {
        let (state, verifier) = guard_state_with(Ok(None)).await;
        let resp = nip_fi_gate_response(
            state,
            GUARD_PROTECTED_PATH,
            Some("Nostr-Federated-Identity"),
            Some("Bearer a.b.c"),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(verifier.calls(), 1);
    }

    /// Request-body reception guards. Kept in their own module so the unit
    /// lane (`just test-unit`) can select them by prefix: they need no
    /// database, Redis or storage, only in-process routers and a loopback
    /// listener.
    mod body_guards {
        use super::*;

        /// Bound a test's request so a regression fails instead of hanging the
        /// suite: every stall test below relies on a guard to *produce* the
        /// response, and without the guard the future never resolves.
        async fn within_five_seconds<T>(future: impl std::future::Future<Output = T>) -> T {
            tokio::time::timeout(Duration::from_secs(5), future)
                .await
                .expect("the guard must answer at its bound, not park the request")
        }

        /// A request body that never produces its bytes — the wire shape of a
        /// client that sends headers and then withholds the body forever.
        fn stalled_body() -> Body {
            Body::from_stream(futures_util::stream::pending::<
                Result<bytes::Bytes, std::io::Error>,
            >())
        }

        /// A test router shaped like the production API router: a handler that
        /// collects its request body, then does `work` (standing in for the
        /// commit-then-publish tail of a write handler), wrapped by
        /// [`with_body_reception_guard`] with millisecond deadlines so tests do
        /// not sleep for production constants. `completed` is set only if the
        /// handler finishes its work.
        fn reception_guard_test_router(
            idle_timeout: Duration,
            ceiling: Duration,
            work: Duration,
            completed: Arc<std::sync::atomic::AtomicBool>,
        ) -> Router {
            let router = Router::new().route(
                "/collect",
                axum::routing::post(move |request: axum::extract::Request| {
                    let completed = completed.clone();
                    async move {
                        let _ = axum::body::to_bytes(request.into_body(), usize::MAX).await;
                        tokio::time::sleep(work).await;
                        completed.store(true, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );
            with_body_reception_guard(router, 1024, idle_timeout, ceiling)
        }

        /// A test router shaped like the production media router **after the
        /// upload/read split and merge**: `/upload` (POST) and the legacy
        /// `/media/upload` alias (PUT, as in production — the literal that must
        /// keep winning over the read router's `/media/{sha256_ext}` param
        /// capture) stream their request body and classify read errors the way
        /// the test handler below does, wrapped by [`with_media_body_guards`];
        /// `/hang` and `GET /media/{sha256_ext}` (no request body, stall without
        /// ever polling one — a hung storage read) are wrapped by
        /// [`with_request_deadline`]; the two are merged like `build_router`
        /// does. `received` counts body bytes the upload handlers actually
        /// observed.
        fn media_guards_test_router(
            idle_timeout: Duration,
            upload_ceiling: Duration,
            read_timeout: Duration,
            body_limit: usize,
            received: Arc<std::sync::atomic::AtomicUsize>,
        ) -> Router {
            let upload_handler = move |request: axum::extract::Request| {
                let received = received.clone();
                async move {
                    use futures_util::StreamExt;
                    let mut stream = request.into_body().into_data_stream();
                    while let Some(next) = stream.next().await {
                        match next {
                            Ok(chunk) => {
                                received.fetch_add(chunk.len(), Ordering::SeqCst);
                            }
                            Err(error) => {
                                return match buzz_media::classify_body_error(&error) {
                                    buzz_media::BodyErrorKind::Timeout => {
                                        StatusCode::REQUEST_TIMEOUT
                                    }
                                    buzz_media::BodyErrorKind::LengthLimit => {
                                        StatusCode::PAYLOAD_TOO_LARGE
                                    }
                                    buzz_media::BodyErrorKind::Other => {
                                        StatusCode::INTERNAL_SERVER_ERROR
                                    }
                                };
                            }
                        }
                    }
                    StatusCode::OK
                }
            };
            let upload_router = Router::new()
                .route("/upload", axum::routing::post(upload_handler.clone()))
                .route("/media/upload", axum::routing::put(upload_handler));
            let hang_handler = || async {
                std::future::pending::<()>().await;
                StatusCode::OK
            };
            let read_router = Router::new()
                .route("/hang", get(hang_handler))
                .route("/media/{sha256_ext}", get(hang_handler));
            with_media_body_guards(upload_router, body_limit, idle_timeout, upload_ceiling)
                .merge(with_request_deadline(read_router, body_limit, read_timeout))
        }

        /// A body that delivers every declared byte, just paced: `chunks` chunks
        /// of `chunk_len` bytes with `gap` between them. The legitimate
        /// slow-uplink wire shape — the one `stalled_body()` cannot express.
        fn paced_body(chunks: usize, chunk_len: usize, gap: Duration) -> Body {
            Body::from_stream(futures_util::stream::unfold(
                0usize,
                move |sent| async move {
                    if sent >= chunks {
                        return None;
                    }
                    if sent > 0 {
                        tokio::time::sleep(gap).await;
                    }
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from(vec![0u8; chunk_len])),
                        sent + 1,
                    ))
                },
            ))
        }

        #[tokio::test]
        async fn slow_but_progressing_media_body_completes_past_the_idle_bound() {
            // THE row that separates an idle deadline from a wall-clock one: the
            // client sends every byte, just slower than the bound in total. A
            // wall-clock deadline (the old media TimeoutLayer) cuts this upload
            // off; the idle deadline must let it finish because every chunk gap
            // is under the bound. The read deadline is deliberately TIGHTER than
            // the total upload duration: it must bound only read routes, never
            // leak onto the merged upload route.
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_millis(50),
                Duration::from_secs(60),
                Duration::from_millis(50),
                64 * 1024,
                received.clone(),
            );

            // 10 x 100 bytes, 20ms apart: total ~180ms, well past the 50ms bound;
            // each inter-chunk gap comfortably inside it.
            let request = Request::post("/upload")
                .body(paced_body(10, 100, Duration::from_millis(20)))
                .unwrap();
            let response = router.oneshot(request).await.unwrap();

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a progressing body must never be cut off by the idle deadline"
            );
            assert_eq!(
                received.load(Ordering::SeqCst),
                1000,
                "every declared byte must reach the handler"
            );
        }

        #[tokio::test]
        async fn withheld_media_body_fails_closed_with_408_and_frees_the_task() {
            // The attack shape: headers sent, body withheld forever. The idle
            // deadline must surface a typed body error that classifies to 408,
            // and the handler must *return* (task freed) instead of parking.
            // The ceiling is generous, so it is the idle bound that fires.
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_millis(50),
                Duration::from_secs(60),
                Duration::from_secs(60),
                64 * 1024,
                received.clone(),
            );

            let request = Request::post("/upload").body(stalled_body()).unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            // The handler produced this response itself — its task is released.
            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            assert_eq!(received.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn trickled_media_body_is_refused_at_the_reception_ceiling() {
            // The shape the idle bound cannot see: every chunk gap is inside the
            // idle deadline, but the body as a whole outlives the ceiling. The
            // ceiling must surface as a body error the handler classifies to
            // 408, after some bytes were already received, and the task must be
            // released.
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_millis(200),
                Duration::from_millis(100),
                Duration::from_secs(60),
                64 * 1024,
                received.clone(),
            );

            // 100 x 10 bytes, 20ms apart: ~2s in total, every gap far inside the
            // 200ms idle bound, the whole body far past the 100ms ceiling.
            let request = Request::post("/upload")
                .body(paced_body(100, 10, Duration::from_millis(20)))
                .unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            assert_eq!(
                response.status(),
                StatusCode::REQUEST_TIMEOUT,
                "a body that outlives the reception ceiling must be refused as 408"
            );
            let received = received.load(Ordering::SeqCst);
            assert!(
                received > 0 && received < 1000,
                "the ceiling fires mid-body, after some bytes and before all: got {received}"
            );
        }

        #[tokio::test]
        async fn complete_media_body_then_slow_handler_is_never_cancelled_by_the_ceiling() {
            // The cancellation-safety property on the upload side, mirroring the
            // API guard's: once the last body frame is in, no timer exists. A
            // handler whose post-body work (storage writes, sidecar publish,
            // audit enqueue in production) outlives the ceiling many times over
            // still completes and answers 200, so nothing durable can be left
            // half-published by a deadline.
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let ceiling = Duration::from_millis(50);
            let handler = {
                let completed = completed.clone();
                move |request: axum::extract::Request| {
                    let completed = completed.clone();
                    async move {
                        let _ = axum::body::to_bytes(request.into_body(), usize::MAX).await;
                        tokio::time::sleep(ceiling * 10).await;
                        completed.store(true, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }
            };
            let router = with_media_body_guards(
                Router::new().route("/upload", axum::routing::post(handler)),
                64 * 1024,
                Duration::from_secs(60),
                ceiling,
            );

            let request = Request::post("/upload")
                .body(Body::from(vec![0u8; 1024]))
                .unwrap();
            let response = router.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                completed.load(Ordering::SeqCst),
                "an upload handler with a complete body must finish its work"
            );
        }

        #[tokio::test]
        async fn media_body_over_the_limit_is_still_rejected_with_413() {
            // Layer-order regression: the body limit must still guard the body
            // the handler reads. Declared oversize is rejected up front by the
            // limit layer; an undeclared oversize stream errors mid-read and
            // classifies to 413 (never 408, never 500).
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_secs(60),
                512,
                received.clone(),
            );

            let declared = Request::post("/upload")
                .header("content-length", "1024")
                .body(Body::from(vec![0u8; 1024]))
                .unwrap();
            let response = router.clone().oneshot(declared).await.unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

            let undeclared = Request::post("/upload")
                .body(paced_body(4, 256, Duration::from_millis(1)))
                .unwrap();
            let response = router.oneshot(undeclared).await.unwrap();
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }

        #[tokio::test]
        async fn stalled_no_body_media_route_is_bounded_by_the_read_deadline() {
            // The body guards only cover routes that read a request body. A GET
            // with no body that stalls (hung storage read) must be bounded by the
            // read routes' own wall-clock deadline — the generous upload ceiling
            // must NOT be what bounds it (here the ceiling is 60s and the request
            // is bounded to 5s), and with no bound at all this parks a task
            // forever, reintroducing #4424 on the read side. The status is 504:
            // nothing here waited on the client.
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_millis(50),
                64 * 1024,
                received,
            );

            let request = Request::get("/hang").body(Body::empty()).unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            assert_eq!(
                response.status(),
                StatusCode::GATEWAY_TIMEOUT,
                "a stalled no-body route must be cut off by the read deadline, not parked"
            );
        }

        #[tokio::test]
        async fn legacy_media_upload_alias_stays_under_the_upload_guards() {
            // Route-precedence regression: `/media/upload` lives in the *upload*
            // sub-router while `/media/{sha256_ext}` lives in the *read*
            // sub-router — two routers sharing a path prefix, merged. If axum
            // ever resolved the literal under the param capture, the alias would
            // inherit the tight read wall-clock and a slow upload through the
            // alias would die there, invisible to tests that only use `/upload`.
            // The read deadline here is deliberately TIGHTER than the total
            // upload duration so misrouting is fatal to the test, not silent.
            let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let router = media_guards_test_router(
                Duration::from_millis(50),
                Duration::from_secs(60),
                Duration::from_millis(50),
                64 * 1024,
                received.clone(),
            );

            // 10 x 100 bytes, 20ms apart: total ~180ms — past the 50ms read
            // deadline, every gap inside the 50ms idle bound.
            let request = Request::put("/media/upload")
                .body(paced_body(10, 100, Duration::from_millis(20)))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "a slow-but-progressing PUT /media/upload must complete under the \
             upload guards, not die at the read deadline"
            );
            assert_eq!(received.load(Ordering::SeqCst), 1000);

            // Discriminator: GET on the literal must be 405 (method not allowed
            // on the upload router's literal route), NOT a 504 from the read
            // deadline — proving the static literal still wins over the read
            // router's `{sha256_ext}` param capture. The status alone
            // discriminates: the param route's stalling handler can only ever
            // produce 504.
            let request = Request::get("/media/upload").body(Body::empty()).unwrap();
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "GET /media/upload must resolve to the upload router's literal \
             (405), not the read router's param capture"
            );
        }

        #[tokio::test]
        async fn stalled_request_body_times_out_with_408_before_the_handler_runs() {
            // The parked-socket shape from #4424: headers arrive, the body never
            // does. The guard must answer at the idle bound and free the task, and
            // the handler must never have started.
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = reception_guard_test_router(
                Duration::from_millis(50),
                Duration::from_secs(60),
                Duration::ZERO,
                completed.clone(),
            );

            let request = Request::post("/collect").body(stalled_body()).unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty(), "reception refusals carry no body");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !completed.load(Ordering::SeqCst),
                "the handler must not run for a body that never arrived"
            );
        }

        /// The production path the wiring tests below drive: the real
        /// `POST /api/invites/accept-policy` mount from `build_router`.
        const PRODUCTION_ACCEPT_POLICY_PATH: &str = "/api/invites/accept-policy";

        /// The production router ([`build_router_with_api_body_budgets`], so the
        /// real route table and the real guard attachment) over infra-free state
        /// with a join policy configured, so `accept_policy` answers a complete
        /// body from config alone. Only the API body budgets are injected.
        async fn production_router(idle_timeout: Duration, ceiling: Duration) -> Router {
            let state = offline_state(|config| {
                config.join_policy = Some(crate::config::JoinPolicyConfig {
                    terms_markdown: Some("terms".to_string()),
                    privacy_markdown: None,
                    age_attestation_required: false,
                    version: "policy-v1".to_string(),
                });
            })
            .await;
            build_router_with_api_body_budgets(state, idle_timeout, ceiling)
        }

        fn accept_policy_request(body: Body) -> Request<Body> {
            Request::post(PRODUCTION_ACCEPT_POLICY_PATH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap()
        }

        #[tokio::test]
        async fn production_accept_policy_mount_answers_a_withheld_body_with_408() {
            // Wiring, not the helper: the same withheld body as above, sent to
            // the real accept-policy route through `build_router`'s own guard
            // attachment. `accept_policy` extracts `Bytes`, so without that
            // attachment the extractor awaits the body forever and the outer
            // deadline fails this test.
            let router =
                production_router(Duration::from_millis(50), Duration::from_secs(60)).await;

            let response =
                within_five_seconds(router.oneshot(accept_policy_request(stalled_body())))
                    .await
                    .unwrap();

            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        }

        #[tokio::test]
        async fn production_accept_policy_mount_answers_a_trickled_body_with_408() {
            // The ceiling half of the production attachment: every gap inside the
            // idle bound, the whole body past the ceiling.
            let router =
                production_router(Duration::from_millis(200), Duration::from_millis(100)).await;

            let response = within_five_seconds(router.oneshot(accept_policy_request(paced_body(
                50,
                1,
                Duration::from_millis(20),
            ))))
            .await
            .unwrap();

            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        }

        #[tokio::test]
        async fn production_accept_policy_mount_serves_a_complete_body_under_the_same_budgets() {
            // Control for the two rows above: under the same millisecond budgets
            // a complete body reaches the real handler and gets a receipt, so the
            // 408s come from the guard refusing reception, not from a dead route.
            let router =
                production_router(Duration::from_millis(50), Duration::from_millis(100)).await;

            let body = Body::from(r#"{"code":"invite-code","policy_version":"policy-v1"}"#);
            let response = within_five_seconds(router.oneshot(accept_policy_request(body)))
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                payload["receipt"].as_str().is_some_and(|r| !r.is_empty()),
                "accept_policy must mint a receipt: {payload}"
            );
        }

        #[tokio::test]
        async fn trickled_api_body_is_refused_at_the_reception_ceiling() {
            // One byte inside every idle window, forever: the idle bound never
            // fires. The reception ceiling must, with 408, before the handler
            // runs, so a pre-auth task cannot be held past the ceiling.
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = reception_guard_test_router(
                Duration::from_millis(200),
                Duration::from_millis(100),
                Duration::ZERO,
                completed.clone(),
            );

            // 50 x 1 byte, 20ms apart: ~1s in total, every gap inside the 200ms
            // idle bound, the whole body past the 100ms ceiling.
            let request = Request::post("/collect")
                .body(paced_body(50, 1, Duration::from_millis(20)))
                .unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !completed.load(Ordering::SeqCst),
                "the handler must not run for a body that never finished arriving"
            );
        }

        #[tokio::test]
        async fn complete_body_then_slow_handler_is_never_cancelled() {
            // The cancellation-safety property: once the body is in, the handler
            // owns its future. Work that outlives both the idle deadline and the
            // reception ceiling many times over still completes, so a committed
            // write can never be dropped before it is published.
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let idle = Duration::from_millis(20);
            let router = reception_guard_test_router(idle, idle, idle * 10, completed.clone());

            let request = Request::post("/collect")
                .body(Body::from("{\"kind\":1}"))
                .unwrap();
            let response = router.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                completed.load(Ordering::SeqCst),
                "a handler with a complete body must finish its work"
            );
        }

        #[tokio::test]
        async fn oversized_api_body_is_rejected_with_413_before_the_handler_runs() {
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = reception_guard_test_router(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
                completed.clone(),
            );

            let request = Request::post("/collect")
                .body(Body::from(vec![b'x'; 2048]))
                .unwrap();
            let response = router.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert!(
                !completed.load(Ordering::SeqCst),
                "the handler must not run for a body over the limit"
            );
        }

        #[tokio::test]
        async fn declared_oversize_api_body_is_refused_without_reading_it() {
            // `RequestBodyLimitLayer` refused an over-limit `Content-Length` before
            // reading a byte; the guard that replaced it must keep that. The body
            // here never yields, so the only way to answer at all is to refuse on
            // the header.
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = reception_guard_test_router(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
                completed.clone(),
            );

            let request = Request::post("/collect")
                .header(header::CONTENT_LENGTH, "2048")
                .body(stalled_body())
                .unwrap();
            let response = within_five_seconds(router.oneshot(request)).await.unwrap();

            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert!(
                !completed.load(Ordering::SeqCst),
                "the handler must not run for a declared oversize"
            );
        }

        #[tokio::test]
        async fn dropped_stalled_request_never_completes_handler() {
            let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let router = reception_guard_test_router(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::ZERO,
                completed.clone(),
            );

            let request = Request::post("/collect").body(stalled_body()).unwrap();
            let response_future = router.oneshot(request);
            tokio::select! {
                _ = response_future => panic!("stalled request must not produce a response yet"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            // `response_future` was dropped by the select; the handler must not
            // complete afterwards.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                !completed.load(Ordering::SeqCst),
                "dropped request future must not complete the handler"
            );
        }

        #[tokio::test]
        async fn websocket_session_survives_request_timeout() {
            // The reception guard buffers the (empty) handshake body and hands the
            // request on; the upgrade extension survives the rebuild, and the
            // established session is never under any deadline.
            let timeout = Duration::from_millis(200);
            let (received_tx, mut received_rx) = mpsc::unbounded_channel();
            let router = Router::new().route(
                "/",
                get(move |ws: WebSocketUpgrade| {
                    let received_tx = received_tx.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let _ = received_tx.send(matches!(socket.recv().await, Some(Ok(_))));
                        })
                    }
                }),
            );
            let app = with_body_reception_guard(router, 1024, timeout, timeout);

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind test WebSocket listener");
            let addr = listener.local_addr().expect("test listener address");
            let server = tokio::spawn(async move {
                axum::serve(listener, app)
                    .await
                    .expect("test WebSocket server");
            });

            let (mut client, _) = connect_async(format!("ws://{addr}/"))
                .await
                .expect("connect test WebSocket client");
            // Outlive the request deadline several times over, then prove the
            // established session still works.
            tokio::time::sleep(timeout * 4).await;
            client
                .send(Message::Text("still alive".into()))
                .await
                .expect("send on established session after the deadline");

            let received = tokio::time::timeout(Duration::from_secs(2), received_rx.recv())
                .await
                .expect("server should process the message")
                .expect("server should report receipt");
            assert!(
                received,
                "established WebSocket session must survive the request deadline"
            );

            server.abort();
            let _ = server.await;
        }
    }
}
