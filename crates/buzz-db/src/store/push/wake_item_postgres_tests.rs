//! `push.wake` items seeded straight into the generic outbox, claimed through
//! the production claim and revalidated by [`revalidate_wake_item`].

use std::time::Duration;

use super::postgres_tests::{activate, make_community};
use super::*;
use crate::observability::WriterOperation;
use crate::outbox::{self, ClaimedItem, NewOutboxItem};

const AUTHOR: [u8; 32] = [31; 32];
const ENDPOINT: [u8; 32] = [32; 32];
const EVENT: [u8; 32] = [33; 32];

async fn pool() -> PgPool {
    PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("isolated database")
}

/// Insert the source event, in `channel` or the home.
async fn insert_event(pool: &PgPool, community: CommunityId, channel: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             channel_id) \
         VALUES ($1, $2, $3, to_timestamp(1), 9, '[]', '', $4, $5)",
    )
    .bind(community.as_uuid())
    .bind(EVENT.as_slice())
    .bind([42_u8; 32].as_slice())
    .bind([43_u8; 64].as_slice())
    .bind(channel)
    .execute(pool)
    .await
    .expect("insert source event");
}

fn wake_payload(expires_at: i64) -> WakePayload {
    WakePayload::new(
        &AUTHOR, "install", 1, &ENDPOINT, &EVENT, "default", expires_at,
    )
    .expect("payload")
}

/// Queue `payload` the way the matcher will: kind, dedup key and attempts
/// from this module, in the event's channel.
async fn enqueue(
    pool: &PgPool,
    community: CommunityId,
    channel: Option<Uuid>,
    payload: &WakePayload,
) -> bool {
    let value = payload.to_value().expect("payload");
    let key = payload.dedup_key();
    let mut tx =
        crate::begin_community_write_transaction(pool, community, WriterOperation::EventWrite)
            .await
            .expect("admit enqueue");
    let queued = outbox::enqueue_in_transaction(
        &mut tx,
        &NewOutboxItem {
            channel_id: channel,
            kind: WAKE_OUTBOX_KIND,
            dedup_key: Some(&key),
            payload: &value,
            max_attempts: WAKE_MAX_ATTEMPTS,
            run_after: Duration::ZERO,
            expires_after: None,
        },
    )
    .await
    .expect("enqueue");
    tx.commit().await.expect("commit enqueue");
    queued
}

async fn claim(pool: &PgPool, community: CommunityId, channel: Option<Uuid>) -> ClaimedItem {
    let mut claim = outbox::claim_due(
        pool,
        community,
        channel,
        &[WAKE_OUTBOX_KIND],
        10,
        Duration::from_secs(30),
    )
    .await
    .expect("claim");
    assert_eq!(claim.items.len(), 1, "one wake is due");
    claim.items.remove(0)
}

/// A community with an active lease and a queued, claimed wake.
async fn claimed_wake(
    pool: &PgPool,
    channel: Option<Uuid>,
    expires_at: i64,
) -> (CommunityId, ClaimedItem) {
    let community = make_community(pool).await;
    activate(pool, community, &AUTHOR, "install", &ENDPOINT, 1).await;
    insert_event(pool, community, channel).await;
    assert!(enqueue(pool, community, channel, &wake_payload(expires_at)).await);
    (community, claim(pool, community, channel).await)
}

async fn revalidate(
    pool: &PgPool,
    community: CommunityId,
    item: &ClaimedItem,
) -> RevalidateWakeOutcome {
    let payload = WakePayload::from_item(item).expect("wake payload");
    revalidate_wake_item(pool, community, item, &payload)
        .await
        .expect("revalidate")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claimed_item_delivers_with_the_lease_grant_in_every_channel_shape() {
    let pool = pool().await;
    for channel in [None, Some(Uuid::new_v4())] {
        let (community, item) = claimed_wake(&pool, channel, i64::MAX / 2).await;
        let RevalidateWakeOutcome::Deliver(wake) = revalidate(&pool, community, &item).await else {
            panic!("a claimed wake with a live lease delivers ({channel:?})");
        };
        assert_eq!(wake.community, community);
        assert_eq!(wake.id, item.id, "the gateway request id is the item id");
        assert_eq!(wake.claim_id, item.claim_id);
        assert_eq!(wake.attempt, 1);
        assert_eq!(wake.queued_at, item.created_at);
        assert_eq!(wake.channel_id, channel);
        assert_eq!(wake.event_id, EVENT);
        assert_eq!(wake.author, AUTHOR);
        assert_eq!(wake.installation_id, "install");
        assert_eq!(wake.lease_generation, 1);
        assert_eq!(wake.class, "default");
        assert_eq!(wake.endpoint_grant, "opaque-grant");

        // The same call through the scoped `Db` method.
        let db = crate::Db::from_pool(pool.clone());
        let payload = WakePayload::from_item(&item).expect("payload");
        assert_eq!(
            db.revalidate_push_wake_item(
                Scope::channel_or_home(community, channel),
                &item,
                &payload
            )
            .await
            .expect("revalidate through Db"),
            RevalidateWakeOutcome::Deliver(wake)
        );
        assert!(matches!(
            db.revalidate_push_wake_item(Scope::Fleet, &item, &payload)
                .await,
            Err(crate::DbError::InvalidData(_))
        ));
    }
}

/// Every way the send-time fence refuses a wake. Dropping any condition
/// from `revalidate_wake_item` turns its case red.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_lost_condition_suppresses_the_wake() {
    let pool = pool().await;
    for case in [
        "rotated_generation",
        "other_endpoint",
        "revoked_lease",
        "disabled_endpoint",
        "expired_lease",
        "deleted_event",
        "missing_event",
        "expired_payload",
        "claim_taken_by_another",
        "claim_lease_ended",
        "already_finished",
    ] {
        let expires_at = if case == "expired_payload" {
            1
        } else {
            i64::MAX / 2
        };
        let (community, item) = claimed_wake(&pool, None, expires_at).await;
        let update = match case {
            "rotated_generation" => "UPDATE push_leases SET generation = 2 WHERE community_id = $1",
            "other_endpoint" => "UPDATE push_leases SET endpoint_hash = decode(repeat('ff', 32), 'hex') WHERE community_id = $1",
            "revoked_lease" => "UPDATE push_leases SET active = false, endpoint_hash = NULL, endpoint_grant = NULL, max_class = NULL, subscriptions = NULL WHERE community_id = $1",
            "disabled_endpoint" => "UPDATE push_leases SET endpoint_enabled = false WHERE community_id = $1",
            "expired_lease" => "UPDATE push_leases SET expires_at = 1 WHERE community_id = $1",
            "deleted_event" => "UPDATE events SET deleted_at = now() WHERE community_id = $1",
            "missing_event" => "DELETE FROM events WHERE community_id = $1",
            "claim_taken_by_another" => "UPDATE outbox SET claim_id = gen_random_uuid() WHERE community_id = $1",
            "claim_lease_ended" => "UPDATE outbox SET next_attempt_at = now() - interval '1 second' WHERE community_id = $1",
            "already_finished" => "UPDATE outbox SET state = 'done', next_attempt_at = NULL, finished_at = now() WHERE community_id = $1",
            "expired_payload" => "SELECT 1 WHERE $1::uuid IS NOT NULL",
            _ => unreachable!(),
        };
        if case != "expired_payload" {
            assert!(
                matches!(
                    revalidate(&pool, community, &item).await,
                    RevalidateWakeOutcome::Deliver(_)
                ),
                "{case}: delivers before the change"
            );
        }
        sqlx::query(update)
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .expect("apply change");
        assert_eq!(
            revalidate(&pool, community, &item).await,
            RevalidateWakeOutcome::Suppressed,
            "{case}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn one_endpoint_is_woken_once_per_event_until_the_record_is_pruned() {
    let pool = pool().await;
    let (community, item) = claimed_wake(&pool, None, i64::MAX / 2).await;
    let payload = wake_payload(i64::MAX / 2);
    assert!(
        !enqueue(&pool, community, None, &payload).await,
        "the dedup key is taken while the item is pending"
    );
    let stored: String =
        sqlx::query_scalar("SELECT dedup_key FROM outbox WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(item.id)
            .fetch_one(&pool)
            .await
            .expect("dedup key");
    assert_eq!(stored, format!("{}:{}", "20".repeat(32), "21".repeat(32)));

    // A kept done record holds the key, as the worker's policy keeps it.
    outbox::finish(&pool, &item, outbox::Finish::Done { keep: true })
        .await
        .expect("finish");
    assert!(
        !enqueue(&pool, community, None, &payload).await,
        "a done record still holds the dedup key"
    );

    // Another endpoint, or another event, is a different wake.
    let other_endpoint = WakePayload::new(
        &AUTHOR,
        "install",
        1,
        &[34; 32],
        &EVENT,
        "default",
        i64::MAX / 2,
    )
    .expect("payload");
    assert!(enqueue(&pool, community, None, &other_endpoint).await);
}
