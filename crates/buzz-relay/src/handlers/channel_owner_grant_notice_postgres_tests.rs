//! A channel owner grant's notice survives a crash between delivery and
//! finish: the item is claimed again and stores the same notice, not a
//! second one.

use std::time::Duration;

use buzz_db::channel_owner_grant::{OwnerGrant, OwnerGrantInput, GRANT_NOTICE_KIND};
use buzz_db::Scope;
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
                community_id: tenant.community(),
                request_id: Uuid::new_v4(),
                actor_pubkey: &[0xa0; 32],
                channel_id: channel,
                receiver: &receiver,
                reason: None,
            },
        )
        .await
        .expect("grant")
    else {
        panic!("the grant is refused");
    };

    let queue = state.db.outbox_store();
    let handler = GrantNoticeHandler::new(state.clone());
    let notices = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM events WHERE community_id = $1 AND channel_id = $2 \
             AND kind = 40099 AND content::jsonb ->> 'action_id' = $3",
        )
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .bind(receipt.action_id.to_string())
        .fetch_one(state.db.pool())
        .await
        .expect("count notices")
    };

    // Delivered, then the worker dies before it finishes the item.
    let first = queue
        .claim_due(&scope, &[GRANT_NOTICE_KIND], 1, Duration::from_secs(60))
        .await
        .expect("first claim");
    let [item] = first.items.as_slice() else {
        panic!("one notice item: {:?}", first.items.len());
    };
    assert!(matches!(handler.handle(item).await, Outcome::Done));
    assert_eq!(notices().await, 1);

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
    assert_eq!((again.id, again.attempt), (item.id, 2));
    assert!(matches!(handler.handle(again).await, Outcome::Done));
    assert_eq!(notices().await, 1, "a redelivery stores no second notice");
}
