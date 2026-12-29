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

#[tokio::test]
#[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
async fn concurrent_admissions_share_verified_quota() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(24)
        .connect(&url)
        .await
        .unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    // Compare the migrated table with the desired-state definition in the live catalog.
    let mut conn = pool.acquire().await.unwrap();
    let desired = include_str!("../../schema/tables/public/webhook_gateway_delivery_quotas.sql")
        .replace(
            "CREATE TABLE webhook_gateway_delivery_quotas",
            "CREATE TEMP TABLE quota_desired",
        );
    sqlx::raw_sql(AssertSqlSafe(desired))
        .execute(&mut *conn)
        .await
        .unwrap();
    for relation in ["webhook_gateway_delivery_quotas", "quota_desired"] {
        let columns: Vec<(String, String, bool)> = sqlx::query_as(
            "SELECT attname::text, format_type(atttypid, atttypmod), attnotnull FROM pg_attribute WHERE attrelid = to_regclass($1) AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ).bind(relation).fetch_all(&mut *conn).await.unwrap();
        assert_eq!(
            columns,
            vec![
                ("integration_id".into(), "uuid".into(), true),
                ("minute".into(), "bigint".into(), true),
                ("attempts".into(), "bigint".into(), true)
            ]
        );
        let constraints: Vec<String> = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = to_regclass($1) ORDER BY 1")
            .bind(relation).fetch_all(&mut *conn).await.unwrap();
        assert_eq!(
            constraints,
            vec!["CHECK ((attempts > 0))", "PRIMARY KEY (integration_id)"]
        );
    }
    drop(conn);
    let store = std::sync::Arc::new(PostgresStore::new(pool));
    let second_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(24)
        .connect(&url)
        .await
        .unwrap();
    let second_store = std::sync::Arc::new(PostgresStore::new(second_pool));
    let now = Utc::now();
    let integration_id = Uuid::new_v4();
    store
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
    let secret_id = seed_test_secret(store.as_ref(), integration_id, now).await;
    let delivery = |id: String, secret_id| NewDelivery {
        integration_id,
        secret_id,
        delivery_id: id,
        event_type: "push".into(),
        body: b"{}".to_vec(),
        received_at: now,
    };
    assert_eq!(
        store
            .admit_delivery(delivery("invalid".into(), Uuid::new_v4()), 10)
            .await
            .unwrap(),
        InsertOutcome::InvalidSecret
    );
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..30 {
        let store = if i % 2 == 0 {
            store.clone()
        } else {
            second_store.clone()
        };
        let item = delivery(format!("delivery-{i}"), secret_id);
        tasks.spawn(async move { store.admit_delivery(item, 10).await.unwrap() });
    }
    let mut inserted = 0;
    let mut limited = 0;
    while let Some(result) = tasks.join_next().await {
        match result.unwrap() {
            InsertOutcome::Inserted => inserted += 1,
            InsertOutcome::RateLimited => limited += 1,
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!((inserted, limited), (10, 20));
    let other_id = Uuid::new_v4();
    store
        .apply(
            Operation {
                operation_id: Uuid::new_v4(),
                integration_id: other_id,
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
    let other_secret = seed_test_secret(store.as_ref(), other_id, now).await;
    let mut other_delivery = delivery("other".into(), other_secret);
    other_delivery.integration_id = other_id;
    assert_eq!(
        second_store
            .admit_delivery(other_delivery, 1)
            .await
            .unwrap(),
        InsertOutcome::Inserted
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM webhook_gateway_deliveries WHERE integration_id = $1",
    )
    .bind(integration_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(count, 10);
    sqlx::query(
        "UPDATE webhook_gateway_delivery_quotas SET minute = minute - 1 WHERE integration_id = $1",
    )
    .bind(integration_id)
    .execute(store.pool())
    .await
    .unwrap();
    let existing: String = sqlx::query_scalar(
        "SELECT delivery_id FROM webhook_gateway_deliveries WHERE integration_id = $1 LIMIT 1",
    )
    .bind(integration_id)
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(
        store
            .admit_delivery(delivery(existing.clone(), secret_id), 1)
            .await
            .unwrap(),
        InsertOutcome::Duplicate
    );
    assert_eq!(
        store
            .admit_delivery(delivery(existing, secret_id), 1)
            .await
            .unwrap(),
        InsertOutcome::RateLimited
    );
}

#[tokio::test]
#[ignore = "requires Postgres: set BUZZ_TEST_DATABASE_URL to a scratch database"]
async fn blocked_integration_does_not_exhaust_admission_pool() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap();
    let control = PgPool::connect(&url).await.unwrap();
    PostgresStore::migrate_scratch(&control).await.unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let store = std::sync::Arc::new(PostgresStore::new(pool));
    let now = Utc::now();
    let mut integrations = Vec::new();
    for _ in 0..2 {
        let id = Uuid::new_v4();
        store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: id,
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
        integrations.push((id, seed_test_secret(store.as_ref(), id, now).await));
    }
    let delivery = |(integration_id, secret_id), id: String| NewDelivery {
        integration_id,
        secret_id,
        delivery_id: id,
        event_type: "push".into(),
        body: b"{}".to_vec(),
        received_at: now,
    };
    let mut holder = control.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 1))")
        .bind(integrations[0].0)
        .execute(&mut *holder)
        .await
        .unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..4 {
        let store = store.clone();
        let item = delivery(integrations[0], format!("blocked-{i}"));
        tasks.spawn(async move { store.admit_delivery(item, 100).await.unwrap() });
    }
    wait_for_blocked_admission(&control, holder_pid).await;
    // Give all spawned requests a chance to contend while the database lock stays held.
    tokio::time::sleep(StdDuration::from_millis(200)).await;
    let healthy = tokio::time::timeout(
        StdDuration::from_secs(2),
        store.admit_delivery(delivery(integrations[1], "healthy".into()), 100),
    )
    .await
    .expect("unrelated integration should not wait for the exhausted pool")
    .unwrap();
    assert_eq!(healthy, InsertOutcome::Inserted);
    holder.commit().await.unwrap();
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap(), InsertOutcome::Inserted);
    }
}
