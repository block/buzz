//! Stock-Git carrier: a per-invocation loopback proxy that gives every Git
//! smart-HTTP request its own NIP-98 proof and federated-identity assertion.
//!
//! ```text
//! git ──► git-remote-buzz ──exec──► git remote-http ──► 127.0.0.1:<port> ──► relay
//!                │                                         (this proxy)
//!                └── signer: sign(method, exact upstream URL) -> headers
//! ```
//!
//! Git's credential helpers answer once per invocation and Git reuses the
//! answer, so they cannot carry a fresh proof per request. Here Git talks to
//! a loopback proxy instead; the proxy checks the per-invocation secret Git
//! sends, accepts only the scoped repository's three smart-HTTP endpoints,
//! asks the [`Signer`] for headers bound to the exact upstream URL and method,
//! and streams the request to the one upstream origin. It never follows a
//! redirect: a 3xx is an error, so signed headers never leave that origin.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::BodyDataStream;
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;

/// The header carrying the per-invocation proxy secret.
pub const SECRET_HEADER: &str = "Buzz-Git-Proxy";
const FEDERATED_IDENTITY_HEADER: &str = "Nostr-Federated-Identity";
/// Request headers Git sends that the relay needs; everything else is dropped.
const FORWARDED_REQUEST: [HeaderName; 4] = [
    header::ACCEPT,
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::USER_AGENT,
];
/// `Git-Protocol` selects protocol v2; it is not a standard header name.
const GIT_PROTOCOL: &str = "git-protocol";
const FORWARDED_RESPONSE: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::CACHE_CONTROL,
    header::EXPIRES,
];
/// A pack transfer can be long, so the whole-request bound is generous; a
/// stalled stream still fails on the read timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// The two smart-HTTP services.
pub const SERVICES: [&str; 2] = ["git-upload-pack", "git-receive-pack"];

/// Headers for one upstream request.
pub struct Headers {
    /// `Nostr <base64 kind-27235 event>`.
    pub authorization: String,
    /// `Bearer <jws>`, or empty when the identity has none.
    pub federated_identity: String,
}

/// Signs one Git HTTP request: the HTTP method and the exact upstream URL.
pub trait Signer: Send + Sync + 'static {
    fn sign(&self, method: &str, url: &str)
        -> impl Future<Output = Result<Headers, String>> + Send;
}

/// What the proxy carries: one repository on one origin, for one service.
pub struct Scope {
    /// `scheme://host[:port]` of the relay, with no trailing slash.
    pub origin: String,
    /// The repository path on that origin, with no `.git` and no trailing slash.
    pub repo_path: String,
    /// `git-upload-pack` or `git-receive-pack`.
    pub service: String,
}

impl Scope {
    /// Split a canonical repository URL (`https://host/git/owner/repo`).
    pub fn parse(repo_url: &str, service: &str) -> Result<Self, String> {
        if !SERVICES.contains(&service) {
            return Err(format!("unknown Git service `{service}`"));
        }
        let url = url::Url::parse(repo_url).map_err(|_| "invalid repository URL".to_owned())?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("the repository URL must be a plain http(s) URL".into());
        }
        let host = url.host_str().ok_or("the repository URL has no host")?;
        let origin = match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        };
        let path = url.path().trim_end_matches('/');
        let repo_path = path.strip_suffix(".git").unwrap_or(path).to_owned();
        if repo_path.is_empty() {
            return Err("the repository URL has no path".into());
        }
        Ok(Self {
            origin,
            repo_path,
            service: service.to_owned(),
        })
    }

    /// The upstream URL for a local `path?query`, if it is one of this
    /// scope's two endpoints for `method`.
    fn upstream(&self, method: &Method, path: &str, query: Option<&str>) -> Option<String> {
        let rest = path.strip_prefix(&self.repo_path)?;
        let rest = rest.strip_prefix(".git").unwrap_or(rest);
        let service = &self.service;
        let allowed = match (method, query) {
            (&Method::GET, Some(q)) => rest == "/info/refs" && q == format!("service={service}"),
            (&Method::POST, None) => rest.strip_prefix('/') == Some(service.as_str()),
            _ => false,
        };
        allowed.then(|| match query {
            Some(q) => format!("{}{path}?{q}", self.origin),
            None => format!("{}{path}", self.origin),
        })
    }
}

/// A running proxy: Git reaches it at [`Proxy::local_url`] and must send
/// `SECRET_HEADER: <secret>` on every request.
pub struct Proxy {
    pub port: u16,
    pub secret: String,
    repo_path: String,
}

impl Proxy {
    /// The URL to give `git remote-http` in place of the upstream one.
    pub fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.repo_path)
    }

    /// Git config entries that make `git remote-http` authenticate to this
    /// proxy and refuse redirects; passed via `GIT_CONFIG_*`, never argv.
    pub fn git_config(&self) -> [(String, String); 2] {
        [
            (
                format!("http.http://127.0.0.1:{}/.extraHeader", self.port),
                format!("{SECRET_HEADER}: {}", self.secret),
            ),
            ("http.followRedirects".into(), "false".into()),
        ]
    }
}

struct State<S> {
    scope: Scope,
    secret: String,
    signer: S,
    client: reqwest::Client,
}

/// Bind a loopback port and serve `scope` until the runtime ends.
pub async fn start<S: Signer>(scope: Scope, signer: S) -> Result<Proxy, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("cannot bind the Git proxy: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("cannot read the Git proxy port: {e}"))?
        .port();
    let secret = hex::encode(rand::random::<[u8; 32]>());
    let client = buzz_core::http::client_builder()
        .timeout(REQUEST_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|e| format!("cannot build the Git HTTP client: {e}"))?;
    let proxy = Proxy {
        port,
        secret: secret.clone(),
        repo_path: scope.repo_path.clone(),
    };
    let state = Arc::new(State {
        scope,
        secret,
        signer,
        client,
    });
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let state = Arc::clone(&state);
                    async move { Ok::<_, Infallible>(handle(&state, req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok(proxy)
}

fn refuse(status: StatusCode, why: impl Into<String>) -> Response<reqwest::Body> {
    let mut response = Response::new(reqwest::Body::from(format!("{}\n", why.into())));
    *response.status_mut() = status;
    response
}

async fn handle<S: Signer>(state: &State<S>, req: Request<Incoming>) -> Response<reqwest::Body> {
    // The secret is checked first: nothing else is decided, and the signer
    // is never asked, for a caller that is not this invocation's Git.
    let presented = req
        .headers()
        .get(SECRET_HEADER)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    if !bool::from(presented.ct_eq(state.secret.as_bytes())) {
        return refuse(StatusCode::FORBIDDEN, "Buzz Git proxy: wrong secret");
    }
    let uri = req.uri();
    let Some(url) = state.scope.upstream(req.method(), uri.path(), uri.query()) else {
        return refuse(
            StatusCode::FORBIDDEN,
            "Buzz Git proxy: request is outside this Git scope",
        );
    };
    let headers = match state.signer.sign(req.method().as_str(), &url).await {
        Ok(headers) => headers,
        Err(why) => return refuse(StatusCode::FORBIDDEN, format!("Buzz Git proxy: {why}")),
    };

    let Ok(authorization) = crate::client::sensitive(headers.authorization) else {
        return refuse(
            StatusCode::FORBIDDEN,
            "Buzz Git proxy: invalid authorization header",
        );
    };
    let (parts, body) = req.into_parts();
    let mut upstream = state
        .client
        .request(parts.method, &url)
        .header(header::AUTHORIZATION, authorization);
    if !headers.federated_identity.is_empty() {
        let Ok(evidence) = crate::client::sensitive(headers.federated_identity) else {
            return refuse(
                StatusCode::FORBIDDEN,
                "Buzz Git proxy: invalid identity header",
            );
        };
        upstream = upstream.header(FEDERATED_IDENTITY_HEADER, evidence);
    }
    for name in FORWARDED_REQUEST
        .iter()
        .chain(std::iter::once(&HeaderName::from_static(GIT_PROTOCOL)))
    {
        if let Some(value) = parts.headers.get(name) {
            upstream = upstream.header(name, value);
        }
    }
    let upstream = upstream.body(reqwest::Body::wrap_stream(BodyDataStream::new(body)));
    let response = match upstream.send().await {
        Ok(response) => response,
        Err(e) => return refuse(StatusCode::BAD_GATEWAY, format!("Buzz Git proxy: {e}")),
    };
    if response.status().is_redirection() {
        return refuse(
            StatusCode::BAD_GATEWAY,
            "Buzz Git proxy: the relay answered with a redirect, which is not followed",
        );
    }
    let mut out = Response::builder().status(response.status());
    for name in &FORWARDED_RESPONSE {
        if let Some(value) = response.headers().get(name) {
            out = out.header(name, value);
        }
    }
    let body = reqwest::Body::wrap_stream(response.bytes_stream());
    out.body(body).unwrap_or_else(|_| {
        refuse(
            StatusCode::BAD_GATEWAY,
            "Buzz Git proxy: unreadable relay response",
        )
    })
}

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
