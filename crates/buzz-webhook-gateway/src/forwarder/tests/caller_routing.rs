use super::*;
use crate::fanout::Fanout;
use crate::postgres::PostgresStore;
use crate::store::{
    ApplyOutcome, DeliveryMode, DeliveryPage, InsertOutcome, MessageCounts, Registration,
    SubscriptionChange, SubscriptionWrite, WriteOutcome,
};
use serde_json::{json, Value};

#[tokio::test]
async fn caller_routing_memory() {
    exercise(Arc::new(MemoryStore::default()), None).await;
}

mod postgres_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
    async fn migration_schema_and_caller_routing() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap();
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        PostgresStore::migrate_scratch(&pool).await.unwrap();
        verify_schema(&pool).await;
        let store: Arc<dyn Store> = Arc::new(PostgresStore::new(pool.clone()));
        exercise(store.clone(), Some(&pool)).await;
        super::super::registered_subscriptions::exercise(store, Some(&pool)).await;
    }
}

async fn exercise(store: Arc<dyn Store>, pool: Option<&sqlx::PgPool>) {
    let agent = Keys::generate();
    let integration_id = Uuid::new_v4();
    let op = Operation {
        operation_id: Uuid::new_v4(),
        revision: 1,
        integration_id,
        mutation: Mutation::PutIntegration {
            registration: Some(Registration {
                agent: agent.public_key(),
                owner: Keys::generate().public_key(),
                secret: Some(("test".into(), vec![1])),
            }),
            community_host: "relay.example.org".into(),
            provider: Provider::Github,
            config: IntegrationConfig {
                delivery_mode: DeliveryMode::CallerSelectsChannel,
                channel_expr: Some("payload.destination_channel_id".into()),
                message_expr: Some("payload.message".into()),
                ..Default::default()
            },
        },
    };
    let mut unbound = op.clone();
    unbound.operation_id = Uuid::new_v4();
    unbound.integration_id = Uuid::new_v4();
    if let Mutation::PutIntegration { registration, .. } = &mut unbound.mutation {
        *registration = None;
    }
    let unbound_id = unbound.integration_id;
    assert!(matches!(
        store.apply(unbound, t0()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    assert!(matches!(
        store.apply(op, t0()).await.unwrap(),
        ApplyOutcome::Applied(_)
    ));
    let fanout = Fanout {
        store: store.clone(),
        concurrency: 10,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };
    let delivery = |id: &str, payload: Value| NewDelivery {
        integration_id,
        delivery_id: id.into(),
        event_type: "push".into(),
        provider_timestamp: None,
        headers: json!({}),
        body: serde_json::to_vec(&payload).unwrap(),
        received_at: t0(),
    };
    let payload =
        |channel: Uuid| json!({"destination_channel_id":channel,"message":"build passed"});
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let a = delivery("first", payload(first));
    assert_eq!(
        store.insert_delivery(a.clone()).await.unwrap(),
        InsertOutcome::Inserted
    );
    if let Some(pool) = pool {
        // The previous intake worker polls only next_attempt_at.
        let eligible: bool = sqlx::query_scalar("SELECT next_attempt_at IS NOT NULL FROM webhook_gateway_deliveries WHERE integration_id = $1")
            .bind(integration_id).fetch_one(pool).await.unwrap();
        assert!(!eligible);
    }
    assert_eq!(fanout.run_once().await.unwrap(), 1); // no subscriptions
    if let Some(pool) = pool {
        let legacy_eligible: bool = sqlx::query_scalar("SELECT next_attempt_at IS NOT NULL FROM webhook_gateway_messages WHERE integration_id = $1")
            .bind(integration_id).fetch_one(pool).await.unwrap();
        assert!(!legacy_eligible);
        // A legacy delete matching the direct outbox slot must fail closed.
        let err = sqlx::query("UPDATE webhook_gateway_messages SET state = 'failed', next_attempt_at = NULL WHERE subscription_id = $1 AND state = 'queued'")
            .bind(first).execute(pool).await.unwrap_err();
        assert_eq!(
            err.as_database_error().unwrap().constraint(),
            Some("webhook_direct_pending")
        );
    }
    assert_eq!(
        store.insert_delivery(a).await.unwrap(),
        InsertOutcome::Duplicate
    );
    let subscription = |change, revision| SubscriptionWrite {
        id: first, // same UUID as the first delivery's outbox slot
        integration_id,
        revision,
        change,
    };
    let put = subscription(
        SubscriptionChange::Put {
            channel_id: Uuid::new_v4(),
            filter: None,
        },
        1,
    );
    assert!(matches!(
        store.write_subscription(put, t0()).await.unwrap(),
        WriteOutcome::Applied(_)
    ));
    for (id, body) in [
        ("second", payload(second)),
        ("nil", payload(Uuid::nil())),
        (
            "invalid",
            json!({"destination_channel_id":"bad","message":"unexpected"}),
        ),
        (
            "empty",
            json!({"destination_channel_id":"","message":"unexpected"}),
        ),
        (
            "number",
            json!({"destination_channel_id":42,"message":"unexpected"}),
        ),
        ("missing", json!({"message":"unexpected"})),
    ] {
        store.insert_delivery(delivery(id, body)).await.unwrap();
    }
    assert_eq!(fanout.run_once().await.unwrap(), 6);
    assert_eq!(fanout.run_once().await.unwrap(), 0);
    let del = subscription(SubscriptionChange::Delete, 2);
    assert!(matches!(
        store.write_subscription(del, t0()).await.unwrap(),
        WriteOutcome::Applied(_)
    ));

    let relay = FakeRelay::new(vec![SubmitResult::Accepted, SubmitResult::Accepted]);
    let mut sender = Forwarder {
        store: store.clone(),
        client: relay.clone(),
        signer: Arc::new(GatewayKeySigner::new(agent.clone())),
        scheme: RelayScheme::Https,
        concurrency: 10,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };
    assert_eq!(sender.run_once().await.unwrap(), 2);
    {
        let seen = relay.seen.lock().unwrap();
        let mut expected = std::collections::HashSet::from([first.to_string(), second.to_string()]);
        assert_eq!(seen.len(), 2);
        for (_, event, request_key) in seen.iter() {
            event.verify().unwrap();
            assert_eq!(
                (*request_key, event.pubkey),
                (agent.public_key(), agent.public_key())
            );
            assert_eq!(event.content, "build passed");
            assert_eq!(event.kind, CHANNEL_MESSAGE_KIND);
            let h = event.tags.iter().find(|t| t.as_slice()[0] == "h").unwrap();
            assert!(expected.remove(&h.as_slice()[1]));
        }
        assert!(expected.is_empty());
    }
    // The configured key cannot use its own posting rights for this agent.
    store
        .insert_delivery(delivery("wrong-signer", payload(first)))
        .await
        .unwrap();
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    sender.signer = Arc::new(GatewayKeySigner::new(Keys::generate()));
    assert_eq!(sender.run_once().await.unwrap(), 1);
    assert_eq!(relay.seen.lock().unwrap().len(), 2);
    assert!(relay.asked.lock().unwrap().is_empty());
    let mut unbound_delivery = delivery("unbound", payload(first));
    unbound_delivery.integration_id = unbound_id;
    store.insert_delivery(unbound_delivery).await.unwrap();
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    assert_eq!(sender.run_once().await.unwrap(), 0);
    let unbound_rows = store
        .list_deliveries(
            unbound_id,
            DeliveryPage {
                limit: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(unbound_rows[0].state, DeliveryState::Failed);
    assert_eq!(unbound_rows[0].messages, MessageCounts::default());
    let timeline = store
        .list_deliveries(
            integration_id,
            DeliveryPage {
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(timeline.len(), 8);
    for row in timeline {
        match row.delivery_id.as_str() {
            "first" | "second" => assert_eq!(row.messages.accepted, 1),
            "wrong-signer" => assert_eq!(row.messages.failed, 1),
            _ => {
                assert_eq!(row.state, DeliveryState::Failed);
                assert!(row.last_error.is_some());
                assert_eq!(row.messages, MessageCounts::default());
            }
        }
    }
}

// Build the same tables from the desired-state files, then compare the
// columns, constraints and indexes PostgreSQL actually created.
async fn verify_schema(pool: &sqlx::PgPool) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql("CREATE SCHEMA desired; SET LOCAL search_path TO desired")
        .execute(&mut *tx)
        .await
        .unwrap();
    for ddl in [
        include_str!("../../../schema/tables/public/webhook_gateway_deliveries.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_messages.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_agent_bindings.sql"),
    ] {
        sqlx::raw_sql(ddl).execute(&mut *tx).await.unwrap();
    }
    let catalog = "WITH tables AS (
        SELECT c.oid, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND c.relname IN ('webhook_gateway_deliveries','webhook_gateway_messages','webhook_gateway_agent_bindings')
    )
    SELECT t.relname || ':' || a.attname || ':' || format_type(a.atttypid,a.atttypmod) || ':' || a.attnotnull
        FROM tables t JOIN pg_attribute a ON a.attrelid = t.oid WHERE a.attnum > 0 AND NOT a.attisdropped
    UNION ALL SELECT t.relname || ':' || c.conname || ':' || pg_get_constraintdef(c.oid) FROM tables t JOIN pg_constraint c ON c.conrelid = t.oid
    UNION ALL SELECT replace(pg_get_indexdef(i.indexrelid), $1 || '.', '') FROM tables t JOIN pg_index i ON i.indrelid = t.oid
    ORDER BY 1";
    let migrated: Vec<String> = sqlx::query_scalar(catalog)
        .bind("public")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    let desired: Vec<String> = sqlx::query_scalar(catalog)
        .bind("desired")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert_eq!(migrated, desired);
    tx.rollback().await.unwrap();
}
