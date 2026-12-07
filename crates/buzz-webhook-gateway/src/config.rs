//! Process configuration, read from `BUZZ_WEBHOOK_*` environment variables.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use nostr::Keys;
use std::{collections::HashMap, net::SocketAddr, num::NonZeroU16};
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

#[derive(Debug, Clone)]
pub struct Config {
    /// Public listener for webhook deliveries.
    pub listen_addr: SocketAddr,
    /// Owner management, probes and metrics listener.
    pub private_addr: SocketAddr,
    /// Dedicated entry points for vendor and first-party registrations.
    pub intake_hosts: Option<IntakeHosts>,
    pub database_url: String,
    /// Nostr key the gateway signs webhook-call events with.
    pub signing_keys: Option<Keys>,
    /// Operator-configured directory of the remote custody HTTP API.
    pub signer_url: Option<nostr::Url>,
    /// Request a fresh NIP-FI assertion for each remote-signer WebSocket session.
    pub signer_assertions: bool,
    /// Keys that seal provider secrets at rest; the first entry seals new secrets.
    pub secret_keyring: Vec<KeyConfig>,
    /// `https` in production; `http` only for local development.
    pub relay_scheme: RelayScheme,
    /// External management HTTPS origins mapped to trusted community relay hosts.
    pub management_origins: HashMap<String, String>,
    /// Scheme of the URL providers deliver to, reported as `delivery_url`.
    pub public_scheme: RelayScheme,
    pub max_body_bytes: usize,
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

/// Operator-selected delivery hosts. Both must be distinct canonical DNS names.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeHosts {
    /// Hostname for vendor deliveries.
    pub vendor: String,
    /// Hostname for first-party deliveries.
    pub first_party: String,
}

/// Resolve the single allowed host for this registration, including legacy community URLs.
pub(crate) fn intake_host<'a>(
    hosts: Option<&'a IntakeHosts>,
    first_party: bool,
    community: &'a str,
) -> Option<&'a str> {
    match (hosts, first_party) {
        (Some(hosts), true) => Some(&hosts.first_party),
        (Some(hosts), false) => Some(&hosts.vendor),
        (None, false) => Some(community),
        (None, true) => None,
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
        let intake_hosts: Option<IntakeHosts> = env
            .get("BUZZ_WEBHOOK_INTAKE_HOSTS")
            .map(|raw| serde_json::from_str(raw))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_INTAKE_HOSTS"))?;
        if let Some(hosts) = &intake_hosts {
            if !valid_community_host(&hosts.vendor)
                || !valid_community_host(&hosts.first_party)
                || hosts.first_party == hosts.vendor
            {
                return Err(ConfigError::Invalid("BUZZ_WEBHOOK_INTAKE_HOSTS"));
            }
        }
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
        let public_scheme = scheme(env, "BUZZ_WEBHOOK_PUBLIC_SCHEME")?;
        let management_origins: HashMap<String, String> = env
            .get("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS")
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS"))?
            .unwrap_or_default();
        for (origin, host) in &management_origins {
            let parsed = nostr::Url::parse(origin)
                .map_err(|_| ConfigError::Invalid("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS"))?;
            if parsed.scheme() != "https"
                || parsed.origin().ascii_serialization() != *origin
                || !valid_community_host(host)
            {
                return Err(ConfigError::Invalid("BUZZ_WEBHOOK_MANAGEMENT_ORIGINS"));
            }
        }
        Ok(Self {
            intake_hosts,
            private_addr,
            management_origins,
            listen_addr,
            database_url: req(env, "DATABASE_URL")?.to_owned(),
            signing_keys,
            signer_url,
            signer_assertions,
            secret_keyring,
            relay_scheme,
            public_scheme,
            max_body_bytes: bounded_positive(env, "BUZZ_WEBHOOK_MAX_BODY_BYTES", 1 << 20, 16 << 20)?
                as usize,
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

const MAX_COMMUNITY_HOST_BYTES: usize = 253;

fn valid_community_host(host: &str) -> bool {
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
    fn dedicated_hosts_are_distinct_and_first_party_fails_closed_without_them() {
        let mut env = base();
        let name = "BUZZ_WEBHOOK_INTAKE_HOSTS";
        env.insert(
            name.into(),
            r#"{"vendor":"hooks.example.org","first_party":"hooks.example.org"}"#.into(),
        );
        assert_eq!(
            Config::from_map(&env).unwrap_err(),
            ConfigError::Invalid(name)
        );
        assert_eq!(intake_host(None, true, "community.example.org"), None);
        assert_eq!(
            intake_host(None, false, "community.example.org"),
            Some("community.example.org")
        );
        assert_eq!(Config::from_map(&base()).unwrap().private_addr.port(), 8081);
    }

    #[test]
    fn defaults_apply_when_optional_variables_are_absent() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!(c.listen_addr.port(), 8080);
        assert_eq!(c.relay_scheme, RelayScheme::Https);
        assert_eq!(c.public_scheme, RelayScheme::Https);
        assert_eq!(c.max_body_bytes, 1 << 20);
        assert_eq!(c.timestamp_tolerance_seconds, 300);
        assert_eq!(c.forward_concurrency, 16);
        assert_eq!(c.retry_max_age_seconds, 86_400);
        assert_eq!(c.retention_days, 14);
        assert_eq!(c.rate_limit_per_minute, 600);
        assert_eq!(c.secret_keyring.len(), 1);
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
            ("BUZZ_WEBHOOK_SIGNING_KEY", "zz"),
            ("BUZZ_WEBHOOK_SECRET_KEYRING", "k1:short"),
            ("BUZZ_WEBHOOK_RELAY_SCHEME", "ftp"),
            ("BUZZ_WEBHOOK_MAX_BODY_BYTES", "0"),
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
