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
    channel: Uuid,
) -> (StatusCode, Value) {
    let body = serde_json::to_vec(&json!({ "channel": channel })).unwrap();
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
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn latest_public_post_refuses_members_while_public_metadata_is_stale() {
    let state = bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("connect to fixture services");
    let mut state = (*state).clone();
    Arc::make_mut(&mut state.config).require_relay_membership = true;
    let state = Arc::new(state);
    let tenant = community(&state, "public-post").await;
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
        &state,
        &tenant,
        &owner,
        &[&["channel_type", "forum"], &["visibility", "open"]],
    )
    .await;
    let now = Timestamp::now().as_secs();
    let mut post = None;
    for (kind, at) in [(45001, now + 1), (45001, now + 2), (45003, now + 3)] {
        let event = EventBuilder::new(Kind::Custom(kind), "fixture content")
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .custom_created_at(Timestamp::from(at))
            .sign_with_keys(&owner)
            .unwrap();
        state
            .db
            .insert_event(Scope::Channel(tenant.community(), channel), &event)
            .await
            .unwrap();
        if kind == 45001 {
            post = Some(event);
        }
    }
    let post = post.unwrap();
    let (status, payload) = read(&state, &tenant, &owner, channel).await;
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
    let (status, payload) = read(&state, &tenant, &owner, channel).await;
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
