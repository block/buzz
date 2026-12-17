use super::*;
use crate::{
    partition::{PartitionMaintenancePolicy, PARTITION_MANAGER_MONTHS_AHEAD},
    store::search_index::GenerationNames,
    test_support::ScratchDb,
};

async fn migrated_db(prefix: &str) -> (Db, ScratchDb) {
    let (pool, scratch) = ScratchDb::migrated(&crate::test_support::database_url(), prefix).await;
    (Db::from_pool(pool), scratch)
}

async fn setup_active_backfilled_opensearch(db: &Db) -> i64 {
    db.enable_search_outbox()
        .await
        .expect("enable search_outbox");
    let gen = db
        .search_index_store()
        .register_first(
            GenerationNames {
                index_name: "buzz-messages-v6-g1-test".into(),
                write_alias: "buzz-messages-v6-g1-test-write".into(),
            },
            6,
            false,
        )
        .await
        .expect("register active generation");
    let marked = db
        .search_index_store()
        .mark_created(gen.generation)
        .await
        .expect("mark active generation created");
    assert!(marked);
    gen.generation
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn retire_refuses_without_active_backfilled_opensearch_generation() {
    let (db, _scratch) = migrated_db("fts_retire_guard").await;

    // 1. Outbox not enabled -> refused.
    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect_err("must refuse when search_outbox is disabled");
    assert!(
        err.to_string().contains("search_outbox is not enabled"),
        "{err}"
    );

    // 2. Outbox enabled, no active generation -> refused.
    db.enable_search_outbox().await.unwrap();
    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect_err("must refuse without active OpenSearch generation");
    assert!(
        err.to_string()
            .contains("no active OpenSearch index generation"),
        "{err}"
    );

    // 3. Active generation exists but index not yet created -> refused.
    let gen = db
        .search_index_store()
        .register_first(
            GenerationNames {
                index_name: "buzz-messages-v6-g1-uncreated".into(),
                write_alias: "buzz-messages-v6-g1-uncreated-write".into(),
            },
            6,
            false,
        )
        .await
        .unwrap();
    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect_err("must refuse before index creation completes");
    assert!(
        err.to_string().contains("has not finished index creation"),
        "{err}"
    );

    // 4. Index created, but a community exists whose backfill is incomplete -> refused.
    db.search_index_store()
        .mark_created(gen.generation)
        .await
        .unwrap();
    let community_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'fts-guard.example')")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect_err("must refuse while backfill remains");
    assert!(
        err.to_string().contains("remaining in search_backfill"),
        "{err}"
    );

    // Index must still be completely intact after all refusals.
    let status = db.postgres_fts_index_status().await.unwrap();
    assert!(status.is_ready(), "{status:?}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn retire_apply_preserves_writes_partition_maintenance_tags_gin_and_restores_online() {
    let (db, _scratch) = migrated_db("fts_retire_lifecycle").await;
    let active_gen = setup_active_backfilled_opensearch(&db).await;

    // Seed a community and mark its OpenSearch backfill complete.
    let community_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'fts-life.example')")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO search_backfill (community_id, generation, completed_at) \
         VALUES ($1, $2, NOW())",
    )
    .bind(community_id)
    .bind(active_gen)
    .execute(db.pool())
    .await
    .unwrap();

    // Dry run must report ready status and drop nothing.
    let dry = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("dry run retire");
    assert!(dry.dry_run);
    assert!(!dry.dropped);
    assert!(!dry.already_retired);
    assert!(dry.opensearch_checked);
    assert_eq!(dry.active_generation, Some(active_gen));
    assert!(dry.before.is_ready());
    assert!(dry.after.is_ready());

    // Apply drops idx_events_search_tsv across parent and all leaves.
    let applied = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("apply retire");
    assert!(!applied.dry_run);
    assert!(applied.dropped);
    assert!(!applied.already_retired);
    assert!(!applied.after.parent_present);
    assert_eq!(applied.after.leaf_count, 0);

    // Second apply is idempotent.
    let repeat = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("idempotent retire");
    assert!(repeat.already_retired);
    assert!(!repeat.dropped);

    // Partition maintenance creates new monthly partitions without recreating
    // idx_events_search_tsv and still passes verify_inheritance + audit.
    let audit = db
        .maintain_partitions(
            PARTITION_MANAGER_MONTHS_AHEAD,
            PartitionMaintenancePolicy {
                create_enabled: true,
                advance_enabled: true,
            },
        )
        .await
        .expect("partition maintenance succeeds after FTS index retirement");
    assert!(audit.serving_safe());
    let after_maint = db.postgres_fts_index_status().await.unwrap();
    assert!(!after_maint.parent_present);
    assert_eq!(after_maint.leaf_count, 0);

    // Inserts into events succeed and #e tag containment still works via idx_events_tags_gin.
    let target_hex = "a".repeat(64);
    let event_id = vec![1_u8; 32];
    let pubkey = vec![2_u8; 32];
    let sig = vec![3_u8; 64];
    let tags = serde_json::json!([["e", target_hex]]);
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         VALUES ($1, $2, $3, NOW(), 9, $4, 'searchable aurora message', $5)",
    )
    .bind(community_id)
    .bind(&event_id)
    .bind(&pubkey)
    .bind(&tags)
    .bind(&sig)
    .execute(db.pool())
    .await
    .expect("insert event without idx_events_search_tsv");

    let tag_filter = serde_json::json!([["e", target_hex]]);
    let matched: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id = $1 AND tags @> $2::jsonb",
    )
    .bind(community_id)
    .bind(&tag_filter)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(matched, 1);

    let tags_gin_valid: bool = sqlx::query_scalar(
        "SELECT i.indisvalid AND i.indisready \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         WHERE n.nspname = current_schema() AND c.relname = 'idx_events_tags_gin'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(tags_gin_valid);

    // Restore dry-run plans every partition without mutating.
    let restore_dry = db
        .restore_postgres_fts_index(RestorePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("restore dry run");
    assert!(restore_dry.dry_run);
    assert!(!restore_dry.restored);
    assert!(!restore_dry.leaves.is_empty());
    assert!(restore_dry.leaves.iter().all(|l| l.action == "planned"));
    assert!(!db.postgres_fts_index_status().await.unwrap().parent_present);

    // Restore apply rebuilds idx_events_search_tsv online across all partitions.
    let restored = db
        .restore_postgres_fts_index(RestorePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("restore apply");
    assert!(restored.restored);
    assert!(!restored.already_present);
    assert!(restored.after.is_ready(), "{:?}", restored.after);
    assert_eq!(restored.after.leaf_count, restored.leaves.len());

    // Postgres FTS query now finds the event inserted while index was retired.
    let fts_hits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events \
         WHERE community_id = $1 \
           AND search_tsv @@ plainto_tsquery('simple', 'aurora')",
    )
    .bind(community_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(fts_hits, 1);

    // Idempotent second restore is a no-op.
    let restored_again = db
        .restore_postgres_fts_index(RestorePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("idempotent restore");
    assert!(restored_again.already_present);
    assert!(!restored_again.restored);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn restore_resumes_from_partial_on_only_parent_and_unattached_leaf() {
    let (db, _scratch) = migrated_db("fts_restore_resume").await;

    // Retire via override.
    let retired = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            skip_opensearch_check: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(retired.dropped);

    // Simulate an interrupted restore: ON ONLY parent exists, one leaf is built
    // and unattached, the rest are missing.
    sqlx::raw_sql(
        "CREATE INDEX idx_events_search_tsv ON ONLY events USING GIN (search_tsv); \
         CREATE INDEX events_p_past_search_tsv_idx ON events_p_past USING GIN (search_tsv);",
    )
    .execute(db.pool())
    .await
    .unwrap();

    let status_mid = db.postgres_fts_index_status().await.unwrap();
    assert!(status_mid.parent_present);
    assert!(!status_mid.is_ready());

    let resumed = db
        .restore_postgres_fts_index(RestorePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("resume restore");
    assert!(resumed.restored);
    assert!(resumed.after.is_ready(), "{:?}", resumed.after);
    let past = resumed
        .leaves
        .iter()
        .find(|leaf| leaf.table_name == "events_p_past")
        .expect("events_p_past leaf report");
    assert_eq!(past.action, "attached_existing");
}
