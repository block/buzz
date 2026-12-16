//! The `push.wake` worker end to end: items seeded straight into the generic
//! outbox, claimed and finished by the production `buzz_outbox::Worker` and
//! [`WakeHandler`](super::wake_handler::WakeHandler), delivered to a local
//! gateway stand-in.
//!
//! One test runs every scenario in one tick: a worker claims every due
//! `push.wake` item in its database, so a second test running its own worker
//! beside this one would claim these items.

use super::*;
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use std::{
    collections::HashMap,
    future::IntoFuture,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

type Replies = Arc<Mutex<(HashMap<Uuid, (u16, serde_json::Value)>, Vec<Uuid>)>>;

/// Answers each request by its `request_id`, and records the ids it saw.
async fn gateway(
    State(replies): State<Replies>,
    Json(body): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    let id: Uuid = body["request_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .unwrap_or_default();
    let mut replies = replies.lock().unwrap();
    replies.1.push(id);
    let (status, reply) = replies
        .0
        .get(&id)
        .cloned()
        .unwrap_or((500, serde_json::json!({})));
    (StatusCode::from_u16(status).unwrap(), Json(reply))
}

/// A community with an active lease, a home event and one queued wake.
/// Returns the item id.
async fn seed(state: &AppState, n: u8, payload_edit: impl FnOnce(&mut serde_json::Value)) -> Uuid {
    let pool = state.db.pool();
    let community: Uuid = sqlx::query_scalar(
        "INSERT INTO communities (id, host) VALUES (gen_random_uuid(), $1) RETURNING id",
    )
    .bind(format!("wake-{n}-{}.example", Uuid::new_v4().simple()))
    .fetch_one(pool)
    .await
    .unwrap();
    let community = buzz_core::CommunityId::from_uuid(community);
    let author = nostr::Keys::generate().public_key().to_bytes();
    let (endpoint, event) = ([n + 100; 32], [n + 50; 32]);
    assert_eq!(
        buzz_db::push::replace_active_lease(
            pool,
            community,
            &author,
            "phone",
            buzz_db::push::LeaseVersion {
                source_event_id: &[n; 32],
                source_created_at: 10,
                generation: 1,
                expires_at: i64::MAX / 2,
            },
            buzz_db::push::ActiveLease {
                endpoint_hash: &endpoint,
                endpoint_grant: "opaque-grant",
                max_class: "default",
                subscriptions: &serde_json::json!([]),
                skip_aware: false,
                groups: false,
            },
        )
        .await
        .unwrap(),
        buzz_db::push::ReplaceLeaseOutcome::Accepted
    );
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         VALUES ($1, $2, $3, now(), 9, '[]', '', decode(repeat('24', 64), 'hex'))",
    )
    .bind(community.as_uuid())
    .bind(event.as_slice())
    .bind([7_u8; 32].as_slice())
    .execute(pool)
    .await
    .unwrap();

    let wake = buzz_db::push::WakePayload::new(
        &author,
        "phone",
        1,
        &endpoint,
        &event,
        "default",
        i64::MAX / 2,
    );
    let key = wake.dedup_key();
    let mut payload = wake.to_value().unwrap();
    payload_edit(&mut payload);
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::Home(community))
        .await
        .unwrap();
    assert!(buzz_db::outbox::enqueue_in_transaction(
        &mut tx,
        &buzz_db::outbox::NewOutboxItem {
            channel_id: None,
            kind: buzz_db::push::WAKE_OUTBOX_KIND,
            dedup_key: Some(&key),
            payload: &payload,
            max_attempts: buzz_db::push::WAKE_MAX_ATTEMPTS,
            run_after: Duration::ZERO,
            expires_after: None,
        },
    )
    .await
    .unwrap());
    tx.commit().await.unwrap();
    sqlx::query_scalar("SELECT id FROM outbox WHERE community_id = $1 AND kind = $2")
        .bind(community.as_uuid())
        .bind(buzz_db::push::WAKE_OUTBOX_KIND)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(state, attempts, last_error, seconds until the next attempt)`.
async fn item_state(state: &AppState, id: Uuid) -> (String, i32, Option<String>, Option<f64>) {
    sqlx::query_as(
        "SELECT state, attempts, last_error, \
                EXTRACT(EPOCH FROM (next_attempt_at - now()))::float8 \
         FROM outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_one(state.db.pool())
    .await
    .unwrap()
}

/// Accepted wakes are done and keep their record, a gateway 503 retries after
/// the delay it gave, and suppressed, rejected and malformed wakes fail.
/// Mutations: map a 503 to `Outcome::Done`, drop the send-time revalidation
/// (the suppressed wake reaches the gateway), or ignore `retry_after_seconds`
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn wake_worker_maps_gateway_answers_to_item_outcomes() {
    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let mut state = crate::state::tests::test_state_with_database_pool(pool).await;
    let replies = Replies::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/deliver", post(gateway))
                .with_state(replies.clone()),
        )
        .into_future(),
    );
    let config = Arc::get_mut(&mut Arc::get_mut(&mut state).unwrap().config).unwrap();
    config.push_enabled = true;
    config.push_gateway_delivery_url = Some(format!("http://{address}/deliver").parse().unwrap());

    let accepted = seed(&state, 1, |_| {}).await;
    let busy = seed(&state, 2, |_| {}).await;
    let suppressed = seed(&state, 3, |_| {}).await;
    let rejected = seed(&state, 4, |_| {}).await;
    let malformed = seed(&state, 5, |payload| {
        payload.as_object_mut().unwrap().remove("event_id");
    })
    .await;
    // The lease rotates after the wake was queued.
    sqlx::query(
        "UPDATE push_leases SET generation = 2 \
         WHERE community_id = (SELECT community_id FROM outbox WHERE id = $1)",
    )
    .bind(suppressed)
    .execute(state.db.pool())
    .await
    .unwrap();
    {
        let mut replies = replies.lock().unwrap();
        replies
            .0
            .insert(accepted, (200, serde_json::json!({"status": "accepted"})));
        replies.0.insert(
            busy,
            (
                503,
                serde_json::json!({"status": "retry", "retry_after_seconds": 7}),
            ),
        );
        replies.0.insert(
            rejected,
            (
                410,
                serde_json::json!({"status": "invalid_endpoint", "generation": 1}),
            ),
        );
    }

    let mut worker = super::wake_handler::worker(&state).expect("worker");
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    server.abort();
    state.begin_shutdown();

    assert_eq!(report.claimed, 5);
    assert_eq!((report.done, report.retried, report.failed), (1, 1, 3));
    let seen = replies.lock().unwrap().1.clone();
    assert!(seen.contains(&accepted) && seen.contains(&busy) && seen.contains(&rejected));
    assert!(
        !seen.contains(&suppressed) && !seen.contains(&malformed),
        "a suppressed or malformed wake never reaches the gateway"
    );

    let (done, attempts, error, next) = item_state(&state, accepted).await;
    assert_eq!(
        (done.as_str(), attempts, error, next),
        ("done", 1, None, None)
    );
    let (pending, attempts, error, next) = item_state(&state, busy).await;
    assert_eq!((pending.as_str(), attempts), ("pending", 1));
    assert_eq!(error.as_deref(), Some("gateway unavailable"));
    let next = next.expect("a retry has a next attempt");
    assert!(
        (5.0..=7.5).contains(&next),
        "retries after the gateway's 7 seconds, not the backoff: {next}"
    );
    for (id, reason) in [(suppressed, "suppressed"), (rejected, "invalid_endpoint")] {
        let (failed, _, error, next) = item_state(&state, id).await;
        assert_eq!(
            (failed.as_str(), error.as_deref(), next),
            ("failed", Some(reason), None)
        );
    }
    let (failed, _, error, _) = item_state(&state, malformed).await;
    assert_eq!(failed, "failed");
    assert!(error.unwrap().contains("push wake payload"));
    let disabled: bool = sqlx::query_scalar(
        "SELECT NOT endpoint_enabled FROM push_leases \
         WHERE community_id = (SELECT community_id FROM outbox WHERE id = $1)",
    )
    .bind(rejected)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert!(
        disabled,
        "a 410 for the current generation disables the endpoint"
    );

    // The record of the delivered wake still holds its dedup key.
    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE id = $1 AND dedup_key IS NOT NULL")
            .bind(accepted)
            .fetch_one(state.db.pool())
            .await
            .unwrap();
    assert_eq!(kept, 1);
}
