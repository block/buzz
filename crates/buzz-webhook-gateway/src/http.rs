//! HTTP routes for webhook intake, owner management, Kubernetes probes and Prometheus metrics.
use crate::config::RelayScheme;
use crate::intake::RateLimiter;
use crate::secrets::SecretKeyring;
use crate::store::Store;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::get,
    Router,
};
use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::PrometheusHandle;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tower_http::limit::RequestBodyLimitLayer;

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
    /// Scheme used when reporting an integration's `delivery_url`.
    pub public_scheme: RelayScheme,
}

/// Intake bounds that shape the public router.
#[derive(Clone, Copy, Debug)]
pub struct IntakeLimits {
    /// Bodies above this are refused with 413 before any handler runs.
    pub max_body_bytes: usize,
    /// Window for provider timestamps where the provider supplies one.
    pub timestamp_tolerance_seconds: i64,
}

pub(crate) fn error(status: StatusCode, code: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": code }))).into_response()
}

async fn live() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "alive" }))
}

async fn ready(State((store, draining)): State<(Arc<dyn Store>, CancellationToken)>) -> Response {
    use crate::metrics::{record_readiness_failure, ReadinessFailure};
    let failure = tokio::select! {
        biased;
        _ = draining.cancelled() => ReadinessFailure::NotAccepting,
        result = tokio::time::timeout(Duration::from_secs(1), store.ready()) => {
            if matches!(result, Ok(Ok(()))) {
                return Json(serde_json::json!({ "status": "ready" })).into_response();
            }
            ReadinessFailure::Store
        }
    };
    record_readiness_failure(failure);
    error(StatusCode::SERVICE_UNAVAILABLE, "not_ready")
}

/// Build the private Kubernetes probe router.
pub fn private_probes(store: Arc<dyn Store>, draining: CancellationToken) -> Router {
    Router::new()
        .route("/_liveness", get(live))
        .route("/_readiness", get(ready))
        .with_state((store, draining))
}

/// Build the gateway router for the public listener.
pub fn router(state: AppState) -> Router {
    let mut app =
        crate::intake::routes().layer(RequestBodyLimitLayer::new(state.intake.max_body_bytes));
    if state.user_management.is_some() {
        app = app.merge(crate::management::user::routes());
    }
    app.with_state(state)
}

/// Serve intake, owner management and Prometheus scrapes on the public listener.
pub fn router_with_metrics(state: AppState, handle: PrometheusHandle) -> Router {
    router(state).route("/metrics", get(scrape_metrics).with_state(handle))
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
            to_bytes(response.into_body(), 256).await.unwrap().to_vec(),
        )
    }

    #[tokio::test]
    async fn probes_are_private_and_only_readiness_requires_postgres() {
        let pool = PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new());
        pool.close().await;
        let store = Arc::new(crate::postgres::PostgresStore::new(pool));
        let private = private_probes(store, CancellationToken::new());
        assert_eq!(
            get_response(private.clone(), "/").await.0,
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
}
