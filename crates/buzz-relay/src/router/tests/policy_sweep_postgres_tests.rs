mod postgres_tests {
    use super::super::postgres_tests::real_db_state;
    use super::super::*;
    use buzz_db::Scope;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn frame(client: &mut Client, stage: &str) -> Message {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let message = client.next().await.unwrap().unwrap();
                match message {
                    Message::Ping(_) => {
                        client.flush().await.unwrap();
                    }
                    Message::Pong(_) => {}
                    message => return message,
                }
            }
        })
        .await
        .unwrap_or_else(|error| panic!("{stage}: {error}"))
    }

    async fn authenticated_socket(
        addr: std::net::SocketAddr,
        host: &str,
        path: &str,
        key: &nostr::Keys,
        assertion: Option<&str>,
    ) -> Client {
        let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
        request.headers_mut().insert("host", host.parse().unwrap());
        if let Some(token) = assertion {
            request.headers_mut().insert(
                "nostr-federated-identity",
                format!("Bearer {token}").parse().unwrap(),
            );
        }
        let (mut client, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let Message::Text(challenge) = frame(&mut client, "challenge").await else {
            panic!("challenge")
        };
        let challenge: serde_json::Value = serde_json::from_str(&challenge).unwrap();
        let challenge = challenge[1].as_str().unwrap();
        let event = nostr::EventBuilder::new(nostr::Kind::Authentication, "")
            .tag(nostr::Tag::parse(["relay", &format!("ws://{host}")]).unwrap())
            .tag(nostr::Tag::parse(["challenge", challenge]).unwrap())
            .sign_with_keys(key)
            .unwrap();
        let auth = serde_json::json!(["AUTH", event]);
        client
            .send(Message::Text(auth.to_string().into()))
            .await
            .unwrap();
        loop {
            let Message::Text(text) = frame(&mut client, "authenticated socket").await else {
                panic!("admission closed")
            };
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            if value[0] == "OK" {
                assert_eq!(value[2], true, "{value}");
                break;
            }
            assert!(value["type"] != "error", "{value}");
        }
        client
    }

    async fn ping_round_trip(client: &mut Client) {
        client
            .send(Message::Ping(bytes::Bytes::from_static(b"live")))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match client.next().await.unwrap().unwrap() {
                    Message::Pong(bytes) => {
                        assert_eq!(bytes.as_ref(), b"live");
                        break;
                    }
                    Message::Ping(_) => {
                        client.flush().await.unwrap();
                    }
                    Message::Close(close) => panic!("unexpected close {close:?}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn sweep_closes_idle_root_and_late_registrations_after_read_recovery() {
        use crate::nip_fi_core::test_support::{
            assertion_verifier, sign_assertion, TEST_COMMUNITY_URI, TEST_ISSUER,
        };
        use buzz_db::community_auth::{PolicyOutcome, PolicyRequest, UpgradeRequest};
        let base = real_db_state().await.unwrap();
        let mut configured = (*base).clone();
        let config = Arc::make_mut(&mut configured.config);
        config.nip_fi.mode = buzz_auth::NipFiMode::Shadow;
        config.nip_fi_changes = false;
        config.nip_fi.max_connection_lifetime_secs = 3600;
        config.nip_fi.communities = crate::nip_fi_config::NipFiCommunities::for_test_any_host(
            TEST_COMMUNITY_URI,
            &[TEST_ISSUER],
        );
        configured.nip_fi_verifier = Some(Arc::new(assertion_verifier(
            buzz_auth::TokenClass::DedicatedNipFi,
        )));
        configured.nip_fi_deny_map = Some(Arc::new(buzz_auth::NipFiDenyMap::new(
            16,
            vec![buzz_auth::IssuerCapacity {
                issuer: TEST_ISSUER.into(),
                capacity: 16,
            }],
        )));
        let redis = buzz_pubsub::redis_connection(&std::env::var("REDIS_URL").unwrap()).unwrap();
        configured.admission_rate_limiter =
            Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(redis));
        let state = Arc::new(configured);
        let key = nostr::Keys::generate();
        let owner = key.public_key().to_hex();
        let host = format!("dark-target-{}.example", uuid::Uuid::new_v4());
        let created = state
            .db
            .create_community_with_owner_and_nip_fi_issuers(
                Scope::Fleet,
                &host,
                &owner,
                &[TEST_ISSUER.into()],
                &key,
            )
            .await
            .unwrap();
        let buzz_db::CreateCommunityWithOwnerResult::Created(row) = created.outcome else {
            panic!("target")
        };
        let free_host = format!("dark-free-{}.example", uuid::Uuid::new_v4());
        let buzz_db::CreateCommunityWithOwnerResult::Created(free_row) = state
            .db
            .create_community_with_owner(Scope::Fleet, &free_host, &owner, &key)
            .await
            .unwrap()
            .outcome
        else {
            panic!("free")
        };
        state
            .db
            .ensure_user(Scope::Home(row.id), &key.public_key().to_bytes())
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state.clone())
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut root = authenticated_socket(addr, &host, "/", &key, None).await;
        let mut free = authenticated_socket(addr, &free_host, "/", &key, None).await;

        // A callback already admitted under optional policy registers only after
        // the sweep.
        let (arrived, release) = crate::nip_fi_test_hooks::community_registration_hook::arm(row.id);
        let mut late_request = format!("ws://{addr}/").into_client_request().unwrap();
        late_request
            .headers_mut()
            .insert("host", host.parse().unwrap());
        let (mut late, _) = tokio_tungstenite::connect_async(late_request)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), arrived)
            .await
            .unwrap()
            .unwrap();
        let request = UpgradeRequest {
            operation_id: uuid::Uuid::new_v4(),
            community_id: *row.id.as_uuid(),
            expected_host: host.clone(),
            actor_pubkey: owner.clone(),
            expected_owner_pubkey: owner.clone(),
            expected_issuer: TEST_ISSUER.into(),
            operator_pubkey: owner,
        };
        let PolicyOutcome::Accepted(record) = state
            .db
            .set_community_nip_fi_policy(
                Scope::Home(buzz_core::CommunityId::from_uuid(request.community_id)),
                &PolicyRequest {
                    tuple: request.clone(),
                    requires_nip_fi: true,
                    expected_policy_generation: 0,
                    expected_requires_nip_fi: false,
                },
                Ok(()),
            )
            .await
            .unwrap()
        else {
            panic!("enable")
        };

        // No invalidation or request on an existing client. A writer table lock
        // blocks real policy reads until their 500ms budget expires.
        let mut lock = state.db.pool().begin().await.unwrap();
        sqlx::query("LOCK TABLE communities IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), state.revalidate_live_communities())
                .await
                .unwrap(),
            0
        );
        lock.rollback().await.unwrap();

        let token = sign_assertion("nip-fi+jwt", &key.public_key().to_hex(), None);
        let mut compliant = authenticated_socket(addr, &host, "/", &key, Some(&token)).await;
        // Explicit Off and repair mode retain lifecycle-only sweep behavior.
        for mode in [
            buzz_auth::NipFiMode::Off,
            buzz_auth::NipFiMode::DenyProtected,
        ] {
            let mut bypass = (*state).clone();
            Arc::make_mut(&mut bypass.config).nip_fi.mode = mode;
            assert_eq!(bypass.revalidate_live_communities().await, 0);
        }
        assert_eq!(state.revalidate_live_communities().await, 1);
        policy_close(&mut root).await;
        release.notify_one();
        assert!(matches!(
            frame(&mut late, "late root registers").await,
            Message::Text(_)
        ));
        assert_eq!(state.revalidate_live_communities().await, 1);
        policy_close(&mut late).await;

        assert_eq!(state.revalidate_live_communities().await, 0);
        for client in [&mut compliant, &mut free] {
            ping_round_trip(client).await;
        }
        // A shadow rollout closes a stored-Optional cohort member's socket;
        // the same community outside the cohort keeps it.
        let free_bucket = crate::nip_fi_config::rollout_bucket(*free_row.id.as_uuid());
        for (percent, closed) in [(free_bucket, 0), (free_bucket + 1, 1)] {
            let mut rollout = (*state).clone();
            Arc::make_mut(&mut rollout.config).nip_fi.enforce_percent = percent;
            assert_eq!(
                rollout.revalidate_live_communities().await,
                closed,
                "{percent}"
            );
        }
        policy_close(&mut free).await;
        let mut free = authenticated_socket(addr, &free_host, "/", &key, None).await;
        // Global Enforce also closes an optional community's legacy socket.
        let mut enforce = (*state).clone();
        Arc::make_mut(&mut enforce.config).nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        assert_eq!(enforce.revalidate_live_communities().await, 1);
        policy_close(&mut free).await;
        ping_round_trip(&mut compliant).await;
        let status = state
            .db
            .community_auth_policy_status(
                Scope::Fleet,
                record.acceptance.operation_id,
                &request.operator_pubkey,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.acceptance.state, "pending");
        assert_eq!(
            status.acceptance.pending_reasons,
            vec!["connection_closure_unverified"]
        );
        drop((compliant, free));
        server.abort();
        let _ = server.await;
    }

    async fn policy_close(client: &mut Client) {
        loop {
            if let Message::Close(Some(close)) = frame(client, "policy close").await {
                assert_eq!(u16::from(close.code), 1008);
                assert_eq!(close.reason, "community authentication upgraded");
                let _ = client.flush().await;
                break;
            }
        }
    }
}
