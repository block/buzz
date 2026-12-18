// Test code may use the production bans in clippy.toml.
#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]

//! HTTP error logging, in a test binary of its own: tracing caches each
//! callsite's interest globally, so a test that runs the routers on another
//! thread can register the logging callsite as disabled just as this test
//! installs its subscriber, and the events never reach it.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use buzz_webhook_gateway::{
    config::RelayScheme,
    http::IntakeLimits,
    intake::RateLimiter,
    private_router, router,
    secrets::{SecretKey, SecretKeyring},
    store::MemoryStore,
    AppState,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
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

fn memory_state() -> AppState {
    AppState {
        store: Arc::new(MemoryStore::default()),
        secrets: Arc::new(
            SecretKeyring::new(vec![SecretKey::new("test", &[9; 32]).unwrap()]).unwrap(),
        ),
        user_management: None,
        intake: IntakeLimits {
            max_body_bytes: 1024,
            concurrency: 32,
            timeout: std::time::Duration::from_secs(10),
            timestamp_tolerance_seconds: 30,
        },
        rate_limiter: Arc::new(RateLimiter::new(100)),
        now: Utc::now,
        draining: CancellationToken::new(),
        public_scheme: RelayScheme::Https,
        public_host: None,
        provider_hosts: Default::default(),
    }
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
