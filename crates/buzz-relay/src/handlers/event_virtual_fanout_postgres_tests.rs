//! Outbound WebSocket fan-out virtual-grant gate tests: a revoked passive
//! subscriber receives no further events and is disconnected, ordinary
//! delivery does not stall behind virtual grant reads, and a database read
//! error fails closed for virtual recipients without disrupting ordinary or
//! JWT subscribers.

use std::collections::HashMap;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;

use buzz_core::{CommunityId, StoredEvent};
use buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied;
use buzz_db::CreateCommunityWithOwnerResult::Created;
use buzz_db::Scope;
use nostr::{EventBuilder, Filter, Keys, Kind, Tag};
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::event::{deliver_pubsub_event, route_fanout_matches};
use crate::nip_fi_core::NipFiSession;
use crate::state::{AppState, CommunityConnectionControl, CommunityDisconnectReason};
use crate::subscription::{FanoutRoute, SubscriptionScope};

struct Subscriber {
    conn_id: Uuid,
    keys: Keys,
    rx: mpsc::Receiver<axum::extract::ws::Message>,
    cancel: CancellationToken,
    control: CommunityConnectionControl,
}

fn register_subscriber(
    state: &AppState,
    community: CommunityId,
    channel: Uuid,
    keys: Keys,
    session: NipFiSession,
) -> Subscriber {
    let conn_id = Uuid::new_v4();
    let (data_tx, rx) = mpsc::channel(8);
    let (ctrl_tx, _ctrl_rx) = mpsc::channel(8);
    let (terminal_tx, _terminal_rx) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    let control = CommunityConnectionControl::new(cancel.clone());
    state.conn_manager.register(
        conn_id,
        data_tx,
        ctrl_tx,
        terminal_tx,
        None,
        cancel.clone(),
        community,
        Arc::new(AtomicU8::new(0)),
        Arc::new(Mutex::new(HashMap::new())),
        3,
        control.clone(),
    );
    state.conn_manager.set_authenticated_identity(
        conn_id,
        keys.public_key().to_bytes().to_vec(),
        Some(session),
    );
    state.sub_registry.register_filters_scoped(
        community,
        conn_id,
        "sub-1".to_owned(),
        vec![(
            Filter::new().kind(Kind::Custom(9)),
            SubscriptionScope::channels([channel]),
        )],
    );
    Subscriber {
        conn_id,
        keys,
        rx,
        cancel,
        control,
    }
}

fn channel_note(author: &Keys, channel: Uuid, text: &str) -> StoredEvent {
    let ch = channel.to_string();
    let event = EventBuilder::new(Kind::Custom(9), text)
        .tag(Tag::parse(["h", &ch]).unwrap())
        .sign_with_keys(author)
        .unwrap();
    StoredEvent::new(event, Some(channel))
}

struct PgFanoutFixture {
    state: Arc<AppState>,
    community: CommunityId,
    channel: Uuid,
    owner: Keys,
    issuer: String,
    now: u64,
}

impl PgFanoutFixture {
    async fn new(prefix: &str) -> Self {
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect test database");
        let state = crate::state::tests::test_state_with_database_pool(pool).await;
        let owner = Keys::generate();
        let host = format!("{prefix}-{}.example.org", Uuid::new_v4().simple());
        let issuer = format!("urn:buzz:nip-fi:allowlist:https://{host}");
        let Created(community) = state
            .db
            .create_community_with_owner(
                Scope::Fleet,
                &host,
                &owner.public_key().to_hex(),
                &Keys::generate(),
            )
            .await
            .expect("create community")
            .outcome
        else {
            panic!("community created");
        };
        let scope = Scope::Home(community.id);
        state
            .db
            .set_nip_fi_allowlist_enabled(scope.clone(), &host, true)
            .await
            .expect("enable allowlist");
        let channel = state
            .db
            .create_channel(
                scope,
                prefix,
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Private,
                None,
                owner.public_key().as_bytes(),
                None,
            )
            .await
            .expect("create private channel")
            .id;
        Self {
            state,
            community: community.id,
            channel,
            owner,
            issuer,
            now: chrono::Utc::now().timestamp() as u64,
        }
    }

    async fn edit(&self, key: &nostr::PublicKey, id: u8, add: bool) {
        let (_, outcome) = self
            .state
            .db
            .mutate_nip_fi_allowlist(
                Scope::Home(self.community),
                self.owner.public_key().as_bytes(),
                key.as_bytes(),
                &[id; 32],
                self.now,
                add,
            )
            .await
            .expect("allowlist edit");
        assert!(matches!(outcome, Applied { .. }), "edit applied");
    }

    async fn grant(&self, key: &nostr::PublicKey) -> i64 {
        self.state
            .db
            .nip_fi_virtual_grant(Scope::Home(self.community), key.as_bytes())
            .await
            .unwrap()
            .unwrap()
    }

    async fn add_member_subscriber(&self, keys: Keys, session: NipFiSession) -> Subscriber {
        let sub = register_subscriber(&self.state, self.community, self.channel, keys, session);
        self.state
            .db
            .add_member(
                Scope::Channel(self.community, self.channel),
                sub.keys.public_key().as_bytes(),
                buzz_db::channel::MemberRole::Member,
                Some(self.owner.public_key().as_bytes()),
            )
            .await
            .expect("add member");
        sub
    }
}

/// On a database read failure during outbound fan-out, virtual subscribers
/// receive nothing (fail closed) while keeping their socket open, and
/// non-virtual subscribers still receive the event.
#[tokio::test]
async fn outbound_fanout_fails_closed_for_virtual_subscribers_on_db_error() {
    let state =
        crate::state::tests::test_state_with_unreachable_database_url("postgres://u@127.0.0.1:1/x")
            .await;
    let community = CommunityId::from_uuid(Uuid::from_u128(0x701));
    let channel = Uuid::new_v4();
    state
        .channel_visibility_cache
        .insert((community, channel), "open".to_owned());

    let virt = register_subscriber(
        &state,
        community,
        channel,
        Keys::generate(),
        NipFiSession::virtual_for_test("urn:buzz:nip-fi:allowlist:https://a.example.org", None, 7),
    );
    let jwt = register_subscriber(
        &state,
        community,
        channel,
        Keys::generate(),
        NipFiSession::new("https://idp.example.org", None),
    );

    let event = channel_note(&Keys::generate(), channel, "hello");
    let matches = state.sub_registry.fan_out_scoped(community, &event);
    assert_eq!(matches.len(), 2);

    let passed = route_fanout_matches(&state, community, &event, matches, None).await;
    assert_eq!(
        passed.iter().map(|m| m.conn_id()).collect::<Vec<_>>(),
        vec![jwt.conn_id],
        "virtual subscriber must be withheld on DB error while non-virtual still receives"
    );
    assert!(
        !virt.cancel.is_cancelled(),
        "transient DB failure must not close the virtual socket"
    );
}

/// When a virtual-grant database read stalls (long enough to trip
/// `multinode_fanout`'s delivery cutoff), ordinary and JWT subscribers must
/// already have received the event independently rather than stalling behind
/// virtual grant verification.
#[tokio::test]
async fn ordinary_subscriber_receives_event_even_when_virtual_grant_check_stalls() {
    let blackhole = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind blackhole tcp listener");
    let addr = blackhole.local_addr().expect("blackhole addr");
    let staller = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = blackhole.accept().await {
            held.push(stream);
        }
    });

    let url = format!("postgres://buzz@127.0.0.1:{}/stall", addr.port());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(std::time::Duration::from_secs(30))
        .connect_lazy(&url)
        .expect("lazy blackhole pool");
    let state = crate::state::tests::test_state_with_database_pool(pool).await;
    let community = CommunityId::from_uuid(Uuid::from_u128(0x702));
    let channel = Uuid::new_v4();
    state
        .channel_visibility_cache
        .insert((community, channel), "open".to_owned());

    let mut ordinary = register_subscriber(
        &state,
        community,
        channel,
        Keys::generate(),
        NipFiSession::new("https://idp.example.org", None),
    );
    let mut virt = register_subscriber(
        &state,
        community,
        channel,
        Keys::generate(),
        NipFiSession::virtual_for_test("urn:buzz:nip-fi:allowlist:https://a.example.org", None, 7),
    );

    let event = channel_note(&Keys::generate(), channel, "independent");
    let timed_out = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        deliver_pubsub_event(&state, community, &event, FanoutRoute::Channel),
    )
    .await;
    assert!(
        timed_out.is_err(),
        "virtual DB check must stall against the blackhole listener"
    );
    assert!(
        ordinary.rx.try_recv().is_ok(),
        "ordinary subscriber must receive the event without waiting on stalled virtual grant reads"
    );
    assert!(
        virt.rx.try_recv().is_err(),
        "stalled virtual subscriber must not receive an unverified event"
    );
    staller.abort();
}

/// After a missed disconnect notification, a passive virtual subscriber whose
/// grant was retired in shared storage receives no further private-channel
/// events on outbound fan-out and is disconnected with `AuthorizationDenied`,
/// while still-granted virtual and non-virtual subscribers keep receiving.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn outbound_fanout_blocks_and_disconnects_revoked_passive_virtual_subscriber() {
    let f = PgFanoutFixture::new("fi-fanout").await;
    let (revoked_keys, active_keys) = (Keys::generate(), Keys::generate());
    f.edit(&revoked_keys.public_key(), 1, true).await;
    f.edit(&active_keys.public_key(), 2, true).await;
    let g_revoked = f.grant(&revoked_keys.public_key()).await;
    let g_active = f.grant(&active_keys.public_key()).await;

    let mut revoked = f
        .add_member_subscriber(
            revoked_keys.clone(),
            NipFiSession::virtual_for_test(&f.issuer, None, g_revoked),
        )
        .await;
    let mut active = f
        .add_member_subscriber(
            active_keys,
            NipFiSession::virtual_for_test(&f.issuer, None, g_active),
        )
        .await;
    let mut jwt = f
        .add_member_subscriber(
            Keys::generate(),
            NipFiSession::new("https://idp.example.org", None),
        )
        .await;

    let before = channel_note(&f.owner, f.channel, "before");
    deliver_pubsub_event(&f.state, f.community, &before, FanoutRoute::Channel).await;
    assert!(
        revoked.rx.try_recv().is_ok(),
        "revoked receives before removal"
    );
    assert!(
        active.rx.try_recv().is_ok(),
        "active receives before removal"
    );
    assert!(jwt.rx.try_recv().is_ok(), "jwt receives before removal");

    f.edit(&revoked_keys.public_key(), 3, false).await;

    let after = channel_note(&f.owner, f.channel, "after");
    deliver_pubsub_event(&f.state, f.community, &after, FanoutRoute::Channel).await;
    assert!(
        revoked.rx.try_recv().is_err(),
        "revoked passive subscriber must not receive new private-channel events"
    );
    assert!(
        revoked.cancel.is_cancelled()
            && *revoked.control.disconnect_reason().borrow()
                == Some(CommunityDisconnectReason::AuthorizationDenied),
        "revoked passive subscriber must be disconnected as AuthorizationDenied"
    );
    assert!(
        active.rx.try_recv().is_ok(),
        "active virtual subscriber keeps receiving"
    );
    assert!(
        jwt.rx.try_recv().is_ok(),
        "non-virtual subscriber keeps receiving"
    );
    assert!(!active.cancel.is_cancelled());
    assert!(!jwt.cancel.is_cancelled());
}

/// Outbound fan-out batches virtual-grant checks across multiple sockets
/// sharing principals (including both Client and delegated Agent sockets per
/// owner), disconnecting both Client and Agent of a removed owner while
/// delivering to another owner's Client, Agent, and an ordinary subscriber.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn outbound_fanout_batches_multiple_virtual_sockets_on_one_grant() {
    let f = PgFanoutFixture::new("fi-fanout-batch").await;
    let (owner_a, agent_a, owner_b, agent_b) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    f.edit(&owner_a.public_key(), 1, true).await;
    f.edit(&owner_b.public_key(), 2, true).await;
    let g_a = f.grant(&owner_a.public_key()).await;
    let g_b = f.grant(&owner_b.public_key()).await;

    let mut client_a = f
        .add_member_subscriber(
            owner_a.clone(),
            NipFiSession::virtual_for_test(&f.issuer, None, g_a),
        )
        .await;
    let mut del_a = f
        .add_member_subscriber(
            agent_a,
            NipFiSession::virtual_for_test(&f.issuer, Some(owner_a.public_key().to_bytes()), g_a),
        )
        .await;
    let mut client_b = f
        .add_member_subscriber(
            owner_b.clone(),
            NipFiSession::virtual_for_test(&f.issuer, None, g_b),
        )
        .await;
    let mut del_b = f
        .add_member_subscriber(
            agent_b,
            NipFiSession::virtual_for_test(&f.issuer, Some(owner_b.public_key().to_bytes()), g_b),
        )
        .await;
    let mut ordinary = f
        .add_member_subscriber(
            Keys::generate(),
            NipFiSession::new("https://idp.example.org", None),
        )
        .await;

    let before = channel_note(&f.owner, f.channel, "before");
    deliver_pubsub_event(&f.state, f.community, &before, FanoutRoute::Channel).await;
    for sub in [
        &mut client_a,
        &mut del_a,
        &mut client_b,
        &mut del_b,
        &mut ordinary,
    ] {
        assert!(sub.rx.try_recv().is_ok(), "all five receive before removal");
    }

    f.edit(&owner_a.public_key(), 3, false).await;

    let after = channel_note(&f.owner, f.channel, "after");
    deliver_pubsub_event(&f.state, f.community, &after, FanoutRoute::Channel).await;
    for revoked_sub in [&mut client_a, &mut del_a] {
        assert!(revoked_sub.rx.try_recv().is_err());
        assert!(
            revoked_sub.cancel.is_cancelled()
                && *revoked_sub.control.disconnect_reason().borrow()
                    == Some(CommunityDisconnectReason::AuthorizationDenied)
        );
    }
    for kept_sub in [&mut client_b, &mut del_b, &mut ordinary] {
        assert!(kept_sub.rx.try_recv().is_ok());
        assert!(!kept_sub.cancel.is_cancelled());
    }
}
