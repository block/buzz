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

/// An HTTP client that never follows a redirect, so signed headers stay with
/// the origin they were signed for. Callers set their own request timeouts.
#[expect(
    clippy::disallowed_methods,
    reason = "leaf crate: must not depend on buzz-core; same policy as buzz_core::http::client_builder"
)]
fn client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
}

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
        if repo_path.is_empty() || repo_path.ends_with(".git") {
            return Err("the repository URL has no repository path".into());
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
///
/// Dropping it closes the listener and aborts every open connection, so the
/// signer is unreachable once the Git job that owns the proxy ends.
pub struct Proxy {
    pub port: u16,
    pub secret: String,
    repo_path: String,
    serving: tokio::task::AbortHandle,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

impl Proxy {
    /// The URL to give `git remote-http` in place of the upstream one.
    pub fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, self.repo_path)
    }

    /// Keep the secret out of forward proxies and curl traces. Git honors
    /// `remote.<name>.proxy` over `http.proxy`, but curl checks no_proxy last.
    /// Only change the Git child, leaving the upstream client alone.
    pub fn protect_git_child(&self, git: &mut std::process::Command) {
        let inherited = std::env::var_os("no_proxy")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("NO_PROXY"))
            .unwrap_or_default();
        let mut exclusions = std::ffi::OsString::from("127.0.0.1");
        if inherited == "*" {
            exclusions = inherited;
        } else if !inherited.is_empty() {
            exclusions.push(",");
            exclusions.push(inherited);
        }
        git.env("no_proxy", exclusions)
            .env_remove("GIT_TRACE_CURL")
            .env_remove("GIT_CURL_VERBOSE");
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

/// A credential header value, marked sensitive so `Debug` output redacts it.
fn sensitive(value: String) -> Result<HeaderValue, ()> {
    let mut value = HeaderValue::try_from(value).map_err(drop)?;
    value.set_sensitive(true);
    Ok(value)
}

/// Bind a loopback port and serve `scope` until the returned [`Proxy`] drops.
pub async fn start<S: Signer>(scope: Scope, signer: S) -> Result<Proxy, String> {
    start_trusting(scope, signer, None).await
}

/// [`start`], also trusting `extra_root` for the upstream's TLS. It is added
/// to the system roots, never replaces them, and only a caller can pass it:
/// no environment variable or Git config reaches it.
pub async fn start_trusting<S: Signer>(
    scope: Scope,
    signer: S,
    extra_root: Option<reqwest::Certificate>,
) -> Result<Proxy, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("cannot bind the Git proxy: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("cannot read the Git proxy port: {e}"))?
        .port();
    let secret = hex::encode(rand::random::<[u8; 32]>());
    let client = client()
        .timeout(REQUEST_TIMEOUT)
        .tls_certs_merge(extra_root)
        .build()
        .map_err(|e| format!("cannot build the Git HTTP client: {e}"))?;
    let state = Arc::new(State {
        scope,
        secret: secret.clone(),
        signer,
        client,
    });
    let repo_path = state.scope.repo_path.clone();
    let serving = tokio::spawn(async move {
        // Connections live in this task's set: aborting the task drops the
        // set, which aborts them all.
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let state = Arc::clone(&state);
                    connections.spawn(async move {
                        let service = hyper::service::service_fn(move |req| {
                            let state = Arc::clone(&state);
                            async move { Ok::<_, Infallible>(handle(&state, req).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                            .await;
                    });
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
        }
    })
    .abort_handle();
    let proxy = Proxy {
        port,
        secret,
        repo_path,
        serving,
    };
    Ok(proxy)
}

fn refuse(status: StatusCode, why: impl Into<String>) -> Response<reqwest::Body> {
    let mut response = Response::new(reqwest::Body::from(format!("{}\n", why.into())));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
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

    let Ok(authorization) = sensitive(headers.authorization) else {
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
        let Ok(evidence) = sensitive(headers.federated_identity) else {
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
    // A receive-pack upload and finalization may exceed the idle interval
    // before headers arrive. The overall request deadline still covers both.
    let chunks = futures_util::stream::try_unfold(response, |mut response| async move {
        let chunk = tokio::time::timeout(READ_TIMEOUT, response.chunk())
            .await
            .map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)?;
        Ok::<_, std::io::Error>(chunk.map(|bytes| (bytes, response)))
    });
    let body = reqwest::Body::wrap_stream(chunks);
    out.body(body).unwrap_or_else(|_| {
        refuse(
            StatusCode::BAD_GATEWAY,
            "Buzz Git proxy: unreadable relay response",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// Counts calls and mints a distinct proof id per call.
    #[derive(Clone, Default)]
    struct Counting(Arc<Mutex<Vec<(String, String)>>>);

    impl Signer for Counting {
        async fn sign(&self, method: &str, url: &str) -> Result<Headers, String> {
            let mut calls = self.0.lock().unwrap();
            calls.push((method.into(), url.into()));
            Ok(Headers {
                authorization: format!("Nostr proof-{}", calls.len()),
                federated_identity: format!("Bearer fi-{}", calls.len()),
            })
        }
    }

    /// What the upstream saw: method, path?query, and selected headers.
    type Seen = Arc<Mutex<Vec<(String, String, Option<String>, Option<String>, bool)>>>;

    /// An upstream that records each request, then serves it with
    /// `git http-backend` from `root`, or redirects to `redirect_to`.
    async fn upstream(root: Option<PathBuf>, redirect_to: Option<String>) -> (String, Seen) {
        use axum::body::Bytes as B;
        use axum::http::{HeaderMap, Method as M, Uri};
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(
            move |method: M, uri: Uri, headers: HeaderMap, body: B| {
                let (log, root, redirect_to) = (log.clone(), root.clone(), redirect_to.clone());
                async move {
                    let h = |n: &str| {
                        headers
                            .get(n)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned)
                    };
                    log.lock().unwrap().push((
                        method.to_string(),
                        uri.to_string(),
                        h("authorization"),
                        h("git-protocol"),
                        headers.contains_key(SECRET_HEADER),
                    ));
                    if let Some(to) = redirect_to {
                        return axum::http::Response::builder()
                            .status(302)
                            .header("location", format!("{to}{}", uri))
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    cgi(root.as_deref().unwrap(), &method, &uri, &headers, &body)
                }
            },
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (origin, seen)
    }

    fn cgi(
        root: &Path,
        method: &axum::http::Method,
        uri: &axum::http::Uri,
        headers: &axum::http::HeaderMap,
        body: &[u8],
    ) -> axum::http::Response<axum::body::Body> {
        use std::io::Write;
        let h = |n: &str| {
            headers
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned()
        };
        let mut child = std::process::Command::new("git")
            .arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REQUEST_METHOD", method.as_str())
            .env("PATH_INFO", uri.path())
            .env("QUERY_STRING", uri.query().unwrap_or(""))
            .env("CONTENT_TYPE", h("content-type"))
            .env("HTTP_CONTENT_ENCODING", h("content-encoding"))
            .env("GIT_PROTOCOL", h("git-protocol"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(body).unwrap();
        let out = child.wait_with_output().unwrap().stdout;
        let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let mut response = axum::http::Response::builder();
        for line in std::str::from_utf8(&out[..split]).unwrap().split("\r\n") {
            let (k, v) = line.split_once(": ").unwrap();
            response = if k == "Status" {
                response.status(v[..3].parse::<u16>().unwrap())
            } else {
                response.header(k, v)
            };
        }
        response
            .body(axum::body::Body::from(out[split + 4..].to_vec()))
            .unwrap()
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A bare repo at `<root>/git/o/r.git` with one commit.
    fn served_repo() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let seed = root.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git_ok(&seed, &["init", "-q", "-b", "main"]);
        std::fs::write(seed.join("a.txt"), "hello\n").unwrap();
        git_ok(&seed, &["add", "a.txt"]);
        git_ok(
            &seed,
            &[
                "-c",
                "user.email=a@b",
                "-c",
                "user.name=a",
                "commit",
                "-qm",
                "one",
            ],
        );
        git_ok(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", "git/o/r.git"],
        );
        git_ok(&seed, &["push", "-q", "../git/o/r.git", "main"]);
        root
    }

    async fn raw(proxy: &Proxy, method: &str, path: &str, secret: Option<&str>) -> u16 {
        let client = client().build().unwrap();
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = client.request(method, format!("http://127.0.0.1:{}{path}", proxy.port));
        if let Some(secret) = secret {
            req = req.header(SECRET_HEADER, secret);
        }
        let response = req.send().await.unwrap();
        if response.status() == StatusCode::FORBIDDEN {
            assert_eq!(response.headers()[header::CONTENT_TYPE], "text/plain");
        }
        response.status().as_u16()
    }

    #[test]
    fn a_scope_names_one_repository() {
        for url in ["https://h/", "https://h/git/o/r.git.git"] {
            assert!(Scope::parse(url, "git-upload-pack").is_err(), "{url}");
        }
        let scope = Scope::parse("https://h/git/o/r.git/", "git-upload-pack").unwrap();
        assert_eq!(scope.repo_path, "/git/o/r");
    }

    #[tokio::test]
    async fn receive_pack_can_wait_for_headers_but_not_a_stalled_body() {
        use tokio::time::{advance, pause, resume};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let repo = format!("http://{}/git/o/r", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(|_: axum::body::Bytes| async {
            // Model slow finalization after the upload, before response headers.
            pause();
            advance(READ_TIMEOUT + Duration::from_secs(1)).await;
            resume();
            axum::body::Body::from_stream(futures_util::stream::pending::<
                Result<axum::body::Bytes, std::io::Error>,
            >())
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let scope = Scope::parse(&repo, "git-receive-pack").unwrap();
        let proxy = start(scope, Counting::default()).await.unwrap();
        let response = client()
            .build()
            .unwrap()
            .post(format!("{}/git-receive-pack", proxy.local_url()))
            .header(SECRET_HEADER, &proxy.secret)
            .body("pack")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        pause();
        advance(READ_TIMEOUT + Duration::from_secs(1)).await;
        resume();
        let body = tokio::time::timeout(Duration::from_secs(5), response.bytes()).await;
        assert!(body.expect("idle body did not time out").is_err());
    }

    #[tokio::test]
    async fn refusals_happen_before_the_signer_is_asked() {
        let (origin, seen) = upstream(None, None).await;
        let signer = Counting::default();
        let scope = Scope::parse(&format!("{origin}/git/o/r"), "git-upload-pack").unwrap();
        let proxy = start(scope, signer.clone()).await.unwrap();
        let s = Some(proxy.secret.as_str());
        let up = "/git/o/r/info/refs?service=git-upload-pack";
        for (method, path, secret) in [
            ("GET", up, None),
            ("GET", up, Some("0".repeat(64)).as_deref()),
            // Cross-service: an upload-pack scope never reaches receive-pack.
            ("POST", "/git/o/r/git-receive-pack", s),
            ("GET", "/git/o/r/info/refs?service=git-receive-pack", s),
            // Wrong method for the endpoint, other repo, extra query.
            ("POST", up, s),
            ("GET", "/git/o/r/git-upload-pack", s),
            ("POST", "/git/o/other/git-upload-pack", s),
            ("GET", "/git/o/r/info/refs?service=git-upload-pack&x=1", s),
            ("POST", "/git/o/r/../other/git-upload-pack", s),
        ] {
            assert_eq!(
                raw(&proxy, method, path, secret).await,
                403,
                "{method} {path}"
            );
        }
        assert!(signer.0.lock().unwrap().is_empty(), "signer was asked");
        assert!(seen.lock().unwrap().is_empty(), "upstream was reached");
    }

    #[tokio::test]
    async fn stock_git_v2_fetch_gets_a_fresh_proof_per_request_and_keeps_git_protocol() {
        let root = served_repo();
        let (origin, seen) = upstream(Some(root.path().to_owned()), None).await;
        let signer = Counting::default();
        let scope = Scope::parse(&format!("{origin}/git/o/r.git"), "git-upload-pack").unwrap();
        let proxy = start(scope, signer.clone()).await.unwrap();
        let dst = tempfile::tempdir().unwrap();
        let config = proxy.git_config();
        let (forward, forwarded) = upstream(None, Some(origin.clone())).await;
        let mut git = tokio::process::Command::new("git");
        git.env("http_proxy", &forward)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env("GIT_TRACE_CURL", "1")
            .env("GIT_CURL_VERBOSE", "1")
            .args(["-c", &format!("remote.origin.proxy={forward}")])
            .env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.into_iter().enumerate() {
            git.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        proxy.protect_git_child(git.as_std_mut());
        let out = git
            .current_dir(dst.path())
            .args([
                "-c",
                "protocol.version=2",
                "clone",
                "-q",
                &proxy.local_url(),
                "out",
            ])
            .output()
            .await
            .unwrap();
        assert!(forwarded.lock().unwrap().is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(&proxy.secret));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("out/a.txt")).unwrap(),
            "hello\n"
        );

        let seen = seen.lock().unwrap();
        let posts = seen.iter().filter(|r| r.0 == "POST").count();
        assert!(
            posts >= 2,
            "v2 sends ls-refs and fetch as separate POSTs: {seen:?}"
        );
        let mut proofs: Vec<_> = seen.iter().map(|r| r.2.clone().unwrap()).collect();
        let n = proofs.len();
        proofs.dedup();
        assert_eq!(proofs.len(), n, "one proof per request");
        for (method, path, _, protocol, secret) in seen.iter() {
            assert_eq!(protocol.as_deref(), Some("version=2"), "{method} {path}");
            assert!(!secret, "the proxy secret left loopback");
        }
        // Each proof was signed for the exact endpoint and method it carried.
        let calls = signer.0.lock().unwrap();
        assert_eq!(calls.len(), n);
        assert_eq!(
            calls[0],
            (
                "GET".into(),
                format!("{origin}/git/o/r/info/refs?service=git-upload-pack")
            )
        );
        assert!(calls[1..]
            .iter()
            .all(|c| *c == ("POST".into(), format!("{origin}/git/o/r/git-upload-pack"))));
    }

    #[tokio::test]
    async fn a_redirect_is_refused_and_the_foreign_listener_sees_nothing() {
        let (foreign, foreign_seen) = upstream(None, None).await;
        let (origin, seen) = upstream(None, Some(foreign)).await;
        let scope = Scope::parse(&format!("{origin}/git/o/r"), "git-upload-pack").unwrap();
        let proxy = start(scope, Counting::default()).await.unwrap();
        let up = "/git/o/r/info/refs?service=git-upload-pack";
        assert_eq!(raw(&proxy, "GET", up, Some(&proxy.secret)).await, 502);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the origin itself was reached"
        );
        assert!(
            foreign_seen.lock().unwrap().is_empty(),
            "the redirect was followed"
        );
    }

    /// The proxy's streaming body already keeps reqwest from replaying a
    /// request on a redirect; the client must refuse even a replayable one.
    #[tokio::test]
    async fn the_client_never_follows_a_redirect() {
        let (foreign, foreign_seen) = upstream(None, None).await;
        let (origin, _) = upstream(None, Some(foreign)).await;
        let response = client().build().unwrap().get(origin).send().await.unwrap();
        assert_eq!(response.status(), 302);
        assert!(foreign_seen.lock().unwrap().is_empty());
    }

    /// An HTTPS upstream on a fresh self-signed `localhost` certificate that
    /// answers every request `200`; returns its origin and certificate.
    async fn tls_upstream() -> (String, reqwest::Certificate) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let der = cert.cert.der().clone();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key.into())
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let _ = tls.read(&mut [0; 4096]).await;
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        let root = reqwest::Certificate::from_der(der.as_ref()).unwrap();
        (format!("https://localhost:{port}"), root)
    }

    #[tokio::test]
    async fn an_extra_root_is_trusted_only_when_the_caller_passes_it() {
        let (origin, root) = tls_upstream().await;
        let up = "/git/o/r/info/refs?service=git-upload-pack";
        let scope = || Scope::parse(&format!("{origin}/git/o/r"), "git-upload-pack").unwrap();
        let untrusted = start(scope(), Counting::default()).await.unwrap();
        assert_eq!(
            raw(&untrusted, "GET", up, Some(&untrusted.secret)).await,
            502,
            "a private CA was trusted without being passed"
        );
        let trusted = start_trusting(scope(), Counting::default(), Some(root))
            .await
            .unwrap();
        assert_eq!(raw(&trusted, "GET", up, Some(&trusted.secret)).await, 200);
    }

    /// Whether `port` refuses connections within half a second: aborting
    /// the job is asynchronous, so the listener closes soon, not at once.
    async fn closed(port: u16) -> bool {
        for _ in 0..50 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn dropping_the_proxy_closes_its_port() {
        let (origin, _) = upstream(None, None).await;
        let scope = Scope::parse(&format!("{origin}/git/o/r"), "git-upload-pack").unwrap();
        let proxy = start(scope, Counting::default()).await.unwrap();
        let port = proxy.port;
        // An idle keep-alive connection is open when the job ends.
        let held = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        drop(proxy);
        assert!(closed(port).await, "the listener survived its Proxy");
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(2), async {
            use tokio::io::AsyncReadExt;
            let mut held = held;
            held.read(&mut buf).await
        })
        .await
        .expect("the open connection survived its Proxy");
        assert!(matches!(n, Ok(0) | Err(_)));
    }

    /// Holds a token for as long as anything keeps the signer alive, and
    /// never answers, so a request stays in flight inside `sign`.
    struct Stalled {
        _token: Arc<()>,
        signing: tokio::sync::mpsc::Sender<()>,
    }

    impl Signer for Stalled {
        async fn sign(&self, _: &str, _: &str) -> Result<Headers, String> {
            let _ = self.signing.send(()).await;
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn dropping_the_proxy_mid_request_cancels_it_and_releases_the_signer() {
        let (origin, _) = upstream(None, None).await;
        let scope = Scope::parse(&format!("{origin}/git/o/r"), "git-upload-pack").unwrap();
        let token = Arc::new(());
        let (signing, mut signed) = tokio::sync::mpsc::channel(1);
        let proxy = start(
            scope,
            Stalled {
                _token: token.clone(),
                signing,
            },
        )
        .await
        .unwrap();
        let (port, url) = (proxy.port, proxy.local_url());
        let request = tokio::spawn(
            client()
                .build()
                .unwrap()
                .get(format!("{url}/info/refs?service=git-upload-pack"))
                .header(SECRET_HEADER, proxy.secret.clone())
                .send(),
        );
        // The request is inside the signer when the job ends.
        signed.recv().await.unwrap();
        assert_eq!(Arc::strong_count(&token), 2);
        drop(proxy);
        let outcome = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .expect("the in-flight request survived its Proxy")
            .unwrap();
        assert!(outcome.is_err(), "the cancelled request got a response");
        for _ in 0..50 {
            if Arc::strong_count(&token) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            Arc::strong_count(&token),
            1,
            "the signer outlived its Proxy"
        );
        assert!(closed(port).await, "the listener survived its Proxy");
    }
}
