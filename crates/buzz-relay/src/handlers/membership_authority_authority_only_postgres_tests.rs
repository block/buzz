//! Postgres-backed tests for a key that is no community member but is the
//! named membership authority of a channel (NIP-MA): in a members-only
//! community it publishes that channel's member list and reads its kind:39000
//! and kind:39002, over a WebSocket (NIP-42 admission, EVENT, REQ, COUNT) and
//! the HTTP routes, and is let through nothing else.

use std::sync::Arc;

use buzz_core::TenantContext;
use nostr::{EventBuilder, Keys, Kind, Tag};
use uuid::Uuid;

use super::group_state_postgres_tests::{community, create_channel, state};
use super::ingest::{ingest_event, IngestAuth};
use super::membership_authority_list_postgres_tests::{list, now, Sealed};
use super::membership_authority_postgres_tests::with_flag;
use crate::connection::{AuthState, ConnectionState};
use crate::state::AppState;

/// `base` for a community that admits only roster members.
pub(super) fn members_only(base: &Arc<AppState>) -> Arc<AppState> {
    let mut state = (**base).clone();
    let mut config = (*state.config).clone();
    config.require_relay_membership = true;
    state.config = Arc::new(config);
    Arc::new(state)
}

/// A connection that has not authenticated, over `tenant`, and the receiver of
/// its frames.
pub(super) fn pending_conn(
    tenant: &TenantContext,
) -> (
    Arc<ConnectionState>,
    String,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    let challenge = format!("authority-only-{}", Uuid::new_v4());
    let (send_tx, send_rx) = tokio::sync::mpsc::channel(256);
    let (ctrl_tx, _ctrl_rx) = tokio::sync::mpsc::channel(4);
    let cancel = tokio_util::sync::CancellationToken::new();
    let conn = Arc::new(ConnectionState {
        refusal_budget: Default::default(),
        conn_id: Uuid::new_v4(),
        tenant: tenant.clone(),
        remote_addr: "127.0.0.1:1234".parse().expect("addr"),
        auth_state: std::sync::Mutex::new(AuthState::Pending {
            challenge: challenge.clone(),
            started_at: std::time::Instant::now(),
        }),
        subscriptions: Arc::new(tokio::sync::Mutex::new(Default::default())),
        send_tx,
        ctrl_tx,
        terminal_ctrl_tx: tokio::sync::mpsc::channel(1).0,
        cancel: cancel.clone(),
        backpressure_count: Arc::new(std::sync::atomic::AtomicU8::new(0)),
        grace_limit: 3,
        nip_fi_assertion: None,
        session_deadline: None,
        nip_fi_gate: crate::nip_fi_gate::SessionAdmissionGate::off_mode(cancel.clone()),
        community_control: crate::state::CommunityConnectionControl::new(cancel),
    });
    (conn, challenge, send_rx)
}

/// NIP-42 authenticate `keys` on a fresh connection to `tenant`: the
/// connection, whether it is authenticated, and its frames.
pub(super) async fn authenticate(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    keys: &Keys,
) -> (
    Arc<ConnectionState>,
    bool,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    let (conn, challenge, rx) = pending_conn(tenant);
    let relay_url = crate::api::bridge::nip42_expected_relay_url(&state.config.relay_url, tenant);
    let event = EventBuilder::new(Kind::Authentication, "")
        .tags([
            Tag::parse(["relay", &relay_url]).expect("relay tag"),
            Tag::parse(["challenge", &challenge]).expect("challenge tag"),
        ])
        .sign_with_keys(keys)
        .expect("sign auth");
    super::auth::handle_auth(event, Arc::clone(&conn), state.clone()).await;
    let authenticated = matches!(conn.auth_state_snapshot(), AuthState::Authenticated(_));
    (conn, authenticated, rx)
}

/// The ingest auth the relay builds for an authenticated connection.
pub(super) fn ws_auth(conn: &ConnectionState) -> IngestAuth {
    match conn.auth_state_snapshot() {
        AuthState::Authenticated(ctx) => IngestAuth::Nip42 {
            pubkey: ctx.pubkey,
            scopes: ctx.scopes.clone(),
            channel_ids: ctx.channel_ids.clone(),
            conn_id: conn.conn_id,
            issuer: None,
        },
        _ => panic!("not authenticated"),
    }
}

/// One REQ on `conn`: the ids it was served, or the reason it was closed.
pub(super) async fn req_on(
    state: &Arc<AppState>,
    conn: &Arc<ConnectionState>,
    rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    filter: serde_json::Value,
) -> Result<Vec<String>, String> {
    while rx.try_recv().is_ok() {}
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    super::req::handle_req(
        "authority".into(),
        vec![filter],
        vec![None],
        Arc::clone(conn),
        state.clone(),
    )
    .await;
    let mut ids = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("frame");
        match message[0].as_str() {
            Some("EVENT") => ids.push(message[2]["id"].as_str().expect("id").to_owned()),
            Some("EOSE") => {
                ids.sort();
                return Ok(ids);
            }
            Some("CLOSED") => return Err(message[2].as_str().unwrap_or_default().to_owned()),
            _ => {}
        }
    }
    Err("no EOSE".into())
}

/// One COUNT on `conn`: the count, or the reason it was closed.
pub(super) async fn count_on(
    state: &Arc<AppState>,
    conn: &Arc<ConnectionState>,
    rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    filter: serde_json::Value,
) -> Result<u64, String> {
    while rx.try_recv().is_ok() {}
    let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
    super::count::handle_count(
        "authority".into(),
        vec![filter],
        Arc::clone(conn),
        state.clone(),
    )
    .await;
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("frame");
        match message[0].as_str() {
            Some("COUNT") => return Ok(message[2]["count"].as_u64().expect("count")),
            Some("CLOSED") => return Err(message[2].as_str().unwrap_or_default().to_owned()),
            _ => {}
        }
    }
    Err("no COUNT".into())
}

/// Ingest `event` as the authenticated `conn`: the relay's `OK` message, or the
/// refusal.
pub(super) async fn publish_on(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    conn: &ConnectionState,
    event: nostr::Event,
) -> Result<String, String> {
    match ingest_event(state, tenant, event, ws_auth(conn)).await {
        Ok(result) if result.accepted => Ok(result.message),
        Ok(result) => Err(result.message),
        Err(error) => Err(format!("{error:?}")),
    }
}

/// A private channel (`visibility`) naming `authority`, created by `creator`.
pub(super) async fn authority_channel(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    creator: &Keys,
    authority: &Keys,
    visibility: &str,
) -> Sealed {
    let channel = create_channel(
        state,
        tenant,
        creator,
        &[
            &["visibility", visibility],
            &["membership_authority", &authority.public_key().to_hex()],
        ],
    )
    .await;
    Sealed {
        authority: authority.clone(),
        creator: creator.clone(),
        channel,
    }
}

async fn metadata_id(state: &AppState, tenant: &TenantContext, channel: Uuid) -> String {
    super::group_state_postgres_tests::metadata_event_id(state, tenant, channel).await
}

/// One artifact-sync REQ (`{"artifact":"current","#h":[..]}`) on `conn`: whether
/// it was served to EOSE, or the reason it was closed.
async fn sync_on(
    state: &Arc<AppState>,
    conn: &Arc<ConnectionState>,
    rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
    channel: Uuid,
) -> Result<(), String> {
    while rx.try_recv().is_ok() {}
    let raw =
        serde_json::json!(["REQ", "sync", {"artifact": "current", "#h": [channel.to_string()]}])
            .to_string();
    let crate::protocol::ClientMessage::ArtifactSync { sub_id, filter } =
        crate::protocol::ClientMessage::parse(&raw).expect("a sync REQ")
    else {
        panic!("not an artifact sync");
    };
    let owner = super::close::admit(&sub_id, conn).await.expect("admitted");
    let permit = state
        .handler_semaphore
        .clone()
        .try_acquire_owned()
        .expect("a handler slot");
    super::artifact_sync::handle_sync(
        sub_id,
        owner,
        filter,
        Arc::clone(conn),
        state.clone(),
        permit,
    )
    .await;
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("frame");
        match message[0].as_str() {
            Some("EOSE") => return Ok(()),
            Some("CLOSED") => return Err(message[2].as_str().unwrap_or_default().to_owned()),
            _ => {}
        }
    }
    Err("no EOSE".into())
}

/// A key admitted only as a named authority holds no scope a token or session
/// grants, so a gate that asks for one refuses it, and the grants are the only
/// way it reads. An artifact sync (`{"artifact":"current"}`), which checks only
/// `messages:read`, is refused on a channel it is not the authority of, an open
/// one a member reads, and on its own channel; a NIP-50 search for the kind it
/// may read finds nothing outside its grants; and a member's sync of the same
/// open channel is served, so the refusal is the scope and not the channel.
/// Mutation: put `messages:read` back into `authority_only_scopes` → the
/// artifact syncs are served (RED); make the REQ scope check pass every
/// authority-only principal's sync → the same (RED); drop the authority-only
/// exemption from the REQ scope check → its own 39000 read is refused (the
/// positive control in the first test, RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_only_principal_is_refused_every_read_outside_its_grants() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-scopes").await;
    let (creator, authority, other_authority, member) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &member.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .expect("a community member");
    let own = authority_channel(&state, &tenant, &creator, &authority, "open").await;
    let foreign_open = authority_channel(&state, &tenant, &creator, &other_authority, "open").await;

    let (conn, admitted, mut rx) = authenticate(&state, &tenant, &authority).await;
    assert!(admitted, "the non-member authority is admitted");
    for (channel, what) in [
        (foreign_open.channel, "an unrelated open channel"),
        (own.channel, "its own channel"),
    ] {
        assert_eq!(
            sync_on(&state, &conn, &mut rx, channel).await,
            Err("restricted: insufficient scope".into()),
            "artifact sync on {what}"
        );
    }
    // A search for the one kind it reads finds nothing beyond its grants.
    let found = req_on(
        &state,
        &conn,
        &mut rx,
        serde_json::json!({"search": "x", "kinds": [39000]}),
    )
    .await;
    assert!(
        matches!(&found, Ok(ids) if ids.is_empty()) || found.is_err(),
        "a search serves nothing: {found:?}"
    );

    let (member_conn, member_admitted, mut member_rx) =
        authenticate(&state, &tenant, &member).await;
    assert!(member_admitted);
    // (The test relay has no live bus, so a member's sync ends on "live
    // delivery unavailable", after the scope and channel checks it passed.)
    assert_ne!(
        sync_on(&state, &member_conn, &mut member_rx, foreign_open.channel).await,
        Err("restricted: insufficient scope".into()),
        "a member's sync of the same open channel passes the scope check"
    );
}

/// In a members-only community, a key that is no member but is a channel's
/// named authority is admitted over a WebSocket with the authority-only
/// scopes, publishes that channel's member list (open or private), and reads
/// its kind:39000 and kind:39002 over REQ and COUNT. It can't publish another
/// channel's list, another kind in its own channel (a message, an add), or read
/// another kind or another channel's lists; a non-member that is no authority is
/// refused at AUTH. A non-member authority its own list names a `writer` reads
/// the channel's metadata and not its list.
/// Mutation: drop the named-authority fallback from the AUTH handler → the
/// authority is refused (RED); drop the kind guard from ingest → the message
/// is accepted (RED); drop the read-kind guard from REQ or COUNT → the kind:9
/// read is served (RED); read every grant instead of the authority's channels
/// → another channel's list is served (RED); drop the `accessible_channels`
/// clear → the open channel's messages are served (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_non_member_authority_publishes_and_reads_only_its_own_channels_lists() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-ws").await;
    let (creator, authority, other_authority, stranger) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let private = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let open = authority_channel(&state, &tenant, &creator, &authority, "open").await;
    let foreign = authority_channel(&state, &tenant, &creator, &other_authority, "private").await;
    // An open channel of another authority, whose metadata and list anyone
    // with channel access reads, and a private one whose list removed this key
    // from the channel: neither is the authority's to read.
    let foreign_open = authority_channel(&state, &tenant, &creator, &other_authority, "open").await;
    let removed_from =
        authority_channel(&state, &tenant, &creator, &other_authority, "private").await;
    let hex = |k: &Keys| k.public_key().to_hex();
    let owner = Keys::generate();
    for (channel, members) in [
        (&foreign_open, vec![(hex(&owner), "owner")]),
        (
            &removed_from,
            vec![(hex(&owner), "owner"), (hex(&authority), "member")],
        ),
    ] {
        let pairs: Vec<(&str, &str)> = members.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        super::membership_authority_list_postgres_tests::publish(
            &state,
            &tenant,
            &other_authority,
            list(&tenant, channel, now() - 200, &pairs),
        )
        .await
        .expect("another authority's list");
    }
    super::membership_authority_list_postgres_tests::publish(
        &state,
        &tenant,
        &other_authority,
        list(
            &tenant,
            &removed_from,
            now() - 150,
            &[(&hex(&owner), "owner")],
        ),
    )
    .await
    .expect("the list that removes this key");

    // A non-member that is no authority is refused at AUTH.
    let (_, ok, _) = authenticate(&state, &tenant, &stranger).await;
    assert!(!ok, "a stranger is refused at AUTH");
    // The authority is admitted, and as nothing more.
    let (conn, ok, mut rx) = authenticate(&state, &tenant, &authority).await;
    assert!(ok, "the named authority is admitted");
    let AuthState::Authenticated(ctx) = conn.auth_state_snapshot() else {
        unreachable!()
    };
    assert!(crate::api::relay_members::is_authority_only(&ctx.scopes));
    assert!(ctx.channel_ids.is_none());

    // Publish: its own channels' lists, open and private.
    let t = now();
    for channel in [&private, &open] {
        let event = list(&tenant, channel, t - 100, &[(&hex(&owner), "owner")]);
        let result = publish_on(&state, &tenant, &conn, event).await;
        assert!(result.is_ok(), "its own list: {result:?}");
    }
    // Not another channel's list, though it signs one for it.
    let not_its = Sealed {
        authority: authority.clone(),
        creator: creator.clone(),
        channel: foreign.channel,
    };
    let event = list(&tenant, &not_its, t - 90, &[(&hex(&owner), "owner")]);
    let result = publish_on(&state, &tenant, &conn, event).await;
    assert!(result.is_err(), "another channel's list: {result:?}");
    // Not another kind in its own channel: a message, an add.
    for (kind, tags) in [
        (
            9u16,
            vec![vec!["h".to_string(), private.channel.to_string()]],
        ),
        (
            9000,
            vec![
                vec!["h".to_string(), open.channel.to_string()],
                vec!["p".to_string(), hex(&Keys::generate())],
            ],
        ),
    ] {
        let event = EventBuilder::new(Kind::Custom(kind), "x")
            .tags(
                tags.iter()
                    .map(|t| Tag::parse(t.iter().map(String::as_str)).expect("tag")),
            )
            .sign_with_keys(&authority)
            .expect("sign");
        let result = publish_on(&state, &tenant, &conn, event).await;
        assert!(
            result
                .as_ref()
                .is_err_and(|e| e.contains("not a relay member")),
            "kind {kind} must be refused as to any non-member: {result:?}"
        );
    }

    // Read: its own channels' metadata (private and open) and lists.
    let d = serde_json::json!([private.channel.to_string(), open.channel.to_string()]);
    let metadata = req_on(
        &state,
        &conn,
        &mut rx,
        serde_json::json!({"kinds": [39000], "#d": d}),
    )
    .await
    .expect("metadata");
    let mut expected = vec![
        metadata_id(&state, &tenant, private.channel).await,
        metadata_id(&state, &tenant, open.channel).await,
    ];
    expected.sort();
    assert_eq!(
        metadata, expected,
        "kind:39000 of a private and an open channel"
    );
    let lists = req_on(
        &state,
        &conn,
        &mut rx,
        serde_json::json!({"kinds": [39002], "#d": d}),
    )
    .await
    .expect("lists");
    assert_eq!(lists.len(), 2, "its two lists: {lists:?}");
    assert_eq!(
        count_on(
            &state,
            &conn,
            &mut rx,
            serde_json::json!({"kinds": [39002], "#d": d})
        )
        .await
        .expect("count"),
        2
    );
    // Not another channel's.
    let foreign_d = serde_json::json!([
        foreign.channel.to_string(),
        foreign_open.channel.to_string(),
        removed_from.channel.to_string()
    ]);
    for kinds in [39000, 39002] {
        assert_eq!(
            req_on(
                &state,
                &conn,
                &mut rx,
                serde_json::json!({"kinds": [kinds], "#d": foreign_d})
            )
            .await
            .expect("served"),
            Vec::<String>::new(),
            "another channel's kind:{kinds}"
        );
        assert_eq!(
            count_on(
                &state,
                &conn,
                &mut rx,
                serde_json::json!({"kinds": [kinds], "#d": foreign_d})
            )
            .await
            .expect("counted"),
            0
        );
    }
    // No other kind, alone or beside a readable one, and no kind-less read.
    for filter in [
        serde_json::json!({"kinds": [9], "#h": [open.channel.to_string()]}),
        serde_json::json!({"kinds": [39002, 9], "#d": d}),
        serde_json::json!({"#h": [open.channel.to_string()]}),
    ] {
        let served = req_on(&state, &conn, &mut rx, filter.clone()).await;
        assert!(
            served
                .as_ref()
                .is_err_and(|reason| reason.contains("allows plain reads")),
            "{filter}: {served:?}"
        );
        let counted = count_on(&state, &conn, &mut rx, filter.clone()).await;
        assert!(counted.is_err(), "{filter}: {counted:?}");
    }
    // Nor a search, though its kinds are the readable ones.
    let search = serde_json::json!({"kinds": [39002], "search": "x", "#d": d});
    let served = req_on(&state, &conn, &mut rx, search.clone()).await;
    assert!(
        served
            .as_ref()
            .is_err_and(|reason| reason.contains("allows plain reads")),
        "{search}: {served:?}"
    );
    assert!(count_on(&state, &conn, &mut rx, search).await.is_err());

    // Its own list names it a writer: it reads the channel's metadata, not its list.
    let writer_channel = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let event = list(
        &tenant,
        &writer_channel,
        t - 80,
        &[(&hex(&owner), "owner"), (&hex(&authority), "writer")],
    );
    let result = publish_on(&state, &tenant, &conn, event).await;
    assert!(result.is_ok(), "{result:?}");
    let w = serde_json::json!([writer_channel.channel.to_string()]);
    assert_eq!(
        req_on(
            &state,
            &conn,
            &mut rx,
            serde_json::json!({"kinds": [39002], "#d": w})
        )
        .await
        .expect("served"),
        Vec::<String>::new(),
        "a writer authority doesn't read its list"
    );
    assert_eq!(
        req_on(
            &state,
            &conn,
            &mut rx,
            serde_json::json!({"kinds": [39000], "#d": w})
        )
        .await
        .expect("served")
        .len(),
        1,
        "but its metadata"
    );
}

/// The HTTP routes admit the same key the same narrow way: the event, query
/// and count routes' gate (`enforce_relay_membership_or_authority`) admits a
/// member as itself, a non-member that is a channel's named authority as
/// restricted, and a stranger not at all; every other route's gate
/// (`enforce_relay_membership`) still refuses the authority. As restricted it
/// publishes its channel's list and reads its lists and metadata over `/query`
/// and `/count`, and is refused any other kind.
/// Mutation: make the or-authority gate ignore the named authority → the
/// admission row goes RED; let the plain gate admit it → the last row goes RED;
/// drop the raw-kind guard from `/query` or `/count` → the kind:9 read is
/// served → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_http_routes_admit_a_non_member_authority_the_same_narrow_way() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-http").await;
    let (creator, authority, stranger, member) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &member.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .expect("a community member");
    let channel = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let gate = |keys: &Keys| {
        let (state, tenant, key) = (state.clone(), tenant.clone(), keys.public_key().to_bytes());
        async move {
            crate::api::relay_members::enforce_relay_membership_or_authority(
                &state, &tenant, &key, None, None, None,
            )
            .await
        }
    };
    assert!(
        matches!(gate(&member).await, Ok((_, false))),
        "a member is itself"
    );
    assert!(
        matches!(gate(&authority).await, Ok((None, true))),
        "the authority is restricted"
    );
    assert!(gate(&stranger).await.is_err(), "a stranger is refused");
    let plain = crate::api::relay_members::enforce_relay_membership(
        &state,
        &tenant,
        &authority.public_key().to_bytes(),
        None,
        None,
        None,
    )
    .await;
    assert!(plain.is_err(), "every other route still refuses it");

    // Publish as restricted, then read it back.
    let owner = Keys::generate();
    let event = list(
        &tenant,
        &channel,
        now() - 100,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    let published = ingest_event(
        &state,
        &tenant,
        event,
        IngestAuth::Http {
            pubkey: authority.public_key(),
            scopes: crate::api::relay_members::authority_only_scopes(),
            auth_method: super::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        },
    )
    .await;
    assert!(published.is_ok_and(|r| r.accepted));
    let by_d = serde_json::json!([{"kinds": [39002], "#d": [channel.channel.to_string()]}]);
    let rows = crate::api::bridge::query_member_events_as_authority(
        &state,
        &tenant,
        authority.public_key(),
        &by_d,
    )
    .await
    .expect("/query");
    assert_eq!(rows.len(), 1, "its list");
    assert_eq!(
        crate::api::bridge::count_member_events_as_authority(
            &state,
            &tenant,
            authority.public_key(),
            &by_d,
        )
        .await
        .expect("/count"),
        1
    );
    let messages = serde_json::json!([{"kinds": [9], "#h": [channel.channel.to_string()]}]);
    assert!(crate::api::bridge::query_member_events_as_authority(
        &state,
        &tenant,
        authority.public_key(),
        &messages,
    )
    .await
    .is_err());
    assert!(crate::api::bridge::count_member_events_as_authority(
        &state,
        &tenant,
        authority.public_key(),
        &messages,
    )
    .await
    .is_err());
}

/// A community ban takes all of it away: a banned authority is refused at AUTH
/// and at the HTTP gate (the ban check runs for it as for a member, before the
/// exception can matter), and its publishes are refused. What it already
/// published stays in force.
/// Mutation: let the authority fallback skip the ban check (admit before it) →
/// the banned AUTH or HTTP admission goes RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_banned_authority_gets_none_of_it_and_its_list_stays() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-ban").await;
    let (creator, authority, owner) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let (conn, ok, _rx) = authenticate(&state, &tenant, &authority).await;
    assert!(ok);
    let t = now();
    let first = list(
        &tenant,
        &channel,
        t - 100,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    publish_on(&state, &tenant, &conn, first)
        .await
        .expect("published");
    let roster =
        super::membership_authority_list_postgres_tests::roster(&state, &tenant, channel.channel)
            .await;
    assert_eq!(roster.len(), 1);

    state
        .db
        .ban_community_member(
            buzz_db::Scope::Home(tenant.community()),
            &authority.public_key().to_bytes(),
            &creator.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban");
    state.invalidate_restrictions(&tenant);

    let (_, ok, _) = authenticate(&state, &tenant, &authority).await;
    assert!(!ok, "a banned authority is refused at AUTH");
    let http = crate::api::relay_members::enforce_relay_membership_or_authority(
        &state,
        &tenant,
        &authority.public_key().to_bytes(),
        None,
        None,
        None,
    )
    .await;
    assert!(http.is_err(), "and at the HTTP gate");
    let later = list(
        &tenant,
        &channel,
        t - 50,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    assert!(
        publish_on(&state, &tenant, &conn, later).await.is_err(),
        "and its publish is refused"
    );
    assert_eq!(
        super::membership_authority_list_postgres_tests::roster(&state, &tenant, channel.channel)
            .await,
        roster,
        "its published list stays in force"
    );
}

/// `base` for a community with the per-community pubkey allowlist on (and no
/// key on it).
fn with_allowlist(base: &Arc<AppState>) -> Arc<AppState> {
    let mut state = (**base).clone();
    let mut config = (*state.config).clone();
    config.pubkey_allowlist_enabled = true;
    state.config = Arc::new(config);
    Arc::new(state)
}

/// The `OK` frame text the relay sent while `conn` authenticated, if any.
fn auth_refusal(
    rx: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) -> Option<String> {
    while let Ok(frame) = rx.try_recv() {
        let axum::extract::ws::Message::Text(text) = frame else {
            continue;
        };
        let message: serde_json::Value = serde_json::from_str(&text).expect("frame");
        if message[0] == "OK" && message[2] == false {
            return message[3].as_str().map(str::to_owned);
        }
    }
    None
}

/// The pubkey allowlist is an admission rule of the community, which a named
/// membership authority skips (NIP-MA: its narrow access skips the admission
/// rules, not a ban). With the allowlist on and the key neither on it nor a
/// member, the authority is admitted with the authority-only scopes: it
/// publishes its channel's list and reads its metadata, and gets nothing else
/// (a message read or write in the channel is refused). A banned authority is
/// still refused at the ban gate, and a key that is no authority is refused by
/// the allowlist with the message it always got.
/// Mutation: drop the named-authority exception from the allowlist gate → the
/// authority is refused at AUTH (RED); take both ban checks off the AUTH path
/// (the ban gate and the final fence, each of which alone refuses it) → the
/// banned authority is admitted (RED); admit every key the allowlist denies →
/// the stranger is admitted (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_off_the_allowlist_is_admitted_authority_only_and_a_ban_still_refuses_it() {
    let state = with_allowlist(&members_only(&with_flag(&state().await, true)));
    let tenant = community(&state, "authority-only-allowlist").await;
    let (creator, authority, stranger, owner) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let channel = authority_channel(&state, &tenant, &creator, &authority, "private").await;

    // A key that is no authority is refused by the allowlist, as before.
    let (_, ok, mut rx) = authenticate(&state, &tenant, &stranger).await;
    assert!(!ok, "a stranger is refused");
    assert_eq!(
        auth_refusal(&mut rx).as_deref(),
        Some("auth-required: verification failed")
    );

    // The authority, on no list and in no roster, is admitted as nothing more.
    let (conn, ok, mut rx) = authenticate(&state, &tenant, &authority).await;
    assert!(ok, "the named authority is admitted past the allowlist");
    let AuthState::Authenticated(ctx) = conn.auth_state_snapshot() else {
        unreachable!()
    };
    assert!(crate::api::relay_members::is_authority_only(&ctx.scopes));
    assert!(ctx.channel_ids.is_none());
    let first = list(
        &tenant,
        &channel,
        now() - 100,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    publish_on(&state, &tenant, &conn, first)
        .await
        .expect("it publishes its channel's list");
    assert_eq!(
        req_on(
            &state,
            &conn,
            &mut rx,
            serde_json::json!({"kinds": [39000], "#d": [channel.channel.to_string()]})
        )
        .await
        .expect("its channel's metadata"),
        vec![metadata_id(&state, &tenant, channel.channel).await]
    );
    // Nothing else: not a message in the channel, to read or to write.
    let read = req_on(
        &state,
        &conn,
        &mut rx,
        serde_json::json!({"kinds": [9], "#h": [channel.channel.to_string()]}),
    )
    .await;
    assert!(
        read.as_ref().map_or(true, |ids| ids.is_empty()),
        "no messages are read: {read:?}"
    );
    let message = EventBuilder::new(Kind::Custom(9), "x")
        .tags([Tag::parse(["h", &channel.channel.to_string()]).expect("h tag")])
        .sign_with_keys(&authority)
        .expect("sign");
    assert!(
        publish_on(&state, &tenant, &conn, message).await.is_err(),
        "no message is written"
    );

    // A ban is not skipped.
    state
        .db
        .ban_community_member(
            buzz_db::Scope::Home(tenant.community()),
            &authority.public_key().to_bytes(),
            &creator.public_key().to_bytes(),
            None,
            None,
        )
        .await
        .expect("ban");
    state.invalidate_restrictions(&tenant);
    let (_, ok, _) = authenticate(&state, &tenant, &authority).await;
    assert!(!ok, "a banned authority is refused at the ban gate");
}

/// A key admitted only as a channel's named authority reads plain filters of
/// the kinds its grant covers, and nothing that dispatches by mode: a feed
/// (`feed_types`), a thread (`depth_limit`) and a search each run before the
/// grants are resolved and read the community's open channels, so they are
/// refused whatever kinds the filter names. The authority's own list and
/// metadata reads, with the standard filter fields and `consistency`, still
/// work; an ordinary member's feed and thread reads are unchanged.
/// Mutation: drop the plain-filter check from `authority_only_may_read_raw` /
/// `authority_only_may_read_filter` → the feed or thread read returns the open
/// channel's message, or is no longer refused (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_only_key_reads_plain_filters_only() {
    let state = with_flag(&state().await, true);
    let tenant = community(&state, "authority-only-plain").await;
    let (creator, authority, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let channel = authority_channel(&state, &tenant, &creator, &authority, "private").await;
    let owner = Keys::generate();
    let first = list(
        &tenant,
        &channel,
        now() - 100,
        &[(&owner.public_key().to_hex(), "owner")],
    );
    super::membership_authority_list_postgres_tests::publish(
        &state,
        &tenant,
        &authority,
        first.clone(),
    )
    .await
    .expect("its list");
    // An unrelated open channel with a message in it, which the authority has no
    // business reading.
    let open = create_channel(&state, &tenant, &member, &[&["visibility", "open"]]).await;
    let text = "unrelated open channel traffic";
    let message = EventBuilder::new(Kind::Custom(9), text)
        .tags([
            Tag::parse(["h", &open.to_string()]).expect("h tag"),
            Tag::parse(["p", &authority.public_key().to_hex()]).expect("p tag"),
        ])
        .sign_with_keys(&member)
        .expect("sign");
    let root = message.id.to_hex();
    super::membership_authority_list_postgres_tests::publish(&state, &tenant, &member, message)
        .await
        .expect("the message");

    let cid = channel.channel.to_string();
    let as_authority = |filter: serde_json::Value| {
        let (state, tenant, authority) = (state.clone(), tenant.clone(), authority.clone());
        async move {
            crate::api::bridge::query_member_events_as_authority(
                &state,
                &tenant,
                authority.public_key(),
                &serde_json::json!([filter]),
            )
            .await
        }
    };
    let counted = |filter: serde_json::Value| {
        let (state, tenant, authority) = (state.clone(), tenant.clone(), authority.clone());
        async move {
            crate::api::bridge::count_member_events_as_authority(
                &state,
                &tenant,
                authority.public_key(),
                &serde_json::json!([filter]),
            )
            .await
        }
    };
    for (what, filter) in [
        (
            "a feed",
            serde_json::json!({"kinds": [39002], "feed_types": ["mentions", "activity", "needs_action"]}),
        ),
        (
            "a thread",
            serde_json::json!({"kinds": [39002], "#e": [root], "depth_limit": 3}),
        ),
        (
            "a search",
            serde_json::json!({"kinds": [39002], "search": "unrelated"}),
        ),
    ] {
        match as_authority(filter.clone()).await {
            Err(status) => assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{what}"),
            Ok(rows) => panic!(
                "{what} is refused, not served: {}",
                serde_json::to_string(&rows).unwrap()
            ),
        }
        assert!(
            counted(filter).await.is_err(),
            "{what} is refused on /count"
        );
    }
    // The reads it does have still work.
    for filter in [
        serde_json::json!({"kinds": [39002], "#d": [cid], "limit": 1, "consistency": "strong"}),
        serde_json::json!({"kinds": [39000], "#d": [cid]}),
        serde_json::json!({"kinds": [39002], "#h": [cid], "since": 1, "until": now() + 60}),
    ] {
        let rows = as_authority(filter.clone()).await.expect("a plain read");
        assert_eq!(rows.len(), 1, "{filter}");
        assert_eq!(counted(filter.clone()).await.expect("count"), 1, "{filter}");
    }

    // An ordinary member's thread read is its own business.
    let thread = crate::api::bridge::query_member_events_as(
        &state,
        &tenant,
        member.public_key(),
        &serde_json::json!([{"kinds": [9], "#e": [root], "depth_limit": 3}]),
    )
    .await
    .expect("a member's thread read");
    let _ = (thread, first);
}

/// A `buzz-channel-name` lookup is a point read of any listed channel that asks
/// no grant, so it is not a plain read: an authority-only key is refused it on
/// REQ and COUNT, while a member of the community is answered.
/// Mutation: drop the marker check from `authority_only_may_read_filter`, or
/// dispatch the lookup above the gate in `handle_admitted_req` → the authority
/// is served an unrelated open channel's metadata (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_authority_only_key_cannot_look_up_a_channel_by_name() {
    let state = members_only(&with_flag(&state().await, true));
    let tenant = community(&state, "authority-only-name").await;
    let (creator, authority, member) = (Keys::generate(), Keys::generate(), Keys::generate());
    let _ = state
        .db
        .add_relay_member(
            buzz_db::Scope::Home(tenant.community()),
            &member.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .expect("a community member");
    authority_channel(&state, &tenant, &creator, &authority, "private").await;
    // An unrelated listed channel.
    let open = create_channel(&state, &tenant, &member, &[&["visibility", "open"]]).await;
    let name = format!("group-state-{}", open.simple());
    let by_name = serde_json::to_value(buzz_core::channel_lookup::filter(
        &name,
        state.relay_keypair.public_key(),
    ))
    .expect("filter");

    let (conn, authenticated, mut rx) = authenticate(&state, &tenant, &authority).await;
    assert!(authenticated, "admitted as the named authority");
    let refusal = Err(super::membership_authority::AUTHORITY_READS_PLAIN_ONLY.to_owned());
    assert_eq!(
        req_on(&state, &conn, &mut rx, by_name.clone()).await,
        refusal
    );
    assert_eq!(
        count_on(&state, &conn, &mut rx, by_name.clone())
            .await
            .map(|_| ()),
        refusal.map(|_: Vec<String>| ())
    );

    let (conn, authenticated, mut rx) = authenticate(&state, &tenant, &member).await;
    assert!(authenticated, "a community member");
    let found = req_on(&state, &conn, &mut rx, by_name)
        .await
        .expect("a member's lookup");
    assert_eq!(found.len(), 1);
}
