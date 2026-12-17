use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn cluster_global_partial_ownership_failure_preserves_completed_results() {
    let url = crate::test_support::database_url();
    // Create the role first so the scratch database drops all owned objects
    // before the role guard runs, even if an assertion panics.
    let role = crate::test_support::ScratchRole::create(&url, "gin_clean_owner", "NOLOGIN").await;
    let scratch = crate::test_support::ScratchDb::create(&url, "gin_clean_privilege").await;
    let admin = scratch.connect().await;
    sqlx::raw_sql(
        "CREATE TABLE fixture(part int,tags jsonb) PARTITION BY RANGE(part); \
        CREATE TABLE first PARTITION OF fixture FOR VALUES FROM (0) TO (100); \
        CREATE TABLE second PARTITION OF fixture FOR VALUES FROM (100) TO (200); \
        CREATE INDEX tags_idx ON fixture USING gin(tags); \
        INSERT INTO fixture SELECT n,jsonb_build_array(n) FROM generate_series(0,199) n;",
    )
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE first OWNER TO {}",
        role.name()
    )))
    .execute(&admin)
    .await
    .unwrap();
    let name = role.name().to_owned();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let name = name.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!("SET ROLE {name}")))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(scratch.url())
        .await
        .unwrap();
    let db = Db::from_pool(pool.clone());
    let report = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            index: "tags_idx".into(),
            ..options()
        })
        .await
        .unwrap();
    assert_eq!(report.indexes_matched, 2);
    assert_eq!(report.indexes_cleaned, 1, "{report:?}");
    assert!(report.total_pages_cleaned > 0);
    assert!(report.indexes[0].error.is_none(), "{report:?}");
    assert!(
        report.indexes[1].error.as_ref().unwrap().contains("owner"),
        "{report:?}"
    );
    assert_eq!(report.indexes[1].pages_cleaned, 0);
    pool.close().await;
    admin.close().await;
}

async fn setup() -> Db {
    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE gin_clean_fixture (part int NOT NULL,tags jsonb) PARTITION BY RANGE(part); \
         CREATE TABLE gin_clean_first PARTITION OF gin_clean_fixture FOR VALUES FROM (0) TO (1000); \
         CREATE TABLE gin_clean_second PARTITION OF gin_clean_fixture FOR VALUES FROM (1000) TO (2000); \
         CREATE INDEX gin_clean_tags ON gin_clean_fixture USING gin(tags jsonb_path_ops) WITH (fastupdate=on,gin_pending_list_limit=65536); \
         CREATE INDEX gin_clean_btree ON gin_clean_fixture(part); \
         INSERT INTO gin_clean_fixture SELECT n,jsonb_build_array('pending-'||n) FROM generate_series(0,1999) n;",
    ).execute(&pool).await.unwrap();
    Db::from_pool(pool)
}

fn options() -> GinPendingListCleanOptions {
    GinPendingListCleanOptions {
        index: "gin_clean_tags".into(),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lock_timeout_is_reported_per_leaf_without_stopping_other_leaves() {
    let db = setup().await;
    let mut blocker = db.pool().begin().await.unwrap();
    // A heap lock does not block this index-only maintenance. REINDEX retains
    // an exclusive lock on the index until this transaction rolls back.
    sqlx::query("REINDEX INDEX gin_clean_first_tags_idx")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let report = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            statement_timeout_secs: 1,
            ..options()
        })
        .await
        .unwrap();
    blocker.rollback().await.unwrap();
    assert_eq!(report.indexes_matched, 2);
    assert_eq!(report.indexes_cleaned, 1, "{report:?}");
    let first = report
        .indexes
        .iter()
        .find(|i| i.table_name == "gin_clean_first")
        .unwrap();
    assert!(
        first.error.as_ref().unwrap().contains("statement timeout"),
        "{report:?}"
    );
    let repeat = db.clean_gin_pending_lists(options()).await.unwrap();
    assert_eq!(repeat.indexes_cleaned, 2);
    assert!(
        repeat.total_pages_cleaned > 0,
        "timed-out leaf must remain retryable: {repeat:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn dry_run_targeted_cleanup_and_idempotent_rerun() {
    let db = setup().await;
    let preview = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            dry_run: true,
            ..options()
        })
        .await
        .unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.indexes_matched, 2);
    assert_eq!(preview.indexes_cleaned, 0);
    assert_eq!(preview.total_pages_cleaned, 0);
    assert!(preview
        .indexes
        .iter()
        .all(|i| i.error.is_none() && i.pages_cleaned == 0 && i.size_before_bytes.unwrap() > 0));
    let first = preview
        .indexes
        .iter()
        .find(|i| i.table_name == "gin_clean_first")
        .unwrap();
    // Table-name targeting must not flush the second leaf.
    let clean = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            partition: Some(first.table_name.clone()),
            ..options()
        })
        .await
        .unwrap();
    assert_eq!(clean.indexes_matched, 1);
    assert_eq!(clean.indexes_cleaned, 1);
    assert!(
        clean.total_pages_cleaned > 0,
        "dry run must preserve the pending list: {clean:?}"
    );
    // Index-name targeting sees the already-flushed leaf as empty.
    let repeat = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            partition: Some(first.index_name.clone()),
            ..options()
        })
        .await
        .unwrap();
    assert_eq!(repeat.indexes_cleaned, 1);
    assert_eq!(repeat.total_pages_cleaned, 0);
    let second = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            partition: Some("gin_clean_second".into()),
            ..options()
        })
        .await
        .unwrap();
    assert!(
        second.total_pages_cleaned > 0,
        "targeting first must preserve second: {second:?}"
    );
    let all = db.clean_gin_pending_lists(options()).await.unwrap();
    assert_eq!(all.indexes_matched, 2);
    assert_eq!(all.indexes_cleaned, 2);
    assert_eq!(all.total_pages_cleaned, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn standalone_and_nested_indexes_use_leaf_catalog_oids() {
    let db = setup().await;
    let standalone = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            index: "gin_clean_first_tags_idx".into(),
            ..options()
        })
        .await
        .unwrap();
    assert_eq!(standalone.indexes_cleaned, 1);
    assert!(standalone.total_pages_cleaned > 0);
    sqlx::raw_sql(
        "CREATE TABLE gin_nested(part int,tags jsonb) PARTITION BY RANGE(part); \
         CREATE TABLE gin_nested_middle PARTITION OF gin_nested FOR VALUES FROM (0) TO (100) PARTITION BY RANGE(part); \
         CREATE TABLE gin_nested_leaf PARTITION OF gin_nested_middle FOR VALUES FROM (0) TO (100); \
         CREATE INDEX gin_nested_tags ON gin_nested USING gin(tags); \
         INSERT INTO gin_nested SELECT n,jsonb_build_array(n) FROM generate_series(0,99) n; \
         CREATE TABLE gin_standalone(tags jsonb); \
         CREATE INDEX gin_standalone_tags ON gin_standalone USING gin(tags); \
         INSERT INTO gin_standalone SELECT jsonb_build_array(n) FROM generate_series(0,99) n;",
    ).execute(db.pool()).await.unwrap();
    for (index, table) in [
        ("gin_nested_tags", "gin_nested_leaf"),
        ("gin_standalone_tags", "gin_standalone"),
    ] {
        let report = db
            .clean_gin_pending_lists(GinPendingListCleanOptions {
                index: index.into(),
                ..options()
            })
            .await
            .unwrap();
        assert_eq!(report.indexes_matched, 1);
        assert_eq!(report.indexes_cleaned, 1);
        assert_eq!(report.indexes[0].table_name, table);
        assert!(report.total_pages_cleaned > 0);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rejects_unknown_non_gin_injection_and_invalid_timeout() {
    let db = setup().await;
    for index in [
        "absent",
        "gin_clean_fixture",
        "gin_clean_btree",
        "gin_clean_tags'; DROP TABLE gin_clean_fixture; --",
    ] {
        let error = db
            .clean_gin_pending_lists(GinPendingListCleanOptions {
                index: index.into(),
                ..options()
            })
            .await
            .unwrap_err();
        assert!(matches!(error, DbError::InvalidData(_)), "{error}");
    }
    let error = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            partition: Some("not_a_partition".into()),
            ..options()
        })
        .await
        .unwrap_err();
    assert!(matches!(error, DbError::InvalidData(_)));
    for timeout in [0, 601, u64::MAX] {
        assert!(matches!(
            db.clean_gin_pending_lists(GinPendingListCleanOptions {
                statement_timeout_secs: timeout,
                ..options()
            })
            .await,
            Err(DbError::InvalidData(_))
        ));
    }
    let report = db.clean_gin_pending_lists(options()).await.unwrap();
    assert_eq!(report.indexes_cleaned, 2);
    assert!(
        report.total_pages_cleaned > 0,
        "invalid selections must never flush anything"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn refuses_the_whole_selection_when_any_leaf_is_unusable() {
    let db = setup().await;
    // A partition in another schema gets its leaf index there too.
    sqlx::raw_sql(
        "CREATE SCHEMA gin_clean_elsewhere; \
         CREATE TABLE gin_clean_elsewhere.gin_clean_third PARTITION OF gin_clean_fixture FOR VALUES FROM (2000) TO (3000); \
         INSERT INTO gin_clean_fixture SELECT n,jsonb_build_array('pending-'||n) FROM generate_series(2000,2099) n;",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let error = db.clean_gin_pending_lists(options()).await.unwrap_err();
    assert!(matches!(error, DbError::InvalidData(_)), "{error}");
    let first = db
        .clean_gin_pending_lists(GinPendingListCleanOptions {
            partition: Some("gin_clean_first".into()),
            ..options()
        })
        .await
        .unwrap();
    assert!(
        first.total_pages_cleaned > 0,
        "a refused selection must not flush any leaf: {first:?}"
    );
}
