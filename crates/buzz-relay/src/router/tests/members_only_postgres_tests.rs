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
        use base64::Engine as _;
        use sha2::Digest as _;
        use tower::ServiceExt as _;
        let body = serde_json::json!({
            "community_id": community.as_uuid(), "expected_host": host,
            "require_relay_membership": closed,
        })
        .to_string();
        let payload = hex::encode(sha2::Sha256::digest(body.as_bytes()));
        let event = nostr::EventBuilder::new(nostr::Kind::HttpAuth, "")
            .tags([
                nostr::Tag::parse(["u", &format!("http://{OPERATOR_HOST}{POLICY_PATH}")]).unwrap(),
                nostr::Tag::parse(["method", "POST"]).unwrap(),
                nostr::Tag::parse(["payload", &payload]).unwrap(),
            ])
            .sign_with_keys(operator)
            .unwrap();
        let auth = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_string(&event).unwrap());
        let request = axum::http::Request::post(POLICY_PATH)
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
        assert_eq!(status, StatusCode::OK, "{host} -> {closed}: {body:?}");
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
        // The periodic backstop must agree with the immediate policy change:
        // closing an open community doesn't invalidate a still-valid owner proof.
        assert_eq!(state.revalidate_live_authorizations().await, 0);
        for client in [&mut owner_open, &mut owner_agent_open] {
            alive(client).await;
        }

        // Reopening drops nothing and admits strangers again.
        set_policy(&state, &operator, open.id, &open_host, false).await;
        let mut stranger_open = admitted(addr, &open_host, &stranger, None).await;
        assert_eq!(state.revalidate_live_authorizations().await, 0);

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
        assert_eq!(state.revalidate_live_authorizations().await, 1);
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
