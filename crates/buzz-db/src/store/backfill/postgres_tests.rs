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

use super::operator::{NOT_STARTED, VALIDATION_BUSY, VALIDATION_STARTED};
use super::*;
use crate::DbConfig;

/// A fresh operator request.
fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: uuid::Uuid::new_v4(),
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
    /// Await this long in bound capture without running SQL.
    capture_stall: Option<Duration>,
    /// Run `pg_sleep` for this long in bound capture.
    capture_sql_stall: Option<Duration>,
    /// Hold the next bound capture until released.
    capture_gate: Option<Gate>,
    /// Admit this community before each batch, and skip every row when it
    /// is gone.
    admit: Option<CommunityId>,
    /// Fail validation with this error.
    validate_fail: Option<StepError>,
    /// Sleep this long inside validation.
    validate_stall: Option<Duration>,
    /// Hold the next validation until released.
    validate_gate: Option<Gate>,
    /// Try to write the source table inside validation.
    validate_write: bool,
    /// If set, opt in to paged validation and return this successful slice.
    validation_page: Option<serde_json::Value>,
    /// Whether this test definition opts in to the checkpoint schema.
    paged_validation: bool,
    /// Validation callbacks entered so far.
    validations: u32,
    /// Signalled when the next validation callback returns.
    validated: Option<oneshot::Sender<()>>,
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

    /// Hold the next bound capture. Returns (entered, release).
    fn hold_next_capture(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (gate, entered, release) = gate();
        self.faults().capture_gate = Some(gate);
        (entered, release)
    }

    /// Hold the next validation. Returns (entered, release).
    fn hold_next_validation(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (gate, entered, release) = gate();
        self.faults().validate_gate = Some(gate);
        (entered, release)
    }

    /// Signalled when the next validation callback returns.
    fn when_validated(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        self.faults().validated = Some(sender);
        receiver
    }

    fn validations(&self) -> u32 {
        self.faults().validations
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
            let (fail, stall, sql_stall, gate) = {
                let mut faults = self.faults();
                (
                    faults.capture_fail.clone(),
                    faults.capture_stall,
                    faults.capture_sql_stall,
                    faults.capture_gate.take(),
                )
            };
            if let Some(gate) = gate {
                let _ = gate.entered.send(());
                let _ = gate.release.await;
            }
            if let Some(stall) = stall {
                tokio::time::sleep(stall).await;
            }
            if let Some(stall) = sql_stall {
                sqlx::query("SELECT pg_sleep($1)")
                    .bind(stall.as_secs_f64())
                    .execute(tx.conn())
                    .await?;
            }
            if let Some(error) = fail {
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
            let admit = self.faults().admit;
            if let Some(community) = admit {
                if !tx.admit_community(community).await? {
                    return Ok(BatchProgress {
                        last: Some(*batch.through),
                        items: 0,
                    });
                }
            }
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

    fn uses_validation_checkpoint(&self) -> bool {
        self.faults().paged_validation
    }

    fn validate_page<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a i64>,
        _cursor: Option<&'a serde_json::Value>,
    ) -> BoxFuture<'a, StepResult<ValidationPage>> {
        Box::pin(async move {
            let verdict = self.validate(tx, bound).await?;
            Ok(match self.faults().validation_page.clone() {
                Some(next) if matches!(verdict, Validation::Holds) => ValidationPage::Advance(next),
                _ => ValidationPage::Finish(verdict),
            })
        })
    }

    fn validate<'a>(
        &'a self,
        tx: &'a mut BackfillTx,
        bound: Option<&'a i64>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            let verdict = self.validate_inner(tx, bound).await;
            if let Some(validated) = self.faults().validated.take() {
                let _ = validated.send(());
            }
            verdict
        })
    }
}

impl Items {
    async fn validate_inner(
        &self,
        tx: &mut BackfillTx,
        bound: Option<&i64>,
    ) -> StepResult<Validation> {
        {
            let (fail, stall, gate, write) = {
                let mut faults = self.faults();
                faults.validations += 1;
                (
                    faults.validate_fail.clone(),
                    faults.validate_stall,
                    faults.validate_gate.take(),
                    faults.validate_write,
                )
            };
            if write {
                sqlx::query("UPDATE backfill_items SET fixed = false")
                    .execute(tx.conn())
                    .await?;
            }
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
        }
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
    let started = store
        .start(definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    assert!(matches!(started, Control::Applied(_)), "{started:?}");
    store
        .claim(&[Backfill::id(definition).clone()], owner, limits().lease)
        .await
        .expect("claim")
        .expect("claimable")
}

async fn community(pool: &PgPool, state: &str, deleted: bool) -> CommunityId {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO communities (id, host, deletion_state, deleted_at) \
         VALUES ($1, $2, $3, CASE WHEN $4 THEN now() END)",
    )
    .bind(id)
    .bind(format!("backfill-{id}.example"))
    .bind(state)
    .bind(deleted)
    .execute(pool)
    .await
    .expect("seed community");
    CommunityId::from_uuid(id)
}

async fn set_community(pool: &PgPool, community: CommunityId, state: &str, deleted: bool) {
    sqlx::query(
        "UPDATE communities SET deletion_state = $2, \
             deleted_at = CASE WHEN $3 THEN now() END WHERE id = $1",
    )
    .bind(community.as_uuid())
    .bind(state)
    .bind(deleted)
    .execute(pool)
    .await
    .expect("update community");
}

/// Hold the row lock on `id` without changing the row, until the returned
/// transaction ends.
async fn hold_row_lock(
    pool: &PgPool,
    id: &BackfillId,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM backfills WHERE id = $1 FOR UPDATE")
        .bind(id.as_str())
        .execute(&mut *tx)
        .await
        .expect("lock row");
    tx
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
    store
        .start(&a, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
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
async fn one_claim_over_several_claimable_rows_takes_exactly_one() {
    let (store, _pool) = setup(25).await;
    let a = Items::new("test.a", 10);
    let b = Items::new("test.b", 10);
    for definition in [&a, &b] {
        let id = Backfill::id(definition).clone();
        store.register(&id, "test").await.expect("register");
        store
            .start(definition, &limits(), &op())
            .await
            .map(fresh)
            .expect("start");
    }
    let ids = [Backfill::id(&a).clone(), Backfill::id(&b).clone()];

    let first = store
        .claim(&ids, "w1", limits().lease)
        .await
        .expect("claim")
        .expect("a row is claimable");
    let claimed: Vec<BackfillRecord> = store
        .list()
        .await
        .expect("list")
        .into_iter()
        .filter(|record| record.claim_owner.is_some())
        .collect();
    assert_eq!(claimed.len(), 1, "one claim leases one row: {claimed:?}");
    assert_eq!(claimed[0].id, first.id);

    // The row the first claim did not return is still free for another worker.
    let second = store
        .claim(&ids, "w2", limits().lease)
        .await
        .expect("claim")
        .expect("the other row is still claimable");
    assert_ne!(second.id, first.id);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_claims_have_one_winner_and_takeover_keeps_the_checkpoint() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    store
        .start(&definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");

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
            .start(&restarted, &limits(), &op())
            .await
            .map(fresh)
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
        .start(definition.as_ref(), &limits(), &op())
        .await
        .map(fresh)
        .expect("start");

    for interrupt in ["pause", "takeover"] {
        store
            .resume(&id, &op())
            .await
            .map(fresh)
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
                store.pause(&id, &op()).await.map(fresh).expect("pause"),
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
        matches!(store.retry(&id, &op()).await.map(fresh).expect("retry"), Control::Applied(r) if r.state == BackfillState::Validating)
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
    store.retry(&id, &op()).await.map(fresh).expect("retry");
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
        store.pause(&id, &op()).await.map(fresh),
        store.resume(&id, &op()).await.map(fresh),
        store.retry(&id, &op()).await.map(fresh),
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
    store.pause(&id, &op()).await.map(fresh).expect("pause");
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
        matches!(store.resume(&id, &op()).await.map(fresh).expect("resume"), Control::Applied(r) if r.state == BackfillState::Validating)
    );
    assert!(matches!(
        store.resume(&id, &op()).await.map(fresh).expect("resume"),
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
    let retried = match store.retry(&id, &op()).await.map(fresh).expect("retry") {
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
        matches!(store.pause(&id, &op()).await.map(fresh).expect("pause"), Control::Conflict(r) if r.state == BackfillState::Pending)
    );
    // `retry` of a failed start lands in `pending`, so a repeat converges.
    assert!(matches!(
        store.retry(&id, &op()).await.map(fresh).expect("retry"),
        Control::Unchanged(r) if r.state == BackfillState::Pending
    ));
    store
        .start(&definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    let generation = row(&store, &definition).await.generation;
    assert!(matches!(
        store.pause(&id, &op()).await.map(fresh).expect("pause"),
        Control::Applied(_)
    ));
    assert!(matches!(
        store
            .pause(&id, &op())
            .await
            .map(fresh)
            .expect("pause again"),
        Control::Unchanged(_)
    ));
    assert_eq!(
        row(&store, &definition).await.generation,
        generation + 1,
        "a repeated pause does not advance the generation again"
    );
    let missing = BackfillId::new("test.missing").expect("valid id");
    assert_eq!(
        store
            .pause(&missing, &op())
            .await
            .map(fresh)
            .expect("pause"),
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
        batch_timeout: Duration::from_millis(400),
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    // Work and COMMIT each fit the bound; together they exceed it.
    definition.faults().stall = Some(Duration::from_millis(250));
    let store = store.with_commit_delay(Duration::from_millis(250));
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
    let active = community(&pool, "active", false).await;
    let fenced = community(&pool, "fenced", false).await;
    let deleted = community(&pool, "tombstone", true).await;
    let missing = CommunityId::from_uuid(uuid::Uuid::new_v4());

    let mut tx = BackfillTx {
        tx: pool.begin().await.expect("begin"),
    };
    assert!(tx.admit_community(active).await.expect("active"));
    let error = tx.admit_community(fenced).await.expect_err("fenced");
    assert_eq!(error.kind, StepErrorKind::Deferred, "{error:?}");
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
    assert!(matches!(
        store.start(&definition, &limits(), &op()).await.map(fresh),
        Ok(Control::StartFailed { .. })
    ));
    let pending = row(&store, &definition).await;
    assert_eq!(pending.state, BackfillState::Pending);
    assert_eq!(pending.upper_bound, None);
    assert_eq!(
        pending.last_error.as_deref(),
        Some("capture\u{FFFD}failed"),
        "the diagnostic is kept, with NUL replaced so Postgres accepts it"
    );
    assert_eq!(pending.attempts, 1);
    assert!(pending.retry_at.is_some());

    definition.faults().capture_fail = None;
    let started = store
        .start(&definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    assert!(
        matches!(&started, Control::Applied(r) if r.state == BackfillState::Running
            && r.last_error.is_none() && r.attempts == 0 && r.retry_at.is_none()),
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

    store.pause(&id, &op()).await.map(fresh).expect("pause");
    assert!(
        matches!(store.resume(&id, &op()).await.map(fresh).expect("resume"), Control::Applied(r) if r.state == BackfillState::Validating)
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
        matches!(store.retry(&id, &op()).await.map(fresh).expect("retry"), Control::Applied(r) if r.state == BackfillState::Validating)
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
    store
        .start(&definition, &limits, &op())
        .await
        .map(fresh)
        .expect("start");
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
async fn diagnostic_validation_settles_and_replays_on_a_one_connection_pool() {
    let (_store, pool) = setup(5).await;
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
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    store
        .start(&definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable");
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");

    // The reservation, the validation and its audit each use the one
    // connection in turn; none waits for a second.
    let request = op();
    assert!(matches!(
        store
            .check(&definition, &limits(), &request)
            .await
            .expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
    assert!(matches!(
        store
            .check(&definition, &limits(), &request)
            .await
            .expect("replay"),
        Audited::Replayed(Checked::Success(_))
    ));
    assert_eq!(definition.validations(), 1);
    let rows = audit(&pool, &request).await;
    let outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(outcomes, ["current_state", "success"]);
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
            store.pause(&id, &op()).await.map(fresh).expect("pause"),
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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_commit_without_an_acknowledgement_charges_nothing() {
    let (store, pool) = setup(25).await;
    let limits = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    let store = store.with_commit_delay(Duration::from_millis(600));
    let error = store
        .run_batch(&definition, &claim, &limits)
        .await
        .expect_err("the COMMIT deadline fires");
    assert!(matches!(error, DbError::Unavailable(_)), "{error:?}");
    let after = row(&store, &definition).await;
    assert_eq!(after.attempts, 0, "an unknown outcome is not a failure");
    assert_eq!(after.last_error, None);
    // Here the COMMIT was never sent, so the next batch rereads no progress.
    assert_eq!(after.checkpoint, None);
    assert_eq!(fixed(&pool).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_expired_claim_records_nothing_even_without_takeover() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    expire_claim(&pool, &id).await;
    let error = StepError::retryable("late");
    assert_eq!(
        store
            .record_failure(&claim, BackfillState::Running, &error, &limits())
            .await
            .expect("record"),
        Disposition::Stale
    );
    assert!(!store.renew(&claim, limits().lease).await.expect("renew"));
    assert_eq!(
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch"),
        BatchOutcome::Stale
    );
    let after = row(&store, &definition).await;
    assert_eq!((after.attempts, after.last_error), (0, None));
    assert_eq!(after.checkpoint, None);
    assert_eq!(fixed(&pool).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_claim_that_expires_while_its_write_waits_on_a_lock_is_rejected() {
    let (store, pool) = setup(25).await;
    let lease = Duration::from_millis(800);
    let definition = Arc::new(Items::new("test.items", 10));
    let id = Backfill::id(definition.as_ref()).clone();
    store.register(&id, "test").await.expect("register");
    store
        .start(definition.as_ref(), &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    for write in ["batch", "renew", "failure"] {
        let claim = store
            .claim(std::slice::from_ref(&id), "w1", lease)
            .await
            .expect("claim")
            .expect("claimable");
        // A lock-only holder: it never changes the row, so nothing forces a
        // waiting write to re-check its claim.
        let holder = hold_row_lock(&pool, &id).await;
        let waiter = {
            let (store, definition, claim) = (store.clone(), definition.clone(), claim.clone());
            tokio::spawn(async move {
                match write {
                    "batch" => format!(
                        "{:?}",
                        store
                            .run_batch(definition.as_ref(), &claim, &limits())
                            .await
                    ),
                    "renew" => format!("{:?}", store.renew(&claim, lease).await),
                    _ => format!(
                        "{:?}",
                        store
                            .record_failure(
                                &claim,
                                BackfillState::Running,
                                &StepError::retryable("late"),
                                &limits(),
                            )
                            .await
                    ),
                }
            })
        };
        tokio::time::sleep(lease + Duration::from_millis(400)).await;
        holder.commit().await.expect("release lock");
        let expected = match write {
            "batch" => format!("{:?}", Ok::<_, DbError>(BatchOutcome::Stale)),
            "renew" => format!("{:?}", Ok::<_, DbError>(false)),
            _ => format!("{:?}", Ok::<_, DbError>(Disposition::Stale)),
        };
        assert_eq!(waiter.await.expect("join"), expected, "{write}");
        let after = row(&store, definition.as_ref()).await;
        assert_eq!((after.attempts, after.checkpoint), (0, None), "{write}");
        assert_eq!(fixed(&pool).await, 0, "{write}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failure_after_a_batch_timeout_still_lands_inside_the_lease() {
    let (store, pool) = setup(25).await;
    // The tightest limits `validated` accepts: lease = 2 * batch_timeout.
    let limits = ExecutionLimits {
        lease: Duration::from_secs(2),
        batch_timeout: Duration::from_secs(1),
        lock_timeout: Duration::from_secs(1),
        ..limits()
    }
    .validated()
    .expect("valid limits");
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    store
        .start(&definition, &limits, &op())
        .await
        .map(fresh)
        .expect("start");
    let claim = store
        .claim(std::slice::from_ref(&id), "w1", limits.lease)
        .await
        .expect("claim")
        .expect("claimable");
    definition.faults().stall = Some(Duration::from_millis(1200));
    // The failure write contends for the row lock for half a second.
    let holder = hold_row_lock(&pool, &id).await;
    let release = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        holder.commit().await.expect("release lock");
    };
    let (outcome, ()) = tokio::join!(store.run_batch(&definition, &claim, &limits), release);
    assert_eq!(
        outcome.expect("batch"),
        BatchOutcome::Failed(Disposition::RetryScheduled)
    );
    let after = row(&store, &definition).await;
    assert_eq!(after.attempts, 1, "the timed-out batch is counted");
    assert_eq!(fixed(&pool).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fenced_community_defers_without_using_up_retries() {
    let (store, pool) = setup(25).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let fenced = community(&pool, "fenced", false).await;
    definition.faults().admit = Some(fenced);
    let claim = started(&store, &definition, "w1").await;
    store.release(&claim).await.expect("release");

    let batch = async || {
        let claim = store
            .claim(std::slice::from_ref(&id), "w1", limits().lease)
            .await
            .expect("claim")
            .expect("claimable");
        let outcome = store
            .run_batch(&definition, &claim, &limits())
            .await
            .expect("batch");
        store.release(&claim).await.expect("release");
        outcome
    };
    for _ in 0..=limits().retry.max_attempts {
        assert_eq!(
            batch().await,
            BatchOutcome::Failed(Disposition::RetryScheduled)
        );
    }
    let waiting = row(&store, &definition).await;
    assert_eq!(waiting.state, BackfillState::Running);
    assert_eq!(waiting.attempts, 0, "a deferral counts no attempt");
    assert!(waiting.last_error.is_some());
    assert_eq!(fixed(&pool).await, 0);

    // The deletion aborts: the rows are repaired.
    set_community(&pool, fenced, "active", false).await;
    assert_eq!(batch().await, BatchOutcome::Advanced { items: 10 });
    assert_eq!(fixed(&pool).await, 10);

    // A later deletion completes: the rest are skipped.
    set_community(&pool, fenced, "tombstone", true).await;
    assert_eq!(batch().await, BatchOutcome::ReachedBound { items: 0 });
    assert_eq!(fixed(&pool).await, 10);
    let skipped = row(&store, &definition).await;
    assert_eq!(skipped.checkpoint, skipped.upper_bound);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_capture_past_its_deadline_is_recorded_on_a_fresh_connection() {
    let (store, _pool) = setup(5).await;
    let limits = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        lock_timeout: Duration::from_millis(300),
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");

    // A Rust await past the client deadline, with no SQL in flight.
    definition.faults().capture_stall = Some(Duration::from_secs(3));
    assert!(matches!(
        store.start(&definition, &limits, &op()).await.map(fresh),
        Ok(Control::StartFailed { .. })
    ));
    let first = row(&store, &definition).await;
    assert_eq!((first.state, first.attempts), (BackfillState::Pending, 1));
    assert_eq!(
        first.last_error.as_deref(),
        Some("bound capture exceeded its time bound")
    );

    // A slow statement: the server cancels it inside the deadline and the
    // attempt is recorded in the same transaction.
    definition.faults().capture_stall = None;
    definition.faults().capture_sql_stall = Some(Duration::from_secs(3));
    assert!(matches!(
        store.start(&definition, &limits, &op()).await.map(fresh),
        Ok(Control::StartFailed { .. })
    ));
    let second = row(&store, &definition).await;
    assert_eq!((second.state, second.attempts), (BackfillState::Pending, 2));
    assert_eq!(second.upper_bound, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_timed_out_start_leaves_a_newer_generation_alone() {
    let (store, pool) = setup(5).await;
    let limits = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        lock_timeout: Duration::from_secs(2),
        retry: RetryPolicy {
            max_attempts: 1,
            ..limits().retry
        },
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    let before = row(&store, &definition).await;
    let (entered, _release) = definition.hold_next_capture();

    let request = op();
    let start = store.start(&definition, &limits, &request);
    let operator = async {
        entered.await.expect("the capture holds the row");
        // Queue behind the capture's row lock, so this transaction takes the
        // row after the timed-out capture rolls back and before the fallback.
        let mut tx = pool.begin().await.expect("begin");
        sqlx::query("SELECT 1 FROM backfills WHERE id = $1 FOR UPDATE")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await
            .expect("lock row");
        let seen: i32 = sqlx::query_scalar("SELECT attempts FROM backfills WHERE id = $1")
            .bind(id.as_str())
            .fetch_one(&mut *tx)
            .await
            .expect("attempts");
        assert_eq!(seen, 0, "the operator took the row before the fallback");
        // Another replica blocks the start; an operator then retries it,
        // which restores the attempt fields the fallback read.
        sqlx::query("UPDATE backfills SET state = 'blocked', last_error = 'replica' WHERE id = $1")
            .bind(id.as_str())
            .execute(&mut *tx)
            .await
            .expect("block");
        sqlx::query(
            "UPDATE backfills SET state = 'pending', attempts = 0, retry_at = NULL, \
                 last_error = NULL, generation = generation + 1 WHERE id = $1",
        )
        .bind(id.as_str())
        .execute(&mut *tx)
        .await
        .expect("retry");
        tx.commit().await.expect("commit");
    };
    let (started, ()) = tokio::join!(start, operator);
    // The fallback ran to its fenced write: a failed lock or UPDATE would
    // return an error instead.
    assert!(
        matches!(
            &started,
            Ok(Audited::Fresh(Control::StartFailed { diagnostic, .. }))
                if diagnostic == "bound capture exceeded its time bound"
        ),
        "{started:?}"
    );

    let after = row(&store, &definition).await;
    assert_eq!(after.generation, before.generation + 1);
    assert_eq!(
        (
            after.state,
            after.attempts,
            after.retry_at,
            after.last_error
        ),
        (BackfillState::Pending, 0, None, None),
        "the old timeout charges nothing to the retried generation"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_timed_out_start_that_loses_the_row_answers_as_the_row_is() {
    let (store, pool) = setup(5).await;
    let limits = ExecutionLimits {
        batch_timeout: Duration::from_millis(300),
        lock_timeout: Duration::from_secs(2),
        ..limits()
    };
    for (name, state, outcome) in [
        ("test.running", "running", "unchanged"),
        ("test.paused", "paused", "conflict"),
    ] {
        let definition = Items::new(name, 10);
        let id = Backfill::id(&definition).clone();
        store.register(&id, "test").await.expect("register");
        let (entered, _release) = definition.hold_next_capture();

        let request = op();
        let start = store.start(&definition, &limits, &request);
        let other = async {
            entered.await.expect("the capture holds the row");
            // Queue behind the capture's row lock, so this transaction
            // takes the row after the timed-out capture rolls back and
            // before its fallback write.
            let mut tx = pool.begin().await.expect("begin");
            sqlx::query("SELECT 1 FROM backfills WHERE id = $1 FOR UPDATE")
                .bind(id.as_str())
                .execute(&mut *tx)
                .await
                .expect("lock row");
            // Another start wins, and the row may move on from there.
            sqlx::query(
                "UPDATE backfills SET state = $2, started_at = clock_timestamp(), \
                     generation = generation + 1 WHERE id = $1",
            )
            .bind(id.as_str())
            .bind(state)
            .execute(&mut *tx)
            .await
            .expect("start elsewhere");
            tx.commit().await.expect("commit");
        };
        let (started, ()) = tokio::join!(start, other);
        let started = started.map(fresh).expect("start");
        let answered = match (&started, outcome) {
            (Control::Unchanged(current), "unchanged")
            | (Control::Conflict(current), "conflict") => current.state.as_str(),
            _ => panic!("{name}: {started:?}"),
        };
        assert_eq!(answered, state);

        let after = row(&store, &definition).await;
        assert_eq!(
            (after.attempts, after.last_error),
            (0, None),
            "{name}: the timeout charges nothing"
        );
        let rows = audit(&pool, &request).await;
        let audited: Vec<(&str, Option<&str>, Option<&str>)> = rows
            .iter()
            .map(|row| (row.1.as_str(), row.2.as_deref(), row.3.as_deref()))
            .collect();
        assert_eq!(
            audited,
            [(outcome, Some("pending"), Some(state))],
            "{name}: the audit outcome agrees with the resulting state"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn replicas_racing_on_a_due_start_make_one_attempt() {
    let (store, _pool) = setup(5).await;
    let limits = ExecutionLimits {
        retry: RetryPolicy {
            initial_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(60),
            ..limits().retry
        },
        ..limits()
    };
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    definition.faults().capture_fail = Some(StepError::retryable("not yet"));
    let (entered, release) = definition.hold_next_capture();

    let first = store.start_when_due(&definition, &limits);
    let second = async {
        entered.await.expect("first capture is running");
        let raced = store
            .start_when_due(&definition, &limits)
            .await
            .expect("second start");
        release.send(()).expect("release capture");
        raced
    };
    let (first, raced) = tokio::join!(first, second);
    assert!(
        matches!(&first, Ok(Control::StartFailed { .. })),
        "the first capture fails: {first:?}"
    );
    assert!(
        matches!(&raced, Control::Unchanged(r) if r.state == BackfillState::Pending),
        "{raced:?}"
    );
    let after = row(&store, &definition).await;
    assert_eq!(after.attempts, 1, "one capture, one attempt");
    assert!(
        matches!(
            store
                .start_when_due(&definition, &limits)
                .await
                .expect("start"),
            Control::Unchanged(_)
        ),
        "a start in its backoff is left alone"
    );
    assert!(store
        .due_starts(std::slice::from_ref(&id))
        .await
        .expect("due")
        .is_empty());
    assert_eq!(row(&store, &definition).await.attempts, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_starts_stop_and_retry_returns_them_to_pending() {
    let (store, _pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");

    definition.faults().capture_fail = Some(StepError::blocked("prerequisite missing"));
    assert!(matches!(
        store.start(&definition, &limits(), &op()).await.map(fresh),
        Ok(Control::StartFailed { .. })
    ));
    assert_eq!(row(&store, &definition).await.state, BackfillState::Blocked);
    assert!(store
        .due_starts(std::slice::from_ref(&id))
        .await
        .expect("due")
        .is_empty());
    assert!(
        matches!(store.retry(&id, &op()).await.map(fresh).expect("retry"), Control::Applied(r) if r.state == BackfillState::Pending),
        "a row that never started has no bound to resume from"
    );

    definition.faults().capture_fail = Some(StepError::retryable("not yet"));
    for _ in 0..limits().retry.max_attempts {
        assert!(matches!(
            store.start(&definition, &limits(), &op()).await.map(fresh),
            Ok(Control::StartFailed { .. })
        ));
    }
    let exhausted = row(&store, &definition).await;
    assert_eq!(exhausted.state, BackfillState::Failed);
    assert!(
        matches!(store.retry(&id, &op()).await.map(fresh).expect("retry"), Control::Applied(r) if r.state == BackfillState::Pending && r.attempts == 0)
    );

    definition.faults().capture_fail = None;
    let started = store
        .start(&definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    assert!(
        matches!(&started, Control::Applied(r) if r.state == BackfillState::Running && r.upper_bound == Some(serde_json::json!(5))),
        "the bound is captured at the first successful start: {started:?}"
    );
}

/// One audit row: (action, outcome, prior, resulting, generation, actor, detail).
type AuditRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<i64>,
    Vec<u8>,
    Option<String>,
);

/// Every audit row of `request`, oldest first.
async fn audit(pool: &PgPool, request: &OperatorRequest) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT action, outcome, prior_state, resulting_state, generation, actor_pubkey, detail \
         FROM backfill_audit WHERE request_id = $1 ORDER BY seq",
    )
    .bind(request.request_id)
    .fetch_all(pool)
    .await
    .expect("read audit")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_control_commits_with_one_audit_row_and_a_repeat_replays_it() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");

    let start = op();
    let first = store
        .start(&definition, &limits(), &start)
        .await
        .expect("start");
    let Audited::Fresh(Control::Applied(started)) = first else {
        panic!("expected a fresh start, got {first:?}");
    };
    assert_eq!(
        audit(&pool, &start).await,
        vec![(
            "start".to_owned(),
            "applied".to_owned(),
            Some("pending".to_owned()),
            Some("running".to_owned()),
            Some(started.generation),
            vec![7; 32],
            None,
        )]
    );

    // A lost response: the same request returns its outcome and changes
    // nothing, not even the bound.
    insert(&pool, 6, 9).await;
    let again = store
        .start(&definition, &limits(), &start)
        .await
        .expect("start again");
    assert!(
        matches!(&again, Audited::Replayed(Control::Applied(r)) if r.generation == started.generation && r.upper_bound == started.upper_bound),
        "{again:?}"
    );
    assert_eq!(audit(&pool, &start).await.len(), 1);

    // Reusing a settled request for another action, backfill or actor is
    // refused with the requested row, audited, and changes nothing.
    let reused = store.pause(&id, &start).await.expect("pause");
    assert!(
        matches!(&reused, Audited::RequestReused(Some(r)) if r.id == id && r.state == BackfillState::Running),
        "{reused:?}"
    );
    let other = BackfillId::new("test.other").expect("valid id");
    store.register(&other, "test").await.expect("register");
    let reused = store.retry(&other, &start).await.expect("retry");
    assert!(
        matches!(&reused, Audited::RequestReused(Some(r)) if r.id == other),
        "{reused:?}"
    );
    let stranger = OperatorRequest {
        actor: [8; 32],
        ..start
    };
    let reused = store
        .start(&definition, &limits(), &stranger)
        .await
        .expect("start as another actor");
    assert!(
        matches!(&reused, Audited::RequestReused(Some(_))),
        "{reused:?}"
    );
    assert_eq!(row(&store, &definition).await.state, BackfillState::Running);
    let rows = audit(&pool, &start).await;
    let outcomes: Vec<(&str, &str)> = rows.iter().map(|r| (r.0.as_str(), r.1.as_str())).collect();
    assert_eq!(
        outcomes,
        [
            ("start", "applied"),
            ("pause", "reused"),
            ("retry", "reused"),
            ("start", "reused")
        ]
    );
    assert_eq!(rows[3].5, vec![8; 32], "the refused actor is recorded");
    // The owner's repeat still replays.
    assert!(matches!(
        store
            .start(&definition, &limits(), &start)
            .await
            .expect("start again"),
        Audited::Replayed(Control::Applied(_))
    ));

    // Converged and conflicting requests are audited too.
    let pause = op();
    store.pause(&id, &pause).await.map(fresh).expect("pause");
    let repeat = op();
    assert!(matches!(
        store.pause(&id, &repeat).await.map(fresh).expect("pause"),
        Control::Unchanged(_)
    ));
    let conflict = op();
    assert!(matches!(
        store.retry(&id, &conflict).await.map(fresh).expect("retry"),
        Control::Conflict(_)
    ));
    // A paused backfill needs `resume`, not `start`.
    let start_paused = op();
    assert!(matches!(
        store
            .start(&definition, &limits(), &start_paused)
            .await
            .map(fresh)
            .expect("start"),
        Control::Conflict(r) if r.state == BackfillState::Paused
    ));
    let missing = op();
    let absent = BackfillId::new("test.missing").expect("valid id");
    assert_eq!(
        store
            .resume(&absent, &missing)
            .await
            .map(fresh)
            .expect("resume"),
        Control::Missing
    );
    for (request, outcome, prior, resulting) in [
        (&pause, "applied", Some("running"), Some("paused")),
        (&repeat, "unchanged", Some("paused"), Some("paused")),
        (&conflict, "conflict", Some("paused"), Some("paused")),
        (&start_paused, "conflict", Some("paused"), Some("paused")),
        (&missing, "missing", None, None),
    ] {
        let rows = audit(&pool, request).await;
        assert_eq!(rows.len(), 1, "{outcome}");
        assert_eq!(rows[0].1, outcome);
        assert_eq!(rows[0].2.as_deref(), prior, "{outcome}");
        assert_eq!(rows[0].3.as_deref(), resulting, "{outcome}");
    }
    assert_eq!(
        store.resume(&absent, &missing).await.expect("resume"),
        Audited::Replayed(Control::Missing)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_duplicates_of_one_request_transition_once() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    started(&store, &definition, "w1").await;
    let generation = row(&store, &definition).await.generation;
    let request = op();
    let lock = hold_row_lock(&pool, &id).await;
    let racers: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            let id = id.clone();
            tokio::spawn(async move { store.pause(&id, &request).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    lock.rollback().await.expect("release");
    let mut fresh_count = 0;
    for racer in racers {
        match racer.await.expect("join").expect("pause") {
            Audited::Fresh(Control::Applied(_)) => fresh_count += 1,
            Audited::Replayed(Control::Applied(_)) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(fresh_count, 1);
    assert_eq!(audit(&pool, &request).await.len(), 1);
    assert_eq!(row(&store, &definition).await.generation, generation + 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn diagnostic_validation_records_only_its_outcome() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    let before = row(&store, &definition).await;
    assert_eq!(before.state, BackfillState::Validating);

    let success = op();
    let checked = store
        .check(&definition, &limits(), &success)
        .await
        .expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::Success(_))),
        "{checked:?}"
    );
    let latest = store
        .latest_checks(std::slice::from_ref(&id))
        .await
        .expect("latest");
    assert_eq!(
        latest.get(&id).map(|c| (c.outcome.as_str(), c.request_id)),
        Some(("success", success.request_id)),
        "the result is read from the audit"
    );
    let after = row(&store, &definition).await;
    // The row is not written at all: not its lifecycle validation, state,
    // generation, bound, checkpoint or claim.
    assert_eq!(after.validation_outcome, None);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(
        (
            after.state,
            after.generation,
            &after.upper_bound,
            &after.checkpoint
        ),
        (
            before.state,
            before.generation,
            &before.upper_bound,
            &before.checkpoint
        )
    );
    assert_eq!(
        (&after.claim_owner, after.claim_until),
        (&before.claim_owner, before.claim_until)
    );

    sqlx::query("UPDATE backfill_items SET fixed = false WHERE id = 2")
        .execute(&pool)
        .await
        .expect("break a row");
    let failure = op();
    let checked = store
        .check(&definition, &limits(), &failure)
        .await
        .expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::Failure { diagnostic, .. }) if diagnostic == "1 rows unfixed"),
        "{checked:?}"
    );
    let failed = row(&store, &definition).await;
    assert_eq!(failed.state, BackfillState::Validating);
    assert_eq!(failed.validation_outcome, None);
    let latest = store
        .latest_checks(std::slice::from_ref(&id))
        .await
        .expect("latest");
    assert_eq!(
        latest
            .get(&id)
            .map(|c| (c.outcome.as_str(), c.detail.as_deref())),
        Some(("failure", Some("1 rows unfixed"))),
        "the newest result wins"
    );
    // The first use is recorded before the callback, then the result.
    let rows = audit(&pool, &failure).await;
    let outcomes: Vec<(&str, &str, Option<&str>)> = rows
        .iter()
        .map(|row| (row.0.as_str(), row.1.as_str(), row.6.as_deref()))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("validate", "current_state", Some("validation started")),
            ("validate", "failure", Some("1 rows unfixed"))
        ]
    );

    // Repairing the row does not change a settled request's answer.
    sqlx::query("UPDATE backfill_items SET fixed = true")
        .execute(&pool)
        .await
        .expect("repair");
    assert!(matches!(
        store
            .check(&definition, &limits(), &failure)
            .await
            .expect("replay"),
        Audited::Replayed(Checked::Failure { .. })
    ));
    assert_eq!(audit(&pool, &failure).await.len(), 2);
    assert!(matches!(
        store.pause(&id, &failure).await.expect("pause"),
        Audited::RequestReused(Some(_))
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn validation_without_a_result_reports_current_state_and_can_rerun() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");

    // A `pending` row has no bound: validation does not run.
    let request = op();
    for _ in 0..2 {
        let checked = store
            .check(&definition, &limits(), &request)
            .await
            .expect("check");
        assert!(
            matches!(&checked, Audited::Fresh(Checked::CurrentState { current, .. }) if current.state == BackfillState::Pending),
            "{checked:?}"
        );
    }
    assert_eq!(
        audit(&pool, &request).await.len(),
        2,
        "current_state never settles"
    );
    assert_eq!(row(&store, &definition).await.validation_outcome, None);

    // A step error and a write attempt both report current state and
    // change nothing.
    let claim = started_after_register(&store, &definition).await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    definition.faults().validate_fail = Some(StepError::retryable("source unavailable"));
    assert!(matches!(
        store
            .check(&definition, &limits(), &op())
            .await
            .expect("check"),
        Audited::Fresh(Checked::CurrentState { .. })
    ));
    definition.faults().validate_fail = None;
    definition.faults().validate_write = true;
    assert!(matches!(
        store
            .check(&definition, &limits(), &op())
            .await
            .expect("check"),
        Audited::Fresh(Checked::CurrentState { .. })
    ));
    assert_eq!(fixed(&pool).await, 5, "validation cannot write target data");
    assert_eq!(row(&store, &definition).await.validation_outcome, None);

    // The same request then succeeds once validation can run.
    definition.faults().validate_write = false;
    assert!(matches!(
        store
            .check(&definition, &limits(), &request)
            .await
            .expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
    assert_eq!(audit(&pool, &request).await.len(), 3);

    // A build without the definition reports current state too.
    let unavailable = op();
    assert!(matches!(
        store
            .check_unavailable(&id, &unavailable, "not in this build")
            .await
            .expect("check"),
        Audited::Fresh(Checked::CurrentState { reason, .. }) if reason == "not in this build"
    ));
    let refused = op();
    assert!(matches!(
        store
            .refuse_start(&id, &refused, "not in this build")
            .await
            .expect("refuse"),
        Audited::Fresh(Control::Refused { reason, .. }) if reason == "not in this build"
    ));
    let rows = audit(&pool, &refused).await;
    assert_eq!(
        (rows[0].1.as_str(), rows[0].6.as_deref()),
        ("conflict", Some("not in this build"))
    );
    // A replay keeps the reason.
    assert!(matches!(
        store
            .refuse_start(&id, &refused, "not in this build")
            .await
            .expect("refuse again"),
        Audited::Replayed(Control::Refused { reason, .. }) if reason == "not in this build"
    ));

    // A row whose start failed has no bound either, whatever its state.
    let never = Items::new("test.never", 10);
    let never_id = Backfill::id(&never).clone();
    store.register(&never_id, "test").await.expect("register");
    never.faults().capture_fail = Some(StepError::blocked("prerequisite missing"));
    store
        .start(&never, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    let checked = store.check(&never, &limits(), &op()).await.expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::CurrentState { current, reason }) if current.state == BackfillState::Blocked && reason.contains("not started")),
        "{checked:?}"
    );
}

/// Start an already registered `definition` and claim it.
async fn started_after_register(store: &BackfillStore, definition: &Items) -> Claim {
    store
        .start(definition, &limits(), &op())
        .await
        .map(fresh)
        .expect("start");
    store
        .claim(&[Backfill::id(definition).clone()], "w1", limits().lease)
        .await
        .expect("claim")
        .expect("claimable")
}

/// Hold one table in EXCLUSIVE mode with `lock` until the returned
/// transaction ends: reads pass, writes wait.
async fn hold_writes(
    pool: &PgPool,
    lock: &'static str,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query(lock)
        .execute(&mut *tx)
        .await
        .expect("lock table");
    tx
}

/// Wait until `count` lock requests in this database are waiting.
async fn lock_waiters(pool: &PgPool, count: i64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted AND database = \
                 (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(pool)
            .await
            .expect("pg_locks");
            if waiting >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("lock waiters");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn validations_of_one_backfill_are_serialized_through_settlement() {
    let (store, pool) = setup(5).await;
    let definition = Arc::new(Items::new("test.items", 10));
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&*definition, &claim, &limits())
        .await
        .expect("batch");

    // The contender's request ID is already bound to this backfill, so it
    // needs no reservation while audit writes are held below.
    let contender_request = op();
    store
        .check_unavailable(
            Backfill::id(&*definition),
            &contender_request,
            "bound beforehand",
        )
        .await
        .expect("bind contender request");

    // A diagnostic validation whose callback has returned still holds the
    // lock while its audit row waits to be written.
    let (entered, release) = definition.hold_next_validation();
    let validated = definition.when_validated();
    let running = {
        let store = store.clone();
        let definition = Arc::clone(&definition);
        tokio::spawn(async move { store.check(&*definition, &limits(), &op()).await })
    };
    entered.await.expect("validation entered");
    let audit_writes = hold_writes(&pool, "LOCK TABLE backfill_audit IN EXCLUSIVE MODE").await;
    release.send(()).expect("release");
    validated.await.expect("callback returned");
    lock_waiters(&pool, 1).await;
    assert_eq!(definition.validations(), 1);

    // The worker's validation is deferred and changes nothing.
    assert_eq!(
        store
            .validate_and_complete(&*definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Busy
    );
    // Another diagnostic validation reports current state.
    let contender = {
        let store = store.clone();
        let definition = Arc::clone(&definition);
        tokio::spawn(async move {
            store
                .check(&*definition, &limits(), &contender_request)
                .await
        })
    };
    lock_waiters(&pool, 2).await;
    audit_writes.commit().await.expect("release audit writes");
    assert!(matches!(
        running.await.expect("join").expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
    let checked = contender.await.expect("join").expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::CurrentState { reason, .. }) if reason.contains("another validation")),
        "{checked:?}"
    );
    assert_eq!(definition.validations(), 1, "no contender ran its callback");
    assert_eq!(
        row(&store, &definition).await.state,
        BackfillState::Validating
    );

    // The worker holds the lock through its completing write.
    let (entered, release) = definition.hold_next_validation();
    let validated = definition.when_validated();
    let completing = {
        let store = store.clone();
        let definition = Arc::clone(&definition);
        let claim = claim.clone();
        tokio::spawn(async move {
            store
                .validate_and_complete(&*definition, &claim, &limits())
                .await
        })
    };
    entered.await.expect("validation entered");
    let row_writes = hold_writes(&pool, "LOCK TABLE backfills IN EXCLUSIVE MODE").await;
    release.send(()).expect("release");
    validated.await.expect("callback returned");
    lock_waiters(&pool, 1).await;
    let checked = store
        .check(&*definition, &limits(), &op())
        .await
        .expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::CurrentState { reason, .. }) if reason.contains("another validation")),
        "{checked:?}"
    );
    assert_eq!(
        definition.validations(),
        2,
        "the diagnostic one did not run"
    );
    row_writes.commit().await.expect("release row writes");
    assert_eq!(
        completing.await.expect("join").expect("validate"),
        ValidationOutcome::Completed
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_diagnostic_validation_answers_with_the_row_as_it_is_now() {
    let (store, pool) = setup(5).await;
    let definition = Arc::new(Items::new("test.items", 10));
    let id = Backfill::id(&*definition).clone();
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&*definition, &claim, &limits())
        .await
        .expect("batch");
    let evaluated = row(&store, &definition).await.generation;

    let (entered, release) = definition.hold_next_validation();
    let request = op();
    let running = {
        let store = store.clone();
        let definition = Arc::clone(&definition);
        tokio::spawn(async move { store.check(&*definition, &limits(), &request).await })
    };
    entered.await.expect("validation entered");
    let paused = store.pause(&id, &op()).await.expect("pause");
    assert!(
        matches!(paused, Audited::Fresh(Control::Applied(_))),
        "{paused:?}"
    );
    release.send(()).expect("release");

    let checked = running.await.expect("join").expect("check");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::Success(current))
            if current.state == BackfillState::Paused && current.generation != evaluated),
        "{checked:?}"
    );
    // The audit keeps the state and generation the callback evaluated.
    let rows = audit(&pool, &request).await;
    let outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(outcomes, ["current_state", "success"]);
    assert_eq!(
        (rows[1].2.as_deref(), rows[1].3.as_deref(), rows[1].4),
        (Some("validating"), Some("validating"), Some(evaluated))
    );

    // A validation that finds another one running commits its binding row
    // and its answer after the result. Neither is a result, so the result
    // stays the latest one shown.
    let mut held = pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("buzz.backfill.validation:{}", id.as_str()))
        .execute(&mut *held)
        .await
        .expect("hold validation lock");
    let busy = op();
    let answer = store
        .check(&*definition, &limits(), &busy)
        .await
        .expect("check");
    held.rollback().await.expect("release");
    assert!(
        matches!(&answer, Audited::Fresh(Checked::CurrentState { reason, .. }) if reason == VALIDATION_BUSY),
        "{answer:?}"
    );
    let busy_rows: Vec<Option<String>> = audit(&pool, &busy)
        .await
        .into_iter()
        .map(|row| row.6)
        .collect();
    assert_eq!(
        busy_rows,
        [
            Some(VALIDATION_STARTED.to_owned()),
            Some(VALIDATION_BUSY.to_owned())
        ]
    );
    let latest = store
        .latest_checks(std::slice::from_ref(&id))
        .await
        .expect("latest");
    assert_eq!(
        latest.get(&id).map(|c| (c.outcome.as_str(), c.request_id)),
        Some(("success", request.request_id))
    );

    // An inconclusive result, such as a timeout, is still the latest shown.
    definition.faults().validate_stall = Some(Duration::from_secs(3));
    let timed_out = op();
    let limits = ExecutionLimits {
        validation_timeout: Duration::from_millis(300),
        ..limits()
    };
    store
        .check(&*definition, &limits, &timed_out)
        .await
        .expect("check");
    let latest = store
        .latest_checks(std::slice::from_ref(&id))
        .await
        .expect("latest");
    assert_eq!(
        latest
            .get(&id)
            .map(|c| (c.outcome.as_str(), c.request_id, c.detail.as_deref())),
        Some((
            "current_state",
            timed_out.request_id,
            Some("validation exceeded its time bound")
        ))
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_validation_of_an_unstarted_row_settles_under_its_request_lock() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let other = Items::new("test.other", 10);
    let id = Backfill::id(&definition).clone();
    store.register(&id, "test").await.expect("register");
    started(&store, &other, "w1").await;

    // Hold the validation lock. A pending row is answered before the
    // validation lock is tried, in the same transaction that binds the
    // request ID, so no start can slip between the two and run the
    // callback with the ID unbound.
    let mut held = pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("buzz.backfill.validation:{}", id.as_str()))
        .execute(&mut *held)
        .await
        .expect("hold validation lock");
    let request = op();
    let checked = store
        .check(&definition, &limits(), &request)
        .await
        .expect("check");
    held.rollback().await.expect("release");
    assert!(
        matches!(&checked, Audited::Fresh(Checked::CurrentState { current, reason })
            if reason == NOT_STARTED && current.state == BackfillState::Pending),
        "{checked:?}"
    );
    assert_eq!(definition.validations(), 0);
    let rows = audit(&pool, &request).await;
    let outcomes: Vec<(&str, Option<&str>)> = rows
        .iter()
        .map(|row| (row.1.as_str(), row.6.as_deref()))
        .collect();
    assert_eq!(outcomes, [("current_state", Some(NOT_STARTED))]);

    // The answer bound the ID to this validation: a control on another
    // backfill with it is refused and changes nothing.
    let paused = store
        .pause(Backfill::id(&other), &request)
        .await
        .expect("pause");
    assert!(
        matches!(&paused, Audited::RequestReused(Some(current)) if current.state == BackfillState::Running),
        "{paused:?}"
    );
    assert_eq!(row(&store, &other).await.state, BackfillState::Running);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_of_a_running_validation_answers_without_waiting() {
    let (store, pool) = setup(5).await;
    let definition = Arc::new(Items::new("test.items", 10));
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&*definition, &claim, &limits())
        .await
        .expect("batch");

    let (entered, release) = definition.hold_next_validation();
    let request = op();
    let running = {
        let store = store.clone();
        let definition = Arc::clone(&definition);
        tokio::spawn(async move { store.check(&*definition, &limits(), &request).await })
    };
    entered.await.expect("validation entered");

    // The retry answers while the first callback still runs, well inside
    // the writer's lock timeout, and does not run the callback again.
    let retry = tokio::time::timeout(
        Duration::from_secs(2),
        store.check(&*definition, &limits(), &request),
    )
    .await
    .expect("retry answers without waiting")
    .expect("check");
    assert!(
        matches!(&retry, Audited::Fresh(Checked::CurrentState { reason, .. }) if reason.contains("another validation")),
        "{retry:?}"
    );
    assert_eq!(definition.validations(), 1);

    release.send(()).expect("release");
    assert!(matches!(
        running.await.expect("join").expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
    // A later retry replays the settled outcome.
    assert!(matches!(
        store
            .check(&*definition, &limits(), &request)
            .await
            .expect("check"),
        Audited::Replayed(Checked::Success(_))
    ));
    assert_eq!(definition.validations(), 1);
    let rows = audit(&pool, &request).await;
    let outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(outcomes, ["current_state", "current_state", "success"]);
    assert_eq!(rows[0].6.as_deref(), Some("validation started"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_running_validation_keeps_its_request_id_from_a_control_on_another_backfill() {
    let (store, pool) = setup(5).await;
    let checked = Arc::new(Items::new("test.checked", 10));
    let controlled = Items::new("test.controlled", 10);
    let claim = started(&store, &checked, "w1").await;
    store
        .run_batch(&*checked, &claim, &limits())
        .await
        .expect("batch");
    started(&store, &controlled, "w2").await;
    let controlled_id = Backfill::id(&controlled).clone();

    let (entered, release) = checked.hold_next_validation();
    let request = op();
    let running = {
        let store = store.clone();
        let checked = Arc::clone(&checked);
        tokio::spawn(async move { store.check(&*checked, &limits(), &request).await })
    };
    entered.await.expect("validation entered");

    // The validation used the request ID first, so a pause of another
    // backfill with it is refused and changes nothing.
    let paused = store.pause(&controlled_id, &request).await.expect("pause");
    assert!(
        matches!(&paused, Audited::RequestReused(Some(current)) if current.state == BackfillState::Running),
        "{paused:?}"
    );
    assert_eq!(row(&store, &controlled).await.state, BackfillState::Running);

    release.send(()).expect("release");
    assert!(matches!(
        running.await.expect("join").expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
    assert!(matches!(
        store
            .check(&*checked, &limits(), &request)
            .await
            .expect("check"),
        Audited::Replayed(Checked::Success(_))
    ));
    let rows = audit(&pool, &request).await;
    let outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(outcomes, ["current_state", "reused", "success"]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn first_uses_of_one_request_id_on_two_backfills_bind_one_identity() {
    let (store, pool) = setup(5).await;
    let checked = Arc::new(Items::new("test.checked", 10));
    let controlled = Items::new("test.controlled", 10);
    let claim = started(&store, &checked, "w1").await;
    store
        .run_batch(&*checked, &claim, &limits())
        .await
        .expect("batch");
    started(&store, &controlled, "w2").await;
    let controlled_id = Backfill::id(&controlled).clone();

    // A validation that will report current state takes the request ID
    // first; a pause of another backfill races its reservation. A reuse
    // during the callback is covered by
    // `a_running_validation_keeps_its_request_id_from_a_control_on_another_backfill`.
    let request = op();
    let mut held = pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "buzz.backfill.validation:{}",
            Backfill::id(&*checked).as_str()
        ))
        .execute(&mut *held)
        .await
        .expect("hold validation lock");
    let audit_writes = hold_writes(&pool, "LOCK TABLE backfill_audit IN EXCLUSIVE MODE").await;
    let validating = {
        let store = store.clone();
        let checked = Arc::clone(&checked);
        tokio::spawn(async move { store.check(&*checked, &limits(), &request).await })
    };
    lock_waiters(&pool, 1).await;
    let pausing = {
        let store = store.clone();
        let id = controlled_id.clone();
        tokio::spawn(async move { store.pause(&id, &request).await })
    };
    // The validation waits to write its audit row; the pause waits too.
    lock_waiters(&pool, 2).await;
    audit_writes.commit().await.expect("release audit writes");

    // The validation lock stays held until both answer, so the validation
    // runs no callback.
    assert!(matches!(
        validating.await.expect("join").expect("check"),
        Audited::Fresh(Checked::CurrentState { .. })
    ));
    let paused = pausing.await.expect("join").expect("pause");
    held.rollback().await.expect("release validation lock");
    assert!(
        matches!(&paused, Audited::RequestReused(Some(current)) if current.state == BackfillState::Running),
        "{paused:?}"
    );
    // The validation's reservation came first; its inconclusive result and
    // the refused pause follow in either order.
    let rows = audit(&pool, &request).await;
    assert_eq!(rows[0].6.as_deref(), Some("validation started"));
    let mut outcomes: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    outcomes.sort_unstable();
    assert_eq!(outcomes, ["current_state", "current_state", "reused"]);
    // The validation keeps the request ID and can settle it.
    assert!(matches!(
        store
            .check(&*checked, &limits(), &request)
            .await
            .expect("check"),
        Audited::Fresh(Checked::Success(_))
    ));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn revalidating_a_completed_backfill_reports_failure_and_keeps_completion() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.items", 10);
    let claim = started(&store, &definition, "w1").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .expect("batch");
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .expect("validate"),
        ValidationOutcome::Completed
    );
    let done = row(&store, &definition).await;
    sqlx::query("UPDATE backfill_items SET fixed = false WHERE id = 4")
        .execute(&pool)
        .await
        .expect("break a row");
    assert!(matches!(
        store
            .check(&definition, &limits(), &op())
            .await
            .expect("check"),
        Audited::Fresh(Checked::Failure { .. })
    ));
    let after = row(&store, &definition).await;
    assert_eq!(after.state, BackfillState::Completed);
    assert_eq!(
        after.validation_outcome,
        Some(ValidationResult::Success),
        "the lifecycle validation stands"
    );
    assert_eq!(
        (
            after.completed_at,
            after.generation,
            &after.checkpoint,
            &after.upper_bound
        ),
        (
            done.completed_at,
            done.generation,
            &done.checkpoint,
            &done.upper_bound
        )
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn changing_the_validation_cursor_rejects_both_page_and_completion() {
    let (store, pool) = setup(5).await;
    for (name, next) in [
        ("test.cursor-advance", Some(serde_json::json!(2))),
        ("test.cursor-finish", None),
    ] {
        let definition = Items::new(name, 10);
        definition.faults().paged_validation = true;
        definition.faults().validation_page = next;
        let claim = started(&store, &definition, name).await;
        store
            .run_batch(&definition, &claim, &limits())
            .await
            .unwrap();
        let (entered, release) = definition.hold_next_validation();
        let limits = limits();
        let validation = store.validate_and_complete(&definition, &claim, &limits);
        let interrupt = async {
            entered.await.unwrap();
            // Bypass the validation lock in this fixture to exercise the CAS
            // independently of the unchanged claim, generation and state.
            sqlx::query("UPDATE backfills SET validation_checkpoint='1'::jsonb WHERE id=$1")
                .bind(name)
                .execute(&pool)
                .await
                .unwrap();
            release.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(validation, interrupt);
        assert_eq!(result.unwrap(), ValidationOutcome::Stale, "{name}");
        let stored: (serde_json::Value, String) =
            sqlx::query_as("SELECT validation_checkpoint,state FROM backfills WHERE id=$1")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, (serde_json::json!(1), "validating".into()));
        store.release(&claim).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn paged_validation_rejects_a_non_advancing_cursor() {
    let (store, pool) = setup(5).await;
    let definition = Items::new("test.same-cursor", 10);
    definition.faults().paged_validation = true;
    definition.faults().validation_page = Some(serde_json::json!(1));
    let claim = started(&store, &definition, "cursor").await;
    store
        .run_batch(&definition, &claim, &limits())
        .await
        .unwrap();
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .unwrap(),
        ValidationOutcome::Advanced
    );
    assert_eq!(
        store
            .validate_and_complete(&definition, &claim, &limits())
            .await
            .unwrap(),
        ValidationOutcome::Failed(Disposition::Blocked)
    );
    let stored: serde_json::Value =
        sqlx::query_scalar("SELECT validation_checkpoint FROM backfills WHERE id=$1")
            .bind(claim.id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, serde_json::json!(1));
}
