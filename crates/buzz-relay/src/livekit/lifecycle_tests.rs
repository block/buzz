//! Lifecycle retries and stale notifications through signed HTTP webhooks.
use super::{
    test_support::Mock,
    webhook_tests::{post, sign},
};
use crate::state::AppState;
use axum::http::StatusCode;
use buzz_huddle_gate::{parse_room, Name, Parsed};
use livekit_protocol::{ParticipantInfo, WebhookEvent};
use std::sync::Arc;

async fn deliver(state: Arc<AppState>, host: &str, event: &WebhookEvent) {
    let body = serde_json::to_string(event).unwrap();
    assert_eq!(
        post(state, host, &body, &sign(&body, "test-secret")).await,
        StatusCode::NO_CONTENT
    );
}
async fn rows(
    state: &AppState,
    community: buzz_core::CommunityId,
    sid: &str,
) -> Vec<buzz_core::StoredEvent> {
    state
        .db
        .query_events(
            buzz_db::Scope::Community(community),
            &buzz_db::EventQuery {
                kinds: Some(vec![48101, 48102, 48103]),
                custom_tag: Some(("livekit_room".into(), sid.into())),
                ..buzz_db::EventQuery::for_community(community)
            },
        )
        .await
        .unwrap()
}
pub(super) async fn journey(
    state: Arc<AppState>,
    mock: &Mock,
    host: &str,
    room: &str,
    live: &[ParticipantInfo],
) {
    let Parsed::Ours(Name::Main { community, .. }) = parse_room("buzz-http-test", room) else {
        panic!()
    };
    let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::from_u128(community));
    let sid = format!("RM_{room}");
    let mut event = WebhookEvent {
        event: "participant_joined".into(),
        id: uuid::Uuid::new_v4().to_string(),
        created_at: chrono::Utc::now().timestamp(),
        room: Some(livekit_protocol::Room {
            name: room.into(),
            sid: sid.clone(),
            ..Default::default()
        }),
        participant: Some(live[1].clone()),
        ..Default::default()
    };
    deliver(state.clone(), host, &event).await;
    deliver(state.clone(), host, &event).await;
    let joined = rows(&state, community, &sid).await;
    assert_eq!(
        joined.len(),
        1,
        "duplicate webhook must persist one lifecycle event"
    );
    joined[0].event.verify().unwrap();
    assert_eq!(joined[0].event.kind.as_u16(), 48101);
    assert_eq!(joined[0].event.pubkey, state.relay_keypair.public_key());
    let mut stale = event.clone();
    stale.id = uuid::Uuid::new_v4().to_string();
    stale.participant.as_mut().unwrap().sid = "PA_stale".into();
    deliver(state.clone(), host, &stale).await;
    assert_eq!(rows(&state, community, &sid).await.len(), 1);
    let mut old_room = event.clone();
    old_room.id = uuid::Uuid::new_v4().to_string();
    old_room.room.as_mut().unwrap().sid = "RM_other_generation".into();
    deliver(state.clone(), host, &old_room).await;
    assert!(
        rows(&state, community, "RM_other_generation")
            .await
            .is_empty(),
        "old room generation must not publish join"
    );
    event.event = "participant_left".into();
    event.id = uuid::Uuid::new_v4().to_string();
    deliver(state.clone(), host, &event).await;
    assert_eq!(
        rows(&state, community, &sid).await.len(),
        1,
        "late leave cannot remove current admission"
    );
    mock.rooms
        .lock()
        .unwrap()
        .insert(room.into(), vec![live[0].clone()]);
    deliver(state.clone(), host, &event).await;
    assert_eq!(
        rows(&state, community, &sid).await.len(),
        2,
        "absent prior join must publish leave"
    );
    let mut end = event.clone();
    end.event = "room_finished".into();
    end.id = uuid::Uuid::new_v4().to_string();
    end.participant = None;
    deliver(state.clone(), host, &end).await;
    assert_eq!(
        rows(&state, community, &sid).await.len(),
        2,
        "existing room cannot end"
    );
    // room_finished is advisory and ends nothing. Seeing the room absent cannot
    // fence its recreation before a publish, so a delayed room_finished whose
    // read lands before the recreation would end the new room: publish nothing.
    mock.rooms.lock().unwrap().remove(room);
    deliver(state.clone(), host, &end).await;
    assert_eq!(
        rows(&state, community, &sid).await.len(),
        2,
        "advisory room_finished must not publish 48103"
    );
    mock.rooms
        .lock()
        .unwrap()
        .insert(room.into(), live.to_vec());
    let ended = state
        .db
        .query_events(
            buzz_db::Scope::Community(community),
            &buzz_db::EventQuery {
                kinds: Some(vec![48103]),
                ..buzz_db::EventQuery::for_community(community)
            },
        )
        .await
        .unwrap();
    assert!(ended.is_empty(), "no webhook may publish 48103");
    // An old generation is ignored even when the name has been reused.
    end.room.as_mut().unwrap().sid = "RM_old".into();
    deliver(state.clone(), host, &end).await;
    assert!(rows(&state, community, "RM_old").await.is_empty());
    mock.data.lock().unwrap().clear();
}
