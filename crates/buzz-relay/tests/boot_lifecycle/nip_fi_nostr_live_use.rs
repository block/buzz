//! Strict live use of a virtual grant on a pod that never hears the
//! revocation: the grant row alone must refuse the next use.
//!
//! ```text
//!  A ── management route commits ──▶ nip_fi_virtual_grants
//!  │                                        ▲ read on every use
//!  └─ PUBLISH buzz:nip-fi:disconnect ─▶ C   │
//!                       ╳ (ACL) ─────▶ B ───┘  held REQ, held EVENT, pending AUTH
//! ```

use std::time::Instant;

use super::*;

/// Allowance for the first rescan's 6 s jitter window, the withheld pod's
/// boot and the rescan itself.
const RESCAN_SLACK: Duration = Duration::from_secs(16);

/// Sockets on the withheld pod admitted under the grant about to be retired:
/// one per refusal, since a refused use may close its socket, and one idle
/// socket left for the poll to close.
struct Held {
    read: Socket,
    write: Socket,
    /// Upgraded with the evidence, so its generation is captured, but its
    /// AUTH is answered only after the commit.
    pending: (Socket, String),
    /// Never used after the commit, so only the poller's rescan can close it.
    idle: Socket,
    /// A NIP-OA agent admitted through the listed key: removing the key
    /// revokes it too, matched by its verified owner.
    agent: Socket,
    /// The same grant on the notified pod: proof the revocation was sent.
    notified: Socket,
    /// The agent on the notified pod: the disconnect path matches it by its
    /// verified owner.
    notified_agent: Socket,
}

async fn hold(withheld: &Relay, notified: &Relay, client: &Keys, agent: &Keys) -> Held {
    let evidence = self_evidence(client, A);
    let mut read = withheld.assert_admitted(A, client, &evidence).await;
    let mut write = withheld.assert_admitted(A, client, &evidence).await;
    // Write first: a later write would reach the read socket's open REQ and
    // look like noise on a pod that must stay silent.
    let ok = publish_note(&mut write, client).await;
    assert_eq!(
        ok[2], true,
        "held socket must write before the commit: {ok}"
    );
    assert_read_served(&mut read).await;
    let pending = withheld.ws_upgrade(A, &evidence).await.unwrap();
    let idle = withheld.assert_admitted(A, client, &evidence).await;
    let mut delegated = withheld
        .assert_admitted(A, agent, &agent_evidence(agent, client))
        .await;
    assert_read_served(&mut delegated).await;
    let notified_agent = notified
        .assert_admitted(A, agent, &agent_evidence(agent, client))
        .await;
    let notified = notified.assert_admitted(A, client, &evidence).await;
    Held {
        read,
        write,
        pending,
        idle,
        agent: delegated,
        notified,
        notified_agent,
    }
}

fn note(keys: &Keys) -> Event {
    EventBuilder::new(Kind::Metadata, "{}")
        .custom_created_at(Timestamp::now())
        .sign_with_keys(keys)
        .unwrap()
}

async fn publish_note(socket: &mut Socket, keys: &Keys) -> Value {
    let event = note(keys);
    let id = event.id.to_hex();
    send(socket, json!(["EVENT", event])).await;
    ws_frame(socket, |frame| frame[0] == "OK" && frame[1] == id).await
}

/// The notified pod closes the client's socket and the agent's, the agent
/// by its verified owner; the withheld pod's stay silent.
async fn assert_only_notified_pod_closed(held: &mut Held) {
    for (what, socket) in [
        ("notified client", &mut held.notified),
        ("notified agent", &mut held.notified_agent),
    ] {
        let mut denied = false;
        let close = tokio::time::timeout(TIMEOUT, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(frame))) => break frame,
                    Some(Ok(Message::Text(text))) => {
                        assert_eq!(
                            text.as_str(),
                            json!(["NOTICE", DENIED_NOTICE]).to_string(),
                            "{what}"
                        );
                        denied = true;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("{what}: {other:?}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}: the notified pod must close it"));
        assert!(denied, "{what}: closed without a denial frame");
        assert_eq!(
            close.map(|c| (c.code, c.reason.to_string())),
            Some((CloseCode::Policy, "authorization denied".into())),
            "{what}"
        );
    }
    for (what, socket) in [("client", &mut held.read), ("agent", &mut held.agent)] {
        let silent = tokio::time::timeout(Duration::from_millis(500), socket.next()).await;
        assert!(
            silent.is_err(),
            "withheld {what} heard the revocation: {silent:?}"
        );
    }
}

/// The next REQ and EVENT on the held sockets and the pending AUTH are each
/// refused, before the poller's first rescan. The pod heard no revocation,
/// so the refusal can only come from reading the grant on that use.
/// Returns the idle socket, which the poller must close later.
async fn assert_next_use_refused(
    held: Held,
    host: &str,
    client: &Keys,
    started: Instant,
) -> Socket {
    let Held {
        mut read,
        mut write,
        pending: (mut pending, challenge),
        idle,
        agent: mut delegated,
        ..
    } = held;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let req = json!(["REQ", &id, {"kinds": [0], "limit": 1}]);
    assert_use_refused(&mut read, req, "held REQ").await;
    let note = note(client);
    assert_use_refused(&mut write, json!(["EVENT", note]), "held EVENT").await;
    let id = uuid::Uuid::new_v4().simple().to_string();
    let req = json!(["REQ", &id, {"kinds": [0], "limit": 1}]);
    assert_use_refused(&mut delegated, req, "held agent REQ").await;
    let reply = ws_answer(&mut pending, &challenge, host, client).await;
    assert_eq!(reply, json!(["NOTICE", DENIED_NOTICE]), "pending AUTH");
    assert!(
        started.elapsed() < POLL_INTERVAL,
        "the rescan may have run; the probe proves nothing"
    );
    idle
}

/// Each idle socket hears nothing until the poller's first rescan can have
/// run, then closes with the NIP-FI denial; `current` holds the live grant
/// and survives the rescan. `started` precedes the withheld pod's boot, so
/// `started + POLL_INTERVAL` is no later than its first rescan, and the
/// rescan has run by `RESCAN_SLACK` after that. The deadline is absolute,
/// so the relay's 30 s Pings cannot extend it.
async fn assert_poll_closes_idle(
    idle: Vec<(&'static str, Socket)>,
    current: &mut Socket,
    started: Instant,
) {
    let first_rescan = tokio::time::Instant::from_std(started + POLL_INTERVAL);
    let deadline = first_rescan + RESCAN_SLACK;
    let closes = idle.into_iter().map(|(what, mut socket)| async move {
        let early = tokio::time::timeout_at(first_rescan, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => return other,
                }
            }
        })
        .await;
        assert!(early.is_err(), "{what}: closed before the poll: {early:?}");
        let mut denied = false;
        let closed = tokio::time::timeout_at(deadline, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Text(text))) => {
                        assert_eq!(
                            text.as_str(),
                            json!(["NOTICE", DENIED_NOTICE]).to_string(),
                            "{what}"
                        );
                        denied = true;
                    }
                    Some(Ok(Message::Close(Some(close)))) => {
                        assert_eq!(
                            (close.code, close.reason.as_str()),
                            (CloseCode::Policy, "authorization denied"),
                            "{what}"
                        );
                        assert!(denied, "{what}: closed without a denial frame");
                        return;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("{what}: {other:?}"),
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "{what}: the poll did not close it");
    });
    futures_util::future::join_all(closes).await;
    assert_read_served(current).await;
}

/// Sends one use on a socket the pod has been silent on since the commit and
/// requires a denial followed by the NIP-FI Policy close. The silence check
/// before the commit rules out a notification, and the poll deadline rules
/// out the rescan, so only the per-use grant read can produce this.
///
/// The relay queues the frame's own `CLOSED`/`OK` reply on the data channel
/// and then cancels, and the biased writer prefers cancellation, so today
/// the client sees only the terminal `NOTICE`. Only that `NOTICE` or this
/// frame's own denial (`CLOSED` for its subscription, `OK false` for its
/// event, each with the denial reason) is accepted; any other frame, or a
/// close without the `NOTICE`, fails.
async fn assert_use_refused(socket: &mut Socket, frame: Value, what: &str) {
    let reply = match frame[0].as_str() {
        Some("REQ") => json!(["CLOSED", frame[1], DENIED_NOTICE]),
        Some("EVENT") => json!(["OK", frame[1]["id"], false, DENIED_NOTICE]),
        _ => panic!("{what}: not a REQ or EVENT: {frame}"),
    };
    let notice = json!(["NOTICE", DENIED_NOTICE]);
    send(socket, frame).await;
    let mut denied = false;
    loop {
        let next = tokio::time::timeout(TIMEOUT, socket.next()).await;
        match next.unwrap_or_else(|_| panic!("{what}: no refusal within the deadline")) {
            Some(Ok(Message::Text(text))) => {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert!(
                    frame == notice || frame == reply,
                    "{what}: not the denial: {frame}"
                );
                denied |= frame == notice;
            }
            Some(Ok(Message::Close(Some(close)))) => {
                assert_eq!(
                    (close.code, close.reason.as_str()),
                    (CloseCode::Policy, "authorization denied"),
                    "{what}"
                );
                assert!(denied, "{what}: closed without a denial frame");
                return;
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => panic!("{what}: {other:?}"),
        }
    }
}

// FI-TRACE-VIRTUAL-LIVE-TRUST, strict live use [LiveTrustCurrent]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_pod_that_never_hears_the_revocation_refuses_the_next_use() {
    let redis_url = std::env::var("REDIS_URL").expect("test Redis URL");
    let login = WithheldLogin::create(&redis_url).await;
    let admin = Relay::start(VIRTUAL_ONLY);
    let notified = Relay::start(VIRTUAL_ONLY);
    // Before the withheld pod's poller starts its first interval.
    let started = Instant::now();
    let withheld = Relay::start_on(&login.url, VIRTUAL_ONLY);
    let community = seed(A, false).await;
    let neighbor_community = seed(B, false).await;
    let client = Keys::generate();
    let agent = Keys::generate();
    admin.set_enabled(&community, true).await;
    admin.set_enabled(&neighbor_community, true).await;
    admin.edit_key(&neighbor_community, ADD, &client).await;
    // The same key under another issuer, on the pod that hears every
    // revocation: no change to A may close it.
    let mut neighbor = notified
        .assert_admitted(B, &client, &self_evidence(&client, B))
        .await;
    let clock = Clock::new();
    let edit = |operation| {
        let event = edit_event_at(
            A,
            &community.owner,
            operation,
            &client,
            clock.next(operation),
        );
        let (admin, community) = (&admin, &community);
        async move { admin.assert_edit_applied(community, &event).await }
    };
    let evidence = || self_evidence(&client, A);

    let mut idle = Vec::new();

    // Removal, and removal followed by a re-add under a new generation.
    for regrant in [false, true] {
        edit(ADD).await;
        let captured = generation(&community, &client).await.unwrap();
        let mut held = hold(&withheld, &notified, &client, &agent).await;
        edit(REMOVE).await;
        assert_eq!(generation(&community, &client).await, None);
        assert_only_notified_pod_closed(&mut held).await;
        if regrant {
            edit(ADD).await;
            let current = generation(&community, &client).await.unwrap();
            println!("removed generation {captured}, regranted generation {current}");
            assert_ne!(current, captured);
            assert_late_revocation_spares(
                &notified,
                &client,
                &agent,
                captured,
                current,
                &mut neighbor,
            )
            .await;
        }
        let what = if regrant {
            "idle across re-add"
        } else {
            "idle across removal"
        };
        idle.push((
            what,
            assert_next_use_refused(held, A, &client, started).await,
        ));
        if regrant {
            let mut fresh = withheld.assert_admitted(A, &client, &evidence()).await;
            assert_read_served(&mut fresh).await;
        } else {
            withheld
                .assert_denied("removed", A, &client, &evidence(), Refusal::Evidence)
                .await;
        }
    }

    // Disablement, and disablement followed by re-enablement.
    let mut current = None;
    for reenable in [false, true] {
        let captured = generation(&community, &client).await.unwrap();
        let mut held = hold(&withheld, &notified, &client, &agent).await;
        admin.set_enabled(&community, false).await;
        assert_eq!(generation(&community, &client).await, None);
        assert_only_notified_pod_closed(&mut held).await;
        if reenable {
            admin.set_enabled(&community, true).await;
            let current = generation(&community, &client).await.unwrap();
            println!("disabled generation {captured}, re-enabled generation {current}");
            assert_ne!(current, captured);
        }
        let what = if reenable {
            "idle across re-enable"
        } else {
            "idle across disable"
        };
        idle.push((
            what,
            assert_next_use_refused(held, A, &client, started).await,
        ));
        if reenable {
            let mut fresh = withheld.assert_admitted(A, &client, &evidence()).await;
            assert_read_served(&mut fresh).await;
            current = Some(fresh);
        } else {
            withheld
                .assert_denied("disabled", A, &client, &evidence(), Refusal::Evidence)
                .await;
            admin.set_enabled(&community, true).await;
        }
    }

    // Closure follows on the poll, for every retired generation only.
    let mut current = current.expect("re-enabled session");
    assert_poll_closes_idle(idle, &mut current, started).await;
    assert_read_served(&mut neighbor).await;
}

/// A peer's revocation of `retired` delivered late, after the regrant, on
/// the pod that hears it: the fresh client and agent sessions carry the new
/// generation and stay served, and so does the same key under another issuer.
/// The same message for the current generation then closes both, so the
/// late one did reach the pod's disconnect path.
async fn assert_late_revocation_spares(
    notified: &Relay,
    client: &Keys,
    agent: &Keys,
    retired: i64,
    current: i64,
    neighbor: &mut Socket,
) {
    let mut fresh = notified
        .assert_admitted(A, client, &self_evidence(client, A))
        .await;
    let mut fresh_agent = notified
        .assert_admitted(A, agent, &agent_evidence(agent, client))
        .await;
    publish_revocation(client, retired).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A close would surface here as a non-EOSE frame and fail the read.
    for socket in [&mut fresh, &mut fresh_agent, &mut *neighbor] {
        assert_read_served(socket).await;
    }
    publish_revocation(client, current).await;
    for (what, socket) in [
        ("fresh client", &mut fresh),
        ("fresh agent", &mut fresh_agent),
    ] {
        let closed = tokio::time::timeout(TIMEOUT, async {
            loop {
                match socket.next().await {
                    Some(Ok(Message::Close(frame))) => return frame,
                    Some(Ok(_)) => {}
                    other => panic!("{what}: {other:?}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}: the current-generation revocation did not close it"));
        assert!(
            matches!(closed, Some(frame) if frame.code == CloseCode::Policy),
            "{what}"
        );
    }
    assert_read_served(neighbor).await;
}

/// Publish a virtual revocation as a peer pod would, on the existing channel.
async fn publish_revocation(client: &Keys, generation: i64) {
    let message = buzz_pubsub::NipFiDisconnect {
        issuer: buzz_auth::virtual_issuer_id(&format!("https://{A}")),
        pubkey_bytes: client.public_key().as_bytes().to_vec(),
        until_unix: 0,
        until_unix_nanos: 0,
        revoke_through: None,
        virtual_generation: Some(generation),
        virtual_through: None,
    };
    let redis_url = std::env::var("REDIS_URL").unwrap();
    let mut conn = redis::Client::open(redis_url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let heard: i64 = redis::cmd("PUBLISH")
        .arg(buzz_pubsub::conn_control::NIP_FI_DISCONNECT_CHANNEL)
        .arg(buzz_pubsub::conn_control::encode_nip_fi_disconnect(&message).unwrap())
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(heard >= 2, "the revocation reached {heard} pods");
}

// A failed first AUTH must neither persist the delegated owner nor evict
// an existing ownerless session of the same key.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn revoked_before_root_auth_leaves_agent_ownerless() {
    let relay = Relay::start(VIRTUAL_ONLY);
    let community = seed(A, false).await;
    let agent = Keys::generate();
    let owner = Keys::generate();
    relay.set_enabled(&community, true).await;
    relay.edit_key(&community, ADD, &agent).await;
    relay.edit_key(&community, ADD, &owner).await;
    let mut existing = relay
        .assert_admitted(A, &agent, &self_evidence(&agent, A))
        .await;
    assert_read_served(&mut existing).await;
    let database_url = std::env::var("DATABASE_URL").unwrap();
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let evidence = agent_evidence(&agent, &owner);
    let (mut pending, challenge) = relay.ws_upgrade(A, &evidence).await.unwrap();
    relay.edit_key(&community, REMOVE, &owner).await;
    assert_eq!(
        ws_answer(&mut pending, &challenge, A, &agent).await,
        json!(["NOTICE", DENIED_NOTICE])
    );
    let stored = db
        .get_agent_channel_policy(
            buzz_db::Scope::Home(community.id),
            agent.public_key().as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(
        stored.and_then(|(_, owner)| owner),
        None,
        "revoked grant linked an owner"
    );
    assert_read_served(&mut existing).await;
}
