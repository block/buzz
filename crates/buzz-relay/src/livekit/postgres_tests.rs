//! Real HTTP admission with PostgreSQL/Redis; only RoomService is external.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use base64::Engine;
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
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
    let mock = super::test_support::Mock::start().await;
    let rooms = &mock.rooms;
    let removed = &mock.removed;
    state.livekit = Some(mock.control.clone());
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
    let room = grant["room"].as_str().unwrap().to_owned();
    let participant = ParticipantInfo {
        identity: grant["identity"].as_str().unwrap().to_owned(),
        attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
        permission: Some(ParticipantPermission {
            can_publish: true,
            can_subscribe: true,
            can_publish_sources: vec![
                TrackSource::Microphone as i32,
                TrackSource::Camera as i32,
                TrackSource::ScreenShare as i32,
            ],
            ..Default::default()
        }),
        ..Default::default()
    };
    removed.lock().unwrap().clear(); // discard startup probe
    rooms
        .lock()
        .unwrap()
        .insert(room.clone(), vec![participant.clone()]);
    let control = state.livekit.as_ref().unwrap();
    control.sweep(&state).await.unwrap();
    assert!(
        removed.lock().unwrap().is_empty(),
        "valid seat must survive"
    );
    // Wider permissions invalidate a seat even when its DB authority remains.
    let mut widened = participant.clone();
    widened.permission.as_mut().unwrap().can_publish_data = true;
    rooms.lock().unwrap().insert(room.clone(), vec![widened]);
    control.sweep(&state).await.unwrap();
    assert_eq!(
        removed.lock().unwrap().pop(),
        Some((room.clone(), participant.identity.clone()))
    );
    let mut expired = participant.clone();
    expired
        .attributes
        .insert("buzz.deadline".into(), "1".into());
    rooms.lock().unwrap().insert(room.clone(), vec![expired]);
    control.sweep(&state).await.unwrap();
    assert_eq!(
        removed.lock().unwrap().pop(),
        Some((room.clone(), participant.identity.clone()))
    );
    rooms
        .lock()
        .unwrap()
        .insert(room.clone(), vec![participant.clone()]);
    rooms
        .lock()
        .unwrap()
        .insert("buzz-http-test:malformed".into(), vec![participant.clone()]);
    rooms
        .lock()
        .unwrap()
        .insert("foreign:malformed".into(), vec![participant.clone()]);
    control.sweep(&state).await.unwrap();
    assert_eq!(
        *removed.lock().unwrap(),
        vec![(
            "buzz-http-test:malformed".into(),
            participant.identity.clone()
        )]
    );
    removed.lock().unwrap().clear();
    rooms.lock().unwrap().remove("buzz-http-test:malformed");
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
    // A still-future protected lease cannot override the role removal.
    control.sweep(&state).await.unwrap();
    assert_eq!(
        *removed.lock().unwrap(),
        vec![(room.clone(), participant.identity.clone())]
    );
    removed.lock().unwrap().clear();
    // Leave remains possible after a huddle role downgrade. Its target comes
    // from the authenticated actor, never a submitted public key or room name.
    let side = buzz_huddle_gate::room_name(
        "buzz-http-test",
        buzz_huddle_gate::Name::Side {
            community: community.as_uuid().as_u128(),
            huddle: channel.as_u128(),
            agent: buzz_huddle_gate::Key::from_bytes(creator.public_key().to_bytes()),
            admission: 7,
        },
    );
    let foreign = buzz_huddle_gate::room_name(
        "buzz-http-test",
        buzz_huddle_gate::Name::Side {
            community: uuid::Uuid::new_v4().as_u128(),
            huddle: channel.as_u128(),
            agent: buzz_huddle_gate::Key::from_bytes(creator.public_key().to_bytes()),
            admission: 7,
        },
    );
    rooms
        .lock()
        .unwrap()
        .insert(side.clone(), vec![participant.clone()]);
    rooms
        .lock()
        .unwrap()
        .insert(foreign, vec![participant.clone()]);
    let leave_body =
        serde_json::to_vec(&json!({"op":"leave", "admission":grant["admission"]})).unwrap();
    let signed = proof(&actor, &host, &path, &leave_body);
    let (status, response) = request(state.clone(), &host, &path, &signed, &leave_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response, json!({}));
    let mut actual = std::mem::take(&mut *removed.lock().unwrap());
    actual.sort();
    let mut expected = vec![
        (room, participant.identity.clone()),
        (side, participant.identity),
    ];
    expected.sort();
    assert_eq!(
        actual, expected,
        "leave must remove exact own seats only in this huddle/community"
    );

    mock.server.abort();
    let _ = mock.server.await;
}
