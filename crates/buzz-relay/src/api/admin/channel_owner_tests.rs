//! Only an explicit relay operator may make a person a channel owner:
//! a moderator and the implicit relay-owner fallback are refused before
//! anything is read or written.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use buzz_db::Scope;
use nostr::Keys;
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use super::super::postgres_tests::{
    make_nostr_auth_post, nip98_state_with_real_pool, test_operator_keys,
};
use crate::state::AppState;
use crate::test_support::database_url;

/// A state whose config `configure` adjusts, and a community host on it.
async fn state_with(configure: impl FnOnce(&mut crate::config::Config)) -> (Arc<AppState>, String) {
    let pool = sqlx::PgPool::connect(&database_url())
        .await
        .expect("connect test database");
    let mut state = nip98_state_with_real_pool(pool).await;
    let inner = Arc::get_mut(&mut state).expect("unique state");
    let mut config = (*inner.config).clone();
    configure(&mut config);
    inner.config = Arc::new(config);
    let host = format!("owner-grant-http-{}.example", Uuid::new_v4().simple());
    state
        .db
        .ensure_configured_community(Scope::Fleet, &host)
        .await
        .expect("create community");
    (state, host)
}

/// A signed grant for a fresh receiver of a channel no one has.
async fn grant(state: &Arc<AppState>, keys: &Keys, host: &str) -> (StatusCode, Value) {
    let receiver = Keys::generate().public_key().to_hex();
    let body = json!({ "requestId": Uuid::new_v4(), "channelName": "missing" });
    post(state, keys, host, &receiver, &body).await
}

/// A signed grant request; returns the status and body.
async fn post(
    state: &Arc<AppState>,
    keys: &Keys,
    host: &str,
    receiver: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let path = format!("/members/{receiver}/channel-owner?communityHost={host}");
    let body = body.to_string();
    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header(header::HOST, "admin.example")
        .header(
            header::AUTHORIZATION,
            make_nostr_auth_post(keys, &path, body.as_bytes()),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request");
    let response = super::super::router(state.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_moderator_is_refused_and_an_operator_is_not() {
    let (state, host) = state_with(|_| {}).await;
    let moderator = Keys::generate();
    let moderator_bytes = moderator.public_key().to_bytes();
    state
        .db
        .control_plane()
        .upsert_relay_operator(&moderator_bytes, "moderator", &moderator_bytes, true)
        .await
        .expect("seed moderator");

    let (status, body) = grant(&state, &moderator, &host).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The same request from a configured operator passes authorization and
    // reaches the channel lookup.
    let (status, body) = grant(&state, &test_operator_keys(), &host).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (StatusCode::NOT_FOUND, &Value::from("channel_not_found")),
        "{body}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_relay_owner_fallback_is_refused() {
    let owner = Keys::generate();
    let (state, host) = state_with(|config| {
        config.relay_operator_pubkeys.clear();
        config.relay_owner_pubkey = Some(owner.public_key().to_hex());
    })
    .await;
    let (status, body) = grant(&state, &owner, &host).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

/// A stored grant replays for its operator even after the receiver became
/// staff, which a new grant would refuse.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_grant_replays_after_its_receiver_becomes_a_moderator() {
    let (state, host) = state_with(|_| {}).await;
    let community = state
        .db
        .lookup_community_by_host(Scope::Fleet, &host)
        .await
        .expect("lookup")
        .expect("community")
        .id;
    let channel: Uuid = sqlx::query_scalar(
        "INSERT INTO channels (community_id, name, channel_type, created_by) \
         VALUES ($1, 'replay', 'stream', $2) RETURNING id",
    )
    .bind(community.as_uuid())
    .bind([9u8; 32].as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("channel");
    let receiver = Keys::generate().public_key();
    let receiver_bytes = receiver.to_bytes();
    state
        .db
        .ensure_user(Scope::Home(community), &receiver_bytes)
        .await
        .expect("user record");
    let operator = test_operator_keys();
    let body = json!({ "requestId": Uuid::new_v4(), "channelId": channel });

    let (status, first) = post(&state, &operator, &host, &receiver.to_hex(), &body).await;
    assert_eq!(
        (status, &first["replayed"]),
        (StatusCode::OK, &Value::from(false)),
        "{first}"
    );
    state
        .db
        .control_plane()
        .upsert_relay_operator(
            &receiver_bytes,
            "moderator",
            &operator.public_key().to_bytes(),
            true,
        )
        .await
        .expect("make the receiver a moderator");
    // A later second, so the retry's credential is a new event.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (status, again) = post(&state, &operator, &host, &receiver.to_hex(), &body).await;
    assert_eq!(
        (status, &again["replayed"]),
        (StatusCode::OK, &Value::from(true)),
        "{again}"
    );
    assert_eq!(again["actionId"], first["actionId"]);

    // A new request for the now-moderator receiver is refused at the route.
    let fresh = json!({ "requestId": Uuid::new_v4(), "channelId": channel });
    let (status, refused) = post(&state, &operator, &host, &receiver.to_hex(), &fresh).await;
    assert_eq!(
        (status, &refused["error"]["code"]),
        (StatusCode::CONFLICT, &Value::from("target_is_staff")),
        "{refused}"
    );
}
