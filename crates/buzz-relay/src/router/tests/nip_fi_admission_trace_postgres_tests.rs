//! Root and huddle audio admissions replay: each upgrade the virtual issuer
//! verifies opens a session, and its AUTH ends it in exactly one admission.
mod postgres_tests {
    use super::super::*;
    use buzz_conformance::nip_fi::{
        check_fi_trace, Expect, FiAction, FiStep,
        FiTransport::{Audio, Ws},
        FiVerdict::{Allow, Deny},
    };
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn text(client: &mut Client) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match client.next().await {
                    Some(Ok(Message::Text(text))) => return serde_json::from_str(&text).unwrap(),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    other => panic!("socket ended: {other:?}"),
                }
            }
        })
        .await
        .expect("frame timeout")
    }

    /// Upgrade `path` carrying `signer`'s self assertion and return the
    /// socket with its AUTH challenge.
    async fn upgrade(
        addr: std::net::SocketAddr,
        f: &crate::nip_fi_core::tests::postgres_tests::Fixture,
        path: &str,
        signer: &nostr::Keys,
    ) -> (Client, String) {
        let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("host", f.host().parse().unwrap());
        request.headers_mut().extend(f.carrier(signer, None));
        let (mut client, _) = tokio_tungstenite::connect_async(request)
            .await
            .expect("a verified assertion upgrades");
        let challenge = text(&mut client).await;
        let challenge = if path == "/" {
            &challenge[1]
        } else {
            &challenge["challenge"]
        };
        (client, challenge.as_str().expect("challenge").to_owned())
    }

    /// Answer the challenge as `auth`: the reply that decides the admission.
    async fn answer(
        (mut client, challenge): (Client, String),
        f: &crate::nip_fi_core::tests::postgres_tests::Fixture,
        path: &str,
        auth: &nostr::Keys,
    ) -> serde_json::Value {
        let audio = path != "/";
        let event = nostr::EventBuilder::auth(
            challenge,
            format!("ws://{}", f.host())
                .parse::<nostr::RelayUrl>()
                .unwrap(),
        )
        .sign_with_keys(auth)
        .unwrap();
        let frame = if audio {
            serde_json::json!({"type": "auth", "event": event, "protocol_version": 1})
        } else {
            serde_json::json!(["AUTH", event])
        };
        client
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        loop {
            let reply = text(&mut client).await;
            let decided = if audio {
                matches!(reply["type"].as_str(), Some("joined" | "restricted"))
            } else {
                reply[0] == "OK" || reply[0] == "NOTICE"
            };
            if decided {
                return reply;
            }
        }
    }

    /// A listed key admits on both transports; an AUTH by another key is a
    /// pairing failure; a grant removed between upgrade and AUTH is refused
    /// at AUTH. Mutations: dropping the AUTH allow's record, or a
    /// verification record at either upgrade, fails replay or the shape;
    /// skipping `mispaired` reports valid evidence for the mismatched AUTH.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn root_and_audio_admissions_replay_with_one_terminal_record() {
        use crate::nip_fi_core::tests::postgres_tests::Fixture;
        let mut f = Fixture::new(
            sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect test database"),
        )
        .await;
        {
            let state = Arc::get_mut(&mut f.state).expect("exclusive state");
            let nip_fi = &mut Arc::make_mut(&mut state.config).nip_fi;
            nip_fi.mode = buzz_auth::NipFiMode::Enforce;
            nip_fi.source = crate::nip_fi_config::CommunitySource::Database;
            nip_fi.registry = Default::default();
            nip_fi.max_connection_lifetime_secs = 600;
        }
        let tracer = f.trace();
        let channel = f
            .state
            .db
            .create_channel(
                buzz_db::Scope::Home(f.community),
                "huddle",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                f.owner.public_key().as_bytes(),
                None,
            )
            .await
            .expect("huddle channel")
            .id;
        let audio = format!("/huddle/{channel}/audio");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(Arc::clone(&f.state))
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let (ws, other, removed, speaker, gone) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        for key in [&ws, &removed, &speaker, &gone] {
            f.edit(key, true).await;
        }
        let ok = |reply: &serde_json::Value| reply[0] == "OK" && reply[2] == true;
        let joined = |reply: &serde_json::Value| reply["type"] == "joined";
        let root = "/";
        let reply = answer(upgrade(addr, &f, root, &ws).await, &f, root, &ws).await;
        assert!(ok(&reply), "listed root: {reply}");
        let reply = answer(upgrade(addr, &f, root, &ws).await, &f, root, &other).await;
        assert!(!ok(&reply), "another key's AUTH: {reply}");
        // The grant goes after the upgrade verified it, before AUTH.
        let socket = upgrade(addr, &f, root, &removed).await;
        f.edit(&removed, false).await;
        let reply = answer(socket, &f, root, &removed).await;
        assert!(!ok(&reply), "removed root: {reply}");
        let reply = answer(
            upgrade(addr, &f, &audio, &speaker).await,
            &f,
            &audio,
            &speaker,
        )
        .await;
        assert!(joined(&reply), "listed audio: {reply}");
        let socket = upgrade(addr, &f, &audio, &gone).await;
        f.edit(&gone, false).await;
        let reply = answer(socket, &f, &audio, &gone).await;
        assert!(!joined(&reply), "removed audio: {reply}");
        server.abort();

        let jsonl: String = tracer
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|step| serde_json::to_string(step).expect("serialize FI step") + "\n")
            .collect();
        println!("\n{jsonl}");
        let trace: Vec<FiStep> = jsonl
            .lines()
            .map(|line| serde_json::from_str(line).expect("decode FI step"))
            .collect();
        // These sockets authenticate serially. A removal may intervene.
        let mut pending = None;
        for step in &trace {
            match &step.action {
                FiAction::Verified { session, .. } => assert!(pending.replace(session).is_none()),
                FiAction::Admit { session, .. } => assert_eq!(pending.take(), Some(session)),
                _ => {}
            }
        }
        assert!(pending.is_none());
        let community = format!("https://{}", f.host());
        let verified = |transport| Expect {
            kind: "verified",
            verdict: None,
            community: Some(buzz_conformance::OpaqueId(community.clone())),
            transport: Some(transport),
        };
        let admit = |verdict, transport| Expect::at("admit", verdict, &community).on(transport);
        let mut required = vec![verified(Ws), verified(Ws), verified(Ws)];
        required.extend([verified(Audio), verified(Audio)]);
        required.extend([admit(Allow, Ws), admit(Deny, Ws), admit(Deny, Ws)]);
        required.extend([admit(Allow, Audio), admit(Deny, Audio)]);
        check_fi_trace(&trace, &required).expect("root and audio admission trace replays");

        // Each session's admission follows its verification on its own
        // transport; the mismatched AUTH is invalid evidence.
        let sessions: Vec<_> = trace
            .iter()
            .filter_map(|step| match &step.action {
                FiAction::Admit {
                    transport,
                    verdict,
                    evidence,
                    ..
                } => Some(format!("{transport:?}/{verdict:?}/{evidence:?}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            sessions,
            [
                "Ws/Allow/Valid",
                "Ws/Deny/Invalid",
                "Ws/Deny/Valid",
                "Audio/Allow/Valid",
                "Audio/Deny/Valid",
            ]
        );
    }
}
