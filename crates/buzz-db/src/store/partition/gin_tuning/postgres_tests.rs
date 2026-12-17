use super::*;
use crate::{
    partition::{PartitionMaintenancePolicy, PARTITION_MANAGER_MONTHS_AHEAD},
    test_support::ScratchDb,
};

async fn migrated_db(prefix: &str) -> (Db, ScratchDb) {
    let (pool, scratch) = ScratchDb::migrated(&crate::test_support::database_url(), prefix).await;
    (Db::from_pool(pool), scratch)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn tune_gin_index_dry_run_apply_targeted_reset_and_validation() {
    let (db, _scratch) = migrated_db("gin_tune_basic").await;

    // Seed rows into events_p_past so its GIN pending list is non-empty.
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

    // Validation failures must not mutate anything.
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

    // Dry run inspects all existing leaves without changing reloptions or flushing.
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

    // Apply sets gin_pending_list_limit=512 across every leaf and cleans pending lists.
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

    // Targeted partition tune updates only events_p_past.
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

    // Reset restores defaults on every leaf.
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

    // Tune all existing idx_events_tags_gin leaves to 512 KiB.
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

    // Advance partitions via standard maintain_partitions (no explicit override).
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

    // Now test explicit override on a fresh untuned DB via maintain_partitions_with_gin_tuning.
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
    db2.maintain_partitions_with_gin_tuning(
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
