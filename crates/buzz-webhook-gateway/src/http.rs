//! HTTP routes for webhook intake, owner management, Kubernetes probes and Prometheus metrics.
use crate::config::RelayScheme;
use crate::intake::RateLimiter;
use crate::secrets::SecretKeyring;
use crate::store::Store;
use axum::{
    extract::{MatchedPath, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::get,
    Extension, Router,
};
use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::PrometheusHandle;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tower_http::{limit::RequestBodyLimitLayer, timeout::TimeoutLayer};

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn Store>,
    /// Seals provider secrets at rest; only the current key seals.
    pub secrets: Arc<SecretKeyring>,
    /// Optional direct management for verified individual agent owners.
    pub user_management: Option<Arc<crate::management::user::UserManagement>>,
    /// Public intake bounds from configuration.
    pub intake: IntakeLimits,
    /// Per-integration intake rate limiter.
    pub rate_limiter: Arc<RateLimiter>,
    /// Injectable clock so tests can drive secret grace windows.
    pub now: fn() -> DateTime<Utc>,
    /// Signals shutdown to readiness checks.
    pub draining: CancellationToken,
    /// Scheme used when reporting an integration's `delivery_url`.
    pub public_scheme: RelayScheme,
    /// Configured public intake hostname.
    pub public_host: Option<Arc<str>>,
}

impl AppState {
    pub(crate) fn delivery_host<'a>(&'a self, community_host: &'a str) -> &'a str {
        self.public_host.as_deref().unwrap_or(community_host)
    }
}

/// Intake bounds that shape the public router.
#[derive(Clone, Copy, Debug)]
pub struct IntakeLimits {
    /// Bodies above this are refused with 413 before any handler runs.
    pub max_body_bytes: usize,
    /// Fail-fast process-wide limit on requests doing store work.
    pub concurrency: usize,
    /// Deadline for the complete intake request.
    pub timeout: Duration,
    /// Maximum number of secrets accepted for verification.
    pub max_secrets: usize,
    /// Window for provider timestamps where the provider supplies one.
    pub timestamp_tolerance_seconds: i64,
}

#[derive(Clone, Copy)]
struct ErrorCode(&'static str);

pub(crate) fn error(status: StatusCode, code: &'static str) -> Response {
    error_with_details(status, code, serde_json::json!({}))
}

pub(crate) fn error_with_details(
    status: StatusCode,
    code: &'static str,
    mut details: serde_json::Value,
) -> Response {
    details["error"] = code.into();
    (status, Extension(ErrorCode(code)), Json(details)).into_response()
}

async fn log_http_error(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().cloned();
    let request_id = request.headers().get("x-request-id").cloned();
    let response = next.run(request).await;
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        // Use the route template even when a path segment or query contains a secret.
        let route = route.as_ref().map_or("unmatched", MatchedPath::as_str);
        let request_id = request_id
            .as_ref()
            .and_then(|id| id.to_str().ok())
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            });
        let error_code = response.extensions().get::<ErrorCode>().map(|code| code.0);
        let status = status.as_u16();
        if status >= 500 {
            tracing::error!(%method, route, status, error_code, request_id, "webhook gateway HTTP request failed");
        } else {
            tracing::warn!(%method, route, status, error_code, request_id, "webhook gateway HTTP request failed");
        }
    }
    response
}

async fn live() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "alive" }))
}

async fn ready(State(state): State<AppState>) -> Response {
    use crate::metrics::{record_readiness_failure, ReadinessFailure};
    let failure = tokio::select! {
        biased;
        _ = state.draining.cancelled() => ReadinessFailure::NotAccepting,
        result = tokio::time::timeout(Duration::from_secs(1), state.store.ready()) => {
            if matches!(result, Ok(Ok(()))) {
                return Json(serde_json::json!({ "status": "ready" })).into_response();
            }
            ReadinessFailure::Store
        }
    };
    record_readiness_failure(failure);
    error(StatusCode::SERVICE_UNAVAILABLE, "not_ready")
}

/// Build the gateway router for the public listener.
pub fn router(state: AppState) -> Router {
    let mut app = crate::intake::routes()
        .layer(RequestBodyLimitLayer::new(state.intake.max_body_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            state.intake.timeout,
        ))
        // Shared by every clone of this router. The handler takes a permit
        // once the body is read, so a slow upload costs only its connection.
        .layer(Extension(Arc::new(Semaphore::new(
            state.intake.concurrency,
        ))));
    if state.user_management.is_some() {
        app = app.merge(crate::management::user::routes());
    }
    app.layer(middleware::from_fn(log_http_error))
        .with_state(state)
}

/// Build the private router for health probes and Prometheus scrapes.
pub fn private_router(state: AppState, handle: PrometheusHandle) -> Router {
    Router::new()
        .route("/_liveness", get(live))
        .route("/_readiness", get(ready))
        .with_state(state)
        .route("/metrics", get(scrape_metrics).with_state(handle))
        .layer(middleware::from_fn(log_http_error))
}

async fn scrape_metrics(State(handle): State<PrometheusHandle>) -> impl IntoResponse {
    handle.run_upkeep();
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        handle.render(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use serde_json::{json, Value};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tower::ServiceExt;

    async fn get_response(router: Router, path: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = router.oneshot(request).await.unwrap();
        (
            response.status(),
            to_bytes(response.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    #[tokio::test]
    async fn private_probes_and_metrics_are_not_on_public_router() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let store = Arc::new(crate::postgres::PostgresStore::new(pool));
        let state = AppState {
            store,
            secrets: Arc::new(
                SecretKeyring::new(vec![
                    crate::secrets::SecretKey::new("test", &[9; 32]).unwrap()
                ])
                .unwrap(),
            ),
            user_management: None,
            intake: IntakeLimits {
                max_body_bytes: 1024,
                concurrency: 32,
                timeout: std::time::Duration::from_secs(10),
                max_secrets: 8,
                timestamp_tolerance_seconds: 30,
            },
            rate_limiter: Arc::new(RateLimiter::new(100)),
            now: Utc::now,
            draining: CancellationToken::new(),
            public_scheme: RelayScheme::Https,
            public_host: None,
        };
        let public = router(state.clone());
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let private = private_router(state, recorder.handle());
        for path in ["/_liveness", "/_readiness", "/metrics"] {
            assert_eq!(
                get_response(public.clone(), path).await.0,
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            get_response(private.clone(), "/metrics").await.0,
            StatusCode::OK
        );
        assert_eq!(
            get_response(public.clone(), "/").await.0,
            StatusCode::NOT_FOUND
        );
        let (status, body) = get_response(private.clone(), "/_liveness").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"status":"alive"})
        );
        let (status, body) = get_response(private, "/_readiness").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error":"not_ready"})
        );
    }
    fn memory_state() -> AppState {
        AppState {
            store: Arc::new(crate::store::MemoryStore::default()),
            secrets: Arc::new(
                SecretKeyring::new(vec![
                    crate::secrets::SecretKey::new("test", &[9; 32]).unwrap()
                ])
                .unwrap(),
            ),
            user_management: None,
            intake: IntakeLimits {
                max_body_bytes: 1024,
                concurrency: 32,
                timeout: std::time::Duration::from_secs(10),
                max_secrets: 8,
                timestamp_tolerance_seconds: 30,
            },
            rate_limiter: Arc::new(RateLimiter::new(100)),
            now: Utc::now,
            draining: CancellationToken::new(),
            public_scheme: RelayScheme::Https,
            public_host: None,
        }
    }

    #[tokio::test]
    async fn private_router_reports_draining_and_rejects_intake() {
        let state = memory_state();
        state.draining.cancel();
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let private = private_router(state, recorder.handle());
        assert_eq!(
            get_response(private.clone(), "/_readiness").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let request = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            private.oneshot(request).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn stalled_bodies_time_out_without_holding_intake_permits() {
        use futures_util::stream;
        use std::convert::Infallible;
        let mut state = memory_state();
        state.intake.concurrency = 1;
        state.intake.timeout = Duration::from_millis(200);
        let public = router(state);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let stalled = stream::once(async move {
            let _ = ready_tx.send(());
            std::future::pending::<Result<axum::body::Bytes, Infallible>>().await
        });
        let request = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .body(Body::from_stream(stalled))
            .unwrap();
        let stalled = tokio::spawn(public.clone().oneshot(request));
        ready_rx.await.unwrap();
        let request = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), public.oneshot(request))
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), stalled)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn intake_deadline_covers_blocked_store_lookup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (_connection, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let pool = PgPoolOptions::new()
            .connect_lazy_with(PgConnectOptions::new().host("127.0.0.1").port(port));
        let mut state = memory_state();
        state.store = Arc::new(crate::postgres::PostgresStore::new(pool));
        state.intake.concurrency = 1;
        state.intake.timeout = Duration::from_millis(200);
        let public = router(state.clone());
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let private = private_router(state, recorder.handle());
        let request = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .body(Body::empty())
            .unwrap();
        let request = tokio::spawn(public.clone().oneshot(request));
        accepted_rx.await.unwrap();
        // The blocked lookup holds the only permit, so a clone of the router
        // refuses the next request at once; the private listener is unaffected.
        let saturated = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(50), public.oneshot(saturated))
                .await
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(get_response(private, "/_liveness").await.0, StatusCode::OK);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), request)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        server.abort();
    }

    #[tokio::test]
    async fn streaming_body_limit_and_fixed_host_reject_before_store_lookup() {
        use futures_util::stream;
        use std::convert::Infallible;
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let mut state = memory_state();
        state.store = Arc::new(crate::postgres::PostgresStore::new(pool));
        state.public_host = Some(Arc::from("hooks.example.org"));
        let public = router(state);
        let stream = stream::iter(vec![Ok::<_, Infallible>(axum::body::Bytes::from(vec![
            1;
            1025
        ]))]);
        let req = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .header("host", "hooks.example.org")
            .body(Body::from_stream(stream))
            .unwrap();
        assert_eq!(
            public.clone().oneshot(req).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let req = Request::post("/v1/webhooks/00000000-0000-0000-0000-000000000001")
            .header("host", "wrong.example.org")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            public.oneshot(req).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn logs_http_errors_on_both_listeners() {
        use std::sync::Mutex;
        use tracing_subscriber::fmt::MakeWriter;

        let state = memory_state();
        state.draining.cancel();
        let public = router(state.clone());
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let private = private_router(state, recorder.handle());
        let logs = Arc::new(Mutex::new(Vec::<u8>::new()));

        // Keep the writer shared with the assertion after each request has completed.
        struct LogWriter(Arc<Mutex<Vec<u8>>>);
        impl<'a> MakeWriter<'a> for LogWriter {
            type Writer = <Mutex<Vec<u8>> as MakeWriter<'a>>::Writer;
            fn make_writer(&'a self) -> Self::Writer {
                self.0.make_writer()
            }
        }

        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_env_filter("buzz_webhook_gateway::http=warn")
            .with_writer(LogWriter(logs.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let path = "/v1/webhooks/00000000-0000-0000-0000-000000000001?token=private";
        let request = Request::post(path)
            .header("x-request-id", "request-42")
            .header("authorization", "private")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            public.clone().oneshot(request).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        let oversized = Request::post(path)
            .header("content-length", "1025")
            .body(Body::from(vec![0; 1025]))
            .unwrap();
        assert_eq!(
            public.clone().oneshot(oversized).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            get_response(public, "/private").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get_response(private.clone(), "/_liveness").await.0,
            StatusCode::OK
        );
        assert_eq!(
            get_response(private, "/_readiness").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let bytes = logs.lock().unwrap();
        let events: Vec<_> = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<Value>()
            .map(Result::unwrap)
            .map(|event| (event["level"].clone(), event["fields"].clone()))
            .collect();
        let message = "webhook gateway HTTP request failed";
        assert_eq!(
            events,
            vec![
                (
                    json!("WARN"),
                    json!({"message":message,"status":404,"method":"POST","route":"/v1/webhooks/{integration_id}","request_id":"request-42","error_code":"not_found"})
                ),
                (
                    json!("WARN"),
                    json!({"message":message,"status":413,"method":"POST","route":"/v1/webhooks/{integration_id}"})
                ),
                (
                    json!("WARN"),
                    json!({"message":message,"status":404,"method":"GET","route":"unmatched"})
                ),
                (
                    json!("ERROR"),
                    json!({"message":message,"status":503,"method":"GET","route":"/_readiness","error_code":"not_ready"})
                ),
            ]
        );
    }
}
