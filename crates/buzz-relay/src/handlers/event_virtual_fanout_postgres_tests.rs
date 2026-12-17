//! Outbound WebSocket fan-out virtual-grant gate tests: a revoked passive
//! subscriber receives no further events and is disconnected, and a database
//! read error fails closed for virtual recipients without disrupting ordinary
//! or JWT subscribers.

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
    session: NipFiSession,
) -> Subscriber {
    let keys = Keys::generate();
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
        NipFiSession::virtual_for_test("urn:buzz:nip-fi:allowlist:https://a.example.org", None, 7),
    );
    let jwt = register_subscriber(
        &state,
        community,
        channel,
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

/// After a missed disconnect notification, a passive virtual subscriber whose
/// grant was retired in shared storage receives no further private-channel
/// events on outbound fan-out and is disconnected with `AuthorizationDenied`,
/// while still-granted virtual and non-virtual subscribers keep receiving.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn outbound_fanout_blocks_and_disconnects_revoked_passive_virtual_subscriber() {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect test database");
    let state = crate::state::tests::test_state_with_database_pool(pool).await;
    let owner = Keys::generate();
    let host = format!("fi-fanout-{}.example.org", Uuid::new_v4().simple());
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
            scope.clone(),
            "private-fanout",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Private,
            None,
            owner.public_key().as_bytes(),
            None,
        )
        .await
        .expect("create private channel")
        .id;

    let now = chrono::Utc::now().timestamp() as u64;
    let edit = |key: &nostr::PublicKey, id: u8, add: bool| {
        let (state, scope, owner) = (Arc::clone(&state), scope.clone(), owner.clone());
        let key = *key;
        async move {
            let (_, outcome) = state
                .db
                .mutate_nip_fi_allowlist(
                    scope,
                    owner.public_key().as_bytes(),
                    key.as_bytes(),
                    &[id; 32],
                    now,
                    add,
                )
                .await
                .expect("allowlist edit");
            assert!(matches!(outcome, Applied { .. }), "edit applied");
        }
    };

    let revoked_keys = Keys::generate();
    let active_keys = Keys::generate();
    edit(&revoked_keys.public_key(), 1, true).await;
    edit(&active_keys.public_key(), 2, true).await;
    let g_revoked = state
        .db
        .nip_fi_virtual_grant(scope.clone(), revoked_keys.public_key().as_bytes())
        .await
        .unwrap()
        .unwrap();
    let g_active = state
        .db
        .nip_fi_virtual_grant(scope.clone(), active_keys.public_key().as_bytes())
        .await
        .unwrap()
        .unwrap();

    // Register all three as private-channel members and passive subscribers.
    let mut revoked = register_subscriber(
        &state,
        community.id,
        channel,
        NipFiSession::virtual_for_test(&issuer, None, g_revoked),
    );
    // Rebind authenticated pubkey to the granted keys so grant matches.
    state.conn_manager.set_authenticated_identity(
        revoked.conn_id,
        revoked_keys.public_key().to_bytes().to_vec(),
        Some(NipFiSession::virtual_for_test(&issuer, None, g_revoked)),
    );
    let mut active = register_subscriber(
        &state,
        community.id,
        channel,
        NipFiSession::virtual_for_test(&issuer, None, g_active),
    );
    state.conn_manager.set_authenticated_identity(
        active.conn_id,
        active_keys.public_key().to_bytes().to_vec(),
        Some(NipFiSession::virtual_for_test(&issuer, None, g_active)),
    );
    let mut jwt = register_subscriber(
        &state,
        community.id,
        channel,
        NipFiSession::new("https://idp.example.org", None),
    );

    for pk in [
        revoked_keys.public_key(),
        active_keys.public_key(),
        jwt.keys.public_key(),
    ] {
        state
            .db
            .add_member(
                Scope::Channel(community.id, channel),
                pk.as_bytes(),
                buzz_db::channel::MemberRole::Member,
                Some(owner.public_key().as_bytes()),
            )
            .await
            .expect("add member");
    }

    // Before removal: all three passive subscribers receive the event.
    let before = channel_note(&owner, channel, "before");
    deliver_pubsub_event(&state, community.id, &before, FanoutRoute::Channel).await;
    assert!(
        revoked.rx.try_recv().is_ok(),
        "revoked receives before removal"
    );
    assert!(
        active.rx.try_recv().is_ok(),
        "active receives before removal"
    );
    assert!(jwt.rx.try_recv().is_ok(), "jwt receives before removal");

    // Remove revoked_keys directly in Postgres with no disconnect signal.
    edit(&revoked_keys.public_key(), 3, false).await;

    let after = channel_note(&owner, channel, "after");
    deliver_pubsub_event(&state, community.id, &after, FanoutRoute::Channel).await;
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
