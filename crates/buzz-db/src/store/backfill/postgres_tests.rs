//! PostgreSQL conformance tests for the backfill store, through the
//! production transactions (`docs/data-backfills.md`, Conformance tests 1–8).
//!
//! Each test runs in its own isolated database. A test definition repairs a
//! scratch table, `backfill_items`, by setting `fixed` on every row through a
//! captured maximum id.

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::oneshot;

use buzz_core::CommunityId;

use super::*;
use crate::DbConfig;

struct Gate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[derive(Default)]
struct Faults {
    /// Fail every batch after mutating, with this error.
    fail: Option<StepError>,
    /// Report one more item than the limit.
    overcount: bool,
    /// Sleep this long inside the batch after mutating.
    stall: Option<Duration>,
    /// Hold the next batch after mutating until released.
    gate: Option<Gate>,
    /// Fail bound capture with this error.
    capture_fail: Option<StepError>,
    /// Fail validation with this error.
    validate_fail: Option<StepError>,
    /// Sleep this long inside validation.
    validate_stall: Option<Duration>,
    /// Hold the next validation until released.
    validate_gate: Option<Gate>,
}

struct Items {
    id: BackfillId,
    limit: NonZeroU32,
    faults: Arc<Mutex<Faults>>,
}

impl Items {
    fn new(id: &str, limit: u32) -> Self {
        Self {
            id: BackfillId::new(id).expect("valid id"),
            limit: NonZeroU32::new(limit).expect("positive limit"),
            faults: Arc::default(),
        }
    }

    fn faults(&self) -> std::sync::MutexGuard<'_, Faults> {
        self.faults.lock().expect("faults lock")
    }

    /// Hold the next batch after it mutates. Returns (entered, release).
    fn hold_next_batch(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (gate, entered, release) = gate();
        self.faults().gate = Some(gate);
        (entered, release)
    }

    /// Hold the next validation. Returns (entered, release).
    fn hold_next_validation(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (gate, entered, release) = gate();
        self.faults().validate_gate = Some(gate);
        (entered, release)
    }
}

fn gate() -> (Gate, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    (
        Gate {
            entered: entered_tx,
            release: release_rx,
        },
        entered_rx,
        release_tx,
    )
}

impl Backfill for Items {
    type Position = i64;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "mark backfill_items fixed"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        self.limit
    }

    fn capture_bound<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<i64>>> {
        Box::pin(async move {
            if let Some(error) = self.faults().capture_fail.clone() {
                return Err(error);
            }
            Ok(sqlx::query_scalar("SELECT max(id) FROM backfill_items")
                .fetch_one(tx.conn())
                .await?)
        })
    }

    fn run_batch<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        batch: Batch<'a, i64>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<i64>>> {
        Box::pin(async move {
            let ids: Vec<i64> = sqlx::query_scalar(
                "WITH picked AS (SELECT id FROM backfill_items \
                     WHERE id > $1 AND id <= $2 ORDER BY id LIMIT $3) \
                 UPDATE backfill_items i SET fixed = true FROM picked \
                 WHERE i.id = picked.id RETURNING i.id",
            )
            .bind(batch.after.copied().unwrap_or(i64::MIN))
            .bind(*batch.through)
            .bind(i64::from(batch.limit.get()))
            .fetch_all(tx.conn())
            .await?;
            let (fail, overcount, stall, gate) = {
                let mut faults = self.faults();
                (
                    faults.fail.clone(),
                    faults.overcount,
                    faults.stall,
                    faults.gate.take(),
                )
            };
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.release.await;
            }
            if let Some(stall) = stall {
                tokio::time::sleep(stall).await;
            }
            if let Some(error) = fail {
                return Err(error);
            }
            let items = u32::try_from(ids.len()).expect("bounded batch") + u32::from(overcount);
            Ok(BatchProgress {
                last: ids.into_iter().max(),
                items,
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a i64>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let (fail, stall, gate) = {
                let mut faults = self.faults();
                (
                    faults.validate_fail.clone(),
                    faults.validate_stall,
                    faults.validate_gate.take(),
                )
            };
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.release.await;
            }
            if let Some(stall) = stall {
                tokio::time::sleep(stall).await;
            }
            if let Some(error) = fail {
                return Err(error);
            }
            let Some(bound) = bound else {
                return Ok(Validation::Holds);
            };
            let unfixed: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM backfill_items WHERE id <= $1 AND NOT fixed",
            )
            .bind(*bound)
            .fetch_one(tx.conn())
            .await?;
            Ok(if unfixed == 0 {
                Validation::Holds
            } else {
                Validation::Violated(format!("{unfixed} rows unfixed"))
            })
        })
    }
}

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        lease: Duration::from_secs(30),
        batch_timeout: Duration::from_secs(5),
        lock_timeout: Duration::from_secs(2),
        validation_timeout: Duration::from_secs(5),
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    }
}

async fn setup(rows: i64) -> (BackfillStore, PgPool) {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    let db = Db::new(&DbConfig {
        database_url,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database");
    let pool = db.pool.clone();
    sqlx::query(
        "CREATE TABLE backfill_items (id BIGINT PRIMARY KEY, fixed BOOLEAN NOT NULL DEFAULT false)",
    )
    .execute(&pool)
    .await
    .expect("create source table");
    insert(&pool, 1, rows).await;
    (db.backfill_store(), pool)
}

async fn insert(pool: &PgPool, from: i64, through: i64) {
    sqlx::query("INSERT INTO backfill_items (id) SELECT generate_series($1::bigint, $2::bigint)")
        .bind(from)
        .bind(through)
        .execute(pool)
        .await
        .expect("insert source rows");
}

async fn fixed(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM backfill_items WHERE fixed")
        .fetch_one(pool)
        .await
        .expect("count fixed rows")
}

async fn row(store: &BackfillStore, definition: &Items) -> BackfillRecord {
    store
        .get(Backfill::id(definition))
        .await
        .expect("read row")
        .expect("row exists")
}

/// Register and start `definition`, then claim it as `owner`.
async fn started(store: &BackfillStore, definition: &Items, owner: &str) -> Claim {
    store
        .register(Backfill::id(definition), "test")
        .await
        .expect("register");
    let started = store.start(definition, &limits()).await.expect("start");
    assert!(matches!(started, Control::Applied(_)), "{started:?}");
    store
        .claim(&[Backfill::id(definition).clone()], owner, limits().lease)
        .await
        .expect("claim")
        .expect("claimable")
}

async fn expire_claim(pool: &PgPool, id: &BackfillId) {
    sqlx::query(
        "UPDATE backfills SET claim_until = clock_timestamp() - interval '1 second' WHERE id = $1",
    )
    .bind(id.as_str())
    .execute(pool)
    .await
    .expect("expire claim");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn registration_is_idempotent_and_unknown_ids_are_never_claimed() {
    let (store, _pool) = setup(3).await;
    let a = Items::new("test.items", 10);
    let id = Backfill::id(&a).clone();
    let first = store.register(&id, "first").await.expect("register");
    store.start(&a, &limits()).await.expect("start");
    // A later, out-of-order registration only refreshes the description.
    let again = store.register(&id, "second").await.expect("re-register");
    assert_eq!(store.list().await.expect("list").len(), 1);
    assert_eq!(again.description, "second");
    assert_eq!(again.state, BackfillState::Running);
    assert_eq!(again.upper_bound, Some(serde_json::json!(3)));
    assert_eq!(again.registered_at, first.registered_at);

    let other = BackfillId::new("test.other").expect("valid id");
    assert!(
        store
            .claim(&[other], "w1", limits().lease)
            .await
            .expect("claim")
            .is_none(),
        "a process that does not know the id cannot claim it"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_have_one_winner_and_takeover_keeps_the_checkpoint() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    store.start(&definition, &limits()).await.expect("start");

    let ids = [id.clone()];
    let (a, b) = tokio::join!(
        store.claim(&ids, "w1", limits().lease),
        store.claim(&ids, "w2", limits().lease)
    );
    let winners: Vec<Claim> = [a.expect("claim a"), b.expect("claim b")]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(winners.len(), 1, "exactly one claim wins");
    let first = winners[0].clone();
    assert!(matches!(
        store
            .run_batch(&definition, &first, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Advanced { items: 10 }
    ));

    expire_claim(&pool, &id).await;
    let second = store
        .claim(&ids, "w3", limits().lease)
        .await
        .expect("takeover")
        .expect("expired claim is claimable");
    assert!(second.generation > first.generation);
    let after = row(&store, &definition).await;
    assert_eq!(
        after.checkpoint,
        Some(serde_json::json!(10)),
        "takeover keeps progress"
    );

    assert_eq!(
        store
            .run_batch(&definition, &first, &limits())
            .await
            .expect("stale batch"),
        BatchOutcome::Stale,
        "the old owner's batch is rejected"
    );
    assert_eq!(fixed(&pool).await, 10, "the stale batch rolled back");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn batches_stay_within_the_bound_and_rows_past_it_are_left_alone() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;

    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Advanced { items: 10 }
    );
    assert_eq!(fixed(&pool).await, 10, "one batch covers at most its limit");

    // Rows written after start are outside the captured bound.
    insert(&pool, 26, 40).await;
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Advanced { items: 10 }
    );
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::ReachedBound { items: 5 }
    );
    let done = row(&store, &definition).await;
    assert_eq!(
        done.state,
        BackfillState::Validating,
        "reaching the bound does not complete"
    );
    assert_eq!(done.upper_bound, Some(serde_json::json!(25)));
    assert_eq!(done.checkpoint, Some(serde_json::json!(25)));
    assert_eq!((done.batches, done.items), (3, 25));
    assert_eq!(fixed(&pool).await, 25, "rows past the bound are untouched");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_batch_over_its_item_bound_commits_nothing() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    definition.faults().overcount = true;

    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Failed(Disposition::Blocked)
    );
    assert_eq!(fixed(&pool).await, 0);
    let blocked = row(&store, &definition).await;
    assert_eq!(blocked.state, BackfillState::Blocked);
    assert_eq!(blocked.checkpoint, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_or_timed_out_batch_rolls_back_mutation_and_checkpoint() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;

    definition.faults().fail = Some(StepError::retryable("injected"));
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    assert_eq!(
        fixed(&pool).await,
        0,
        "the mutation rolled back with the error"
    );
    let failed = row(&store, &definition).await;
    assert_eq!(failed.checkpoint, None);
    assert_eq!(failed.attempts, 1);
    assert_eq!(failed.last_error.as_deref(), Some("injected"));
    assert_eq!(
        failed.claim_owner, None,
        "a recorded failure drops the claim"
    );

    definition.faults().fail = None;
    definition.faults().stall = Some(Duration::from_secs(10));
    let claim = store
        .claim(&[Backfill::id(&definition).clone()], "w1", limits().lease)
        .await
        .expect("claim")
        .expect("retry is due");
    let short = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        ..limits()
    };
    assert_eq!(
        store
            .run_batch(&definition, &claim, &short)
            .await
            .expect("batch"),
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    assert_eq!(fixed(&pool).await, 0, "the timed-out batch rolled back");
    assert_eq!(row(&store, &definition).await.checkpoint, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn restart_resumes_after_the_committed_checkpoint_without_recapturing_the_bound() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    // The worker dies holding its claim; rows arrive after start.
    insert(&pool, 26, 30).await;
    expire_claim(&pool, Backfill::id(&definition)).await;

    let restarted = Items::new("test.items", 10);
    store
        .register(Backfill::id(&restarted), "test")
        .await
        .expect("re-register after restart");
    assert!(matches!(
        store
            .start(&restarted, &limits())
            .await
            .expect("start again"),
        Control::Unchanged(_)
    ));
    let claim = store
        .claim(&[Backfill::id(&restarted).clone()], "w2", limits().lease)
        .await
        .expect("claim")
        .expect("claimable");
    while let BatchOutcome::Advanced { .. } = store
        .run_batch(&restarted, &claim, &limits())
        .await
        .expect("batch")
    {}
    let done = row(&store, &restarted).await;
    assert_eq!(
        done.upper_bound,
        Some(serde_json::json!(25)),
        "bound is not recaptured"
    );
    assert_eq!(done.items, 25, "no row was repeated or skipped");
    assert_eq!(fixed(&pool).await, 25);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn pause_and_takeover_reject_an_in_flight_batch_at_commit() {
    let (store, pool) = setup(25).await;
    let definition = Arc::new(Items::new("test.items", 10));
    let id = Backfill::id(definition.as_ref()).clone();
    store.register(&id, "test").await.expect("register");
    store
        .start(definition.as_ref(), &limits())
        .await
        .expect("start");

    for interrupt in ["pause", "takeover"] {
        store
            .resume(&id)
            .await
            .expect("resume after the previous pause");
        let claim = store
            .claim(std::slice::from_ref(&id), "w1", limits().lease)
            .await
            .expect("claim")
            .expect("claimable");
        let (entered, release) = definition.hold_next_batch();
        let worker = {
            let (store, definition, claim) = (store.clone(), definition.clone(), claim.clone());
            tokio::spawn(async move {
                store
                    .run_batch(definition.as_ref(), &claim, &limits())
                    .await
            })
        };
        entered.await.expect("batch mutated and is waiting");
        if interrupt == "pause" {
            assert!(matches!(
                store.pause(&id).await.expect("pause"),
                Control::Applied(_)
            ));
        } else {
            expire_claim(&pool, &id).await;
            let takeover = store
                .claim(std::slice::from_ref(&id), "w2", limits().lease)
                .await
                .expect("claim")
                .expect("takeover");
            store.release(&takeover).await.expect("release takeover");
        }
        release.send(()).expect("release batch");
        assert_eq!(
            worker.await.expect("join").expect("batch"),
            BatchOutcome::Stale,
            "{interrupt}: the in-flight batch fails its fence"
        );
        assert_eq!(
            fixed(&pool).await,
            0,
            "{interrupt}: its mutation rolled back"
        );
        assert_eq!(row(&store, definition.as_ref()).await.checkpoint, None);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_successful_validation_completes_and_completion_is_final() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::ReachedBound { items: 5 }
    );
    // Break the postcondition behind the backfill's back.
    sqlx::query("UPDATE backfill_items SET fixed = false WHERE id = 3")
        .execute(&pool)
        .await
        .expect("break a row");
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );
    let failed = row(&store, &definition).await;
    assert_eq!(failed.state, BackfillState::Failed);
    assert_eq!(failed.validation_outcome, Some(ValidationResult::Failure));
    assert_eq!(failed.validation_detail.as_deref(), Some("1 rows unfixed"));

    // Retry at the same bound returns to validation, which fails again.
    assert!(
        matches!(store.retry(&id).await.expect("retry"), Control::Applied(r) if r.state == BackfillState::Validating)
    );
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable");
    assert_eq!(claim.state, BackfillState::Validating);
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Failed)
    );

    sqlx::query("UPDATE backfill_items SET fixed = true")
        .execute(&pool)
        .await
        .expect("repair");
    store.retry(&id).await.expect("retry");
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable");
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    let done = row(&store, &definition).await;
    assert_eq!(done.state, BackfillState::Completed);
    assert!(done.completed_at.is_some());

    for control in [
        store.pause(&id).await,
        store.resume(&id).await,
        store.retry(&id).await,
    ] {
        assert!(
            matches!(control.expect("control"), Control::Conflict(r) if r.state == BackfillState::Completed)
        );
    }
    assert!(store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
        .is_none());
    assert!(store
        .incomplete(&[id])
        .await
        .expect("incomplete")
        .is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_paused_validation_cannot_complete() {
    let (store, _pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    store.pause(&id).await.expect("pause");
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Stale
    );
    assert_eq!(row(&store, &definition).await.state, BackfillState::Paused);
    // Resume lands in validation: no admitted work remains.
    assert!(
        matches!(store.resume(&id).await.expect("resume"), Control::Applied(r) if r.state == BackfillState::Validating)
    );
    assert!(matches!(
        store.resume(&id).await.expect("resume"),
        Control::Unchanged(_)
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn persistent_errors_fail_after_bounded_attempts_and_retry_keeps_progress() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    store.release(&claim).await.expect("release");

    definition.faults().fail = Some(StepError::retryable("injected"));
    let mut dispositions = Vec::new();
    while let Some(claim) = store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
    {
        match store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch")
        {
            BatchOutcome::Failed(disposition) => dispositions.push(disposition),
            other => panic!("unexpected {other:?}"),
        }
        assert!(dispositions.len() <= 3, "retries are bounded");
    }
    assert_eq!(
        dispositions,
        [
            Disposition::RetryScheduled,
            Disposition::RetryScheduled,
            Disposition::Failed
        ]
    );
    let failed = row(&store, &definition).await;
    assert_eq!(failed.state, BackfillState::Failed);

    definition.faults().fail = None;
    let retried = match store.retry(&id).await.expect("retry") {
        Control::Applied(record) => record,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(retried.state, BackfillState::Running);
    assert_eq!(retried.attempts, 0);
    assert_eq!(retried.upper_bound, failed.upper_bound);
    assert_eq!(retried.checkpoint, Some(serde_json::json!(10)));
    assert_eq!(fixed(&pool).await, 10);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn retry_backoff_delays_the_next_claim() {
    let (store, _pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    definition.faults().fail = Some(StepError::retryable("injected"));
    let backoff = ExecutionLimits {
        retry: RetryPolicy {
            max_attempts: 3,
            initial_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(60),
        },
        ..limits()
    };
    store
        .run_batch(&definition, &claim, &backoff)
        .await
        .expect("batch");
    assert!(row(&store, &definition).await.retry_at.is_some());
    assert!(
        store
            .claim(&[id], "w1", limits().lease)
            .await
            .expect("claim")
            .is_none(),
        "no claim before the backoff ends"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_empty_source_set_goes_straight_to_validation() {
    let (store, _pool) = setup(0).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    assert_eq!(claim.state, BackfillState::Validating);
    assert_eq!(row(&store, &definition).await.upper_bound, None);
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn controls_converge_and_report_conflicts() {
    let (store, _pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    assert!(
        matches!(store.pause(&id).await.expect("pause"), Control::Conflict(r) if r.state == BackfillState::Pending)
    );
    assert!(matches!(
        store.retry(&id).await.expect("retry"),
        Control::Conflict(_)
    ));
    store.start(&definition, &limits()).await.expect("start");
    let generation = row(&store, &definition).await.generation;
    assert!(matches!(
        store.pause(&id).await.expect("pause"),
        Control::Applied(_)
    ));
    assert!(matches!(
        store.pause(&id).await.expect("pause again"),
        Control::Unchanged(_)
    ));
    assert_eq!(
        row(&store, &definition).await.generation,
        generation + 1,
        "a repeated pause does not advance the generation again"
    );
    let missing = BackfillId::new("test.missing").expect("valid id");
    assert_eq!(
        store.pause(&missing).await.expect("pause"),
        Control::Missing
    );
    assert_eq!(
        store
            .incomplete(&[id, missing.clone()])
            .await
            .expect("incomplete")
            .len(),
        2,
        "unregistered required ids count as incomplete"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_crossed_definition_is_refused_without_touching_the_row() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let other = Items::new("test.other", 10);
    let claim = started(&store, &definition, "w1").await;
    let before = row(&store, &definition).await;
    assert!(matches!(
        store.run_batch(&other, &claim, &limits()).await,
        Err(DbError::InvalidData(_))
    ));
    assert!(matches!(
        store.validate_and_complete(&other, &claim, &limits()).await,
        Err(DbError::InvalidData(_))
    ));
    let after = row(&store, &definition).await;
    assert_eq!(
        (
            after.state,
            after.checkpoint,
            after.attempts,
            after.generation
        ),
        (
            before.state,
            before.checkpoint,
            before.attempts,
            before.generation
        )
    );
    assert_eq!(fixed(&pool).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_commit_past_the_batch_time_bound_still_counts() {
    let (store, pool) = setup(25).await;
    let limits = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    let store = store.with_commit_delay(Duration::from_millis(600));
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits)
            .await
            .expect("batch"),
        BatchOutcome::Advanced { items: 10 }
    );
    let after = row(&store, &definition).await;
    assert_eq!(after.attempts, 0, "a slow COMMIT is not a failure");
    assert_eq!(after.last_error, None);
    assert_eq!(after.checkpoint, Some(serde_json::json!(10)));
    assert_eq!(fixed(&pool).await, 10);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn community_admission_admits_active_retries_fenced_and_skips_gone() {
    let (_store, pool) = setup(0).await;
    let community = |state: &'static str, deleted: bool| {
        let pool = pool.clone();
        async move {
            let id = uuid::Uuid::new_v4();
            sqlx::query(
                "INSERT INTO communities (id, host, deletion_state, deleted_at) \
                 VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END)",
            )
            .bind(id)
            .bind(format!("backfill-{id}.example"))
            .bind(state)
            .bind(deleted)
            .execute(&pool)
            .await
            .expect("seed community");
            CommunityId::from_uuid(id)
        }
    };
    let active = community("active", false).await;
    let fenced = community("fenced", false).await;
    let deleted = community("tombstone", true).await;
    let missing = CommunityId::from_uuid(uuid::Uuid::new_v4());

    let mut tx = BackfillTx {
        tx: pool.begin().await.expect("begin"),
    };
    assert!(tx.admit_community(active).await.expect("active"));
    let error = tx.admit_community(fenced).await.expect_err("fenced");
    assert_eq!(error.kind, StepErrorKind::Retryable, "{error:?}");
    assert!(!tx.admit_community(deleted).await.expect("deleted"));
    assert!(!tx.admit_community(missing).await.expect("missing"));
    drop(tx);

    let mut tx = BackfillTx {
        tx: pool.begin().await.expect("begin"),
    };
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *tx.tx)
        .await
        .expect("isolation");
    let error = tx
        .admit_community(active)
        .await
        .expect_err("wrong isolation");
    assert_eq!(error.kind, StepErrorKind::Blocked, "{error:?}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_start_stays_pending_with_its_diagnostic() {
    let (store, _pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    definition.faults().capture_fail = Some(StepError::retryable("capture\0failed"));
    assert!(store.start(&definition, &limits()).await.is_err());
    let pending = row(&store, &definition).await;
    assert_eq!(pending.state, BackfillState::Pending);
    assert_eq!(pending.upper_bound, None);
    assert_eq!(
        pending.last_error.as_deref(),
        Some("capture\u{FFFD}failed"),
        "the diagnostic is kept, with NUL replaced so Postgres accepts it"
    );

    definition.faults().capture_fail = None;
    let started = store.start(&definition, &limits()).await.expect("start");
    assert!(
        matches!(&started, Control::Applied(r) if r.state == BackfillState::Running && r.last_error.is_none()),
        "{started:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn exhausted_work_stays_in_validation_across_pause_and_retry() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    // Every source row through the bound disappears before the first batch.
    sqlx::query("DELETE FROM backfill_items")
        .execute(&pool)
        .await
        .expect("delete source rows");
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::ReachedBound { items: 0 }
    );
    let exhausted = row(&store, &definition).await;
    assert_eq!(exhausted.state, BackfillState::Validating);
    assert_eq!(exhausted.checkpoint, exhausted.upper_bound);

    store.pause(&id).await.expect("pause");
    assert!(
        matches!(store.resume(&id).await.expect("resume"), Control::Applied(r) if r.state == BackfillState::Validating)
    );

    definition.faults().validate_fail = Some(StepError::blocked("injected"));
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable");
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Failed(Disposition::Blocked)
    );
    assert!(
        matches!(store.retry(&id).await.expect("retry"), Control::Applied(r) if r.state == BackfillState::Validating)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn validation_on_a_one_connection_pool_outlives_the_lease() {
    let (_store, _pool) = setup(5).await;
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL").expect("database url");
    let db = Db::new(&DbConfig {
        database_url,
        max_connections: 1,
        min_connections: 0,
        acquire_timeout_secs: 1,
        ..DbConfig::default()
    })
    .await
    .expect("connect");
    let store = db.backfill_store();
    let limits = ExecutionLimits {
        lease: Duration::from_millis(900),
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    store.start(&definition, &limits).await.expect("start");
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits.lease)
        .await
        .expect("claim")
        .expect("claimable");
    store
        .run_batch(&definition, &claim, &limits)
        .await
        .expect("batch");
    // Validation holds the only connection for longer than the lease.
    definition.faults().validate_stall = Some(Duration::from_millis(1500));
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits)
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_pause_during_validation_wins() {
    let (store, _pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    let (entered, release) = definition.hold_next_validation();
    let limits = limits();
    let validation = store.validate_and_complete(&definition, &claim, &limits);
    let interrupt = async {
        entered.await.expect("validation is waiting");
        assert!(matches!(
            store.pause(&id).await.expect("pause"),
            Control::Applied(_)
        ));
        release.send(()).expect("release validation");
    };
    let (outcome, ()) = tokio::join!(validation, interrupt);
    assert_eq!(outcome.expect("validate"), ValidationOutcome::Stale);
    let paused = row(&store, &definition).await;
    assert_eq!(paused.state, BackfillState::Paused);
    assert_eq!(paused.validation_outcome, None);
}
