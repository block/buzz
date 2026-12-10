//! `git-remote-buzz`: the Desktop path of the stock-Git carrier. It serves a
//! [`buzz_git_carrier`] proxy whose signer is the scoped Desktop handle.

#[cfg(unix)]
use buzz_git_carrier::{start, Headers, Scope, Signer};

/// The environment variable carrying the scoped Git handle (JSON
/// `{url, token, repo_url, service}`), and nothing broader.
pub const HANDLE_ENV: &str = "BUZZ_GIT_HANDLE";

/// The provider-RPC signer: each request is one `git_http_auth` call on the
/// scoped handle.
#[cfg(unix)]
struct ProviderSigner(crate::desktop_provider::GitHandle);

#[cfg(unix)]
impl Signer for ProviderSigner {
    async fn sign(&self, method: &str, url: &str) -> Result<Headers, String> {
        let (authorization, federated_identity) = self
            .0
            .http_auth(method, url)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Headers {
            authorization,
            federated_identity,
        })
    }
}

/// `git-remote-buzz <remote> <url>`: serve the proxy for this invocation and
/// run Git's own HTTP transport against it, wiring its stdio to ours.
#[cfg(unix)]
pub async fn remote_helper(args: Vec<String>) -> Result<i32, String> {
    let [_, remote, url] = args.as_slice() else {
        return Err("usage: git-remote-buzz <remote> <url>".into());
    };
    let raw = std::env::var(HANDLE_ENV)
        .map_err(|_| format!("{HANDLE_ENV} is not set; run this through `buzz git`"))?;
    let handle: crate::desktop_provider::GitHandle =
        serde_json::from_str(&raw).map_err(|_| format!("{HANDLE_ENV} is not valid JSON"))?;
    let scope = Scope::parse(&handle.repo_url, &handle.service)?;
    let wanted = Scope::parse(url, &handle.service)?;
    if wanted.origin != scope.origin || wanted.repo_path != scope.repo_path {
        return Err(format!(
            "this Git handle is for {}, not {url}",
            handle.repo_url
        ));
    }
    let proxy = start(scope, ProviderSigner(handle)).await?;
    let mut child = tokio::process::Command::new("git");
    child
        .args(["remote-http", remote, &proxy.local_url()])
        .env_remove(HANDLE_ENV);
    let base = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    let config = proxy.git_config();
    for (i, (key, value)) in config.iter().enumerate() {
        child
            .env(format!("GIT_CONFIG_KEY_{}", base + i), key)
            .env(format!("GIT_CONFIG_VALUE_{}", base + i), value);
    }
    child.env("GIT_CONFIG_COUNT", (base + config.len()).to_string());
    let status = child
        .status()
        .await
        .map_err(|e| format!("cannot run `git remote-http`: {e}"))?;
    Ok(status.code().unwrap_or(1))
}
