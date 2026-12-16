//! The `workflow.home_channel.v1` backfill stores a channel on old NULL rows of
//! `workflows`, `workflow_runs`, `workflow_approvals` and
//! `scheduled_workflow_fires`, in batches, through the production store
//! (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`), and
//! leaves everything else alone.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::backfill::{
    Audited, Backfill, BackfillRecord, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    Disposition, ExecutionLimits, OperatorRequest, RetryPolicy, ValidationOutcome,
};
use super::workflow_home_backfill::WorkflowHomeChannel;
use crate::{Db, DbConfig, HOME_CHANNEL_ID};

/// The migration that adds the reaction channel column, after every table the
/// backfill touches or reads exists.
const SCRATCH_MIGRATION: i64 = 20261210220014;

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

async fn scratch(prefix: &str) -> (PgPool, crate::test_support::ScratchDb, BackfillStore) {
    let (pool, scratch) = crate::test_support::ScratchDb::migrated_through(
        &crate::test_support::database_url(),
        prefix,
        SCRATCH_MIGRATION,
    )
    .await;
    let db = Db::new(&DbConfig {
        database_url: scratch.url().to_owned(),
        ..DbConfig::default()
    })
    .await
    .expect("connect to the scratch database");
    (pool, scratch, db.backfill_store())
}

async fn row(store: &BackfillStore, definition: &WorkflowHomeChannel) -> BackfillRecord {
    store
        .get(Backfill::id(definition))
        .await
        .expect("read the backfill row")
        .expect("registered")
}

fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

fn fresh<T: std::fmt::Debug>(audited: Audited<T>) -> T {
    match audited {
        Audited::Fresh(outcome) => outcome,
        other => panic!("expected a fresh outcome, got {other:?}"),
    }
}

/// Register and start `definition` as an operator would, then claim it.
async fn started(store: &BackfillStore, definition: &WorkflowHomeChannel) -> Claim {
    store
        .register(Backfill::id(definition), "test")
        .await
        .expect("register");
    let control = fresh(
        store
            .start(definition, &limits(), &op())
            .await
            .expect("start"),
    );
    assert!(matches!(control, Control::Applied(_)), "{control:?}");
    claim_row(store, definition).await
}

async fn claim_row(store: &BackfillStore, definition: &WorkflowHomeChannel) -> Claim {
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

/// Run batches the way the relay worker does, until one does not advance.
async fn run_batches(
    store: &BackfillStore,
    definition: &WorkflowHomeChannel,
    claim: &Claim,
) -> Vec<BatchOutcome> {
    let mut outcomes = Vec::new();
    loop {
        let outcome = store
            .run_batch(definition, claim, &limits())
            .await
            .expect("run a batch");
        outcomes.push(outcome);
        if !matches!(outcome, BatchOutcome::Advanced { .. }) {
            return outcomes;
        }
    }
}

async fn complete(store: &BackfillStore, definition: &WorkflowHomeChannel, claim: &Claim) {
    assert_eq!(
        store
            .validate_and_complete(definition, claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}

fn batch_items(outcomes: &[BatchOutcome]) -> Vec<u32> {
    outcomes
        .iter()
        .map(|outcome| match outcome {
            BatchOutcome::Advanced { items } | BatchOutcome::ReachedBound { items } => *items,
            other => panic!("unexpected batch outcome {other:?}"),
        })
        .collect()
}

/// A community with a fixed id, so tests control the order batches visit.
async fn community(pool: &PgPool, id: Uuid) -> Uuid {
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("workflow-home-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    id
}

fn community_id(prefix: u8) -> Uuid {
    let mut bytes = [0_u8; 16];
    bytes[0] = prefix;
    Uuid::from_bytes(bytes)
}

/// `count` workflows storing `channel`.
async fn seed_workflows(pool: &PgPool, community: Uuid, channel: Option<Uuid>, count: i32) {
    sqlx::query(
        "INSERT INTO workflows (community_id, name, owner_pubkey, channel_id, definition, \
                                definition_hash) \
         SELECT $1, 'w', sha256('o'::bytea), $2, '{}'::jsonb, sha256('d'::bytea) \
         FROM generate_series(1, $3)",
    )
    .bind(community)
    .bind(channel)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed workflows");
}

/// One workflow with a known id.
async fn seed_workflow(pool: &PgPool, community: Uuid, id: Uuid, channel: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO workflows (community_id, id, name, owner_pubkey, channel_id, definition, \
                                definition_hash) \
         VALUES ($1, $2, 'w', sha256('o'::bytea), $3, '{}'::jsonb, sha256('d'::bytea))",
    )
    .bind(community)
    .bind(id)
    .bind(channel)
    .execute(pool)
    .await
    .expect("seed a workflow");
}

/// `count` runs, approvals and fires of `workflow`, each storing `channel`.
async fn seed_children(
    pool: &PgPool,
    community: Uuid,
    workflow: Uuid,
    channel: Option<Uuid>,
    count: i32,
) {
    sqlx::query(
        "INSERT INTO workflow_runs (community_id, workflow_id, channel_id) \
         SELECT $1, $2, $3 FROM generate_series(1, $4)",
    )
    .bind(community)
    .bind(workflow)
    .bind(channel)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed runs");
    sqlx::query(
        "INSERT INTO workflow_approvals \
             (community_id, token, workflow_id, channel_id, run_id, step_id, step_index, \
              approver_spec, expires_at) \
         SELECT $1, sha256((gen_random_uuid()::text || n::text)::bytea), $2, $3, gen_random_uuid(), 'gate', 0, \
                '@anyone', now() + interval '1 hour' \
         FROM generate_series(1, $4) n",
    )
    .bind(community)
    .bind(workflow)
    .bind(channel)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed approvals");
    sqlx::query(
        "INSERT INTO scheduled_workflow_fires \
             (community_id, workflow_id, channel_id, scheduled_for) \
         SELECT $1, $2, $3, clock_timestamp() + n * interval '1 second' \
         FROM generate_series(1, $4) n",
    )
    .bind(community)
    .bind(workflow)
    .bind(channel)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed fires");
}

const TABLES: [&str; 4] = [
    "workflows",
    "workflow_runs",
    "workflow_approvals",
    "scheduled_workflow_fires",
];

/// Rows of `table` in `community`, grouped by stored channel.
async fn counts(pool: &PgPool, table: &str, community: Uuid) -> Vec<(Option<Uuid>, i64)> {
    let sql = match table {
        "workflows" => {
            "SELECT channel_id, count(*) FROM workflows WHERE community_id = $1 \
             GROUP BY channel_id ORDER BY channel_id NULLS FIRST"
        }
        "workflow_runs" => {
            "SELECT channel_id, count(*) FROM workflow_runs WHERE community_id = $1 \
             GROUP BY channel_id ORDER BY channel_id NULLS FIRST"
        }
        "workflow_approvals" => {
            "SELECT channel_id, count(*) FROM workflow_approvals WHERE community_id = $1 \
             GROUP BY channel_id ORDER BY channel_id NULLS FIRST"
        }
        "scheduled_workflow_fires" => {
            "SELECT channel_id, count(*) FROM scheduled_workflow_fires WHERE community_id = $1 \
             GROUP BY channel_id ORDER BY channel_id NULLS FIRST"
        }
        other => panic!("unknown table {other}"),
    };
    sqlx::query_as(sql)
        .bind(community)
        .fetch_all(pool)
        .await
        .expect("count rows")
}

/// NULL channels across the four tables, in every community.
async fn null_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM workflows WHERE channel_id IS NULL) \
              + (SELECT count(*) FROM workflow_runs WHERE channel_id IS NULL) \
              + (SELECT count(*) FROM workflow_approvals WHERE channel_id IS NULL) \
              + (SELECT count(*) FROM scheduled_workflow_fires WHERE channel_id IS NULL)",
    )
    .fetch_one(pool)
    .await
    .expect("count NULL rows")
}

/// Batch sizes for tables of `sizes` rows: each table in chunks of at most
/// 1,000, and no batch crossing a table.
fn chunks(sizes: &[u32]) -> Vec<u32> {
    sizes
        .iter()
        .flat_map(|&size| {
            let mut rest = size;
            let mut out = Vec::new();
            while rest > 0 {
                out.push(rest.min(1000));
                rest -= rest.min(1000);
            }
            out
        })
        .collect()
}

/// Workflows with no channel get the home id; their runs, approvals and fires
/// get their workflow's channel, or the home id when the workflow has none or
/// is gone. Rows that already have a channel are kept, batches stop at the
/// table boundaries, and a rerun changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_stores_the_workflow_channel_in_batches_and_reruns_cleanly() {
    let (pool, _scratch, store) = scratch("workflow_home_backfill").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let other = community(&pool, Uuid::new_v4()).await;
    let channel = Uuid::new_v4();
    let elsewhere = Uuid::new_v4();
    let (home_wf, channel_wf, gone_wf) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    seed_workflow(&pool, active, home_wf, None).await;
    seed_workflow(&pool, active, channel_wf, Some(channel)).await;
    // 1,200 more workflows with no channel, and three that already have the
    // home id or a channel.
    seed_workflows(&pool, active, None, 1200).await;
    seed_workflows(&pool, active, Some(HOME_CHANNEL_ID), 2).await;
    seed_workflows(&pool, active, Some(elsewhere), 1).await;
    // A workflow whose own id is the nil UUID, the first id a batch reads.
    seed_workflow(&pool, other, Uuid::nil(), None).await;
    // Children: 1,050 of the channel-less workflow, 3 of the channel
    // workflow, 2 of a workflow that is gone, and rows that already have a
    // channel (kept as they are).
    seed_children(&pool, active, home_wf, None, 1050).await;
    seed_children(&pool, active, channel_wf, None, 3).await;
    seed_children(&pool, active, gone_wf, None, 2).await;
    seed_children(&pool, active, channel_wf, Some(elsewhere), 4).await;
    seed_children(&pool, other, Uuid::nil(), None, 2).await;
    assert!(null_rows(&pool).await > 0);

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    // Active and other: 1,205 + 1 workflows; 1,059 + 2 runs, approvals and
    // fires each. A batch reads rows of one table in key order, whatever
    // their communities, so the community mix does not change the sizes.
    assert_eq!(
        batch_items(&outcomes),
        chunks(&[1205 + 1, 1059 + 2, 1059 + 2, 1059 + 2])
    );
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store, &definition, &claim).await;
    let record = row(&store, &definition).await;
    assert_eq!(record.state, BackfillState::Completed);
    assert_eq!(record.items, 1206 + 3 * 1061);

    let expect = || async {
        assert_eq!(null_rows(&pool).await, 0);
        // 1,201 with no channel and 2 with the home id; the others keep theirs.
        let mut want = vec![
            (Some(HOME_CHANNEL_ID), 1203),
            (Some(channel), 1),
            (Some(elsewhere), 1),
        ];
        want.sort_by_key(|(channel, _)| *channel);
        assert_eq!(counts(&pool, "workflows", active).await, want);
        for table in &TABLES[1..] {
            // 1,050 of the channel-less workflow and 2 of the gone one get the
            // home id, 3 of the channel workflow get its channel, and 4 keep
            // the channel they had.
            let mut want = vec![
                (Some(HOME_CHANNEL_ID), 1052),
                (Some(channel), 3),
                (Some(elsewhere), 4),
            ];
            want.sort_by_key(|(channel, _)| *channel);
            assert_eq!(counts(&pool, table, active).await, want, "{table}");
            assert_eq!(
                counts(&pool, table, other).await,
                vec![(Some(HOME_CHANNEL_ID), 2)],
                "{table}"
            );
        }
    };
    expect().await;

    // Completion is terminal: starting again changes nothing.
    let again = fresh(
        store
            .start(&definition, &limits(), &op())
            .await
            .expect("restart"),
    );
    assert!(matches!(again, Control::Unchanged(_)), "{again:?}");
    expect().await;
}

/// A deletion that may still be aborted defers the batch that reaches its
/// rows. The batches before it keep their checkpoint, the deferral rolls back
/// whole and uses no retry attempt, and once the deletion is aborted the
/// backfill resumes from the checkpoint and finishes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_resumes_from_its_checkpoint_after_waiting_for_a_deletion() {
    let (pool, _scratch, store) = scratch("workflow_home_deferral").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    // Batches read rows in community order, so the deleting community, which
    // sorts last, is first reached by the second batch.
    let active = community(&pool, community_id(1)).await;
    let deleting = community(&pool, community_id(0xff)).await;
    seed_workflows(&pool, active, None, 1500).await;
    seed_workflows(&pool, deleting, None, 4).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    // The first batch repaired 1,000 rows. The second reads the rest of the
    // active community and the deleting one, and rolls back.
    assert_eq!(
        outcomes,
        vec![
            BatchOutcome::Advanced { items: 1000 },
            BatchOutcome::Failed(Disposition::RetryScheduled)
        ]
    );
    let waiting = row(&store, &definition).await;
    assert_eq!(waiting.state, BackfillState::Running);
    assert_eq!(waiting.attempts, 0, "a deferral uses no retry attempt");
    assert!(waiting.checkpoint.is_some(), "the first batch advanced");
    assert_eq!(waiting.items, 1000);
    assert_eq!(
        counts(&pool, "workflows", active).await,
        vec![(None, 500), (Some(HOME_CHANNEL_ID), 1000)]
    );
    assert_eq!(counts(&pool, "workflows", deleting).await, vec![(None, 4)]);

    // The deletion is aborted: the backfill resumes after its checkpoint.
    sqlx::query("UPDATE communities SET deletion_state = 'active' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("abort the deletion");
    let claim = claim_row(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    assert_eq!(batch_items(&outcomes), vec![504]);
    complete(&store, &definition, &claim).await;
    let record = row(&store, &definition).await;
    assert_eq!(record.items, 1504, "no row was read twice");
    assert_eq!(null_rows(&pool).await, 0);
}

/// A worker that stops between batches, with its lease still held, leaves the
/// checkpoint after the last committed batch; the next claim continues there.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_continues_after_an_interrupted_worker() {
    let (pool, _scratch, store) = scratch("workflow_home_interrupt").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    seed_workflows(&pool, active, None, 2500).await;

    let claim = started(&store, &definition).await;
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("first batch"),
        BatchOutcome::Advanced { items: 1000 }
    );
    // The worker dies here. Expire its claim and let another take over.
    sqlx::query("UPDATE backfills SET claim_until = now() - interval '1 second' WHERE id = $1")
        .bind(Backfill::id(&definition).as_str())
        .execute(&pool)
        .await
        .expect("expire the claim");
    assert_eq!(null_rows(&pool).await, 1500);
    let claim = claim_row(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    assert_eq!(batch_items(&outcomes), vec![1000, 500]);
    complete(&store, &definition, &claim).await;
    assert_eq!(row(&store, &definition).await.items, 2500);
    assert_eq!(null_rows(&pool).await, 0);
}

/// Rows of a community that is gone are skipped, and validation does not
/// pass over them: the NOT NULL contract would fail on them too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_skips_a_gone_community_and_validation_names_its_rows() {
    let (pool, _scratch, store) = scratch("workflow_home_gone").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    // The gone community sorts first, so a batch that stops at it instead of
    // skipping it never reaches the active one.
    let gone = community(&pool, community_id(1)).await;
    let active = community(&pool, community_id(2)).await;
    let (a, g) = (Uuid::new_v4(), Uuid::new_v4());
    seed_workflow(&pool, active, a, None).await;
    seed_workflow(&pool, gone, g, None).await;
    seed_children(&pool, active, a, None, 1).await;
    seed_children(&pool, gone, g, None, 1).await;
    sqlx::query("UPDATE communities SET deleted_at = now() WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .expect("tombstone the community");

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    assert_eq!(
        counts(&pool, "workflows", gone).await,
        vec![(None, 1)],
        "the gone community's rows are skipped"
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let record = row(&store, &definition).await;
    assert_eq!(record.state, BackfillState::Failed);
    assert!(
        record
            .validation_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("4 workflow rows")),
        "{:?}",
        record.validation_detail
    );

    // The operator removes the residual rows and retries.
    for table in TABLES.into_iter().rev() {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE community_id = $1"
        )))
        .bind(gone)
        .execute(&pool)
        .await
        .expect("remove the residual rows");
    }
    let retried = fresh(
        store
            .retry(Backfill::id(&definition), &op())
            .await
            .expect("retry"),
    );
    assert!(
        matches!(&retried, Control::Applied(record) if record.state == BackfillState::Validating),
        "{retried:?}"
    );
    let claim = claim_row(&store, &definition).await;
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("run a batch"),
        BatchOutcome::NeedsValidation
    );
    complete(&store, &definition, &claim).await;
}

/// A community being deleted whose rows all have a channel changes nothing, so
/// it must not hold up the repair of the others: it is not admitted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_does_not_wait_for_a_deleting_community_with_nothing_to_repair() {
    let (pool, _scratch, store) = scratch("workflow_home_no_wait").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let deleting = community(&pool, Uuid::new_v4()).await;
    let channel = Uuid::new_v4();
    let (a, d) = (Uuid::new_v4(), Uuid::new_v4());
    seed_workflow(&pool, active, a, None).await;
    seed_children(&pool, active, a, None, 3).await;
    seed_workflow(&pool, deleting, d, Some(channel)).await;
    seed_children(&pool, deleting, d, Some(channel), 2).await;
    seed_children(&pool, deleting, d, Some(HOME_CHANNEL_ID), 1).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    assert!(
        matches!(outcomes.last(), Some(BatchOutcome::ReachedBound { .. })),
        "{outcomes:?}"
    );
    complete(&store, &definition, &claim).await;
    assert_eq!(
        counts(&pool, "workflow_runs", active).await,
        vec![(Some(HOME_CHANNEL_ID), 3)]
    );
    let mut want = vec![(Some(channel), 2), (Some(HOME_CHANNEL_ID), 1)];
    want.sort_by_key(|(channel, _)| *channel);
    assert_eq!(counts(&pool, "workflow_runs", deleting).await, want);
}

/// With no workflow rows there is nothing to cover, and the backfill still
/// completes through validation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_over_empty_tables_completes() {
    let (_pool, _scratch, store) = scratch("workflow_home_empty").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let claim = started(&store, &definition).await;
    complete(&store, &definition, &claim).await;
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

/// The readiness check passes only when the backfill row is `completed` and no
/// NULL channel remains in any of the four tables, in any community.
/// Dropping the `completed` requirement fails the `validating` step; dropping
/// a table from the NULL count fails the late-row step for that table.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_needs_a_completed_backfill_and_no_null_rows() {
    const READY: &str = "check-workflow-home-channel-ready.sql";
    let (pool, scratch, store) = scratch("workflow_home_ready").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let wf = Uuid::new_v4();
    seed_workflow(&pool, active, wf, None).await;
    seed_children(&pool, active, wf, None, 2).await;

    // Before the backfill is registered there is no row.
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "missing|1|2|2|2".into())
    );
    let claim = started(&store, &definition).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "running|1|2|2|2".into())
    );
    assert!(matches!(
        run_batches(&store, &definition, &claim).await.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    // Every row is repaired, but validation has not completed the row.
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "validating|0|0|0|0".into())
    );
    complete(&store, &definition, &claim).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0|0|0|0".into())
    );

    // A relay that still stored NULL after the backfill captured its bound
    // leaves rows `completed` does not cover. The row count catches each.
    for (table, late) in [
        (
            "workflows",
            "INSERT INTO workflows (community_id, name, owner_pubkey, definition, definition_hash) \
             VALUES ($1, 'late', sha256('o'::bytea), '{}'::jsonb, sha256('d'::bytea))",
        ),
        (
            "workflow_runs",
            "INSERT INTO workflow_runs (community_id, workflow_id) VALUES ($1, gen_random_uuid())",
        ),
        (
            "workflow_approvals",
            "INSERT INTO workflow_approvals (community_id, token, workflow_id, run_id, step_id, \
                 step_index, approver_spec, expires_at) \
             VALUES ($1, sha256('late'::bytea), gen_random_uuid(), gen_random_uuid(), 'gate', 0, \
                     '@anyone', now())",
        ),
        (
            "scheduled_workflow_fires",
            "INSERT INTO scheduled_workflow_fires (community_id, workflow_id, scheduled_for) \
             VALUES ($1, gen_random_uuid(), now())",
        ),
    ] {
        sqlx::query(late)
            .bind(active)
            .execute(&pool)
            .await
            .expect("seed a late NULL row");
        let (ready, line) = run_script(scratch.url(), READY).await;
        assert!(!ready, "{table}: {line}");
        assert!(line.starts_with("completed|"), "{table}: {line}");
        assert_ne!(line, "completed|0|0|0|0", "{table}");
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET channel_id = '{HOME_CHANNEL_ID}' WHERE channel_id IS NULL"
        )))
        .execute(&pool)
        .await
        .expect("repair the late row");
        assert_eq!(
            run_script(scratch.url(), READY).await,
            (true, "completed|0|0|0|0".into()),
            "{table}"
        );
    }
}

/// A row above the bound the backfill captured at start is outside its source
/// set: validation counts NULL rows only through the bound, so the run still
/// completes, and the readiness check, which counts every row, fails until
/// the row is repaired. This is why the contract change gates on the script
/// and not on `completed` alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_null_row_above_the_bound_completes_and_fails_readiness() {
    const READY: &str = "check-workflow-home-channel-ready.sql";
    let (pool, scratch, store) = scratch("workflow_home_above_bound").await;
    let definition = WorkflowHomeChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let wf = Uuid::new_v4();
    seed_workflow(&pool, active, wf, None).await;
    seed_children(&pool, active, wf, None, 2).await;
    let claim = started(&store, &definition).await;

    // A relay that still stores NULL writes a fire after the bound was
    // captured. Fires come last in the source order and sort by time, so this
    // one is above the bound.
    sqlx::query(
        "INSERT INTO scheduled_workflow_fires (community_id, workflow_id, scheduled_for) \
         VALUES ($1, $2, now() + interval '10 years')",
    )
    .bind(active)
    .bind(wf)
    .execute(&pool)
    .await
    .expect("seed a late NULL fire");

    assert!(matches!(
        run_batches(&store, &definition, &claim).await.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store, &definition, &claim).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "completed|0|0|0|1".into())
    );

    sqlx::query("UPDATE scheduled_workflow_fires SET channel_id = $1 WHERE channel_id IS NULL")
        .bind(HOME_CHANNEL_ID)
        .execute(&pool)
        .await
        .expect("repair the late row");
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0|0|0|0".into())
    );
}
