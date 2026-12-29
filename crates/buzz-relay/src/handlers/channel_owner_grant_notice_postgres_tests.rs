//! A channel owner grant's notices survive a late first delivery, a failed
//! publish and a crash between delivery and finish: the item, delivered 17
//! minutes after the grant, stores both notices and retries when Redis is
//! down, and each later delivery republishes them without storing new ones.

use std::time::Duration;

use buzz_db::channel_owner_grant::{
    ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput, GRANT_NOTICE_KIND,
};
use buzz_db::{EventQuery, Scope};
use buzz_outbox::{Handler, Outcome};
use nostr::Keys;
use uuid::Uuid;

use super::channel_owner_grant_notice::GrantNoticeHandler;
use super::group_state_postgres_tests::{community, create_channel, state};

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_notice_redelivered_after_a_crash_is_stored_once() {
    let state = state().await;
    let tenant = community(&state, "owner-grant-notice").await;
    let creator = Keys::generate();
    let channel = create_channel(&state, &tenant, &creator, &[]).await;
    let scope = Scope::Channel(tenant.community(), channel);
    let receiver = Keys::generate().public_key().to_bytes();
    state
        .db
        .ensure_user(Scope::Home(tenant.community()), &receiver)
        .await
        .expect("receiver user record");
    let OwnerGrant::Granted(receipt) = state
        .db
        .grant_channel_owner(
            scope.clone(),
            &OwnerGrantInput {
                request: GrantRequest {
                    community_id: tenant.community(),
                    request_id: Uuid::new_v4(),
                    actor_pubkey: &[0xa0; 32],
                    receiver: &receiver,
                    reason: None,
                    channel: ChannelSelector::Id(channel),
                },
                channel_id: channel,
            },
        )
        .await
        .expect("grant")
    else {
        panic!("the grant is refused");
    };

    let queue = state.db.outbox_store();
    // `state` publishes to a closed Redis port; `live` to the test Redis.
    let handler = GrantNoticeHandler::new(state.clone());
    let mut config = crate::config::Config::for_test();
    config.require_relay_membership = false;
    config.redis_url =
        std::env::var("REDIS_URL").expect("REDIS_URL must point to the isolated test Redis");
    let live = GrantNoticeHandler::new(
        crate::state::tests::build_test_state(config, state.db.pool().clone()).await,
    );
    // Stored events of each kind that name this grant: the kind:40099
    // channel notice and the receiver's kind:44100 notification.
    let stored = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT count(*) FILTER (WHERE e.kind = 40099 AND e.channel_id = $2 \
                        AND e.content::jsonb ->> 'action_id' = $3), \
                    count(*) FILTER (WHERE e.kind = 44100 AND e.tags @> \
                        jsonb_build_array(jsonb_build_array('action_id', $3))) \
             FROM events e WHERE e.community_id = $1",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(receipt.action_id.to_string())
        .fetch_one(state.db.pool())
        .await
        .expect("count notices")
    };

    // The community is archived before delivery: the handler defers, which
    // the worker turns into a release that spends no attempt, and the item
    // is delivered once the community is restored.
    let set_archived = |archived: bool| {
        sqlx::query(
            "UPDATE communities SET archived_at = CASE WHEN $2 THEN now() END WHERE id = $1",
        )
        .bind(tenant.community().as_uuid())
        .bind(archived)
        .execute(state.db.pool())
    };
    set_archived(true).await.expect("archive");
    let waiting = queue
        .claim_due(&scope, &[GRANT_NOTICE_KIND], 1, Duration::from_secs(60))
        .await
        .expect("claim while archived");
    let [parked] = waiting.items.as_slice() else {
        panic!("one notice item: {:?}", waiting.items.len());
    };
    assert!(matches!(
        handler.handle(parked).await,
        Outcome::Defer { .. }
    ));
    assert_eq!(stored().await, (0, 0));
    set_archived(false).await.expect("restore");
    // Restored 17 minutes after the grant, past the 960-second limit on new
    // channel events older than now; then the lease ends.
    sqlx::query(
        "UPDATE outbox SET created_at = created_at - interval '17 minutes', \
                next_attempt_at = now() - interval '1 second' WHERE id = $1",
    )
    .bind(parked.id)
    .execute(state.db.pool())
    .await
    .expect("end the lease");

    // Delivered while Redis is down: both notices are stored, and the item
    // retries rather than finishing unpublished.
    let first = queue
        .claim_due(&scope, &[GRANT_NOTICE_KIND], 1, Duration::from_secs(60))
        .await
        .expect("first claim");
    let [failed] = first.items.as_slice() else {
        panic!("one notice item: {:?}", first.items.len());
    };
    assert!(matches!(
        handler.handle(failed).await,
        Outcome::Retry { .. }
    ));
    assert_eq!(stored().await, (1, 1));

    // Retried with Redis up: it republishes the stored notices, then the
    // worker dies before it finishes the item.
    sqlx::query("UPDATE outbox SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(failed.id)
        .execute(state.db.pool())
        .await
        .expect("end the lease");
    let retried = queue
        .claim_due(&scope, &[GRANT_NOTICE_KIND], 1, Duration::from_secs(60))
        .await
        .expect("retry claim");
    let [item] = retried.items.as_slice() else {
        panic!("the item is claimed again: {:?}", retried.items.len());
    };
    assert!(matches!(live.handle(item).await, Outcome::Done));
    assert_eq!(stored().await, (1, 1), "a retry stores no second event");
    let recorded: Vec<u8> = sqlx::query_scalar(
        "SELECT grant_receiver_event_id FROM relay_admin_actions \
         WHERE report_community_id = $1 AND id = $2",
    )
    .bind(tenant.community().as_uuid())
    .bind(receipt.action_id)
    .fetch_one(state.db.pool())
    .await
    .expect("recorded receiver notice");
    // What a reconnecting receiver gets from `kinds: [44100], #p: [receiver]`.
    let history = || async {
        state
            .db
            .query_events(
                Scope::Community(tenant.community()),
                &EventQuery {
                    kinds: Some(vec![44100]),
                    p_tag_hex: Some(hex::encode(receiver)),
                    ..EventQuery::for_community(tenant.community())
                },
            )
            .await
            .expect("receiver history")
            .into_iter()
            .map(|stored| stored.event.id.as_bytes().to_vec())
            .collect::<Vec<_>>()
    };
    assert_eq!(history().await, std::slice::from_ref(&recorded));

    // A later clock second, so a wall-clock date would differ.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // The lease ends, and the same item is claimed and delivered again.
    sqlx::query("UPDATE outbox SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(item.id)
        .execute(state.db.pool())
        .await
        .expect("end the lease");
    let second = queue
        .claim_due(&scope, &[GRANT_NOTICE_KIND], 1, Duration::from_secs(60))
        .await
        .expect("second claim");
    let [again] = second.items.as_slice() else {
        panic!("the item is claimed again: {:?}", second.items.len());
    };
    assert_eq!((again.id, again.attempt), (item.id, 4));
    assert!(matches!(live.handle(again).await, Outcome::Done));
    assert_eq!(
        stored().await,
        (1, 1),
        "a redelivery stores no second event"
    );
    assert_eq!(history().await, [recorded]);
}
