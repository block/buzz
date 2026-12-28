//! The `moderation.home_channel.v1` backfill stores the home id on old NULL
//! channels of the moderation tables, in batches, through the production
//! store (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`),
//! and leaves everything else alone.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::backfill::{
    Audited, Backfill, BackfillRecord, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    Disposition, ExecutionLimits, OperatorRequest, RetryPolicy, ValidationOutcome,
};
use super::moderation_home_backfill::ModerationHomeChannel;
use crate::{Db, DbConfig, HOME_CHANNEL_ID};

/// The migration that adds the `backfill_audit` table, the last table the
/// backfill store writes. Later migrations make the moderation channels
/// `NOT NULL`, so the old NULL rows exist only before them.
const BACKFILL_AUDIT_TABLE: i64 = 20261209224848;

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

/// A scratch database from before the NOT NULL contract, where old rows
/// store NULL, and the store that runs backfills on it.
async fn scratch(prefix: &str) -> (PgPool, crate::test_support::ScratchDb, BackfillStore) {
    let (pool, scratch) = crate::test_support::ScratchDb::migrated_through(
        &crate::test_support::database_url(),
        prefix,
        BACKFILL_AUDIT_TABLE,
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

async fn row(store: &BackfillStore, definition: &ModerationHomeChannel) -> BackfillRecord {
    store
        .get(Backfill::id(definition))
        .await
        .expect("read the backfill row")
        .expect("registered")
}

/// A fresh operator request.
fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: Uuid::new_v4(),
        actor: [7; 32],
    }
}

/// The outcome of a request that ran now.
fn fresh<T: std::fmt::Debug>(audited: Audited<T>) -> T {
    match audited {
        Audited::Fresh(outcome) => outcome,
        other => panic!("expected a fresh outcome, got {other:?}"),
    }
}

/// Register and start `definition` as an operator would, then claim it.
async fn started(store: &BackfillStore, definition: &ModerationHomeChannel) -> Claim {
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

async fn claim_row(store: &BackfillStore, definition: &ModerationHomeChannel) -> Claim {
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
    definition: &ModerationHomeChannel,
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

async fn community(pool: &PgPool) -> Uuid {
    community_with_id(pool, Uuid::new_v4()).await
}

/// A community with a fixed id, so tests control the order batches visit.
fn community_id(prefix: u8) -> Uuid {
    let mut bytes = [0_u8; 16];
    bytes[0] = prefix;
    Uuid::from_bytes(bytes)
}

async fn community_with_id(pool: &PgPool, id: Uuid) -> Uuid {
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("home-backfill-{}.example", id.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    id
}

/// `count` reports and `count` actions in `community`, `channel` as given.
async fn seed(pool: &PgPool, community: Uuid, channel: Option<Uuid>, count: i32) {
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, \
          report_type, channel_id) \
         SELECT $1, sha256(($1::text || $3::text || n::text)::bytea), sha256('r'::bytea), \
                'pubkey', sha256('t'::bytea), 'spam', $2 \
         FROM generate_series(1, $4) n",
    )
    .bind(community)
    .bind(channel)
    .bind(channel.map(|c| c.to_string()).unwrap_or_default())
    .bind(count)
    .execute(pool)
    .await
    .expect("seed reports");
    sqlx::query(
        "INSERT INTO moderation_actions \
         (community_id, actor_pubkey, action, target_pubkey, channel_id) \
         SELECT $1, sha256('a'::bytea), 'ban', sha256('t'::bytea), $2 \
         FROM generate_series(1, $3) n",
    )
    .bind(community)
    .bind(channel)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed actions");
}

/// Rows of both tables in `community`, grouped by stored channel.
async fn counts(pool: &PgPool, community: Uuid) -> Vec<(Option<Uuid>, i64, i64)> {
    sqlx::query_as(
        "SELECT channel_id, \
                (SELECT count(*) FROM moderation_reports r \
                 WHERE r.community_id = $1 AND r.channel_id IS NOT DISTINCT FROM g.channel_id), \
                (SELECT count(*) FROM moderation_actions a \
                 WHERE a.community_id = $1 AND a.channel_id IS NOT DISTINCT FROM g.channel_id) \
         FROM (SELECT channel_id FROM moderation_reports WHERE community_id = $1 \
               UNION SELECT channel_id FROM moderation_actions WHERE community_id = $1) g \
         ORDER BY channel_id NULLS FIRST",
    )
    .bind(community)
    .fetch_all(pool)
    .await
    .expect("count rows")
}

/// The rows each batch in `outcomes` covered.
fn batch_items(outcomes: &[BatchOutcome]) -> Vec<u32> {
    outcomes
        .iter()
        .map(|outcome| match outcome {
            BatchOutcome::Advanced { items } | BatchOutcome::ReachedBound { items } => *items,
            other => panic!("unexpected batch outcome {other:?}"),
        })
        .collect()
}

async fn seed_nil_id_rows(pool: &PgPool, community: Uuid) {
    // Rows whose own id is the nil UUID, the first id the batches read.
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type) \
         VALUES ($1, '00000000-0000-0000-0000-000000000000', sha256('n'::bytea), sha256('r'::bytea), \
                 'pubkey', sha256('t'::bytea), 'spam')",
    )
    .bind(community)
    .execute(pool)
    .await
    .expect("seed a nil-id report");
    sqlx::query(
        "INSERT INTO moderation_actions (community_id, id, actor_pubkey, action, target_pubkey) \
         VALUES ($1, '00000000-0000-0000-0000-000000000000', sha256('a'::bytea), 'ban', sha256('t'::bytea))",
    )
    .bind(community)
    .execute(pool)
    .await
    .expect("seed a nil-id action");
}

/// More rows than one batch, a row whose id is the nil UUID, a row with a
/// channel, a second community, and a rerun.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_stores_the_home_id_in_batches_and_reruns_cleanly() {
    let (pool, _scratch, store) = scratch("moderation_home_backfill").await;
    let definition = ModerationHomeChannel::new().expect("definition");
    let active = community(&pool).await;
    let other = community(&pool).await;
    let channel = Uuid::new_v4();
    // 2,504 rows per table is three batches of at most 1,000.
    seed(&pool, active, None, 2500).await;
    seed(&pool, active, Some(channel), 3).await;
    seed_nil_id_rows(&pool, active).await;
    seed(&pool, other, None, 2).await;

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    // 2,506 reports, then 2,506 actions: each table is 1,000 + 1,000 + 506.
    assert_eq!(
        batch_items(&outcomes),
        vec![1000, 1000, 506, 1000, 1000, 506]
    );
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    let record = row(&store, &definition).await;
    assert_eq!(record.state, BackfillState::Completed);
    assert_eq!(record.items, 5012);

    let expect = || async {
        assert_eq!(
            counts(&pool, active).await,
            vec![(Some(HOME_CHANNEL_ID), 2501, 2501), (Some(channel), 3, 3)]
        );
        assert_eq!(
            counts(&pool, other).await,
            vec![(Some(HOME_CHANNEL_ID), 2, 2)]
        );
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

/// A community being deleted may still be aborted, so the batch that reaches
/// its rows waits, rolls back whole, and counts no attempt. Once the
/// deletion is aborted the backfill finishes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_waits_for_a_community_being_deleted() {
    let (pool, _scratch, store) = scratch("moderation_home_deferral").await;
    let definition = ModerationHomeChannel::new().expect("definition");
    let active = community(&pool).await;
    let deleting = community(&pool).await;
    seed(&pool, active, None, 5).await;
    seed(&pool, deleting, None, 4).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let claim = started(&store, &definition).await;
    // Both communities are on the first page, so the whole batch rolls back,
    // including the active community's rows.
    assert_eq!(
        run_batches(&store, &definition, &claim).await,
        vec![BatchOutcome::Failed(Disposition::RetryScheduled)]
    );
    let waiting = row(&store, &definition).await;
    assert_eq!(waiting.state, BackfillState::Running);
    assert_eq!(waiting.attempts, 0, "a deferral uses no retry attempt");
    assert_eq!(waiting.checkpoint, None, "no checkpoint passed the rows");
    assert_eq!(counts(&pool, active).await, vec![(None, 5, 5)]);
    assert_eq!(counts(&pool, deleting).await, vec![(None, 4, 4)]);

    // The deletion is aborted: the backfill finishes.
    sqlx::query("UPDATE communities SET deletion_state = 'active' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("abort the deletion");
    let claim = claim_row(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 5, 5)]
    );
    assert_eq!(
        counts(&pool, deleting).await,
        vec![(Some(HOME_CHANNEL_ID), 4, 4)]
    );
}

/// Rows of a community that is gone are skipped, and validation does not
/// pass over them: the NOT NULL contract would fail on them too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_skips_a_gone_community_and_validation_names_its_rows() {
    let (pool, _scratch, store) = scratch("moderation_home_gone").await;
    let definition = ModerationHomeChannel::new().expect("definition");
    // The gone community sorts first, so a batch that stops at it instead of
    // skipping it never reaches the active one.
    let gone = community_with_id(&pool, community_id(1)).await;
    let active = community_with_id(&pool, community_id(2)).await;
    seed(&pool, active, None, 2).await;
    seed(&pool, gone, None, 3).await;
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
    assert_eq!(counts(&pool, gone).await, vec![(None, 3, 3)]);
    assert_eq!(
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 2, 2)]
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
            .is_some_and(|detail| detail.starts_with("6 moderation rows")),
        "{:?}",
        record.validation_detail
    );

    // The operator removes the residual rows and retries. A failed row only
    // runs again through `retry`, which returns it to validation at the
    // existing bound; the worker then completes it.
    for table in ["moderation_reports", "moderation_actions"] {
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
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(
        row(&store, &definition).await.state,
        BackfillState::Completed
    );
}

/// A community being deleted whose rows all have a channel changes nothing, so
/// it must not hold up the repair of the others: it is not admitted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_does_not_wait_for_a_deleting_community_with_nothing_to_repair() {
    let (pool, _scratch, store) = scratch("moderation_home_no_wait").await;
    let definition = ModerationHomeChannel::new().expect("definition");
    let active = community(&pool).await;
    let deleting = community(&pool).await;
    let channel = Uuid::new_v4();
    seed(&pool, active, None, 5).await;
    // Rows with a real channel and with the home id: nothing to repair.
    seed(&pool, deleting, Some(channel), 3).await;
    seed(&pool, deleting, Some(HOME_CHANNEL_ID), 2).await;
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
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    assert_eq!(
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 5, 5)]
    );
    assert_eq!(
        counts(&pool, deleting).await,
        vec![(Some(HOME_CHANNEL_ID), 2, 2), (Some(channel), 3, 3)]
    );
}

/// With no moderation rows there is nothing to cover, and the backfill still
/// completes through validation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_over_empty_tables_completes() {
    let (_pool, _scratch, store) = scratch("moderation_home_empty").await;
    let definition = ModerationHomeChannel::new().expect("definition");
    let claim = started(&store, &definition).await;
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}
