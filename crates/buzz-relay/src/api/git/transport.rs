//! Smart HTTP git transport for Buzz.
//!
//! Three endpoints implement the git Smart HTTP protocol:
//! - `GET  /git/{owner}/{repo}/info/refs?service={svc}` — ref advertisement
//! - `POST /git/{owner}/{repo}/git-upload-pack` — clone/fetch
//! - `POST /git/{owner}/{repo}/git-receive-pack` — push
//!
//! Auth: NIP-98 on all routes (clone + push). No public repos for v1.
//! Transport: shells out to `git --stateless-rpc` with `env_clear()`.

// Response is the natural error type for axum handlers.
#![allow(clippy::result_large_err)]

use crate::access::{auth_error_code, AccessSlot, AuthMethod, AuthResult};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use base64::Engine;
use hex;
use serde::Deserialize;
use tokio::process::Command;
use tower_http::limit::RequestBodyLimitLayer;
use tracing::{error, info, warn};

use super::binding::{resolve_repo_binding, RepoBinding};
use super::cas_publish::{
    prepare_publish, push_disposition, snapshot_workspace, CasError, ParentState, PublishLimits,
    PushDisposition, WorkspaceState,
};
use super::hook::install_hook;
use super::hydrate::{
    hydrate_loaded_for_write, hydrate_manifest_for_read, materialize_branch_refs, HydrateError,
    HydratedRepo, HydrationOptions,
};
use super::read_trace::ReadTrace;
use crate::state::AppState;
use buzz_conformance::git_read::ReadDoor;
use buzz_core::TenantContext;
use buzz_db::Scope;

/// Timeout for `info/refs` — ref advertisement is fast (essentially `git show-ref`).
pub(super) const INFO_REFS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Timeout for pack operations (upload-pack, receive-pack) — large repos need time.
const PACK_OPS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// Maximum buffered response bytes for receive-pack status output.
///
/// A receive-pack response is protocol status, not repository contents. One
/// MiB is generous and prevents a malformed subprocess path from turning a
/// push into an arbitrary in-memory response buffer.
const RECEIVE_PACK_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
/// Maximum ref advertisement output after manifest ref-count validation.
const INFO_REFS_MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum *decoded* upload-pack request body (want/have negotiation).
///
/// Bounds the output of [`decode_git_request_body`] so a small gzip bomb
/// cannot bypass the compressed-body `RequestBodyLimitLayer`. Negotiation
/// bodies are pkt-lines of wants/haves (~50 bytes per ref); even a repo
/// with a million refs stays far under this.
pub(super) const UPLOAD_PACK_MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;

/// NIP-98 auth extractor for git routes.
///
/// Validates the `Authorization: Nostr <base64>` header before the request body
/// is read. Same pattern as `UploadContext` in media.rs: auth is deferred out of
/// the extractor so NIP-FI admission can map failures to canonical denial bytes.
///
/// Authorization model: reads (ref advertisement, upload-pack) require the
/// caller's *current* active membership in the repo's bound channel — see
/// [`authorize_git_read`] (SEC-005). Push authorization is additionally
/// handled by the pre-receive hook (calls back to the internal policy endpoint
/// which checks channel role + protection rules from kind:30617).
pub struct GitAuth {
    /// The authenticated user's public key, extracted from the NIP-98 event.
    pub pubkey: nostr::PublicKey,
    /// Server-resolved tenant bound from the request Host before auth checks.
    pub tenant: TenantContext,
    /// When the verified NIP-FI assertion lapses; `Some` only in Enforce.
    pub issuer_until: Option<chrono::DateTime<chrono::Utc>>,
    /// Grant captured at admission for revalidation during the Git swap.
    pub virtual_grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
}

impl axum::extract::FromRequestParts<Arc<AppState>> for GitAuth {
    type Rejection = Response;

    #[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &Arc<AppState>,
    ) -> Result<Self, Self::Rejection> {
        let global =
            crate::nip_fi_policy::with_virtual_evidence(state.config.nip_fi.mode, &parts.headers);
        if !global.evaluates() {
            return Self::from_parts_with_policy(parts, state, global).await;
        }
        match crate::nip_fi_policy::resolve(state, &parts.headers).await {
            Ok(policy) => {
                crate::nip_fi_policy::with_policy(policy, async {
                    let mode = crate::nip_fi_policy::mode(state, &parts.headers).await;
                    Self::from_parts_with_policy(parts, state, mode).await
                })
                .await
            }
            Err(response) => {
                // Preserve the early gate's legacy host-miss ordering. A failed
                // lookup is never turned into a usable optional policy scope.
                let mode = if response.status() == StatusCode::NOT_FOUND {
                    global
                } else {
                    buzz_auth::NipFiMode::unavailable()
                };
                Self::from_parts_with_policy(parts, state, mode).await
            }
        }
    }
}

type BoxedGitAuthEmit = Box<dyn Fn(buzz_conformance::git_auth::GitAuthRecord) + Send + Sync>;

/// Returns `true` when `(method, path)` routes to one of the three Git Smart
/// HTTP endpoints (`info/refs`, `git-upload-pack`, `git-receive-pack`) whose
/// first fallible extractor is [`GitAuth`].
pub(crate) fn is_git_smart_http_request(method: &axum::http::Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/git/") else {
        return false;
    };
    let Some((owner, tail)) = rest.split_once('/') else {
        return false;
    };
    if owner.is_empty() {
        return false;
    }
    let Some((repo, suffix)) = tail.split_once('/') else {
        return false;
    };
    if repo.is_empty() {
        return false;
    }
    match suffix {
        "info/refs" => *method == axum::http::Method::GET || *method == axum::http::Method::HEAD,
        "git-upload-pack" | "git-receive-pack" => *method == axum::http::Method::POST,
        _ => false,
    }
}

fn git_service_from_uri(
    method: &axum::http::Method,
    uri: &axum::http::Uri,
) -> Option<buzz_conformance::git_auth::GitService> {
    use buzz_conformance::git_auth::GitService;

    let path = uri.path();
    let query = uri.query();
    if path.ends_with("/info/refs") {
        if *method != axum::http::Method::GET {
            return None;
        }
        return match query {
            Some("service=git-upload-pack") => Some(GitService::UploadPack),
            Some("service=git-receive-pack") => Some(GitService::ReceivePack),
            _ => None,
        };
    }
    if query.is_some() || *method != axum::http::Method::POST {
        return None;
    }
    if path.ends_with("/git-upload-pack") {
        Some(GitService::UploadPack)
    } else if path.ends_with("/git-receive-pack") {
        Some(GitService::ReceivePack)
    } else {
        None
    }
}

/// Armed Enforce-mode Git auth trace guard shared between the outer NIP-FI
/// assertion middleware and [`GitAuth`] so every Smart HTTP request — including
/// early middleware refusals and forgotten-extractor bypasses — records
/// exactly one `Begin` and one `Decision` (or `MissingDecision` on drop).
#[derive(Clone)]
pub(crate) struct ArmedGitAuthGuard {
    inner:
        Arc<std::sync::Mutex<Option<buzz_conformance::git_auth::GitAuthGuard<BoxedGitAuthEmit>>>>,
}

impl ArmedGitAuthGuard {
    #[cfg(not(any(test, feature = "git-auth-trace")))]
    pub(crate) fn arm(_: &AppState) -> Option<Self> {
        None
    }

    #[cfg(any(test, feature = "git-auth-trace"))]
    /// Arm a new trace guard when `state.git_auth_tracer` is installed.
    pub(crate) fn arm(state: &AppState) -> Option<Self> {
        let sink = state.git_auth_tracer.as_ref().map(Arc::clone)?;
        let request_id = uuid::Uuid::new_v4().to_string();
        let emit: BoxedGitAuthEmit = Box::new(move |record| sink(record));
        let guard = buzz_conformance::git_auth::GitAuthGuard::arm(request_id, emit);
        Some(Self {
            inner: Arc::new(std::sync::Mutex::new(Some(guard))),
        })
    }

    /// Record the final authentication decision and disarm the drop guard.
    pub(crate) fn decide(self, decision: buzz_conformance::git_auth::GitAuthDecision) {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(guard) = guard {
            guard.decide(decision);
        }
    }

    /// Record a refusal that ended before [`GitAuth`] ran (for example in the
    /// outer NIP-FI assertion middleware).
    pub(crate) fn record_early_denial(self, method: &axum::http::Method, uri: &axum::http::Uri) {
        self.decide(buzz_conformance::git_auth::GitAuthDecision {
            event_id: None,
            repo: None,
            service: git_service_from_uri(method, uri),
            nip98_ok: false,
            fi_ok: false,
            nip98_pubkey: None,
            fi_pubkey: None,
            proofs_accepted: false,
        });
    }
}

/// Record a `Begin` + refused `Decision` pair when an outer middleware refuses
/// an Enforce Smart HTTP request before arming a request-scoped guard.
pub(crate) fn record_early_git_auth_denial(
    state: &AppState,
    method: &axum::http::Method,
    uri: &axum::http::Uri,
) {
    if is_git_smart_http_request(method, uri.path()) {
        if let Some(guard) = ArmedGitAuthGuard::arm(state) {
            guard.record_early_denial(method, uri);
        }
    }
}

#[derive(Default)]
struct GitAuthTraceSnapshot {
    event_id: Option<String>,
    repo: Option<String>,
    service: Option<buzz_conformance::git_auth::GitService>,
    nip98_ok: bool,
    fi_ok: bool,
    nip98_pubkey: Option<String>,
    fi_pubkey: Option<String>,
}

impl GitAuth {
    async fn from_parts_with_policy(
        parts: &mut axum::http::request::Parts,
        state: &Arc<AppState>,
        mode: buzz_auth::NipFiMode,
    ) -> Result<Self, Response> {
        let mut snap = GitAuthTraceSnapshot::default();
        let guard = parts.extensions.remove::<ArmedGitAuthGuard>().or_else(|| {
            if mode.restricts() {
                ArmedGitAuthGuard::arm(state)
            } else {
                None
            }
        });
        let result = Self::authenticate_inner(parts, state, mode, &mut snap).await;
        if let Some(guard) = guard {
            guard.decide(buzz_conformance::git_auth::GitAuthDecision {
                event_id: snap.event_id,
                repo: snap.repo,
                service: snap.service,
                nip98_ok: snap.nip98_ok,
                fi_ok: snap.fi_ok,
                nip98_pubkey: snap.nip98_pubkey,
                fi_pubkey: snap.fi_pubkey,
                proofs_accepted: result.is_ok(),
            });
        }
        result
    }

    async fn authenticate_inner(
        parts: &mut axum::http::request::Parts,
        state: &Arc<AppState>,
        mode: buzz_auth::NipFiMode,
        snap: &mut GitAuthTraceSnapshot,
    ) -> Result<Self, Response> {
        let method = parts.method.as_str();

        // Off mode: parse and validate the Authorization header BEFORE tenant
        // lookup.  [FI-INV-15] — Off mode preserves pre-NIP-FI error precedence:
        // missing credentials → 401 + WWW-Authenticate challenge;
        // malformed credentials (bad base64, bad UTF-8) → 401 without challenge;
        // regardless of whether the Host resolves to a known community.  No
        // tenant-binding work for syntactically bad requests. In evaluating modes,
        // policy resolution first prevents a required row taking the legacy path.
        //
        // Enforce: the header syntax is validated
        // inside the NIP-FI admission closure below, where proof failures are
        // mapped to NIP-FI denial bytes.  (DenyProtected returns 503 at the
        // start of admission without running the closure.)  Tenant lookup still happens before
        // admission (immediately after this block) because the signed `u` tag
        // must be verified against the tenant-bound host, not a process-global
        // domain.
        let slot = AccessSlot::of(parts);
        if !mode.restricts() {
            if let Err(rejection) = parse_git_auth_header(&parts.headers, method) {
                git_header_rejected(&slot, &parts.headers);
                // Off returns `rejection` as is; shadow also records the
                // enforce verdict for the failed proof.
                crate::nip_fi_http::observe_failed_proof(state, &parts.headers).await;
                return Err(rejection);
            }
        }

        // Row zero for Git HTTP: bind the request Host to a server-resolved
        // tenant before URL verification. We still do not trust forwarded
        // headers; the signed `u` tag is checked against the host that resolved
        // through the authoritative communities table, not a deployment-global
        // `config.relay_url` and not any client-supplied community value.
        let tenant = crate::nip_fi_shadow::bind_tenant(state, &parts.headers)
            .await
            .ok_or_else(|| (StatusCode::NOT_FOUND, "repository not found").into_response())?;
        let expected_urls = git_expected_urls(
            &state.config.relay_url,
            &tenant,
            method,
            parts
                .uri
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or(parts.uri.path()),
        )
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "unrecognized git endpoint").into_response())?;
        snap.repo = expected_urls.canonical_repo.clone();
        snap.service = expected_urls.service;

        // NIP-FI admission: the NIP-98 extraction closure runs inside
        // `admit_nip_fi_http_on_state` so all proof failures (missing header,
        // invalid base64, bad signature) are mapped to NIP-FI denial bytes in
        // Enforce mode, and cardinality is enforced uniformly.  Off mode
        // preserves legacy Git 401 responses per [FI-INV-15]; Off-mode header
        // syntax was already validated above so the closure cannot fail on the
        // syntax cases.
        // [FI-TRACE-AUTHORITY-UNIFORM, FI-TRACE-DENIAL-ORACLE]
        //
        // In strict Enforce mode (`mode.restricts() && !git_legacy_root_proofs`),
        // the NIP-98 proof MUST match the exact smart-HTTP endpoint URL
        // (including `?service=…` on `info/refs`) and the actual HTTP method
        // (`GET` or `POST`).  This prevents a proof minted for `git-upload-pack`
        // from authenticating `git-receive-pack` on the same repository and
        // prevents `GET` discovery proofs from replaying against `POST` RPC
        // endpoints.
        //
        // In migration compatibility Enforce (`git_legacy_root_proofs = true`,
        // default for this release) and in Off/Shadow mode (`!mode.restricts()`),
        // the signed URL selects the verifier target. Legacy repo-root
        // proofs remain accepted for pre-PR-4 clients. Even when
        // `git_legacy_root_proofs` is true, Enforce still requires per-request
        // NIP-FI assertions, key pairing, and deny-map checks, and an exact
        // `git-upload-pack` proof still never authorizes `git-receive-pack`.
        //
        // `body = None`: pack bodies stream, so payload-hash verification is
        // intentionally omitted.
        let require_exact = mode.restricts() && !state.config.git_legacy_root_proofs;
        let mut nip98_verified: Option<(String, String)> = None;
        let admission_result =
            crate::nip_fi_http::admit_nip_fi_http_on_state(state, &parts.headers, &slot, || {
                let proof =
                    verify_git_proof(&parts.headers, method, &expected_urls, require_exact, &slot)?;
                nip98_verified = Some((proof.extra.0.id.to_hex(), proof.extra.0.pubkey.to_hex()));
                Ok(proof)
            })
            .await;
        if let Some((id, pk)) = nip98_verified {
            snap.event_id = Some(id);
            snap.nip98_pubkey = Some(pk);
            snap.nip98_ok = true;
        }
        let admission = admission_result?;
        snap.fi_pubkey = admission
            .assertion()
            .and_then(buzz_auth::VerifiedAssertion::asserted_key)
            .map(|pk| pk.to_hex());
        snap.fi_ok = admission.assertion().is_some();

        let pubkey = *admission.proven_pubkey();
        slot.in_community(tenant.community());
        let token_owner = admission.token_owner().map(|proof| proof.key);
        let virtual_grant = admission
            .assertion()
            .and_then(crate::nip_fi_core::captured_grant);
        let issuer_until = admission
            .assertion()
            .map(buzz_auth::VerifiedAssertion::upstream_authority_deadline);
        let (event, exact) = admission.extra();
        // Legacy clients reuse a root event across discovery and RPCs.
        if *exact {
            use crate::api::bridge::{check_nip98_replay, ReplayRejection};
            if let Err(error) = check_nip98_replay(state, &tenant, event.id.to_bytes()).await {
                slot.finish(error.auth_result());
                return Err(if mode.restricts() {
                    crate::nip_fi_core::http_denial(match error {
                        ReplayRejection::Replayed => buzz_auth::DenialClass::EvidenceRejected,
                        ReplayRejection::Unavailable => {
                            buzz_auth::DenialClass::AuthorizationUnavailable
                        }
                    })
                } else {
                    error.into_response()
                });
            }
        }

        // Relay membership gate (NIP-43). Git cannot carry a standalone
        // x-auth-tag header through the credential-helper protocol, so agents
        // attach their NIP-OA attestation to the signed NIP-98 event, matching
        // the WebSocket NIP-42 flow. An event with any auth tag decides alone:
        // the header is read only when the event has none.
        let event_auth_tag = crate::handlers::auth::extract_auth_tag_json(event);
        let auth_tag = match event_has_auth_tag(event) {
            true => event_auth_tag.as_deref(),
            false => crate::api::relay_members::extract_auth_tag_header(&parts.headers),
        };
        // A failed policy lookup is 503 (the canonical NIP-FI body when the
        // mode restricts); only a real refusal is 403.
        let unavailable = |legacy: Response| {
            if mode.restricts() {
                crate::nip_fi_core::http_denial(buzz_auth::DenialClass::AuthorizationUnavailable)
            } else {
                legacy
            }
        };
        // A verified agent token gets only NIP-FI's fixed denial, so the
        // response never shows which step refused it.
        let denied = |legacy: Response| {
            if token_owner.is_some() {
                crate::nip_fi_core::http_denial(buzz_auth::DenialClass::AuthorizationDenied)
            } else {
                legacy
            }
        };
        let owner = token_owner.or_else(|| {
            crate::api::relay_members::extract_nip_oa_owner(
                pubkey.as_bytes(),
                auth_tag,
                Some(event.created_at.as_secs()),
            )
        });
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_git_membership(tenant.community()).await;
        match crate::api::relay_members::check_relay_membership(
            state,
            &tenant,
            pubkey.as_bytes(),
            auth_tag,
            Some(event.created_at.as_secs()),
            token_owner,
        )
        .await
        {
            Ok(crate::api::relay_members::MembershipDecision::Denied) => {
                warn!(pubkey = %pubkey.to_hex(), "git: relay membership denied");
                slot.finish(AuthResult::Denied(
                    crate::access::AuthReason::NotRelayMember,
                ));
                return Err(denied(
                    (StatusCode::FORBIDDEN, "restricted: not a relay member").into_response(),
                ));
            }
            Ok(_) => {}
            Err(e) => {
                warn!(pubkey = %pubkey.to_hex(), error = %e, "git: relay membership lookup failed");
                slot.finish(AuthResult::Denied(
                    crate::access::AuthReason::MembershipUnavailable,
                ));
                return Err(unavailable(
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "error: internal error checking relay membership",
                    )
                        .into_response(),
                ));
            }
        };

        deny_banned_git_principal(&state.db, tenant.community(), &pubkey, owner, token_owner)
            .await
            .map_err(|denial| {
                if denial.status() == StatusCode::SERVICE_UNAVAILABLE {
                    slot.finish(AuthResult::Denied(
                        crate::access::AuthReason::BanCheckUnavailable,
                    ));
                    unavailable(denial)
                } else {
                    slot.finish(AuthResult::Denied(crate::access::AuthReason::Banned));
                    denied(denial)
                }
            })?;

        // Every admitted request records its verified owner, whatever the
        // relay mode or how it was admitted, as HTTP admission does: the
        // owner caps the agent's Git authority only through that record. An
        // owner other than the stored one is refused; an unset one is
        // recorded.
        if let Some(owner) = owner {
            use crate::api::relay_members::{link_admission_owner, OwnerLink};
            match link_admission_owner(state, &tenant, &pubkey, &owner, admission.assertion()).await
            {
                OwnerLink::Linked => {}
                OwnerLink::Revoked => {
                    let class = buzz_auth::DenialClass::AuthorizationDenied;
                    crate::nip_fi_http::owner_refused(class, "virtual_grant");
                    slot.finish(AuthResult::Denied(crate::access::AuthReason::Restricted));
                    return Err(crate::nip_fi_core::http_denial(class));
                }
                OwnerLink::Conflict => {
                    if token_owner.is_some() {
                        crate::nip_fi_http::owner_refused(
                            buzz_auth::DenialClass::AuthorizationDenied,
                            "not_stored_owner",
                        );
                    }
                    slot.finish(AuthResult::Denied(crate::access::AuthReason::OwnerMismatch));
                    return Err(denied(
                        (
                            StatusCode::FORBIDDEN,
                            crate::api::relay_members::OWNER_MISMATCH,
                        )
                            .into_response(),
                    ));
                }
                OwnerLink::Unavailable => {
                    if token_owner.is_some() {
                        crate::nip_fi_http::owner_refused(
                            buzz_auth::DenialClass::AuthorizationUnavailable,
                            "owner_link_unavailable",
                        );
                    }
                    slot.finish(AuthResult::Denied(
                        crate::access::AuthReason::NipOaOwnerUnlinked,
                    ));
                    return Err(unavailable(
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            crate::handlers::auth::OWNER_LINK_ERROR,
                        )
                            .into_response(),
                    ));
                }
            }
        }

        slot.finish(AuthResult::Success);
        Ok(GitAuth {
            pubkey,
            tenant,
            issuer_until,
            virtual_grant,
        })
    }
}

/// Deny banned principals on every Git HTTP request.
///
/// Git runs outside the WebSocket authentication path, so a valid NIP-98
/// credential and channel membership are not enough — neither reflects a
/// moderation ban. A root proof can be reused within its ±120s window
/// and the credential behind it may live longer, so no expiry
/// closes the gap on its own. Re-read the durable ban per request instead.
///
/// Cascades to the proven NIP-OA owner, matching the NIP-42 gate in
/// `handlers::auth`: banning a human must also revoke their agents, or the ban
/// is bypassable by cloning and pushing through an agent key.
pub(super) async fn deny_banned_git_principal(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    pubkey: &nostr::PublicKey,
    owner: Option<nostr::PublicKey>,
    token_owner: Option<nostr::PublicKey>,
) -> Result<(), Response> {
    // A verified agent token's ban state is its owner step: an unreadable
    // ban state or a banned token owner is that step's refusal, as shadow
    // records it.
    let owner_refused = |class, reason| {
        if token_owner.is_some() {
            crate::nip_fi_http::owner_refused(class, reason);
        }
    };
    let unavailable = |denial| {
        owner_refused(
            buzz_auth::DenialClass::AuthorizationUnavailable,
            "owner_ban_unavailable",
        );
        denial
    };
    let agent = git_restriction_state(db, community, pubkey)
        .await
        .map_err(unavailable)?;

    // Skip the owner read when the agent is already banned: the denial is
    // identical either way. Mirrors the WebSocket cascade's short-circuit.
    let owner = if agent.banned { None } else { owner };
    let owner_state = match owner {
        Some(owner) => Some(
            git_restriction_state(db, community, &owner)
                .await
                .map_err(unavailable)?,
        ),
        None => None,
    };

    enforce_git_ban_cascade(&agent, owner_state.as_ref()).map_err(|status| {
        // The agent's own ban is not its owner's; a ban inherited from its
        // stored owner, or its token owner's, is.
        if !agent.own_banned {
            owner_refused(buzz_auth::DenialClass::AuthorizationDenied, "owner_banned");
        }
        warn!(
            pubkey = %pubkey.to_hex(),
            owner = ?owner.map(|owner| owner.to_hex()),
            "git: community ban denied request"
        );
        (status, "blocked: banned from this community").into_response()
    })
}

/// One restriction read, failing closed with 503.
///
/// A restriction-store outage must not be reported to the client as a
/// permission decision — 503 says "retry", 403 would claim a ban that was
/// never read.
async fn git_restriction_state(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    pubkey: &nostr::PublicKey,
) -> Result<buzz_db::moderation::RestrictionState, Response> {
    db.moderation_restriction_state(Scope::Home(community), pubkey.as_bytes())
        .await
        .map_err(|error| {
            warn!(pubkey = %pubkey.to_hex(), error = %error, "git: ban lookup failed closed");
            (StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable").into_response()
        })
}

fn enforce_git_ban(restriction: &buzz_db::moderation::RestrictionState) -> Result<(), StatusCode> {
    if restriction.banned {
        Err(StatusCode::FORBIDDEN)
    } else {
        Ok(())
    }
}

/// Either principal's ban denies the request; `None` owner means no attested
/// owner to inherit from.
///
/// Split from the DB reads so agent→owner precedence stays unit-testable
/// without Postgres.
fn enforce_git_ban_cascade(
    agent: &buzz_db::moderation::RestrictionState,
    owner: Option<&buzz_db::moderation::RestrictionState>,
) -> Result<(), StatusCode> {
    enforce_git_ban(agent)?;
    match owner {
        Some(owner) => enforce_git_ban(owner),
        None => Ok(()),
    }
}

/// Record a rejected git proof.
fn git_failed(slot: &AccessSlot, reason: &'static str) {
    slot.method(AuthMethod::Nip98);
    slot.finish(AuthResult::Failed(reason));
}

/// Verify a git request's NIP-98 proof (the admission closure). Each failure
/// records a fixed code, never the error text.
///
/// When `require_exact` is `true` (strict Enforce: NIP-FI Enforce with
/// `git_legacy_root_proofs` off), the NIP-98 proof must bind
/// the exact smart-HTTP endpoint URL (including `?service=…` on `info/refs`)
/// and the actual HTTP method (`GET` / `POST`).
///
/// When `require_exact` is `false` (Off, Shadow, or compatibility Enforce with
/// `git_legacy_root_proofs` on, the default this release), the signed URL selects the
/// verification target. Legacy repo-root proofs (with the
/// event's own `method` tag) remain accepted for pre-PR-4
/// `git-credential-nostr` clients. Even when `require_exact` is `false`, a
/// proof signed for one service endpoint (`git-upload-pack`) never matches
/// either the other service (`git-receive-pack`) or the repo root.
#[allow(clippy::result_large_err)]
fn verify_git_proof(
    headers: &axum::http::HeaderMap,
    method: &str,
    expected_urls: &GitExpectedUrls,
    require_exact: bool,
    slot: &AccessSlot,
) -> Result<crate::nip_fi_http::Nip98Proof<(nostr::Event, bool)>, Response> {
    // In Off mode `parse_git_auth_header` already ran above and
    // succeeded, so re-parsing here is purely for the return value.
    // In Enforce mode it runs for the first time inside this closure
    // (on the auth-rejection path the NIP-FI layer maps the error).
    let event_json = parse_git_auth_header_full(headers, method)
        .inspect_err(|_| git_header_rejected(slot, headers))?;

    let event: nostr::Event = serde_json::from_str(&event_json).map_err(|_| {
        git_failed(slot, "nip98_invalid");
        (StatusCode::UNAUTHORIZED, "NIP-98 auth failed").into_response()
    })?;
    // Select one verifier target. The shared verifier checks tag cardinality,
    // signature and freshness, but allows spelling variants for other routes.
    let tag = |name: &str| {
        event
            .tags
            .iter()
            .find(|t| t.as_slice().first().is_some_and(|key| key == name))
            .and_then(|t| t.content())
    };
    let exact_url = expected_urls
        .exact
        .as_deref()
        .filter(|url| tag("u") == Some(*url));
    let (url, verb) = match exact_url {
        Some(url) if tag("method") == Some(method) => (url, method),
        // Older clients send one GET proof for both discovery and POST.
        None if !require_exact => (
            expected_urls.legacy_root.as_str(),
            tag("method").unwrap_or(method),
        ),
        _ => {
            git_failed(slot, "nip98_invalid");
            return Err((StatusCode::UNAUTHORIZED, "NIP-98 auth failed").into_response());
        }
    };
    let exact = exact_url.is_some();
    let pubkey =
        buzz_auth::nip98::verify_nip98_event(&event_json, url, verb, None).map_err(|e| {
            git_failed(slot, auth_error_code(&e));
            (StatusCode::UNAUTHORIZED, "NIP-98 auth failed").into_response()
        })?;

    let has_tag = event_has_auth_tag(&event);
    let mut proof = crate::nip_fi_http::Nip98Proof::new(pubkey, (event, exact));
    proof.event_has_auth_tag = has_tag;
    Ok(proof)
}

fn event_has_auth_tag(event: &nostr::Event) -> bool {
    event
        .tags
        .iter()
        .any(|t| t.as_slice().first().map(String::as_str) == Some("auth"))
}

/// The access-log code for a git `Authorization` header that failed to parse.
/// Log a request whose `Authorization` header was refused. A missing header
/// is git's credential-less first request, answered with the 401 challenge
/// it asks for, so it is `challenged`; a header that is present but bad is a
/// failed proof.
fn git_header_rejected(slot: &AccessSlot, headers: &axum::http::HeaderMap) {
    if headers.contains_key(header::AUTHORIZATION) {
        git_failed(slot, "nip98_invalid");
    } else {
        slot.method(AuthMethod::Nip98);
        slot.finish(AuthResult::Challenged);
    }
}

/// Parse and syntax-validate the `Authorization: Nostr <base64>` header for
/// Git HTTP requests.  Returns `Ok(())` on success (the caller only needs to
/// know whether the syntax is valid); on failure returns a `Response` that
/// already carries the correct 401 + `WWW-Authenticate` challenge.
///
/// Shared by the Off-mode early-exit path and the full extraction below.
/// Keeps the response bytes identical between the two call sites.
///
/// [FI-INV-15] — Off mode must return 401 + challenge for missing/malformed
/// credentials before any tenant lookup.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
fn parse_git_auth_header(headers: &axum::http::HeaderMap, method: &str) -> Result<(), Response> {
    parse_git_auth_header_full(headers, method).map(|_| ())
}

/// Decode the authorization event without interpreting its signed tags.
/// Returns `Err(Response)` for missing/malformed-scheme → 401 + `WWW-Authenticate`;
/// bad-base64/bad-utf-8 → 401 without `WWW-Authenticate` (use `into_response()`
/// which does not add the challenge header).
#[allow(clippy::result_large_err)]
fn parse_git_auth_header_full(
    headers: &axum::http::HeaderMap,
    method: &str,
) -> Result<String, Response> {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .header(
                    "WWW-Authenticate",
                    format!("Nostr realm=\"buzz\", method=\"{method}\""),
                )
                .body(Body::from("missing Authorization header"))
                .unwrap()
        })?;

    let token = auth_header.strip_prefix("Nostr ").ok_or_else(|| {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(
                "WWW-Authenticate",
                format!("Nostr realm=\"buzz\", method=\"{method}\""),
            )
            .body(Body::from("expected Authorization: Nostr <base64>"))
            .unwrap()
    })?;

    let event_bytes = base64::engine::general_purpose::STANDARD
        .decode(token)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(token))
        .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid base64").into_response())?;
    String::from_utf8(event_bytes)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid utf-8").into_response())
}

/// Expected NIP-98 `u` URLs for a Git Smart HTTP request.
///
/// The host is always the server-resolved tenant host. `config_relay_url` only
/// contributes the deployment scheme (`wss://` => `https://`, otherwise
/// `http://`) so a request to community B cannot authenticate with a token
/// signed for community A's URL just because the deployment has one global
/// `relay_url`.
///
/// - `exact`: service- and endpoint-bound URL
///   (`…/info/refs?service=git-upload-pack`,
///   `…/info/refs?service=git-receive-pack`, `…/git-upload-pack`, or
///   `…/git-receive-pack`). Required in strict Enforce and supported in
///   Off, Shadow and compatibility Enforce.
/// - `legacy_root`: repo-root URL (`…/git/{owner}/{repo}`), accepted in Off,
///   Shadow and compatibility Enforce (`git_legacy_root_proofs` on) for
///   pre-PR-4 `git-credential-nostr` clients; never in strict Enforce.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GitExpectedUrls {
    exact: Option<String>,
    legacy_root: String,
    /// Canonical `.git`-free absolute repository root (`{scheme}://{host}/git/{owner}/{repo}`)
    /// for conformance tracing; `None` if the repo path is malformed or `.git.git`.
    canonical_repo: Option<String>,
    /// Smart HTTP service identified by the inbound route, method, and query.
    service: Option<buzz_conformance::git_auth::GitService>,
}

fn canonical_repo_root(scheme: &str, host: &str, repo_path: &str) -> Option<String> {
    let rest = repo_path.strip_prefix("/git/")?;
    let (owner, repo) = rest.split_once('/')?;
    if owner.is_empty() || repo.contains('/') {
        return None;
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() || repo.ends_with(".git") {
        return None;
    }
    let norm_host = buzz_core::normalize_host(host);
    if norm_host.is_empty() {
        return None;
    }
    let norm_owner = owner.to_ascii_lowercase();
    Some(format!("{scheme}://{norm_host}/git/{norm_owner}/{repo}"))
}

/// Construct the expected NIP-98 `u` URLs for a Git Smart HTTP request.
///
/// Strict service-query allowlist: on `/info/refs`, `exact` is populated only
/// for `GET` with the exact query string `service=git-upload-pack` or
/// `service=git-receive-pack` (no extra or duplicate query parameters). On
/// `/git-upload-pack` and `/git-receive-pack`, no query string is permitted
/// and `exact` is populated only for `POST`.
fn git_expected_urls(
    config_relay_url: &str,
    tenant: &TenantContext,
    method: &str,
    path_and_query: &str,
) -> Option<GitExpectedUrls> {
    use buzz_conformance::git_auth::GitService;

    let scheme = if config_relay_url.trim_start().starts_with("wss://") {
        "https"
    } else {
        "http"
    };
    let host = buzz_core::normalize_host(tenant.host());
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    if let Some(repo_path) = path.strip_suffix("/info/refs") {
        let legacy_root = format!("{scheme}://{host}{repo_path}");
        let canonical_repo = canonical_repo_root(scheme, &host, repo_path);
        let (service, exact) = match query {
            Some("service=git-upload-pack") if method.eq_ignore_ascii_case("GET") => (
                Some(GitService::UploadPack),
                canonical_repo
                    .as_ref()
                    .map(|_| format!("{scheme}://{host}{path}?service=git-upload-pack")),
            ),
            Some("service=git-receive-pack") if method.eq_ignore_ascii_case("GET") => (
                Some(GitService::ReceivePack),
                canonical_repo
                    .as_ref()
                    .map(|_| format!("{scheme}://{host}{path}?service=git-receive-pack")),
            ),
            _ => (None, None),
        };
        return Some(GitExpectedUrls {
            exact,
            legacy_root,
            canonical_repo,
            service,
        });
    }
    if query.is_some() {
        return None;
    }
    let (repo_path, rpc_service) = if let Some(repo_path) = path.strip_suffix("/git-upload-pack") {
        (repo_path, GitService::UploadPack)
    } else {
        let repo_path = path.strip_suffix("/git-receive-pack")?;
        (repo_path, GitService::ReceivePack)
    };
    let legacy_root = format!("{scheme}://{host}{repo_path}");
    let canonical_repo = canonical_repo_root(scheme, &host, repo_path);
    let (service, exact) = if method.eq_ignore_ascii_case("POST") {
        (
            Some(rpc_service),
            canonical_repo
                .as_ref()
                .map(|_| format!("{scheme}://{host}{path}")),
        )
    } else {
        (None, None)
    };
    Some(GitExpectedUrls {
        exact,
        legacy_root,
        canonical_repo,
        service,
    })
}

/// Validate URL `(owner, repo)` parameters and return the canonical repo
/// id (= `repo` with any `.git` suffix stripped). The only place a name is
/// stripped: every coordinate and pointer key is built from the id this
/// returns, and an id that still ends in `.git` is refused, so no spelling
/// of a URL names another repository.
///
/// Security: allowlist characters on both owner (64 lower-hex pubkey) and
/// repo name (`[a-zA-Z0-9._-]{1,64}`, no leading dots, no `..`). The
/// filesystem-path canonicalization that the old persistent-repo
/// implementation needed is no longer relevant — git workspaces are
/// ephemeral tempdirs from `hydrate_for_{read,write}`, not paths under a
/// repo root — but the *name* validation stays because owner/repo are
/// still used as object-store key components via `manifest::pointer_key`.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub(super) fn validate_repo_id<'a>(owner: &str, repo: &'a str) -> Result<&'a str, Response> {
    // Owner must be exactly 64 lowercase hex chars.
    if owner.len() != 64
        || !owner
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err((StatusCode::BAD_REQUEST, "invalid owner").into_response());
    }

    // Strip trailing .git if present.
    let repo_name = repo.strip_suffix(".git").unwrap_or(repo);

    // Repo name: [a-zA-Z0-9._-]{1,64}, no leading dots, no "..", not `.git`-suffixed.
    if repo_name.is_empty()
        || repo_name.ends_with(".git")
        || repo_name.len() > 64
        || repo_name.starts_with('.')
        || repo_name.contains("..")
        || !repo_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err((StatusCode::BAD_REQUEST, "invalid repo name").into_response());
    }

    Ok(repo_name)
}

/// Apply hardened environment to a git subprocess command.
///
/// Clears all inherited env vars, then sets only the minimum required:
/// - `PATH` — so git can find its own helpers
/// - `GIT_HTTP_EXPORT_ALL` — required for Smart HTTP
/// - `GIT_CONFIG_NOSYSTEM=1` — ignore system-wide gitconfig
/// - `GIT_CONFIG_GLOBAL=/dev/null` — prevent reading global gitconfig
/// - `HOME=/dev/null` — prevent reading ~/.gitconfig
/// - `GIT_NO_REPLACE_OBJECTS=1` — read the objects the repository serves; a
///   pushed `refs/replace/*` must not change what a scan or ancestry check sees
pub(crate) fn harden_git_env(cmd: &mut Command) {
    #[expect(
        clippy::disallowed_methods,
        reason = "passes the process PATH through to git, not a relay setting"
    )]
    let path = std::env::var("PATH").unwrap_or_default();
    cmd.env_clear()
        .env("PATH", path)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
}

fn requested_git_v2(headers: &axum::http::HeaderMap) -> bool {
    let values = headers.get_all("git-protocol");
    let mut values = values.iter();
    values.next().is_some_and(|value| value == "version=2") && values.next().is_none()
}

fn upload_pack_command(protocol_v2: bool) -> Command {
    let mut cmd = Command::new("git");
    harden_git_env(&mut cmd);
    if protocol_v2 {
        // Use Git's pkt-line and filter parsers. Allow only the two filters
        // with fixed bounds, including when Git adds new filter kinds.
        cmd.env("GIT_PROTOCOL", "version=2").args([
            "-c",
            "uploadpack.allowFilter=true",
            "-c",
            "uploadpackfilter.allow=false",
            "-c",
            "uploadpackfilter.blob:none.allow=true",
            "-c",
            "uploadpackfilter.tree.maxDepth=0",
        ]);
    }
    cmd.arg("upload-pack");
    cmd
}

/// Acquire the global git-subprocess semaphore permit, or respond 503.
///
/// Bounds total in-flight git subprocesses across all routes. Returned
/// `OwnedSemaphorePermit` releases automatically on drop. Streaming callers
/// must move it into the response body so it covers the subprocess lifetime,
/// not just response construction.
#[allow(clippy::result_large_err)]
fn acquire_git_permit(
    state: &Arc<AppState>,
    operation: &'static str,
) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    Arc::clone(&state.git_semaphore)
        .try_acquire_owned()
        .map_err(|_| {
            metrics::counter!(
                "buzz_git_semaphore_rejections_total",
                "operation" => operation
            )
            .increment(1);
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Retry-After", "5")
                .body(Body::from("git service busy"))
                .unwrap()
        })
}

/// Convert a [`HydrateError`] to the HTTP response shape the read+write
/// paths share. Below-pointer failure ⇒ 5xx; pointer-absent is signalled
/// via `Ok(None)` from [`hydrate_for_read`] and never reaches this fn.
pub(super) fn hydrate_error_to_response(owner: &str, repo: &str, err: HydrateError) -> Response {
    error!(error = %err, owner = %owner, repo = %repo, "hydrate failed");
    if matches!(err, HydrateError::ResourceLimit(_)) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "repository exceeds relay resource limits",
        )
            .into_response();
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "git backend hydration failed",
    )
        .into_response()
}

/// Whether `tenant`'s community admits non-members to Git
/// ([`crate::members_only::for_tenant`]); an unreadable setting is a 503.
pub(super) async fn community_open(
    state: &AppState,
    tenant: &TenantContext,
) -> Result<bool, Response> {
    crate::members_only::for_tenant(state, tenant)
        .await
        .map(|members_only| !members_only)
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "authorization unavailable").into_response())
}

/// SEC-005: authorize a repository *read* (ref advertisement, upload-pack).
///
/// The authorization invariant is the authenticated git caller's **current
/// active membership in the repo's bound channel**. NIP-98 alone only proves
/// key possession — without this gate any authenticated pubkey (including a
/// member removed from the channel) can clone channel-bound repositories.
///
/// Resolution follows the current authoritative announcement, the same
/// mapping the push policy endpoint uses:
/// 1. current live kind:30617 by `(community, owner pubkey from the URL,
///    d = canonical repo name)` — soft-deleted/replaced announcements do not
///    resolve;
/// 2. the repository's pinned channel, which the first touch seeds from the
///    announcement's `buzz-channel` tag; a later re-announcement moves nothing;
/// 3. [`super::authority::credited_role`] for the caller — a read is allowed
///    through its own channel role or, for an agent, a live grant capped by
///    its owner's channel role.
///
/// The door then picks what it will show and decides the read
/// ([`read_picked`]), rechecking this authority, before showing it.
///
/// Fail-closed: missing/deleted announcement, invalid owner, missing or
/// malformed `buzz-channel` binding, non-member, unknown role, and every DB
/// error all deny. There is deliberately **no repo-owner bypass**: an owner
/// removed from the bound channel loses read access, which is the exact
/// exploit shape this gate closes. Every denial is the same generic 404 as a
/// nonexistent repo so membership cannot be probed through the git endpoints
/// — with exactly one carve-out: a **never-bound** repo read by its own
/// **announcement author** returns a 404 whose body tells the author how to
/// bind it (issue #3527: a vanilla NIP-34 client can announce without a
/// `buzz-channel` tag, and the repo then 404s forever with no explanation
/// for anyone). The author already knows the repo exists — they announced it
/// — so the remediation body leaks nothing, and only the author can rebind
/// (kind:30617 is keyed by `(author, d)`). A *broken* binding stays generic
/// even for the author: ambiguity fails closed.
pub(super) async fn authorize_git_read(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    caller: &nostr::PublicKey,
    owner_hex: &str,
    repo_name: &str,
    open: bool,
) -> Result<nostr::Event, Response> {
    authorize_git_access(
        db,
        community,
        caller,
        owner_hex,
        repo_name,
        open,
        buzz_core::channel::MemberRole::Guest,
    )
    .await
}

async fn authorize_git_access(
    db: &buzz_db::Db,
    community: buzz_core::CommunityId,
    caller: &nostr::PublicKey,
    owner_hex: &str,
    repo_name: &str,
    open: bool,
    minimum: buzz_core::channel::MemberRole,
) -> Result<nostr::Event, Response> {
    fn denied() -> Response {
        (StatusCode::NOT_FOUND, "repository not found").into_response()
    }

    let Ok(owner_bytes) = hex::decode(owner_hex) else {
        return Err(denied());
    };
    if owner_bytes.len() != 32 {
        return Err(denied());
    }

    let query = buzz_db::EventQuery {
        kinds: Some(vec![30617]),
        pubkey: Some(owner_bytes),
        d_tag: Some(repo_name.to_string()),
        global_only: true,
        limit: Some(1),
        ..buzz_db::EventQuery::for_community(community)
    };
    let repo_event = match db.query_events(query.scope(), &query).await {
        Ok(mut events) => match events.pop() {
            Some(event) => event,
            None => return Err(denied()),
        },
        Err(e) => {
            error!(repo = %repo_name, error = %e, "git read gate: 30617 lookup failed (deny)");
            return Err(denied());
        }
    };

    // The repository's pinned channel is the binding; the announcement's tag
    // only seeds a pin it does not have yet, so a re-announcement moves no
    // access (`git_land::bind_channel`).
    let binding = resolve_repo_binding(&repo_event.event);
    let announced = match binding {
        RepoBinding::Bound(id) => Some(id),
        RepoBinding::NotBound | RepoBinding::Broken => None,
    };
    let repo = super::land::coordinate(owner_hex, repo_name);
    let channel_id = match db.git_repo_channel(community, &repo, announced).await {
        Ok(Some(channel)) => channel,
        Ok(None) => match binding {
            RepoBinding::NotBound => {
                // Remediation carve-out: author of a never-bound announcement.
                // Status stays 404 — byte-identical to every other denial at the
                // status level — so denial *class* is still unprobeable; only
                // the body differs, and only for the one identity that already
                // knows the repo exists. The body is a single verb-first line:
                // Desktop error paths that keep one line keep the instruction.
                if repo_event.event.pubkey == *caller {
                    warn!(repo = %repo_name, "git read gate: unbound repo read by its author (deny with remediation)");
                    return Err((
                        StatusCode::NOT_FOUND,
                        format!(
                            "run: buzz repos bind --id {repo_name} --channel <channel-uuid> — repository {repo_name:?} has no channel binding, so the relay cannot authorize access"
                        ),
                    )
                        .into_response());
                }
                warn!(repo = %repo_name, "git read gate: missing buzz-channel binding (deny)");
                return Err(denied());
            }
            RepoBinding::Broken => {
                warn!(repo = %repo_name, "git read gate: malformed buzz-channel binding (deny)");
                return Err(denied());
            }
            RepoBinding::Bound(_) => {
                warn!(repo = %repo_name, "git read gate: announced repo has no name row (deny)");
                return Err(denied());
            }
        },
        Err(e) => {
            error!(repo = %repo_name, error = %e, "git read gate: binding lookup failed (deny)");
            return Err(denied());
        }
    };

    match super::authority::credited_role(
        db,
        community,
        channel_id,
        &repo,
        &caller.to_bytes(),
        open,
    )
    .await
    {
        Ok(Ok(role)) if role.has_at_least(minimum) => {}
        Ok(Ok(_) | Err(_)) => return Err(denied()),
        Err(e) => {
            error!(repo = %repo_name, error = %e, "git read gate: role lookup failed (deny)");
            return Err(denied());
        }
    }
    Ok(repo_event.event)
}

/// How often a door picks again when lands keep moving the repository
/// between its pick and its decision.
const READ_PICKS: usize = 3;

/// Pick what `repo` shows through `door` (`pick`, with the manifest digest
/// it names) and decide that `caller` is shown it ([`super::reads::decide`]),
/// picking again if a land moved the repository in between. Refused if the
/// caller may no longer read it, recorded if it is governed: no record, no
/// read. Shown with the audit sequence number of its record, if any.
/// `None`: there is nothing to show, and nothing was decided.
#[allow(clippy::too_many_arguments)] // the caller's identity, authority and what it is shown
pub(super) async fn read_picked<T, F>(
    state: &AppState,
    community: buzz_core::CommunityId,
    repo: &buzz_core::governance::RepoCoordinate,
    caller: &nostr::PublicKey,
    open: bool,
    door: super::reads::Door,
    mut pick: impl FnMut() -> F,
) -> Result<Option<(String, T, Option<u64>)>, Response>
where
    F: Future<Output = Result<Option<(String, T)>, Response>>,
{
    use super::reads::Decision;
    for _ in 0..READ_PICKS {
        let Some((digest, picked)) = pick().await? else {
            return Ok(None);
        };
        let decided = super::reads::decide(
            state,
            community,
            repo,
            &caller.to_bytes(),
            open,
            door,
            Some(&digest),
        )
        .await;
        match decided {
            Ok((Decision::Shown, record)) => return Ok(Some((digest, picked, record))),
            Ok((Decision::Refused, _)) => {
                return Err((StatusCode::NOT_FOUND, "repository not found").into_response())
            }
            Ok((Decision::Moved, _)) => continue,
            Err(e) => {
                error!(repo = %repo, error = %e, "git read: record failed (deny)");
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "repository read unavailable",
                )
                    .into_response());
            }
        }
    }
    Err((
        StatusCode::SERVICE_UNAVAILABLE,
        "repository is changing; retry the read",
    )
        .into_response())
}

#[derive(Deserialize)]
/// Query parameters for the `info/refs` endpoint.
pub struct InfoRefsQuery {
    service: String,
}

#[derive(Deserialize)]
/// Path parameters for git repo routes: `{owner}/{repo}`.
pub struct GitRepoParams {
    pub(super) owner: String,
    pub(super) repo: String,
}

/// Longest refname the fast path will emit. `is_safe_refname` enforces an
/// alphabet but no length bound; `pkt_line` encodes its payload length in a
/// 4-hex prefix that overflows past `0xffff`. Git's own refname limits sit far
/// below this, so any refname this long is pathological — degrade to the
/// subprocess path rather than risk a malformed length prefix. Generous bound:
/// `<oid> <refname>\n` plus the 4-byte pkt header must stay under `0xffff`, and
/// 4096 leaves vast headroom (git's de-facto practical ceiling is a few hundred
/// bytes total).
const MAX_FAST_PATH_REFNAME_LEN: usize = 4096;

/// Whether the `info/refs` fast path can serve this manifest without shelling
/// out. The manifest carries only `refname → oid`, so it cannot reproduce the
/// `^{}` peel line an **annotated** tag advertises (the peeled commit oid is
/// not stored — see RESEARCH/GIT_REF_ADVERTISEMENT_FORMAT.md). We cannot tell
/// an annotated tag from a lightweight one at the manifest level, so **any**
/// `refs/tags/*` forces the subprocess fallback for byte-correctness. We also
/// require the symbolic `head` to resolve to a ref we actually advertise —
/// otherwise the `symref=HEAD:<ref>` capability would point at a ref the
/// client never sees. The dominant clone case (branches only, HEAD→a branch)
/// takes the fast path; everything else stays exactly as it is today.
///
/// Eligibility is also a **safety gate**: the fast path emits manifest
/// refnames/oids straight into pkt-line bytes, so this predicate re-runs the
/// same `is_safe_refname`/`is_hex_oid` checks the hydrate path applies
/// (hydrate.rs) and the write path applies (`Manifest::validate`). The manifest
/// is already digest-verified against the pointer when loaded, so on every
/// normally-reachable path these re-checks are redundant — but keeping the
/// emit path symmetric with hydrate means an out-of-band-written manifest
/// (migration, manual S3 put, a future writer that skips `validate`) degrades
/// to the subprocess path instead of advertising unchecked bytes. Any failure
/// here → `false` → subprocess fallback, which surfaces the error correctly.
fn fast_path_eligible(manifest: &super::manifest::Manifest) -> bool {
    use super::manifest::{is_hex_oid, is_safe_refname};

    if manifest.refs.keys().any(|r| r.starts_with("refs/tags/")) {
        return false;
    }
    // HEAD must resolve to an advertised ref. (Detached HEAD — head not in
    // refs — can't be expressed as a symref; fall back.)
    if !manifest.refs.contains_key(&manifest.head) {
        return false;
    }
    // Safety re-check: every refname/oid we'd emit must be well-formed and
    // bounded. HEAD is a key in `refs` (checked above), so the loop covers it.
    manifest.refs.iter().all(|(refname, oid)| {
        is_safe_refname(refname) && refname.len() <= MAX_FAST_PATH_REFNAME_LEN && is_hex_oid(oid)
    })
}

/// Largest payload a single pkt-line can carry: the 4-hex length prefix counts
/// itself, so the total frame is bounded to `0xffff` and the payload to
/// `0xffff - 4`.
const PKT_LINE_MAX_PAYLOAD: usize = 0xffff - 4;

/// Largest side-band data git reads in one packet: its reader caps a packet
/// at `LARGE_PACKET_MAX` (65520), less the length and the band byte.
const SIDEBAND_MAX_DATA: usize = 65520 - 4 - 1;

/// Encode one pkt-line: 4-char lowercase-hex length prefix (counting itself)
/// followed by `payload`. Appends to `out`.
///
/// The 4-hex prefix can only express a frame length up to `0xffff`. A payload
/// past [`PKT_LINE_MAX_PAYLOAD`] would make `format!("{len:04x}")` emit *five*
/// hex digits — not a truncation but a silent stream corruption (the next
/// reader takes the first four as the length). Callers on the manifest fast
/// path are already gated by [`fast_path_eligible`]'s length cap, but this is
/// the construction boundary: rather than trust every present and future
/// caller, an overlong payload here is dropped (emitting an empty `0004`
/// pkt-line) and logged at `error`, instead of writing a malformed length.
/// Non-panicking in every build profile — the worst case is a ref-short
/// advertisement that fails cleanly client-side, never a corrupted stream.
fn pkt_line(out: &mut Vec<u8>, payload: &[u8]) {
    if payload.len() > PKT_LINE_MAX_PAYLOAD {
        tracing::error!(
            payload_len = payload.len(),
            limit = PKT_LINE_MAX_PAYLOAD,
            "pkt-line payload exceeds 0xffff-4 frame limit; dropping (bug: caller \
             bypassed the fast-path length gate)"
        );
        out.extend_from_slice(b"0004"); // empty pkt-line; never a 5-hex length
        return;
    }
    let len = payload.len() + 4;
    out.extend_from_slice(format!("{len:04x}").as_bytes());
    out.extend_from_slice(payload);
}

/// Build the **complete** `info/refs` HTTP body for `git-upload-pack` directly
/// from the published manifest — no hydrate, no subprocess. For v0,
/// byte-compatible with `git upload-pack --advertise-refs` for the
/// branches-only case that [`fast_path_eligible`] gates on.
///
/// Protocol v2 advertises only capabilities here. Its `ls-refs` command is
/// handled by the upload-pack RPC. The v0 layout is:
/// ```text
/// <pkt># service=git-upload-pack\n
/// 0000
/// <pkt><head-oid> HEAD\0<caps> symref=HEAD:<head-ref> object-format=<fmt> agent=buzz-git\n
/// <pkt><oid> <refname>\n        # each ref, sorted ascending (BTreeMap order)
/// 0000
/// ```
/// The advertised capabilities are a fixed conservative **offer**; the client
/// re-negotiates against the real `upload-pack` subprocess in its follow-up
/// POST, so any subset the real upload-pack supports is safe. `object-format`
/// is derived from the oid width (40 hex = sha1, 64 = sha256) rather than
/// hardcoded. The caller checks [`fast_path_eligible`] for v0. For v2,
/// the manifest only needs at least one ref to infer the object format.
fn build_upload_pack_advertisement(
    manifest: &super::manifest::Manifest,
    protocol_v2: bool,
) -> Vec<u8> {
    let object_format = if manifest.refs.values().any(|oid| oid.len() == 64) {
        "sha256"
    } else {
        "sha1"
    };
    let mut out = Vec::new();
    if protocol_v2 {
        // Smart HTTP v2 starts with the version packet. Refs are sent only
        // in response to ls-refs, through the separately authorized RPC.
        pkt_line(&mut out, b"version 2\n");
        pkt_line(&mut out, b"agent=buzz-git\n");
        pkt_line(&mut out, b"ls-refs=unborn\n");
        pkt_line(&mut out, b"fetch=shallow filter\n");
        pkt_line(&mut out, b"server-option\n");
        pkt_line(
            &mut out,
            format!("object-format={object_format}\n").as_bytes(),
        );
        out.extend_from_slice(b"0000");
        return out;
    }
    // head ref is guaranteed present by `fast_path_eligible`.
    let head_oid = &manifest.refs[&manifest.head];

    // Capability offer. Conservative, version-agnostic. The symref tells the
    // client which branch HEAD tracks (so `git clone` checks it out).
    let caps = format!(
        "multi_ack thin-pack side-band side-band-64k ofs-delta shallow \
         deepen-since deepen-not deepen-relative no-progress include-tag \
         multi_ack_detailed no-done symref=HEAD:{head} object-format={fmt} \
         agent=buzz-git",
        head = manifest.head,
        fmt = object_format,
    );

    // 1. service header + flush.
    let svc_line = b"# service=git-upload-pack\n";
    pkt_line(&mut out, svc_line);
    out.extend_from_slice(b"0000");

    // 2. First line: HEAD with NUL-joined caps.
    let mut first = Vec::new();
    first.extend_from_slice(head_oid.as_bytes());
    first.extend_from_slice(b" HEAD\0");
    first.extend_from_slice(caps.as_bytes());
    first.push(b'\n');
    pkt_line(&mut out, &first);

    // 3. Each ref, sorted (BTreeMap iterates ascending — matches git).
    for (refname, oid) in &manifest.refs {
        let mut line = Vec::new();
        line.extend_from_slice(oid.as_bytes());
        line.push(b' ');
        line.extend_from_slice(refname.as_bytes());
        line.push(b'\n');
        pkt_line(&mut out, &line);
    }

    // 4. Trailing flush.
    out.extend_from_slice(b"0000");
    out
}

/// `GET /git/{owner}/{repo}/info/refs?service={service}`
///
/// Advertises refs for clone (git-upload-pack) or push (git-receive-pack).
///
/// **Track C fast path:** for `git-upload-pack` on a branches-only repo
/// ([`fast_path_eligible`]), the advertisement is built directly from the
/// published manifest — **no hydrate, no subprocess, no git semaphore
/// permit**. This is the dominant clone case, and it's exactly what the
/// W=20 permit used to serialize. Repos with any `refs/tags/*`, or the
/// `git-receive-pack` advertisement (different cap set), fall back to the
/// subprocess path — which still acquires a permit and hydrates, preserving
/// today's behavior byte-for-byte.
///
/// **Read fail-closed (Max's blocker):** pointer-absent → 404 (repo
/// never existed). *Any* below-pointer failure (manifest 404 under a
/// non-empty pointer, digest mismatch, pack 404, `index-pack` failure)
/// → 5xx via `HydrateError`. The legacy "leave disk as-is on hydrate
/// error" behavior is gone — A1 detectability holds on the read side too.
async fn info_refs<const ADVERTISE_V2: bool>(
    State(state): State<Arc<AppState>>,
    auth: GitAuth,
    AxumPath(params): AxumPath<GitRepoParams>,
    Query(query): Query<InfoRefsQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, Response> {
    let trace = ReadTrace::arm(&state, &auth, &params, ReadDoor::InfoRefs);
    let v2 = ADVERTISE_V2 && requested_git_v2(&headers);
    let served = info_refs_inner(&state, &auth, &params, &query, v2, &trace).await;
    trace.finish(served)
}

async fn info_refs_inner(
    state: &Arc<AppState>,
    auth: &GitAuth,
    params: &GitRepoParams,
    query: &InfoRefsQuery,
    v2: bool,
    trace: &ReadTrace,
) -> Result<Response, Response> {
    // Validate service parameter: exact allowlist.
    let service = match query.service.as_str() {
        "git-upload-pack" | "git-receive-pack" => &query.service,
        _ => return Err((StatusCode::BAD_REQUEST, "invalid service").into_response()),
    };
    let repo_name = validate_repo_id(&params.owner, &params.repo)?;

    // SEC-005: channel-membership gate before any manifest load, hydration,
    // or subprocess work. Both services — the receive-pack advertisement
    // leaks the ref list just like the upload-pack one.
    let open = community_open(state, &auth.tenant).await?;
    authorize_git_read(
        &state.db,
        auth.tenant.community(),
        &auth.pubkey,
        &params.owner,
        repo_name,
        open,
    )
    .await?;

    // Load just the verified manifest — no object materialization, no
    // permit — and decide the read of it: both paths are about this state.
    // `Ok(None)` = pointer absent = repo never existed → 404.
    let repo = super::land::coordinate(&params.owner, repo_name);
    let Some((digest, manifest, record)) = read_picked(
        state,
        auth.tenant.community(),
        &repo,
        &auth.pubkey,
        open,
        super::reads::Door::Fetch,
        || super::land::committed_for_read(state, &auth.tenant, &repo),
    )
    .await?
    else {
        return Err((StatusCode::NOT_FOUND, "repository not found").into_response());
    };
    // An advertisement carries no filter: a client sends one with a fetch.
    trace.served(&repo, &digest, record, None);

    // Track C fast path: only for clone advertisement. The receive-pack
    // advertisement carries a different capability set (report-status,
    // delete-refs, atomic, …) that we don't reproduce, so it always takes
    // the subprocess path below, as does a v0 upload-pack advertisement of a
    // tagged repo. A v2 advertisement lists no refs, so any repo with one
    // takes the fast path.
    let upload_pack = service == "git-upload-pack";
    let protocol_v2 = upload_pack && v2;
    let fast = if protocol_v2 {
        !manifest.refs.is_empty()
    } else {
        upload_pack && fast_path_eligible(&manifest)
    };
    if fast {
        let body = build_upload_pack_advertisement(&manifest, protocol_v2);
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(
                header::CONTENT_TYPE,
                "application/x-git-upload-pack-advertisement",
            )
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from(body))
            .unwrap());
    }
    info_refs_subprocess(state, service, params, manifest, protocol_v2).await
}

/// Subprocess-backed `info/refs` advertisement: hydrate the published state
/// into an ephemeral bare repo and shell out to `git <svc> --advertise-refs`.
///
/// This is the fallback from the Track C fast path (v0 tagged repos, and the
/// `git-receive-pack` advertisement). The advertisement is O(refs), not
/// O(pack), so it stays buffered — streaming would buy nothing and would
/// lose the clean timeout/error mapping that buffering gives us.
async fn info_refs_subprocess(
    state: &Arc<AppState>,
    service: &str,
    params: &GitRepoParams,
    manifest: super::manifest::Manifest,
    protocol_v2: bool,
) -> Result<Response, Response> {
    let _permit = acquire_git_permit(state, "info_refs")?;

    let repo = match hydrate_manifest_for_read(
        &state.git_store,
        Some(manifest),
        HydrationOptions {
            pack_cache: &state.git_pack_cache,
            scratch_dir: &state.config.git_repo_path,
            max_pack_bytes: state.config.git_max_pack_bytes,
            max_repo_bytes: state.config.git_max_repo_bytes,
        },
    )
    .await
    {
        Ok(Some(repo)) => repo,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "repository not found").into_response()),
        Err(e) => return Err(hydrate_error_to_response(&params.owner, &params.repo, e)),
    };

    // Git's smart HTTP protocol uses service names like "git-upload-pack" and
    // "git-receive-pack", but the actual git subcommands are "upload-pack" and
    // "receive-pack" (without the "git-" prefix).
    let git_subcmd = service.strip_prefix("git-").unwrap_or(service);

    let stdout_tmp = tempfile::NamedTempFile::new_in(&state.config.git_repo_path).map_err(|e| {
        error!(error = %e, "git info_refs stdout tempfile failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stderr_tmp = tempfile::NamedTempFile::new_in(&state.config.git_repo_path).map_err(|e| {
        error!(error = %e, "git info_refs stderr tempfile failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stdout_file = stdout_tmp.reopen().map_err(|e| {
        error!(error = %e, "git info_refs stdout tempfile reopen failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stderr_file = stderr_tmp.reopen().map_err(|e| {
        error!(error = %e, "git info_refs stderr tempfile reopen failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    let mut cmd = if service == "git-upload-pack" {
        upload_pack_command(protocol_v2)
    } else {
        let mut cmd = Command::new("git");
        harden_git_env(&mut cmd);
        cmd.arg(git_subcmd);
        cmd
    };
    cmd.arg("--stateless-rpc")
        .arg("--advertise-refs")
        .arg(repo.path())
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::from(stderr_file))
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        error!(error = %e, "git subprocess failed to spawn");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    let status = tokio::time::timeout(INFO_REFS_TIMEOUT, child.wait())
        .await
        .map_err(|_| {
            warn!(
                "git info_refs subprocess timed out ({}s)",
                INFO_REFS_TIMEOUT.as_secs()
            );
            (StatusCode::GATEWAY_TIMEOUT, "git operation timed out").into_response()
        })?
        .map_err(|e| {
            error!(error = %e, "git subprocess failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
        })?;

    if !status.success() {
        let stderr = read_log_prefix(stderr_tmp.path(), 64 * 1024).await;
        error!(stderr = %stderr, "git --advertise-refs failed");
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response());
    }
    let stdout_len = tokio::fs::metadata(stdout_tmp.path())
        .await
        .map_err(|e| {
            error!(error = %e, "git info_refs stdout metadata failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
        })?
        .len();
    if stdout_len > INFO_REFS_MAX_OUTPUT_BYTES {
        warn!(
            bytes = stdout_len,
            max = INFO_REFS_MAX_OUTPUT_BYTES,
            "git info_refs output exceeded limit"
        );
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "git ref advertisement exceeds relay limits",
        )
            .into_response());
    }
    let stdout = tokio::fs::read(stdout_tmp.path()).await.map_err(|e| {
        error!(error = %e, "git info_refs stdout read failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    // `repo` (the tempdir) must live until *after* the subprocess has read
    // its objects. Holding it until here is the structural lifetime that
    // guarantees that.
    drop(repo);

    let body = if protocol_v2 {
        stdout
    } else {
        let mut body = Vec::new();
        pkt_line(&mut body, format!("# service={service}\n").as_bytes());
        body.extend_from_slice(b"0000");
        body.extend_from_slice(&stdout);
        body
    };

    let content_type = format!("application/x-{service}-advertisement");
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(body))
        .unwrap())
}

/// Decode a smart-HTTP git request body according to its `Content-Encoding`.
///
/// Git's smart-HTTP client gzip-compresses the `git-upload-pack` /
/// `git-receive-pack` request body once it exceeds an internal size
/// threshold (`http.postBuffer`-independent; triggered by the number of
/// want/have lines, so it fires reliably on many-ref clones). The relay
/// pipes the request body straight into the git subprocess's stdin, so a
/// still-compressed body reaches `git upload-pack` as raw gzip and fails
/// with `fatal: protocol error: bad line length character`. Transparently
/// inflate here so the subprocess always sees plain pkt-lines.
///
/// Only `gzip` is decoded (the sole encoding git emits). An unknown
/// non-identity encoding is passed through unchanged rather than rejected;
/// the subprocess surfaces any real mismatch as an in-band protocol error.
///
/// `max_decoded_bytes` bounds the *inflated* size: the router's
/// `RequestBodyLimitLayer` only caps compressed bytes, so without this a
/// small gzip bomb (ratios up to ~1000:1) could feed an effectively
/// unbounded stream to the subprocess — for receive-pack that means
/// unbounded scratch-disk writes. Exceeding the cap errors the stream,
/// which the stdin pumps surface as a logged early-EOF to git.
fn decode_git_request_body(
    headers: &axum::http::HeaderMap,
    body: Body,
    max_decoded_bytes: u64,
) -> Body {
    let is_gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("gzip") || v.eq_ignore_ascii_case("x-gzip"))
        .unwrap_or(false);
    if !is_gzip {
        return body;
    }
    use futures_util::StreamExt;
    use tokio_util::io::{ReaderStream, StreamReader};
    let byte_stream = body
        .into_data_stream()
        .map(|res| res.map_err(std::io::Error::other))
        .boxed();
    let decoder =
        async_compression::tokio::bufread::GzipDecoder::new(StreamReader::new(byte_stream));
    let mut decoded: u64 = 0;
    let capped = ReaderStream::new(decoder).map(move |chunk| {
        let chunk = chunk?;
        decoded = decoded.saturating_add(chunk.len() as u64);
        if decoded > max_decoded_bytes {
            return Err(std::io::Error::other(format!(
                "gzip git request body exceeded {max_decoded_bytes} decoded bytes"
            )));
        }
        Ok(chunk)
    });
    Body::from_stream(capped)
}

/// Recognize stock Git's first ls-refs packet across HTTP chunk boundaries.
/// Replay every byte to Git, which still parses the entire command and its
/// arguments. Other packet layouts take the ordinary upload-pack path.
async fn peek_ls_refs(body: Body) -> Result<(Body, bool), Response> {
    use futures_util::TryStreamExt;
    use tokio::io::AsyncReadExt;
    use tokio_util::io::{ReaderStream, StreamReader};

    const COMMAND: &[u8] = b"0014command=ls-refs\n";
    let mut reader = StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    let mut prefix = Vec::with_capacity(COMMAND.len());
    tokio::time::timeout(
        INFO_REFS_TIMEOUT,
        (&mut reader)
            .take(COMMAND.len() as u64)
            .read_to_end(&mut prefix),
    )
    .await
    .map_err(|_| (StatusCode::REQUEST_TIMEOUT, "git request timed out").into_response())?
    .map_err(|_| (StatusCode::BAD_REQUEST, "could not read git request").into_response())?;
    let ls_refs = prefix == COMMAND;
    let reader = std::io::Cursor::new(prefix).chain(reader);
    Ok((Body::from_stream(ReaderStream::new(reader)), ls_refs))
}

/// `POST /git/{owner}/{repo}/git-upload-pack`
///
/// Handles clone/fetch — client sends wants/haves, server sends pack data.
///
/// Reads from a tempdir bare repo hydrated from the published manifest;
/// the tempdir lives only for the duration of this request.
pub async fn upload_pack(
    State(state): State<Arc<AppState>>,
    auth: GitAuth,
    headers: axum::http::HeaderMap,
    AxumPath(params): AxumPath<GitRepoParams>,
    body: Body,
) -> Result<Response, Response> {
    let trace = ReadTrace::arm(&state, &auth, &params, ReadDoor::UploadPack);
    let served = upload_pack_inner(&state, &auth, &headers, &params, body, &trace).await;
    trace.finish(served)
}

async fn upload_pack_inner(
    state: &Arc<AppState>,
    auth: &GitAuth,
    headers: &axum::http::HeaderMap,
    params: &GitRepoParams,
    body: Body,
    trace: &ReadTrace,
) -> Result<Response, Response> {
    let repo_name = validate_repo_id(&params.owner, &params.repo)?;

    // SEC-005: the reused NIP-98 token means the GET advertisement's
    // authorization cannot stand in for POST-time membership — gate this
    // door independently, before body decode work is driven or hydration
    // starts.
    let open = community_open(state, &auth.tenant).await?;
    authorize_git_read(
        &state.db,
        auth.tenant.community(),
        &auth.pubkey,
        &params.owner,
        repo_name,
        open,
    )
    .await?;

    let protocol_v2 = requested_git_v2(headers);
    let body = decode_git_request_body(headers, body, UPLOAD_PACK_MAX_DECODED_BYTES);
    // Read what the request asks before taking a subprocess slot or a
    // decision, so a stalled client holds neither.
    let (body, filter) = trace.peek_filter(body).await?;
    let (body, ls_refs) = if protocol_v2 {
        peek_ls_refs(body).await?
    } else {
        (body, false)
    };
    let permit = acquire_git_permit(state, "upload_pack")?;

    let repo = super::land::coordinate(&params.owner, repo_name);
    let committed = read_picked(
        state,
        auth.tenant.community(),
        &repo,
        &auth.pubkey,
        open,
        super::reads::Door::Fetch,
        || super::land::committed_for_read(state.as_ref(), &auth.tenant, &repo),
    )
    .await?;
    let Some((digest, manifest, record)) = committed else {
        return Err((StatusCode::NOT_FOUND, "repository not found").into_response());
    };
    trace.served(&repo, &digest, record, filter);
    let refs_only = ls_refs
        && fast_path_eligible(&manifest)
        && manifest
            .refs
            .keys()
            .all(|name| name.starts_with("refs/heads/"));
    let repo = if refs_only {
        materialize_branch_refs(&manifest, &state.config.git_repo_path)
            .await
            .map(Some)
    } else {
        hydrate_manifest_for_read(
            &state.git_store,
            Some(manifest),
            HydrationOptions {
                pack_cache: &state.git_pack_cache,
                scratch_dir: &state.config.git_repo_path,
                max_pack_bytes: state.config.git_max_pack_bytes,
                max_repo_bytes: state.config.git_max_repo_bytes,
            },
        )
        .await
    };
    let repo = match repo {
        Ok(Some(repo)) => repo,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "repository not found").into_response()),
        Err(e) => return Err(hydrate_error_to_response(&params.owner, &params.repo, e)),
    };

    // Track A: stream the subprocess stdout straight into the response body
    // instead of buffering the whole pack into RAM. `repo` (the hydrated
    // tempdir) is moved into the stream and stays alive until the last byte
    // is drained — the streaming analogue of the old `drop(repo)`.
    stream_git_read(
        repo,
        permit,
        protocol_v2,
        body,
        Vec::new(),
        "application/x-git-upload-pack-result".to_string(),
    )
}

/// `POST /git/{owner}/{repo}/git-receive-pack`
///
/// Handles push — client sends ref updates + pack data.
///
/// Authorization: NIP-98 authenticates the pusher. Repository write
/// authority is required before hydration or the hook, so a denied caller
/// leaves no refusal receipt. The pre-receive hook then calls back to
/// the internal policy endpoint for ref-level authorization (channel role +
/// protection rules from kind:30617).
///
/// **Push flow (spec §Push steps 1–8):**
/// 1. Validate ids; acquire global git permit (bounds concurrent
///    subprocesses; **no per-repo lock** — writer serialization is the
///    pointer CAS, per spec).
/// 2. `hydrate_for_write` → `(HydratedRepo, ParentState)`. The
///    `ParentState` is the *same* observed pointer state the workspace
///    was hydrated from; it's the CAS predicate at step 7 below, which
///    is what makes `Inv_RefDerivedFromParent` structural rather than a
///    code-review property.
/// 3. `install_hook(repo.path())` — drop the pre-receive script + chmod.
///    Same script, same env contract, same policy callback as today;
///    only the on-disk path is ephemeral.
/// 4. Run `receive-pack --stateless-rpc` against the tempdir. The hook
///    enforces fast-forward + branch protection in-process.
/// 5. `finalize_push(PushContext { pack, parent_state, repo, ... })` is
///    the only path that builds a push `Response`. It compares the
///    workspace refs with the hydrated ones (§Push step 3); if they
///    changed it calls `cas_publish` (§Push steps 4–7), lands the manifest
///    with its kind:30618 on `Won`, and *only then* builds the 2xx.
pub async fn receive_pack(
    State(state): State<Arc<AppState>>,
    auth: GitAuth,
    headers: axum::http::HeaderMap,
    AxumPath(params): AxumPath<GitRepoParams>,
    body: Body,
) -> Result<Response, Response> {
    let repo_name = validate_repo_id(&params.owner, &params.repo)?;
    // A client can reuse the advertisement's NIP-98 token. Check current
    // write authority before decoding the pack, hydrating or running the hook.
    let open = community_open(&state, &auth.tenant).await?;
    authorize_git_access(
        &state.db,
        auth.tenant.community(),
        &auth.pubkey,
        &params.owner,
        repo_name,
        open,
        buzz_core::channel::MemberRole::Member,
    )
    .await?;
    let body = decode_git_request_body(&headers, body, state.config.git_max_pack_bytes);
    let pusher_hex = hex::encode(auth.pubkey.to_bytes());
    let _permit = acquire_git_permit(&state, "receive_pack")?;

    // **No per-repo advisory lock — by design.** Writers serialize at one
    // conditional write: the land's swap of the repository row, with the
    // pointer CAS as the cache after it (`docs/spec/GitGovernanceLand.tla`,
    // protocol "row"). The previous code held a per-repo `tokio::Mutex`, but
    // that only spanned one process; once we run >1 relay instance (which is
    // the point of "no local stateful disk"), it spans nothing. The named tradeoff: two concurrent
    // same-repo pushes each hydrate + run receive-pack, and the loser's
    // CPU/IO is thrown away on `Conflict`. **Accepted for v1** — same-ref
    // contention is rare, and a cross-instance lock would be a
    // distributed-lock service we explicitly don't want. If contention
    // shows up in metrics, the fix is a short local best-effort lock as a
    // *latency optimization*, never a correctness dependency.

    // Hydrate parent state + workspace in one round-trip. ParentState
    // travels with the workspace into finalize_push so the CAS predicates
    // on the same pointer ETag the workspace was hydrated from.
    let coordinate = super::land::coordinate(&params.owner, repo_name);
    let committed = super::land::committed_for_write(&state, &auth.tenant, &coordinate).await?;
    let (repo, parent_state) = hydrate_loaded_for_write(
        &state.git_store,
        committed,
        HydrationOptions {
            pack_cache: &state.git_pack_cache,
            scratch_dir: &state.config.git_repo_path,
            max_pack_bytes: state.config.git_max_pack_bytes,
            max_repo_bytes: state.config.git_max_repo_bytes,
        },
    )
    .await
    .map_err(|e| hydrate_error_to_response(&params.owner, &params.repo, e))?;

    // Install the pre-receive hook into the ephemeral workspace. The
    // hook script is fixed per-deployment; per-push state (callback URL,
    // HMAC secret, pusher pubkey) rides in env at exec time.
    install_hook(repo.path()).await.map_err(|e| {
        error!(error = %e, "install pre-receive hook into hydrated workspace");
        (StatusCode::INTERNAL_SERVER_ERROR, "git hook install failed").into_response()
    })?;

    // Build hook env vars for the pre-receive hook.
    let hook_url = format!(
        "http://127.0.0.1:{}/internal/git/policy",
        state.config.bind_addr.port()
    );
    let hooks_dir = repo.path().join("hooks").display().to_string();
    let mut hook_env = vec![
        ("BUZZ_HOOK_URL", hook_url),
        (
            "BUZZ_HOOK_SECRET",
            state.config.git_hook_hmac_secret.clone(),
        ),
        ("BUZZ_REPO_ID", repo_name.to_string()),
        ("BUZZ_REPO_OWNER", params.owner.clone()),
        (
            "BUZZ_COMMUNITY_ID",
            auth.tenant.community().as_uuid().to_string(),
        ),
        ("BUZZ_PUSHER_PUBKEY", pusher_hex.clone()),
    ];
    hook_env.extend(receive_pack_git_config(hooks_dir));

    // Run receive-pack against the tempdir. Returns the *owned* subprocess
    // output (PackOutput) — crucially NOT a Response, so the post-push
    // fence in finalize_push can sequence the CAS before any 2xx exists.
    let pack = run_git_at(
        repo.path(),
        "receive-pack",
        body,
        &hook_env,
        &state.config.git_repo_path,
        RECEIVE_PACK_MAX_OUTPUT_BYTES,
    )
    .await?;

    let ctx = PushContext {
        pack,
        parent_state,
        owner: params.owner.clone(),
        repo: params.repo.clone(),
        repo_id: repo_name.to_string(),
        pusher: auth.pubkey,
        tenant: auth.tenant,
        issuer_until: auth.issuer_until,
        virtual_grant: auth.virtual_grant,
        repo_handle: repo,
    };
    Ok(finalize_push(&state, ctx).await)
}

/// Per-process git configuration for the hydrated receive-pack workspace.
fn receive_pack_git_config(hooks_dir: String) -> Vec<(&'static str, String)> {
    vec![
        // Override any repo-local core.hooksPath setting; defense in depth
        // even though the hydrated workspace has no inherited config.
        ("GIT_CONFIG_COUNT", "2".to_string()),
        ("GIT_CONFIG_KEY_0", "core.hooksPath".to_string()),
        ("GIT_CONFIG_VALUE_0", hooks_dir),
        // A bare repository rejects deletion of its symbolic HEAD branch by
        // default. Hydrated repositories are ephemeral, and cas_publish
        // selects a surviving branch for the next manifest HEAD, so allow
        // receive-pack to apply the deletion before that selection runs.
        ("GIT_CONFIG_KEY_1", "receive.denyDeleteCurrent".to_string()),
        ("GIT_CONFIG_VALUE_1", "ignore".to_string()),
    ]
}

/// Buffered output of a `git --stateless-rpc` subprocess.
///
/// The handler holds this as an owned value between subprocess completion
/// and response construction — this is the *structural seam* the post-push
/// fence relies on (see §Implementation Correspondence in
/// `docs/git-on-object-storage.md`): nothing reaches the client until
/// [`finalize_push`] has decided to build a `Response` from these bytes.
pub(crate) struct PackOutput {
    pub stdout: Vec<u8>,
    /// Whether the git subprocess exited with status 0.
    ///
    /// For `receive-pack` this says nothing about whether the push was
    /// accepted: git exits 0 when a pre-receive hook declines the push, when
    /// some ref updates are refused, and when the request carries no commands
    /// at all. [`finalize_push`] therefore decides from the refs the workspace
    /// holds afterwards (`push_disposition`), and uses this flag only to
    /// refuse to publish the result of a run that failed part-way.
    pub exited_ok: bool,
}

/// Spawn a `git --stateless-rpc <service>` subprocess against the given
/// path, stream the request body to stdin, and return the buffered
/// stdout/stderr/exit status as a [`PackOutput`].
///
/// Critically returns the **owned** subprocess output rather than a
/// `Response`, so callers can sequence post-subprocess work (the push
/// fence) before any byte reaches the client.
async fn run_git_at(
    repo_path: &Path,
    service: &str,
    body: Body,
    extra_env: &[(&str, String)],
    scratch_dir: &Path,
    max_output_bytes: u64,
) -> Result<PackOutput, Response> {
    let stdout_tmp = tempfile::NamedTempFile::new_in(scratch_dir).map_err(|e| {
        error!(error = %e, service = %service, "git stdout tempfile failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stderr_tmp = tempfile::NamedTempFile::new_in(scratch_dir).map_err(|e| {
        error!(error = %e, service = %service, "git stderr tempfile failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stdout_file = stdout_tmp.reopen().map_err(|e| {
        error!(error = %e, service = %service, "git stdout tempfile reopen failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;
    let stderr_file = stderr_tmp.reopen().map_err(|e| {
        error!(error = %e, service = %service, "git stderr tempfile reopen failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    let mut cmd = Command::new("git");
    cmd.arg(service)
        .arg("--stateless-rpc")
        .arg(repo_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(stdout_file))
        .stderr(std::process::Stdio::from(stderr_file))
        .kill_on_drop(true);
    harden_git_env(&mut cmd);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().map_err(|e| {
        error!(error = %e, service = %service, "git subprocess failed to spawn");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    // Stream request body to git stdin.
    let mut stdin = child.stdin.take().unwrap();
    let pump_service = service.to_string();
    let body_task = tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if tokio::io::AsyncWriteExt::write_all(&mut stdin, &bytes)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    // Body/decode errors (client abort, malformed gzip,
                    // decoded-size cap) surface to git as early EOF; log so
                    // there is a server-side signal, not just an opaque
                    // client-side hangup.
                    warn!(error = %e, service = %pump_service, "git request body stream failed");
                    break;
                }
            }
        }
        drop(stdin); // close stdin → EOF for git
    });
    let body_abort = body_task.abort_handle();

    let timeout_result = tokio::time::timeout(PACK_OPS_TIMEOUT, async {
        let _ = body_task.await;
        child.wait().await
    })
    .await;

    let status = match timeout_result {
        Err(_elapsed) => {
            body_abort.abort();
            warn!(service = %service, timeout_secs = PACK_OPS_TIMEOUT.as_secs(), "git subprocess timed out");
            return Err((StatusCode::GATEWAY_TIMEOUT, "git operation timed out").into_response());
        }
        Ok(Err(e)) => {
            error!(error = %e, service = %service, "git subprocess failed");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response());
        }
        Ok(Ok(status)) => status,
    };

    let stdout_len = tokio::fs::metadata(stdout_tmp.path())
        .await
        .map_err(|e| {
            error!(error = %e, service = %service, "git stdout metadata failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
        })?
        .len();
    if stdout_len > max_output_bytes {
        warn!(
            service = %service,
            bytes = stdout_len,
            max = max_output_bytes,
            "git subprocess output exceeded limit"
        );
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "git output exceeds relay limits",
        )
            .into_response());
    }

    if !status.success() {
        // Hook output lands in stderr, so it stays out of WARN.
        let stderr = read_log_prefix(stderr_tmp.path(), 64 * 1024).await;
        warn!(service = %service, ?status, "git subprocess exited with error");
        tracing::debug!(stderr = %stderr, service = %service, "git subprocess stderr");
        // Still return output — git protocol errors are communicated in-band.
    }

    let stdout = tokio::fs::read(stdout_tmp.path()).await.map_err(|e| {
        error!(error = %e, service = %service, "git stdout read failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    Ok(PackOutput {
        stdout,
        exited_ok: status.success(),
    })
}

async fn read_log_prefix(path: &Path, max_bytes: u64) -> String {
    use tokio::io::AsyncReadExt;

    let Ok(file) = tokio::fs::File::open(path).await else {
        return "<stderr unavailable>".to_string();
    };
    let mut bytes = Vec::new();
    let mut limited = file.take(max_bytes);
    if limited.read_to_end(&mut bytes).await.is_err() {
        return "<stderr unavailable>".to_string();
    }
    String::from_utf8_lossy(&bytes).to_string()
}

/// Keeps the git subprocess and its hydrated workspace alive for exactly as
/// long as the response body is being streamed.
///
/// The HTTP body is a [`tokio_util::io::ReaderStream`] over the child's
/// stdout. That borrows nothing it can keep alive on its own: the `Child`
/// (whose `kill_on_drop` would otherwise reap the process mid-stream) and the
/// [`HydratedRepo`] tempdir (whose objects the subprocess is still reading)
/// must outlive the last byte. We park both here and drop them only when the
/// stream is exhausted or the client disconnects — the structural analogue of
/// the `drop(repo)` the buffered path did after `wait_with_output`.
///
/// Why streaming is safe here but **not** on the push path: these are
/// read-only operations (`upload-pack`, `info/refs --advertise-refs`). They
/// never mutate published state, so there is no fence to preserve — contrast
/// `receive_pack`, which must buffer into [`PackOutput`] so [`finalize_push`]
/// can sequence the pointer CAS *before* any 2xx byte exists.
struct StreamingGit {
    inner: TimedByteStream<tokio_util::io::ReaderStream<tokio::process::ChildStdout>>,
    /// Held purely to extend lifetime. `kill_on_drop(true)` means dropping
    /// this after the stream completes reaps any lingering process; on the
    /// happy path the child has already exited by then.
    child: tokio::process::Child,
    /// The ephemeral bare repo the subprocess reads objects from. Must not be
    /// removed from disk until the subprocess is done — i.e. until the stream
    /// ends.
    _repo: HydratedRepo,
    /// Pumping the request body is detached from response polling. Abort it
    /// when the response is dropped or the subprocess times out.
    stdin_task: tokio::task::JoinHandle<()>,
}

/// Adds a hard deadline and lifecycle metrics to upload-pack stdout.
///
/// The response status is already committed when this stream is polled, so a
/// timeout is surfaced as an in-band body error. [`StreamingGit`] observes
/// that error and kills the subprocess.
struct TimedByteStream<S> {
    inner: std::pin::Pin<Box<S>>,
    deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
    started_at: Instant,
    streamed_bytes: u64,
    finished: bool,
}

/// Keeps a git concurrency permit alive for the lifetime of a response-body
/// stream. The permit is released when the stream reaches EOF or the client
/// disconnects and Axum drops the body.
struct GitPermitStream<S> {
    inner: std::pin::Pin<Box<S>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl<S> futures_util::Stream for GitPermitStream<S>
where
    S: futures_util::Stream,
{
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl futures_util::Stream for StreamingGit {
    type Item = Result<bytes::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let poll = std::pin::Pin::new(&mut self.inner).poll_next(cx);
        if matches!(
            &poll,
            std::task::Poll::Ready(Some(Err(error)))
                if error.kind() == std::io::ErrorKind::TimedOut
        ) {
            self.stdin_task.abort();
            if let Err(error) = self.child.start_kill() {
                warn!(error = %error, "timed-out git upload-pack could not be killed");
            }
        }
        poll
    }
}

impl<S> TimedByteStream<S> {
    fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner: Box::pin(inner),
            deadline: Box::pin(tokio::time::sleep(timeout)),
            started_at: Instant::now(),
            streamed_bytes: 0,
            finished: false,
        }
    }
}

impl<S> futures_util::Stream for TimedByteStream<S>
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>>,
{
    type Item = Result<bytes::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.finished {
            return std::task::Poll::Ready(None);
        }
        if self.deadline.as_mut().poll(cx).is_ready() {
            self.finished = true;
            metrics::counter!("buzz_git_upload_pack_timeouts_total").increment(1);
            warn!("git upload-pack stream timed out");
            return std::task::Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "git upload-pack timed out",
            ))));
        }
        match self.inner.as_mut().poll_next(cx) {
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                self.streamed_bytes = self
                    .streamed_bytes
                    .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                std::task::Poll::Ready(Some(Ok(bytes)))
            }
            std::task::Poll::Ready(None) => {
                self.finished = true;
                std::task::Poll::Ready(None)
            }
            other => other,
        }
    }
}

impl<S> Drop for TimedByteStream<S> {
    fn drop(&mut self) {
        metrics::histogram!("buzz_git_upload_pack_stream_seconds")
            .record(self.started_at.elapsed().as_secs_f64());
        metrics::histogram!("buzz_git_upload_pack_stream_bytes").record(self.streamed_bytes as f64);
    }
}

impl Drop for StreamingGit {
    fn drop(&mut self) {
        self.stdin_task.abort();
    }
}

/// Spawn a read-only `git --stateless-rpc <service>` subprocess and return a
/// streaming [`Response`] whose body is the child's stdout, optionally
/// preceded by `prefix` bytes (used by `info/refs` for the
/// `# service=…\n0000` pkt-line header).
///
/// The request `body` is pumped to the child's stdin concurrently. The
/// returned response owns the child + the hydrated workspace via
/// [`StreamingGit`], so neither is torn down until the body is fully drained.
///
/// **Read-path only.** Errors after the response head is sent cannot change
/// the status code (it's already 200), which is exactly git's smart-HTTP
/// contract: protocol-level failures are reported in-band within the pack
/// stream, not via HTTP status. The buffered [`run_git_at`] stays the push
/// path's runner precisely because the fence needs the bytes in hand before
/// committing to a status.
#[allow(clippy::result_large_err)]
fn stream_git_read(
    repo: HydratedRepo,
    permit: tokio::sync::OwnedSemaphorePermit,
    protocol_v2: bool,
    body: Body,
    prefix: Vec<u8>,
    content_type: String,
) -> Result<Response, Response> {
    let mut cmd = upload_pack_command(protocol_v2);
    cmd.arg("--stateless-rpc")
        .arg(repo.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        error!(error = %e, "git upload-pack failed to spawn");
        (StatusCode::INTERNAL_SERVER_ERROR, "git error").into_response()
    })?;

    // Pump the request body into git's stdin, then close it (EOF). Detached:
    // the task ends on its own when the body ends or the write fails.
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdin_task = tokio::spawn(async move {
        use futures_util::StreamExt;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if tokio::io::AsyncWriteExt::write_all(&mut stdin, &bytes)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    // Body/decode errors (client abort, malformed gzip,
                    // decoded-size cap) surface to git as early EOF; log so
                    // there is a server-side signal, not just an opaque
                    // client-side hangup.
                    warn!(error = %e, "git upload-pack request body stream failed");
                    break;
                }
            }
        }
        drop(stdin); // close stdin → EOF for git
    });

    let stdout = child.stdout.take().expect("stdout piped");
    let git_stream = StreamingGit {
        inner: TimedByteStream::new(tokio_util::io::ReaderStream::new(stdout), PACK_OPS_TIMEOUT),
        child,
        _repo: repo,
        stdin_task,
    };

    // Prepend any protocol header (info/refs) ahead of git's stdout. The
    // prefix is a single ready chunk; the rest streams from the subprocess.
    let prefix_stream =
        futures_util::stream::once(
            async move { Ok::<_, std::io::Error>(bytes::Bytes::from(prefix)) },
        );
    let body_stream = GitPermitStream {
        inner: Box::pin(futures_util::StreamExt::chain(prefix_stream, git_stream)),
        _permit: permit,
    };

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body_stream))
        .unwrap())
}

/// Build the canonical `application/x-git-{service}-result` response from
/// a completed subprocess. For the push path this is **only** reached via
/// [`finalize_push`], which is the unique constructor of a push 2xx — the
/// structural fence.
fn build_git_response(service: &str, output: PackOutput) -> Response {
    let content_type = format!("application/x-git-{service}-result");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(output.stdout))
        .unwrap()
}

/// Git's report for a push the land refused, so the client prints each
/// reason as `[remote rejected]`: every `ok` for a ref the push changed
/// becomes `ng <ref> <reason>`, and the client is told `ok` only for what was
/// published. `None` when git sent no report to rewrite (the client asked for
/// none); the caller then refuses without one.
fn refused_report(
    stdout: &[u8],
    updates: &[buzz_core::git_perms::RefUpdate],
    denials: &[buzz_core::git_perms::Denial],
) -> Option<Vec<u8>> {
    // `None` is a flush.
    fn frames(mut bytes: &[u8]) -> Option<Vec<Option<&[u8]>>> {
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let len = usize::from_str_radix(std::str::from_utf8(bytes.get(..4)?).ok()?, 16).ok()?;
            if len == 0 {
                out.push(None);
                bytes = &bytes[4..];
                continue;
            }
            out.push(Some(bytes.get(4..len)?));
            bytes = &bytes[len..];
        }
        Some(out)
    }
    let outer = frames(stdout)?;
    // With side-band the report travels in band 1; a bare report line
    // starts with a letter, never a band number.
    let sideband = matches!(outer.iter().flatten().next(), Some([1..=3, ..]));
    let report: Vec<u8> = if sideband {
        outer
            .iter()
            .flatten()
            .filter_map(|p| p.strip_prefix(&[1]))
            .flatten()
            .copied()
            .collect()
    } else {
        stdout.to_vec()
    };
    let mut rewritten = Vec::new();
    let mut refused = false;
    for frame in frames(&report)? {
        let Some(line) = frame else {
            rewritten.extend_from_slice(b"0000");
            continue;
        };
        let name = line.strip_prefix(b"ok ").map(|r| r.trim_ascii_end());
        match name.and_then(|n| updates.iter().find(|u| u.ref_name.as_bytes() == n)) {
            Some(update) => {
                let reason = denials
                    .iter()
                    .find(|d| d.ref_name == update.ref_name)
                    .map_or("refused with the rest of the push", |d| &d.reason);
                let reason: String = reason
                    .chars()
                    .map(|c| if c.is_ascii_control() { ' ' } else { c })
                    .collect();
                let line = format!("ng {} {reason}\n", update.ref_name);
                pkt_line(&mut rewritten, line.as_bytes());
                refused = true;
            }
            None => pkt_line(&mut rewritten, line),
        }
    }
    if !refused {
        return None;
    }
    if !sideband {
        return Some(rewritten);
    }
    let mut out = Vec::new();
    for chunk in rewritten.chunks(SIDEBAND_MAX_DATA) {
        pkt_line(&mut out, &[&[1], chunk].concat());
    }
    out.extend_from_slice(b"0000");
    Some(out)
}

/// A refused push's response: git's own report with each refused ref's
/// `ok` turned to `ng` and its reason, or a 403 naming them.
fn refused_response(
    stdout: &[u8],
    updates: &[buzz_core::git_perms::RefUpdate],
    denials: &[buzz_core::git_perms::Denial],
) -> Response {
    if let Some(report) = refused_report(stdout, updates, denials) {
        return build_git_response(
            "receive-pack",
            PackOutput {
                stdout: report,
                exited_ok: true,
            },
        );
    }
    let reasons: Vec<String> = denials
        .iter()
        .map(|d| format!("{}: {}", d.ref_name, d.reason))
        .collect();
    (StatusCode::FORBIDDEN, reasons.join("\n")).into_response()
}

/// Per-push state captured between subprocess completion and response
/// construction. Constructing a `PushContext` is the only path from a
/// push subprocess to a 2xx push response (see [`finalize_push`]) — the
/// structural fence (spec Theorem 1).
pub(crate) struct PushContext {
    pub pack: PackOutput,
    /// Parent pointer state observed at hydrate time. The CAS in
    /// `cas_publish` predicates on `parent_state.if_match`, so a
    /// concurrent writer that advanced the pointer between hydrate and
    /// CAS surfaces as `Conflict`/HTTP 409 — `Inv_RefDerivedFromParent`
    /// is structural, not a code-review property.
    pub parent_state: ParentState,
    pub owner: String,
    /// Raw URL repo segment (may include `.git`).
    pub repo: String,
    /// Stripped repo id (= `repo` with any `.git` suffix removed). Used
    /// as the `d` tag on kind:30618 — must match the kind:30617 author's
    /// `d` exactly.
    pub repo_id: String,
    pub pusher: nostr::PublicKey,
    /// Server-resolved tenant that selected the pointer namespace and owns
    /// any derived kind:30618 event from this push.
    pub tenant: TenantContext,
    /// When the pusher's NIP-FI assertion lapses; `Some` only in Enforce.
    pub issuer_until: Option<chrono::DateTime<chrono::Utc>>,
    pub virtual_grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
    /// The hydrated workspace handle. Held until response construction
    /// (which happens *after* `cas_publish` returns) so the tempdir
    /// outlives the receive-pack subprocess and the CAS publish.
    pub repo_handle: HydratedRepo,
}

#[derive(Default)]
struct FinalizePushHooks {
    #[cfg(test)]
    post_cas_gate: Option<Arc<PostCasGate>>,
    /// Fire the lease-loss signal as the pointer CAS completes, as a failed
    /// heartbeat renewal would, while the durable lease stays valid.
    #[cfg(test)]
    lose_lease_signal_after_cas: bool,
}

#[cfg(test)]
#[derive(Default)]
struct PostCasGate {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

/// Finalize a push request: CAS-commit the new state into the object
/// store, land the committed manifest with its kind:30618, and only then
/// build the success response.
///
/// **The fence (Theorem 1):** the success response is constructed only
/// after `cas_publish` returns `Ok(CasSuccess)`. Lost-race / conflict /
/// backend failure all return *without* a 2xx. This is the unique
/// constructor of a push 2xx, so the seam is structural (not by
/// convention).
async fn finalize_push(state: &Arc<AppState>, ctx: PushContext) -> Response {
    finalize_push_inner(state, ctx, &FinalizePushHooks::default()).await
}

/// Read what a finished `receive-pack` run left in the workspace and decide
/// what the relay owes the client: git's answer alone, a publication, or a
/// failure. The returned snapshot is the one a publication must use.
async fn observe_push(
    pack: &PackOutput,
    parent_state: &ParentState,
    repo_path: &Path,
) -> Result<(PushDisposition, WorkspaceState), CasError> {
    let workspace = snapshot_workspace(repo_path).await?;
    let disposition = push_disposition(pack.exited_ok, &parent_state.parent.refs, &workspace.refs);
    Ok((disposition, workspace))
}

/// The response for a publication that failed before the land: nothing was
/// committed.
fn publish_error_response(ctx: &PushContext, error: CasError) -> Response {
    match error {
        CasError::ManifestInvalid(e) => {
            // 4xx-class: the workspace produced refs/HEAD/oids the manifest
            // validator rejects (unsafe refname, malformed oid, empty head).
            warn!(owner = %ctx.owner, repo = %ctx.repo, error = %e, "push rejected: manifest validation failed");
            (
                StatusCode::BAD_REQUEST,
                "push produced invalid manifest state",
            )
                .into_response()
        }
        CasError::ResourceLimit(e) => {
            warn!(owner = %ctx.owner, repo = %ctx.repo, error = %e, "push rejected: repo exceeds relay resource limits");
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "repository exceeds relay resource limits",
            )
                .into_response()
        }
        e => {
            // 5xx-class: Backend, PackCapture. The tempdir drops on scope
            // exit; nothing was committed.
            error!(owner = %ctx.owner, repo = %ctx.repo, error = %e, "push failed pre-response");
            (StatusCode::INTERNAL_SERVER_ERROR, "git backend error").into_response()
        }
    }
}

async fn finalize_push_inner(
    state: &Arc<AppState>,
    ctx: PushContext,
    hooks: &FinalizePushHooks,
) -> Response {
    #[cfg(not(test))]
    let _ = hooks;

    // The push fence, part 0 — **publish exactly what the push changed.**
    //
    // The workspace refs are the only evidence of what receive-pack did, so
    // the decision is taken from them (`push_disposition`), not from git's
    // exit status or its report to the client:
    //
    // - Refs unchanged: nothing was accepted. This covers a hook decline, a
    //   request with no commands, and a push whose every command was refused.
    //   Publishing here would move the pointer and emit a relay-signed
    //   kind:30618 naming a pusher the policy never approved.
    // - Refs changed, git exited 0: at least one command was applied, and git
    //   reports `ok` for it even if it reports `ng` for others. Those refs must
    //   be published before the client sees that report.
    // - Refs changed, git exited non-zero: the run failed part-way and its
    //   report may be incomplete. Nothing is published and the request fails.
    let (disposition, workspace) =
        match observe_push(&ctx.pack, &ctx.parent_state, ctx.repo_handle.path()).await {
            Ok(observed) => observed,
            Err(CasError::ResourceLimit(e)) => {
                warn!(
                    owner = %ctx.owner,
                    repo = %ctx.repo_id,
                    error = %e,
                    "push rejected: repo exceeds relay resource limits"
                );
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "repository exceeds relay resource limits",
                )
                    .into_response();
            }
            Err(error) => {
                error!(
                    owner = %ctx.owner,
                    repo = %ctx.repo_id,
                    %error,
                    "could not read workspace refs after receive-pack; nothing published"
                );
                return (StatusCode::INTERNAL_SERVER_ERROR, "git backend error").into_response();
            }
        };
    match disposition {
        PushDisposition::Publish => {}
        PushDisposition::RelayOnly => {
            info!(
                owner = %ctx.owner,
                repo = %ctx.repo_id,
                exited_ok = ctx.pack.exited_ok,
                "receive-pack changed no ref; nothing published"
            );
            let response = build_git_response("receive-pack", ctx.pack);
            drop(ctx.repo_handle);
            return response;
        }
        PushDisposition::Abort => {
            error!(
                owner = %ctx.owner,
                repo = %ctx.repo_id,
                "receive-pack exited non-zero after changing refs; nothing published"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "git receive-pack failed; nothing was published",
            )
                .into_response();
        }
    }

    // The secret scan runs before anything is stored, so a refused push
    // leaves nothing it brought in the bucket. Like the updates, it spawns
    // Git, so it runs before the lease and the land's locks.
    let repo = super::land::coordinate(&ctx.owner, &ctx.repo_id);
    let updates = super::land::ref_updates(
        ctx.repo_handle.path(),
        &ctx.parent_state.parent.refs,
        &workspace.refs,
    )
    .await;
    let scan = super::scan::push(
        ctx.repo_handle.path(),
        &ctx.parent_state.parent.refs,
        &workspace.refs,
    )
    .await;
    if let Some(reason) = &scan.refusal {
        let denials: Vec<_> = updates
            .iter()
            .map(|u| buzz_core::git_perms::Denial {
                ref_name: u.ref_name.clone(),
                reason: reason.clone(),
            })
            .collect();
        warn!(owner = %ctx.owner, repo = %ctx.repo, ?denials, "push refused by the secret scan");
        super::land::record_scan_refusal(
            state,
            &ctx.tenant,
            &repo,
            &ctx.pusher.to_bytes(),
            &updates,
            &denials,
        )
        .await;
        return refused_response(&ctx.pack.stdout, &updates, &denials);
    }

    let attribution = match super::introducers::read(
        ctx.repo_handle.path(),
        &ctx.parent_state.parent.refs,
        &workspace.refs,
        &updates,
    )
    .await
    {
        Ok(brought) => brought,
        Err(e) => {
            warn!(error = %e, "could not attribute push");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "push attribution unavailable",
            )
                .into_response();
        }
    };

    // An already-running receive-pack may cross the durable fence after
    // request admission. Revalidate immediately before object-store CAS;
    // database admission alone cannot roll back an S3 pointer mutation.
    let serving_write = match buzz_deletion::acquire_serving_write(
        &state.db,
        ctx.tenant.community(),
        "git_publish",
    )
    .await
    {
        Ok(guard) => guard,
        Err(error) => {
            warn!(owner = %ctx.owner, repo = %ctx.repo, %error, "push rejected by community deletion fence");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "community writes are fenced",
            )
                .into_response();
        }
    };

    if let Err(error) = serving_write.verify().await {
        warn!(owner = %ctx.owner, repo = %ctx.repo, %error, "push lost community serving lease");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "community write lease lost",
        )
            .into_response();
    }

    // Steps 4-6: store the packs and manifest. They are content-addressed and
    // inert until the land commits them, so a lost lease here only means
    // nothing landed.
    let prepare = prepare_publish(
        &state.git_store,
        ctx.repo_handle.path(),
        &ctx.parent_state,
        &workspace,
        PublishLimits {
            parent_hydrated_bytes: ctx.repo_handle.hydrated_bytes(),
            max_pack_bytes: state.config.git_max_pack_bytes,
            max_repo_bytes: state.config.git_max_repo_bytes,
        },
    );
    let prepared = match serving_write.protect(prepare).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return publish_error_response(&ctx, error),
        Err(error) => {
            warn!(owner = %ctx.owner, repo = %ctx.repo, %error, "push lost community serving lease while storing packs");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "community write lease lost",
            )
                .into_response();
        }
    };

    // Step 7: the land. The decision that binds is taken here, in the
    // transaction that commits the change, under the authority in force now.
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_git_land(ctx.tenant.community()).await;
    let pusher = ctx.pusher.to_bytes();
    let verdict = super::land::land(
        state,
        serving_write.lease(),
        super::land::Change {
            kind: "push",
            repo: &repo,
            actor: &pusher,
            seen: ctx.parent_state.parent_digest.as_deref(),
            new: prepared.digest(),
            updates: &updates,
            brought: attribution.brought.as_deref(),
            issuer_until: ctx.issuer_until,
            virtual_grant: ctx.virtual_grant,
            notice: Some(super::land::Notice {
                tenant: &ctx.tenant,
                manifest: prepared.manifest(),
            }),
        },
        async |tx, authority| {
            super::gate::push(
                tx,
                authority,
                &repo,
                &pusher,
                &updates,
                attribution.per_ref.as_deref(),
                scan.verdict,
                // A verified assertion admitted the push only in Enforce.
                ctx.issuer_until.is_some(),
            )
            .await
        },
    )
    .await;
    #[cfg(test)]
    if hooks.lose_lease_signal_after_cas {
        serving_write.lost().cancel();
    }
    match verdict {
        Ok(super::land::Verdict::Landed) => prepared.record("success"),
        Ok(super::land::Verdict::Superseded) => {
            prepared.record("cas_conflict");
            warn!(owner = %ctx.owner, repo = %ctx.repo, "push lost the land to a concurrent writer; returning 409");
            return super::land::superseded();
        }
        Ok(super::land::Verdict::Expired) => {
            prepared.record("refused");
            warn!(owner = %ctx.owner, repo = %ctx.repo, "push refused at the land: NIP-FI assertion expired");
            return super::land::expired();
        }
        Ok(super::land::Verdict::Refused(denials)) => {
            prepared.record("refused");
            warn!(owner = %ctx.owner, repo = %ctx.repo, ?denials, "push refused at the land");
            return refused_response(&ctx.pack.stdout, &updates, &denials);
        }
        Err(response) => {
            prepared.record("publish_error");
            return response;
        }
    }
    super::land::write_cache(
        &serving_write,
        &state.git_store,
        &ctx.tenant,
        &repo,
        ctx.parent_state.if_match.as_ref(),
        prepared.digest(),
    )
    .await;
    let success = prepared.into_success();
    info!(
        owner = %ctx.owner,
        repo = %ctx.repo_id,
        manifest = %success.manifest_key,
        "push landed with its kind:30618"
    );

    // The land committed with its kind:30618. A lapsed lease no longer
    // decides the response, and nothing after this point can fail the push.
    #[cfg(test)]
    if let Some(gate) = &hooks.post_cas_gate {
        gate.reached.notify_one();
        gate.resume.notified().await;
    }
    if let Err(error) = serving_write.finish().await {
        warn!(owner = %ctx.owner, repo = %ctx.repo, %error, "failed to release community serving lease after push publication");
    }

    // Only now — after the land and its kind:30618 committed — build
    // the 2xx. The tempdir's lifetime is tied to `ctx.repo_handle`, which
    // we drop after building the response so the subprocess output bytes
    // are fully consumed before the on-disk objects vanish.
    let response = build_git_response("receive-pack", ctx.pack);
    drop(ctx.repo_handle);
    response
}

/// Build the git sub-router with its own body limit.
///
/// Mounted at `/git/{owner}/{repo}/...` with a configurable max pack size.
pub fn git_router(state: Arc<AppState>) -> Router {
    // Release one accepts v2 POSTs. Only advertise v2 once every relay
    // can handle the next request, which may land on a different pod.
    git_router_with_discovery::<false>(state)
}

pub(super) fn git_router_with_discovery<const ADVERTISE_V2: bool>(state: Arc<AppState>) -> Router {
    let body_limit = state.config.git_max_pack_bytes as usize;

    Router::new()
        .route(
            "/git/{owner}/{repo}/info/refs",
            get(info_refs::<ADVERTISE_V2>),
        )
        .route("/git/{owner}/{repo}/git-upload-pack", post(upload_pack))
        .route("/git/{owner}/{repo}/git-receive-pack", post(receive_pack))
        .merge(super::settings::router())
        .layer(RequestBodyLimitLayer::new(body_limit))
        .with_state(state)
}

#[cfg(test)]
mod track_c_tests {
    use super::*;
    use crate::api::git::hydrate::{hydrate_for_write, HydrationOptions};
    use crate::api::git::manifest::Manifest;
    use buzz_core::CommunityId;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::process::Output;
    use tempfile::TempDir;

    fn oid_sha1() -> String {
        "cb09a769da1c01f458fa6959d4e8eded38fac8d3".to_string()
    }

    fn run_test_git(cwd: &Path, args: &[&str], extra_env: &[(&str, String)]) -> Output {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(cwd)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("HOME", "/dev/null");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }
        cmd.output().expect("run git")
    }

    fn run_test_receive_pack(repo: &Path, request: &[u8], extra_env: &[(&str, String)]) -> Output {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("receive-pack")
            .arg("--stateless-rpc")
            .arg(repo)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("HOME", "/dev/null");
        for (key, value) in extra_env {
            cmd.env(key, value);
        }

        let mut child = cmd.spawn().expect("spawn receive-pack");
        child
            .stdin
            .take()
            .expect("receive-pack stdin")
            .write_all(request)
            .expect("write receive-pack request");
        child.wait_with_output().expect("wait for receive-pack")
    }

    fn assert_git_success(output: Output, operation: &str) {
        assert!(
            output.status.success(),
            "{operation} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The URL strips one `.git` and no more: a name that still ends in
    /// `.git` is refused, so `x.git.git` is not a spelling of `x`.
    #[test]
    fn a_url_name_strips_dot_git_once() {
        let owner = "ab".repeat(32);
        assert_eq!(validate_repo_id(&owner, "x").unwrap(), "x");
        assert_eq!(validate_repo_id(&owner, "x.git").unwrap(), "x");
        // and what it returns is the coordinate, not stripped again.
        assert_eq!(
            super::super::land::coordinate(&owner, "x.git").name,
            "x.git"
        );
        for name in ["x.git.git", ".git", "x.git.git.git"] {
            assert_eq!(
                validate_repo_id(&owner, name).unwrap_err().status(),
                StatusCode::BAD_REQUEST,
                "{name}"
            );
        }
    }

    #[test]
    fn receive_pack_config_allows_deleting_current_branch() {
        let root = tempfile::TempDir::new().expect("tempdir");
        let remote = root.path().join("remote.git");
        let source = root.path().join("source");
        let remote_arg = remote.to_str().expect("utf-8 remote path");
        let source_arg = source.to_str().expect("utf-8 source path");

        assert_git_success(
            run_test_git(
                root.path(),
                &["init", "--bare", "--initial-branch=main", remote_arg],
                &[],
            ),
            "initialize bare remote",
        );
        assert_git_success(
            run_test_git(
                root.path(),
                &["init", "--initial-branch=main", source_arg],
                &[],
            ),
            "initialize source repository",
        );
        assert_git_success(
            run_test_git(source.as_path(), &["config", "user.name", "Buzz Test"], &[]),
            "configure user name",
        );
        assert_git_success(
            run_test_git(
                source.as_path(),
                &["config", "user.email", "buzz-test@example.com"],
                &[],
            ),
            "configure user email",
        );
        std::fs::write(source.join("README.md"), "test\n").expect("write fixture");
        assert_git_success(
            run_test_git(source.as_path(), &["add", "README.md"], &[]),
            "stage fixture",
        );
        assert_git_success(
            run_test_git(source.as_path(), &["commit", "-m", "fixture"], &[]),
            "commit fixture",
        );
        assert_git_success(
            run_test_git(
                source.as_path(),
                &["push", remote_arg, "main:main", "main:master"],
                &[],
            ),
            "seed main and master",
        );

        let oid_output = run_test_git(remote.as_path(), &["rev-parse", "refs/heads/main"], &[]);
        assert!(oid_output.status.success());
        let old_oid = String::from_utf8(oid_output.stdout)
            .expect("utf-8 oid")
            .trim()
            .to_string();
        let command = format!(
            "{old_oid} {} refs/heads/main\0report-status\n",
            "0".repeat(40)
        );
        let mut request = format!("{:04x}", command.len() + 4).into_bytes();
        request.extend_from_slice(command.as_bytes());
        request.extend_from_slice(b"0000");

        let git_config = receive_pack_git_config(remote.join("hooks").display().to_string());
        let output = run_test_receive_pack(remote.as_path(), &request, &git_config);
        assert!(
            output.status.success(),
            "receive-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!remote.join("refs/heads/main").exists());
        assert!(remote.join("refs/heads/master").exists());
    }

    /// A pack with no objects, which a client sends when the refs it pushes
    /// name objects the remote already has.
    #[cfg(unix)]
    const EMPTY_PACK: &[u8] = &[
        b'P', b'A', b'C', b'K', 0, 0, 0, 2, 0, 0, 0, 0, 0x02, 0x9d, 0x08, 0x82, 0x3b, 0xd8, 0xa8,
        0xea, 0xb5, 0x10, 0xad, 0x6a, 0xc7, 0x5c, 0x82, 0x3c, 0xfd, 0x3e, 0xd3, 0x1e,
    ];

    /// A `receive-pack` request body: one pkt-line per `(old, new, ref)`
    /// command, the capability list on the first, a flush, and an empty pack
    /// when there is a command.
    #[cfg(unix)]
    fn push_request(commands: &[(&str, &str, &str)], capabilities: &str) -> Vec<u8> {
        let mut request = Vec::new();
        for (index, (old, new, name)) in commands.iter().enumerate() {
            let line = if index == 0 {
                format!("{old} {new} {name}\0{capabilities}\n")
            } else {
                format!("{old} {new} {name}\n")
            };
            request.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
            request.extend_from_slice(line.as_bytes());
        }
        request.extend_from_slice(b"0000");
        if !commands.is_empty() {
            request.extend_from_slice(EMPTY_PACK);
        }
        request
    }

    /// A hydrated workspace stand-in: a bare repository whose `main` is the
    /// second of two commits, with a pre-receive hook that accepts or declines
    /// every push. Returns the scratch root, the repository path, and the two
    /// commit ids, oldest first. Unix only: the hook is a shell script made
    /// executable through its file mode.
    #[cfg(unix)]
    fn push_fixture(hook_accepts: bool) -> (TempDir, std::path::PathBuf, String, String) {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().expect("tempdir");
        let remote = root.path().join("remote.git");
        let source = root.path().join("source");
        let remote_arg = remote.to_str().expect("utf-8 remote path");
        let source_arg = source.to_str().expect("utf-8 source path");
        let setup: [(&Path, &[&str]); 9] = [
            (root.path(), &["init", "--bare", "--quiet", remote_arg]),
            (
                root.path(),
                &["init", "--quiet", "--initial-branch=main", source_arg],
            ),
            (&source, &["config", "user.name", "Buzz Test"]),
            (&source, &["config", "user.email", "buzz-test@example.com"]),
            (
                &source,
                &["commit", "--quiet", "--allow-empty", "-m", "first"],
            ),
            (
                &source,
                &["commit", "--quiet", "--allow-empty", "-m", "second"],
            ),
            (&source, &["push", "--quiet", remote_arg, "main"]),
            (&source, &["rev-parse", "HEAD~1"]),
            (&source, &["rev-parse", "HEAD"]),
        ];
        let mut oids = Vec::new();
        for (cwd, args) in setup {
            let output = run_test_git(cwd, args, &[]);
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if args[0] == "rev-parse" {
                oids.push(String::from_utf8(output.stdout).expect("utf-8 oid"));
            }
        }
        let hook = remote.join("hooks").join("pre-receive");
        std::fs::create_dir_all(remote.join("hooks")).expect("hooks directory");
        let exit_code = if hook_accepts { 0 } else { 1 };
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ncat >/dev/null\nexit {exit_code}\n"),
        )
        .expect("write hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
            .expect("make hook executable");
        (
            root,
            remote,
            oids[0].trim().to_string(),
            oids[1].trim().to_string(),
        )
    }

    /// The publish decision is taken from what `git receive-pack` did to the
    /// workspace, for each way a push can end. Every case runs real git through
    /// the production `run_git_at` and decides with the production
    /// `observe_push`.
    ///
    /// The first two cases are the ones the earlier rule (publish when git
    /// exits 0 and reports no `ng`) got wrong in the permissive direction: git
    /// exits 0 and reports nothing, yet no push was accepted. A rule that
    /// publishes when the report has an `ok` line or no `ng` line gets them
    /// wrong in the same way. The last two cases are the ones the earlier rule
    /// got wrong in the other direction: git reports `ok` for a ref it
    /// updated, and the rule dropped that update because another ref was
    /// refused, for a stale old value or for a name that conflicts with
    /// another ref in the same push. The case before them shows that an `ok` line does not by itself
    /// mean a ref changed.
    #[cfg(unix)]
    #[tokio::test]
    async fn push_is_published_exactly_when_receive_pack_changed_refs() {
        /// One ref-update command: `(old, new, ref)`.
        type RefCommand = (String, String, &'static str);
        struct Case {
            name: &'static str,
            hook_accepts: bool,
            capabilities: &'static str,
            /// Builds the commands from the two fixture commits.
            commands: fn(&str, &str) -> Vec<RefCommand>,
            expect: PushDisposition,
            /// Status lines git must have reported to the client.
            reported: &'static [&'static str],
        }
        let create_feature = |first: &str, _second: &str| {
            vec![("0".repeat(40), first.to_string(), "refs/heads/feature")]
        };
        let cases = [
            Case {
                name: "request with no commands, hook would decline",
                hook_accepts: false,
                capabilities: "",
                commands: |_, _| Vec::new(),
                expect: PushDisposition::RelayOnly,
                reported: &[],
            },
            Case {
                name: "declined push from a client that asked for no status report",
                hook_accepts: false,
                capabilities: "",
                commands: create_feature,
                expect: PushDisposition::RelayOnly,
                reported: &[],
            },
            Case {
                name: "declined push with a status report",
                hook_accepts: false,
                capabilities: "report-status",
                commands: create_feature,
                expect: PushDisposition::RelayOnly,
                reported: &["ng refs/heads/feature"],
            },
            Case {
                name: "accepted push",
                hook_accepts: true,
                capabilities: "report-status",
                commands: create_feature,
                expect: PushDisposition::Publish,
                reported: &["ok refs/heads/feature"],
            },
            Case {
                name: "accepted command that asks for the value the ref already has",
                hook_accepts: true,
                capabilities: "report-status",
                // git reports `ok` and changes nothing, so there is nothing
                // to publish and the report is true of the published state.
                commands: |_, second| {
                    vec![(second.to_string(), second.to_string(), "refs/heads/main")]
                },
                expect: PushDisposition::RelayOnly,
                reported: &["ok refs/heads/main"],
            },
            Case {
                name: "accepted push, one ref updated and one refused",
                hook_accepts: true,
                capabilities: "report-status",
                // `main` is at the second commit, so an update that names the
                // first commit as its old value is refused.
                commands: |first, second| {
                    vec![
                        ("0".repeat(40), first.to_string(), "refs/heads/feature"),
                        (first.to_string(), second.to_string(), "refs/heads/main"),
                    ]
                },
                expect: PushDisposition::Publish,
                reported: &["ok refs/heads/feature", "ng refs/heads/main"],
            },
            Case {
                name: "accepted push, two refs whose names conflict",
                hook_accepts: true,
                capabilities: "report-status",
                // A ref name cannot be both a file and a directory, so git
                // creates one of `feature` and `feature/x` and refuses the
                // other. Which one it creates depends on the git version, so
                // the expected lines match either outcome and the check below
                // ties each ref's presence to its own `ok` line.
                commands: |first, second| {
                    vec![
                        ("0".repeat(40), first.to_string(), "refs/heads/feature"),
                        ("0".repeat(40), second.to_string(), "refs/heads/feature/x"),
                    ]
                },
                expect: PushDisposition::Publish,
                reported: &["ok refs/heads/feature", "ng refs/heads/feature"],
            },
        ];

        for case in cases {
            let (root, remote, first, second) = push_fixture(case.hook_accepts);
            let before = snapshot_workspace(&remote).await.expect("snapshot before");
            assert_eq!(before.refs.get("refs/heads/main"), Some(&second));
            let mut parent_state = ParentState::fresh();
            parent_state.parent.refs = before.refs.clone();

            let commands = (case.commands)(&first, &second);
            let borrowed: Vec<(&str, &str, &str)> = commands
                .iter()
                .map(|(old, new, name)| (old.as_str(), new.as_str(), *name))
                .collect();
            let request = push_request(&borrowed, case.capabilities);
            let git_config = receive_pack_git_config(remote.join("hooks").display().to_string());
            let pack = match run_git_at(
                &remote,
                "receive-pack",
                Body::from(request),
                &git_config,
                root.path(),
                RECEIVE_PACK_MAX_OUTPUT_BYTES,
            )
            .await
            {
                Ok(pack) => pack,
                Err(response) => panic!("{}: run_git_at failed: {}", case.name, response.status()),
            };
            // git exits 0 in every case, so the exit status cannot be what
            // separates an accepted push from a declined or empty one.
            assert!(pack.exited_ok, "{}: receive-pack exit status", case.name);
            let stdout = String::from_utf8_lossy(&pack.stdout).to_string();
            for line in case.reported {
                assert!(
                    stdout.contains(line),
                    "{}: expected {line:?} in {stdout:?}",
                    case.name
                );
            }
            if case.reported.is_empty() {
                assert!(
                    !stdout.contains("ng ") && !stdout.contains("ok "),
                    "{}: expected no status report, got {stdout:?}",
                    case.name
                );
            }

            let (disposition, after) = observe_push(&pack, &parent_state, &remote)
                .await
                .expect("observe push");
            assert_eq!(disposition, case.expect, "{}", case.name);
            // The snapshot handed to the publication holds exactly the refs
            // git reported as created.
            for created in ["refs/heads/feature", "refs/heads/feature/x"] {
                assert_eq!(
                    after.refs.contains_key(created),
                    stdout.contains(&format!("ok {created}\n")),
                    "{}: {created} in snapshot",
                    case.name
                );
            }
            assert_eq!(
                after.refs.get("refs/heads/main"),
                Some(&second),
                "{}",
                case.name
            );
        }
    }

    /// A push the land refuses still answers in git's own report, so the
    /// client prints the reason: each `ok` git gave a changed ref becomes
    /// `ng <ref> <reason>`, with or without side-band, and a client that
    /// asked for no report gets none to rewrite. The report here is longer
    /// than one side-band packet, and the reason carries control bytes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_land_refusal_is_reported_per_ref() {
        use buzz_core::git_perms::{Denial, RefUpdate, UpdateKind};
        let zero = "0".repeat(40);
        let names: Vec<String> = (0..400)
            .map(|i| format!("refs/heads/{}-{i}", "r".repeat(180)))
            .collect();
        for capabilities in ["report-status", "report-status side-band-64k", ""] {
            let (root, remote, first, _) = push_fixture(true);
            let commands: Vec<(&str, &str, &str)> = names
                .iter()
                .map(|n| (zero.as_str(), first.as_str(), n.as_str()))
                .collect();
            let request = push_request(&commands, capabilities);
            let git_config = receive_pack_git_config(remote.join("hooks").display().to_string());
            let Ok(pack) = run_git_at(
                &remote,
                "receive-pack",
                Body::from(request),
                &git_config,
                root.path(),
                RECEIVE_PACK_MAX_OUTPUT_BYTES,
            )
            .await
            else {
                panic!("{capabilities}: run_git_at failed");
            };
            let updates: Vec<RefUpdate> = names
                .iter()
                .map(|n| RefUpdate {
                    ref_name: n.clone(),
                    kind: UpdateKind::Create,
                    old_oid: zero.clone(),
                    new_oid: first.clone(),
                })
                .collect();
            let denials: Vec<Denial> = names
                .iter()
                .map(|n| Denial {
                    ref_name: n.clone(),
                    reason: "a\nsecret\r\x1b[31m".into(),
                })
                .collect();
            let report = refused_report(&pack.stdout, &updates, &denials);
            if capabilities.is_empty() {
                assert_eq!(report, None, "no report to rewrite");
                continue;
            }
            let report = report.expect(capabilities);
            let mut lines = parse_pkt_lines(&report);
            if capabilities.contains("side-band") {
                assert_eq!(lines.pop(), Some(Vec::new()), "{capabilities}: flush");
                assert!(lines.len() > 1, "the report spans several packets");
                assert!(
                    lines.iter().all(|l| l.len() + 4 <= 65520),
                    "git reads no packet over LARGE_PACKET_MAX"
                );
                let inner: Vec<u8> = lines
                    .iter()
                    .flat_map(|l| l.strip_prefix(&[1]).expect("band 1"))
                    .copied()
                    .collect();
                lines = parse_pkt_lines(&inner);
            }
            let text: Vec<String> = lines
                .iter()
                .map(|l| String::from_utf8_lossy(l).into_owned())
                .collect();
            let mut expected = vec!["unpack ok\n".to_string()];
            expected.extend(names.iter().map(|n| format!("ng {n} a secret  [31m\n")));
            expected.push(String::new());
            assert_eq!(text, expected, "{capabilities}");
        }
    }

    /// A push whose ref snapshot crosses the manifest ref cap is a permanent
    /// repository limit: it must answer 413, as the publish path did before
    /// the snapshot moved ahead of the publish decision, not a 500 a client
    /// would retry.
    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_resource_limit_answers_413() {
        let state = crate::state::tests::test_state().await;
        let scratch = TempDir::new().expect("scratch");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock object store listener");
        let addr = listener.local_addr().expect("mock address");
        let app = Router::new().fallback(|| async { StatusCode::NOT_FOUND });
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let store = super::super::store::GitStore::new(
            &format!("http://{addr}"),
            "fixture",
            "fixture",
            "fixture",
            "us-east-1",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .expect("mock Git store");
        let tenant = TenantContext::resolved(
            CommunityId::from_uuid(uuid::Uuid::from_u128(1)),
            "git.example",
        );
        let (hydrated, parent_state) = hydrate_for_write(
            &store,
            &tenant,
            &"a".repeat(64),
            "snapshot-limit",
            HydrationOptions {
                pack_cache: &state.git_pack_cache,
                scratch_dir: scratch.path(),
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .expect("hydrate empty fixture");
        server.abort();
        let _ = server.await;

        let (_fixture_root, source, _, tip) = push_fixture(true);
        assert_git_success(
            run_test_git(
                &source,
                &["push", "--quiet", hydrated.path().to_str().unwrap(), "main"],
                &[],
            ),
            "seed fixture commit",
        );
        let mut packed_refs = String::from("# pack-refs with: peeled fully-peeled sorted\n");
        for index in 0..=super::super::manifest::MAX_MANIFEST_REFS {
            packed_refs.push_str(&format!("{tip} refs/heads/ref-{index:05}\n"));
        }
        std::fs::write(hydrated.path().join("packed-refs"), packed_refs).expect("fixture refs");
        assert!(matches!(
            snapshot_workspace(hydrated.path()).await,
            Err(CasError::ResourceLimit(_))
        ));
        let response = finalize_push(
            &state,
            PushContext {
                pack: PackOutput {
                    stdout: Vec::new(),
                    exited_ok: true,
                },
                parent_state,
                owner: "a".repeat(64),
                repo: "snapshot-limit".into(),
                repo_id: "snapshot-limit".into(),
                pusher: Keys::generate().public_key(),
                tenant,
                issuer_until: None,
                virtual_grant: None,
                repo_handle: hydrated,
            },
        )
        .await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "snapshot resource limits must not become backend errors; body: {}",
            String::from_utf8_lossy(&body)
        );
    }

    /// A pushed `refs/replace/*` must not change what the relay reads: here
    /// it grafts an unrelated commit onto the old tip, and the update must
    /// still be classified as the rewrite it is.
    #[tokio::test]
    async fn a_replace_ref_cannot_fake_ancestry() {
        let root = TempDir::new().expect("tempdir");
        let repo = root.path();
        run_finalize_git(repo, &["init", "--bare", "--quiet"]).await;
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let commit = |args: Vec<String>| async move {
            let mut full = vec![
                "-c",
                "user.name=r",
                "-c",
                "user.email=r@example.invalid",
                "commit-tree",
                tree,
            ];
            full.extend(args.iter().map(String::as_str));
            let out = run_finalize_git(repo, &full).await;
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run_finalize_git(repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]).await;
        let old = commit(vec!["-m".into(), "old".into()]).await;
        let new = commit(vec!["-m".into(), "unrelated".into()]).await;
        let graft = commit(vec![
            "-p".into(),
            old.clone(),
            "-m".into(),
            "unrelated".into(),
        ])
        .await;
        run_finalize_git(
            repo,
            &["update-ref", &format!("refs/replace/{new}"), &graft],
        )
        .await;
        let name = "refs/heads/main".to_string();
        let updates = super::super::land::ref_updates(
            repo,
            &BTreeMap::from([(name.clone(), old)]),
            &BTreeMap::from([(name, new)]),
        )
        .await;
        assert_eq!(
            updates[0].kind,
            buzz_core::git_perms::UpdateKind::NonFastForward
        );
    }

    async fn run_finalize_git(repo: &Path, args: &[&str]) -> std::process::Output {
        let mut command = Command::new("git");
        command.current_dir(repo).args(args);
        harden_git_env(&mut command);
        let output = command.output().await.expect("spawn git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    async fn finalize_test_state() -> (Arc<AppState>, sqlx::PgPool) {
        finalize_test_state_with("redis://127.0.0.1:1", Keys::generate()).await
    }

    /// As `finalize_test_state`, on `redis_url`, signing as `relay`.
    async fn finalize_test_state_with(
        redis_url: &str,
        relay: Keys,
    ) -> (Arc<AppState>, sqlx::PgPool) {
        const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1
        let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
        config.require_relay_membership = false;
        config.redis_url = redis_url.to_string();
        config.database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_string());
        let pool = sqlx::PgPool::connect(&config.database_url)
            .await
            .expect("connect test DB");
        let db = buzz_db::Db::from_pool(pool.clone());
        db.migrate().await.expect("migrate test DB");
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
        let (state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            relay,
            media_storage,
        );
        (Arc::new(state), pool)
    }

    async fn approved_deletion(
        state: &AppState,
        host: &str,
    ) -> (
        buzz_db::deletion::DeletionRequest,
        buzz_db::deletion::ClaimedDeletion,
    ) {
        use buzz_db::deletion::{
            FrozenInventory, KeyStreamDigest, PrefixManifest, StorageManifest,
            DEFAULT_LEASE_DURATION,
        };

        let store = state.db.deletion_store();
        let request = store
            .submit(
                Some(host),
                "git-finalize-test",
                Some("post-CAS lease regression"),
                None,
            )
            .await
            .expect("submit deletion");
        let inventory = FrozenInventory {
            schema: store
                .inventory_schema(request.community_id)
                .await
                .expect("schema inventory"),
            storage: StorageManifest {
                version: 4,
                prefixes: buzz_media::tenant_prefixes(*request.community_id.as_uuid())
                    .into_iter()
                    .map(|prefix| PrefixManifest {
                        prefix,
                        object_count: 0,
                        total_bytes: 0,
                        keys_digest: KeyStreamDigest::new().finish().0,
                    })
                    .collect(),
            },
        };
        store
            .freeze_inventory(request.id, &inventory)
            .await
            .expect("freeze inventory");
        store
            .approve(request.id, "git-finalize-test", None)
            .await
            .expect("approve deletion");
        let claim = store
            .claim_specific(request.id, "git-finalize-test", DEFAULT_LEASE_DURATION)
            .await
            .expect("claim deletion")
            .expect("won deletion claim");
        (request, claim)
    }

    /// A repository the land governs: announced by a fresh owner, bound to a
    /// channel where `pusher` is a member, with its name reserved. Returns
    /// the owner's hex key and the repository name.
    async fn governed_repo(
        state: &AppState,
        community: CommunityId,
        pusher: &Keys,
    ) -> (String, String) {
        let owner = Keys::generate();
        let channel = bound_channel(
            state,
            community,
            &owner,
            pusher,
            buzz_db::channel::ChannelVisibility::Open,
        )
        .await;
        reserved_repo(state, community, &owner, channel).await
    }

    /// A repository `owner` announced, bound to `channel`, with its name
    /// reserved, as `governed_repo` returns it.
    async fn reserved_repo(
        state: &AppState,
        community: CommunityId,
        owner: &Keys,
        channel: uuid::Uuid,
    ) -> (String, String) {
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let announcement = announcement(owner, &repo, channel, Timestamp::now());
        state
            .db
            .insert_event(buzz_db::Scope::Home(community), &announcement)
            .await
            .expect("store announcement");
        let owner = owner.public_key().to_hex();
        state
            .db
            .reserve_repo_name(Scope::Home(community), &repo, &owner)
            .await
            .expect("reserve repo name");
        (owner, repo)
    }

    /// `owner`'s kind:30617 for `repo`, bound to `channel`.
    fn announcement(owner: &Keys, repo: &str, channel: uuid::Uuid, at: Timestamp) -> nostr::Event {
        EventBuilder::new(Kind::Custom(30_617), "")
            .tags([
                Tag::parse(["d", repo]).expect("d tag"),
                Tag::parse(["buzz-channel", &channel.to_string()]).expect("channel tag"),
            ])
            .custom_created_at(at)
            .sign_with_keys(owner)
            .expect("sign announcement")
    }

    /// A channel `owner` created, where `pusher` is a member.
    async fn bound_channel(
        state: &AppState,
        community: CommunityId,
        owner: &Keys,
        pusher: &Keys,
        visibility: buzz_db::channel::ChannelVisibility,
    ) -> uuid::Uuid {
        let channel = uuid::Uuid::new_v4();
        for key in [owner, pusher] {
            state
                .db
                .ensure_user(Scope::Home(community), key.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(community, channel),
                &format!("finalize-{channel}"),
                buzz_db::channel::ChannelType::Stream,
                visibility,
                None,
                owner.public_key().as_bytes(),
                None,
            )
            .await
            .expect("create channel");
        state
            .db
            .add_member(
                buzz_db::Scope::Channel(community, channel),
                pusher.public_key().as_bytes(),
                buzz_core::channel::MemberRole::Member,
                Some(owner.public_key().as_bytes()),
            )
            .await
            .expect("add pusher");
        channel
    }

    /// A push context whose workspace is exactly as hydrated: what
    /// `finalize_push` receives when `receive-pack` exited 0 without applying
    /// a command (a declined push, or a request with no commands).
    async fn unchanged_context(
        state: &AppState,
        community: CommunityId,
        host: &str,
        owner: String,
        repo: String,
        pusher: nostr::PublicKey,
        scratch: &Path,
    ) -> PushContext {
        let tenant = TenantContext::resolved(community, host);
        let (hydrated, parent_state) = hydrate_for_write(
            &state.git_store,
            &tenant,
            &owner,
            &repo,
            HydrationOptions {
                pack_cache: &state.git_pack_cache,
                scratch_dir: scratch,
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .expect("hydrate empty test repo");
        PushContext {
            pack: PackOutput {
                stdout: b"git-answer".to_vec(),
                exited_ok: true,
            },
            parent_state,
            owner,
            repo: repo.clone(),
            repo_id: repo,
            pusher,
            tenant,
            issuer_until: None,
            virtual_grant: None,
            repo_handle: hydrated,
        }
    }

    /// A push context whose workspace gained a commit on `main`.
    async fn pushed_context(
        state: &AppState,
        community: CommunityId,
        host: &str,
        owner: String,
        repo: String,
        pusher: nostr::PublicKey,
        scratch: &Path,
    ) -> PushContext {
        let mut ctx = unchanged_context(state, community, host, owner, repo, pusher, scratch).await;
        let source = scratch.join("source");
        tokio::fs::create_dir(&source)
            .await
            .expect("source directory");
        run_finalize_git(&source, &["init", "--quiet", "--initial-branch=main"]).await;
        run_finalize_git(&source, &["config", "user.email", "finalize@test"]).await;
        run_finalize_git(&source, &["config", "user.name", "finalize"]).await;
        tokio::fs::write(source.join("file.txt"), b"committed\n")
            .await
            .expect("write source file");
        run_finalize_git(&source, &["add", "file.txt"]).await;
        run_finalize_git(&source, &["commit", "--quiet", "-m", "committed"]).await;
        let remote = ctx
            .repo_handle
            .path()
            .to_str()
            .expect("hydrated path utf8")
            .to_string();
        run_finalize_git(&source, &["push", "--quiet", &remote, "main"]).await;
        ctx.pack.stdout = b"push-ok".to_vec();
        ctx
    }

    async fn repo_announcement_holds_serving_lease_until_pointer_is_seeded() {
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-announce-lease-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let (request, claim) = approved_deletion(&state, &host).await;
        let tenant = TenantContext::resolved(community, host.clone());
        let owner_keys = Keys::generate();
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let event = EventBuilder::new(Kind::Custom(30_617), "")
            .tags([Tag::parse(["d", &repo]).expect("d tag")])
            .sign_with_keys(&owner_keys)
            .expect("sign announcement");
        let gate = Arc::new(crate::handlers::side_effects::GitRepoAnnouncementGate::default());
        let hooks = crate::handlers::side_effects::GitRepoAnnouncementHooks {
            post_lease_gate: Some(Arc::clone(&gate)),
        };
        let announce_state = Arc::clone(&state);
        let announce_tenant = tenant.clone();
        let repo_id = repo.clone();
        let announce = tokio::spawn(async move {
            let announced = announce_state
                .db
                .store_git_repo_announcement(
                    announce_tenant.community(),
                    &event,
                    &repo_id,
                    None,
                    1,
                    crate::handlers::side_effects::initial_ref_state(
                        &announce_state,
                        &announce_tenant,
                        &event.pubkey,
                        &repo_id,
                    ),
                )
                .await
                .expect("store announcement");
            assert!(announced.inserted && announced.reserved);
            let result = crate::handlers::side_effects::seed_repo_announcement(
                &announce_tenant,
                &event,
                &announce_state,
                (&announced).into(),
                &hooks,
            )
            .await;
            let owner_hex = hex::encode(owner_keys.public_key().to_bytes());
            (result, owner_hex)
        });

        gate.reached.notified().await;
        state
            .db
            .deletion_store()
            .begin_quiescing(&claim.lease)
            .await
            .expect("quiesce after announcement lease");
        let error = state
            .db
            .deletion_store()
            .fence(&claim.lease)
            .await
            .expect_err("announcement serving lease must block fence");
        assert!(matches!(
            error,
            buzz_db::DbError::ServingWritesNotDrained { .. }
        ));

        gate.resume.notify_one();
        let (announce_result, owner_hex) = announce.await.expect("announcement task");
        announce_result.expect("announcement completes");
        let pointer_key = crate::api::git::manifest::pointer_key(community, &owner_hex, &repo);
        assert!(
            state
                .git_store
                .get_pointer(&pointer_key)
                .await
                .expect("read pointer")
                .is_some(),
            "announcement pointer must be durable before lease release"
        );
        assert!(state
            .db
            .deletion_store()
            .serving_writes_drained(community)
            .await
            .expect("serving lease released"));
        let generation = state
            .db
            .deletion_store()
            .fence(&claim.lease)
            .await
            .expect("fence after pointer seed");
        assert_eq!(generation, 1);
        assert_eq!(
            state
                .db
                .deletion_store()
                .get(request.id)
                .await
                .expect("fenced request")
                .stage,
            buzz_db::deletion::DeletionStage::Fenced
        );
        drop(state);
        pool.close().await;
    }

    async fn finalize_push_holds_serving_lease_through_post_cas_publication() {
        let (state, pool) = finalize_test_state().await;
        let host = format!("git-finalize-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let (request, claim) = approved_deletion(&state, &host).await;
        let scratch = TempDir::new().expect("scratch");
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let ctx = pushed_context(
            &state,
            community,
            &host,
            owner,
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let gate = Arc::new(PostCasGate::default());
        let hooks = FinalizePushHooks {
            post_cas_gate: Some(Arc::clone(&gate)),
            lose_lease_signal_after_cas: false,
        };
        let finalize_state = Arc::clone(&state);
        let finalize =
            tokio::spawn(async move { finalize_push_inner(&finalize_state, ctx, &hooks).await });

        gate.reached.notified().await;
        // The land has committed, and its notice with it.
        let notices =
            crate::api::git::manifest_event::notice_hooks::ref_states(&state, community, &repo)
                .await;
        assert_eq!(notices.len(), 1, "the notice commits with the land");
        assert!(
            crate::api::git::manifest_event::notice_hooks::tag(&notices[0], "refs/heads/main")
                .is_some(),
            "the effective notice names the pushed ref"
        );
        state
            .db
            .deletion_store()
            .begin_quiescing(&claim.lease)
            .await
            .expect("quiesce after CAS");
        let error = state
            .db
            .deletion_store()
            .fence(&claim.lease)
            .await
            .expect_err("post-CAS serving lease must block fence");
        assert!(matches!(
            error,
            buzz_db::DbError::ServingWritesNotDrained { .. }
        ));
        assert!(!state
            .db
            .deletion_store()
            .is_serving_active(community)
            .await
            .expect("quiescing rejects new serving work"));

        gate.resume.notify_one();
        let response = finalize.await.expect("finalize task");
        assert_eq!(response.status(), StatusCode::OK);
        let mut query = buzz_db::event::EventQuery::for_community(community);
        query.kinds = Some(vec![30_618]);
        query.d_tag = Some(repo);
        let events = state
            .db
            .query_events(query.scope(), &query)
            .await
            .expect("query 30618");
        assert_eq!(events.len(), 1, "kind:30618 must be durable before release");
        assert!(state
            .db
            .deletion_store()
            .serving_writes_drained(community)
            .await
            .expect("serving lease released"));
        let generation = state
            .db
            .deletion_store()
            .fence(&claim.lease)
            .await
            .expect("fence after publication");
        assert_eq!(generation, 1);
        assert_eq!(
            state
                .db
                .deletion_store()
                .get(request.id)
                .await
                .expect("fenced request")
                .stage,
            buzz_db::deletion::DeletionStage::Fenced
        );
        drop(state);
        pool.close().await;
    }

    /// A kind:30618 that cannot commit lands nothing: the push answers 503
    /// with no row change, receipt, notice or pointer, and the unchanged
    /// retry lands with exactly one notice for the refs it pushed.
    async fn finalize_push_db_failure_after_cas_is_not_success_and_releases_lease() {
        use crate::api::git::manifest_event::notice_hooks;
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-finalize-fail-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let coordinate = super::super::land::coordinate(&owner, &repo);
        let receipts = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_log WHERE community_id = $1 \
                 AND action = 'git_landed' AND object_id = $2",
            )
            .bind(community.as_uuid())
            .bind(coordinate.to_string())
            .fetch_one(&pool)
            .await
            .expect("count receipts")
        };
        let pointer = crate::api::git::manifest::pointer_key(community, &owner, &repo);
        let push = |scratch: TempDir| {
            let (state, owner, repo, host) = (
                Arc::clone(&state),
                owner.clone(),
                repo.clone(),
                host.clone(),
            );
            let pusher = pusher.public_key();
            async move {
                let ctx = pushed_context(
                    &state,
                    community,
                    &host,
                    owner,
                    repo,
                    pusher,
                    scratch.path(),
                )
                .await;
                let response =
                    finalize_push_inner(&state, ctx, &FinalizePushHooks::default()).await;
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("response body");
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };

        notice_hooks::fail(community, true);
        let (status, body) = push(TempDir::new().expect("scratch")).await;
        notice_hooks::fail(community, false);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(!body.contains("retry"), "nothing committed: {body}");
        // An error drops the guard, which releases the lease on its own task.
        let mut drained = false;
        for _ in 0..50 {
            drained = state
                .db
                .deletion_store()
                .serving_writes_drained(community)
                .await
                .expect("serving lease state");
            if drained {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(drained, "serving lease released on failure");
        assert_eq!(
            state
                .db
                .git_repo_manifest(community, &coordinate)
                .await
                .expect("row"),
            None,
            "the row is as it was"
        );
        assert_eq!(receipts().await, 0, "the receipt rolled back with it");
        assert!(
            notice_hooks::ref_states(&state, community, &repo)
                .await
                .is_empty(),
            "no notice"
        );
        assert!(
            state
                .git_store
                .get_pointer(&pointer)
                .await
                .expect("pointer")
                .is_none(),
            "the cache is untouched"
        );

        let (status, body) = push(TempDir::new().expect("scratch")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(notices.len(), 1, "one notice for the one land");
        assert!(
            notice_hooks::tag(&notices[0], "refs/heads/main").is_some(),
            "the notice names the pushed ref: {:?}",
            notices[0].tags
        );
        assert_eq!(receipts().await, 1);
        assert!(state
            .db
            .git_repo_manifest(community, &coordinate)
            .await
            .expect("row")
            .is_some());
        drop(state);
        pool.close().await;
    }

    async fn finalize_push_lease_signal_after_landed_cas_still_publishes() {
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-finalize-lease-signal-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let scratch = TempDir::new().expect("scratch");
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let ctx = pushed_context(
            &state,
            community,
            &host,
            owner.clone(),
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let hooks = FinalizePushHooks {
            post_cas_gate: None,
            lose_lease_signal_after_cas: true,
        };

        let response = finalize_push_inner(&state, ctx, &hooks).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a landed CAS must not be reported as a failed push"
        );
        let pointer = crate::api::git::manifest::pointer_key(community, &owner, &repo);
        assert!(
            state
                .git_store
                .get_pointer(&pointer)
                .await
                .expect("read pointer")
                .is_none(),
            "no cache write after the lease is lost"
        );
        let mut query = buzz_db::event::EventQuery::for_community(community);
        query.kinds = Some(vec![30_618]);
        query.d_tag = Some(repo);
        let events = state
            .db
            .query_events(query.scope(), &query)
            .await
            .expect("query 30618");
        assert_eq!(
            events.len(),
            1,
            "the landed CAS still derives its kind:30618"
        );
        assert!(state
            .db
            .deletion_store()
            .serving_writes_drained(community)
            .await
            .expect("serving lease released"));
        drop(state);
        pool.close().await;
    }

    /// git exits 0 for a push the hook declined and for a request with no
    /// commands. Neither changes a ref, so the relay must answer with git's
    /// output and publish nothing: no pointer write, and no kind:30618 naming
    /// the caller as the pusher of a state they were not allowed to push.
    async fn finalize_push_publishes_nothing_when_receive_pack_changed_no_ref() {
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-finalize-unchanged-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let scratch = TempDir::new().expect("scratch");
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let ctx = unchanged_context(
            &state,
            community,
            &host,
            owner.clone(),
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;

        let response = finalize_push_inner(&state, ctx, &FinalizePushHooks::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        assert_eq!(&body[..], b"git-answer", "git's own answer is relayed");

        let pointer = crate::api::git::manifest::pointer_key(community, &owner, &repo);
        assert!(
            state
                .git_store
                .get_pointer(&pointer)
                .await
                .expect("read pointer")
                .is_none(),
            "a push that changed no ref must not write the pointer"
        );
        let mut query = buzz_db::event::EventQuery::for_community(community);
        query.kinds = Some(vec![30_618]);
        query.d_tag = Some(repo);
        let events = state
            .db
            .query_events(query.scope(), &query)
            .await
            .expect("query 30618");
        assert!(
            events.is_empty(),
            "a push that changed no ref must not be attributed to the caller"
        );
        drop(state);
        pool.close().await;
    }

    /// `owner`'s announcement of `repo` as ingest stores it and runs its
    /// side effect: the reservation, then the pointer seed.
    async fn announce(
        state: &Arc<AppState>,
        tenant: &TenantContext,
        event: &nostr::Event,
        repo: &str,
        binding: Option<uuid::Uuid>,
    ) -> anyhow::Result<()> {
        let announced = state
            .db
            .store_git_repo_announcement(
                tenant.community(),
                event,
                repo,
                binding,
                10,
                crate::handlers::side_effects::initial_ref_state(
                    state,
                    tenant,
                    &event.pubkey,
                    repo,
                ),
            )
            .await?;
        assert!(announced.inserted && announced.reserved);
        crate::handlers::side_effects::seed_repo_announcement(
            tenant,
            event,
            state,
            (&announced).into(),
            &Default::default(),
        )
        .await
    }

    /// A relay-signed kind:30618 for `repo` from before this relay stamped
    /// notices past the latest: dated `at`, ahead of every clock here.
    async fn stale_notice(
        state: &AppState,
        community: CommunityId,
        repo: &str,
        actor: &str,
        at: u64,
    ) -> nostr::Event {
        let event = crate::api::git::manifest_event::build_ref_state_event(
            &crate::api::git::manifest_event::RefStateInputs {
                repo_id: repo,
                head: "refs/heads/main",
                refs: &BTreeMap::new(),
                actor_pubkey_hex: actor,
                published_at: Some(at),
            },
            &state.relay_keypair,
        )
        .expect("build stale kind:30618");
        state
            .db
            .insert_event(buzz_db::Scope::Home(community), &event)
            .await
            .expect("store stale kind:30618");
        event
    }

    /// The first push can land while its announcement is still seeding the
    /// pointer. The reservation's empty notice committed before the push's,
    /// so the push's stays the effective one.
    async fn a_push_during_the_announcement_seed_stays_effective() {
        use crate::api::git::manifest_event::notice_hooks;
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-announce-race-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let tenant = TenantContext::resolved(community, host.clone());
        let (owner, pusher) = (Keys::generate(), Keys::generate());
        let channel = bound_channel(
            &state,
            community,
            &owner,
            &pusher,
            buzz_db::channel::ChannelVisibility::Open,
        )
        .await;
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let event = announcement(&owner, &repo, channel, Timestamp::now());
        let (arrived, release) = notice_hooks::hold_after_seed(community);
        let announcing = {
            let (state, tenant, repo) = (Arc::clone(&state), tenant.clone(), repo.clone());
            tokio::spawn(
                async move { announce(&state, &tenant, &event, &repo, Some(channel)).await },
            )
        };
        arrived.await.expect("the announcement seeded its pointer");
        // As receive-pack does, read the committed state the push builds on.
        let coordinate = super::super::land::coordinate(&owner.public_key().to_hex(), &repo);
        super::super::land::committed_for_write(&state, &tenant, &coordinate)
            .await
            .expect("committed state");

        let scratch = TempDir::new().expect("scratch");
        let ctx = pushed_context(
            &state,
            community,
            &host,
            owner.public_key().to_hex(),
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let response = finalize_push_inner(&state, ctx, &FinalizePushHooks::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        // Anything stamped when the announcement goes on is a second later.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        release.notify_one();
        announcing
            .await
            .expect("announcement task")
            .expect("announcement completes");

        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(notices.len(), 2, "the reservation's and the push's");
        assert!(
            notice_hooks::tag(&notices[0], "refs/heads/main").is_some(),
            "the push's notice stays effective: {notices:?}"
        );
        drop(state);
        pool.close().await;
    }

    /// A notice that sorts after every land's (a faster clock before this
    /// relay stamped past the latest) is superseded by the next land.
    async fn a_land_supersedes_a_shadowing_notice() {
        use crate::api::git::manifest_event::notice_hooks;
        let (state, pool) = finalize_test_state().await;
        let host = format!("git-shadow-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let ahead = Timestamp::now().as_secs() + 1000;
        let stale = stale_notice(&state, community, &repo, &owner, ahead).await;
        let scratch = TempDir::new().expect("scratch");
        let ctx = pushed_context(
            &state,
            community,
            &host,
            owner,
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let response = finalize_push_inner(&state, ctx, &FinalizePushHooks::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_ne!(notices[0].id, stale.id, "the stale notice is superseded");
        assert!(notices[0].created_at > stale.created_at);
        assert!(
            notice_hooks::tag(&notices[0], "refs/heads/main").is_some(),
            "the effective notice names the pushed ref: {:?}",
            notices[0].tags
        );
        drop(state);
        pool.close().await;
    }

    /// A soft-deleted kind:30618 still holds its id. Stamping past only the
    /// live events would sign the next notice into a retained row's id, the
    /// insert would store nothing, and the change would commit without an
    /// effective notice. Both a land and a reservation stamp past every
    /// retained row: consecutive ones (T, T+1: a single bump still collides)
    /// and one beyond a gap (T+10).
    async fn a_retained_notice_cannot_absorb_the_next() {
        use crate::api::git::manifest_event::{
            build_ref_state_event, notice_hooks, RefStateInputs,
        };
        let (state, pool) = finalize_test_state().await;
        let host = format!("git-retained-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let tenant = TenantContext::resolved(community, host.clone());
        // A live notice just below the first stamp and, at each stamp, a
        // soft-deleted one with exactly the bytes the next change would sign
        // there.
        let plant =
            |repo: String, actor: String, refs: BTreeMap<String, String>, stamps: Vec<u64>| {
                let (state, pool) = (Arc::clone(&state), pool.clone());
                async move {
                    stale_notice(&state, community, &repo, &actor, stamps[0] - 1).await;
                    let mut retained = Vec::new();
                    for at in stamps {
                        let event = build_ref_state_event(
                            &RefStateInputs {
                                repo_id: &repo,
                                head: "refs/heads/main",
                                refs: &refs,
                                actor_pubkey_hex: &actor,
                                published_at: Some(at),
                            },
                            &state.relay_keypair,
                        )
                        .expect("build retained kind:30618");
                        state
                            .db
                            .insert_event(buzz_db::Scope::Home(community), &event)
                            .await
                            .expect("store retained kind:30618");
                        sqlx::query(
                        "UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2",
                    )
                    .bind(community.as_uuid())
                    .bind(event.id.as_bytes().as_slice())
                    .execute(&pool)
                    .await
                    .expect("soft-delete retained kind:30618");
                        retained.push(event);
                    }
                    retained
                }
            };
        let at = Timestamp::now().as_secs() + 1000;

        // A land.
        let pusher = Keys::generate();
        let (owner, repo) = governed_repo(&state, community, &pusher).await;
        let scratch = TempDir::new().expect("scratch");
        let ctx = pushed_context(
            &state,
            community,
            &host,
            owner,
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let head = run_finalize_git(&scratch.path().join("source"), &["rev-parse", "HEAD"]).await;
        let oid = String::from_utf8(head.stdout)
            .expect("oid utf8")
            .trim()
            .to_string();
        let refs = BTreeMap::from([("refs/heads/main".to_string(), oid)]);
        let retained = plant(
            repo.clone(),
            pusher.public_key().to_hex(),
            refs,
            vec![at, at + 1],
        )
        .await;
        let response = finalize_push_inner(&state, ctx, &FinalizePushHooks::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert!(
            notice_hooks::tag(&notices[0], "refs/heads/main").is_some(),
            "the land's notice is the effective one: {notices:?}"
        );
        assert_eq!(notices[0].created_at.as_secs(), at + 2);
        // The retained rows carried exactly the land's bytes but their stamps.
        let skip_stamp = |e: &nostr::Event| (e.tags.clone(), e.content.clone());
        for retained in &retained {
            assert_eq!(skip_stamp(&notices[0]), skip_stamp(retained));
        }

        // A reservation.
        let owner = Keys::generate();
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let retained = plant(
            repo.clone(),
            owner.public_key().to_hex(),
            BTreeMap::new(),
            vec![at, at + 10],
        )
        .await;
        let unbound = EventBuilder::new(Kind::Custom(30_617), "")
            .tags([Tag::parse(["d", &repo]).expect("d tag")])
            .sign_with_keys(&owner)
            .expect("sign announcement");
        announce(&state, &tenant, &unbound, &repo, None)
            .await
            .expect("the name is announced");
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(
            notice_hooks::tag(&notices[0], "p"),
            Some(owner.public_key().to_hex()),
            "the reservation's notice is the effective one: {notices:?}"
        );
        assert_eq!(notices[0].created_at.as_secs(), at + 11);
        assert_eq!(skip_stamp(&notices[0]), skip_stamp(&retained[0]));
        drop(state);
        pool.close().await;
    }

    /// An announcement whose kind:30618 cannot commit is refused whole: no
    /// name, no kind:30617, no notice, no pointer. Sent again, it lands.
    async fn a_failed_initial_notice_refuses_the_announcement() {
        use crate::api::git::manifest_event::notice_hooks;
        use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
        let (state, pool) = finalize_test_state().await;
        let host = format!(
            "git-announce-fail-{}.example",
            uuid::Uuid::new_v4().simple()
        );
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let tenant = TenantContext::resolved(community, host.clone());
        let owner = Keys::generate();
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let event = EventBuilder::new(Kind::Custom(30_617), "")
            .tags([Tag::parse(["d", &repo]).expect("d tag")])
            .sign_with_keys(&owner)
            .expect("sign announcement");
        let auth = IngestAuth::Http {
            pubkey: owner.public_key(),
            scopes: vec![buzz_auth::Scope::ReposWrite],
            auth_method: HttpAuthMethod::Nip98,
            issuer: None,
        };
        let announcements = || async {
            let mut query = buzz_db::event::EventQuery::for_community(community);
            query.kinds = Some(vec![30_617]);
            query.d_tag = Some(repo.clone());
            state
                .db
                .query_events(query.scope(), &query)
                .await
                .expect("query 30617")
                .len()
        };
        let pointer =
            crate::api::git::manifest::pointer_key(community, &owner.public_key().to_hex(), &repo);

        notice_hooks::fail(community, true);
        let refused = ingest_event(&state, &tenant, event.clone(), auth.clone()).await;
        notice_hooks::fail(community, false);
        assert!(
            matches!(refused, Err(IngestError::Internal(_))),
            "the announcement is refused: {:?}",
            refused.as_ref().map(|r| &r.message)
        );
        assert_eq!(
            state
                .db
                .repo_name_owner(Scope::Home(community), &repo)
                .await
                .expect("owner"),
            None,
            "no reservation"
        );
        assert_eq!(announcements().await, 0, "no kind:30617");
        assert!(notice_hooks::ref_states(&state, community, &repo)
            .await
            .is_empty());
        assert!(state
            .git_store
            .get_pointer(&pointer)
            .await
            .expect("pointer")
            .is_none());

        let accepted = ingest_event(&state, &tenant, event, auth)
            .await
            .expect("the same announcement lands");
        assert!(accepted.accepted, "{}", accepted.message);
        assert_eq!(
            state
                .db
                .repo_name_owner(Scope::Home(community), &repo)
                .await
                .expect("owner"),
            Some(owner.public_key().to_hex())
        );
        assert_eq!(announcements().await, 1);
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(notices.len(), 1, "one empty notice for the reservation");
        assert_eq!(
            notice_hooks::tag(&notices[0], "p"),
            Some(owner.public_key().to_hex())
        );
        assert!(state
            .git_store
            .get_pointer(&pointer)
            .await
            .expect("pointer")
            .is_some());
        drop(state);
        pool.close().await;
    }

    /// A seed that fails releases the name but leaves the reservation's
    /// empty notice. A later reservation of the name, even past a notice a
    /// faster clock dated ahead, is the effective state.
    async fn a_reservation_sorts_after_every_notice_the_name_has() {
        use crate::api::git::manifest_event::notice_hooks;
        let (state, pool) = finalize_test_state().await;
        let host = format!("git-reserve-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let tenant = TenantContext::resolved(community, host.clone());
        let (first, second) = (Keys::generate(), Keys::generate());
        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let unbound = |owner: &Keys| {
            EventBuilder::new(Kind::Custom(30_617), "")
                .tags([Tag::parse(["d", &repo]).expect("d tag")])
                .sign_with_keys(owner)
                .expect("sign announcement")
        };

        // A pointer the seed must not overwrite fails it.
        let pointer =
            crate::api::git::manifest::pointer_key(community, &first.public_key().to_hex(), &repo);
        state
            .git_store
            .put_pointer(
                &pointer,
                "0".repeat(64).as_bytes(),
                super::super::store::Precond::IfNoneMatchStar,
            )
            .await
            .expect("plant pointer");
        announce(&state, &tenant, &unbound(&first), &repo, None)
            .await
            .expect_err("the seed fails");
        assert_eq!(
            state
                .db
                .repo_name_owner(Scope::Home(community), &repo)
                .await
                .expect("owner"),
            None,
            "the failed seed released the name"
        );
        let left = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(left.len(), 1, "the reservation's notice stays");
        assert_eq!(
            notice_hooks::tag(&left[0], "p"),
            Some(first.public_key().to_hex())
        );

        let ahead = Timestamp::now().as_secs() + 1000;
        let stale = stale_notice(
            &state,
            community,
            &repo,
            &first.public_key().to_hex(),
            ahead,
        )
        .await;
        announce(&state, &tenant, &unbound(&second), &repo, None)
            .await
            .expect("the name is announced afresh");
        let notices = notice_hooks::ref_states(&state, community, &repo).await;
        assert_eq!(
            notice_hooks::tag(&notices[0], "p"),
            Some(second.public_key().to_hex()),
            "the new reservation is the effective state: {notices:?}"
        );
        assert!(notices[0].created_at > stale.created_at);
        assert!(notice_hooks::tag(&notices[0], "refs/heads/main").is_none());
        drop(state);
        pool.close().await;
    }

    /// The committed notice reaches every session allowed to read the
    /// private repository, on this relay and over Redis on another, and no
    /// session of the same member whose credential is scoped elsewhere.
    async fn a_committed_notice_reaches_only_its_readers_here_and_over_redis() {
        use crate::api::git::manifest_event::notice_hooks::{delivered, ref_states, subscribe};
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let relay = Keys::generate();
        let (origin, pool) = finalize_test_state_with(&redis_url, relay.clone()).await;
        let (receiver, receiver_pool) = finalize_test_state_with(&redis_url, relay).await;
        let host = format!("git-redis-{}.example", uuid::Uuid::new_v4().simple());
        let community = origin
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("create test community")
            .id;
        let tenant = TenantContext::resolved(community, host.clone());
        let (owner, pusher) = (Keys::generate(), Keys::generate());
        let private = buzz_db::channel::ChannelVisibility::Private;
        let channel = bound_channel(&origin, community, &owner, &pusher, private).await;
        let elsewhere = bound_channel(&origin, community, &owner, &pusher, private).await;
        let (owner_hex, repo) = reserved_repo(&origin, community, &owner, channel).await;

        let subscriber = tokio::spawn(receiver.pubsub.clone().run_subscriber());
        let fanout = {
            let receiver = Arc::clone(&receiver);
            let mut events = receiver.pubsub.subscribe_local();
            tokio::spawn(async move {
                while let Ok(event) = events.recv().await {
                    crate::handlers::event::fan_out_pubsub_event(&receiver, event).await;
                }
            })
        };
        receiver
            .pubsub
            .retain_topic(&tenant, buzz_pubsub::EventTopic::Global)
            .await;
        // As buzz-pubsub's own round trip: let PSUBSCRIBE attach.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let mut sessions = Vec::new();
        for relay in [&origin, &receiver] {
            for (scope, allowed) in [(channel, true), (elsewhere, false)] {
                let rx = subscribe(
                    relay,
                    community,
                    &pusher.public_key(),
                    Some(vec![scope]),
                    &repo,
                );
                sessions.push((rx, allowed));
            }
        }

        let scratch = TempDir::new().expect("scratch");
        let ctx = pushed_context(
            &origin,
            community,
            &host,
            owner_hex,
            repo.clone(),
            pusher.public_key(),
            scratch.path(),
        )
        .await;
        let response = finalize_push_inner(&origin, ctx, &FinalizePushHooks::default()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let notice = ref_states(&origin, community, &repo).await[0].id;
        for (index, (rx, allowed)) in sessions.iter_mut().enumerate() {
            assert_eq!(
                delivered(rx).await,
                allowed.then_some(notice),
                "session {index} (relay {}, allowed {allowed})",
                index / 2
            );
        }
        subscriber.abort();
        fanout.abort();
        drop((origin, receiver));
        pool.close().await;
        receiver_pool.close().await;
    }

    mod external_infra_minio_tests {
        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn repo_announcement_holds_serving_lease_until_pointer_is_seeded() {
            super::repo_announcement_holds_serving_lease_until_pointer_is_seeded().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn finalize_push_holds_serving_lease_through_post_cas_publication() {
            super::finalize_push_holds_serving_lease_through_post_cas_publication().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn finalize_push_db_failure_after_cas_is_not_success_and_releases_lease() {
            super::finalize_push_db_failure_after_cas_is_not_success_and_releases_lease().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn finalize_push_lease_signal_after_landed_cas_still_publishes() {
            super::finalize_push_lease_signal_after_landed_cas_still_publishes().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn finalize_push_publishes_nothing_when_receive_pack_changed_no_ref() {
            super::finalize_push_publishes_nothing_when_receive_pack_changed_no_ref().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn a_push_during_the_announcement_seed_stays_effective() {
            super::a_push_during_the_announcement_seed_stays_effective().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn a_land_supersedes_a_shadowing_notice() {
            super::a_land_supersedes_a_shadowing_notice().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn a_retained_notice_cannot_absorb_the_next() {
            super::a_retained_notice_cannot_absorb_the_next().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn a_failed_initial_notice_refuses_the_announcement() {
            super::a_failed_initial_notice_refuses_the_announcement().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres and MinIO"]
        async fn a_reservation_sorts_after_every_notice_the_name_has() {
            super::a_reservation_sorts_after_every_notice_the_name_has().await;
        }

        #[tokio::test]
        #[ignore = "requires Postgres, Redis and MinIO"]
        async fn a_committed_notice_reaches_only_its_readers_here_and_over_redis() {
            super::a_committed_notice_reaches_only_its_readers_here_and_over_redis().await;
        }
    }

    /// A gzip-encoded request body is transparently inflated before it
    /// reaches the git subprocess. Git's smart-HTTP client gzips the
    /// upload-pack/receive-pack request body past a size threshold (fires
    /// on many-ref clones); without this the subprocess sees raw gzip and
    /// dies with `fatal: protocol error: bad line length character`.
    #[tokio::test]
    async fn gzip_request_body_is_inflated() {
        use axum::http::HeaderMap;
        use std::io::Write;

        let plaintext = b"0032want cb09a769da1c01f458fa6959d4e8eded38fac8d3\n0000";
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(plaintext).unwrap();
        let gzipped = encoder.finish().unwrap();
        assert_ne!(
            gzipped, plaintext,
            "precondition: body is actually compressed"
        );

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        let decoded = decode_git_request_body(&headers, Body::from(gzipped), u64::MAX);
        let bytes = axum::body::to_bytes(decoded, usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), plaintext);
    }

    /// Without a gzip `Content-Encoding`, the body is passed through byte
    /// for byte (the common small-clone / already-inflated case).
    #[tokio::test]
    async fn identity_request_body_is_passthrough() {
        use axum::http::HeaderMap;
        let plaintext = b"0032want cb09a769da1c01f458fa6959d4e8eded38fac8d3\n0000";
        let decoded =
            decode_git_request_body(&HeaderMap::new(), Body::from(plaintext.to_vec()), u64::MAX);
        let bytes = axum::body::to_bytes(decoded, usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), plaintext);
    }

    /// A gzip bomb is cut off at the decoded-byte cap: the router's
    /// `RequestBodyLimitLayer` only bounds *compressed* bytes, so the
    /// decode seam must enforce the inflated bound itself. Highly
    /// compressible input (1 MiB of zeros → ~1 KiB gzip) must error once
    /// the decoded stream crosses the cap.
    #[tokio::test]
    async fn gzip_request_body_over_decoded_cap_errors() {
        use axum::http::HeaderMap;
        use std::io::Write;

        let plaintext = vec![0u8; 1024 * 1024]; // inflates 1 MiB from ~1 KiB wire
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plaintext).unwrap();
        let gzipped = encoder.finish().unwrap();
        assert!(
            gzipped.len() < 64 * 1024,
            "precondition: bomb is small on the wire (got {} bytes)",
            gzipped.len()
        );

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        let cap: u64 = 64 * 1024;
        let decoded = decode_git_request_body(&headers, Body::from(gzipped), cap);
        let err = axum::body::to_bytes(decoded, usize::MAX)
            .await
            .expect_err("decoded stream must error past the cap");
        assert!(
            err.to_string().contains("decoded bytes"),
            "error should name the decoded-size cap, got: {err}"
        );
    }

    /// The decoded cap does not truncate bodies at or under the limit —
    /// exactly-at-cap input passes through complete.
    #[tokio::test]
    async fn gzip_request_body_at_decoded_cap_passes() {
        use axum::http::HeaderMap;
        use std::io::Write;

        let plaintext = vec![7u8; 8 * 1024];
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&plaintext).unwrap();
        let gzipped = encoder.finish().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        let decoded =
            decode_git_request_body(&headers, Body::from(gzipped), plaintext.len() as u64);
        let bytes = axum::body::to_bytes(decoded, usize::MAX).await.unwrap();
        assert_eq!(bytes.as_ref(), plaintext);
    }

    /// Malformed gzip (valid header, corrupt deflate stream) surfaces as a
    /// stream error rather than silently yielding garbage — the stdin pump
    /// logs it and closes the subprocess's stdin early.
    #[tokio::test]
    async fn malformed_gzip_request_body_errors() {
        use axum::http::HeaderMap;

        // Valid 10-byte gzip header followed by garbage.
        let mut bogus = vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff];
        bogus.extend_from_slice(b"this is not deflate data at all");

        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        let decoded = decode_git_request_body(&headers, Body::from(bogus), u64::MAX);
        axum::body::to_bytes(decoded, usize::MAX)
            .await
            .expect_err("corrupt gzip must error the decoded stream");
    }

    fn branches_only_manifest() -> Manifest {
        let mut refs = BTreeMap::new();
        refs.insert("refs/heads/feature".to_string(), oid_sha1());
        refs.insert("refs/heads/main".to_string(), oid_sha1());
        Manifest {
            version: 1,
            head: "refs/heads/main".to_string(),
            refs,
            packs: vec!["packs/deadbeef".to_string()],
            parent: None,
            published_at: None,
        }
    }

    fn tenant(host: &str, n: u128) -> TenantContext {
        TenantContext::resolved(CommunityId::from_uuid(uuid::Uuid::from_u128(n)), host)
    }

    fn git_nip98_event_json(keys: &Keys, url: &str, method: &str) -> String {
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

    #[test]
    fn streaming_body_holds_git_permit_until_drop() {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = Arc::clone(&semaphore)
            .try_acquire_owned()
            .expect("initial permit");
        let stream = GitPermitStream {
            inner: Box::pin(futures_util::stream::pending::<
                Result<bytes::Bytes, std::io::Error>,
            >()),
            _permit: permit,
        };
        let body = Body::from_stream(stream);

        assert_eq!(semaphore.available_permits(), 0);
        drop(body);
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test]
    async fn upload_pack_stream_returns_timeout_error_at_deadline() {
        use futures_util::StreamExt;

        let mut stream = TimedByteStream::new(
            futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>(),
            Duration::from_millis(10),
        );

        let error = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("stream deadline")
            .expect("timeout item")
            .expect_err("timeout error");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn upload_pack_stream_counts_response_bytes() {
        use futures_util::StreamExt;

        let chunks = vec![
            Ok(bytes::Bytes::from_static(b"abc")),
            Ok(bytes::Bytes::from_static(b"de")),
        ];
        let mut stream =
            TimedByteStream::new(futures_util::stream::iter(chunks), Duration::from_secs(1));

        while stream.next().await.is_some() {}

        assert_eq!(stream.streamed_bytes, 5);
    }

    #[test]
    fn git_expected_urls_binds_tenant_host_endpoint_service_and_method() {
        let tenant_a = tenant("host-a.example", 1);
        let tenant_b = tenant("host-b.example", 2);

        let up_info_a = git_expected_urls(
            "wss://config-host.example",
            &tenant_a,
            "GET",
            "/git/owner/repo/info/refs?service=git-upload-pack",
        )
        .expect("recognized upload-pack info/refs");
        let up_info_b = git_expected_urls(
            "wss://config-host.example",
            &tenant_b,
            "GET",
            "/git/owner/repo/info/refs?service=git-upload-pack",
        )
        .expect("recognized upload-pack info/refs");
        let rp_info_a = git_expected_urls(
            "wss://config-host.example",
            &tenant_a,
            "GET",
            "/git/owner/repo/info/refs?service=git-receive-pack",
        )
        .expect("recognized receive-pack info/refs");

        assert_eq!(
            up_info_a.exact.as_deref(),
            Some("https://host-a.example/git/owner/repo/info/refs?service=git-upload-pack")
        );
        assert_eq!(
            up_info_a.legacy_root,
            "https://host-a.example/git/owner/repo"
        );
        assert_eq!(
            up_info_b.exact.as_deref(),
            Some("https://host-b.example/git/owner/repo/info/refs?service=git-upload-pack")
        );
        assert_eq!(
            rp_info_a.exact.as_deref(),
            Some("https://host-a.example/git/owner/repo/info/refs?service=git-receive-pack")
        );
        assert_ne!(up_info_a.exact, up_info_b.exact);
        assert_ne!(up_info_a.exact, rp_info_a.exact);

        // .git suffix is preserved verbatim in exact/legacy URLs while
        // canonical_repo strips the single alias for trace correlation.
        let dot_git = git_expected_urls(
            "wss://different-config.example",
            &tenant_a,
            "POST",
            "/git/owner/repo.git/git-upload-pack",
        )
        .expect("recognized .git upload-pack");
        assert_eq!(
            dot_git.exact.as_deref(),
            Some("https://host-a.example/git/owner/repo.git/git-upload-pack")
        );
        assert_eq!(
            dot_git.legacy_root,
            "https://host-a.example/git/owner/repo.git"
        );
        assert_eq!(
            dot_git.canonical_repo.as_deref(),
            Some("https://host-a.example/git/owner/repo")
        );
        assert_eq!(
            dot_git.service,
            Some(buzz_conformance::git_auth::GitService::UploadPack)
        );

        // Double .git.git suffix must never produce an exact Enforce URL or canonical repo.
        let double_dot_git = git_expected_urls(
            "wss://different-config.example",
            &tenant_a,
            "POST",
            "/git/owner/repo.git.git/git-upload-pack",
        )
        .expect("route parses for Off-mode fallback");
        assert!(double_dot_git.exact.is_none());
        assert!(double_dot_git.canonical_repo.is_none());

        let rp_rpc = git_expected_urls(
            "ws://different-config.example",
            &tenant_a,
            "POST",
            "/git/owner/repo/git-receive-pack",
        )
        .expect("recognized receive-pack rpc");
        assert_eq!(
            rp_rpc.exact.as_deref(),
            Some("http://host-a.example/git/owner/repo/git-receive-pack")
        );

        // Wrong HTTP method, missing/unknown service, or polluted query string
        // never produce an exact service-bound URL.
        for (method, pq) in [
            ("POST", "/git/owner/repo/info/refs?service=git-upload-pack"),
            ("GET", "/git/owner/repo/info/refs"),
            ("GET", "/git/owner/repo/info/refs?service=bogus"),
            (
                "GET",
                "/git/owner/repo/info/refs?service=git-upload-pack&service=git-receive-pack",
            ),
            (
                "GET",
                "/git/owner/repo/info/refs?service=git-upload-pack&extra=1",
            ),
            ("GET", "/git/owner/repo/git-upload-pack"),
            ("GET", "/git/owner/repo/git-receive-pack"),
        ] {
            let urls = git_expected_urls("wss://config-host.example", &tenant_a, method, pq)
                .expect("recognized route shape");
            assert!(
                urls.exact.is_none(),
                "{method} {pq} must not yield an exact service-bound URL; got {:?}",
                urls.exact
            );
        }

        // Query strings on RPC pack endpoints are unrecognized outright.
        assert!(git_expected_urls(
            "wss://config-host.example",
            &tenant_a,
            "POST",
            "/git/owner/repo/git-upload-pack?service=git-receive-pack",
        )
        .is_none());
        assert!(git_expected_urls(
            "wss://config-host.example",
            &tenant_a,
            "POST",
            "/git/owner/repo/git-receive-pack?extra=1",
        )
        .is_none());
    }

    /// GitAuth host-bind bite: a token signed for community A's repo URL must
    /// fail when the request Host resolved to community B. If `git_expected_urls`
    /// is changed back to `config.relay_url`'s host, the expected URL below
    /// becomes A's URL and this wrongly verifies.
    #[test]
    fn git_nip98_rejects_token_signed_for_wrong_community_host() {
        let keys = Keys::generate();
        let signed_for_a =
            "https://host-a.example/git/alice/repo/info/refs?service=git-upload-pack";
        let event_json = git_nip98_event_json(&keys, signed_for_a, "GET");
        let tenant_b = tenant("host-b.example", 2);
        let expected_for_b = git_expected_urls(
            "wss://host-a.example",
            &tenant_b,
            "GET",
            "/git/alice/repo/info/refs?service=git-upload-pack",
        )
        .expect("recognized info/refs path")
        .exact
        .expect("exact url");

        let err = buzz_auth::nip98::verify_nip98_event(&event_json, &expected_for_b, "GET", None)
            .expect_err("cross-host git NIP-98 token must be rejected");
        assert!(
            err.to_string().contains("URL mismatch"),
            "expected URL-mismatch rejection, got {err}"
        );
    }

    #[test]
    fn git_nip98_accepts_token_signed_for_matching_community_host() {
        let keys = Keys::generate();
        let signed_for_a = "https://host-a.example/git/alice/repo/git-upload-pack";
        let event_json = git_nip98_event_json(&keys, signed_for_a, "POST");
        let tenant_a = tenant("host-a.example", 1);
        let expected_for_a = git_expected_urls(
            "wss://different-config.example",
            &tenant_a,
            "POST",
            "/git/alice/repo/git-upload-pack",
        )
        .expect("recognized upload-pack path")
        .exact
        .expect("exact url");

        let pubkey =
            buzz_auth::nip98::verify_nip98_event(&event_json, &expected_for_a, "POST", None)
                .expect("matching-host git NIP-98 token must verify");
        assert_eq!(pubkey, keys.public_key());
    }

    #[tokio::test]
    async fn malformed_git_event_preserves_off_mode_response() {
        let expected = git_expected_urls(
            "wss://config.example",
            &tenant("relay-a.example", 1),
            "POST",
            "/git/alice/r1/git-upload-pack",
        )
        .unwrap();
        let token = base64::engine::general_purpose::STANDARD.encode("not JSON");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Nostr {token}").parse().unwrap(),
        );
        let response = verify_git_proof(&headers, "POST", &expected, false, &AccessSlot::default())
            .err()
            .expect("invalid event must be rejected");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(&body[..], b"NIP-98 auth failed");
    }

    /// Service, method, repo, and mode binding on `verify_git_proof`.
    ///
    /// - Enforce (`require_exact = true`): accepts only exact endpoint URL +
    ///   actual HTTP method; rejects legacy repo-root, cross-service replay
    ///   (`upload-pack` -> `receive-pack`), GET-to-POST replay, cross-repo
    ///   replay, and polluted queries.
    /// - Off/Shadow (`require_exact = false`): accepts exact endpoint+method
    ///   and legacy repo-root for `git-credential-nostr` compatibility,
    ///   while still rejecting a read-only `upload-pack` proof on
    ///   `receive-pack` and rejecting cross-repo replay.
    #[test]
    fn verify_git_proof_enforces_service_method_and_repo_binding() {
        let keys = Keys::generate();
        let tenant_a = tenant("relay-a.example", 1);
        let auth_headers = |url: &str, method: &str| {
            let json = git_nip98_event_json(&keys, url, method);
            let token = base64::engine::general_purpose::STANDARD.encode(json);
            let mut h = axum::http::HeaderMap::new();
            h.insert(
                header::AUTHORIZATION,
                format!("Nostr {token}").parse().unwrap(),
            );
            h
        };
        let check =
            |headers: &axum::http::HeaderMap, method: &str, pq: &str, require_exact: bool| {
                let expected =
                    git_expected_urls("wss://config.example", &tenant_a, method, pq).unwrap();
                let slot = AccessSlot::default();
                verify_git_proof(headers, method, &expected, require_exact, &slot).is_ok()
            };

        let up_info_url = "https://relay-a.example/git/alice/r1/info/refs?service=git-upload-pack";
        let rp_info_url = "https://relay-a.example/git/alice/r1/info/refs?service=git-receive-pack";
        let up_rpc_url = "https://relay-a.example/git/alice/r1/git-upload-pack";
        let rp_rpc_url = "https://relay-a.example/git/alice/r1/git-receive-pack";
        let legacy_r1_url = "https://relay-a.example/git/alice/r1";

        let up_info_hdr = auth_headers(up_info_url, "GET");
        let up_rpc_hdr = auth_headers(up_rpc_url, "POST");
        let rp_info_hdr = auth_headers(rp_info_url, "GET");
        let rp_rpc_hdr = auth_headers(rp_rpc_url, "POST");
        let legacy_r1_hdr = auth_headers(legacy_r1_url, "GET");

        for strict in [true, false] {
            for (url, verb) in [
                (format!("{up_rpc_url}/"), "POST"),
                (up_rpc_url.to_owned(), "post"),
            ] {
                assert!(!check(
                    &auth_headers(&url, verb),
                    "POST",
                    "/git/alice/r1/git-upload-pack",
                    strict
                ));
            }
        }

        // Exact endpoint+method proofs succeed in BOTH Enforce and Off.
        for require_exact in [true, false] {
            assert!(check(
                &up_info_hdr,
                "GET",
                "/git/alice/r1/info/refs?service=git-upload-pack",
                require_exact
            ));
            assert!(check(
                &up_rpc_hdr,
                "POST",
                "/git/alice/r1/git-upload-pack",
                require_exact
            ));
            assert!(check(
                &rp_info_hdr,
                "GET",
                "/git/alice/r1/info/refs?service=git-receive-pack",
                require_exact
            ));
            assert!(check(
                &rp_rpc_hdr,
                "POST",
                "/git/alice/r1/git-receive-pack",
                require_exact
            ));

            // Read-only upload-pack proofs NEVER authorize receive-pack (discovery or RPC),
            // nor replay across GET<->POST, nor authorize repo r2, in ANY mode.
            assert!(!check(
                &up_info_hdr,
                "GET",
                "/git/alice/r1/info/refs?service=git-receive-pack",
                require_exact
            ));
            assert!(!check(
                &up_info_hdr,
                "POST",
                "/git/alice/r1/git-upload-pack",
                require_exact
            ));
            assert!(!check(
                &up_info_hdr,
                "POST",
                "/git/alice/r1/git-receive-pack",
                require_exact
            ));
            assert!(!check(
                &up_rpc_hdr,
                "POST",
                "/git/alice/r1/git-receive-pack",
                require_exact
            ));
            assert!(!check(
                &up_rpc_hdr,
                "GET",
                "/git/alice/r1/info/refs?service=git-receive-pack",
                require_exact
            ));
            assert!(!check(
                &up_info_hdr,
                "GET",
                "/git/alice/r2/info/refs?service=git-upload-pack",
                require_exact
            ));
            assert!(!check(
                &up_rpc_hdr,
                "POST",
                "/git/alice/r2/git-upload-pack",
                require_exact
            ));
            // Wrong HTTP method tag on the right URL is rejected in ANY mode.
            let wrong_method_hdr = auth_headers(up_rpc_url, "GET");
            assert!(!check(
                &wrong_method_hdr,
                "POST",
                "/git/alice/r1/git-upload-pack",
                require_exact
            ));
            // Query pollution (HPP) is rejected in ANY mode for exact proofs.
            assert!(!check(
                &up_info_hdr,
                "GET",
                "/git/alice/r1/info/refs?service=git-upload-pack&service=git-receive-pack",
                require_exact
            ));
        }

        // Legacy repo-root GET proof: REJECTED in Enforce, ACCEPTED in Off/Shadow.
        for (method, pq) in [
            ("GET", "/git/alice/r1/info/refs?service=git-upload-pack"),
            ("POST", "/git/alice/r1/git-upload-pack"),
            ("GET", "/git/alice/r1/info/refs?service=git-receive-pack"),
            ("POST", "/git/alice/r1/git-receive-pack"),
        ] {
            assert!(
                !check(&legacy_r1_hdr, method, pq, true),
                "Enforce must reject legacy repo-root proof on {method} {pq}"
            );
            assert!(
                check(&legacy_r1_hdr, method, pq, false),
                "Off/Shadow must keep legacy repo-root compatibility on {method} {pq}"
            );
        }
    }

    #[test]
    fn is_git_smart_http_request_matches_only_smart_http_routes() {
        use axum::http::Method;

        assert!(is_git_smart_http_request(
            &Method::GET,
            "/git/alice/repo/info/refs"
        ));
        assert!(is_git_smart_http_request(
            &Method::HEAD,
            "/git/alice/repo.git/info/refs"
        ));
        assert!(is_git_smart_http_request(
            &Method::POST,
            "/git/alice/repo/git-upload-pack"
        ));
        assert!(is_git_smart_http_request(
            &Method::POST,
            "/git/alice/repo/git-receive-pack"
        ));

        // Non-Smart-HTTP routes and wrong methods must not match.
        assert!(!is_git_smart_http_request(
            &Method::GET,
            "/git/alice/repo/default-branch"
        ));
        assert!(!is_git_smart_http_request(
            &Method::POST,
            "/git/alice/repo/info/refs"
        ));
        assert!(!is_git_smart_http_request(
            &Method::GET,
            "/git/alice/repo/git-upload-pack"
        ));
        assert!(!is_git_smart_http_request(
            &Method::GET,
            "/git/alice/repo/git-receive-pack"
        ));
        assert!(!is_git_smart_http_request(&Method::GET, "/git/alice/repo"));
        assert!(!is_git_smart_http_request(
            &Method::GET,
            "/git//repo/info/refs"
        ));
        assert!(!is_git_smart_http_request(
            &Method::GET,
            "/git/alice//info/refs"
        ));
        assert!(!is_git_smart_http_request(&Method::GET, "/buzz/v1/me"));
    }

    /// Shared canonicalization fixture aligned with Desktop's `git_scope`
    /// provider: mixed-case host with default HTTPS port (`Relay.Example:443`)
    /// and a `.git`-suffixed repo (`widgets.git`) signs the exact `.git`
    /// request spelling on the normalized origin while emitting the lowercased,
    /// default-port-free, suffix-free canonical root in the conformance trace.
    #[test]
    fn git_expected_urls_matches_desktop_canonicalization_fixture() {
        let owner_lower = "a".repeat(64);
        let tenant_mixed = tenant("Relay.Example:443", 1);

        let info = git_expected_urls(
            "wss://config-host.example",
            &tenant_mixed,
            "GET",
            &format!("/git/{owner_lower}/widgets.git/info/refs?service=git-upload-pack"),
        )
        .expect("recognized .git info/refs");
        assert_eq!(
            info.exact.as_deref(),
            Some(
                format!(
                    "https://relay.example/git/{owner_lower}/widgets.git/info/refs?service=git-upload-pack"
                )
                .as_str()
            )
        );
        assert_eq!(
            info.canonical_repo.as_deref(),
            Some(format!("https://relay.example/git/{owner_lower}/widgets").as_str())
        );
        assert_eq!(
            info.service,
            Some(buzz_conformance::git_auth::GitService::UploadPack)
        );

        let rpc = git_expected_urls(
            "wss://config-host.example",
            &tenant_mixed,
            "POST",
            &format!("/git/{owner_lower}/widgets.git/git-upload-pack"),
        )
        .expect("recognized .git upload-pack");
        assert_eq!(
            rpc.exact.as_deref(),
            Some(
                format!("https://relay.example/git/{owner_lower}/widgets.git/git-upload-pack")
                    .as_str()
            )
        );
        assert_eq!(
            rpc.canonical_repo.as_deref(),
            Some(format!("https://relay.example/git/{owner_lower}/widgets").as_str())
        );
        assert_eq!(
            rpc.service,
            Some(buzz_conformance::git_auth::GitService::UploadPack)
        );

        // Non-default ports remain intact in both exact and canonical URLs.
        let tenant_port = tenant("Relay.Example:8443", 1);
        let custom_port = git_expected_urls(
            "wss://config-host.example",
            &tenant_port,
            "GET",
            &format!("/git/{owner_lower}/widgets.git/info/refs?service=git-upload-pack"),
        )
        .expect("recognized custom port");
        assert_eq!(
            custom_port.exact.as_deref(),
            Some(
                format!(
                    "https://relay.example:8443/git/{owner_lower}/widgets.git/info/refs?service=git-upload-pack"
                )
                .as_str()
            )
        );
        assert_eq!(
            custom_port.canonical_repo.as_deref(),
            Some(format!("https://relay.example:8443/git/{owner_lower}/widgets").as_str())
        );
    }

    /// Split a pkt-line stream into `(len_prefix, payload)` frames, validating
    /// that each 4-hex length counts itself and that `0000` is a flush.
    fn parse_pkt_lines(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 4 <= bytes.len() {
            let len_hex = std::str::from_utf8(&bytes[i..i + 4]).unwrap();
            let len = usize::from_str_radix(len_hex, 16).unwrap();
            if len == 0 {
                out.push(Vec::new()); // flush marker
                i += 4;
                continue;
            }
            assert!(len >= 4, "pkt-line length must count its own 4 bytes");
            let payload = bytes[i + 4..i + len].to_vec();
            out.push(payload);
            i += len;
        }
        assert_eq!(i, bytes.len(), "pkt-line stream must consume exactly");
        out
    }

    #[test]
    fn fast_path_eligible_branches_only() {
        assert!(fast_path_eligible(&branches_only_manifest()));
    }

    #[test]
    fn fast_path_rejects_any_tag() {
        let mut m = branches_only_manifest();
        m.refs.insert("refs/tags/v1".to_string(), oid_sha1());
        // Any tag → subprocess fallback (can't peel annotated tags from manifest).
        assert!(!fast_path_eligible(&m));
    }

    #[test]
    fn fast_path_rejects_head_not_in_refs() {
        let mut m = branches_only_manifest();
        m.head = "refs/heads/nonexistent".to_string();
        // HEAD must resolve to an advertised ref to emit symref=HEAD:<ref>.
        assert!(!fast_path_eligible(&m));
    }

    #[test]
    fn fast_path_rejects_unsafe_refname() {
        let mut m = branches_only_manifest();
        // A pkt-line-injecting refname (newline) must never reach the emit path;
        // eligibility is the safety gate → subprocess fallback re-validates.
        m.refs.insert("refs/heads/evil\nx".to_string(), oid_sha1());
        assert!(!fast_path_eligible(&m));
    }

    #[test]
    fn fast_path_rejects_malformed_oid() {
        let mut m = branches_only_manifest();
        // A non-hex / wrong-length oid must degrade to subprocess, not be emitted.
        m.refs
            .insert("refs/heads/bad".to_string(), "not-a-valid-oid".to_string());
        assert!(!fast_path_eligible(&m));
    }

    #[test]
    fn fast_path_rejects_overlong_refname() {
        let mut m = branches_only_manifest();
        // A refname past MAX_FAST_PATH_REFNAME_LEN would overflow the 4-hex
        // pkt-line length prefix; degrade to subprocess instead.
        let long = format!("refs/heads/{}", "a".repeat(MAX_FAST_PATH_REFNAME_LEN));
        m.refs.insert(long, oid_sha1());
        assert!(!fast_path_eligible(&m));
    }

    #[test]
    fn pkt_line_encodes_max_payload_without_overflow() {
        // The largest payload that still fits a 4-hex frame length emits a
        // single valid `ffff` (= 0xffff) frame — the boundary the guard
        // protects, exercised on the safe side.
        let payload = vec![b'a'; PKT_LINE_MAX_PAYLOAD];
        let mut out = Vec::new();
        pkt_line(&mut out, &payload);
        assert_eq!(&out[..4], b"ffff", "frame length prefix");
        assert_eq!(out.len(), 4 + PKT_LINE_MAX_PAYLOAD, "no truncation");
        let frames = parse_pkt_lines(&out);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].len(), PKT_LINE_MAX_PAYLOAD);
    }

    // The overlong-payload guard degrades to an empty `0004` pkt-line in every
    // build profile (no 5-hex length, stream stays parseable) and logs at
    // `error`. Non-panicking, so it's testable directly.
    #[test]
    fn pkt_line_overlong_payload_degrades_to_empty_frame() {
        let payload = vec![b'a'; PKT_LINE_MAX_PAYLOAD + 1];
        let mut out = Vec::new();
        pkt_line(&mut out, &payload);
        // Empty pkt-line, payload dropped — never a malformed 5-hex length.
        assert_eq!(out, b"0004");
    }

    #[test]
    fn git_v2_requires_one_exact_header() {
        let mut headers = axum::http::HeaderMap::new();
        assert!(!requested_git_v2(&headers));
        for value in [
            "version=1",
            "version=2:agent=client",
            "version=2, version=2",
        ] {
            headers.insert("git-protocol", value.parse().unwrap());
            assert!(!requested_git_v2(&headers));
            let command = upload_pack_command(requested_git_v2(&headers));
            assert!(!command
                .as_std()
                .get_envs()
                .any(|(key, _)| key == "GIT_PROTOCOL"));
        }
        headers.insert("git-protocol", "version=2".parse().unwrap());
        assert!(requested_git_v2(&headers));
        let command = upload_pack_command(requested_git_v2(&headers));
        assert!(command.as_std().get_envs().any(|(key, value)| {
            key == "GIT_PROTOCOL" && value == Some(std::ffi::OsStr::new("version=2"))
        }));
        assert_eq!(
            command.as_std().get_args().collect::<Vec<_>>(),
            [
                "-c",
                "uploadpack.allowFilter=true",
                "-c",
                "uploadpackfilter.allow=false",
                "-c",
                "uploadpackfilter.blob:none.allow=true",
                "-c",
                "uploadpackfilter.tree.maxDepth=0",
                "upload-pack",
            ]
        );
        headers.append("git-protocol", "version=2".parse().unwrap());
        assert!(!requested_git_v2(&headers));
    }

    #[tokio::test(start_paused = true)]
    async fn ls_refs_peek_times_out_on_a_stalled_request() {
        let stalled = futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
        let response = tokio::time::timeout(
            INFO_REFS_TIMEOUT + std::time::Duration::from_secs(1),
            peek_ls_refs(Body::from_stream(stalled)),
        )
        .await
        .expect("ls-refs peek did not enforce its deadline")
        .unwrap_err();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn ls_refs_peek_replays_fragmented_request_bytes() {
        use bytes::Bytes;

        for (command, ls_refs) in [
            (b"0014command=ls-refs\n".as_slice(), true),
            (b"0012command=fetch\n", false),
        ] {
            let (first, rest) = command.split_at(6);
            let chunks = [
                Bytes::copy_from_slice(first),
                Bytes::copy_from_slice(rest),
                Bytes::from_static(b"0000"),
            ];
            let expected = chunks.concat();
            let body = Body::from_stream(futures_util::stream::iter(
                chunks.into_iter().map(Ok::<_, std::io::Error>),
            ));
            let (body, recognized) = peek_ls_refs(body).await.unwrap();
            assert_eq!(recognized, ls_refs);
            assert_eq!(
                axum::body::to_bytes(body, expected.len()).await.unwrap(),
                expected
            );
        }
    }

    #[test]
    fn v2_advertisement_starts_with_version_and_offers_filtering() {
        let body = build_upload_pack_advertisement(&branches_only_manifest(), true);
        let frames = parse_pkt_lines(&body);
        assert_eq!(frames.first().unwrap(), b"version 2\n");
        assert!(frames.iter().any(|frame| frame == b"ls-refs=unborn\n"));
        assert!(frames
            .iter()
            .any(|frame| frame == b"fetch=shallow filter\n"));
        assert!(frames.last().unwrap().is_empty());
    }

    #[test]
    fn advertisement_framing_matches_git_oracle_shape() {
        let body = build_upload_pack_advertisement(&branches_only_manifest(), false);
        let frames = parse_pkt_lines(&body);

        // Layout: [service header, flush, HEAD line, feature, main, flush]
        assert_eq!(frames.len(), 6, "frame count");

        // 0: service header
        assert_eq!(frames[0], b"# service=git-upload-pack\n");
        // 1: flush after service header
        assert!(frames[1].is_empty());

        // 2: HEAD line — "<oid> HEAD\0<caps>\n"
        let head = &frames[2];
        let nul = head.iter().position(|&b| b == 0).expect("NUL in HEAD line");
        assert_eq!(&head[..nul], format!("{} HEAD", oid_sha1()).as_bytes());
        let caps = std::str::from_utf8(&head[nul + 1..head.len() - 1]).unwrap();
        assert_eq!(*head.last().unwrap(), b'\n');
        // symref + object-format are the load-bearing caps.
        assert!(caps.contains("symref=HEAD:refs/heads/main"));
        assert!(caps.contains("object-format=sha1"));
        assert!(caps.contains("side-band-64k"));
        assert!(!caps.split_whitespace().any(|cap| cap == "filter"));

        // 3,4: refs sorted ascending — feature before main (BTreeMap order),
        // each "<oid> <refname>\n", no NUL.
        assert_eq!(
            frames[3],
            format!("{} refs/heads/feature\n", oid_sha1()).into_bytes()
        );
        assert_eq!(
            frames[4],
            format!("{} refs/heads/main\n", oid_sha1()).into_bytes()
        );

        // 5: trailing flush
        assert!(frames[5].is_empty());
    }

    #[test]
    fn advertisement_picks_sha256_from_oid_width() {
        let mut m = branches_only_manifest();
        let oid256 = "a".repeat(64);
        m.refs.insert("refs/heads/main".to_string(), oid256.clone());
        m.refs.insert("refs/heads/feature".to_string(), oid256);
        let body = build_upload_pack_advertisement(&m, false);
        let caps = String::from_utf8_lossy(&body);
        assert!(caps.contains("object-format=sha256"));
    }
}

#[cfg(test)]
mod sec005_postgres_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    // ── Pure decision helpers ────────────────────────────────────────────

    #[test]
    fn durable_ban_denies_git_even_with_otherwise_valid_auth() {
        let restriction = buzz_db::moderation::RestrictionState {
            banned: true,
            own_banned: true,
            muted_until: None,
        };

        assert_eq!(enforce_git_ban(&restriction), Err(StatusCode::FORBIDDEN));
    }

    #[test]
    fn timeout_without_ban_does_not_revoke_git_access() {
        let restriction = buzz_db::moderation::RestrictionState {
            banned: false,
            own_banned: false,
            muted_until: Some(chrono::Utc::now()),
        };

        assert_eq!(enforce_git_ban(&restriction), Ok(()));
    }

    fn restriction(banned: bool) -> buzz_db::moderation::RestrictionState {
        buzz_db::moderation::RestrictionState {
            banned,
            own_banned: banned,
            muted_until: None,
        }
    }

    // ── Agent → owner ban cascade ────────────────────────────────────────
    //
    // Git accepts NIP-OA attestations on the signed NIP-98 token, so an agent
    // key can act for its owner (`deny_banned_git_principal`). The NIP-42 gate
    // in `handlers::auth` cascades the ban check to the proven owner for that
    // reason, and Git must agree: if only the presented key were checked, a
    // banned human would keep clone and push access through any agent key.

    #[test]
    fn banned_owner_denies_git_for_an_otherwise_clear_agent() {
        assert_eq!(
            enforce_git_ban_cascade(&restriction(false), Some(&restriction(true))),
            Err(StatusCode::FORBIDDEN),
            "an agent must inherit its proven owner's ban"
        );
    }

    #[test]
    fn banned_agent_denies_git_whatever_the_owner_state() {
        for owner in [None, Some(restriction(false)), Some(restriction(true))] {
            assert_eq!(
                enforce_git_ban_cascade(&restriction(true), owner.as_ref()),
                Err(StatusCode::FORBIDDEN),
                "a directly banned agent must be denied"
            );
        }
    }

    #[test]
    fn clear_agent_and_clear_owner_allow_git() {
        assert_eq!(
            enforce_git_ban_cascade(&restriction(false), Some(&restriction(false))),
            Ok(())
        );
    }

    #[test]
    fn clear_agent_without_attested_owner_allows_git() {
        // No NIP-OA tag on the request: nothing to inherit, so the agent's own
        // state decides. A missing owner must not read as a ban.
        assert_eq!(enforce_git_ban_cascade(&restriction(false), None), Ok(()));
    }

    fn announcement(keys: &Keys, tags: Vec<Tag>) -> nostr::Event {
        EventBuilder::new(Kind::Custom(30617), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign 30617")
    }

    // Binding *parse* semantics (first-tag fails-closed, duplicate-tag
    // ambiguity, malformed vs. absent) are unit-tested where the resolver
    // lives: `super::super::binding`. The tests below prove the *gate* wires
    // each resolver outcome to the right response — allow, generic denial
    // body, or the author remediation body — which the resolver tests
    // cannot see.

    /// Collapse an `authorize_git_read` denial to `(status, body)` so tests
    /// can assert on the exact bytes a git client would see. A blind
    /// `.is_err()` cannot distinguish the generic 404 from the remediation
    /// 404 — and that distinction IS the security property.
    async fn denial_parts<T: std::fmt::Debug>(result: Result<T, Response>) -> (StatusCode, String) {
        let response = result.expect_err("expected a denial");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read denial body");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("utf-8 body"),
        )
    }

    const GENERIC_DENIAL: &str = "repository not found";

    // ── authorize_git_read matrix (requires Postgres) ────────────────────

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

    async fn setup_db() -> buzz_db::Db {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_string());
        let pool = sqlx::PgPool::connect(&url).await.expect("connect test DB");
        buzz_db::Db::from_pool(pool)
    }

    /// How the fixture's kind:30617 binds (or fails to bind) a channel.
    enum Binding {
        /// `buzz-channel` tag carrying the fixture channel's UUID.
        Channel,
        /// No `buzz-channel` tag at all.
        Missing,
        /// `buzz-channel` tag whose value is not a UUID.
        Malformed,
        /// `buzz-channel` tag carrying a well-formed UUID that names no
        /// channel. The resolver reports `Bound`; the membership lookup
        /// (whose SQL joins `channels … deleted_at IS NULL`) then returns
        /// no role — the deliberate phase-1 posture for dead bindings.
        UnknownChannel,
    }

    struct RepoFixture {
        db: buzz_db::Db,
        community: buzz_core::CommunityId,
        channel: uuid::Uuid,
        owner_keys: Keys,
        owner_hex: String,
        member_keys: Keys,
        repo: String,
    }

    /// Community + channel + one plain member + a kind:30617 announcement.
    /// The repo owner is a *different* key that is not a channel member —
    /// deliberately, to pin "no repo-owner bypass".
    async fn setup_repo(binding: Binding) -> RepoFixture {
        let db = setup_db().await;
        let host = format!("sec005-{}.example", uuid::Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("community")
            .id;

        let owner_keys = Keys::generate();
        let member_keys = Keys::generate();
        let creator = Keys::generate(); // channel creator, distinct from repo owner
        let creator_pk = creator.public_key().to_bytes().to_vec();
        let member_pk = member_keys.public_key().to_bytes().to_vec();
        db.ensure_user(Scope::Home(community), &creator_pk)
            .await
            .expect("user");
        db.ensure_user(Scope::Home(community), &member_pk)
            .await
            .expect("user");

        let channel = uuid::Uuid::new_v4();
        db.create_channel_with_id(
            buzz_db::Scope::Channel(community, channel),
            &format!("ch-{}", channel.simple()),
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &creator_pk,
            None,
        )
        .await
        .expect("channel");
        db.add_member(
            buzz_db::Scope::Channel(community, channel),
            &member_pk,
            buzz_core::channel::MemberRole::Member,
            Some(&creator_pk),
        )
        .await
        .expect("member");

        let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        let mut tags = vec![Tag::parse(["d", &repo]).unwrap()];
        match binding {
            Binding::Channel => {
                tags.push(Tag::parse(["buzz-channel", &channel.to_string()]).unwrap());
            }
            Binding::Missing => {}
            Binding::Malformed => {
                tags.push(Tag::parse(["buzz-channel", "not-a-uuid"]).unwrap());
            }
            Binding::UnknownChannel => {
                tags.push(Tag::parse(["buzz-channel", &uuid::Uuid::new_v4().to_string()]).unwrap());
            }
        }
        let event = announcement(&owner_keys, tags);
        db.insert_event(buzz_db::Scope::Home(community), &event)
            .await
            .expect("30617");
        let owner_hex = owner_keys.public_key().to_hex();
        db.reserve_repo_name(Scope::Home(community), &repo, &owner_hex)
            .await
            .expect("reserve");
        RepoFixture {
            db,
            community,
            channel,
            owner_keys,
            owner_hex,
            member_keys,
            repo,
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_allows_current_member_denies_removed_and_owner_bypass() {
        let f = setup_repo(Binding::Channel).await;

        // Current member: allowed.
        let member = f.member_keys.public_key();
        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_ok(),
            "current member must be allowed to read"
        );

        // Never-a-member caller: denied.
        let stranger = Keys::generate().public_key();
        assert!(
            authorize_git_read(&f.db, f.community, &stranger, &f.owner_hex, &f.repo, true,)
                .await
                .is_err(),
            "non-member must be denied"
        );

        // Member removed → denied. THE finding-005 exploit shape.
        let member_pk = member.to_bytes().to_vec();
        f.db.remove_member(
            buzz_db::Scope::Channel(f.community, f.channel),
            &member_pk,
            &member_pk,
        )
        .await
        .expect("self-remove");
        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_err(),
            "removed member must be denied"
        );

        // No repo-owner bypass: the announcement author is not a channel
        // member and must be denied too.
        let owner = f.owner_keys.public_key();
        assert!(
            authorize_git_read(&f.db, f.community, &owner, &f.owner_hex, &f.repo, true,)
                .await
                .is_err(),
            "repo owner outside the channel must be denied (no owner bypass)"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_denies_missing_or_malformed_binding_and_absent_repo() {
        // Missing buzz-channel tag → deny even for a channel member, with
        // the generic body: the remediation carve-out is author-only.
        let f = setup_repo(Binding::Missing).await;
        let member = f.member_keys.public_key();
        let (status, body) = denial_parts(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true).await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body, GENERIC_DENIAL,
            "unbound repo read by a NON-author must get the generic body — \
             remediation for anyone but the announcement author leaks repo existence"
        );

        // Malformed buzz-channel tag → deny with the generic body EVEN FOR
        // THE AUTHOR. This is the assertion that pins the carve-out to
        // NotBound: if it ever fires on Broken, this fails on bytes, not
        // on Ok/Err (which cannot see the difference).
        let g = setup_repo(Binding::Malformed).await;
        let g_owner = g.owner_keys.public_key();
        let (status, body) = denial_parts(
            authorize_git_read(&g.db, g.community, &g_owner, &g.owner_hex, &g.repo, true).await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body, GENERIC_DENIAL,
            "broken binding must stay generic even for the author (ambiguity fails closed)"
        );

        // Well-formed UUID naming a nonexistent channel → resolver says
        // Bound, membership lookup finds nothing → generic denial for
        // everyone, author included. The dead-channel case must be
        // indistinguishable from non-membership (phase-1 posture; ingest
        // validation closes the front door in phase 2).
        let u = setup_repo(Binding::UnknownChannel).await;
        let u_owner = u.owner_keys.public_key();
        let (status, body) = denial_parts(
            authorize_git_read(&u.db, u.community, &u_owner, &u.owner_hex, &u.repo, true).await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body, GENERIC_DENIAL,
            "binding to a nonexistent channel must deny generically, even for the author"
        );

        // Nonexistent announcement → deny.
        let (status, body) = denial_parts(
            authorize_git_read(
                &f.db,
                f.community,
                &member,
                &f.owner_hex,
                "no-such-repo",
                true,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body, GENERIC_DENIAL,
            "nonexistent repo must deny generically"
        );

        // Owner-mismatch: URL owner differs from announcement author → deny.
        let impostor_hex = Keys::generate().public_key().to_hex();
        assert!(
            authorize_git_read(&f.db, f.community, &member, &impostor_hex, &f.repo, true,)
                .await
                .is_err(),
            "URL owner that never announced this repo must deny"
        );

        // Invalid owner hex in URL → deny (never panics).
        assert!(
            authorize_git_read(&f.db, f.community, &member, "zz-not-hex", &f.repo, true,)
                .await
                .is_err(),
            "malformed owner hex must deny"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_gives_author_of_unbound_repo_remediation_body() {
        // Issue #3527: the author of a never-bound announcement is the one
        // identity that can fix it (30617 is keyed by (author, d)) and the
        // one identity remediation cannot leak anything to. Status must stay
        // 404 — identical to every other denial — with the bind command in
        // the body.
        let f = setup_repo(Binding::Missing).await;
        let author = f.owner_keys.public_key();

        let response = authorize_git_read(&f.db, f.community, &author, &f.owner_hex, &f.repo, true)
            .await
            .expect_err("unbound repo must still deny its author");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // Guard against a future "tidy" into Json(...) or a custom
        // IntoResponse: git prints `remote:` lines only for text/plain
        // bodies — any other content-type makes the remediation silently
        // invisible in the user's terminal with no failing assertion.
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/plain; charset=utf-8"),
            "remediation body must stay text/plain or git clients will swallow it"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read remediation body");
        let body = String::from_utf8(bytes.to_vec()).expect("utf-8 body");
        assert!(
            body.starts_with(&format!("run: buzz repos bind --id {}", f.repo)),
            "remediation must lead with the actionable command (got {body:?})"
        );
        assert_ne!(body, GENERIC_DENIAL);

        // Same repo, same state, different caller: a member of some channel
        // who is not the author still gets the generic body.
        let member = f.member_keys.public_key();
        let (_, body) = denial_parts(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true).await,
        )
        .await;
        assert_eq!(body, GENERIC_DENIAL, "remediation is author-only");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_follows_current_announcement_not_stale_registry() {
        // Max's registry/pointer concern: a soft-deleted 30617 can leave the
        // `git_repo_names` reservation and the manifest pointer alive. Reads
        // must follow the current authoritative announcement — once it's
        // deleted, the gate denies even a current channel member.
        let f = setup_repo(Binding::Channel).await;

        let member = f.member_keys.public_key();
        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_ok(),
            "precondition: member allowed while announcement is live"
        );

        let owner_pk = f.owner_keys.public_key().to_bytes().to_vec();
        // Tombstone timestamped after the announcement, per NIP-09's
        // at-or-before scoping in `soft_delete_by_coordinate`.
        let deleted =
            f.db.soft_delete_by_coordinate(
                buzz_db::Scope::Community(f.community),
                30617,
                &owner_pk,
                &f.repo,
                chrono::Utc::now().timestamp() + 60,
            )
            .await
            .expect("soft delete 30617");
        assert!(deleted, "precondition: a live announcement row was deleted");

        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_err(),
            "deleted announcement must deny reads even for channel members"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_follows_the_pin_not_a_reannouncement() {
        // The first touch pins the announced channel. Re-announcing the repo
        // into a channel its author picks must then move no access: the
        // pinned channel's members keep reading, the new channel's do not.
        let f = setup_repo(Binding::Channel).await;
        let member = f.member_keys.public_key();
        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_ok(),
            "precondition: the pinned channel's member reads"
        );

        let outsider = Keys::generate();
        let outsider_pk = outsider.public_key().to_bytes().to_vec();
        f.db.ensure_user(Scope::Home(f.community), &outsider_pk)
            .await
            .expect("user");
        let elsewhere = uuid::Uuid::new_v4();
        f.db.create_channel_with_id(
            buzz_db::Scope::Channel(f.community, elsewhere),
            &format!("ch-{}", elsewhere.simple()),
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            &outsider_pk,
            None,
        )
        .await
        .expect("channel");
        reannounce(&f, elsewhere, 5).await;

        assert!(
            authorize_git_read(
                &f.db,
                f.community,
                &outsider.public_key(),
                &f.owner_hex,
                &f.repo,
                true,
            )
            .await
            .is_err(),
            "a re-announcement must not hand the repo to another channel"
        );
        assert!(
            authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true,)
                .await
                .is_ok(),
            "a re-announcement must not lock the pinned channel out"
        );
    }

    /// Re-announce the fixture repo, `later` seconds from now, bound to
    /// `channel`.
    async fn reannounce(f: &RepoFixture, channel: uuid::Uuid, later: u64) {
        let event = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", &f.repo]).unwrap(),
                Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
            ])
            .custom_created_at(nostr::Timestamp::from(
                nostr::Timestamp::now().as_secs() + later,
            ))
            .sign_with_keys(&f.owner_keys)
            .unwrap();
        f.db.insert_event(buzz_db::Scope::Home(f.community), &event)
            .await
            .expect("re-announce");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_pins_the_first_valid_tag() {
        // A missing or malformed first tag pins nothing and denies; the
        // first announcement that names a channel pins it, and the next
        // one moves nothing.
        for binding in [Binding::Missing, Binding::Malformed] {
            let f = setup_repo(binding).await;
            let member = f.member_keys.public_key();
            let read =
                || authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true);
            assert!(read().await.is_err(), "nothing pinned, nothing read");
            reannounce(&f, f.channel, 5).await;
            assert!(read().await.is_ok(), "the first valid tag pins");
            reannounce(&f, uuid::Uuid::new_v4(), 10).await;
            assert!(read().await.is_ok(), "the pin outlives a later tag");
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn read_gate_pin_survives_delete_and_reannounce() {
        let f = setup_repo(Binding::Channel).await;
        let member = f.member_keys.public_key();
        let read = || authorize_git_read(&f.db, f.community, &member, &f.owner_hex, &f.repo, true);
        assert!(
            read().await.is_ok(),
            "precondition: pinned by the first read"
        );
        let owner_pk = f.owner_keys.public_key().to_bytes().to_vec();
        assert!(f
            .db
            .soft_delete_by_coordinate(
                buzz_db::Scope::Community(f.community),
                30617,
                &owner_pk,
                &f.repo,
                chrono::Utc::now().timestamp() + 60,
            )
            .await
            .expect("soft delete 30617"));
        assert!(
            read().await.is_err(),
            "with no live announcement the repo is hidden from everyone"
        );
        reannounce(&f, uuid::Uuid::new_v4(), 120).await;
        assert!(
            read().await.is_ok(),
            "a delete and re-announce moves no pin"
        );
    }

    // ── Ban gate wiring (requires Postgres) ──────────────────────────────
    //
    // The pure tests above fix the decision table; these prove the gate is
    // actually wired to the durable store — that it reads the real ban row,
    // resolves the NIP-OA owner from a live attestation, and fails closed when
    // the store is unreachable. `deny_banned_git_principal` runs inside the
    // `GitAuth` extractor, which every Git route (`info/refs`, `git-upload-pack`,
    // `git-receive-pack`) goes through, so advertise, fetch and push all
    // inherit these outcomes.

    /// Community + a ban actor, without the channel/repo fixture the read-gate
    /// tests need — the ban gate runs before any repo is resolved.
    async fn setup_ban_community() -> (buzz_db::Db, buzz_core::CommunityId, Vec<u8>) {
        let db = setup_db().await;
        let host = format!("ban-git-{}.example", uuid::Uuid::new_v4().simple());
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("community")
            .id;
        let actor = Keys::generate().public_key().to_bytes().to_vec();
        db.ensure_user(Scope::Home(community), &actor)
            .await
            .expect("actor");
        (db, community, actor)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ban_gate_denies_banned_member_and_allows_clear_member() {
        let (db, community, actor) = setup_ban_community().await;
        let member = Keys::generate();
        let member_pk = member.public_key().to_bytes().to_vec();
        db.ensure_user(Scope::Home(community), &member_pk)
            .await
            .expect("member");

        assert!(
            deny_banned_git_principal(&db, community, &member.public_key(), None, None)
                .await
                .is_ok(),
            "precondition: an unbanned member passes the git ban gate"
        );

        db.ban_community_member(
            Scope::Home(community),
            &member_pk,
            &actor,
            Some("test"),
            None,
        )
        .await
        .expect("ban");

        let (status, body) = denial_parts(
            deny_banned_git_principal(&db, community, &member.public_key(), None, None).await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body, "blocked: banned from this community");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ban_gate_cascades_to_a_banned_nip_oa_owner() {
        let (db, community, actor) = setup_ban_community().await;
        let owner = Keys::generate();
        let agent = Keys::generate();
        let owner_pk = owner.public_key().to_bytes().to_vec();
        let agent_pk = agent.public_key().to_bytes().to_vec();
        db.ensure_user(Scope::Home(community), &owner_pk)
            .await
            .expect("owner");
        db.ensure_user(Scope::Home(community), &agent_pk)
            .await
            .expect("agent");

        // The gate takes the owner the door proved (see `git_owner`).
        let proved = Some(owner.public_key());

        assert!(
            deny_banned_git_principal(&db, community, &agent.public_key(), proved, None,)
                .await
                .is_ok(),
            "precondition: neither agent nor owner is banned"
        );

        // Ban the human only. The agent's own row stays clear.
        db.ban_community_member(
            Scope::Home(community),
            &owner_pk,
            &actor,
            Some("test"),
            None,
        )
        .await
        .expect("ban owner");

        let (status, _) = denial_parts(
            deny_banned_git_principal(&db, community, &agent.public_key(), proved, None).await,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "banning the owner must revoke its agent's git access"
        );

        // A request from the same agent key that proves no owner is
        // unaffected: the cascade follows a proved owner only.
        assert!(
            deny_banned_git_principal(&db, community, &agent.public_key(), None, None)
                .await
                .is_ok(),
            "without an attestation there is no owner to inherit from"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn ban_gate_fails_closed_with_503_when_the_store_is_unreachable() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_string());
        let pool = sqlx::PgPool::connect(&url).await.expect("connect test DB");
        let db = buzz_db::Db::from_pool(pool.clone());

        // Closing the pool is the cheapest faithful stand-in for the
        // restriction store being unavailable mid-request.
        pool.close().await;

        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        let (status, body) = denial_parts(
            deny_banned_git_principal(&db, community, &Keys::generate().public_key(), None, None)
                .await,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "a store outage must deny as retryable, never allow and never claim a 403"
        );
        assert_eq!(body, "authorization unavailable");
    }
}

// ── R4 Off-mode precedence regression tests ───────────────────────────────
//
// Proves that in Off mode, missing/malformed Authorization headers are rejected
// with 401 + WWW-Authenticate BEFORE any tenant lookup.  [FI-INV-15]
//
// The `parse_git_auth_header` helper is the single source of this behavior;
// these tests cover all four cases Thufir specified.
//
// Mutation evidence for all tests: replacing the Off-mode early-exit
// (`if matches!(mode, NipFiMode::Off) { parse_git_auth_header(...)?; }`)
// with a no-op causes the request to proceed to `bind_community()`.  On an
// unmapped host that returns 404 `repository not found` — the test's
// status assertion fires (404 ≠ 401).  On a mapped host the parse
// runs inside the NIP-FI closure, but at that point the `admit_nip_fi_http`
// wrapper (Off mode) propagates the legacy response — so the status still
// matches.  Only the unmapped-host cases truly distinguish the regression.
// Both cases are included so the full invariant (credential-before-DB) is
// visible in the test record.
#[cfg(test)]
mod off_mode_precedence_tests {
    use super::*;
    use axum::http::HeaderMap;

    fn make_headers(auth: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(a) = auth {
            h.insert(
                header::AUTHORIZATION,
                a.parse().expect("valid header value"),
            );
        }
        h
    }

    // ── Case A: missing Authorization header ─────────────────────────────

    /// Off mode, no Authorization header → 401 + WWW-Authenticate challenge.
    ///
    /// Scope: this test exercises `parse_git_auth_header` directly, not the
    /// full `GitAuth::from_request_parts` path.  It proves the parser
    /// rejects a missing header with the correct status and challenge.
    ///
    /// Falsifying mutation: return `Ok(())` from `parse_git_auth_header`
    /// when no Authorization header is present → `unwrap_err()` panics.
    #[test]
    fn off_mode_missing_auth_header_returns_401_with_challenge() {
        let headers = make_headers(None);
        let err = parse_git_auth_header(&headers, "GET").unwrap_err();
        assert_eq!(
            err.status(),
            StatusCode::UNAUTHORIZED,
            "Off mode: missing Authorization must yield 401, not a tenant-lookup result"
        );
        let challenge = err
            .headers()
            .get("WWW-Authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            challenge.contains("Nostr realm=\"buzz\""),
            "Off mode: missing Authorization must include WWW-Authenticate: Nostr challenge; got {challenge:?}"
        );
    }

    // ── Case B: wrong scheme (not "Nostr ") ──────────────────────────────

    /// Off mode, wrong Authorization scheme → 401 + challenge.
    ///
    /// Scope: parser-only test (calls `parse_git_auth_header` directly).
    /// Falsifying mutations: return `Ok(())` for non-Nostr schemes, or
    /// emit 403 instead of 401 — status assertion fires; or omit the
    /// WWW-Authenticate header — challenge assertion fires.
    #[test]
    fn off_mode_wrong_scheme_returns_401_with_challenge() {
        let headers = make_headers(Some("Bearer sometoken"));
        let err = parse_git_auth_header(&headers, "GET").unwrap_err();
        assert_eq!(
            err.status(),
            StatusCode::UNAUTHORIZED,
            "Off mode: wrong auth scheme must yield 401"
        );
        let challenge = err
            .headers()
            .get("WWW-Authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            challenge.contains("Nostr realm=\"buzz\""),
            "Off mode: wrong scheme must include Nostr challenge"
        );
    }

    // ── Case C: invalid base64 ────────────────────────────────────────────

    /// Off mode, Authorization: Nostr <invalid-base64> → 401.
    ///
    /// Scope: parser-only test. Falsifying mutation: accept invalid
    /// base64 and return `Ok(())` → `unwrap_err()` panics.
    #[test]
    fn off_mode_invalid_base64_returns_401() {
        let headers = make_headers(Some("Nostr !!!not-base64!!!"));
        let err = parse_git_auth_header(&headers, "GET").unwrap_err();
        assert_eq!(
            err.status(),
            StatusCode::UNAUTHORIZED,
            "Off mode: invalid base64 must yield 401"
        );
    }

    // ── Case D: valid base64 but invalid UTF-8 bytes ─────────────────────

    /// Off mode, Authorization: Nostr <valid-base64-but-not-utf8> → 401.
    ///
    /// Scope: parser-only test. Falsifying mutation: skip UTF-8 check,
    /// return `Ok(())` → `unwrap_err()` panics.
    #[test]
    fn off_mode_invalid_utf8_returns_401() {
        // 0xC3 0x28 is invalid UTF-8.
        let bad_utf8 = base64::engine::general_purpose::STANDARD.encode([0xC3u8, 0x28]);
        let headers = make_headers(Some(&format!("Nostr {bad_utf8}")));
        let err = parse_git_auth_header(&headers, "GET").unwrap_err();
        assert_eq!(
            err.status(),
            StatusCode::UNAUTHORIZED,
            "Off mode: non-UTF-8 base64 payload must yield 401"
        );
    }

    // ── Positive control ──────────────────────────────────────────────────

    /// Valid Nostr base64 JSON payload passes syntax validation.
    ///
    /// Scope: parser-only test. A structurally correct credential passes
    /// `parse_git_auth_header`, allowing the request to proceed to tenant
    /// lookup in the full path.
    ///
    /// Falsifying mutation: always return `Err(...)` from
    /// `parse_git_auth_header` → `is_ok()` fails and the assertion fires.
    /// Without this positive control, an always-denying parser could pass
    /// all four negative cases above while also breaking valid requests.
    #[test]
    fn off_mode_valid_nostr_token_passes_syntax_check() {
        use nostr::{EventBuilder, Keys, Kind, Tag};

        let keys = Keys::generate();
        let tags = vec![
            Tag::parse(["u", "http://example.local/git/abc/def"]).unwrap(),
            Tag::parse(["method", "GET"]).unwrap(),
        ];
        let event = EventBuilder::new(Kind::Custom(27235), "")
            .tags(tags)
            .sign_with_keys(&keys)
            .unwrap();
        let token = format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
        );
        let headers = make_headers(Some(&token));
        assert!(
            parse_git_auth_header(&headers, "GET").is_ok(),
            "Off mode: a valid Nostr token must pass syntax validation"
        );
    }

    // ── Router-level Off-precedence tests (require Postgres) ─────────────
    //
    // These tests go through `git_router` → `GitAuth::from_request_parts`
    // and prove that the Off-mode early-exit at transport.rs:100-102 fires
    // BEFORE `bind_community()`.
    //
    // Key falsifiability: the unmapped-host cases assert 401.  Deleting lines
    // 100-102 causes `bind_community()` to run for the unmapped host and
    // return 404 — the status assertions fire.  Parser-only unit tests above
    // cannot prove this ordering because they never call `from_request_parts`.
    #[cfg(test)]
    mod postgres_tests {
        use super::*;
        use axum::body::to_bytes;
        use tower::ServiceExt;

        const UNMAPPED_HOST: &str = "off-prec-unmapped.git.test.invalid";
        // Valid 64-hex owner (all zeros except last digit = 1) so validate_repo_id
        // passes owner validation in the handler body.  The NIP-FI gate fires in
        // GitAuth::from_request_parts BEFORE validate_repo_id in Enforce mode;
        // the valid owner ensures tests that probe post-auth behavior see the
        // correct downstream path.
        const OWNER_HEX: &str = "0000000000000000000000000000000000000000000000000000000000000001";
        const GIT_PATH: &str = concat!(
            "/git/0000000000000000000000000000000000000000000000000000000000000001",
            "/myrepo/info/refs?service=git-upload-pack"
        );

        async fn off_mode_state() -> Option<Arc<AppState>> {
            let mut config = crate::config::Config::for_test();
            config.nip_fi.mode = buzz_auth::NipFiMode::Off;
            config.require_auth_token = false;
            config.require_relay_membership = false;
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1

            let pool = sqlx::PgPool::connect(&config.database_url).await.ok()?;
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
            let (state, _) = AppState::new(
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

        /// A NIP-98-authenticated Git request whose restriction lookup fails
        /// answers 503, not the 403 a real ban or non-member gets. Enforce sends
        /// the canonical NIP-FI `authorization unavailable` bytes; Off keeps the
        /// legacy text. Mutations: treat every membership-step error as 403, or
        /// skip the Enforce mapping → RED.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn failed_restriction_lookup_is_503_not_403() {
            use base64::Engine as _;
            struct AdmitAnyAssertion(nostr::PublicKey);
            impl buzz_auth::VerifyAssertion for AdmitAnyAssertion {
                fn verify_assertion(
                    &self,
                    _token: &str,
                    _community: &buzz_auth::CommunityBinding,
                ) -> Result<buzz_auth::VerifiedAssertion, buzz_auth::VerifierError>
                {
                    Ok(buzz_auth::VerifiedAssertion::new_for_test(self.0))
                }
            }
            for mode in [buzz_auth::NipFiMode::Off, buzz_auth::NipFiMode::Enforce] {
                let Some(mut state) = off_mode_state().await else {
                    panic!("local Postgres not reachable");
                };
                let host = format!("git-ban-lookup-{}.test", uuid::Uuid::new_v4().simple());
                state
                    .db
                    .ensure_configured_community(Scope::Fleet, &host)
                    .await
                    .expect("ensure community");
                let (db, admin, schema) =
                    crate::test_support::restriction_lookup_failing_db().await;
                let keys = nostr::Keys::generate();
                {
                    let s = Arc::get_mut(&mut state).expect("fixture state is uniquely owned");
                    s.db = db;
                    Arc::make_mut(&mut s.config).nip_fi.mode = mode;
                    Arc::make_mut(&mut s.config).nip_fi.communities =
                        crate::nip_fi_core::test_support::any_host(
                            "https://git-ban-lookup.relay.invalid",
                        );
                    s.nip_fi_verifier = Some(Arc::new(AdmitAnyAssertion(keys.public_key())));
                }
                let scheme = if state.config.relay_url.starts_with("wss://") {
                    "https"
                } else {
                    "http"
                };
                let signed_url = format!("{scheme}://{host}{GIT_PATH}");
                let event_json = serde_json::to_string(
                    &nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
                        .tags([
                            nostr::Tag::parse(["u", signed_url.as_str()]).expect("u tag"),
                            nostr::Tag::parse(["method", "GET"]).expect("method tag"),
                        ])
                        .sign_with_keys(&keys)
                        .expect("sign NIP-98 event"),
                )
                .expect("serialize");
                let auth = format!(
                    "Nostr {}",
                    base64::engine::general_purpose::STANDARD.encode(event_json)
                );
                let req = axum::http::Request::builder()
                    .method("GET")
                    .uri(GIT_PATH)
                    .header("host", &host)
                    .header("authorization", &auth)
                    .header(buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer any.valid.token")
                    .body(axum::body::Body::empty())
                    .expect("build request");
                let resp = git_router(Arc::clone(&state))
                    .layer(axum::middleware::from_fn_with_state(
                        Arc::clone(&state),
                        crate::access::http_access_log,
                    ))
                    .oneshot(req)
                    .await
                    .expect("router oneshot");
                let status = resp.status();
                let content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let body = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                let expected: &[u8] = match mode {
                    buzz_auth::NipFiMode::Off => b"authorization unavailable",
                    _ => b"authorization unavailable\n",
                };
                assert_eq!(
                    status,
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "{mode:?}: {body:?}"
                );
                assert_eq!(
                    content_type.as_deref(),
                    Some("text/plain; charset=utf-8"),
                    "{mode:?}"
                );
                assert_eq!(body.as_ref(), expected, "{mode:?}");
                let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
                    .execute(&admin)
                    .await;
            }
        }

        /// Through the production router: git's credential-less first request
        /// in Enforce mode is one INFO `challenged` line, a malformed proof
        /// beside a valid assertion is one WARN `failed` line carrying the
        /// remapped 403, and the same proof in Off mode carries its legacy 401.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres"]
        async fn git_access_lines_carry_level_outcome_and_status_sent() {
            struct AdmitAnyAssertion;
            impl buzz_auth::VerifyAssertion for AdmitAnyAssertion {
                fn verify_assertion(
                    &self,
                    _token: &str,
                    _community: &buzz_auth::CommunityBinding,
                ) -> Result<buzz_auth::VerifiedAssertion, buzz_auth::VerifierError>
                {
                    Ok(buzz_auth::VerifiedAssertion::new_for_test(
                        nostr::Keys::generate().public_key(),
                    ))
                }
            }
            /// Mode, request headers, then the expected status, outcome and level.
            type Case = (
                buzz_auth::NipFiMode,
                &'static [(&'static str, &'static str)],
                u16,
                &'static str,
                &'static str,
            );
            let cases: [Case; 3] = [
                (
                    buzz_auth::NipFiMode::Enforce,
                    &[],
                    401,
                    "challenged",
                    "INFO",
                ),
                (
                    buzz_auth::NipFiMode::Enforce,
                    &[
                        ("authorization", "Nostr !!!bad!!!"),
                        (buzz_auth::CLIENT_ATTACHED_HEADER, "Bearer any.valid.token"),
                    ],
                    403,
                    "failed",
                    "WARN",
                ),
                (
                    buzz_auth::NipFiMode::Off,
                    &[("authorization", "Nostr !!!bad!!!")],
                    401,
                    "failed",
                    "WARN",
                ),
            ];
            for (mode, headers, status, outcome, level) in cases {
                let mut state = off_mode_state().await.expect("local Postgres");
                let host = format!("git-access-{}.test", uuid::Uuid::new_v4().simple());
                state
                    .db
                    .ensure_configured_community(Scope::Fleet, &host)
                    .await
                    .expect("ensure community");
                {
                    let s = Arc::get_mut(&mut state).expect("fixture state is uniquely owned");
                    Arc::make_mut(&mut s.config).nip_fi.mode = mode;
                    Arc::make_mut(&mut s.config).nip_fi.communities =
                        crate::nip_fi_core::test_support::any_host(
                            "https://git-access.relay.invalid",
                        );
                    s.nip_fi_verifier = Some(Arc::new(AdmitAnyAssertion));
                }
                let mut req = axum::http::Request::builder()
                    .method("GET")
                    .uri(GIT_PATH)
                    .header("host", &host);
                for (name, value) in headers {
                    req = req.header(*name, *value);
                }
                let req = req.body(axum::body::Body::empty()).expect("build request");
                let (guard, out) = crate::access::tests::capture_scoped();
                let resp = crate::router::build_router(state)
                    .oneshot(req)
                    .await
                    .expect("router oneshot");
                drop(guard);
                assert_eq!(resp.status().as_u16(), status, "{mode:?} {headers:?}");
                let lines: Vec<_> = out
                    .lines()
                    .into_iter()
                    .filter(|l| l["event"] == "http")
                    .collect();
                assert_eq!(lines.len(), 1, "{mode:?} {headers:?}: {lines:?}");
                let line = &lines[0];
                assert_eq!(line["outcome"], outcome, "{line}");
                assert_eq!(line["level"], level, "{line}");
                assert_eq!(line["status"], status, "{line}");
            }
        }

        /// A Git request dropped while its relay-membership lookup is in
        /// flight still writes one `aborted` line.
        #[tokio::test(flavor = "current_thread")]
        #[ignore = "requires Postgres"]
        async fn git_request_dropped_during_membership_logs_one_aborted_line() {
            use base64::Engine as _;
            let state = off_mode_state().await.expect("local Postgres");
            let host = format!("git-drop-{}.test", uuid::Uuid::new_v4().simple());
            let tenant = {
                state
                    .db
                    .ensure_configured_community(Scope::Fleet, &host)
                    .await
                    .expect("ensure community");
                crate::tenant::bind_community(&state.db, &host)
                    .await
                    .expect("bind community")
            };
            let keys = nostr::Keys::generate();
            let scheme = if state.config.relay_url.starts_with("wss://") {
                "https"
            } else {
                "http"
            };
            let signed_url = format!("{scheme}://{host}/git/{OWNER_HEX}/myrepo");
            let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
                .tags([
                    nostr::Tag::parse(["u", signed_url.as_str()]).expect("u tag"),
                    nostr::Tag::parse(["method", "GET"]).expect("method tag"),
                ])
                .sign_with_keys(&keys)
                .expect("sign NIP-98 event");
            let auth = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_string(&event).expect("serialize"))
            );
            // The hook parks the request right before the membership lookup.
            let (arrived, _release) =
                crate::nip_fi_test_hooks::git_membership_hook::arm(tenant.community());
            let (guard, out) = crate::access::tests::capture_scoped();
            tokio::select! {
                _ = production_git_request(state, &host, &auth) => {
                    panic!("the membership wait must stall");
                }
                arrived = arrived => arrived.expect("request reached the membership wait"),
            }
            drop(guard);
            crate::access::tests::assert_one_aborted_line(&out, &keys.public_key());
        }

        /// Sends the request through the production router, whose access
        /// layer owns the line written when the request is dropped.
        async fn production_git_request(state: Arc<AppState>, host: &str, auth: &str) {
            let req = axum::http::Request::builder()
                .method("GET")
                .uri(GIT_PATH)
                .header("host", host)
                .header("authorization", auth)
                .body(axum::body::Body::empty())
                .expect("build request");
            let _ = crate::router::build_router(state)
                .oneshot(req)
                .await
                .expect("router oneshot");
        }

        async fn git_request(
            state: Arc<AppState>,
            host: &str,
            auth: Option<&str>,
        ) -> (axum::http::StatusCode, axum::http::HeaderMap, bytes::Bytes) {
            let mut builder = axum::http::Request::builder()
                .method("GET")
                .uri(GIT_PATH)
                .header("host", host);
            if let Some(a) = auth {
                builder = builder.header("authorization", a);
            }
            let req = builder
                .body(axum::body::Body::empty())
                .expect("build request");
            let resp = git_router(Arc::clone(&state))
                .oneshot(req)
                .await
                .expect("router oneshot");
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
            (status, headers, body)
        }

        // ── Unmapped host — missing auth: must be 401 before DB lookup ────
        //
        // An unmapped host has no community row.  If the Off-mode early-exit
        // is removed, `bind_community()` returns 404 for this host.
        // The assertion fires because 404 ≠ 401.
        //
        // Falsifying mutation: delete the `if matches!(mode, Off)` block
        // (transport.rs:101-104) → unmapped host proceeds to `bind_community()` → 404.
        //
        // NOTE: missing-auth and wrong-scheme carry WWW-Authenticate; bad-base64
        // and bad-UTF8 do NOT (those use `into_response()` without the header).
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_unmapped_host_missing_auth_returns_401_before_tenant_binding() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let (status, headers, body) = git_request(state, UNMAPPED_HOST, None).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + unmapped host + missing auth must yield 401 BEFORE \
                 bind_community (not 404). \
                 Falsifying mutation: delete Off-mode early-exit (transport.rs:101-104) \
                 → bind_community returns 404 for unmapped host → assertion fires."
            );
            assert_eq!(
                body.as_ref(),
                b"missing Authorization header",
                "missing-auth 401 body must be exact 'missing Authorization header'"
            );
            // FI-INV-15: Off-mode bytes match origin/main, whose legacy 401
            // builder sets no Content-Type on this response.
            assert!(
                headers.get("content-type").is_none(),
                "missing-auth 401 must carry no Content-Type (legacy Off bytes); got {:?}",
                headers.get("content-type")
            );
            let challenge = headers
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                challenge,
                "Nostr realm=\"buzz\", method=\"GET\"",
                "missing-auth 401 must carry exact WWW-Authenticate: Nostr realm=\"buzz\", method=\"GET\"; got {challenge:?}"
            );
        }

        // ── Unmapped host — wrong scheme: must be 401 before DB lookup ────
        //
        // Same falsifiability as the missing-auth case.
        //
        // Falsifying mutation: delete transport.rs:101-104 → 404.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_unmapped_host_wrong_scheme_returns_401_before_tenant_binding() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let (status, headers, body) =
                git_request(state, UNMAPPED_HOST, Some("Bearer token")).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + unmapped host + wrong auth scheme must yield 401 before \
                 bind_community. \
                 Falsifying mutation: delete transport.rs:101-104 → 404."
            );
            assert_eq!(
                body.as_ref(),
                b"expected Authorization: Nostr <base64>",
                "wrong-scheme 401 body must be 'expected Authorization: Nostr <base64>'"
            );
            assert!(
                headers.get("content-type").is_none(),
                "wrong-scheme 401 must carry no Content-Type (legacy Off bytes); got {:?}",
                headers.get("content-type")
            );
            let challenge_ws = headers
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                challenge_ws, "Nostr realm=\"buzz\", method=\"GET\"",
                "wrong-scheme 401 must carry exact WWW-Authenticate: \
                 Nostr realm=\"buzz\", method=\"GET\"; got {challenge_ws:?}"
            );
        }

        // ── Unmapped host — invalid base64: must be 401 before DB lookup ──
        //
        // bad-base64 and bad-UTF8 use `into_response()` — NO WWW-Authenticate.
        // Falsifying mutation: delete transport.rs:101-104 → 404.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_unmapped_host_invalid_base64_returns_401_before_tenant_binding() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let (status, headers, body) =
                git_request(state, UNMAPPED_HOST, Some("Nostr !!!not-base64!!!")).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + unmapped host + invalid base64 must yield 401 before \
                 bind_community. \
                 Falsifying mutation: delete transport.rs:101-104 → 404."
            );
            assert_eq!(
                body.as_ref(),
                b"invalid base64",
                "invalid-base64 401 body must be exact 'invalid base64'"
            );
            assert!(
                headers.get("www-authenticate").is_none(),
                "invalid-base64 401 MUST NOT carry WWW-Authenticate \
                 (uses into_response(), not the WWW-Authenticate builder path)"
            );
        }

        // ── Unmapped host — bad UTF-8 payload: must be 401 before DB lookup ─
        //
        // A Nostr token where base64 decodes to non-UTF8 bytes triggers the
        // UTF-8 guard in `parse_git_auth_header_full` (transport.rs:379-380).
        // Body: "invalid utf-8"; NO WWW-Authenticate (uses `into_response()`).
        //
        // Falsifying mutation: delete transport.rs:101-104 → 404.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_unmapped_host_bad_utf8_returns_401_before_tenant_binding() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            // base64-encode non-UTF8 bytes (0xff 0xfe is an invalid UTF-8 start)
            let bad_utf8_b64 = base64::engine::general_purpose::STANDARD.encode(b"\xff\xfe\x00");
            let (status, headers, body) =
                git_request(state, UNMAPPED_HOST, Some(&format!("Nostr {bad_utf8_b64}"))).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + unmapped host + bad-UTF8 payload must yield 401 before \
                 bind_community. \
                 Falsifying mutation: delete transport.rs:101-104 → 404."
            );
            assert_eq!(
                body.as_ref(),
                b"invalid utf-8",
                "bad-UTF8 401 body must be exact 'invalid utf-8'"
            );
            assert!(
                headers.get("www-authenticate").is_none(),
                "bad-UTF8 401 MUST NOT carry WWW-Authenticate \
                 (uses into_response(), not the WWW-Authenticate builder path)"
            );
        }

        // ── Mapped host — missing auth: compatibility control ──────────────
        //
        // Proves the same missing-auth behavior holds for mapped hosts.
        // Compatibility control: the Off-mode early-exit (`transport.rs:101-104`)
        // and the Enforce-mode NIP-FI closure both route through
        // `parse_git_auth_header_full()`, which produces the same 401 + challenge.
        //
        // Falsifying mutation: replace `parse_git_auth_header` with always-pass
        // → missing auth is not caught → request proceeds to URL verification
        // → different status or body.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_mapped_host_missing_auth_returns_401() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let host = format!(
                "off-prec-mapped-{}.git.test.invalid",
                uuid::Uuid::new_v4().simple()
            );
            state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community");
            let (status, headers, body) = git_request(state, &host, None).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + mapped host + missing auth must yield 401 from Off-mode early-exit \
                 (compatibility control: same response via NIP-FI closure in Enforce mode). \
                 Falsifying mutation: skip parse_git_auth_header for missing auth → different error."
            );
            assert_eq!(
                body.as_ref(),
                b"missing Authorization header",
                "mapped-host missing-auth 401 body must be 'missing Authorization header'"
            );
            let challenge = headers
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                challenge, "Nostr realm=\"buzz\", method=\"GET\"",
                "mapped-host missing-auth 401 must carry exact WWW-Authenticate: Nostr realm=\"buzz\", method=\"GET\"; got {challenge:?}"
            );
        }

        // ── Mapped host — invalid base64: compatibility control ───────────
        //
        // Proves the bad-base64 check holds for mapped hosts.
        // `parse_git_auth_header_full()` handles bad base64 and returns 401 (no
        // WWW-Authenticate).  This is a compatibility assertion: both the Off-mode
        // early-exit and the Enforce-mode NIP-FI closure call the same function, so
        // the same 401 body is produced in both modes.
        //
        // Falsifying mutation: remove `parse_git_auth_header` error for bad base64
        // → bad-base64 request passes syntax check → URL verification fails differently.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_mapped_host_invalid_base64_returns_401() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let host = format!(
                "off-prec-mapped-b64-{}.git.test.invalid",
                uuid::Uuid::new_v4().simple()
            );
            state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community");
            let (status, headers, body) =
                git_request(state, &host, Some("Nostr !!!not-base64!!!")).await;
            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Off mode + mapped host + invalid base64 must yield 401. \
                 Falsifying mutation: delete transport.rs:101-104 → different error."
            );
            assert_eq!(
                body.as_ref(),
                b"invalid base64",
                "mapped-host invalid-base64 401 body must be 'invalid base64'"
            );
            assert!(
                headers.get("www-authenticate").is_none(),
                "invalid-base64 401 MUST NOT carry WWW-Authenticate"
            );
        }

        // ── Positive control: valid syntax with unmapped host reaches DB ──
        //
        // A syntactically valid Nostr token PASSES the Off-mode early-exit
        // and proceeds to `bind_community()`.  The unmapped host then yields
        // 404 — proving the early-exit was NOT the blocker.
        //
        // Falsifying mutation: always-deny `parse_git_auth_header` regardless
        // of input → this control returns 401 instead of 404 → assertion fires.
        // The negative cases above prove the opposite direction.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn off_mode_unmapped_host_valid_syntax_reaches_db_and_returns_404() {
            let Some(state) = off_mode_state().await else {
                panic!("local Postgres not reachable");
            };
            let keys = nostr::Keys::generate();
            let tags = vec![
                nostr::Tag::parse(["u", &format!("http://{UNMAPPED_HOST}{GIT_PATH}")]).unwrap(),
                nostr::Tag::parse(["method", "GET"]).unwrap(),
            ];
            let event = nostr::EventBuilder::new(nostr::Kind::Custom(27235), "")
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap();
            let token = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&event).unwrap())
            );
            let (status, _headers, _body) = git_request(state, UNMAPPED_HOST, Some(&token)).await;
            assert_eq!(
                status,
                axum::http::StatusCode::NOT_FOUND,
                "Off mode + unmapped host + valid syntax: parser passes → \
                 bind_community fires → 404. \
                 Falsifying mutation: always-deny parser → 401 instead of 404."
            );
        }

        // ── Enforce mode: missing assertion on info/refs → exact body/CT/challenge ─
        //
        // Proves that git routes (info/refs, upload-pack, receive-pack) produce the
        // exact contract bytes for MissingEvidence in Enforce mode.  All three routes
        // share `GitAuth::from_request_parts`; the pack routes are additionally
        // tested in `enforce_mode_git_pack_routes_missing_assertion_exact_bytes`.
        //
        // A Nostr-scheme Authorization header is present (syntactically valid)
        // so the Off-mode early-exit passes; no Nostr-Federated-Identity header
        // is sent, so `extract_bearer_token` returns MissingEvidence → 401.
        //
        // Falsifying mutation: remove the `admit_nip_fi_http_on_state` call
        // from `GitAuth::from_request_parts` → `GitAuth` falls back to the
        // legacy NIP-98 verifier → valid proof is accepted → request reaches
        // `validate_repo_id` which succeeds (OWNER_HEX is valid 64-hex), then
        // `authorize_git_read` which denies (repo not member of a channel) →
        // different status or body → assertion fires.
        //
        // Why no assertion header: in Enforce mode with no verifier configured
        // (startup race) an assertion present + no verifier would return 503.
        // The MissingEvidence path (no assertion header) is the correct gate
        // test for git routes and is the most discriminating falsifiable case.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn enforce_mode_git_info_refs_missing_assertion_exact_bytes() {
            use buzz_auth::NipFiMode;

            let mut config = crate::config::Config::for_test();
            config.nip_fi.mode = NipFiMode::Enforce;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://git-pack-test.relay.invalid");
            config.require_auth_token = false;
            config.require_relay_membership = false;
            // Pin relay_url to a ws:// value so git_expected_url() deterministically
            // derives the http:// scheme for the NIP-98 `u` tag.
            config.relay_url = "ws://nip-fi-git-test.invalid".to_string();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1

            let pool = match sqlx::PgPool::connect(&config.database_url).await {
                Ok(p) => p,
                Err(_) => panic!("local Postgres not reachable (enforce git)"),
            };
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub"),
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");
            let (state, _) = AppState::new(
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

            // Register a mapped host so bind_community succeeds → the NIP-FI
            // gate is the first denial point after Off-mode early-exit.
            let host = format!(
                "nip-fi-git-enf-{}.test.invalid",
                uuid::Uuid::new_v4().simple()
            );
            state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community");

            // Build a valid Nostr token signed for the exact smart-HTTP endpoint URL.
            // No Nostr-Federated-Identity header → MissingEvidence in Enforce.
            let keys = nostr::Keys::generate();
            // OWNER_HEX is valid 64-hex so validate_repo_id would pass if auth succeeded.
            let tags = vec![
                nostr::Tag::parse(["u", &format!("http://{host}{GIT_PATH}")]).unwrap(),
                nostr::Tag::parse(["method", "GET"]).unwrap(),
            ];
            let event = nostr::EventBuilder::new(nostr::Kind::Custom(27235), "")
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap();
            let auth_token = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&event).unwrap())
            );

            let (status, headers, body) = git_request(state, &host, Some(&auth_token)).await;

            assert_eq!(
                status,
                axum::http::StatusCode::UNAUTHORIZED,
                "Enforce mode + info/refs + missing assertion MUST deny 401 MissingEvidence. \
                 Falsifying mutation: remove admit_nip_fi_http_on_state from GitAuth → \
                 legacy NIP-98 verifier accepts the valid proof → request proceeds past \
                 the admission gate → different status or body → assertion fires."
            );
            assert_eq!(
                body.as_ref(),
                b"authentication required\n",
                "Enforce mode: git MissingEvidence body must be exact 'authentication required\\n' \
                 [FI-TRACE-DENIAL-ORACLE]. Different body means the legacy git error path fired \
                 instead of the NIP-FI gate."
            );
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                ct, "text/plain; charset=utf-8",
                "Enforce mode: git 401 content-type must be text/plain; charset=utf-8"
            );
            let www_auth = headers
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            assert_eq!(
                www_auth, "Nostr",
                "Enforce mode: git 401 must carry WWW-Authenticate: Nostr"
            );
        }

        // ── Enforce mode: pack routes (upload-pack + receive-pack) missing assertion ─
        //
        // Parameterized test: both POST pack routes share `GitAuth::from_request_parts`
        // and must produce the same exact denial bytes as `info/refs` when the
        // Nostr-Federated-Identity assertion header is absent.
        //
        // For each route:
        //   - missing assertion → 401 MissingEvidence (exact body + CT + challenge)
        //   - EvidenceRejected (invalid base64 Nostr token) → 401 (NIP-FI maps it)
        //   - duplicate Authorization headers → 403 cardinality in Enforce mode
        //
        // Falsifying mutation: remove `admit_nip_fi_http_on_state` from
        // `GitAuth::from_request_parts` → NIP-98 validates the token, no assertion
        // check, request reaches `validate_repo_id` → succeeds (OWNER_HEX valid)
        // → `authorize_git_read` denies (no channel membership) → 403 or 404
        // → 401 assertion fires.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn enforce_mode_git_pack_routes_missing_assertion_exact_bytes() {
            use buzz_auth::NipFiMode;

            let mut config = crate::config::Config::for_test();
            config.nip_fi.mode = NipFiMode::Enforce;
            config.nip_fi.communities =
                crate::nip_fi_core::test_support::any_host("https://git-pack-test.relay.invalid");
            config.require_auth_token = false;
            config.require_relay_membership = false;
            config.relay_url = "ws://nip-fi-git-pack-test.invalid".to_string();
            config.redis_url =
                std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
            config.database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| "postgres://buzz:buzz_dev@localhost:5432/buzz".to_string()); // sadscan:disable np.postgres.1

            let pool = match sqlx::PgPool::connect(&config.database_url).await {
                Ok(p) => p,
                Err(_) => panic!("local Postgres not reachable (pack routes)"),
            };
            let db = buzz_db::Db::from_pool(pool.clone());
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .expect("pubsub"),
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media_storage =
                buzz_media::MediaStorage::new(&config.media).expect("media storage");
            let (state, _) = AppState::new(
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
            // Inject a static NIP-FI verifier into the Enforce state so that
            // every case requiring cryptographic assertion validation (including
            // the malformed-assertion Case 3) reaches the verifier rather than
            // hitting the absent-verifier 503.  Without this, Case 3 sends
            // `Bearer !!!not-valid-base64!!!` which passes `extract_bearer_token`
            // (scheme/cardinality checks only) and then trips the absent-verifier
            // check in `nip_fi_core::evaluate_attached_assertion` → 503, not 403.
            // [FI-TRACE-DENIAL-ORACLE: verifier required for all crypto cases]
            let state = {
                use buzz_auth::{
                    AssertionKeySet, FederatedAssertionVerifier, FreshnessClass, IssuerPolicy,
                    IssuerRegistry, StaticIssuerKeySource, TokenClass, VerifyAssertion,
                };
                use jsonwebtoken::{jwk::JwkSet, Algorithm, EncodingKey};

                const GIT_TEST_ISSUER: &str = "https://git-pack-test.issuer.invalid";
                const GIT_TEST_AUDIENCE: &str = "https://git-pack-test.relay.invalid";
                const GIT_TEST_KID: &str = "git-pack-test-key-1";
                const GIT_TEST_EC_PEM: &str = concat!(
                    "-----BEGIN PRIVATE KEY-----\n", // sadscan:disable kingfisher.privkey.2 -- test-only ES256 fixture
                    "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgcnxDM4EiirH9dHUE\n",
                    "WZc759TX4s5PAn8kO5ovXSnGxCWhRANCAARFb6ZnsfkqOOXyEhj3KBQphGKF4vTa\n",
                    "zhebbavbZ1ZoklqkF1cGg+jTO7rONAVEzXvXUWtV6CdDV+rybiVmFP2w\n",
                    "-----END PRIVATE KEY-----\n",
                );

                let jwks: JwkSet = serde_json::from_value(serde_json::json!({
                    "keys": [{
                        "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256",
                        "kid": GIT_TEST_KID,
                        "x": "RW-mZ7H5Kjjl8hIY9ygUKYRiheL02s4Xm22r22dWaJI",
                        "y": "WqQXVwaD6NM7us40BUTNe9dRa1XoJ0NX6vJuJWYU_bA"
                    }]
                }))
                .expect("valid test JWKS");
                let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
                let key_set = AssertionKeySet::new_for_test(
                    GIT_TEST_ISSUER.to_owned(),
                    1,
                    jwks,
                    hard_deadline,
                )
                .expect("valid test key set");
                let jwks_contract = buzz_auth::JwksSourceContract::new(
                    format!("{GIT_TEST_ISSUER}/.well-known/jwks.json"),
                    300,
                    3600,
                )
                .expect("valid jwks contract");
                let policy = IssuerPolicy::new(
                    GIT_TEST_ISSUER.to_owned(),
                    vec![GIT_TEST_AUDIENCE.to_owned()],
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

                // Encode the test key for use in Case 4 assertions.
                // Store in a Mutex so it can be read from the outer scope later.
                let enc_key =
                    EncodingKey::from_ec_pem(GIT_TEST_EC_PEM.as_bytes()).expect("valid EC PEM");

                let mut s = state;
                s.nip_fi_verifier = Some(verifier);
                (
                    Arc::new(s),
                    GIT_TEST_ISSUER,
                    GIT_TEST_AUDIENCE,
                    GIT_TEST_KID,
                    enc_key,
                )
            };
            let (state, git_test_issuer, git_test_audience, git_test_kid, git_enc_key) = state;

            let host = format!(
                "nip-fi-git-pack-{}.test.invalid",
                uuid::Uuid::new_v4().simple()
            );
            state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community");

            // Helper: mint an exact-endpoint NIP-98 token for Enforce mode.
            let keys = nostr::Keys::generate();
            let repo_root = format!("/git/{OWNER_HEX}/myrepo");
            let sign_endpoint = |signer: &nostr::Keys, method: &str, path_and_query: &str| {
                let tags = vec![
                    nostr::Tag::parse(["u", &format!("http://{host}{path_and_query}")]).unwrap(),
                    nostr::Tag::parse(["method", method]).unwrap(),
                ];
                let event = nostr::EventBuilder::new(nostr::Kind::Custom(27235), "")
                    .tags(tags)
                    .sign_with_keys(signer)
                    .unwrap();
                format!(
                    "Nostr {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(serde_json::to_vec(&event).unwrap())
                )
            };

            // Helper: send a pack-route POST request and return (status, headers, body).
            let send_pack_request =
                |state: Arc<AppState>,
                 route: &'static str,
                 auth_headers: Vec<(&'static str, String)>| {
                    let host = host.clone();
                    async move {
                        let uri = format!("/git/{OWNER_HEX}/myrepo/{route}");
                        let mut builder = axum::http::Request::builder()
                            .method("POST")
                            .uri(&uri)
                            .header("host", &host)
                            .header(
                                "content-type",
                                if route == "git-upload-pack" {
                                    "application/x-git-upload-pack-request"
                                } else {
                                    "application/x-git-receive-pack-request"
                                },
                            );
                        for (name, value) in &auth_headers {
                            builder = builder.header(*name, value);
                        }
                        let req = builder
                            .body(axum::body::Body::empty())
                            .expect("build request");
                        let resp = git_router(Arc::clone(&state))
                            .oneshot(req)
                            .await
                            .expect("router oneshot");
                        let status = resp.status();
                        let headers = resp.headers().clone();
                        let body = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                        (status, headers, body)
                    }
                };

            // ── Same-key material: built once, shared by Cases 5–7 and Case 4 ──
            //
            // Hoisted here so Cases 5–7 (inside the per-route loop below) can
            // reference `same_key_assertion` without a forward-reference error.
            // Case 4 reuses the same variables — no duplication.
            {
                use jsonwebtoken::{Algorithm, Header};
                let test_keys_outer = nostr::Keys::generate();
                let test_pubkey_hex_outer = test_keys_outer.public_key().to_hex();
                let now_outer = chrono::Utc::now().timestamp();
                let claims_outer = serde_json::json!({
                    "iss": git_test_issuer,
                    "aud": git_test_audience,
                    "iat": now_outer,
                    "exp": now_outer + 600,
                    "sub": "test-subject",
                    "nostr_pubkey": test_pubkey_hex_outer,
                });
                let mut hdr_outer = Header::new(Algorithm::ES256);
                hdr_outer.kid = Some(git_test_kid.to_owned());
                hdr_outer.typ = Some("nip-fi+jwt".to_owned());
                let same_key_assertion =
                    jsonwebtoken::encode(&hdr_outer, &claims_outer, &git_enc_key)
                        .expect("sign assertion");

                for route in &["git-upload-pack", "git-receive-pack"] {
                    let route: &'static str = route;
                    let nip98_token = sign_endpoint(&keys, "POST", &format!("{repo_root}/{route}"));

                    // ── Case 1: missing assertion → 401 MissingEvidence ─────────
                    let (status, headers, body) = send_pack_request(
                        Arc::clone(&state),
                        route,
                        vec![("authorization", nip98_token.clone())],
                    )
                    .await;
                    assert_eq!(
                        status,
                        axum::http::StatusCode::UNAUTHORIZED,
                        "{route}: missing assertion MUST deny 401 MissingEvidence. \
                     Falsifying mutation: remove admit_nip_fi_http_on_state from GitAuth \
                     → legacy NIP-98 accepts → reaches validate_repo_id (valid owner) \
                     → authorize_git_read denies → different status/body."
                    );
                    assert_eq!(
                    body.as_ref(),
                    b"authentication required\n",
                    "{route}: MissingEvidence body must be exact 'authentication required\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                );
                    let ct = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(
                        ct, "text/plain; charset=utf-8",
                        "{route}: 401 content-type must be 'text/plain; charset=utf-8'"
                    );
                    let www_auth = headers
                        .get("www-authenticate")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(
                        www_auth, "Nostr",
                        "{route}: 401 must carry WWW-Authenticate: Nostr"
                    );

                    // ── Case 2: duplicate Authorization → 403 cardinality ───────
                    // Two NIP-98 tokens → cardinality gate fires before NIP-FI assertion check.
                    // No assertion header needed — cardinality fires first.
                    let (dup_status, dup_headers, dup_body) = send_pack_request(
                        Arc::clone(&state),
                        route,
                        vec![
                            ("authorization", nip98_token.clone()),
                            ("authorization", nip98_token.clone()),
                        ],
                    )
                    .await;
                    assert_eq!(
                        dup_status,
                        axum::http::StatusCode::FORBIDDEN,
                        "{route}: duplicate Authorization headers MUST deny 403 EvidenceRejected \
                     (cardinality gate). \
                     Falsifying mutation: remove cardinality check from admit_nip_fi_http \
                     → request reaches NIP-FI assertion check → different denial."
                    );
                    assert_eq!(
                        dup_body.as_ref(),
                        b"evidence rejected\n",
                        "{route}: cardinality 403 body must be exact 'evidence rejected\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                    );
                    let dup_ct = dup_headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(
                        dup_ct, "text/plain; charset=utf-8",
                        "{route}: cardinality 403 content-type must be 'text/plain; charset=utf-8'"
                    );
                    assert!(
                        dup_headers.get("www-authenticate").is_none(),
                        "{route}: cardinality 403 MUST NOT carry WWW-Authenticate \
                     (client has a token, it's malformed — not absent)"
                    );

                    // ── Case 3: invalid base64 assertion → 403 EvidenceRejected ─
                    // A syntactically invalid Nostr-Federated-Identity value (non-base64
                    // after the "Nostr " prefix) → EvidenceRejected → 403.
                    // This is distinct from MissingEvidence (absent header → 401).
                    //
                    // Falsifying mutation: skip assertion validation for malformed tokens →
                    // request reaches handler → different status/body.
                    let (inv_status, inv_headers, inv_body) = send_pack_request(
                        Arc::clone(&state),
                        route,
                        vec![
                            ("authorization", nip98_token.clone()),
                            (
                                buzz_auth::CLIENT_ATTACHED_HEADER,
                                "Bearer !!!not-valid-base64!!!".to_string(),
                            ),
                        ],
                    )
                    .await;
                    assert_eq!(
                        inv_status,
                        axum::http::StatusCode::FORBIDDEN,
                        "{route}: invalid base64 assertion MUST deny 403 EvidenceRejected. \
                     Falsifying mutation: skip assertion parsing on bad input → \
                     handler reached → different status/body."
                    );
                    assert_eq!(
                        inv_body.as_ref(),
                        b"evidence rejected\n",
                        "{route}: invalid assertion body must be exact 'evidence rejected\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                    );
                    let inv_ct = inv_headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(
                    inv_ct, "text/plain; charset=utf-8",
                    "{route}: invalid assertion 403 content-type must be 'text/plain; charset=utf-8'"
                );
                    assert!(
                        inv_headers.get("www-authenticate").is_none(),
                        "{route}: invalid assertion 403 MUST NOT carry WWW-Authenticate \
                     (client has a token, it's malformed — not absent)"
                    );

                    // ── Case 5: missing proof + valid assertion → 401 MissingEvidence ─
                    //
                    // Valid NFI assertion present, but NO Authorization (NIP-98) header.
                    // NIP-98 extraction closure returns MissingEvidence (no Authorization) →
                    // maps to 401 `authentication required\n`.
                    // Proves proof validation is not bypassed by a valid assertion.
                    //
                    // Falsifying mutation: make the NIP-98 closure skip missing-auth →
                    // NIP-98 proves something other than 401 → assertion fires.
                    let (miss_proof_status, _miss_proof_headers, miss_proof_body) =
                        send_pack_request(
                            Arc::clone(&state),
                            route,
                            vec![(
                                buzz_auth::CLIENT_ATTACHED_HEADER,
                                format!("Bearer {same_key_assertion}"),
                            )],
                        )
                        .await;
                    assert_eq!(
                        miss_proof_status,
                        axum::http::StatusCode::UNAUTHORIZED,
                        "{route}: missing proof + valid assertion MUST deny 401 MissingEvidence. \
                     A valid assertion does NOT bypass NIP-98 proof requirement. \
                     Falsifying mutation: skip NIP-98 when assertion present → handler reached."
                    );
                    assert_eq!(
                    miss_proof_body.as_ref(),
                    b"authentication required\n",
                    "{route}: missing-proof 401 body must be exact 'authentication required\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                );

                    // ── Case 6: malformed proof + valid assertion → 403 EvidenceRejected ─
                    //
                    // Valid NFI assertion + syntactically malformed NIP-98 (`Nostr !!!bad!!!`).
                    // NIP-98 closure fails (bad base64) → maps to 403 EvidenceRejected.
                    // Proves malformed-proof detection is not bypassed by a valid assertion.
                    //
                    // Falsifying mutation: accept malformed NIP-98 when assertion present →
                    // admission bypassed → response is not 403 EvidenceRejected.
                    let (mal_proof_status, _mal_proof_headers, mal_proof_body) = send_pack_request(
                        Arc::clone(&state),
                        route,
                        vec![
                            ("authorization", "Nostr !!!not-valid-base64!!!".to_string()),
                            (
                                buzz_auth::CLIENT_ATTACHED_HEADER,
                                format!("Bearer {same_key_assertion}"),
                            ),
                        ],
                    )
                    .await;
                    assert_eq!(
                    mal_proof_status,
                    axum::http::StatusCode::FORBIDDEN,
                    "{route}: malformed proof + valid assertion MUST deny 403 EvidenceRejected. \
                     Falsifying mutation: skip NIP-98 validation when assertion present → \
                     admission bypassed → not 403."
                );
                    assert_eq!(
                        mal_proof_body.as_ref(),
                        b"evidence rejected\n",
                        "{route}: malformed-proof 403 body must be exact 'evidence rejected\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                    );

                    // ── Case 7: duplicate proof + valid assertion → 403 cardinality ─
                    //
                    // Two Authorization headers + valid NFI assertion.  The cardinality gate
                    // fires before NIP-98 extraction (it runs on Authorization count).
                    // 403 EvidenceRejected — same result as Case 2 (dup without assertion),
                    // proving the assertion does not gate the cardinality check.
                    //
                    // `nip98_token` is signed by `keys` while `same_key_assertion` names
                    // `test_keys_outer`, so disabling cardinality predicts key pairing
                    // denial: 403 `authorization denied\n`.  The exact
                    // `evidence rejected\n` body below distinguishes that mutation.
                    let (dup_proof_status, _dup_proof_headers, dup_proof_body) = send_pack_request(
                        Arc::clone(&state),
                        route,
                        vec![
                            ("authorization", nip98_token.clone()),
                            ("authorization", nip98_token.clone()),
                            (
                                buzz_auth::CLIENT_ATTACHED_HEADER,
                                format!("Bearer {same_key_assertion}"),
                            ),
                        ],
                    )
                    .await;
                    assert_eq!(
                        dup_proof_status,
                        axum::http::StatusCode::FORBIDDEN,
                        "{route}: duplicate proof + valid assertion MUST deny 403 cardinality. \
                     Disabling cardinality → key pairing 403 'authorization denied\\n'."
                    );
                    assert_eq!(
                        dup_proof_body.as_ref(),
                        b"evidence rejected\n",
                        "{route}: dup-proof 403 body must be exact 'evidence rejected\\n'. \
                     [FI-TRACE-DENIAL-ORACLE]"
                    );
                }

                // ── Case 4: same-key admission → passes NIP-FI, reaches handler ──
                //
                // The verifier was injected into `state` at the top of this test.
                // Same-key: NIP-98 signed by test_keys; assertion nostr_pubkey =
                // test_keys.public_key().  Key pairing passes → request reaches
                // `validate_repo_id` → `authorize_git_read`.
                //
                // The repo does not exist in the test database, so `authorize_git_read`
                // returns 404 "repository not found" — not a NIP-FI code.
                //
                // Falsifying mutation: replace the pairing check with always-deny →
                // 403 `authorization denied\n` → status/body checks fire.
                //
                // Also covers `info/refs` (GET) with the same assertion; the route
                // shares `GitAuth::from_request_parts` and `authorize_git_read`.
                {
                    use jsonwebtoken::{Algorithm, Header};

                    // Same-key: NIP-98 signed by test_keys; assertion nostr_pubkey =
                    // test_keys.public_key().  Pairing passes.
                    let test_keys = nostr::Keys::generate();
                    let test_pubkey_hex = test_keys.public_key().to_hex();
                    let now = chrono::Utc::now().timestamp();
                    let claims = serde_json::json!({
                        "iss": git_test_issuer,
                        "aud": git_test_audience,
                        "iat": now,
                        "exp": now + 600,
                        "sub": "test-subject",
                        "nostr_pubkey": test_pubkey_hex,
                    });
                    let mut header = Header::new(Algorithm::ES256);
                    header.kid = Some(git_test_kid.to_owned());
                    header.typ = Some("nip-fi+jwt".to_owned());
                    let same_key_assertion = jsonwebtoken::encode(&header, &claims, &git_enc_key)
                        .expect("sign assertion");

                    // Build same-key exact-endpoint NIP-98 tokens for each Enforce route.
                    let admitted_up_token =
                        sign_endpoint(&test_keys, "POST", &format!("{repo_root}/git-upload-pack"));
                    let admitted_rp_token =
                        sign_endpoint(&test_keys, "POST", &format!("{repo_root}/git-receive-pack"));
                    let info_refs_uri =
                        format!("/git/{OWNER_HEX}/myrepo/info/refs?service=git-upload-pack");
                    let info_refs_keys_token = sign_endpoint(&keys, "GET", &info_refs_uri);
                    let admitted_info_refs_token = sign_endpoint(&test_keys, "GET", &info_refs_uri);

                    // ── git-upload-pack (POST): same-key admission → 404 ─────────
                    //
                    // upload-pack calls authorize_git_read which queries DB for
                    // kind:30617 announcement. Repo absent → 404 "repository not found".
                    //
                    // Falsifying mutation: key-pairing always-deny → 403
                    // `authorization denied\n` → body check fires.
                    {
                        let (s_up, _h_up, b_up) = send_pack_request(
                            Arc::clone(&state),
                            "git-upload-pack",
                            vec![
                                ("authorization", admitted_up_token.clone()),
                                (
                                    buzz_auth::CLIENT_ATTACHED_HEADER,
                                    format!("Bearer {same_key_assertion}"),
                                ),
                            ],
                        )
                        .await;
                        assert_eq!(
                            s_up,
                            axum::http::StatusCode::NOT_FOUND,
                            "git-upload-pack: same-key admission MUST reach authorize_git_read \
                             → 404 (repo absent). \
                             If 401/403: NIP-FI denial — check verifier injection and key pairing. \
                             Body: {b_up:?}"
                        );
                        assert_eq!(
                            b_up.as_ref(),
                            b"repository not found",
                            "git-upload-pack: same-key admitted 404 body must be exact \
                             'repository not found'. \
                             Falsifying mutation: key pairing always-deny → 403 \
                             'authorization denied\\n'."
                        );
                    }

                    // ── git-receive-pack (POST): same-key admission → 404 ─────
                    //
                    // receive-pack checks repository write access
                    // before the permit, hydration or the subprocess, so an
                    // admitted request for this absent repo stops with 404
                    // `repository not found`. Any NIP-FI denial (401
                    // `authentication required\n`, 403 `evidence rejected\n` /
                    // `authorization denied\n`, 503 `authorization unavailable\n`)
                    // happens in `GitAuth` before the handler and cannot produce
                    // these bytes.
                    {
                        let (s_rp, _, b_rp) = send_pack_request(
                            Arc::clone(&state),
                            "git-receive-pack",
                            vec![
                                ("authorization", admitted_rp_token.clone()),
                                (
                                    buzz_auth::CLIENT_ATTACHED_HEADER,
                                    format!("Bearer {same_key_assertion}"),
                                ),
                            ],
                        )
                        .await;
                        assert_eq!(
                            s_rp,
                            axum::http::StatusCode::NOT_FOUND,
                            "git-receive-pack: same-key admission MUST reach the repository write check \
                             → 404 (repo absent). Body: {b_rp:?}"
                        );
                        assert_eq!(
                            b_rp.as_ref(),
                            b"repository not found",
                            "git-receive-pack: same-key admitted 404 body must be exact"
                        );
                    }

                    // ── info/refs (GET): shares GitAuth + authorize_git_read ──────
                    //
                    // info/refs is a GET with ?service=git-upload-pack sharing
                    // `GitAuth::from_request_parts` and `authorize_git_read`: missing
                    // assertion, missing / malformed / duplicate proof with a valid
                    // assertion, and the same-key positive.
                    {
                        let uri = info_refs_uri.clone();
                        // ── info/refs Case 1: missing assertion → 401 ────────────
                        let (s, _, b) = {
                            let req = axum::http::Request::builder()
                                .method("GET")
                                .uri(&uri)
                                .header("host", &host)
                                .header("authorization", &info_refs_keys_token)
                                .body(axum::body::Body::empty())
                                .expect("build request");
                            let resp = git_router(Arc::clone(&state))
                                .oneshot(req)
                                .await
                                .expect("router oneshot");
                            let st = resp.status();
                            let hd = resp.headers().clone();
                            let bd = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                            (st, hd, bd)
                        };
                        assert_eq!(
                            s,
                            axum::http::StatusCode::UNAUTHORIZED,
                            "info/refs: missing assertion MUST deny 401. Body: {b:?}"
                        );
                        assert_eq!(
                        b.as_ref(),
                        b"authentication required\n",
                        "info/refs: missing assertion 401 body must be 'authentication required\\n'."
                    );

                        // ── info/refs Case 5: missing proof + valid assertion → 401 ─
                        let (s5, _, b5) = {
                            let req = axum::http::Request::builder()
                                .method("GET")
                                .uri(&uri)
                                .header("host", &host)
                                .header(
                                    buzz_auth::CLIENT_ATTACHED_HEADER,
                                    format!("Bearer {same_key_assertion}"),
                                )
                                .body(axum::body::Body::empty())
                                .expect("build request");
                            let resp = git_router(Arc::clone(&state))
                                .oneshot(req)
                                .await
                                .expect("router oneshot");
                            let st = resp.status();
                            let bd = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                            (st, (), bd)
                        };
                        assert_eq!(
                        s5,
                        axum::http::StatusCode::UNAUTHORIZED,
                        "info/refs: missing proof + valid assertion MUST deny 401. Body: {b5:?}"
                    );
                        assert_eq!(
                        b5.as_ref(),
                        b"authentication required\n",
                        "info/refs: missing-proof 401 body must be 'authentication required\\n'."
                    );

                        // ── info/refs Cases 6/7: malformed / duplicate proof +
                        //    valid same-key assertion → 403 `evidence rejected\n` ─
                        for (authorization, case) in [
                            (
                                vec!["Nostr !!!not-valid-base64!!!".to_string()],
                                "malformed proof",
                            ),
                            (
                                vec![
                                    admitted_info_refs_token.clone(),
                                    admitted_info_refs_token.clone(),
                                ],
                                "duplicate proof",
                            ),
                        ] {
                            let mut builder = axum::http::Request::builder()
                                .method("GET")
                                .uri(&uri)
                                .header("host", &host)
                                .header(
                                    buzz_auth::CLIENT_ATTACHED_HEADER,
                                    format!("Bearer {same_key_assertion}"),
                                );
                            for value in &authorization {
                                builder = builder.header("authorization", value);
                            }
                            let resp = git_router(Arc::clone(&state))
                                .oneshot(builder.body(axum::body::Body::empty()).expect("build"))
                                .await
                                .expect("router oneshot");
                            let st = resp.status();
                            let hd = resp.headers().clone();
                            let bd = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                            assert_eq!(
                                st,
                                axum::http::StatusCode::FORBIDDEN,
                                "info/refs {case}: MUST deny 403. Body: {bd:?}"
                            );
                            assert_eq!(
                                hd.get("content-type").and_then(|v| v.to_str().ok()),
                                Some("text/plain; charset=utf-8"),
                                "info/refs {case}: 403 Content-Type"
                            );
                            assert!(
                                hd.get("www-authenticate").is_none(),
                                "info/refs {case}: 403 carries no challenge"
                            );
                            assert_eq!(
                                bd.as_ref(),
                                b"evidence rejected\n",
                                "info/refs {case}: exact EvidenceRejected body"
                            );
                        }

                        // ── info/refs Case 4 (same-key positive) → 404 ───────────
                        let (s4, _, b4) = {
                            let req = axum::http::Request::builder()
                                .method("GET")
                                .uri(&uri)
                                .header("host", &host)
                                .header("authorization", &admitted_info_refs_token)
                                .header(
                                    buzz_auth::CLIENT_ATTACHED_HEADER,
                                    format!("Bearer {same_key_assertion}"),
                                )
                                .body(axum::body::Body::empty())
                                .expect("build request");
                            let resp = git_router(Arc::clone(&state))
                                .oneshot(req)
                                .await
                                .expect("router oneshot");
                            let st = resp.status();
                            let bd = to_bytes(resp.into_body(), 4096).await.unwrap_or_default();
                            (st, (), bd)
                        };
                        assert_eq!(
                            s4,
                            axum::http::StatusCode::NOT_FOUND,
                            "info/refs: same-key admission MUST reach handler → \
                         404 (repo not found). Body: {b4:?}"
                        );
                        assert_eq!(
                        b4.as_ref(),
                        b"repository not found",
                        "info/refs: same-key admitted 404 body must be 'repository not found'. \
                         Falsifying mutation: key pairing always-deny → 403 body."
                    );
                    }
                }
            } // closes same-key outer block (test_keys_outer / same_key_assertion)
        }
    }
}

#[cfg(test)]
mod access_log_tests {
    use super::*;

    // A URL-mismatch failure logs one fixed-code access line; the client's
    // signed `u` tag (and anything smuggled into it) never reaches the logs.
    #[test]
    fn git_url_mismatch_logs_a_fixed_code_without_the_signed_url() {
        const MARKER: &str = "sentinel-7f3c9a";
        let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
            .tag(
                nostr::Tag::parse(["u", &format!("https://evil.example/x?token={MARKER}")])
                    .unwrap(),
            )
            .tag(nostr::Tag::parse(["method", "GET"]).unwrap())
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let token =
            base64::engine::general_purpose::STANDARD.encode(nostr::JsonUtil::as_json(&event));
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Nostr {token}").parse().unwrap(),
        );

        let (refused, out) = crate::access::tests::capture(|| {
            let slot = AccessSlot::default();
            let expected = GitExpectedUrls {
                exact: Some(
                    "https://relay.example/git/o/r.git/info/refs?service=git-upload-pack"
                        .to_string(),
                ),
                legacy_root: "https://relay.example/git/o/r.git".to_string(),
                canonical_repo: Some("https://relay.example/git/o/r".to_string()),
                service: Some(buzz_conformance::git_auth::GitService::UploadPack),
            };
            let refused = verify_git_proof(&headers, "GET", &expected, true, &slot).is_err();
            slot.emit("/git/{owner}/{repo}/info/refs", 401);
            refused
        });
        assert!(refused);
        let lines = out.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["outcome"], "failed");
        assert_eq!(lines[0]["reason"], "nip98_invalid");
        assert!(!out.raw().contains(MARKER), "marker leaked: {}", out.raw());
    }
}
