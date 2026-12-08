//! Explicit operator configuration. Request headers never select a public origin or sink.
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use ipnet::IpNet;
use url::Url;

#[derive(Clone)]
pub(crate) struct Config {
    pub(crate) public_origin: String,
    pub(crate) collector: Url,
    pub(crate) redis_url: Option<String>,
    pub(crate) bind: SocketAddr,
    pub(crate) admin_bind: Option<SocketAddr>,
    pub(crate) local_capacity: usize,
    pub(crate) trusted_proxies: Vec<IpNet>,
    pub(crate) global_per_minute: u64,
    pub(crate) ip_per_minute: u64,
    pub(crate) key_per_minute: u64,
    pub(crate) concurrency: usize,
    pub(crate) timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid or missing configuration: {0}")]
pub(crate) struct ConfigError(&'static str);

impl Config {
    pub(crate) fn from_env() -> Result<Self, ConfigError> {
        let get = |key: &str| std::env::var(key).ok();
        Self::from_values(get)
    }
    fn from_values(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let public_origin = get("PUBLIC_BASE_URL").ok_or(ConfigError("PUBLIC_BASE_URL"))?;
        let origin = Url::parse(&public_origin).map_err(|_| ConfigError("PUBLIC_BASE_URL"))?;
        if origin.scheme() != "https"
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.origin().ascii_serialization() != public_origin
            || public_origin.contains('*')
        {
            return Err(ConfigError(
                "PUBLIC_BASE_URL must be an exact canonical HTTPS origin",
            ));
        }
        let endpoint =
            get("OTEL_COLLECTOR_ENDPOINT").ok_or(ConfigError("OTEL_COLLECTOR_ENDPOINT"))?;
        let mut collector =
            Url::parse(&endpoint).map_err(|_| ConfigError("OTEL_COLLECTOR_ENDPOINT"))?;
        if !matches!(collector.scheme(), "http" | "https")
            || collector.host_str().is_none()
            || !collector.username().is_empty()
            || collector.password().is_some()
            || collector.query().is_some()
            || collector.fragment().is_some()
        {
            return Err(ConfigError("OTEL_COLLECTOR_ENDPOINT"));
        }
        let path = format!("{}/v1/logs", collector.path().trim_end_matches('/'));
        collector.set_path(&path);
        let redis_url = get("REDIS_URL");
        if let Some(value) = &redis_url {
            let redis = Url::parse(value).map_err(|_| ConfigError("REDIS_URL"))?;
            if !matches!(redis.scheme(), "redis" | "rediss") {
                return Err(ConfigError("REDIS_URL"));
            }
        }
        let address = |name: &'static str, default: &str| -> Result<SocketAddr, ConfigError> {
            get(name)
                .unwrap_or_else(|| default.to_owned())
                .parse()
                .map_err(|_| ConfigError(name))
        };
        let number = |name: &'static str, default: u64, max: u64| -> Result<u64, ConfigError> {
            let n = get(name)
                .map(|s| s.parse().map_err(|_| ConfigError(name)))
                .transpose()?
                .unwrap_or(default);
            if n == 0 || n > max {
                return Err(ConfigError(name));
            }
            Ok(n)
        };
        let proxies = get("TRUSTED_PROXY_CIDRS").unwrap_or_default();
        let trusted_proxies: Vec<IpNet> = proxies
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().map_err(|_| ConfigError("TRUSTED_PROXY_CIDRS")))
            .collect::<Result<_, _>>()?;
        if trusted_proxies.len() > 32 {
            return Err(ConfigError("TRUSTED_PROXY_CIDRS"));
        }
        Ok(Self {
            public_origin,
            collector,
            redis_url,
            bind: address("LISTEN_ADDR", "0.0.0.0:8080")?,
            admin_bind: get("INTERNAL_LISTEN_ADDR")
                .map(|value| {
                    value
                        .parse()
                        .map_err(|_| ConfigError("INTERNAL_LISTEN_ADDR"))
                })
                .transpose()?,
            local_capacity: number("LOCAL_MAX_ENTRIES", 50_000, 1_000_000)? as usize,
            trusted_proxies,
            global_per_minute: number("GLOBAL_REQUESTS_PER_MINUTE", 10_000, 1_000_000)?,
            ip_per_minute: number("IP_REQUESTS_PER_MINUTE", 120, 100_000)?,
            key_per_minute: number("PUBKEY_REQUESTS_PER_MINUTE", 60, 10_000)?,
            concurrency: number("MAX_CONCURRENT_REQUESTS", 32, 256)? as usize,
            timeout: Duration::from_secs(10),
        })
    }
    pub(crate) fn scope(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "metrics-ingest:{}",
            hex::encode(Sha256::digest(self.public_origin.as_bytes()))
        )
    }
    pub(crate) fn client_ip(
        &self,
        peer: IpAddr,
        headers: &axum::http::HeaderMap,
    ) -> Result<IpAddr, ()> {
        let trusted = |ip| self.trusted_proxies.iter().any(|net| net.contains(&ip));
        if !trusted(peer) {
            return Ok(peer);
        }
        let mut values = headers.get_all("x-forwarded-for").iter();
        let Some(value) = values.next() else {
            return Ok(peer);
        };
        if values.next().is_some() {
            return Err(());
        }
        let value = value.to_str().map_err(|_| ())?;
        if value.len() > 1024 {
            return Err(());
        }
        let hops = value
            .split(',')
            .map(|s| s.trim().parse::<IpAddr>().map_err(|_| ()))
            .collect::<Result<Vec<_>, _>>()?;
        if hops.is_empty() || hops.len() > 16 {
            return Err(());
        }
        let mut client = peer;
        for hop in hops.into_iter().rev() {
            if !trusted(client) {
                break;
            }
            client = hop;
        }
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn values(key: &str) -> Option<String> {
        match key {
            "PUBLIC_BASE_URL" => Some("https://otel.example.org".into()),
            "OTEL_COLLECTOR_ENDPOINT" => Some("http://127.0.0.1:4318".into()),
            "REDIS_URL" => Some("redis://127.0.0.1:6379".into()),
            _ => None,
        }
    }
    #[test]
    fn configuration_refuses_ambiguous_origins_and_bounds_resources() {
        let config = Config::from_values(values).unwrap();
        assert_eq!(config.collector.as_str(), "http://127.0.0.1:4318/v1/logs");
        for bad in [
            "http://otel.example.org",
            "https://otel.example.org/",
            "https://u@otel.example.org",
            "https://otel.example.org?q=1",
        ] {
            assert!(Config::from_values(|key| if key == "PUBLIC_BASE_URL" {
                Some(bad.into())
            } else {
                values(key)
            })
            .is_err());
        }
        assert!(
            Config::from_values(|key| if key == "MAX_CONCURRENT_REQUESTS" {
                Some("0".into())
            } else {
                values(key)
            })
            .is_err()
        );
    }
    #[test]
    fn forwarded_ip_requires_trusted_hops_and_untrusted_left_prefix_is_not_authority() {
        let mut config = Config::from_values(values).unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "192.0.2.99, 198.51.100.10, 10.1.0.1".parse().unwrap(),
        );
        let peer = "10.1.0.2".parse().unwrap();
        assert_eq!(config.client_ip(peer, &headers).unwrap(), peer);
        config.trusted_proxies.push("10.0.0.0/8".parse().unwrap());
        assert_eq!(
            config.client_ip(peer, &headers).unwrap(),
            "198.51.100.10".parse::<IpAddr>().unwrap()
        );
    }
}
