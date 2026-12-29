//! Process configuration, read from `BUZZ_WEBHOOK_*` environment variables.
use crate::store::Provider;
use axum::http::uri::Authority;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use nostr::{Keys, PublicKey};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    num::NonZeroU16,
};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("missing required environment variable {0}")]
    Missing(&'static str),
    #[error("invalid value for environment variable {0}")]
    Invalid(&'static str),
}

/// One symmetric key used to seal provider secrets at rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConfig {
    pub id: String,
    pub key: Vec<u8>,
}

/// Agents no individual owns that listed admins may register as integration sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedSources {
    pub agents: HashSet<PublicKey>,
    pub admins: HashSet<PublicKey>,
}

/// Dedicated deletion job identity and the HTTPS origin it signs.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeletionAuthority {
    /// Canonical HTTPS origin of the private listener.
    pub origin: String,
    /// Only this job key may purge a community.
    pub pubkey: PublicKey,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Enable the private deletion route only when explicitly configured.
    pub deletion_authority: Option<DeletionAuthority>,
    /// Public listener for deliveries and owner requests.
    pub listen_addr: SocketAddr,
    /// Private listener for health probes and metrics.
    pub private_addr: SocketAddr,
    pub database_url: String,
    /// Nostr key the gateway signs webhook-call events with.
    pub signing_keys: Option<Keys>,
    /// Enable the local channel-name routing pilot.
    pub channel_names_integration: Option<(uuid::Uuid, PublicKey)>,
    /// Operator-configured directory of the remote custody HTTP API.
    pub signer_url: Option<nostr::Url>,
    /// Request a fresh NIP-FI assertion for each remote-signer WebSocket session.
    pub signer_assertions: bool,
    /// Optional private TCP address for custody-backed relay WebSockets.
    pub relay_ws_connect_addr: Option<Authority>,
    /// Keys that seal provider secrets at rest; the first entry seals new secrets.
    pub secret_keyring: Vec<KeyConfig>,
    /// `https` in production; `http` only for local development.
    pub relay_scheme: RelayScheme,
    /// Optional scheme for relay authentication, independent of transport.
    pub relay_auth_scheme: Option<RelayScheme>,
    /// External management HTTPS origins mapped to trusted community relay hosts.
    pub management_origins: HashMap<String, String>,
    /// Shared source agents and their admins, keyed by community relay host.
    pub shared_sources: HashMap<String, SharedSources>,
    /// Scheme of the URL providers deliver to, reported as `delivery_url`.
    pub public_scheme: RelayScheme,
    /// Optional hostname for every integration's public delivery URL.
    pub public_host: Option<String>,
    /// Provider-specific intake hostnames, keyed by provider wire name.
    pub provider_hosts: HashMap<String, String>,
    pub max_body_bytes: usize,
    /// Maximum concurrent public intake requests per process.
    pub intake_concurrency: usize,
    /// Whole-request intake deadline in milliseconds.
    pub intake_timeout_ms: u64,
    /// Accepted skew between a provider's signed timestamp and gateway time.
    pub timestamp_tolerance_seconds: i64,
    pub forward_concurrency: usize,
    /// Queued deliveries older than this fail instead of retrying.
    pub retry_max_age_seconds: i64,
    /// Terminal deliveries and applied operations are reaped after this many days.
    pub retention_days: i64,
    pub rate_limit_per_minute: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayScheme {
    Https,
    Http,
    /// Plain HTTP on a non-default port for local development.
    HttpOnPort(NonZeroU16),
}

impl RelayScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            RelayScheme::Https => "https",
            RelayScheme::Http | RelayScheme::HttpOnPort(_) => "http",
        }
    }

    /// The relay's HTTP or WebSocket origin for a bare community hostname.
    pub(crate) fn origin(self, host: &str, websocket: bool) -> String {
        let protocol = match (websocket, self) {
            (true, Self::Https) => "wss",
            (true, _) => "ws",
            (false, _) => self.as_str(),
        };
        match self {
            Self::HttpOnPort(port) => format!("{protocol}://{host}:{port}"),
            _ => format!("{protocol}://{host}"),
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_map(&std::env::vars().collect())
    }

    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let listen_addr = env
            .get("BUZZ_WEBHOOK_LISTEN_ADDR")
            .map(String::as_str)
            .unwrap_or("0.0.0.0:8080")
            .parse()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_LISTEN_ADDR"))?;
        let private_addr = env
            .get("BUZZ_WEBHOOK_PRIVATE_ADDR")
            .map(String::as_str)
            .unwrap_or("0.0.0.0:8081")
            .parse()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_PRIVATE_ADDR"))?;
        let signer_url = env
            .get("BUZZ_WEBHOOK_SIGNER_URL")
            .map(|value| {
                let invalid = ConfigError::Invalid("BUZZ_WEBHOOK_SIGNER_URL");
                let mut url = nostr::Url::parse(value).map_err(|_| invalid)?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err(ConfigError::Invalid("BUZZ_WEBHOOK_SIGNER_URL"));
                }
                if !url.path().ends_with('/') {
                    url.set_path(&format!("{}/", url.path()));
                }
                Ok(url)
            })
            .transpose()?;
        let signing_keys = env
            .get("BUZZ_WEBHOOK_SIGNING_KEY")
            .map(|value| Keys::parse(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_SIGNING_KEY"))?;
        if signing_keys.is_none() && signer_url.is_none() {
            return Err(ConfigError::Missing("BUZZ_WEBHOOK_SIGNING_KEY"));
        }
        let signer_assertions = match env
            .get("BUZZ_WEBHOOK_SIGNER_ASSERTIONS")
            .map(String::as_str)
        {
            None | Some("true") => true,
            Some("false") => false,
            _ => return Err(ConfigError::Invalid("BUZZ_WEBHOOK_SIGNER_ASSERTIONS")),
        };
        let relay_ws_connect_addr = env
            .get("BUZZ_WEBHOOK_RELAY_WS_CONNECT_ADDR")
            .map(|value| {
                let invalid = || ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_WS_CONNECT_ADDR");
                let addr = value.parse::<Authority>().map_err(|_| invalid())?;
                if addr.port_u16().unwrap_or(0) == 0
                    || addr.host().is_empty()
                    || value.contains('@')
                    || signer_url.is_none()
                {
                    return Err(invalid());
                }
                Ok(addr)
            })
            .transpose()?;
        let secret_keyring = parse_keyring(
            req(env, "BUZZ_WEBHOOK_SECRET_KEYRING")?,
            "BUZZ_WEBHOOK_SECRET_KEYRING",
        )?;
        let relay_scheme = scheme(env, "BUZZ_WEBHOOK_RELAY_SCHEME")?;
        let relay_scheme = match (relay_scheme, env.get("BUZZ_WEBHOOK_RELAY_PORT")) {
            (RelayScheme::Http, Some(port)) => RelayScheme::HttpOnPort(
                port.parse()
                    .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_PORT"))?,
            ),
            (_, Some(_)) => return Err(ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_PORT")),
            (_, None) => relay_scheme,
        };
        let relay_auth_scheme = env
            .get("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME")
            .map(|_| scheme(env, "BUZZ_WEBHOOK_RELAY_AUTH_SCHEME"))
            .transpose()?;
        if matches!(
            (relay_scheme, relay_auth_scheme),
            (RelayScheme::Https, Some(RelayScheme::Http))
                | (RelayScheme::HttpOnPort(_), Some(RelayScheme::Https))
        ) {
            return Err(ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME"));
        }
        let relay_auth_scheme =
            relay_auth_scheme.filter(|auth| auth.as_str() != relay_scheme.as_str());
        let public_scheme = scheme(env, "BUZZ_WEBHOOK_PUBLIC_SCHEME")?;
        let public_host = match env.get("BUZZ_WEBHOOK_PUBLIC_HOST") {
            Some(host) if valid_community_host(host) => Some(host.clone()),
            Some(_) => return Err(ConfigError::Invalid("BUZZ_WEBHOOK_PUBLIC_HOST")),
            None => None,
        };
        let provider_hosts: HashMap<String, String> = env
            .get("BUZZ_WEBHOOK_PROVIDER_HOSTS")
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_PROVIDER_HOSTS"))?
            .unwrap_or_default();
        for (provider, host) in &provider_hosts {
            if Provider::parse(provider).is_none() || !valid_community_host(host) {
                return Err(ConfigError::Invalid("BUZZ_WEBHOOK_PROVIDER_HOSTS"));
            }
        }
        let deletion_authority: Option<DeletionAuthority> = env
            .get("BUZZ_WEBHOOK_DELETION_AUTHORITY")
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_DELETION_AUTHORITY"))?;
        if deletion_authority
            .as_ref()
            .is_some_and(|a| !valid_origin(&a.origin))
        {
            return Err(ConfigError::Invalid("BUZZ_WEBHOOK_DELETION_AUTHORITY"));
        }
        let management_origins: HashMap<String, String> = env
            .get("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS")
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS"))?
            .unwrap_or_default();
        for (origin, host) in &management_origins {
            if !valid_origin(origin) || !valid_community_host(host) {
                return Err(ConfigError::Invalid("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS"));
            }
        }
        let intake_timeout_ms =
            bounded_positive(env, "BUZZ_WEBHOOK_INTAKE_TIMEOUT_MS", 10_000, 120_000)? as u64;
        if intake_timeout_ms < 1_000 {
            return Err(ConfigError::Invalid("BUZZ_WEBHOOK_INTAKE_TIMEOUT_MS"));
        }
        let shared_sources: HashMap<String, SharedSources> = env
            .get("BUZZ_WEBHOOK_SHARED_SOURCES")
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_SHARED_SOURCES"))?
            .unwrap_or_default();
        // An agent binds to one registration, so it can be shared in only one community.
        let mut agents = HashSet::new();
        if shared_sources.iter().any(|(host, shared)| {
            !management_origins.values().any(|managed| managed == host)
                || shared.agents.is_empty()
                || shared.admins.is_empty()
                || !shared.agents.iter().all(|agent| agents.insert(*agent))
        }) {
            return Err(ConfigError::Invalid("BUZZ_WEBHOOK_SHARED_SOURCES"));
        }
        Ok(Self {
            deletion_authority,
            management_origins,
            shared_sources,
            listen_addr,
            private_addr,
            database_url: req(env, "DATABASE_URL")?.to_owned(),
            signing_keys,
            channel_names_integration: match (
                env.get("BUZZ_WEBHOOK_CHANNEL_NAMES_INTEGRATION"),
                env.get("BUZZ_WEBHOOK_CHANNEL_NAMES_RELAY_PUBKEY"),
            ) {
                (None, None) => None,
                (Some(id), Some(key)) => Some((
                    id.parse().map_err(|_| {
                        ConfigError::Invalid("BUZZ_WEBHOOK_CHANNEL_NAMES_INTEGRATION")
                    })?,
                    PublicKey::parse(key).map_err(|_| {
                        ConfigError::Invalid("BUZZ_WEBHOOK_CHANNEL_NAMES_RELAY_PUBKEY")
                    })?,
                )),
                _ => {
                    return Err(ConfigError::Invalid(
                        "BUZZ_WEBHOOK_CHANNEL_NAMES_RELAY_PUBKEY",
                    ))
                }
            },
            signer_url,
            signer_assertions,
            relay_ws_connect_addr,
            secret_keyring,
            relay_scheme,
            relay_auth_scheme,
            public_scheme,
            public_host,
            provider_hosts,
            max_body_bytes: bounded_positive(env, "BUZZ_WEBHOOK_MAX_BODY_BYTES", 1 << 20, 16 << 20)?
                as usize,
            intake_concurrency: bounded_positive(env, "BUZZ_WEBHOOK_INTAKE_CONCURRENCY", 32, 1024)?
                as usize,
            intake_timeout_ms,
            timestamp_tolerance_seconds: bounded_positive(
                env,
                "BUZZ_WEBHOOK_TIMESTAMP_TOLERANCE_SECS",
                300,
                3_600,
            )?,
            forward_concurrency: bounded_positive(
                env,
                "BUZZ_WEBHOOK_FORWARD_CONCURRENCY",
                16,
                1_024,
            )? as usize,
            retry_max_age_seconds: bounded_positive(
                env,
                "BUZZ_WEBHOOK_RETRY_MAX_AGE_SECS",
                86_400,
                7 * 86_400,
            )?,
            retention_days: bounded_positive(env, "BUZZ_WEBHOOK_RETENTION_DAYS", 14, 365)?,
            rate_limit_per_minute: bounded_positive(
                env,
                "BUZZ_WEBHOOK_RATE_LIMIT_PER_MIN",
                600,
                1_000_000,
            )? as u32,
        })
    }
}

fn valid_origin(origin: &str) -> bool {
    nostr::Url::parse(origin)
        .is_ok_and(|url| url.scheme() == "https" && url.origin().ascii_serialization() == origin)
}

const MAX_COMMUNITY_HOST_BYTES: usize = 253;

pub(crate) fn valid_community_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_COMMUNITY_HOST_BYTES
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
        && !host.starts_with(['.', '-'])
        && !host.ends_with(['.', '-'])
        && !host.contains("..")
}

fn req<'a>(env: &'a HashMap<String, String>, key: &'static str) -> Result<&'a str, ConfigError> {
    env.get(key)
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
        .ok_or(ConfigError::Missing(key))
}

fn bounded_positive(
    env: &HashMap<String, String>,
    key: &'static str,
    default: i64,
    max: i64,
) -> Result<i64, ConfigError> {
    let Some(raw) = env.get(key) else {
        return Ok(default);
    };
    let value: i64 = raw.trim().parse().map_err(|_| ConfigError::Invalid(key))?;
    if value < 1 || value > max {
        return Err(ConfigError::Invalid(key));
    }
    Ok(value)
}

/// Parse `id:base64-32-bytes,id2:base64-32-bytes`. Ids must be unique.
pub fn parse_keyring(raw: &str, key: &'static str) -> Result<Vec<KeyConfig>, ConfigError> {
    let mut keys = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let (id, encoded) = entry.split_once(':').ok_or(ConfigError::Invalid(key))?;
        let id = id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || keys.iter().any(|k: &KeyConfig| k.id == id)
        {
            return Err(ConfigError::Invalid(key));
        }
        let decoded = STANDARD
            .decode(encoded.trim())
            .map_err(|_| ConfigError::Invalid(key))?;
        if decoded.len() != 32 {
            return Err(ConfigError::Invalid(key));
        }
        keys.push(KeyConfig {
            id: id.to_owned(),
            key: decoded,
        });
    }
    if keys.is_empty() {
        return Err(ConfigError::Invalid(key));
    }
    Ok(keys)
}

fn scheme(env: &HashMap<String, String>, name: &'static str) -> Result<RelayScheme, ConfigError> {
    match env.get(name).map(String::as_str).unwrap_or("https") {
        "https" => Ok(RelayScheme::Https),
        "http" => Ok(RelayScheme::Http),
        _ => Err(ConfigError::Invalid(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::ToBech32;

    const SIGNING_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000001";

    fn base() -> HashMap<String, String> {
        let key = STANDARD.encode([7u8; 32]);
        HashMap::from([
            (
                "DATABASE_URL".to_owned(),
                "postgres://localhost/ingress".to_owned(),
            ),
            (
                "BUZZ_WEBHOOK_SIGNING_KEY".to_owned(),
                SIGNING_KEY.to_owned(),
            ),
            (
                "BUZZ_WEBHOOK_SECRET_KEYRING".to_owned(),
                format!("k1:{key}"),
            ),
        ])
    }

    #[test]
    fn channel_name_pilot_requires_both_integration_and_relay_identity() {
        let mut env = base();
        let integration = uuid::Uuid::new_v4();
        let key = nostr::Keys::generate().public_key();
        env.insert(
            "BUZZ_WEBHOOK_CHANNEL_NAMES_INTEGRATION".into(),
            integration.to_string(),
        );
        assert!(Config::from_map(&env).is_err());
        env.insert(
            "BUZZ_WEBHOOK_CHANNEL_NAMES_RELAY_PUBKEY".into(),
            key.to_hex(),
        );
        assert_eq!(
            Config::from_map(&env).unwrap().channel_names_integration,
            Some((integration, key))
        );
        env.remove("BUZZ_WEBHOOK_CHANNEL_NAMES_INTEGRATION");
        assert!(Config::from_map(&env).is_err());
    }

    #[test]
    fn defaults_apply_when_optional_variables_are_absent() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!(c.listen_addr.port(), 8080);
        assert_eq!(c.private_addr.to_string(), "0.0.0.0:8081");
        assert_eq!(c.relay_scheme, RelayScheme::Https);
        assert!(c.relay_ws_connect_addr.is_none());
        assert_eq!(c.public_scheme, RelayScheme::Https);
        assert_eq!(c.public_host, None);
        assert!(c.provider_hosts.is_empty());
        assert_eq!(c.max_body_bytes, 1 << 20);
        assert_eq!(c.intake_concurrency, 32);
        assert_eq!(c.intake_timeout_ms, 10_000);
        assert_eq!(c.timestamp_tolerance_seconds, 300);
        assert_eq!(c.forward_concurrency, 16);
        assert_eq!(c.retry_max_age_seconds, 86_400);
        assert_eq!(c.retention_days, 14);
        assert_eq!(c.rate_limit_per_minute, 600);
        assert_eq!(c.secret_keyring.len(), 1);
        assert!(c.shared_sources.is_empty());
        assert!(c.deletion_authority.is_none());
    }

    #[test]
    fn deletion_requires_a_canonical_https_origin_and_job_key() {
        let key = "BUZZ_WEBHOOK_DELETION_AUTHORITY";
        let mut env = base();
        let job = Keys::generate().public_key();
        let config = |origin: &str| serde_json::json!({"origin":origin, "pubkey":job}).to_string();
        for value in [
            config("http://jobs.example.org"),
            config("https://jobs.example.org/path"),
            "{}".into(),
        ] {
            env.insert(key.into(), value);
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Invalid(key)
            );
        }
        env.insert(key.into(), config("https://jobs.example.org"));
        assert_eq!(
            Config::from_map(&env)
                .unwrap()
                .deletion_authority
                .unwrap()
                .pubkey,
            job
        );
    }

    #[test]
    fn shared_sources_name_managed_communities_with_agents_and_admins() {
        let key = "BUZZ_WEBHOOK_SHARED_SOURCES";
        let agent = Keys::generate().public_key();
        let admin = Keys::generate().public_key();
        let mut env = base();
        env.insert(
            "BUZZ_WEBHOOK_MANAGEMENT_ORIGINS".into(),
            serde_json::json!({"https://gateway.example.org": "acme.example.org"}).to_string(),
        );
        env.insert(
            key.into(),
            serde_json::json!({"acme.example.org": {"agents": [agent], "admins": [admin.to_bech32().unwrap()]}})
                .to_string(),
        );
        let shared = Config::from_map(&env).unwrap().shared_sources;
        assert_eq!(
            shared["acme.example.org"],
            SharedSources {
                agents: HashSet::from([agent]),
                admins: HashSet::from([admin]),
            }
        );
        env.insert(
            "BUZZ_WEBHOOK_MANAGEMENT_ORIGINS".into(),
            serde_json::json!({
                "https://gateway.example.org": "acme.example.org",
                "https://beta.example.org": "beta.example.org",
            })
            .to_string(),
        );
        for bad in [
            serde_json::json!({"other.example.org": {"agents": [agent], "admins": [admin]}}),
            serde_json::json!({
                "acme.example.org": {"agents": [agent], "admins": [admin]},
                "beta.example.org": {"agents": [agent], "admins": [admin]},
            }),
            serde_json::json!({"acme.example.org": {"agents": [], "admins": [admin]}}),
            serde_json::json!({"acme.example.org": {"agents": [agent]}}),
            serde_json::json!({"acme.example.org": {"agents": ["not-a-key"], "admins": [admin]}}),
            serde_json::json!({"acme.example.org": {"agents": [agent], "admins": [admin], "owners": []}}),
        ] {
            env.insert(key.into(), bad.to_string());
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Invalid(key),
                "{bad}"
            );
        }
    }

    #[test]
    fn relay_auth_scheme_defaults_and_validates() {
        let mut env = base();
        env.insert("BUZZ_WEBHOOK_RELAY_SCHEME".into(), "http".into());
        assert_eq!(Config::from_map(&env).unwrap().relay_auth_scheme, None);
        env.insert("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME".into(), "https".into());
        assert_eq!(
            Config::from_map(&env).unwrap().relay_auth_scheme,
            Some(RelayScheme::Https)
        );
        env.insert("BUZZ_WEBHOOK_RELAY_PORT".into(), "8088".into());
        assert_eq!(
            Config::from_map(&env).unwrap_err(),
            ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME")
        );
        env.remove("BUZZ_WEBHOOK_RELAY_PORT");
        env.insert("BUZZ_WEBHOOK_RELAY_SCHEME".into(), "https".into());
        env.insert("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME".into(), "http".into());
        assert_eq!(
            Config::from_map(&env).unwrap_err(),
            ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME")
        );
        env.insert("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME".into(), "ftp".into());
        assert_eq!(
            Config::from_map(&env).unwrap_err(),
            ConfigError::Invalid("BUZZ_WEBHOOK_RELAY_AUTH_SCHEME")
        );
    }

    #[test]
    fn private_address_can_be_overridden() {
        let mut env = base();
        env.insert("BUZZ_WEBHOOK_PRIVATE_ADDR".into(), "127.0.0.1:9091".into());
        assert_eq!(
            Config::from_map(&env).unwrap().private_addr.to_string(),
            "127.0.0.1:9091"
        );
    }

    #[test]
    fn public_host_can_be_overridden() {
        let mut env = base();
        env.insert(
            "BUZZ_WEBHOOK_PUBLIC_HOST".into(),
            "hooks.example.org".into(),
        );
        assert_eq!(
            Config::from_map(&env).unwrap().public_host.as_deref(),
            Some("hooks.example.org")
        );
    }

    #[test]
    fn provider_hosts_are_validated() {
        let mut env = base();
        env.insert(
            "BUZZ_WEBHOOK_PROVIDER_HOSTS".into(),
            r#"{"internal":"internal-hooks.example.org"}"#.into(),
        );
        assert_eq!(
            Config::from_map(&env).unwrap().provider_hosts["internal"],
            "internal-hooks.example.org"
        );
        for value in [
            r#"{"unknown":"hooks.example.org"}"#,
            r#"{"github":"https://hooks.example.org"}"#,
            "not-json",
        ] {
            env.insert("BUZZ_WEBHOOK_PROVIDER_HOSTS".into(), value.into());
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Invalid("BUZZ_WEBHOOK_PROVIDER_HOSTS")
            );
        }
    }

    #[test]
    fn relay_websocket_address_requires_a_host_port_and_remote_signer() {
        let key = "BUZZ_WEBHOOK_RELAY_WS_CONNECT_ADDR";
        let mut env = base();
        env.insert(key.into(), "relay.example.org:80".into());
        assert_eq!(
            Config::from_map(&env).unwrap_err(),
            ConfigError::Invalid(key)
        );
        env.insert(
            "BUZZ_WEBHOOK_SIGNER_URL".into(),
            "https://custody.example.org".into(),
        );
        assert_eq!(
            Config::from_map(&env)
                .unwrap()
                .relay_ws_connect_addr
                .unwrap()
                .as_str(),
            "relay.example.org:80"
        );
        for addr in [
            "relay.example.org",
            "https://relay.example.org:80",
            "relay.example.org:0",
            "user@relay.example.org:80",
        ] {
            env.insert(key.into(), addr.into());
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Invalid(key)
            );
        }
    }

    #[test]
    fn required_variables_are_enforced() {
        for key in [
            "DATABASE_URL",
            "BUZZ_WEBHOOK_SIGNING_KEY",
            "BUZZ_WEBHOOK_SECRET_KEYRING",
        ] {
            let mut env = base();
            env.remove(key);
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Missing(key)
            );
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        let cases = [
            ("BUZZ_WEBHOOK_LISTEN_ADDR", "not-an-addr"),
            ("BUZZ_WEBHOOK_PRIVATE_ADDR", "not-an-addr"),
            ("BUZZ_WEBHOOK_SIGNING_KEY", "zz"),
            ("BUZZ_WEBHOOK_SECRET_KEYRING", "k1:short"),
            ("BUZZ_WEBHOOK_RELAY_SCHEME", "ftp"),
            ("BUZZ_WEBHOOK_PUBLIC_HOST", "https://hooks.example.org"),
            ("BUZZ_WEBHOOK_MAX_BODY_BYTES", "0"),
            ("BUZZ_WEBHOOK_INTAKE_CONCURRENCY", "0"),
            ("BUZZ_WEBHOOK_INTAKE_TIMEOUT_MS", "999"),
            ("BUZZ_WEBHOOK_RETENTION_DAYS", "9999"),
            ("BUZZ_WEBHOOK_FORWARD_CONCURRENCY", "-1"),
        ];
        for (key, value) in cases {
            let mut env = base();
            env.insert(key.to_owned(), value.to_owned());
            assert_eq!(
                Config::from_map(&env).unwrap_err(),
                ConfigError::Invalid(key),
                "{key}"
            );
        }
    }

    #[test]
    fn keyring_rejects_duplicate_ids_and_accepts_multiple_keys() {
        let a = STANDARD.encode([1u8; 32]);
        let b = STANDARD.encode([2u8; 32]);
        let keys = parse_keyring(&format!("a:{a}, b:{b}"), "K").unwrap();
        assert_eq!(
            keys.iter().map(|k| k.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            parse_keyring(&format!("a:{a},a:{b}"), "K"),
            Err(ConfigError::Invalid("K"))
        );
    }

    #[test]
    fn community_hosts_are_lowercase_dns_names() {
        for ok in [
            "a.example.org",
            "acme-1.communities.example.org",
            "localhost",
        ] {
            assert!(valid_community_host(ok), "{ok}");
        }
        for bad in [
            "",
            "Acme.example.org",
            "-a.example.org",
            "a..b",
            "a.example.org/",
            "a b",
        ] {
            assert!(!valid_community_host(bad), "{bad}");
        }
        assert!(!valid_community_host(
            &"a".repeat(MAX_COMMUNITY_HOST_BYTES + 1)
        ));
    }
}
