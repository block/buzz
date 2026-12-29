use super::*;
use futures_util::{SinkExt, StreamExt};
use nostr::Keys;
use nostr::{EventBuilder, Kind, NostrSigner, Tag, Timestamp};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

fn channel(keys: &Keys, id: Uuid, name: &str, time: u64) -> Event {
    EventBuilder::new(Kind::Custom(39000), "")
        .custom_created_at(Timestamp::from_secs(time))
        .tags([
            Tag::identifier(id.to_string()),
            Tag::parse(["name", name]).unwrap(),
            Tag::parse(["t", "stream"]).unwrap(),
            Tag::parse(["public"]).unwrap(),
        ])
        .sign_with_keys(keys)
        .unwrap()
}

enum Reply {
    Events(Vec<Event>),
    Closed(&'static str),
    Notice,
}

// Drive a real authenticated session. Assert the complete wire filters below
// so a directory scan or a missing UUID confirmation fails the test.
async fn scripted_lookup(author: PublicKey, replies: Vec<Reply>) -> Result<Uuid, SignerError> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = serve(listener, author, replies);
    let signer: Arc<dyn NostrSigner> = Arc::new(Keys::generate());
    let mut relay = RelaySession::connect(&url, &signer, None, &url)
        .await
        .unwrap();
    let result = lookup(&mut relay, "ops", author).await;
    drop(relay);
    server.await.unwrap();
    result
}

#[tokio::test]
async fn point_lookup_confirms_the_exact_event() {
    let keys = Keys::generate();
    let id = Uuid::new_v4();
    let found = channel(&keys, id, "Ops", 1);
    let lookup = |confirmation| {
        scripted_lookup(
            keys.public_key(),
            vec![Reply::Events(vec![found.clone()]), confirmation],
        )
    };
    assert_eq!(
        lookup(Reply::Events(vec![found.clone()])).await.unwrap(),
        id
    );
    for confirmation in [
        Reply::Events(vec![channel(&keys, id, "new", 2)]),
        Reply::Events(vec![channel(&keys, id, "Ops", 2)]),
        Reply::Events(vec![channel(&keys, Uuid::new_v4(), "Ops", 1)]),
        Reply::Events(vec![]),
        Reply::Closed(NOT_FOUND),
        Reply::Closed(AMBIGUOUS),
    ] {
        assert!(matches!(
            lookup(confirmation).await,
            Err(SignerError::Unavailable(_))
        ));
    }
}

#[tokio::test]
async fn only_explicit_misses_or_ambiguity_are_terminal() {
    let keys = Keys::generate();
    let lookup = |reply| scripted_lookup(keys.public_key(), vec![reply]);
    let duplicates = vec![
        channel(&keys, Uuid::new_v4(), "Ops", 1),
        channel(&keys, Uuid::new_v4(), "ops", 2),
    ];
    for reply in [
        Reply::Closed(NOT_FOUND),
        Reply::Closed(AMBIGUOUS),
        Reply::Events(duplicates),
    ] {
        assert!(matches!(
            lookup(reply).await,
            Err(SignerError::Unconfigured(_))
        ));
    }
    let event = channel(&keys, Uuid::new_v4(), "ops", 2);
    for reply in [
        Reply::Events(vec![]), // an older relay ignores the extension
        Reply::Events(vec![channel(&keys, Uuid::new_v4(), "unrelated", 1)]),
        Reply::Events(vec![channel(&Keys::generate(), Uuid::new_v4(), "ops", 1)]),
        Reply::Events(vec![event.clone(), event]),
        Reply::Closed("unsupported: channel name query"),
        Reply::Closed("error: database error"),
        Reply::Closed("restricted: insufficient scope"),
        Reply::Notice,
    ] {
        assert!(matches!(
            lookup(reply).await,
            Err(SignerError::Unavailable(_))
        ));
    }
}

fn serve(
    listener: tokio::net::TcpListener,
    author: PublicKey,
    replies: Vec<Reply>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        ws.send(Message::text(json!(["AUTH", "challenge"]).to_string()))
            .await
            .unwrap();
        let auth: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        ws.send(Message::text(
            json!(["OK", auth[1]["id"], true, ""]).to_string(),
        ))
        .await
        .unwrap();
        let mut confirm = None;
        for reply in replies {
            let req = loop {
                let frame: Value =
                    serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                if frame[0] != "CLOSE" {
                    break frame;
                }
            };
            assert_eq!(req[0], "REQ");
            assert_eq!(req.as_array().unwrap().len(), 3);
            let mut expected = json!({
                "kinds": [39000], "authors": [author.to_hex()],
                "#t": ["buzz:channel-name"], "#n": ["ops"], "limit": 2
            });
            if let Some(id) = confirm {
                expected["#d"] = json!([id]);
            }
            assert_eq!(req[2], expected);
            let terminal = match reply {
                Reply::Events(events) => {
                    for event in events {
                        confirm = listed_channel_id(&event, "ops");
                        ws.send(Message::text(json!(["EVENT", req[1], event]).to_string()))
                            .await
                            .unwrap();
                    }
                    json!(["EOSE", req[1]])
                }
                Reply::Closed(reason) => json!(["CLOSED", req[1], reason]),
                Reply::Notice => json!(["NOTICE", "unsupported"]),
            };
            ws.send(Message::text(terminal.to_string())).await.unwrap();
        }
        // Keep the connection alive while the client closes its last subscription.
        while let Some(Ok(_)) = ws.next().await {}
    })
}

mod postgres_tests {
    use super::*;
    use crate::postgres::PostgresStore;
    use crate::store::{IntegrationConfig, Provider};
    use async_trait::async_trait;

    /// Every binding miss reaches the signer, so this marks a miss without a relay.
    struct NoSigner;

    #[async_trait]
    impl MessageSigner for NoSigner {
        async fn identity(&self, _: Option<PublicKey>) -> Result<Identity, SignerError> {
            Err(SignerError::Unconfigured("binding miss".into()))
        }
    }

    #[tokio::test]
    async fn resolver_counts_channel_name_characters() {
        let integration = Uuid::new_v4();
        let resolver = ChannelNames::new(
            PgPool::connect_lazy("postgres://localhost/unused").unwrap(),
            Arc::new(NoSigner),
            RelayScheme::Https,
            None,
            integration,
            Keys::generate().public_key(),
        );
        let delivery = ClaimedDelivery {
            community_host: "relay.example.org".into(),
            source_agent: None,
            config: IntegrationConfig::default(),
            integration_id: integration,
            delivery_id: "delivery".into(),
            provider: Provider::Github,
            event_type: "push".into(),
            body: b"{}".to_vec(),
            received_at: chrono::Utc::now(),
            attempts: 0,
        };
        let limit = buzz_core::channel::MAX_CHANNEL_NAME_CHARS;
        for name in ["é".repeat(limit), format!("#{}", "é".repeat(limit))] {
            assert!(matches!(
                resolver.resolve(&delivery, &name).await,
                Err(SignerError::Unconfigured(e)) if e == "channel-name routing requires a registered source-agent"
            ));
        }
        for name in ["é".repeat(limit + 1), "a".repeat(limit + 1)] {
            assert!(matches!(
                resolver.resolve(&delivery, &name).await,
                Err(SignerError::Unconfigured(e)) if e == "invalid channel_name"
            ));
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
    async fn resolver_uses_scoped_durable_and_cached_bindings() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap();
        let pool = PgPool::connect(&url).await.unwrap();
        PostgresStore::migrate_scratch(&pool).await.unwrap();

        let integration = Uuid::new_v4();
        let agent = Keys::generate().public_key();
        let delivery =
            |host: &str, integration_id: Uuid, agent: Option<PublicKey>| ClaimedDelivery {
                community_host: host.into(),
                source_agent: agent,
                config: IntegrationConfig::default(),
                integration_id,
                delivery_id: "delivery".into(),
                provider: Provider::Github,
                event_type: "push".into(),
                body: b"{}".to_vec(),
                received_at: chrono::Utc::now(),
                attempts: 0,
            };
        let base = delivery("relay.example.org", integration, Some(agent));
        let other_host = delivery("other.example.org", integration, Some(agent));
        let other_integration = delivery("relay.example.org", Uuid::new_v4(), Some(agent));
        let other_agent = delivery(
            "relay.example.org",
            integration,
            Some(Keys::generate().public_key()),
        );
        let bindings = [&base, &other_host, &other_integration, &other_agent]
            .map(|delivery| (delivery, Uuid::new_v4()));
        for (delivery, channel) in bindings {
            sqlx::query("INSERT INTO webhook_gateway_channel_name_bindings (community_host,integration_id,agent,channel_name,channel_id) VALUES ($1,$2,$3,'ops',$4)")
            .bind(&delivery.community_host)
            .bind(delivery.integration_id)
            .bind(delivery.source_agent.unwrap().to_hex())
            .bind(channel)
            .execute(&pool)
            .await
            .unwrap();
        }
        let resolver = |pool: PgPool| {
            ChannelNames::new(
                pool,
                Arc::new(NoSigner),
                RelayScheme::Https,
                None,
                integration,
                Keys::generate().public_key(),
            )
        };
        let miss = |result: Result<Uuid, SignerError>| {
            assert!(
                matches!(&result, Err(SignerError::Unconfigured(e)) if e == "binding miss"),
                "{result:?}"
            );
        };

        let first = resolver(pool.clone());
        for (delivery, channel) in bindings {
            assert_eq!(first.resolve(delivery, "#OPS").await.unwrap(), channel);
        }
        miss(first.resolve(&base, "unbound").await);

        // A new resolver has an empty cache, so these come from Postgres.
        let restarted_pool = PgPool::connect(&url).await.unwrap();
        let restarted = resolver(restarted_pool.clone());
        for (delivery, channel) in bindings {
            assert_eq!(restarted.resolve(delivery, "ops").await.unwrap(), channel);
        }

        restarted_pool.close().await;
        for (delivery, channel) in bindings {
            assert_eq!(restarted.resolve(delivery, "#Ops").await.unwrap(), channel);
        }
        assert!(matches!(
            restarted.resolve(&base, "unbound").await,
            Err(SignerError::Unavailable(_))
        ));

        // Invalid input is refused before the closed store is consulted.
        let too_long = "x".repeat(256);
        for name in ["", "#", "nul\0name", too_long.as_str()] {
            let result = restarted.resolve(&base, name).await;
            assert!(
                matches!(&result, Err(SignerError::Unconfigured(e)) if e == "invalid channel_name"),
                "{name:?}: {result:?}"
            );
        }
        let unregistered = delivery("relay.example.org", integration, None);
        assert!(matches!(
            restarted.resolve(&unregistered, "ops").await,
            Err(SignerError::Unconfigured(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
    async fn named_delivery_routes_persists_and_respects_deletion() {
        use crate::fanout::Fanout;
        use crate::store::{
            seed_test_secret, DeliveryMode, IntegrationExpressions, Mutation, NewDelivery,
            Operation, Registration, Store,
        };
        let pool = PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        PostgresStore::migrate_scratch(&pool).await.unwrap();
        let store = Arc::new(PostgresStore::new(pool.clone()));
        let agent = Keys::generate();
        let owner = Keys::generate().public_key();
        let author = Keys::generate();
        let integration_id = Uuid::new_v4();
        let host = "127.0.0.1";
        let now = chrono::Utc::now();
        let config = IntegrationConfig {
            delivery_mode: DeliveryMode::CallerSelectsChannel,
            expressions: IntegrationExpressions {
                channel_expr: Some("payload.channel_id".into()),
                message_expr: Some("payload.message".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    revision: 1,
                    integration_id,
                    mutation: Mutation::CreateIntegration {
                        registration: Some(Registration {
                            agent: agent.public_key(),
                            owner,
                            secret: Some(vec![1]),
                        }),
                        community_host: host.into(),
                        provider: Provider::Internal,
                        config: config.clone(),
                    },
                },
                now,
            )
            .await
            .unwrap();
        let body = json!({"channel_name":"ops","message":"alert"})
            .to_string()
            .into_bytes();
        store
            .insert_delivery(NewDelivery {
                integration_id,
                secret_id: seed_test_secret(store.as_ref(), integration_id, now).await,
                delivery_id: "first".into(),
                event_type: "alert".into(),
                body: body.clone(),
                received_at: now,
            })
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let event = channel(&author, id, "ops", 1);
        let resolver = |port: u16| {
            ChannelNames::new(
                pool.clone(),
                Arc::new(crate::signer::GatewayKeySigner::new(agent.clone())),
                RelayScheme::HttpOnPort(port.try_into().unwrap()),
                None,
                integration_id,
                author.public_key(),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = serve(
            listener,
            author.public_key(),
            vec![
                Reply::Events(vec![event.clone()]),
                Reply::Events(vec![event.clone()]),
            ],
        );
        let fanout = Fanout {
            store: store.clone(),
            subscriptions: Arc::new(
                crate::channel_subscriptions::fixtures::TestSubscriptions::default(),
            ),
            concurrency: 1,
            retry_max_age: chrono::Duration::hours(1),
            now: chrono::Utc::now,
            channel_names: None,
        }
        .with_channel_names(Arc::new(resolver(port)));
        assert_eq!(fanout.run_once().await.unwrap(), 1);
        let queued = sqlx::query_scalar::<_,Uuid>("SELECT channel_id FROM webhook_gateway_messages WHERE integration_id=$1 AND state='queued'")
            .bind(integration_id).fetch_all(&pool).await.unwrap();
        assert_eq!(queued, vec![id]);
        server.await.unwrap();
        let delivery = ClaimedDelivery {
            community_host: host.into(),
            source_agent: Some(agent.public_key()),
            config,
            integration_id,
            delivery_id: "next".into(),
            provider: Provider::Internal,
            event_type: "alert".into(),
            body,
            received_at: now,
            attempts: 0,
        };
        assert_eq!(resolver(port).resolve(&delivery, "ops").await.unwrap(), id);
        assert!(store
            .delete_owned_integration(integration_id, host, owner, chrono::Utc::now())
            .await
            .unwrap());
        let bindings = || {
            sqlx::query_scalar::<_,i64>("SELECT count(*) FROM webhook_gateway_channel_name_bindings WHERE integration_id=$1").bind(integration_id)
        };
        assert_eq!(bindings().fetch_one(&pool).await.unwrap(), 0);
        // A worker that claimed before deletion must not recreate the binding.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let late = resolver(listener.local_addr().unwrap().port());
        let server = serve(
            listener,
            author.public_key(),
            vec![
                Reply::Events(vec![event.clone()]),
                Reply::Events(vec![event]),
            ],
        );
        let result = late.resolve(&delivery, "ops").await;
        assert_eq!(bindings().fetch_one(&pool).await.unwrap(), 0);
        assert!(matches!(result, Err(SignerError::Unavailable(_))));
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
    async fn concurrent_misses_share_one_query_then_expire() {
        let pool = PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        PostgresStore::migrate_scratch(&pool).await.unwrap();
        let agent = Keys::generate();
        let author = Keys::generate();
        let duplicates = vec![
            channel(&author, Uuid::new_v4(), "ops", 1),
            channel(&author, Uuid::new_v4(), "ops", 2),
        ];
        for (reply, reason) in [
            (Reply::Closed(NOT_FOUND), "channel name not found"),
            (Reply::Events(duplicates), "channel name is ambiguous"),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let delivery = ClaimedDelivery {
                community_host: "127.0.0.1".into(),
                source_agent: Some(agent.public_key()),
                config: IntegrationConfig::default(),
                integration_id: Uuid::new_v4(),
                delivery_id: "delivery".into(),
                provider: Provider::Internal,
                event_type: "alert".into(),
                body: b"{}".to_vec(),
                received_at: chrono::Utc::now(),
                attempts: 0,
            };
            let resolver = ChannelNames::new(
                pool.clone(),
                Arc::new(crate::signer::GatewayKeySigner::new(agent.clone())),
                RelayScheme::HttpOnPort(port.try_into().unwrap()),
                None,
                delivery.integration_id,
                author.public_key(),
            );
            // An unsupported relay's empty EOSE must leave the next caller
            // free to query again immediately, before the negative TTL.
            let socket = listener.into_std().unwrap();
            let listener = tokio::net::TcpListener::from_std(socket.try_clone().unwrap()).unwrap();
            let old = serve(listener, author.public_key(), vec![Reply::Events(vec![])]);
            assert!(matches!(
                resolver.resolve(&delivery, "ops").await,
                Err(SignerError::Unavailable(_))
            ));
            old.await.unwrap();
            let listener = tokio::net::TcpListener::from_std(socket).unwrap();
            let server = serve(listener, author.public_key(), vec![reply]);
            let results =
                futures_util::future::join_all((0..16).map(|_| resolver.resolve(&delivery, "ops")))
                    .await;
            server.await.unwrap();
            for result in results {
                assert!(
                    matches!(result,Err(SignerError::Unconfigured(ref e)) if e==reason),
                    "{result:?}"
                );
            }
            // The relay is gone. After expiry, another lookup must attempt a connection.
            tokio::time::pause();
            tokio::time::advance(MISS_TTL).await;
            tokio::time::resume();
            assert!(matches!(
                resolver.resolve(&delivery, "ops").await,
                Err(SignerError::Unavailable(_))
            ));
        }
    }
}
