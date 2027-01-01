//! Only an explicit relay operator may make a person a channel owner:
//! a moderator and the implicit relay-owner fallback are refused before
//! anything is read or written.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use buzz_db::Scope;
use nostr::{Keys, Timestamp};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

use super::super::postgres_tests::{
    make_nostr_auth_post_at, nip98_state_with_real_pool, test_operator_keys,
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
    post_at(state, keys, host, receiver, body, Timestamp::now()).await
}

/// [`post`] with a credential signed at `created_at`.
async fn post_at(
    state: &Arc<AppState>,
    keys: &Keys,
    host: &str,
    receiver: &str,
    body: &Value,
    created_at: Timestamp,
) -> (StatusCode, Value) {
    let path = format!("/channel-owners?communityHost={host}");
    let mut body = body.clone();
    body["pubkey"] = receiver.into();
    let body = body.to_string();
    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header(header::HOST, "admin.example")
        .header(
            header::AUTHORIZATION,
            make_nostr_auth_post_at(keys, &path, body.as_bytes(), created_at),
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

/// A malformed `pubkey` is a 400 for an operator, and only after
/// authorization: a moderator still gets 403.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_malformed_pubkey_is_rejected_after_authorization() {
    let (state, host) = state_with(|_| {}).await;
    let moderator = Keys::generate();
    let moderator_bytes = moderator.public_key().to_bytes();
    state
        .db
        .control_plane()
        .upsert_relay_operator(&moderator_bytes, "moderator", &moderator_bytes, true)
        .await
        .expect("seed moderator");
    let body = json!({ "requestId": Uuid::new_v4(), "channelName": "missing" });

    let (status, reply) = post(&state, &moderator, &host, "not-hex", &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");

    let (status, reply) = post(&state, &test_operator_keys(), &host, "not-hex", &body).await;
    assert_eq!(
        (status, &reply["error"]["code"]),
        (StatusCode::BAD_REQUEST, &Value::from("invalid_pubkey")),
        "{reply}"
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

    // One clock read, so the retry's credential is a distinct event.
    let now = Timestamp::now();
    let (status, first) = post_at(&state, &operator, &host, &receiver.to_hex(), &body, now).await;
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
    let earlier = Timestamp::from(now.as_secs() - 1);
    let (status, again) =
        post_at(&state, &operator, &host, &receiver.to_hex(), &body, earlier).await;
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

/// Only its authority's list changes who is in a channel with a membership
/// authority (NIP-MA): an operator's grant is refused by id and by name, and
/// writes nothing. An ordinary channel beside it is still granted.
///
/// Mutation: drop `c.membership_authority IS NULL` from `grantable!()`, and
/// both grants succeed and write a seat.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_channel_with_a_membership_authority_is_never_granted() {
    let (state, host) = state_with(|_| {}).await;
    let community = state
        .db
        .lookup_community_by_host(Scope::Fleet, &host)
        .await
        .expect("lookup")
        .expect("community")
        .id;
    let sealed: Uuid = sqlx::query_scalar(
        "INSERT INTO channels (community_id, name, channel_type, created_by, membership_authority) \
         VALUES ($1, 'sealed', 'stream', $2, $3) RETURNING id",
    )
    .bind(community.as_uuid())
    .bind([9u8; 32].as_slice())
    .bind([7u8; 32].as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("sealed channel");
    let receiver = Keys::generate().public_key();
    state
        .db
        .ensure_user(Scope::Home(community), &receiver.to_bytes())
        .await
        .expect("user record");
    let operator = test_operator_keys();

    for (selector, expected) in [
        (
            json!({ "requestId": Uuid::new_v4(), "channelId": sealed }),
            (StatusCode::CONFLICT, "channel_excluded"),
        ),
        (
            json!({ "requestId": Uuid::new_v4(), "channelName": "sealed" }),
            (StatusCode::NOT_FOUND, "channel_not_found"),
        ),
    ] {
        let (status, body) = post(&state, &operator, &host, &receiver.to_hex(), &selector).await;
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (expected.0, Some(expected.1)),
            "{body}"
        );
    }
    let written: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
            (SELECT COUNT(*) FROM channel_members WHERE community_id = $1), \
            (SELECT COUNT(*) FROM relay_admin_actions WHERE report_community_id = $1), \
            (SELECT COUNT(*) FROM moderation_actions WHERE community_id = $1), \
            (SELECT COUNT(*) FROM outbox WHERE community_id = $1 AND kind = $2)",
    )
    .bind(community.as_uuid())
    .bind(buzz_db::channel_owner_grant::GRANT_NOTICE_KIND)
    .fetch_one(state.db.pool())
    .await
    .expect("count writes");
    assert_eq!(
        written,
        (0, 0, 0, 0),
        "members, actions, audit rows, notices"
    );

    let ordinary: Uuid = sqlx::query_scalar(
        "INSERT INTO channels (community_id, name, channel_type, created_by) \
         VALUES ($1, 'ordinary', 'stream', $2) RETURNING id",
    )
    .bind(community.as_uuid())
    .bind([9u8; 32].as_slice())
    .fetch_one(state.db.pool())
    .await
    .expect("ordinary channel");
    let body = json!({ "requestId": Uuid::new_v4(), "channelName": "ordinary" });
    let (status, granted) = post(&state, &operator, &host, &receiver.to_hex(), &body).await;
    assert_eq!(
        (status, &granted["channelId"]),
        (StatusCode::OK, &json!(ordinary)),
        "{granted}"
    );
}

/// A copy of a by-name request whose receipt commits while this one
/// resolves the name: the receipt wins over the 404 or 409 this request
/// would otherwise return.
async fn a_receipt_committed_during_name_resolution_replays(named: usize) {
    let (state, host) = state_with(|_| {}).await;
    let community = state
        .db
        .lookup_community_by_host(Scope::Fleet, &host)
        .await
        .expect("lookup")
        .expect("community")
        .id;
    let name = format!("raced-{}", Uuid::new_v4().simple());
    let new_channel = |name: String| {
        sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO channels (community_id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, 'stream', 'private', $3) RETURNING id",
        )
        .bind(community.as_uuid())
        .bind(name)
        .bind([9u8; 32].as_slice())
        .fetch_one(state.db.pool())
    };
    // The channel the other copy granted, since renamed.
    let granted = new_channel(format!("renamed-{}", Uuid::new_v4().simple()))
        .await
        .expect("granted channel");
    for _ in 0..named {
        new_channel(name.clone()).await.expect("named channel");
    }
    let receiver = Keys::generate().public_key();
    let operator = test_operator_keys();
    let request_id = Uuid::new_v4();
    let action_id = Uuid::new_v4();

    // The other copy's transaction: its receipt is written but not
    // committed, and it holds the channels table so name resolution waits.
    let mut other = state.db.pool().begin().await.expect("begin other copy");
    sqlx::query("LOCK TABLE channels IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *other)
        .await
        .expect("hold channels");
    sqlx::query(
        "INSERT INTO relay_admin_actions ( \
             id, report_community_id, request_id, actor_pubkey, actor_role, action, \
             state, step_marker, enforcement_target_pubkey, enforcement_channel_id, \
             grant_channel_name \
         ) VALUES ($1, $2, $3, $4, 'operator', 'channel_owner_grant', 'succeeded', \
             'artifacts_done', $5, $6, $7)",
    )
    .bind(action_id)
    .bind(community.as_uuid())
    .bind(request_id)
    .bind(operator.public_key().to_bytes().as_slice())
    .bind(receiver.to_bytes().as_slice())
    .bind(granted)
    .bind(&name)
    .execute(&mut *other)
    .await
    .expect("write the other copy's receipt");
    let other_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *other)
        .await
        .expect("other pid");

    let body = json!({ "requestId": request_id, "channelName": name });
    let receiver_hex = receiver.to_hex();
    let request = post(&state, &operator, &host, &receiver_hex, &body);
    let commit_once_resolving = async {
        // Name resolution, after the first receipt lookup missed, waits here.
        while sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE '%c.created_by, c.created_at%'",
            )
            .bind(other_pid)
            .fetch_one(state.db.pool())
            .await
            .expect("read blocked backends")
                == 0
            {
                tokio::task::yield_now().await;
            }
        other.commit().await.expect("commit the other copy");
    };
    let ((status, replayed), ()) = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        async { tokio::join!(request, commit_once_resolving) },
    )
    .await
    .expect("name resolution should block on the other copy's channels lock, then replay its receipt once it commits");
    assert_eq!(
        (status, &replayed["replayed"], &replayed["actionId"]),
        (StatusCode::OK, &Value::from(true), &json!(action_id)),
        "{replayed}"
    );
}

/// Name resolution's 404, an `ApiError`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_concurrent_receipt_wins_over_a_missing_name() {
    a_receipt_committed_during_name_resolution_replays(0).await;
}

/// Name resolution's 409 candidate list, a ready response.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_concurrent_receipt_wins_over_an_ambiguous_name() {
    a_receipt_committed_during_name_resolution_replays(2).await;
}
