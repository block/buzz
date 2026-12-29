use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn stage_storage_accepts_caller_policy_and_rolls_back_invalid_decisions() {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let db = Db::from_pool(pool.clone());
    let request = db
        .user_deletion_store()
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "operator",
            None,
        )
        .await
        .unwrap();
    let store = db.entity_deletion_store();
    store
        .approve(
            request.id,
            "approver",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let lease = store
        .claim(request.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let before = serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap();
    assert!(store
        .transition_stage(&lease, None, |_, _| Err(invalid("policy refused")))
        .await
        .is_err());
    assert_eq!(
        serde_json::to_value(store.inspect(request.id).await.unwrap()).unwrap(),
        before
    );
    let NextStage::Stage(row) = store
        .transition_stage(&lease, None, |request, history| {
            assert!(history.is_empty());
            assert_eq!(request.entity_type, "user");
            assert_eq!(request.status, "approved");
            Ok(StageTransition::Initialize(NewEntityStage {
                stage: "arbitrary_policy_stage".into(),
                community: None,
                inputs: serde_json::json!({"example": true}),
                warning: None,
            }))
        })
        .await
        .unwrap()
    else {
        panic!("expected stage");
    };
    assert_eq!(row.stage, "arbitrary_policy_stage");
    // The stage writer binds a UUIDv7 id; the database default would be a v4.
    let version: String = sqlx::query_scalar(
        "SELECT substr(id::text, 15, 1) FROM entity_deletion_stage_history WHERE id = $1",
    )
    .bind(row.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(version, "7");
    assert!(store
        .transition_stage(&lease, Some(row.id), |_, _| Ok(StageTransition::Advance {
            previous: row.id,
            decision: serde_json::json!({"kind": "done"}),
            successor: None,
        }))
        .await
        .is_err()); // pending work cannot be skipped by an invalid decision
    store.start_stage(&lease, row.id).await.unwrap();
    store
        .save_stage_success(&lease, row.id, serde_json::json!({"done": true}))
        .await
        .unwrap();
    assert!(matches!(
        store
            .transition_stage(&lease, Some(row.id), |_, history| {
                assert_eq!(history[0].metadata_json["result"]["done"], true);
                Ok(StageTransition::Advance {
                    previous: row.id,
                    decision: serde_json::json!({"kind": "done"}),
                    successor: None,
                })
            })
            .await
            .unwrap(),
        NextStage::Finished
    ));
    assert_eq!(store.get(request.id).await.unwrap().status, "completed");
    assert!(store.release(&lease).await.unwrap());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn submitted_community_allows_a_successor_but_blocks_parent_completion() {
    use serde_json::json;
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let db = Db::from_pool(pool);
    let request = db
        .user_deletion_store()
        .submit(
            &nostr::Keys::generate().public_key().to_hex(),
            "operator",
            None,
        )
        .await
        .unwrap();
    let store = db.entity_deletion_store();
    store
        .approve(
            request.id,
            "approver",
            request.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let lease = store
        .claim(request.id, "worker", Duration::from_secs(60))
        .await
        .unwrap()
        .unwrap();
    let owned = || NewEntityStage {
        stage: "delete_owned_community".into(),
        community: Some(Uuid::new_v4()),
        inputs: json!({}),
        warning: None,
    };
    let advance = |previous, successor| {
        Ok(StageTransition::Advance {
            previous,
            successor,
            decision: json!({}),
        })
    };
    let NextStage::Stage(a) = store
        .transition_stage(&lease, None, |_, _| {
            Ok(StageTransition::Initialize(owned()))
        })
        .await
        .unwrap()
    else {
        panic!("expected A")
    };
    store.start_stage(&lease, a.id).await.unwrap();
    store
        .save_owned_observation(&lease, a.id, a.id, json!({}), false)
        .await
        .unwrap();
    let NextStage::Stage(b) = store
        .transition_stage(&lease, Some(a.id), |_, _| advance(a.id, Some(owned())))
        .await
        .unwrap()
    else {
        panic!("expected B")
    };
    store.start_stage(&lease, b.id).await.unwrap();
    store
        .save_owned_observation(&lease, b.id, b.id, json!({}), true)
        .await
        .unwrap();
    let error = store
        .transition_stage(&lease, Some(b.id), |_, _| advance(b.id, None))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("unfinished stages"));
    let NextStage::Stage(review) = store
        .transition_stage(&lease, Some(b.id), |_, _| {
            advance(
                b.id,
                Some(NewEntityStage {
                    stage: "global_cleanup".into(),
                    community: None,
                    inputs: json!({}),
                    warning: None,
                }),
            )
        })
        .await
        .unwrap()
    else {
        panic!("expected final review")
    };
    store.start_stage(&lease, review.id).await.unwrap();
    store
        .save_owned_observation(&lease, review.id, a.id, json!({}), true)
        .await
        .unwrap();
    store
        .save_stage_success(&lease, review.id, json!({}))
        .await
        .unwrap();
    assert!(matches!(
        store
            .transition_stage(&lease, Some(review.id), |_, _| advance(review.id, None))
            .await
            .unwrap(),
        NextStage::Finished
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_user_deletion_upgrades_from_search_index_version() {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    crate::migration::run_migrations_through(&pool, 108)
        .await
        .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, 108);
    crate::migration::run_migrations(&pool).await.unwrap();
    let constraint: String = sqlx::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='entity_deletion_stage_history'::regclass AND conname='entity_deletion_stage_history_status_check'")
        .fetch_one(&pool).await.unwrap();
    assert!(constraint.contains("'submitted'"));
}
