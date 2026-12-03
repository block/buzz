//! A channel subscription selects and verifies its signer by agent pubkey.
use super::*;
use crate::fanout::Fanout;
use crate::store::{ApplyOutcome, Registration};

struct SelectedSigner {
    expected: PublicKey,
    key: Keys,
}

#[async_trait]
impl MessageSigner for SelectedSigner {
    async fn identity(&self, bound_agent: Option<PublicKey>) -> Result<Identity, SignerError> {
        assert_eq!(bound_agent, Some(self.expected));
        Ok(Identity::Local(Arc::new(self.key.clone())))
    }
}

#[tokio::test]
async fn person_owned_subscription() {
    exercise(Arc::new(MemoryStore::default()), None).await;
}

pub(super) async fn exercise(store: Arc<dyn Store>, pool: Option<&sqlx::PgPool>) {
    let agent = Keys::generate();
    let owner = Keys::generate();
    let integration_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let mut registration = Operation {
        operation_id: Uuid::new_v4(),
        revision: 1,
        integration_id,
        mutation: Mutation::PutIntegration {
            create: true,
            registration: Some(Registration {
                agent: agent.public_key(),
                owner: owner.public_key(),
                secret: Some(("test".into(), vec![1])),
            }),
            community_host: "relay.example.org".into(),
            provider: Provider::Github,
            config: IntegrationConfig::default(),
        },
    };
    assert!(matches!(
        store.apply(registration.clone(), t0()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    let mut subscriptions = crate::channel_subscriptions::fixtures::TestSubscriptions::default();
    subscriptions
        .add(integration_id, agent.public_key(), channel_id, "true")
        .await;
    let subscriptions = Arc::new(subscriptions);
    let item = |id: &str| NewDelivery {
        integration_id,
        delivery_id: id.into(),
        event_type: "push".into(),
        provider_timestamp: None,
        headers: serde_json::json!({}),
        body: b"{}".to_vec(),
        received_at: t0(),
    };
    let fanout = Fanout {
        store: store.clone(),
        subscriptions: subscriptions.clone(),
        concurrency: 1,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };
    let relay = FakeRelay::new(vec![SubmitResult::Accepted, SubmitResult::Accepted]);
    let mut sender = Sender {
        store: store.clone(),
        client: relay.clone(),
        signer: Arc::new(SelectedSigner {
            expected: agent.public_key(),
            key: owner,
        }),
        scheme: RelayScheme::Https,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };

    store.insert_delivery(item("person")).await.unwrap();
    fanout.run_once().await.unwrap();
    let claim = || store.claim_due_messages(one_second_later(), Duration::minutes(1), 1);
    let message = claim().await.unwrap().pop().unwrap();
    assert!(matches!(
        sender.attempt(&message).await,
        ForwardOutcome::Failed { .. }
    ));
    assert!(relay.seen.lock().unwrap().is_empty());
    sender.signer = Arc::new(SelectedSigner {
        expected: agent.public_key(),
        key: agent.clone(),
    });
    let result = sender.attempt(&message).await;
    assert!(matches!(result, ForwardOutcome::Accepted { .. }));
    store
        .complete_message(&message, result, one_second_later())
        .await
        .unwrap();
    {
        let seen = relay.seen.lock().unwrap();
        let (_, event, request_key) = &seen[0];
        event.verify().unwrap();
        assert_eq!(
            (event.pubkey, *request_key),
            (agent.public_key(), agent.public_key())
        );
        assert_eq!(event.kind, CHANNEL_MESSAGE_KIND);
        assert_eq!(event.content, "github: push");
        assert!(event
            .tags
            .iter()
            .any(|t| t.as_slice() == ["h", &channel_id.to_string()]));
    }

    store.insert_delivery(item("journal")).await.unwrap();
    fanout.run_once().await.unwrap();
    let previous = claim().await.unwrap().pop().unwrap();
    let now = one_second_later() + Duration::minutes(2);
    let current = store
        .claim_due_messages(now, Duration::seconds(1), 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let signer: Arc<dyn NostrSigner> = Arc::new(agent.clone());
    let event = build_message_event(&signer, &current).await.unwrap();
    assert!(!store.save_signed_event(&previous, &event).await.unwrap());
    assert!(store.save_signed_event(&current, &event).await.unwrap());
    assert!(!store.save_signed_event(&current, &event).await.unwrap());

    let restamp = || ForwardOutcome::Restamp {
        error: "expired".into(),
    };
    store
        .complete_message(&previous, restamp(), now)
        .await
        .unwrap();
    let now = now + Duration::seconds(2);
    let leased = store
        .claim_due_messages(now, Duration::seconds(1), 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(leased.signed_event, Some(event));
    store
        .complete_message(&leased, restamp(), now)
        .await
        .unwrap();
    let fresh = store
        .claim_due_messages(now, Duration::seconds(1), 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(fresh.signed_event.is_none());
    let event = build_message_event(&signer, &fresh).await.unwrap();
    assert!(store.save_signed_event(&fresh, &event).await.unwrap());
    store
        .complete_message(
            &fresh,
            ForwardOutcome::Accepted {
                event_id: event.id.to_hex(),
            },
            now,
        )
        .await
        .unwrap();

    if let Some(pool) = pool {
        // A fixture stands in for future channel enrolment. Person authorization
        // cannot adopt the binding, and the worker still selects the same agent.
        let channel_owner = Uuid::new_v4();
        let mixed = sqlx::query("UPDATE webhook_gateway_agent_bindings SET owner_channel_id = $2 WHERE integration_id = $1")
            .bind(integration_id).bind(channel_owner).execute(pool).await.unwrap_err();
        assert_eq!(
            mixed.as_database_error().unwrap().constraint(),
            Some("webhook_gateway_one_owner")
        );
        sqlx::query("UPDATE webhook_gateway_agent_bindings SET owner_pubkey = NULL, owner_channel_id = $2 WHERE integration_id = $1")
            .bind(integration_id).bind(channel_owner).execute(pool).await.unwrap();
        let Mutation::PutIntegration { create, .. } = &mut registration.mutation else {
            unreachable!();
        };
        *create = false;
        registration.revision += 1;
        registration.operation_id = Uuid::new_v4();
        assert_eq!(
            store.apply(registration, t0()).await.unwrap(),
            ApplyOutcome::BindingConflict
        );
        store.insert_delivery(item("channel")).await.unwrap();
        fanout.run_once().await.unwrap();
        let message = claim().await.unwrap().pop().unwrap();
        assert_eq!(message.required_author, Some(agent.public_key()));
        let outcome = sender.attempt(&message).await;
        assert!(matches!(outcome, ForwardOutcome::Accepted { .. }));
        store
            .complete_message(&message, outcome, one_second_later())
            .await
            .unwrap();
    }
}
