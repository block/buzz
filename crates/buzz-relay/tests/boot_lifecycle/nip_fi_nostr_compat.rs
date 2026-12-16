//! Regression coverage for existing relay lifecycle, scheduled sends, and
//! huddle audio on communities where the NIP-FI virtual allowlist is disabled
//! or enabled with no allowlisted keys.

use super::*;

const SCHEDULING: &[(&str, &str)] = &[
    ("BUZZ_SCHEDULED_SENDS_ACCEPTING", "true"),
    ("BUZZ_SCHEDULED_SENDS_ENABLED", "true"),
];

async fn nip11(relay: &Relay, host: &str) -> Value {
    let response = relay
        .http
        .get(format!("http://{}/", relay.addr))
        .header("host", host)
        .header("accept", "application/nostr+json")
        .send()
        .await
        .expect("NIP-11 GET");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "NIP-11 status for {host}"
    );
    response.json().await.expect("NIP-11 JSON")
}

async fn publish_ordinary(relay: &Relay, host: &str, author: &Keys, event: &Event) {
    let (status, body) = relay
        .http_post(
            host,
            author,
            &[],
            "/events",
            serde_json::to_string(event).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{host}: publish failed: {body}");
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["accepted"], true, "{host}: publish rejected: {body}");
}

async fn join_audio_ordinary(
    relay: &Relay,
    host: &str,
    channel: uuid::Uuid,
    keys: &Keys,
) -> Socket {
    let mut request = format!("ws://{}/huddle/{channel}/audio", relay.addr)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("host", host.parse().unwrap());
    let (mut socket, _) = tokio::time::timeout(TIMEOUT, connect_async(request))
        .await
        .expect("audio upgrade deadline")
        .expect("audio upgrade");
    let challenge = audio_text(&mut socket, "challenge").await["challenge"]
        .as_str()
        .unwrap()
        .to_owned();
    let auth = EventBuilder::auth(challenge, format!("ws://{host}").parse().unwrap())
        .sign_with_keys(keys)
        .unwrap();
    send(
        &mut socket,
        json!({"type": "auth", "event": auth, "protocol_version": 1}),
    )
    .await;
    audio_text(&mut socket, "joined").await;
    socket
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

async fn next_audio_frame(socket: &mut Socket, wait: Duration) -> Option<Message> {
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

async fn speak_audio(socket: &mut Socket, payload: &[u8]) {
    tokio::time::timeout(
        TIMEOUT,
        socket.send(Message::Binary(payload.to_vec().into())),
    )
    .await
    .expect("audio send deadline")
    .expect("audio send");
}

async fn assert_hears_audio(socket: &mut Socket, payload: &[u8], what: &str) {
    match next_audio_frame(socket, TIMEOUT).await {
        Some(Message::Binary(frame)) => assert_eq!(&frame[1..], payload, "{what}"),
        other => panic!("{what}: expected media, got {other:?}"),
    }
}

/// On a default-off relay, a disabled community and an enabled-empty community
/// expose identical NIP-11 documents, identical ordinary HTTP/WS behavior, and
/// live ordinary WebSocket sessions are unaffected by operator switch toggles.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn default_off_lifecycle_matches_across_disabled_and_enabled_empty() {
    let relay = Relay::start(&[]);
    let disabled = seed(DISABLED, false).await;
    let enabled_empty = seed(A, false).await;
    relay.set_enabled(&enabled_empty, true).await;

    let doc_disabled = nip11(&relay, DISABLED).await;
    let doc_enabled_empty = nip11(&relay, A).await;
    assert_eq!(doc_disabled["requires_nip_fi"], false);
    assert!(doc_disabled.get("federated_identity").is_none());
    assert_eq!(
        doc_disabled["read_state_snapshot"]["community_id"],
        disabled.id.as_uuid().to_string()
    );
    assert_eq!(
        doc_enabled_empty["read_state_snapshot"]["community_id"],
        enabled_empty.id.as_uuid().to_string()
    );
    let strip_community_id = |mut doc: Value| {
        doc["read_state_snapshot"]
            .as_object_mut()
            .unwrap()
            .remove("community_id");
        doc
    };
    assert_eq!(
        strip_community_id(doc_disabled.clone()),
        strip_community_id(doc_enabled_empty.clone()),
        "enabled-empty must not alter NIP-11 discovery"
    );

    let user = Keys::generate();
    let mut ws_sockets = Vec::new();
    for host in [DISABLED, A] {
        let mut ws = relay.assert_admitted(host, &user, &[]).await;

        let ws_note = EventBuilder::new(Kind::Custom(1), format!("ws-{host}"))
            .sign_with_keys(&user)
            .unwrap();
        let ws_id = ws_note.id.to_hex();
        send(&mut ws, json!(["EVENT", ws_note])).await;
        let ok = ws_frame(&mut ws, |frame| frame[0] == "OK" && frame[1] == ws_id).await;
        assert_eq!(ok[2], true, "{host}: WS EVENT accepted: {ok}");

        let http_note = EventBuilder::new(Kind::Custom(1), format!("http-{host}"))
            .sign_with_keys(&user)
            .unwrap();
        publish_ordinary(&relay, host, &user, &http_note).await;

        let (q_status, q_body) = relay
            .http_post(
                host,
                &user,
                &[],
                "/query",
                json!([{"kinds": [1], "authors": [user.public_key().to_hex()]}]).to_string(),
            )
            .await;
        assert_eq!(q_status, StatusCode::OK, "{host}: query: {q_body}");
        let events: Vec<Value> = serde_json::from_str(&q_body).unwrap();
        assert_eq!(events.len(), 2, "{host}: expected both notes: {q_body}");

        let (c_status, c_body) = relay
            .http_post(
                host,
                &user,
                &[],
                "/count",
                json!([{"kinds": [1], "authors": [user.public_key().to_hex()]}]).to_string(),
            )
            .await;
        assert_eq!(c_status, StatusCode::OK, "{host}: count: {c_body}");
        let count: Value = serde_json::from_str(&c_body).unwrap();
        assert_eq!(count["count"], 2, "{host}: count mismatch: {c_body}");

        ws_sockets.push((host, ws));
    }

    // Toggling the operator allowlist switch on either community must never
    // interrupt open ordinary sessions or alter NIP-11 discovery.
    relay.set_enabled(&enabled_empty, false).await;
    relay.set_enabled(&enabled_empty, true).await;
    relay.set_enabled(&disabled, true).await;
    relay.set_enabled(&disabled, false).await;

    assert_eq!(nip11(&relay, DISABLED).await, doc_disabled);
    assert_eq!(nip11(&relay, A).await, doc_enabled_empty);
    for (_, ws) in &mut ws_sockets {
        assert_read_served(ws).await;
    }
}

/// Ordinary (non-NIP-FI) scheduled sends — enqueue, edit, author-cancel, and
/// due release — behave identically on disabled and enabled-empty communities
/// and are unaffected by switch toggles or `cancel_ungranted_schedules`.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn ordinary_scheduled_sends_survive_disabled_enabled_empty_and_switch_toggles() {
    let relay = Relay::start(SCHEDULING);
    let disabled = seed(DISABLED, false).await;
    let enabled_empty = seed(A, false).await;
    relay.set_enabled(&enabled_empty, true).await;

    let database_url = std::env::var("DATABASE_URL").unwrap();
    let pool = sqlx::PgPool::connect(&database_url).await.unwrap();
    let db = buzz_db::Db::from_pool(pool.clone());

    let author = Keys::generate();
    let now = Timestamp::now().as_secs();
    let due = now + 8;

    let mut tracked = Vec::new();
    for community in [&disabled, &enabled_empty] {
        let host = community.host;
        let channel_id = uuid::Uuid::new_v4();
        let channel = channel_id.to_string();
        let create = EventBuilder::new(Kind::Custom(9007), "")
            .tags([tag(["h", &channel]), tag(["name", "compat-schedule"])])
            .sign_with_keys(&author)
            .unwrap();
        publish_ordinary(&relay, host, &author, &create).await;

        // Schedule #1: enqueue then edit (generation 1 -> 2).
        let keep_id = uuid::Uuid::new_v4().simple().to_string();
        let initial_msg = EventBuilder::new(Kind::Custom(9), format!("initial-{host}"))
            .tag(tag(["h", &channel]))
            .custom_created_at(Timestamp::from_secs(due))
            .sign_with_keys(&author)
            .unwrap();
        let initial_instr = EventBuilder::new(
            Kind::Custom(30360),
            serde_json::to_string(&initial_msg).unwrap(),
        )
        .custom_created_at(Timestamp::from_secs(now - 1))
        .tags([
            tag(["d", &keep_id]),
            tag(["not_before", &due.to_string()]),
            tag(["generation", "1"]),
        ])
        .sign_with_keys(&author)
        .unwrap();
        publish_ordinary(&relay, host, &author, &initial_instr).await;

        let edited_text = format!("edited-{host}");
        let edited_msg = EventBuilder::new(Kind::Custom(9), &edited_text)
            .tag(tag(["h", &channel]))
            .custom_created_at(Timestamp::from_secs(due))
            .sign_with_keys(&author)
            .unwrap();
        let edited_instr = EventBuilder::new(
            Kind::Custom(30360),
            serde_json::to_string(&edited_msg).unwrap(),
        )
        .custom_created_at(Timestamp::from_secs(now))
        .tags([
            tag(["d", &keep_id]),
            tag(["not_before", &due.to_string()]),
            tag(["generation", "2"]),
        ])
        .sign_with_keys(&author)
        .unwrap();
        publish_ordinary(&relay, host, &author, &edited_instr).await;

        // Schedule #2: enqueue then author-cancel.
        let cancel_id = uuid::Uuid::new_v4().simple().to_string();
        let cancel_msg = EventBuilder::new(Kind::Custom(9), format!("cancelled-{host}"))
            .tag(tag(["h", &channel]))
            .custom_created_at(Timestamp::from_secs(due))
            .sign_with_keys(&author)
            .unwrap();
        let cancel_enqueue = EventBuilder::new(
            Kind::Custom(30360),
            serde_json::to_string(&cancel_msg).unwrap(),
        )
        .custom_created_at(Timestamp::from_secs(now - 1))
        .tags([
            tag(["d", &cancel_id]),
            tag(["not_before", &due.to_string()]),
            tag(["generation", "1"]),
        ])
        .sign_with_keys(&author)
        .unwrap();
        publish_ordinary(&relay, host, &author, &cancel_enqueue).await;

        let cancel_instr = EventBuilder::new(Kind::Custom(30360), "")
            .custom_created_at(Timestamp::from_secs(now))
            .tags([tag(["d", &cancel_id]), tag(["generation", "2"])])
            .sign_with_keys(&author)
            .unwrap();
        publish_ordinary(&relay, host, &author, &cancel_instr).await;

        // Ordinary sends must not record a virtual grant generation.
        let stored_gen: Option<i64> = sqlx::query_scalar(
            "SELECT virtual_grant_generation FROM scheduled_sends
             WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
        )
        .bind(community.id.as_uuid())
        .bind(author.public_key().as_bytes().as_slice())
        .bind(&keep_id)
        .fetch_one(&pool)
        .await
        .expect("read pending ordinary schedule");
        assert_eq!(
            stored_gen, None,
            "{host}: ordinary send has no virtual grant"
        );

        tracked.push((
            community,
            channel,
            keep_id,
            edited_msg.id.to_hex(),
            cancel_id,
        ));
    }

    // Toggling the allowlist switch and sweeping ungranted virtual schedules
    // must never touch ordinary pending sends.
    relay.set_enabled(&enabled_empty, false).await;
    relay.set_enabled(&enabled_empty, true).await;
    relay.set_enabled(&disabled, true).await;
    relay.set_enabled(&disabled, false).await;
    let (cancelled, drained) = db
        .cancel_ungranted_schedules(i64::try_from(due).unwrap(), 100)
        .await
        .expect("cancel_ungranted_schedules");
    assert_eq!((cancelled, drained), (0, true));

    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let mut all_done = true;
            for (community, _, keep_id, _, cancel_id) in &tracked {
                for (schedule_id, expected_state) in [
                    (keep_id.as_str(), "sent"),
                    (cancel_id.as_str(), "author_cancelled"),
                ] {
                    let state: String = sqlx::query_scalar(
                        "SELECT state FROM scheduled_sends
                         WHERE community_id = $1 AND author = $2 AND schedule_id = $3",
                    )
                    .bind(community.id.as_uuid())
                    .bind(author.public_key().as_bytes().as_slice())
                    .bind(schedule_id)
                    .fetch_one(&pool)
                    .await
                    .expect("schedule state");
                    if state == "pending" {
                        all_done = false;
                    } else {
                        assert_eq!(
                            state, expected_state,
                            "{}: schedule {schedule_id}",
                            community.host
                        );
                    }
                }
            }
            if all_done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("ordinary schedules must settle");

    for (community, channel, _, expected_event_id, _) in &tracked {
        let (status, body) = relay
            .http_post(
                community.host,
                &author,
                &[],
                "/query",
                json!([{"kinds": [9], "#h": [channel]}]).to_string(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{}: query: {body}", community.host);
        let events: Vec<Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(
            events.len(),
            1,
            "{}: only edited send should publish: {body}",
            community.host
        );
        assert_eq!(
            events[0]["id"],
            Value::String(expected_event_id.clone()),
            "{}: published event id",
            community.host
        );
    }
}

/// Ordinary NIP-42 huddle audio joins and streams bidirectionally on both
/// disabled and enabled-empty communities, and survives operator allowlist
/// switch toggles without interruption while unlisted virtual evidence on
/// audio upgrade is still refused identically (403).
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn ordinary_huddle_audio_streams_identically_on_disabled_and_enabled_empty() {
    let relay = Relay::start(&[]);
    let disabled = seed(DISABLED, false).await;
    let enabled_empty = seed(A, false).await;
    relay.set_enabled(&enabled_empty, true).await;

    let database_url = std::env::var("DATABASE_URL").unwrap();
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let peer_a = Keys::generate();
    let peer_b = Keys::generate();

    let mut huddles = Vec::new();
    for community in [&disabled, &enabled_empty] {
        let channel = db
            .create_channel(
                buzz_db::Scope::Home(community.id),
                "compat-audio",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                community.owner.public_key().as_bytes(),
                None,
            )
            .await
            .unwrap()
            .id;
        let mut sock_a = join_audio_ordinary(&relay, community.host, channel, &peer_a).await;
        let mut sock_b = join_audio_ordinary(&relay, community.host, channel, &peer_b).await;

        speak_audio(&mut sock_a, b"before-a-to-b").await;
        assert_hears_audio(&mut sock_b, b"before-a-to-b", community.host).await;
        speak_audio(&mut sock_b, b"before-b-to-a").await;
        assert_hears_audio(&mut sock_a, b"before-b-to-a", community.host).await;

        huddles.push((community.host, channel, sock_a, sock_b));
    }

    // Toggling the allowlist switch must not interrupt ordinary audio sockets.
    relay.set_enabled(&enabled_empty, false).await;
    relay.set_enabled(&enabled_empty, true).await;
    relay.set_enabled(&disabled, true).await;
    relay.set_enabled(&disabled, false).await;

    // Unlisted virtual evidence on audio upgrade returns 403 on both disabled
    // and enabled-empty without affecting the open ordinary huddles.
    let stranger = Keys::generate();
    for (host, channel, sock_a, sock_b) in &mut huddles {
        let mut req = format!("ws://{}/huddle/{channel}/audio", relay.addr)
            .into_client_request()
            .unwrap();
        req.headers_mut().insert("host", host.parse().unwrap());
        req.headers_mut().insert(
            EVIDENCE_HEADER,
            self_evidence(&stranger, host)[0].parse().unwrap(),
        );
        match tokio::time::timeout(TIMEOUT, connect_async(req))
            .await
            .expect("stranger audio upgrade deadline")
        {
            Err(Error::Http(resp)) => assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{host}"),
            other => panic!("{host}: expected 403 for unlisted virtual audio, got {other:?}"),
        }

        speak_audio(sock_a, b"after-a-to-b").await;
        assert_hears_audio(sock_b, b"after-a-to-b", host).await;
        speak_audio(sock_b, b"after-b-to-a").await;
        assert_hears_audio(sock_a, b"after-b-to-a", host).await;
    }
}
