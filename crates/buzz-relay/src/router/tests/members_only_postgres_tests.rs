//! Per-community members-only admission over real sockets, with the NIP-FI
//! mode Off: one relay serves a closed community beside an open one.
mod postgres_tests {
    use super::super::postgres_tests::real_db_state;
    use super::super::*;
    use buzz_db::Scope;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn frame(client: &mut Client) -> Option<Message> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match client.next().await {
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(message)) => return Some(message),
                    _ => return None,
                }
            }
        })
        .await
        .expect("frame timeout")
    }

    /// AUTH as `key` on `host`, optionally carrying a NIP-OA `auth` tag.
    /// Returns the socket and the relay's `OK` reply.
    async fn auth(
        addr: std::net::SocketAddr,
        host: &str,
        key: &nostr::Keys,
        nip_oa: Option<&str>,
    ) -> (Client, serde_json::Value) {
        let mut request = format!("ws://{addr}/").into_client_request().unwrap();
        request.headers_mut().insert("host", host.parse().unwrap());
        let (mut client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let Some(Message::Text(challenge)) = frame(&mut client).await else {
            panic!("challenge")
        };
        let challenge: serde_json::Value = serde_json::from_str(&challenge).unwrap();
        let mut event = nostr::EventBuilder::new(nostr::Kind::Authentication, "")
            .tag(nostr::Tag::parse(["relay", &format!("ws://{host}")]).unwrap())
            .tag(nostr::Tag::parse(["challenge", challenge[1].as_str().unwrap()]).unwrap());
        if let Some(tag) = nip_oa {
            let parts: Vec<String> = serde_json::from_str(tag).unwrap();
            event = event.tag(nostr::Tag::parse(parts).unwrap());
        }
        let event = event.sign_with_keys(key).unwrap();
        client
            .send(Message::Text(
                serde_json::json!(["AUTH", event]).to_string().into(),
            ))
            .await
            .unwrap();
        loop {
            let Some(Message::Text(text)) = frame(&mut client).await else {
                panic!("closed before OK")
            };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            if value[0] == "OK" {
                return (client, value);
            }
        }
    }

    const OPERATOR_HOST: &str = "operator-ingress.example";
    const POLICY_PATH: &str = "/operator/communities/membership-policy";

    /// Set a community's members-only flag through the operator route.
    async fn set_policy(
        state: &Arc<AppState>,
        operator: &nostr::Keys,
        community: buzz_core::CommunityId,
        host: &str,
        closed: bool,
    ) {
        let body = serde_json::json!({
            "community_id": community.as_uuid(), "expected_host": host,
            "require_relay_membership": closed,
        })
        .to_string();
        operator_post(state, operator, POLICY_PATH, body, StatusCode::OK).await;
    }

    async fn operator_post(
        state: &Arc<AppState>,
        operator: &nostr::Keys,
        path: &str,
        body: String,
        expected: StatusCode,
    ) {
        use base64::Engine as _;
        use sha2::Digest as _;
        use tower::ServiceExt as _;
        let payload = hex::encode(sha2::Sha256::digest(body.as_bytes()));
        let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
            .tags([
                nostr::Tag::parse(["u", &format!("http://{OPERATOR_HOST}{path}")]).unwrap(),
                nostr::Tag::parse(["method", "POST"]).unwrap(),
                nostr::Tag::parse(["payload", &payload]).unwrap(),
            ])
            .sign_with_keys(operator)
            .unwrap();
        let auth = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(&event).unwrap());
        let request = axum::http::Request::post(path)
            .header("host", OPERATOR_HOST)
            .header("authorization", format!("Nostr {auth}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let response = build_router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(status, expected, "{path}: {body:?}");
    }

    async fn admitted(
        addr: std::net::SocketAddr,
        host: &str,
        key: &nostr::Keys,
        nip_oa: Option<&str>,
    ) -> Client {
        let (client, ok) = auth(addr, host, key, nip_oa).await;
        assert_eq!(ok[2], true, "{host}: {ok}");
        client
    }

    async fn refused(addr: std::net::SocketAddr, host: &str, key: &nostr::Keys) {
        let (_, ok) = auth(addr, host, key, None).await;
        assert_eq!(ok[2], false, "{host}: {ok}");
        assert_eq!(ok[3], "restricted: not a relay member");
    }

    async fn alive(client: &mut Client) {
        client
            .send(Message::Ping(bytes::Bytes::from_static(b"live")))
            .await
            .unwrap();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), client.next())
                .await
                .expect("pong timeout")
            {
                Some(Ok(Message::Pong(_))) => return,
                Some(Ok(Message::Ping(_))) => {}
                other => panic!("socket not alive: {other:?}"),
            }
        }
    }

    async fn dropped(client: &mut Client) {
        while let Some(message) = frame(client).await {
            if matches!(message, Message::Close(_)) {
                return;
            }
        }
    }

    fn nip_oa(owner: &nostr::Keys, agent: &nostr::Keys) -> String {
        buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap()
    }

    /// A relay with the operator route on, returning its operator key.
    async fn relay_state(allow_nip_oa_auth: bool) -> (Arc<AppState>, nostr::Keys) {
        let base = real_db_state().await.unwrap();
        let mut configured = (*base).clone();
        let config = Arc::make_mut(&mut configured.config);
        config.allow_nip_oa_auth = allow_nip_oa_auth;
        let operator = nostr::Keys::generate();
        config.relay_operator_pubkeys = vec![operator.public_key().to_hex()];
        config.relay_operator_api_origin = Some(format!("http://{OPERATOR_HOST}"));
        config.relay_private_key = Some(nostr::Keys::generate().secret_key().to_secret_hex());
        let redis = buzz_pubsub::redis_connection(&std::env::var("REDIS_URL").unwrap()).unwrap();
        configured.admission_rate_limiter = Arc::new(
            buzz_pubsub::rate_limiter::RedisRateLimiter::new(redis.clone()),
        );
        configured.nip98_replay = Arc::new(buzz_pubsub::RedisNip98ReplayGuard::new(redis));
        (Arc::new(configured), operator)
    }

    async fn serve(state: &Arc<AppState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone())
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        (
            addr,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        )
    }

    async fn denied_http(state: &Arc<AppState>, host: &str, key: &nostr::Keys) {
        use super::super::postgres_tests::nip98;
        use base64::Engine as _;
        use nostr::{EventBuilder, Kind, Tag, Timestamp};
        use sha2::Digest as _;
        use tower::ServiceExt as _;
        let body = b"example";
        let sha = hex::encode(sha2::Sha256::digest(body));
        let filter = br#"{"kinds":[1],"limit":1}"#.to_vec();
        for (method, path, payload) in [
            ("POST", "/query".to_owned(), filter.clone()),
            ("POST", "/count".to_owned(), filter),
            (
                "GET",
                "/git/o/r.git/info/refs?service=git-upload-pack".to_owned(),
                vec![],
            ),
            ("PUT", "/upload".to_owned(), body.to_vec()),
            ("GET", format!("/media/{sha}"), vec![]),
        ] {
            let proof = if path == "/upload" || path.starts_with("/media/") {
                let expiration = (Timestamp::now().as_secs() + 55).to_string();
                let event = EventBuilder::new(Kind::from(24242), "Authorize blob")
                    .tags([
                        Tag::parse(["t", if method == "PUT" { "upload" } else { "get" }]).unwrap(),
                        Tag::parse(["expiration", &expiration]).unwrap(),
                        Tag::parse(["server", host]).unwrap(),
                        Tag::parse(["x", &sha]).unwrap(),
                    ])
                    .sign_with_keys(key)
                    .unwrap();
                format!(
                    "Nostr {}",
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .encode(serde_json::to_vec(&event).unwrap())
                )
            } else {
                let signed_path = path.split("/info/refs").next().unwrap();
                nip98(key, &format!("http://{host}{signed_path}"), method)
            };
            let response = build_router(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("host", host)
                        .header("authorization", proof)
                        .header("x-sha-256", &sha)
                        .header(
                            "content-type",
                            if method == "PUT" {
                                "application/octet-stream"
                            } else {
                                "application/json"
                            },
                        )
                        .body(axum::body::Body::from(payload))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::FORBIDDEN,
                "{method} {path}"
            );
        }
    }

    async fn set_icon(client: &mut Client, keys: &nostr::Keys, icon: &str, allowed: bool) {
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9033), "")
            .tag(nostr::Tag::parse(["icon", icon]).unwrap())
            .sign_with_keys(keys)
            .unwrap();
        client
            .send(Message::Text(
                serde_json::json!(["EVENT", event]).to_string().into(),
            ))
            .await
            .unwrap();
        let Some(Message::Text(text)) = frame(client).await else {
            panic!("missing profile reply")
        };
        let reply: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply[0], "OK");
        assert_eq!(reply[1], event.id.to_hex());
        assert_eq!(reply[2], allowed, "{reply}");
        if !allowed {
            assert_eq!(
                reply[3],
                "invalid: actor not authorized: must be admin or owner"
            );
        }
    }

    /// The two test relays have separate registries and no Redis subscriber.
    /// A passive REQ must close even when connection-control is lost.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn agent_key_revocation_drains_two_real_relays() {
        use crate::handlers::agent_key_revocation::{run, Fleet};
        use nostr::{EventBuilder, Keys, Kind, Tag};
        use serde_json::{json, Value};
        let owner = Keys::generate();
        let agent = Keys::generate();
        let sibling = Keys::generate();
        let host = format!("revocation-{}.example", uuid::Uuid::new_v4());
        let configure = |mut relay: Arc<AppState>, slot: &str| {
            Arc::make_mut(&mut Arc::make_mut(&mut relay).config).key_revocation =
                Fleet::parse(slot, "one,two", slot == "one").unwrap();
            relay
        };
        let (relay, operator) = relay_state(true).await;
        let first = configure(relay, "one");
        let second = configure(relay_state(true).await.0, "two");
        let buzz_db::CreateCommunityWithOwnerResult::Created(community) = first
            .db
            .create_community_with_owner(
                Scope::Fleet,
                &host,
                &owner.public_key().to_hex(),
                &first.relay_keypair,
            )
            .await
            .unwrap()
            .outcome
        else {
            panic!("community")
        };
        let _ = first
            .db
            .add_relay_member(
                Scope::Home(community.id),
                &agent.public_key().to_hex(),
                "member",
                None,
                &first.relay_keypair,
            )
            .await
            .unwrap();
        for (relay, enabled) in [(&first, true), (&second, false)] {
            let info = crate::nip11::nip11_document(relay, &host).await.unwrap();
            assert_eq!(
                info.supported_extensions
                    .unwrap_or_default()
                    .iter()
                    .any(|e| e == "agent-key-revocation-v1"),
                enabled
            );
        }
        let (a, server_a) = serve(&first).await;
        let (b, server_b) = serve(&second).await;
        let mut signer = admitted(a, &host, &owner, None).await;
        let tag = nip_oa(&owner, &agent);
        let mut local = admitted(a, &host, &agent, Some(&tag)).await;
        let mut remote = admitted(b, &host, &agent, None).await;
        let mut peer = admitted(b, &host, &sibling, Some(&nip_oa(&owner, &sibling))).await;
        let scope = || Scope::Home(community.id);
        let target = agent.public_key().to_hex();
        let _ = first
            .db
            .transfer_ownership(
                scope(),
                &target,
                &owner.public_key().to_hex(),
                &first.relay_keypair,
            )
            .await
            .unwrap();
        // The signer is an active member, but does not own this target.
        let stranger = Keys::generate();
        let _ = first
            .db
            .add_relay_member(
                Scope::Home(community.id),
                &stranger.public_key().to_hex(),
                "member",
                None,
                &first.relay_keypair,
            )
            .await
            .unwrap();
        let mut unauthorized = admitted(a, &host, &stranger, None).await;
        assert!(!crate::members_only::authoritative(&first, community.id)
            .await
            .unwrap());
        set_icon(
            &mut unauthorized,
            &stranger,
            "https://before.example/icon",
            false,
        )
        .await;
        let denied = EventBuilder::new(Kind::Custom(4612), "")
            .tags([
                Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
                Tag::parse(["aud", &host]).unwrap(),
            ])
            .sign_with_keys(&stranger)
            .unwrap();
        unauthorized
            .send(Message::Text(json!(["EVENT", denied]).to_string().into()))
            .await
            .unwrap();
        let Some(Message::Text(rejection)) = frame(&mut unauthorized).await else {
            panic!("missing rejection")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&rejection).unwrap(),
            json!(["OK", denied.id, false, "restricted: not agent owner"])
        );
        alive(&mut local).await;
        alive(&mut remote).await;

        remote
            .send(Message::Text(
                json!(["REQ","quiet",{"kinds":[1]}]).to_string().into(),
            ))
            .await
            .unwrap();
        let Some(Message::Text(eose)) = frame(&mut remote).await else {
            panic!("EOSE")
        };
        assert_eq!(serde_json::from_str::<Value>(&eose).unwrap()[0], "EOSE");
        let event = EventBuilder::new(Kind::Custom(4612), "")
            .tags([
                Tag::parse(["p", &agent.public_key().to_hex()]).unwrap(),
                Tag::parse(["aud", &host]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let send = Message::Text(json!(["EVENT", event]).to_string().into());
        // Subscribe before the decision. Drain history before checking live delivery.
        let mut observer = admitted(a, &host, &stranger, None).await;
        observer
            .send(Message::Text(
                json!(["REQ","roster",{"kinds":[13534]}]).to_string().into(),
            ))
            .await
            .unwrap();
        let Some(Message::Text(initial)) = frame(&mut observer).await else {
            panic!("initial list")
        };
        let initial: Value = serde_json::from_str(&initial).unwrap();
        let has_target = |list: &Value| {
            list[2]["tags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tag| tag[0] == "member" && tag[1] == target)
        };
        assert!(has_target(&initial));
        let Some(Message::Text(eose)) = frame(&mut observer).await else {
            panic!("roster EOSE")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&eose).unwrap(),
            json!(["EOSE", "roster"])
        );
        // The second slot misses Redis and starts with a different roster.
        // It still closes its passive socket, but must never count as a vote.
        let mut mismatched = (*second).clone();
        Arc::make_mut(&mut mismatched.config).key_revocation =
            Fleet::parse("two", "one,two,extra", false).unwrap();
        let wrong_worker = tokio::spawn(run(Arc::new(mismatched)));
        let worker_a = tokio::spawn(run(first.clone()));
        signer.send(send.clone()).await.unwrap();
        dropped(&mut local).await;
        let Some(Message::Text(text)) = frame(&mut signer).await else {
            panic!("timeout response")
        };
        let failure: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            failure,
            json!([
                "OK",
                event.id,
                false,
                "error: replica enforcement incomplete, retry"
            ])
        );
        dropped(&mut remote).await;
        let Some(Message::Text(update)) = frame(&mut observer).await else {
            panic!("updated list")
        };
        let update: Value = serde_json::from_str(&update).unwrap();
        assert_eq!(update[0], "EVENT");
        assert_eq!(update[1], "roster");
        assert_eq!(update[2]["kind"], 13534);
        assert_ne!(update[2]["id"], initial[2]["id"]);
        assert!(!has_target(&update));
        let signed: nostr::Event = serde_json::from_value(update[2].clone()).unwrap();
        signed.verify().unwrap();
        set_icon(
            &mut unauthorized,
            &stranger,
            "https://after.example/icon",
            false,
        )
        .await;
        assert!(first
            .db
            .get_community_icon(scope())
            .await
            .unwrap()
            .is_none());
        wrong_worker.abort();
        let _ = wrong_worker.await;
        let votes: Vec<String> = sqlx::query_scalar(
            "SELECT acknowledged FROM agent_key_revocations
             WHERE community_id=$1 AND agent_pubkey=$2 AND enforced_at IS NULL",
        )
        .bind(community.id.as_uuid())
        .bind(agent.public_key().as_bytes().as_slice())
        .fetch_one(first.db.pool())
        .await
        .unwrap();
        assert_eq!(votes, ["one"]);
        // Restore the original roster. Recovery needs no new decision.
        let worker_b = tokio::spawn(run(second.clone()));
        signer.send(send).await.unwrap();
        let Some(Message::Text(text)) = frame(&mut signer).await else {
            panic!("receipt")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!(["OK", event.id, true, format!("revoked:{}", event.id)])
        );
        assert!(second
            .conn_manager
            .connection_ids_for_pubkey_in_community(community.id, agent.public_key().as_bytes())
            .is_empty());
        alive(&mut peer).await;
        alive(&mut signer).await;
        // A retry must not publish a second copy.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), frame(&mut observer))
                .await
                .is_err()
        );
        // The stored sole owner remains the transfer precondition. It has
        // no authority to reconnect or to bootstrap itself.
        let owners: Vec<String> = sqlx::query_scalar(
            "SELECT pubkey FROM relay_members WHERE community_id=$1 AND role='owner'",
        )
        .bind(community.id.as_uuid())
        .fetch_all(first.db.pool())
        .await
        .unwrap();
        assert_eq!(owners.as_slice(), std::slice::from_ref(&target));
        assert!(first
            .db
            .bootstrap_owner(scope(), &target, &first.relay_keypair)
            .await
            .is_err());
        let (_, denied) = auth(a, &host, &agent, None).await;
        assert_eq!(denied[3], "blocked: agent key revoked");
        let replacement = Keys::generate();
        let clean = replacement.public_key().to_hex();
        let transfer = json!({
            "community_id": community.id.as_uuid(), "expected_owner_pubkey": target,
            "new_owner_pubkey": clean,
        })
        .to_string();
        let path = "/operator/communities/transfer";
        // Same body. A community owner cannot act as a deployment operator.
        operator_post(
            &first,
            &agent,
            path,
            transfer.clone(),
            StatusCode::FORBIDDEN,
        )
        .await;
        operator_post(&first, &operator, path, transfer, StatusCode::OK).await;
        assert_eq!(
            first
                .db
                .get_relay_member(scope(), &clean)
                .await
                .unwrap()
                .unwrap()
                .role,
            "owner"
        );
        assert!(!first
            .db
            .is_relay_member_writer(scope(), &target)
            .await
            .unwrap());
        let mut recovered = admitted(a, &host, &replacement, None).await;
        alive(&mut recovered).await;
        let icon = "https://replacement.example/icon";
        set_icon(&mut recovered, &replacement, icon, true).await;
        assert_eq!(
            first
                .db
                .get_community_icon(scope())
                .await
                .unwrap()
                .as_deref(),
            Some(icon)
        );
        server_a.abort();
        server_b.abort();
        worker_a.abort();
        worker_b.abort();

        // A fresh process without intake or any cache must enforce both paths.
        let fresh = relay_state(true).await.0;
        denied_http(&fresh, &host, &agent).await;
        let (restarted, server) = serve(&fresh).await;
        for proof in [None, Some(tag.as_str())] {
            let (_, ok) = auth(restarted, &host, &agent, proof).await;
            assert_eq!(ok[2], false, "{ok}");
            assert_eq!(ok[3], "blocked: agent key revoked");
        }
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn closing_keeps_each_socket_only_as_a_fresh_auth_would_admit_it() {
        let (state, operator) = relay_state(false).await;
        let owner = nostr::Keys::generate();
        let host = format!("closing-{}.example", uuid::Uuid::new_v4());
        let buzz_db::CreateCommunityWithOwnerResult::Created(community) = state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &owner.public_key().to_hex(), &owner)
            .await
            .unwrap()
            .outcome
        else {
            panic!("community")
        };
        let (member, stranger) = (nostr::Keys::generate(), nostr::Keys::generate());
        let (member_agent, rostered_agent) = (nostr::Keys::generate(), nostr::Keys::generate());
        for key in [&member, &rostered_agent] {
            state
                .db
                .add_relay_member(
                    Scope::Home(community.id),
                    &key.public_key().to_hex(),
                    "member",
                    None,
                    &owner,
                )
                .await
                .map(|write| write.outcome)
                .unwrap();
        }
        let (addr, server) = serve(&state).await;

        // While open, every socket is admitted, each agent with its owner.
        let mut member_socket = admitted(addr, &host, &member, None).await;
        let mut member_agent_socket = admitted(
            addr,
            &host,
            &member_agent,
            Some(&nip_oa(&member, &member_agent)),
        )
        .await;
        let mut rostered_agent_socket = admitted(
            addr,
            &host,
            &rostered_agent,
            Some(&nip_oa(&stranger, &rostered_agent)),
        )
        .await;
        let mut stranger_socket = admitted(addr, &host, &stranger, None).await;

        // With NIP-OA auth off, a member's agent could not AUTH into the
        // closed community, so it is dropped; a rostered agent stays even
        // though its owner, a non-member, is dropped.
        set_policy(&state, &operator, community.id, &host, true).await;
        dropped(&mut stranger_socket).await;
        dropped(&mut member_agent_socket).await;
        for client in [&mut member_socket, &mut rostered_agent_socket] {
            alive(client).await;
        }

        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn closing_keeps_an_agent_only_through_its_own_nip_oa_tag() {
        let (state, operator) = relay_state(true).await;
        let owner = nostr::Keys::generate();
        let host = format!("nip-oa-close-{}.example", uuid::Uuid::new_v4());
        let buzz_db::CreateCommunityWithOwnerResult::Created(community) = state
            .db
            .create_community_with_owner(Scope::Fleet, &host, &owner.public_key().to_hex(), &owner)
            .await
            .unwrap()
            .outcome
        else {
            panic!("community")
        };
        let member = nostr::Keys::generate();
        state
            .db
            .add_relay_member(
                Scope::Home(community.id),
                &member.public_key().to_hex(),
                "member",
                None,
                &owner,
            )
            .await
            .map(|write| write.outcome)
            .unwrap();
        let (tagged, linked) = (nostr::Keys::generate(), nostr::Keys::generate());
        let (addr, server) = serve(&state).await;

        // `linked` stores its owner link once, then reconnects without a tag,
        // so only the stored link names its owner.
        let mut first = admitted(addr, &host, &linked, Some(&nip_oa(&member, &linked))).await;
        first.close(None).await.unwrap();
        let mut linked_socket = admitted(addr, &host, &linked, None).await;
        let mut tagged_socket =
            admitted(addr, &host, &tagged, Some(&nip_oa(&member, &tagged))).await;

        // A fresh tagless AUTH would be refused, so the linked agent drops;
        // the agent whose own tag proved a member owner stays.
        set_policy(&state, &operator, community.id, &host, true).await;
        dropped(&mut linked_socket).await;
        alive(&mut tagged_socket).await;
        refused(addr, &host, &linked).await;

        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn closed_community_admits_only_members_beside_an_open_neighbor() {
        let (state, operator) = relay_state(true).await;

        let owner = nostr::Keys::generate();
        let (member, stranger) = (nostr::Keys::generate(), nostr::Keys::generate());
        let (member_agent, owner_agent) = (nostr::Keys::generate(), nostr::Keys::generate());
        let closed_host = format!("members-only-{}.example", uuid::Uuid::new_v4());
        let open_host = format!("open-{}.example", uuid::Uuid::new_v4());
        let buzz_db::CreateCommunityWithOwnerResult::Created(closed) = state
            .db
            .create_community_with_owner_and_nip_fi_policy(
                Scope::Fleet,
                &closed_host,
                &owner.public_key().to_hex(),
                &[],
                false,
                true,
                &owner,
            )
            .await
            .unwrap()
            .outcome
        else {
            panic!("closed community")
        };
        assert!(closed.require_relay_membership);
        let buzz_db::CreateCommunityWithOwnerResult::Created(open) = state
            .db
            .create_community_with_owner(
                Scope::Fleet,
                &open_host,
                &owner.public_key().to_hex(),
                &owner,
            )
            .await
            .unwrap()
            .outcome
        else {
            panic!("open community")
        };
        state
            .db
            .add_relay_member(
                Scope::Home(closed.id),
                &member.public_key().to_hex(),
                "member",
                None,
                &owner,
            )
            .await
            .map(|write| write.outcome)
            .unwrap();

        let (addr, server) = serve(&state).await;

        // NIP-11 advertises NIP-43 only where membership is enforced.
        for (host, advertised) in [(&closed_host, true), (&open_host, false)] {
            let info = crate::nip11::nip11_document(&state, host)
                .await
                .unwrap_or_else(|_| panic!("nip11 {host}"));
            assert_eq!(info.supported_nips.contains(&43), advertised, "{host}");
        }

        // The same stranger key is refused by the closed community and
        // admitted by its open neighbor on the same relay.
        refused(addr, &closed_host, &stranger).await;
        let mut stranger_open = admitted(addr, &open_host, &stranger, None).await;
        let mut member_socket = admitted(addr, &closed_host, &member, None).await;
        // An agent with no roster row of its own gets in through its owner.
        let mut member_agent_socket = admitted(
            addr,
            &closed_host,
            &member_agent,
            Some(&nip_oa(&member, &member_agent)),
        )
        .await;

        // Closing the open community: a fresh stranger connection is refused
        // at once, and the route's sweep drops the live stranger while the owner and
        // the owner's agent stay connected.
        let mut owner_open = admitted(addr, &open_host, &owner, None).await;
        let mut owner_agent_open = admitted(
            addr,
            &open_host,
            &owner_agent,
            Some(&nip_oa(&owner, &owner_agent)),
        )
        .await;
        // The open admission above warmed the host cache; the route itself
        // must invalidate it and drop the live stranger, with no sweep.
        set_policy(&state, &operator, open.id, &open_host, true).await;
        dropped(&mut stranger_open).await;
        refused(addr, &open_host, &nostr::Keys::generate()).await;
        for client in [&mut owner_open, &mut owner_agent_open] {
            alive(client).await;
        }

        // Reopening drops nothing and admits strangers again.
        set_policy(&state, &operator, open.id, &open_host, false).await;
        let mut stranger_open = admitted(addr, &open_host, &stranger, None).await;
        assert_eq!(state.revalidate_live_communities().await, 0);

        // The writer refuses a host that no longer names the locked row.
        assert!(matches!(
            state
                .db
                .set_community_require_relay_membership(Scope::Home(open.id), &closed_host, true)
                .await
                .unwrap(),
            buzz_db::community_auth::MembershipPolicyOutcome::Refused("host_conflict")
        ));

        // Another pod's close reaches this pod only through the periodic
        // sweep: a direct write, then revalidation, drops the stranger.
        state
            .db
            .set_community_require_relay_membership(Scope::Home(open.id), &open_host, true)
            .await
            .unwrap();
        alive(&mut stranger_open).await;
        assert_eq!(state.revalidate_live_communities().await, 1);
        dropped(&mut stranger_open).await;
        set_policy(&state, &operator, open.id, &open_host, false).await;

        // A kind 9031 removal ends the member's access for good: the live
        // socket and its agent's close, and a fresh connection is refused.
        let mut owner_closed = admitted(addr, &closed_host, &owner, None).await;
        let removal = nostr::EventBuilder::new(
            nostr::Kind::Custom(buzz_core::kind::RELAY_ADMIN_REMOVE_MEMBER as u16),
            "",
        )
        .tags(vec![nostr::Tag::public_key(member.public_key())])
        .sign_with_keys(&owner)
        .unwrap();
        owner_closed
            .send(Message::Text(
                serde_json::json!(["EVENT", removal]).to_string().into(),
            ))
            .await
            .unwrap();
        let Some(Message::Text(ok)) = frame(&mut owner_closed).await else {
            panic!("removal reply")
        };
        let ok: serde_json::Value = serde_json::from_str(&ok).unwrap();
        assert_eq!(ok[2], true, "{ok}");
        dropped(&mut member_socket).await;
        dropped(&mut member_agent_socket).await;
        refused(addr, &closed_host, &member).await;

        // An archived closed community stays closed; a missing row stays open.
        sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
            .bind(closed.id.as_uuid())
            .execute(state.db.pool())
            .await
            .unwrap();
        assert!(crate::members_only::authoritative(&state, closed.id)
            .await
            .unwrap());
        let archived = buzz_core::tenant::TenantContext::resolved(closed.id, closed_host.as_str());
        state.invalidate_community_host(&archived);
        assert!(crate::members_only::for_tenant(&state, &archived)
            .await
            .unwrap());
        let missing = buzz_core::tenant::CommunityId::from_uuid(uuid::Uuid::new_v4());
        assert!(!crate::members_only::authoritative(&state, missing)
            .await
            .unwrap());

        server.abort();
    }
}
