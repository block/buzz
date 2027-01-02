//! Every environment variable the relay reads, declared once, and the
//! machinery that serves them.
//!
//! Startup settings are read from the [`registry::EnvSnapshot`] taken at config load
//! and never change. Live settings are layered: a valid provider value wins,
//! then the env value, then the default. `docs/relay-settings.md` is generated
//! from this registry.
//!
//! - [`registry`]: the `Startup`/`Live` types, the registry, the env snapshot
//!   and [`registry::Settings`].
//! - [`flags`]: the [`flags::FlagEvaluator`] contract any provider implements.
//! - [`launchdarkly`]: the LaunchDarkly evaluator.
//! - [`provider`]: picks the provider from `BUZZ_FEATURE_FLAGS_PROVIDER`.
//!
//! Guardrails for live settings: a flag may raise or lower an operational
//! limit (rate limits, concurrency caps), switch a feature such as Send
//! Later, or pause background work whose queue is durable. It must never weaken
//! authorization, tenant isolation, ordering or consistency, so access-control
//! settings stay startup-only, and no safety invariant may depend on the
//! provider being reachable.

// Each static documents itself in its `doc` field, which the generated
// reference renders.
#![allow(missing_docs)]

pub mod flags;
pub mod launchdarkly;
pub mod provider;
pub mod registry;

use std::borrow::Cow;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use registry::parse::{exact, positive, positive_trimmed, trimmed};
use registry::{
    Choice, Live, Parse, Registry, Retired, Scope, SettingEnum, Startup, StartupSetting,
};

use crate::config::ConfigError;

/// A string setting's value.
pub type Text = Cow<'static, str>;

const fn startup<T>(
    name: &'static str,
    group: &'static str,
    parse: Parse<T>,
    doc: &'static str,
) -> Startup<T> {
    Startup {
        name,
        group,
        parse,
        secret: false,
        doc,
    }
}

const fn secret<T>(
    name: &'static str,
    group: &'static str,
    parse: Parse<T>,
    doc: &'static str,
) -> Startup<T> {
    Startup {
        name,
        group,
        parse,
        secret: true,
        doc,
    }
}

fn text(raw: &str) -> Option<Text> {
    Some(Cow::Owned(raw.to_string()))
}

fn opt_text(raw: &str) -> Option<Option<Text>> {
    Some(Some(Cow::Owned(raw.to_string())))
}

/// Trimmed, `None` when blank.
fn nonblank(raw: &str) -> Option<Option<Text>> {
    let raw = raw.trim();
    Some((!raw.is_empty()).then(|| Cow::Owned(raw.to_string())))
}

/// As set, `None` when blank.
fn unless_blank(raw: &str) -> Option<Option<Text>> {
    Some((!raw.trim().is_empty()).then(|| Cow::Owned(raw.to_string())))
}

/// Trimmed and lowercased, `None` when blank.
fn nonblank_lower(raw: &str) -> Option<Option<Text>> {
    let raw = raw.trim().to_lowercase();
    Some((!raw.is_empty()).then_some(Cow::Owned(raw)))
}

fn some<T: std::str::FromStr>(raw: &str) -> Option<Option<T>> {
    exact(raw).map(Some)
}

fn some_trimmed<T: std::str::FromStr>(raw: &str) -> Option<Option<T>> {
    trimmed(raw).map(Some)
}

fn some_positive<T: std::str::FromStr + PartialOrd + Default>(raw: &str) -> Option<Option<T>> {
    positive(raw).map(Some)
}

fn some_positive_trimmed<T: std::str::FromStr + PartialOrd + Default>(
    raw: &str,
) -> Option<Option<T>> {
    positive_trimmed(raw).map(Some)
}

/// `true` for exactly `true` or `1`.
fn true_or_1(raw: &str) -> Option<bool> {
    Some(raw == "true" || raw == "1")
}

/// `true` for exactly `true`.
fn exactly_true(raw: &str) -> Option<bool> {
    Some(raw == "true")
}

/// `true` for `on` (any case), `true` or `1`.
fn on_true_or_1(raw: &str) -> Option<bool> {
    Some(raw.eq_ignore_ascii_case("on") || raw == "true" || raw == "1")
}

/// The relay's strict boolean: `true|1|on`, `false|0|off|""`, any case,
/// trimmed; non-Unicode and anything else fail startup.
pub(crate) fn strict_bool<const DEFAULT: bool>(
    name: &'static str,
) -> impl Fn(Result<String, std::env::VarError>) -> Result<bool, String> {
    move |raw| match raw {
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT),
        Err(error) => Err(format!("{name} must be valid UTF-8: {error}")),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" => Ok(true),
            "false" | "0" | "off" | "" => Ok(false),
            _ => Err(format!("{name} must be true or false")),
        },
    }
}

macro_rules! strict_bool {
    ($name:literal, $default:literal) => {{
        fn parse(raw: Result<String, std::env::VarError>) -> Result<bool, String> {
            strict_bool::<$default>($name)(raw)
        }
        Parse::Custom(parse)
    }};
}

/// UTF-8 if set; non-Unicode fails.
macro_rules! utf8_optional {
    ($name:literal) => {{
        fn parse(raw: Result<String, std::env::VarError>) -> Result<Option<String>, String> {
            match raw {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(error) => Err(format!("{} must be valid UTF-8: {error}", $name)),
            }
        }
        Parse::Custom(parse)
    }};
}

/// The message of a [`ConfigError`], for a `Custom` parser.
fn message(error: ConfigError) -> String {
    match error {
        ConfigError::InvalidValue(message) | ConfigError::InvalidBindAddr(message) => message,
    }
}

// ── Server ─────────────────────────────────────────────────────────────────

const SERVER: &str = "Server";

pub static BIND_ADDR: Startup<SocketAddr> = startup(
    "BUZZ_BIND_ADDR",
    SERVER,
    Parse::Strict(
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3000)),
        |raw| {
            raw.parse()
                .map_err(|e: std::net::AddrParseError| e.to_string())
        },
    ),
    "Listen address for WebSocket and HTTP.",
);
pub static RELAY_URL: Startup<Text> = startup(
    "RELAY_URL",
    SERVER,
    Parse::Lenient(Cow::Borrowed("ws://localhost:3000"), text),
    "Public WebSocket URL of the relay; its host is the relay's identity.",
);
pub static PAIRING_RELAY_URL: Startup<Option<String>> = startup(
    "BUZZ_PAIRING_RELAY_URL",
    SERVER,
    Parse::Custom(|raw| {
        raw.ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|value| {
                let parsed = url::Url::parse(&value).map_err(|e| {
                    format!("BUZZ_PAIRING_RELAY_URL must be a valid ws:// or wss:// URL: {e}")
                })?;
                if !matches!(parsed.scheme(), "ws" | "wss") || parsed.host_str().is_none() {
                    return Err(
                        "BUZZ_PAIRING_RELAY_URL must be a valid ws:// or wss:// URL".to_string()
                    );
                }
                Ok(value)
            })
            .transpose()
    }),
    "Relay URL advertised for device pairing, when it differs from RELAY_URL.",
);
pub static WEBHOOK_GATEWAY_API: Startup<Option<String>> = startup(
    "BUZZ_WEBHOOK_GATEWAY_API",
    SERVER,
    Parse::Custom(|raw| {
        raw.ok()
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| crate::config::parse_webhook_gateway_api(raw.trim()).map_err(message))
            .transpose()
    }),
    "HTTPS origin of the webhook gateway API advertised to clients.",
);
pub static MAX_CONNECTIONS: Startup<usize> = startup(
    "BUZZ_MAX_CONNECTIONS",
    SERVER,
    Parse::Lenient(10_000, exact),
    "Maximum concurrent WebSocket connections.",
);
pub static MAX_CONCURRENT_HANDLERS: Startup<usize> = startup(
    "BUZZ_MAX_CONCURRENT_HANDLERS",
    SERVER,
    Parse::Lenient(1024, exact),
    "Maximum concurrently running message handlers.",
);
pub static SEND_BUFFER: Startup<usize> = startup(
    "BUZZ_SEND_BUFFER",
    SERVER,
    Parse::Lenient(1_000, exact),
    "Per-connection outbound message buffer.",
);
pub static MAX_FRAME_BYTES: Startup<usize> = startup(
    "BUZZ_MAX_FRAME_BYTES",
    SERVER,
    Parse::Lenient(crate::config::DEFAULT_MAX_FRAME_BYTES, positive),
    "Maximum WebSocket frame size in bytes.",
);
pub static SLOW_CLIENT_GRACE_LIMIT: Startup<u8> = startup(
    "BUZZ_SLOW_CLIENT_GRACE_LIMIT",
    SERVER,
    Parse::Lenient(15, exact),
    "Full-buffer sends tolerated before a slow client is dropped.",
);
pub static CLIENT_IP_HEADER: Startup<Option<axum::http::HeaderName>> = startup(
    "BUZZ_CLIENT_IP_HEADER",
    SERVER,
    Parse::Custom(|raw| {
        crate::config::parse_client_ip_header(&raw.unwrap_or_default()).map_err(message)
    }),
    "Header carrying the client IP from a trusted proxy; empty turns it off.",
);
pub static CORS_ORIGINS: Startup<Vec<String>> = startup(
    "BUZZ_CORS_ORIGINS",
    SERVER,
    Parse::Custom(|raw| {
        Ok(raw
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }),
    "Comma-separated allowed CORS origins.",
);
pub static RELAY_PRIVATE_KEY: Startup<Option<Text>> = secret(
    "BUZZ_RELAY_PRIVATE_KEY",
    SERVER,
    Parse::Lenient(None, opt_text),
    "Relay signing key; a random key is generated when unset.",
);
pub static UDS_PATH: Startup<Option<Text>> = startup(
    "BUZZ_UDS_PATH",
    SERVER,
    Parse::Lenient(None, nonblank),
    "Also listen on this Unix domain socket.",
);
pub static HEALTH_PORT: Startup<u16> = startup(
    "BUZZ_HEALTH_PORT",
    SERVER,
    Parse::Lenient(8080, exact),
    "Health check port.",
);
pub static METRICS_PORT: Startup<u16> = startup(
    "BUZZ_METRICS_PORT",
    SERVER,
    Parse::Lenient(9102, exact),
    "Prometheus metrics port.",
);
pub static DRAIN_JITTER_MS: Startup<u64> = startup(
    "BUZZ_DRAIN_JITTER_MS",
    SERVER,
    Parse::Strict(0, |raw| {
        if raw.trim().is_empty() {
            return Ok(0);
        }
        raw.trim()
            .parse::<u64>()
            .map(|ms| ms.min(crate::config::MAX_DRAIN_JITTER_MS))
            .map_err(|_| "BUZZ_DRAIN_JITTER_MS must be a non-negative integer".to_string())
    }),
    "Spread connection closes on drain over this many ms (capped); 0 is off.",
);
pub static MULTI_COMMUNITY_RELAY: Startup<bool> = startup(
    "BUZZ_MULTI_COMMUNITY_RELAY",
    SERVER,
    Parse::Custom(|raw| match raw {
        Ok(value) => value
            .parse::<bool>()
            .map_err(|_| "BUZZ_MULTI_COMMUNITY_RELAY must be true or false".to_string()),
        Err(std::env::VarError::NotPresent) => Ok(true),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("BUZZ_MULTI_COMMUNITY_RELAY must be true or false".to_string())
        }
    }),
    "Serve many communities by host; false serves only RELAY_URL's host.",
);
pub static EPHEMERAL_TTL_OVERRIDE: Startup<Option<i32>> = startup(
    "BUZZ_EPHEMERAL_TTL_OVERRIDE",
    SERVER,
    Parse::Lenient(None, some_positive),
    "Force every ephemeral channel to this TTL in seconds (testing).",
);

// ── Huddles ────────────────────────────────────────────────────────────────

const HUDDLES: &str = "Huddles (LiveKit)";

// Declared as raw text: `LiveKitConfig` validates the whole group together,
// and an invalid or incomplete one fails startup.
pub static LIVEKIT_URL: Startup<Option<Text>> = startup(
    "BUZZ_LIVEKIT_URL",
    HUDDLES,
    Parse::Lenient(None, opt_text),
    "Client-facing LiveKit WebSocket origin; huddles are off when unset.",
);
pub static LIVEKIT_API_URL: Startup<Option<Text>> = startup(
    "BUZZ_LIVEKIT_API_URL",
    HUDDLES,
    Parse::Lenient(None, opt_text),
    "LiveKit server API origin; defaults to BUZZ_LIVEKIT_URL over HTTP(S).",
);
pub static LIVEKIT_API_KEY: Startup<Option<Text>> = secret(
    "BUZZ_LIVEKIT_API_KEY",
    HUDDLES,
    Parse::Lenient(None, opt_text),
    "LiveKit API key; required with BUZZ_LIVEKIT_URL.",
);
pub static LIVEKIT_API_SECRET: Startup<Option<Text>> = secret(
    "BUZZ_LIVEKIT_API_SECRET",
    HUDDLES,
    Parse::Lenient(None, opt_text),
    "LiveKit API secret; required with BUZZ_LIVEKIT_URL.",
);
pub static LIVEKIT_ROOM_PREFIX: Startup<Text> = startup(
    "BUZZ_LIVEKIT_ROOM_PREFIX",
    HUDDLES,
    Parse::Lenient(Cow::Borrowed("buzz"), text),
    "Room name prefix; give each relay installation sharing LiveKit its own.",
);
pub static LIVEKIT_LEASE_SECONDS: Startup<Text> = startup(
    "BUZZ_LIVEKIT_LEASE_SECONDS",
    HUDDLES,
    Parse::Lenient(Cow::Borrowed("120"), text),
    "Seconds a huddle seat lasts without renewal, 1 to 120.",
);
pub static LIVEKIT_SWEEP_SECONDS: Startup<Text> = startup(
    "BUZZ_LIVEKIT_SWEEP_SECONDS",
    HUDDLES,
    Parse::Lenient(Cow::Borrowed("30"), text),
    "Seconds between sweeps that remove unauthorized participants, 1 to 30.",
);

// ── Database and Redis ─────────────────────────────────────────────────────

const DATABASE: &str = "Database and Redis";

pub static DATABASE_URL: Startup<Text> = secret(
    "DATABASE_URL",
    DATABASE,
    Parse::Lenient(
        Cow::Borrowed("postgres://buzz:buzz_dev@localhost:5432/buzz"), // sadscan:disable np.postgres.1
        text,
    ),
    "Primary PostgreSQL URL.",
);
pub static READ_DATABASE_URL: Startup<Option<Text>> = secret(
    "READ_DATABASE_URL",
    DATABASE,
    Parse::Lenient(None, nonblank),
    "Read-replica PostgreSQL URL.",
);
pub static REPLICA_HEAD_MAX_AGE_SECS: Startup<Option<()>> = startup(
    "BUZZ_REPLICA_HEAD_MAX_AGE_SECS",
    DATABASE,
    Parse::Lenient(None, |_| Some(Some(()))),
    "Renamed to BUZZ_REPLICA_READ_MAX_AGE_MS; setting it fails startup.",
);
pub static REPLICA_READ_MAX_AGE_MS: Startup<u64> = startup(
    "BUZZ_REPLICA_READ_MAX_AGE_MS",
    DATABASE,
    Parse::Strict(0, |raw| {
        raw.trim()
            .parse::<u64>()
            .map_err(|_| "BUZZ_REPLICA_READ_MAX_AGE_MS must be a non-negative integer".to_string())
    }),
    "Maximum replica lag in ms for replica reads; 0 is off.",
);
pub static REPLICA_FENCE_PROBE_INTERVAL_MS: Startup<u64> = startup(
    "BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS",
    DATABASE,
    Parse::Strict(0, |raw| {
        if raw.trim().is_empty() {
            return Ok(0);
        }
        let min = buzz_db::replica_fence::MIN_PROBE_INTERVAL.as_millis() as u64;
        let max = buzz_db::replica_fence::MAX_PROBE_INTERVAL.as_millis() as u64;
        raw.trim()
            .parse::<u64>()
            .ok()
            .filter(|ms| (min..=max).contains(ms))
            .ok_or_else(|| {
                format!("BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS must be an integer between {min} and {max}")
            })
    }),
    "Replica fence heartbeat in ms; 0 uses the built-in interval.",
);
pub static REDIS_URL: Startup<Text> = secret(
    "REDIS_URL",
    DATABASE,
    Parse::Lenient(Cow::Borrowed("redis://localhost:6379"), text),
    "Redis URL.",
);
pub static MAX_COMMUNITIES_PER_OWNER: Startup<i64> = startup(
    "BUZZ_MAX_COMMUNITIES_PER_OWNER",
    ACCESS,
    Parse::Lenient(
        buzz_db::relay_members::MAX_COMMUNITIES_PER_OWNER,
        positive_trimmed,
    ),
    "Active communities one owner may hold.",
);
pub static DB_POOL_SIZE: Startup<u32> = startup(
    "BUZZ_DB_POOL_SIZE",
    DATABASE,
    Parse::Lenient(50, positive),
    "Primary pool size.",
);
pub static DB_READ_POOL_SIZE: Startup<Option<u32>> = startup(
    "BUZZ_DB_READ_POOL_SIZE",
    DATABASE,
    Parse::Lenient(None, some_positive),
    "Replica pool size; defaults to the primary pool size.",
);
pub static DB_PRIMARY_SEARCH_POOL_SIZE: Startup<Option<u32>> = startup(
    "BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE",
    DATABASE,
    Parse::Lenient(None, some_trimmed),
    "Primary pool reserved for search reads.",
);
pub static DB_READ_POOL_MIN: Startup<Option<u32>> = startup(
    "BUZZ_DB_READ_POOL_MIN",
    DATABASE,
    Parse::Lenient(None, some_positive_trimmed),
    "Minimum idle replica connections.",
);
pub static DB_MAX_LIFETIME_SECS: Startup<Option<u64>> = startup(
    "BUZZ_DB_MAX_LIFETIME_SECS",
    DATABASE,
    Parse::Lenient(None, some_positive_trimmed),
    "Maximum connection lifetime in seconds.",
);
pub static DB_MAX_LIFETIME_JITTER_SECS: Startup<Option<u64>> = startup(
    "BUZZ_DB_MAX_LIFETIME_JITTER_SECS",
    DATABASE,
    Parse::Lenient(None, some_trimmed),
    "Random spread added to the connection lifetime.",
);
pub static PARTITION_AUDIT_INTERVAL_SECS: Startup<u64> = startup(
    "BUZZ_PARTITION_AUDIT_INTERVAL_SECS",
    DATABASE,
    Parse::Lenient(15 * 60, exact),
    "Partition audit interval in seconds, clamped to 60..=86400.",
);
pub static PARTITION_MANAGER_CREATE_ENABLED: Startup<bool> = startup(
    "BUZZ_PARTITION_MANAGER_CREATE_ENABLED",
    DATABASE,
    strict_bool!("BUZZ_PARTITION_MANAGER_CREATE_ENABLED", true),
    "Create future event partitions.",
);
pub static PARTITION_MANAGER_ADVANCE_ENABLED: Startup<bool> = startup(
    "BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED",
    DATABASE,
    strict_bool!("BUZZ_PARTITION_MANAGER_ADVANCE_ENABLED", true),
    "Replace the catch-all partition with monthly ones.",
);
pub static USER_MENTIONS_INDEX: Startup<bool> = startup(
    "BUZZ_USER_MENTIONS_INDEX",
    DATABASE,
    strict_bool!("BUZZ_USER_MENTIONS_INDEX", false),
    "Run the per-user mentions index worker; turn on one release after the table ships.",
);

// ── Access ─────────────────────────────────────────────────────────────────

const ACCESS: &str = "Access";

pub static REQUIRE_AUTH_TOKEN: Startup<bool> = startup(
    "BUZZ_REQUIRE_AUTH_TOKEN",
    ACCESS,
    Parse::Lenient(false, true_or_1),
    "Require a token on REST requests.",
);
pub static PUBKEY_ALLOWLIST: Startup<bool> = startup(
    "BUZZ_PUBKEY_ALLOWLIST",
    ACCESS,
    Parse::Lenient(false, true_or_1),
    "Only allowlisted pubkeys may connect.",
);
pub static REQUIRE_RELAY_MEMBERSHIP: Startup<bool> = startup(
    "BUZZ_REQUIRE_RELAY_MEMBERSHIP",
    ACCESS,
    Parse::Lenient(false, true_or_1),
    "Only relay members may connect.",
);
pub static ALLOW_NIP_OA_AUTH: Startup<bool> = startup(
    "BUZZ_ALLOW_NIP_OA_AUTH",
    ACCESS,
    Parse::Lenient(false, true_or_1),
    "Accept NIP-OA owner attestations for agent auth.",
);
pub static AGENT_BINDINGS: Startup<bool> = startup(
    "BUZZ_AGENT_BINDINGS",
    ACCESS,
    strict_bool!("BUZZ_AGENT_BINDINGS", false),
    "Accept new active agent role grants; retirements are always accepted.",
);
pub static WORKFLOW_ALLOW_HTTP_WEBHOOKS: Startup<bool> = startup(
    "BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS",
    ACCESS,
    strict_bool!("BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS", false),
    "Allow plain-HTTP workflow webhooks.",
);
pub static AGE_ATTESTATION_REQUIRED: Startup<bool> = startup(
    "BUZZ_AGE_ATTESTATION_REQUIRED",
    ACCESS,
    strict_bool!("BUZZ_AGE_ATTESTATION_REQUIRED", false),
    "Require an age attestation to join.",
);
pub static MEDIA_READ_MODE: Startup<crate::api::media_access::MediaReadMode> = startup(
    "BUZZ_MEDIA_READ_MODE",
    ACCESS,
    Parse::Custom(|raw| match raw {
        Ok(value) => value.parse(),
        Err(std::env::VarError::NotPresent) => Ok(crate::api::media_access::MediaReadMode::Off),
        Err(_) => Err("BUZZ_MEDIA_READ_MODE must be valid Unicode".into()),
    }),
    "Media read authorization mode.",
);
pub static GROUPS_ENABLED: Startup<bool> = startup(
    "BUZZ_GROUPS_ENABLED",
    ACCESS,
    strict_bool!("BUZZ_GROUPS_ENABLED", true),
    "Enable groups.",
);
pub static MENTIONABLE_GROUPS: Startup<bool> = startup(
    "BUZZ_MENTIONABLE_GROUPS",
    ACCESS,
    strict_bool!("BUZZ_MENTIONABLE_GROUPS", false),
    "Let messages mention mentionable groups. Turn on only after a Stable desktop with group mentions has shipped: an older Stable desktop's Retry can resend a group mention under a stale label.",
);
pub static AUDIT_ENABLED: Startup<bool> = startup(
    "BUZZ_AUDIT_ENABLED",
    ACCESS,
    strict_bool!("BUZZ_AUDIT_ENABLED", true),
    "Write the audit log.",
);
pub static WORKFLOW_AGENT_MENTIONS: Startup<buzz_workflow::AgentMentions> = startup(
    "BUZZ_WORKFLOW_AGENT_MENTIONS",
    ACCESS,
    Parse::Custom(|raw| match raw {
        Err(std::env::VarError::NotPresent) => Ok(buzz_workflow::AgentMentions::Any),
        Err(error) => Err(format!(
            "BUZZ_WORKFLOW_AGENT_MENTIONS must be valid UTF-8: {error}"
        )),
        Ok(value) => value
            .parse()
            .map_err(|error| format!("BUZZ_WORKFLOW_AGENT_MENTIONS: {error}")),
    }),
    "Which agents a workflow may mention.",
);

// ── Mesh ───────────────────────────────────────────────────────────────────

const MESH: &str = "Mesh";

pub static MESH_ENABLED: Startup<bool> = startup(
    "BUZZ_MESH",
    MESH,
    Parse::Lenient(false, on_true_or_1),
    "Join the relay mesh (on, true or 1).",
);
pub static MESH_BIND_ADDR: Startup<SocketAddr> = startup(
    "BUZZ_MESH_BIND_ADDR",
    MESH,
    Parse::Strict(
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 3478)),
        |raw| {
            raw.parse::<SocketAddr>()
                .map_err(|e| format!("invalid BUZZ_MESH_BIND_ADDR: {e}"))
        },
    ),
    "Mesh UDP listen address.",
);
pub static MESH_DEMO_ECHO: Startup<bool> = startup(
    "BUZZ_MESH_DEMO_ECHO",
    MESH,
    Parse::Lenient(false, on_true_or_1),
    "Echo mesh demo traffic.",
);

// ── Operators ──────────────────────────────────────────────────────────────

const OPERATORS: &str = "Operators";

pub static RELAY_OWNER_PUBKEY: Startup<Option<String>> = startup(
    "RELAY_OWNER_PUBKEY",
    OPERATORS,
    Parse::Custom(|raw| {
        raw.ok()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .map(|s| {
                // Fail closed: this key can be the break-glass operator root.
                if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
                    Ok(s)
                } else {
                    Err(format!(
                        "RELAY_OWNER_PUBKEY is not a valid 64-char hex pubkey — \
                         got: {s:?}. Fix or unset it; a malformed value is a startup error \
                         because this key can serve as the break-glass operator root when \
                         RELAY_OPERATOR_PUBKEYS is empty."
                    ))
                }
            })
            .transpose()
    }),
    "Relay owner's hex pubkey.",
);
pub static RELAY_OPERATOR_API_ORIGIN: Startup<Option<String>> = startup(
    "RELAY_OPERATOR_API_ORIGIN",
    OPERATORS,
    Parse::Custom(|raw| {
        raw.ok()
            .filter(|raw| !raw.trim().is_empty())
            .map(|raw| crate::config::parse_operator_api_origin(&raw).map_err(message))
            .transpose()
    }),
    "Canonical origin of the operator provisioning API.",
);
pub static RELAY_OPERATOR_PUBKEYS: Startup<Vec<String>> = startup(
    "RELAY_OPERATOR_PUBKEYS",
    OPERATORS,
    Parse::Custom(|raw| {
        let Ok(raw) = raw else {
            return Ok(Vec::new());
        };
        let mut pubkeys = Vec::new();
        for entry in raw.split(',') {
            let entry = entry.trim().to_lowercase();
            if entry.is_empty() {
                continue;
            }
            if entry.len() != 64 || !entry.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(format!(
                    "RELAY_OPERATOR_PUBKEYS entry is not a valid 64-char hex pubkey: {entry:?}"
                ));
            }
            if !pubkeys.contains(&entry) {
                pubkeys.push(entry);
            }
        }
        Ok(pubkeys)
    }),
    "Comma-separated operator hex pubkeys.",
);
pub static OPERATOR_LISTENERS: Startup<std::collections::HashMap<String, url::Url>> = startup(
    "BUZZ_OPERATOR_LISTENERS",
    OPERATORS,
    Parse::Custom(|raw| match raw {
        Ok(raw) => crate::config::parse_operator_listener_delivery_urls(&raw).map_err(message),
        Err(std::env::VarError::NotPresent) => Ok(std::collections::HashMap::new()),
        Err(error) => Err(format!(
            "BUZZ_OPERATOR_LISTENERS must be valid UTF-8: {error}"
        )),
    }),
    "Semicolon-separated pubkey:delivery_url operator listeners.",
);
pub static OPERATOR_LISTENER_TIMEOUT_MS: Startup<u64> = startup(
    "BUZZ_OPERATOR_LISTENER_TIMEOUT_MS",
    OPERATORS,
    Parse::Custom(|raw| {
        Ok(match raw {
            Ok(raw) => match raw
                .parse::<u64>()
                .ok()
                .filter(|millis| (100..=10_000).contains(millis))
            {
                Some(millis) => millis,
                None => {
                    tracing::error!(
                        value = %raw,
                        "invalid BUZZ_OPERATOR_LISTENER_TIMEOUT_MS; using default 5000ms (expected integer in 100..=10000)"
                    );
                    5_000
                }
            },
            Err(std::env::VarError::NotPresent) => 5_000,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "invalid BUZZ_OPERATOR_LISTENER_TIMEOUT_MS; using default 5000ms"
                );
                5_000
            }
        })
    }),
    "Operator listener delivery timeout in ms (100..=10000).",
);
pub static STORAGE_USAGE_URL: Startup<Option<url::Url>> = startup(
    "BUZZ_STORAGE_USAGE_URL",
    OPERATORS,
    Parse::Custom(|raw| match raw {
        Ok(raw) => crate::storage_usage_delivery::parse_delivery_url(&raw).map(Some),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(format!(
            "BUZZ_STORAGE_USAGE_URL must be valid UTF-8: {error}"
        )),
    }),
    "Where storage usage reports are delivered.",
);

// ── Search ─────────────────────────────────────────────────────────────────

const SEARCH: &str = "Search";

pub static OPENSEARCH_URL: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_URL",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_URL"),
    "OpenSearch URL; unset turns OpenSearch off.",
);
pub static OPENSEARCH_USERNAME: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_USERNAME",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_USERNAME"),
    "OpenSearch basic-auth user.",
);
pub static OPENSEARCH_PASSWORD: Startup<Option<String>> = secret(
    "BUZZ_OPENSEARCH_PASSWORD",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_PASSWORD"),
    "OpenSearch basic-auth password.",
);
pub static OPENSEARCH_AWS_SIGV4_SERVICE: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE"),
    "Sign OpenSearch requests with AWS SigV4 for this service: es (Amazon OpenSearch Service). Serverless (aoss) is not supported.",
);
pub static OPENSEARCH_AWS_REGION: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_AWS_REGION",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_AWS_REGION"),
    "SigV4 region; defaults to AWS_REGION, then AWS_DEFAULT_REGION.",
);
pub static OPENSEARCH_INDEX_SHARDS: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_INDEX_SHARDS",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_INDEX_SHARDS"),
    "Primary shards of each new index; unset takes the cluster's default.",
);
pub static OPENSEARCH_INDEX_REPLICAS: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_INDEX_REPLICAS",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_INDEX_REPLICAS"),
    "Replicas of each new index; unset takes the cluster's default.",
);
pub static OPENSEARCH_INDEX_REFRESH_INTERVAL: Startup<Option<String>> = startup(
    "BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL",
    SEARCH,
    utf8_optional!("BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL"),
    "Refresh interval of each new index (positive, default 30s).",
);
pub static AWS_REGION: Startup<Option<String>> = startup(
    "AWS_REGION",
    SEARCH,
    utf8_optional!("AWS_REGION"),
    "AWS region, the fallback for SigV4 and S3.",
);
pub static AWS_DEFAULT_REGION: Startup<Option<String>> = startup(
    "AWS_DEFAULT_REGION",
    SEARCH,
    utf8_optional!("AWS_DEFAULT_REGION"),
    "AWS region used when AWS_REGION is blank.",
);
pub static SEARCH_INDEXER_WORKERS: Startup<usize> = startup(
    "BUZZ_SEARCH_INDEXER_WORKERS",
    SEARCH,
    Parse::Custom(|raw| {
        let raw = match raw {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => {
                return Err(format!(
                    "BUZZ_SEARCH_INDEXER_WORKERS must be valid UTF-8: {error}"
                ))
            }
        };
        crate::config::parse_search_indexer_workers(raw)
    }),
    "OpenSearch indexer workers, 1 to 32, each holding a connection from the indexer's own pool (workers + 2).",
);
pub static SEARCH_INDEXER_BATCH_SIZE: Startup<i64> = startup(
    "BUZZ_SEARCH_INDEXER_BATCH_SIZE",
    SEARCH,
    Parse::Custom(|raw| {
        let raw = match raw {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => {
                return Err(format!(
                    "BUZZ_SEARCH_INDEXER_BATCH_SIZE must be valid UTF-8: {error}"
                ))
            }
        };
        crate::config::parse_search_indexer_batch_size(raw)
    }),
    "Outbox rows claimed per OpenSearch indexer batch, 1 to 10000 (default 2000).",
);

// ── Media ──────────────────────────────────────────────────────────────────

const MEDIA: &str = "Media";

pub static S3_ENDPOINT: Startup<Text> = startup(
    "BUZZ_S3_ENDPOINT",
    MEDIA,
    Parse::Lenient(Cow::Borrowed("http://localhost:9000"), text),
    "S3 endpoint.",
);
pub static S3_ACCESS_KEY: Startup<Text> = secret(
    "BUZZ_S3_ACCESS_KEY",
    MEDIA,
    Parse::Lenient(Cow::Borrowed("buzz_dev"), text),
    "S3 access key.",
);
pub static S3_SECRET_KEY: Startup<Text> = secret(
    "BUZZ_S3_SECRET_KEY",
    MEDIA,
    Parse::Lenient(Cow::Borrowed("buzz_dev_secret"), text),
    "S3 secret key.",
);
pub static S3_BUCKET: Startup<Text> = startup(
    "BUZZ_S3_BUCKET",
    MEDIA,
    Parse::Lenient(Cow::Borrowed("buzz-media"), text),
    "S3 bucket.",
);
pub static S3_REGION: Startup<Option<Text>> = startup(
    "BUZZ_S3_REGION",
    MEDIA,
    Parse::Lenient(None, opt_text),
    "S3 region; defaults to AWS_REGION, then us-east-1.",
);
pub static S3_ADDRESSING_STYLE: Startup<buzz_media::config::S3AddressingStyle> = startup(
    "BUZZ_S3_ADDRESSING_STYLE",
    MEDIA,
    Parse::Custom(|raw| match raw {
        Ok(value) => value.parse(),
        Err(std::env::VarError::NotPresent) => Ok(buzz_media::config::S3AddressingStyle::default()),
        Err(std::env::VarError::NotUnicode(_)) => Err(
            "BUZZ_S3_ADDRESSING_STYLE must be valid Unicode and one of 'path' or 'virtual'"
                .to_string(),
        ),
    }),
    "S3 addressing: path or virtual.",
);
pub static MAX_IMAGE_BYTES: Startup<u64> = startup(
    "BUZZ_MAX_IMAGE_BYTES",
    MEDIA,
    Parse::Lenient(50 * 1024 * 1024, exact),
    "Maximum image upload size.",
);
pub static MAX_GIF_BYTES: Startup<u64> = startup(
    "BUZZ_MAX_GIF_BYTES",
    MEDIA,
    Parse::Lenient(10 * 1024 * 1024, exact),
    "Maximum GIF upload size.",
);
pub static MAX_VIDEO_BYTES: Startup<u64> = startup(
    "BUZZ_MAX_VIDEO_BYTES",
    MEDIA,
    Parse::Lenient(500 * 1024 * 1024, exact),
    "Maximum video upload size.",
);
pub static MAX_VIDEO_DURATION_SECS: Startup<u32> = startup(
    "BUZZ_MAX_VIDEO_DURATION_SECS",
    MEDIA,
    Parse::Custom(|raw| crate::config::parse_max_video_duration_secs(raw).map_err(message)),
    "Maximum video duration in seconds.",
);
pub static MAX_FILE_BYTES: Startup<u64> = startup(
    "BUZZ_MAX_FILE_BYTES",
    MEDIA,
    Parse::Lenient(100 * 1024 * 1024, exact),
    "Maximum file upload size.",
);
pub static MEDIA_BASE_URL: Startup<Text> = startup(
    "BUZZ_MEDIA_BASE_URL",
    MEDIA,
    Parse::Lenient(Cow::Borrowed("http://localhost:3000/media"), text),
    "Public base URL for media.",
);
pub static MEDIA_UPLOAD_RECORDS: Startup<bool> = startup(
    "BUZZ_MEDIA_UPLOAD_RECORDS",
    MEDIA,
    Parse::Lenient(false, true_or_1),
    "Record each upload for moderation.",
);
pub static MEDIA_UPLOAD_IP_HEADER: Startup<Option<Text>> = startup(
    "BUZZ_MEDIA_UPLOAD_IP_HEADER",
    MEDIA,
    Parse::Lenient(None, nonblank_lower),
    "Header carrying the uploader's IP.",
);
pub static MEDIA_UPLOAD_PORT_HEADER: Startup<Option<Text>> = startup(
    "BUZZ_MEDIA_UPLOAD_PORT_HEADER",
    MEDIA,
    Parse::Lenient(None, nonblank_lower),
    "Header carrying the uploader's port.",
);
pub static MEDIA_MAX_CONCURRENT_UPLOADS: Startup<usize> = startup(
    "BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS",
    MEDIA,
    Parse::Lenient(8, positive),
    "Concurrent uploads across the relay.",
);
pub static MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY: Startup<u32> = startup(
    "BUZZ_MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY",
    MEDIA,
    Parse::Lenient(2, positive),
    "Concurrent uploads per pubkey, at most the relay-wide limit.",
);
pub static MEDIA_UPLOADS_PER_MINUTE: Startup<u32> = startup(
    "BUZZ_MEDIA_UPLOADS_PER_MINUTE",
    MEDIA,
    Parse::Lenient(30, positive),
    "Uploads per pubkey per minute.",
);

// ── Git ────────────────────────────────────────────────────────────────────

const GIT: &str = "Git";

pub static GIT_REPO_PATH: Startup<Text> = startup(
    "BUZZ_GIT_REPO_PATH",
    GIT,
    Parse::Lenient(Cow::Borrowed("./repos"), text),
    "Directory for hosted repositories; created at startup.",
);
pub static GIT_PACK_CACHE_PATH: Startup<Option<Text>> = startup(
    "BUZZ_GIT_PACK_CACHE_PATH",
    GIT,
    Parse::Lenient(None, opt_text),
    "Pack cache directory; defaults to <repo path>/.pack-cache.",
);
pub static GIT_MAX_PACK_BYTES: Startup<u64> = startup(
    "BUZZ_GIT_MAX_PACK_BYTES",
    GIT,
    Parse::Lenient(500 * 1024 * 1024, exact),
    "Maximum pushed pack size.",
);
pub static GIT_MAX_REPO_BYTES: Startup<Option<u64>> = startup(
    "BUZZ_GIT_MAX_REPO_BYTES",
    GIT,
    Parse::Lenient(None, some),
    "Maximum repository size; defaults to twice the pack limit.",
);
pub static GIT_PACK_CACHE_MAX_BYTES: Startup<Option<u64>> = startup(
    "BUZZ_GIT_PACK_CACHE_MAX_BYTES",
    GIT,
    Parse::Lenient(None, some),
    "Pack cache size; defaults to five times the repo limit.",
);
pub static GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS: Startup<usize> = startup(
    "BUZZ_GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS",
    GIT,
    Parse::Lenient(2, positive),
    "Concurrent pack cache fills.",
);
pub static GIT_MAX_REPOS_PER_PUBKEY: Startup<u32> = startup(
    "BUZZ_GIT_MAX_REPOS_PER_PUBKEY",
    GIT,
    Parse::Lenient(100, exact),
    "Repositories per pubkey.",
);
pub static GIT_MAX_CONCURRENT_OPS: Startup<usize> = startup(
    "BUZZ_GIT_MAX_CONCURRENT_OPS",
    GIT,
    Parse::Lenient(20, exact),
    "Concurrent git operations.",
);
pub static GIT_HOOK_HMAC_SECRET: Startup<Option<Text>> = secret(
    "BUZZ_GIT_HOOK_HMAC_SECRET",
    GIT,
    Parse::Lenient(None, opt_text),
    "Git hook HMAC secret, at least 32 characters; random when unset.",
);
pub static GIT_LEGACY_ROOT_PROOFS: Startup<bool> = startup(
    "BUZZ_GIT_LEGACY_ROOT_PROOFS",
    GIT,
    strict_bool!("BUZZ_GIT_LEGACY_ROOT_PROOFS", true),
    "Allow legacy repository-root proofs as a fallback in NIP-FI Enforce. Set false to require exact Git endpoint and method proofs.",
);
pub static SERVE_GIT_WEB_GUI: Startup<bool> = startup(
    "BUZZ_SERVE_GIT_WEB_GUI",
    GIT,
    Parse::Lenient(false, true_or_1),
    "Serve the git web GUI.",
);

// ── Push ───────────────────────────────────────────────────────────────────

const PUSH: &str = "Push notifications";

pub static PUSH_ENABLED: Startup<bool> = startup(
    "BUZZ_PUSH_ENABLED",
    PUSH,
    strict_bool!("BUZZ_PUSH_ENABLED", false),
    "Send push notifications; needs BUZZ_PUSH_GATEWAY_DELIVERY_URL.",
);
pub static PUSH_SKIP_AGENTS_ONLY_ENABLED: Startup<bool> = startup(
    "BUZZ_PUSH_SKIP_AGENTS_ONLY_ENABLED",
    PUSH,
    Parse::Lenient(false, exactly_true),
    "Skip pushes for agents-only messages unless they tag the reader; agents-only thread titles always (exactly true). Applies only to NIP-PL v2 leases that set skip_aware.",
);
pub static PUSH_LEASE_V2_ADVERTISED: Startup<bool> = startup(
    "BUZZ_PUSH_LEASE_V2_ADVERTISED",
    PUSH,
    Parse::Lenient(false, exactly_true),
    "Set to exactly true to list buzz-push-lease-v2 in NIP-11. Keep off until every node behind the origin accepts NIP-PL lease v2. This token only signals lease support. Clients must check buzz-v1-push-eligible separately for signed preview lookups. Disable advertisement before rollback.",
);
pub static PUSH_EXECUTOR_KEY_ID: Startup<Text> = startup(
    "BUZZ_PUSH_EXECUTOR_KEY_ID",
    PUSH,
    Parse::Lenient(Cow::Borrowed("relay-v1"), text),
    "Key id the relay signs push deliveries with (1..=64 bytes).",
);
pub static PUSH_GATEWAY_DELIVERY_URL: Startup<Result<String, std::env::VarError>> = startup(
    "BUZZ_PUSH_GATEWAY_DELIVERY_URL",
    PUSH,
    Parse::Custom(Ok),
    "Push gateway /v1/deliveries URL; validated against BUZZ_PUSH_ENABLED.",
);
pub static PUSH_GATEWAY_TIMEOUT_MS: Startup<u64> = startup(
    "BUZZ_PUSH_GATEWAY_TIMEOUT_MS",
    PUSH,
    Parse::Strict(2_000, |raw| {
        raw.parse::<u64>()
            .ok()
            .filter(|millis| (100..=10_000).contains(millis))
            .ok_or_else(|| {
                "BUZZ_PUSH_GATEWAY_TIMEOUT_MS must be an integer in 100..=10000".to_string()
            })
    }),
    "Push gateway timeout in ms.",
);

// ── Policy ─────────────────────────────────────────────────────────────────

const POLICY: &str = "Join policy";
const MAX_POLICY_MARKDOWN_BYTES: usize = 256 * 1024;

macro_rules! policy_markdown {
    ($name:literal) => {{
        fn parse(raw: Result<String, std::env::VarError>) -> Result<Option<String>, String> {
            let value = raw
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            if value
                .as_ref()
                .is_some_and(|value| value.len() > MAX_POLICY_MARKDOWN_BYTES)
            {
                return Err(format!(
                    "{} must contain at most {MAX_POLICY_MARKDOWN_BYTES} bytes",
                    $name
                ));
            }
            Ok(value)
        }
        Parse::Custom(parse)
    }};
}

pub static TERMS_OF_SERVICE_MARKDOWN: Startup<Option<String>> = startup(
    "BUZZ_TERMS_OF_SERVICE_MARKDOWN",
    POLICY,
    policy_markdown!("BUZZ_TERMS_OF_SERVICE_MARKDOWN"),
    "Terms of service shown at join (Markdown, at most 256 KiB).",
);
pub static PRIVACY_POLICY_MARKDOWN: Startup<Option<String>> = startup(
    "BUZZ_PRIVACY_POLICY_MARKDOWN",
    POLICY,
    policy_markdown!("BUZZ_PRIVACY_POLICY_MARKDOWN"),
    "Privacy policy shown at join (Markdown, at most 256 KiB).",
);
pub static INVITE_V1_INVALID_AFTER: Startup<Option<u64>> = startup(
    "BUZZ_INVITE_V1_INVALID_AFTER",
    POLICY,
    Parse::Custom(|raw| match raw {
        Ok(raw) => crate::config::parse_invite_v1_cutoff(Some(&raw)).map_err(message),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("BUZZ_INVITE_V1_INVALID_AFTER must be valid Unicode".into())
        }
    }),
    "UTC RFC 3339 time after which v1 invites stop working.",
);

// ── Admin and web ──────────────────────────────────────────────────────────

const ADMIN: &str = "Admin and web UI";

pub static ADMIN_HOST: Startup<Option<Text>> = startup(
    "BUZZ_ADMIN_HOST",
    ADMIN,
    Parse::Lenient(None, nonblank),
    "Authority the admin dashboard and API answer on; unset turns them off.",
);
pub static ADMIN_AUTH: Startup<Option<Text>> = startup(
    "BUZZ_ADMIN_AUTH",
    ADMIN,
    Parse::Lenient(None, nonblank),
    "Admin API auth: nip98 (default) or disabled.",
);
pub static ADMIN_TOKEN: Startup<bool> = secret(
    "BUZZ_ADMIN_TOKEN",
    ADMIN,
    Parse::Custom(|raw| Ok(!matches!(raw, Err(std::env::VarError::NotPresent)))),
    "Removed; setting it logs a warning.",
);
pub static ADMIN_WEB_DIR: Startup<Option<Text>> = startup(
    "BUZZ_ADMIN_WEB_DIR",
    ADMIN,
    Parse::Lenient(None, nonblank),
    "Serve the admin UI from this directory (must hold index.html).",
);
pub static WEB_DIR: Startup<Option<Text>> = startup(
    "BUZZ_WEB_DIR",
    ADMIN,
    Parse::Lenient(None, nonblank),
    "Serve the web UI from this directory (must hold index.html).",
);
pub static KLIPY_API_KEY: Startup<Option<Text>> = secret(
    "BUZZ_KLIPY_API_KEY",
    ADMIN,
    Parse::Lenient(None, nonblank),
    "Klipy GIF search API key; unset turns GIF search off.",
);

// ── Buzz v1 ────────────────────────────────────────────────────────────────

const V1: &str = "Buzz v1";

pub static V1_ENABLED: Startup<bool> = startup(
    "BUZZ_V1_ENABLED",
    V1,
    Parse::Lenient(false, exactly_true),
    "Serve the Buzz v1 protocol (exactly true).",
);
pub static V1_RETENTION_SECONDS: Startup<Result<String, std::env::VarError>> = startup(
    "BUZZ_V1_RETENTION_SECONDS",
    V1,
    Parse::Custom(Ok),
    "Personal read retention in seconds; read only when v1 is enabled.",
);
pub static V1_READ_STATE_SIGNAL_ENABLED: Startup<bool> = startup(
    "BUZZ_V1_READ_STATE_SIGNAL_ENABLED",
    V1,
    Parse::Lenient(false, exactly_true),
    "Send and advertise the Buzz v1 read-state signal (exactly true); needs v1 enabled.",
);
pub static MEMBERSHIP_SNAPSHOT_ENABLED: Startup<bool> = startup(
    "BUZZ_MEMBERSHIP_SNAPSHOT_ENABLED",
    V1,
    Parse::Lenient(false, exactly_true),
    "Publish membership snapshots (exactly true).",
);
pub static MEMBERSHIP_PUBLIC_ENABLED: Startup<bool> = startup(
    "BUZZ_MEMBERSHIP_PUBLIC_ENABLED",
    V1,
    Parse::Lenient(false, exactly_true),
    "Make membership public (exactly true).",
);
pub static LIVE_MENTIONS_ENABLED: Startup<bool> = startup(
    "BUZZ_LIVE_MENTIONS_ENABLED",
    SERVER,
    Parse::Lenient(false, exactly_true),
    "Serve live mention subscriptions across readable channels (exactly true).",
);

// ── Feature flag provider ──────────────────────────────────────────────────

const PROVIDER: &str = "Feature flag provider";

pub static FEATURE_FLAGS_PROVIDER: Startup<Option<Text>> = startup(
    "BUZZ_FEATURE_FLAGS_PROVIDER",
    PROVIDER,
    Parse::Lenient(None, nonblank),
    "Live-setting provider: static (default) or launchdarkly.",
);
pub static LAUNCHDARKLY_SDK_KEY: Startup<Option<Text>> = secret(
    "BUZZ_LAUNCHDARKLY_SDK_KEY",
    PROVIDER,
    Parse::Lenient(None, unless_blank),
    "LaunchDarkly server SDK key; required for launchdarkly.",
);
pub static LAUNCHDARKLY_RELAY_PROXY_URL: Startup<Option<Text>> = startup(
    "BUZZ_LAUNCHDARKLY_RELAY_PROXY_URL",
    PROVIDER,
    Parse::Lenient(None, unless_blank),
    "LaunchDarkly Relay Proxy URL.",
);

// ── Inert ──────────────────────────────────────────────────────────────────

/// Vars that are no longer read.
pub static RETIRED: [Retired; 5] = [
    Retired {
        name: "BUZZ_RATE_LIMIT_AGENT_STANDARD_API_CALLS_PER_MIN",
        note: "agent API calls are not rate limited",
    },
    Retired {
        name: "BUZZ_REQUIRE_MEDIA_GET_AUTH",
        note: "GET/HEAD /media/* always require Blossom t=get auth plus relay membership; \
               a value of `false` does not re-open unauthenticated media reads",
    },
    Retired {
        name: "BUZZ_REQUIRE_MEDIA_READ_AUTH",
        note: "GET/HEAD /media/* always require Blossom t=get auth plus relay membership; \
               a value of `false` does not re-open unauthenticated media reads",
    },
    Retired {
        name: "BUZZ_NIP_FI_MAXIMUM_ASSERTION_AGE_SECS",
        note: "set `maximum_assertion_age_seconds` on each issuer in BUZZ_NIP_FI_ISSUERS instead",
    },
    Retired {
        name: "BUZZ_HUDDLE_AUDIO_AVAILABLE",
        note: "huddles run on LiveKit; set BUZZ_LIVEKIT_URL to enable them",
    },
];

// ── Live ───────────────────────────────────────────────────────────────────

const CONCURRENCY: &str = "Concurrency";
const RATE_LIMITS: &str = "Rate limits";
const SCHEDULED: &str = "Scheduled sends";

pub static HISTORY_READS_CAP: Live<i64> = Live {
    env: "BUZZ_CONCURRENCY_HISTORY_READS",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_HISTORY_READS"),
    key: "buzz.relay.concurrency.history-reads",
    default: 0,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: CONCURRENCY,
    doc: "Concurrent history reads; 0 or below is unlimited.",
};
pub static AUTH_CAP: Live<i64> = Live {
    env: "BUZZ_CONCURRENCY_AUTH",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_AUTH"),
    key: "buzz.relay.concurrency.auth",
    default: 0,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: CONCURRENCY,
    doc: "Concurrent auth checks; 0 or below is unlimited.",
};
pub static STRONG_READS_CAP: Live<i64> = Live {
    env: "BUZZ_CONCURRENCY_STRONG_READS",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_CONCURRENCY_STRONG_READS"),
    key: "buzz.relay.concurrency.strong-reads",
    default: 0,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: CONCURRENCY,
    doc: "Concurrent strongly consistent reads; 0 or below is unlimited.",
};
pub static SCHEDULED_SENDS_ENABLED: Live<bool> = Live {
    env: "BUZZ_SCHEDULED_SENDS_ENABLED",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ENABLED"),
    key: "buzz.relay.scheduled-sends.enabled",
    default: false,
    scope: Scope::Community,
    check: crate::settings::registry::any,
    group: SCHEDULED,
    doc: "Release scheduled messages.",
};
pub static SCHEDULED_SENDS_ACCEPTING: Live<bool> = Live {
    env: "BUZZ_SCHEDULED_SENDS_ACCEPTING",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SCHEDULED_SENDS_ACCEPTING"),
    key: "buzz.relay.scheduled-sends.accepting",
    default: false,
    scope: Scope::Community,
    check: crate::settings::registry::any,
    group: SCHEDULED,
    doc: "Accept new scheduled messages.",
};

/// Where search reads go. The variants' order is the provider's integer
/// encoding.
impl SettingEnum for buzz_search::BackendSetting {
    const VARIANTS: &'static [(&'static str, Self)] = &[
        ("postgres", Self::Postgres),
        ("shadow", Self::Shadow),
        ("opensearch", Self::OpenSearch),
    ];
    fn parse_number(raw: &str) -> Option<Self> {
        match raw {
            "0" => Some(Self::Postgres),
            "1" => Some(Self::Shadow),
            "2" => Some(Self::OpenSearch),
            _ => None,
        }
    }
    fn parse_legacy(raw: &str) -> Self {
        // The old integer flag: 1 shadow, 2 OpenSearch, anything else Postgres.
        match raw.parse::<i64>() {
            Ok(1) => Self::Shadow,
            Ok(2) => Self::OpenSearch,
            _ => Self::Postgres,
        }
    }
}

pub static SEARCH_BACKEND_MODE: Live<Choice<buzz_search::BackendSetting>> = Live {
    env: "BUZZ_SEARCH_BACKEND",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND"),
    key: "buzz.relay.search.backend",
    default: Choice(buzz_search::BackendSetting::Postgres),
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: SEARCH,
    doc: "Search backend: 0 postgres, 1 shadow, 2 opensearch (the env var also accepts the names).",
};
pub static SEARCH_SHADOW_SAMPLE_PERCENT: Live<i64> = Live {
    env: "BUZZ_SEARCH_SHADOW_SAMPLE_PERCENT",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_SHADOW_SAMPLE_PERCENT"),
    key: "buzz.relay.search.shadow-sample-percent",
    default: 100,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: SEARCH,
    doc: "Percent of searches mirrored in shadow mode, clamped to 0..=100.",
};

pub static SEARCH_INDEXER_WORKER_LIMIT: Live<i64> = Live {
    env: "BUZZ_SEARCH_INDEXER_WORKER_LIMIT",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_INDEXER_WORKERS"),
    key: "buzz.relay.search.indexer-workers",
    default: 0,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: SEARCH,
    doc: "Lowers the indexer's drain workers below BUZZ_SEARCH_INDEXER_WORKERS; 0 or below means that count.",
};

pub static SEARCH_BACKFILL_ENABLED: Live<bool> = Live {
    env: "BUZZ_SEARCH_BACKFILL_ENABLED",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKFILL_ENABLED"),
    key: "buzz.relay.search.backfill-enabled",
    default: true,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: SEARCH,
    doc: "false pauses search backfill; new messages still index.",
};

pub static SEARCH_INDEXER_ENABLED: Live<bool> = Live {
    env: "BUZZ_SEARCH_INDEXER_ENABLED",
    alias: Some("BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_INDEXER_ENABLED"),
    key: "buzz.relay.search.indexer-enabled",
    default: true,
    scope: Scope::Process,
    check: crate::settings::registry::any,
    group: SEARCH,
    doc: "false pauses all search indexing; the outbox keeps its rows.",
};

fn positive_limit(value: u64) -> bool {
    value > 0
}

macro_rules! rate_limit {
    ($id:ident, $env:literal, $key:literal, $default:expr, $doc:literal) => {
        pub static $id: Live<u64> = Live {
            env: $env,
            alias: None,
            key: $key,
            default: $default,
            scope: Scope::Community,
            check: positive_limit,
            group: RATE_LIMITS,
            doc: $doc,
        };
    };
}

rate_limit!(
    HUMAN_MESSAGES_PER_MIN,
    "BUZZ_RATE_LIMIT_HUMAN_MESSAGES_PER_MIN",
    "buzz.relay.rate-limits.human-messages-per-min",
    60,
    "Messages per minute per human pubkey."
);
rate_limit!(
    AGENT_STANDARD_MESSAGES_PER_MIN,
    "BUZZ_RATE_LIMIT_AGENT_STANDARD_MESSAGES_PER_MIN",
    "buzz.relay.rate-limits.agent-standard-messages-per-min",
    120,
    "Messages per minute per standard agent."
);
rate_limit!(
    AGENT_ELEVATED_MESSAGES_PER_MIN,
    "BUZZ_RATE_LIMIT_AGENT_ELEVATED_MESSAGES_PER_MIN",
    "buzz.relay.rate-limits.agent-elevated-messages-per-min",
    300,
    "Messages per minute per elevated agent, floored at the standard limit."
);
rate_limit!(
    AGENT_PLATFORM_MESSAGES_PER_MIN,
    "BUZZ_RATE_LIMIT_AGENT_PLATFORM_MESSAGES_PER_MIN",
    "buzz.relay.rate-limits.agent-platform-messages-per-min",
    600,
    "Messages per minute per platform agent, floored at the elevated limit."
);
rate_limit!(
    HUMAN_WS_EVENTS_PER_SEC,
    "BUZZ_RATE_LIMIT_HUMAN_WS_EVENTS_PER_SEC",
    "buzz.relay.rate-limits.human-ws-events-per-sec",
    10,
    "WebSocket events per second for each pubkey (humans and agents) in a community, shared across its connections; enforced as 5x this value per fixed 5-second window."
);
rate_limit!(
    HUMAN_API_CALLS_PER_MIN,
    "BUZZ_RATE_LIMIT_HUMAN_API_CALLS_PER_MIN",
    "buzz.relay.rate-limits.human-api-calls-per-min",
    300,
    "REST API calls per minute for each pubkey (humans and agents) in a community."
);
rate_limit!(
    GIF_SEARCHES_PER_MIN,
    "BUZZ_RATE_LIMIT_GIF_SEARCHES_PER_MIN",
    "buzz.relay.rate-limits.gif-searches-per-min",
    30,
    "GIF searches per minute per pubkey."
);

// ── Identity federation (NIP-FI) ──────────────────────────────────────────────

const NIP_FI: &str = "Identity federation (NIP-FI)";

/// A setting validated together with others, read raw from the snapshot.
macro_rules! raw {
    ($id:ident, $name:literal, $group:expr, $doc:literal) => {
        pub static $id: Startup<Result<String, std::env::VarError>> =
            startup($name, $group, Parse::Custom(Ok), $doc);
    };
}

raw!(
    NIP_FI_MODE,
    "BUZZ_NIP_FI_MODE",
    NIP_FI,
    "off, shadow or enforce (default off)."
);
raw!(
    NIP_FI_ENFORCE_PERCENT,
    "BUZZ_NIP_FI_ENFORCE_PERCENT",
    NIP_FI,
    "Share of communities enforced, 0..=100 (default 100)."
);
raw!(
    NIP_FI_COMMUNITY_SOURCE,
    "BUZZ_NIP_FI_COMMUNITY_SOURCE",
    NIP_FI,
    "env or database (default env)."
);
raw!(
    NIP_FI_COMMUNITIES,
    "BUZZ_NIP_FI_COMMUNITIES",
    NIP_FI,
    "JSON array of communities and their authorized issuers."
);
raw!(
    NIP_FI_ISSUERS,
    "BUZZ_NIP_FI_ISSUERS",
    NIP_FI,
    "JSON array of issuer configs; required when admission evaluates."
);
raw!(
    NIP_FI_PROVISION_BINDING,
    "BUZZ_NIP_FI_PROVISION_BINDING",
    NIP_FI,
    "JSON provisioning binding policy; must not cover a BUZZ_NIP_FI_COMMUNITIES host."
);
raw!(
    NIP_FI_MAX_CONNECTION_LIFETIME_SECS,
    "BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS",
    NIP_FI,
    "Longest a federated connection lives."
);
raw!(
    NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER,
    "BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER",
    NIP_FI,
    "Disconnect records kept per issuer, 1..=10,000,000."
);
raw!(
    NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX,
    "BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX",
    NIP_FI,
    "Cached host misses, 1..=1,000,000 (default 100,000)."
);
raw!(
    NIP_FI_RESOLVER_MAX_INFLIGHT,
    "BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT",
    NIP_FI,
    "Concurrent host lookups, kept below BUZZ_DB_POOL_SIZE (default 8)."
);
raw!(
    NIP_FI_SNAPSHOT_MAX_ROWS,
    "BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS",
    NIP_FI,
    "Community-issuer pairs in the resolver snapshot, at most 10,000,000."
);
raw!(
    NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS,
    "BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS",
    NIP_FI,
    "Resolver snapshot refresh timeout, shorter than the refresh interval."
);
pub static NIP_FI_ACCEPT_SHADOW_DISCONNECTS: Startup<bool> = startup(
    "BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS",
    NIP_FI,
    strict_bool!("BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS", false),
    "Accept issuer disconnects in shadow; needs BUZZ_NIP_FI_MODE=enforce.",
);
pub static NIP_FI_CHANGES: Startup<bool> = startup(
    "BUZZ_NIP_FI_CHANGES",
    NIP_FI,
    strict_bool!("BUZZ_NIP_FI_CHANGES", false),
    "Serve the NIP-FI change feed.",
);

// ── Database sessions ─────────────────────────────────────────────────────────

raw!(
    DB_LOCK_TIMEOUT_MS,
    "BUZZ_DB_LOCK_TIMEOUT_MS",
    DATABASE,
    "Postgres lock_timeout; 0 disables; invalid keeps the default."
);
raw!(
    DB_IDLE_TXN_TIMEOUT_MS,
    "BUZZ_DB_IDLE_TXN_TIMEOUT_MS",
    DATABASE,
    "Postgres idle_in_transaction_session_timeout; 0 disables."
);
raw!(
    DB_STATEMENT_TIMEOUT_MS,
    "BUZZ_DB_STATEMENT_TIMEOUT_MS",
    DATABASE,
    "Postgres statement_timeout, clamped at connect."
);

// ── Process ───────────────────────────────────────────────────────────────────

const PROCESS: &str = "Process";

/// A process setting parsed by today's `process_env` function.
macro_rules! process {
    ($id:ident, $name:literal, $ty:ty, $parse:path, $doc:literal) => {
        pub static $id: Startup<$ty> = startup(
            $name,
            PROCESS,
            {
                fn parse(raw: Result<String, std::env::VarError>) -> Result<$ty, String> {
                    Ok($parse(raw.ok().as_deref()))
                }
                Parse::Custom(parse)
            },
            $doc,
        );
    };
}

use crate::process_env as pe;
#[cfg(feature = "nip-fi-conformance-breakpoint")]
process!(
    NIP_FI_CONFORMANCE_BREAKPOINT,
    "BUZZ_NIP_FI_CONFORMANCE_BREAKPOINT",
    bool,
    pe::opt_in,
    "Arm NIP-FI replay for a closed, initially empty conformance run."
);
#[cfg(feature = "nip-fi-conformance-breakpoint")]
raw!(
    NIP_FI_CONFORMANCE_SYNTHETIC_FAULT,
    "BUZZ_NIP_FI_CONFORMANCE_SYNTHETIC_FAULT",
    NIP_FI,
    "Inject admit_disabled or impl_bug in an armed conformance run."
);
process!(
    AUTO_MIGRATE,
    "BUZZ_AUTO_MIGRATE",
    bool,
    pe::opt_in,
    "Run database migrations at startup."
);
process!(
    AUTOMATIC_BACKFILLS,
    "BUZZ_AUTOMATIC_BACKFILLS",
    bool,
    pe::opt_in,
    "Run registered data backfills automatically (docs/data-backfills.md)."
);
process!(
    EXAMPLE_BACKFILL,
    "BUZZ_EXAMPLE_BACKFILL",
    bool,
    pe::opt_in,
    "Register the read-only example backfill (docs/data-backfills.md)."
);
raw!(
    GIT_RELAY_TRACE,
    "BUZZ_GIT_RELAY_TRACE",
    PROCESS,
    "New JSONL file for Git authorization traces in builds with the git-auth-trace feature. Unset or empty disables tracing."
);
process!(
    GIT_CONFORMANCE_PROBE,
    "BUZZ_GIT_CONFORMANCE_PROBE",
    bool,
    pe::git_conformance_probe,
    "Run the git storage conformance probe before the mesh boots."
);
process!(
    GIT_PROBE_WRITERS,
    "BUZZ_GIT_PROBE_WRITERS",
    usize,
    pe::git_probe_writers,
    "Concurrent writers in the git probe race."
);
process!(
    GIT_PROBE_ROUNDS,
    "BUZZ_GIT_PROBE_ROUNDS",
    usize,
    pe::git_probe_rounds,
    "Rounds in the git probe race."
);
process!(
    RECONCILE_CHANNELS,
    "BUZZ_RECONCILE_CHANNELS",
    bool,
    pe::reconcile_channels,
    "Reconcile every channel at startup (dev and CI)."
);
process!(
    REAPER_INTERVAL_SECS,
    "BUZZ_REAPER_INTERVAL_SECS",
    u64,
    pe::reaper_interval_secs,
    "Ephemeral channel reaper interval."
);
process!(
    REMINDER_SCHEDULER_INTERVAL_SECS,
    "SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS",
    u64,
    pe::reminder_scheduler_interval_secs,
    "Reminder scheduler interval."
);
process!(
    REMINDER_SCHEDULER_BATCH_LIMIT,
    "SPROUT_REMINDER_SCHEDULER_BATCH_LIMIT",
    i64,
    pe::reminder_scheduler_batch_limit,
    "Reminders released per scheduler pass."
);
process!(
    MAX_NOT_BEFORE_DELTA,
    "SPROUT_MAX_NOT_BEFORE_DELTA",
    u64,
    pe::max_not_before_delta,
    "Furthest ahead a reminder may be scheduled, in seconds; advertised in NIP-11."
);
process!(
    COMMUNITY_REVALIDATE_INTERVAL_SECS,
    "BUZZ_COMMUNITY_REVALIDATE_INTERVAL_SECS",
    u64,
    pe::community_revalidate_interval_secs,
    "Community revalidation interval."
);
process!(
    POOL_METRICS_INTERVAL_SECS,
    "BUZZ_POOL_METRICS_INTERVAL_SECS",
    u64,
    pe::pool_metrics_interval_secs,
    "Database pool metrics interval."
);
process!(
    USAGE_METRICS_INTERVAL_SECS,
    "BUZZ_USAGE_METRICS_INTERVAL_SECS",
    u64,
    pe::usage_metrics_interval_secs,
    "Usage metrics interval."
);
raw!(
    USAGE_METRICS_IDLE_TIMEOUT_SECS,
    "BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS",
    PROCESS,
    "Usage metrics idle timeout; defaults from the interval."
);
raw!(
    MESH_ADVERTISE_ADDR,
    "BUZZ_MESH_ADVERTISE_ADDR",
    MESH,
    "Address peers dial; else POD_IP with the bound port."
);
raw!(
    POD_IP,
    "POD_IP",
    MESH,
    "Pod IP (Kubernetes Downward API), for the mesh advertise address."
);
pub static DISCOVERY_REPAIR_LOOKBACK_HOURS: Startup<i64> = startup(
    "BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS",
    PROCESS,
    Parse::Custom(|raw| {
        Ok(crate::handlers::discovery_repair::lookback_hours_from_env(
            raw,
        ))
    }),
    "Missing channel discovery repair lookback at startup; 0 disables.",
);
pub static STORAGE_METRICS: Startup<crate::storage_sweep::StorageMetricsMode> = startup(
    "BUZZ_STORAGE_METRICS",
    PROCESS,
    Parse::Custom(|raw| {
        Ok(crate::storage_sweep::parse_storage_metrics_mode(
            raw.ok().as_deref(),
        ))
    }),
    "Storage metrics reader: on unless off.",
);

// Read before logging starts, straight from the process environment.
raw!(RUST_LOG, "RUST_LOG", PROCESS, "Log filter.");
raw!(
    OTEL_FILTER,
    "BUZZ_OTEL_FILTER",
    PROCESS,
    "Trace export filter."
);
raw!(
    OTEL_SERVICE_NAME,
    "OTEL_SERVICE_NAME",
    PROCESS,
    "Trace service name (default buzz-relay)."
);
raw!(
    OTEL_EXPORTER_OTLP_ENDPOINT,
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    PROCESS,
    "OTLP endpoint; trace export is on when set."
);

/// Every setting the relay reads.
pub static RELAY_SETTINGS: Registry = Registry {
    startup: STARTUP,
    live: &[
        &HISTORY_READS_CAP,
        &AUTH_CAP,
        &STRONG_READS_CAP,
        &SCHEDULED_SENDS_ENABLED,
        &SCHEDULED_SENDS_ACCEPTING,
        &SEARCH_BACKEND_MODE,
        &SEARCH_SHADOW_SAMPLE_PERCENT,
        &SEARCH_INDEXER_WORKER_LIMIT,
        &SEARCH_BACKFILL_ENABLED,
        &SEARCH_INDEXER_ENABLED,
        &HUMAN_MESSAGES_PER_MIN,
        &AGENT_STANDARD_MESSAGES_PER_MIN,
        &AGENT_ELEVATED_MESSAGES_PER_MIN,
        &AGENT_PLATFORM_MESSAGES_PER_MIN,
        &HUMAN_WS_EVENTS_PER_SEC,
        &HUMAN_API_CALLS_PER_MIN,
        &GIF_SEARCHES_PER_MIN,
    ],
    retired: &RETIRED,
};

static STARTUP: &[&dyn StartupSetting] = &[
    &BIND_ADDR,
    &RELAY_URL,
    &PAIRING_RELAY_URL,
    &WEBHOOK_GATEWAY_API,
    &MAX_CONNECTIONS,
    &MAX_CONCURRENT_HANDLERS,
    &SEND_BUFFER,
    &MAX_FRAME_BYTES,
    &SLOW_CLIENT_GRACE_LIMIT,
    &CLIENT_IP_HEADER,
    &CORS_ORIGINS,
    &RELAY_PRIVATE_KEY,
    &UDS_PATH,
    &HEALTH_PORT,
    &METRICS_PORT,
    &DRAIN_JITTER_MS,
    &MULTI_COMMUNITY_RELAY,
    &EPHEMERAL_TTL_OVERRIDE,
    &LIVEKIT_URL,
    &LIVEKIT_API_URL,
    &LIVEKIT_API_KEY,
    &LIVEKIT_API_SECRET,
    &LIVEKIT_ROOM_PREFIX,
    &LIVEKIT_LEASE_SECONDS,
    &LIVEKIT_SWEEP_SECONDS,
    &DATABASE_URL,
    &READ_DATABASE_URL,
    &REPLICA_HEAD_MAX_AGE_SECS,
    &REPLICA_READ_MAX_AGE_MS,
    &REPLICA_FENCE_PROBE_INTERVAL_MS,
    &REDIS_URL,
    &MAX_COMMUNITIES_PER_OWNER,
    &DB_POOL_SIZE,
    &DB_READ_POOL_SIZE,
    &DB_PRIMARY_SEARCH_POOL_SIZE,
    &DB_READ_POOL_MIN,
    &DB_MAX_LIFETIME_SECS,
    &DB_MAX_LIFETIME_JITTER_SECS,
    &PARTITION_AUDIT_INTERVAL_SECS,
    &PARTITION_MANAGER_CREATE_ENABLED,
    &PARTITION_MANAGER_ADVANCE_ENABLED,
    &USER_MENTIONS_INDEX,
    &REQUIRE_AUTH_TOKEN,
    &PUBKEY_ALLOWLIST,
    &REQUIRE_RELAY_MEMBERSHIP,
    &ALLOW_NIP_OA_AUTH,
    &AGENT_BINDINGS,
    &WORKFLOW_ALLOW_HTTP_WEBHOOKS,
    &AGE_ATTESTATION_REQUIRED,
    &MEDIA_READ_MODE,
    &GROUPS_ENABLED,
    &MENTIONABLE_GROUPS,
    &AUDIT_ENABLED,
    &WORKFLOW_AGENT_MENTIONS,
    &MESH_ENABLED,
    &MESH_BIND_ADDR,
    &MESH_DEMO_ECHO,
    &RELAY_OWNER_PUBKEY,
    &RELAY_OPERATOR_API_ORIGIN,
    &RELAY_OPERATOR_PUBKEYS,
    &OPERATOR_LISTENERS,
    &OPERATOR_LISTENER_TIMEOUT_MS,
    &STORAGE_USAGE_URL,
    &OPENSEARCH_URL,
    &OPENSEARCH_USERNAME,
    &OPENSEARCH_PASSWORD,
    &OPENSEARCH_AWS_SIGV4_SERVICE,
    &OPENSEARCH_AWS_REGION,
    &OPENSEARCH_INDEX_SHARDS,
    &OPENSEARCH_INDEX_REPLICAS,
    &OPENSEARCH_INDEX_REFRESH_INTERVAL,
    &AWS_REGION,
    &AWS_DEFAULT_REGION,
    &SEARCH_INDEXER_WORKERS,
    &SEARCH_INDEXER_BATCH_SIZE,
    &S3_ENDPOINT,
    &S3_ACCESS_KEY,
    &S3_SECRET_KEY,
    &S3_BUCKET,
    &S3_REGION,
    &S3_ADDRESSING_STYLE,
    &MAX_IMAGE_BYTES,
    &MAX_GIF_BYTES,
    &MAX_VIDEO_BYTES,
    &MAX_VIDEO_DURATION_SECS,
    &MAX_FILE_BYTES,
    &MEDIA_BASE_URL,
    &MEDIA_UPLOAD_RECORDS,
    &MEDIA_UPLOAD_IP_HEADER,
    &MEDIA_UPLOAD_PORT_HEADER,
    &MEDIA_MAX_CONCURRENT_UPLOADS,
    &MEDIA_MAX_CONCURRENT_UPLOADS_PER_PUBKEY,
    &MEDIA_UPLOADS_PER_MINUTE,
    &GIT_REPO_PATH,
    &GIT_PACK_CACHE_PATH,
    &GIT_MAX_PACK_BYTES,
    &GIT_MAX_REPO_BYTES,
    &GIT_PACK_CACHE_MAX_BYTES,
    &GIT_PACK_CACHE_MAX_CONCURRENT_POPULATIONS,
    &GIT_MAX_REPOS_PER_PUBKEY,
    &GIT_MAX_CONCURRENT_OPS,
    &GIT_HOOK_HMAC_SECRET,
    &GIT_LEGACY_ROOT_PROOFS,
    &SERVE_GIT_WEB_GUI,
    &PUSH_ENABLED,
    &PUSH_SKIP_AGENTS_ONLY_ENABLED,
    &PUSH_LEASE_V2_ADVERTISED,
    &PUSH_EXECUTOR_KEY_ID,
    &PUSH_GATEWAY_DELIVERY_URL,
    &PUSH_GATEWAY_TIMEOUT_MS,
    &TERMS_OF_SERVICE_MARKDOWN,
    &PRIVACY_POLICY_MARKDOWN,
    &INVITE_V1_INVALID_AFTER,
    &ADMIN_HOST,
    &ADMIN_AUTH,
    &ADMIN_TOKEN,
    &ADMIN_WEB_DIR,
    &WEB_DIR,
    &KLIPY_API_KEY,
    &V1_ENABLED,
    &V1_RETENTION_SECONDS,
    &V1_READ_STATE_SIGNAL_ENABLED,
    &MEMBERSHIP_SNAPSHOT_ENABLED,
    &MEMBERSHIP_PUBLIC_ENABLED,
    &LIVE_MENTIONS_ENABLED,
    &FEATURE_FLAGS_PROVIDER,
    &LAUNCHDARKLY_SDK_KEY,
    &LAUNCHDARKLY_RELAY_PROXY_URL,
    #[cfg(feature = "nip-fi-conformance-breakpoint")]
    &NIP_FI_CONFORMANCE_BREAKPOINT,
    #[cfg(feature = "nip-fi-conformance-breakpoint")]
    &NIP_FI_CONFORMANCE_SYNTHETIC_FAULT,
    &NIP_FI_MODE,
    &NIP_FI_ENFORCE_PERCENT,
    &NIP_FI_COMMUNITY_SOURCE,
    &NIP_FI_COMMUNITIES,
    &NIP_FI_ISSUERS,
    &NIP_FI_PROVISION_BINDING,
    &NIP_FI_MAX_CONNECTION_LIFETIME_SECS,
    &NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER,
    &NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX,
    &NIP_FI_RESOLVER_MAX_INFLIGHT,
    &NIP_FI_SNAPSHOT_MAX_ROWS,
    &NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS,
    &NIP_FI_ACCEPT_SHADOW_DISCONNECTS,
    &NIP_FI_CHANGES,
    &DB_LOCK_TIMEOUT_MS,
    &DB_IDLE_TXN_TIMEOUT_MS,
    &DB_STATEMENT_TIMEOUT_MS,
    &AUTO_MIGRATE,
    &AUTOMATIC_BACKFILLS,
    &EXAMPLE_BACKFILL,
    &GIT_RELAY_TRACE,
    &GIT_CONFORMANCE_PROBE,
    &GIT_PROBE_WRITERS,
    &GIT_PROBE_ROUNDS,
    &RECONCILE_CHANNELS,
    &REAPER_INTERVAL_SECS,
    &REMINDER_SCHEDULER_INTERVAL_SECS,
    &REMINDER_SCHEDULER_BATCH_LIMIT,
    &MAX_NOT_BEFORE_DELTA,
    &COMMUNITY_REVALIDATE_INTERVAL_SECS,
    &POOL_METRICS_INTERVAL_SECS,
    &USAGE_METRICS_INTERVAL_SECS,
    &USAGE_METRICS_IDLE_TIMEOUT_SECS,
    &MESH_ADVERTISE_ADDR,
    &POD_IP,
    &DISCOVERY_REPAIR_LOOKBACK_HOURS,
    &STORAGE_METRICS,
    &RUST_LOG,
    &OTEL_FILTER,
    &OTEL_SERVICE_NAME,
    &OTEL_EXPORTER_OTLP_ENDPOINT,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_limit_accepts_only_positive_overrides() {
        let limit = |value: Option<&str>| {
            let pairs: Vec<(&str, &str)> = value
                .map(|v| ("BUZZ_MAX_COMMUNITIES_PER_OWNER", v))
                .into_iter()
                .collect();
            crate::settings::registry::EnvSnapshot::from_pairs(&RELAY_SETTINGS, pairs)
                .unwrap()
                .get(&MAX_COMMUNITIES_PER_OWNER)
                .unwrap()
        };
        let default = buzz_db::relay_members::MAX_COMMUNITIES_PER_OWNER;
        for value in [None, Some("0"), Some("-5"), Some("not-a-number")] {
            assert_eq!(limit(value), default, "{value:?}");
        }
        assert_eq!(limit(Some(" 12 ")), 12);
    }

    const DOC: &str = "docs/relay-settings.md";

    fn reference() -> String {
        // Generate the default binary's reference even in conformance builds.
        #[cfg(feature = "nip-fi-conformance-breakpoint")]
        let excluded = [
            NIP_FI_CONFORMANCE_BREAKPOINT.name,
            NIP_FI_CONFORMANCE_SYNTHETIC_FAULT.name,
        ];
        #[cfg(not(feature = "nip-fi-conformance-breakpoint"))]
        let excluded = [];
        RELAY_SETTINGS.render_reference_excluding(
            "Relay settings",
            "Generated from `crates/buzz-relay/src/settings/mod.rs` by `just relay-settings-doc`; do not edit.",
            &excluded,
        )
    }

    /// The doc is regenerated, never hand-edited: run `just relay-settings-doc`.
    #[test]
    fn relay_settings_doc_is_current() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(DOC);
        if std::env::var_os("BUZZ_WRITE_SETTINGS_DOC").is_some() {
            std::fs::write(&path, reference()).expect("write the doc");
        }
        let on_disk = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(
            on_disk == reference(),
            "{DOC} is stale; run `just relay-settings-doc`"
        );
    }

    /// Access control is fixed for the process: a provider must never be able
    /// to open the relay at runtime.
    #[test]
    fn access_control_settings_are_startup_only() {
        for name in [
            "BUZZ_REQUIRE_AUTH_TOKEN",
            "BUZZ_PUBKEY_ALLOWLIST",
            "BUZZ_REQUIRE_RELAY_MEMBERSHIP",
            "BUZZ_ALLOW_NIP_OA_AUTH",
            "BUZZ_AGE_ATTESTATION_REQUIRED",
            "BUZZ_MEDIA_READ_MODE",
            "RELAY_OPERATOR_PUBKEYS",
            "BUZZ_ADMIN_TOKEN",
            "BUZZ_WORKFLOW_ALLOW_HTTP_WEBHOOKS",
            "BUZZ_NIP_FI_MODE",
            "BUZZ_GIT_LEGACY_ROOT_PROOFS",
        ] {
            assert!(
                RELAY_SETTINGS.startup.iter().any(|s| s.name() == name),
                "{name}"
            );
            assert!(
                RELAY_SETTINGS.live_setting(name).is_none(),
                "{name} must stay startup-only: auth and access-control switches \
                 are env and startup-only, never the flag provider"
            );
        }
    }

    #[test]
    fn env_names_aliases_and_keys_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        let names = RELAY_SETTINGS
            .startup
            .iter()
            .map(|s| s.name())
            .chain(RELAY_SETTINGS.live.iter().flat_map(|s| {
                [Some(s.env()), s.alias(), Some(s.key())]
                    .into_iter()
                    .flatten()
            }))
            .chain(RELAY_SETTINGS.retired.iter().map(|r| r.name));
        for name in names {
            assert!(seen.insert(name), "{name} is declared twice");
        }
    }

    #[test]
    fn live_keys_are_relay_keys() {
        for setting in RELAY_SETTINGS.live {
            assert!(
                setting.key().starts_with("buzz.relay."),
                "{}",
                setting.key()
            );
        }
    }
}
