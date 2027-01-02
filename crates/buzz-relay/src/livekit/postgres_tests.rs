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

pub(super) fn proof(keys: &Keys, host: &str, path: &str, body: &[u8]) -> String {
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
    request_with_tag(state, host, path, proof, body, None).await
}

pub(super) async fn request_with_tag(
    state: Arc<crate::state::AppState>,
    host: &str,
    path: &str,
    proof: &str,
    body: &[u8],
    tag: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", host)
        .header("authorization", proof);
    if let Some(tag) = tag {
        builder = builder.header("x-auth-tag", tag);
    }
    let response = crate::router::build_router(state)
        .oneshot(builder.body(Body::from(body.to_vec())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    if path.starts_with("/huddle/") {
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "private, no-store"
        );
    }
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
    Arc::make_mut(&mut state.config).allow_nip_oa_auth = true;
    state.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(
        state.redis_pool.clone(),
    ));
    let mock = super::test_support::Mock::start().await;
    let rooms = &mock.rooms;
    let removed = &mock.removed;
    state.livekit = Arc::new(mock.control.clone().into());
    let state = Arc::new(state);
    let host = format!("lk-{}.local", uuid::Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let actor = Keys::generate();
    let creator = Keys::generate();
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(community),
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
            buzz_db::Scope::Home(community),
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
            buzz_db::Scope::Channel(community, channel),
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
    let emitted = mock.control.trace_steps.lock().unwrap().clone();
    assert_eq!(
        emitted.len(),
        1,
        "successful HTTP join must emit exactly one mint"
    );
    let buzz_conformance::livekit::HuddleAction::Mint {
        request: request_id,
        ..
    } = &emitted[0].action
    else {
        panic!("expected mint")
    };
    let event: nostr::Event = serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(signed.strip_prefix("Nostr ").unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(request_id, &event.id.to_hex());
    buzz_conformance::livekit::check_log("buzz-http-test", &emitted).unwrap();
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
            can_publish_sources: vec![TrackSource::Microphone as i32],
            ..Default::default()
        }),
        ..Default::default()
    };
    removed.lock().unwrap().clear(); // discard startup probe
    rooms
        .lock()
        .unwrap()
        .insert(room.clone(), vec![participant.clone()]);
    let control = state.livekit.get().unwrap();
    control.sweep(&state).await.unwrap();
    assert!(
        removed.lock().unwrap().is_empty(),
        "valid seat must survive"
    );
    // The timeout policy must apply to both new credentials and an admission
    // that was already publishing. Expire it in the database without sleeping.
    let actor_key = actor.public_key();
    let creator_key = creator.public_key();
    let set_timeout = |until| {
        state.db.timeout_community_member(
            buzz_db::Scope::Home(community),
            actor_key.as_bytes(),
            creator_key.as_bytes(),
            until,
            None,
        )
    };
    let other_host = format!("lk-{}.local", uuid::Uuid::new_v4());
    let other = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &other_host)
        .await
        .unwrap()
        .id;
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(other),
            &actor_key.to_hex(),
            "member",
            None,
            &creator,
        )
        .await
        .unwrap();
    state
        .db
        .create_channel_with_id(
            buzz_db::Scope::Channel(other, channel),
            "same huddle id",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            creator_key.as_bytes(),
            None,
        )
        .await
        .unwrap();
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(other, channel),
            actor_key.as_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(creator_key.as_bytes()),
        )
        .await
        .unwrap();
    let other_room = format!("buzz-http-test:{}:{channel}", other.as_uuid());
    rooms
        .lock()
        .unwrap()
        .insert(other_room.clone(), vec![participant.clone()]);
    set_timeout(chrono::Utc::now() + chrono::Duration::minutes(5))
        .await
        .unwrap();
    let (status, timed_out) = request(
        state.clone(),
        &host,
        &path,
        &proof(&actor, &host, &path, body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let timed_out_claims = jsonwebtoken::decode::<Value>(
        timed_out["grant"]["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    assert_eq!(timed_out_claims["video"]["canPublish"], false);
    assert_eq!(timed_out_claims["video"]["canSubscribe"], true);

    let permission = || rooms.lock().unwrap()[&room][0].permission.clone().unwrap();
    let renew = serde_json::to_vec(&json!({
        "op": "renew",
        "admission": grant["admission"],
    }))
    .unwrap();
    assert_eq!(
        request(
            state.clone(),
            &host,
            &path,
            &proof(&actor, &host, &path, &renew),
            &renew,
        )
        .await
        .0,
        StatusCode::OK,
    );
    assert!(
        !permission().can_publish,
        "renew demotes an existing publisher"
    );
    // Exercise the independent sweep entry point on the original permission.
    rooms
        .lock()
        .unwrap()
        .insert(room.clone(), vec![participant.clone()]);
    control.sweep(&state).await.unwrap();
    assert!(
        !permission().can_publish,
        "sweep demotes an existing publisher"
    );
    assert!(permission().can_subscribe);
    assert!(removed.lock().unwrap().is_empty(), "timeout must not kick");
    let other_seats = rooms.lock().unwrap().remove(&other_room).unwrap();
    assert_eq!(other_seats[0].identity, participant.identity);
    assert!(other_seats[0].permission.as_ref().unwrap().can_publish);

    set_timeout(chrono::Utc::now() - chrono::Duration::seconds(1))
        .await
        .unwrap();
    control.sweep(&state).await.unwrap();
    assert!(permission().can_publish, "publishing restored on expiry");
    assert!(permission().can_subscribe);
    assert!(removed.lock().unwrap().is_empty());

    // A delayed restoration can apply after another pass observed a new
    // timeout. The following pass must bring live permissions back in sync.
    set_timeout(chrono::Utc::now() + chrono::Duration::minutes(5))
        .await
        .unwrap();
    control.sweep(&state).await.unwrap();
    assert!(!permission().can_publish);
    set_timeout(chrono::Utc::now() - chrono::Duration::seconds(1))
        .await
        .unwrap();
    let (arrived, at_update) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    *mock.pause_next_update.lock().unwrap() = Some((arrived, released));
    let delayed = {
        let state = state.clone();
        let control = control.clone();
        tokio::spawn(async move { control.sweep(&state).await.unwrap() })
    };
    tokio::time::timeout(Duration::from_secs(4), at_update)
        .await
        .expect("restore did not reach RoomService")
        .unwrap();
    set_timeout(chrono::Utc::now() + chrono::Duration::minutes(5))
        .await
        .unwrap();
    control.sweep(&state).await.unwrap();
    assert!(
        !permission().can_publish,
        "newer pass observes the seat still muted"
    );
    release.send(()).unwrap();
    delayed.await.unwrap();
    assert!(
        permission().can_publish,
        "older restore applied after the newer pass"
    );

    let target = (room.clone(), participant.identity.clone());
    mock.fail_updates.lock().unwrap().insert(target.clone());
    assert!(control.sweep(&state).await.is_err());
    assert!(
        permission().can_publish,
        "failed correction leaves the stale permission"
    );
    mock.fail_updates.lock().unwrap().remove(&target);
    control.sweep(&state).await.unwrap();
    assert!(
        !permission().can_publish,
        "a later successful pass corrects the stale restore"
    );
    assert!(permission().can_subscribe);
    assert!(removed.lock().unwrap().is_empty());
    set_timeout(chrono::Utc::now() - chrono::Duration::seconds(1))
        .await
        .unwrap();
    control.sweep(&state).await.unwrap();
    mock.updates.lock().unwrap().clear();

    // Side requests retain the exact owner admission and use the shorter agent
    // deadline. Two device admissions yield two separately room-bound grants.
    let agent = Keys::generate();
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community),
            &actor.public_key().to_bytes(),
        )
        .await
        .unwrap();
    state
        .db
        .ensure_user(
            buzz_db::Scope::Home(community),
            &agent.public_key().to_bytes(),
        )
        .await
        .unwrap();
    assert!(state
        .db
        .set_agent_owner(
            buzz_db::Scope::Home(community),
            &agent.public_key().to_bytes(),
            &actor.public_key().to_bytes()
        )
        .await
        .unwrap());
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, channel),
            &agent.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Member,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let short_deadline = (chrono::Utc::now().timestamp() + 10) as u64;
    let mut mains = vec![participant.clone()];
    for admission in [7, 8] {
        let party = buzz_huddle_gate::Party {
            key: buzz_huddle_gate::Key::from_bytes(agent.public_key().to_bytes()),
            admission,
            community: community.as_uuid().as_u128(),
            owner: Some(buzz_huddle_gate::Key::from_bytes(
                actor.public_key().to_bytes(),
            )),
            authorized: true,
            timed_out: false,
        };
        let grant = control
            .mint(
                &[admission as u8; 32],
                &party,
                &buzz_huddle_gate::Room::Main {
                    community: party.community,
                    huddle: channel.as_u128(),
                },
                short_deadline,
                std::collections::HashMap::from([("buzz.parent".into(), channel.to_string())]),
            )
            .unwrap();
        let claims = jsonwebtoken::decode::<Value>(
            &grant.token,
            &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
            &jsonwebtoken::Validation::default(),
        )
        .unwrap()
        .claims;
        mains.push(ParticipantInfo {
            identity: grant.identity,
            attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
            permission: Some(ParticipantPermission {
                can_publish: true,
                can_subscribe: false,
                can_publish_sources: vec![TrackSource::Microphone as i32],
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    rooms.lock().unwrap().insert(room.clone(), mains.clone());
    let side_body =
        serde_json::to_vec(&json!({"op":"side_rooms", "admission":grant["admission"]})).unwrap();
    let signed = proof(&actor, &host, &path, &side_body);
    let (status, side_response) = request(state.clone(), &host, &path, &signed, &side_body).await;
    assert_eq!(status, StatusCode::OK, "{:?}", side_response.get("error"));
    let side_grants = side_response["grants"].as_array().unwrap();
    assert_eq!(side_grants.len(), 2);
    assert_ne!(side_grants[0]["room"], side_grants[1]["room"]);
    for side in side_grants {
        assert_eq!(side["identity"], participant.identity);
        assert_eq!(side["deadline"], short_deadline);
        let claims = jsonwebtoken::decode::<Value>(
            side["token"].as_str().unwrap(),
            &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
            &jsonwebtoken::Validation::default(),
        )
        .unwrap()
        .claims;
        assert_eq!(claims["video"]["canPublishSources"], json!(["microphone"]));
        assert_eq!(claims["video"]["canSubscribe"], false);
    }
    let agent_body =
        serde_json::to_vec(&json!({"op":"side_rooms", "admission":format!("{:032x}",7)})).unwrap();
    let tag = buzz_sdk::nip_oa::compute_auth_tag(&actor, &agent.public_key(), "").unwrap();
    let signed = proof(&agent, &host, &path, &agent_body);
    let (status, response) = request_with_tag(
        state.clone(),
        &host,
        &path,
        &signed,
        &agent_body,
        Some(&tag),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?}", response.get("error"));
    let agent_grants = response["grants"].as_array().unwrap();
    assert_eq!(
        agent_grants.len(),
        1,
        "agent must not join its other admission's side"
    );
    assert_eq!(agent_grants[0]["identity"], mains[1].identity);
    let claims = jsonwebtoken::decode::<Value>(
        agent_grants[0]["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    assert_eq!(claims["video"]["canPublish"], false);
    assert_eq!(claims["video"]["canSubscribe"], true);
    set_timeout(chrono::Utc::now() + chrono::Duration::minutes(5))
        .await
        .unwrap();
    let signed = proof(&agent, &host, &path, body);
    let (status, muted_agent) =
        request_with_tag(state.clone(), &host, &path, &signed, body, Some(&tag)).await;
    assert_eq!(status, StatusCode::OK);
    let muted_agent_claims = jsonwebtoken::decode::<Value>(
        muted_agent["grant"]["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    assert_eq!(muted_agent_claims["video"]["canPublish"], false);
    assert_eq!(muted_agent_claims["video"]["canSubscribe"], false);

    control.sweep(&state).await.unwrap();
    for seat in &rooms.lock().unwrap()[&room][1..] {
        let permission = seat.permission.as_ref().unwrap();
        assert!(
            !permission.can_publish,
            "delegated owner timeout demotes agent"
        );
        assert!(!permission.can_subscribe, "main remains deaf to the agent");
    }
    set_timeout(chrono::Utc::now() - chrono::Duration::seconds(1))
        .await
        .unwrap();
    control.sweep(&state).await.unwrap();
    assert_eq!(rooms.lock().unwrap()[&room], mains);
    assert!(removed.lock().unwrap().is_empty());
    mock.updates.lock().unwrap().clear();

    super::webhook_tests::router_webhook(state.clone(), &mock, &host, &room, &mains).await;
    super::renewal_postgres_tests::router_renewal(
        state.clone(),
        &mock,
        (&host, &path),
        (&actor, &agent),
        &mains,
        side_grants,
        grant["admission"].as_str().unwrap(),
    )
    .await;
    // Current DB authority still wins over the protected future deadline.
    state
        .db
        .add_member(
            buzz_db::Scope::Channel(community, channel),
            &agent.public_key().to_bytes(),
            buzz_db::channel::MemberRole::Guest,
            Some(&creator.public_key().to_bytes()),
        )
        .await
        .unwrap();
    let signed = proof(&actor, &host, &path, &side_body);
    let (status, response) = request(state.clone(), &host, &path, &signed, &side_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["grants"].as_array().unwrap().len(), 0);
    // Another admission of the same owner key cannot satisfy the request.
    mains[0].identity = format!("{}:{:032x}", actor.public_key().to_hex(), 999);
    rooms.lock().unwrap().insert(room.clone(), mains);
    let signed = proof(&actor, &host, &path, &side_body);
    assert_eq!(
        request(state.clone(), &host, &path, &signed, &side_body)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    rooms
        .lock()
        .unwrap()
        .insert(room.clone(), vec![participant.clone()]);
    let signed = proof(&actor, &host, &path, &side_body);
    let (status, empty) = request(state.clone(), &host, &path, &signed, &side_body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty, json!({"grants":[]}));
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
    let (arrived, release) = crate::nip_fi_test_hooks::huddle_membership_lock_hook::arm(community);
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
            buzz_db::Scope::Channel(community, channel),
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
