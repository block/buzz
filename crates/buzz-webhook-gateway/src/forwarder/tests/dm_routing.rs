//! A lost open response must never redirect a retry after the owner edits CEL.
use super::*;
use crate::fanout::Fanout;
use crate::relay_client::{dm::RelayDmOpener, NetworkRelayClient};
use crate::store::{ApplyOutcome, DeliveryMode, IntegrationExpressions, Registration};
use axum::{routing::post, Json, Router};
use serde_json::json;

#[tokio::test]
async fn dm_open_retry_preserves_recipient_and_content() {
    exercise(Arc::new(MemoryStore::default())).await;
}

pub(super) async fn exercise(store: Arc<dyn Store>) {
    let agent = Keys::generate();
    let author = agent.public_key();
    let recipient = Keys::generate().public_key();
    let channel = Uuid::new_v4();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let scheme = RelayScheme::HttpOnPort(port.try_into().unwrap());
    let events = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let api = Router::new().route(
        "/events",
        post(move |Json(event): Json<Event>| {
            let observed = Arc::clone(&observed);
            async move {
                event.verify().unwrap();
                let mut observed = observed.lock().unwrap();
                let reply = match observed.len() {
                    0 => "duplicate: already processed".into(),
                    // An older relay returns a channel but cannot guard the eventual post.
                    1 => format!(
                        "response:{}",
                        json!({"created": false, "channel_id": channel})
                    ),
                    _ => format!(
                        "response:{}",
                        json!({"created":false,"channel_id":channel,"dm_recipient":recipient})
                    ),
                };
                let ack = json!({"event_id":event.id,"accepted":true,"message":reply});
                observed.push(event);
                Json(ack)
            }
        }),
    );
    let server = tokio::spawn(async { axum::serve(listener, api).await.unwrap() });
    let client = Arc::new(
        NetworkRelayClient::new()
            .unwrap()
            .with_dm_communities(["localhost".to_owned()].into()),
    );
    let signer: Arc<dyn MessageSigner> = Arc::new(GatewayKeySigner::new(agent));
    let integration_id = Uuid::new_v4();
    let config = IntegrationConfig {
        delivery_mode: DeliveryMode::CallerSelectsDm,
        expressions: IntegrationExpressions {
            recipient_pubkey_expr: Some("payload.user_id".into()),
            message_expr: Some("payload.message".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let owner = Keys::generate().public_key();
    let create = Operation {
        integration_id,
        operation_id: Uuid::new_v4(),
        revision: 1,
        mutation: Mutation::CreateIntegration {
            community_host: "localhost".into(),
            provider: Provider::Internal,
            registration: Some(Registration {
                agent: author,
                owner,
                secret: Some(vec![1]),
            }),
            config: config.clone(),
        },
    };
    assert!(matches!(
        store.apply(create, t0()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    let owned = store
        .owned_integrations("localhost", owner, None, 1)
        .await
        .unwrap();
    assert_eq!(owned[0].config, config);
    let secret_id = seed_test_secret(store.as_ref(), integration_id, t0()).await;
    let payload = json!({
        "user_id": recipient.to_hex().to_uppercase(),
        "message": "initial message",
        "other": Keys::generate().public_key(),
    });
    let delivery = NewDelivery {
        integration_id,
        secret_id,
        delivery_id: "dm-attempt".into(),
        event_type: "webhook".into(),
        received_at: t0(),
        body: serde_json::to_vec(&payload).unwrap(),
    };
    store.insert_delivery(delivery).await.unwrap();
    let mut fanout = Fanout {
        store: store.clone(),
        subscriptions: Arc::new(
            crate::channel_subscriptions::fixtures::TestSubscriptions::default(),
        ),
        dm_opener: Some(Arc::new(RelayDmOpener {
            client: client.clone(),
            signer: signer.clone(),
            scheme,
        })),
        concurrency: 1,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    let edit = Operation {
        integration_id,
        operation_id: Uuid::new_v4(),
        revision: 2,
        mutation: Mutation::ReplaceExpressions {
            binding: None,
            expressions: IntegrationExpressions {
                recipient_pubkey_expr: Some("payload.other".into()),
                ..Default::default()
            },
        },
    };
    assert!(matches!(
        store.apply(edit, t0()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    fanout.now = || t0() + Duration::minutes(2);
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    fanout.now = || t0() + Duration::minutes(4);
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    let forwarder = Forwarder {
        store,
        client,
        signer,
        scheme,
        concurrency: 1,
        retry_max_age: Duration::hours(1),
        now: fanout.now,
    };
    assert_eq!(forwarder.run_once().await.unwrap(), 1);
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert_ne!(events[0].id, events[1].id);
    assert_ne!(events[1].id, events[2].id);
    for command in &events[..3] {
        assert_eq!(command.pubkey, author);
        assert_eq!(
            u32::from(command.kind.as_u16()),
            buzz_core::kind::KIND_DM_OPEN
        );
        assert_eq!(
            command.tags.public_keys().copied().collect::<Vec<_>>(),
            [recipient]
        );
    }
    let message = &events[3];
    assert_eq!(message.pubkey, author);
    assert_eq!(message.kind, CHANNEL_MESSAGE_KIND);
    assert_eq!(message.content, "initial message");
    assert!(message
        .tags
        .iter()
        .any(|t| t.as_slice() == ["h", &channel.to_string()]));
    for e in events.iter() {
        assert_eq!(buzz_core::dm_recipient::recipient(e), Ok(Some(recipient)));
    }
    server.abort();
}
