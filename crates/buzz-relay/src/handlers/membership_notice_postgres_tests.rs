//! Postgres-backed tests for the membership notices sent by a channel delete,
//! a moderation kick and a moderation DM: each notice reaches the member's
//! live subscription, and a channel-list read made on receipt already shows
//! the change. "On receipt" is enforced by `notice_barrier`, which parks the
//! producer at the notice while the test reads. A new DM message resurfaces
//! the DM for members who hid it, in the message's own commit.

use std::sync::Arc;

use buzz_core::kind::{
    KIND_DM_HIDE, KIND_DM_VISIBILITY, KIND_MEMBER_ADDED_NOTIFICATION,
    KIND_MEMBER_REMOVED_NOTIFICATION,
};
use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use tokio::sync::mpsc::Receiver;
use uuid::Uuid;

use super::group_state_postgres_tests::{create_channel, http_auth, test_conn};
use super::side_effects::notice_barrier;
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

async fn fixture() -> (Arc<AppState>, TenantContext) {
    let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
        .await
        .expect("local Postgres and Redis");
    let host = format!("membership-notices-{}.local", Uuid::new_v4().simple());
    let community = state
        .db
        .ensure_configured_community(&host)
        .await
        .expect("ensure community")
        .id;
    (state, TenantContext::resolved(community, &host))
}

async fn publish(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
    kind: u16,
    tags: &[&[&str]],
) {
    let tags: Vec<Tag> = tags
        .iter()
        .map(|tag| Tag::parse(tag.iter().copied()).unwrap())
        .collect();
    let event = EventBuilder::new(Kind::Custom(kind), "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign");
    let result = ingest_event(state, tenant, event, http_auth(keys))
        .await
        .unwrap_or_else(|error| panic!("ingest kind:{kind}: {error:?}"));
    assert!(result.accepted, "kind:{kind} refused: {}", result.message);
}

/// Register `reader` as a connected client holding the global notice
/// subscription clients send, and return its outbound frames.
fn subscribe_notices(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
) -> Receiver<axum::extract::ws::Message> {
    let filter = json!({
        "kinds": [KIND_MEMBER_ADDED_NOTIFICATION, KIND_MEMBER_REMOVED_NOTIFICATION],
        "#p": [reader.public_key().to_hex()],
    });
    subscribe(state, tenant, reader, filter, None)
}

/// Register `reader` as a connected client holding one live subscription to
/// `filter`, scoped to `channel` when its events are a channel's, and return
/// its outbound frames.
fn subscribe(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: Value,
    channel: Option<Uuid>,
) -> Receiver<axum::extract::ws::Message> {
    let conn_id = Uuid::new_v4();
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    state.conn_manager.register(
        conn_id,
        tx,
        tokio::sync::mpsc::channel(4).0,
        tokio::sync::mpsc::channel(1).0,
        None,
        tokio_util::sync::CancellationToken::new(),
        tenant.community(),
        Arc::new(std::sync::atomic::AtomicU8::new(0)),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
        3,
        crate::state::CommunityConnectionControl::new(tokio_util::sync::CancellationToken::new()),
    );
    state
        .conn_manager
        .set_authenticated_pubkey(conn_id, reader.public_key().to_bytes().to_vec());
    state.sub_registry.register_scoped(
        tenant.community(),
        conn_id,
        "live".into(),
        vec![serde_json::from_value(filter).expect("filter")],
        channel,
    );
    rx
}

/// The `(kind, h, id)` of every live notice delivered so far.
fn live_notices(rx: &mut Receiver<axum::extract::ws::Message>) -> Vec<(u64, String, String)> {
    let mut notices = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        if message[0] == "EVENT" {
            let event = &message[2];
            notices.push((
                event["kind"].as_u64().unwrap(),
                tag_values(event, "h").concat(),
                event["id"].as_str().unwrap().to_owned(),
            ));
        }
    }
    notices
}

fn notices(rx: &mut Receiver<axum::extract::ws::Message>) -> Vec<(u64, String)> {
    live_notices(rx)
        .into_iter()
        .map(|(kind, h, _)| (kind, h))
        .collect()
}

/// The notices delivered once at least one arrives, for notices sent off
/// the request path.
async fn next_notices(rx: &mut Receiver<axum::extract::ws::Message>) -> Vec<(u64, String)> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let delivered = notices(rx);
            if !delivered.is_empty() {
                return delivered;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no notice delivered")
}

fn tag_values(event: &Value, name: &str) -> Vec<String> {
    event["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tag| tag[0] == name)
        .map(|tag| tag[1].as_str().unwrap().to_owned())
        .collect()
}

/// The `name` tag values of the events a one-shot read as `reader` returns.
async fn read_tags(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
    filter: Value,
    name: &str,
) -> Vec<String> {
    let (conn, mut rx) = test_conn(tenant, reader);
    let filters: Vec<nostr::Filter> = serde_json::from_value(json!([filter])).unwrap();
    crate::handlers::req::handle_req("read".into(), filters, vec![None], conn, state.clone()).await;
    let mut values = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).expect("relay frame");
        match message[0].as_str() {
            Some("EVENT") => values.extend(tag_values(&message[2], name)),
            Some("EOSE") => return values,
            Some("CLOSED") => panic!("read refused: {message}"),
            _ => {}
        }
    }
    panic!("no EOSE");
}

/// A channel-list read as `reader`: the channels its 39002 discovery names,
/// as a client builds its sidebar.
async fn listed_channels(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    reader: &Keys,
) -> Vec<String> {
    let filter = json!({"kinds": [39002], "#p": [reader.public_key().to_hex()]});
    read_tags(state, tenant, reader, filter, "d").await
}

/// The DMs `reader`'s current NIP-DV snapshot hides from its sidebar, read
/// as a client does after its channel list refreshes.
async fn hidden_dms(state: &Arc<AppState>, tenant: &TenantContext, reader: &Keys) -> Vec<String> {
    let filter = json!({"kinds": [KIND_DM_VISIBILITY], "#p": [reader.public_key().to_hex()]});
    read_tags(state, tenant, reader, filter, "h").await
}

/// Wait for the producer to reach its next notice to the parked reader, run
/// `on_receipt` while it is held there, then let it continue. Returns the
/// notice's channel and what `on_receipt` saw.
pub(crate) async fn at_receipt<T>(
    barrier: &mut notice_barrier::Barrier,
    on_receipt: impl AsyncFnOnce(String) -> T,
) -> (String, T) {
    let (channel, release) =
        tokio::time::timeout(std::time::Duration::from_secs(10), barrier.next())
            .await
            .expect("producer reached no notice")
            .expect("barrier open");
    let seen = on_receipt(channel.to_string()).await;
    release.send(()).expect("producer waiting");
    (channel.to_string(), seen)
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn channel_delete_notifies_every_member_after_cleanup() {
    let (state, tenant) = fixture().await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let h = channel.to_string();
    publish(
        &state,
        &tenant,
        &owner,
        9000,
        &[&["h", &h], &["p", &member.public_key().to_hex()]],
    )
    .await;
    assert!(listed_channels(&state, &tenant, &member).await.contains(&h));
    let mut owner_rx = subscribe_notices(&state, &tenant, &owner);
    let mut member_rx = subscribe_notices(&state, &tenant, &member);
    let mut barrier = notice_barrier::install(&member.public_key().to_bytes());

    // The 9008 is accepted while the member's notice is still held, so the
    // notices are off the request path.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        publish(&state, &tenant, &owner, 9008, &[&["h", &h]]),
    )
    .await
    .expect("9008 OK waited on the held notice");
    assert!(
        notices(&mut member_rx).is_empty(),
        "notice delivered before the OK"
    );
    let (noticed, listed) = at_receipt(&mut barrier, async |_| {
        listed_channels(&state, &tenant, &member).await
    })
    .await;

    assert_eq!(noticed, h);
    assert!(!listed.contains(&h), "notice sent before discovery cleanup");
    for rx in [&mut owner_rx, &mut member_rx] {
        assert_eq!(
            next_notices(rx).await,
            vec![(KIND_MEMBER_REMOVED_NOTIFICATION as u64, h.clone())]
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn moderation_kick_notifies_the_kicked_member_after_cleanup() {
    let (state, tenant) = fixture().await;
    let owner = Keys::generate();
    let member = Keys::generate();
    let channel = create_channel(&state, &tenant, &owner, &[]).await;
    let h = channel.to_string();
    let member_bytes = member.public_key().to_bytes();
    publish(
        &state,
        &tenant,
        &owner,
        9000,
        &[&["h", &h], &["p", &member.public_key().to_hex()]],
    )
    .await;
    assert!(listed_channels(&state, &tenant, &member).await.contains(&h));
    let mut rx = subscribe_notices(&state, &tenant, &member);
    let mut barrier = notice_barrier::install(&member_bytes);

    // The kick mutation commits the removal; live effects follow.
    state
        .db
        .remove_member(
            tenant.community(),
            channel,
            &member_bytes,
            &owner.public_key().to_bytes(),
        )
        .await
        .expect("remove member");
    let effects = tokio::spawn({
        let (state, tenant) = (state.clone(), tenant.clone());
        async move {
            crate::handlers::side_effects::apply_kick_live_side_effects(
                &tenant,
                &state,
                channel,
                &member_bytes,
            )
            .await
        }
    });
    let (noticed, listed) = at_receipt(&mut barrier, async |_| {
        listed_channels(&state, &tenant, &member).await
    })
    .await;
    effects.await.expect("task").expect("kick live effects");

    assert_eq!(noticed, h);
    assert!(
        !listed.contains(&h),
        "notice sent before the roster refresh"
    );
    assert_eq!(
        notices(&mut rx),
        vec![(KIND_MEMBER_REMOVED_NOTIFICATION as u64, h.clone())]
    );
}

/// A recipient whose channel set is cached when its moderation DM is
/// created still finds the DM in the read its notice prompts.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn moderation_dm_notice_follows_a_cached_channel_list() {
    let (state, tenant) = fixture().await;
    let recipient = Keys::generate();
    let recipient_bytes = recipient.public_key().to_bytes();
    // Warm the recipient's cached channel set, as a recent REQ does.
    assert_eq!(
        listed_channels(&state, &tenant, &recipient).await,
        Vec::<String>::new()
    );
    let mut barrier = notice_barrier::install(&recipient_bytes);

    let deliver = tokio::spawn({
        let (state, tenant) = (state.clone(), tenant.clone());
        async move {
            crate::handlers::moderation_notices::send_moderation_notice(
                &tenant,
                &state,
                &recipient_bytes,
                crate::handlers::moderation_notices::ModerationNotice::ContentActioned {
                    action_id: Uuid::new_v4(),
                    public_reason: "spam".into(),
                },
                chrono::Utc::now(),
            )
            .await
        }
    });
    let (dm, listed) = at_receipt(&mut barrier, async |_| {
        listed_channels(&state, &tenant, &recipient).await
    })
    .await;
    deliver.await.expect("task").expect("notice");

    assert!(listed.contains(&dm), "notice sent before the cache drop");
}

/// A moderation DM resurfaces the DM, and on receipt of its notice the
/// channel list shows it and the NIP-DV snapshot no longer hides it. The
/// second delivery follows a real hide in the same (pinned) second and still
/// sends its own notice, so a client that only hears notices sees it return.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn moderation_dm_notifies_the_recipient_once_visible() {
    let (state, tenant) = fixture().await;
    let recipient = Keys::generate();
    let recipient_bytes = recipient.public_key().to_bytes();
    let mut rx = subscribe_notices(&state, &tenant, &recipient);
    let mut barrier = notice_barrier::install(&recipient_bytes);
    barrier.pin_created_at(nostr::Timestamp::now().as_secs());
    let deliver = || {
        let (state, tenant) = (state.clone(), tenant.clone());
        tokio::spawn(async move {
            crate::handlers::moderation_notices::send_moderation_notice(
                &tenant,
                &state,
                &recipient_bytes,
                crate::handlers::moderation_notices::ModerationNotice::ContentActioned {
                    action_id: Uuid::new_v4(),
                    public_reason: "spam".into(),
                },
                chrono::Utc::now(),
            )
            .await
        })
    };
    let on_receipt = async |dm: String| {
        (
            listed_channels(&state, &tenant, &recipient)
                .await
                .contains(&dm),
            hidden_dms(&state, &tenant, &recipient).await.contains(&dm),
        )
    };

    let first = deliver();
    let (dm, seen) = at_receipt(&mut barrier, on_receipt).await;
    first.await.expect("task").expect("first notice");
    assert_eq!(seen, (true, false), "listed and visible on receipt");
    let first_notice = live_notices(&mut rx);
    assert_eq!(first_notice.len(), 1, "{first_notice:?}");
    assert_eq!(
        (first_notice[0].0, &first_notice[0].1),
        (KIND_MEMBER_ADDED_NOTIFICATION as u64, &dm)
    );

    publish(
        &state,
        &tenant,
        &recipient,
        KIND_DM_HIDE as u16,
        &[&["h", &dm]],
    )
    .await;
    assert!(hidden_dms(&state, &tenant, &recipient).await.contains(&dm));

    let second = deliver();
    let (again, seen) = at_receipt(&mut barrier, on_receipt).await;
    second.await.expect("task").expect("second notice");
    assert_eq!(again, dm);
    assert_eq!(seen, (true, false), "listed and visible on receipt");
    let second_notice = live_notices(&mut rx);
    assert_eq!(
        second_notice.len(),
        1,
        "the second delivery's notice coalesced"
    );
    assert_eq!(
        (second_notice[0].0, &second_notice[0].1),
        (KIND_MEMBER_ADDED_NOTIFICATION as u64, &dm)
    );
    assert_ne!(second_notice[0].2, first_notice[0].2);
}

/// A new message from someone else resurfaces a DM its reader hid, in the
/// reader's NIP-DV snapshot. The reader's own message, and one addressed only
/// to agents, leave the hide alone.
/// The message commits with the snapshot: when the snapshot does not land,
/// neither is stored or delivered, and the resend is not taken as a
/// duplicate. A read made when the message fans out sees the DM.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn dm_message_from_someone_else_unhides_it() {
    dm_message_resurfaces_with_atomic_snapshot(false).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_dm_message_resurfaces_with_atomic_snapshot() {
    dm_message_resurfaces_with_atomic_snapshot(true).await;
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_message_is_refused_after_destination_membership_is_removed() {
    let (state, tenant) = fixture().await;
    let sender = Keys::generate();
    let channel = create_channel(&state, &tenant, &sender, &[]).await;
    let now = chrono::Utc::now().timestamp();
    let message = EventBuilder::new(Kind::Custom(9), "Only if I am still a member")
        .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
        .custom_created_at(nostr::Timestamp::from(now as u64))
        .sign_with_keys(&sender)
        .unwrap();
    let owner = sender.public_key().to_bytes();
    state
        .db
        .scheduled_mutate(
            tenant.community(),
            &owner,
            Uuid::new_v4(),
            None,
            Some(&serde_json::to_value(&message).unwrap()),
            now,
        )
        .await
        .unwrap();
    sqlx::query("UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3")
        .bind(tenant.community().as_uuid()).bind(channel).bind(owner.as_slice())
        .execute(state.db.pool()).await.unwrap();
    assert_eq!(
        crate::api::scheduled_messages::dispatch_due(&state)
            .await
            .unwrap(),
        0
    );
    let rows = state
        .db
        .scheduled_list(tenant.community(), &owner)
        .await
        .unwrap();
    assert_eq!(rows[0].status, "failed");
    assert!(rows[0]
        .error
        .as_deref()
        .is_some_and(|error| error.contains("access")));
    assert!(state
        .db
        .get_event_by_id(tenant.community(), message.id.as_bytes())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_delivery_holds_membership_through_channel_insert() {
    let (mut state, tenant) = fixture().await;
    Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config).require_relay_membership = true;
    let owner = Keys::generate();
    let sender = Keys::generate();
    let channel = state
        .db
        .create_channel(
            tenant.community(),
            "scheduled-membership-race",
            buzz_core::channel::ChannelType::Stream,
            buzz_core::channel::ChannelVisibility::Open,
            None,
            owner.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;
    let pubkey = sender.public_key().to_bytes();
    state
        .db
        .ensure_user(tenant.community(), &pubkey)
        .await
        .unwrap();
    let relay_member = sender.public_key().to_hex();
    let added = state
        .db
        .add_relay_member(
            tenant.community(),
            &relay_member,
            "member",
            None,
            &state.relay_keypair,
        )
        .await
        .unwrap();
    assert!(added.outcome);
    state
        .db
        .add_member(
            tenant.community(),
            channel,
            &pubkey,
            buzz_core::channel::MemberRole::Member,
            Some(owner.public_key().as_bytes()),
        )
        .await
        .unwrap();
    let message = queue_test_message(&state, &tenant, channel, &sender, &[]).await;
    let mut barrier = notice_barrier::install(message.id.as_bytes());
    let delivery = tokio::spawn({
        let state = state.clone();
        async move {
            crate::api::scheduled_messages::dispatch_due(&state)
                .await
                .unwrap()
        }
    });

    let (_, (removal,)) = at_receipt(&mut barrier, async |_| {
        // A role update and a removal must both wait for the same final relay
        // membership check. KEY SHARE, for example, lets role updates through.
        let error = sqlx::query(
            "SELECT 1 FROM relay_members WHERE community_id=$1 AND pubkey=$2 FOR NO KEY UPDATE NOWAIT",
        )
        .bind(tenant.community().as_uuid())
        .bind(&relay_member)
        .fetch_optional(state.db.pool())
        .await
        .unwrap_err();
        assert_eq!(
            error.as_database_error().and_then(|error| error.code()).as_deref(),
            Some("55P03")
        );
        let removal = tokio::spawn({
            let state = state.clone();
            let community = tenant.community();
            async move {
                state
                    .db
                    .remove_member(community, channel, &pubkey, &pubkey)
                    .await
                    .unwrap();
                assert!(
                    state
                        .db
                        .get_event_by_id(community, message.id.as_bytes())
                        .await
                        .unwrap()
                        .is_some(),
                    "the membership removal commits after delivery"
                );
            }
        });
        wait_for_membership_lock(&state, &tenant, &channel.to_string(), &removal).await;
        (removal,)
    })
    .await;
    assert_eq!(delivery.await.unwrap(), 1);
    removal.await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_thread_read_failure_retries_the_exact_event() {
    let (state, tenant) = fixture().await;
    let sender = Keys::generate();
    let channel = create_channel(&state, &tenant, &sender, &[]).await;
    let root = EventBuilder::new(Kind::Custom(9), "Thread root")
        .tags([Tag::parse(["h", &channel.to_string()]).unwrap()])
        .sign_with_keys(&sender)
        .unwrap();
    ingest_event(&state, &tenant, root.clone(), http_auth(&sender))
        .await
        .unwrap();
    let root_hex = root.id.to_hex();
    let reply = queue_test_message(
        &state,
        &tenant,
        channel,
        &sender,
        &[
            &["e", &root_hex, "", "root"],
            &["e", &root_hex, "", "reply"],
        ],
    )
    .await;

    let pool = state.db.pool();
    // Force the real ancestry read to fail while leaving queue and event
    // operations available. The Postgres lane gives this test its own database.
    sqlx::query("ALTER TABLE thread_metadata RENAME TO scheduled_test_thread_metadata")
        .execute(pool)
        .await
        .unwrap();
    let first = crate::api::scheduled_messages::dispatch_due(&state).await;
    sqlx::query("ALTER TABLE scheduled_test_thread_metadata RENAME TO thread_metadata")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(first.unwrap(), 0);
    let owner = sender.public_key().to_bytes();
    let rows = state
        .db
        .scheduled_list(tenant.community(), &owner)
        .await
        .unwrap();
    assert_eq!(rows[0].status, "scheduled");
    assert!(rows[0].error.is_some());
    let (attempts, delay): (i32, i64) = sqlx::query_as(
        "SELECT attempts,next_attempt_at-ceil(extract(epoch FROM updated_at))::bigint FROM scheduled_messages WHERE id=$1")
        .bind(rows[0].id).fetch_one(pool).await.unwrap();
    assert_eq!((attempts, delay), (1, 1));

    sqlx::query("UPDATE scheduled_messages SET next_attempt_at=1 WHERE id=$1")
        .bind(rows[0].id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        crate::api::scheduled_messages::dispatch_due(&state)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        state
            .db
            .get_event_by_id(tenant.community(), reply.id.as_bytes())
            .await
            .unwrap()
            .unwrap()
            .event,
        reply
    );
    let rows = state
        .db
        .scheduled_list(tenant.community(), &owner)
        .await
        .unwrap();
    assert_eq!((rows[0].status.as_str(), rows[0].revision), ("sent", 1));
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_ephemeral_reply_allows_the_ordinary_reply_to_commit_first() {
    use chrono::Utc;

    let (state, tenant) = fixture().await;
    let sender = Keys::generate();
    let community = tenant.community();
    let channel = state
        .db
        .create_channel(
            community,
            "scheduled-ephemeral-thread",
            buzz_core::channel::ChannelType::Stream,
            buzz_core::channel::ChannelVisibility::Open,
            None,
            sender.public_key().as_bytes(),
            Some(3600),
        )
        .await
        .unwrap()
        .id;
    let channel_hex = channel.to_string();
    let root = EventBuilder::new(Kind::Custom(9), "Ephemeral root")
        .tags([Tag::parse(["h", &channel_hex]).unwrap()])
        .sign_with_keys(&sender)
        .unwrap();
    ingest_event(&state, &tenant, root.clone(), http_auth(&sender))
        .await
        .unwrap();
    let root_hex = root.id.to_hex();
    let refs: &[&[&str]] = &[
        &["e", &root_hex, "", "root"],
        &["e", &root_hex, "", "reply"],
    ];
    let scheduled = queue_test_message(&state, &tenant, channel, &sender, refs).await;
    let ordinary = EventBuilder::new(Kind::Custom(9), "Ordinary reply")
        .tags(
            std::iter::once(Tag::parse(["h", &channel_hex]).unwrap()).chain(
                refs.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
            ),
        )
        .sign_with_keys(&sender)
        .unwrap();
    let ordinary_thread =
        super::ingest::resolve_nip10_thread_meta(community, &ordinary, channel, &state)
            .await
            .unwrap()
            .unwrap();
    let initial_deadline: chrono::DateTime<Utc> = sqlx::query_scalar(
        "UPDATE channels SET ttl_deadline=clock_timestamp()+interval '1 minute'
         WHERE community_id=$1 AND id=$2 RETURNING ttl_deadline",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .fetch_one(state.db.pool())
    .await
    .unwrap();

    // Park the ordinary production write after it holds the parent's counter
    // and before its admitted commit takes the channel TTL lock.
    let mut ordinary_tx = state
        .db
        .begin_event_write_transaction(community)
        .await
        .unwrap();
    let (_, inserted) = buzz_db::event::insert_event_with_thread_metadata_in_transaction(
        &mut ordinary_tx,
        &ordinary,
        Some(channel),
        Some(ordinary_thread.as_params()),
    )
    .await
    .unwrap();
    assert!(inserted);
    let mut barrier = notice_barrier::install(scheduled.id.as_bytes());
    let delivery = tokio::spawn({
        let state = state.clone();
        async move {
            crate::api::scheduled_messages::dispatch_due(&state)
                .await
                .unwrap()
        }
    });
    at_receipt(&mut barrier, async |_| {
        tokio::time::timeout(std::time::Duration::from_secs(3), ordinary_tx.commit())
            .await
            .expect("the scheduler must leave the ordinary TTL commit unblocked")
            .unwrap();
        let refreshed: chrono::DateTime<Utc> =
            sqlx::query_scalar("SELECT ttl_deadline FROM channels WHERE community_id=$1 AND id=$2")
                .bind(community.as_uuid())
                .bind(channel)
                .fetch_one(state.db.pool())
                .await
                .unwrap();
        assert!(refreshed > initial_deadline + chrono::Duration::minutes(30));
    })
    .await;
    assert_eq!(delivery.await.unwrap(), 1);
    for signed in [&ordinary, &scheduled] {
        assert_eq!(
            state
                .db
                .get_event_by_id(community, signed.id.as_bytes())
                .await
                .unwrap()
                .unwrap()
                .event,
            *signed,
        );
    }
    let thread = state
        .db
        .get_thread_metadata_by_event(community, root.id.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(thread.reply_count, 2);
}

#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn scheduled_role_read_failure_retries_the_exact_event() {
    let (state, tenant) = fixture().await;
    let sender = Keys::generate();
    let community = tenant.community();
    let owner = sender.public_key().to_bytes();
    let channel = create_channel(&state, &tenant, &sender, &[]).await;
    let message = queue_test_message(&state, &tenant, channel, &sender, &[]).await;
    assert!(state
        .is_member_cached(community, channel, &owner)
        .await
        .unwrap());

    // The real writer's SELECT of cm.role fails while membership remains.
    // This Postgres fixture is isolated from the serving database.
    let pool = state.db.pool();
    sqlx::query("ALTER TABLE channel_members RENAME COLUMN role TO test_paused_role")
        .execute(pool)
        .await
        .unwrap();
    let first = crate::api::scheduled_messages::dispatch_due(&state).await;
    sqlx::query("ALTER TABLE channel_members RENAME COLUMN test_paused_role TO role")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(first.unwrap(), 0);
    let pending = state.db.scheduled_list(community, &owner).await.unwrap();
    assert_eq!(
        (pending[0].status.as_str(), pending[0].revision),
        ("scheduled", 1)
    );
    assert!(pending[0].error.is_some());
    sqlx::query("UPDATE scheduled_messages SET next_attempt_at=1 WHERE community_id=$1 AND id=$2")
        .bind(community.as_uuid())
        .bind(pending[0].id)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        crate::api::scheduled_messages::dispatch_due(&state)
            .await
            .unwrap(),
        1
    );
    let delivered = state
        .db
        .get_event_by_id(community, message.id.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered.event, message);
    let sent = state.db.scheduled_list(community, &owner).await.unwrap();
    assert_eq!((sent[0].status.as_str(), sent[0].revision), ("sent", 1));
}

async fn queue_test_message(
    state: &AppState,
    tenant: &TenantContext,
    channel: Uuid,
    keys: &Keys,
    extra: &[&[&str]],
) -> nostr::Event {
    let now = chrono::Utc::now().timestamp();
    let event = EventBuilder::new(Kind::Custom(9), "Scheduled message")
        .tags(
            std::iter::once(Tag::parse(["h", &channel.to_string()]).unwrap()).chain(
                extra
                    .iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
            ),
        )
        .custom_created_at(nostr::Timestamp::from(now as u64))
        .sign_with_keys(keys)
        .unwrap();
    state
        .db
        .scheduled_mutate(
            tenant.community(),
            keys.public_key().as_bytes(),
            Uuid::new_v4(),
            None,
            Some(&serde_json::to_value(&event).unwrap()),
            now,
        )
        .await
        .unwrap();
    event
}

async fn dm_message_resurfaces_with_atomic_snapshot(scheduled: bool) {
    let (state, tenant) = fixture().await;
    let reader = Keys::generate();
    let sender = Keys::generate();
    let (dm, _) = state
        .db
        .open_dm(
            tenant.community(),
            &[
                &reader.public_key().to_bytes(),
                &sender.public_key().to_bytes(),
            ],
            &reader.public_key().to_bytes(),
            false,
            &|_: &str, _: &[u8]| Ok(()),
        )
        .await
        .expect("open dm");
    let dm = dm.id.to_string();
    // The `h` tags of the reader's snapshot, which must exist.
    let hidden = async || {
        let filter = json!({"kinds": [KIND_DM_VISIBILITY], "#p": [reader.public_key().to_hex()]});
        let snapshot = read_tags(&state, &tenant, &reader, filter.clone(), "d").await;
        assert_eq!(snapshot, [reader.public_key().to_hex()], "one snapshot");
        read_tags(&state, &tenant, &reader, filter, "h").await
    };
    publish(
        &state,
        &tenant,
        &reader,
        KIND_DM_HIDE as u16,
        &[&["h", &dm]],
    )
    .await;
    assert_eq!(hidden().await, std::slice::from_ref(&dm));

    publish(&state, &tenant, &reader, 9, &[&["h", &dm]]).await;
    assert_eq!(
        hidden().await,
        std::slice::from_ref(&dm),
        "the reader's own message keeps the DM hidden"
    );
    publish(
        &state,
        &tenant,
        &sender,
        9,
        &[&["h", &dm], &["audience", "agents"]],
    )
    .await;
    assert_eq!(
        hidden().await,
        std::slice::from_ref(&dm),
        "a message only for agents keeps the DM hidden"
    );

    let filter = json!({"kinds": [9], "#h": [dm]});
    let mut live = subscribe(&state, &tenant, &reader, filter, Some(dm.parse().unwrap()));
    let now = chrono::Utc::now().timestamp();
    let message = EventBuilder::new(Kind::Custom(9), "DM to resurface")
        .tags([Tag::parse(["h", dm.as_str()]).unwrap()])
        .custom_created_at(nostr::Timestamp::from(now as u64))
        .sign_with_keys(&sender)
        .expect("sign");
    let queue_id = Uuid::new_v4();
    let owner = sender.public_key().to_bytes();
    if scheduled {
        state
            .db
            .scheduled_mutate(
                tenant.community(),
                &owner,
                queue_id,
                None,
                Some(&serde_json::to_value(&message).unwrap()),
                now,
            )
            .await
            .expect("queue message");
    }
    let stored = async || {
        let filter = json!({"kinds": [9], "#h": [dm], "ids": [message.id.to_hex()]});
        read_tags(&state, &tenant, &reader, filter, "h").await
    };
    // The trigger skips the snapshot's insert, so the replacement reports it
    // did not land, as a lost race would.
    let refuse = format!("refuse_dm_snapshot_{}", Uuid::new_v4().simple());
    let pool = state.db.pool();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {refuse}() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RETURN NULL; END $$; \
         CREATE TRIGGER {refuse} BEFORE INSERT ON events FOR EACH ROW \
         WHEN (NEW.kind = {KIND_DM_VISIBILITY} AND NEW.d_tag = '{}') \
         EXECUTE FUNCTION {refuse}();",
        reader.public_key().to_hex()
    )))
    .execute(pool)
    .await
    .expect("install snapshot refusal");
    if scheduled {
        assert_eq!(
            crate::api::scheduled_messages::dispatch_due(&state)
                .await
                .unwrap(),
            0,
            "queue reported a message without its snapshot"
        );
        let pending = state
            .db
            .scheduled_list(tenant.community(), &owner)
            .await
            .unwrap();
        assert_eq!(pending[0].status, "scheduled");
        assert!(
            pending[0].error.is_some(),
            "snapshot failure must record a retry"
        );
    } else {
        let refused = ingest_event(&state, &tenant, message.clone(), http_auth(&sender)).await;
        assert!(refused.is_err(), "message accepted without its snapshot");
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER {refuse} ON events; DROP FUNCTION {refuse}();"
    )))
    .execute(pool)
    .await
    .expect("remove snapshot refusal");
    assert!(
        stored().await.is_empty(),
        "message stored without its snapshot"
    );
    assert_eq!(hidden().await, std::slice::from_ref(&dm));
    assert!(
        live_notices(&mut live).is_empty(),
        "refused message delivered"
    );

    // Park the resend at its fan-out and read as a client does on receipt.
    if scheduled {
        sqlx::query(
            "UPDATE scheduled_messages SET next_attempt_at=$3 WHERE community_id=$1 AND id=$2",
        )
        .bind(tenant.community().as_uuid())
        .bind(queue_id)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }
    let mut barrier = notice_barrier::install(&sender.public_key().to_bytes());
    let resend = tokio::spawn({
        let (state, tenant, message) = (state.clone(), tenant.clone(), message.clone());
        let auth = http_auth(&sender);
        async move {
            if scheduled {
                assert_eq!(
                    crate::api::scheduled_messages::dispatch_due(&state)
                        .await
                        .unwrap(),
                    1
                );
            } else {
                let resent = ingest_event(&state, &tenant, message, auth)
                    .await
                    .expect("resend");
                assert!(
                    resent.accepted && !resent.message.starts_with("duplicate"),
                    "resend refused: {}",
                    resent.message
                );
            }
        }
    });
    let (_, hidden_on_receipt) = at_receipt(&mut barrier, async |_| {
        if scheduled {
            let rows = state
                .db
                .scheduled_list(tenant.community(), &owner)
                .await
                .unwrap();
            assert_eq!(rows[0].status, "sent", "queue status committed with the DM");
        }
        hidden().await
    })
    .await;
    resend.await.expect("task");
    assert!(
        hidden_on_receipt.is_empty(),
        "someone else's message unhides the DM before it is delivered"
    );
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let delivered = live_notices(&mut live);
            if !delivered.is_empty() {
                return delivered;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("message not delivered");
    assert_eq!(
        delivered,
        [(9, dm.clone(), message.id.to_hex())],
        "the resend is delivered once"
    );
    assert_eq!(stored().await, std::slice::from_ref(&dm));
}

/// A hide racing a message from someone else lands wholly before or after it.
/// The message is parked after it read the DM as visible, holding the DM's
/// membership key shared; the hide waits on that key exclusively rather than
/// committing underneath it, so the hide is the later write and the reader's
/// snapshot ends up hiding the DM.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn dm_hide_racing_a_message_lands_after_it() {
    let (state, tenant) = fixture().await;
    let reader = Keys::generate();
    let sender = Keys::generate();
    let (dm, _) = state
        .db
        .open_dm(
            tenant.community(),
            &[
                &reader.public_key().to_bytes(),
                &sender.public_key().to_bytes(),
            ],
            &reader.public_key().to_bytes(),
            false,
            &|_: &str, _: &[u8]| Ok(()),
        )
        .await
        .expect("open dm");
    let dm = dm.id.to_string();
    let message = EventBuilder::new(Kind::Custom(9), "")
        .tags([Tag::parse(["h", dm.as_str()]).unwrap()])
        .sign_with_keys(&sender)
        .expect("sign");
    let mut barrier = notice_barrier::install(message.id.as_bytes());
    let send = tokio::spawn({
        let (state, tenant, message) = (state.clone(), tenant.clone(), message.clone());
        let auth = http_auth(&sender);
        async move { ingest_event(&state, &tenant, message, auth).await }
    });
    let (_, hide) = at_receipt(&mut barrier, async |_| {
        let hide = tokio::spawn({
            let (state, tenant, reader, dm) =
                (state.clone(), tenant.clone(), reader.clone(), dm.clone());
            async move {
                publish(
                    &state,
                    &tenant,
                    &reader,
                    KIND_DM_HIDE as u16,
                    &[&["h", &dm]],
                )
                .await
            }
        });
        // The hide must wait for the message's shared hold, exclusively, on
        // this DM's membership key, not commit underneath it.
        wait_for_membership_lock(&state, &tenant, &dm, &hide).await;
        // Released when this returns; the hide then follows the message.
        Some(hide)
    })
    .await;
    let sent = send.await.expect("task").expect("send");
    assert!(sent.accepted, "{}", sent.message);
    hide.expect("hide task").await.expect("hide");
    let filter = json!({"kinds": [KIND_DM_VISIBILITY], "#p": [reader.public_key().to_hex()]});
    let hidden = read_tags(&state, &tenant, &reader, filter, "h").await;
    assert_eq!(hidden, [dm], "the later hide is kept");
}

async fn wait_for_membership_lock<T>(
    state: &AppState,
    tenant: &TenantContext,
    channel: &str,
    task: &tokio::task::JoinHandle<T>,
) {
    let key = format!(
        "buzz_channel_membership:{}:{channel}",
        tenant.community().as_uuid()
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                     AND NOT granted AND mode = 'ExclusiveLock' \
                     AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                     AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0))",
                )
                .bind(&key)
                .fetch_one(state.db.pool())
                .await
                .expect("observe the membership mutation waiting");
                if waiting {
                    break;
                }
                assert!(!task.is_finished(), "membership changed before the message committed");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("membership mutation never waited on the message");
}
