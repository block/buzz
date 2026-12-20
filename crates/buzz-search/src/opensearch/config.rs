//! How to reach an OpenSearch cluster: its address, basic credentials or
//! AWS SigV4 signing, and the settings of the indexes the relay creates
//! there, read from the environment.

use opensearch::http::Url;
use serde_json::{json, Value};

use super::DEFAULT_INDEX_PREFIX;

/// How to reach an OpenSearch cluster.
#[derive(Clone)]
pub struct OpenSearchConfig {
    /// Cluster address, for example `http://localhost:9200`.
    pub url: String,
    /// HTTP basic credentials, if the cluster needs them.
    pub basic_auth: Option<(String, String)>,
    /// Sign requests with AWS SigV4, if the cluster needs it. Not combined
    /// with basic credentials.
    pub aws_sigv4: Option<AwsSigV4>,
    /// Prefix of the alias and index names. The relay always uses
    /// [`DEFAULT_INDEX_PREFIX`]; tests set their own to share a cluster.
    pub index_prefix: String,
    /// Settings of each index the relay creates on this cluster.
    pub index_settings: IndexSettings,
}

/// The `refresh_interval` of a new index when none is configured.
const DEFAULT_REFRESH_INTERVAL: &str = "30s";

/// Per-environment settings of a new message index. Unlike the mapping,
/// which is the same everywhere, they depend on the cluster: its size, its
/// layout and how fresh searches must be.
///
/// They apply when an index is created and never to a live one: an operator
/// changes `refresh_interval` and `number_of_replicas` on a live index with
/// `PUT /<index>/_settings`, and a different shard count needs a new index.
/// Amazon OpenSearch Serverless manages shards and replicas itself, so the
/// counts are refused when signing for `aoss`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSettings {
    /// `index.number_of_shards`; `None` leaves the cluster's default.
    pub shards: Option<u32>,
    /// `index.number_of_replicas`; `None` leaves the cluster's default.
    pub replicas: Option<u32>,
    /// `index.refresh_interval`, a positive OpenSearch time value such as
    /// `30s`. Never `-1` or zero: the relay sets it once and never changes
    /// it, so an index created without periodic refresh would never make new
    /// messages searchable.
    pub refresh_interval: String,
}

impl Default for IndexSettings {
    fn default() -> Self {
        Self {
            shards: None,
            replicas: None,
            refresh_interval: DEFAULT_REFRESH_INTERVAL.to_string(),
        }
    }
}

impl IndexSettings {
    /// The `settings.index` object of a create-index request. An unset
    /// count is left out, so the cluster's default applies.
    pub(crate) fn index_body(&self) -> Value {
        let mut index = json!({ "refresh_interval": self.refresh_interval });
        if let Some(shards) = self.shards {
            index["number_of_shards"] = json!(shards);
        }
        if let Some(replicas) = self.replicas {
            index["number_of_replicas"] = json!(replicas);
        }
        index
    }

    /// Parse `BUZZ_OPENSEARCH_INDEX_SHARDS` (a positive integer),
    /// `BUZZ_OPENSEARCH_INDEX_REPLICAS` (a non-negative integer) and
    /// `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` (a positive OpenSearch time
    /// value).
    /// Empty values count as unset. Returns `None` when all are unset.
    fn parse(
        shards: Option<String>,
        replicas: Option<String>,
        refresh_interval: Option<String>,
    ) -> Result<Option<Self>, String> {
        let (shards, replicas, refresh_interval) = (
            trimmed(shards),
            trimmed(replicas),
            trimmed(refresh_interval),
        );
        if shards.is_none() && replicas.is_none() && refresh_interval.is_none() {
            return Ok(None);
        }
        let shards = shards
            .map(|raw| match raw.parse::<u32>() {
                Ok(shards) if shards > 0 => Ok(shards),
                _ => Err(format!(
                    "BUZZ_OPENSEARCH_INDEX_SHARDS must be a positive integer, got {raw:?}"
                )),
            })
            .transpose()?;
        let replicas = replicas
            .map(|raw| {
                raw.parse::<u32>().map_err(|_| {
                    format!(
                        "BUZZ_OPENSEARCH_INDEX_REPLICAS must be a non-negative integer, got {raw:?}"
                    )
                })
            })
            .transpose()?;
        let refresh_interval = match refresh_interval {
            Some(raw) if is_time_value(&raw) => raw,
            Some(raw) => {
                return Err(format!(
                    "BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL must be a positive OpenSearch time value such as 30s, 1s or 500ms (not -1 or zero: the relay never changes it after creating an index); got {raw:?}"
                ));
            }
            None => DEFAULT_REFRESH_INTERVAL.to_string(),
        };
        Ok(Some(Self {
            shards,
            replicas,
            refresh_interval,
        }))
    }
}

/// `value` without surrounding whitespace, or `None` when that leaves it
/// empty.
fn trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Whether `value` is a positive OpenSearch time value: a whole number
/// above zero with a unit. OpenSearch also accepts `-1` and zero, which turn
/// periodic refresh off; they are refused here.
fn is_time_value(value: &str) -> bool {
    ["nanos", "micros", "ms", "s", "m", "h", "d"]
        .iter()
        .any(|unit| {
            value.strip_suffix(unit).is_some_and(|number| {
                !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && number.bytes().any(|byte| byte != b'0')
            })
        })
}

impl std::fmt::Debug for OpenSearchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenSearchConfig")
            .field("url", &self.url)
            .field(
                "basic_auth",
                &self.basic_auth.as_ref().map(|(user, _)| user),
            )
            .field("aws_sigv4", &self.aws_sigv4)
            .field("index_prefix", &self.index_prefix)
            .field("index_settings", &self.index_settings)
            .finish()
    }
}

/// AWS SigV4 request signing, for Amazon OpenSearch Service. Credentials come
/// from the AWS default chain (environment, shared profile, web identity
/// token, container role, instance role) and are reloaded before they expire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AwsSigV4 {
    /// Signing service name: `es` for a managed domain, `aoss` for a
    /// Serverless collection.
    pub service: String,
    /// AWS region of the cluster, for example `us-east-1`.
    pub region: String,
}

impl OpenSearchConfig {
    /// Parse the OpenSearch URL and optional basic credentials: an HTTP(S) URL
    /// without credentials, query, or fragment, and basic credentials given
    /// both or neither. Empty values count as unset.
    pub fn parse_parts(
        url: Option<String>,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Option<Self>, String> {
        // Credentials are kept as given; only a blank value counts as unset.
        let set = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
        let (username, password) = (set(username), set(password));
        let Some(raw) = set(url) else {
            if username.is_some() || password.is_some() {
                return Err(
                    "BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD need BUZZ_OPENSEARCH_URL"
                        .into(),
                );
            }
            return Ok(None);
        };
        let parsed = Url::parse(raw.trim())
            .map_err(|e| format!("BUZZ_OPENSEARCH_URL is not a valid URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("BUZZ_OPENSEARCH_URL must be an HTTP(S) URL without credentials, query, or fragment; set BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD for basic auth".into());
        }
        let basic_auth = match (username, password) {
            (Some(username), Some(password)) => Some((username, password)),
            (None, None) => None,
            _ => {
                return Err(
                    "set both BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD, or neither"
                        .into(),
                );
            }
        };
        Ok(Some(Self {
            url: parsed.to_string(),
            basic_auth,
            aws_sigv4: None,
            index_prefix: DEFAULT_INDEX_PREFIX.to_string(),
            index_settings: IndexSettings::default(),
        }))
    }

    /// Add AWS SigV4 request signing to the OpenSearch settings.
    /// `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` turns it on and names the signing
    /// service: `es` for a managed domain, `aoss` for a Serverless collection.
    /// The region is `BUZZ_OPENSEARCH_AWS_REGION`, or else the AWS
    /// environment's own (`aws_region`). Empty values count as unset.
    ///
    /// Signing replaces basic auth, so the two together are refused, as is
    /// signing without a region.
    pub fn with_aws_sigv4(
        opensearch: Option<Self>,
        service: Option<String>,
        region: Option<String>,
        aws_region: Option<String>,
    ) -> Result<Option<Self>, String> {
        let (service, region) = (trimmed(service), trimmed(region));
        let Some(service) = service else {
            if region.is_some() {
                return Err(
                    "BUZZ_OPENSEARCH_AWS_REGION needs BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE".into(),
                );
            }
            return Ok(opensearch);
        };
        let Some(mut opensearch) = opensearch else {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE needs BUZZ_OPENSEARCH_URL".into());
        };
        if !matches!(service.as_str(), "es" | "aoss") {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE must be es (a managed domain) or aoss (a Serverless collection)".into());
        }
        if opensearch.basic_auth.is_some() {
            return Err("set BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE or BUZZ_OPENSEARCH_USERNAME and BUZZ_OPENSEARCH_PASSWORD, not both".into());
        }
        let Some(region) = region.or(trimmed(aws_region)) else {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE needs a region: set BUZZ_OPENSEARCH_AWS_REGION or AWS_REGION".into());
        };
        opensearch.aws_sigv4 = Some(AwsSigV4 { service, region });
        Ok(Some(opensearch))
    }

    /// Add the settings of new indexes (see [`IndexSettings`]):
    /// `BUZZ_OPENSEARCH_INDEX_SHARDS`, `BUZZ_OPENSEARCH_INDEX_REPLICAS` and
    /// `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL`. Empty values count as unset,
    /// unset ones keep the defaults, and an invalid one is refused, as is any
    /// of them without `BUZZ_OPENSEARCH_URL`.
    ///
    /// Call it after [`OpenSearchConfig::with_aws_sigv4`]: when signing is
    /// for `aoss`, Amazon OpenSearch Serverless manages shards and replicas
    /// itself, so `BUZZ_OPENSEARCH_INDEX_SHARDS` and
    /// `BUZZ_OPENSEARCH_INDEX_REPLICAS` are refused.
    pub fn with_index_settings(
        opensearch: Option<Self>,
        shards: Option<String>,
        replicas: Option<String>,
        refresh_interval: Option<String>,
    ) -> Result<Option<Self>, String> {
        let Some(settings) = IndexSettings::parse(shards, replicas, refresh_interval)? else {
            return Ok(opensearch);
        };
        let Some(mut opensearch) = opensearch else {
            return Err("BUZZ_OPENSEARCH_INDEX_SHARDS, BUZZ_OPENSEARCH_INDEX_REPLICAS and BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL need BUZZ_OPENSEARCH_URL".into());
        };
        let serverless = opensearch
            .aws_sigv4
            .as_ref()
            .is_some_and(|sigv4| sigv4.service == "aoss");
        if serverless && (settings.shards.is_some() || settings.replicas.is_some()) {
            return Err("BUZZ_OPENSEARCH_INDEX_SHARDS and BUZZ_OPENSEARCH_INDEX_REPLICAS cannot be set with BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE=aoss: OpenSearch Serverless manages shards and replicas itself".into());
        }
        opensearch.index_settings = settings;
        Ok(Some(opensearch))
    }

    /// Parse OpenSearch connection settings from process environment
    /// variables; a non-UTF-8 value counts as unset. See
    /// [`OpenSearchConfig::from_lookup`].
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_lookup(|name| Ok(std::env::var(name).ok()))
    }

    /// Parse OpenSearch connection settings, reading each variable through
    /// `lookup` (`Ok(None)` when unset; an error is returned as is).
    ///
    /// Reads `BUZZ_OPENSEARCH_URL`, `BUZZ_OPENSEARCH_USERNAME`,
    /// `BUZZ_OPENSEARCH_PASSWORD`, `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE`,
    /// `BUZZ_OPENSEARCH_AWS_REGION` (falling back to `AWS_REGION`, then
    /// `AWS_DEFAULT_REGION`), and the index settings read by
    /// [`OpenSearchConfig::with_index_settings`], in that order, stopping at
    /// the first error. Returns `Ok(None)` when `BUZZ_OPENSEARCH_URL` is
    /// unset or empty.
    pub fn from_lookup(
        mut lookup: impl FnMut(&'static str) -> Result<Option<String>, String>,
    ) -> Result<Option<Self>, String> {
        let opensearch = Self::parse_parts(
            lookup("BUZZ_OPENSEARCH_URL")?,
            lookup("BUZZ_OPENSEARCH_USERNAME")?,
            lookup("BUZZ_OPENSEARCH_PASSWORD")?,
        )?;
        let aws_region = match lookup("AWS_REGION")? {
            Some(region) if !region.trim().is_empty() => Some(region),
            _ => lookup("AWS_DEFAULT_REGION")?,
        };
        let opensearch = Self::with_aws_sigv4(
            opensearch,
            lookup("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE")?,
            lookup("BUZZ_OPENSEARCH_AWS_REGION")?,
            aws_region,
        )?;
        Self::with_index_settings(
            opensearch,
            lookup("BUZZ_OPENSEARCH_INDEX_SHARDS")?,
            lookup("BUZZ_OPENSEARCH_INDEX_REPLICAS")?,
            lookup("BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL")?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opensearch_config_is_optional_and_validated() {
        let some = |value: &str| Some(value.to_string());
        assert!(OpenSearchConfig::parse_parts(None, None, None)
            .unwrap()
            .is_none());
        assert!(OpenSearchConfig::parse_parts(some(" "), None, None)
            .unwrap()
            .is_none());
        assert!(OpenSearchConfig::parse_parts(None, some(""), some(""))
            .unwrap()
            .is_none());
        let config =
            OpenSearchConfig::parse_parts(some("http://localhost:9200"), some(""), some(" "))
                .unwrap()
                .unwrap();
        assert!(config.basic_auth.is_none());

        let config = OpenSearchConfig::parse_parts(some("http://localhost:9200"), None, None)
            .unwrap()
            .unwrap();
        assert_eq!(config.url, "http://localhost:9200/");
        assert!(config.basic_auth.is_none());
        assert_eq!(config.index_prefix, "buzz-");

        let config = OpenSearchConfig::parse_parts(
            some("https://search.example.org"),
            some("relay"),
            some("secret"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(config.basic_auth, Some(("relay".into(), "secret".into())));
        assert!(!format!("{config:?}").contains("secret"));

        for (url, username, password) in [
            (some("ftp://search.example.org"), None, None),
            (some("https://user:pw@search.example.org"), None, None),
            (some("https://search.example.org?x=1"), None, None),
            (some("not a url"), None, None),
            (some("https://search.example.org"), some("relay"), None),
            (None, some("relay"), some("secret")),
        ] {
            assert!(
                OpenSearchConfig::parse_parts(url.clone(), username, password).is_err(),
                "{url:?}"
            );
        }
    }

    #[test]
    fn opensearch_aws_sigv4_is_off_by_default_and_validated() {
        let some = |value: &str| Some(value.to_string());
        let cluster = |username: Option<String>, password: Option<String>| {
            OpenSearchConfig::parse_parts(some("https://search.example.org"), username, password)
                .unwrap()
        };
        let signing = |config: Option<OpenSearchConfig>| config.and_then(|config| config.aws_sigv4);

        let unsigned = OpenSearchConfig::with_aws_sigv4(
            cluster(None, None),
            None,
            some(" "),
            some("us-east-1"),
        );
        assert_eq!(signing(unsigned.unwrap()), None);
        let basic = OpenSearchConfig::with_aws_sigv4(
            cluster(some("relay"), some("secret")),
            None,
            None,
            some("us-east-1"),
        );
        assert!(basic.unwrap().unwrap().basic_auth.is_some());

        for (service, region, aws_region, expected) in [
            ("aoss", some("eu-west-1"), some("us-east-1"), "eu-west-1"),
            ("es", None, some("us-east-1"), "us-east-1"),
        ] {
            let signed = OpenSearchConfig::with_aws_sigv4(
                cluster(None, None),
                some(service),
                region,
                aws_region,
            );
            let signed = signing(signed.unwrap()).unwrap();
            assert_eq!(
                (signed.service.as_str(), signed.region.as_str()),
                (service, expected)
            );
        }

        for (opensearch, service, region, aws_region, why) in [
            (cluster(None, None), some("aoss"), None, None, "no region"),
            (
                cluster(None, None),
                some("s3"),
                some("us-east-1"),
                None,
                "unknown service",
            ),
            (
                cluster(some("relay"), some("secret")),
                some("aoss"),
                some("us-east-1"),
                None,
                "with basic auth",
            ),
            (None, some("aoss"), some("us-east-1"), None, "no URL"),
            (
                cluster(None, None),
                None,
                some("us-east-1"),
                None,
                "region without service",
            ),
        ] {
            assert!(
                OpenSearchConfig::with_aws_sigv4(opensearch, service, region, aws_region).is_err(),
                "{why}"
            );
        }
    }

    #[test]
    fn opensearch_index_settings_default_and_validated() {
        let some = |value: &str| Some(value.to_string());
        let cluster = || {
            OpenSearchConfig::parse_parts(some("https://search.example.org"), None, None).unwrap()
        };
        let settings = |shards, replicas, refresh| {
            OpenSearchConfig::with_index_settings(cluster(), shards, replicas, refresh)
                .map(|config| config.unwrap().index_settings)
        };

        assert_eq!(
            settings(None, None, None).unwrap(),
            IndexSettings::default()
        );
        assert_eq!(
            settings(some(""), some(" "), some("")).unwrap(),
            IndexSettings::default()
        );
        assert_eq!(
            settings(some("3"), some("0"), None).unwrap(),
            IndexSettings {
                shards: Some(3),
                replicas: Some(0),
                refresh_interval: "30s".into(),
            }
        );
        for refresh in ["1s", "500ms", "2m", "10s"] {
            assert_eq!(
                settings(None, None, some(refresh))
                    .unwrap()
                    .refresh_interval,
                refresh
            );
        }
        assert!(
            OpenSearchConfig::with_index_settings(None, None, None, some(""))
                .unwrap()
                .is_none()
        );

        for (shards, replicas, refresh, why) in [
            (some("0"), None, None, "zero shards"),
            (some("-1"), None, None, "negative shards"),
            (some("two"), None, None, "shards not a number"),
            (None, some("-1"), None, "negative replicas"),
            (None, some("1.5"), None, "fractional replicas"),
            (None, None, some("30"), "refresh without unit"),
            (None, None, some("1.5s"), "fractional refresh"),
            (None, None, some("-2s"), "negative refresh"),
            (None, None, some("-1"), "refresh off"),
            (None, None, some("0"), "zero refresh"),
            (None, None, some("0s"), "zero refresh with unit"),
            (None, None, some("00ms"), "zero refresh with leading zeros"),
            (None, None, some("30 seconds"), "unknown unit"),
        ] {
            assert!(settings(shards, replicas, refresh).is_err(), "{why}");
        }
        assert!(
            OpenSearchConfig::with_index_settings(None, some("1"), None, None).is_err(),
            "without a URL"
        );

        let signed = |service: &str| {
            OpenSearchConfig::with_aws_sigv4(cluster(), some(service), some("us-east-1"), None)
                .unwrap()
        };
        let on = |service: &str, shards, replicas, refresh| {
            OpenSearchConfig::with_index_settings(signed(service), shards, replicas, refresh)
                .map(|config| config.unwrap().index_settings)
        };
        assert_eq!(
            on("es", some("3"), some("1"), None).unwrap(),
            IndexSettings {
                shards: Some(3),
                replicas: Some(1),
                refresh_interval: "30s".into(),
            },
            "a managed domain takes the counts"
        );
        assert_eq!(
            on("aoss", None, None, some("5s")).unwrap().refresh_interval,
            "5s",
            "Serverless takes the refresh interval"
        );
        for (shards, replicas, why) in [
            (some("3"), None, "shards on Serverless"),
            (None, some("0"), "replicas on Serverless"),
        ] {
            assert!(on("aoss", shards, replicas, None).is_err(), "{why}");
        }
    }
}
