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

    let status = db.postgres_fts_index_status().await.unwrap();
    assert!(status.is_ready(), "{status:?}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn retire_apply_preserves_writes_partition_maintenance_tags_gin_and_restores_online() {
    let (db, _scratch) = migrated_db("fts_retire_lifecycle").await;
    let active_gen = setup_active_backfilled_opensearch(&db).await;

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

    let repeat = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("idempotent retire");
    assert!(repeat.already_retired);
    assert!(!repeat.dropped);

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

    let retired = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: false,
            skip_opensearch_check: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(retired.dropped);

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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn standalone_restore_drops_invalid_index_and_verifies_ready() {
    let (db, _scratch) = migrated_db("fts_standalone_invalid").await;

    sqlx::raw_sql(
        "DROP TABLE events CASCADE; \
         CREATE TABLE events (id bytea PRIMARY KEY, search_tsv tsvector);",
    )
    .execute(db.pool())
    .await
    .expect("create standalone events table");

    let mut blocker = db.pool().begin().await.expect("begin blocker tx");
    sqlx::query("INSERT INTO events (id, search_tsv) VALUES ($1, to_tsvector('simple', 'alpha'))")
        .bind(vec![1_u8; 32])
        .execute(&mut *blocker)
        .await
        .expect("hold uncommitted write on events");

    let mut builder = db.pool().acquire().await.expect("acquire builder conn");
    sqlx::query("SELECT pg_catalog.set_config('statement_timeout', '200ms', false)")
        .execute(&mut *builder)
        .await
        .unwrap();
    let failed = sqlx::query(
        "CREATE INDEX CONCURRENTLY idx_events_search_tsv ON events USING GIN (search_tsv)",
    )
    .execute(&mut *builder)
    .await;
    builder.close_on_drop();
    assert!(
        failed.is_err(),
        "expected concurrent build to time out while blocker holds snapshot"
    );
    blocker.rollback().await.unwrap();

    let before = db.postgres_fts_index_status().await.unwrap();
    assert!(before.parent_present, "{before:?}");
    assert!(!before.parent_valid, "{before:?}");
    assert_eq!(before.parent_kind.as_deref(), Some("standalone"));
    assert!(!before.is_ready(), "{before:?}");

    let restored = db
        .restore_postgres_fts_index(RestorePostgresFtsOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .expect("standalone restore should drop invalid index and rebuild");
    assert!(restored.restored);
    assert!(restored.after.is_ready(), "{:?}", restored.after);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn retire_refuses_when_outbox_has_queued_parked_or_lagging_rows() {
    let (db, _scratch) = migrated_db("fts_retire_outbox_guard").await;
    let active_gen = setup_active_backfilled_opensearch(&db).await;

    let community_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'fts-outbox.example')")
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

    let event_id = vec![9_u8; 32];
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation) \
         VALUES ($1, $2, NOW(), $3)",
    )
    .bind(community_id)
    .bind(&event_id)
    .bind(active_gen)
    .execute(db.pool())
    .await
    .unwrap();

    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect_err("must refuse while generation has unparked outbox rows");
    assert!(
        err.to_string().contains("unparked outbox rows"),
        "unexpected error for queued outbox row: {err}"
    );

    sqlx::query(
        "UPDATE search_outbox SET parked_at = NOW() \
         WHERE community_id = $1 AND generation = $2",
    )
    .bind(community_id)
    .bind(active_gen)
    .execute(db.pool())
    .await
    .unwrap();

    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect_err("must refuse while generation has parked outbox rows");
    assert!(
        err.to_string().contains("parked outbox rows"),
        "unexpected error for parked outbox row: {err}"
    );

    sqlx::query("DELETE FROM search_outbox WHERE community_id = $1")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at, generation, created_at) \
         VALUES ($1, $2, NOW(), NULL, NOW() - INTERVAL '120 seconds')",
    )
    .bind(community_id)
    .bind(&event_id)
    .execute(db.pool())
    .await
    .unwrap();

    let err = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect_err("must refuse when live NULL-generation outbox lag exceeds limit");
    assert!(
        err.to_string().contains("live outbox lag"),
        "unexpected error for lagging live outbox row: {err}"
    );

    sqlx::query("UPDATE search_outbox SET created_at = NOW() WHERE community_id = $1")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    let ok = db
        .retire_postgres_fts_index(RetirePostgresFtsOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("should allow dry run once outbox is drained and lag is bounded");
    assert_eq!(ok.active_generation, Some(active_gen));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn run_concurrent_ddl_does_not_leak_mutated_timeouts_on_error() {
    let (_db, scratch) = migrated_db("fts_ddl_timeout_leak").await;
    let single_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(scratch.url())
        .await
        .expect("connect 1-connection pool");
    let single_db = Db::from_pool(single_pool.clone());

    let baseline_lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&single_pool)
        .await
        .unwrap();
    assert_eq!(baseline_lock_timeout, "0");

    let err = single_db
        .run_concurrent_ddl("SELECT 1".into(), 7, u64::MAX)
        .await
        .expect_err("overflowing statement_timeout should fail second set_config");
    assert!(!err.to_string().is_empty());

    let after_lock_timeout: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&single_pool)
        .await
        .unwrap();
    assert_eq!(
        after_lock_timeout, baseline_lock_timeout,
        "mutated session lock_timeout leaked back into pool after set_config error"
    );
}
