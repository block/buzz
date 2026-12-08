//! The public ingest seam and a separate, internal-only operations router.
use std::{net::SocketAddr, sync::Arc, time::Instant};

use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use metrics_exporter_prometheus::PrometheusHandle;
use nostr::Event;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::{
    config::Config,
    metrics::{self, Outcome},
    schema::Batch,
    sink::Sink,
    store::Store,
};

pub(crate) const MAX_BODY: usize = 256 * 1024;

pub(crate) struct App<S> {
    config: Config,
    store: S,
    sink: Sink,
    slots: Arc<Semaphore>,
    metrics: PrometheusHandle,
}
impl<S: Store> App<S> {
    pub(crate) fn new(config: Config, store: S) -> Result<Arc<Self>, &'static str> {
        crate::install_crypto_provider();
        let sink =
            Sink::new(config.collector.clone()).map_err(|_| "collector initialization failed")?;
        let metrics = metrics::install()?;
        let slots = Arc::new(Semaphore::new(config.concurrency));
        Ok(Arc::new(Self {
            config,
            store,
            sink,
            slots,
            metrics,
        }))
    }
}

pub(crate) fn public<S: Store>(app: Arc<App<S>>) -> Router {
    let shared = app.config.admin_bind == Some(app.config.bind);
    let router = Router::new()
        .route("/v1/metrics", post(ingest::<S>))
        .with_state(app.clone());
    if shared {
        router.merge(admin(app))
    } else {
        router
    }
}
pub(crate) fn admin<S: Store>(app: Arc<App<S>>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/metrics", get(render::<S>))
        .with_state(app)
}
async fn render<S: Store>(State(app): State<Arc<App<S>>>) -> impl IntoResponse {
    let mut rendered = app.metrics.render();
    if !rendered.ends_with("# EOF\n") {
        rendered.push_str("# EOF\n");
    }
    (
        [(
            header::CONTENT_TYPE,
            "application/openmetrics-text; version=1.0.0; charset=utf-8",
        )],
        rendered,
    )
}

struct Rejected(StatusCode, Outcome, &'static str);
impl Rejected {
    fn response(self) -> Response {
        (self.0, Json(serde_json::json!({"error": self.2}))).into_response()
    }
}
async fn ingest<S: Store>(
    State(app): State<Arc<App<S>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request<Body>,
) -> Response {
    let started = Instant::now();
    let Ok(_slot) = app.slots.clone().try_acquire_owned() else {
        metrics::observe(Outcome::Busy, 0.0, 0);
        return Rejected(StatusCode::SERVICE_UNAVAILABLE, Outcome::Busy, "busy").response();
    };
    let result = tokio::time::timeout(app.config.timeout, admit(&app, peer, request)).await;
    match result {
        Ok(Ok(count)) => {
            metrics::observe(Outcome::Accepted, started.elapsed().as_secs_f64(), count);
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({"accepted": count})),
            )
                .into_response()
        }
        Ok(Err(rejection)) => {
            metrics::observe(rejection.1, started.elapsed().as_secs_f64(), 0);
            rejection.response()
        }
        Err(_) => {
            metrics::observe(Outcome::Timeout, started.elapsed().as_secs_f64(), 0);
            Rejected(StatusCode::GATEWAY_TIMEOUT, Outcome::Timeout, "timeout").response()
        }
    }
}

fn quota_key(scope: &str, category: &str, identity: &[u8]) -> String {
    format!(
        "{scope}:quota:{category}:{}",
        hex::encode(Sha256::digest(identity))
    )
}
async fn charge<S: Store>(app: &App<S>, key: &str, limit: u64) -> Result<(), Rejected> {
    match app.store.charge(key, limit).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Rejected(
            StatusCode::TOO_MANY_REQUESTS,
            Outcome::Rate,
            "rate_limited",
        )),
        Err(_) => Err(Rejected(
            StatusCode::SERVICE_UNAVAILABLE,
            Outcome::Store,
            "admission_unavailable",
        )),
    }
}
fn authentication() -> Rejected {
    Rejected(
        StatusCode::UNAUTHORIZED,
        Outcome::Authentication,
        "invalid_authentication",
    )
}
fn bad_body() -> Rejected {
    Rejected(StatusCode::BAD_REQUEST, Outcome::Body, "invalid_body")
}

async fn admit<S: Store>(
    app: &App<S>,
    peer: SocketAddr,
    request: Request<Body>,
) -> Result<usize, Rejected> {
    let ip = app
        .config
        .client_ip(peer.ip(), request.headers())
        .map_err(|_| bad_body())?;
    let (parts, body) = request.into_parts();
    if let Some(length) = parts.headers.get(header::CONTENT_LENGTH) {
        let length: u64 = length
            .to_str()
            .map_err(|_| bad_body())?
            .parse()
            .map_err(|_| bad_body())?;
        if length > MAX_BODY as u64 {
            return Err(Rejected(
                StatusCode::PAYLOAD_TOO_LARGE,
                Outcome::Body,
                "body_too_large",
            ));
        }
    }
    if parts
        .headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v != "identity")
    {
        return Err(bad_body());
    }
    let media = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next());
    if !media.is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json")) {
        return Err(bad_body());
    }
    let mut auths = parts.headers.get_all(header::AUTHORIZATION).iter();
    let auth = auths
        .next()
        .and_then(|value| value.to_str().ok())
        .ok_or_else(authentication)?;
    if auths.next().is_some() || auth.len() > 8192 {
        return Err(authentication());
    }
    let token = auth.strip_prefix("Nostr ").ok_or_else(authentication)?;
    let scope = app.config.scope();
    // Reserve IP and global budget atomically. An exhausted IP cannot spend
    // global quota; global denial does not allocate fresh IP keys.
    match app
        .store
        .admit_request(
            &quota_key(&scope, "ip", ip.to_string().as_bytes()),
            app.config.ip_per_minute,
            &quota_key(&scope, "global", b"all"),
            app.config.global_per_minute,
        )
        .await
    {
        Ok(true) => (),
        Ok(false) => {
            return Err(Rejected(
                StatusCode::TOO_MANY_REQUESTS,
                Outcome::Rate,
                "rate_limited",
            ))
        }
        Err(_) => {
            return Err(Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                Outcome::Store,
                "admission_unavailable",
            ))
        }
    }
    let decoded = STANDARD.decode(token).map_err(|_| authentication())?;
    if decoded.len() > 6144 {
        return Err(authentication());
    }
    let event_json = std::str::from_utf8(&decoded).map_err(|_| authentication())?;
    let event: Event = serde_json::from_str(event_json).map_err(|_| authentication())?;
    let path = parts
        .uri
        .path_and_query()
        .map_or("/v1/metrics", |value| value.as_str());
    let expected_url = format!("{}{path}", app.config.public_origin);
    // The shared verifier normalizes URLs and permits absent body hashes for
    // other consumers. This endpoint deliberately requires the stricter contract.
    if tag(&event, "u") != Some(expected_url.as_str())
        || tag(&event, "method") != Some("POST")
        || tag(&event, "payload").is_none()
    {
        return Err(authentication());
    }
    let body = to_bytes(body, MAX_BODY).await.map_err(|_| {
        Rejected(
            StatusCode::PAYLOAD_TOO_LARGE,
            Outcome::Body,
            "body_too_large",
        )
    })?;
    let signer = buzz_auth::verify_nip98_event(event_json, &expected_url, "POST", Some(&body))
        .map_err(|_| authentication())?;
    charge(
        app,
        &quota_key(&scope, "pubkey", signer.to_hex().as_bytes()),
        app.config.key_per_minute,
    )
    .await?;
    let batch = Batch::parse(&body)
        .map_err(|_| Rejected(StatusCode::BAD_REQUEST, Outcome::Schema, "invalid_schema"))?;
    match app.store.claim(&scope, &event.id).await {
        Ok(true) => (),
        Ok(false) => {
            return Err(Rejected(
                StatusCode::CONFLICT,
                Outcome::Replay,
                "replayed_authentication",
            ))
        }
        Err(_) => {
            return Err(Rejected(
                StatusCode::SERVICE_UNAVAILABLE,
                Outcome::Store,
                "admission_unavailable",
            ))
        }
    }
    // Neither signer, Authorization, peer IP, headers nor raw input is passed to the sink.
    app.sink.forward(&batch.records).await.map_err(|_| {
        Rejected(
            StatusCode::BAD_GATEWAY,
            Outcome::Collector,
            "collector_unavailable",
        )
    })?;
    Ok(batch.records.len())
}

fn tag<'a>(event: &'a Event, key: &str) -> Option<&'a str> {
    let mut matches = event
        .tags
        .iter()
        .filter(|tag| tag.as_slice().first().is_some_and(|name| name == key));
    let tag = matches.next()?.as_slice();
    if matches.next().is_some() || tag.len() != 2 {
        return None;
    }
    tag.get(1).map(String::as_str)
}

#[cfg(test)]
mod tests;
