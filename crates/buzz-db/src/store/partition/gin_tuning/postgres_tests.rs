use std::sync::{Arc, Mutex};

use sqlx::PgPool;

use super::*;
use crate::{
    partition::{PartitionMaintenancePolicy, PARTITION_MANAGER_MONTHS_AHEAD},
    test_support::ScratchDb,
};

async fn migrated_db(prefix: &str) -> (Db, ScratchDb) {
    let (pool, scratch) = ScratchDb::migrated(&crate::test_support::database_url(), prefix).await;
    (Db::from_pool(pool), scratch)
}

async fn leaf_index_oid(pool: &PgPool, table_name: &str) -> Oid {
    sqlx::query_scalar(
        "SELECT c.oid \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_am am ON am.oid = c.relam \
         WHERE t.relname = $1 \
           AND am.amname = 'gin' \
           AND c.relname LIKE '%tags%'",
    )
    .bind(table_name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn leaf_reloptions(pool: &PgPool, oid: Oid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT COALESCE(reloptions, ARRAY[]::text[]) \
         FROM pg_catalog.pg_class WHERE oid = $1::oid",
    )
    .bind(oid)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn hold_access_share_on_leaf_gin(
    pool: &PgPool,
    table_name: &str,
    leaf_oid: Oid,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let probe = format!(
        "SELECT count(*) FROM {} WHERE tags @> '[[\"e\",\"0\"]]'::jsonb",
        qualified_relation_name("public", table_name)
    );
    let _: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(probe))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_locks \
         WHERE pid = pg_backend_pid() AND relation = $1::oid AND mode = 'AccessShareLock' AND granted",
    )
    .bind(leaf_oid)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        held, 1,
        "expected reader transaction to hold AccessShareLock on leaf index {leaf_oid:?}"
    );
    tx
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_dry_run_apply_targeted_reset_and_validation() {
    let (db, _scratch) = migrated_db("gin_tune_basic").await;

    let community_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'gin-tune.example')")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         SELECT $1, decode(lpad(to_hex(n), 64, '0'), 'hex'), decode(repeat('22', 32), 'hex'), \
                TIMESTAMPTZ '2025-12-15 00:00:00+00' + (n || ' seconds')::interval, \
                9, jsonb_build_array(jsonb_build_array('e', lpad(to_hex(n), 64, 'a'))), \
                'msg ' || n, decode(repeat('33', 64), 'hex') \
         FROM generate_series(1, 200) n",
    )
    .bind(community_id)
    .execute(db.pool())
    .await
    .unwrap();

    assert!(db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            ..Default::default()
        })
        .await
        .is_err());
    assert!(db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            pending_list_limit_kb: Some(32),
            ..Default::default()
        })
        .await
        .is_err());
    assert!(db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            reset: true,
            pending_list_limit_kb: Some(512),
            ..Default::default()
        })
        .await
        .is_err());
    assert!(db
        .tune_gin_index(GinIndexTuneOptions {
            index: "idx_events_community_id".into(),
            dry_run: true,
            ..Default::default()
        })
        .await
        .is_err());

    let dry = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            pending_list_limit_kb: Some(512),
            ..Default::default()
        })
        .await
        .expect("dry run tune");
    assert!(dry.dry_run);
    assert!(dry.indexes_matched >= 2);
    assert_eq!(dry.indexes_updated, 0);
    assert_eq!(dry.total_pages_cleaned, 0);
    assert!(dry
        .indexes
        .iter()
        .all(|leaf| leaf.reloptions_before.is_empty() && leaf.reloptions_after.is_empty()));

    let applied = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            pending_list_limit_kb: Some(512),
            clean_pending_lists: true,
            ..Default::default()
        })
        .await
        .expect("apply tune");
    assert!(!applied.dry_run);
    assert_eq!(applied.indexes_updated, applied.indexes_matched);
    assert!(
        applied.total_pages_cleaned > 0,
        "expected pending pages on events_p_past to be cleaned: {applied:?}"
    );
    for leaf in &applied.indexes {
        assert!(leaf.error.is_none(), "{leaf:?}");
        assert!(
            leaf.reloptions_after
                .iter()
                .any(|opt| opt == "gin_pending_list_limit=512"),
            "{leaf:?}"
        );
    }

    let targeted = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            fastupdate: Some(false),
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .expect("targeted tune");
    assert_eq!(targeted.indexes_matched, 1);
    assert_eq!(targeted.indexes_updated, 1);
    assert!(targeted.indexes[0]
        .reloptions_after
        .iter()
        .any(|opt| opt == "fastupdate=off"));

    let reset = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            reset: true,
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .expect("reset tune");
    assert_eq!(reset.indexes_updated, reset.indexes_matched);
    assert!(reset
        .indexes
        .iter()
        .all(|leaf| leaf.reloptions_after.is_empty()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn partition_maintenance_inherits_and_applies_gin_tuning_to_new_partitions() {
    let (db, _scratch) = migrated_db("gin_tune_inherit").await;

    let tuned = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            pending_list_limit_kb: Some(512),
            ..Default::default()
        })
        .await
        .expect("tune existing leaves");
    assert_eq!(tuned.indexes_updated, tuned.indexes_matched);
    let initial_leaf_count = tuned.indexes_matched;

    db.maintain_partitions(
        PARTITION_MANAGER_MONTHS_AHEAD,
        PartitionMaintenancePolicy {
            create_enabled: true,
            advance_enabled: true,
        },
    )
    .await
    .expect("maintain_partitions with inherited GIN tuning");

    let inspected = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect("inspect leaves after maintenance");
    assert!(
        inspected.indexes_matched > initial_leaf_count,
        "expected new monthly partitions to be created: before={initial_leaf_count} after={}",
        inspected.indexes_matched
    );
    for leaf in &inspected.indexes {
        assert!(
            leaf.reloptions_before
                .iter()
                .any(|opt| opt == "gin_pending_list_limit=512"),
            "new partition leaf {} did not inherit gin_pending_list_limit=512: {:?}",
            leaf.index_name,
            leaf.reloptions_before
        );
    }

    let (db2, _scratch2) = migrated_db("gin_tune_explicit").await;
    let before_names: std::collections::HashSet<String> = db2
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .indexes
        .into_iter()
        .map(|l| l.table_name)
        .collect();

    let explicit = GinIndexTuning {
        fastupdate: Some(false),
        pending_list_limit_kb: Some(256),
    };
    crate::store::partition::maintenance::maintain_partitions_with_gin_tuning(
        db2.pool(),
        PARTITION_MANAGER_MONTHS_AHEAD,
        PartitionMaintenancePolicy {
            create_enabled: true,
            advance_enabled: true,
        },
        Some(explicit),
    )
    .await
    .expect("maintain_partitions_with_gin_tuning");

    let after = db2
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let new_leaves: Vec<_> = after
        .indexes
        .iter()
        .filter(|leaf| {
            !before_names.contains(&leaf.table_name) || leaf.table_name == "events_p_future"
        })
        .collect();
    assert!(!new_leaves.is_empty());
    for leaf in new_leaves {
        assert!(
            leaf.reloptions_before
                .iter()
                .any(|opt| opt == "fastupdate=off")
                && leaf
                    .reloptions_before
                    .iter()
                    .any(|opt| opt == "gin_pending_list_limit=256"),
            "new leaf {} missed explicit tuning: {:?}",
            leaf.index_name,
            leaf.reloptions_before
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_commits_alter_before_cleaning_pending_list() {
    let (db, _scratch) = migrated_db("gin_tune_commit_before_clean").await;
    let observer_pool = db.pool().clone();
    let target_oid = leaf_index_oid(db.pool(), "events_p_past").await;
    let target_index_name: String =
        sqlx::query_scalar("SELECT relname::text FROM pg_catalog.pg_class WHERE oid = $1::oid")
            .bind(target_oid)
            .fetch_one(db.pool())
            .await
            .unwrap();

    {
        let mut probe_tx = db.pool().begin().await.unwrap();
        execute_gin_ddl(
            &mut probe_tx,
            format!(
                "ALTER INDEX {} SET (fastupdate = off)",
                qualified_relation_name("public", &target_index_name)
            ),
        )
        .await
        .unwrap();
        let held_alter_locks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_catalog.pg_locks \
             WHERE pid = pg_backend_pid() AND relation = $1::oid \
               AND mode = 'AccessExclusiveLock' AND granted",
        )
        .bind(target_oid)
        .fetch_one(&mut *probe_tx)
        .await
        .unwrap();
        assert_eq!(
            held_alter_locks, 1,
            "uncommitted ALTER INDEX must hold AccessExclusiveLock on the leaf index"
        );
        probe_tx.rollback().await.unwrap();
    }

    let report = db
        .tune_gin_index_with_cleaner(
            GinIndexTuneOptions {
                dry_run: false,
                partition: Some("events_p_past".into()),
                fastupdate: Some(false),
                clean_pending_lists: true,
                ..Default::default()
            },
            move |oid, _lock_timeout, _stmt_timeout| {
                let pool = observer_pool.clone();
                async move {
                    let relopts = leaf_reloptions(&pool, oid).await;
                    assert!(
                        relopts.iter().any(|opt| opt == "fastupdate=off"),
                        "ALTER INDEX reloptions must be committed and visible before cleanup starts: {relopts:?}"
                    );

                    let alter_locks: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_catalog.pg_locks \
                         WHERE relation = $1::oid AND mode = 'AccessExclusiveLock'",
                    )
                    .bind(oid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    assert_eq!(
                        alter_locks, 0,
                        "AccessExclusiveLock from ALTER INDEX must be released before cleanup"
                    );

                    let other_backend_locks: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_catalog.pg_locks \
                         WHERE relation = $1::oid AND pid <> pg_backend_pid()",
                    )
                    .bind(oid)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    assert_eq!(
                        other_backend_locks, 0,
                        "tuning backend must not hold any lock on the leaf index when cleanup starts"
                    );

                    Err(DbError::InvalidData("simulated cleanup failure".into()))
                }
            },
        )
        .await
        .expect("tune_gin_index returns report even if cleanup fails");

    assert_eq!(report.indexes_updated, 1, "{report:?}");
    assert_eq!(report.indexes_skipped, 0, "{report:?}");
    assert_eq!(report.indexes[0].alter_attempts, 1, "{report:?}");
    assert_eq!(report.total_pages_cleaned, 0, "{report:?}");
    assert!(
        report.indexes[0]
            .reloptions_after
            .iter()
            .any(|opt| opt == "fastupdate=off"),
        "{report:?}"
    );
    let err = report.indexes[0]
        .error
        .as_deref()
        .expect("cleanup failure must be reported in leaf.error");
    assert!(err.contains("ALTER INDEX committed"), "{err}");
    assert!(err.contains("simulated cleanup failure"), "{err}");

    let persisted = leaf_reloptions(db.pool(), target_oid).await;
    assert!(
        persisted.iter().any(|opt| opt == "fastupdate=off"),
        "ALTER INDEX must remain persisted after cleanup failure: {persisted:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_skips_noop_alter_and_allows_cleanup_retry() {
    let (db, _scratch) = migrated_db("gin_tune_noop_skip").await;

    let community_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, 'gin-noop.example')")
        .bind(community_id)
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig) \
         SELECT $1, decode(lpad(to_hex(n), 64, '0'), 'hex'), decode(repeat('22', 32), 'hex'), \
                TIMESTAMPTZ '2025-12-15 00:00:00+00' + (n || ' seconds')::interval, \
                9, jsonb_build_array(jsonb_build_array('e', lpad(to_hex(n), 64, 'b'))), \
                'msg ' || n, decode(repeat('33', 64), 'hex') \
         FROM generate_series(1, 200) n",
    )
    .bind(community_id)
    .execute(db.pool())
    .await
    .unwrap();

    let first = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            pending_list_limit_kb: Some(512),
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(first.indexes_updated, 1);
    assert_eq!(first.indexes_skipped, 0);

    let past_oid = leaf_index_oid(db.pool(), "events_p_past").await;
    let reader_tx = hold_access_share_on_leaf_gin(db.pool(), "events_p_past", past_oid).await;

    let retry_clean = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            pending_list_limit_kb: Some(512),
            clean_pending_lists: true,
            lock_timeout_ms: 50,
            max_lock_retries: 0,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(retry_clean.indexes_updated, 0, "{retry_clean:?}");
    assert_eq!(retry_clean.indexes_skipped, 1, "{retry_clean:?}");
    assert!(retry_clean.indexes[0].alter_skipped, "{retry_clean:?}");
    assert_eq!(retry_clean.indexes[0].alter_attempts, 0, "{retry_clean:?}");
    assert!(retry_clean.indexes[0].error.is_none(), "{retry_clean:?}");
    assert!(
        retry_clean.total_pages_cleaned > 0,
        "cleanup retry must still run when ALTER INDEX is skipped: {retry_clean:?}"
    );
    reader_tx.commit().await.unwrap();

    let reset_once = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            reset: true,
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(reset_once.indexes_updated, 1);

    let reader_tx = hold_access_share_on_leaf_gin(db.pool(), "events_p_past", past_oid).await;
    let reset_noop = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            reset: true,
            clean_pending_lists: false,
            lock_timeout_ms: 50,
            max_lock_retries: 0,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(reset_noop.indexes_updated, 0, "{reset_noop:?}");
    assert_eq!(reset_noop.indexes_skipped, 1, "{reset_noop:?}");
    assert!(reset_noop.indexes[0].alter_skipped, "{reset_noop:?}");
    assert_eq!(reset_noop.indexes[0].alter_attempts, 0, "{reset_noop:?}");
    assert!(reset_noop.indexes[0].error.is_none(), "{reset_noop:?}");
    reader_tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_retries_lock_timeout_and_stops_on_first_alter_failure() {
    let (db, _scratch) = migrated_db("gin_tune_lock_retry").await;
    let past_oid = leaf_index_oid(db.pool(), "events_p_past").await;

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let locker_pool = db.pool().clone();
    let locker = tokio::spawn(async move {
        let tx = hold_access_share_on_leaf_gin(&locker_pool, "events_p_past", past_oid).await;
        let _ = ready_tx.send(());
        tokio::time::sleep(Duration::from_millis(180)).await;
        tx.commit().await.unwrap();
    });
    ready_rx.await.unwrap();

    let retried = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            pending_list_limit_kb: Some(512),
            clean_pending_lists: false,
            lock_timeout_ms: 50,
            max_lock_retries: 10,
            lock_retry_backoff_ms: 25,
            ..Default::default()
        })
        .await
        .unwrap();
    locker.await.unwrap();
    assert_eq!(retried.indexes_updated, 1, "{retried:?}");
    assert!(retried.indexes[0].error.is_none(), "{retried:?}");
    assert!(
        retried.indexes[0].alter_attempts >= 2,
        "expected lock timeout retry before succeeding: {retried:?}"
    );
    assert!(retried.indexes[0]
        .reloptions_after
        .iter()
        .any(|opt| opt == "gin_pending_list_limit=512"));

    db.maintain_partitions(
        PARTITION_MANAGER_MONTHS_AHEAD,
        PartitionMaintenancePolicy {
            create_enabled: true,
            advance_enabled: true,
        },
    )
    .await
    .unwrap();

    let all_leaves = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        all_leaves.indexes.len() >= 3,
        "expected at least 3 leaves after partition maintenance: {all_leaves:?}"
    );
    let blocked_table = all_leaves.indexes[1].table_name.clone();
    let blocked_oid = leaf_index_oid(db.pool(), &blocked_table).await;
    let third_table = all_leaves.indexes[2].table_name.clone();
    let third_oid = leaf_index_oid(db.pool(), &third_table).await;

    let blocker_tx = hold_access_share_on_leaf_gin(db.pool(), &blocked_table, blocked_oid).await;
    let cleaned_oids = Arc::new(Mutex::new(Vec::<Oid>::new()));
    let cleaned_oids_hook = Arc::clone(&cleaned_oids);

    let stopped = db
        .tune_gin_index_with_cleaner(
            GinIndexTuneOptions {
                dry_run: false,
                pending_list_limit_kb: Some(256),
                clean_pending_lists: true,
                lock_timeout_ms: 50,
                max_lock_retries: 2,
                lock_retry_backoff_ms: 10,
                ..Default::default()
            },
            move |oid, _lock_timeout, _stmt_timeout| {
                let cleaned = Arc::clone(&cleaned_oids_hook);
                async move {
                    cleaned.lock().unwrap().push(oid);
                    Ok(0)
                }
            },
        )
        .await
        .unwrap();
    blocker_tx.commit().await.unwrap();

    assert!(stopped.stopped_on_error, "{stopped:?}");
    assert_eq!(stopped.indexes_matched, all_leaves.indexes.len());
    assert_eq!(
        stopped.indexes.len(),
        2,
        "must stop on first ALTER failure without attempting later leaves: {stopped:?}"
    );
    assert_eq!(stopped.indexes_updated, 1, "{stopped:?}");
    assert!(stopped.indexes[0].error.is_none(), "{stopped:?}");
    assert!(stopped.indexes[0]
        .reloptions_after
        .iter()
        .any(|opt| opt == "gin_pending_list_limit=256"));
    assert!(stopped.indexes[1].error.is_some(), "{stopped:?}");
    assert_eq!(stopped.indexes[1].alter_attempts, 3, "{stopped:?}");
    assert_eq!(
        cleaned_oids.lock().unwrap().len(),
        1,
        "must not clean pending list for leaf whose ALTER INDEX failed"
    );

    let third_reloptions = leaf_reloptions(db.pool(), third_oid).await;
    assert!(
        !third_reloptions
            .iter()
            .any(|opt| opt == "gin_pending_list_limit=256"),
        "later leaf {third_table} must remain untouched after stop-on-first-ALTER-failure: {third_reloptions:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_rejects_unusable_leaf_before_altering_any_leaf() {
    let (db, _scratch) = migrated_db("gin_tune_unusable_preflight").await;

    sqlx::raw_sql(
        "CREATE TABLE public.gin_preflight_parent (id integer NOT NULL, tags jsonb NOT NULL) \
         PARTITION BY RANGE (id); \
         CREATE INDEX idx_gin_preflight_tags ON public.gin_preflight_parent USING gin (tags); \
         CREATE TABLE public.gin_preflight_a PARTITION OF public.gin_preflight_parent \
         FOR VALUES FROM (0) TO (1000); \
         CREATE SCHEMA gin_preflight_other; \
         CREATE TABLE gin_preflight_other.gin_preflight_b PARTITION OF public.gin_preflight_parent \
         FOR VALUES FROM (1000) TO (2000);",
    )
    .execute(db.pool())
    .await
    .unwrap();

    let error = db
        .tune_gin_index(GinIndexTuneOptions {
            index: "idx_gin_preflight_tags".into(),
            dry_run: false,
            pending_list_limit_kb: Some(512),
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(error, DbError::InvalidData(_)), "{error}");

    let usable_leaf_oid: Oid = sqlx::query_scalar(
        "SELECT c.oid \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid \
         JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         WHERE t.relname = 'gin_preflight_a'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        leaf_reloptions(db.pool(), usable_leaf_oid).await.is_empty(),
        "unusable-target preflight must reject before altering any usable leaf"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn partition_maintenance_catch_all_fallback_and_mixed_settings_warnings() {
    let (db, _scratch) = migrated_db("gin_tune_catchall_fallback").await;

    let before_names: std::collections::HashSet<String> = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .indexes
        .into_iter()
        .map(|leaf| leaf.table_name)
        .collect();

    let catch_all_only = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_future".into()),
            pending_list_limit_kb: Some(256),
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(catch_all_only.indexes_updated, 1);
    assert!(
        catch_all_only
            .warnings
            .iter()
            .any(|warning| warning.contains("events_p_past")),
        "expected mixed-settings warning naming untuned events_p_past: {:?}",
        catch_all_only.warnings
    );

    db.maintain_partitions(
        PARTITION_MANAGER_MONTHS_AHEAD,
        PartitionMaintenancePolicy {
            create_enabled: true,
            advance_enabled: true,
        },
    )
    .await
    .unwrap();

    let after_fallback = db
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(after_fallback.indexes_matched > before_names.len());
    let mut newly_created_count = 0usize;
    for leaf in &after_fallback.indexes {
        let is_new_or_replaced_catch_all =
            !before_names.contains(&leaf.table_name) || leaf.table_name == "events_p_future";
        if is_new_or_replaced_catch_all {
            newly_created_count += 1;
            assert!(
                leaf.reloptions_before
                    .iter()
                    .any(|opt| opt == "gin_pending_list_limit=256"),
                "new partition {} must inherit tuning from replaced catch-all: {:?}",
                leaf.table_name,
                leaf.reloptions_before
            );
        } else {
            assert!(
                leaf.reloptions_before.is_empty(),
                "pre-existing untuned partition {} should remain at defaults: {:?}",
                leaf.table_name,
                leaf.reloptions_before
            );
        }
    }
    assert!(
        newly_created_count >= 2,
        "expected at least one new monthly partition plus replacement catch-all"
    );

    let (db2, _scratch2) = migrated_db("gin_tune_mixed_defaults").await;
    let dry_single = db2
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            partition: Some("events_p_past".into()),
            pending_list_limit_kb: Some(256),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        dry_single
            .warnings
            .iter()
            .any(|warning| warning.contains("events_p_future")),
        "expected dry-run warning when single-leaf run leaves catch-all at defaults: {:?}",
        dry_single.warnings
    );

    let applied_single = db2
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: false,
            partition: Some("events_p_past".into()),
            pending_list_limit_kb: Some(256),
            clean_pending_lists: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        applied_single
            .warnings
            .iter()
            .any(|warning| warning.contains("events_p_future uses PostgreSQL defaults")),
        "expected rollover default warning: {:?}",
        applied_single.warnings
    );

    db2.maintain_partitions(
        PARTITION_MANAGER_MONTHS_AHEAD,
        PartitionMaintenancePolicy {
            create_enabled: true,
            advance_enabled: true,
        },
    )
    .await
    .unwrap();

    let after_mixed = db2
        .tune_gin_index(GinIndexTuneOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    for leaf in &after_mixed.indexes {
        if leaf.table_name == "events_p_past" {
            assert!(leaf
                .reloptions_before
                .iter()
                .any(|opt| opt == "gin_pending_list_limit=256"));
        } else {
            assert!(
                leaf.reloptions_before.is_empty(),
                "expected {} to remain at defaults when replaced catch-all had no tuning: {:?}",
                leaf.table_name,
                leaf.reloptions_before
            );
        }
    }
    assert!(
        after_mixed
            .warnings
            .iter()
            .any(|warning| warning.contains("already-created partitions using PostgreSQL defaults")),
        "expected warning listing already-created future partitions at defaults: {:?}",
        after_mixed.warnings
    );
}
