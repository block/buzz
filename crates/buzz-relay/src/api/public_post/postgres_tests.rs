use super::*;
use axum::body::{to_bytes, Body};
use base64::Engine;
use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, group_state_tags,
};

async fn read(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    key: &Keys,
    request: Value,
) -> (StatusCode, String) {
    let body = serde_json::to_vec(&request).unwrap();
    let proof = EventBuilder::new(Kind::Custom(27235), "")
        .tags([
            Tag::parse(["u", &format!("https://{}{LATEST_PATH}", tenant.host())]).unwrap(),
            Tag::parse(["method", "POST"]).unwrap(),
            Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
        ])
        .sign_with_keys(key)
        .unwrap();
    let header =
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&proof).unwrap());
    let request = axum::http::Request::post(LATEST_PATH)
        .header("host", tenant.host())
        .header("authorization", format!("Nostr {header}"))
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = crate::router::build_router(Arc::clone(state))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn read_json(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    key: &Keys,
    request: Value,
) -> (StatusCode, Value) {
    let (status, raw) = read(state, tenant, key, request).await;
    (status, serde_json::from_str(&raw).unwrap())
}

async fn membership_state() -> Arc<AppState> {
    let state = bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("connect to fixture services");
    let mut state = (*state).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = true;
    Arc::new(state)
}

async fn public_forum(state: &Arc<AppState>, name: &str) -> (TenantContext, Keys, Uuid) {
    let tenant = community(state, name).await;
    let owner = Keys::generate();
    let _ = state
        .db
        .add_relay_member(
            Scope::Home(tenant.community()),
            &owner.public_key().to_hex(),
            "owner",
            None,
            &state.relay_keypair,
        )
        .await
        .unwrap();
    let channel = create_channel(
        state,
        &tenant,
        &owner,
        &[&["channel_type", "forum"], &["visibility", "open"]],
    )
    .await;
    (tenant, owner, channel)
}

async fn insert(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    author: &Keys,
    channel: Uuid,
    (kind, content, at): (u16, &str, u64),
    target: Option<&nostr::Event>,
) -> nostr::Event {
    let mut tags = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
    tags.extend(target.map(|post| Tag::parse(["e", &post.id.to_hex()]).unwrap()));
    let event = EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(at))
        .sign_with_keys(author)
        .unwrap();
    state
        .db
        .insert_event(Scope::Channel(tenant.community(), channel), &event)
        .await
        .unwrap();
    event
}

async fn delete(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
    event: &nostr::Event,
) {
    assert!(state
        .db
        .soft_delete_event_and_update_thread(
            Scope::Channel(tenant.community(), channel),
            event.id.as_bytes(),
            None,
            None,
        )
        .await
        .unwrap());
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn latest_public_post_refuses_members_while_public_metadata_is_stale() {
    let state = membership_state().await;
    let (tenant, owner, channel) = public_forum(&state, "public-post").await;
    let now = Timestamp::now().as_secs();
    let mut post = None;
    for (kind, at) in [(45001, now + 1), (45001, now + 2), (45003, now + 3)] {
        let event = insert(
            &state,
            &tenant,
            &owner,
            channel,
            (kind, "fixture content", at),
            None,
        )
        .await;
        if kind == 45001 {
            post = Some(event);
        }
    }
    let post = post.unwrap();
    let (status, payload) = read_json(&state, &tenant, &owner, json!({ "channel": channel })).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(
        payload,
        json!({
            "version": 1,
            "community_id": tenant.community().as_uuid(),
            "channel_id": channel,
            "reader": owner.public_key().to_hex(),
            "post": { "id": post.id.to_hex(), "created_at": post.created_at.as_secs() },
        })
    );
    let (reached, release) =
        crate::nip_fi_test_hooks::group_state_lock_hook::arm(tenant.community());
    let editing = tokio::spawn({
        let state = Arc::clone(&state);
        let tenant = tenant.clone();
        let owner = owner.clone();
        async move {
            edit_channel(
                &state,
                &tenant,
                &owner,
                channel,
                &[&["visibility", "private"]],
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), reached)
        .await
        .expect("edit reached discovery publication")
        .unwrap();
    let tags = group_state_tags(&state, &tenant, channel, 39000).await;
    let (status, payload) = read_json(&state, &tenant, &owner, json!({ "channel": channel })).await;
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), editing)
        .await
        .expect("edit finished publishing")
        .unwrap()
        .unwrap();
    assert!(!tags.iter().any(|tag| tag[0] == "hidden"));
    assert_eq!(status, StatusCode::NOT_FOUND, "{payload}");
    assert!(payload.get("post").is_none());
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn latest_public_post_returns_current_text_only_on_request() {
    let state = membership_state().await;
    let (tenant, owner, channel) = public_forum(&state, "public-post-text").await;
    let now = Timestamp::now().as_secs();
    let post = |content, at| (45001, content, at);
    let edit = |content, at| (40003, content, at);
    let older = insert(
        &state,
        &tenant,
        &owner,
        channel,
        post("older post", now + 1),
        None,
    )
    .await;
    let latest = insert(
        &state,
        &tenant,
        &owner,
        channel,
        post("latest post", now + 2),
        None,
    )
    .await;
    insert(
        &state,
        &tenant,
        &owner,
        channel,
        (45003, "newer comment", now + 3),
        None,
    )
    .await;
    let text = json!({ "channel": channel, "include_content": true });
    let expected = |event: &nostr::Event, content: Option<&str>| {
        let mut post = json!({ "id": event.id.to_hex(), "created_at": event.created_at.as_secs() });
        if let Some(content) = content {
            post["content"] = json!(content);
        }
        json!({
            "version": 1,
            "community_id": tenant.community().as_uuid(),
            "channel_id": channel,
            "reader": owner.public_key().to_hex(),
            "post": post,
        })
    };
    let metadata_only = |raw: &str, event: &nostr::Event| {
        for hidden in ["content", "latest post", "edited post"] {
            assert!(!raw.contains(hidden), "{raw}");
        }
        assert_eq!(
            serde_json::from_str::<Value>(raw).unwrap(),
            expected(event, None)
        );
    };

    for request in [
        json!({ "channel": channel }),
        json!({ "channel": channel, "include_content": false }),
    ] {
        let (status, raw) = read(&state, &tenant, &owner, request).await;
        assert_eq!(status, StatusCode::OK, "{raw}");
        metadata_only(&raw, &latest);
    }
    let (status, payload) = read_json(&state, &tenant, &owner, text.clone()).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload, expected(&latest, Some("latest post")));

    insert(
        &state,
        &tenant,
        &owner,
        channel,
        edit("edited post", now + 4),
        Some(&latest),
    )
    .await;
    let deleted_edit = insert(
        &state,
        &tenant,
        &owner,
        channel,
        edit("deleted edit", now + 5),
        Some(&latest),
    )
    .await;
    delete(&state, &tenant, channel, &deleted_edit).await;
    let (status, payload) = read_json(&state, &tenant, &owner, text.clone()).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload, expected(&latest, Some("edited post")));
    let (status, raw) = read(&state, &tenant, &owner, json!({ "channel": channel })).await;
    assert_eq!(status, StatusCode::OK, "{raw}");
    metadata_only(&raw, &latest);

    delete(&state, &tenant, channel, &latest).await;
    let (status, payload) = read_json(&state, &tenant, &owner, text.clone()).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload, expected(&older, Some("older post")));
    delete(&state, &tenant, channel, &older).await;
    let (status, payload) = read_json(&state, &tenant, &owner, text).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["post"], Value::Null);

    let (status, raw) = read(
        &state,
        &tenant,
        &owner,
        json!({ "channel": channel, "include_content": "yes" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}");
}
