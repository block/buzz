//! Generic, bounded HTTP transport. Credentials and server bodies never enter errors.

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use reqwest::{Client, Url};
use serde_json::Value;

const MAX_BYTES: usize = 64 * 1024;

pub(in crate::user) struct IdentityGateConfig {
    block_url: Url,
    account_url: Url,
    client: Client,
}

impl IdentityGateConfig {
    pub(in crate::user) fn new(base_url: &str, timeout: Duration) -> Result<Self> {
        ensure!(
            timeout >= Duration::from_secs(1) && timeout <= Duration::from_secs(120),
            "identity HTTP timeout must be between 1 and 120 seconds"
        );
        let base = adapter_base(base_url)?;
        let base = base.as_str().trim_end_matches('/');
        let block_url = Url::parse(&format!("{base}/v1/identity/block-access"))?;
        let account_url = Url::parse(&format!("{base}/v1/identity/delete-account"))?;
        let builder = buzz_core::http::client_builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .timeout(timeout);
        Ok(Self {
            block_url,
            account_url,
            client: builder
                .build()
                .map_err(|_| anyhow::anyhow!("could not build identity HTTP client"))?,
        })
    }

    pub(in crate::user) fn from_env() -> Result<Option<Self>> {
        let read = |name| -> Result<Option<String>> {
            match std::env::var(name) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(_) => anyhow::bail!("invalid identity gate configuration encoding"),
            }
        };
        let Some(base) = read("BUZZ_USER_DELETION_IDENTITY_BASE_URL")? else {
            // An incomplete provider configuration must not silently select local-only deletion.
            ensure!(
                !std::env::vars_os().any(|(key, _)| key.as_encoded_bytes().starts_with(b"BUZZ_USER_DELETION_IDENTITY_")),
                "set BUZZ_USER_DELETION_IDENTITY_BASE_URL or remove all deletion identity settings for local-only deletion"
            );
            return Ok(None);
        };
        let timeout = read("BUZZ_USER_DELETION_IDENTITY_TIMEOUT_SECS")?
            .as_deref()
            .unwrap_or("30")
            .parse::<u64>()
            .map_err(|_| anyhow::anyhow!("invalid identity HTTP timeout"))?;
        Ok(Some(Self::new(&base, Duration::from_secs(timeout))?))
    }

    pub(in crate::user) fn provider_endpoint(&self) -> &str {
        self.block_url.as_str()
    }

    pub(super) fn prepare_block(&self, body: &Value) -> Result<reqwest::Request> {
        self.prepare(&self.block_url, body)
    }

    pub(in crate::user) fn prepare_delete_account(&self, body: &Value) -> Result<reqwest::Request> {
        self.prepare(&self.account_url, body)
    }

    fn prepare(&self, endpoint: &Url, body: &Value) -> Result<reqwest::Request> {
        let body = serde_json::to_vec(body)?;
        ensure!(
            body.len() <= MAX_BYTES,
            "identity request exceeds size limit"
        );
        self.client
            .post(endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .build()
            .context("could not prepare identity request")
    }

    /// None means the provider confirmed that this specific account is absent.
    pub(in crate::user) async fn send(
        &self,
        request: reqwest::Request,
        id: uuid::Uuid,
        pubkey: &str,
    ) -> Result<Option<Value>> {
        let mut response = self
            .client
            .execute(request)
            .await
            .map_err(|_| anyhow::anyhow!("identity request failed; outcome unconfirmed"))?;
        let status = response.status();
        ensure!(
            matches!(
                status,
                reqwest::StatusCode::OK | reqwest::StatusCode::NOT_FOUND
            ),
            "identity service returned HTTP {}",
            response.status().as_u16()
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("identity response interrupted; outcome unconfirmed"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= MAX_BYTES,
                "identity response exceeds size limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid identity JSON response"))?;
        if status == reqwest::StatusCode::NOT_FOUND {
            ensure!(
                body == serde_json::json!({"error":"account_not_found","request_id":id,"pubkey":pubkey}),
                "unconfirmed identity service 404"
            );
            return Ok(None);
        }
        Ok(Some(body))
    }
}

fn adapter_base(value: &str) -> Result<Url> {
    let url =
        Url::parse(value).map_err(|_| anyhow::anyhow!("invalid identity adapter base URL"))?;
    // The mesh intercepts a direct connection to the Kubernetes Service and
    // supplies mutual TLS. Numeric loopback also supports a local sidecar/test.
    let internal_http = url.scheme() == "http"
        && url.host_str().is_some_and(|host| {
            let service = host
                .strip_suffix(".svc.cluster.local")
                .and_then(|name| name.split_once('.'));
            service.is_some_and(|(service, namespace)| {
                !service.is_empty() && !namespace.is_empty() && !namespace.contains('.')
            }) || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
    ensure!(
        (url.scheme() == "https" || internal_http)
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "identity adapter base URL requires HTTPS or HTTP to a cluster Service or numeric loopback address without credentials, query or fragment"
    );
    Ok(url)
}
