//! A channel owner grant's notices survive a late first delivery, a failed
//! publish and a crash between delivery and finish: the item, delivered 17
//! minutes after the grant, stores both notices and retries when Redis is
//! down. The recovery, signing with another relay key, republishes them
//! without storing new ones and clears what it sent, so a later delivery
//! sends nothing.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::TenantContext;
use buzz_db::channel_owner_grant::{
    ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput, OwnerGrantRefusal,
    GRANT_NOTICE_KIND,
};
use buzz_db::{EventQuery, Scope};
use buzz_outbox::{ClaimedItem, Handler, Outcome};
use nostr::{JsonUtil as _, Keys};
use uuid::Uuid;

use super::channel_owner_grant_notice::GrantNoticeHandler;
use super::group_state_postgres_tests::{community, create_channel, state};
use super::membership_authority_list_postgres_tests::{
    list_signed, lists_of, naming, now, ordinary_of, publish,
};
use super::membership_authority_postgres_tests::with_flag;
use crate::state::AppState;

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
    // Each live handler has its own relay key, so every delivery signs
    // candidate notices with new ids even within one clock second.
    let live = || handler_on(&state, redis_url());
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

    // Heard on both topics from before recovery to the final claim.
    use futures_util::StreamExt as _;
    let channel_topic = format!("buzz:{}:channel:{channel}", tenant.community());
    let global_topic = format!("buzz:{}:global", tenant.community());
    let mut subscriber = redis::Client::open(redis_url())
        .expect("redis client")
        .get_async_pubsub()
        .await
        .expect("redis subscriber");
    subscriber
        .subscribe(&[&channel_topic, &global_topic])
        .await
        .expect("subscribe");
    let mut heard = subscriber.into_on_message();
    let mut drain = async || {
        let mut ids = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(500), heard.next()).await
        {
            let payload: String = message.get_payload().expect("payload");
            let event = nostr::Event::from_json(payload).expect("event");
            ids.push((message.get_channel_name().to_owned(), event.id));
        }
        ids
    };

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
    assert!(matches!(live().await.handle(item).await, Outcome::Done));
    assert_eq!(stored().await, (1, 1), "a retry stores no second event");
    let recovered = drain().await;
    assert_eq!(recovered.len(), 5, "recovery sends all five: {recovered:?}");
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
    assert!(matches!(live().await.handle(again).await, Outcome::Done));
    assert_eq!(
        stored().await,
        (1, 1),
        "a redelivery stores no second event"
    );
    assert_eq!(
        drain().await,
        [],
        "the recovery cleared what it sent, so the redelivery sends nothing"
    );
    assert_eq!(history().await, [recorded]);
}

/// A fresh community and channel with one granted, undelivered notice item:
/// its tenant, channel, receiver and action id.
async fn granted(state: &Arc<AppState>, label: &str) -> (TenantContext, Uuid, [u8; 32], Uuid) {
    let tenant = community(state, label).await;
    let channel = create_channel(state, &tenant, &Keys::generate(), &[]).await;
    let receiver = Keys::generate().public_key().to_bytes();
    state
        .db
        .ensure_user(Scope::Home(tenant.community()), &receiver)
        .await
        .expect("receiver user record");
    let OwnerGrant::Granted(receipt) = state
        .db
        .grant_channel_owner(
            Scope::Channel(tenant.community(), channel),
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
    (tenant, channel, receiver, receipt.action_id)
}

/// Claim the channel's notice item, ending any lease first.
async fn claim(state: &Arc<AppState>, tenant: &TenantContext, channel: Uuid) -> ClaimedItem {
    sqlx::query(
        "UPDATE outbox SET next_attempt_at = now() - interval '1 second' \
         WHERE community_id = $1 AND channel_id = $2 AND kind = $3",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(GRANT_NOTICE_KIND)
    .execute(state.db.pool())
    .await
    .expect("end the lease");
    let mut claimed = state
        .db
        .outbox_store()
        .claim_due(
            &Scope::Channel(tenant.community(), channel),
            &[GRANT_NOTICE_KIND],
            1,
            Duration::from_secs(60),
        )
        .await
        .expect("claim")
        .items;
    assert_eq!(claimed.len(), 1, "one notice item");
    claimed.remove(0)
}

/// A handler whose state publishes as `redis_url`.
async fn handler_on(state: &Arc<AppState>, redis_url: String) -> GrantNoticeHandler {
    let mut config = crate::config::Config::for_test();
    config.require_relay_membership = false;
    config.redis_url = redis_url;
    GrantNoticeHandler::new(
        crate::state::tests::build_test_state(config, state.db.pool().clone()).await,
    )
}

/// [`handler_on`], signing with `state`'s relay key, so its discovery
/// events replace the ones `state` created the channel with.
async fn handler_signing_as(state: &Arc<AppState>, redis_url: String) -> GrantNoticeHandler {
    let mut config = crate::config::Config::for_test();
    config.require_relay_membership = false;
    config.redis_url = redis_url;
    config.relay_private_key = state.config.relay_private_key.clone();
    let mut other = crate::state::tests::build_test_state(config, state.db.pool().clone()).await;
    Arc::get_mut(&mut other)
        .expect("the test owns its state")
        .relay_keypair = state.relay_keypair.clone();
    GrantNoticeHandler::new(other)
}

fn redis_url() -> String {
    std::env::var("REDIS_URL").expect("REDIS_URL must point to the isolated test Redis")
}

/// The channel's live discovery and grant notice event ids.
async fn event_ids(state: &Arc<AppState>, tenant: &TenantContext, channel: Uuid) -> Vec<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT id FROM events WHERE community_id = $1 AND deleted_at IS NULL \
           AND (channel_id = $2 OR tags @> jsonb_build_array(jsonb_build_array('h', $3::text)) \
                OR tags @> jsonb_build_array(jsonb_build_array('d', $3::text))) \
         ORDER BY kind, id",
    )
    .bind(tenant.community().as_uuid())
    .bind(channel)
    .bind(channel.to_string())
    .fetch_all(state.db.pool())
    .await
    .expect("read channel events")
}

/// The channel notice reaches Redis but the receiver's notification does
/// not: the item retries, and the retry sends only the original receiver
/// notice, without rebuilding the channel's discovery events.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_receiver_publish_retries_with_the_original_events() {
    use futures_util::StreamExt as _;

    let state = state().await;
    let (tenant, channel, _, action_id) = granted(&state, "owner-grant-partial").await;
    let channel_topic = format!("buzz:{}:channel:{channel}", tenant.community());
    let global_topic = format!("buzz:{}:global", tenant.community());
    let mut subscriber = redis::Client::open(redis_url())
        .expect("redis client")
        .get_async_pubsub()
        .await
        .expect("redis subscriber");
    subscriber
        .subscribe(&[&channel_topic, &global_topic])
        .await
        .expect("subscribe");
    let mut heard = subscriber.into_on_message();
    let mut drain = async || {
        let mut ids = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(500), heard.next()).await
        {
            let payload: String = message.get_payload().expect("payload");
            let event = nostr::Event::from_json(payload).expect("event");
            ids.push((message.get_channel_name().to_owned(), event.id));
        }
        ids
    };

    let login = PublishOnlyLogin::create(
        &redis_url(),
        &format!("&buzz:{}:channel:*", tenant.community()),
    )
    .await;
    let item = claim(&state, &tenant, channel).await;
    let outcome = handler_on(&state, login.url.clone())
        .await
        .handle(&item)
        .await;
    assert!(matches!(outcome, Outcome::Retry { .. }), "{outcome:?}");
    let notices = state
        .db
        .channel_owner_grant_notices(Scope::Channel(tenant.community(), channel), action_id)
        .await
        .expect("notice lookup")
        .expect("both notices stored");
    let first = drain().await;
    assert!(
        first.contains(&(channel_topic.clone(), notices.channel.event.id)),
        "the channel notice reached Redis on the first attempt: {first:?}"
    );
    assert!(
        !first.iter().any(|(topic, _)| *topic == global_topic),
        "the receiver notice was refused: {first:?}"
    );
    let stored = event_ids(&state, &tenant, channel).await;

    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(
        handler_on(&state, redis_url()).await.handle(&item).await,
        Outcome::Done
    ));
    assert_eq!(
        drain().await,
        [(global_topic, notices.receiver.event.id)],
        "the retry sends only the failed receiver notice"
    );
    assert_eq!(
        event_ids(&state, &tenant, channel).await,
        stored,
        "the retry stores no new event and rebuilds no discovery event"
    );
}

/// A Redis login that may only publish to `channels`, removed on drop.
struct PublishOnlyLogin {
    client: redis::Client,
    user: String,
    url: String,
}

impl PublishOnlyLogin {
    async fn create(redis_url: &str, channels: &str) -> Self {
        let client = redis::Client::open(redis_url).expect("redis client");
        let user = format!("grant-notice-{}", Uuid::new_v4().simple());
        let password = Uuid::new_v4().simple().to_string();
        let mut url = url::Url::parse(redis_url).expect("redis url");
        url.set_username(&user).expect("username");
        url.set_password(Some(&password)).expect("password");
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .expect("redis connection");
        let login = Self {
            client,
            user,
            url: url.into(),
        };
        let () = redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&login.user)
            .arg("on")
            .arg(format!(">{password}"))
            .arg("resetkeys")
            .arg("-@all")
            .arg("+publish")
            .arg("+ping")
            .arg("+hello")
            .arg("+client|setinfo")
            .arg("resetchannels")
            .arg(channels)
            .query_async(&mut conn)
            .await
            .expect("create the publish-only Redis user");
        login
    }
}

impl PublishOnlyLogin {
    /// Also let the login publish to `channels`.
    async fn allow(&self, channels: &str) {
        let mut conn = self
            .client
            .get_multiplexed_async_connection()
            .await
            .expect("redis connection");
        let () = redis::cmd("ACL")
            .arg("SETUSER")
            .arg(&self.user)
            .arg(channels)
            .query_async(&mut conn)
            .await
            .expect("widen the publish-only Redis user");
    }
}

impl Drop for PublishOnlyLogin {
    fn drop(&mut self) {
        // Bounded, so a stalled Redis cannot hang the test's unwinding.
        let timeout = Duration::from_secs(2);
        if let Ok(mut conn) = self.client.get_connection_with_timeout(timeout) {
            let _ = conn.set_read_timeout(Some(timeout));
            let _ = conn.set_write_timeout(Some(timeout));
            let _ = redis::cmd("ACL")
                .arg("DELUSER")
                .arg(&self.user)
                .exec(&mut conn);
        }
    }
}

/// A grant whose channel is deleted finishes its item rather than retrying
/// until its attempts run out, whether deletion comes before the first
/// delivery or after a failed publish.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_notice_for_a_deleted_channel_finishes() {
    let state = state().await;
    let dead_redis = GrantNoticeHandler::new(state.clone());
    let delete = |tenant: TenantContext, channel: Uuid| {
        let state = state.clone();
        async move {
            sqlx::query(
                "UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .execute(state.db.pool())
            .await
            .expect("delete the channel");
        }
    };

    let (tenant, channel, _, _) = granted(&state, "owner-grant-deleted").await;
    delete(tenant.clone(), channel).await;
    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(dead_redis.handle(&item).await, Outcome::Done));

    let (tenant, channel, _, _) = granted(&state, "owner-grant-deleted-later").await;
    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(
        dead_redis.handle(&item).await,
        Outcome::Retry { .. }
    ));
    delete(tenant.clone(), channel).await;
    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(dead_redis.handle(&item).await, Outcome::Done));
}

/// The channel's relay-signed discovery head ids, by kind.
async fn discovery_heads(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    channel: Uuid,
) -> Vec<nostr::EventId> {
    let mut query = EventQuery::for_community(tenant.community());
    query.channel_id = Some(channel);
    query.kinds = Some(vec![39000, 39001, 39002]);
    query.d_tag = Some(channel.to_string());
    let mut heads = state
        .db
        .query_events(Scope::Channel(tenant.community(), channel), &query)
        .await
        .expect("read discovery heads");
    // The head of each kind is its newest event, then its lowest id.
    heads.sort_by_key(|s| {
        (
            s.event.kind.as_u16(),
            std::cmp::Reverse(s.event.created_at),
            s.event.id,
        )
    });
    heads.dedup_by_key(|s| s.event.kind);
    heads.iter().map(|s| s.event.id).collect()
}

/// Redis rejects every publish on the first attempt, including the
/// awaited discovery events: the item retries, and the recovery publishes
/// the channel's current discovery heads, a newer roster when membership
/// changed meanwhile, and both stored notices.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_full_outage_retries_and_recovery_publishes_the_current_discovery() {
    use futures_util::StreamExt as _;

    let state = state().await;
    let dead_redis = GrantNoticeHandler::new(state.clone());
    for membership_changes in [false, true] {
        let (tenant, channel, _, action_id) =
            granted(&state, &format!("owner-grant-outage-{membership_changes}")).await;
        let item = claim(&state, &tenant, channel).await;
        let outcome = dead_redis.handle(&item).await;
        assert!(matches!(outcome, Outcome::Retry { .. }), "{outcome:?}");
        let first = discovery_heads(&state, &tenant, channel).await;
        assert_eq!(first.len(), 3, "metadata, admins and members are stored");
        if membership_changes {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, 'member')",
            )
            .bind(tenant.community().as_uuid())
            .bind(channel)
            .bind(Keys::generate().public_key().to_bytes().to_vec())
            .execute(state.db.pool())
            .await
            .expect("seat a new member");
            super::side_effects::emit_group_discovery_events(&tenant, &state, channel)
                .await
                .expect("refresh discovery");
        }
        let current = discovery_heads(&state, &tenant, channel).await;
        assert_eq!(
            current[2] != first[2],
            membership_changes,
            "only a membership change replaces the roster"
        );

        let channel_topic = format!("buzz:{}:channel:{channel}", tenant.community());
        let global_topic = format!("buzz:{}:global", tenant.community());
        let mut subscriber = redis::Client::open(redis_url())
            .expect("redis client")
            .get_async_pubsub()
            .await
            .expect("redis subscriber");
        subscriber
            .subscribe(&[&channel_topic, &global_topic])
            .await
            .expect("subscribe");
        let item = claim(&state, &tenant, channel).await;
        assert!(matches!(
            handler_on(&state, redis_url()).await.handle(&item).await,
            Outcome::Done
        ));
        let mut heard = subscriber.into_on_message();
        let mut replay = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(500), heard.next()).await
        {
            let payload: String = message.get_payload().expect("payload");
            let event = nostr::Event::from_json(payload).expect("event");
            replay.push((message.get_channel_name().to_owned(), event.id));
        }
        let notices = state
            .db
            .channel_owner_grant_notices(Scope::Channel(tenant.community(), channel), action_id)
            .await
            .expect("notice lookup")
            .expect("both notices stored");
        let mut expected: Vec<_> = current
            .iter()
            .map(|id| (channel_topic.clone(), *id))
            .collect();
        expected.push((channel_topic.clone(), notices.channel.event.id));
        expected.push((global_topic, notices.receiver.event.id));
        assert_eq!(
            replay, expected,
            "recovery publishes current discovery, then both notices"
        );
        assert_eq!(
            discovery_heads(&state, &tenant, channel).await,
            current,
            "recovery signs no new discovery event"
        );
    }
}

/// A purged channel's row is gone, so its stored notices are not live.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_notice_for_a_purged_channel_is_not_live() {
    let state = state().await;
    let dead_redis = GrantNoticeHandler::new(state.clone());
    let (tenant, channel, _, action_id) = granted(&state, "owner-grant-purged").await;
    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(
        dead_redis.handle(&item).await,
        Outcome::Retry { .. }
    ));
    sqlx::query("DELETE FROM channels WHERE community_id = $1 AND id = $2")
        .bind(tenant.community().as_uuid())
        .bind(channel)
        .execute(state.db.pool())
        .await
        .expect("purge the channel row");
    assert!(matches!(
        state
            .db
            .channel_owner_grant_notices(Scope::Channel(tenant.community(), channel), action_id)
            .await,
        Err(buzz_db::DbError::ChannelNotFound(..))
    ));
}

/// Only the kind:39000 publish fails: both notices and the other discovery
/// events reach Redis on the first attempt, the item retries, and the retry
/// sends only the channel's current metadata head.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_metadata_publish_retries_only_the_metadata() {
    use crate::nip_fi_test_hooks::group_state_lock_hook;
    use futures_util::StreamExt as _;

    let state = state().await;
    let (tenant, channel, _, action_id) = granted(&state, "owner-grant-metadata").await;
    let community = tenant.community();
    let channel_topic = format!("buzz:{community}:channel:{channel}");
    let global_topic = format!("buzz:{community}:global");
    let mut subscriber = redis::Client::open(redis_url())
        .expect("redis client")
        .get_async_pubsub()
        .await
        .expect("redis subscriber");
    subscriber
        .subscribe(&[&channel_topic, &global_topic])
        .await
        .expect("subscribe");
    let mut heard = subscriber.into_on_message();
    let mut drain = async || {
        let mut ids = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(500), heard.next()).await
        {
            let payload: String = message.get_payload().expect("payload");
            let event = nostr::Event::from_json(payload).expect("event");
            ids.push((message.get_channel_name().to_owned(), event.id));
        }
        ids
    };

    // The login may publish only globally until the admins event is built,
    // so only the metadata publish, made before it, is refused.
    let login = PublishOnlyLogin::create(&redis_url(), &format!("&{global_topic}")).await;
    let (metadata_arrived, metadata_release) = group_state_lock_hook::arm(community);
    let item = claim(&state, &tenant, channel).await;
    let handler = handler_signing_as(&state, login.url.clone()).await;
    let gate = async {
        metadata_arrived
            .await
            .expect("the metadata publisher arrives");
        let (admins_arrived, admins_release) = group_state_lock_hook::arm(community);
        metadata_release.notify_one();
        admins_arrived.await.expect("the admins publisher arrives");
        login.allow(&format!("&{channel_topic}")).await;
        admins_release.notify_one();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(handler.handle(&item), gate)
    })
    .await
    .expect("the first delivery finishes");
    assert!(matches!(outcome, Outcome::Retry { .. }), "{outcome:?}");
    let notices = state
        .db
        .channel_owner_grant_notices(Scope::Channel(community, channel), action_id)
        .await
        .expect("notice lookup")
        .expect("both notices stored");
    let heads = discovery_heads(&state, &tenant, channel).await;
    assert_eq!(
        drain().await,
        [
            (channel_topic.clone(), heads[1]),
            (channel_topic.clone(), heads[2]),
            (channel_topic.clone(), notices.channel.event.id),
            (global_topic, notices.receiver.event.id),
        ],
        "everything but the metadata reached Redis"
    );

    let item = claim(&state, &tenant, channel).await;
    assert!(matches!(
        handler_on(&state, redis_url()).await.handle(&item).await,
        Outcome::Done
    ));
    assert_eq!(
        drain().await,
        [(channel_topic, heads[0])],
        "the retry sends only the current metadata"
    );
    assert_eq!(discovery_heads(&state, &tenant, channel).await, heads);
}

/// A grant whose channel names a membership authority before the notices are
/// delivered, for the first time or again: the relay stores and publishes no
/// member list of its own, the authority's list stays the only one, and the
/// grant's notices still go out. The same request still returns its receipt
/// and a new one is refused.
async fn a_grant_then_an_authority(delivered_first: bool) {
    use futures_util::StreamExt as _;

    let state = with_flag(&state().await, true);
    let tenant = community(&state, "owner-grant-upgrade").await;
    let channel = ordinary_of(&state, &tenant).await;
    let receiver = Keys::generate().public_key();
    let receiver_bytes = receiver.to_bytes();
    state
        .db
        .ensure_user(Scope::Home(tenant.community()), &receiver_bytes)
        .await
        .expect("receiver user record");
    let scope = Scope::Channel(tenant.community(), channel.channel);
    let grant = |request_id: Uuid| {
        let input = OwnerGrantInput {
            request: GrantRequest {
                community_id: tenant.community(),
                request_id,
                actor_pubkey: &[0xa0; 32],
                receiver: &receiver_bytes,
                reason: None,
                channel: ChannelSelector::Id(channel.channel),
            },
            channel_id: channel.channel,
        };
        let db = state.db.clone();
        let scope = scope.clone();
        async move { db.grant_channel_owner(scope, &input).await.expect("grant") }
    };
    let request_id = Uuid::new_v4();
    let OwnerGrant::Granted(receipt) = grant(request_id).await else {
        panic!("the grant is refused");
    };
    let relay = state.relay_keypair.public_key();
    if delivered_first {
        // Redis is down, so the roster and the notices are stored and retried.
        let item = claim(&state, &tenant, channel.channel).await;
        let outcome = GrantNoticeHandler::new(state.clone()).handle(&item).await;
        assert!(matches!(outcome, Outcome::Retry { .. }), "{outcome:?}");
        let lists = lists_of(&state, &tenant, channel.channel).await;
        assert_eq!(lists.len(), 1, "the relay's list");
        assert_eq!(lists[0].0, relay.to_hex());
    }

    let service = Keys::generate();
    let owner = channel.creator.public_key().to_hex();
    let upgrade = list_signed(
        &tenant,
        &channel,
        &channel.creator,
        now() + 100,
        &[(&owner, "owner"), (&receiver.to_hex(), "owner")],
        naming(&service.public_key().to_hex()),
    );
    publish(&state, &tenant, &channel.creator, upgrade.clone())
        .await
        .expect("the owner's upgrade is accepted");

    let mut subscriber = redis::Client::open(redis_url())
        .expect("redis client")
        .get_async_pubsub()
        .await
        .expect("redis subscriber");
    subscriber
        .subscribe(&[
            format!("buzz:{}:channel:{}", tenant.community(), channel.channel),
            format!("buzz:{}:global", tenant.community()),
        ])
        .await
        .expect("subscribe");
    let mut heard = subscriber.into_on_message();

    let item = claim(&state, &tenant, channel.channel).await;
    let outcome = handler_signing_as(&state, redis_url())
        .await
        .handle(&item)
        .await;
    assert!(matches!(outcome, Outcome::Done), "{outcome:?}");

    let mut published = Vec::new();
    while let Ok(Some(message)) =
        tokio::time::timeout(Duration::from_millis(500), heard.next()).await
    {
        let payload: String = message.get_payload().expect("payload");
        published.push(nostr::Event::from_json(payload).expect("event"));
    }
    assert!(
        !published
            .iter()
            .any(|event| event.kind.as_u16() == 39002 && event.pubkey == relay),
        "no relay member list: {published:?}"
    );
    assert_eq!(
        lists_of(&state, &tenant, channel.channel).await,
        vec![(owner.clone(), upgrade.id.as_bytes().to_vec())],
        "the authority channel's only list"
    );
    let notices = state
        .db
        .channel_owner_grant_notices(scope.clone(), receipt.action_id)
        .await
        .expect("notice lookup")
        .expect("both notices stored");
    for stored in [&notices.channel, &notices.receiver] {
        assert!(
            published.iter().any(|event| event.id == stored.event.id),
            "a grant notice was not published: {published:?}"
        );
    }

    assert_eq!(grant(request_id).await, OwnerGrant::Replayed(receipt));
    assert_eq!(
        grant(Uuid::new_v4()).await,
        OwnerGrant::Refused(OwnerGrantRefusal::ChannelNotGrantable)
    );
}

/// Mutation: drop the authority return in `store_group_members_event`, or
/// keep the relay's list at upgrade (`retire_relay_member_list`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_notice_first_delivered_after_an_upgrade_publishes_no_relay_list() {
    a_grant_then_an_authority(false).await;
}

/// Mutation: keep the relay's list at upgrade (`retire_relay_member_list`)
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_notice_redelivered_after_an_upgrade_publishes_no_relay_list() {
    a_grant_then_an_authority(true).await;
}
