//! Real authorized REQ path with external RoomService failure injection.
use super::test_support::Mock;
use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

async fn query(
    state: &AppState,
    community: buzz_core::CommunityId,
    parent: Uuid,
    child: Uuid,
    reader: &nostr::Keys,
) -> Vec<Value> {
    let host = state
        .db
        .lookup_community_host(buzz_db::Scope::Fleet, community)
        .await
        .unwrap()
        .unwrap();
    let tenant = buzz_core::TenantContext::resolved(community, host);
    let (conn, mut rx) = crate::handlers::group_state_postgres_tests::test_conn(&tenant, reader);
    let filter =
        serde_json::from_value(json!({"kinds":[48104],"#h":[parent],"#d":[child]})).unwrap();
    crate::handlers::req::handle_req(
        "liveness".into(),
        vec![filter],
        vec![None],
        conn,
        Arc::new(state.clone()),
    )
    .await;
    let mut frames = Vec::new();
    while let Ok(message) = rx.try_recv() {
        if let axum::extract::ws::Message::Text(text) = message {
            frames.push(serde_json::from_str(&text).unwrap());
        }
    }
    assert!(!frames.is_empty(), "REQ must produce a terminal result");
    frames
}

pub(super) async fn query_presence(
    state: &AppState,
    mock: &Mock,
    community: buzz_core::CommunityId,
    parent: Uuid,
    child: Uuid,
    creator: &nostr::Keys,
    room: &str,
) {
    let frames = query(state, community, parent, child, creator).await;
    assert_eq!(
        frames.len(),
        2,
        "valid LiveKit presence must yield EVENT then EOSE: {frames:?}"
    );
    assert_eq!(frames[0][0], "EVENT");
    let event: nostr::Event = serde_json::from_value(frames[0][2].clone()).unwrap();
    event.verify().unwrap();
    assert_eq!(event.pubkey, state.relay_keypair.public_key());
    let content: Value = serde_json::from_str(&event.content).unwrap();
    assert_eq!(content["generation"], format!("RM_{room}"));
    assert_eq!(content["ephemeral_channel_id"], child.to_string());
    assert_eq!(frames[1][0], "EOSE");
    let denied = query(state, community, parent, child, &nostr::Keys::generate()).await;
    assert!(
        denied.iter().all(|f| f[0] != "EVENT"),
        "unauthorized reader saw liveness"
    );
    let mut disabled = state.clone();
    disabled.livekit = Default::default();
    Arc::make_mut(&mut disabled.config).livekit = None;
    assert_eq!(
        query(&disabled, community, parent, child, creator).await,
        vec![json!(["EOSE", "liveness"])],
        "unconfigured LiveKit is empty presence"
    );
    Arc::make_mut(&mut disabled.config).livekit = Some(mock.control.config.clone());
    let unready = query(&disabled, community, parent, child, creator).await;
    assert!(
        unready
            .iter()
            .any(|f| f[0] == "CLOSED" && f[2] == "error: liveness unavailable"),
        "configured but unready LiveKit must be unavailable: {unready:?}"
    );
    mock.fail_lists.lock().unwrap().insert(room.into());
    let failed = query(state, community, parent, child, creator).await;
    assert!(
        failed
            .iter()
            .any(|f| f[0] == "CLOSED" && f[2] == "error: liveness unavailable"),
        "outage must be unavailable: {failed:?}"
    );
    mock.fail_lists.lock().unwrap().clear();
    let original = mock.rooms.lock().unwrap().remove(room).unwrap();
    let absent = query(state, community, parent, child, creator).await;
    assert_eq!(absent, vec![json!(["EOSE", "liveness"])]);
    let mut expired = original.clone();
    for seat in &mut expired {
        seat.attributes.insert("buzz.deadline".into(), "1".into());
    }
    mock.rooms.lock().unwrap().insert(room.into(), expired);
    let expired = query(state, community, parent, child, creator).await;
    assert_eq!(expired, vec![json!(["EOSE", "liveness"])]);
    mock.rooms.lock().unwrap().insert(room.into(), original);
    // A room recreated between the SID read and the listing must not report
    // the replaced generation for the replacement's seats.
    *mock.replace_after_list.lock().unwrap() = Some(room.into());
    let replaced = query(state, community, parent, child, creator).await;
    assert!(
        replaced
            .iter()
            .any(|f| f[0] == "CLOSED" && f[2] == "error: liveness unavailable"),
        "a replaced room must not report its old generation: {replaced:?}"
    );
    let stable = query(state, community, parent, child, creator).await;
    let event: nostr::Event = serde_json::from_value(stable[0][2].clone()).unwrap();
    let content: Value = serde_json::from_str(&event.content).unwrap();
    assert_eq!(content["generation"], format!("RM_{room}_next"));
    mock.sids.lock().unwrap().clear();
}
