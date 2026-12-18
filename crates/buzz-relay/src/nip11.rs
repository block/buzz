//! NIP-11 relay information document.

use buzz_db::Scope;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::config::DEFAULT_MAX_FRAME_BYTES;

/// NIPs unconditionally supported by this relay, advertised in the NIP-11
/// document. Kept as a module-level constant so tests can verify it without
/// constructing a full `Config` (which reads env vars and races with
/// config.rs tests).
///
/// NIP-43 (relay membership) is advertised separately by [`RelayInfo::build`]
/// only when membership enforcement is actually enabled — see that function.
pub(crate) const SUPPORTED_NIPS: &[u32] = &[1, 2, 10, 11, 16, 17, 23, 25, 29, 33, 38, 42, 50, 56];

/// NIP-43 (relay membership). Advertised only when the relay actually
/// enforces membership (`BUZZ_REQUIRE_RELAY_MEMBERSHIP=true`) AND has a
/// stable signing key — both are required for kind 13534/8000/8001 events
/// to be verifiable by clients.
pub(crate) const NIP_RELAY_MEMBERSHIP: u32 = 43;

/// Relay information document served at `GET /` with `Accept: application/nostr+json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayInfo {
    /// Host-specific policy, independent of NIP-FI capability advertisement.
    #[serde(default)]
    pub requires_nip_fi: bool,
    /// Human-readable relay name.
    pub name: String,
    /// Human-readable relay description.
    pub description: String,
    /// Workspace icon URL (NIP-11 `icon`), per-community, set by relay
    /// admins/owners via the kind:9033 command. Omitted when no icon is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Host-bound atomic read-state snapshot capability; absent on unresolved hosts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_state_snapshot: Option<serde_json::Value>,
    /// Opt-in host-bound signed compact membership discovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub membership_snapshot: Option<serde_json::Value>,
    /// Opt-in host-bound public membership discovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub membership_public: Option<serde_json::Value>,
    /// Live mention subscription: the marker, kinds and limits a client
    /// sends. Present only when the relay serves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_mentions: Option<serde_json::Value>,
    /// Opt-in, host-bound private accessory API; separate from legacy NIP-RS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buzz_v1: Option<BuzzV1Descriptor>,
    /// NIP-AR artifact query transport and enforced resource limits.
    pub artifacts: serde_json::Value,
    /// Relay operator's public key (hex), if published.
    pub pubkey: Option<String>,
    /// Contact address for the relay operator.
    pub contact: Option<String>,
    /// NIPs supported by this relay.
    pub supported_nips: Vec<u32>,
    /// Draft/extension protocol identifiers supported by this relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_extensions: Option<Vec<String>>,
    /// NIP-PL executor descriptor. Present only when push delivery is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push: Option<serde_json::Value>,
    /// NIP-SL send later descriptor. Present only for a community in which
    /// send later is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_later: Option<serde_json::Value>,
    /// URL of the relay software repository.
    pub software: String,
    /// Relay software version string.
    pub version: String,
    /// Full source commit SHA the relay binary was built from. Absent when the
    /// build did not record one (local builds), so a client can tell which
    /// exact build answered without access to the internal status endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_sha: Option<String>,
    /// Protocol and resource limits advertised to clients.
    pub limitation: Option<RelayLimitation>,
    /// Public WebSocket URL of the dedicated NIP-AB device-pairing relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing_relay_url: Option<String>,
    /// Canonical origin (`scheme://host[:port]`, no path) of the deployment
    /// admin API, advertised only when the admin surface is configured
    /// (`config.admin.is_some()`). Lets desktop auto-discover the admin
    /// console instead of requiring manual URL entry. Scheme follows the same
    /// loopback rule as NIP-98 `u`-tag verification (see
    /// [`crate::api::admin::admin_api_origin`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_api: Option<String>,
    /// HTTPS origin of the webhook gateway's user API, advertised only when
    /// configured. Lets clients discover where to configure provider
    /// integrations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_gateway_api: Option<String>,
    /// Relay-owned GIF search integration. The descriptor is public and
    /// provider-agnostic; provider credentials remain server-side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gif: Option<GifDescriptor>,
    /// Relay's own signing pubkey (NIP-11 `self` field, NIP-43).
    #[serde(rename = "self", skip_serializing_if = "Option::is_none")]
    pub relay_self: Option<String>,
    /// NIP-FI federated identity capability descriptor.
    /// Absent when the relay is in `Off` mode. [FI-TRACE-DISCOVERY-PRIVATE]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub federated_identity: Option<serde_json::Value>,
    /// Which workflow runs may direct agents (`any` or `owner`). Relay-wide,
    /// and always sent, so a missing field means an older relay.
    pub workflow_agent_mentions: buzz_workflow::AgentMentions,
}

/// Private read-state accessory contract and enforced client request limits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuzzV1Descriptor {
    /// Accessory contract version, not a Nostr protocol number. Stays 2 as
    /// additions are made; those are named in `supported_extensions`.
    pub version: u32,
    /// Relay-relative API prefix; callers retain the requesting origin.
    pub base_path: String,
    /// How far back mentions are listed and counted; does not expire
    /// messages or read positions.
    pub retention_seconds: u32,
    /// Maximum rows per activity page.
    pub max_rows: usize,
    /// Maximum independent write intents per request.
    pub max_intents: usize,
    /// Message kinds that count as activity and can be unread. Clients
    /// classify live arrivals with this set instead of keeping a copy.
    pub eligible_kinds: [i32; 4],
}

/// Public capability descriptor for relay-proxied GIF search.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GifDescriptor {
    /// Provider identifier understood by Buzz clients.
    pub provider: String,
    /// Relay-relative authenticated metadata search endpoint.
    pub search: String,
    /// Relay-relative authenticated share-reporting endpoint.
    pub share: String,
}

/// Protocol and resource limits advertised in the NIP-11 document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayLimitation {
    /// Maximum WebSocket frame size in bytes.
    pub max_message_length: Option<u64>,
    /// Maximum number of concurrent subscriptions per connection.
    pub max_subscriptions: Option<u32>,
    /// Maximum number of filters per subscription.
    pub max_filters: Option<u32>,
    /// Maximum value of the `limit` field in a filter.
    pub max_limit: Option<u32>,
    /// Maximum length of a subscription ID string.
    pub max_subid_length: Option<u32>,
    /// Minimum proof-of-work difficulty required for events.
    pub min_pow_difficulty: Option<u32>,
    /// Whether NIP-42 authentication is required before subscribing or
    /// publishing events.
    pub auth_required: bool,
    /// Whether payment is required to use the relay.
    pub payment_required: bool,
    /// Whether writes are restricted to authorized pubkeys.
    pub restricted_writes: bool,
    /// Whether the relay supports NIP-FI federated identity assertions.
    /// Advertised `true` in `Enforce` and `Shadow` mode, so clients attach
    /// evidence; in `Shadow` the relay evaluates it, requiring it only for
    /// communities stored Required or inside the enforce-percent cohort.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub federated_identity: bool,
    /// NIP-ER: how the relay delivers due reminders ("push" or "lazy").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_delivery_mode: Option<String>,
    /// NIP-ER: maximum allowed `not_before` horizon in seconds from now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_not_before_delta: Option<u64>,
}

/// Canonical `RelayLimitation` advertised by this relay.
///
/// `max_limit` is [`buzz_db::DEFAULT_MAX_PAGE_LIMIT`], the same constant the
/// REQ path clamps filter limits to, so the advertised ceiling and the
/// enforced one cannot drift (see
/// `handlers::req::tests::req_filter_limit_clamps_to_advertised_nip11_max_limit`).
///
/// `auth_required` is always `true`: the REQ, EVENT, and COUNT handlers
/// unconditionally reject connections that are not in
/// `AuthState::Authenticated`. This is independent of the REST API token
/// toggle (`config.require_auth_token`).
fn relay_limitation(max_message_length: usize, advertise_fi: bool) -> RelayLimitation {
    // `nip11_document` advertises the configured value over this default.
    let max_not_before_delta = crate::process_env::max_not_before_delta(None);

    RelayLimitation {
        max_message_length: Some(max_message_length as u64),
        max_subscriptions: Some(1024),
        max_filters: Some(10),
        max_limit: Some(buzz_db::DEFAULT_MAX_PAGE_LIMIT as u32),
        max_subid_length: Some(256),
        min_pow_difficulty: None,
        auth_required: true,
        payment_required: false,
        restricted_writes: true,
        federated_identity: advertise_fi,
        due_delivery_mode: Some("push".to_string()),
        max_not_before_delta: Some(max_not_before_delta),
    }
}

/// Build-time capability flags for [`RelayInfo::build`].
///
/// Grouping the boolean capability flags gives `build` a named seam for
/// protocol advertisement decisions and drops the argument count below the
/// clippy threshold.
#[derive(Default, Clone, Copy)]
pub(crate) struct RelayCapabilityFlags {
    /// Whether NIP-43 (relay membership) is advertised in `supported_nips`.
    pub advertise_nip43: bool,
    /// Whether NIP-FI (federated identity) is advertised.
    pub advertise_fi: bool,
    /// Whether `buzz-search-has` (`search_has` bridge extension) is advertised.
    /// True only when OpenSearch is the active serving backend and its active
    /// generation supports the `has` field (mapping version 6+).
    pub advertise_search_has: bool,
}

/// The build's source SHA as NIP-11 advertises it: `None` unless the build
/// recorded a full 40-hex commit SHA (`build_info` reports `unknown` when it
/// recorded none, and a build arg can still be set empty).
fn advertised_source_sha(sha: &str) -> Option<String> {
    let full = sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit());
    full.then(|| sha.to_owned())
}

impl RelayInfo {
    /// Builds the relay's NIP-11 information document.
    ///
    /// `relay_self` is the relay's own signing pubkey (hex), advertised as the
    /// NIP-11 `self` field. NIP-11 defines `self` generically as the relay's
    /// identity key; other NIPs reference it. Notably NIP-29 (group metadata
    /// kinds 39000/39001/39002, which Buzz signs with `state.relay_keypair`
    /// unconditionally) requires clients to verify those events against
    /// `self`. Pass `Some` whenever the relay has a stable signing key.
    ///
    /// `icon` is the community's workspace icon (see
    /// [`workspace_icon_for_tenant`]) — a host-scoped scalar, pre-fetched by
    /// the caller so `build` itself stays static-input.
    ///
    /// `advertise_nip43` controls whether NIP-43 (relay membership) is added
    /// to `supported_nips`. Set `true` only when the relay actually emits and
    /// gates on NIP-43 events — i.e. has a stable key AND enforces
    /// membership. NIP-43 events are verified against `self`, so it is a
    /// programmer error to advertise NIP-43 without a `relay_self`.
    ///
    /// `admin_api` is the canonical admin API origin, advertised only when the
    /// admin surface is configured; a per-deployment scalar derived from
    /// config by the caller (see [`nip11_document`]).
    ///
    /// `gif_provider` is a config-derived provider identifier. When present,
    /// `build` advertises the provider-agnostic `buzz-gif` extension and the
    /// relay-relative metadata search endpoint. It must never contain a
    /// provider credential.
    pub(crate) fn build(
        relay_self: Option<&str>,
        icon: Option<&str>,
        flags: RelayCapabilityFlags,
        max_message_length: usize,
        pairing_relay_url: Option<&str>,
        admin_api: Option<&str>,
        gif_provider: Option<&str>,
    ) -> Self {
        let RelayCapabilityFlags {
            advertise_nip43,
            advertise_fi,
            advertise_search_has,
        } = flags;
        debug_assert!(
            !advertise_nip43 || relay_self.is_some(),
            "advertise_nip43=true requires relay_self=Some — NIP-43 events are verified against `self`"
        );

        let mut supported_nips = SUPPORTED_NIPS.to_vec();
        if advertise_nip43 {
            supported_nips.push(NIP_RELAY_MEMBERSHIP);
        }

        let mut supported_extensions = vec![
            "nip-er".to_string(),
            "nip-ar".to_string(),
            // NIP-CL: identity tags, labels and system channels.
            "nip-cl".to_string(),
            // NIP-SR: kind:39012 tells a key its own staff role.
            "nip-sr".to_string(),
            // One-shot WebSocket REQ for signed kind:39000 by listed name.
            buzz_core::channel_lookup::EXTENSION.to_string(),
            // Bridge `/query` search accepts `search_sort: "newest"`.
            "buzz-search-sort".to_string(),
            // Bridge `/query` search accepts `search_from: "people" | "agents"`.
            "buzz-search-from".to_string(),
            // NIP-FI: Git proofs can bind the exact endpoint and HTTP method.
            "buzz-git-exact-proof".to_string(),
            // kind:9002 `unlisted` (NOSTR.md, Unlisted channels). A relay
            // without it ignores the tag beside `visibility`, so a client
            // checks this before opening a channel as unlisted.
            "buzz-unlisted-channels".to_string(),
            // kind:9007/9002 `admin_adds` (NOSTR.md, Admin-only adds). A
            // relay without it ignores the tag, so any member could still add
            // people; a client checks this before turning it on.
            "buzz-admin-adds".to_string(),
            // kind:9050 edits an existing Solo member's access.
            "buzz-solo-member-role".to_string(),
            // kind:41011 `["history","agents"]`: agents join this DM in place,
            // or nothing changes. A relay without it ignores or refuses the
            // tag, so a client checks this before sending it.
            "buzz-dm-agents".to_string(),
            // kind:9034 community grants (NOSTR.md, Community maintainers).
            "buzz-community-maintainers".to_string(),
        ];
        if advertise_search_has {
            // Bridge `/query` search accepts `search_has: ["link" | "media" |
            // "image" | "video" | "file" | "code"]` (OpenSearch only).
            supported_extensions.push("buzz-search-has".to_string());
        }
        let gif = gif_provider.map(|provider| {
            supported_extensions.push("buzz-gif".to_string());
            GifDescriptor {
                provider: provider.to_string(),
                search: crate::api::gifs::SEARCH_PATH.to_string(),
                share: crate::api::gifs::SHARE_PATH.to_string(),
            }
        });

        // NIP-FI discovery descriptor. Per [FI-TRACE-DISCOVERY-PRIVATE], the
        // document is byte-identical across all enrollment modes — no issuer
        // URLs, audiences, claim names, or per-tenant details. Only the
        // capability fact (core transport profile + freshness class) is public.
        let federated_identity = advertise_fi.then(|| {
            serde_json::json!({
                "core": "client-attached",
                "assertion_freshness": {
                    "class": "offline-jwt",
                    "maximum_residual_upstream_revocation_seconds": null
                }
            })
        });

        Self {
            name: "Buzz Relay".to_string(),
            description: "Buzz — private team communication relay".to_string(),
            icon: icon.filter(|s| !s.is_empty()).map(|s| s.to_string()),
            read_state_snapshot: None,
            membership_snapshot: None,
            membership_public: None,
            live_mentions: None,
            buzz_v1: None,
            artifacts: serde_json::json!({
                "version": 1, "revision_kind": 45010, "removal_kind": 45011,
                "query": "/query", "count": "/count",
                "modes": ["current", "history", "head"],
                "sync": {
                    "version": 1,
                    "max_events": buzz_core::artifact_sync::MAX_SYNC_EVENTS,
                },
                "websocket_query_extensions": true,
                "max_tags": buzz_core::artifact::MAX_TAGS,
                "max_tag_name_bytes": buzz_core::artifact::MAX_TAG_NAME_BYTES,
                "max_tag_value_bytes": buzz_core::artifact::MAX_TAG_VALUE_BYTES,
                "max_tag_bytes": buzz_core::artifact::MAX_TAG_BYTES,
                "max_predicates": buzz_core::artifact::MAX_PREDICATES,
                "max_values": buzz_core::artifact::MAX_QUERY_VALUES,
                "max_page_size": buzz_core::artifact::MAX_PAGE_SIZE,
                "max_offset": buzz_core::artifact::MAX_OFFSET, "max_filters": 1, "query_timeout_ms": 2000
            }),
            pubkey: None,
            contact: None,
            supported_nips,
            supported_extensions: Some(supported_extensions),
            push: None,
            send_later: None,
            software: "https://github.com/block/buzz".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            source_sha: advertised_source_sha(crate::build_info::source_sha()),
            limitation: Some(relay_limitation(max_message_length, advertise_fi)),
            pairing_relay_url: pairing_relay_url.map(str::to_string),
            admin_api: admin_api.map(str::to_string),
            webhook_gateway_api: None,
            gif,
            relay_self: relay_self.map(|s| s.to_string()),
            federated_identity,
            requires_nip_fi: false,
            workflow_agent_mentions: buzz_workflow::AgentMentions::Any,
        }
    }
}

/// Axum handler that returns the NIP-11 relay information document as JSON.
pub async fn relay_info_handler(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::state::AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    nip11_response(&state, raw_host).await
}

fn push_descriptor(
    push_configured: bool,
    relay_url: &str,
    executor_key_id: &str,
    relay_keypair: &nostr::Keys,
    tenant_host: Option<&str>,
) -> Option<serde_json::Value> {
    let host = tenant_host?;
    push_configured.then_some(())?;
    let scheme = if relay_url.starts_with("wss://") {
        "wss"
    } else {
        "ws"
    };
    Some(serde_json::json!({
        "origin": format!("{scheme}://{host}"),
        "keys": [{
            "id": executor_key_id,
            "pubkey": relay_keypair.public_key().to_hex(),
            "current": true
        }],
        "push_kinds": crate::handlers::push_lease::PUSH_KINDS,
        "h_grammar": "uuid-v4-lowercase",
        "class_support": {"apns": ["default"]},
        "limitation": {
            "max_lease_ttl": 2592000,
            "max_leases_per_pubkey": 16,
            "max_subscriptions_per_lease": 16,
            "max_kinds": 16,
            "max_authors": 20,
            "max_h": 50,
            "max_tag_values": 20,
            "max_ignore": 8,
            "max_content_len": 65536,
            "max_plaintext_len": 32768,
            "max_endpoint_len": 4096,
            "max_string_len": 512
        }
    }))
}

/// Builds the served NIP-11 document for a request arriving on `raw_host`.
///
/// Centralised so the content-negotiated root handler and the dedicated
/// `/info` endpoint can't drift apart. Every input to `RelayInfo::build`
/// stays a pre-derived scalar: [`nip11_facts`] (config + keypair) plus the
/// host-scoped workspace icon. Optional provider capabilities are passed as
/// config-derived scalar identifiers; no provider credential enters NIP-11.
pub(crate) async fn nip11_response(
    state: &crate::state::AppState,
    raw_host: &str,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut response = match nip11_document(state, raw_host).await {
        Ok(document) => axum::Json(document).into_response(),
        Err(response) => response,
    };
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

#[allow(clippy::result_large_err)] // Axum responses carry the discovery denial contract.
pub(crate) async fn nip11_document(
    state: &crate::state::AppState,
    raw_host: &str,
) -> Result<RelayInfo, axum::response::Response> {
    use axum::response::IntoResponse;
    let mut headers = axum::http::HeaderMap::new();
    if let Ok(host) = axum::http::HeaderValue::from_str(raw_host) {
        headers.insert(axum::http::header::HOST, host);
    }
    let policy = if state.config.nip_fi.mode.is_off() {
        // Off discovery uses ordinary tenant routing, independent of FI policy
        // and issuer dependencies. A missing tenant remains a routing refusal.
        let tenant = crate::tenant::bind_community(state, raw_host)
            .await
            .map_err(|_| {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    "relay: no community is configured for this host",
                )
                    .into_response()
            })?;
        crate::nip_fi_policy::Policy {
            community_id: *tenant.community().as_uuid(),
            mode: state.config.nip_fi.mode,
            required: false,
            policy_required: false,
            mapped: true,
        }
    } else {
        crate::nip_fi_policy::resolve(state, &headers).await?
    };
    if !state.config.nip_fi.mode.is_off() && policy.policy_required {
        // Required implies a usable binding and verifier, not merely a bit.
        state
            .nip_fi_communities()
            .resolve(&headers)
            .await
            .map_err(crate::nip_fi_core::http_denial)?;
        if !crate::nip_fi_policy::required_dependencies_ready(state) {
            return Err(crate::nip_fi_core::http_denial(
                buzz_auth::DenialClass::AuthorizationUnavailable,
            ));
        }
    }
    let tenant = policy.tenant(raw_host);
    let members_only = match tenant.as_ref() {
        Some(tenant) => crate::members_only::for_tenant(state, tenant)
            .await
            .map_err(|_| {
                crate::nip_fi_core::http_denial(buzz_auth::DenialClass::AuthorizationUnavailable)
            })?,
        None => state.config.require_relay_membership,
    };
    let (relay_self, advertise_nip43) = nip11_facts(state, members_only);
    let icon = match tenant.as_ref() {
        Some(tenant) => workspace_icon_for_tenant(state, tenant).await,
        None => None,
    };
    let admin_api = admin_api_advertisement(state.config.admin.as_ref());
    let advertise_fi = state.config.nip_fi.mode.evaluates() || policy.required;
    let advertise_search_has = state.search.supports_search_has().await;
    let mut info = RelayInfo::build(
        relay_self.as_deref(),
        icon.as_deref(),
        RelayCapabilityFlags {
            advertise_nip43,
            advertise_fi,
            advertise_search_has,
        },
        state.config.max_frame_bytes,
        state.config.pairing_relay_url.as_deref(),
        admin_api.as_deref(),
        state.config.klipy.as_ref().map(|_| "klipy"),
    );
    if let Some(limitation) = info.limitation.as_mut() {
        limitation.max_not_before_delta = Some(
            state
                .feature_flags
                .startup(&crate::settings::MAX_NOT_BEFORE_DELTA),
        );
    }
    // `channel_type = group` (NOSTR.md, Groups). A relay without it refuses
    // the type on create; `BUZZ_GROUPS_ENABLED=false` turns creation off.
    if state.config.groups_enabled {
        info.supported_extensions
            .get_or_insert_default()
            .push("buzz-groups".to_string());
    }
    // Group mentions (NOSTR.md, Mentionable groups): mentionable groups are
    // published and found by `#t:["mentionable"]`, `g` tags are checked,
    // pushed and read by `#g`. A client offers group mentions only where it
    // is advertised.
    if state.config.mentionable_groups {
        info.supported_extensions
            .get_or_insert_default()
            .push("buzz-mentionable-groups".to_string());
    }
    info.webhook_gateway_api = state.config.webhook_gateway_api.clone();
    info.requires_nip_fi = policy.required;
    info.workflow_agent_mentions = state.config.workflow_agent_mentions;
    info.artifacts["incremental"] = crate::api::artifact_sync::capability();
    info.artifacts["summary"] = serde_json::json!({ "version": 1 });
    if let Some(tenant) = tenant.as_ref() {
        if let Some(profile) = crate::verified_profiles::discovery(state, tenant).await {
            if let Some(fi) = info.federated_identity.as_mut() {
                fi["public_profile"] = profile;
            }
        }
        if state.config.buzz_v1_enabled {
            use buzz_db::personal_read::{ELIGIBLE_KINDS, MAX_INTENTS};
            // An addition to version 2 pushes its `buzz-v1-<name>` onto
            // `supported_extensions` here (`docs/buzz-v1-activity.md`).
            info.buzz_v1 = Some(BuzzV1Descriptor {
                version: crate::api::buzz_v1::VERSION,
                base_path: crate::api::buzz_v1::BASE_PATH.to_owned(),
                retention_seconds: state.config.buzz_v1_retention_seconds,
                max_rows: buzz_db::activity::MAX_LIMIT,
                max_intents: MAX_INTENTS,
                eligible_kinds: ELIGIBLE_KINDS,
            });
            // An addition to version 2 is named here, only where `buzz_v1`
            // is served (`docs/buzz-v1-activity.md`).
            info.supported_extensions
                .get_or_insert_default()
                .push("buzz-v1-thread-follow".to_owned());
            info.supported_extensions
                .get_or_insert_default()
                .push("buzz-v1-carry-state".to_owned());
            info.supported_extensions
                .get_or_insert_default()
                .push("buzz-v1-follow-sync".to_owned());
            if state.config.buzz_v1_read_state_signal_enabled {
                info.supported_extensions
                    .get_or_insert_default()
                    .push(crate::api::buzz_v1::READ_STATE_SIGNAL_EXTENSION.to_string());
            }
        }
        if state.config.membership_snapshot_enabled {
            info.membership_snapshot = Some(serde_json::json!({
                "version": 1,
                "community_id": tenant.community().as_uuid(),
                "pubkey": state.relay_keypair.public_key().to_hex(),
                "kind": buzz_core::kind::KIND_MEMBERSHIP_SNAPSHOT,
                "max_channels": buzz_db::membership_snapshot::MAX_CHANNELS,
                "max_response_bytes": buzz_db::membership_snapshot::MAX_RESPONSE_BYTES,
            }));
        }
        if state.config.membership_public_enabled {
            info.membership_public = Some(serde_json::json!({
                "version": 1,
                "community_id": tenant.community().as_uuid(),
                "pubkey": state.relay_keypair.public_key().to_hex(),
                "kind": buzz_core::kind::KIND_MEMBERSHIP_PUBLIC,
                "max_channels": buzz_db::membership_snapshot::MAX_CHANNELS,
                "max_response_bytes": buzz_db::membership_snapshot::MAX_RESPONSE_BYTES,
            }));
        }
        if state.config.live_mentions_enabled {
            info.supported_extensions
                .get_or_insert_default()
                .push(crate::addressed::EXTENSION.to_string());
            info.live_mentions = Some(crate::addressed::descriptor(
                state.config.send_buffer_size,
                state.config.mentionable_groups,
            ));
        }
        info.read_state_snapshot = Some(serde_json::json!({
            "version": 1,
            "community_id": tenant.community().as_uuid(),
            "max_events": buzz_db::read_state::MAX_SNAPSHOT_EVENTS,
            "max_event_array_bytes": buzz_db::read_state::MAX_SNAPSHOT_BYTES,
        }));
        use crate::handlers::scheduled_send;
        if let Some(send_later) = scheduled_send::descriptor(state, tenant.community()) {
            info.supported_extensions
                .get_or_insert_default()
                .push(scheduled_send::EXTENSION.to_string());
            info.send_later = Some(send_later);
        }
    }
    let tenant_host = if state.config.push_enabled {
        tenant.as_ref().map(|tenant| tenant.host().to_owned())
    } else {
        None
    };
    if let Some(push) = push_descriptor(
        state.config.push_enabled,
        &state.config.relay_url,
        &state.config.push_executor_key_id,
        &state.relay_keypair,
        tenant_host.as_deref(),
    ) {
        info.supported_extensions
            .get_or_insert_default()
            .extend(push_extensions(state.config.push_lease_v2_advertised));
        if state.config.push_lease_v2_advertised && info.buzz_v1.is_some() {
            info.supported_extensions
                .get_or_insert_default()
                .push(crate::api::buzz_v1::PUSH_ELIGIBLE_EXTENSION.to_owned());
        }
        // A lease subscription may opt into group mentions (`groups`) only
        // where the relay advertises it: push on and group mentions on.
        if state.config.mentionable_groups {
            info.supported_extensions
                .get_or_insert_default()
                .push("buzz-push-groups".to_string());
        }
        info.push = Some(push);
    }
    Ok(info)
}

/// The extension names listed beside a push descriptor: the push contract,
/// and lease plaintext v2 once the operator says every relay node behind the
/// origin accepts it.
fn push_extensions(lease_v2_advertised: bool) -> Vec<String> {
    let v2 = lease_v2_advertised.then_some(crate::handlers::push_lease::LEASE_V2_EXTENSION);
    ["buzz-push-v1"]
        .into_iter()
        .chain(v2)
        .map(str::to_string)
        .collect()
}

/// Fetch the icon for the same immutable tenant that supplied NIP-11 policy.
/// A decoration lookup failure omits the icon.
async fn workspace_icon_for_tenant(
    state: &crate::state::AppState,
    tenant: &buzz_core::TenantContext,
) -> Option<String> {
    state
        .db
        .get_community_icon(Scope::Home(tenant.community()))
        .await
        .ok()
        .flatten()
}

/// Derives the two NIP-11 facts that depend on runtime config:
///
/// - `relay_self`: the NIP-11 `self` pubkey, set whenever the relay has a
///   stable signing key. Consumed by NIP-29 (group metadata verification)
///   and NIP-43, among others. Ephemeral keys are excluded because they
///   change on restart, leaving previously-signed events unverifiable.
/// - `advertise_nip43`: whether to list NIP-43 in `supported_nips`. True
///   only when this community enforces membership AND we have a stable key
///   (NIP-43 events must be verifiable against `self`).
///
/// Centralised so the content-negotiated root handler and the dedicated
/// `/info` endpoint can't drift apart.
pub(crate) fn nip11_facts(
    state: &crate::state::AppState,
    members_only: bool,
) -> (Option<String>, bool) {
    let has_stable_key = state.config.relay_private_key.is_some();
    let relay_self = has_stable_key.then(|| state.relay_keypair.public_key().to_hex());
    let advertise_nip43 = has_stable_key && members_only;
    (relay_self, advertise_nip43)
}

/// Derives the NIP-11 `admin_api` advertisement: the canonical admin API
/// origin, present iff the admin surface is configured
/// (`config.admin.is_some()`), absent otherwise — never an empty string.
///
/// The origin is derived purely from the configured admin host by
/// [`crate::api::admin::admin_api_origin`] (loopback → `http`, else `https`),
/// so it is a per-deployment scalar with no unscoped DB/tenant input, keeping
/// [`RelayInfo::build`] within its static-input contract.
fn admin_api_advertisement(admin: Option<&crate::config::AdminConfig>) -> Option<String> {
    admin.map(|admin| crate::api::admin::admin_api_origin(&admin.host))
}

/// Multi-tenant conformance static-input fence (surface row "NIP-11 relay info
/// and relay `self`").
///
/// The conformance obligation: `RelayInfo::build` "must not grow unscoped
/// DB/search/audit inputs", so an unauthenticated NIP-11 read can never become
/// an enumeration oracle for *other* communities. `build` takes only static
/// and scalar inputs — the per-deployment facts arrive pre-derived through
/// [`nip11_facts`] (config + relay keypair). Host-scoped policy and optional
/// presentation fields are resolved before construction or assigned afterward
/// as scalars by [`nip11_document`]. These lookups can surface only the
/// requesting host's own community state.
///
/// This const binds `RelayInfo::build` to its **exact** allowed signature. The
/// moment someone adds a `&Db`, `&AppState`, a search handle, an audit handle,
/// or any other unscoped input, the function pointer's type stops matching and
/// **this file fails to compile** — turning a silent cross-tenant leak into a
/// hard build break, the same way a deny-lint would. If you must change this
/// signature, you are changing the conformance contract: update the conformance
/// doc and prove the new input is host-scoped, not unscoped, first.
#[allow(clippy::type_complexity)]
const _RELAY_INFO_BUILD_STATIC_INPUT_FENCE: fn(
    Option<&str>,
    Option<&str>,
    RelayCapabilityFlags,
    usize,
    Option<&str>,
    Option<&str>,
    Option<&str>,
) -> RelayInfo = RelayInfo::build;

#[cfg(test)]
mod tests {
    // Clients attach evidence only when the relay advertises NIP-FI, so a
    // shadow relay must serve enforce's exact document. Mutation: gating on
    // `enforces()` makes shadow serve Off's document → RED.
    #[tokio::test]
    async fn shadow_serves_the_same_nip11_document_as_enforce() {
        use buzz_auth::NipFiMode;
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        let mut docs = Vec::new();
        for mode in [NipFiMode::Off, NipFiMode::Enforce, NipFiMode::Shadow] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.nip_fi.mode = mode;
            state.config = std::sync::Arc::new(config);
            let mut document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(document["requires_nip_fi"], mode.enforces());
            document.as_object_mut().unwrap().remove("requires_nip_fi");
            docs.push(document);
        }
        assert_ne!(docs[0], docs[1], "enforce advertises NIP-FI");
        assert_eq!(docs[2], docs[1]);
    }

    #[tokio::test]
    async fn advertises_the_relay_wide_workflow_agent_mentions_mode() {
        use buzz_workflow::AgentMentions;
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for (mode, wire) in [(AgentMentions::Any, "any"), (AgentMentions::Owner, "owner")] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.workflow_agent_mentions = mode;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(document["workflow_agent_mentions"], wire);
        }
    }

    /// The flags that are on.
    struct On(&'static [&'static crate::settings::registry::Live<bool>]);

    impl crate::settings::flags::FlagEvaluator for On {
        fn bool_value(
            &self,
            key: &str,
            _: &crate::settings::flags::EvaluationContext,
            _: bool,
        ) -> Option<bool> {
            Some(self.0.iter().any(|on| on.key == key))
        }

        fn int_value(
            &self,
            _: &str,
            _: &crate::settings::flags::EvaluationContext,
            _: i64,
        ) -> Option<i64> {
            None
        }

        fn str_value(
            &self,
            _: &str,
            _: &crate::settings::flags::EvaluationContext,
            _: &str,
        ) -> Option<String> {
            None
        }
    }

    // A client sends lease v2 only where NIP-11 lists `buzz-push-lease-v2`
    // beside `buzz-push-v1`, so the document lists it exactly while
    // `BUZZ_PUSH_LEASE_V2_ADVERTISED` is on. Mutations: list it with the
    // setting off, drop it with it on, or ignore the setting → RED.
    #[tokio::test]
    async fn lease_v2_is_advertised_only_while_the_operator_setting_is_on() {
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for advertised in [true, false] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.push_enabled = true;
            config.push_lease_v2_advertised = advertised;
            config.buzz_v1_enabled = true;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                document["supported_extensions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v == "buzz-v1-push-eligible"),
                advertised
            );
            let push: Vec<&str> = document["supported_extensions"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|name| name.as_str())
                .filter(|name| name.starts_with("buzz-push"))
                .collect();
            let expected: &[&str] = if advertised {
                &["buzz-push-v1", "buzz-push-lease-v2"]
            } else {
                &["buzz-push-v1"]
            };
            assert_eq!(push, expected, "advertised={advertised}");
        }
    }

    // A client offers groups only where NIP-11 advertises `buzz-groups`, so
    // the document carries it exactly when `BUZZ_GROUPS_ENABLED` is on.
    #[tokio::test]
    async fn buzz_groups_is_advertised_only_while_group_creation_is_on() {
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for groups_enabled in [true, false] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.groups_enabled = groups_enabled;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let extensions = document["supported_extensions"].as_array().unwrap();
            assert_eq!(
                extensions.contains(&serde_json::json!("buzz-groups")),
                groups_enabled
            );
        }
    }

    // A lease may opt into group mentions only where the relay advertises
    // `buzz-push-groups`: push on and group mentions on.
    #[tokio::test]
    async fn buzz_push_groups_is_advertised_only_with_push_and_group_mentions() {
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for (push_enabled, mentionable_groups) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.push_enabled = push_enabled;
            config.mentionable_groups = mentionable_groups;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let advertised = document["supported_extensions"]
                .as_array()
                .is_some_and(|e| e.contains(&serde_json::json!("buzz-push-groups")));
            assert_eq!(
                advertised,
                push_enabled && mentionable_groups,
                "push {push_enabled}, groups {mentionable_groups}"
            );
        }
    }

    // `live_mentions.reader_groups` is the opt-in for reading the mentions of
    // the reader's groups. Clients build against this exact shape: it is
    // present only while group mentions are on, and `buzz-live-mentions`
    // stays listed either way.
    // Mutation: emit it with the switch off, change the marker value or the
    // kinds, or drop `buzz-live-mentions` → RED.
    #[tokio::test]
    async fn live_mentions_reader_groups_is_advertised_only_while_the_switch_is_on() {
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for mentionable_groups in [true, false] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.live_mentions_enabled = true;
            config.mentionable_groups = mentionable_groups;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let extensions = document["supported_extensions"].as_array().unwrap();
            assert!(extensions.contains(&serde_json::json!("buzz-live-mentions")));
            let live = &document["live_mentions"];
            assert!(live.get("max_g_values").is_none());
            if mentionable_groups {
                assert_eq!(
                    live["reader_groups"],
                    serde_json::json!({
                        "marker": {"tag": "t", "value": "buzz:mentions-groups"},
                        "kinds": [9, 40002, 40003, 45001, 45003],
                    })
                );
            } else {
                assert!(live.get("reader_groups").is_none(), "{live}");
            }
        }
    }

    // Clients offer group mentions only where the relay advertises
    // `buzz-mentionable-groups`: exactly when `BUZZ_MENTIONABLE_GROUPS` is on.
    #[tokio::test]
    async fn buzz_mentionable_groups_is_advertised_only_while_the_switch_is_on() {
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        for mentionable_groups in [true, false] {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.mentionable_groups = mentionable_groups;
            state.config = std::sync::Arc::new(config);
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let extensions = document["supported_extensions"].as_array().unwrap();
            assert_eq!(
                extensions.contains(&serde_json::json!("buzz-mentionable-groups")),
                mentionable_groups
            );
        }
    }

    // A client publishes instructions only under a valid descriptor, and a
    // relay serves one only where send later is enabled.
    #[tokio::test]
    async fn send_later_is_advertised_only_where_a_switch_is_on() {
        use crate::handlers::scheduled_send::{ACCEPTING_FLAG, ENABLED_FLAG};
        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        base.tenant_host_cache.insert(
            "relay.example".into(),
            (
                buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
                std::time::Instant::now(),
            ),
        );
        // Without a stable relay key (NIP-11 `self`), send_later MUST NOT be served.
        {
            let mut no_self = (*base).clone();
            let mut config = (*no_self.config).clone();
            config.relay_private_key = None;
            no_self.config = std::sync::Arc::new(config);
            no_self.feature_flags =
                std::sync::Arc::new(crate::settings::provider::FeatureFlags::from_evaluator(
                    "test",
                    std::sync::Arc::new(On(&[ACCEPTING_FLAG, ENABLED_FLAG])),
                ));
            let document = serde_json::to_value(
                super::nip11_document(&no_self, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(document.get("self").is_none());
            assert!(document.get("send_later").is_none());
            let extensions = document["supported_extensions"].as_array().unwrap();
            assert!(!extensions.contains(&serde_json::json!("nip-sl")));
        }

        const CASES: [(&[&crate::settings::registry::Live<bool>], Option<bool>); 4] = [
            (&[], None),
            (&[ENABLED_FLAG], Some(false)),
            (&[ACCEPTING_FLAG], Some(true)),
            (&[ACCEPTING_FLAG, ENABLED_FLAG], Some(true)),
        ];
        for (on, accepting) in CASES {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.relay_private_key = Some(state.relay_keypair.secret_key().to_secret_hex());
            state.config = std::sync::Arc::new(config);
            state.feature_flags =
                std::sync::Arc::new(crate::settings::provider::FeatureFlags::from_evaluator(
                    "test",
                    std::sync::Arc::new(On(on)),
                ));
            let document = serde_json::to_value(
                super::nip11_document(&state, "relay.example")
                    .await
                    .unwrap(),
            )
            .unwrap();
            let extensions = document["supported_extensions"].as_array().unwrap();
            assert_eq!(
                extensions.contains(&serde_json::json!("nip-sl")),
                accepting.is_some(),
                "{} flags on",
                on.len()
            );
            let Some(accepting) = accepting else {
                assert!(document.get("send_later").is_none());
                continue;
            };
            assert_eq!(
                document["send_later"],
                serde_json::json!({
                    "v": 1,
                    "accepting": accepting,
                    "kinds": [9],
                    "limitation": {
                        "max_not_before_delta": 10_368_000,
                        "max_pending": 100,
                        "release_window": 900,
                        "text_retention": 604_800,
                        "status_retention": 2_592_000,
                        "max_content_len": 393_216,
                    },
                })
            );
            // A complete read is one page of up to twice the pending quota.
            assert!(document["limitation"]["max_limit"].as_i64().unwrap() >= 200);
        }
    }

    use super::*;

    #[test]
    fn push_descriptor_is_gated_by_gateway_configuration_and_tenant_binding() {
        let keys = nostr::Keys::generate();
        assert!(
            push_descriptor(false, "ws://relay", "key", &keys, Some("tenant.example")).is_none()
        );
        assert!(push_descriptor(true, "ws://relay", "key", &keys, None).is_none());
        let descriptor = push_descriptor(true, "ws://relay", "key", &keys, Some("tenant.example"))
            .expect("configured push descriptor");
        assert_eq!(descriptor["origin"], "ws://tenant.example");
        assert_eq!(
            descriptor["push_kinds"],
            serde_json::json!(crate::handlers::push_lease::PUSH_KINDS)
        );
        // Shipped phones reject a descriptor with a member they don't know,
        // so its members stay exactly these.
        let members: std::collections::BTreeSet<&str> = descriptor
            .as_object()
            .expect("descriptor object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            members,
            [
                "class_support",
                "h_grammar",
                "keys",
                "limitation",
                "origin",
                "push_kinds"
            ]
            .into()
        );
        // A v2 lease carrying `skip_aware`, as a client sends where the
        // relay offers v2, parses.
        let lease = r#"{"v":2,"origin":"o","generation":1,"active":true,"transport":"apns","endpoint":"token","subscriptions":[],"skip_aware":true}"#;
        let parsed = crate::handlers::push_lease::parse_plaintext(lease, 4096)
            .expect("an offered v2 lease parses");
        assert!(parsed.skip_aware);
    }

    #[test]
    fn supported_nips_includes_nip23_and_nip33() {
        // Tests the production SUPPORTED_NIPS constant directly — no Config::from_env()
        // needed, avoiding the env-var race with config.rs tests.
        assert!(
            SUPPORTED_NIPS.contains(&23),
            "NIP-23 (long-form content) must be advertised"
        );
        assert!(
            SUPPORTED_NIPS.contains(&33),
            "NIP-33 (parameterized replaceable) must be advertised"
        );
    }

    #[test]
    fn supported_nips_includes_nip38() {
        assert!(
            SUPPORTED_NIPS.contains(&38),
            "NIP-38 (user statuses) must be advertised"
        );
    }

    #[test]
    fn supported_nips_includes_nip56() {
        assert!(
            SUPPORTED_NIPS.contains(&56),
            "NIP-56 (reporting) must be advertised — kind:1984 ingest is live"
        );
    }

    #[test]
    fn build_advertises_buzz_repository_url() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert_eq!(info.software, "https://github.com/block/buzz");
    }

    #[test]
    fn source_sha_is_advertised_only_when_the_build_recorded_one() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(advertised_source_sha(sha).as_deref(), Some(sha));
        let long = format!("{sha}0");
        let non_hex = sha.replace('a', "g");
        for bad in ["unknown", "", "0123456", long.as_str(), non_hex.as_str()] {
            assert_eq!(advertised_source_sha(bad), None, "{bad:?}");
        }

        // The builder advertises exactly what this binary recorded. The SHA is
        // a compile-time constant, so this pins the wiring, not a value.
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            json.get("source_sha").and_then(|v| v.as_str()),
            advertised_source_sha(crate::build_info::source_sha()).as_deref()
        );

        // A build without a recorded SHA serializes no field at all.
        let mut info = info;
        info.source_sha = None;
        let json = serde_json::to_value(&info).expect("serialize");
        assert!(json.get("source_sha").is_none());
        info.source_sha = Some(sha.to_owned());
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(json["source_sha"], sha);
    }

    #[test]
    fn configured_pairing_relay_is_advertised_and_unset_value_is_omitted() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            Some("wss://pairing.buzz.xyz"),
            None,
            None,
        );
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            json.get("pairing_relay_url")
                .and_then(|value| value.as_str()),
            Some("wss://pairing.buzz.xyz")
        );

        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        let json = serde_json::to_value(&info).expect("serialize");
        assert!(json.get("pairing_relay_url").is_none());
    }

    #[test]
    fn gif_descriptor_and_extension_are_config_gated_and_credential_free() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            Some("klipy"),
        );

        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(json["gif"]["provider"], "klipy");
        assert_eq!(json["gif"]["search"], "/gifs/search");
        assert_eq!(json["gif"]["share"], "/gifs/share");
        assert!(json["supported_extensions"]
            .as_array()
            .expect("extensions")
            .contains(&serde_json::json!("buzz-gif")));
        assert!(!json.to_string().contains("api_key"));

        let unconfigured = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert!(unconfigured.gif.is_none());
        assert!(!unconfigured
            .supported_extensions
            .expect("extensions")
            .contains(&"buzz-gif".to_string()));
    }

    /// Clients refuse NIP-CL labels and system channels, newest-first
    /// search, unlisted channels, admin-only adds, and Solo role edits unless the relay says it
    /// supports them, so every document must advertise these extensions.
    #[test]
    fn advertises_channel_and_search_extensions() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        let extensions = info.supported_extensions.expect("extensions");
        assert!(extensions.contains(&"nip-cl".to_string()));
        assert!(extensions.contains(&"nip-sr".to_string()));
        assert!(extensions.contains(&"buzz-search-sort".to_string()));
        assert!(extensions.contains(&"buzz-search-from".to_string()));
        assert!(extensions.contains(&"buzz-git-exact-proof".to_string()));
        assert!(
            !extensions.contains(&"buzz-search-has".to_string()),
            "buzz-search-has must not be advertised by default (Postgres)"
        );
        let with_has = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags {
                advertise_search_has: true,
                ..RelayCapabilityFlags::default()
            },
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert!(with_has
            .supported_extensions
            .expect("extensions")
            .contains(&"buzz-search-has".to_string()));
        assert!(extensions.contains(&"buzz-unlisted-channels".to_string()));
        assert!(extensions.contains(&"buzz-admin-adds".to_string()));
        assert!(extensions.contains(&"buzz-solo-member-role".to_string()));
        assert!(extensions.contains(&"buzz-dm-agents".to_string()));
    }

    /// NIP-WP → NIP-11 mirror: a set workspace icon is served in the standard
    /// `icon` field; no icon (or a cleared, empty icon) omits the field
    /// entirely so the JSON matches pre-icon documents byte-for-byte.
    #[test]
    fn icon_is_mirrored_and_empty_or_absent_is_omitted() {
        let info = RelayInfo::build(
            None,
            Some("data:image/webp;base64,UklGRg=="),
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert_eq!(
            info.icon.as_deref(),
            Some("data:image/webp;base64,UklGRg==")
        );
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            json.get("icon").and_then(|v| v.as_str()),
            Some("data:image/webp;base64,UklGRg==")
        );

        for icon in [None, Some("")] {
            let info = RelayInfo::build(
                None,
                icon,
                RelayCapabilityFlags::default(),
                DEFAULT_MAX_FRAME_BYTES,
                None,
                None,
                None,
            );
            assert!(info.icon.is_none());
            let json = serde_json::to_value(&info).expect("serialize");
            assert!(
                json.get("icon").is_none(),
                "unset/cleared icon must omit the `icon` field, not serialize null/empty"
            );
        }
    }

    #[test]
    fn auth_required_is_advertised_true() {
        // REQ, EVENT, and COUNT all unconditionally require
        // `AuthState::Authenticated` (see `crates/buzz-relay/src/handlers/`),
        // so the NIP-11 doc must advertise it.
        assert!(relay_limitation(DEFAULT_MAX_FRAME_BYTES, false).auth_required);
    }

    #[test]
    fn max_message_length_uses_configured_frame_limit() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            262_144,
            None,
            None,
            None,
        );
        let limitation = info.limitation.expect("limitation");
        assert_eq!(limitation.max_message_length, Some(262_144));
    }

    #[test]
    fn supported_nips_are_sorted() {
        let mut sorted = SUPPORTED_NIPS.to_vec();
        sorted.sort();
        assert_eq!(
            SUPPORTED_NIPS,
            &sorted[..],
            "supported_nips should be sorted"
        );
    }

    #[test]
    fn nip43_not_in_static_supported_nips() {
        // NIP-43 advertisement is conditional on runtime config (stable signing
        // key + membership enforcement) and must NOT live in the static list.
        // The desktop pairing probe keys off this NIP — advertising it on
        // open relays misroutes pairing peers to a non-existent /pair sidecar.
        assert!(
            !SUPPORTED_NIPS.contains(&NIP_RELAY_MEMBERSHIP),
            "NIP-43 must be advertised only when advertise_nip43=true is passed to RelayInfo::build"
        );
    }

    /// Open relay, ephemeral key — both `self` and NIP-43 are absent.
    #[test]
    fn build_open_relay_ephemeral_key_omits_self_and_nip43() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert!(info.relay_self.is_none());
        assert!(!info.supported_nips.contains(&NIP_RELAY_MEMBERSHIP));
    }

    /// Open relay with a stable signing key (e.g. for NIP-29 group metadata
    /// signing): `self` MUST be advertised so clients can verify those
    /// events; NIP-43 must NOT be, because the relay isn't enforcing
    /// membership. This is the staging-default shape — the bug we're
    /// fixing — and the regression we must not reintroduce.
    #[test]
    fn build_open_relay_stable_key_advertises_self_but_not_nip43() {
        let pk = "0000000000000000000000000000000000000000000000000000000000000001";
        let info = RelayInfo::build(
            Some(pk),
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert_eq!(info.relay_self.as_deref(), Some(pk));
        assert!(!info.supported_nips.contains(&NIP_RELAY_MEMBERSHIP));
    }

    /// Membership-enforcing relay: both `self` and NIP-43 advertised.
    #[test]
    fn build_membership_relay_advertises_self_and_nip43() {
        let pk = "0000000000000000000000000000000000000000000000000000000000000001";
        let info = RelayInfo::build(
            Some(pk),
            None,
            RelayCapabilityFlags {
                advertise_nip43: true,
                ..RelayCapabilityFlags::default()
            },
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert_eq!(info.relay_self.as_deref(), Some(pk));
        assert!(info.supported_nips.contains(&NIP_RELAY_MEMBERSHIP));
    }

    /// NIP-43 events are verified against `self`; advertising NIP-43 without
    /// `self` would give clients no way to verify membership events. The
    /// debug_assert in `build` catches this in tests/debug builds.
    #[test]
    #[should_panic(expected = "advertise_nip43=true requires relay_self=Some")]
    fn build_nip43_without_self_panics_in_debug() {
        let _ = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags {
                advertise_nip43: true,
                ..RelayCapabilityFlags::default()
            },
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
    }

    fn admin_config(host: &str) -> crate::config::AdminConfig {
        crate::config::AdminConfig {
            host: host.to_string(),
            auth: crate::config::AdminAuth::Nip98,
            web_dir: None,
        }
    }

    /// The admin surface is unconfigured: `admin_api` must be absent, and the
    /// serialized document must omit the field entirely (not `null`).
    #[test]
    fn admin_api_absent_when_admin_surface_not_configured() {
        assert_eq!(admin_api_advertisement(None), None);

        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert!(info.admin_api.is_none());
        let json = serde_json::to_value(&info).expect("serialize");
        assert!(
            json.get("admin_api").is_none(),
            "unconfigured admin surface must omit the `admin_api` field"
        );
    }

    /// Loopback admin host → advertised as an `http://` origin (matches the
    /// NIP-98 canonicalizer's loopback rule so a discovered origin signs
    /// against the scheme the relay verifies).
    #[test]
    fn admin_api_advertised_as_http_for_loopback_host() {
        let advertised = admin_api_advertisement(Some(&admin_config("127.0.0.1:3000")));
        assert_eq!(advertised.as_deref(), Some("http://127.0.0.1:3000"));

        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            advertised.as_deref(),
            None,
        );
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            json.get("admin_api").and_then(|v| v.as_str()),
            Some("http://127.0.0.1:3000")
        );
    }

    /// Non-loopback admin host → advertised as an `https://` origin, with no
    /// path/query/fragment (a bare origin).
    #[test]
    fn admin_api_advertised_as_https_for_non_loopback_host() {
        let advertised = admin_api_advertisement(Some(&admin_config("admin.example.com")));
        assert_eq!(advertised.as_deref(), Some("https://admin.example.com"));
    }

    #[test]
    fn webhook_gateway_api_omitted_unless_set() {
        let info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        assert!(info.webhook_gateway_api.is_none());
        let json = serde_json::to_value(&info).expect("serialize");
        assert!(json.get("webhook_gateway_api").is_none());
    }

    #[test]
    fn webhook_gateway_api_serialized_when_set() {
        let mut info = RelayInfo::build(
            None,
            None,
            RelayCapabilityFlags::default(),
            DEFAULT_MAX_FRAME_BYTES,
            None,
            None,
            None,
        );
        info.webhook_gateway_api = Some("https://gateway.example.org".to_string());
        let json = serde_json::to_value(&info).expect("serialize");
        assert_eq!(
            json.get("webhook_gateway_api").and_then(|v| v.as_str()),
            Some("https://gateway.example.org")
        );
    }
}
