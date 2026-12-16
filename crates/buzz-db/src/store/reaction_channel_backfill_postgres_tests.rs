//! The `reaction.channel.v1` backfill stores the target event's channel on old
//! NULL rows of `reactions`, in batches, through the production store
//! (`register`, `start`, `claim`, `run_batch`, `validate_and_complete`), and
//! leaves everything else alone.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::backfill::{
    Audited, Backfill, BackfillRecord, BackfillState, BackfillStore, BatchOutcome, Claim, Control,
    Disposition, ExecutionLimits, OperatorRequest, RetryPolicy, ValidationOutcome,
};
use super::reaction_channel_backfill::ReactionChannel;
use crate::{Db, DbConfig, HOME_CHANNEL_ID};

/// The migration that adds the reaction channel column. Later migrations may
/// make it `NOT NULL`, so the old NULL rows exist only through this one.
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

async fn row(store: &BackfillStore, definition: &ReactionChannel) -> BackfillRecord {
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
async fn started(store: &BackfillStore, definition: &ReactionChannel) -> Claim {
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

async fn claim_row(store: &BackfillStore, definition: &ReactionChannel) -> Claim {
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
    definition: &ReactionChannel,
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

async fn complete(store: &BackfillStore, definition: &ReactionChannel, claim: &Claim) {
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
        .bind(format!("reaction-channel-{}.example", id.simple()))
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

/// Every event and reaction here is created at this time, inside a partition
/// of the scratch database.
fn created() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-03-15T00:00:00Z")
        .expect("a valid timestamp")
        .to_utc()
}

fn event_id(name: &str) -> Vec<u8> {
    let mut id = name.as_bytes().to_vec();
    id.resize(32, 0);
    id
}

async fn seed_event(pool: &PgPool, community: Uuid, name: &str, channel: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             channel_id) \
         VALUES ($1, $2, sha256('p'::bytea), $3, 9, '[]'::jsonb, 'x', \
                 sha256('s'::bytea), $4)",
    )
    .bind(community)
    .bind(event_id(name))
    .bind(created())
    .bind(channel)
    .execute(pool)
    .await
    .expect("seed an event");
}

/// `count` reactions to event `name`, one per user, with `emoji`, each storing
/// `channel`. The event row may not exist.
async fn seed_reactions(
    pool: &PgPool,
    community: Uuid,
    name: &str,
    emoji: &str,
    channel: Option<Uuid>,
    count: i32,
) {
    sqlx::query(
        "INSERT INTO reactions (community_id, channel_id, event_created_at, event_id, pubkey, \
                                emoji) \
         SELECT $1, $2, $3, $4, sha256(n::text::bytea), $5 \
         FROM generate_series(1, $6) n",
    )
    .bind(community)
    .bind(channel)
    .bind(created())
    .bind(event_id(name))
    .bind(emoji)
    .bind(count)
    .execute(pool)
    .await
    .expect("seed reactions");
}

/// Rows of `reactions` in `community`, grouped by stored channel.
async fn counts(pool: &PgPool, community: Uuid) -> Vec<(Option<Uuid>, i64)> {
    sqlx::query_as(
        "SELECT channel_id, count(*) FROM reactions WHERE community_id = $1 \
         GROUP BY channel_id ORDER BY channel_id NULLS FIRST",
    )
    .bind(community)
    .fetch_all(pool)
    .await
    .expect("count rows")
}

fn sorted(mut counts: Vec<(Option<Uuid>, i64)>) -> Vec<(Option<Uuid>, i64)> {
    counts.sort_by_key(|(channel, _)| *channel);
    counts
}

async fn null_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM reactions WHERE channel_id IS NULL")
        .fetch_one(pool)
        .await
        .expect("count NULL rows")
}

/// A reaction takes the channel of its target event, the home id when the
/// event has none or is gone. Rows that already have a channel are kept, an
/// event with the same id in another community does not leak its channel,
/// batches count one group per user and event, and a rerun changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_stores_the_target_channel_in_batches_and_reruns_cleanly() {
    let (pool, _scratch, store) = scratch("reaction_channel_backfill").await;
    let definition = ReactionChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let other = community(&pool, Uuid::new_v4()).await;
    let (channel, elsewhere, foreign) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    seed_event(&pool, active, "in-channel", Some(channel)).await;
    seed_event(&pool, active, "channel-less", None).await;
    seed_event(&pool, active, "home", Some(HOME_CHANNEL_ID)).await;
    seed_event(&pool, active, "kept", Some(channel)).await;
    // 2,100 users react to one event: three batches with the other groups.
    seed_reactions(&pool, active, "in-channel", "a", None, 2100).await;
    // A second emoji from user 1 joins its group. User 2 has a second emoji
    // that already has a channel: only the NULL row changes.
    sqlx::query(
        "INSERT INTO reactions (community_id, channel_id, event_created_at, event_id, pubkey, \
                                emoji) \
         SELECT $1, $2, $3, $4, sha256(n::text::bytea), 'b' \
         FROM generate_series(1, 2) n",
    )
    .bind(active)
    .bind(Some(elsewhere))
    .bind(created())
    .bind(event_id("in-channel"))
    .execute(&pool)
    .await
    .expect("seed second emoji");
    sqlx::query(
        "UPDATE reactions SET channel_id = NULL WHERE community_id = $1 AND emoji = 'b' \
           AND pubkey = sha256('1'::bytea)",
    )
    .bind(active)
    .execute(&pool)
    .await
    .expect("first user's second emoji has no channel");
    seed_reactions(&pool, active, "channel-less", "a", None, 3).await;
    seed_reactions(&pool, active, "home", "a", None, 2).await;
    // The target of these is not in the events table.
    seed_reactions(&pool, active, "missing", "a", None, 2).await;
    // Already repaired, with a channel the event does not have: kept.
    seed_reactions(&pool, active, "kept", "a", Some(elsewhere), 3).await;
    // The same event id in another community has another channel.
    seed_event(&pool, other, "in-channel", Some(foreign)).await;
    seed_event(&pool, other, "channel-less", None).await;
    seed_reactions(&pool, other, "in-channel", "a", None, 2).await;
    seed_reactions(&pool, other, "channel-less", "a", None, 2).await;
    assert!(null_rows(&pool).await > 0);

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
    // 2,100 + 3 + 2 + 2 + 3 groups in the first community and 4 in the second.
    assert_eq!(batch_items(&outcomes), vec![1000, 1000, 114]);
    assert!(matches!(
        outcomes.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store, &definition, &claim).await;
    let record = row(&store, &definition).await;
    assert_eq!(record.state, BackfillState::Completed);
    assert_eq!(record.items, 2114);

    let expect = || async {
        assert_eq!(null_rows(&pool).await, 0);
        // The channel for 2,100 + user 1's second emoji, home for the
        // channel-less, home and missing targets, and the kept rows.
        assert_eq!(
            counts(&pool, active).await,
            sorted(vec![
                (Some(HOME_CHANNEL_ID), 7),
                (Some(channel), 2101),
                (Some(elsewhere), 1 + 3),
            ])
        );
        assert_eq!(
            counts(&pool, other).await,
            sorted(vec![(Some(HOME_CHANNEL_ID), 2), (Some(foreign), 2)])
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

/// A deletion that may still be aborted defers the batch that reaches its
/// rows. The batches before it keep their checkpoint, the deferral rolls back
/// whole and uses no retry attempt, and once the deletion is aborted the
/// backfill resumes from the checkpoint and finishes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_resumes_from_its_checkpoint_after_waiting_for_a_deletion() {
    let (pool, _scratch, store) = scratch("reaction_channel_deferral").await;
    let definition = ReactionChannel::new().expect("definition");
    // Batches read rows in community order, so the deleting community, which
    // sorts last, is first reached by the second batch.
    let active = community(&pool, community_id(1)).await;
    let deleting = community(&pool, community_id(0xff)).await;
    let channel = Uuid::new_v4();
    seed_event(&pool, active, "target", Some(channel)).await;
    seed_event(&pool, deleting, "target", Some(channel)).await;
    seed_reactions(&pool, active, "target", "a", None, 1500).await;
    seed_reactions(&pool, deleting, "target", "a", None, 4).await;
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(deleting)
        .execute(&pool)
        .await
        .expect("start deleting the community");

    let claim = started(&store, &definition).await;
    let outcomes = run_batches(&store, &definition, &claim).await;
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
        counts(&pool, active).await,
        sorted(vec![(None, 500), (Some(channel), 1000)])
    );
    assert_eq!(counts(&pool, deleting).await, vec![(None, 4)]);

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
    assert_eq!(row(&store, &definition).await.items, 1504);
    assert_eq!(null_rows(&pool).await, 0);
    assert_eq!(counts(&pool, deleting).await, vec![(Some(channel), 4)]);
}

/// A worker that stops between batches leaves the checkpoint after the last
/// committed batch; the next claim continues there.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_continues_after_an_interrupted_worker() {
    let (pool, _scratch, store) = scratch("reaction_channel_interrupt").await;
    let definition = ReactionChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    seed_event(&pool, active, "target", None).await;
    seed_reactions(&pool, active, "target", "a", None, 2500).await;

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
    assert_eq!(
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 2500)]
    );
}

/// Rows of a community that is gone are skipped, and validation does not
/// pass over them: the NOT NULL contract would fail on them too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_skips_a_gone_community_and_validation_names_its_rows() {
    let (pool, _scratch, store) = scratch("reaction_channel_gone").await;
    let definition = ReactionChannel::new().expect("definition");
    // The gone community sorts first, so a batch that stops at it instead of
    // skipping it never reaches the active one.
    let gone = community(&pool, community_id(1)).await;
    let active = community(&pool, community_id(2)).await;
    seed_reactions(&pool, active, "target", "a", None, 2).await;
    seed_reactions(&pool, gone, "target", "a", None, 3).await;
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
    assert_eq!(counts(&pool, gone).await, vec![(None, 3)]);
    assert_eq!(
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 2)]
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
            .is_some_and(|detail| detail.starts_with("3 reactions")),
        "{:?}",
        record.validation_detail
    );

    // The operator removes the residual rows and retries.
    sqlx::query("DELETE FROM reactions WHERE community_id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .expect("remove the residual rows");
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
    let (pool, _scratch, store) = scratch("reaction_channel_no_wait").await;
    let definition = ReactionChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    let deleting = community(&pool, Uuid::new_v4()).await;
    let channel = Uuid::new_v4();
    seed_reactions(&pool, active, "target", "a", None, 5).await;
    seed_reactions(&pool, deleting, "target", "a", Some(channel), 3).await;
    seed_reactions(&pool, deleting, "target", "b", Some(HOME_CHANNEL_ID), 2).await;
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
        counts(&pool, active).await,
        vec![(Some(HOME_CHANNEL_ID), 5)]
    );
    assert_eq!(
        counts(&pool, deleting).await,
        sorted(vec![(Some(channel), 3), (Some(HOME_CHANNEL_ID), 2)])
    );
}

/// With no reactions there is nothing to cover, and the backfill still
/// completes through validation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_over_an_empty_table_completes() {
    let (_pool, _scratch, store) = scratch("reaction_channel_empty").await;
    let definition = ReactionChannel::new().expect("definition");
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
/// NULL channel remains in any community. Dropping the `completed`
/// requirement fails the `validating` step; dropping the NULL count fails the
/// late-row step.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_needs_a_completed_backfill_and_no_null_rows() {
    const READY: &str = "check-reaction-channel-ready.sql";
    let (pool, scratch, store) = scratch("reaction_channel_ready").await;
    let definition = ReactionChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    seed_reactions(&pool, active, "target", "a", None, 2).await;

    // Before the backfill is registered there is no row.
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "missing|2".into())
    );
    let claim = started(&store, &definition).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "running|2".into())
    );
    assert!(matches!(
        run_batches(&store, &definition, &claim).await.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    // Every row is repaired, but validation has not completed the row.
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "validating|0".into())
    );
    complete(&store, &definition, &claim).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0".into())
    );

    // A relay that still stored NULL after the backfill captured its bound
    // leaves a row `completed` does not cover. The row count catches it.
    seed_reactions(&pool, active, "late", "a", None, 1).await;
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "completed|1".into())
    );
    sqlx::query("DELETE FROM reactions WHERE channel_id IS NULL")
        .execute(&pool)
        .await
        .expect("remove the late row");
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0".into())
    );
}

/// A row above the bound the backfill captured at start is outside its source
/// set: validation counts NULL rows only through the bound, so the run still
/// completes, and the readiness check, which counts every row, fails until
/// the row is repaired. This is why the contract change gates on the script
/// and not on `completed` alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_null_row_above_the_bound_completes_and_fails_readiness() {
    const READY: &str = "check-reaction-channel-ready.sql";
    let (pool, scratch, store) = scratch("reaction_above_bound").await;
    let definition = ReactionChannel::new().expect("definition");
    let active = community(&pool, Uuid::new_v4()).await;
    seed_reactions(&pool, active, "target", "a", None, 2).await;
    let claim = started(&store, &definition).await;

    // A relay that still stores NULL writes a reaction after the bound was
    // captured, to an event whose id sorts after every captured one.
    seed_reactions(&pool, active, "zlate", "a", None, 1).await;

    assert!(matches!(
        run_batches(&store, &definition, &claim).await.last(),
        Some(BatchOutcome::ReachedBound { .. })
    ));
    complete(&store, &definition, &claim).await;
    assert_eq!(null_rows(&pool).await, 1);
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (false, "completed|1".into())
    );

    sqlx::query("UPDATE reactions SET channel_id = $1 WHERE channel_id IS NULL")
        .bind(HOME_CHANNEL_ID)
        .execute(&pool)
        .await
        .expect("repair the late row");
    assert_eq!(
        run_script(scratch.url(), READY).await,
        (true, "completed|0".into())
    );
}
