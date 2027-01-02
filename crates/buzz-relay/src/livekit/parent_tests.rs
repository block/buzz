//! A protected parent hint never replaces the creator-authenticated DB link.
use super::test_support::Mock;
use buzz_huddle_gate::{Key, Party, Room};
use livekit_protocol::{ParticipantInfo, ParticipantPermission, TrackSource};
use nostr::Keys;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn sweep_rechecks_parent_link_for_existing_members() {
    let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let mut state = (*fixture).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = false;
    let host = format!("parent-{}.local", Uuid::new_v4());
    let community = state
        .db
        .ensure_configured_community(buzz_db::Scope::Fleet, &host)
        .await
        .unwrap()
        .id;
    let creator = Keys::generate();
    let impostor = Keys::generate();
    let parent = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "parent",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let child = state
        .db
        .create_channel(
            buzz_db::Scope::Home(community),
            "huddle",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            &creator.public_key().to_bytes(),
            Some(600),
        )
        .await
        .unwrap()
        .id;
    let content = serde_json::json!({"ephemeral_channel_id":child.to_string()}).to_string();
    let mut real_link = Vec::new();
    for keys in [&creator, &impostor] {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(48100), &content)
            .tags([nostr::Tag::parse(["h", &parent.to_string()]).unwrap()])
            .sign_with_keys(keys)
            .unwrap();
        // This fixture enters after normal event verification; preserve the
        // actual signed event identity and author for the link query.
        sqlx::query("INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id) VALUES ($1,$2,$3,$8,48100,$7,$4,$5,$6)")
            .bind(community.as_uuid()).bind(event.id.to_bytes().to_vec()).bind(keys.public_key().to_bytes().to_vec())
            .bind(&content).bind(hex::decode(event.sig.to_string()).unwrap()).bind(parent)
            .bind(serde_json::to_value(&event.tags).unwrap())
            .bind(chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).unwrap())
            .execute(state.db.pool()).await.unwrap();
        if keys.public_key() == creator.public_key() {
            real_link = event.id.to_bytes().to_vec();
        }
    }
    let mock = Mock::start().await;
    state.livekit = Arc::new(mock.control.clone().into());
    let party = Party {
        key: Key::from_bytes(creator.public_key().to_bytes()),
        admission: 1,
        community: community.as_uuid().as_u128(),
        owner: None,
        authorized: true,
        timed_out: false,
    };
    let grant = mock
        .control
        .mint(
            &[1; 32],
            &party,
            &Room::Main {
                community: party.community,
                huddle: child.as_u128(),
            },
            (chrono::Utc::now().timestamp() + 20) as u64,
            HashMap::from([("buzz.parent".into(), parent.to_string())]),
        )
        .unwrap();
    let claims = jsonwebtoken::decode::<serde_json::Value>(
        &grant.token,
        &jsonwebtoken::DecodingKey::from_secret(b"test-secret"),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap()
    .claims;
    let info = ParticipantInfo {
        identity: grant.identity.clone(),
        attributes: serde_json::from_value(claims["attributes"].clone()).unwrap(),
        permission: Some(ParticipantPermission {
            can_publish: true,
            can_subscribe: true,
            can_publish_sources: vec![TrackSource::Microphone as i32],
            ..Default::default()
        }),
        ..Default::default()
    };
    mock.rooms
        .lock()
        .unwrap()
        .insert(grant.room.clone(), vec![info.clone()]);
    mock.control.sweep(&state).await.unwrap();
    assert!(mock.removed.lock().unwrap().is_empty());
    super::liveness_tests::query_presence(
        &state,
        &mock,
        community,
        parent,
        child,
        &creator,
        &grant.room,
    )
    .await;
    // Parent deletion must revoke already-seated ephemeral admissions.
    let agent_keys = Keys::generate();
    for scope in [parent, child] {
        state
            .db
            .add_member(
                buzz_db::Scope::Channel(community, scope),
                &agent_keys.public_key().to_bytes(),
                buzz_db::channel::MemberRole::Member,
                Some(&creator.public_key().to_bytes()),
            )
            .await
            .unwrap();
    }
    let agent = Party {
        key: Key::from_bytes(agent_keys.public_key().to_bytes()),
        admission: 2,
        owner: Some(party.key),
        ..party
    };
    let side = Room::Side {
        community: party.community,
        huddle: child.as_u128(),
        agent,
    };
    let mut agent_info = super::sweep_postgres_tests::participant(
        &mock,
        &agent,
        &Room::Main {
            community: party.community,
            huddle: child.as_u128(),
        },
        parent,
        vec![TrackSource::Microphone as i32],
        false,
        grant.deadline,
    );
    let mut side_info = super::sweep_postgres_tests::participant(
        &mock,
        &party,
        &side,
        parent,
        vec![TrackSource::Microphone as i32],
        false,
        grant.deadline,
    );
    agent_info.attributes.remove("buzz.fi");
    side_info.attributes.remove("buzz.fi");
    let side_room = format!("{}:agent:{}", grant.room, agent_info.identity);
    mock.rooms
        .lock()
        .unwrap()
        .insert(grant.room.clone(), vec![info.clone(), agent_info.clone()]);
    mock.rooms
        .lock()
        .unwrap()
        .insert(side_room.clone(), vec![side_info.clone()]);
    mock.control.sweep(&state).await.unwrap();
    assert!(mock.removed.lock().unwrap().is_empty());
    let snapshot = mock.rooms.lock().unwrap().clone();
    let path = format!("/huddle/{child}");
    let body =
        serde_json::to_vec(&serde_json::json!({"op":"renew","admission":grant.admission})).unwrap();
    let signed = super::postgres_tests::proof(&creator, &host, &path, &body);
    assert_eq!(
        super::postgres_tests::request_with_tag(
            Arc::new(state.clone()),
            &host,
            &path,
            &signed,
            &body,
            None
        )
        .await
        .0,
        axum::http::StatusCode::OK
    );
    state
        .db
        .soft_delete_channel(buzz_db::Scope::Channel(community, parent))
        .await
        .unwrap();
    assert!(grant.deadline > chrono::Utc::now().timestamp() as u64);
    let signed = super::postgres_tests::proof(&creator, &host, &path, &body);
    let status = super::postgres_tests::request_with_tag(
        Arc::new(state.clone()),
        &host,
        &path,
        &signed,
        &body,
        None,
    )
    .await
    .0;
    mock.control.sweep(&state).await.unwrap();
    let mut removed = std::mem::take(&mut *mock.removed.lock().unwrap());
    removed.sort();
    let mut expected = vec![
        (grant.room.clone(), info.identity.clone()),
        (grant.room.clone(), agent_info.identity),
        (side_room.clone(), side_info.identity),
    ];
    expected.sort();
    assert_eq!(
        (status, removed),
        (axum::http::StatusCode::FORBIDDEN, expected),
        "deleted parent retained existing admissions"
    );
    sqlx::query("UPDATE channels SET deleted_at=NULL WHERE community_id=$1 AND id=$2")
        .bind(community.as_uuid())
        .bind(parent)
        .execute(state.db.pool())
        .await
        .unwrap();
    *mock.rooms.lock().unwrap() = snapshot;
    mock.rooms.lock().unwrap().remove(&side_room);
    mock.rooms
        .lock()
        .unwrap()
        .insert(grant.room.clone(), vec![info]);
    sqlx::query("UPDATE events SET deleted_at=NOW() WHERE community_id=$1 AND id=$2")
        .bind(community.as_uuid())
        .bind(real_link)
        .execute(state.db.pool())
        .await
        .unwrap();
    mock.control.sweep(&state).await.unwrap();
    assert_eq!(
        *mock.removed.lock().unwrap(),
        vec![(grant.room, grant.identity)],
        "another author's surviving link cannot authorize the seat"
    );
    mock.server.abort();
    let _ = mock.server.await;
}
