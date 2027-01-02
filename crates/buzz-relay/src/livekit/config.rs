//! LiveKit deployment settings. Credentials never appear in Debug output.

use std::time::Duration;

use crate::config::ConfigError;

/// Control-plane and client endpoints for one LiveKit installation.
#[derive(Clone)]
pub struct LiveKitConfig {
    /// Client-facing WebSocket URL.
    pub url: String,
    /// HTTP RoomService endpoint.
    pub api_url: String,
    /// Namespace owned by this relay installation.
    pub prefix: String,
    /// Admission lease; tests can shorten it without changing revocation.
    pub lease: Duration,
    /// Maximum interval between scheduled sweeps.
    pub sweep_tick: Duration,
    pub(super) api_key: String,
    pub(super) api_secret: String,
}

impl std::fmt::Debug for LiveKitConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveKitConfig")
            .field("url", &self.url)
            .field("api_url", &self.api_url)
            .field("prefix", &self.prefix)
            .field("lease", &self.lease)
            .field("sweep_tick", &self.sweep_tick)
            .finish_non_exhaustive()
    }
}

/// Longest configurable admission lease.
pub(super) const MAX_LEASE: chrono::TimeDelta = chrono::TimeDelta::seconds(120);

impl LiveKitConfig {
    pub(crate) fn from_env(
        env: &crate::settings::registry::EnvSnapshot,
    ) -> Result<Option<Self>, ConfigError> {
        Self::load(|key| env.var(key).ok())
    }

    fn load(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        let Some(raw) = get("BUZZ_LIVEKIT_URL").filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let url = endpoint(&raw, &["wss", "ws"], "BUZZ_LIVEKIT_URL")?;
        let api_url = match get("BUZZ_LIVEKIT_API_URL") {
            Some(raw) => endpoint(&raw, &["https", "http"], "BUZZ_LIVEKIT_API_URL")?,
            None => {
                let mut api = url.clone();
                let scheme = if url.scheme() == "wss" {
                    "https"
                } else {
                    "http"
                };
                api.set_scheme(scheme)
                    .map_err(|_| invalid("BUZZ_LIVEKIT_URL"))?;
                api
            }
        };
        let prefix = get("BUZZ_LIVEKIT_ROOM_PREFIX").unwrap_or_else(|| "buzz".into());
        // Longest side name: prefix + 2 UUIDs + separators + ":agent:" + key
        // + ":" + admission = 78 + 2*36 + 2 + 7 + 64 + 1 + 32 = 256 bytes.
        // Restrict the namespace before any sweep: an invalid parser prefix would
        // classify every installation's rooms as malformed.
        if prefix.is_empty()
            || prefix.len() > 78
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(invalid("BUZZ_LIVEKIT_ROOM_PREFIX"));
        }
        let required = |key| {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| invalid(key))
        };
        Ok(Some(Self {
            url: url.to_string(),
            api_url: api_url.to_string(),
            prefix,
            api_key: required("BUZZ_LIVEKIT_API_KEY")?,
            api_secret: required("BUZZ_LIVEKIT_API_SECRET")?,
            lease: seconds(
                &get,
                "BUZZ_LIVEKIT_LEASE_SECONDS",
                120,
                1,
                MAX_LEASE.num_seconds() as u64,
            )?,
            sweep_tick: seconds(&get, "BUZZ_LIVEKIT_SWEEP_SECONDS", 30, 1, 30)?,
        }))
    }
}

fn invalid(key: &str) -> ConfigError {
    ConfigError::InvalidValue(format!("{key} is missing or invalid"))
}

fn endpoint(raw: &str, schemes: &[&str], key: &str) -> Result<url::Url, ConfigError> {
    let url = url::Url::parse(raw).map_err(|_| invalid(key))?;
    if !schemes.contains(&url.scheme())
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(invalid(key));
    }
    Ok(url)
}

fn seconds(
    get: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> Result<Duration, ConfigError> {
    let value = match get(key) {
        Some(raw) => raw.parse::<u64>().map_err(|_| invalid(key))?,
        None => default,
    };
    if !(min..=max).contains(&value) {
        return Err(invalid(key));
    }
    Ok(Duration::from_secs(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_is_disabled_or_complete_and_namespace_is_safe() {
        assert!(LiveKitConfig::load(|_| None).unwrap().is_none());
        let base = |key: &str| match key {
            "BUZZ_LIVEKIT_URL" => Some("wss://media.example.org".into()),
            "BUZZ_LIVEKIT_API_KEY" => Some("example-key".into()),
            "BUZZ_LIVEKIT_API_SECRET" => Some("example-secret".into()),
            _ => None,
        };
        let config = LiveKitConfig::load(base).unwrap().unwrap();
        assert_eq!(config.api_url, "https://media.example.org/");
        assert_eq!(config.lease.as_secs(), 120);
        assert!(!format!("{config:?}").contains("example-secret"));
        for (key, value) in [
            ("BUZZ_LIVEKIT_ROOM_PREFIX", ""),
            ("BUZZ_LIVEKIT_ROOM_PREFIX", "buzz:other"),
            ("BUZZ_LIVEKIT_API_SECRET", ""),
            ("BUZZ_LIVEKIT_URL", "https://example.org"),
            ("BUZZ_LIVEKIT_API_URL", "https://user:secret@example.org"),
            ("BUZZ_LIVEKIT_SWEEP_SECONDS", "0"),
            ("BUZZ_LIVEKIT_SWEEP_SECONDS", "31"),
            ("BUZZ_LIVEKIT_LEASE_SECONDS", "121"),
        ] {
            assert!(
                LiveKitConfig::load(|k| if k == key {
                    Some(value.into())
                } else {
                    base(k)
                })
                .is_err(),
                "{key}"
            );
        }
        let config = LiveKitConfig::load(|key| match key {
            "BUZZ_LIVEKIT_LEASE_SECONDS" => Some("20".into()),
            "BUZZ_LIVEKIT_SWEEP_SECONDS" => Some("5".into()),
            _ => base(key),
        })
        .unwrap()
        .unwrap();
        assert_eq!(config.lease.as_secs(), 20);
        assert_eq!(config.sweep_tick.as_secs(), 5);
    }
}
