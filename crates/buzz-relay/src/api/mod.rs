//! HTTP API — media, git, NIP-05, and the Nostr HTTP bridge.

pub mod admin;
pub mod bridge;
pub mod buzz_v1;
pub mod events;
pub mod gifs;
pub mod git;
pub mod invites;
pub mod media;
/// Channel-aware media authorization.
pub mod media_access;
pub mod mesh_demo;
pub mod nip05;
pub mod nip_fi;
pub(crate) mod nip_fi_allowlist;
pub mod operator;
pub mod profiles;
pub mod workflows;

// Re-export imeta helpers used by ingest pipeline.
pub use crate::handlers::imeta::{validate_imeta_tags, verify_imeta_blobs, ImetaBlobError};

use axum::{http::StatusCode, response::Json};

/// Standard error envelope.
pub(crate) fn api_error(status: StatusCode, msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": msg })))
}

pub(crate) fn internal_error(msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    tracing::error!("Internal error: {msg}");
    api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
}

/// Stable client-visible body for a read cancelled by its server-side
/// statement deadline. Clients match this string to skip retrying: a retry
/// would re-run the same expensive query.
pub(crate) const QUERY_TIMED_OUT: &str = "query timed out";

/// Stable client-visible body for a read the relay could not get a database
/// connection for (pool timeout, closed pool, socket failure), including a
/// history read shed because the reader is busy. Transient: retry later.
pub(crate) const DATABASE_UNAVAILABLE: &str = "database unavailable";

/// Map a DB read failure: a statement-deadline cancel becomes a distinct
/// 503 `query timed out`, an unreachable or saturated database a 503
/// `database unavailable`; anything else stays a generic 500.
pub(crate) fn db_read_error(
    context: &str,
    e: &buzz_db::DbError,
) -> (StatusCode, Json<serde_json::Value>) {
    if e.is_connection_unavailable() {
        tracing::warn!(error_kind = %e.kind(), "{context}");
        return api_error(StatusCode::SERVICE_UNAVAILABLE, DATABASE_UNAVAILABLE);
    }
    read_error(context, e.is_statement_cancelled(), e.kind())
}

/// [`db_read_error`] for a search: a search that ran out of time (the
/// Postgres statement timeout or an OpenSearch timeout) gets the same 503
/// `query timed out`.
pub(crate) fn search_read_error(
    context: &str,
    e: &buzz_search::SearchError,
) -> (StatusCode, Json<serde_json::Value>) {
    if let buzz_search::SearchError::Unsupported(message) = e {
        return api_error(StatusCode::BAD_REQUEST, message);
    }
    read_error(context, e.is_timeout(), e.kind())
}

/// Only the error kind is logged: DB error text can repeat a bound value.
fn read_error(
    context: &str,
    statement_cancelled: bool,
    kind: String,
) -> (StatusCode, Json<serde_json::Value>) {
    if statement_cancelled {
        tracing::warn!(error_kind = %kind, "{context}");
        return api_error(StatusCode::SERVICE_UNAVAILABLE, QUERY_TIMED_OUT);
    }
    internal_error(&format!("{context}: {kind}"))
}

#[allow(dead_code)]
pub(crate) fn not_found(msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    api_error(StatusCode::NOT_FOUND, msg)
}

/// Parse a raw query string into `T` after NIP-FI/NIP-98 admission has
/// already succeeded.
///
/// - Absent or empty query → `Ok(T::default())` (no params is valid).
/// - Non-empty but malformed → `Err(400 bad request)`.
///
/// **Do not use `.ok().unwrap_or_default()` here.**  That pattern silently
/// discards malformed input and changes query semantics — for example,
/// `?status=open&limit=abc` would drop the valid `status=` field together
/// with the bad `limit=`, broadening the query to all statuses.  Post-
/// admission a parse failure is the caller's error, not an auth failure.
/// [FI-TRACE-HTTP-INGRESS]
pub(crate) fn parse_query_or_400<T: serde::de::DeserializeOwned + Default>(
    raw: Option<&str>,
) -> Result<T, (StatusCode, Json<serde_json::Value>)> {
    match raw {
        None | Some("") => Ok(T::default()),
        Some(q) => serde_urlencoded::from_str(q)
            .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid query: {e}"))),
    }
}

/// Relay membership enforcement — single gate for all authenticated entry points.
///
/// Moved here from the deleted `relay_members` module. Called by `media.rs`, `bridge.rs`,
/// `git/transport.rs`, and `audio/handler.rs`.
pub mod relay_members {
    use axum::{
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Json, Response},
    };
    use buzz_auth::DenialClass;
    use buzz_core::{tenant::CommunityId, TenantContext};
    use buzz_db::Scope;
    use tracing::{debug, info};

    use crate::access::AuthReason;
    use crate::state::AppState;

    /// Transport-neutral outcome of a relay-membership check.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum MembershipDecision {
        /// Relay membership enforcement is disabled.
        OpenRelay,
        /// Caller is directly present in `relay_members`.
        Member,
        /// Caller is admitted through a NIP-OA owner that is a relay member.
        ViaOwner(nostr::PublicKey),
        /// Caller is not admitted.
        Denied,
    }

    /// An HTTP relay-membership refusal, with its access-log reason.
    #[derive(Debug)]
    pub(crate) enum MembershipRefusal {
        /// The relay's own JSON refusal.
        Api(AuthReason, (StatusCode, Json<serde_json::Value>)),
        /// NIP-FI's fixed denial. A request carrying a verified agent token
        /// gets only this, so the response never shows which step refused it
        /// or whether the agent already has a stored owner.
        NipFi(AuthReason, DenialClass),
    }

    /// A refusal decided inside [`admit_member`], before the agent-token
    /// rule picks its response shape, with shadow's `owner` reason when the
    /// agent token's owner decided it.
    type Refused = (
        AuthReason,
        (StatusCode, Json<serde_json::Value>),
        Option<&'static str>,
    );

    impl MembershipRefusal {
        /// The access-log result for this refusal.
        pub(crate) fn auth_result(&self) -> crate::access::AuthResult {
            let (Self::Api(reason, _) | Self::NipFi(reason, _)) = self;
            crate::access::AuthResult::Denied(*reason)
        }

        /// The response status.
        pub fn status(&self) -> StatusCode {
            match self {
                Self::Api(_, (status, _)) => *status,
                Self::NipFi(_, class) => StatusCode::from_u16(class.http_status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
    }

    impl IntoResponse for MembershipRefusal {
        fn into_response(self) -> Response {
            match self {
                Self::Api(_, refusal) => refusal.into_response(),
                Self::NipFi(_, class) => crate::nip_fi_core::http_denial(class),
            }
        }
    }

    /// Return the sole NIP-OA credential header, if one was supplied.
    ///
    /// Repeated security-sensitive headers are ambiguous across HTTP stacks,
    /// so they are treated as no credential instead of silently selecting one.
    pub fn extract_auth_tag_header(headers: &HeaderMap) -> Option<&str> {
        let mut values = headers.get_all("x-auth-tag").iter();
        let (Some(value), None) = (values.next(), values.next()) else {
            return None;
        };
        value.to_str().ok()
    }

    /// Check relay membership without committing to an HTTP response shape.
    ///
    /// `community` is the server-resolved tenant of the request; membership is
    /// scoped to it so admitting a pubkey to community A never admits it to B.
    /// A NIP-OA credential is usable only when `signed_auth_created_at` came
    /// from the already-verified authentication event carrying that request.
    /// `token_owner` is the owner named by the request's verified NIP-FI agent
    /// assertion; when present it is the only owner considered.
    pub async fn check_relay_membership(
        state: &AppState,
        tenant: &TenantContext,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<nostr::PublicKey>,
    ) -> Result<MembershipDecision, String> {
        if !crate::members_only::for_tenant(state, tenant).await? {
            return Ok(MembershipDecision::OpenRelay);
        }
        check_membership(
            state,
            tenant.community(),
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            false,
        )
        .await
    }

    /// [`check_relay_membership`] reading principal and owner membership from
    /// the writer. The final admission fence uses it: a removal whose
    /// disconnect already ran must not be undone by a stale replica row.
    pub async fn check_relay_membership_authoritative(
        state: &AppState,
        community: CommunityId,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<nostr::PublicKey>,
    ) -> Result<MembershipDecision, String> {
        if !crate::members_only::authoritative(state, community).await? {
            return Ok(MembershipDecision::OpenRelay);
        }
        check_membership(
            state,
            community,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            true,
        )
        .await
    }

    async fn read_membership(
        state: &AppState,
        community: CommunityId,
        pubkey_hex: &str,
        writer: bool,
    ) -> buzz_db::Result<bool> {
        if writer {
            state
                .db
                .is_relay_member_writer(Scope::Home(community), pubkey_hex)
                .await
        } else {
            state
                .db
                .is_relay_member(Scope::Home(community), pubkey_hex)
                .await
        }
    }

    async fn check_membership(
        state: &AppState,
        community: CommunityId,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<nostr::PublicKey>,
        writer: bool,
    ) -> Result<MembershipDecision, String> {
        let pubkey_hex = hex::encode(pubkey_bytes);
        let is_member = read_membership(state, community, &pubkey_hex, writer)
            .await
            .map_err(|e| format!("relay membership check failed: {e}"))?;
        if is_member {
            return Ok(MembershipDecision::Member);
        }

        // A verified agent assertion's issuer already passed this community's
        // NIP-FI binding check, so its owner's membership admits the agent
        // without NIP-OA.
        if let Some(owner) = token_owner {
            let owner_is_member = read_membership(state, community, &owner.to_hex(), writer)
                .await
                .map_err(|e| format!("relay membership check (token owner) failed: {e}"))?;
            return Ok(if owner_is_member {
                MembershipDecision::ViaOwner(owner)
            } else {
                MembershipDecision::Denied
            });
        }

        if state.config.allow_nip_oa_auth {
            if let Some(tag_json) = auth_tag_header {
                let agent_pubkey = nostr::PublicKey::from_slice(pubkey_bytes)
                    .map_err(|e| format!("invalid agent pubkey for NIP-OA check: {e}"))?;
                let Some(auth_created_at) = signed_auth_created_at else {
                    info!(agent = %pubkey_hex, "NIP-OA auth tag has no verified signed auth timestamp");
                    return Ok(MembershipDecision::Denied);
                };

                match buzz_sdk::nip_oa::verify_auth_tag_for_auth_event(
                    tag_json,
                    &agent_pubkey,
                    auth_created_at,
                ) {
                    Ok(owner_pubkey) => {
                        let owner_hex = owner_pubkey.to_hex();
                        let owner_is_member = read_membership(state, community, &owner_hex, writer)
                            .await
                            .map_err(|e| format!("relay membership check (owner) failed: {e}"))?;
                        if owner_is_member {
                            debug!(
                                agent = %pubkey_hex,
                                owner = %owner_hex,
                                "NIP-OA membership granted via owner"
                            );
                            return Ok(MembershipDecision::ViaOwner(owner_pubkey));
                        }
                    }
                    Err(e) => {
                        info!(agent = %pubkey_hex, "NIP-OA auth tag invalid: {e}");
                    }
                }
            }
        }

        Ok(MembershipDecision::Denied)
    }

    /// Enforce relay membership for a pubkey, with NIP-OA agent delegation fallback.
    ///
    /// On open relays (`require_relay_membership = false`) no membership check
    /// is performed; the ban check and owner recording still run.
    ///
    /// Returns `Ok(Some(owner))` when the request proved an agent owner: a
    /// verified NIP-FI agent token, membership through the owner, or a valid
    /// NIP-OA tag on a direct member. That owner is recorded before return.
    /// Returns `Ok(None)` when the request proved no owner.
    pub(crate) async fn enforce_relay_membership(
        state: &AppState,
        tenant: &TenantContext,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<crate::nip_fi_http::TokenOwner>,
    ) -> Result<Option<nostr::PublicKey>, MembershipRefusal> {
        enforce_membership(
            state,
            tenant,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            false,
        )
        .await
        .map(|(owner, _)| owner)
    }

    /// [`enforce_relay_membership`] for the routes where the named membership
    /// authority of a channel may publish and read that channel's authority
    /// events without being a community member (NIP-MA): the event, query and
    /// count routes. A key that is no member but is a channel's named authority
    /// is admitted as restricted (the second value), after the same ban check a
    /// member gets, so a banned authority is refused. The caller must then limit
    /// the request to what [`AuthorityOnly`](buzz_auth::Scope::AuthorityOnly)
    /// allows.
    pub(crate) async fn enforce_relay_membership_or_authority(
        state: &AppState,
        tenant: &TenantContext,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<crate::nip_fi_http::TokenOwner>,
    ) -> Result<(Option<nostr::PublicKey>, bool), MembershipRefusal> {
        enforce_membership(
            state,
            tenant,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            true,
        )
        .await
    }

    /// The scopes of a principal admitted only as a channel's named membership
    /// authority: the marker alone, and no scope a token or session grants. A
    /// gate that asks for a scope (message reads, artifact reads, channel
    /// administration, writes) therefore refuses this principal by default,
    /// and only the gates written for it (the ingest kind guard, REQ and COUNT
    /// with their authority grants, the three bridge routes) let it through,
    /// each checking the marker itself. A scope check that is not aware of the
    /// marker can't be satisfied by it.
    pub(crate) fn authority_only_scopes() -> Vec<buzz_auth::Scope> {
        vec![buzz_auth::Scope::AuthorityOnly]
    }

    /// Whether `scopes` are those of a principal admitted only as a named
    /// membership authority.
    pub(crate) fn is_authority_only(scopes: &[buzz_auth::Scope]) -> bool {
        scopes.contains(&buzz_auth::Scope::AuthorityOnly)
    }

    /// Whether `pubkey_bytes` is the named membership authority of a live
    /// channel of the community. It decides nothing alone: callers ask it only
    /// of a key that is no member, and after the ban check.
    pub(crate) async fn named_authority(
        state: &AppState,
        community: CommunityId,
        pubkey_bytes: &[u8],
    ) -> Result<bool, String> {
        state
            .db
            .is_membership_authority(Scope::Home(community), pubkey_bytes)
            .await
            .map_err(|e| format!("authority check failed: {e}"))
    }

    /// Whether a key that failed an admission rule (the community's pubkey
    /// allowlist, or its relay membership) is let in as a channel's named
    /// membership authority (NIP-MA) instead: it is, for that channel's
    /// authority events only, whether or not the key is in the community, and
    /// a key an agent token speaks for never is. The one place both admission
    /// gates ask. It skips admission rules, not a ban: callers ask it only
    /// after the ban check, which no exception skips.
    pub(crate) async fn admitted_as_named_authority(
        state: &AppState,
        community: CommunityId,
        pubkey_bytes: &[u8],
        has_token_owner: bool,
    ) -> bool {
        !has_token_owner
            && named_authority(state, community, pubkey_bytes)
                .await
                .unwrap_or(false)
    }

    /// With a verified agent token, every refusal is NIP-FI's fixed denial.
    async fn enforce_membership(
        state: &AppState,
        tenant: &TenantContext,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<crate::nip_fi_http::TokenOwner>,
        allow_authority: bool,
    ) -> Result<(Option<nostr::PublicKey>, bool), MembershipRefusal> {
        let result = admit_member(
            state,
            tenant,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            allow_authority,
        )
        .await;
        // An agent token's owner-decided refusal is its request's NIP-FI
        // verdict, as shadow's verdict includes it.
        if let (Some(_), Err((_, refusal, Some(owner_reason)))) = (token_owner, &result) {
            crate::nip_fi_http::owner_refused(refusal_class(refusal.0), owner_reason);
        }
        result.map_err(|(reason, refusal, _)| match token_owner {
            None => MembershipRefusal::Api(reason, refusal),
            Some(_) => MembershipRefusal::NipFi(reason, refusal_class(refusal.0)),
        })
    }

    fn refusal_class(status: StatusCode) -> DenialClass {
        if status.is_server_error() {
            DenialClass::AuthorizationUnavailable
        } else {
            DenialClass::AuthorizationDenied
        }
    }

    async fn admit_member(
        state: &AppState,
        tenant: &TenantContext,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<crate::nip_fi_http::TokenOwner>,
        allow_authority: bool,
    ) -> Result<(Option<nostr::PublicKey>, bool), Refused> {
        let grant = token_owner.and_then(|proof| proof.grant);
        let token_owner = token_owner.map(|proof| proof.key);
        let community = tenant.community();
        let mut restricted = false;
        let owner = match check_relay_membership(
            state,
            tenant,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
        )
        .await
        {
            Ok(MembershipDecision::OpenRelay) | Ok(MembershipDecision::Member) => None,
            Ok(MembershipDecision::ViaOwner(owner)) => Some(owner),
            // A key that is no member but is a channel's named membership
            // authority (NIP-MA) is admitted for that channel's authority
            // events only. It still meets the ban check below, which no
            // exception skips.
            Ok(MembershipDecision::Denied)
                if allow_authority
                    && admitted_as_named_authority(
                        state,
                        community,
                        pubkey_bytes,
                        token_owner.is_some(),
                    )
                    .await =>
            {
                restricted = true;
                None
            }
            Ok(MembershipDecision::Denied) => {
                return Err((
                    AuthReason::NotRelayMember,
                    (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({
                            "error": "relay_membership_required",
                            "message": "You must be a relay member to access this relay"
                        })),
                    ),
                    None,
                ))
            }
            Err(e) => {
                tracing::error!("relay membership check errored: {e}");
                return Err((
                    AuthReason::MembershipUnavailable,
                    super::internal_error(&e),
                    None,
                ));
            }
        };
        deny_banned(
            state,
            community,
            pubkey_bytes,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
        )
        .await?;
        // Every admitted request records its verified owner here, whatever
        // the relay mode or how it was admitted: removing or banning the owner
        // reaches the agent only through that record.
        let recorded = token_owner.or(owner).or_else(|| {
            extract_nip_oa_owner(pubkey_bytes, auth_tag_header, signed_auth_created_at)
        });
        // A restricted authority is no community principal to link an owner to.
        let recorded = recorded.filter(|_| !restricted);
        if let Some(recorded) = recorded {
            let Ok(agent) = nostr::PublicKey::from_slice(pubkey_bytes) else {
                return Err((
                    AuthReason::MembershipUnavailable,
                    super::internal_error("invalid pubkey for owner link"),
                    None,
                ));
            };
            match link_owner(state, tenant, &agent, &recorded, grant).await {
                OwnerLink::Revoked => {
                    return Err((
                        AuthReason::Restricted,
                        super::api_error(StatusCode::FORBIDDEN, "restricted: authorization denied"),
                        Some("virtual_grant"),
                    ))
                }
                OwnerLink::Linked => {}
                // A different stored owner is a permanent mismatch, not
                // storage trouble; routes map it by its reason.
                OwnerLink::Conflict => {
                    return Err((
                        AuthReason::OwnerMismatch,
                        super::api_error(StatusCode::FORBIDDEN, OWNER_MISMATCH),
                        token_owner.map(|_| "not_stored_owner"),
                    ))
                }
                OwnerLink::Unavailable => {
                    return Err((
                        AuthReason::NipOaOwnerUnlinked,
                        super::api_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            crate::handlers::auth::OWNER_LINK_ERROR,
                        ),
                        token_owner.map(|_| "owner_link_unavailable"),
                    ))
                }
            }
        }
        Ok((recorded, restricted))
    }

    /// Refuse a community-banned principal (own ban or its agent owner's) on
    /// HTTP. Bans only: a timeout blocks writes, and HTTP writes reach the
    /// ingest gate, while reads stay allowed. Each request's grant ends with
    /// the request, so this reads through the restriction cache (see
    /// [`AppState::restriction_state_cached`]). Fails closed with 503.
    async fn deny_banned(
        state: &AppState,
        community: CommunityId,
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
        token_owner: Option<nostr::PublicKey>,
    ) -> Result<(), Refused> {
        let Ok(pubkey) = nostr::PublicKey::from_slice(pubkey_bytes) else {
            return Err((
                AuthReason::MembershipUnavailable,
                super::internal_error("invalid pubkey for ban check"),
                None,
            ));
        };
        let verdict = crate::handlers::auth::community_ban_verdict(
            state,
            community,
            pubkey,
            auth_tag_header,
            signed_auth_created_at,
            token_owner,
            true,
        )
        .await;
        let (reason, refusal) = match verdict.outcome {
            crate::handlers::auth::BanOutcome::Clear => return Ok(()),
            crate::handlers::auth::BanOutcome::Banned => (
                AuthReason::Banned,
                super::api_error(
                    StatusCode::FORBIDDEN,
                    "blocked: you are banned from this community",
                ),
            ),
            crate::handlers::auth::BanOutcome::DbError => (
                AuthReason::BanCheckUnavailable,
                super::api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "error: internal error checking restriction state",
                ),
            ),
        };
        Err((reason, refusal, verdict.owner_reason()))
    }

    /// Extract NIP-OA owner from an auth tag without membership enforcement.
    ///
    /// Extracts the owner pubkey for agent→owner recording on any admitted
    /// request, whatever the relay mode. The NIP-OA signature is
    /// cryptographically self-proving, so no feature flag is needed. Temporal
    /// conditions are evaluated against `signed_auth_created_at`. Returns
    /// `None` if the tag, timestamp, or conditions are absent or invalid.
    pub fn extract_nip_oa_owner(
        pubkey_bytes: &[u8],
        auth_tag_header: Option<&str>,
        signed_auth_created_at: Option<u64>,
    ) -> Option<nostr::PublicKey> {
        let tag_json = auth_tag_header?;
        let auth_created_at = signed_auth_created_at?;
        let agent_pubkey = nostr::PublicKey::from_slice(pubkey_bytes).ok()?;
        match buzz_sdk::nip_oa::verify_auth_tag_for_auth_event(
            tag_json,
            &agent_pubkey,
            auth_created_at,
        ) {
            Ok(owner) => Some(owner),
            Err(e) => {
                info!("extract_nip_oa_owner: invalid auth tag: {e}");
                None
            }
        }
    }

    /// Persist a cryptographically verified NIP-OA agent→owner relationship.
    ///
    /// Both principals are ensured first because `agent_owner_pubkey` has a
    /// community-scoped foreign key. The mapping is first-write-wins; an
    /// existing mapping is accepted only when it names the same owner.
    /// Returns `true` only when the link is recorded; an owner conflict and a
    /// storage failure both return `false`. Callers that must tell denial
    /// from unavailability use `link_agent_owner` directly.
    ///
    /// A mapping already confirmed in `observer_owner_cache` returns early:
    /// `agent_owner_pubkey` is set once and never cleared, so the writes
    /// below would all be no-ops. HTTP agents call this on every request.
    pub async fn materialize_nip_oa_owner(
        state: &AppState,
        tenant: &TenantContext,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
    ) -> bool {
        link_agent_owner(state, tenant, agent, owner).await == OwnerLink::Linked
    }

    /// Refusal when a verified agent assertion names an owner other than the
    /// one already stored for the agent (NIP-FI agent keys).
    pub(crate) const OWNER_MISMATCH: &str = "restricted: agent owner mismatch";

    /// Result of recording an agent's owner.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum OwnerLink {
        /// The stored owner is now `owner`.
        Linked,
        /// The agent already has a different stored owner.
        Conflict,
        /// The virtual grant could not authorize this association.
        Revoked,
        /// The link could not be read or written.
        Unavailable,
    }

    /// The agent's stored owner compared with `owner`, or `None` when the
    /// agent has no stored owner yet. Shadow and enforce both apply the
    /// owner-conflict rule through this read; [`link_agent_owner`] writes only
    /// when it returns `None`.
    pub(crate) async fn stored_owner_link(
        state: &AppState,
        community: CommunityId,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
    ) -> Option<OwnerLink> {
        match state
            .db
            .get_agent_channel_policy(Scope::Home(community), agent.as_bytes())
            .await
        {
            Ok(Some((_, Some(stored)))) if stored.as_slice() == owner.as_bytes() => {
                Some(OwnerLink::Linked)
            }
            Ok(Some((_, Some(_)))) => Some(OwnerLink::Conflict),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, "failed to read agent_owner_pubkey");
                Some(OwnerLink::Unavailable)
            }
        }
    }

    /// [`materialize_nip_oa_owner`], distinguishing a different stored owner
    /// from a failed read or write.
    pub async fn link_agent_owner(
        state: &AppState,
        tenant: &TenantContext,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
    ) -> OwnerLink {
        link_owner(state, tenant, agent, owner, None).await
    }

    /// An existing association needs no write. A new one must commit under
    /// the same virtual grant that authenticated the delegating owner.
    pub(crate) async fn link_admission_owner(
        state: &AppState,
        tenant: &TenantContext,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
        assertion: Option<&buzz_auth::VerifiedAssertion>,
    ) -> OwnerLink {
        let grant = match assertion.filter(|a| a.is_virtual_issuer()) {
            Some(a) => match crate::nip_fi_core::captured_grant(a) {
                Some(grant) if a.owner() == Some(*owner) => Some(grant),
                _ => return OwnerLink::Revoked,
            },
            None => None,
        };
        link_owner(state, tenant, agent, owner, grant).await
    }

    async fn link_owner(
        state: &AppState,
        tenant: &TenantContext,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
        grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
    ) -> OwnerLink {
        let owner_key = (
            tenant.community(),
            agent.to_bytes().to_vec(),
            owner.to_bytes().to_vec(),
        );
        if state.observer_owner_cache.get(&owner_key) == Some(true) {
            return OwnerLink::Linked;
        }
        let link = match stored_owner_link(state, tenant.community(), agent, owner).await {
            Some(link) => link,
            None => write_agent_owner(state, tenant, agent, owner, grant).await,
        };
        if link == OwnerLink::Linked {
            state
                .author_type_cache
                .insert((tenant.community(), agent.to_bytes().to_vec()), true);
            state.observer_owner_cache.insert(owner_key, true);
        }
        link
    }

    /// Record `owner` for an agent that had none when read. The write is
    /// first-write-wins, so a concurrent writer that got there first is
    /// judged by the same read.
    async fn write_agent_owner(
        state: &AppState,
        tenant: &TenantContext,
        agent: &nostr::PublicKey,
        owner: &nostr::PublicKey,
        grant: Option<buzz_db::nip_fi_virtual::VirtualGrant>,
    ) -> OwnerLink {
        for (role, pubkey) in [("agent", agent), ("owner", owner)] {
            match state
                .db
                .ensure_user_for_authorization(Scope::Home(tenant.community()), pubkey.as_bytes())
                .await
            {
                Ok(true) => {
                    metrics::counter!(
                        "buzz_users_created_total",
                        "community" => tenant.host().to_owned()
                    )
                    .increment(1);
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(%role, error = %e, "ensure_user failed during NIP-OA backfill");
                    return OwnerLink::Unavailable;
                }
            }
        }
        let scope = Scope::Home(tenant.community());
        let result = match grant {
            Some(grant) => {
                state
                    .db
                    .set_agent_owner_for_virtual_grant(scope, agent.as_bytes(), grant)
                    .await
            }
            None => {
                state
                    .db
                    .set_agent_owner_for_authorization(scope, agent.as_bytes(), owner.as_bytes())
                    .await
            }
        };
        match result {
            Err(buzz_db::DbError::AccessDenied(_)) if grant.is_some() => OwnerLink::Revoked,
            Ok(true) => {
                // The owner was just recorded. Sockets this agent opened
                // without it would only be found by an owner-to-agent lookup
                // at revoke time; make them reconnect with the owner attached.
                state.disconnect_unowned_agent_clusterwide(tenant, &agent.to_bytes());
                OwnerLink::Linked
            }
            // Another writer stored an owner first.
            Ok(false) => stored_owner_link(state, tenant.community(), agent, owner)
                .await
                .unwrap_or(OwnerLink::Unavailable),
            Err(e) => {
                tracing::warn!(error = %e, "failed to backfill agent_owner_pubkey");
                OwnerLink::Unavailable
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use axum::http::{HeaderMap, HeaderValue};
        use buzz_sdk::nip_oa::compute_auth_tag;
        use nostr::Keys;

        #[test]
        fn auth_tag_header_must_be_unique() {
            let mut headers = HeaderMap::new();
            assert_eq!(extract_auth_tag_header(&headers), None);

            headers.insert("x-auth-tag", HeaderValue::from_static("credential-one"));
            assert_eq!(extract_auth_tag_header(&headers), Some("credential-one"));

            headers.append("x-auth-tag", HeaderValue::from_static("credential-two"));
            assert_eq!(extract_auth_tag_header(&headers), None);
        }

        /// Valid NIP-OA auth tag → returns Some(owner_pubkey).
        #[test]
        fn valid_nip_oa_returns_owner() {
            let owner_keys = Keys::generate();
            let agent_keys = Keys::generate();
            let agent_pubkey = agent_keys.public_key();

            let tag_json = compute_auth_tag(&owner_keys, &agent_pubkey, "")
                .expect("compute_auth_tag must succeed");

            let result = extract_nip_oa_owner(
                &agent_pubkey.to_bytes(),
                Some(&tag_json),
                Some(nostr::Timestamp::now().as_secs()),
            );

            assert_eq!(result, Some(owner_keys.public_key()));
        }

        #[test]
        fn nip_oa_time_conditions_use_signed_auth_event_time() {
            let owner_keys = Keys::generate();
            let agent_pubkey = Keys::generate().public_key();

            let expired = compute_auth_tag(&owner_keys, &agent_pubkey, "created_at<200")
                .expect("sign expired credential");
            assert_eq!(
                extract_nip_oa_owner(&agent_pubkey.to_bytes(), Some(&expired), Some(200)),
                None
            );

            let future = compute_auth_tag(&owner_keys, &agent_pubkey, "created_at>200")
                .expect("sign future credential");
            assert_eq!(
                extract_nip_oa_owner(&agent_pubkey.to_bytes(), Some(&future), Some(200)),
                None
            );

            let in_window = compute_auth_tag(
                &owner_keys,
                &agent_pubkey,
                "kind=9&created_at>199&created_at<201",
            )
            .expect("sign in-window credential");
            assert_eq!(
                extract_nip_oa_owner(&agent_pubkey.to_bytes(), Some(&in_window), Some(200)),
                Some(owner_keys.public_key())
            );
            assert_eq!(
                extract_nip_oa_owner(&agent_pubkey.to_bytes(), Some(&in_window), None),
                None,
                "a credential without a verified signed auth timestamp must fail closed"
            );
        }

        /// No auth tag → returns None.
        #[test]
        fn no_auth_tag_returns_none() {
            let agent_keys = Keys::generate();
            let agent_pubkey = agent_keys.public_key();

            let result = extract_nip_oa_owner(
                &agent_pubkey.to_bytes(),
                None,
                Some(nostr::Timestamp::now().as_secs()),
            );

            assert_eq!(result, None);
        }

        /// Invalid auth tag → returns None.
        #[test]
        fn invalid_auth_tag_returns_none() {
            let agent_keys = Keys::generate();
            let agent_pubkey = agent_keys.public_key();

            let result = extract_nip_oa_owner(
                &agent_pubkey.to_bytes(),
                Some("not valid json"),
                Some(nostr::Timestamp::now().as_secs()),
            );

            assert_eq!(result, None);
        }
    }
}

#[cfg(test)]
mod db_read_error_tests {
    use super::*;

    #[test]
    fn non_cancel_db_error_stays_generic_500() {
        let (status, body) = db_read_error("ctx", &buzz_db::DbError::NotFound("x".into()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0["error"], "internal server error");
    }

    #[test]
    fn unavailable_database_maps_to_retryable_503() {
        for error in [
            sqlx::Error::PoolTimedOut,
            sqlx::Error::PoolClosed,
            sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        ] {
            let (status, body) = db_read_error("ctx", &buzz_db::DbError::from(error));
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body.0["error"], DATABASE_UNAVAILABLE);
        }
    }

    #[test]
    fn non_cancel_search_error_stays_generic_500() {
        let (status, body) = search_read_error(
            "ctx",
            &buzz_search::SearchError::Db(buzz_db::DbError::from(sqlx::Error::PoolTimedOut)),
        );
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.0["error"], "internal server error");
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn statement_timeout_maps_to_distinct_503() {
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect to test DB");
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("SET LOCAL statement_timeout = '10ms'")
            .execute(&mut *tx)
            .await
            .expect("set timeout");
        let err: buzz_db::DbError = sqlx::query("SELECT pg_sleep(1)")
            .execute(&mut *tx)
            .await
            .expect_err("statement must be cancelled")
            .into();
        assert!(err.is_statement_cancelled());

        let (status, body) = db_read_error("ctx", &err);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["error"], QUERY_TIMED_OUT);
    }
}

// ── parse_query_or_400 regression tests ──────────────────────────────────────

#[cfg(test)]
mod parse_query_tests {
    use super::parse_query_or_400;
    use serde::Deserialize;

    /// Mirror of `ModerationReadQuery` — independent so this module compiles
    /// without pulling in handler dependencies.
    #[derive(Debug, Deserialize, Default, PartialEq)]
    struct QueryFixture {
        status: Option<String>,
        limit: Option<i64>,
    }

    /// Absent query → Default.  No params is always valid.
    #[test]
    fn absent_query_gives_default() {
        let result: Result<QueryFixture, _> = parse_query_or_400(None);
        assert_eq!(result.unwrap(), QueryFixture::default());
    }

    /// Empty string → Default.  Same as absent.
    #[test]
    fn empty_query_gives_default() {
        let result: Result<QueryFixture, _> = parse_query_or_400(Some(""));
        assert_eq!(result.unwrap(), QueryFixture::default());
    }

    /// Well-formed query → parsed correctly.
    #[test]
    fn valid_query_parses_correctly() {
        let result: Result<QueryFixture, _> = parse_query_or_400(Some("status=open&limit=50"));
        let q = result.unwrap();
        assert_eq!(q.status.as_deref(), Some("open"));
        assert_eq!(q.limit, Some(50));
    }

    /// Malformed limit → 400 error, NOT default.
    ///
    /// Regression for the `.ok().unwrap_or_default()` bug: the old code would
    /// silently discard ALL fields on any parse error, so `status=open&limit=abc`
    /// would return `QueryFixture::default()` (status=None) instead of 400.
    /// That made malformed input yield a BROADER query than intended.
    #[test]
    fn malformed_limit_is_400_not_default() {
        let result: Result<QueryFixture, _> = parse_query_or_400(Some("status=open&limit=abc"));
        let err = result.unwrap_err();
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "malformed ?limit= must return 400, not silently default \
             (old bug: .ok().unwrap_or_default() would drop status= too)"
        );
    }

    /// Malformed standalone limit → 400 error, NOT default.
    #[test]
    fn malformed_standalone_limit_is_400_not_default() {
        let result: Result<QueryFixture, _> = parse_query_or_400(Some("limit=abc"));
        let err = result.unwrap_err();
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "malformed ?limit=abc must return 400, not silently default to the cap"
        );
    }
}

mod artifact;
pub(crate) mod artifact_sync;

#[cfg(test)]
mod media_access_postgres_tests;
