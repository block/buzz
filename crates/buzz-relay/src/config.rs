//! Relay configuration from environment variables.

use std::borrow::Cow;

use crate::settings;
use std::time::Duration;
use std::{collections::HashMap, net::SocketAddr};

use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::{error, warn};

/// Default maximum inbound WebSocket frame size in bytes.
///
/// Must comfortably exceed accepted event content sizes after Nostr JSON and
/// NIP-44 encryption overhead.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 512 * 1024;

/// Errors that can occur while loading relay configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The `BUZZ_BIND_ADDR` environment variable could not be parsed as a socket address.
    #[error("invalid BUZZ_BIND_ADDR: {0}")]
    InvalidBindAddr(String),
    /// A configuration value failed validation.
    #[error("invalid config: {0}")]
    InvalidValue(String),
}

/// Authentication mode for the deployment-admin API.
///
/// Configured by `BUZZ_ADMIN_AUTH`: unset/empty/`nip98` → `Nip98` (fail-secure
/// default), `disabled` → `Disabled`, anything else is a startup error.
///
/// # Role resolution (nip98 mode only)
///
/// In `nip98` mode the authenticated pubkey is resolved to an
/// `AdminPrincipal` at request time via [`crate::api::admin::auth::lookup_admin_principal`]:
/// - `Operator/Config` if pubkey ∈ `RELAY_OPERATOR_PUBKEYS`
/// - `Operator/OwnerFallback` if pubkey == `RELAY_OWNER_PUBKEY` **and**
///   `RELAY_OPERATOR_PUBKEYS` is empty (evaluated from config, never runtime rows)
/// - `Moderator/Db` from the `relay_operators` table otherwise
/// - `None` → 403 (no fall-through role, ever)
///
/// Disabled mode serves every moderation read and refuses writes and staffing.
/// NIP-98 mode is read-write per resolved principal.
#[derive(Debug, Clone)]
pub enum AdminAuth {
    /// Authentication disabled. The operator has explicitly asserted
    /// that the admin API is protected at the network layer (reverse proxy,
    /// VPN, firewall). `Host`/`Origin` checks remain active as defense-in-depth.
    /// Selected by `BUZZ_ADMIN_AUTH=disabled`.
    /// Every moderation read is served to anyone who can reach the relay;
    /// `authorize()` returns `NetworkTrusted` with no identity, so write and
    /// staffing routes always 403.
    Disabled,
    /// NIP-98 HTTP Auth. Every request must carry an `Authorization: Nostr`
    /// header containing a signed kind-27235 event. The authenticated pubkey
    /// is resolved to an [`crate::api::admin::auth::AdminPrincipal`] at request
    /// time from config + DB. Selected by `BUZZ_ADMIN_AUTH=nip98` or by leaving
    /// `BUZZ_ADMIN_AUTH` unset (fail-secure default). Read-write per resolved
    /// principal; attributes mutations to a distinct human operator.
    Nip98,
}

/// Deny-by-default deployment-admin configuration. Mutation and staffing routes
/// require a resolved principal (NIP-98 only); disabled mode serves reads only.
#[derive(Debug, Clone)]
pub struct AdminConfig {
    /// Exact admin HTTP authority.
    pub host: String,
    /// Authentication mode selected at startup.
    pub auth: AdminAuth,
    /// Optional admin SPA bundle directory.
    pub web_dir: Option<std::path::PathBuf>,
}

/// Relay-hosted policy content presented on join surfaces.
#[derive(Debug, Clone)]
pub struct JoinPolicyConfig {
    /// Operator-provided Terms of Service document in Markdown.
    pub terms_markdown: Option<String>,
    /// Operator-provided Privacy Policy document in Markdown.
    pub privacy_markdown: Option<String>,
    /// Whether join surfaces must collect an 18+ attestation.
    pub age_attestation_required: bool,
    /// Content-derived identifier binding receipts to the exact policy revision.
    pub version: String,
}

/// Optional KLIPY GIF-search integration owned by the relay operator.
///
/// The API key deliberately stays private and its [`Debug`] implementation is
/// redacted so dumping [`Config`] cannot disclose it.
#[derive(Clone)]
pub struct KlipyConfig {
    api_key: String,
}

impl KlipyConfig {
    /// Return the key only to the outbound KLIPY client.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }
}

impl std::fmt::Debug for KlipyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KlipyConfig")
            .field("api_key", &"[REDACTED]")
            .finish()
    }
}

/// Maximum configured jitter, leaving ten seconds of the hard-drain budget for
/// WebSocket close-frame delivery after the final delayed cancellation.
pub const MAX_DRAIN_JITTER_MS: u64 = 20_000;

/// Relay runtime configuration, loaded from environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address the relay HTTP/WebSocket server binds to.
    pub bind_addr: SocketAddr,
    /// Postgres database connection URL.
    pub database_url: String,
    /// Optional read-replica connection URL (e.g. an Aurora `cluster-ro-`
    /// endpoint). Unset means all reads stay on the writer.
    pub read_database_url: Option<String>,
    /// Replica read budget `B` in milliseconds (`BUZZ_REPLICA_READ_MAX_AGE_MS`).
    /// `0` (the default) disables bounded-staleness replica routing; see
    /// [`buzz_db::DbConfig::replica_read_max_age_ms`].
    pub replica_read_max_age_ms: u64,
    /// Replica fence heartbeat interval in milliseconds
    /// (`BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS`). Unset (`0`) selects the
    /// default; set values must lie within the accepted range. See
    /// [`buzz_db::DbConfig::replica_fence_probe_interval_ms`].
    pub replica_fence_probe_interval_ms: u64,

    /// Upper bound, in milliseconds, of the per-connection random delay applied
    /// when sending the `1012 Service Restart` close frame during graceful
    /// shutdown (`BUZZ_DRAIN_JITTER_MS`). Each live connection is closed after
    /// an independent delay drawn uniformly from `[1, drain_jitter_ms]` when
    /// jitter is enabled, which
    /// spreads client reconnects across the window instead of releasing the
    /// whole pod's sockets in one instant (the reconnect thundering herd that
    /// drives DB pool-timeout bursts on rolling deploys).
    ///
    /// Default `0` reproduces the previous all-at-once close. Values above
    /// [`MAX_DRAIN_JITTER_MS`] are capped, leaving headroom under the relay's
    /// 30-second hard-drain timeout for close-frame delivery.
    pub drain_jitter_ms: u64,
    /// Redis connection URL used by the pub/sub manager.
    pub redis_url: String,
    /// Maximum connections in the Postgres writer/reader pools. Defaults to 50.
    ///
    /// The `buzz-db` default of 20 was sized for a handful of pods against
    /// `max_connections=100`. Against Aurora (~5,000 connections) that cap
    /// is the binding constraint: a burst of concurrent handlers exhausts
    /// the per-pod pool and requests fail on acquire timeout while the
    /// database sits idle.
    pub db_pool_size: u32,
    /// Maximum connections in the Postgres read-replica pool
    /// (`BUZZ_DB_READ_POOL_SIZE`). Defaults to `db_pool_size`. Sized
    /// independently so reader capacity can be tuned against the replica's
    /// headroom without touching the writer pool.
    pub db_read_pool_size: Option<u32>,
    /// Dedicated primary search pool ceiling (BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE).
    pub db_primary_search_pool_size: Option<u32>,
    /// Warm floor of the read-replica pool (`BUZZ_DB_READ_POOL_MIN`). `None`
    /// keeps one fifth of the reader ceiling. See
    /// [`buzz_db::DbConfig::read_min_connections`].
    pub db_read_pool_min: Option<u32>,
    /// Connection lifetime ceiling for the writer and reader pools
    /// (`BUZZ_DB_MAX_LIFETIME_SECS`). `None` keeps the `buzz-db` default.
    /// See [`buzz_db::DbConfig::max_lifetime_secs`].
    pub db_max_lifetime_secs: Option<u64>,
    /// Retirement window before that ceiling
    /// (`BUZZ_DB_MAX_LIFETIME_JITTER_SECS`; `0` disables). `None` keeps the
    /// `buzz-db` default. See
    /// [`buzz_db::DbConfig::max_lifetime_jitter_secs`].
    pub db_max_lifetime_jitter_secs: Option<u64>,
    /// Public WebSocket URL of this relay, advertised in NIP-11.
    pub relay_url: String,
    /// Public WebSocket URL of the dedicated device-pairing relay, when configured.
    pub pairing_relay_url: Option<String>,
    /// HTTPS origin of the webhook gateway's user API, advertised in NIP-11.
    /// Unset when `BUZZ_WEBHOOK_GATEWAY_API` is absent or empty.
    pub webhook_gateway_api: Option<String>,
    /// Maximum number of concurrent WebSocket connections.
    pub max_connections: usize,
    /// Maximum number of concurrently executing message handlers.
    pub max_concurrent_handlers: usize,
    /// Per-connection outbound message buffer size (number of messages).
    pub send_buffer_size: usize,
    /// Maximum inbound WebSocket frame size in bytes.
    pub max_frame_bytes: usize,
    /// Number of consecutive buffer-full events tolerated before cancelling a slow client.
    pub slow_client_grace_limit: u8,
    /// `BUZZ_CLIENT_IP_HEADER`: the request header whose IP access lines log
    /// as `client_ip`. `None` logs only the TCP `peer_addr`.
    pub client_ip_header: Option<axum::http::HeaderName>,
    /// Whether REST API requests must present a valid token. Independent of
    /// WebSocket protocol auth, which is *always* required by REQ/EVENT/COUNT.
    pub require_auth_token: bool,
    /// Opt-in private accessory API; disabled until explicitly deployed.
    pub buzz_v1_enabled: bool,
    /// Send and advertise the `/buzz/v1` read-state signal. It needs
    /// `buzz_v1_enabled` too. The signal travels on the community's global
    /// Redis topic, which every relay node reads, and a node without this
    /// code has no reader check for it. So it is set only after the whole
    /// fleet runs this code, and unset before a rollback. Dark by default.
    pub buzz_v1_read_state_signal_enabled: bool,
    /// Opt-in NIP-CL compact membership projection; dark by default.
    pub membership_snapshot_enabled: bool,
    /// Opt-in NIP-CL public memberships, independent of self discovery.
    pub membership_public_enabled: bool,
    /// Serve and advertise live mention subscriptions (`buzz-live-mentions`).
    /// Every relay always publishes the addressed topics; this flag only
    /// turns the subscription on, so it is set after the whole fleet runs
    /// the publishing code. Dark by default.
    pub live_mentions_enabled: bool,
    /// Author-time unread tracking duration, independent of NIP-RS retention.
    pub buzz_v1_retention_seconds: u32,
    /// UTC RFC 3339 cutover timestamp (`BUZZ_V1_HUMAN_UNREAD_SINCE`) after
    /// which every relay node maintains `person_*` on `channel_heads` and
    /// `thread_heads`. When set (with `buzz_v1_enabled`), `/buzz/v1/me/activity`
    /// rows emit `unread_from_person`. Unset omits the field.
    pub buzz_v1_human_unread_since: Option<chrono::DateTime<chrono::Utc>>,
    /// Comma-separated list of allowed CORS origins.
    /// If empty, permissive CORS is used (dev mode).
    /// Example: "tauri://localhost,http://localhost:3000"
    pub cors_origins: Vec<String>,
    /// Optional hex-encoded private key for the relay's signing keypair.
    /// If absent, a fresh keypair is generated at startup.
    pub relay_private_key: Option<String>,
    /// Optional Unix Domain Socket path. When set, the relay also listens on this
    /// UDS for traffic (e.g. service mesh sidecar). Health probes still use TCP.
    pub uds_path: Option<String>,
    /// TCP port for the health-only router (`/_liveness`, `/_readiness`, `/_status`).
    /// Separate from the app router so K8s probes bypass Istio and auth middleware.
    pub health_port: u16,
    /// TCP port for the Prometheus metrics exporter (`GET /metrics`).
    pub metrics_port: u16,
    /// Interval between read-only partition catalog audits.
    pub partition_audit_interval: Duration,
    /// Whether the partition manager may issue any partition DDL. Off also
    /// disables catch-all advancement.
    pub partition_manager_create_enabled: bool,
    /// Whether the partition manager may replace an empty right-edge catch-all
    /// with dedicated monthlies. Also enables periodic (not only startup) DDL.
    /// On by default; requires `partition_manager_create_enabled`.
    pub partition_manager_advance_enabled: bool,

    /// When true, NIP-42 pubkey-only authentication (no API token) is
    /// restricted to pubkeys in the `pubkey_allowlist` table. Users with valid
    /// API tokens bypass the allowlist entirely.
    /// Applies to all NIP-42 pubkey-only connections, regardless of `require_auth_token`.
    pub pubkey_allowlist_enabled: bool,

    /// When true, every authenticated request must also pass a relay-level
    /// membership check against the `relay_members` table.
    /// When false (default), the check is a no-op and all authenticated callers
    /// are permitted regardless of auth method (API token, NIP-42).
    pub require_relay_membership: bool,

    /// Whether this deployment can serve huddle (voice) audio.
    ///
    /// Huddle audio frames are relayed peer-to-peer *within a single pod*
    /// (`AudioRoomManager` is an in-process map; only huddle lifecycle events
    /// cross pods via Redis). Under horizontal scaling (any-pod-any-connection,
    /// plan §4 fork B) two peers in the same huddle can land on different pods
    /// and never hear each other. Rather than sticky-route huddles or ship a
    /// silent split-room (plan §5b, decided by Tyler), a horizontally-scaled
    /// deployment sets this `false` and the relay surfaces a clear, client-
    /// handleable "huddle audio unavailable" signal on join.
    ///
    /// Defaults to `true` so single-pod deployments (the N=1 case) keep today's
    /// behavior unchanged. Operators running multiple relay pods MUST set
    /// `BUZZ_HUDDLE_AUDIO_AVAILABLE=false` until the out-of-relay media/SFU
    /// service lands.
    pub huddle_audio_available: bool,

    /// Turn on the per-user mentions index (`BUZZ_USER_MENTIONS_INDEX`). Off
    /// by default. A relay with it on activates the index at startup (a
    /// durable marker in Postgres) and runs the worker that fills the
    /// `user_mentions` table. From activation on, every process queues the
    /// index's work, whatever its own setting, so a deletion or admin process
    /// needs no variable. Every community-deletion executor must purge that
    /// table before any worker writes it (`docs/database.md`, tenant-table
    /// rollout): turn it on one release after the release that lists the
    /// table, once no older executor can run.
    pub user_mentions_index: bool,

    /// Inter-relay mesh configuration (`BUZZ_MESH`, `BUZZ_MESH_BIND_ADDR`).
    /// Opt-in: mesh forms only when `BUZZ_MESH=on` is explicit. The default
    /// (absent/off) is exact single-instance behavior — no bind, no Redis
    /// registry write — so an image upgrade with untouched env is a strict
    /// no-regression rollout.
    pub mesh: buzz_relay_mesh::MeshConfig,

    /// Testbed-only reliable-stream echo consumer (`BUZZ_MESH_DEMO_ECHO`).
    /// When `on`, the owner side of an inbound reliable mesh stream echoes
    /// every validated `Data` frame back to the sender — a transport/
    /// session-routing smoke for cross-pod evidence runs, NOT a product flow.
    /// Same strict opt-in as `BUZZ_MESH`; default off means inbound reliable
    /// streams are accepted, logged, and closed (no session consumer yet).
    pub mesh_demo_echo: bool,

    /// Optional hex-encoded pubkey of the relay owner.
    /// When set, this pubkey is automatically bootstrapped into `relay_members`
    /// with the `owner` role on first startup.
    pub relay_owner_pubkey: Option<String>,

    /// Canonical HTTP origin of the deployment-global operator API.
    ///
    /// Every operator NIP-98 `u` tag is verified against this origin, independent
    /// of the inbound HTTP `Host` header and tenant registry. Required only to
    /// *use* the community-provisioning endpoints: when it is unset, those
    /// endpoints fail closed at request time (see
    /// `api::operator::authorize_operator_request`). It is NOT required at boot
    /// even when `RELAY_OPERATOR_PUBKEYS` is set, because that allowlist is
    /// shared with the NIP-98 admin console, which needs no origin. Set via
    /// `RELAY_OPERATOR_API_ORIGIN` as an `http://` or `https://` origin with no
    /// path, query, or fragment.
    pub relay_operator_api_origin: Option<String>,

    /// Deployment-level relay operator pubkeys allowed to use the
    /// `/operator/communities` management endpoints.
    ///
    /// Unlike `relay_owner_pubkey` (a role *within* the deployment community),
    /// operators span tenants: they may create new communities and bootstrap
    /// initial owners, but hold no implicit tenant membership row.
    /// When empty, only explicit Staff operators can use the management endpoints.
    ///
    /// Set via `RELAY_OPERATOR_PUBKEYS` as a comma-separated list of 64-char
    /// hex pubkeys. Invalid entries are rejected at startup (config error), not
    /// skipped — a typo must not silently disable an operator.
    pub relay_operator_pubkeys: Vec<String>,

    /// Serve multiple communities (default true). When false, only the
    /// normalized `relay_url` authority serves ordinary traffic; existing extra
    /// communities remain available to authenticated management and cleanup.
    /// Canonical startup bootstrap is preserved. Changes require a restart.
    /// Set via `BUZZ_MULTI_COMMUNITY_RELAY=true|false`.
    pub multi_community_relay: bool,

    /// Configured operator-listener identities and their HTTP(S) delivery URLs.
    pub operator_listener_delivery_urls: HashMap<String, url::Url>,

    /// Endpoint receiving each new per-community storage snapshot
    /// (`BUZZ_STORAGE_USAGE_URL`). Unset disables storage-usage delivery.
    pub storage_usage_delivery_url: Option<url::Url>,

    /// OpenSearch cluster for message search (`BUZZ_OPENSEARCH_URL`, with
    /// optional `BUZZ_OPENSEARCH_USERNAME` and `BUZZ_OPENSEARCH_PASSWORD`, or
    /// `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` and `BUZZ_OPENSEARCH_AWS_REGION`,
    /// and the settings of new indexes: `BUZZ_OPENSEARCH_INDEX_SHARDS`,
    /// `BUZZ_OPENSEARCH_INDEX_REPLICAS`, `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL`).
    /// When set, admitted messages are queued in the search outbox and the
    /// indexer keeps the index up to date; searches still use Postgres.
    pub opensearch: Option<buzz_search::opensearch::OpenSearchConfig>,

    /// Search indexer workers on the lease-holding instance
    /// (`BUZZ_SEARCH_INDEXER_WORKERS`, 1 to 32, default 1): how many bulk
    /// requests, each holding a database connection, it keeps in flight.
    /// Workers can share one community's queue. Their connections come from
    /// the indexer's own pool of workers + 2, not `BUZZ_DB_POOL_SIZE`, and
    /// only the lease holder opens any.
    pub search_indexer_workers: usize,

    /// Outbox rows claimed per search indexer batch
    /// (`BUZZ_SEARCH_INDEXER_BATCH_SIZE`, 1 to 10000, default 2000): how many
    /// documents each worker sends per bulk cycle and how many keys each
    /// backfill step queues.
    pub search_indexer_batch_size: i64,

    /// Allow NIP-OA owner attestation for relay membership.
    ///
    /// When `true` and `require_relay_membership` is also `true`, agents
    /// bearing a valid NIP-OA `auth` tag can authenticate by proving their
    /// owner is a relay member. The agent gets session-scoped access.
    ///
    /// On open relays (`require_relay_membership = false`), NIP-OA owner
    /// extraction for agent→owner backfill happens unconditionally (the
    /// signature is cryptographically self-proving). This flag only controls
    /// whether NIP-OA can grant membership access on closed relays.
    ///
    /// Default: `false`. Set via `BUZZ_ALLOW_NIP_OA_AUTH=true`.
    pub allow_nip_oa_auth: bool,

    /// Relay-owned KLIPY integration. Unset means GIF search is not advertised
    /// and its proxy routes return 404.
    pub klipy: Option<KlipyConfig>,

    /// Media storage configuration (S3/MinIO).
    pub media: buzz_media::MediaConfig,
    /// Channel media authorization rollout: off, shadow, or enforce.
    pub media_read_mode: crate::api::media_access::MediaReadMode,
    /// Maximum concurrent media uploads handled by one relay process.
    pub media_max_concurrent_uploads: usize,
    /// Maximum concurrent media uploads accepted from one pubkey.
    pub media_max_concurrent_uploads_per_pubkey: u32,
    /// Maximum media upload starts accepted from one pubkey per minute.
    pub media_uploads_per_minute: u32,

    /// Whether tamper-evident event/media audit logging is enabled. Defaults to true.
    /// This does not control the separate `moderation_actions` audit trail.
    /// Set `BUZZ_AUDIT_ENABLED=false` for deployments that do not require it.
    pub audit_enabled: bool,

    /// Whether a kind:9007 may create a group (`channel_type = group`), and
    /// NIP-11 advertises `buzz-groups`. Defaults to true. With
    /// `BUZZ_GROUPS_ENABLED=false` the relay refuses group creates but keeps
    /// enforcing every group rule on groups that already exist.
    pub groups_enabled: bool,

    /// Whether messages may mention groups (NOSTR.md, Mentionable groups).
    /// Defaults to false. While it is off the relay refuses to turn a
    /// group's `mentionable` on.
    pub mentionable_groups: bool,

    /// Which workflow runs may direct agents. With `owner` (owner-only agent
    /// mentions), a workflow message carries `buzz:workflow-mention` tags only
    /// if its run was started by the workflow's owner or by a timer and every
    /// step of the definition is `send_message` or `delay`. Use `owner` when
    /// people other than a workflow's owner can trigger it.
    ///
    /// Default: `any`. Set via `BUZZ_WORKFLOW_AGENT_MENTIONS=any|owner`.
    pub workflow_agent_mentions: buzz_workflow::AgentMentions,
    /// Permit plain HTTP for outbound workflow webhooks. Defaults to false.
    pub workflow_allow_http_webhooks: bool,

    /// Optional override for ephemeral channel TTL (in seconds).
    /// When set, any channel created with a TTL tag will use this value instead
    /// of the client-provided one. Useful for testing ephemeral expiry quickly.
    /// Example: `BUZZ_EPHEMERAL_TTL_OVERRIDE=60` → all ephemeral channels expire
    /// 60 seconds after the last message.
    pub ephemeral_ttl_override: Option<i32>,

    /// Root directory for the relay's local git scratch. No authoritative
    /// repository state lives here — runtime reads/writes hydrate ephemeral
    /// repos from object storage per request. Temporary workspaces, buffered
    /// subprocess output, and the disposable immutable pack cache live below
    /// this path.
    /// Repo-name uniqueness lives in Postgres (`git_repo_names`), not on disk,
    /// so this directory need not be persistent or shared across replicas.
    pub git_repo_path: std::path::PathBuf,
    /// Parent directory for process-isolated immutable pack cache sessions.
    pub git_pack_cache_path: std::path::PathBuf,
    /// Maximum pack file size for git push (bytes). Default: 500 MB.
    pub git_max_pack_bytes: u64,
    /// Maximum total bytes materialized for one git repo request. Default: 1 GB.
    ///
    /// This bounds clone/fetch hydration work across a repo's historical pack
    /// set rather than only bounding one incoming push body.
    pub git_max_repo_bytes: u64,
    /// Maximum bytes retained in the process-local immutable pack/index cache.
    /// Zero disables retention while preserving request-local hydration.
    pub git_pack_cache_max_bytes: u64,
    /// Maximum pack digests populated concurrently in one relay process.
    pub git_pack_cache_max_concurrent_populations: usize,
    /// Maximum number of repos per pubkey. Default: 100.
    pub git_max_repos_per_pubkey: u32,
    /// Maximum concurrent git subprocess operations. Default: 20.
    pub git_max_concurrent_ops: usize,
    /// HMAC secret for git pre-receive hook callbacks.
    /// Used to authenticate internal policy endpoint requests.
    pub git_hook_hmac_secret: String,

    /// Whether NIP-PL push discovery, lease acceptance, enqueueing, matching, and delivery
    /// are enabled for this deployment. Defaults to false.
    pub push_enabled: bool,
    /// Whether the push matcher skips a message with the signed
    /// `["audience","agents"]` tag, unless it tags the lease author. Agents-only
    /// thread titles stay quiet even then. Requires opt-in and defaults off.
    pub push_skip_agents_only_enabled: bool,
    /// Whether NIP-11 lists `buzz-push-lease-v2`, offering lease plaintext
    /// v2 (`skip_aware`). Every relay of this build accepts v2; the operator
    /// turns this on once every relay node behind the origin does. Off by
    /// default.
    pub push_lease_v2_advertised: bool,
    /// Descriptor key identifier accepted in kind:30350 `exec` tags.
    pub push_executor_key_id: String,
    /// Exact HTTP(S) gateway endpoint used to sign and submit APNs delivery capabilities.
    /// Required while push is enabled. An explicitly empty setting is allowed
    /// only while push is disabled.
    pub push_gateway_delivery_url: Option<url::Url>,
    /// Hard timeout for one push gateway delivery request.
    pub push_gateway_timeout: Duration,
    /// Hard timeout for one operator-listener delivery request.
    pub operator_listener_timeout: Duration,

    /// Optional relay-hosted policy shown on join surfaces. Disabled when no
    /// documents or age attestation are configured.
    pub join_policy: Option<JoinPolicyConfig>,

    /// Absolute UTC Unix-second cutoff for legacy v1 invites; unset drains naturally.
    pub invite_v1_invalid_after: Option<u64>,

    /// Deployment-admin API and SPA configuration. Absent means the surface is disabled.
    pub admin: Option<AdminConfig>,

    /// Optional path to the web UI `dist/` directory.
    /// When set, the relay serves the invite landing page, the `/open/` link
    /// page and their static assets.
    /// When unset, no static file serving happens (relay behaves as before).
    pub web_dir: Option<std::path::PathBuf>,
    /// Whether the configured web bundle serves Git browser routes in addition
    /// to the public invite and `/open/` link pages. Defaults to false.
    pub serve_git_web_gui: bool,

    /// NIP-FI federated-identity enforcement configuration.
    ///
    /// Selected by `BUZZ_NIP_FI_MODE`: `enforce` validates assertions at HTTP
    /// ingress and (via S3) at WebSocket upgrade; `deny_protected` denies
    /// protected requests without evaluating; `shadow` evaluates and records
    /// the enforce verdict but admits exactly as `off`. `Off` (the default)
    /// leaves all identity enforcement to NIP-42 alone.
    pub nip_fi: crate::nip_fi_config::NipFiRelayConfig,

    /// Issuer binding written to communities created under a host suffix
    /// (`BUZZ_NIP_FI_PROVISION_BINDING`). `None` binds nothing at creation.
    /// Parsed whatever the NIP-FI mode, since creation happens in every mode.
    pub nip_fi_provision_binding: Option<buzz_auth::ProvisionBindingPolicy>,

    /// Permit new community FI policy enables and disables. Default off; receipt
    /// recovery/status remain available (`BUZZ_NIP_FI_CHANGES`).
    pub nip_fi_changes: bool,

    /// Accept new (active) NIP-OA kind:30181 agent role grants; retirements are always accepted (`BUZZ_AGENT_BINDINGS`).
    /// Default off (see `docs/agent-role-grant-deployment.md`).
    pub agent_bindings: bool,

    /// Database resolver bounds (`BUZZ_NIP_FI_RESOLVER_*`,
    /// `BUZZ_NIP_FI_SNAPSHOT_*`). Validated in every mode, so a bad value
    /// fails the deploy that sets it, not the later switch to shadow.
    pub nip_fi_resolver_bounds: crate::nip_fi_resolver::ResolverBounds,
}

pub(crate) fn parse_invite_v1_cutoff(raw: Option<&str>) -> Result<Option<u64>, ConfigError> {
    raw.map(|value| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .filter(|time| time.offset().local_minus_utc() == 0 && time.timestamp_subsec_nanos() == 0)
            .and_then(|time| u64::try_from(time.timestamp()).ok())
            .ok_or_else(|| ConfigError::InvalidValue(
                "BUZZ_INVITE_V1_INVALID_AFTER must be a UTC RFC3339 timestamp with whole seconds".into(),
            ))
    }).transpose()
}

/// An empty value turns the setting off; header names match case-insensitively.
pub(crate) fn parse_client_ip_header(
    raw: &str,
) -> Result<Option<axum::http::HeaderName>, ConfigError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    axum::http::HeaderName::from_bytes(raw.to_ascii_lowercase().as_bytes())
        .map(Some)
        .map_err(|_| {
            ConfigError::InvalidValue(format!("BUZZ_CLIENT_IP_HEADER is not a header name: {raw}"))
        })
}

const MAX_VIDEO_DURATION_SECS_VAR: &str = "BUZZ_MAX_VIDEO_DURATION_SECS";

pub(crate) fn parse_max_video_duration_secs(
    raw: Result<String, std::env::VarError>,
) -> Result<u32, ConfigError> {
    const NAME: &str = MAX_VIDEO_DURATION_SECS_VAR;
    match raw {
        Ok(raw) => raw
            .parse::<u32>()
            .ok()
            .filter(|secs| *secs > 0)
            .ok_or_else(|| {
                ConfigError::InvalidValue(format!(
                    "{NAME} must be a positive integer no greater than {}",
                    u32::MAX
                ))
            }),
        Err(std::env::VarError::NotPresent) => {
            Ok(buzz_media::config::DEFAULT_MAX_VIDEO_DURATION_SECS)
        }
        Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::InvalidValue(format!(
            "{NAME} must be valid Unicode"
        ))),
    }
}

pub(crate) fn parse_operator_api_origin(raw: &str) -> Result<String, ConfigError> {
    let raw = raw.trim();
    let url = url::Url::parse(raw).map_err(|e| {
        ConfigError::InvalidValue(format!("RELAY_OPERATOR_API_ORIGIN is not a valid URL: {e}"))
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConfigError::InvalidValue(
            "RELAY_OPERATOR_API_ORIGIN must be an http(s) origin with no credentials, path, query, or fragment"
                .to_string(),
        ));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

pub(crate) fn parse_webhook_gateway_api(raw: &str) -> Result<String, ConfigError> {
    url::Url::parse(raw)
        .ok()
        .filter(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| {
            ConfigError::InvalidValue(
                "BUZZ_WEBHOOK_GATEWAY_API must be an https origin with no credentials, path, query, or fragment"
                    .to_string(),
            )
        })
}

/// The gateway's platform-neutral delivery route, and its APNs-named alias,
/// which gateways keep serving until relays have moved to the neutral route.
const PUSH_GATEWAY_DELIVERY_PATHS: [&str; 2] = ["/v1/deliveries", "/v1/deliveries/apns"];

fn parse_push_gateway_delivery_url(raw: &str) -> Result<url::Url, ConfigError> {
    let url = url::Url::parse(raw.trim()).map_err(|e| {
        ConfigError::InvalidValue(format!(
            "BUZZ_PUSH_GATEWAY_DELIVERY_URL is not a valid URL: {e}"
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || (url.scheme() == "https" && url.port().is_some())
        || !url.username().is_empty()
        || url.password().is_some()
        || !PUSH_GATEWAY_DELIVERY_PATHS.contains(&url.path())
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConfigError::InvalidValue(
            "BUZZ_PUSH_GATEWAY_DELIVERY_URL must be an exact HTTP(S) /v1/deliveries (or the older /v1/deliveries/apns) URL without credentials, query, or fragment; explicit ports are supported only for HTTP"
                .to_string(),
        ));
    }
    Ok(url)
}

pub(crate) fn parse_operator_listener_delivery_urls(
    raw: &str,
) -> Result<HashMap<String, url::Url>, ConfigError> {
    let mut endpoints = HashMap::new();
    let entries: Vec<&str> = raw
        .split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if !raw.trim().is_empty() && entries.is_empty() {
        return Err(ConfigError::InvalidValue(
            "BUZZ_OPERATOR_LISTENERS must contain pubkey:delivery_url pairs".to_string(),
        ));
    }
    for entry in entries {
        let (pubkey, delivery_url) = entry.split_once(':').ok_or_else(|| {
            ConfigError::InvalidValue(
                "BUZZ_OPERATOR_LISTENERS entries must be pubkey:delivery_url pairs".to_string(),
            )
        })?;
        let pubkey = pubkey.trim().to_ascii_lowercase();
        if pubkey.len() != 64 || !pubkey.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ConfigError::InvalidValue(format!(
                "BUZZ_OPERATOR_LISTENERS entry has an invalid pubkey: {pubkey:?}"
            )));
        }
        let url = url::Url::parse(delivery_url.trim()).map_err(|e| {
            ConfigError::InvalidValue(format!(
                "BUZZ_OPERATOR_LISTENERS endpoint is not a valid URL: {e}"
            ))
        })?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConfigError::InvalidValue(
                "BUZZ_OPERATOR_LISTENERS endpoints must be HTTP(S) URLs without credentials, query, or fragment"
                    .to_string(),
            ));
        }
        if endpoints.insert(pubkey.clone(), url).is_some() {
            return Err(ConfigError::InvalidValue(format!(
                "BUZZ_OPERATOR_LISTENERS contains duplicate pubkey: {pubkey}"
            )));
        }
    }
    Ok(endpoints)
}

fn ensure_git_repo_path(
    raw: impl Into<std::path::PathBuf>,
) -> Result<std::path::PathBuf, ConfigError> {
    ensure_git_path("BUZZ_GIT_REPO_PATH", raw)
}

fn ensure_git_path(
    setting: &str,
    raw: impl Into<std::path::PathBuf>,
) -> Result<std::path::PathBuf, ConfigError> {
    let git_repo_path = raw.into();
    if let Err(e) = std::fs::create_dir_all(&git_repo_path) {
        return Err(ConfigError::InvalidValue(format!(
            "{setting}={} could not be created: {e}",
            git_repo_path.display()
        )));
    }
    Ok(git_repo_path)
}

/// Reads the process environment once against the relay registry, logging its warnings.
pub fn load_env() -> Result<std::sync::Arc<crate::settings::registry::EnvSnapshot>, ConfigError> {
    let env = crate::settings::registry::EnvSnapshot::load(&settings::RELAY_SETTINGS)
        .map_err(ConfigError::InvalidValue)?;
    for warning in env.warnings() {
        warn!("{warning}");
    }
    Ok(std::sync::Arc::new(env))
}

impl Config {
    /// Loads configuration from environment variables, falling back to development defaults.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_snapshot(&*load_env()?)
    }

    /// Builds the config from the startup snapshot.
    pub fn from_snapshot(
        env: &crate::settings::registry::EnvSnapshot,
    ) -> Result<Self, ConfigError> {
        let get = |error: String| ConfigError::InvalidValue(error);
        let bind_addr = env
            .get(&settings::BIND_ADDR)
            .map_err(ConfigError::InvalidBindAddr)?;
        let database_url = env.get(&settings::DATABASE_URL).map_err(get)?.into_owned();
        let read_database_url = env
            .get(&settings::READ_DATABASE_URL)
            .map_err(get)?
            .map(Cow::into_owned);

        // The old seconds-denominated name is a hard startup error, not an
        // alias: silently honouring it would mean 1000x the intended budget.
        if env
            .get(&settings::REPLICA_HEAD_MAX_AGE_SECS)
            .map_err(get)?
            .is_some()
        {
            return Err(ConfigError::InvalidValue(
                "BUZZ_REPLICA_HEAD_MAX_AGE_SECS was renamed to BUZZ_REPLICA_READ_MAX_AGE_MS \
                 (note: milliseconds, not seconds); refusing to start"
                    .to_string(),
            ));
        }
        let replica_read_max_age_ms = env.get(&settings::REPLICA_READ_MAX_AGE_MS).map_err(get)?;
        let replica_fence_probe_interval_ms = env
            .get(&settings::REPLICA_FENCE_PROBE_INTERVAL_MS)
            .map_err(get)?;
        let drain_jitter_ms = env.get(&settings::DRAIN_JITTER_MS).map_err(get)?;
        let redis_url = env.get(&settings::REDIS_URL).map_err(get)?.into_owned();
        let db_pool_size = env.get(&settings::DB_POOL_SIZE).map_err(get)?;
        let db_read_pool_size = env.get(&settings::DB_READ_POOL_SIZE).map_err(get)?;
        let db_primary_search_pool_size = env
            .get(&settings::DB_PRIMARY_SEARCH_POOL_SIZE)
            .map_err(get)?;
        let db_read_pool_min = env.get(&settings::DB_READ_POOL_MIN).map_err(get)?;
        let db_max_lifetime_secs = env.get(&settings::DB_MAX_LIFETIME_SECS).map_err(get)?;
        let db_max_lifetime_jitter_secs = env
            .get(&settings::DB_MAX_LIFETIME_JITTER_SECS)
            .map_err(get)?;
        let relay_url = env.get(&settings::RELAY_URL).map_err(get)?.into_owned();
        let pairing_relay_url = env.get(&settings::PAIRING_RELAY_URL).map_err(get)?;
        let webhook_gateway_api = env.get(&settings::WEBHOOK_GATEWAY_API).map_err(get)?;
        let max_connections = env.get(&settings::MAX_CONNECTIONS).map_err(get)?;
        let max_concurrent_handlers = env.get(&settings::MAX_CONCURRENT_HANDLERS).map_err(get)?;
        let send_buffer_size = env.get(&settings::SEND_BUFFER).map_err(get)?;
        let max_frame_bytes = env.get(&settings::MAX_FRAME_BYTES).map_err(get)?;
        let slow_client_grace_limit = env.get(&settings::SLOW_CLIENT_GRACE_LIMIT).map_err(get)?;
        let client_ip_header = env.get(&settings::CLIENT_IP_HEADER).map_err(get)?;
        let require_auth_token = env.get(&settings::REQUIRE_AUTH_TOKEN).map_err(get)?;
        let pubkey_allowlist_enabled = env.get(&settings::PUBKEY_ALLOWLIST).map_err(get)?;
        let require_relay_membership = env.get(&settings::REQUIRE_RELAY_MEMBERSHIP).map_err(get)?;
        // Defaults true → single-pod (N=1) keeps today's huddle behavior. A
        // horizontally-scaled deployment sets this false; see the field doc.
        let huddle_audio_available = env.get(&settings::HUDDLE_AUDIO_AVAILABLE).map_err(get)?;

        // The index worker is the table's only writer; see the field doc.
        let user_mentions_index = env.get(&settings::USER_MENTIONS_INDEX).map_err(get)?;

        // Mesh opt-in: default OFF. An image upgrade with untouched env must
        // not bind a new UDP port or write a new Redis key.
        let mesh = buzz_relay_mesh::MeshConfig {
            enabled: env.get(&settings::MESH_ENABLED).map_err(get)?,
            bind_addr: env.get(&settings::MESH_BIND_ADDR).map_err(get)?,
            registry_refresh: std::time::Duration::from_secs(15),
        };
        let mesh_demo_echo = env.get(&settings::MESH_DEMO_ECHO).map_err(get)?;
        let allow_nip_oa_auth = env.get(&settings::ALLOW_NIP_OA_AUTH).map_err(get)?;
        let klipy = env
            .get(&settings::KLIPY_API_KEY)
            .map_err(get)?
            .map(|api_key| KlipyConfig {
                api_key: api_key.into_owned(),
            });

        let relay_owner_pubkey = env.get(&settings::RELAY_OWNER_PUBKEY).map_err(get)?;
        let relay_operator_api_origin =
            env.get(&settings::RELAY_OPERATOR_API_ORIGIN).map_err(get)?;
        let multi_community_relay = env.get(&settings::MULTI_COMMUNITY_RELAY).map_err(get)?;
        if !multi_community_relay && crate::tenant::relay_url_authority(&relay_url).is_empty() {
            return Err(ConfigError::InvalidValue(
                "RELAY_URL must have a host when BUZZ_MULTI_COMMUNITY_RELAY=false".to_owned(),
            ));
        }
        // An invalid entry is a hard error: silently dropping an operator
        // pubkey would silently disable provisioning for that operator.
        let relay_operator_pubkeys = env.get(&settings::RELAY_OPERATOR_PUBKEYS).map_err(get)?;
        if !relay_operator_pubkeys.is_empty() && relay_operator_api_origin.is_none() {
            // Do NOT fail closed at boot: RELAY_OPERATOR_PUBKEYS is the shared
            // allowlist for BOTH the community-provisioning endpoints and the
            // NIP-98 admin console. The provisioning endpoints stay fail-closed
            // at request time (see `api::operator::authorize_operator_request`).
            warn!(
                "RELAY_OPERATOR_PUBKEYS is set but RELAY_OPERATOR_API_ORIGIN is not — \
                 the community-provisioning endpoints (POST /operator/communities) will \
                 reject every request until RELAY_OPERATOR_API_ORIGIN is set. The NIP-98 \
                 admin console does not require it and is unaffected."
            );
        }

        let operator_listener_delivery_urls =
            env.get(&settings::OPERATOR_LISTENERS).map_err(get)?;
        let storage_usage_delivery_url = env.get(&settings::STORAGE_USAGE_URL).map_err(get)?;
        let opensearch = buzz_search::opensearch::OpenSearchConfig::parse_parts(
            env.get(&settings::OPENSEARCH_URL).map_err(get)?,
            env.get(&settings::OPENSEARCH_USERNAME).map_err(get)?,
            env.get(&settings::OPENSEARCH_PASSWORD).map_err(get)?,
        )
        .map_err(ConfigError::InvalidValue)?;
        let aws_region = match env.get(&settings::AWS_REGION).map_err(get)? {
            Some(region) if !region.trim().is_empty() => Some(region),
            _ => env.get(&settings::AWS_DEFAULT_REGION).map_err(get)?,
        };
        let opensearch = buzz_search::opensearch::OpenSearchConfig::with_aws_sigv4(
            opensearch,
            env.get(&settings::OPENSEARCH_AWS_SIGV4_SERVICE)
                .map_err(get)?,
            env.get(&settings::OPENSEARCH_AWS_REGION).map_err(get)?,
            aws_region,
        )
        .map_err(ConfigError::InvalidValue)?;
        let opensearch = buzz_search::opensearch::OpenSearchConfig::with_index_settings(
            opensearch,
            env.get(&settings::OPENSEARCH_INDEX_SHARDS).map_err(get)?,
            env.get(&settings::OPENSEARCH_INDEX_REPLICAS).map_err(get)?,
            env.get(&settings::OPENSEARCH_INDEX_REFRESH_INTERVAL)
                .map_err(get)?,
        )
        .map_err(ConfigError::InvalidValue)?;
        let search_indexer_workers = env.get(&settings::SEARCH_INDEXER_WORKERS).map_err(get)?;
        let search_indexer_batch_size =
            env.get(&settings::SEARCH_INDEXER_BATCH_SIZE).map_err(get)?;
        if !operator_listener_delivery_urls.is_empty() && relay_operator_api_origin.is_none() {
            error!(
                "BUZZ_OPERATOR_LISTENERS is set but RELAY_OPERATOR_API_ORIGIN is not — operator-listener registration requests will reject every request until RELAY_OPERATOR_API_ORIGIN is set"
            );
        }

        if !require_auth_token {
            warn!(
                "BUZZ_REQUIRE_AUTH_TOKEN is false — REST API requests bypass token auth. \
                 WebSocket protocol auth is unaffected. Set to true for production."
            );
        }

        let cors_origins = env.get(&settings::CORS_ORIGINS).map_err(get)?;
        let relay_private_key = env
            .get(&settings::RELAY_PRIVATE_KEY)
            .map_err(get)?
            .map(Cow::into_owned);
        let uds_path = env
            .get(&settings::UDS_PATH)
            .map_err(get)?
            .map(Cow::into_owned);
        let health_port = env.get(&settings::HEALTH_PORT).map_err(get)?;
        let metrics_port = env.get(&settings::METRICS_PORT).map_err(get)?;

        // Catalog-only and cheap, but clamp operator mistakes away from a hot
        // loop or a multi-day observability gap.
        let partition_audit_interval = Duration::from_secs(
            env.get(&settings::PARTITION_AUDIT_INTERVAL_SECS)
                .map_err(get)?
                .clamp(60, 24 * 60 * 60),
        );
        let partition_manager_create_enabled = env
            .get(&settings::PARTITION_MANAGER_CREATE_ENABLED)
            .map_err(get)?;
        // On by default: a fresh install's migrated catch-all covers months
        // from 2026-07, and only advancement replaces it with monthlies.
        let partition_manager_advance_enabled = env
            .get(&settings::PARTITION_MANAGER_ADVANCE_ENABLED)
            .map_err(get)?;

        let media_read_mode = env.get(&settings::MEDIA_READ_MODE).map_err(get)?;
        let media = buzz_media::MediaConfig {
            s3_endpoint: env.get(&settings::S3_ENDPOINT).map_err(get)?.into_owned(),
            s3_access_key: env.get(&settings::S3_ACCESS_KEY).map_err(get)?.into_owned(),
            s3_secret_key: env.get(&settings::S3_SECRET_KEY).map_err(get)?.into_owned(),
            s3_bucket: env.get(&settings::S3_BUCKET).map_err(get)?.into_owned(),
            s3_region: match env.get(&settings::S3_REGION).map_err(get)? {
                Some(region) => region.into_owned(),
                None => env
                    .var("AWS_REGION")
                    .unwrap_or_else(|_| "us-east-1".to_string()),
            },
            s3_addressing_style: env.get(&settings::S3_ADDRESSING_STYLE).map_err(get)?,
            max_image_bytes: env.get(&settings::MAX_IMAGE_BYTES).map_err(get)?,
            max_gif_bytes: env.get(&settings::MAX_GIF_BYTES).map_err(get)?,
            max_video_bytes: env.get(&settings::MAX_VIDEO_BYTES).map_err(get)?,
            max_video_duration_secs: env.get(&settings::MAX_VIDEO_DURATION_SECS).map_err(get)?,
            max_file_bytes: env.get(&settings::MAX_FILE_BYTES).map_err(get)?,
            public_base_url: env
                .get(&settings::MEDIA_BASE_URL)
                .map_err(get)?
                .into_owned(),
            // Coherence between the three upload-record knobs is enforced in
            // MediaConfig::validate at startup.
            upload_records_enabled: env.get(&settings::MEDIA_UPLOAD_RECORDS).map_err(get)?,
            upload_ip_header: env
                .get(&settings::MEDIA_UPLOAD_IP_HEADER)
                .map_err(get)?
                .map(Cow::into_owned),
            upload_port_header: env
                .get(&settings::MEDIA_UPLOAD_PORT_HEADER)
                .map_err(get)?
                .map(Cow::into_owned),
        };
        let media_max_concurrent_uploads = env
            .get(&settings::MEDIA_MAX_CONCURRENT_UPLOADS)
            .map_err(get)?;
        let media_max_concurrent_uploads_per_pubkey = env
            .get(&settings::MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY)
            .map_err(get)?
            .min(u32::try_from(media_max_concurrent_uploads).unwrap_or(u32::MAX));
        let media_uploads_per_minute = env.get(&settings::MEDIA_UPLOADS_PER_MINUTE).map_err(get)?;

        let ephemeral_ttl_override = env.get(&settings::EPHEMERAL_TTL_OVERRIDE).map_err(get)?;
        if let Some(ttl) = ephemeral_ttl_override {
            warn!(
                "BUZZ_EPHEMERAL_TTL_OVERRIDE={ttl}s — all ephemeral channels will use \
                 this TTL instead of the client-provided value."
            );
        }

        // Git server config
        let git_repo_path =
            ensure_git_repo_path(env.get(&settings::GIT_REPO_PATH).map_err(get)?.into_owned())?;
        let git_pack_cache_path = ensure_git_path(
            "BUZZ_GIT_PACK_CACHE_PATH",
            env.get(&settings::GIT_PACK_CACHE_PATH)
                .map_err(get)?
                .map_or_else(
                    || git_repo_path.join(".pack-cache"),
                    |path| std::path::PathBuf::from(path.into_owned()),
                ),
        )?;
        let git_max_pack_bytes = env.get(&settings::GIT_MAX_PACK_BYTES).map_err(get)?;
        let git_max_repo_bytes = env
            .get(&settings::GIT_MAX_REPO_BYTES)
            .map_err(get)?
            .unwrap_or_else(|| git_max_pack_bytes.saturating_mul(2)); // 1 GB at defaults
        let git_pack_cache_max_bytes = env
            .get(&settings::GIT_PACK_CACHE_MAX_BYTES)
            .map_err(get)?
            .unwrap_or_else(|| git_max_repo_bytes.saturating_mul(5)); // 5 GB at defaults
        let git_pack_cache_max_concurrent_populations = env
            .get(&settings::GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS)
            .map_err(get)?;
        let git_max_repos_per_pubkey = env.get(&settings::GIT_MAX_REPOS_PER_PUBKEY).map_err(get)?;
        let git_max_concurrent_ops = env.get(&settings::GIT_MAX_CONCURRENT_OPS).map_err(get)?;
        let configured_hmac_secret = env.get(&settings::GIT_HOOK_HMAC_SECRET).map_err(get)?;
        // Reject explicitly-configured secrets that are too short. The
        // generated fallback is always 64 hex chars (32 bytes).
        if configured_hmac_secret
            .as_ref()
            .is_some_and(|secret| secret.len() < 32)
        {
            return Err(ConfigError::InvalidValue(
                "BUZZ_GIT_HOOK_HMAC_SECRET must be at least 32 characters (16 bytes hex)"
                    .to_string(),
            ));
        }
        let git_hook_hmac_secret = configured_hmac_secret.map_or_else(
            || {
                // Generate a random secret if not configured (dev mode).
                let secret: [u8; 32] = rand::random();
                hex::encode(secret)
            },
            Cow::into_owned,
        );
        let push_enabled = env.get(&settings::PUSH_ENABLED).map_err(get)?;
        let push_executor_key_id = env
            .get(&settings::PUSH_EXECUTOR_KEY_ID)
            .map_err(get)?
            .into_owned();
        if push_executor_key_id.is_empty() || push_executor_key_id.len() > 64 {
            return Err(ConfigError::InvalidValue(
                "BUZZ_PUSH_EXECUTOR_KEY_ID must contain 1..=64 bytes".to_string(),
            ));
        }
        let push_gateway_delivery_url =
            match env.get(&settings::PUSH_GATEWAY_DELIVERY_URL).map_err(get)? {
                Ok(raw) if raw.trim().is_empty() && push_enabled => {
                    return Err(ConfigError::InvalidValue(
                    "BUZZ_PUSH_GATEWAY_DELIVERY_URL must not be empty when BUZZ_PUSH_ENABLED=true"
                        .to_string(),
                ));
                }
                Ok(raw) if raw.trim().is_empty() => None,
                Ok(raw) => Some(parse_push_gateway_delivery_url(&raw)?),
                Err(std::env::VarError::NotPresent) if push_enabled => {
                    return Err(ConfigError::InvalidValue(
                    "BUZZ_PUSH_GATEWAY_DELIVERY_URL must be configured when BUZZ_PUSH_ENABLED=true"
                        .to_string(),
                ));
                }
                Err(std::env::VarError::NotPresent) => None,
                Err(error) => {
                    return Err(ConfigError::InvalidValue(format!(
                        "BUZZ_PUSH_GATEWAY_DELIVERY_URL must be valid UTF-8: {error}"
                    )));
                }
            };
        let push_gateway_timeout =
            Duration::from_millis(env.get(&settings::PUSH_GATEWAY_TIMEOUT_MS).map_err(get)?);
        let operator_listener_timeout = Duration::from_millis(
            env.get(&settings::OPERATOR_LISTENER_TIMEOUT_MS)
                .map_err(get)?,
        );

        let terms_markdown = env.get(&settings::TERMS_OF_SERVICE_MARKDOWN).map_err(get)?;
        let privacy_markdown = env.get(&settings::PRIVACY_POLICY_MARKDOWN).map_err(get)?;
        let age_attestation_required = env.get(&settings::AGE_ATTESTATION_REQUIRED).map_err(get)?;
        let audit_enabled = env.get(&settings::AUDIT_ENABLED).map_err(get)?;
        let groups_enabled = env.get(&settings::GROUPS_ENABLED).map_err(get)?;
        let mentionable_groups = env.get(&settings::MENTIONABLE_GROUPS).map_err(get)?;
        let workflow_agent_mentions = env.get(&settings::WORKFLOW_AGENT_MENTIONS).map_err(get)?;
        let join_policy = if terms_markdown.is_none()
            && privacy_markdown.is_none()
            && !age_attestation_required
        {
            None
        } else {
            let mut hasher = Sha256::new();
            hasher.update(terms_markdown.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
            hasher.update(privacy_markdown.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0, u8::from(age_attestation_required)]);
            Some(JoinPolicyConfig {
                terms_markdown,
                privacy_markdown,
                age_attestation_required,
                version: hex::encode(hasher.finalize()),
            })
        };

        let admin = admin_config(env)?;

        // Web UI static file serving
        let web_dir = env
            .get(&settings::WEB_DIR)
            .map_err(get)?
            .map(|dir| std::path::PathBuf::from(dir.into_owned()));
        let serve_git_web_gui = env.get(&settings::SERVE_GIT_WEB_GUI).map_err(get)?;
        if let Some(ref dir) = web_dir {
            if !dir.join("index.html").is_file() {
                return Err(ConfigError::InvalidValue(format!(
                    "BUZZ_WEB_DIR={} does not contain index.html",
                    dir.display()
                )));
            }
            tracing::info!("BUZZ_WEB_DIR={} — serving web UI from relay", dir.display());
        }

        let buzz_v1_enabled = env.get(&settings::V1_ENABLED).map_err(get)?;
        // Like every v1 setting, ignored while v1 is off.
        let signal_requested = env
            .get(&settings::V1_READ_STATE_SIGNAL_ENABLED)
            .map_err(get)?;
        let buzz_v1_read_state_signal_enabled = buzz_v1_enabled && signal_requested;
        if signal_requested && !buzz_v1_enabled {
            warn!(
                "BUZZ_V1_READ_STATE_SIGNAL_ENABLED=true is ignored because BUZZ_V1_ENABLED is \
                 not true: no read-state signal is sent"
            );
        }
        // Read only when enabled: a disabled relay ignores every v1 setting.
        let buzz_v1_retention_seconds =
            match env.get(&settings::V1_RETENTION_SECONDS).map_err(get)? {
                Ok(v) if buzz_v1_enabled => v.parse().ok().filter(|s| *s > 0).ok_or_else(|| {
                    ConfigError::InvalidValue("BUZZ_V1_RETENTION_SECONDS must be positive".into())
                })?,
                _ => buzz_db::personal_read::DEFAULT_RETENTION_SECONDS,
            };
        let buzz_v1_human_unread_since =
            match env.get(&settings::V1_HUMAN_UNREAD_SINCE).map_err(get)? {
                Ok(v) if buzz_v1_enabled => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(
                            chrono::DateTime::parse_from_rfc3339(trimmed)
                                .ok()
                                .filter(|time| time.offset().local_minus_utc() == 0)
                                .map(|time| time.with_timezone(&chrono::Utc))
                                .ok_or_else(|| {
                                    ConfigError::InvalidValue(
                                        "BUZZ_V1_HUMAN_UNREAD_SINCE must be a UTC RFC3339 timestamp"
                                            .into(),
                                    )
                                })?,
                        )
                    }
                }
                Ok(v) if !v.trim().is_empty() => {
                    warn!(
                        "BUZZ_V1_HUMAN_UNREAD_SINCE is ignored because BUZZ_V1_ENABLED is \
                         not true"
                    );
                    None
                }
                Err(std::env::VarError::NotUnicode(_)) if buzz_v1_enabled => {
                    return Err(ConfigError::InvalidValue(
                        "BUZZ_V1_HUMAN_UNREAD_SINCE must be valid Unicode".into(),
                    ));
                }
                _ => None,
            };

        let nip_fi = crate::nip_fi_config::NipFiRelayConfig::from_snapshot(env)?;
        let nip_fi_provision_binding = crate::nip_fi_config::parse_provision_binding(env)?;
        let nip_fi_resolver_bounds =
            crate::nip_fi_resolver::ResolverBounds::from_snapshot(env, db_pool_size)?;
        if nip_fi.source == crate::nip_fi_config::CommunitySource::Database
            && !nip_fi.is_virtual_only()
            && nip_fi_provision_binding.is_none()
        {
            return Err(ConfigError::InvalidValue(
                "BUZZ_NIP_FI_COMMUNITY_SOURCE=database requires BUZZ_NIP_FI_PROVISION_BINDING \
                 (the suffix and reserved host)"
                    .into(),
            ));
        }
        Ok(Self {
            bind_addr,
            database_url,
            read_database_url,
            replica_read_max_age_ms,
            replica_fence_probe_interval_ms,
            drain_jitter_ms,
            redis_url,
            db_pool_size,
            db_read_pool_size,
            db_primary_search_pool_size,
            db_read_pool_min,
            db_max_lifetime_secs,
            db_max_lifetime_jitter_secs,
            relay_url,
            pairing_relay_url,
            webhook_gateway_api,
            max_connections,
            max_concurrent_handlers,
            send_buffer_size,
            max_frame_bytes,
            slow_client_grace_limit,
            client_ip_header,
            require_auth_token,
            buzz_v1_enabled,
            buzz_v1_read_state_signal_enabled,
            membership_snapshot_enabled: env
                .get(&settings::MEMBERSHIP_SNAPSHOT_ENABLED)
                .map_err(get)?,
            membership_public_enabled: env
                .get(&settings::MEMBERSHIP_PUBLIC_ENABLED)
                .map_err(get)?,
            live_mentions_enabled: env.get(&settings::LIVE_MENTIONS_ENABLED).map_err(get)?,
            buzz_v1_retention_seconds,
            buzz_v1_human_unread_since,
            cors_origins,
            relay_private_key,
            uds_path,
            health_port,
            metrics_port,
            partition_audit_interval,
            partition_manager_create_enabled,
            partition_manager_advance_enabled,
            pubkey_allowlist_enabled,
            require_relay_membership,
            huddle_audio_available,
            user_mentions_index,
            mesh,
            mesh_demo_echo,
            relay_owner_pubkey,
            relay_operator_api_origin,
            relay_operator_pubkeys,
            multi_community_relay,
            operator_listener_delivery_urls,
            storage_usage_delivery_url,
            opensearch,
            search_indexer_workers,
            search_indexer_batch_size,
            allow_nip_oa_auth,
            klipy,
            media,
            media_read_mode,
            media_max_concurrent_uploads,
            media_max_concurrent_uploads_per_pubkey,
            media_uploads_per_minute,
            audit_enabled,
            groups_enabled,
            mentionable_groups,
            workflow_agent_mentions,
            workflow_allow_http_webhooks: env
                .get(&settings::WORKFLOW_ALLOW_HTTP_WEBHOOKS)
                .map_err(get)?,
            ephemeral_ttl_override,
            git_repo_path,
            git_pack_cache_path,
            git_max_pack_bytes,
            git_max_repo_bytes,
            git_pack_cache_max_bytes,
            git_pack_cache_max_concurrent_populations,
            git_max_repos_per_pubkey,
            git_max_concurrent_ops,
            git_hook_hmac_secret,
            push_enabled,
            push_skip_agents_only_enabled: env
                .get(&settings::PUSH_SKIP_AGENTS_ONLY_ENABLED)
                .map_err(get)?,
            push_lease_v2_advertised: env.get(&settings::PUSH_LEASE_V2_ADVERTISED).map_err(get)?,
            push_executor_key_id,
            push_gateway_delivery_url,
            push_gateway_timeout,
            operator_listener_timeout,
            join_policy,
            invite_v1_invalid_after: env.get(&settings::INVITE_V1_INVALID_AFTER).map_err(get)?,
            admin,
            web_dir,
            serve_git_web_gui,
            nip_fi_provision_binding,
            nip_fi_changes: env.get(&settings::NIP_FI_CHANGES).map_err(get)?,
            agent_bindings: env.get(&settings::AGENT_BINDINGS).map_err(get)?,
            nip_fi_resolver_bounds,
            nip_fi,
        })
    }

    /// Build a baseline `Config` suitable for test fixtures that need a
    /// structurally valid config without caring about specific field values.
    ///
    /// Equivalent to `from_env()` with all env variables absent, but calls
    /// that function while holding `NIP_FI_ENV_LOCK` so that concurrent NIP-FI
    /// env-writer tests cannot produce a partially-written env state that this
    /// call observes.  Every test fixture that previously called
    /// `Config::from_env().expect("…")` should use this instead — it is the
    /// only env-isolation-safe way to obtain a default config in test code.
    ///
    /// Fields that differ from production defaults (`database_url`,
    /// `redis_url`, etc.) should be overridden on the returned struct after
    /// calling this function, exactly as was done before.
    ///
    /// [FI-TRACE-ENV-RACE]
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        crate::nip_fi_config::FOR_TEST_LOCK_WAITERS
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        let _fi_guard = crate::nip_fi_config::NIP_FI_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::from_env().expect("default config must load for test fixture")
    }
}

/// The deployment-admin surface; absent when `BUZZ_ADMIN_HOST` is unset.
fn admin_config(
    env: &crate::settings::registry::EnvSnapshot,
) -> Result<Option<AdminConfig>, ConfigError> {
    let get = |error: String| ConfigError::InvalidValue(error);
    let token_set = env.get(&settings::ADMIN_TOKEN).map_err(get)?;
    let token_warning = || {
        tracing::warn!(
            "BUZZ_ADMIN_TOKEN is set but token authentication was removed — \
             the value is ignored; the admin API now supports only \
             BUZZ_ADMIN_AUTH=nip98 (default) or disabled; remove \
             BUZZ_ADMIN_TOKEN from the environment"
        );
    };
    let Some(host) = env.get(&settings::ADMIN_HOST).map_err(get)? else {
        if token_set {
            token_warning();
        }
        if env.is_set("BUZZ_ADMIN_AUTH") {
            tracing::warn!(
                "BUZZ_ADMIN_AUTH is set without BUZZ_ADMIN_HOST — \
                 the admin dashboard and API stay disabled and the value is ignored"
            );
        }
        return Ok(None);
    };
    if host.contains(['/', '\\', '@']) {
        return Err(ConfigError::InvalidValue(
            "BUZZ_ADMIN_HOST must be an exact authority".to_string(),
        ));
    }

    // IPv6 authorities must be bracketed (RFC 3986): an unbracketed literal
    // such as `::1` cannot form a valid URI authority for the NIP-11 origin or
    // the NIP-98 `u`-tag.
    if !host.starts_with('[') && host.matches(':').count() > 1 {
        return Err(ConfigError::InvalidValue(format!(
            "BUZZ_ADMIN_HOST={host} looks like a bare IPv6 literal; \
             wrap IPv6 addresses in brackets, e.g. [::1] or [::1]:3000"
        )));
    }

    // Every accepted host is interpolated into the NIP-11 advertisement and
    // NIP-98 `u`-tag URLs, so it must be exactly an authority: a host with an
    // optional port and nothing else. Mirrors `parse_operator_api_origin`.
    // The host is then lowercased (RFC 4343) so it round-trips through
    // desktop URL parsing.
    let is_bare_authority = url::Url::parse(&format!("http://{host}")).is_ok_and(|url| {
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
    });
    if !is_bare_authority {
        return Err(ConfigError::InvalidValue(format!(
            "BUZZ_ADMIN_HOST={host} is not a valid URL authority; \
             it must be a host with an optional port and nothing else \
             (no path, query, fragment, or credentials), e.g. \
             relay.example.com:8443 or [::1]:3000"
        )));
    }
    let host = host.to_lowercase();

    // Token authentication was removed: BUZZ_ADMIN_TOKEN is ignored with a
    // startup warning rather than bricking the boot.
    if token_set {
        token_warning();
    }

    let auth = match env.get(&settings::ADMIN_AUTH).map_err(get)?.as_deref() {
        None | Some("nip98") => AdminAuth::Nip98,
        Some("disabled") => {
            tracing::warn!(
                "BUZZ_ADMIN_AUTH=disabled — the admin API serves every \
                 moderation read without authentication to anyone who can \
                 reach the relay: reports, feedback and attachments, \
                 restrictions, the community directory, member profiles and \
                 any stored message by ID, in every community. Writes and \
                 staffing are refused. Keep the whole relay port private to \
                 people allowed to see all of that"
            );
            AdminAuth::Disabled
        }
        Some(other) => {
            return Err(ConfigError::InvalidValue(format!(
                "BUZZ_ADMIN_AUTH must be \"nip98\" or \"disabled\"; got \"{other}\""
            )))
        }
    };

    let web_dir = env
        .get(&settings::ADMIN_WEB_DIR)
        .map_err(get)?
        .map(|dir| std::path::PathBuf::from(dir.into_owned()));
    if let Some(ref dir) = web_dir {
        if !dir.join("index.html").is_file() {
            return Err(ConfigError::InvalidValue(format!(
                "BUZZ_ADMIN_WEB_DIR={} does not contain index.html",
                dir.display()
            )));
        }
    }
    Ok(Some(AdminConfig {
        host,
        auth,
        web_dir,
    }))
}

/// Parse the search indexer worker count: a whole number from 1 to 32,
/// default 1.
pub(crate) fn parse_search_indexer_workers(value: Option<String>) -> Result<usize, String> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(1);
    };
    value
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|workers| (1..=32).contains(workers))
        .ok_or_else(|| "BUZZ_SEARCH_INDEXER_WORKERS must be a whole number from 1 to 32".into())
}

/// Parse the search indexer batch size: a whole number from 1 to
/// [`buzz_search::indexer::MAX_BATCH_SIZE`], default
/// [`buzz_search::indexer::DEFAULT_BATCH_SIZE`].
pub(crate) fn parse_search_indexer_batch_size(value: Option<String>) -> Result<i64, String> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(buzz_search::indexer::DEFAULT_BATCH_SIZE);
    };
    value
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|rows| (1..=buzz_search::indexer::MAX_BATCH_SIZE).contains(rows))
        .ok_or_else(|| {
            format!(
                "BUZZ_SEARCH_INDEXER_BATCH_SIZE must be a whole number from 1 to {}",
                buzz_search::indexer::MAX_BATCH_SIZE
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_indexer_workers_default_to_one_and_are_bounded() {
        let some = |value: &str| Some(value.to_string());
        assert_eq!(parse_search_indexer_workers(None), Ok(1));
        assert_eq!(parse_search_indexer_workers(some(" ")), Ok(1));
        assert_eq!(parse_search_indexer_workers(some("4")), Ok(4));
        for invalid in ["0", "33", "-1", "two"] {
            assert!(
                parse_search_indexer_workers(some(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn search_indexer_batch_size_defaults_to_2000_and_is_bounded() {
        let some = |value: &str| Some(value.to_string());
        assert_eq!(parse_search_indexer_batch_size(None), Ok(2000));
        assert_eq!(parse_search_indexer_batch_size(some(" ")), Ok(2000));
        assert_eq!(parse_search_indexer_batch_size(some("500")), Ok(500));
        assert_eq!(
            parse_search_indexer_batch_size(some("10000")),
            Ok(buzz_search::indexer::MAX_BATCH_SIZE)
        );
        for invalid in ["0", "10001", "-1", "big"] {
            assert!(
                parse_search_indexer_batch_size(some(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn opensearch_from_env_needs_only_url() {
        let _guards = env_guards();
        let vars = [
            "BUZZ_OPENSEARCH_URL",
            "BUZZ_OPENSEARCH_USERNAME",
            "BUZZ_OPENSEARCH_PASSWORD",
            "BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE",
            "BUZZ_OPENSEARCH_AWS_REGION",
            "BUZZ_OPENSEARCH_INDEX_SHARDS",
            "BUZZ_OPENSEARCH_INDEX_REPLICAS",
            "BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL",
            "BUZZ_DB_POOL_SIZE",
            "BUZZ_SEARCH_INDEXER_WORKERS",
            "BUZZ_SEARCH_INDEXER_BATCH_SIZE",
        ];
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|&name| (name, std::env::var_os(name)))
            .collect();
        for &name in &vars {
            std::env::remove_var(name);
        }

        let unset = Config::from_env();
        std::env::set_var("BUZZ_OPENSEARCH_URL", "http://localhost:9200");
        let with_url = Config::from_env();
        // The indexer has a pool of its own, so its workers need no share of
        // the serving pool.
        std::env::set_var("BUZZ_DB_POOL_SIZE", "4");
        std::env::set_var("BUZZ_SEARCH_INDEXER_WORKERS", "32");
        std::env::set_var("BUZZ_SEARCH_INDEXER_BATCH_SIZE", "1000");
        let many_workers = Config::from_env();

        for (name, value) in saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }

        assert!(unset.expect("config without URL").opensearch.is_none());
        let opensearch = with_url
            .expect("config with BUZZ_OPENSEARCH_URL alone")
            .opensearch
            .expect("opensearch enabled");
        assert_eq!(opensearch.url, "http://localhost:9200/");
        assert!(opensearch.basic_auth.is_none());
        assert!(opensearch.aws_sigv4.is_none());
        assert_eq!(
            opensearch.index_settings,
            buzz_search::opensearch::IndexSettings::default()
        );
        let many_workers = many_workers.expect("config with more workers than the serving pool");
        assert_eq!(many_workers.search_indexer_workers, 32);
        assert_eq!(many_workers.search_indexer_batch_size, 1000);
        assert_eq!(many_workers.db_pool_size, 4);
    }

    #[test]
    fn opensearch_index_settings_come_from_the_snapshot() {
        let config = |pairs: &[(&str, &str)]| Config::from_snapshot(&snapshot(pairs));
        let url = ("BUZZ_OPENSEARCH_URL", "http://localhost:9200");
        let shards = ("BUZZ_OPENSEARCH_INDEX_SHARDS", "3");
        let refresh = ("BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL", "5s");
        let aoss = [
            ("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE", "aoss"),
            ("BUZZ_OPENSEARCH_AWS_REGION", "us-east-1"),
        ];
        let index_settings = config(&[
            url,
            shards,
            ("BUZZ_OPENSEARCH_INDEX_REPLICAS", "1"),
            refresh,
        ])
        .expect("config with index settings")
        .opensearch
        .expect("opensearch enabled")
        .index_settings;
        assert_eq!(
            index_settings,
            buzz_search::opensearch::IndexSettings {
                shards: Some(3),
                replicas: Some(1),
                refresh_interval: "5s".into(),
            }
        );
        assert!(
            config(&[url, ("BUZZ_OPENSEARCH_INDEX_SHARDS", "0")]).is_err(),
            "zero shards is a startup error"
        );
        assert!(config(&[shards]).is_err(), "index settings need a URL");
        assert!(
            config(&[url, shards, aoss[0], aoss[1]]).is_err(),
            "shards with aoss signing is a startup error"
        );
        let serverless = config(&[url, refresh, aoss[0], aoss[1]])
            .expect("aoss signing with a refresh interval alone")
            .opensearch
            .expect("opensearch enabled")
            .index_settings;
        assert_eq!(
            (serverless.shards, serverless.replicas),
            (None, None),
            "Serverless takes no counts"
        );
        assert_eq!(serverless.refresh_interval, "5s");
        assert!(
            config(&[url, ("BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL", "-1")]).is_err(),
            "refresh -1 is a startup error"
        );
    }

    #[test]
    fn klipy_config_debug_redacts_the_api_key() {
        let config = KlipyConfig {
            api_key: "private-klipy-key".to_string(),
        };

        let debug = format!("{config:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("private-klipy-key"));
    }

    // Mutex to serialize tests that mutate environment variables.
    // Parallel env-var mutation causes `defaults_are_valid` to see the invalid
    // value set by `invalid_bind_addr_returns_error`, causing a flaky failure.
    static ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Acquire both the FI env lock and the config-test env lock in a consistent
    /// order so concurrent FI writers never observe a partially-written env state.
    ///
    /// Lock ordering: NIP_FI_ENV_LOCK → ENV_MUTEX. Every direct `Config::from_env()`
    /// caller in this test module must hold both locks. Use this helper instead of
    /// acquiring them separately to guarantee the order is never inverted.
    ///
    /// [FI-TRACE-ENV-RACE]
    fn env_guards() -> (
        std::sync::MutexGuard<'static, ()>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let fi = crate::nip_fi_config::NIP_FI_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cfg = ENV_MUTEX.lock().unwrap();
        (fi, cfg)
    }

    #[test]
    fn agent_bindings_are_default_off() {
        let (_fi, _cfg) = env_guards();
        std::env::remove_var("BUZZ_AGENT_BINDINGS");
        assert!(!Config::from_env().unwrap().agent_bindings);
    }

    #[test]
    fn nip_fi_changes_are_explicitly_default_off() {
        let (_fi, _cfg) = env_guards();
        let before = std::env::var("BUZZ_NIP_FI_CHANGES").ok();
        std::env::remove_var("BUZZ_NIP_FI_CHANGES");
        assert!(!Config::from_env().unwrap().nip_fi_changes);
        for value in ["true", "TRUE", "1", "on", " On "] {
            std::env::set_var("BUZZ_NIP_FI_CHANGES", value);
            assert!(Config::from_env().unwrap().nip_fi_changes, "{value}");
        }
        for value in ["false", "FALSE", "0", "off", "", " Off "] {
            std::env::set_var("BUZZ_NIP_FI_CHANGES", value);
            assert!(!Config::from_env().unwrap().nip_fi_changes, "{value}");
        }
        std::env::set_var("BUZZ_NIP_FI_CHANGES", "treu");
        assert!(
            matches!(Config::from_env(), Err(ConfigError::InvalidValue(message))
            if message.contains("BUZZ_NIP_FI_CHANGES must be true or false"))
        );
        match before {
            Some(value) => std::env::set_var("BUZZ_NIP_FI_CHANGES", value),
            None => std::env::remove_var("BUZZ_NIP_FI_CHANGES"),
        }
    }

    #[test]
    fn max_video_duration_parse_defaults_and_rejects_bad_values() {
        use std::env::VarError;
        assert_eq!(
            parse_max_video_duration_secs(Err(VarError::NotPresent)).unwrap(),
            1800
        );
        assert_eq!(
            parse_max_video_duration_secs(Ok("3600".into())).unwrap(),
            3600
        );
        assert_eq!(
            parse_max_video_duration_secs(Ok("4294967295".into())).unwrap(),
            u32::MAX
        );
        // Invalid values are checked through the pure parser so no test ever
        // puts an invalid value into the shared process environment.
        for invalid in ["0", "-1", "30m", "", " 60", "4294967296"] {
            assert!(
                matches!(
                    parse_max_video_duration_secs(Ok(invalid.into())),
                    Err(ConfigError::InvalidValue(message))
                    if message.contains(MAX_VIDEO_DURATION_SECS_VAR)
                ),
                "{invalid:?}"
            );
        }
    }

    /// Restores one environment variable on drop, including after a failed
    /// assertion.
    struct RestoreEnv {
        name: &'static str,
        before: Option<String>,
    }

    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            match self.before.take() {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }

    #[test]
    fn config_from_env_reads_max_video_duration() {
        let (_fi, _cfg) = env_guards();
        let _restore = RestoreEnv {
            name: MAX_VIDEO_DURATION_SECS_VAR,
            before: std::env::var(MAX_VIDEO_DURATION_SECS_VAR).ok(),
        };
        // Only valid values go into the environment: other tests may call
        // `Config::from_env()` without these locks.
        std::env::set_var(MAX_VIDEO_DURATION_SECS_VAR, "3600");
        assert_eq!(
            Config::from_env().unwrap().media.max_video_duration_secs,
            3600
        );
    }

    fn isolate_database_source_env() -> [RestoreEnv; 6] {
        [
            "BUZZ_NIP_FI_COMMUNITY_SOURCE",
            "BUZZ_NIP_FI_COMMUNITIES",
            "BUZZ_NIP_FI_ISSUERS",
            "BUZZ_NIP_FI_PROVISION_BINDING",
            "BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS",
            "BUZZ_NIP_FI_MODE",
        ]
        .map(|name| {
            let before = std::env::var(name).ok();
            std::env::remove_var(name);
            RestoreEnv { name, before }
        })
    }

    // The three `source=database` startup guards. Mutation: dropping any one
    // lets that configuration start.
    #[test]
    fn database_source_config_guards_refuse_startup() {
        let _guards = env_guards();
        let _restore = isolate_database_source_env();
        let refusal = || match Config::from_env() {
            Err(ConfigError::InvalidValue(message)) => message,
            other => panic!("expected a refusal, got {:?}", other.map(|_| ())),
        };

        std::env::set_var("BUZZ_NIP_FI_COMMUNITY_SOURCE", "ldap");
        assert!(refusal().contains("must be \"env\" or \"database\""));

        std::env::set_var("BUZZ_NIP_FI_COMMUNITY_SOURCE", "database");
        std::env::set_var("BUZZ_NIP_FI_COMMUNITIES", "[]");
        assert!(refusal().contains("BUZZ_NIP_FI_COMMUNITIES is set"));

        std::env::remove_var("BUZZ_NIP_FI_COMMUNITIES");
        std::env::set_var(
            "BUZZ_NIP_FI_ISSUERS",
            serde_json::json!([{
                "issuer": "https://idp.example.com",
                "command_audiences": ["https://relay.example.com"],
                "token_class": "nip-fi+jwt",
                "algorithms": ["ES256"],
                "maximum_assertion_age_seconds": 3600,
                "jwks_uri": "https://idp.example.com/.well-known/jwks.json",
                "jwks_refresh_interval_seconds": 300,
                "jwks_hard_deadline_seconds": 86400,
                "maximum_command_age_seconds": 30,
                "authorized_principals": ["https://idp.example.com/operator"]
            }])
            .to_string(),
        );
        std::env::set_var("BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS", "3600");
        assert!(refusal().contains("requires BUZZ_NIP_FI_PROVISION_BINDING"));

        std::env::set_var(
            "BUZZ_NIP_FI_PROVISION_BINDING",
            r#"{"host_suffix":"communities.example.com","authorized_issuers":["https://idp.example.com"]}"#,
        );
        let config = Config::from_env().expect("complete database-source config");
        assert!(config.nip_fi_provision_binding.is_some());
    }

    #[test]
    fn database_source_virtual_only_starts_without_provision_binding() {
        let _guards = env_guards();
        let _restore = isolate_database_source_env();
        std::env::set_var("BUZZ_NIP_FI_MODE", "enforce");
        std::env::set_var("BUZZ_NIP_FI_COMMUNITY_SOURCE", "database");
        std::env::set_var("BUZZ_NIP_FI_ISSUERS", "[]");
        std::env::set_var("BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS", "3600");
        std::env::remove_var("BUZZ_NIP_FI_PROVISION_BINDING");

        let config = Config::from_env().expect("virtual-only enforce config");
        assert!(config.nip_fi.is_virtual_only());
        assert!(config.nip_fi_provision_binding.is_none());
    }

    // Mutation: parsing the resolver bounds only when the resolver is built
    // lets an off-mode deploy carry a value the switch to shadow refuses.
    #[test]
    fn resolver_bounds_are_validated_in_off_mode() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT", "0");
        let result = Config::from_env();
        std::env::remove_var("BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT");
        assert!(
            matches!(result, Err(ref e) if e.to_string().contains("BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT")),
            "{:?}",
            result.map(|_| ())
        );
    }

    fn snapshot(pairs: &[(&str, &str)]) -> crate::settings::registry::EnvSnapshot {
        crate::settings::registry::EnvSnapshot::from_pairs(
            &settings::RELAY_SETTINGS,
            pairs.iter().copied(),
        )
        .expect("snapshot")
    }

    /// The process environment, as the relay snapshots it.
    fn snapshot_env() -> crate::settings::registry::EnvSnapshot {
        crate::settings::registry::EnvSnapshot::load(&settings::RELAY_SETTINGS).expect("snapshot")
    }

    fn warned(pairs: &[(&str, &str)]) -> Vec<String> {
        snapshot(pairs)
            .warnings()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    /// The case that matters: an operator who pinned the old flag to `false`
    /// must be told it is inert, not left believing media reads are still open.
    #[test]
    fn inert_media_read_auth_vars_are_reported_even_when_false() {
        let found = warned(&[("BUZZ_REQUIRE_MEDIA_GET_AUTH", "false")]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("BUZZ_REQUIRE_MEDIA_GET_AUTH"));
    }

    /// `BUZZ_REQUIRE_MEDIA_READ_AUTH` was advertised in `.env.example` as an
    /// accepted alias but the relay never read it, so operators may hold it
    /// today. It warns too.
    #[test]
    fn inert_media_read_auth_vars_include_the_documented_alias() {
        let found = warned(&[
            ("BUZZ_REQUIRE_MEDIA_GET_AUTH", "true"),
            ("BUZZ_REQUIRE_MEDIA_READ_AUTH", "false"),
        ]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found
            .iter()
            .any(|w| w.contains("BUZZ_REQUIRE_MEDIA_READ_AUTH")));
    }

    #[test]
    fn inert_media_read_auth_vars_stay_quiet_when_unset() {
        let found = warned(&[("BUZZ_REQUIRE_RELAY_MEMBERSHIP", "true")]);
        assert!(found.is_empty(), "unrelated vars must not warn: {found:?}");
    }

    #[test]
    fn multi_community_relay_is_strict_and_default_enabled() {
        let _guards = env_guards();
        std::env::remove_var("BUZZ_MULTI_COMMUNITY_RELAY");
        assert!(Config::from_env().expect("unset").multi_community_relay);
        for (value, expected) in [("false", false), ("true", true)] {
            std::env::set_var("BUZZ_MULTI_COMMUNITY_RELAY", value);
            let config = Config::from_env();
            std::env::remove_var("BUZZ_MULTI_COMMUNITY_RELAY");
            assert_eq!(
                config.expect("valid policy").multi_community_relay,
                expected
            );
        }
        for value in ["", "FALSE", "1", "typo"] {
            std::env::set_var("BUZZ_MULTI_COMMUNITY_RELAY", value);
            let result = Config::from_env();
            std::env::remove_var("BUZZ_MULTI_COMMUNITY_RELAY");
            assert!(matches!(result, Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_MULTI_COMMUNITY_RELAY")));
        }
    }

    #[test]
    fn defaults_are_valid() {
        let _guards = env_guards();
        let config = Config::from_env().expect("default config");
        assert!(config.bind_addr.port() > 0);
        assert!(!config.database_url.is_empty());
        assert!(!config.redis_url.is_empty());
        assert_eq!(config.db_pool_size, 50);
        assert!(config.max_connections > 0);
        assert!(config.send_buffer_size > 0);
        assert_eq!(config.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
        assert_eq!(config.partition_audit_interval, Duration::from_secs(900));
        assert!(config.partition_manager_create_enabled);
        assert!(config.partition_manager_advance_enabled);
        assert!(config.slow_client_grace_limit > 0);
        assert!(
            !config.pubkey_allowlist_enabled,
            "pubkey_allowlist_enabled should default to false"
        );
        assert!(
            !config.require_relay_membership,
            "require_relay_membership should default to false"
        );
        assert!(
            config.relay_owner_pubkey.is_none(),
            "relay_owner_pubkey should default to None"
        );
        assert!(
            config.relay_operator_pubkeys.is_empty(),
            "relay_operator_pubkeys should default empty"
        );
        assert!(
            !config.allow_nip_oa_auth,
            "allow_nip_oa_auth should default to false"
        );
        assert!(
            !config.serve_git_web_gui,
            "serve_git_web_gui should default to false"
        );
        assert_eq!(
            config.media.s3_addressing_style,
            buzz_media::config::S3AddressingStyle::Path,
            "S3 addressing must default to path style for bundled MinIO compatibility"
        );
        assert!(
            config.join_policy.is_none(),
            "join_policy should default to None so policy prompts and acceptance receipts are opt-in"
        );
        assert!(
            config.huddle_audio_available,
            "huddle_audio_available should default to true so single-pod (N=1) keeps today's huddle behavior"
        );
        assert!(
            !config.user_mentions_index,
            "the user mentions index worker must default off until every deletion executor purges its table"
        );
    }

    /// Run `Config::from_env()` with the admin variables forced to `values`,
    /// restoring the ambient environment afterwards.
    ///
    /// Callers must already hold [`env_guards()`] before calling this function,
    /// so that FI writers cannot produce a partially-written env state while
    /// `Config::from_env()` reads it. [FI-TRACE-ENV-RACE]
    fn config_with_admin_env(values: &[(&str, Option<&str>)]) -> Result<Config, ConfigError> {
        const KEYS: [&str; 3] = ["BUZZ_ADMIN_HOST", "BUZZ_ADMIN_TOKEN", "BUZZ_ADMIN_AUTH"];
        let previous: Vec<_> = KEYS
            .iter()
            .map(|key| (*key, std::env::var_os(key)))
            .collect();
        for key in KEYS {
            std::env::remove_var(key);
        }
        for (key, value) in values {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        let config = Config::from_env();
        for (key, value) in previous {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        config
    }

    /// Like `config_with_admin_env`, but also captures the tracing output
    /// emitted during `Config::from_env()` so a test can assert the startup
    /// warning fired. The `BUZZ_ADMIN_TOKEN` warning is the sole behavioral
    /// value of retaining the guards (the variable is otherwise inert), so it
    /// must be regression-protected: deleting a warn block has to fail a test.
    fn config_with_admin_env_capturing_logs(
        values: &[(&str, Option<&str>)],
    ) -> (Result<Config, ConfigError>, String) {
        use std::sync::{Arc, Mutex};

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

        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(CapturingMakeWriter {
                buf: Arc::clone(&buf),
            })
            .with_ansi(false)
            .finish();
        let config =
            tracing::subscriber::with_default(subscriber, || config_with_admin_env(values));
        let captured = String::from_utf8(buf.lock().unwrap().clone()).unwrap_or_default();
        (config, captured)
    }

    fn config_with_operator_listeners(raw: Option<&str>) -> Result<Config, ConfigError> {
        let previous = std::env::var_os("BUZZ_OPERATOR_LISTENERS");
        match raw {
            Some(value) => std::env::set_var("BUZZ_OPERATOR_LISTENERS", value),
            None => std::env::remove_var("BUZZ_OPERATOR_LISTENERS"),
        }
        let result = Config::from_env();
        match previous {
            Some(value) => std::env::set_var("BUZZ_OPERATOR_LISTENERS", value),
            None => std::env::remove_var("BUZZ_OPERATOR_LISTENERS"),
        }
        result
    }

    /// Assert `captured` contains a WARN naming the removal of `BUZZ_ADMIN_TOKEN`
    /// so the migration breadcrumb Will's ruling preserved cannot silently regress.
    fn assert_admin_token_removal_warning(captured: &str) {
        assert!(
            captured.contains("WARN"),
            "expected a WARN line: {captured:?}"
        );
        for needle in ["BUZZ_ADMIN_TOKEN", "removed", "ignored"] {
            assert!(
                captured.contains(needle),
                "WARN must mention {needle:?}: {captured:?}"
            );
        }
    }

    /// A valid-looking token value, used only to prove that setting
    /// `BUZZ_ADMIN_TOKEN` is now ignored with a startup warning and never
    /// changes the resolved auth mode (token auth was removed).
    const SOME_ADMIN_TOKEN: &str =
        "5f0e1d2c3b4a59687786958493a2b1c0decadebeefcafe0123456789abcdef01";

    #[test]
    fn admin_token_set_is_ignored_and_warns_at_startup() {
        // Tracing lock before the env locks: other tests hold the tracing lock
        // while `Config::for_test()` takes `NIP_FI_ENV_LOCK`, so the reverse
        // order here deadlocks the suite.
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let _guards = env_guards();
        // Token authentication was removed. A lingering BUZZ_ADMIN_TOKEN with a
        // host is ignored (logged as a warning) and never changes the resolved
        // auth mode: unset/nip98 stay nip98, disabled stays disabled.
        for (auth, expected) in [
            (None, AdminAuth::Nip98),
            (Some("nip98"), AdminAuth::Nip98),
            (Some("disabled"), AdminAuth::Disabled),
        ] {
            let (config, logs) = config_with_admin_env_capturing_logs(&[
                ("BUZZ_ADMIN_HOST", Some("admin.example")),
                ("BUZZ_ADMIN_TOKEN", Some(SOME_ADMIN_TOKEN)),
                ("BUZZ_ADMIN_AUTH", auth),
            ]);
            let admin = config
                .unwrap_or_else(|e| {
                    panic!("BUZZ_ADMIN_TOKEN with auth={auth:?} must be ignored: {e:?}")
                })
                .admin
                .expect("admin surface is configured");
            assert_eq!(admin.host, "admin.example");
            assert_eq!(
                std::mem::discriminant(&admin.auth),
                std::mem::discriminant(&expected),
                "BUZZ_ADMIN_TOKEN must not change auth mode for auth={auth:?}"
            );
            assert_admin_token_removal_warning(&logs);
        }
    }

    #[test]
    fn admin_surface_defaults_to_nip98_when_auth_unset() {
        let _guards = env_guards();
        let admin = config_with_admin_env(&[("BUZZ_ADMIN_HOST", Some("admin.example"))])
            .expect("config with an admin host and no BUZZ_ADMIN_AUTH")
            .admin
            .expect("admin surface is configured");
        assert_eq!(admin.host, "admin.example");
        assert!(
            matches!(admin.auth, crate::config::AdminAuth::Nip98),
            "unset BUZZ_ADMIN_AUTH must default to nip98 (fail-secure)"
        );
    }

    #[test]
    fn admin_host_bare_ipv6_literal_fails_closed() {
        let _guards = env_guards();
        for host in ["::1", "::1:3000", "fe80::1", "2001:db8::1"] {
            let result = config_with_admin_env(&[("BUZZ_ADMIN_HOST", Some(host))]);
            assert!(
                matches!(
                    result,
                    Err(ConfigError::InvalidValue(ref message))
                        if message.contains("BUZZ_ADMIN_HOST") && message.contains("bracket")
                ),
                "bare IPv6 host {host:?} must be rejected: {result:?}"
            );
        }
    }

    #[test]
    fn admin_host_malformed_authority_fails_closed() {
        // Shapes that slip the earlier guards but are not a bare authority, so
        // they would corrupt the NIP-11 advertisement and NIP-98 `u`-tag URL:
        //   - unclosed-bracket typos start with `[` (pass the bracket guard)
        //     but are not parseable authorities;
        //   - query/fragment suffixes parse as a valid URL, but the `?x=1` /
        //     `#frag` lands in the query/fragment rather than the host, so a
        //     parse-only gate would miss them — the structural check catches them.
        let _guards = env_guards();
        for host in [
            "[::1",
            "[::1:3000",
            "[not-closed",
            "admin.example.com?x=1",
            "admin.example.com#frag",
            "[::1]?x=1",
            "[::1]#frag",
        ] {
            let result = config_with_admin_env(&[("BUZZ_ADMIN_HOST", Some(host))]);
            assert!(
                matches!(
                    result,
                    Err(ConfigError::InvalidValue(ref message))
                        if message.contains("BUZZ_ADMIN_HOST") && message.contains("valid URL authority")
                ),
                "malformed authority {host:?} must be rejected: {result:?}"
            );
        }
    }

    #[test]
    fn admin_host_bracketed_ipv6_literal_is_accepted() {
        let _guards = env_guards();
        for host in ["[::1]", "[::1]:3000", "[2001:db8::1]:8443"] {
            let admin = config_with_admin_env(&[("BUZZ_ADMIN_HOST", Some(host))])
                .unwrap_or_else(|e| panic!("bracketed IPv6 host {host:?} must be accepted: {e:?}"))
                .admin
                .expect("admin surface is configured");
            assert_eq!(admin.host, host);
        }
    }

    #[test]
    fn admin_host_mixed_case_is_normalized_to_lowercase() {
        let _guards = env_guards();
        // Hostnames are case-insensitive (RFC 4343). A mixed-case BUZZ_ADMIN_HOST
        // must be stored lowercase so it round-trips through desktop URL parsing
        // (url::Url always lowercases hostnames) without a mismatch.
        for (input, expected) in [
            ("Admin.Example.com", "admin.example.com"),
            ("Admin.Example.com:8443", "admin.example.com:8443"),
            ("LOCALHOST:3000", "localhost:3000"),
        ] {
            let admin = config_with_admin_env(&[("BUZZ_ADMIN_HOST", Some(input))])
                .unwrap_or_else(|e| panic!("mixed-case host {input:?} must be accepted: {e:?}"))
                .admin
                .expect("admin surface is configured");
            assert_eq!(
                admin.host, expected,
                "host {input:?} must be stored as lowercase {expected:?}"
            );
        }
    }

    #[test]
    fn admin_token_without_a_host_is_ignored_and_warns() {
        // Tracing lock before the env locks: other tests hold the tracing lock
        // while `Config::for_test()` takes `NIP_FI_ENV_LOCK`, so the reverse
        // order here deadlocks the suite.
        let _tracing = crate::test_support::tracing_dispatch_lock();
        let _guards = env_guards();
        // Even without BUZZ_ADMIN_HOST, a lingering BUZZ_ADMIN_TOKEN is ignored
        // (logged as a warning) — token auth was removed and the admin surface
        // stays absent because the host is unset, not because of the token.
        let (config, logs) = config_with_admin_env_capturing_logs(&[
            ("BUZZ_ADMIN_HOST", None),
            ("BUZZ_ADMIN_TOKEN", Some(SOME_ADMIN_TOKEN)),
        ]);
        let admin = config
            .expect("BUZZ_ADMIN_TOKEN without a host is ignored, not a startup error")
            .admin;
        assert!(
            admin.is_none(),
            "admin surface stays absent when the host is unset: {admin:?}"
        );
        assert_admin_token_removal_warning(&logs);
    }

    #[test]
    fn disabled_mode_activates_without_a_token() {
        let _guards = env_guards();
        let admin = config_with_admin_env(&[
            ("BUZZ_ADMIN_HOST", Some("admin.example")),
            ("BUZZ_ADMIN_TOKEN", None),
            ("BUZZ_ADMIN_AUTH", Some("disabled")),
        ])
        .expect("disabled mode without a token is valid")
        .admin
        .expect("admin surface is configured");
        assert_eq!(admin.host, "admin.example");
        assert!(matches!(admin.auth, crate::config::AdminAuth::Disabled));
    }

    #[test]
    fn admin_auth_junk_values_all_fail_closed() {
        let _guards = env_guards();
        for junk in [
            "1",
            "yes",
            "TRUE",
            "True",
            "false",
            "0",
            "on",
            "insecure_no_auth",
            // "token" is now a junk value — token authentication was removed.
            "token",
        ] {
            let result = config_with_admin_env(&[
                ("BUZZ_ADMIN_HOST", Some("admin.example")),
                ("BUZZ_ADMIN_TOKEN", None),
                ("BUZZ_ADMIN_AUTH", Some(junk)),
            ]);
            assert!(
                matches!(
                    result,
                    Err(ConfigError::InvalidValue(ref message))
                        if message.contains("BUZZ_ADMIN_AUTH")
                ),
                "{junk:?} must be rejected: {result:?}"
            );
        }
    }

    #[test]
    fn admin_auth_empty_string_defaults_to_nip98() {
        // An empty value (e.g. `BUZZ_ADMIN_AUTH=`) is treated as unset → nip98,
        // the fail-secure default.
        let _guards = env_guards();
        let admin = config_with_admin_env(&[
            ("BUZZ_ADMIN_HOST", Some("admin.example")),
            ("BUZZ_ADMIN_TOKEN", None),
            ("BUZZ_ADMIN_AUTH", Some("")),
        ])
        .expect("empty BUZZ_ADMIN_AUTH defaults to nip98")
        .admin
        .expect("admin surface is configured");
        assert!(matches!(admin.auth, crate::config::AdminAuth::Nip98));
    }

    #[test]
    fn nip98_mode_parses_and_succeeds_without_pubkeys_env() {
        let _guards = env_guards();
        let admin = config_with_admin_env(&[
            ("BUZZ_ADMIN_HOST", Some("admin.example")),
            ("BUZZ_ADMIN_AUTH", Some("nip98")),
        ])
        .expect(
            "nip98 mode succeeds without BUZZ_ADMIN_PUBKEYS (role resolution is at request time)",
        )
        .admin
        .expect("admin surface is configured");
        assert!(matches!(admin.auth, crate::config::AdminAuth::Nip98));
    }

    #[test]
    fn buzz_v1_retention_is_validated_only_when_enabled() {
        let _guards = env_guards();
        const KEYS: [&str; 2] = ["BUZZ_V1_ENABLED", "BUZZ_V1_RETENTION_SECONDS"];
        let previous = KEYS.map(std::env::var_os);
        std::env::set_var("BUZZ_V1_RETENTION_SECONDS", "0");
        std::env::remove_var("BUZZ_V1_ENABLED");
        let disabled = Config::from_env();
        std::env::set_var("BUZZ_V1_ENABLED", "true");
        let enabled = Config::from_env();
        for (key, value) in KEYS.into_iter().zip(previous) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert!(
            disabled.is_ok(),
            "a disabled relay ignores it: {disabled:?}"
        );
        assert!(matches!(
            enabled,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_V1_RETENTION_SECONDS")
        ));
    }

    fn set_or_remove(key: &str, value: Option<impl AsRef<std::ffi::OsStr>>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    #[test]
    fn read_state_signal_needs_v1_and_its_own_flag() {
        let _guards = env_guards();
        const KEYS: [&str; 2] = ["BUZZ_V1_ENABLED", "BUZZ_V1_READ_STATE_SIGNAL_ENABLED"];
        let previous = KEYS.map(std::env::var_os);
        let cases = [
            (None, None),
            (Some("true"), None),
            (None, Some("true")),
            (Some("true"), Some("true")),
        ];
        let enabled = cases.map(|(v1, signal): (Option<&str>, Option<&str>)| {
            set_or_remove(KEYS[0], v1);
            set_or_remove(KEYS[1], signal);
            Config::from_env().map(|config| config.buzz_v1_read_state_signal_enabled)
        });
        for (key, value) in KEYS.into_iter().zip(previous) {
            set_or_remove(key, value);
        }
        let enabled = enabled.map(|result| result.expect("config parses"));
        assert_eq!(enabled, [false, false, false, true]);
    }

    #[test]
    fn human_unread_since_requires_v1_and_utc_rfc3339() {
        let _guards = env_guards();
        const KEYS: [&str; 2] = ["BUZZ_V1_ENABLED", "BUZZ_V1_HUMAN_UNREAD_SINCE"];
        let previous = KEYS.map(std::env::var_os);

        set_or_remove(KEYS[0], None::<&str>);
        set_or_remove(KEYS[1], Some("not-a-timestamp"));
        let disabled = Config::from_env().map(|c| c.buzz_v1_human_unread_since);

        set_or_remove(KEYS[0], Some("true"));
        set_or_remove(KEYS[1], Some(""));
        let empty = Config::from_env().map(|c| c.buzz_v1_human_unread_since);

        set_or_remove(KEYS[1], Some("2026-12-24T00:00:00Z"));
        let valid = Config::from_env().map(|c| c.buzz_v1_human_unread_since);

        set_or_remove(KEYS[1], Some("2026-12-24T00:00:00+02:00"));
        let non_utc = Config::from_env();

        set_or_remove(KEYS[1], Some("not-a-timestamp"));
        let invalid = Config::from_env();

        for (key, value) in KEYS.into_iter().zip(previous) {
            set_or_remove(key, value);
        }

        assert_eq!(disabled.expect("disabled ignores it"), None);
        assert_eq!(empty.expect("empty disables it"), None);
        assert_eq!(
            valid.expect("utc rfc3339 parses"),
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-12-24T00:00:00Z")
                    .expect("valid")
                    .with_timezone(&chrono::Utc)
            )
        );
        assert!(matches!(
            non_utc,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_V1_HUMAN_UNREAD_SINCE")
        ));
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_V1_HUMAN_UNREAD_SINCE")
        ));
    }

    #[test]
    fn malformed_relay_owner_pubkey_is_a_startup_error_not_warn_and_ignore() {
        let _guards = env_guards();
        let previous = std::env::var_os("RELAY_OWNER_PUBKEY");
        for bad in ["not-a-pubkey", &"a".repeat(63), &"z".repeat(64), "abcd"] {
            std::env::set_var("RELAY_OWNER_PUBKEY", bad);
            let result = Config::from_env();
            std::env::remove_var("RELAY_OWNER_PUBKEY");
            assert!(
                matches!(
                    result,
                    Err(ConfigError::InvalidValue(ref message))
                        if message.contains("RELAY_OWNER_PUBKEY")
                ),
                "malformed RELAY_OWNER_PUBKEY {bad:?} must be a startup error, got: {result:?}"
            );
        }
        // Restore.
        match previous {
            Some(v) => std::env::set_var("RELAY_OWNER_PUBKEY", v),
            None => std::env::remove_var("RELAY_OWNER_PUBKEY"),
        }
    }

    #[test]
    fn valid_relay_owner_pubkey_parses_correctly() {
        let _guards = env_guards();
        let previous = std::env::var_os("RELAY_OWNER_PUBKEY");
        let valid = "a".repeat(64);
        std::env::set_var("RELAY_OWNER_PUBKEY", &valid);
        let config = Config::from_env().expect("valid RELAY_OWNER_PUBKEY parses");
        std::env::remove_var("RELAY_OWNER_PUBKEY");
        if let Some(v) = previous {
            std::env::set_var("RELAY_OWNER_PUBKEY", v);
        }
        assert_eq!(config.relay_owner_pubkey, Some(valid));
    }

    #[test]
    fn partition_manager_config_has_bounded_interval_and_create_kill_switch() {
        let _guards = env_guards();
        let previous_interval = std::env::var_os("BUZZ_PARTITION_AUDIT_INTERVAL_SECS");
        let previous_create = std::env::var_os("BUZZ_PARTITION_MANAGER_CREATE_ENABLED");

        std::env::set_var("BUZZ_PARTITION_AUDIT_INTERVAL_SECS", "1");
        std::env::set_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", "false");
        let minimum = Config::from_env().expect("minimum config");
        std::env::set_var("BUZZ_PARTITION_AUDIT_INTERVAL_SECS", "999999");
        let maximum = Config::from_env().expect("maximum config");

        if let Some(value) = previous_interval {
            std::env::set_var("BUZZ_PARTITION_AUDIT_INTERVAL_SECS", value);
        } else {
            std::env::remove_var("BUZZ_PARTITION_AUDIT_INTERVAL_SECS");
        }
        if let Some(value) = previous_create {
            std::env::set_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED");
        }

        assert_eq!(minimum.partition_audit_interval, Duration::from_secs(60));
        assert!(!minimum.partition_manager_create_enabled);
        assert_eq!(
            maximum.partition_audit_interval,
            Duration::from_secs(24 * 60 * 60)
        );
        assert!(!maximum.partition_manager_create_enabled);
    }

    #[test]
    fn partition_manager_create_kill_switch_parses_false_values_strictly() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_PARTITION_MANAGER_CREATE_ENABLED");

        for value in ["FALSE", "off", "  false  "] {
            std::env::set_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", value);
            let config = Config::from_env().expect("recognized false value");
            assert!(!config.partition_manager_create_enabled, "value: {value:?}");
        }

        std::env::set_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", "disable-maybe");
        let invalid = Config::from_env();

        if let Some(value) = previous {
            std::env::set_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_PARTITION_MANAGER_CREATE_ENABLED");
        }

        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_PARTITION_MANAGER_CREATE_ENABLED")
        ));
    }

    #[test]
    fn partition_manager_advance_defaults_on_and_parses_strictly() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED");

        std::env::remove_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED");
        let default = Config::from_env().expect("default config");
        std::env::set_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", " TRUE ");
        let enabled = Config::from_env().expect("enabled config");
        std::env::set_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", "false");
        let disabled = Config::from_env().expect("disabled config");
        std::env::set_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", "enable-maybe");
        let invalid = Config::from_env();

        if let Some(value) = previous {
            std::env::set_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED");
        }

        assert!(default.partition_manager_advance_enabled);
        assert!(enabled.partition_manager_advance_enabled);
        assert!(!disabled.partition_manager_advance_enabled);
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED")
        ));
    }

    #[test]
    fn s3_addressing_style_env_accepts_virtual_and_rejects_invalid_values() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_S3_ADDRESSING_STYLE");

        std::env::set_var("BUZZ_S3_ADDRESSING_STYLE", "virtual");
        let configured = Config::from_env()
            .expect("virtual style config")
            .media
            .s3_addressing_style;

        std::env::set_var("BUZZ_S3_ADDRESSING_STYLE", "auto");
        let invalid = Config::from_env();

        if let Some(value) = previous {
            std::env::set_var("BUZZ_S3_ADDRESSING_STYLE", value);
        } else {
            std::env::remove_var("BUZZ_S3_ADDRESSING_STYLE");
        }

        assert_eq!(configured, buzz_media::config::S3AddressingStyle::Virtual);
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_S3_ADDRESSING_STYLE must be 'path' or 'virtual'")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn s3_addressing_style_env_rejects_non_unicode_values() {
        use std::os::unix::ffi::OsStringExt;

        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_S3_ADDRESSING_STYLE");
        std::env::set_var(
            "BUZZ_S3_ADDRESSING_STYLE",
            std::ffi::OsString::from_vec(vec![0xff]),
        );

        let invalid = Config::from_env();

        if let Some(value) = previous {
            std::env::set_var("BUZZ_S3_ADDRESSING_STYLE", value);
        } else {
            std::env::remove_var("BUZZ_S3_ADDRESSING_STYLE");
        }

        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("must be valid Unicode")
        ));
    }

    #[test]
    fn db_pool_size_env_override_and_invalid_fallback() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_DB_POOL_SIZE");

        std::env::set_var("BUZZ_DB_POOL_SIZE", "80");
        let overridden = Config::from_env().expect("config").db_pool_size;

        std::env::set_var("BUZZ_DB_POOL_SIZE", "0");
        let zero = Config::from_env().expect("config").db_pool_size;

        std::env::set_var("BUZZ_DB_POOL_SIZE", "not-a-number");
        let junk = Config::from_env().expect("config").db_pool_size;

        if let Some(value) = previous {
            std::env::set_var("BUZZ_DB_POOL_SIZE", value);
        } else {
            std::env::remove_var("BUZZ_DB_POOL_SIZE");
        }

        assert_eq!(overridden, 80);
        assert_eq!(zero, 50, "zero must fall back to the default");
        assert_eq!(junk, 50, "unparsable value must fall back to the default");
    }

    #[test]
    fn db_read_pool_size_env_override_and_invalid_fallback() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_DB_READ_POOL_SIZE");

        std::env::remove_var("BUZZ_DB_READ_POOL_SIZE");
        let unset = Config::from_env().expect("config").db_read_pool_size;

        std::env::set_var("BUZZ_DB_READ_POOL_SIZE", "40");
        let overridden = Config::from_env().expect("config").db_read_pool_size;

        std::env::set_var("BUZZ_DB_READ_POOL_SIZE", "0");
        let zero = Config::from_env().expect("config").db_read_pool_size;

        std::env::set_var("BUZZ_DB_READ_POOL_SIZE", "not-a-number");
        let junk = Config::from_env().expect("config").db_read_pool_size;

        if let Some(value) = previous {
            std::env::set_var("BUZZ_DB_READ_POOL_SIZE", value);
        } else {
            std::env::remove_var("BUZZ_DB_READ_POOL_SIZE");
        }

        assert_eq!(unset, None, "unset must inherit the writer pool sizing");
        assert_eq!(overridden, Some(40));
        assert_eq!(zero, None, "zero must fall back to inheriting");
        assert_eq!(junk, None, "unparsable value must fall back to inheriting");
    }

    #[test]
    fn db_pool_tuning_env_overrides_and_invalid_fallback() {
        let _guards = env_guards();
        let keys = [
            "BUZZ_DB_READ_POOL_MIN",
            "BUZZ_DB_MAX_LIFETIME_SECS",
            "BUZZ_DB_MAX_LIFETIME_JITTER_SECS",
        ];
        let previous: Vec<_> = keys.iter().map(std::env::var_os).collect();
        let read = |values: [Option<&str>; 3]| {
            for (key, value) in keys.iter().zip(values) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let config = Config::from_env().expect("config");
            (
                config.db_read_pool_min,
                config.db_max_lifetime_secs,
                config.db_max_lifetime_jitter_secs,
            )
        };

        let unset = read([None, None, None]);
        let overridden = read([Some("30"), Some(" 600 "), Some("120")]);
        let zero = read([Some("0"), Some("0"), Some("0")]);
        let junk = read([Some("x"), Some("-5"), Some("soon")]);

        for (key, value) in keys.iter().zip(previous) {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }

        assert_eq!(
            unset,
            (None, None, None),
            "unset keeps the buzz-db defaults"
        );
        assert_eq!(overridden, (Some(30), Some(600), Some(120)));
        assert_eq!(
            zero,
            (None, None, Some(0)),
            "zero floor and lifetime fall back; zero jitter disables it"
        );
        assert_eq!(junk, (None, None, None), "unparsable values fall back");
    }

    #[test]
    fn read_database_url_unset_or_blank_is_none() {
        let _guards = env_guards();
        let previous = std::env::var_os("READ_DATABASE_URL");

        std::env::remove_var("READ_DATABASE_URL");
        let unset = Config::from_env().expect("config").read_database_url;

        std::env::set_var("READ_DATABASE_URL", "   ");
        let blank = Config::from_env().expect("config").read_database_url;

        std::env::set_var("READ_DATABASE_URL", "postgres://buzz:pw@replica:5432/buzz"); // sadscan:disable np.postgres.1
        let set = Config::from_env().expect("config").read_database_url;

        if let Some(value) = previous {
            std::env::set_var("READ_DATABASE_URL", value);
        } else {
            std::env::remove_var("READ_DATABASE_URL");
        }

        assert_eq!(unset, None, "unset READ_DATABASE_URL must disable routing");
        assert_eq!(blank, None, "blank READ_DATABASE_URL must disable routing");
        assert_eq!(
            set.as_deref(),
            Some("postgres://buzz:pw@replica:5432/buzz") // sadscan:disable np.postgres.1
        );
    }

    #[test]
    fn replica_read_max_age_defaults_off_and_rejects_junk() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_REPLICA_READ_MAX_AGE_MS");
        let previous_old = std::env::var_os("BUZZ_REPLICA_HEAD_MAX_AGE_SECS");
        std::env::remove_var("BUZZ_REPLICA_HEAD_MAX_AGE_SECS");

        std::env::remove_var("BUZZ_REPLICA_READ_MAX_AGE_MS");
        let unset = Config::from_env().expect("config").replica_read_max_age_ms;

        std::env::set_var("BUZZ_REPLICA_READ_MAX_AGE_MS", "1000");
        let set = Config::from_env().expect("config").replica_read_max_age_ms;

        std::env::set_var("BUZZ_REPLICA_READ_MAX_AGE_MS", "0");
        let zero = Config::from_env().expect("config").replica_read_max_age_ms;

        std::env::set_var("BUZZ_REPLICA_READ_MAX_AGE_MS", "soon");
        let junk = Config::from_env();

        // The retired seconds-denominated name must be a hard startup
        // error even alongside a valid new-name value: silently ignoring
        // it (or honouring it) would mean 1000x the intended budget.
        std::env::set_var("BUZZ_REPLICA_READ_MAX_AGE_MS", "1000");
        std::env::set_var("BUZZ_REPLICA_HEAD_MAX_AGE_SECS", "5");
        let old_name = Config::from_env();

        std::env::remove_var("BUZZ_REPLICA_HEAD_MAX_AGE_SECS");
        if let Some(value) = previous {
            std::env::set_var("BUZZ_REPLICA_READ_MAX_AGE_MS", value);
        } else {
            std::env::remove_var("BUZZ_REPLICA_READ_MAX_AGE_MS");
        }
        if let Some(value) = previous_old {
            std::env::set_var("BUZZ_REPLICA_HEAD_MAX_AGE_SECS", value);
        }

        assert_eq!(unset, 0, "replica read routing must default off");
        assert_eq!(set, 1000);
        assert_eq!(zero, 0, "explicit 0 is off");
        assert!(
            junk.is_err(),
            "an unparsable budget must fail loudly, not silently disable"
        );
        match old_name {
            Err(ConfigError::InvalidValue(message)) => assert!(
                message.contains("BUZZ_REPLICA_READ_MAX_AGE_MS"),
                "the error must name the replacement env var, got: {message}"
            ),
            other => panic!("old env name must hard-fail startup, got {other:?}"),
        }
    }

    #[test]
    fn replica_fence_probe_interval_defaults_and_rejects_out_of_range() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS");
        let read = |value: Option<&str>| {
            match value {
                Some(value) => std::env::set_var("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS", value),
                None => std::env::remove_var("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS"),
            }
            Config::from_env().map(|config| config.replica_fence_probe_interval_ms)
        };

        let unset = read(None);
        let empty = read(Some(" "));
        let set = read(Some("500"));
        let rejected =
            ["soon", "0", "299", "10001", "-400"].map(|value| (value, read(Some(value))));

        if let Some(value) = previous {
            std::env::set_var("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS", value);
        } else {
            std::env::remove_var("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS");
        }

        assert_eq!(unset.expect("unset"), 0, "unset selects the default");
        assert_eq!(empty.expect("empty"), 0, "empty selects the default");
        assert_eq!(set.expect("set"), 500);
        for (value, result) in rejected {
            match result {
                Err(ConfigError::InvalidValue(message)) => assert!(
                    message.contains("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS"),
                    "{value}: {message}"
                ),
                other => panic!("{value} must fail startup, got {other:?}"),
            }
        }
    }

    #[test]
    fn drain_jitter_defaults_off_and_rejects_junk() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_DRAIN_JITTER_MS");

        std::env::remove_var("BUZZ_DRAIN_JITTER_MS");
        let unset = Config::from_env().expect("config").drain_jitter_ms;

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "20000");
        let set = Config::from_env().expect("config").drain_jitter_ms;

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "60000");
        let capped = Config::from_env().expect("config").drain_jitter_ms;

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "0");
        let zero = Config::from_env().expect("config").drain_jitter_ms;

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "soon");
        let junk = Config::from_env();

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "");
        let empty = Config::from_env()
            .expect("empty is a valid kill switch")
            .drain_jitter_ms;

        std::env::set_var("BUZZ_DRAIN_JITTER_MS", "   ");
        let blank = Config::from_env()
            .expect("whitespace-only is a valid kill switch")
            .drain_jitter_ms;

        if let Some(value) = previous {
            std::env::set_var("BUZZ_DRAIN_JITTER_MS", value);
        } else {
            std::env::remove_var("BUZZ_DRAIN_JITTER_MS");
        }

        assert_eq!(unset, 0, "drain jitter must default off");
        assert_eq!(set, MAX_DRAIN_JITTER_MS);
        assert_eq!(
            capped, MAX_DRAIN_JITTER_MS,
            "oversized jitter leaves close-frame flush headroom"
        );
        assert_eq!(zero, 0, "explicit 0 is off");
        assert!(
            junk.is_err(),
            "an unparsable jitter must fail loudly, not silently disable"
        );
        assert_eq!(
            empty, 0,
            "an empty value is treated as unset — a kill switch, not a crashloop"
        );
        assert_eq!(blank, 0, "a whitespace-only value is treated as unset");
    }

    #[test]
    fn audit_logging_defaults_on_and_accepts_explicit_off() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_AUDIT_ENABLED");
        std::env::remove_var("BUZZ_AUDIT_ENABLED");
        assert!(snapshot_env().get(&settings::AUDIT_ENABLED).unwrap());
        std::env::set_var("BUZZ_AUDIT_ENABLED", "false");
        assert!(!snapshot_env().get(&settings::AUDIT_ENABLED).unwrap());
        if let Some(value) = previous {
            std::env::set_var("BUZZ_AUDIT_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_AUDIT_ENABLED");
        }
    }

    #[test]
    fn mentionable_groups_default_off_and_accept_explicit_on() {
        const NAME: &str = "BUZZ_MENTIONABLE_GROUPS";
        let _guards = env_guards();
        let previous = std::env::var_os(NAME);
        for (value, expected) in [(None, false), (Some("false"), false), (Some("true"), true)] {
            match value {
                Some(value) => std::env::set_var(NAME, value),
                None => std::env::remove_var(NAME),
            }
            assert_eq!(Config::from_env().unwrap().mentionable_groups, expected);
        }
        std::env::set_var(NAME, "sometimes");
        let invalid = Config::from_env();
        match previous {
            Some(value) => std::env::set_var(NAME, value),
            None => std::env::remove_var(NAME),
        }
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message)) if message.contains(NAME)
        ));
    }

    #[test]
    fn group_creation_defaults_on_and_accepts_explicit_off() {
        const NAME: &str = "BUZZ_GROUPS_ENABLED";
        let _guards = env_guards();
        let previous = std::env::var_os(NAME);
        for (value, expected) in [(None, true), (Some("true"), true), (Some("false"), false)] {
            match value {
                Some(value) => std::env::set_var(NAME, value),
                None => std::env::remove_var(NAME),
            }
            assert_eq!(Config::from_env().unwrap().groups_enabled, expected);
        }
        std::env::set_var(NAME, "sometimes");
        let invalid = Config::from_env();
        match previous {
            Some(value) => std::env::set_var(NAME, value),
            None => std::env::remove_var(NAME),
        }
        assert!(matches!(
            invalid,
            Err(ConfigError::InvalidValue(ref message)) if message.contains(NAME)
        ));
    }

    #[test]
    fn workflow_http_webhooks_require_operator_opt_in() {
        const NAME: &str = "BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS";
        let _guards = env_guards();
        let previous = std::env::var_os(NAME);
        for (value, expected) in [(None, false), (Some("false"), false), (Some("true"), true)] {
            match value {
                Some(value) => std::env::set_var(NAME, value),
                None => std::env::remove_var(NAME),
            }
            assert_eq!(
                Config::from_env().unwrap().workflow_allow_http_webhooks,
                expected
            );
        }
        match previous {
            Some(value) => std::env::set_var(NAME, value),
            None => std::env::remove_var(NAME),
        }
    }

    #[test]
    fn workflow_agent_mentions_defaults_to_any_and_rejects_other_values() {
        use buzz_workflow::AgentMentions;
        let mentions =
            |pairs: &[(&str, &str)]| snapshot(pairs).get(&settings::WORKFLOW_AGENT_MENTIONS);
        const NAME: &str = "BUZZ_WORKFLOW_AGENT_MENTIONS";
        assert_eq!(mentions(&[]).unwrap(), AgentMentions::Any);
        assert_eq!(mentions(&[(NAME, "any")]).unwrap(), AgentMentions::Any);
        assert_eq!(mentions(&[(NAME, "owner")]).unwrap(), AgentMentions::Owner);
        for invalid in ["true", "", "OWNER"] {
            assert!(mentions(&[(NAME, invalid)]).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn audit_logging_rejects_invalid_boolean() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_AUDIT_ENABLED");
        std::env::set_var("BUZZ_AUDIT_ENABLED", "sometimes");
        let result = snapshot_env().get(&settings::AUDIT_ENABLED);
        if let Some(value) = previous {
            std::env::set_var("BUZZ_AUDIT_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_AUDIT_ENABLED");
        }
        assert!(matches!(
            result,
            Err(ref message) if message.contains("BUZZ_AUDIT_ENABLED")
        ));
    }

    #[test]
    fn join_policy_age_attestation_rejects_invalid_boolean() {
        let result = snapshot(&[("BUZZ_AGE_ATTESTATION_REQUIRED", "sometimes")])
            .get(&settings::AGE_ATTESTATION_REQUIRED);
        assert!(matches!(
            result,
            Err(ref message) if message.contains("BUZZ_AGE_ATTESTATION_REQUIRED")
        ));
    }

    #[test]
    fn rate_limits_can_be_overridden() {
        let env = std::sync::Arc::new(snapshot(&[
            ("BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN", "1001"),
            ("BUZZ_RATE_LIMIT_GIF_SEARCHES_PER_MIN", "1004"),
            ("BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN", "1002"),
            ("BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC", "1003"),
        ]));
        let settings = crate::settings::registry::Settings::new(
            env,
            std::sync::Arc::new(crate::settings::flags::StaticEvaluator),
        );
        let context = crate::settings::flags::EvaluationContext::for_community(
            buzz_core::CommunityId::from_uuid(uuid::Uuid::nil()),
        );
        assert_eq!(
            settings.get(&settings::HUMAN_MESSAGES_PER_MIN, &context),
            1001
        );
        assert_eq!(
            settings.get(&settings::GIF_SEARCHES_PER_MIN, &context),
            1004
        );
        assert_eq!(
            settings.get(&settings::HUMAN_API_CALLS_PER_MIN, &context),
            1002
        );
        assert_eq!(
            settings.get(&settings::HUMAN_WS_EVENTS_PER_SEC, &context),
            1003
        );
    }

    #[test]
    fn rate_limit_overrides_reject_zero() {
        let result = crate::settings::registry::EnvSnapshot::from_pairs(
            &settings::RELAY_SETTINGS,
            [("BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC", "0")],
        );
        assert!(matches!(
            result,
            Err(ref message) if message.contains("BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC")
        ));
    }

    #[test]
    fn relay_operator_pubkeys_parse_dedupe_and_normalize() {
        let _guards = env_guards();
        std::env::set_var(
            "RELAY_OPERATOR_PUBKEYS",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA,bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb,aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        std::env::set_var(
            "RELAY_OPERATOR_API_ORIGIN",
            "http://buzz.mesh.bb-production.com",
        );
        let config = Config::from_env().expect("config");
        std::env::remove_var("RELAY_OPERATOR_PUBKEYS");
        std::env::remove_var("RELAY_OPERATOR_API_ORIGIN");

        assert_eq!(
            config.relay_operator_pubkeys,
            vec![
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            ]
        );
    }

    #[test]
    fn relay_operator_pubkeys_invalid_entry_is_error() {
        let _guards = env_guards();
        std::env::set_var("RELAY_OPERATOR_PUBKEYS", "not-a-pubkey");
        let result = Config::from_env();
        std::env::remove_var("RELAY_OPERATOR_PUBKEYS");

        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref msg)) if msg.contains("RELAY_OPERATOR_PUBKEYS")
        ));
    }

    #[test]
    fn relay_operator_pubkeys_without_api_origin_boots_and_warns() {
        // Regression: RELAY_OPERATOR_PUBKEYS is the shared allowlist for both
        // community provisioning and the NIP-98 admin console. Configuring the
        // admin console (pubkeys) must NOT force the provisioning origin — boot
        // succeeds; provisioning stays fail-closed at request time.
        let _guards = env_guards();
        std::env::set_var(
            "RELAY_OPERATOR_PUBKEYS",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        std::env::remove_var("RELAY_OPERATOR_API_ORIGIN");
        let result = Config::from_env();
        std::env::remove_var("RELAY_OPERATOR_PUBKEYS");

        let config = result.expect("pubkeys-set/origin-unset must boot, not fail closed");
        assert_eq!(
            config.relay_operator_pubkeys,
            vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()]
        );
        assert!(
            config.relay_operator_api_origin.is_none(),
            "origin stays unset — only the provisioning path requires it, at request time"
        );
    }

    #[test]
    fn relay_operator_api_origin_rejects_paths() {
        let _guards = env_guards();
        std::env::set_var("RELAY_OPERATOR_API_ORIGIN", "https://buzz.example/operator");
        let result = Config::from_env();
        std::env::remove_var("RELAY_OPERATOR_API_ORIGIN");

        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref msg)) if msg.contains("must be an http(s) origin")
        ));
    }

    #[test]
    fn push_is_opt_in_and_gateway_is_required_when_enabled() {
        let _guards = env_guards();
        let previous_enabled = std::env::var_os("BUZZ_PUSH_ENABLED");
        let previous = std::env::var_os("BUZZ_PUSH_GATEWAY_DELIVERY_URL");
        std::env::remove_var("BUZZ_PUSH_ENABLED");
        std::env::remove_var("BUZZ_PUSH_GATEWAY_DELIVERY_URL");
        let config = Config::from_env().expect("default config");
        assert!(!config.push_enabled);
        assert!(config.push_gateway_delivery_url.is_none());

        std::env::set_var("BUZZ_PUSH_ENABLED", "true");
        let result = Config::from_env();
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("must be configured")
        ));

        std::env::set_var(
            "BUZZ_PUSH_GATEWAY_DELIVERY_URL",
            "https://push.example/v1/deliveries",
        );
        let config = Config::from_env().expect("enabled push config");
        assert!(config.push_enabled);
        assert_eq!(
            config
                .push_gateway_delivery_url
                .as_ref()
                .map(url::Url::as_str),
            Some("https://push.example/v1/deliveries")
        );

        std::env::set_var("BUZZ_PUSH_GATEWAY_DELIVERY_URL", "");
        let result = Config::from_env();
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("must not be empty")
        ));

        std::env::set_var("BUZZ_PUSH_ENABLED", "false");
        let config = Config::from_env().expect("disabled push config");
        assert!(config.push_gateway_delivery_url.is_none());

        if let Some(value) = previous_enabled {
            std::env::set_var("BUZZ_PUSH_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_PUSH_ENABLED");
        }
        if let Some(value) = previous {
            std::env::set_var("BUZZ_PUSH_GATEWAY_DELIVERY_URL", value);
        } else {
            std::env::remove_var("BUZZ_PUSH_GATEWAY_DELIVERY_URL");
        }
    }

    #[test]
    fn invalid_push_enabled_value_is_rejected() {
        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_PUSH_ENABLED");
        std::env::set_var("BUZZ_PUSH_ENABLED", "sometimes");
        let result = Config::from_env();
        if let Some(value) = previous {
            std::env::set_var("BUZZ_PUSH_ENABLED", value);
        } else {
            std::env::remove_var("BUZZ_PUSH_ENABLED");
        }
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_PUSH_ENABLED")
        ));
    }

    #[test]
    fn push_gateway_url_is_exact_and_fail_closed() {
        for delivery_url in [
            "https://push.example/v1/deliveries",
            "https://push.example/v1/deliveries/apns",
            "http://push.example:8080/v1/deliveries",
            "http://push.example:8080/v1/deliveries/apns",
            "http://push-gateway/v1/deliveries",
            "http://push-gateway/v1/deliveries/apns",
        ] {
            assert_eq!(
                parse_push_gateway_delivery_url(delivery_url)
                    .unwrap()
                    .as_str(),
                delivery_url
            );
        }
        for invalid in [
            "http://push-gateway:8080/v1/deliveries?token=x",
            "http://user@push-gateway:8080/v1/deliveries",
            "http://push-gateway:8080/v1/deliveries#fragment",
            "https://push.example:8443/v1/deliveries",
            "https://push.example/v1/deliveries/",
            "https://push.example/v1/deliveries?token=x",
            "https://user@push.example/v1/deliveries",
            "https://push.example/v1/deliveries/other",
            "ftp://push.example/v1/deliveries/apns",
            "http://push-gateway:8080/v1/deliveries/apns?token=x",
            "http://user@push-gateway:8080/v1/deliveries/apns",
            "http://push-gateway:8080/v1/deliveries/apns#fragment",
            "https://push.example:8443/v1/deliveries/apns",
            "https://push.example/v1/deliveries/apns/",
            "https://push.example/v1/deliveries/apns?token=x",
            "https://user@push.example/v1/deliveries/apns",
        ] {
            assert!(
                parse_push_gateway_delivery_url(invalid).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn operator_listener_routes_parse_and_normalize() {
        let routes = parse_operator_listener_delivery_urls(
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:https://one.example/mentions;bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:https://two.example/mentions",
        )
        .expect("valid operator-listener routes");
        assert_eq!(routes.len(), 2);
        assert!(
            routes.contains_key("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert!(
            routes.contains_key("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
    }

    #[test]
    fn operator_listener_routes_reject_unsafe_or_duplicate_entries() {
        let key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for raw in [
            format!("{key}:ftp://listener.example/mentions"),
            format!("{key}:http://user:pass@listener:8080/mentions"),
            format!("{key}:http://listener:8080/mentions?token=secret"),
            format!("{key}:http://listener:8080/mentions#fragment"),
            format!("{key}:https://user:pass@listener.example/mentions"),
            format!("{key}:https://listener.example/mentions?token=secret"),
            format!("{key}:https://listener.example/mentions#fragment"),
            format!("{key}:http://listener:8080/mentions;{key}:https://other.example"),
            format!("{key}:https://listener.example/mentions;{key}:https://other.example"),
        ] {
            assert!(
                parse_operator_listener_delivery_urls(&raw).is_err(),
                "unsafe or duplicate route accepted: {raw}"
            );
        }
    }

    #[test]
    fn malformed_operator_listener_config_prevents_startup() {
        let _guards = env_guards();
        let result = config_with_operator_listeners(Some(";"));

        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_OPERATOR_LISTENERS")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_operator_listener_config_prevents_startup() {
        use std::os::unix::ffi::OsStringExt;

        let _guards = env_guards();
        let previous = std::env::var_os("BUZZ_OPERATOR_LISTENERS");
        std::env::set_var(
            "BUZZ_OPERATOR_LISTENERS",
            std::ffi::OsString::from_vec(vec![0xff]),
        );

        let result = Config::from_env();

        match previous {
            Some(value) => std::env::set_var("BUZZ_OPERATOR_LISTENERS", value),
            None => std::env::remove_var("BUZZ_OPERATOR_LISTENERS"),
        }

        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_OPERATOR_LISTENERS must be valid UTF-8")
        ));
    }

    #[test]
    fn valid_and_absent_operator_listener_config_preserve_routes() {
        let _guards = env_guards();
        let key = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for endpoint in [
            "https://listener.example/mentions",
            "http://operator-listener/mentions",
            "http://operator-listener:8080/mentions",
            "http://127.0.0.1:8080/mentions",
            "http://[::1]:8080/mentions",
        ] {
            let raw = format!("{key}:{endpoint}");
            let config = config_with_operator_listeners(Some(&raw)).expect("valid listener config");
            assert_eq!(
                config
                    .operator_listener_delivery_urls
                    .get(key)
                    .map(url::Url::as_str),
                Some(endpoint)
            );
        }

        let config = config_with_operator_listeners(None).expect("absent listener config");
        assert!(config.operator_listener_delivery_urls.is_empty());
    }

    #[test]
    fn invalid_push_gateway_timeout_is_not_silently_defaulted() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_PUSH_GATEWAY_TIMEOUT_MS", "99");
        let result = Config::from_env();
        std::env::remove_var("BUZZ_PUSH_GATEWAY_TIMEOUT_MS");
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_PUSH_GATEWAY_TIMEOUT_MS")
        ));
    }

    #[test]
    fn invalid_push_executor_key_id_is_rejected() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_PUSH_EXECUTOR_KEY_ID", "");
        let result = Config::from_env();
        std::env::remove_var("BUZZ_PUSH_EXECUTOR_KEY_ID");
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref message))
                if message.contains("BUZZ_PUSH_EXECUTOR_KEY_ID")
        ));
    }

    #[test]
    fn huddle_audio_available_can_be_disabled_for_horizontal_scaling() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_HUDDLE_AUDIO_AVAILABLE", "false");
        let config = Config::from_env().expect("config");
        std::env::remove_var("BUZZ_HUDDLE_AUDIO_AVAILABLE");
        assert!(
            !config.huddle_audio_available,
            "BUZZ_HUDDLE_AUDIO_AVAILABLE=false must disable huddle audio (multi-pod deployments)"
        );
    }

    #[test]
    fn user_mentions_index_worker_is_opt_in() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_USER_MENTIONS_INDEX", "on");
        let on = Config::from_env().expect("config");
        std::env::set_var("BUZZ_USER_MENTIONS_INDEX", "maybe");
        let invalid = Config::from_env();
        std::env::remove_var("BUZZ_USER_MENTIONS_INDEX");
        assert!(on.user_mentions_index);
        assert!(matches!(invalid, Err(ConfigError::InvalidValue(_))));
    }

    #[test]
    fn client_ip_header_is_off_when_empty_and_case_insensitive() {
        assert_eq!(parse_client_ip_header("").unwrap(), None);
        assert_eq!(parse_client_ip_header("  ").unwrap(), None);
        assert_eq!(
            parse_client_ip_header(" CF-Connecting-IP ").unwrap(),
            Some(axum::http::HeaderName::from_static("cf-connecting-ip"))
        );
        assert!(parse_client_ip_header("not a header").is_err());
    }

    #[test]
    fn invalid_bind_addr_returns_error() {
        assert!(matches!(
            Config::from_snapshot(&snapshot(&[("BUZZ_BIND_ADDR", "not-an-addr")])),
            Err(ConfigError::InvalidBindAddr(_))
        ));
    }

    #[test]
    fn pairing_relay_url_accepts_websocket_urls_and_rejects_http() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_PAIRING_RELAY_URL", "wss://pairing.buzz.xyz");
        let config = Config::from_env().expect("config");
        assert_eq!(
            config.pairing_relay_url.as_deref(),
            Some("wss://pairing.buzz.xyz")
        );

        std::env::set_var("BUZZ_PAIRING_RELAY_URL", "https://pairing.buzz.xyz");
        let result = Config::from_env();
        std::env::remove_var("BUZZ_PAIRING_RELAY_URL");
        assert!(matches!(
            result,
            Err(ConfigError::InvalidValue(ref msg)) if msg.contains("BUZZ_PAIRING_RELAY_URL")
        ));
    }

    #[test]
    fn webhook_gateway_api_accepts_only_bare_https_origins() {
        let _guards = env_guards();
        for (input, expected) in [
            ("https://gateway.example.org", "https://gateway.example.org"),
            (
                " https://gateway.example.org/ ",
                "https://gateway.example.org",
            ),
            (
                "https://Gateway.Example.org:8443",
                "https://gateway.example.org:8443",
            ),
        ] {
            std::env::set_var("BUZZ_WEBHOOK_GATEWAY_API", input);
            let config = Config::from_env().expect("config");
            assert_eq!(
                config.webhook_gateway_api.as_deref(),
                Some(expected),
                "{input}"
            );
        }
        for input in [
            "http://gateway.example.org",
            "https://gateway.example.org/v1",
            "https://gateway.example.org/?x=1",
            "https://gateway.example.org/#frag",
            "https://user:pw@gateway.example.org",
            "gateway.example.org",
        ] {
            std::env::set_var("BUZZ_WEBHOOK_GATEWAY_API", input);
            let result = Config::from_env();
            assert!(
                matches!(
                    result,
                    Err(ConfigError::InvalidValue(ref msg)) if msg.contains("BUZZ_WEBHOOK_GATEWAY_API")
                ),
                "{input}"
            );
        }
        std::env::set_var("BUZZ_WEBHOOK_GATEWAY_API", " ");
        assert_eq!(
            Config::from_env().expect("config").webhook_gateway_api,
            None
        );
        std::env::remove_var("BUZZ_WEBHOOK_GATEWAY_API");
        assert_eq!(
            Config::from_env().expect("config").webhook_gateway_api,
            None
        );
    }

    #[test]
    fn max_frame_bytes_can_be_configured() {
        let _guards = env_guards();
        std::env::set_var("BUZZ_MAX_FRAME_BYTES", "262144");
        let config = Config::from_env().expect("config");
        std::env::remove_var("BUZZ_MAX_FRAME_BYTES");
        assert_eq!(config.max_frame_bytes, 262_144);
    }

    #[test]
    fn git_repo_path_is_created_if_missing() {
        let _guards = env_guards();
        // Pick a path under temp_dir that definitely doesn't exist yet.
        let base = std::env::temp_dir().join(format!(
            "buzz-test-git-repo-path-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let nested = base.join("nested").join("repos");
        assert!(!nested.exists(), "test precondition: path must not exist");

        std::env::set_var("BUZZ_GIT_REPO_PATH", &nested);
        let result = Config::from_env();
        std::env::remove_var("BUZZ_GIT_REPO_PATH");

        let config = result.expect("config should self-bootstrap missing git_repo_path");
        assert_eq!(config.git_repo_path, nested);
        assert!(
            nested.is_dir(),
            "git_repo_path should exist after config load"
        );

        // Cleanup.
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[cfg(unix)]
    fn git_repo_path_unwritable_returns_error() {
        // Try to create a path under a regular file — must fail.
        // Using /dev/null as the parent guarantees create_dir_all fails on unix.
        let bogus = std::path::PathBuf::from("/dev/null/cannot-create-here");
        let result = ensure_git_repo_path(&bogus);
        assert!(
            matches!(result, Err(ConfigError::InvalidValue(ref msg)) if msg.contains("BUZZ_GIT_REPO_PATH")),
            "expected InvalidValue mentioning BUZZ_GIT_REPO_PATH, got {result:?}"
        );
    }
}

#[cfg(test)]
mod invite_cutoff_tests {
    use super::*;

    #[test]
    fn cutoff_configuration_is_optional_and_strict() {
        assert_eq!(parse_invite_v1_cutoff(None).unwrap(), None);
        assert_eq!(
            parse_invite_v1_cutoff(Some("1970-01-01T00:01:40Z")).unwrap(),
            Some(100)
        );
        for raw in [
            "",
            "tomorrow",
            "100",
            "2026-10-10T00:00:00+01:00",
            "1969-12-31T23:59:59Z",
            "2026-10-10T00:00:00.1Z",
        ] {
            assert!(parse_invite_v1_cutoff(Some(raw)).is_err(), "{raw}");
        }
    }
}
