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
    // Event bytes 0xa1.. hex-encode with a letter, so uppercasing the id changes it.
    let (endpoint, event) = ([n + 100; 32], [n + 160; 32]);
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
    )
    .unwrap();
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

/// Archive or restore the community of item `id`.
async fn set_archived(state: &AppState, id: Uuid, archived: bool) {
    sqlx::query(
        "UPDATE communities SET archived_at = CASE WHEN $2 THEN now() END \
         WHERE id = (SELECT community_id FROM outbox WHERE id = $1)",
    )
    .bind(id)
    .bind(archived)
    .execute(state.db.pool())
    .await
    .unwrap();
}

/// The database's clock, in seconds since the epoch.
async fn database_clock(state: &AppState) -> f64 {
    sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM clock_timestamp())::float8")
        .fetch_one(state.db.pool())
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

/// Accepted wakes are done and keep their record, a gateway 503 retries with
/// a backoff based on the delay it gave, suppressed, rejected, malformed
/// and non-canonical wakes fail, an infrastructure error taking the
/// community serving lease defers without a send or a spent attempt until it
/// recovers, an expired 8th claim does not fail the wake, an archived
/// community's wake waits for its restore, and an expired wake fails though
/// its revalidation read keeps failing.
/// Mutations: map a 503 to `Outcome::Done`, drop the send-time revalidation
/// (the suppressed wake reaches the gateway), ignore `retry_after_seconds`,
/// honor it flat on a later attempt, accept uppercase ids, fail or retry a
/// wake whose serving lease errored, give wake items a claim limit of 8,
/// drop the archived check, or check the deadline only in the read -> RED.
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
    // Ids that decode to the right bytes but are not canonical lowercase hex.
    let upper_author = seed(&state, 6, |payload| {
        let author = payload["author"].as_str().unwrap().to_uppercase();
        payload["author"] = author.into();
    })
    .await;
    let upper_event = seed(&state, 7, |payload| {
        let event = payload["event_id"].as_str().unwrap().to_uppercase();
        payload["event_id"] = event.into();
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

    assert_eq!(report.claimed, 7);
    assert_eq!((report.done, report.retried, report.failed), (1, 1, 5));
    let seen = replies.lock().unwrap().1.clone();
    assert!(seen.contains(&accepted) && seen.contains(&busy) && seen.contains(&rejected));
    assert!(
        ![suppressed, malformed, upper_author, upper_event]
            .iter()
            .any(|id| seen.contains(id)),
        "a suppressed, malformed or non-canonical wake never reaches the gateway"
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
    for id in [upper_author, upper_event] {
        let (failed, attempts, error, _) = item_state(&state, id).await;
        assert_eq!((failed.as_str(), attempts), ("failed", 1));
        assert!(error.unwrap().contains("lowercase hex"));
    }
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

    // The gateway's delay is the backoff base on a later attempt, as on the
    // legacy queue: attempt 3 with a 7 second answer waits 28 seconds. The
    // retry time is compared with database times taken around the tick, so a
    // slow tick cannot break the assertion.
    sqlx::query("UPDATE outbox SET attempts = 2, next_attempt_at = now() WHERE id = $1")
        .bind(busy)
        .execute(state.db.pool())
        .await
        .unwrap();
    let before = database_clock(&state).await;
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    let after = database_clock(&state).await;
    assert_eq!((report.claimed, report.retried), (1, 1));
    let (pending, attempts, _, _) = item_state(&state, busy).await;
    assert_eq!((pending.as_str(), attempts), ("pending", 3));
    let next_at: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM next_attempt_at)::float8 FROM outbox WHERE id = $1",
    )
    .bind(busy)
    .fetch_one(state.db.pool())
    .await
    .unwrap();
    assert!(
        next_at >= before + 28.0 - 0.001 && next_at <= after + 28.0 + 0.001,
        "attempt 3 waits 4 x the gateway's 7 seconds: {before} <= {next_at} - 28 <= {after}"
    );
    // Park the busy item so it cannot come due again (28 seconds) while the
    // later cases tick this same worker, however long they take.
    sqlx::query("UPDATE outbox SET next_attempt_at = now() + interval '1 hour' WHERE id = $1")
        .bind(busy)
        .execute(state.db.pool())
        .await
        .unwrap();

    // An error taking the community serving lease says nothing about the
    // community: on the wake's 8th attempt too, it defers without spending
    // the attempt and nothing is sent.
    let flaky = seed(&state, 8, |_| {}).await;
    replies
        .lock()
        .unwrap()
        .0
        .insert(flaky, (200, serde_json::json!({"status": "accepted"})));
    sqlx::query("UPDATE outbox SET attempts = 7 WHERE id = $1")
        .bind(flaky)
        .execute(state.db.pool())
        .await
        .unwrap();
    sqlx::query("ALTER TABLE community_serving_write_leases RENAME TO serving_leases_away")
        .execute(state.db.pool())
        .await
        .unwrap();
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    assert_eq!(
        (
            report.claimed,
            report.deferred,
            report.retried,
            report.failed
        ),
        (1, 1, 0, 0)
    );
    let (pending, attempts, error, _) = item_state(&state, flaky).await;
    assert_eq!((pending.as_str(), attempts, error), ("pending", 7, None));
    assert!(
        !replies.lock().unwrap().1.contains(&flaky),
        "nothing is sent while the lease cannot be taken"
    );
    // The 8th claim then ends without a finish (a pod that died). The next
    // claim, attempt 9, still runs: an expired claim never fails a wake.
    sqlx::query("UPDATE outbox SET attempts = 8, next_attempt_at = now() WHERE id = $1")
        .bind(flaky)
        .execute(state.db.pool())
        .await
        .unwrap();
    // The database recovers; the next attempt delivers before the wake expires.
    sqlx::query("ALTER TABLE serving_leases_away RENAME TO community_serving_write_leases")
        .execute(state.db.pool())
        .await
        .unwrap();
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    assert_eq!((report.claimed, report.abandoned, report.done), (1, 0, 1));
    let (done, attempts, _, _) = item_state(&state, flaky).await;
    assert_eq!((done.as_str(), attempts), ("done", 9));
    assert_eq!(
        replies
            .lock()
            .unwrap()
            .1
            .iter()
            .filter(|id| **id == flaky)
            .count(),
        1
    );

    // An archived community's wake is not sent and spends no attempt; it is
    // sent once the community is restored.
    let shelved = seed(&state, 9, |_| {}).await;
    replies
        .lock()
        .unwrap()
        .0
        .insert(shelved, (200, serde_json::json!({"status": "accepted"})));
    set_archived(&state, shelved, true).await;
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    assert_eq!((report.claimed, report.deferred, report.failed), (1, 1, 0));
    let (pending, attempts, _, next) = item_state(&state, shelved).await;
    assert_eq!((pending.as_str(), attempts), ("pending", 0));
    assert!(next.unwrap() > 30.0, "an archived wake waits: {next:?}");
    assert!(
        !replies.lock().unwrap().1.contains(&shelved),
        "nothing is sent for an archived community"
    );
    set_archived(&state, shelved, false).await;
    sqlx::query("UPDATE outbox SET next_attempt_at = now() WHERE id = $1")
        .bind(shelved)
        .execute(state.db.pool())
        .await
        .unwrap();
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    assert_eq!((report.claimed, report.done), (1, 1));
    assert_eq!(
        replies
            .lock()
            .unwrap()
            .1
            .iter()
            .filter(|id| **id == shelved)
            .count(),
        1
    );

    // An expired wake fails before any read, so a revalidation read that
    // keeps failing cannot keep deferring it; nothing is sent.
    let expired = seed(&state, 10, |payload| {
        payload["expires_at"] = 1.into();
    })
    .await;
    replies
        .lock()
        .unwrap()
        .0
        .insert(expired, (200, serde_json::json!({"status": "accepted"})));
    sqlx::query("ALTER TABLE push_leases RENAME TO push_leases_away")
        .execute(state.db.pool())
        .await
        .unwrap();
    let report = worker.tick(&CancellationToken::new()).await.unwrap();
    sqlx::query("ALTER TABLE push_leases_away RENAME TO push_leases")
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!((report.claimed, report.deferred, report.failed), (1, 0, 1));
    let (failed, _, error, _) = item_state(&state, expired).await;
    assert_eq!(
        (failed.as_str(), error.as_deref()),
        ("failed", Some("expired"))
    );
    assert!(
        !replies.lock().unwrap().1.contains(&expired),
        "an expired wake is never sent"
    );

    // A fenced community is refused, and that denial is final.
    let community: Uuid = sqlx::query_scalar("SELECT community_id FROM outbox WHERE id = $1")
        .bind(accepted)
        .fetch_one(state.db.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE communities SET deletion_state = 'fenced' WHERE id = $1")
        .bind(community)
        .execute(state.db.pool())
        .await
        .unwrap();
    let Err(denied) = buzz_deletion::acquire_serving_write(
        &state.db,
        buzz_core::CommunityId::from_uuid(community),
        "push_delivery",
    )
    .await
    else {
        panic!("a fenced community admits no serving write");
    };
    assert!(matches!(
        serving_lease_failure(&accepted, &denied),
        Disposition::Suppress
    ));

    server.abort();
    state.begin_shutdown();
}
