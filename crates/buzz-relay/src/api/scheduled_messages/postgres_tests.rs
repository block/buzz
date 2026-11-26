use super::*;
use axum::{
    body::Body,
    http::{header, Request},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use buzz_core::channel::{ChannelType, ChannelVisibility, MemberRole};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_delegated_only_member_can_list_and_cancel_but_cannot_schedule() {
    let mut state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .unwrap();
    let config = Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config);
    config.allow_nip_oa_auth = true;
    config.require_relay_membership = true;
    config.scheduled_messages_enabled = true;
    let host = format!("scheduled-agent-{}.example", Uuid::new_v4().simple());
    let tenant = TenantContext::resolved(
        state
            .db
            .ensure_configured_community(&host)
            .await
            .unwrap()
            .id,
        &host,
    );
    let owner = Keys::generate();
    let agent = Keys::generate();
    let author = agent.public_key().to_bytes();
    state
        .db
        .ensure_user(tenant.community(), owner.public_key().as_bytes())
        .await
        .unwrap();
    state
        .db
        .ensure_user(tenant.community(), &author)
        .await
        .unwrap();
    let added = state
        .db
        .add_relay_member(
            tenant.community(),
            &owner.public_key().to_hex(),
            "member",
            Some(&state.relay_keypair.public_key().to_hex()),
            &state.relay_keypair,
        )
        .await
        .unwrap();
    assert!(added.outcome);
    let channel = state
        .db
        .create_channel(
            tenant.community(),
            "agents",
            ChannelType::Stream,
            ChannelVisibility::Open,
            None,
            owner.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    state
        .db
        .add_member(
            tenant.community(),
            channel,
            &author,
            MemberRole::Bot,
            Some(owner.public_key().as_bytes()),
        )
        .await
        .unwrap();

    let post = async |keys: &Keys, delegation: Option<&str>, request: Value| {
        let body = serde_json::to_vec(&request).unwrap();
        let proof = EventBuilder::new(Kind::HttpAuth, "")
            .tags([
                Tag::parse(["u", &format!("https://{host}{PATH}")]).unwrap(),
                Tag::parse(["method", "POST"]).unwrap(),
                Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
            ])
            .sign_with_keys(keys)
            .unwrap();
        let mut request = Request::builder()
            .method("POST")
            .uri(PATH)
            .header(header::HOST, &host)
            .header(
                header::AUTHORIZATION,
                format!(
                    "Nostr {}",
                    BASE64.encode(serde_json::to_vec(&proof).unwrap())
                ),
            );
        if let Some(proof) = delegation {
            request = request.header("x-auth-tag", proof);
        }
        crate::router::build_router(state.clone())
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap()
    };
    let at = chrono::Utc::now().timestamp() + 3600;
    let signed = |keys: &Keys, content: &str| {
        EventBuilder::new(Kind::Custom(9), content)
            .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
            .custom_created_at(Timestamp::from(at as u64))
            .sign_with_keys(keys)
            .unwrap()
    };
    let auth_tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &agent.public_key(), "").unwrap();
    let id = Uuid::new_v4();
    let existing = signed(&agent, "Previously queued");
    let response = post(
        &agent,
        Some(&auth_tag),
        json!({"action":"create","id":id,"event":existing}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("direct community membership"));

    // Model a row accepted by an earlier relay. The same valid delegation can
    // inspect and cancel it, but cannot publish a new signed revision.
    state
        .db
        .scheduled_mutate(
            tenant.community(),
            &author,
            id,
            None,
            Some(&serde_json::to_value(&existing).unwrap()),
            at,
        )
        .await
        .unwrap();
    assert_eq!(
        post(&agent, Some(&auth_tag), json!({"action":"list"}))
            .await
            .status(),
        StatusCode::OK
    );
    let edit = signed(&agent, "Changed");
    assert_eq!(
        post(
            &agent,
            Some(&auth_tag),
            json!({"action":"update","id":id,"revision":1,"event":edit})
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(
            &agent,
            Some(&auth_tag),
            json!({"action":"cancel","id":id,"revision":1})
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(
            &owner,
            None,
            json!({"action":"create","id":Uuid::new_v4(),"event":signed(&owner,"Direct member")})
        )
        .await
        .status(),
        StatusCode::OK
    );
}
