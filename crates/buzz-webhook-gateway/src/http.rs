use std::time::Duration;

use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

/// Builds the public router and the private health probe router.
pub fn router(pool: PgPool, draining: CancellationToken) -> (Router, Router) {
    let private = Router::new()
        .route("/_liveness", get(live))
        .route("/_readiness", get(ready))
        .with_state((pool, draining));
    (Router::new(), private)
}

async fn live() -> Json<Value> {
    Json(json!({ "status": "alive" }))
}

async fn ready(
    State((pool, draining)): State<(PgPool, CancellationToken)>,
) -> (StatusCode, Json<Value>) {
    let probe = tokio::time::timeout(
        Duration::from_secs(1),
        sqlx::query("SELECT 1").execute(&pool),
    );
    let ready = tokio::select! {
        biased;
        _ = draining.cancelled() => false,
        result = probe => matches!(result, Ok(Ok(_))),
    };
    if ready {
        (StatusCode::OK, Json(json!({ "status": "ready" })))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "not_ready" })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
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
        let (public, private) = router(pool, CancellationToken::new());
        for path in ["/", "/_liveness", "/_readiness"] {
            assert_eq!(
                get_response(public.clone(), path).await.0,
                StatusCode::NOT_FOUND
            );
        }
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
