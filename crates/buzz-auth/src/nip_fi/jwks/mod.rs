//! JWKS discovery, snapshot caching, and the production [`IssuerKeySource`]
//! implementation for federated-assertion verification.
//!
//! ## Design invariants
//!
//! - **Issuer binding is sealed.** [`ProductionJwksSource`] builds each
//!   [`AssertionKeySet`] using the crate-private constructor and stores it
//!   keyed by the exact `iss` it authenticates. A caller cannot relabel one
//!   issuer's JWKS as another's — the cross-issuer bypass is closed at both
//!   the request seam (the verifier re-checks `iss`) and here.
//!
//! - **No stale-key fallback.** On fetch error the source returns the current
//!   snapshot if it is within its hard deadline, or `None`. It never serves
//!   an expired snapshot. [FI-TRACE-JWKS-REMOVE]
//!
//! - **Bounded resource acquisition.** HTTP response streaming stops at
//!   [`MAX_JWKS_RESPONSE_BYTES`] + 1 byte before any allocation for parsing.
//!   Key count is bounded by [`super::config::MAX_JWKS_KEYS`] inside
//!   [`AssertionKeySet::new`].
//!
//! - **Coalesced refresh.** A single in-flight refresh per issuer prevents
//!   thundering-herd. Concurrent callers observe the snapshot just after the
//!   racing refresh commits.
//!
//! - **No secrets or key material in errors or logs.** [`JwksFetchError`]
//!   carries only non-sensitive diagnostic codes.

use super::config::MAX_JWKS_KEYS;
use super::verifier::{AssertionKeySet, IssuerKeySource};
use buzz_core::network::is_not_global_unicast;
use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt as _;
use jsonwebtoken::jwk::JwkSet;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;
use url::Url;

#[cfg(test)]
tokio::task_local! {
    static TEST_DNS_ANSWERS: Vec<std::net::IpAddr>;
}

/// Maximum HTTP response body for a JWKS endpoint. Streaming stops at this
/// limit before any deserialization, preventing OOM from a malicious server.
pub const MAX_JWKS_RESPONSE_BYTES: usize = 512 * 1024; // 512 KiB

/// Hard upper bound on JWKS timing fields. Values above this are rejected at
/// config construction to prevent `u64`→`i64` conversion overflow and Chrono
/// range panics when computing snapshot deadlines.
pub const MAX_JWKS_TIMING_SECONDS: u64 = 365 * 24 * 3600; // 1 year

/// Hard deadline for the complete JWKS fetch: hostname resolution, connect,
/// headers, and body streaming combined. Applied via `tokio::time::timeout`
/// so a stalled resolver cannot keep `fetch_jwks` pending indefinitely.
pub const JWKS_REQUEST_TIMEOUT_SECS: u64 = 10;

/// Validate a public HTTPS JWKS URI: no credentials or fragment, and the host
/// (if a bare IP) is not private/reserved. Hostname targets are resolved and
/// checked at every raw fetch to prevent DNS rebinding — this check catches the
/// most common misconfiguration at construction time.
pub fn validate_jwks_uri(uri: &str) -> Result<(), JwksFetchError> {
    let parsed = Url::parse(uri).map_err(|_| JwksFetchError::InvalidUri)?;
    if parsed.scheme() != "https" {
        return Err(JwksFetchError::InvalidUri);
    }
    // Credentials in the URI are never legitimate for a public JWKS endpoint
    // and would be forwarded to the server, leaking material in logs.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(JwksFetchError::InvalidUri);
    }
    // Fragments are client-side only; their presence indicates a misconfigured URI.
    if parsed.fragment().is_some() {
        return Err(JwksFetchError::InvalidUri);
    }
    // Reject bare private/reserved IP targets at construction time.
    if let Some(url::Host::Ipv4(addr)) = parsed.host() {
        if is_not_global_unicast(&std::net::IpAddr::V4(addr)) {
            return Err(JwksFetchError::InvalidUri);
        }
    }
    if let Some(url::Host::Ipv6(addr)) = parsed.host() {
        if is_not_global_unicast(&std::net::IpAddr::V6(addr)) {
            return Err(JwksFetchError::InvalidUri);
        }
    }
    Ok(())
}

/// The authenticated key-source contract owned by one [`IssuerPolicy`].
///
/// Encodes the deployment-configured fields whose change alters which
/// keys the runtime trusts and how long it trusts them:
///
/// - `jwks_uri` — selects the authenticated key source; a different endpoint
///   may serve different keys even for the same issuer.
/// - `transport` — selects the public HTTPS boundary or the explicitly
///   configured mesh boundary.
/// - `refresh_interval_seconds` — defines bounded refresh behavior; a longer
///   interval allows stale keys to persist longer.
/// - `key_snapshot_hard_deadline_seconds` — defines the source's accepted
///   time rule; the per-snapshot absolute deadline that flows into every
///   sealed [`VerifiedAssertion`][crate::nip_fi::VerifiedAssertion]'s
///   revalidation dependencies derives from this.
///
/// This type is the single source of truth for these fields. `IssuerJwksConfig`
/// is built from it (pairing it with the bare issuer string) rather than
/// independently restating the same values. Having both types carry independent
/// copies of these fields would let them drift silently; startup validation
/// detects any mismatch that a compatibility path temporarily introduces.
///
/// All fields are validated at construction — an invalid value is caught at
/// configuration time, not at first token verification. The mesh constructor
/// is an operator assertion: this process cannot prove that mutual TLS peer
/// authentication and integrity protection are enabled. See the
/// [NIP-FI JWKS snapshot contract](../../../../../docs/nips/NIP-FI.md#jwks-snapshot)
/// for the exact mesh address allow-list and operator requirements.
///
/// ## Why these fields are contract, not mutable state
///
/// Per the settled NIP-FI spec ("Policy identity and snapshots"):
/// `assertion_policy_id` covers "authenticated key/status-source contracts"
/// and "time rules". Key additions/removals (JWKS rotation) and per-snapshot
/// deadlines remain *revalidation dependencies* — they change per-token state
/// without changing the contract. The endpoint, transport, and timing fields
/// define what the contract *is*; JWKS content is what the contract currently
/// *says*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwksSourceContract {
    /// Validated JWKS endpoint URI normalized to its canonical `Url` serialization.
    /// `Url::to_string()` lowercases the scheme and host, removes the scheme's
    /// default port, and resolves dot-segments — so equivalent URI spellings hash
    /// identically. Validated at construction; only stored after parse succeeds.
    jwks_uri: String,
    /// The network trust boundary for this issuer's configured endpoint.
    transport: JwksTransport,
    /// Positive, ≤ [`MAX_JWKS_TIMING_SECONDS`], strictly less than
    /// `key_snapshot_hard_deadline_seconds`.
    refresh_interval_seconds: u64,
    /// Positive, ≤ [`MAX_JWKS_TIMING_SECONDS`], strictly greater than
    /// `refresh_interval_seconds`.
    key_snapshot_hard_deadline_seconds: u64,
}

/// The transport modes accepted by a sealed JWKS source contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JwksTransport {
    /// Public HTTPS with the strict shared public-address SSRF policy.
    PublicHttps,
    /// HTTP selected by explicit mesh mode; transport authentication is an
    /// operator responsibility.
    Mesh,
}

impl JwksSourceContract {
    /// Validate and seal a public HTTPS JWKS source.
    ///
    /// Rejects:
    /// - `jwks_uri` that fails [`validate_jwks_uri`]
    /// - zero `refresh_interval_seconds` or `key_snapshot_hard_deadline_seconds`
    /// - `refresh_interval_seconds >= key_snapshot_hard_deadline_seconds` (the
    ///   hard deadline must be strictly greater so a snapshot is fresh for at
    ///   least one refresh cycle)
    /// - either timing field exceeding [`MAX_JWKS_TIMING_SECONDS`]
    pub fn new(
        jwks_uri: String,
        refresh_interval_seconds: u64,
        key_snapshot_hard_deadline_seconds: u64,
    ) -> Option<Self> {
        Self::new_with_transport(
            jwks_uri,
            refresh_interval_seconds,
            key_snapshot_hard_deadline_seconds,
            JwksTransport::PublicHttps,
        )
    }

    /// Validate and seal a mesh HTTP JWKS source.
    ///
    /// The URI must use HTTP and a DNS hostname rather than an IP literal. It
    /// must have no userinfo (including an empty userinfo marker), query,
    /// fragment, or backslash. Every DNS answer is checked before the first
    /// allowed address is pinned; empty or mixed answers fail closed. See the
    /// [NIP-FI JWKS snapshot contract](../../../../../docs/nips/NIP-FI.md#jwks-snapshot)
    /// for the exact address allow-list and operator requirements.
    ///
    /// Selecting this mode is an operator assertion that the deployment
    /// authenticates and protects the HTTP transport. The relay cannot verify
    /// that assertion. Operators must enforce mutual TLS peer authentication
    /// and integrity protection, authorize the endpoint, and restrict egress;
    /// unauthenticated HTTP permits JWKS key substitution and issuer
    /// impersonation.
    pub fn new_mesh(
        jwks_uri: String,
        refresh_interval_seconds: u64,
        key_snapshot_hard_deadline_seconds: u64,
    ) -> Option<Self> {
        Self::new_with_transport(
            jwks_uri,
            refresh_interval_seconds,
            key_snapshot_hard_deadline_seconds,
            JwksTransport::Mesh,
        )
    }

    fn new_with_transport(
        jwks_uri: String,
        refresh_interval_seconds: u64,
        key_snapshot_hard_deadline_seconds: u64,
        transport: JwksTransport,
    ) -> Option<Self> {
        if refresh_interval_seconds == 0
            || key_snapshot_hard_deadline_seconds == 0
            || key_snapshot_hard_deadline_seconds <= refresh_interval_seconds
            || refresh_interval_seconds > MAX_JWKS_TIMING_SECONDS
            || key_snapshot_hard_deadline_seconds > MAX_JWKS_TIMING_SECONDS
        {
            return None;
        }
        if transport == JwksTransport::Mesh && validate_mesh_jwks_uri(&jwks_uri).is_err() {
            return None;
        }
        // Validate with the selected transport's rule-set, then store the
        // canonical serialization produced by `Url::to_string()`. The `url`
        // crate lowercases scheme and host, removes the default scheme port,
        // and resolves dot-segments — guaranteeing that equivalent URI spellings
        // (e.g. uppercase host, explicit default port, dot segments) produce an
        // identical stored string and therefore an identical `AssertionPolicyId`.
        let canonical_uri = match Url::parse(&jwks_uri) {
            Ok(parsed) => parsed.to_string(),
            Err(_) => return None,
        };
        // Re-validate on the canonical form so normalization cannot introduce
        // a forbidden form before it is sealed into the contract.
        if validate_jwks_uri_for_transport(&canonical_uri, transport).is_err() {
            return None;
        }
        Some(Self {
            jwks_uri: canonical_uri,
            transport,
            refresh_interval_seconds,
            key_snapshot_hard_deadline_seconds,
        })
    }

    /// The validated JWKS endpoint URI.
    pub fn jwks_uri(&self) -> &str {
        &self.jwks_uri
    }

    /// Whether this issuer explicitly selects mesh HTTP transport.
    pub const fn uses_mesh_transport(&self) -> bool {
        matches!(self.transport, JwksTransport::Mesh)
    }

    /// Seconds between successive JWKS refreshes.
    pub const fn refresh_interval_seconds(&self) -> u64 {
        self.refresh_interval_seconds
    }

    /// Hard upper bound (from fetch time) on how long a snapshot may be served.
    pub const fn key_snapshot_hard_deadline_seconds(&self) -> u64 {
        self.key_snapshot_hard_deadline_seconds
    }
}

fn validate_jwks_uri_for_transport(
    uri: &str,
    transport: JwksTransport,
) -> Result<(), JwksFetchError> {
    match transport {
        JwksTransport::PublicHttps => validate_jwks_uri(uri),
        JwksTransport::Mesh => validate_mesh_jwks_uri(uri),
    }
}

fn validate_mesh_jwks_uri(uri: &str) -> Result<(), JwksFetchError> {
    let parsed = Url::parse(uri).map_err(|_| JwksFetchError::InvalidUri)?;
    if parsed.scheme() != "http"
        || uri.trim() != uri
        || uri.chars().any(char::is_control)
        || uri.contains('\\')
        || authority_contains_userinfo(uri)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(JwksFetchError::InvalidUri);
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) if !domain.is_empty() => {
            // The URL parser canonicalizes alternate numeric IPv4 spellings
            // into Host::Ipv4. Keep this parse check as a second guard for any
            // domain representation that is also accepted by IpAddr.
            if domain.parse::<std::net::IpAddr>().is_ok() {
                return Err(JwksFetchError::InvalidUri);
            }
        }
        // Mesh names are DNS names, never IPv4/IPv6 literals.
        _ => return Err(JwksFetchError::InvalidUri),
    }
    Ok(())
}

fn authority_contains_userinfo(uri: &str) -> bool {
    let Some((scheme, after_scheme)) = uri.split_once("://") else {
        return true;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return true;
    }
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    authority.is_empty() || authority.contains('@')
}

/// Resolve `host:port` and enforce the selected transport's address policy.
///
/// Returns the first permitted address for DNS pinning. Blocks on the OS
/// resolver via `spawn_blocking` to avoid blocking the async runtime.
///
/// Uses the `(host, port)` tuple form of `ToSocketAddrs` — not
/// `format!("{host}:{port}")` — so bare IPv6 literal hosts are handled
/// correctly without socket-address ambiguity.
///
/// Every resolved address must satisfy the selected transport's policy; one
/// disallowed answer blocks the entire request, even when other answers pass.
async fn resolve_for_transport(
    host: &str,
    port: u16,
    transport: JwksTransport,
) -> Result<std::net::IpAddr, JwksFetchError> {
    let addrs = resolve_host_addresses(host, port).await?;
    validate_resolved_addresses(&addrs, transport)
}

async fn resolve_host_addresses(
    host: &str,
    port: u16,
) -> Result<Vec<std::net::IpAddr>, JwksFetchError> {
    // Fast path: if the host is already a parsed IP literal, skip the resolver.
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![ip]);
    }

    // Unit tests inject DNS answers through the same resolver path used by the
    // HTTP fetcher, without changing the production resolver or using DNS.
    #[cfg(test)]
    if let Ok(addrs) = TEST_DNS_ANSWERS.try_with(|answers| answers.clone()) {
        return Ok(addrs);
    }

    // Hostname path: use the tuple form to avoid IPv6-bracket ambiguity.
    let host_owned = host.to_owned();
    let addrs: Vec<std::net::IpAddr> = tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        (host_owned.as_str(), port)
            .to_socket_addrs()
            .map(|iter| iter.map(|sa| sa.ip()).collect::<Vec<_>>())
    })
    .await
    .map_err(|_| JwksFetchError::NetworkError)?
    .map_err(|_| JwksFetchError::NetworkError)?;

    Ok(addrs)
}

fn validate_resolved_addresses(
    addrs: &[std::net::IpAddr],
    transport: JwksTransport,
) -> Result<std::net::IpAddr, JwksFetchError> {
    if addrs.is_empty() {
        return Err(JwksFetchError::NetworkError);
    }
    let any_disallowed = match transport {
        JwksTransport::PublicHttps => addrs.iter().any(is_not_global_unicast),
        JwksTransport::Mesh => addrs.iter().any(|ip| !is_mesh_address_allowed(ip)),
    };
    if any_disallowed {
        return Err(JwksFetchError::InvalidUri);
    }
    Ok(addrs[0])
}

fn is_mesh_address_allowed(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(addr) => {
            let bits = u32::from(*addr);
            addr.is_loopback()
                || (bits & 0xff00_0000) == 0x0a00_0000 // 10.0.0.0/8
                || (bits & 0xfff0_0000) == 0xac10_0000 // 172.16.0.0/12
                || (bits & 0xffff_0000) == 0xc0a8_0000 // 192.168.0.0/16
                || (bits & 0xffc0_0000) == 0x6440_0000 // 100.64.0.0/10
                || ((bits & 0xf000_0000) == 0xf000_0000
                    && *addr != std::net::Ipv4Addr::BROADCAST)
        }
        std::net::IpAddr::V6(addr) => {
            addr.is_loopback() || (addr.segments()[0] & 0xfe00) == 0xfc00 // fc00::/7
        }
    }
}

#[derive(Clone)]
struct CachedSnapshot {
    key_set: AssertionKeySet,
    fetched_at: DateTime<Utc>,
    hard_deadline: DateTime<Utc>,
    /// SHA-256 of the raw JWKS bytes. Suppresses generation advances when the
    /// document is unchanged between refreshes. [FI-TRACE-JWKS-ADD/REMOVE]
    content_digest: [u8; 32],
}

/// Per-issuer cache slot. The published snapshot lives outside the refresh
/// mutex so the sync [`IssuerKeySource::key_set`] read path never contends
/// with other readers or an in-flight refresh. Only `get_snapshot` writes
/// `published`, and only while holding `refresh`, so writers stay serialized.
struct IssuerSlot {
    refresh: Mutex<IssuerState>,
    /// Held only for a clone or an assignment — never across an await.
    published: std::sync::RwLock<Option<CachedSnapshot>>,
}

impl IssuerSlot {
    fn new() -> Self {
        Self {
            refresh: Mutex::new(IssuerState::new()),
            published: std::sync::RwLock::new(None),
        }
    }

    fn read_published(&self) -> std::sync::RwLockReadGuard<'_, Option<CachedSnapshot>> {
        self.published.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_published(&self) -> std::sync::RwLockWriteGuard<'_, Option<CachedSnapshot>> {
        self.published.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Clones the published key set iff it is still before its hard deadline.
    fn live_key_set(&self, now: DateTime<Utc>) -> Option<AssertionKeySet> {
        self.read_published()
            .as_ref()
            .filter(|c| now < c.hard_deadline)
            .map(|c| c.key_set.clone())
    }
}

struct IssuerState {
    /// Advances only when `content_digest` changes; never wraps (saturating).
    generation_counter: u64,
    /// Owned permit for in-flight refresh. Held across the complete fetch +
    /// snapshot commit; dropped automatically if the caller future is cancelled.
    /// `try_lock_owned()` succeeds iff no refresh is in progress.
    refresh_permit: Arc<tokio::sync::Mutex<()>>,
}

impl IssuerState {
    fn new() -> Self {
        Self {
            generation_counter: 0,
            refresh_permit: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

/// Per-issuer JWKS endpoint configuration. Pairs the exact `iss` value with
/// the policy-owned [`JwksSourceContract`] that was already validated at
/// [`IssuerPolicy`][super::config::IssuerPolicy] construction.
///
/// `IssuerJwksConfig` is the single combination of issuer string and contract
/// that `ProductionJwksSource` operates on. Because the contract fields are
/// sealed inside [`JwksSourceContract`] and validated there, this type carries
/// no independent copies of those values — startup validation enforces that the
/// contract embedded here matches the one carried by the corresponding policy.
#[derive(Debug, Clone)]
pub struct IssuerJwksConfig {
    /// The exact `iss` value this config authenticates. Must match the
    /// corresponding [`IssuerPolicy`][super::config::IssuerPolicy] exactly.
    pub issuer: String,
    /// The validated key-source contract owned by the matching policy. Carries
    /// the JWKS URI, refresh interval, and hard deadline — validated at
    /// [`JwksSourceContract::new`], not re-validated here.
    pub contract: JwksSourceContract,
}

/// Reason a JWKS fetch or parse operation failed. No key material, issuer
/// URLs, or raw response content appear in these variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum JwksFetchError {
    /// The URI or a resolved address violated the selected transport's safety
    /// rules.
    #[error("JWKS URI failed safety validation")]
    InvalidUri,
    /// Response body exceeded [`MAX_JWKS_RESPONSE_BYTES`].
    #[error("JWKS response exceeded size limit")]
    ResponseTooLarge,
    /// Network failure, TLS error, request timeout, or non-2xx status.
    #[error("JWKS HTTP request failed")]
    NetworkError,
    /// Response body was not parseable as a JWK Set.
    #[error("JWKS response was not parseable")]
    ParseError,
    /// Parsed key set was empty or exceeded [`super::config::MAX_JWKS_KEYS`].
    #[error("JWKS key set bounds violation")]
    KeyCountBoundsViolation,
}

/// Sealed injection seam for JWKS HTTP fetching. Only types inside `buzz_auth`
/// may implement it — external types cannot name the private supertrait.
///
/// Raw `fetch_jwks` implementations MUST:
/// - enforce the public HTTPS URI and public-address rules before any I/O;
/// - resolve hostname targets and reject any address denied by the shared
///   public-address predicate;
/// - deny redirects (3xx responses rejected as `NetworkError`);
/// - disable system proxies;
/// - enforce a finite per-fetch deadline covering resolution, connect, headers,
///   and body streaming — the entire operation must be bounded;
/// - enforce [`MAX_JWKS_RESPONSE_BYTES`] via incremental streaming;
/// - reject non-2xx responses.
pub trait JwksFetcher: super::verifier::sealed::Sealed + Send + Sync + 'static {
    /// Fetch and return the raw JSON body from the given JWKS URI.
    fn fetch_jwks<'a>(
        &'a self,
        uri: &'a str,
    ) -> impl std::future::Future<Output = Result<String, JwksFetchError>> + Send + 'a;

    /// Fetch through the sealed JWKS source contract.
    ///
    /// The default delegates to raw fetch and therefore uses its public HTTPS
    /// policy; it does not infer mesh permission from a URI. The production
    /// HTTP fetcher overrides this method to honor the transport sealed into
    /// the contract. Raw calls always use public HTTPS. An override MUST select
    /// URI and address validation only from that sealed mode, resolve once and
    /// pin one checked address, deny redirects and proxies, bound the complete
    /// fetch with a finite deadline, stream at most
    /// [`MAX_JWKS_RESPONSE_BYTES`], reject non-2xx responses, and never fall
    /// back to another transport or network path. The exact mesh address
    /// allow-list is defined in the
    /// [NIP-FI JWKS snapshot contract](../../../../../docs/nips/NIP-FI.md#jwks-snapshot).
    fn fetch_for_contract<'a>(
        &'a self,
        contract: &'a JwksSourceContract,
    ) -> impl std::future::Future<Output = Result<String, JwksFetchError>> + Send + 'a {
        self.fetch_jwks(contract.jwks_uri())
    }
}

/// Production [`JwksFetcher`] backed by `reqwest`. Each raw or contract-aware
/// fetch builds a dedicated pinned client, with no shared connection state.
///
/// Per-fetch boundary enforcement:
/// - public HTTPS retains its strict address deny-list; explicit mesh HTTP
///   checks addresses against the allow-list in the
///   [NIP-FI JWKS snapshot contract](../../../../../docs/nips/NIP-FI.md#jwks-snapshot);
/// - every DNS answer is validated, then the first permitted address is pinned
///   to prevent DNS rebinding TOCTOU (empty or mixed answers fail closed; the
///   OS resolver is called once per fetch);
/// - the client disables proxies and never follows redirects;
/// - the complete operation (resolution, connect, headers, body streaming) is
///   bounded by [`JWKS_REQUEST_TIMEOUT_SECS`] via `tokio::time::timeout`;
/// - 3xx responses are rejected as `NetworkError` — redirects are never followed;
/// - the body is streamed incrementally and stopped at
///   [`MAX_JWKS_RESPONSE_BYTES`] + 1.
#[derive(Clone, Debug)]
pub struct HttpJwksFetcher;

impl HttpJwksFetcher {
    /// Builds a new fetcher. Security invariants are enforced per-request in
    /// `fetch_jwks` and `fetch_for_contract` — each call constructs a dedicated
    /// pinned client.
    pub fn new() -> Self {
        Self
    }
}

impl Default for HttpJwksFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl super::verifier::sealed::Sealed for HttpJwksFetcher {}

impl JwksFetcher for HttpJwksFetcher {
    async fn fetch_jwks<'a>(&'a self, uri: &'a str) -> Result<String, JwksFetchError> {
        self.fetch_with_transport(uri, JwksTransport::PublicHttps)
            .await
    }

    fn fetch_for_contract<'a>(
        &'a self,
        contract: &'a JwksSourceContract,
    ) -> impl std::future::Future<Output = Result<String, JwksFetchError>> + Send + 'a {
        self.fetch_with_transport(contract.jwks_uri(), contract.transport)
    }
}

impl HttpJwksFetcher {
    async fn fetch_with_transport(
        &self,
        uri: &str,
        transport: JwksTransport,
    ) -> Result<String, JwksFetchError> {
        with_deadline(
            fetch_jwks_inner_with_transport(uri, transport),
            std::time::Duration::from_secs(JWKS_REQUEST_TIMEOUT_SECS),
        )
        .await
    }
}

/// Bound `fut` with a hard `tokio::time::timeout`. Elapsed maps to
/// `NetworkError`. Production passes the complete fetch future. A helper test
/// uses `pending()`; a local HTTP test also exercises this wrapper while the
/// actual request waits for a response.
async fn with_deadline<F>(fut: F, timeout: std::time::Duration) -> Result<String, JwksFetchError>
where
    F: std::future::Future<Output = Result<String, JwksFetchError>>,
{
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| JwksFetchError::NetworkError)?
}

/// Extract the bare host string and port from a validated JWKS URI.
///
/// The host is extracted via the typed `Url::host()` accessor, **not**
/// `host_str()`. `host_str()` returns IPv6 literals with brackets (e.g.
/// `[2606:4700::1]`), which breaks `IpAddr::parse`: brackets are not valid, so
/// the literal fast path in `resolve_host_addresses` would fail and fall
/// through to the DNS path, which may attempt to resolve the bracketed value
/// as a hostname.
///
/// The extracted bare host string is also the correct input form for
/// `reqwest::ClientBuilder::resolve(host, addr)`, whose key must match the
/// URL authority form (bare, without brackets for IPv6). Whether the
/// connector-level pin behaves as expected under mutation is a runtime
/// boundary concern; this function's contract is that it produces the bare
/// form required as input.
///
/// This function is `pub(crate)` so tests can assert the extracted host string
/// directly and confirm the mutation (restoring `host_str()`) turns the
/// equivalence oracle red without making a live network request.
///
/// ## Mutation oracle
/// Restoring `Some(url::Host::Ipv6(addr)) => format!("[{}]", addr)` (the
/// `host_str()` form) causes the IPv6 host extraction test to fail: the
/// returned string carries brackets, `IpAddr::parse` rejects it, and the
/// extracted host no longer matches the bare URL authority form.
pub(crate) fn extract_url_host_and_port(uri: &str) -> Result<(String, u16), JwksFetchError> {
    let parsed = Url::parse(uri).map_err(|_| JwksFetchError::InvalidUri)?;
    let host = match parsed.host() {
        Some(url::Host::Ipv4(addr)) => addr.to_string(),
        // MUST use the typed accessor — `host_str()` returns `[2606:4700::1]`
        // (with brackets) for IPv6 literals, which breaks IpAddr::parse.
        Some(url::Host::Ipv6(addr)) => addr.to_string(),
        Some(url::Host::Domain(d)) => d.to_owned(),
        None => return Err(JwksFetchError::InvalidUri),
    };
    let port = parsed.port_or_known_default().unwrap_or(443);
    Ok((host, port))
}

/// Inner fetch logic. Called only with the mode sealed in a contract, or the
/// strict public mode for raw `fetch_jwks` calls.
async fn fetch_jwks_inner_with_transport(
    uri: &str,
    transport: JwksTransport,
) -> Result<String, JwksFetchError> {
    // Validate again at the I/O boundary. Raw calls always use public HTTPS;
    // only the sealed contract method can select mesh HTTP.
    validate_jwks_uri_for_transport(uri, transport)?;

    let (host, port) = extract_url_host_and_port(uri)?;

    // Resolve and check every IP before sending. Pins DNS to the validated
    // address to prevent rebinding TOCTOU between check and connect.
    let safe_ip = resolve_for_transport(&host, port, transport).await?;

    // Build a per-request client that:
    // - denies redirects (a 3xx to an internal host bypasses the URI check);
    // - has no system proxy (proxy would resolve the original hostname itself);
    // - pins this request to the validated IP.
    let pinned_client = buzz_core::http::client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(&host, std::net::SocketAddr::new(safe_ip, port))
        .build()
        .map_err(|_| JwksFetchError::NetworkError)?;

    let response = pinned_client
        .get(uri)
        .send()
        .await
        .map_err(|_| JwksFetchError::NetworkError)?;

    // Reject non-2xx. A 3xx here means our no-redirect policy was somehow
    // bypassed — treat as a network error.
    if !response.status().is_success() {
        return Err(JwksFetchError::NetworkError);
    }

    // Early-exit on Content-Length before streaming. A lying or absent
    // Content-Length is caught by the incremental counter below.
    if let Some(content_length) = response.content_length() {
        if content_length as usize > MAX_JWKS_RESPONSE_BYTES {
            return Err(JwksFetchError::ResponseTooLarge);
        }
    }

    // Stream incrementally; stop at MAX_JWKS_RESPONSE_BYTES + 1 so we
    // never buffer more than the limit before rejecting.
    let mut body = Vec::with_capacity(MAX_JWKS_RESPONSE_BYTES.min(64 * 1024));
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| JwksFetchError::NetworkError)?;
        if body.len().saturating_add(chunk.len()) > MAX_JWKS_RESPONSE_BYTES {
            return Err(JwksFetchError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }

    String::from_utf8(body).map_err(|_| JwksFetchError::ParseError)
}

fn parse_and_bound_jwks(body: &str) -> Result<JwkSet, JwksFetchError> {
    let key_set: JwkSet = serde_json::from_str(body).map_err(|_| JwksFetchError::ParseError)?;
    if key_set.keys.is_empty() || key_set.keys.len() > MAX_JWKS_KEYS {
        return Err(JwksFetchError::KeyCountBoundsViolation);
    }
    Ok(key_set)
}

/// Multi-issuer JWKS cache that performs bounded periodic refresh and never
/// serves snapshots past their hard deadline.
///
/// Must be constructed at startup after
/// [`super::startup::validate_nip_fi_config`] passes. Shared across async
/// tasks by wrapping the source in an `Arc`.
///
/// ## Security
///
/// - Each issuer's JWKS is stored under its exact `iss` — no relabelling.
/// - Expired snapshots are purged on access; no stale-key fallback.
/// - Errors are logged with a stable code; no key material appears in logs.
pub struct ProductionJwksSource<F = HttpJwksFetcher> {
    configs: HashMap<String, IssuerJwksConfig>,
    states: HashMap<String, IssuerSlot>,
    fetcher: Arc<F>,
    /// Clock used for `hard_deadline` computation and expiry checks. Always
    /// `Arc::new(Utc::now)` in production; tests supply a controlled clock.
    now_fn: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

impl<F: JwksFetcher> ProductionJwksSource<F> {
    /// Returns `None` when `configs` is empty or any two configs share the
    /// same `issuer` (duplicate issuers make trust configuration ambiguous).
    ///
    /// Contract fields (`jwks_uri`, transport, `refresh_interval_seconds`, and
    /// `key_snapshot_hard_deadline_seconds`) are pre-validated inside the
    /// embedded [`JwksSourceContract`] — no re-validation is performed here.
    pub fn new(configs: Vec<IssuerJwksConfig>, fetcher: F) -> Option<Self> {
        if configs.is_empty() {
            return None;
        }
        let mut config_map = HashMap::with_capacity(configs.len());
        let mut state_map = HashMap::with_capacity(configs.len());
        for c in configs {
            if config_map.contains_key(&c.issuer) {
                return None;
            }
            let issuer = c.issuer.clone();
            state_map.insert(issuer.clone(), IssuerSlot::new());
            config_map.insert(issuer, c);
        }
        Some(Self {
            configs: config_map,
            states: state_map,
            fetcher: Arc::new(fetcher),
            now_fn: Arc::new(Utc::now),
        })
    }

    /// **Test/dev-only.** Construct with an injectable clock so tests can advance
    /// `now` past snapshot hard deadlines without wall-clock sleep.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_with_clock(
        configs: Vec<IssuerJwksConfig>,
        fetcher: F,
        now_fn: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    ) -> Option<Self> {
        if configs.is_empty() {
            return None;
        }
        let mut config_map = HashMap::with_capacity(configs.len());
        let mut state_map = HashMap::with_capacity(configs.len());
        for c in configs {
            if config_map.contains_key(&c.issuer) {
                return None;
            }
            let issuer = c.issuer.clone();
            state_map.insert(issuer.clone(), IssuerSlot::new());
            config_map.insert(issuer, c);
        }
        Some(Self {
            configs: config_map,
            states: state_map,
            fetcher: Arc::new(fetcher),
            now_fn,
        })
    }

    /// **Test/dev-only.** Directly seed a pre-built JWKS snapshot for `issuer`
    /// without making an HTTP request.  Used by route integration tests to
    /// construct a warmed `ProductionJwksSource` in a hermetic environment.
    ///
    /// Panics if `issuer` is not registered in the source.
    #[cfg(any(test, feature = "dev"))]
    pub async fn seed_snapshot_for_test(&self, issuer: &str, jwks: jsonwebtoken::jwk::JwkSet) {
        use sha2::{Digest, Sha256};
        let body = serde_json::to_string(&jwks).expect("serialise test JWKS");
        let content_digest: [u8; 32] = Sha256::digest(body.as_bytes()).into();
        let config = self.configs.get(issuer).expect("issuer must be registered");
        let now = (self.now_fn)();
        let deadline_secs = i64::try_from(config.contract.key_snapshot_hard_deadline_seconds())
            .unwrap_or(i64::MAX / 2);
        let hard_deadline = now
            + chrono::Duration::try_seconds(deadline_secs)
                .unwrap_or_else(|| chrono::Duration::seconds(i64::MAX / 2));
        let key_set =
            super::verifier::AssertionKeySet::new(issuer.to_owned(), 1, jwks, hard_deadline)
                .expect("valid test JWKS");
        let snapshot = CachedSnapshot {
            key_set,
            fetched_at: now,
            hard_deadline,
            content_digest,
        };
        let slot = self.states.get(issuer).expect("issuer must be registered");
        slot.refresh.lock().await.generation_counter = 1;
        *slot.write_published() = Some(snapshot);
    }

    async fn fetch_fresh(
        &self,
        issuer: &str,
        prev_digest: Option<[u8; 32]>,
        prev_generation: u64,
    ) -> Option<(CachedSnapshot, u64)> {
        let config = self.configs.get(issuer)?;
        let body = match self.fetcher.fetch_for_contract(&config.contract).await {
            Ok(b) => b,
            Err(err) => {
                warn!(error = %err, "nip-fi jwks fetch failed; will use cached snapshot if live");
                return None;
            }
        };

        let jwks = match parse_and_bound_jwks(&body) {
            Ok(k) => k,
            Err(err) => {
                warn!(error = %err, "nip-fi jwks parse failed; will use cached snapshot if live");
                return None;
            }
        };

        let content_digest: [u8; 32] = Sha256::digest(body.as_bytes()).into();

        // Advance only when the document changed so key-rotation events are
        // visible [FI-TRACE-JWKS-ADD/REMOVE] while identical refetches are
        // stable. Saturating add prevents wrap on the (unreachable) u64 ceiling.
        let generation = if Some(content_digest) == prev_digest {
            prev_generation
        } else {
            prev_generation.saturating_add(1).max(1)
        };

        let now = (self.now_fn)();
        // MAX_JWKS_TIMING_SECONDS ≤ ~31.5M < i64::MAX, so this conversion is
        // always safe for values that passed the bounds check in JwksSourceContract::new().
        let deadline_secs = i64::try_from(config.contract.key_snapshot_hard_deadline_seconds())
            .unwrap_or(i64::MAX / 2);
        let hard_deadline = now
            + Duration::try_seconds(deadline_secs)
                .unwrap_or_else(|| Duration::seconds(i64::MAX / 2));

        let key_set = AssertionKeySet::new(issuer.to_owned(), generation, jwks, hard_deadline)?;

        Some((
            CachedSnapshot {
                key_set,
                fetched_at: now,
                hard_deadline,
                content_digest,
            },
            generation,
        ))
    }

    /// Returns the cached snapshot for `issuer`, refreshing inline if stale.
    /// Returns `None` when no live snapshot is available and the fetch fails.
    ///
    /// Coalesces concurrent callers: a second call while a refresh is in
    /// flight returns the current snapshot immediately rather than starting a
    /// second fetch. The refresh permit is an RAII guard — if this future is
    /// cancelled while DNS, HTTP, or streaming is pending, the guard drops and
    /// the permit is released, so the next caller can start a new fetch.
    pub async fn get_snapshot(&self, issuer: &str) -> Option<AssertionKeySet> {
        let slot = self.states.get(issuer)?;
        let config = self.configs.get(issuer)?;
        let state = slot.refresh.lock().await;

        let now = (self.now_fn)();
        let (needs_refresh, prev_digest) = {
            let mut published = slot.write_published();
            if published.as_ref().is_some_and(|c| now >= c.hard_deadline) {
                *published = None;
            }
            match published.as_ref() {
                None => (true, None),
                Some(cached) => {
                    let age_secs = (now - cached.fetched_at).num_seconds().max(0) as u64;
                    (
                        age_secs >= config.contract.refresh_interval_seconds(),
                        Some(cached.content_digest),
                    )
                }
            }
        };

        if !needs_refresh {
            return slot.live_key_set(now);
        }

        // Try to acquire the per-issuer refresh permit. Failure means another
        // caller is already fetching; return the current snapshot rather than
        // starting a second fetch.
        let permit = match Arc::clone(&state.refresh_permit).try_lock_owned() {
            Ok(g) => g,
            Err(_) => return slot.live_key_set(now),
        };

        let prev_generation = state.generation_counter;
        drop(state);

        let fresh = self.fetch_fresh(issuer, prev_digest, prev_generation).await;

        // Re-acquire state to commit and release the permit atomically.
        let mut state = slot.refresh.lock().await;
        if let Some((cached, new_generation)) = fresh {
            state.generation_counter = new_generation;
            *slot.write_published() = Some(cached);
        }
        // Drop the permit only after the snapshot commit is visible.
        drop(permit);
        slot.live_key_set((self.now_fn)())
    }
}

impl<F: JwksFetcher> super::verifier::sealed::Sealed for ProductionJwksSource<F> {}

impl<F: JwksFetcher> IssuerKeySource for ProductionJwksSource<F> {
    /// Called per-request by the verifier after the cache has been warmed via
    /// [`get_snapshot`][Self::get_snapshot].
    ///
    /// Reads the published snapshot without touching the refresh mutex, so
    /// concurrent readers and an in-flight refresh never make it fail. Fails
    /// closed (returns `None`) only when no snapshot is live. [FI-INV-14]
    fn key_set(&self, issuer: &str) -> Option<AssertionKeySet> {
        self.states.get(issuer)?.live_key_set((self.now_fn)())
    }
}

impl<F> std::fmt::Debug for ProductionJwksSource<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No issuer URIs or key material in debug output.
        write!(
            f,
            "ProductionJwksSource([REDACTED; {} issuers])",
            self.configs.len()
        )
    }
}

/// A toggle-controlled [`JwksFetcher`] for use in downstream-crate integration
/// tests. Returns a minimal but valid JWKS document when the toggle is `true`,
/// and `NetworkError` when `false`.
///
/// This is the only path by which a crate outside `buzz-auth` can build a
/// `ProductionJwksSource` with a controllable fetch outcome — `sealed::Sealed`
/// is crate-private, so downstream crates cannot implement `JwksFetcher`
/// directly. Because the returned JWKS is real (not a synthetic shortcut), the
/// full `ProductionJwksSource` code path — parse, bound, cache, hard-deadline —
/// exercises itself normally, and the resulting `AssertionKeySet` is valid for
/// verifier lookups.
///
/// Only available with the `test-utils` feature enabled.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone, Debug)]
pub struct ToggleJwksFetcher {
    /// When `true` the fetcher returns a minimal valid JWKS body; when `false`
    /// it returns `JwksFetchError::NetworkError`.
    pub available: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Fired (via `notify_one`) after every fetch attempt completes, whether
    /// successful or not. Tests can await this to deterministically observe
    /// that the fetch loop executed a given attempt before proceeding.
    pub fetch_done: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(any(test, feature = "test-utils"))]
impl ToggleJwksFetcher {
    /// Construct a new `ToggleJwksFetcher`. Pass `initial` as the starting
    /// availability state; `available` and `fetch_done` are externally
    /// observable and can be driven from the test after construction.
    pub fn new(initial: bool) -> Self {
        Self {
            available: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(initial)),
            fetch_done: std::sync::Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl super::verifier::sealed::Sealed for ToggleJwksFetcher {}

#[cfg(any(test, feature = "test-utils"))]
impl JwksFetcher for ToggleJwksFetcher {
    fn fetch_jwks<'a>(
        &'a self,
        _uri: &'a str,
    ) -> impl std::future::Future<Output = Result<String, JwksFetchError>> + Send + 'a {
        // A minimal P-256 JWK.  The coordinates are the same values used in
        // buzz-auth's own test suite (tests.rs `minimal_jwks_json`).
        const TOGGLE_JWKS: &str = concat!(
            r#"{"keys":[{"kty":"EC","crv":"P-256","#,
            r#""x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU","#,
            r#""y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0","#,
            r#""use":"sig","alg":"ES256","kid":"toggle-kid"}]}"#
        );
        let available = self.available.load(std::sync::atomic::Ordering::SeqCst);
        let fetch_done = std::sync::Arc::clone(&self.fetch_done);
        async move {
            let result = if available {
                Ok(TOGGLE_JWKS.to_string())
            } else {
                Err(JwksFetchError::NetworkError)
            };
            fetch_done.notify_one();
            result
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mesh_tests;

/// A scripted JWKS fetcher for integration tests outside this crate.
///
/// Returns pre-queued responses in FIFO order.  When the queue is
/// exhausted every subsequent call returns `NetworkError`.  The queued
/// values are immediate `Result<String, JwksFetchError>` — latency cannot
/// be added inside the fetcher itself.  To simulate nonzero fetch latency,
/// add a `tokio::time::sleep` in the outer callback that wraps the fetcher
/// call (see `composition_nonzero_latency_and_not_due_cache_hit`).
///
/// Sealed for `JwksFetcher` so callers never need to name the sealed trait.
#[cfg(any(test, feature = "test-utils"))]
pub struct ScriptedJwksFetcher {
    /// Remaining responses, front = next to return.  Thread-safe.
    pub responses: std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<Result<String, JwksFetchError>>>,
    >,
    /// Incremented on each call regardless of outcome.  Thread-safe.
    pub call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(any(test, feature = "test-utils"))]
impl ScriptedJwksFetcher {
    /// Create a new `ScriptedJwksFetcher` with the given queued responses (FIFO).
    pub fn new(responses: impl IntoIterator<Item = Result<String, JwksFetchError>>) -> Self {
        Self {
            responses: std::sync::Arc::new(std::sync::Mutex::new(responses.into_iter().collect())),
            call_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl super::verifier::sealed::Sealed for ScriptedJwksFetcher {}

#[cfg(any(test, feature = "test-utils"))]
impl JwksFetcher for ScriptedJwksFetcher {
    fn fetch_jwks<'a>(
        &'a self,
        _uri: &'a str,
    ) -> impl std::future::Future<Output = Result<String, JwksFetchError>> + Send + 'a {
        self.call_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(JwksFetchError::NetworkError));
        async move { result }
    }
}
