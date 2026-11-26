//! The real HTTP boundary verifies body-bound signatures before triggering work.
use super::test_support::Mock;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use base64::Engine;
use buzz_conformance::livekit::{check_log, HuddleAction};
use livekit_protocol::ParticipantInfo;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower::ServiceExt;

pub(super) fn sign(body: &str, secret: &str) -> String {
    livekit_api::access_token::AccessToken::with_api_key("test", secret)
        .with_sha256(&base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body)))
        .to_jwt()
        .unwrap()
}
pub(super) async fn post(
    state: Arc<crate::state::AppState>,
    host: &str,
    body: &str,
    token: &str,
) -> StatusCode {
    let control = state.livekit.as_ref().unwrap().clone();
    let before = control.trace_steps.lock().unwrap().len();
    let status = crate::router::build_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/livekit/webhook")
                .header("host", host)
                .header("authorization", token)
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
        .status();
    let steps = control.trace_steps.lock().unwrap();
    let observed: Vec<_> = steps[before..]
        .iter()
        .filter_map(|step| match &step.action {
            HuddleAction::Webhook {
                event,
                identity,
                room,
            } => Some((event.clone(), identity.clone(), room.clone())),
            _ => None,
        })
        .collect();
    if status == StatusCode::UNAUTHORIZED {
        assert!(observed.is_empty(), "unverified webhook must not be traced");
    } else {
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            observed,
            vec![(
                payload["event"].as_str().unwrap().to_owned(),
                payload["participant"]["identity"]
                    .as_str()
                    .map(str::to_owned),
                payload["room"]["name"].as_str().map(str::to_owned)
            )]
        );
    }
    assert!(
        !steps[before..].iter().any(|step| matches!(
            step.action,
            HuddleAction::Mint { .. } | HuddleAction::Renew { .. } | HuddleAction::Update { .. }
        )),
        "webhooks cannot mint or renew"
    );
    check_log("buzz-http-test", &steps).unwrap();
    status
}

pub(super) async fn router_webhook(
    state: Arc<crate::state::AppState>,
    mock: &Mock,
    host: &str,
    room: &str,
    mains: &[ParticipantInfo],
) {
    for payload in [
        json!({"event":"room_finished"}),
        json!({"event":"room_finished","room":{"name":"foreign:room"}}),
        json!({"event":"participant_left","room":{"name":"buzz-http-test:malformed"},"participant":{"identity":"pre-log-seat"}}),
    ] {
        let body = payload.to_string();
        assert_eq!(
            post(state.clone(), host, &body, &sign(&body, "test-secret")).await,
            StatusCode::NO_CONTENT
        );
    }
    let mut live = mains.to_vec();
    live[1].sid = "PA_current".into();
    let mut second_owner = live[0].clone();
    second_owner.identity = format!(
        "{}:{:032x}",
        live[0].identity.split(':').next().unwrap(),
        333
    );
    live.push(second_owner.clone());
    mock.rooms.lock().unwrap().insert(room.into(), live.clone());
    super::lifecycle_tests::journey(state.clone(), mock, host, room, &live).await;
    let event = json!({"event":"participant_joined","room":{"name":room},"participant":{"identity":live[1].identity,"sid":"PA_current","attributes":{"buzz.owner":"untrusted"}}});
    let body = event.to_string();
    let token = sign(&body, "test-secret");
    assert_eq!(
        post(state.clone(), host, &body, &sign(&body, "wrong")).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(state.clone(), host, &format!("{body} "), &token).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(mock.data.lock().unwrap().is_empty());
    assert_eq!(
        post(state.clone(), host, &body, &token).await,
        StatusCode::NO_CONTENT
    );
    let sent = std::mem::take(&mut *mock.data.lock().unwrap());
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].room, room);
    assert!(sent[0].data.is_empty());
    assert_eq!(sent[0].topic.as_deref(), Some("buzz.huddle.side-room"));
    assert_eq!(
        sent[0].kind,
        livekit_protocol::data_packet::Kind::Reliable as i32
    );
    let mut actual = sent[0].destination_identities.clone();
    actual.sort();
    let mut expected = vec![live[0].identity.clone(), second_owner.identity];
    expected.sort();
    assert_eq!(
        actual, expected,
        "hints must reach only owner's valid main identities"
    );
    // A duplicate can repeat a harmless hint but must never mint or renew.
    assert_eq!(
        post(state.clone(), host, &body, &token).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(mock.data.lock().unwrap().len(), 1);
    mock.data.lock().unwrap().clear();
    assert!(mock.updates.lock().unwrap().is_empty());
    for (name, sid) in [(room, "PA_stale"), ("foreign:room", "PA_current")] {
        let mut stale = event.clone();
        stale["room"]["name"] = json!(name);
        stale["participant"]["sid"] = json!(sid);
        let stale = stale.to_string();
        assert_eq!(
            post(state.clone(), host, &stale, &sign(&stale, "test-secret")).await,
            StatusCode::NO_CONTENT
        );
        assert!(mock.data.lock().unwrap().is_empty());
    }
    // LiveKit interprets empty recipients as broadcast: never send that call.
    mock.rooms
        .lock()
        .unwrap()
        .insert(room.into(), vec![live[1].clone()]);
    assert_eq!(
        post(state.clone(), host, &body, &token).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        mock.data.lock().unwrap().is_empty(),
        "owner absent must not broadcast"
    );
    live[1]
        .attributes
        .insert("buzz.deadline".into(), "1".into());
    mock.rooms.lock().unwrap().insert(room.into(), live);
    assert_eq!(
        post(state.clone(), host, &body, &token).await,
        StatusCode::NO_CONTENT
    );
    assert!(
        mock.data.lock().unwrap().is_empty(),
        "webhook cannot authorize expired participant"
    );
    mock.rooms
        .lock()
        .unwrap()
        .insert(room.into(), mains.to_vec());
}
