//! Production router/auth/sink seam with a real local OTLP HTTP collector.
use super::*;
use crate::store::testing::Memory;
use axum::http::HeaderMap;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use std::{
    sync::{atomic::Ordering, Mutex},
    time::Duration,
};
use tower::ServiceExt;

const ORIGIN: &str = "https://otel.example.org";
const PATH: &str = "/v1/metrics?batch=one";
const BODY: &[u8] = br#"{"schema":1,"records":[{"schema":1,"type":"request_count","level":1,"app_version":"1.0.0","operation":"search","outcome":"ok","count":1}]}"#;

struct Collector {
    endpoint: url::Url,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Collector {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn collector(status: StatusCode, ack: Value) -> Collector {
    collector_bytes(status, serde_json::to_vec(&ack).unwrap()).await
}
async fn collector_bytes(status: StatusCode, ack: Vec<u8>) -> Collector {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let router = Router::new().route(
        "/v1/logs",
        post(move |headers: HeaderMap, Json(value): Json<Value>| {
            let seen = record.clone();
            let ack = ack.clone();
            async move {
                seen.lock().unwrap().push((headers, value));
                (status, [(header::CONTENT_TYPE, "application/json")], ack)
            }
        }),
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Collector {
        endpoint: format!("http://{address}/v1/logs").parse().unwrap(),
        seen,
        task,
    }
}
fn config(collector: &Collector) -> Config {
    Config {
        public_origin: ORIGIN.into(),
        collector: collector.endpoint.clone(),
        redis_url: None,
        bind: "127.0.0.1:0".parse().unwrap(),
        admin_bind: None,
        local_capacity: 50_000,
        trusted_proxies: Vec::new(),
        global_per_minute: 10_000,
        ip_per_minute: 120,
        key_per_minute: 60,
        concurrency: 32,
        timeout: Duration::from_secs(10),
    }
}
fn authorization(
    keys: &Keys,
    body: &[u8],
    url: &str,
    method: &str,
    payload: bool,
    timestamp: Option<Timestamp>,
) -> String {
    let mut tags = vec![
        Tag::parse(["u", url]).unwrap(),
        Tag::parse(["method", method]).unwrap(),
        Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
    ];
    if payload {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap());
    }
    let mut builder = EventBuilder::new(Kind::HttpAuth, "").tags(tags);
    if let Some(timestamp) = timestamp {
        builder = builder.custom_created_at(timestamp);
    }
    let event = builder.sign_with_keys(keys).unwrap();
    format!(
        "Nostr {}",
        STANDARD.encode(serde_json::to_vec(&event).unwrap())
    )
}
fn request(body: &[u8], auth: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, auth)
        .header(header::HOST, "internal.proxy.invalid")
        .header("x-forwarded-host", "attacker.invalid")
        .header("x-forwarded-proto", "http")
        .body(Body::from(body.to_vec()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("192.0.2.1:1234".parse::<SocketAddr>().unwrap()));
    request
}

#[tokio::test]
async fn signed_native_shaped_batch_reaches_otlp_without_identity_or_auth_and_cannot_replay_across_apps(
) {
    let collector = collector(StatusCode::OK, json!({})).await;
    let store = Memory::default();
    let app = App::new(config(&collector), store.clone()).unwrap();
    let keys = Keys::generate();
    let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
    let response = public(app).oneshot(request(BODY, &auth)).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    {
        let seen = collector.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].0.contains_key(header::AUTHORIZATION));
        let exported = seen[0].1.to_string();
        assert!(!exported.contains(&keys.public_key().to_hex()));
        assert!(!exported.contains("192.0.2.1"));
        assert!(!exported.contains("internal.proxy"));
        let logs = &seen[0].1["resourceLogs"][0]["scopeLogs"][0]["logRecords"];
        let projected: Value =
            serde_json::from_str(logs[0]["body"]["stringValue"].as_str().unwrap()).unwrap();
        assert_eq!(projected["count"], 1);
    }
    let other_pod = App::new(config(&collector), store).unwrap();
    assert_eq!(
        public(other_pod)
            .oneshot(request(BODY, &auth))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(collector.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn real_http_upload_through_the_local_mode_service_reaches_the_collector_once() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let cfg = config(&collector);
    let store = crate::store::AdmissionStore::configured(&cfg)
        .await
        .unwrap();
    let app = App::new(cfg, store).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = public(app);
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let client = buzz_core::http::client_builder().build().unwrap();
    let keys = Keys::generate();
    let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
    let target = format!("http://{address}{PATH}");
    let first = client
        .post(&target)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, &auth)
        .body(BODY.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    let replay = client
        .post(&target)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, &auth)
        .body(BODY.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    assert_eq!(collector.seen.lock().unwrap().len(), 1);
    task.abort();
}

#[tokio::test]
async fn invalid_url_query_method_body_hash_missing_hash_signature_and_clock_never_export() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let app = App::new(config(&collector), Memory::default()).unwrap();
    let keys = Keys::generate();
    let expected = format!("{ORIGIN}{PATH}");
    let wrong = [
        authorization(
            &keys,
            BODY,
            "https://internal.proxy.invalid/v1/metrics?batch=one",
            "POST",
            true,
            None,
        ),
        authorization(
            &keys,
            BODY,
            &format!("{ORIGIN}/v1/metrics?batch=two"),
            "POST",
            true,
            None,
        ),
        authorization(&keys, BODY, &expected, "PUT", true, None),
        authorization(&keys, b"different bytes", &expected, "POST", true, None),
        authorization(&keys, BODY, &expected, "POST", false, None),
        authorization(
            &keys,
            BODY,
            &expected,
            "POST",
            true,
            Some(Timestamp::from_secs(1)),
        ),
        "Nostr not-base64".into(),
    ];
    for auth in wrong {
        let response = public(app.clone())
            .oneshot(request(BODY, &auth))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let error = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(!String::from_utf8_lossy(&error).contains("proxy.invalid"));
    }
    let auth = authorization(&keys, BODY, &expected, "POST", true, None);
    let mut event: Value = serde_json::from_slice(
        &STANDARD
            .decode(auth.strip_prefix("Nostr ").unwrap())
            .unwrap(),
    )
    .unwrap();
    event["sig"] = "00".repeat(64).into();
    let forged = format!(
        "Nostr {}",
        STANDARD.encode(serde_json::to_vec(&event).unwrap())
    );
    assert_eq!(
        public(app)
            .oneshot(request(BODY, &forged))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(collector.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_raw_or_unknown_fields_size_limits_and_store_failure_without_export() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let store = Memory::default();
    let app = App::new(config(&collector), store.clone()).unwrap();
    let keys = Keys::generate();
    let mut value: Value = serde_json::from_slice(BODY).unwrap();
    value["records"][0]["queryText"] = "private raw query".into();
    let bad = serde_json::to_vec(&value).unwrap();
    let auth = authorization(&keys, &bad, &format!("{ORIGIN}{PATH}"), "POST", true, None);
    assert_eq!(
        public(app.clone())
            .oneshot(request(&bad, &auth))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let large = vec![b' '; MAX_BODY + 1];
    let auth = authorization(
        &keys,
        &large,
        &format!("{ORIGIN}{PATH}"),
        "POST",
        true,
        None,
    );
    assert_eq!(
        public(app.clone())
            .oneshot(request(&large, &auth))
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    store.unavailable.store(true, Ordering::SeqCst);
    let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
    assert_eq!(
        public(app)
            .oneshot(request(BODY, &auth))
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(collector.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ip_and_key_quotas_are_independent_and_collector_failures_are_not_success() {
    let collector = collector(StatusCode::OK, json!({})).await;
    for (ip_limit, key_limit, rotate) in [(1, 10, true), (10, 1, false)] {
        let mut cfg = config(&collector);
        cfg.ip_per_minute = ip_limit;
        cfg.key_per_minute = key_limit;
        let app = App::new(cfg, Memory::default()).unwrap();
        let first = Keys::generate();
        let second = Keys::generate();
        for (index, key) in [&first, if rotate { &second } else { &first }]
            .into_iter()
            .enumerate()
        {
            let auth = authorization(key, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
            let response = public(app.clone())
                .oneshot(request(BODY, &auth))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                if index == 0 {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::TOO_MANY_REQUESTS
                }
            );
        }
    }
    for (status, ack) in [
        (StatusCode::SERVICE_UNAVAILABLE, json!({})),
        (
            StatusCode::OK,
            json!({"partialSuccess":{"rejectedLogRecords":"1","errorMessage":"private backend error"}}),
        ),
    ] {
        let collector = super::tests::collector(status, ack).await;
        let app = App::new(config(&collector), Memory::default()).unwrap();
        let keys = Keys::generate();
        let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
        let response = public(app).oneshot(request(BODY, &auth)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(
            !String::from_utf8_lossy(&to_bytes(response.into_body(), 1024).await.unwrap())
                .contains("private backend error")
        );
    }
}

#[tokio::test]
async fn unset_redis_uses_local_mode_but_an_unresponsive_configured_redis_does_not_fall_back() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let mut cfg = config(&collector);
    assert_eq!(
        crate::store::AdmissionStore::configured(&cfg)
            .await
            .unwrap()
            .mode(),
        "local"
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.redis_url = Some(format!("redis://{}", listener.local_addr().unwrap()));
    assert!(crate::store::AdmissionStore::configured(&cfg)
        .await
        .is_err());
}

#[tokio::test]
async fn an_exhausted_ip_cannot_spend_the_other_clients_global_budget() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let mut cfg = config(&collector);
    cfg.global_per_minute = 3;
    cfg.ip_per_minute = 1;
    let store = crate::store::AdmissionStore::configured(&cfg)
        .await
        .unwrap();
    let app = App::new(cfg, store).unwrap();
    let keys = Keys::generate();
    for (peer, expected) in [
        ("192.0.2.1:1234", StatusCode::ACCEPTED),
        ("192.0.2.1:1234", StatusCode::TOO_MANY_REQUESTS),
        ("192.0.2.1:1234", StatusCode::TOO_MANY_REQUESTS),
        ("192.0.2.1:1234", StatusCode::TOO_MANY_REQUESTS),
        ("192.0.2.2:1234", StatusCode::ACCEPTED),
        ("192.0.2.3:1234", StatusCode::ACCEPTED),
        ("192.0.2.4:1234", StatusCode::TOO_MANY_REQUESTS),
    ] {
        let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
        let mut req = request(BODY, &auth);
        req.extensions_mut()
            .insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        assert_eq!(
            public(app.clone()).oneshot(req).await.unwrap().status(),
            expected,
            "{peer}"
        );
    }
    assert_eq!(collector.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn collector_ack_accepts_empty_or_extended_success_but_not_partial_or_malformed_success() {
    for (status, ack, expected) in [
        (StatusCode::OK, Vec::new(), StatusCode::ACCEPTED),
        (StatusCode::NO_CONTENT, Vec::new(), StatusCode::ACCEPTED),
        (StatusCode::OK, b"  ".to_vec(), StatusCode::ACCEPTED),
        (
            StatusCode::OK,
            br#"{"futureField":true,"partialSuccess":{"rejectedLogRecords":"0","futureDetail":1}}"#
                .to_vec(),
            StatusCode::ACCEPTED,
        ),
        (
            StatusCode::OK,
            br#"{"futureField":true,"partialSuccess":{"rejectedLogRecords":"1","futureDetail":1}}"#
                .to_vec(),
            StatusCode::BAD_GATEWAY,
        ),
        (
            StatusCode::OK,
            b"<html>sign in</html>".to_vec(),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        let collector = collector_bytes(status, ack).await;
        let app = App::new(config(&collector), Memory::default()).unwrap();
        let keys = Keys::generate();
        let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
        assert_eq!(
            public(app)
                .oneshot(request(BODY, &auth))
                .await
                .unwrap()
                .status(),
            expected
        );
        assert_eq!(collector.seen.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn operations_routes_need_an_explicit_shared_port_setting() {
    let collector = collector(StatusCode::OK, json!({})).await;
    for internal in [
        None,
        Some("127.0.0.1:8081".parse().unwrap()),
        Some("127.0.0.1:0".parse().unwrap()),
    ] {
        let mut cfg = config(&collector);
        cfg.admin_bind = internal;
        let shared = internal == Some(cfg.bind);
        let app = App::new(cfg, Memory::default()).unwrap();
        let response = public(app)
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if shared {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            }
        );
    }
}

#[tokio::test]
async fn concurrent_replay_exports_once_and_admin_endpoints_are_not_public() {
    let collector = collector(StatusCode::OK, json!({})).await;
    let app = App::new(config(&collector), Memory::default()).unwrap();
    let keys = Keys::generate();
    let auth = authorization(&keys, BODY, &format!("{ORIGIN}{PATH}"), "POST", true, None);
    let (a, b) = tokio::join!(
        public(app.clone()).oneshot(request(BODY, &auth)),
        public(app.clone()).oneshot(request(BODY, &auth))
    );
    let a = a.unwrap().status();
    let b = b.unwrap().status();
    assert!(
        (a == StatusCode::ACCEPTED && b == StatusCode::CONFLICT)
            || (b == StatusCode::ACCEPTED && a == StatusCode::CONFLICT)
    );
    for path in ["/healthz", "/metrics"] {
        assert_eq!(
            public(app.clone())
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let response = admin(app)
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains("metrics_ingest_requests"));
    assert!(text.ends_with("# EOF\n"));
    assert!(!text.contains(&keys.public_key().to_hex()));
}
