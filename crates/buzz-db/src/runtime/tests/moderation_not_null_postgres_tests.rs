//! Migrations 20261210222000-20261210222200 make `channel_id` NOT NULL on
//! `moderation_reports` and `moderation_actions`. They fail closed when the
//! `moderation.home_channel.v1` backfill of old NULL rows has not run, and
//! apply cleanly after it.

use std::time::Duration;

use super::*;
use crate::backfill::{
    Audited, Backfill, BackfillState, BackfillStore, BatchOutcome, Claim, Control, ExecutionLimits,
    OperatorRequest, RetryPolicy, ValidationOutcome,
};
use crate::moderation_home_backfill::ModerationHomeChannel;

/// A version before the contract: migrating through it leaves both columns
/// nullable.
const BEFORE: i64 = 20261209192103;
/// Adds the `backfill_audit` table, the last table the backfill store writes.
const BACKFILL_AUDIT_TABLE: i64 = 20261209224848;
/// Adds the NOT VALID checks.
const CHECK: i64 = 20261210222000;
/// Validates the checks.
const VALIDATE: i64 = 20261210222100;
/// Sets NOT NULL and drops the checks.
const SET_NOT_NULL: i64 = 20261210222200;
/// The three contract migrations, in order.
const CONTRACT: [&str; 3] = [
    include_str!("../../../../../migrations/20261210222000_moderation_channel_not_null_check.sql"),
    include_str!(
        "../../../../../migrations/20261210222100_moderation_channel_not_null_validate.sql"
    ),
    include_str!("../../../../../migrations/20261210222200_moderation_channel_not_null_set.sql"),
];

/// One report and one action with `channel` (NULL or the home id).
async fn seed(pool: &PgPool, channel: Option<Uuid>) {
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("not-null-{}.example", community.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, \
          report_type, channel_id) \
         VALUES ($1, sha256('r'::bytea), sha256('p'::bytea), 'pubkey', sha256('t'::bytea), \
                 'spam', $2)",
    )
    .bind(community)
    .bind(channel)
    .execute(pool)
    .await
    .expect("seed report");
    sqlx::query(
        "INSERT INTO moderation_actions \
         (community_id, actor_pubkey, action, target_pubkey, channel_id) \
         VALUES ($1, sha256('a'::bytea), 'ban', sha256('t'::bytea), $2)",
    )
    .bind(community)
    .bind(channel)
    .execute(pool)
    .await
    .expect("seed action");
}

async fn nullable(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar(
        "SELECT is_nullable = 'YES' FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 AND column_name = 'channel_id'",
    )
    .bind(table)
    .fetch_one(pool)
    .await
    .expect("read channel_id nullability")
}

/// The channel_id not-null checks on both tables: how many exist, and how
/// many are validated. A VALIDATE step dropped for either table leaves its
/// check unvalidated.
async fn not_null_checks(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE convalidated) FROM pg_constraint \
         WHERE conrelid IN ('public.moderation_reports'::regclass, \
                            'public.moderation_actions'::regclass) \
           AND conname LIKE '%channel_id_not_null'",
    )
    .fetch_one(pool)
    .await
    .expect("count not-null checks")
}

/// One run from before the contract, against unrepaired rows: the contract
/// stops at validation with an error, keeps every row, and leaves the
/// columns nullable. Drop the VALIDATE step and the contract passes over a
/// NULL row (RED).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn contract_fails_closed_on_unrepaired_rows() {
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "mod_not_null_open", BEFORE).await;
    seed(&pool, None).await;
    seed(&pool, Some(Uuid::nil())).await;

    let error = migration::run_migrations_through(&pool, SET_NOT_NULL)
        .await
        .expect_err("a NULL channel must stop the contract");
    assert!(
        error.to_string().contains("channel_id_not_null"),
        "must name the check that failed: {error}"
    );

    for hint in [
        "moderation.home_channel.v1",
        "check-moderation-home-channel-ready.sql",
        "completed|0|0",
    ] {
        assert!(error.to_string().contains(hint), "missing {hint}: {error}");
    }

    let versions: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&pool)
            .await
            .expect("applied versions");
    assert_eq!(
        versions.last().copied(),
        Some(CHECK),
        "stops after the checks"
    );
    for table in ["moderation_reports", "moderation_actions"] {
        assert!(nullable(&pool, table).await, "{table} stays nullable");
        let rows: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(&pool)
                .await
                .expect("count rows");
        assert_eq!(rows, 2, "{table} keeps its rows");
    }
}

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(120),
        batch_timeout: Duration::from_secs(30),
        lock_timeout: Duration::from_secs(5),
        validation_timeout: Duration::from_secs(30),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

async fn claim_backfill(store: &BackfillStore, definition: &ModerationHomeChannel) -> Claim {
    store
        .claim(
            &[Backfill::id(definition).clone()],
            "worker",
            limits().lease,
        )
        .await
        .expect("claim")
        .expect("claimable")
}

/// Register and start the backfill as an operator would, and claim it.
async fn start_backfill(store: &BackfillStore, definition: &ModerationHomeChannel) -> Claim {
    store
        .register(Backfill::id(definition), "test")
        .await
        .expect("register");
    let request = OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    };
    let control = store
        .start(definition, &limits(), &request)
        .await
        .expect("start");
    assert!(
        matches!(control, Audited::Fresh(Control::Applied(_))),
        "{control:?}"
    );
    claim_backfill(store, definition).await
}

/// Run batches until one does not advance, as the relay worker does.
async fn run_batches(
    store: &BackfillStore,
    definition: &ModerationHomeChannel,
    claim: &Claim,
) -> BatchOutcome {
    loop {
        let outcome = store
            .run_batch(definition, claim, &limits())
            .await
            .expect("run a batch");
        if !matches!(outcome, BatchOutcome::Advanced { .. }) {
            return outcome;
        }
    }
}

/// After the backfill the same migrations apply: both columns are NOT NULL,
/// the temporary checks are gone, and a NULL write is refused. The rows are
/// repaired by the real definition, through the store, not by a test UPDATE.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn contract_applies_after_the_backfill() {
    let (pool, _scratch) = ScratchDb::migrated_through(
        &admin_url().await,
        "mod_not_null_done",
        BACKFILL_AUDIT_TABLE,
    )
    .await;
    seed(&pool, None).await;
    seed(&pool, Some(Uuid::nil())).await;
    let db = Db::from_pool(pool.clone());
    let store = db.backfill_store();
    let definition = ModerationHomeChannel::new().expect("definition");
    let claim = start_backfill(&store, &definition).await;
    assert!(matches!(
        run_batches(&store, &definition, &claim).await,
        BatchOutcome::ReachedBound { .. }
    ));
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );

    migration::run_migrations_through(&pool, VALIDATE)
        .await
        .expect("validate over repaired rows");
    assert_eq!(
        not_null_checks(&pool).await,
        (2, 2),
        "both checks validated"
    );
    migration::run_migrations_through(&pool, SET_NOT_NULL)
        .await
        .expect("set NOT NULL");

    assert_eq!(
        not_null_checks(&pool).await,
        (0, 0),
        "the checks are dropped"
    );
    for table in ["moderation_reports", "moderation_actions"] {
        assert!(!nullable(&pool, table).await, "{table} is NOT NULL");
    }
    let refused = sqlx::query(
        "INSERT INTO moderation_actions (community_id, actor_pubkey, action, channel_id) \
         VALUES ($1, sha256('a'::bytea), 'ban', NULL)",
    )
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await
    .expect_err("NULL channel is refused");
    assert!(refused.to_string().contains("channel_id"), "{refused}");
}

/// A fully migrated database with both columns nullable again, as before the
/// contract. Community deletion checks the database against the whole
/// deletion catalog, and later migrations add tables to it, so no partial
/// migration can serve that fixture.
async fn migrated_before_contract(prefix: &str) -> (PgPool, ScratchDb) {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, prefix).await;
    sqlx::raw_sql(
        "ALTER TABLE moderation_reports ALTER COLUMN channel_id DROP NOT NULL; \
         ALTER TABLE moderation_actions ALTER COLUMN channel_id DROP NOT NULL;",
    )
    .execute(&pool)
    .await
    .expect("make channel_id nullable again");
    (pool, scratch)
}

/// Run the contract migrations again, each in its own transaction as the
/// migrator runs them.
async fn replay_contract(pool: &PgPool) {
    for sql in CONTRACT {
        let mut tx = pool.begin().await.expect("begin");
        sqlx::raw_sql(sql)
            .execute(&mut *tx)
            .await
            .expect("contract step");
        tx.commit().await.expect("commit");
    }
}

/// A community `host` with one report and one action storing NULL.
async fn seed_null_community(db: &Db, host: &str) -> Uuid {
    let community = *db
        .ensure_configured_community(Scope::Fleet, host)
        .await
        .expect("create community")
        .id
        .as_uuid();
    let pool = db.pool();
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type) \
         VALUES ($1, sha256('r'::bytea), sha256('p'::bytea), 'pubkey', sha256('t'::bytea), 'spam')",
    )
    .bind(community)
    .execute(pool)
    .await
    .expect("seed report");
    sqlx::query(
        "INSERT INTO moderation_actions (community_id, actor_pubkey, action, target_pubkey) \
         VALUES ($1, sha256('a'::bytea), 'ban', sha256('t'::bytea))",
    )
    .bind(community)
    .execute(pool)
    .await
    .expect("seed action");
    community
}

/// Run a maintenance script with psql; return whether it succeeded and what
/// it printed.
async fn run_script(url: &str, script: &str) -> (bool, String) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/maintenance")
        .join(script);
    let output = tokio::process::Command::new("psql")
        .args(["-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1", "-f"])
        .arg(&path)
        .arg("--dbname")
        .arg(url)
        .output()
        .await
        .expect("run psql");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    )
}

/// The readiness check passes only when the backfill row is `completed` and
/// no NULL remains in any community. A community being deleted holds NULL
/// rows and makes the backfill wait; the check fails through that, through
/// `validating` (even with no NULL left), and passes once the deletion is
/// finished or aborted and the backfill completes.
/// Dropping the `completed` requirement fails the `validating` step;
/// dropping the NULL count fails the late-row step.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_needs_a_completed_backfill_and_no_null_rows() {
    const READY: &str = "check-moderation-home-channel-ready.sql";
    let (pool, scratch) = migrated_before_contract("mod_not_null_ready").await;
    let db = Db::from_pool(pool.clone());
    let host = |name: &str| format!("{name}-{}.example", Uuid::new_v4().simple());
    let (active_host, purged_host, aborted_host) =
        (host("active"), host("purged"), host("aborted"));
    seed_null_community(&db, &active_host).await;
    let purged = seed_null_community(&db, &purged_host).await;
    seed_null_community(&db, &aborted_host).await;
    // Two deletions in progress, taken to `quiescing` through the store.
    crate::deletion::quiesce_community_for_test(&db, &purged_host).await;
    let abortable = crate::deletion::quiesce_community_for_test(&db, &aborted_host).await;

    // Before the backfill is registered there is no row.
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "missing|3|3".into())
    );

    // The backfill waits for the communities being deleted, so it cannot
    // finish and repairs nothing: one page holds all three.
    let store = db.backfill_store();
    let definition = ModerationHomeChannel::new().expect("definition");
    let claim = start_backfill(&store, &definition).await;
    assert!(matches!(
        run_batches(&store, &definition, &claim).await,
        BatchOutcome::Failed(_)
    ));
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "running|3|3".into())
    );

    // Finishing one deletion removes its rows and tombstones the community.
    for table in ["moderation_reports", "moderation_actions"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE community_id = $1"
        )))
        .bind(purged)
        .execute(&pool)
        .await
        .expect("purge rows");
    }
    sqlx::query("UPDATE communities SET deleted_at = now() WHERE id = $1")
        .bind(purged)
        .execute(&pool)
        .await
        .expect("tombstone the purged community");
    // Aborting the other through the store returns it to service.
    db.deletion_store()
        .abort(abortable.id, "operator", "readiness fixture")
        .await
        .expect("abort the deletion");

    let claim = claim_backfill(&store, &definition).await;
    assert!(matches!(
        run_batches(&store, &definition, &claim).await,
        BatchOutcome::ReachedBound { .. }
    ));
    // Every row is repaired, but validation has not completed the row.
    assert_eq!(
        store
            .get(Backfill::id(&definition))
            .await
            .expect("read")
            .map(|r| r.state),
        Some(BackfillState::Validating)
    );
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "validating|0|0".into())
    );

    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0|0".into())
    );

    // A relay that still stored NULL after the backfill captured its bound
    // leaves a row `completed` does not cover. The row count catches it.
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type) \
         SELECT community_id, sha256('late'::bytea), sha256('p'::bytea), 'pubkey', \
                sha256('t'::bytea), 'spam' FROM moderation_actions LIMIT 1",
    )
    .execute(&pool)
    .await
    .expect("seed a late NULL report");
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "completed|1|0".into())
    );
    sqlx::query("DELETE FROM moderation_reports WHERE channel_id IS NULL")
        .execute(&pool)
        .await
        .expect("remove the late row");
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0|0".into())
    );

    replay_contract(&pool).await;
    for table in ["moderation_reports", "moderation_actions"] {
        assert!(!nullable(&pool, table).await, "{table} is NOT NULL");
    }
}
