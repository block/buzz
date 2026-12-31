//! Shared NIP-FI assertion evaluation for every relay ingress adapter.
//!
//! The HTTP guard, WebSocket upgrade, and HTTP admission each decide *when*
//! to evaluate an attached assertion (mode short-circuits, exemptions, NIP-98
//! ordering) and what to do with the result. This module owns the part they
//! must agree on: extracting the `Nostr-Federated-Identity` bearer, verifying
//! it, mapping failures to a [`DenialClass`], rendering the exact HTTP denial,
//! and the key-pairing predicate. [FI-TRACE-AUTHORITY-UNIFORM]
//!
//! The admin disconnect route also uses [`extract_bearer_token`] and
//! [`http_denial`] for its command JWT, so its transport failures render
//! exactly like an assertion's.

use axum::{
    body::Body,
    http::{HeaderMap, Response, StatusCode},
    response::IntoResponse,
};
use buzz_auth::{
    CommunityBinding, DenialClass, VerifiedAssertion, VerifierError, VerifyAssertion,
    CLIENT_ATTACHED_HEADER,
};

use crate::nip_fi_config::NipFiCommunities;

// ── Assertion evaluation ──────────────────────────────────────────────────────

/// Why an attached assertion was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssertionRejection {
    /// The header was absent or malformed. [FI-TRACE-TRANSPORT-CLOSED]
    Transport(DenialClass),
    /// No verifier is constructed yet (startup race); fail closed.
    VerifierUnavailable,
    /// The verifier rejected the token.
    Verifier(VerifierError),
}

impl AssertionRejection {
    /// The public denial class for this rejection.
    pub(crate) const fn denial_class(self) -> DenialClass {
        match self {
            Self::Transport(class) => class,
            Self::VerifierUnavailable => DenialClass::AuthorizationUnavailable,
            Self::Verifier(err) => err.denial_class(),
        }
    }

    /// A fixed code for access logs; never token contents.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Transport(DenialClass::MissingEvidence) => "assertion_missing",
            Self::Transport(_) => "assertion_malformed",
            Self::VerifierUnavailable => "verifier_unavailable",
            Self::Verifier(err) => err.code(),
        }
    }

    /// The access-log result: an unavailable verifier is a refusal, every
    /// other rejection is a failed proof.
    pub(crate) const fn auth_result(self) -> crate::access::AuthResult {
        match self {
            Self::VerifierUnavailable => {
                crate::access::AuthResult::Denied(crate::access::AuthReason::VerifierUnavailable)
            }
            _ => crate::access::AuthResult::Failed(self.code()),
        }
    }
}

/// The request `Host`, if present and readable.
fn request_host(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
}

/// Resolve the community served at the request `Host` from a static map.
///
/// An absent, unreadable, or unmapped Host is `authorization_unavailable`.
/// This makes mapped and unmapped Hosts distinguishable (401/403 vs 503) in
/// enforce mode, unlike the tenant binder's generic 404; the spec requires it,
/// and Hosts are DNS-visible anyway.
pub(crate) fn resolve_community<'a>(
    headers: &HeaderMap,
    communities: &'a NipFiCommunities,
) -> Result<&'a std::sync::Arc<CommunityBinding>, DenialClass> {
    request_host(headers)
        .and_then(|host| communities.resolve(host))
        .ok_or(DenialClass::AuthorizationUnavailable)
}

/// A community resolved for one enforce admission: the JWT issuers it
/// authorizes, or none for a community reached only through its virtual
/// issuer. `CommunityBinding` itself always authorizes some JWT issuer.
#[derive(Clone)]
pub(crate) struct ResolvedCommunity {
    issuers: Issuers,
    deadline: AdmissionDeadline,
}

#[derive(Clone)]
enum Issuers {
    /// A JWT binding, with the community's virtual issuer state alongside.
    Jwt(std::sync::Arc<CommunityBinding>, VirtualIssuer),
    /// No JWT binding: only the virtual issuer can admit here.
    VirtualOnly(VirtualCommunity),
}

/// The tenant-bound community whose virtual issuer an event must name, with
/// the one grant that could admit the presented event, `(key, generation)`,
/// read once at resolution: the same row decides trust and the generation an
/// admitted session captures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VirtualCommunity {
    pub(crate) community: buzz_core::CommunityId,
    pub(crate) audience: String,
    pub(crate) grant: Option<([u8; 32], i64)>,
}

/// Whether a JWT-bound community also runs a virtual issuer. A failed
/// lookup is not "off": an event then is `authorization_unavailable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VirtualIssuer {
    Off,
    Unavailable,
    On(VirtualCommunity),
}

pub(crate) type CandidateLookups = crate::shared_lookups::InFlight<
    (buzz_core::CommunityId, String, Option<[u8; 32]>),
    Option<Option<i64>>,
>;

impl VirtualIssuer {
    /// The Host's tenant binding, then [`VirtualIssuer::read`]. A failed
    /// lookup is `Unavailable`, never `Off`: it establishes no absence.
    async fn lookup(state: &crate::state::AppState, headers: &HeaderMap) -> Self {
        match crate::nip_fi_nostr_policy::resolve_bound(state, headers).await {
            Ok(Some(tenant)) => Self::read(state, &tenant, headers).await,
            Ok(None) | Err(_) => Self::Unavailable,
        }
    }

    /// One read for `tenant`: its operator switch and the grant of the one
    /// key that could admit the presented event, its NIP-OA owner else its
    /// signer. Validate before lookup, then verify again against the returned
    /// grant at admission so neither trust nor freshness is inferred here.
    /// Without a candidate, an empty list behaves like an off switch so
    /// ordinary traffic keeps the JWT resolver's denial class.
    pub(crate) async fn read(
        state: &crate::state::AppState,
        tenant: &buzz_core::TenantContext,
        headers: &HeaderMap,
    ) -> Self {
        if !state.config.nip_fi_virtual_issuer {
            return Self::Off;
        }
        let Some(audience) = crate::nip_fi_nostr_policy::audience(tenant) else {
            return Self::Off;
        };
        let candidate = match extract_evidence(headers) {
            Ok(AttachedEvidence::Event(event)) => {
                let Some(key) = buzz_auth::virtual_assertion_principal(event, &audience) else {
                    return Self::Off;
                };
                Some(key.to_bytes())
            }
            Err(_) if presents_virtual_evidence(headers) => return Self::Off,
            _ => None,
        };
        // Share only the pending SQL result, keyed by every query input.
        // Both leaders and fallback reads must fit the writer budget.
        let key = (tenant.community(), tenant.host().to_owned(), candidate);
        let result = state
            .nip_fi_candidate_lookups
            .share(key, "buzz_nip_fi_candidate_lookups_total", || async {
                let _permit = state.nip_fi_candidate_reads.try_acquire().map_err(|_| ())?;
                state
                    .db
                    .nip_fi_virtual_candidate(
                        buzz_db::Scope::Home(tenant.community()),
                        tenant.host(),
                        candidate.as_ref(),
                    )
                    .await
                    .map_err(|_| ())
            })
            .await;
        match result {
            Ok(Some(generation)) => Self::On(VirtualCommunity {
                community: tenant.community(),
                audience,
                grant: candidate.zip(generation),
            }),
            Ok(None) => Self::Off,
            Err(_) => Self::Unavailable,
        }
    }
}

impl ResolvedCommunity {
    /// A community resolved from a JWT binding, with no virtual issuer.
    pub(crate) fn jwt(binding: std::sync::Arc<CommunityBinding>) -> Self {
        Self {
            issuers: Issuers::Jwt(binding, VirtualIssuer::Off),
            deadline: AdmissionDeadline::default(),
        }
    }

    /// A community only its virtual issuer admits to.
    pub(crate) fn virtual_only(community: VirtualCommunity) -> Self {
        Self {
            issuers: Issuers::VirtualOnly(community),
            deadline: AdmissionDeadline::default(),
        }
    }

    /// The JWT binding Bearer evidence verifies against; `None` on a
    /// virtual-only community, which no JWT can enter.
    pub(crate) fn jwt_binding(&self) -> Option<&CommunityBinding> {
        match &self.issuers {
            Issuers::Jwt(binding, _) => Some(binding),
            Issuers::VirtualOnly(_) => None,
        }
    }

    /// The community's virtual issuer state.
    pub(crate) fn virtual_issuer(&self) -> Result<Option<&VirtualCommunity>, DenialClass> {
        match &self.issuers {
            Issuers::Jwt(_, VirtualIssuer::Off) => Ok(None),
            Issuers::Jwt(_, VirtualIssuer::Unavailable) => {
                Err(DenialClass::AuthorizationUnavailable)
            }
            Issuers::Jwt(_, VirtualIssuer::On(community)) | Issuers::VirtualOnly(community) => {
                Ok(Some(community))
            }
        }
    }

    /// The deadline admission must re-check after its own awaits.
    pub(crate) fn deadline(&self) -> AdmissionDeadline {
        self.deadline.clone()
    }

    /// The shadow `community` label: the configured URI for an `env`
    /// binding, whose set is bounded by config, else `bound`, since the
    /// database's and the tenant binding's host sets are unbounded.
    pub(crate) fn shadow_label(&self) -> metrics::SharedString {
        match (&self.issuers, &self.deadline.0) {
            (Issuers::Jwt(binding, _), None) => binding.expected_aud().to_owned().into(),
            _ => metrics::SharedString::const_str(crate::nip_fi_shadow::BOUND),
        }
    }
}

/// The point past which admitting on a resolved community is
/// `authorization_unavailable`: the database snapshot's staleness deadline.
/// A static `env` binding never goes stale.
#[derive(Clone, Default)]
pub(crate) struct AdmissionDeadline(Option<crate::nip_fi_resolver::FreshUntil>);

impl AdmissionDeadline {
    /// Run immediately before admitting.
    pub(crate) fn check(&self) -> Result<(), DenialClass> {
        self.0.as_ref().map_or(Ok(()), |fresh| fresh.check())
    }
}

/// The relay's community source (`BUZZ_NIP_FI_COMMUNITY_SOURCE`): the
/// static `env` map, or the database resolver.
#[derive(Clone, Copy)]
pub(crate) enum Communities<'a> {
    Env(&'a NipFiCommunities),
    Database(&'a std::sync::Arc<crate::nip_fi_resolver::DatabaseResolver>),
    /// The `database` source with no resolver built: every host is
    /// `authorization_unavailable`.
    Unavailable,
    /// The relay's JWT source, falling back to a virtual-only community at
    /// a Host the JWT source confirms unmapped.
    Relay(&'a crate::state::AppState),
}

impl Communities<'_> {
    /// Resolve the community at the request `Host` — enforce-mode admission
    /// step 1, before any evidence is examined (NIP-FI.md:266-268). Called
    /// once per admission; the returned binding is what verification uses.
    pub(crate) async fn resolve(
        self,
        headers: &HeaderMap,
    ) -> Result<ResolvedCommunity, DenialClass> {
        match self {
            Self::Env(map) => resolve_community(headers, map)
                .map(|binding| ResolvedCommunity::jwt(std::sync::Arc::clone(binding))),
            Self::Database(resolver) => {
                let host = request_host(headers).ok_or(DenialClass::AuthorizationUnavailable)?;
                let (binding, fresh) = resolver.resolve(host).await?;
                Ok(ResolvedCommunity {
                    deadline: AdmissionDeadline(Some(fresh)),
                    ..ResolvedCommunity::jwt(binding)
                })
            }
            Self::Unavailable => Err(DenialClass::AuthorizationUnavailable),
            Self::Relay(state) => {
                let jwt = state.nip_fi_jwt_communities();
                Box::pin(resolve_with_virtual_issuer(jwt, headers, || {
                    VirtualIssuer::lookup(state, headers)
                }))
                .await
            }
        }
    }

    /// Whether a failed [`Communities::resolve`] for `headers` is a
    /// confirmed unmapped Host rather than an unavailable dependency. The
    /// static map has no dependency, so every failure there is unmapped.
    pub(crate) fn confirms_unmapped(self, headers: &HeaderMap) -> bool {
        match self {
            Self::Env(_) => true,
            Self::Database(resolver) => {
                request_host(headers).is_none_or(|host| resolver.confirms_unmapped(host))
            }
            Self::Unavailable => false,
            Self::Relay(state) => state.nip_fi_jwt_communities().confirms_unmapped(headers),
        }
    }
}

/// Resolve the request's community: the JWT source's community, carrying its
/// virtual issuer state only for virtual evidence, or, only at a Host the JWT
/// source confirms unmapped, a virtual-only community. There, virtual
/// evidence with the switch off is `evidence_rejected`, while other requests
/// keep the JWT source's class. An unavailable JWT source never falls back.
async fn resolve_with_virtual_issuer<F, Fut>(
    jwt: Communities<'_>,
    headers: &HeaderMap,
    virtual_issuer: F,
) -> Result<ResolvedCommunity, DenialClass>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = VirtualIssuer>,
{
    let presented = presents_virtual_evidence(headers);
    match jwt.resolve(headers).await {
        Ok(mut community) => {
            if let (true, Issuers::Jwt(_, slot)) = (presented, &mut community.issuers) {
                *slot = virtual_issuer().await;
            }
            Ok(community)
        }
        Err(class) if jwt.confirms_unmapped(headers) => match virtual_issuer().await {
            VirtualIssuer::On(community) => Ok(ResolvedCommunity::virtual_only(community)),
            VirtualIssuer::Off if presented => Err(DenialClass::EvidenceRejected),
            VirtualIssuer::Off => Err(class),
            VirtualIssuer::Unavailable => Err(DenialClass::AuthorizationUnavailable),
        },
        Err(class) => Err(class),
    }
}

/// Whether any evidence field names the `Nostr` scheme, however malformed,
/// repeated or combined. Such a request asked for virtual-issuer admission
/// and must be refused, never served as if it carried no evidence.
pub(crate) fn presents_virtual_evidence(headers: &HeaderMap) -> bool {
    headers
        .get_all(CLIENT_ATTACHED_HEADER)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|field| field.trim_start().split(' ').next() == Some(buzz_auth::VIRTUAL_ISSUER_SCHEME))
}

impl<'a> From<&'a NipFiCommunities> for Communities<'a> {
    fn from(map: &'a NipFiCommunities) -> Self {
        Self::Env(map)
    }
}

/// Extract and verify the attached evidence for `community`: the one seam
/// every HTTP route, the root WebSocket and the audio WebSocket share.
///
/// Transport extraction runs before the verifier-presence check, so a
/// malformed header is `evidence_rejected` even while no verifier exists.
/// A `Nostr` event goes to the community's virtual issuer and never needs
/// the JWT verifier.
pub(crate) fn evaluate_attached_assertion(
    headers: &HeaderMap,
    community: &ResolvedCommunity,
    verifier: Option<&dyn VerifyAssertion>,
) -> Result<VerifiedAssertion, AssertionRejection> {
    match extract_evidence(headers).map_err(AssertionRejection::Transport)? {
        // A virtual-only community has no JWT issuer: Bearer is refused as an
        // unauthorized issuer, before (and whether or not) a verifier exists.
        AttachedEvidence::Jws(token) => match community.jwt_binding() {
            Some(binding) => verifier
                .ok_or(AssertionRejection::VerifierUnavailable)?
                .verify_assertion(token, binding),
            None => Err(VerifierError::UnknownIssuer),
        },
        AttachedEvidence::Event(event) => verify_attached_event(event, community.virtual_issuer()),
    }
    .map_err(AssertionRejection::Verifier)
}

/// Verify a virtual-issuer sign-in event for the community's virtual issuer.
/// A community with no virtual issuer rejects it exactly as it rejects a JWT
/// from an issuer it does not authorize, so "disabled here" is not an oracle.
///
/// The admitted assertion carries the generation of the grant that trusted
/// it: the delegating owner's for an Agent, the signer's for a Client. The
/// verifier trusts only the resolved grant's key, and that key must be the
/// verified principal.
fn verify_attached_event(
    event: &str,
    virtual_issuer: Result<Option<&VirtualCommunity>, DenialClass>,
) -> Result<VerifiedAssertion, VerifierError> {
    let community = match virtual_issuer {
        Err(_) => return Err(VerifierError::KeySourceUnavailable),
        Ok(None) => return Err(VerifierError::UnknownIssuer),
        Ok(Some(community)) => community,
    };
    let keys = community
        .grant
        .iter()
        .filter_map(|(key, _)| nostr::PublicKey::from_slice(key).ok());
    let policy = buzz_auth::VirtualIssuerPolicy::new(community.audience.clone(), keys)
        .map_err(|_| VerifierError::UnknownIssuer)?;
    let assertion = buzz_auth::verify_virtual_issuer_event(event, &policy)?;
    // The policy trusts only the grant's key, so this match cannot fail
    // today; it keeps a wider policy from stamping another key's generation.
    let principal = virtual_principal(&assertion).ok_or(VerifierError::UnknownIssuer)?;
    let (_, generation) = community
        .grant
        .filter(|(key, _)| *key == principal)
        .ok_or(VerifierError::UnknownIssuer)?;
    Ok(assertion.with_grant_generation(generation))
}

/// The key whose grant admits a virtual assertion: the delegating owner of
/// an Agent, else the signing Client.
fn virtual_principal(assertion: &VerifiedAssertion) -> Option<[u8; 32]> {
    assertion
        .owner()
        .or_else(|| assertion.asserted_key())
        .map(|key| key.to_bytes())
}

/// Carry the exact grant from verification to a later committing transaction.
pub(crate) fn captured_grant(
    assertion: &VerifiedAssertion,
) -> Option<buzz_db::nip_fi_virtual::VirtualGrant> {
    Some(buzz_db::nip_fi_virtual::VirtualGrant {
        generation: assertion.grant_generation()?,
        principal: virtual_principal(assertion)?,
    })
}

/// Check before materializing a separately proven NIP-OA link. Client
/// evidence never authorizes an agent, even on its first connection.
pub(crate) fn virtual_owner_conflict(
    assertion: Option<&VerifiedAssertion>,
    has_owner: bool,
) -> bool {
    has_owner && assertion.is_some_and(|a| a.is_virtual_issuer() && a.owner().is_none())
}

/// The admission checks a virtual-issuer assertion owes once its key is
/// paired and bound, the last step before admitting on any transport.
/// `admitted_owner` is the owner the site read for the proven key
/// ([`crate::handlers::auth::admitted_owner`]): self evidence from a key with
/// any owner is refused, so an agent key enters only delegated. Then the
/// grant the assertion captured must still be current in the serving
/// `community`, so a removal committed since resolution admits nothing.
/// Generations come from one sequence, so one captured in another community
/// never matches. `None` admits; a JWT assertion is not governed.
/// [agent-key exclusivity, LiveTrustCurrent]
pub(crate) async fn virtual_admission_denial(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    assertion: &VerifiedAssertion,
    admitted_owner: Option<[u8; 32]>,
) -> Option<DenialClass> {
    if !assertion.is_virtual_issuer() {
        return None;
    }
    let Some(grant) = captured_grant(assertion) else {
        return Some(DenialClass::AuthorizationUnavailable);
    };
    if virtual_owner_conflict(Some(assertion), admitted_owner.is_some()) {
        return Some(DenialClass::AuthorizationDenied);
    }
    match state
        .db
        .nip_fi_virtual_grant_current(
            buzz_db::Scope::Home(community),
            &grant.principal,
            grant.generation,
        )
        .await
    {
        Ok(true) => None,
        Ok(false) => Some(DenialClass::AuthorizationDenied),
        Err(_) => Some(DenialClass::AuthorizationUnavailable),
    }
}

/// The assertion's `nostr_pubkey` claim equals the key the client proved.
/// A claimless assertion never matches. [FI-INV-05]
pub(crate) fn asserted_key_matches(
    assertion: &VerifiedAssertion,
    proven_pubkey: nostr::PublicKey,
) -> bool {
    assertion.asserted_key() == Some(proven_pubkey)
}

/// The deny-set step's refusal, if any (NIP-FI.md, admission step 7):
/// [`DENY_SET_RESTORING`](crate::nip_fi_shadow::DENY_SET_RESTORING)
/// (authorization unavailable) while the deny map is still restoring, else
/// [`DENY_SET`](crate::nip_fi_shadow::DENY_SET) when an active deny entry for
/// `(iss, k)` or, for an agent assertion, `(iss, owner)` covers this
/// assertion's verified signed `iat`; each key is checked independently and
/// either denial wins.
pub(crate) fn assertion_denied(
    deny_map: &impl crate::nip_fi_http::HttpDenyMap,
    assertion: &VerifiedAssertion,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<crate::nip_fi_shadow::WouldDeny> {
    use buzz_auth::DenyStatus;
    // Virtual issuers revoke through grant generations, independently of JWT restore.
    if assertion.is_virtual_issuer() {
        return None;
    }
    let issuer = assertion.identity().issuer();
    // Each key's verdict is one read; an unavailable one wins over a
    // revoked one, so a restore never reports as a revocation.
    let mut refusal = None;
    for key in [assertion.asserted_key(), assertion.owner()]
        .into_iter()
        .flatten()
    {
        match deny_map.deny_status(issuer, &key, assertion.issued_at(), now) {
            DenyStatus::Allowed => {}
            DenyStatus::Denied => refusal = refusal.or(Some(crate::nip_fi_shadow::DENY_SET)),
            DenyStatus::Unavailable => refusal = Some(crate::nip_fi_shadow::DENY_SET_RESTORING),
        }
    }
    refusal.map(|refusal| refusal.by(assertion.asserted_key()))
}

/// The NIP-FI facts a live session is registered under: its admitting issuer,
/// for an agent assertion the verified owner, and the assertion's verified
/// signed `iat`.
#[derive(Clone)]
pub(crate) struct NipFiSession {
    issuer: String,
    owner: Option<[u8; 32]>,
    issued_at: chrono::DateTime<chrono::Utc>,
    /// Grant generation a virtual-issuer admission captured; `None` for JWT.
    grant_generation: Option<i64>,
}

impl NipFiSession {
    /// The verified owner of an agent assertion; `None` for a user's own.
    pub(crate) fn owner(&self) -> Option<[u8; 32]> {
        self.owner
    }

    #[cfg(test)]
    pub(crate) fn new(issuer: impl Into<String>, owner: Option<[u8; 32]>) -> Self {
        Self::issued_at(issuer, owner, chrono::Utc::now())
    }

    #[cfg(test)]
    pub(crate) fn issued_at(
        issuer: impl Into<String>,
        owner: Option<[u8; 32]>,
        issued_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        Self {
            issuer: issuer.into(),
            owner,
            issued_at,
            grant_generation: None,
        }
    }

    /// A virtual-issuer session holding grant `generation`.
    #[cfg(test)]
    pub(crate) fn virtual_for_test(
        issuer: impl Into<String>,
        owner: Option<[u8; 32]>,
        generation: i64,
    ) -> Self {
        Self {
            grant_generation: Some(generation),
            ..Self::new(issuer, owner)
        }
    }

    pub(crate) fn from_assertion(assertion: &VerifiedAssertion) -> Self {
        Self {
            issuer: assertion.identity().issuer().to_owned(),
            owner: assertion.owner().map(|owner| owner.to_bytes()),
            issued_at: assertion.issued_at(),
            grant_generation: assertion.grant_generation(),
        }
    }

    /// The virtual-issuer grant this session holds, as `(issuer, principal,
    /// generation)`: the principal is the recorded owner of an agent, else the
    /// session's own `proven` key. `None` for a JWT session.
    pub(crate) fn virtual_grant(&self, proven: &[u8]) -> Option<(&str, [u8; 32], i64)> {
        let generation = self.grant_generation?;
        let principal = match self.owner {
            Some(owner) => owner,
            None => proven.try_into().ok()?,
        };
        Some((self.issuer.as_str(), principal, generation))
    }

    /// An admin disconnect of `(issuer, target)` with close `scope` reaches
    /// this session when its proven key or its recorded owner is `target`
    /// and `scope` covers the session's verified `iat`.  The one close
    /// predicate for every socket registry and shadow accounting.
    pub(crate) fn matches(
        &self,
        issuer: &str,
        proven: &[u8],
        target: &[u8],
        scope: buzz_auth::DenyScope,
    ) -> bool {
        self.issuer == issuer
            && scope.covers(self.issued_at)
            && (proven == target || self.owner.is_some_and(|owner| owner[..] == *target))
    }
}

// ── Transport extraction ──────────────────────────────────────────────────────

/// The credential in a well-formed `Nostr-Federated-Identity` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachedEvidence<'a> {
    /// `Bearer <compact-JWS>`: an issuer-minted assertion.
    Jws(&'a str),
    /// `Nostr <base64 event>`: a virtual-issuer sign-in event, still encoded.
    Event(&'a str),
}

/// Extract the single credential from the `Nostr-Federated-Identity` header.
///
/// Rejects all forms the spec prohibits:
/// - Absent → `MissingEvidence`
/// - Repeated (multiple header values) → `EvidenceRejected`
/// - Comma-combined (`,` in a single value) → `EvidenceRejected`
/// - A scheme other than exactly `Bearer` or `Nostr` → `EvidenceRejected`
/// - Empty after the scheme → `EvidenceRejected`
/// - Whitespace in the credential (after scheme) → `EvidenceRejected`
///
/// [FI-TRACE-TRANSPORT-CLOSED]
pub(crate) fn extract_evidence(headers: &HeaderMap) -> Result<AttachedEvidence<'_>, DenialClass> {
    let mut values = headers.get_all(CLIENT_ATTACHED_HEADER).iter();
    let first = match values.next() {
        Some(v) => v,
        None => return Err(DenialClass::MissingEvidence),
    };
    // Repeated header fields deny. [FI-TRACE-TRANSPORT-CLOSED]
    if values.next().is_some() {
        return Err(DenialClass::EvidenceRejected);
    }
    let raw = first.to_str().map_err(|_| DenialClass::EvidenceRejected)?;
    // Comma-combined values deny.
    if raw.contains(',') {
        return Err(DenialClass::EvidenceRejected);
    }
    let (scheme, credential) = raw.split_once(' ').ok_or(DenialClass::EvidenceRejected)?;
    // Empty or whitespace-containing credential denies.
    if credential.is_empty() || credential.contains(ascii_whitespace) {
        return Err(DenialClass::EvidenceRejected);
    }
    match scheme {
        "Bearer" => Ok(AttachedEvidence::Jws(credential)),
        buzz_auth::VIRTUAL_ISSUER_SCHEME => Ok(AttachedEvidence::Event(credential)),
        _ => Err(DenialClass::EvidenceRejected),
    }
}

/// [`extract_evidence`] restricted to `Bearer`, for the admin disconnect
/// command JWT: a `Nostr` event carries no command authority.
pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Result<&str, DenialClass> {
    match extract_evidence(headers)? {
        AttachedEvidence::Jws(token) => Ok(token),
        AttachedEvidence::Event(_) => Err(DenialClass::EvidenceRejected),
    }
}

fn ascii_whitespace(c: char) -> bool {
    c.is_ascii_whitespace()
}

// ── HTTP denial response ──────────────────────────────────────────────────────

/// Build the exact HTTP denial response for the given class.
///
/// The response contract is fixed by NIP-FI.md rejection table:
/// - Status, Content-Type, WWW-Authenticate (for 401), and body bytes are the
///   closed contract.  No other fields are added that depend on the private
///   condition. [FI-TRACE-DENIAL-ORACLE]
pub(crate) fn http_denial(class: DenialClass) -> Response<Body> {
    // Every status and header value is a fixed constant, so the fallbacks are
    // unreachable; they keep the response a denial rather than panicking.
    let status =
        StatusCode::from_u16(class.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder()
        .status(status)
        .header("Content-Type", class.content_type());
    if let Some(challenge) = class.www_authenticate() {
        builder = builder.header("WWW-Authenticate", challenge);
    }
    builder
        .body(Body::from(class.http_body()))
        .unwrap_or_else(|_| status.into_response())
}

/// Response extension on an enforce denial for a request Host confirmed to
/// map to no community. The HTTP trace layer reads it to treat the denial as
/// an expected rejection, not a server failure. It never reaches the wire.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UnresolvedHost;

/// [`http_denial`] for a failed community resolution: the same wire
/// response, marked with [`UnresolvedHost`] only when `communities` confirms
/// the Host is unmapped. A resolver outage stays an unmarked server failure.
pub(crate) fn community_denial(
    communities: Communities<'_>,
    headers: &HeaderMap,
    class: DenialClass,
) -> Response<Body> {
    let mut response = http_denial(class);
    if communities.confirms_unmapped(headers) {
        response.extensions_mut().insert(UnresolvedHost);
    }
    response
}

/// Fixtures for tests that drive an enforce-mode adapter against one mapped
/// community.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::nip_fi_config::NipFiCommunities;

    /// The test community's Host and canonical URI.
    pub(crate) const TEST_HOST: &str = "relay.example";
    pub(crate) const TEST_COMMUNITY_URI: &str = "https://relay.example";

    /// The issuer and key ID of [`assertion_signing_key`].
    pub(crate) const TEST_ISSUER: &str = "https://issuer.example";
    pub(crate) const TEST_KID: &str = "test-key-1";

    /// Ephemeral signing material shared by the test signer and verifier.
    /// Never persist a private key fixture in source or on disk.
    pub(crate) fn assertion_signing_key(
    ) -> &'static (jsonwebtoken::EncodingKey, jsonwebtoken::jwk::JwkSet) {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
        static KEY: std::sync::OnceLock<(jsonwebtoken::EncodingKey, jsonwebtoken::jwk::JwkSet)> =
            std::sync::OnceLock::new();
        KEY.get_or_init(|| {
            let rng = ring::rand::SystemRandom::new();
            let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
            let der = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).expect("generate test key");
            let pair = EcdsaKeyPair::from_pkcs8(algorithm, der.as_ref(), &rng)
                .expect("parse generated test key");
            // P-256 public keys use uncompressed SEC1: 0x04 || x || y.
            let public = pair.public_key().as_ref();
            assert_eq!(public.len(), 65);
            assert_eq!(public[0], 4);
            let jwks = serde_json::from_value(serde_json::json!({
                "keys": [{
                    "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256",
                    "kid": TEST_KID,
                    "x": URL_SAFE_NO_PAD.encode(&public[1..33]),
                    "y": URL_SAFE_NO_PAD.encode(&public[33..65])
                }]
            }))
            .expect("valid generated JWKS");
            (jsonwebtoken::EncodingKey::from_ec_der(der.as_ref()), jwks)
        })
    }

    /// The real verifier trusting [`assertion_signing_key`] for [`TEST_ISSUER`]
    /// at [`TEST_COMMUNITY_URI`], under `token_class`.
    pub(crate) fn assertion_verifier(
        token_class: buzz_auth::TokenClass,
    ) -> buzz_auth::FederatedAssertionVerifier<buzz_auth::StaticIssuerKeySource> {
        use buzz_auth::{
            AssertionKeySet, FederatedAssertionVerifier, FreshnessClass, IssuerPolicy,
            IssuerRegistry, StaticIssuerKeySource,
        };
        use jsonwebtoken::Algorithm;

        let jwks = assertion_signing_key().1.clone();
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
            vec![TEST_COMMUNITY_URI.to_owned()],
            token_class,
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
        FederatedAssertionVerifier::new(registry, StaticIssuerKeySource::new([key_set]))
    }

    /// An `at+jwt` token class whose resource-owner subjects carry
    /// `sub_type: "user"`.
    pub(crate) fn at_jwt_class() -> buzz_auth::TokenClass {
        buzz_auth::TokenClass::AccessTokenAtJwt {
            subject_class: buzz_auth::SubjectClassContract::new(
                "sub_type".to_owned(),
                vec!["user".to_owned()],
                vec!["client".to_owned()],
                buzz_auth::ClientSubjectPosture::Reject,
            )
            .expect("valid subject class"),
        }
    }

    /// Sign an assertion with an explicit `typ` and raw `nostr_owner_pubkey`.
    /// It also carries claims satisfying [`at_jwt_class`] (`client_id`,
    /// resource-owner `sub_type`), so under an `at+jwt` policy only `typ`
    /// decides; dedicated policies ignore them.
    pub(crate) fn sign_assertion(
        typ: &str,
        pubkey_hex: &str,
        owner: Option<serde_json::Value>,
    ) -> String {
        use jsonwebtoken::{Algorithm, Header};
        let now = chrono::Utc::now().timestamp();
        let mut claims = serde_json::json!({
            "iss": TEST_ISSUER,
            "aud": TEST_COMMUNITY_URI,
            "iat": now,
            "exp": now + 600,
            "sub": "test-subject",
            "nostr_pubkey": pubkey_hex,
            "client_id": "test-client",
            "sub_type": "user",
        });
        if let Some(owner) = owner {
            claims[buzz_auth::NOSTR_OWNER_PUBKEY_CLAIM] = owner;
        }
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(TEST_KID.to_owned());
        header.typ = Some(typ.to_owned());
        let key = &assertion_signing_key().0;
        jsonwebtoken::encode(&header, &claims, key).expect("sign assertion")
    }

    /// One community at [`TEST_COMMUNITY_URI`] authorizing `issuers`.
    pub(crate) fn communities_for(issuers: &[&str]) -> NipFiCommunities {
        NipFiCommunities::for_test(TEST_COMMUNITY_URI, issuers)
    }

    /// The test community authorizing a placeholder issuer, for verifier
    /// doubles that ignore the binding.
    pub(crate) fn communities() -> NipFiCommunities {
        communities_for(&["https://issuer.test"])
    }

    /// Every issuer the crate's enforce-mode fixtures configure.
    const FIXTURE_ISSUERS: &[&str] = &[
        "https://issuer.example",
        "https://issuer.test",
        "https://idp.test.example.com",
        "https://idp-b.test.example.com",
        "https://nip-fi-deny-test.example.com",
        "https://git-pack-test.issuer.invalid",
        "https://nip-fi-settings-test.invalid",
    ];

    /// One community expecting `aud`, authorizing every fixture issuer, and
    /// served at every Host — for handler fixtures on per-test unique Hosts.
    pub(crate) fn any_host(aud: &str) -> NipFiCommunities {
        NipFiCommunities::for_test_any_host(aud, FIXTURE_ISSUERS)
    }

    /// The binding a fixture community expecting `aud` presents.
    pub(crate) fn binding(aud: &str) -> CommunityBinding {
        (**any_host(aud).resolve(TEST_HOST).expect("served")).clone()
    }

    /// Request headers addressed to [`TEST_HOST`].
    pub(crate) fn host_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static(TEST_HOST),
        );
        headers
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::communities;
    use super::*;
    use axum::http::HeaderValue;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn community() -> ResolvedCommunity {
        ResolvedCommunity::jwt(std::sync::Arc::clone(
            communities()
                .resolve(super::test_support::TEST_HOST)
                .expect("mapped"),
        ))
    }

    /// An agent assertion for `agent` owned by `owner`, from `test-issuer`.
    fn agent_assertion(agent: nostr::PublicKey, owner: nostr::PublicKey) -> VerifiedAssertion {
        VerifiedAssertion::for_test(
            Some(agent),
            vec![chrono::Utc::now() + chrono::Duration::seconds(300)],
        )
        .with_owner_for_test(owner)
    }

    fn deny_map_denying(key: &nostr::PublicKey) -> buzz_auth::NipFiDenyMap {
        let map = buzz_auth::NipFiDenyMap::new(
            16,
            vec![buzz_auth::IssuerCapacity {
                issuer: "test-issuer".to_owned(),
                capacity: 16,
            }],
        );
        let now = chrono::Utc::now();
        map.merge_cross_pod_deny(
            "test-issuer",
            key,
            now + chrono::Duration::seconds(60),
            || now,
        );
        map
    }

    #[test]
    fn a_restoring_deny_map_refuses_as_unavailable_not_revoked() {
        let key = nostr::Keys::generate().public_key();
        let assertion = agent_assertion(key, nostr::Keys::generate().public_key());
        let now = chrono::Utc::now();
        let map = deny_map_denying(&key);
        map.begin_restore();
        let refusal = assertion_denied(&map, &assertion, now).expect("restoring refuses");
        assert_eq!(
            refusal.class,
            buzz_auth::DenialClass::AuthorizationUnavailable
        );
        let generation = map.begin_restore();
        assert!(map.finish_restore(generation));
        let refusal = assertion_denied(&map, &assertion, now).expect("active entry refuses");
        assert_eq!(refusal.class, buzz_auth::DenialClass::AuthorizationDenied);
    }

    /// Starts a restore right after its first lookup: a check that spans a
    /// restore's start.
    struct RestoresDuringCheck(buzz_auth::NipFiDenyMap);

    impl crate::nip_fi_http::sealed::Sealed for RestoresDuringCheck {}
    impl crate::nip_fi_http::HttpDenyMap for RestoresDuringCheck {
        fn is_denied(
            &self,
            _: &str,
            _: &nostr::PublicKey,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> bool {
            unreachable!("admission reads deny_status only")
        }

        fn deny_status(
            &self,
            issuer: &str,
            pubkey: &nostr::PublicKey,
            issued_at: chrono::DateTime<chrono::Utc>,
            now: chrono::DateTime<chrono::Utc>,
        ) -> buzz_auth::DenyStatus {
            let status = self.0.deny_status(issuer, pubkey, issued_at, now);
            self.0.begin_restore();
            status
        }
    }

    #[test]
    fn a_restore_starting_during_the_check_refuses_as_unavailable() {
        let (agent, owner) = (
            nostr::Keys::generate().public_key(),
            nostr::Keys::generate().public_key(),
        );
        let assertion = agent_assertion(agent, owner);
        let now = chrono::Utc::now();
        for revoked in [agent, nostr::Keys::generate().public_key()] {
            let map = RestoresDuringCheck(deny_map_denying(&revoked));
            let refusal = assertion_denied(&map, &assertion, now).expect("refused");
            assert_eq!(
                refusal.class,
                buzz_auth::DenialClass::AuthorizationUnavailable,
                "never reported as a revocation"
            );
        }
    }

    #[test]
    fn deny_entry_for_the_owner_denies_its_agent_assertion() {
        let agent = nostr::Keys::generate().public_key();
        let owner = nostr::Keys::generate().public_key();
        let unrelated = nostr::Keys::generate().public_key();
        let assertion = agent_assertion(agent, owner);
        let now = chrono::Utc::now();
        assert!(assertion_denied(&deny_map_denying(&owner), &assertion, now).is_some());
        assert!(assertion_denied(&deny_map_denying(&agent), &assertion, now).is_some());
        assert!(assertion_denied(&deny_map_denying(&unrelated), &assertion, now).is_none());
    }

    fn deny_map_with(
        key: &nostr::PublicKey,
        entry: buzz_auth::DenyEntry,
    ) -> buzz_auth::NipFiDenyMap {
        let map = deny_map_denying(&nostr::Keys::generate().public_key());
        map.merge_cross_pod_deny("test-issuer", key, entry, chrono::Utc::now);
        map
    }

    #[test]
    fn cutoff_deny_refuses_old_agent_tokens_and_admits_fresh_ones() {
        let (agent, owner) = (
            nostr::Keys::generate().public_key(),
            nostr::Keys::generate().public_key(),
        );
        let now = chrono::Utc::now();
        let c = now.timestamp();
        let map = deny_map_with(
            &agent,
            buzz_auth::DenyEntry {
                until: now + chrono::Duration::seconds(60),
                scope: buzz_auth::DenyScope::IssuedThrough(c),
            },
        );
        let issued = |secs| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let old = agent_assertion(agent, owner).with_issued_at_for_test(issued(c));
        let fresh = agent_assertion(agent, owner).with_issued_at_for_test(issued(c + 1));
        assert!(assertion_denied(&map, &old, now).is_some());
        assert!(assertion_denied(&map, &fresh, now).is_none());
    }

    #[test]
    fn owner_whole_key_deny_still_blocks_a_fresh_agent_token() {
        let (agent, owner) = (
            nostr::Keys::generate().public_key(),
            nostr::Keys::generate().public_key(),
        );
        let now = chrono::Utc::now();
        let map = deny_map_with(
            &owner,
            buzz_auth::DenyEntry::whole_key(now + chrono::Duration::seconds(60)),
        );
        map.merge_cross_pod_deny(
            "test-issuer",
            &agent,
            buzz_auth::DenyEntry {
                until: now + chrono::Duration::seconds(60),
                scope: buzz_auth::DenyScope::IssuedThrough(now.timestamp() - 10),
            },
            || now,
        );
        let fresh = agent_assertion(agent, owner).with_issued_at_for_test(now);
        assert!(
            assertion_denied(&map, &fresh, now).is_some(),
            "either denial wins"
        );
    }

    #[test]
    fn close_predicate_skips_sessions_issued_after_the_cutoff() {
        let (agent, owner) = ([1u8; 32], [2u8; 32]);
        let issued = |secs| chrono::DateTime::from_timestamp(secs, 0).unwrap();
        let old = NipFiSession::issued_at("test-issuer", Some(owner), issued(100));
        let fresh = NipFiSession::issued_at("test-issuer", Some(owner), issued(101));
        let scope = buzz_auth::DenyScope::IssuedThrough(100);
        for target in [agent, owner] {
            assert!(old.matches("test-issuer", &agent, &target, scope));
            assert!(!fresh.matches("test-issuer", &agent, &target, scope));
            assert!(fresh.matches(
                "test-issuer",
                &agent,
                &target,
                buzz_auth::DenyScope::WholeKey
            ));
        }
    }

    #[test]
    fn owner_deny_entry_does_not_reach_an_ownerless_assertion() {
        let key = nostr::Keys::generate().public_key();
        let other = nostr::Keys::generate().public_key();
        let assertion = VerifiedAssertion::for_test(
            Some(key),
            vec![chrono::Utc::now() + chrono::Duration::seconds(300)],
        );
        assert!(
            assertion_denied(&deny_map_denying(&other), &assertion, chrono::Utc::now()).is_none()
        );
    }

    #[test]
    fn session_matches_disconnect_of_its_key_or_owner_under_its_issuer() {
        let (agent, owner, other) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let session = NipFiSession::new("test-issuer", Some(owner));
        assert!(session.matches(
            "test-issuer",
            &agent,
            &agent,
            buzz_auth::DenyScope::WholeKey
        ));
        assert!(session.matches(
            "test-issuer",
            &agent,
            &owner,
            buzz_auth::DenyScope::WholeKey
        ));
        assert!(!session.matches(
            "test-issuer",
            &agent,
            &other,
            buzz_auth::DenyScope::WholeKey
        ));
        assert!(!session.matches(
            "other-issuer",
            &agent,
            &owner,
            buzz_auth::DenyScope::WholeKey
        ));
        let human = NipFiSession::new("test-issuer", None);
        assert!(!human.matches(
            "test-issuer",
            &agent,
            &owner,
            buzz_auth::DenyScope::WholeKey
        ));
    }

    /// Verifier returning a fixed result and counting calls.
    ///
    /// Lives here, next to the shared evaluator, so the crate has one NIP-FI
    /// verifier fixture. Shared with the `nip_fi_http`, `nip_fi_upgrade`, and
    /// `router` tests.
    pub(crate) struct ScriptedVerifier {
        result: Result<Option<nostr::PublicKey>, VerifierError>,
        calls: AtomicUsize,
    }

    impl ScriptedVerifier {
        /// A verifier that answers every call with `result`, where `Ok(key)`
        /// becomes an assertion for `key` expiring in an hour.
        pub(crate) fn new(result: Result<Option<nostr::PublicKey>, VerifierError>) -> Self {
            Self {
                result,
                calls: AtomicUsize::new(0),
            }
        }

        /// How many times `verify_assertion` has run.
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl VerifyAssertion for ScriptedVerifier {
        fn verify_assertion(
            &self,
            _token: &str,
            _community: &CommunityBinding,
        ) -> Result<VerifiedAssertion, VerifierError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.map(|key| {
                VerifiedAssertion::for_test(
                    key,
                    vec![chrono::Utc::now() + chrono::Duration::hours(1)],
                )
            })
        }
    }

    fn headers(value: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(CLIENT_ATTACHED_HEADER, HeaderValue::from_static(value));
        h
    }

    #[test]
    fn missing_header_is_transport_missing_evidence() {
        let v = ScriptedVerifier::new(Ok(None));
        assert_eq!(
            evaluate_attached_assertion(&HeaderMap::new(), &community(), Some(&v)).unwrap_err(),
            AssertionRejection::Transport(DenialClass::MissingEvidence)
        );
    }

    #[test]
    fn transport_rejection_precedes_missing_verifier() {
        // A comma-joined value is otherwise well-formed, so only the comma
        // check separates it from the missing-verifier outcome.
        for value in ["junk", "Bearer a.b.c,d.e.f"] {
            let err = evaluate_attached_assertion(&headers(value), &community(), None).unwrap_err();
            assert_eq!(
                err,
                AssertionRejection::Transport(DenialClass::EvidenceRejected),
                "{value}"
            );
        }
    }

    #[test]
    fn missing_verifier_is_authorization_unavailable() {
        let err =
            evaluate_attached_assertion(&headers("Bearer a.b.c"), &community(), None).unwrap_err();
        assert_eq!(err, AssertionRejection::VerifierUnavailable);
        assert_eq!(err.denial_class(), DenialClass::AuthorizationUnavailable);
    }

    #[test]
    fn verifier_error_keeps_its_denial_class() {
        for err in [
            VerifierError::KeySourceUnavailable,
            VerifierError::InvalidSignatureOrClaims,
        ] {
            let v = ScriptedVerifier::new(Err(err));
            let rejection =
                evaluate_attached_assertion(&headers("Bearer a.b.c"), &community(), Some(&v))
                    .unwrap_err();
            assert_eq!(rejection, AssertionRejection::Verifier(err));
            assert_eq!(rejection.denial_class(), err.denial_class());
        }
    }

    #[test]
    fn evidence_schemes_are_closed_and_case_exact() {
        assert_eq!(
            extract_evidence(&headers("Bearer a.b.c")),
            Ok(AttachedEvidence::Jws("a.b.c"))
        );
        assert_eq!(
            extract_evidence(&headers("Nostr eyJ9")),
            Ok(AttachedEvidence::Event("eyJ9"))
        );
        for value in [
            "nostr eyJ9",
            "NOSTR eyJ9",
            "bearer a.b.c",
            "Basic a.b.c",
            "Nostr",
            "Nostr ",
            "Nostr  eyJ9",
            "Nostr eyJ9 x",
            "Nostr eyJ9,Bearer a.b.c",
            "Bearer a.b.c,Nostr eyJ9",
            " Nostr eyJ9",
        ] {
            assert_eq!(
                extract_evidence(&headers(value)),
                Err(DenialClass::EvidenceRejected),
                "{value:?}"
            );
        }
        let mut repeated = headers("Nostr eyJ9");
        repeated.append(
            CLIENT_ATTACHED_HEADER,
            HeaderValue::from_static("Bearer a.b.c"),
        );
        assert_eq!(
            extract_evidence(&repeated),
            Err(DenialClass::EvidenceRejected)
        );
    }

    #[test]
    fn command_bearer_refuses_a_nostr_event() {
        assert_eq!(extract_bearer_token(&headers("Bearer a.b.c")), Ok("a.b.c"));
        assert_eq!(
            extract_bearer_token(&headers("Nostr eyJ9")),
            Err(DenialClass::EvidenceRejected)
        );
    }

    #[test]
    fn event_bypasses_the_jwt_verifier_and_rejects_without_a_virtual_issuer() {
        let v = ScriptedVerifier::new(Ok(Some(nostr::Keys::generate().public_key())));
        for verifier in [Some(&v as &dyn VerifyAssertion), None] {
            assert_eq!(
                evaluate_attached_assertion(&headers("Nostr eyJ9"), &community(), verifier)
                    .unwrap_err(),
                AssertionRejection::Verifier(VerifierError::UnknownIssuer)
            );
        }
        assert_eq!(v.calls(), 0);
    }

    fn virtual_community(audience: &str) -> VirtualCommunity {
        VirtualCommunity {
            community: buzz_core::CommunityId::from_uuid(uuid::Uuid::from_u128(7)),
            audience: audience.to_owned(),
            grant: None,
        }
    }

    // A virtual-only community authorizes no JWT issuer, so Bearer evidence
    // there is an unknown issuer and never reaches the JWT verifier, which
    // would otherwise be asked to verify against a binding that does not
    // exist. Mutation: dispatching Bearer to the verifier admits its key.
    #[test]
    fn virtual_only_community_refuses_bearer_before_the_jwt_verifier() {
        let community = ResolvedCommunity::virtual_only(virtual_community("https://v.example"));
        let v = ScriptedVerifier::new(Ok(Some(nostr::Keys::generate().public_key())));
        for verifier in [Some(&v as &dyn VerifyAssertion), None] {
            let rejection =
                evaluate_attached_assertion(&headers("Bearer a.b.c"), &community, verifier)
                    .unwrap_err();
            assert_eq!(
                rejection,
                AssertionRejection::Verifier(VerifierError::UnknownIssuer)
            );
            assert_eq!(rejection.denial_class(), DenialClass::EvidenceRejected);
        }
        assert_eq!(v.calls(), 0);
        assert!(community.jwt_binding().is_none());
        assert_eq!(
            community.virtual_issuer(),
            Ok(Some(&virtual_community("https://v.example")))
        );
        assert_eq!(
            community.shadow_label(),
            metrics::SharedString::const_str(crate::nip_fi_shadow::BOUND)
        );
    }

    mod relay_resolution {
        use super::super::*;
        use super::{headers, virtual_community};

        const AUD: &str = "https://virtual.example.org";

        fn at(host: &'static str, evidence: &'static str) -> HeaderMap {
            let mut h = headers(evidence);
            h.insert(
                axum::http::header::HOST,
                axum::http::HeaderValue::from_static(host),
            );
            h
        }

        async fn resolve(
            jwt: &NipFiCommunities,
            headers: &HeaderMap,
            virtual_issuer: VirtualIssuer,
        ) -> Result<ResolvedCommunity, DenialClass> {
            resolve_with_virtual_issuer(jwt.into(), headers, || async { virtual_issuer }).await
        }

        // An event at a Host the JWT source confirms unmapped resolves to a
        // virtual-only community of the bound tenant; with the switch off or
        // the lookup failed it does not. Mutation: dropping the fallback, or
        // treating `Unavailable` as `Off`.
        #[tokio::test]
        async fn confirmed_jwt_miss_falls_back_only_to_an_enabled_virtual_issuer() {
            let jwt = NipFiCommunities::default();
            let h = at("virtual.example.org", "Nostr eyJ9");
            let community = resolve(&jwt, &h, VirtualIssuer::On(virtual_community(AUD)))
                .await
                .expect("virtual-only");
            assert!(community.jwt_binding().is_none());
            assert_eq!(community.virtual_issuer().unwrap().unwrap().audience, AUD);
            assert_eq!(
                resolve(&jwt, &h, VirtualIssuer::Unavailable).await.err(),
                Some(DenialClass::AuthorizationUnavailable)
            );
        }

        // A JWT resolver that cannot answer confirms nothing, so an event
        // there never reaches the virtual issuer. Mutation: falling back on
        // any JWT error admits through an outage.
        #[tokio::test]
        async fn unavailable_jwt_source_never_falls_back() {
            let h = at("virtual.example.org", "Nostr eyJ9");
            let result = resolve_with_virtual_issuer(Communities::Unavailable, &h, || async {
                VirtualIssuer::On(virtual_community(AUD))
            })
            .await;
            assert_eq!(result.err(), Some(DenialClass::AuthorizationUnavailable));
        }

        // A JWT-bound community keeps its binding for Bearer and carries its
        // virtual issuer state for events; an unavailable lookup makes an
        // event `authorization_unavailable`, never an unknown issuer.
        #[tokio::test]
        async fn jwt_community_carries_its_virtual_issuer_state() {
            let aud = "https://jwt.example.org";
            let jwt = NipFiCommunities::for_test_any_host(aud, &["https://issuer.test"]);
            let h = at("jwt.example.org", "Nostr eyJ9");
            let community = resolve(&jwt, &h, VirtualIssuer::On(virtual_community(aud)))
                .await
                .unwrap();
            assert!(community.jwt_binding().is_some());
            assert_eq!(community.virtual_issuer().unwrap().unwrap().audience, aud);

            let community = resolve(&jwt, &h, VirtualIssuer::Unavailable).await.unwrap();
            assert_eq!(
                community.virtual_issuer(),
                Err(DenialClass::AuthorizationUnavailable)
            );
            let rejection = evaluate_attached_assertion(&h, &community, None).unwrap_err();
            assert_eq!(
                rejection.denial_class(),
                DenialClass::AuthorizationUnavailable
            );
            let community = resolve(&jwt, &h, VirtualIssuer::Off).await.unwrap();
            assert_eq!(community.virtual_issuer(), Ok(None));
        }

        #[tokio::test]
        async fn missing_and_bearer_evidence_resolve_virtual_only_on_a_confirmed_miss() {
            let mapped = NipFiCommunities::for_test_any_host(AUD, &["https://issuer.test"]);
            let unmapped = NipFiCommunities::default();
            let mut missing = HeaderMap::new();
            missing.insert(
                axum::http::header::HOST,
                "virtual.example.org".parse().unwrap(),
            );
            for h in [missing, at("virtual.example.org", "Bearer a.b.c")] {
                let bound = resolve_with_virtual_issuer((&mapped).into(), &h, || async {
                    panic!("mapped JWT request must skip virtual lookup")
                })
                .await
                .unwrap();
                assert!(bound.jwt_binding().is_some());
                let community = resolve(&unmapped, &h, VirtualIssuer::On(virtual_community(AUD)))
                    .await
                    .unwrap();
                assert!(community.jwt_binding().is_none());
                assert_eq!(community.virtual_issuer().unwrap().unwrap().audience, AUD);
            }
        }

        // At a confirmed-unmapped Host with the switch off, virtual evidence
        // is refused as evidence; anything else keeps the JWT source's class.
        // Mutation: returning the JWT class serves an Off-mode carrier.
        #[tokio::test]
        async fn disabled_virtual_issuer_refuses_only_virtual_evidence() {
            let jwt = NipFiCommunities::default();
            for (evidence, expected) in [
                ("Nostr eyJ9", Some(DenialClass::EvidenceRejected)),
                ("Nostr %%%", Some(DenialClass::EvidenceRejected)),
                (
                    "Bearer a.b.c",
                    resolve_community(&at("v.example.org", "x"), &jwt).err(),
                ),
            ] {
                let h = at("v.example.org", evidence);
                assert_eq!(
                    resolve(&jwt, &h, VirtualIssuer::Off).await.err(),
                    expected,
                    "{evidence}"
                );
            }
        }

        // Any field naming the Nostr scheme counts, however malformed, so
        // a damaged carrier is refused instead of treated as absent.
        #[test]
        fn virtual_evidence_is_any_nostr_scheme_field() {
            for (fields, expected) in [
                (&["Nostr eyJ9"][..], true),
                (&["Nostr %%%"], true),
                (&["Bearer a.b.c, Nostr x"], true),
                (&["Nostr eyJ9, Bearer x"], true),
                (&["Bearer a.b.c", "Nostr x"], true),
                (&["Bearer a.b.c"], false),
                (&["nostr x"], false),
                (&["NostrX"], false),
            ] {
                let mut h = HeaderMap::new();
                for field in fields {
                    h.append(CLIENT_ATTACHED_HEADER, field.parse().unwrap());
                }
                assert_eq!(presents_virtual_evidence(&h), expected, "{fields:?}");
            }
            assert!(!presents_virtual_evidence(&HeaderMap::new()));
        }
    }

    mod virtual_verification {
        use super::super::*;
        use nostr::Keys;

        const AUD: &str = "https://virtual.example.org";

        fn community(grant: Option<(&Keys, i64)>) -> ResolvedCommunity {
            ResolvedCommunity::virtual_only(VirtualCommunity {
                community: buzz_core::CommunityId::from_uuid(uuid::Uuid::from_u128(7)),
                audience: AUD.to_owned(),
                grant: grant.map(|(k, g)| (k.public_key().to_bytes(), g)),
            })
        }

        fn now() -> u64 {
            chrono::Utc::now().timestamp() as u64
        }

        fn self_header(keys: &Keys) -> HeaderMap {
            let event = buzz_auth::build_self_virtual_assertion_event(keys, AUD, now(), now() + 60)
                .unwrap();
            let value = buzz_auth::encode_virtual_assertion_header(&event).unwrap();
            let mut h = HeaderMap::new();
            h.insert(CLIENT_ATTACHED_HEADER, value.parse().unwrap());
            h
        }

        fn delegated_header(agent: &Keys, owner: &Keys) -> HeaderMap {
            let event = buzz_auth::build_delegated_virtual_assertion_event(
                agent,
                owner,
                AUD,
                now(),
                now() + 60,
                &buzz_auth::default_delegation_conditions(now() + 3600),
            )
            .unwrap();
            let value = buzz_auth::encode_virtual_assertion_header(&event).unwrap();
            let mut h = HeaderMap::new();
            h.insert(CLIENT_ATTACHED_HEADER, value.parse().unwrap());
            h
        }

        #[test]
        fn virtual_grants_do_not_depend_on_jwt_restore() {
            let client = Keys::generate();
            let c = community(Some((&client, 41)));
            let assertion = evaluate_attached_assertion(&self_header(&client), &c, None).unwrap();
            let map = super::deny_map_denying(&client.public_key());
            map.begin_restore();
            assert!(assertion_denied(&map, &assertion, chrono::Utc::now()).is_none());
        }

        // A listed signer is admitted as itself and captures its own grant's
        // generation; a signer presented with another key's grant is an
        // unknown issuer. Mutations: stamping a constant generation, or
        // trusting a key other than the resolved grant's.
        #[test]
        fn self_evidence_captures_the_signers_generation() {
            let client = Keys::generate();
            let c = community(Some((&client, 41)));
            let assertion = evaluate_attached_assertion(&self_header(&client), &c, None).unwrap();
            assert!(assertion.is_virtual_issuer());
            assert_eq!(assertion.owner(), None);
            assert_eq!(assertion.asserted_key(), Some(client.public_key()));
            assert_eq!(assertion.grant_generation(), Some(41));
            assert_eq!(
                assertion.identity().issuer(),
                buzz_auth::virtual_issuer_id(AUD)
            );

            let stranger = Keys::generate();
            assert_eq!(
                evaluate_attached_assertion(&self_header(&stranger), &c, None).unwrap_err(),
                AssertionRejection::Verifier(VerifierError::UnknownIssuer)
            );
        }

        // A delegated agent is admitted under its listed owner's grant and
        // needs no listing of its own; an unlisted owner is refused even
        // when the agent key is listed. Mutation: keying the generation on
        // the agent instead of the owner.
        #[test]
        fn delegated_evidence_captures_the_owners_generation() {
            let agent = Keys::generate();
            let owner = Keys::generate();
            let c = community(Some((&owner, 7)));
            let assertion =
                evaluate_attached_assertion(&delegated_header(&agent, &owner), &c, None).unwrap();
            assert_eq!(assertion.owner(), Some(owner.public_key()));
            assert_eq!(assertion.asserted_key(), Some(agent.public_key()));
            assert_eq!(assertion.grant_generation(), Some(7));
            let grant = captured_grant(&assertion).unwrap();
            assert_eq!(grant.principal, owner.public_key().to_bytes());
            assert_eq!(grant.generation, 7);

            let c = community(Some((&agent, 9)));
            assert!(
                evaluate_attached_assertion(&delegated_header(&agent, &owner), &c, None).is_err()
            );
        }

        // Resolution reads only the grant that could admit the carrier: a
        // delegation's owner, else the signer; no key for a malformed one.
        // Mutation: choosing the signer of a delegated event reads the
        // agent's row, so its owner's grant never admits it.
        #[test]
        fn the_candidate_is_the_owner_else_the_signer() {
            let (client, agent, owner) = (Keys::generate(), Keys::generate(), Keys::generate());
            let carrier = |h: HeaderMap| match extract_evidence(&h) {
                Ok(AttachedEvidence::Event(event)) => {
                    buzz_auth::virtual_assertion_principal(event, AUD)
                }
                other => panic!("event evidence: {other:?}"),
            };
            assert_eq!(carrier(self_header(&client)), Some(client.public_key()));
            assert_eq!(
                carrier(delegated_header(&agent, &owner)),
                Some(owner.public_key())
            );
            assert_eq!(buzz_auth::virtual_assertion_principal("eyJ9", AUD), None);
        }

        // An enabled community with no grants admits nobody, and a JWT
        // community whose virtual issuer is off rejects a valid event as an
        // unknown issuer.
        #[test]
        fn no_grant_admits_nothing() {
            let client = Keys::generate();
            assert_eq!(
                evaluate_attached_assertion(&self_header(&client), &community(None), None)
                    .unwrap_err()
                    .denial_class(),
                DenialClass::EvidenceRejected
            );
            assert_eq!(
                evaluate_attached_assertion(&self_header(&client), &super::community(), None)
                    .unwrap_err(),
                AssertionRejection::Verifier(VerifierError::UnknownIssuer)
            );
        }
    }

    #[test]
    fn asserted_key_matches_only_the_proven_key() {
        let proven = nostr::Keys::generate().public_key();
        let other = nostr::Keys::generate().public_key();
        let at = |k| {
            VerifiedAssertion::for_test(k, vec![chrono::Utc::now() + chrono::Duration::hours(1)])
        };
        assert!(asserted_key_matches(&at(Some(proven)), proven));
        assert!(!asserted_key_matches(&at(Some(other)), proven));
        assert!(!asserted_key_matches(&at(None), proven));
    }

    /// Postgres-backed admission checks for the virtual issuer: the grant
    /// generation an assertion captured and the stored owner decide
    /// [`virtual_admission_denial`]. Shared with `nip_fi_http`'s tests.
    pub(crate) mod postgres_tests {
        use super::*;
        use buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied;
        use buzz_db::Scope;
        use nostr::Keys;

        /// A community with the allowlist enabled, for virtual admission.
        pub(crate) struct Fixture {
            pub(crate) state: std::sync::Arc<crate::state::AppState>,
            pub(crate) community: buzz_core::CommunityId,
            pub(crate) owner: Keys,
            audience: String,
            edits: std::sync::atomic::AtomicU8,
        }

        impl Fixture {
            pub(crate) async fn new(pool: sqlx::PgPool) -> Self {
                use buzz_db::CreateCommunityWithOwnerResult::Created;
                let mut state = crate::state::tests::test_state_with_database_pool(pool).await;
                let exclusive = std::sync::Arc::get_mut(&mut state).expect("exclusive state");
                std::sync::Arc::make_mut(&mut exclusive.config).nip_fi_virtual_issuer = true;
                let owner = Keys::generate();
                let host = format!("fi-admit-{}.example.org", uuid::Uuid::new_v4().simple());
                let Created(community) = state
                    .db
                    .create_community_with_owner(
                        Scope::Fleet,
                        &host,
                        &owner.public_key().to_hex(),
                        &Keys::generate(),
                    )
                    .await
                    .expect("create community")
                    .outcome
                else {
                    panic!("new community should be created");
                };
                let fixture = Self {
                    state,
                    community: community.id,
                    owner,
                    audience: format!("https://{host}"),
                    edits: Default::default(),
                };
                fixture.set_enabled(&host, true).await;
                fixture
            }

            fn scope(&self) -> Scope {
                Scope::Home(self.community)
            }

            pub(crate) fn host(&self) -> &str {
                self.audience.trim_start_matches("https://")
            }

            pub(crate) async fn set_enabled(&self, host: &str, enabled: bool) {
                self.state
                    .db
                    .set_nip_fi_allowlist_enabled(self.scope(), host, enabled)
                    .await
                    .expect("switch allowlist")
                    .expect("community host");
            }

            /// Apply a signed owner edit adding or removing `key`.
            pub(crate) async fn edit(&self, key: &Keys, add: bool) {
                let id = self
                    .edits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let (role, outcome) = self
                    .state
                    .db
                    .mutate_nip_fi_allowlist(
                        self.scope(),
                        &self.owner.public_key().to_bytes(),
                        &key.public_key().to_bytes(),
                        &[id; 32],
                        chrono::Utc::now().timestamp() as u64,
                        add,
                    )
                    .await
                    .expect("allowlist edit");
                crate::conformance::nip_fi::edit(
                    &*self.state.fi_tracer,
                    &self.audience,
                    &key.public_key(),
                    &[id; 32],
                    add,
                    role,
                    &outcome,
                );
                assert!(matches!(outcome, Applied { .. }), "edit must apply");
            }

            /// Record this community's decisions from here on, starting
            /// with its enabled switch, as the operator route records it.
            pub(crate) fn trace(
                &mut self,
            ) -> std::sync::Arc<crate::conformance::nip_fi::VecFiTracer> {
                let tracer =
                    std::sync::Arc::new(crate::conformance::nip_fi::VecFiTracer::default());
                std::sync::Arc::get_mut(&mut self.state)
                    .expect("exclusive state")
                    .fi_tracer = tracer.clone();
                crate::conformance::nip_fi::switch(&*tracer, self.host(), true, true);
                tracer
            }

            /// The headers carrying `signer`'s assertion: self evidence, or
            /// delegated from `owner`.
            pub(crate) fn carrier(&self, signer: &Keys, owner: Option<&Keys>) -> HeaderMap {
                let now = chrono::Utc::now().timestamp() as u64;
                let event = match owner {
                    None => buzz_auth::build_self_virtual_assertion_event(
                        signer,
                        &self.audience,
                        now,
                        now + 60,
                    ),
                    Some(owner) => buzz_auth::build_delegated_virtual_assertion_event(
                        signer,
                        owner,
                        &self.audience,
                        now,
                        now + 60,
                        &buzz_auth::default_delegation_conditions(now + 3600),
                    ),
                }
                .expect("build assertion");
                let mut headers = HeaderMap::new();
                headers.insert(
                    CLIENT_ATTACHED_HEADER,
                    buzz_auth::encode_virtual_assertion_header(&event)
                        .unwrap()
                        .parse()
                        .unwrap(),
                );
                headers
            }

            /// The assertion `signer` presents, verified against the grant
            /// stored now: self evidence, or delegated from `owner`.
            pub(crate) async fn assertion(
                &self,
                signer: &Keys,
                owner: Option<&Keys>,
            ) -> VerifiedAssertion {
                let headers = self.carrier(signer, owner);
                evaluate_attached_assertion(&headers, &self.resolved(&headers).await, None)
                    .expect("listed signer verifies")
            }

            /// The community as resolution sees it now for `headers`,
            /// through the production read.
            pub(crate) async fn resolved(&self, headers: &HeaderMap) -> ResolvedCommunity {
                let tenant = buzz_core::TenantContext::resolved(self.community, self.host());
                match VirtualIssuer::read(&self.state, &tenant, headers).await {
                    VirtualIssuer::On(community) => ResolvedCommunity::virtual_only(community),
                    other => panic!("allowlist must be on: {other:?}"),
                }
            }
        }

        async fn pool() -> sqlx::PgPool {
            sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect test database")
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn relay_switch_overrides_an_enabled_community() {
            let mut f = Fixture::new(pool().await).await;
            let key = Keys::generate();
            f.edit(&key, true).await;
            let tenant = buzz_core::TenantContext::resolved(f.community, f.host());
            let headers = f.carrier(&key, None);
            assert!(matches!(
                VirtualIssuer::read(&f.state, &tenant, &headers).await,
                VirtualIssuer::On(_)
            ));
            let exclusive = std::sync::Arc::get_mut(&mut f.state).expect("exclusive state");
            std::sync::Arc::make_mut(&mut exclusive.config).nip_fi_virtual_issuer = false;
            assert_eq!(
                VirtualIssuer::read(&f.state, &tenant, &headers).await,
                VirtualIssuer::Off
            );
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn invalid_virtual_evidence_never_needs_the_grant_store() {
            let pool = pool().await;
            let f = Fixture::new(pool.clone()).await;
            let tenant = buzz_core::TenantContext::resolved(f.community, f.host());
            let keys = Keys::generate();
            let valid = f.carrier(&keys, None);
            let mut duplicate = valid.clone();
            duplicate.append(
                CLIENT_ATTACHED_HEADER,
                valid[CLIENT_ATTACHED_HEADER].clone(),
            );
            let now = chrono::Utc::now().timestamp() as u64;
            let mut event =
                buzz_auth::build_self_virtual_assertion_event(&keys, &f.audience, now, now + 60)
                    .unwrap();
            event.sig = buzz_auth::build_self_virtual_assertion_event(
                &Keys::generate(),
                &f.audience,
                now,
                now + 60,
            )
            .unwrap()
            .sig;
            let mut bad_signature = HeaderMap::new();
            bad_signature.insert(
                CLIENT_ATTACHED_HEADER,
                buzz_auth::encode_virtual_assertion_header(&event)
                    .unwrap()
                    .parse()
                    .unwrap(),
            );
            pool.close().await;
            assert_eq!(
                VirtualIssuer::read(&f.state, &tenant, &valid).await,
                VirtualIssuer::Unavailable
            );
            for invalid in [headers("Nostr eyJ9"), duplicate, bad_signature] {
                assert_eq!(
                    VirtualIssuer::read(&f.state, &tenant, &invalid).await,
                    VirtualIssuer::Off
                );
            }
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn virtual_candidate_reads_share_the_last_permit_only_for_the_same_owner() {
            let f = Fixture::new(pool().await).await;
            let tenant = buzz_core::TenantContext::resolved(f.community, f.host());
            f.edit(&f.owner, true).await;
            let limit = &f.state.nip_fi_candidate_reads;
            let _held = limit
                .try_acquire_many(limit.available_permits() as u32 - 1)
                .unwrap();
            let first = f.carrier(&Keys::generate(), Some(&f.owner));
            let second = f.carrier(&Keys::generate(), Some(&f.owner));
            let other = f.carrier(&Keys::generate(), None);
            // Poll once to hold the last permit without letting the SQL finish.
            let mut leader = Box::pin(VirtualIssuer::read(&f.state, &tenant, &first));
            assert!(futures_util::poll!(&mut leader).is_pending());
            assert_eq!(limit.available_permits(), 0);
            assert_eq!(
                VirtualIssuer::read(&f.state, &tenant, &other).await,
                VirtualIssuer::Unavailable
            );
            let mut follower = Box::pin(VirtualIssuer::read(&f.state, &tenant, &second));
            assert!(futures_util::poll!(&mut follower).is_pending());
            let result = leader.await;
            assert!(matches!(
                result,
                VirtualIssuer::On(VirtualCommunity { grant: Some(_), .. })
            ));
            // No capacity for a second read, even after the leader completes.
            let _last = limit.try_acquire().unwrap();
            assert_eq!(follower.await, result);
            assert_eq!(
                VirtualIssuer::read(&f.state, &tenant, &first).await,
                VirtualIssuer::Unavailable
            );
        }

        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn saturated_virtual_candidate_reads_refuse_without_waiting() {
            let f = Fixture::new(pool().await).await;
            let tenant = buzz_core::TenantContext::resolved(f.community, f.host());
            f.edit(&f.owner, true).await;
            let headers = f.carrier(&Keys::generate(), Some(&f.owner));
            let limit = &f.state.nip_fi_candidate_reads;
            let held = limit
                .try_acquire_many(limit.available_permits() as u32)
                .unwrap();
            let read = || VirtualIssuer::read(&f.state, &tenant, &headers);
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(1), read())
                    .await
                    .unwrap(),
                VirtualIssuer::Unavailable
            );
            drop(held);
            assert!(matches!(
                read().await,
                VirtualIssuer::On(VirtualCommunity { grant: Some(_), .. })
            ));
        }

        /// The captured generation must still be current, and self evidence
        /// from a key with a stored owner is refused. Mutations: dropping the
        /// owner check admits the owned self signer; comparing grant presence
        /// instead of the generation admits the pre-regrant assertion;
        /// ignoring the grant read admits after removal and disable.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn virtual_admission_follows_the_current_generation_and_stored_owner() {
            use DenialClass::AuthorizationDenied as Denied;
            let f = Fixture::new(pool().await).await;
            let (client, agent, owner) = (Keys::generate(), Keys::generate(), Keys::generate());
            let other = Keys::generate().public_key().to_bytes();
            f.edit(&client, true).await;
            f.edit(&owner, true).await;

            let first = f.assertion(&client, None).await;
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &first, None).await,
                None,
                "current self grant admits"
            );
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &first, Some(other)).await,
                Some(Denied),
                "self evidence from an owned key is refused"
            );

            f.edit(&client, false).await;
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &first, None).await,
                Some(Denied),
                "removal denies"
            );
            f.edit(&client, true).await;
            let second = f.assertion(&client, None).await;
            assert_ne!(first.grant_generation(), second.grant_generation());
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &first, None).await,
                Some(Denied),
                "regrant keeps the old denied"
            );
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &second, None).await,
                None,
                "regrant admits the new"
            );

            let delegated = f.assertion(&agent, Some(&owner)).await;
            let stored = Some(owner.public_key().to_bytes());
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &delegated, stored).await,
                None,
                "delegated under its owner"
            );
            f.set_enabled(f.host(), false).await;
            f.set_enabled(f.host(), true).await;
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &delegated, stored).await,
                Some(Denied),
                "re-enable issues fresh generations"
            );
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &second, None).await,
                Some(Denied)
            );
            let renewed = f.assertion(&agent, Some(&owner)).await;
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &renewed, stored).await,
                None,
                "re-enable admits evidence verified under the new generation"
            );
            let renewed = f.assertion(&client, None).await;
            assert_ne!(second.grant_generation(), renewed.grant_generation());
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &renewed, None).await,
                None,
                "re-enable admits fresh self evidence"
            );
        }

        /// A failed grant read is `authorization unavailable`, never an
        /// admission or a denial. Mutation: mapping `Err` to admit or deny.
        #[tokio::test]
        #[ignore = "requires Postgres"]
        async fn virtual_admission_grant_read_failure_is_unavailable() {
            let pool = pool().await;
            let f = Fixture::new(pool.clone()).await;
            let client = Keys::generate();
            f.edit(&client, true).await;
            let assertion = f.assertion(&client, None).await;
            pool.close().await;
            assert_eq!(
                virtual_admission_denial(&f.state, f.community, &assertion, None).await,
                Some(DenialClass::AuthorizationUnavailable)
            );
        }
    }
}
