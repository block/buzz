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
        () = wait_for_blocked_admission(store.pool(), holder) => {}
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

async fn wait_for_blocked_admission(pool: &PgPool, holder: i32) {
    tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(holder)
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
    })
    .await
    .expect("admission should wait for the integration lock");
}
