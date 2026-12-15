use super::*;
use crate::store::seed_test_secret;
use std::time::Duration as StdDuration;

#[tokio::test]
#[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
async fn delivery_admission_is_ordered_with_secret_rotation() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    let store = PostgresStore::new(pool);
    let integration_id = Uuid::new_v4();
    let now = Utc::now();
    let created = store
        .apply(
            Operation {
                operation_id: Uuid::new_v4(),
                integration_id,
                revision: 1,
                mutation: Mutation::CreateIntegration {
                    registration: None,
                    community_host: "relay.example.org".into(),
                    provider: Provider::Github,
                    config: IntegrationConfig::default(),
                },
            },
            now,
        )
        .await
        .unwrap();
    assert!(matches!(created, ApplyOutcome::Applied(_)));
    let first_secret = seed_test_secret(&store, integration_id, now).await;
    let delivery = |id: &str, secret_id| NewDelivery {
        integration_id,
        secret_id,
        delivery_id: id.into(),
        event_type: "push".into(),
        body: b"{}".to_vec(),
        received_at: now,
    };

    let mut shared = store.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1::text, 0))")
        .bind(integration_id)
        .execute(&mut *shared)
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(
            StdDuration::from_secs(5),
            store.insert_delivery(delivery("concurrent", first_secret)),
        )
        .await
        .expect("admission should complete while a shared lock is held")
        .unwrap(),
        InsertOutcome::Inserted
    );
    shared.commit().await.unwrap();

    let mut tx = store.pool().begin().await.unwrap();
    lock_integration(&mut tx, integration_id).await.unwrap();
    let acquired: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1::text, 0))",
    )
    .bind(integration_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(!acquired, "rotation and deletion must lock the 64-bit key");
    let holder: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let admitted = store.insert_delivery(delivery("first", first_secret));
    tokio::pin!(admitted);
    tokio::select! {
        result = &mut admitted => panic!("admission completed before the lock was released: {result:?}"),
        _ = wait_for_blocked_writer(store.pool(), holder) => {}
    }
    tx.commit().await.unwrap();
    assert_eq!(admitted.await.unwrap(), InsertOutcome::Inserted);

    // The rotation clock can be ahead of the database clock.
    let rotation_time = now + Duration::minutes(1);
    let rotated = store
        .apply(
            Operation {
                operation_id: Uuid::new_v4(),
                integration_id,
                revision: 3,
                mutation: Mutation::PutSecret {
                    binding: None,
                    ciphertext: vec![2],
                    grace: Duration::zero(),
                },
            },
            rotation_time,
        )
        .await
        .unwrap();
    assert!(matches!(rotated, ApplyOutcome::Applied(_)));
    let current_secret = store
        .verifying_secrets(integration_id, rotation_time)
        .await
        .unwrap()[0]
        .id;
    assert_ne!(current_secret, first_secret);
    assert_eq!(
        store
            .insert_delivery(delivery("second", first_secret))
            .await
            .unwrap(),
        InsertOutcome::InvalidSecret
    );
    assert_eq!(
        store
            .insert_delivery(delivery("first", current_secret))
            .await
            .unwrap(),
        InsertOutcome::Duplicate
    );
    assert_eq!(
        store
            .insert_delivery(delivery("second", current_secret))
            .await
            .unwrap(),
        InsertOutcome::Inserted
    );
}

async fn wait_for_blocked_writer(pool: &PgPool, holder: i32) -> i32 {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let waiting: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiting {
                break pid;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("writer should wait for the lock")
}

#[tokio::test]
#[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
async fn community_deletion_purges_only_the_target_and_fences_late_writes() {
    use crate::store::{
        FanoutCommit, FanoutOutcome, MessageGroup, NewMessage, OutboxStore, Registration,
    };
    let pool = PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    let store = PostgresStore::new(pool);
    let now = Utc::now();
    let target = format!("{}.example.org", Uuid::new_v4());
    let neighbor = format!("{}.example.org", Uuid::new_v4());
    let create = |host: &str| Operation {
        operation_id: Uuid::new_v4(),
        integration_id: Uuid::new_v4(),
        revision: 1,
        mutation: Mutation::CreateIntegration {
            registration: Some(Registration {
                owner: nostr::Keys::generate().public_key(),
                agent: nostr::Keys::generate().public_key(),
                secret: Some(vec![42]),
            }),
            provider: Provider::Github,
            community_host: host.into(),
            config: IntegrationConfig::default(),
        },
    };
    let targets = [
        create(&target),
        create(&target),
        create(&target),
        create(&neighbor),
    ];
    let mut deliveries = vec![];
    for op in &targets {
        let id = op.integration_id;
        assert!(matches!(
            store.apply(op.clone(), now).await.unwrap(),
            ApplyOutcome::Applied(_)
        ));
        for key in ["fanout", "pending"] {
            let delivery = NewDelivery {
                integration_id: id,
                delivery_id: key.into(),
                secret_id: seed_test_secret(&store, id, now).await,
                body: b"{}".to_vec(),
                received_at: now,
                event_type: "push".into(),
            };
            assert_eq!(
                store.insert_delivery(delivery.clone()).await.unwrap(),
                InsertOutcome::Inserted
            );
            deliveries.push(delivery);
        }
        let message = NewMessage {
            subscription_id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            group: Some(MessageGroup {
                id: id.to_string(),
                action: Default::default(),
            }),
            content: Ok("hello".into()),
            data: None,
        };
        assert_eq!(
            store
                .complete_fanout(
                    id,
                    "fanout",
                    0,
                    FanoutOutcome::Fanned {
                        messages: vec![message]
                    },
                    now
                )
                .await
                .unwrap(),
            FanoutCommit::Settled
        );
    }

    // Simulate a pre-upgrade owner deletion whose journal still links it to this host.
    sqlx::query("DELETE FROM webhook_gateway_integrations WHERE id = $1")
        .bind(targets[2].integration_id)
        .execute(store.pool())
        .await
        .unwrap();

    // A second instance must wait for an in-flight admission on the parent.
    let mut tx = store.pool().begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar(
        "SELECT pg_backend_pid() FROM webhook_gateway_integrations WHERE id = $1 FOR KEY SHARE",
    )
    .bind(targets[0].integration_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let op = Uuid::new_v4();
    let deletion = store.delete_community(&target, op);
    tokio::pin!(deletion);
    let deleting_pid = tokio::select! {
        result = &mut deletion => panic!("deletion skipped admission: {result:?}"),
        pid = wait_for_blocked_writer(store.pool(), holder) => pid,
    };
    // A setup request that already verified the relay profile cannot race the purge.
    let late = store.apply(create(&target), now);
    tokio::pin!(late);
    tokio::select! {
        result = &mut late => panic!("create overtook deletion: {result:?}"),
        _ = wait_for_blocked_writer(store.pool(), deleting_pid) => {}
    }
    tx.commit().await.unwrap();
    assert!(deletion.await.unwrap());
    assert_eq!(late.await.unwrap(), ApplyOutcome::NotFound);
    assert!(store.delete_community(&target, op).await.unwrap());
    assert!(!store.delete_community(&neighbor, op).await.unwrap());
    assert!(!store
        .delete_community(&target, Uuid::new_v4())
        .await
        .unwrap());
    assert_eq!(
        store.apply(create(&target), now).await.unwrap(),
        ApplyOutcome::NotFound
    );
    assert_eq!(
        store.insert_delivery(deliveries[0].clone()).await.unwrap(),
        InsertOutcome::MissingIntegration
    );
    assert_eq!(
        store
            .complete_fanout(
                targets[0].integration_id,
                "pending",
                0,
                FanoutOutcome::Failed("late".into()),
                now
            )
            .await
            .unwrap(),
        FanoutCommit::Lost
    );
    for (i, created) in targets.iter().enumerate() {
        let id = created.integration_id;
        let counts: Vec<i64> = sqlx::query_scalar(
            "SELECT count(*) FROM webhook_gateway_integrations WHERE id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_integration_secrets WHERE integration_id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_agent_bindings WHERE integration_id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_applied_operations WHERE integration_id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_deliveries WHERE integration_id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_messages WHERE integration_id = $1
             UNION ALL SELECT count(*) FROM webhook_gateway_message_groups WHERE id = $1::uuid::text")
            .bind(id).fetch_all(store.pool()).await.unwrap();
        assert_eq!(
            counts,
            if i == 3 {
                vec![1, 1, 1, 1, 2, 1, 1]
            } else {
                vec![0; 7]
            }
        );
    }
}
