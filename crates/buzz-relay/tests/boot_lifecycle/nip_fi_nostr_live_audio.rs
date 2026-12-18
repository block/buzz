//! Huddle audio on a pod that never hears the revocation: the grant row,
//! read before each media frame, must stop the removed key's next frame in
//! both directions.
//!
//! ```text
//!  admin ── 9038 commits ──▶ nip_fi_virtual_grants ◀── read per frame ──┐
//!    └─ PUBLISH disconnect ─▶ notified: idle audio closes, no frame     │
//!                    ╳ (ACL) ─▶ withheld: one huddle  ──────────────────┘
//!                               sender, listener + its agent, two controls
//! ```

use std::time::Instant;

use super::*;

const AUDIO_DENIAL: &str = r#"{"message":"restricted: authorization denied","type":"restricted"}"#;

async fn audio_upgrade(
    relay: &Relay,
    channel: uuid::Uuid,
    evidence: &[String],
) -> (Socket, String) {
    let mut request = format!("ws://{}/huddle/{channel}/audio", relay.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("host", A.parse().unwrap());
    for value in evidence {
        request
            .headers_mut()
            .append(EVIDENCE_HEADER, value.parse().unwrap());
    }
    let (mut socket, _) = tokio::time::timeout(TIMEOUT, connect_async(request))
        .await
        .expect("audio upgrade deadline")
        .expect("audio upgrade");
    let challenge = audio_text(&mut socket, "challenge").await["challenge"]
        .as_str()
        .unwrap()
        .to_owned();
    (socket, challenge)
}

async fn answer_audio(socket: &mut Socket, challenge: String, keys: &Keys) {
    let auth = EventBuilder::auth(challenge, format!("ws://{A}").parse().unwrap())
        .sign_with_keys(keys)
        .unwrap();
    let auth = json!({"type": "auth", "event": auth, "protocol_version": 1});
    send(socket, auth).await;
}

/// Joins `channel`'s huddle as `keys` with `evidence` and waits for `joined`.
async fn join(relay: &Relay, channel: uuid::Uuid, keys: &Keys, evidence: &[String]) -> Socket {
    let (mut socket, challenge) = audio_upgrade(relay, channel, evidence).await;
    answer_audio(&mut socket, challenge, keys).await;
    audio_text(&mut socket, "joined").await;
    socket
}

// A failed first AUTH must neither persist the delegated owner nor evict
// an existing ownerless session of the same key. Exercise both transports.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn revoked_before_root_auth_leaves_agent_ownerless() {
    revoked_before_auth(false).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn revoked_before_audio_auth_leaves_agent_ownerless() {
    revoked_before_auth(true).await;
}

async fn revoked_before_auth(audio: bool) {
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
    let channel = db
        .create_channel(
            buzz_db::Scope::Home(community.id),
            "huddle",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            community.owner.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;

    let evidence = agent_evidence(&agent, &owner);
    let (mut pending, challenge) = if audio {
        audio_upgrade(&relay, channel, &evidence).await
    } else {
        relay.ws_upgrade(A, &evidence).await.unwrap()
    };
    relay.edit_key(&community, REMOVE, &owner).await;
    if audio {
        answer_audio(&mut pending, challenge, &agent).await;
        assert_eq!(
            audio_text(&mut pending, "restricted").await["message"],
            DENIED_NOTICE
        );
    } else {
        assert_eq!(
            ws_answer(&mut pending, &challenge, A, &agent).await,
            json!(["NOTICE", DENIED_NOTICE])
        );
    }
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

async fn audio_text(socket: &mut Socket, kind: &str) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["type"] == kind {
                        return frame;
                    }
                    assert_ne!(frame["type"], "restricted", "awaiting {kind}: {frame}");
                    assert_ne!(frame["type"], "error", "awaiting {kind}: {frame}");
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("awaiting {kind}: {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} frame"))
}

/// The next frame other than a Ping or a roster change, if any arrives
/// within `wait`.
async fn next_frame(socket: &mut Socket, wait: Duration) -> Option<Message> {
    tokio::time::timeout(wait, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(text)))
                    if matches!(
                        serde_json::from_str::<Value>(&text).unwrap()["type"].as_str(),
                        Some("joined" | "left" | "roster")
                    ) => {}
                Some(Ok(frame)) => return frame,
                other => panic!("audio socket ended: {other:?}"),
            }
        }
    })
    .await
    .ok()
}

async fn speak(socket: &mut Socket, payload: &[u8]) {
    tokio::time::timeout(
        TIMEOUT,
        socket.send(Message::Binary(payload.to_vec().into())),
    )
    .await
    .expect("audio send deadline")
    .expect("audio send");
}

/// The next media frame is `payload`, after the v1 one-byte sender index.
async fn assert_hears(socket: &mut Socket, payload: &[u8], what: &str) {
    match next_frame(socket, TIMEOUT).await {
        Some(Message::Binary(frame)) => assert_eq!(&frame[1..], payload, "{what}"),
        other => panic!("{what}: expected media, got {other:?}"),
    }
}

async fn assert_silent(socket: &mut Socket, what: &str) {
    let heard = next_frame(socket, Duration::from_millis(500)).await;
    assert!(heard.is_none(), "{what}: {heard:?}");
}

/// The audio NIP-FI denial, then the Policy close, with no media first.
async fn assert_denied(socket: &mut Socket, what: &str) {
    match next_frame(socket, TIMEOUT).await {
        Some(Message::Text(text)) => assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            serde_json::from_str::<Value>(AUDIO_DENIAL).unwrap(),
            "{what}"
        ),
        other => panic!("{what}: expected the denial, got {other:?}"),
    }
    match next_frame(socket, TIMEOUT).await {
        Some(Message::Close(Some(close))) => assert_eq!(
            (close.code, close.reason.as_str()),
            (CloseCode::Policy, "authorization denied"),
            "{what}"
        ),
        other => panic!("{what}: expected the Policy close, got {other:?}"),
    }
}

// FI-TRACE-VIRTUAL-LIVE-TRUST, strict live use on huddle audio [LiveTrustCurrent]
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn a_pod_that_never_hears_the_revocation_stops_the_next_audio_frame() {
    let redis_url = std::env::var("REDIS_URL").expect("test Redis URL");
    let login = WithheldLogin::create(&redis_url).await;
    let admin = Relay::start(VIRTUAL_ONLY);
    let notified = Relay::start(VIRTUAL_ONLY);
    // Before the withheld pod's poller starts its first interval.
    let started = Instant::now();
    let withheld = Relay::start_on(&login.url, VIRTUAL_ONLY);
    let community = seed(A, false).await;
    admin.set_enabled(&community, true).await;

    let database_url = std::env::var("DATABASE_URL").unwrap();
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let channel = db
        .create_channel(
            buzz_db::Scope::Home(community.id),
            "huddle",
            buzz_db::channel::ChannelType::Stream,
            buzz_db::channel::ChannelVisibility::Open,
            None,
            community.owner.public_key().as_bytes(),
            None,
        )
        .await
        .unwrap()
        .id;

    let [sender, listener, agent, control, witness] = std::array::from_fn(|_| Keys::generate());
    let clock = Clock::new();
    let edit = |operation, key: &Keys| {
        let event = edit_event_at(A, &community.owner, operation, key, clock.next(operation));
        let (admin, community) = (&admin, &community);
        async move { admin.assert_edit_applied(community, &event).await }
    };
    for key in [&sender, &listener, &control, &witness] {
        edit(ADD, key).await;
    }
    for key in [&sender, &listener] {
        assert!(generation(&community, key).await.is_some());
    }

    // The notified pod's copies hear the revocation and close with no frame:
    // proof each removal was published.
    let mut notified_sender = join(&notified, channel, &sender, &self_evidence(&sender, A)).await;
    let mut notified_listener =
        join(&notified, channel, &listener, &self_evidence(&listener, A)).await;
    let mut s = join(&withheld, channel, &sender, &self_evidence(&sender, A)).await;
    let mut l = join(&withheld, channel, &listener, &self_evidence(&listener, A)).await;
    let mut agent_l = join(
        &withheld,
        channel,
        &agent,
        &agent_evidence(&agent, &listener),
    )
    .await;
    let mut c = join(&withheld, channel, &control, &self_evidence(&control, A)).await;
    let mut w = join(&withheld, channel, &witness, &self_evidence(&witness, A)).await;

    // Both directions carry media under the current grants.
    speak(&mut s, b"sender before").await;
    for (socket, what) in [
        (&mut l, "listener"),
        (&mut agent_l, "listener's agent"),
        (&mut c, "control"),
        (&mut w, "witness"),
    ] {
        assert_hears(socket, b"sender before", what).await;
    }
    speak(&mut c, b"control before").await;
    for (socket, what) in [
        (&mut s, "sender"),
        (&mut l, "listener"),
        (&mut w, "witness"),
    ] {
        assert_hears(socket, b"control before", what).await;
    }
    assert_hears(&mut agent_l, b"control before", "listener's agent").await;

    // Receive side: the listener's key goes, and with it the agent it admitted.
    edit(REMOVE, &listener).await;
    assert_eq!(generation(&community, &listener).await, None);
    assert_denied(&mut notified_listener, "notified listener").await;
    assert_silent(&mut notified_sender, "notified sender before its removal").await;
    for (socket, what) in [
        (&mut l, "withheld listener"),
        (&mut agent_l, "withheld agent"),
    ] {
        assert_silent(socket, &format!("{what} heard the revocation")).await;
    }
    speak(&mut c, b"control after").await;
    for (socket, what) in [
        (&mut l, "removed listener"),
        (&mut agent_l, "removed listener's agent"),
    ] {
        assert_denied(socket, what).await;
    }
    for (socket, what) in [(&mut s, "sender"), (&mut w, "witness")] {
        assert_hears(socket, b"control after", what).await;
    }

    // Send side: the sender's key goes; its next frame reaches nobody.
    edit(REMOVE, &sender).await;
    assert_eq!(generation(&community, &sender).await, None);
    assert_denied(&mut notified_sender, "notified sender").await;
    assert_silent(&mut s, "withheld sender heard the revocation").await;
    speak(&mut s, b"sender after").await;
    assert_denied(&mut s, "removed sender").await;
    assert!(
        started.elapsed() < POLL_INTERVAL,
        "the rescan may have run; the probe proves nothing"
    );
    // A forwarded frame would be queued before the next one.
    speak(&mut c, b"control last").await;
    assert_hears(
        &mut w,
        b"control last",
        "witness after the sender's removal",
    )
    .await;
}
