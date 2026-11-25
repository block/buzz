//! Real HTTP admission with PostgreSQL/Redis; only RoomService is external.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use base64::Engine;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

fn proof(keys: &Keys, host: &str, path: &str, body: &[u8]) -> String {
    let tags = vec![
        Tag::parse(["u", &format!("https://{host}{path}")]).unwrap(),
        Tag::parse(["method", "POST"]).unwrap(),
        Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap(),
        Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
    ];
    let event = EventBuilder::new(Kind::Custom(27235), "")
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap();
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
    )
}

async fn request(
    state: Arc<crate::state::AppState>,
    host: &str,
    path: &str,
    proof: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    let response = crate::router::build_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("host", host)
                .header("authorization", proof)
                .body(Body::from(body.to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(
        response.headers().get("cache-control").unwrap(),
        "private, no-store"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn http_join_checks_body_replay_and_current_write_role() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = true;
    state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        state.redis_pool.clone(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/twirp/livekit.RoomService/RemoveParticipant",
                post(|| async { Vec::<u8>::new() }),
            ),
        )
        .await
        .unwrap();
    });
    state.livekit = Some(Arc::new(
        super::Control::connect(super::LiveKitConfig {
            url: format!("ws://{address}"),
            api_url: format!("http://{address}"),
            prefix: "buzz-http-test".into(),
            api_key: "test".into(),
            api_secret: "test-secret".into(),
            lease: Duration::from_secs(20),
            sweep_tick: Duration::from_secs(5),
        })
        .await
        .unwrap(),
    ));
    let state = Arc::new(state);
    let host = format!("lk-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let creator = Keys::generate();
    let _ = state
        .db
        .add_relay_member(
            community,
            &actor.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .unwrap();
    let channel = state
        .db
        .create_channel(
            community,
            "huddle",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            community,
            channel,
            &actor.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let path = format!("/huddle/{channel}");
    let body = br#"{"op":"join"}"#;
    let wrong = proof(&actor, &host, &path, b"{}");
    assert_eq!(
        request(state.clone(), &host, &path, &wrong, body).await.0,
        StatusCode::UNAUTHORIZED
    );
    let signed = proof(&actor, &host, &path, body);
    let (status, response) = request(state.clone(), &host, &path, &signed, body).await;
    assert_eq!(status, StatusCode::OK, "{:?}", response.get("error"));
    let grant = &response["grant"];
    assert_eq!(
        grant["room"],
        format!("buzz-http-test:{}:{channel}", community.as_uuid())
    );
    assert!(grant["identity"]
        .as_str()
        .unwrap()
        .starts_with(&actor.public_key().to_hex()));
    let claims = jsonwebtoken::decode::<Value>(
        grant["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    assert_eq!(claims["video"]["canSubscribe"], true);
    assert_eq!(claims["video"]["canPublishData"], false);
    assert_eq!(
        request(state.clone(), &host, &path, &signed, body).await.0,
        StatusCode::UNAUTHORIZED
    );
    // Pause after precheck, downgrade the role, then resume the locked check.
    let (arrived, release) = crate::nip_fi_test_hooks::audio_membership_lock_hook::arm(community);
    let signed = proof(&actor, &host, &path, body);
    let joining_state = state.clone();
    let joining_host = host.clone();
    let joining_path = path.clone();
    let joining = tokio::spawn(async move {
        request(joining_state, &joining_host, &joining_path, &signed, body).await
    });
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .unwrap()
        .unwrap();
    state
        .db
        .add_member(
            community,
            channel,
            &actor.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Guest,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    release.notify_one();
    let (status, response) = tokio::time::timeout(Duration::from_secs(10), joining)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::FORBIDDEN, "{:?}", response.get("error"));
    assert_eq!(response["error"]["code"], json!("denied"));
    server.abort();
    let _ = server.await;
}
