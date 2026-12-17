//! Unit tests and payload benchmarks for selective JSON HTTP gzip compression.

use std::io::Read;
use std::time::Instant;

use axum::{
    body::{to_bytes, Body},
    http::{header, Request, Response, StatusCode},
    routing::get,
    Json, Router,
};
use flate2::read::GzDecoder;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use tower::ServiceExt;
use tower_http::compression::Predicate;

use super::{is_compressible_json_content_type, json_compression_layer, JsonCompressionPredicate};

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).expect("valid gzip payload");
    out
}

#[test]
fn predicate_accepts_large_json_and_rejects_ws_sse_media_and_small_bodies() {
    let predicate = JsonCompressionPredicate;
    let large_body = "a".repeat(1024);
    let small_body = r#"{"ok":true}"#;

    for ct in [
        "application/json",
        "application/json; charset=utf-8",
        "application/nostr+json",
        "application/problem+json",
    ] {
        assert!(is_compressible_json_content_type(ct), "{ct}");
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from(large_body.clone()))
            .unwrap();
        assert!(
            predicate.should_compress(&resp),
            "expected compression for {ct}"
        );
    }

    // Small JSON stays uncompressed to avoid gzip overhead.
    let small_resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(small_body))
        .unwrap();
    assert!(!predicate.should_compress(&small_resp));

    // WebSocket upgrade (101 Switching Protocols / Upgrade header) must never be compressed.
    let ws_resp = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "websocket")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(large_body.clone()))
        .unwrap();
    assert!(!predicate.should_compress(&ws_resp));

    let upgrade_resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::UPGRADE, "websocket")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(large_body.clone()))
        .unwrap();
    assert!(!predicate.should_compress(&upgrade_resp));

    // SSE, binary media, HTML, and git smart HTTP content types must never be compressed.
    for ct in [
        "text/event-stream",
        "image/png",
        "video/mp4",
        "application/octet-stream",
        "application/x-git-upload-pack-result",
        "text/html; charset=utf-8",
    ] {
        assert!(!is_compressible_json_content_type(ct), "{ct}");
        let resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from(large_body.clone()))
            .unwrap();
        assert!(
            !predicate.should_compress(&resp),
            "expected no compression for {ct}"
        );
    }
}

#[tokio::test]
async fn compression_layer_compresses_json_only_when_accept_encoding_gzip() {
    let payload = serde_json::json!({
        "events": (0..32).map(|i| serde_json::json!({
            "id": format!("{i:064x}"),
            "content": "repeated json payload content for gzip compression verification",
        })).collect::<Vec<_>>()
    });
    let expected = serde_json::to_vec(&payload).unwrap();

    let app = Router::new()
        .route(
            "/json",
            get({
                let payload = payload.clone();
                move || async move { Json(payload) }
            }),
        )
        .route(
            "/sse",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        "data: ".to_string() + &"x".repeat(1024) + "\n\n",
                    ))
                    .unwrap()
            }),
        )
        .route(
            "/blob",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(Body::from(vec![0x42u8; 2048]))
                    .unwrap()
            }),
        )
        .layer(json_compression_layer());

    // With Accept-Encoding: gzip -> compressed JSON response.
    let gzip_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/json")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gzip_res.status(), StatusCode::OK);
    assert_eq!(
        gzip_res.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert!(gzip_res.headers().get_all(header::VARY).iter().any(|v| v
        .to_str()
        .unwrap_or("")
        .eq_ignore_ascii_case("accept-encoding")));
    let compressed = to_bytes(gzip_res.into_body(), 1024 * 1024).await.unwrap();
    assert!(
        compressed.len() < expected.len(),
        "expected gzip ({}) < raw ({})",
        compressed.len(),
        expected.len()
    );
    assert_eq!(gunzip(&compressed), expected);

    // Without Accept-Encoding -> raw uncompressed JSON response.
    let plain_res = app
        .clone()
        .oneshot(Request::builder().uri("/json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(plain_res.status(), StatusCode::OK);
    assert!(plain_res.headers().get(header::CONTENT_ENCODING).is_none());
    let plain_bytes = to_bytes(plain_res.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(plain_bytes.as_ref(), expected.as_slice());

    // SSE stream with Accept-Encoding: gzip -> untouched.
    let sse_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sse")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(sse_res.headers().get(header::CONTENT_ENCODING).is_none());

    // Binary blob with Accept-Encoding: gzip -> untouched.
    let blob_res = app
        .oneshot(
            Request::builder()
                .uri("/blob")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(blob_res.headers().get(header::CONTENT_ENCODING).is_none());
}

#[tokio::test]
#[ignore = "benchmark: run in --release with -- --ignored --nocapture"]
async fn bench_http_gzip_snapshot_payload_before_vs_after() {
    const COUNT: usize = 4096;
    const ITERS: usize = 5;

    let keys = Keys::generate();
    let other = Keys::generate();
    let events: Vec<serde_json::Value> = (0..COUNT)
        .map(|i| {
            let ev = EventBuilder::new(
                Kind::Custom(30078),
                format!(
                    r#"{{"channel":"00000000-0000-4000-8000-{i:012}","last_read_ts":{},"unread_count":0,"mention_count":0,"muted":false,"preview":"recent discussion update in channel #{i}"}}"#,
                    1_789_090_000 + i
                ),
            )
            .tags([
                Tag::identifier(format!("read-state:00000000-0000-4000-8000-{i:012}")),
                Tag::hashtag("read-state"),
                Tag::public_key(other.public_key()),
            ])
            .custom_created_at(Timestamp::from(1_789_090_000 + i as u64))
            .sign_with_keys(&keys)
            .unwrap();
            serde_json::to_value(&ev).unwrap()
        })
        .collect();
    let envelope = serde_json::json!({
        "read_state_snapshot": 1,
        "complete": true,
        "community_id": uuid::Uuid::new_v4().to_string(),
        "pubkey": keys.public_key().to_hex(),
        "snapshot_id": "a".repeat(64),
        "events": events,
    });
    let raw_bytes = axum::body::Bytes::from(serde_json::to_vec(&envelope).unwrap());

    let app = Router::new()
        .route(
            "/snapshot",
            get({
                let raw_bytes = raw_bytes.clone();
                move || async move {
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(raw_bytes))
                        .unwrap()
                }
            }),
        )
        .layer(json_compression_layer());

    // BEFORE (no Accept-Encoding / uncompressed)
    let start_raw = Instant::now();
    let mut raw_len = 0usize;
    for _ in 0..ITERS {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(res.into_body(), 16 * 1024 * 1024).await.unwrap();
        raw_len = body.len();
    }
    let raw_ms = start_raw.elapsed().as_secs_f64() * 1000.0 / ITERS as f64;

    // AFTER (Accept-Encoding: gzip)
    let start_gz = Instant::now();
    let mut gz_len = 0usize;
    let mut last_gz = Vec::new();
    for _ in 0..ITERS {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/snapshot")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let body = to_bytes(res.into_body(), 16 * 1024 * 1024).await.unwrap();
        gz_len = body.len();
        last_gz = body.to_vec();
    }
    let gz_ms = start_gz.elapsed().as_secs_f64() * 1000.0 / ITERS as f64;

    assert_eq!(gunzip(&last_gz).len(), raw_len);
    let ratio = raw_len as f64 / gz_len as f64;
    let reduction_pct = (1.0 - (gz_len as f64 / raw_len as f64)) * 100.0;
    println!(
        "HTTP JSON snapshot ({COUNT} events, avg of {ITERS} runs): BEFORE={raw_len} bytes ({:.2} MiB, {raw_ms:.2} ms) | AFTER(gzip)={gz_len} bytes ({:.2} MiB, {gz_ms:.2} ms) | ratio={ratio:.2}x ({reduction_pct:.1}% reduction)",
        raw_len as f64 / (1024.0 * 1024.0),
        gz_len as f64 / (1024.0 * 1024.0),
    );
}
