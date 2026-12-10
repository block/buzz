//! How to reach an OpenSearch cluster: its address, basic credentials or
//! AWS SigV4 signing, read from the environment.

use opensearch::http::Url;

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
        let set = |value: Option<String>| {
            value
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let (service, region) = (set(service), set(region));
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
        let Some(region) = region.or(set(aws_region)) else {
            return Err("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE needs a region: set BUZZ_OPENSEARCH_AWS_REGION or AWS_REGION".into());
        };
        opensearch.aws_sigv4 = Some(AwsSigV4 { service, region });
        Ok(Some(opensearch))
    }

    /// Parse OpenSearch connection settings from process environment variables.
    ///
    /// Reads `BUZZ_OPENSEARCH_URL`, `BUZZ_OPENSEARCH_USERNAME`,
    /// `BUZZ_OPENSEARCH_PASSWORD`, `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE`, and
    /// `BUZZ_OPENSEARCH_AWS_REGION` (falling back to `AWS_REGION`, then
    /// `AWS_DEFAULT_REGION`). Returns `Ok(None)` when `BUZZ_OPENSEARCH_URL` is
    /// unset or empty.
    pub fn from_env() -> Result<Option<Self>, String> {
        let env = |name: &str| std::env::var(name).ok();
        let opensearch = Self::parse_parts(
            env("BUZZ_OPENSEARCH_URL"),
            env("BUZZ_OPENSEARCH_USERNAME"),
            env("BUZZ_OPENSEARCH_PASSWORD"),
        )?;
        let aws_region = match env("AWS_REGION") {
            Some(region) if !region.trim().is_empty() => Some(region),
            _ => env("AWS_DEFAULT_REGION"),
        };
        Self::with_aws_sigv4(
            opensearch,
            env("BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE"),
            env("BUZZ_OPENSEARCH_AWS_REGION"),
            aws_region,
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
}
