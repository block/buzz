use super::*;
use crate::relay_client::NetworkRelayClient;
use tokio::time::{advance, pause, resume, timeout, Duration};

type Socket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn read(socket: &mut Socket) -> Value {
    serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap()
}

async fn send(ws: &mut Socket, frame: Value) {
    ws.send(Message::text(frame.to_string())).await.unwrap();
}

async fn custody(keys: &Keys, admissions: usize) -> (RemoteSigner, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let api = Router::new()
        .route("/sign-message", post(sign))
        .route("/sign-dm-open", post(sign_dm_open))
        .route(
            "/sign-relay-auth",
            post(move |state, request| {
                let allowed = calls.fetch_add(1, Ordering::SeqCst) < admissions;
                async move {
                    if allowed {
                        Ok(auth(state, request).await)
                    } else {
                        Err(axum::http::StatusCode::FORBIDDEN)
                    }
                }
            }),
        )
        .route(
            "/sign-join",
            post(
                |State(c): State<Custodian>, Json(request): Json<Value>| async move {
                    let channel: Uuid =
                        serde_json::from_value(request["channel_id"].clone()).unwrap();
                    let at = Timestamp::from_secs(request["created_at"].as_u64().unwrap());
                    assert_eq!(
                        request,
                        json!({
                            "agent_pubkey": c.keys.public_key(),
                            "channel_id": channel,
                            "created_at": at.as_secs()
                        })
                    );
                    let event = buzz_sdk::build_join(channel)
                        .unwrap()
                        .custom_created_at(at)
                        .sign_with_keys(&c.keys)
                        .unwrap();
                    Json(response(event))
                },
            ),
        )
        .with_state(Custodian {
            keys: keys.clone(),
            signs: Arc::default(),
        });
    let task = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    (RemoteSigner::new(base, false).unwrap(), task)
}

#[tokio::test]
async fn directed_delivery_counts_membership_and_submits_a_custodied_join() {
    let keys = Keys::generate();
    let agent = keys.public_key();
    let channel = Uuid::new_v4();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/events", relay.local_addr().unwrap())).unwrap();
    let (remote, server) = custody(&keys, 1).await;
    let author = Identity::Remote {
        agent,
        custodian: remote,
    };
    let client = NetworkRelayClient::new().unwrap();
    let peer = async {
        let mut ws = admit(&relay).await;
        let frame = read(&mut ws).await;
        assert_eq!(frame[0], "COUNT");
        assert_eq!(
            frame[2],
            json!({"kinds":[39002],"#d":[channel],"#p":[agent]})
        );
        ws.send(Message::text(
            json!(["COUNT", frame[1], {"count":0}]).to_string(),
        ))
        .await
        .unwrap();
        let frame = read(&mut ws).await;
        assert_eq!(frame[0], "EVENT");
        let join: Event = serde_json::from_value(frame[1].clone()).unwrap();
        join.verify().unwrap();
        assert_eq!(join.pubkey, agent);
        assert_eq!(join.kind.as_u16(), 9021);
        assert_eq!(
            join.tags.first().unwrap().as_slice(),
            ["h", &channel.to_string()]
        );
        ws.send(Message::text(json!(["OK", join.id, true, ""]).to_string()))
            .await
            .unwrap();
    };
    let gateway = async {
        assert!(!client
            .is_member(&url.join("/count").unwrap(), channel, agent, &author)
            .await
            .unwrap());
        let join = author.sign_join(channel, Timestamp::now()).await.unwrap();
        assert_eq!(
            client.submit(&url, &join, &author).await,
            SubmitResult::Accepted
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(peer, gateway);
    })
    .await
    .unwrap();
    server.abort();
}

fn membership_rosters(keys: &Keys, at: Timestamp, count: usize) -> Vec<(Event, Uuid)> {
    let agent = keys.public_key();
    let mut rosters: Vec<_> = (0..count)
        .map(|_| {
            let channel = Uuid::new_v4();
            let event = EventBuilder::new(Kind::Custom(39002), "")
                .tags([Tag::identifier(channel.to_string()), Tag::public_key(agent)])
                .custom_created_at(at)
                .sign_with_keys(keys)
                .unwrap();
            (event, channel)
        })
        .collect();
    rosters.sort_by_key(|(event, _)| event.id);
    rosters
}

#[tokio::test]
async fn membership_pages_retry_a_missing_roster_before_loading_rules() {
    use crate::channel_subscriptions::{
        fixtures::test_head, ChannelSubscriptions, SubscriptionSource,
    };

    let keys = Keys::generate();
    let agent = keys.public_key();
    let at = Timestamp::now();
    let rosters = membership_rosters(&keys, at, 1_001);
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let (remote, server) = custody(&keys, 1).await;
    let source = ChannelSubscriptions::new(
        RelayScheme::HttpOnPort(port.try_into().unwrap()),
        Arc::new(GatewayKeySigner::configured(None, Some(remote))),
    );
    let peer = async {
        let mut ws = admit(&relay).await;
        for first_size in [1_000, 1_001] {
            let watch = read(&mut ws).await;
            assert_eq!(watch[2]["kinds"], json!([44100, 44101]));
            send(&mut ws, json!(["EOSE", watch[1]])).await;
            for size in [first_size, 1_001] {
                let mut page = json!({
                    "kinds": [39002], "#p": [agent],
                    "#t": ["stream", "forum", "dm", "workflow", "system"],
                    "limit": 1_000,
                });
                for batch in [&rosters[..1_000], &rosters[1_000..size]] {
                    let req = read(&mut ws).await;
                    assert_eq!(req, json!(["REQ", req[1], page]));
                    for (event, _) in batch {
                        ws.feed(Message::text(json!(["EVENT", req[1], event]).to_string()))
                            .await
                            .unwrap();
                    }
                    send(&mut ws, json!(["EOSE", req[1]])).await;
                    let close = json!(["CLOSE", req[1]]);
                    if size != first_size && batch.len() == 1 {
                        // The shared socket can sweep both subscriptions in either order.
                        let closed = [read(&mut ws).await, read(&mut ws).await];
                        assert!(closed.contains(&close));
                        assert!(closed.contains(&json!(["CLOSE", watch[1]])));
                    } else {
                        assert_eq!(read(&mut ws).await, close);
                    }
                    page["until"] = json!(at);
                    page["before_id"] = json!(rosters[999].0.id);
                }
            }
        }
        let mut channels: Vec<_> = rosters.iter().map(|(_, channel)| *channel).collect();
        channels.sort();
        let mut first = None;
        for chunk in channels.chunks(250) {
            let req = read(&mut ws).await;
            assert_eq!(req[2]["#h"], json!(chunk));
            if chunk.len() == 1 {
                let head = test_head(channels[0], agent, "true");
                send(&mut ws, json!(["EVENT", first, head])).await;
            }
            first.get_or_insert(req[1].clone());
            send(&mut ws, json!(["EOSE", req[1]])).await;
        }
        ws
    };
    timeout(Duration::from_secs(10), async {
        let (snapshot, _ws) =
            tokio::join!(source.snapshot("localhost", Uuid::nil(), Some(agent)), peer);
        assert_eq!(snapshot.unwrap().rules.rules().count(), 1);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn remote_watch_limit_leaves_room_for_membership_and_recovery() {
    use crate::channel_subscriptions::{ChannelSubscriptions, SubscriptionSource};

    let keys = Keys::generate();
    let agent = keys.public_key();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let scheme = RelayScheme::HttpOnPort(port.try_into().unwrap());
    let (remote, server) = custody(&keys, 1).await;
    let signer = Arc::new(GatewayKeySigner::configured(None, Some(remote)));
    let source = ChannelSubscriptions::new(scheme, signer.clone());
    let rosters = membership_rosters(&keys, Timestamp::now(), 15_501);
    let channel_id = rosters[0].1;
    let frames: Vec<_> = rosters
        .into_iter()
        .map(|(event, _)| event.as_json())
        .collect();
    let peer = async {
        let mut ws = admit(&relay).await;
        // Over the limit the gateway must drop the whole sync. On retry, one
        // fewer channel leaves room for both lookups on this same connection.
        for (size, scans) in [(15_501, 1), (15_500, 2)] {
            let watch = read(&mut ws).await;
            assert_eq!(watch[2]["kinds"], json!([44100, 44101]));
            send(&mut ws, json!(["EOSE", watch[1]])).await;
            for _ in 0..scans {
                for page in frames[..size].chunks(1_000) {
                    let req = read(&mut ws).await;
                    assert_eq!(req[2]["kinds"], json!([39002]));
                    for event in page {
                        ws.feed(Message::text(format!(r#"["EVENT",{},{event}]"#, req[1])))
                            .await
                            .unwrap();
                    }
                    send(&mut ws, json!(["EOSE", req[1]])).await;
                    assert_eq!(read(&mut ws).await[0], "CLOSE");
                }
            }
            if size == 15_501 {
                assert_eq!(read(&mut ws).await[0], "CLOSE");
            }
        }
        for _ in 0..62 {
            let req = read(&mut ws).await;
            assert_eq!(req[2]["#h"].as_array().unwrap().len(), 250);
            send(&mut ws, json!(["EOSE", req[1]])).await;
        }
        let count = read(&mut ws).await;
        assert_eq!(count[0], "COUNT");
        send(&mut ws, json!(["COUNT", count[1], {"count":1}])).await;
        let lookup = read(&mut ws).await;
        assert_eq!(lookup[2]["kinds"], json!([9, 40003]));
        send(&mut ws, json!(["EOSE", lookup[1]])).await;
        ws
    };
    let gateway = async {
        // Large scans can outlast one delivery's readiness timeout. The same
        // background sync continues while the next delivery waits.
        let snapshot = || source.snapshot("localhost", Uuid::nil(), Some(agent));
        let ready = match snapshot().await {
            Ok(ready) => ready,
            Err(SignerError::Unavailable(_)) => snapshot().await.unwrap(),
            Err(error) => panic!("{error}"),
        };
        let sender = Sender {
            store: Arc::new(MemoryStore::default()),
            client: Arc::new(NetworkRelayClient::new().unwrap()),
            signer,
            scheme,
            retry_max_age: chrono::Duration::hours(24),
            now: || t0() + RESTAMP_AFTER,
        };
        let message = ClaimedMessage {
            community_host: "localhost".into(),
            channel_id,
            required_author: Some(agent),
            ..claimed(1, Uuid::nil())
        };
        let author = sender.signer.identity(Some(agent)).await.unwrap();
        let url = relay_url(scheme, "localhost", "events").unwrap();
        sender
            .ensure_membership(&message, &url, agent, &author)
            .await
            .unwrap();
        assert!(matches!(
            sender.attempt(&message).await,
            ForwardOutcome::Restamp { .. }
        ));
        assert!(ready.is_current());
    };
    timeout(Duration::from_secs(20), async {
        tokio::join!(peer, gateway)
    })
    .await
    .unwrap();
    server.abort();
}

/// A single relay peer serves the real subscription source, two simultaneous
/// forwarder submissions and an ownership query. The rule changes before either
/// publish is acknowledged; the acknowledgements arrive in reverse wire order.
#[tokio::test]
async fn subscription_and_publishes_share_one_authenticated_socket() {
    use crate::channel_subscriptions::{
        fixtures::test_head, ChannelSubscriptions, SubscriptionSource,
    };

    let keys = Keys::generate();
    let agent = keys.public_key();
    let channel = Uuid::new_v4();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let url = Url::parse(&format!("http://localhost:{port}/events")).unwrap();
    let (remote, server) = custody(&keys, usize::MAX).await;
    let member = EventBuilder::new(Kind::Custom(39002), "")
        .tag(Tag::identifier(channel.to_string()))
        .sign_with_keys(&keys)
        .unwrap();
    let head = test_head(channel, agent, "true");
    let (done, finish) = tokio::sync::oneshot::channel();
    let peer = async move {
        let mut ws = admit(&relay).await;
        let mut rule_stream = None;
        let mut publishes = Vec::new();
        while let Some(frame) = ws.next().await {
            let frame: Value = serde_json::from_str(frame.unwrap().to_text().unwrap()).unwrap();
            let mut replies = Vec::new();
            match frame[0].as_str().unwrap() {
                "REQ" => {
                    let id = &frame[1];
                    let filter = &frame[2];
                    if filter["kinds"] == json!([39002]) {
                        replies.push(json!(["EVENT", id, member]));
                    } else if filter["artifact"] == "current" {
                        rule_stream = Some(id.clone());
                    }
                    replies.push(json!(["EOSE", id]));
                }
                "CLOSE" => {}
                "EVENT" => {
                    assert_eq!(frame[1]["kind"], 9);
                    publishes.push(frame[1].clone());
                    if publishes.len() == 2 {
                        replies.push(json!(["EVENT", rule_stream.as_ref().unwrap(), head]));
                        for event in publishes.iter().rev() {
                            let accepted = event["content"] == "accept";
                            replies.push(json!([
                                "OK",
                                event["id"],
                                accepted,
                                if accepted { "" } else { "blocked: denied" }
                            ]));
                        }
                    }
                }
                other => panic!("unexpected frame {other}"),
            }
            for reply in replies {
                ws.send(Message::text(reply.to_string())).await.unwrap();
            }
            if publishes.len() == 2 {
                finish.await.unwrap();
                assert!(timeout(Duration::from_millis(20), relay.accept())
                    .await
                    .is_err());
                return;
            }
        }
        panic!("shared connection closed early");
    };

    let gateway = async {
        let signer = Arc::new(GatewayKeySigner::configured(None, Some(remote)));
        let source = ChannelSubscriptions::new(
            RelayScheme::HttpOnPort(port.try_into().unwrap()),
            signer.clone(),
        );
        let snapshot = || source.snapshot("localhost", Uuid::nil(), Some(agent));
        let old = snapshot().await.unwrap();
        assert_eq!(old.rules.rules().count(), 0);
        let client = NetworkRelayClient::new().unwrap();
        let author = signer.identity(Some(agent)).await.unwrap();
        assert!(client
            .query_one(
                &url,
                json!({"kinds":[0],"authors":[agent],"limit":1}),
                &author
            )
            .await
            .unwrap()
            .is_none());
        let message = |text| {
            EventBuilder::new(Kind::Custom(9), text)
                .sign_with_keys(&keys)
                .unwrap()
        };
        let accept = message("accept");
        let refuse = message("refuse");
        let (accepted, rejected) = tokio::join!(
            client.submit(&url, &accept, &author),
            client.submit(&url, &refuse, &author)
        );
        assert_eq!(accepted, SubmitResult::Accepted);
        assert_eq!(rejected, SubmitResult::Rejected("blocked: denied".into()));
        loop {
            let current = snapshot().await.unwrap();
            if current.rules.rules().any(|rule| rule.channel == channel) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!old.is_current());
        done.send(()).unwrap();
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(peer, gateway);
    })
    .await
    .unwrap();
    server.abort();
}

/// Admit a source agent on a loopback peer, including its NIP-42 challenge.
pub(super) async fn admit(relay: &TcpListener) -> Socket {
    let (tcp, _) = relay.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    ws.send(Message::text(json!(["AUTH", "challenge"]).to_string()))
        .await
        .unwrap();
    let frame = read(&mut ws).await;
    assert_eq!(frame[0], "AUTH");
    ws.send(Message::text(
        json!(["OK", frame[1]["id"], true, ""]).to_string(),
    ))
    .await
    .unwrap();
    ws
}

#[tokio::test]
async fn cancelled_publish_reserves_id_until_fresh_admission() {
    let keys = Keys::generate();
    let event = EventBuilder::new(Kind::Custom(9), "retry")
        .sign_with_keys(&keys)
        .unwrap();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/events", relay.local_addr().unwrap())).unwrap();
    let (remote, server) = custody(&keys, usize::MAX).await;
    let author = Identity::Remote {
        agent: keys.public_key(),
        custodian: remote,
    };
    let client = NetworkRelayClient::new().unwrap();
    timeout(Duration::from_secs(40), async {
        // Drop the first caller after the signed event is on the wire.
        let mut first = Box::pin(client.submit(&url, &event, &author));
        let mut old = tokio::select! {
            _ = &mut first => panic!("unacknowledged event settled"),
            ws = async {
                let mut ws = admit(&relay).await;
                let frame = read(&mut ws).await;
                assert_eq!(frame, json!(["EVENT", event]));
                ws
            } => ws,
        };
        drop(first);
        assert!(matches!(
            client.submit(&url, &event, &author).await,
            SubmitResult::Retry(_)
        ));
        pause();
        advance(Duration::from_secs(
            buzz_ws_client::connection::PUBLISH_OK_TIMEOUT_SECS + 1,
        ))
        .await;
        resume();
        // No retransmission of this ID on a socket still owing its previous OK.
        assert!(old
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || frame.unwrap().is_close()));
        let peer = async {
            let mut fresh = admit(&relay).await;
            let frame = read(&mut fresh).await;
            assert_eq!(frame, json!(["EVENT", event]));
            fresh
                .send(Message::text(json!(["OK", event.id, true, ""]).to_string()))
                .await
                .unwrap();
        };
        let (_, result) = tokio::join!(peer, client.submit(&url, &event, &author));
        assert_eq!(result, SubmitResult::Accepted);
    })
    .await
    .unwrap();
    server.abort();
}

#[tokio::test]
async fn active_subscription_retires_for_fresh_custody_admission() {
    use crate::channel_subscriptions::REFRESH_INTERVAL;

    let keys = Keys::generate();
    let agent = keys.public_key();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", relay.local_addr().unwrap());
    let (remote, server) = custody(&keys, 1).await;
    // The relay never evicts the first socket. No assertion expiry drives rotation.
    let (mut ws, session) = timeout(Duration::from_secs(5), async {
        tokio::join!(admit(&relay), remote.session(&url, agent))
    })
    .await
    .unwrap();
    let mut session = session.unwrap();
    session
        .request("live", vec![json!({"kinds":[9]})])
        .await
        .unwrap();
    let frame = read(&mut ws).await;
    ws.send(Message::text(json!(["EOSE", frame[1]]).to_string()))
        .await
        .unwrap();
    session.next(Duration::from_secs(1)).await.unwrap();
    pause();
    advance(REFRESH_INTERVAL).await;
    resume();
    assert!(matches!(
        session.next(Duration::from_secs(1)).await,
        Err(buzz_ws_client::WsClientError::ConnectionClosed)
    ));
    let challenge = async {
        let (tcp, _) = relay.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        ws.send(Message::text(json!(["AUTH", "new"]).to_string()))
            .await
            .unwrap();
        let _ = ws.next().await;
    };
    let (_, denied) = timeout(Duration::from_secs(5), async {
        tokio::join!(challenge, remote.session(&url, agent))
    })
    .await
    .unwrap();
    assert!(denied.is_err());
    server.abort();
}

/// One forwarder batch can hold more publishes for an agent than the socket
/// keeps unacknowledged. The surplus waits for a slot instead of failing.
#[tokio::test]
async fn publishes_beyond_the_receipt_limit_wait_for_a_slot() {
    use crate::relay_ws::shared::CAPACITY;
    const BATCH: usize = 2 * CAPACITY + 1;

    let keys = Keys::generate();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/events", relay.local_addr().unwrap())).unwrap();
    let (remote, server) = custody(&keys, usize::MAX).await;
    let author = Identity::Remote {
        agent: keys.public_key(),
        custodian: remote,
    };
    let client = Arc::new(NetworkRelayClient::new().unwrap());
    // The relay answers only once a full window is unacknowledged.
    let peer = tokio::spawn(async move {
        let mut ws = admit(&relay).await;
        let mut seen = 0;
        while seen < BATCH {
            let mut window = Vec::new();
            while window.len() < CAPACITY.min(BATCH - seen) {
                let frame = read(&mut ws).await;
                assert_eq!(frame[0], "EVENT");
                window.push(frame[1]["id"].clone());
            }
            // Nothing more is sent until an acknowledgement frees a slot.
            assert!(timeout(Duration::from_millis(20), ws.next()).await.is_err());
            seen += window.len();
            for id in window {
                ws.send(Message::text(json!(["OK", id, true, ""]).to_string()))
                    .await
                    .unwrap();
            }
        }
    });
    let mut sends = tokio::task::JoinSet::new();
    for index in 0..BATCH {
        let (client, url, author) = (client.clone(), url.clone(), author.clone());
        let event = EventBuilder::new(Kind::Custom(9), index.to_string())
            .sign_with_keys(&keys)
            .unwrap();
        sends.spawn(async move { client.submit(&url, &event, &author).await });
    }
    timeout(Duration::from_secs(5), async {
        while let Some(result) = sends.join_next().await {
            assert_eq!(result.unwrap(), SubmitResult::Accepted);
        }
        peer.await.unwrap();
    })
    .await
    .unwrap();
    server.abort();
}

async fn sign_dm_open(State(c): State<Custodian>, Json(request): Json<Value>) -> Json<Value> {
    let pk = request["recipient_pubkey"].as_str().unwrap();
    assert_eq!(request["agent_pubkey"], c.keys.public_key().to_hex());
    let event = EventBuilder::new(Kind::Custom(41010), "")
        .tags([
            Tag::parse(["p", pk]).unwrap(),
            Tag::parse(["dm-recipient", pk]).unwrap(),
            Tag::identifier(request["operation_id"].as_str().unwrap()),
        ])
        .custom_created_at(Timestamp::from_secs(
            request["created_at"].as_u64().unwrap(),
        ))
        .sign_with_keys(&c.keys)
        .unwrap();
    Json(response(event))
}

#[tokio::test]
async fn custody_opens_then_posts_to_the_returned_dm_on_the_admitted_socket() {
    use crate::relay_client::dm::RelayDmOpener;
    let keys = Keys::generate();
    let author = keys.public_key();
    let recipient = Keys::generate().public_key();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scheme = RelayScheme::HttpOnPort(relay.local_addr().unwrap().port().try_into().unwrap());
    let (remote, server) = custody(&keys, 1).await;
    let channel = Uuid::new_v4();
    let peer = async {
        let mut ws = admit(&relay).await;
        for kind in [41010, 9] {
            let frame = read(&mut ws).await;
            assert_eq!(frame[0], "EVENT");
            let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
            event.verify().unwrap();
            assert_eq!(event.pubkey, author);
            assert_eq!(event.kind.as_u16(), kind);
            assert_eq!(
                buzz_core::dm_recipient::recipient(&event),
                Ok(Some(recipient))
            );
            let message = if kind == 41010 {
                format!(
                    "response:{}",
                    json!({"channel_id":channel,"created":true,"dm_recipient":recipient})
                )
            } else {
                assert!(event
                    .tags
                    .iter()
                    .any(|t| t.as_slice() == ["h", &channel.to_string()]));
                String::new()
            };
            ws.send(Message::text(
                json!(["OK", event.id, true, message]).to_string(),
            ))
            .await
            .unwrap();
        }
    };
    let gateway = async {
        let client = Arc::new(
            NetworkRelayClient::new()
                .unwrap()
                .with_dm_communities(["localhost".to_owned()].into()),
        );
        let signer = Arc::new(GatewayKeySigner::configured(None, Some(remote.clone())));
        let router = RelayDmOpener {
            client: client.clone(),
            signer: signer.clone(),
            scheme,
        };
        let opened = router.open("localhost", author, recipient).await.unwrap();
        let mut message = claimed(1, Uuid::new_v4());
        message.channel_id = opened;
        message.dm_recipient = Some(recipient);
        let event = remote.sign_message(author, &message).await.unwrap();
        let identity = signer.identity(Some(author)).await.unwrap();
        let url = crate::forwarder::relay_url(scheme, "localhost", "events").unwrap();
        assert_eq!(
            client.submit(&url, &event, &identity).await,
            SubmitResult::Accepted
        );
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(peer, gateway);
    })
    .await
    .unwrap();
    server.abort();
}
