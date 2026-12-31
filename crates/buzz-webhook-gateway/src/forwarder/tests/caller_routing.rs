use super::*;
use crate::fanout::Fanout;
use crate::postgres::PostgresStore;
use crate::store::{
    ApplyOutcome, DeliveryMode, DeliveryPage, InsertOutcome, IntegrationExpressions, MessageCounts,
    Registration,
};
use serde_json::{json, Value};

#[tokio::test]
async fn caller_routing_memory() {
    exercise(Arc::new(MemoryStore::default())).await;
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
        let store: Arc<dyn Store> = Arc::new(PostgresStore::new(pool));
        exercise(store.clone()).await;
        super::super::registered_subscriptions::exercise(store).await;
    }
}

async fn exercise(store: Arc<dyn Store>) {
    let agent = Keys::generate();
    let integration_id = Uuid::new_v4();
    let op = Operation {
        operation_id: Uuid::new_v4(),
        revision: 1,
        integration_id,
        mutation: Mutation::CreateIntegration {
            registration: Some(Registration {
                agent: agent.public_key(),
                owner: Keys::generate().public_key(),
                secret: Some(vec![1]),
            }),
            community_host: "relay.example.org".into(),
            provider: Provider::Github,
            config: IntegrationConfig {
                delivery_mode: DeliveryMode::CallerSelectsChannel,
                expressions: IntegrationExpressions {
                    channel_expr: Some("payload.destination_channel_id".into()),
                    message_expr: Some("payload.message".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        },
    };
    let mut unbound = op.clone();
    unbound.operation_id = Uuid::new_v4();
    unbound.integration_id = Uuid::new_v4();
    if let Mutation::CreateIntegration { registration, .. } = &mut unbound.mutation {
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
    let subscriptions =
        Arc::new(crate::channel_subscriptions::fixtures::TestSubscriptions::default());
    let fanout = Fanout {
        channel_names: None,
        store: store.clone(),
        subscriptions: subscriptions.clone(),
        concurrency: 10,
        retry_max_age: Duration::hours(1),
        now: one_second_later,
    };
    let secret_id = seed_test_secret(store.as_ref(), integration_id, t0()).await;
    let delivery = |id: &str, payload: Value| NewDelivery {
        integration_id,
        secret_id,
        delivery_id: id.into(),
        event_type: "push".into(),
        body: serde_json::to_vec(&payload).unwrap(),
        received_at: t0(),
    };
    // Exercise the same oversized-for-the-old-outbox text through both stores.
    let message = "x".repeat(32 * 1024);
    let payload = |channel: Uuid| json!({"destination_channel_id":channel,"message":message});
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let a = delivery("first", payload(first));
    assert_eq!(
        store.insert_delivery(a.clone()).await.unwrap(),
        InsertOutcome::Inserted
    );
    assert_eq!(fanout.run_once().await.unwrap(), 1); // no subscriptions
    assert_eq!(
        store.insert_delivery(a).await.unwrap(),
        InsertOutcome::Duplicate
    );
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
    let relay = FakeRelay::new(vec![SubmitResult::Accepted; 2]);
    relay.memberships.lock().unwrap().extend([
        (
            first,
            [
                Ok(false),
                Err("roster unavailable".into()), // accepted join, unknown membership
                Ok(false),                        // lost join acknowledgment
                Ok(false),
                Ok(false), // accepted join without membership
                Ok(false),
                Ok(true),  // replacement join takes effect
                Ok(false), // a private channel's roster has not published an invitation yet
                Ok(true),  // the invited agent becomes visible on retry
            ]
            .into(),
        ),
        (second, [Ok(true)].into()),
    ]);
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
    // Neither an unavailable roster nor a missing acknowledgment establishes membership.
    assert_eq!(sender.run_once().await.unwrap(), 0);
    relay
        .responses
        .lock()
        .unwrap()
        .push(SubmitResult::Retry("lost join acknowledgment".into()));
    sender.now = || t0() + Duration::seconds(2);
    assert_eq!(sender.run_once().await.unwrap(), 1);
    relay.responses.lock().unwrap().push(SubmitResult::Accepted);
    sender.now = || t0() + Duration::seconds(7);
    assert_eq!(sender.run_once().await.unwrap(), 1);
    {
        let seen = relay.seen.lock().unwrap();
        let joins: Vec<_> = seen
            .iter()
            .filter(|(_, e, _)| e.kind.as_u16() == 9021)
            .collect();
        assert_eq!(seen.len(), 4, "only the existing member could post");
        assert_eq!(joins.len(), 3);
        assert!(joins.iter().all(|(_, event, _)| event.id == joins[0].1.id));
    }
    // The accepted-but-unapplied join needs a different ID. Only the join is restamped.
    relay
        .responses
        .lock()
        .unwrap()
        .extend([SubmitResult::Accepted, SubmitResult::Accepted]);
    sender.now = || t0() + Duration::seconds(37);
    assert_eq!(sender.run_once().await.unwrap(), 1);
    {
        let seen = relay.seen.lock().unwrap();
        let mut expected = std::collections::HashSet::from([first.to_string(), second.to_string()]);
        assert_eq!(seen.len(), 6);
        let mut join_ids = Vec::new();
        for (_, event, request_key) in seen.iter() {
            event.verify().unwrap();
            assert_eq!(
                (*request_key, event.pubkey),
                (agent.public_key(), agent.public_key())
            );
            if event.kind.as_u16() == 9021 {
                assert_eq!(
                    event.tags.first().unwrap().as_slice(),
                    ["h", &first.to_string()]
                );
                join_ids.push(event.id);
                continue;
            }
            if event.tags.first().unwrap().content() == Some(first.to_string().as_str()) {
                assert_eq!(
                    join_ids.len(),
                    4,
                    "confirmed replacement join before posting"
                );
                assert_ne!(join_ids[2], join_ids[3]);
            }
            assert_eq!(
                event.created_at.as_secs(),
                one_second_later().timestamp() as u64
            );
            assert_eq!(event.content, message);
            assert_eq!(event.kind, CHANNEL_MESSAGE_KIND);
            let h = event.tags.iter().find(|t| t.as_slice()[0] == "h").unwrap();
            assert!(expected.remove(&h.as_slice()[1]));
        }
        assert!(expected.is_empty());
    }
    // A refused self-join cannot fall through to a post (even where
    // the relay would allow a nonmember to post).
    relay.responses.lock().unwrap().push(SubmitResult::Rejected(
        "restricted: channel is private".into(),
    ));
    store
        .insert_delivery(delivery("private-invite", payload(first)))
        .await
        .unwrap();
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    assert_eq!(sender.run_once().await.unwrap(), 1);
    {
        let seen = relay.seen.lock().unwrap();
        assert_eq!(seen.len(), 7);
        assert_eq!(seen.last().unwrap().1.kind.as_u16(), 9021);
    }
    relay.responses.lock().unwrap().push(SubmitResult::Accepted);
    sender.now = || t0() + Duration::seconds(38);
    assert_eq!(sender.run_once().await.unwrap(), 1);
    assert_eq!(
        relay.seen.lock().unwrap().last().unwrap().1.kind,
        CHANNEL_MESSAGE_KIND
    );
    // The configured key cannot use its own posting rights for this agent.
    store
        .insert_delivery(delivery("wrong-signer", payload(first)))
        .await
        .unwrap();
    assert_eq!(fanout.run_once().await.unwrap(), 1);
    sender.signer = Arc::new(GatewayKeySigner::new(Keys::generate()));
    assert_eq!(sender.run_once().await.unwrap(), 1);
    assert_eq!(relay.seen.lock().unwrap().len(), 8);
    assert!(relay.asked.lock().unwrap().is_empty());
    let mut unbound_delivery = delivery("unbound", payload(first));
    unbound_delivery.integration_id = unbound_id;
    unbound_delivery.secret_id = seed_test_secret(store.as_ref(), unbound_id, t0()).await;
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
    assert_eq!(timeline.len(), 9);
    for row in timeline {
        match row.delivery_id.as_str() {
            "first" | "second" | "private-invite" => assert_eq!(row.messages.accepted, 1),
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
        include_str!("../../../schema/tables/public/webhook_gateway_integrations.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_integration_secrets.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_applied_operations.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_deliveries.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_delivery_quotas.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_messages.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_message_groups.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_user_proofs.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_agent_bindings.sql"),
        include_str!("../../../schema/tables/public/webhook_gateway_channel_name_bindings.sql"),
    ] {
        sqlx::raw_sql(ddl).execute(&mut *tx).await.unwrap();
    }
    let catalog = "WITH tables AS (
        SELECT c.oid, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND c.relkind = 'r' AND starts_with(c.relname, 'webhook_gateway_')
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
