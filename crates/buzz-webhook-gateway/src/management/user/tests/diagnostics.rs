use super::*;
use crate::remote_signer::RemoteSigner;
use serde_json::{json, Value};
use std::{io::Write, sync::Mutex};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Both dependencies serve on loopback. The gateway still performs its real HTTP
// request and WebSocket handshake from the background connection task.
async fn registration_warning(assertion: Router, request_id: &str) -> Value {
    let api = assertion.route(
        "/",
        get(|| async { (StatusCode::FORBIDDEN, "private relay response") }),
    );
    let h = Harness::with_relay(Keys::generate(), Keys::generate(), api, |address| {
        let base = Url::parse(&format!("http://{address}/")).unwrap();
        GatewayKeySigner::configured(None, Some(RemoteSigner::new(base, true).unwrap()))
    })
    .await;
    let mut config = h.configure("github", 1);
    config["secret"] = json!("private webhook secret");
    let mut req = h.request("POST", "/v1/integrations", &config);
    req.headers_mut()
        .insert("x-request-id", request_id.parse().unwrap());

    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_env_filter("buzz_webhook_gateway=warn")
        .with_writer(move || writer.clone())
        .finish();
    // The current-thread runtime also polls the shared socket task under this subscriber.
    let _guard = tracing::subscriber::set_default(subscriber);
    let response = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error":"ownership_unavailable"})
    );

    let bytes = capture.0.lock().unwrap();
    // A single JSON object also asserts there was exactly one gateway log.
    let event: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(event["level"], "WARN");
    event["fields"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn registration_warns_on_non_json_assertion() {
    let signer = Router::new().route(
        "/relay-assertion",
        post(|| async {
            (
                [(header::CONTENT_TYPE, "application/octet-stream")],
                "private signer response",
            )
        }),
    );
    let warning = registration_warning(signer, "request-decode").await;
    assert_eq!(
        warning,
        json!({
            "message": "webhook registration ownership lookup failed",
            "request_id": "request-decode", "dependency": "signer", "stage": "decode_assertion",
            "error_category": "invalid_json", "http_status": 200, "content_type": "application/octet-stream",
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn registration_warns_on_rejected_websocket_upgrade() {
    let signer = Router::new().route(
        "/relay-assertion",
        post(|| async { Json(json!({"assertion": "private-example-assertion"})) }),
    );
    let warning = registration_warning(signer, "request-upgrade").await;
    assert_eq!(
        warning,
        json!({
            "message": "webhook registration ownership lookup failed",
            "request_id": "request-upgrade", "dependency": "relay", "stage": "open_websocket",
            "error_category": "upgrade_rejected", "http_status": 403,
        })
    );
}
