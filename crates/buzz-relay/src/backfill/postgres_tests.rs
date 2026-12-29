//! Startup, configuration-matrix, and worker tests for the relay's backfill
//! composition (`docs/data-backfills.md` conformance case 13). Each test runs
//! in its own isolated, migrated database.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use buzz_db::backfill::{
    Audited, BackfillId, BackfillState, BackfillStore, BackfillTx, Batch, BatchProgress, BoxFuture,
    Control, OperatorRequest, StepError, StepResult, Validation,
};
use buzz_db::{Db, DbConfig};
use tokio_util::sync::CancellationToken;

use super::{Backfills, Catalog, Registration};

fn catalog(registrations: Vec<Registration>, automatic: bool) -> Arc<Catalog> {
    Arc::new(Catalog::new(registrations, automatic).expect("catalog"))
}

fn op() -> OperatorRequest {
    OperatorRequest {
        request_id: uuid::Uuid::new_v4(),
        actor: [9; 32],
    }
}

/// Covers positions `1..=total` without touching any table, so these tests
/// exercise only the lifecycle, the worker, and the gate.
struct Counter {
    id: BackfillId,
    total: i64,
    /// Fail this many bound captures before succeeding.
    capture_failures: AtomicU32,
    /// When set, validation signals `entered`, then waits for `release`.
    hold: Option<Hold>,
}

/// Holds a validation open: (entered, release).
#[derive(Clone)]
struct Hold(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

impl buzz_db::backfill::Backfill for Counter {
    type Position = i64;

    fn id(&self) -> &BackfillId {
        &self.id
    }

    fn description(&self) -> &str {
        "count to a fixed total"
    }

    fn batch_limit(&self) -> NonZeroU32 {
        NonZeroU32::new(10).expect("non-zero")
    }

    fn capture_bound<'a>(
        &'a self,
        _tx: &'a mut BackfillTx,
    ) -> BoxFuture<'a, StepResult<Option<i64>>> {
        Box::pin(async move {
            let failing = self
                .capture_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            if failing {
                return Err(StepError::retryable("source not ready"));
            }
            Ok((self.total > 0).then_some(self.total))
        })
    }

    fn run_batch<'a>(
        &'a self,
        _tx: &'a mut BackfillTx,
        batch: Batch<'a, i64>,
    ) -> BoxFuture<'a, StepResult<BatchProgress<i64>>> {
        Box::pin(async move {
            let after = batch.after.copied().unwrap_or(0);
            let last = (after + i64::from(batch.limit.get())).min(*batch.through);
            Ok(BatchProgress {
                last: Some(last),
                items: u32::try_from(last - after).expect("bounded batch"),
            })
        })
    }

    fn validate<'a>(
        &'a self,
        _tx: &'a mut BackfillTx,
        _bound: Option<&'a i64>,
    ) -> BoxFuture<'a, StepResult<Validation>> {
        Box::pin(async move {
            if let Some(Hold(entered, release)) = &self.hold {
                entered.notify_one();
                release.notified().await;
            }
            Ok(Validation::Holds)
        })
    }
}

fn counter(id: &str, total: i64, automatic: bool) -> Registration {
    failing_counter(id, total, automatic, 0)
}

fn failing_counter(id: &str, total: i64, automatic: bool, capture_failures: u32) -> Registration {
    Registration {
        definition: Arc::new(Counter {
            id: BackfillId::new(id).expect("valid id"),
            total,
            capture_failures: AtomicU32::new(capture_failures),
            hold: None,
        }),
        automatic,
    }
}

async fn db() -> Db {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("Postgres wrapper must provide an isolated database URL");
    Db::new(&DbConfig {
        database_url,
        ..DbConfig::default()
    })
    .await
    .expect("connect to isolated database")
}

async fn state(store: &BackfillStore, id: &str) -> Option<BackfillState> {
    store
        .get(&BackfillId::new(id).expect("valid id"))
        .await
        .expect("read backfill")
        .map(|record| record.state)
}

/// Run the worker until `done` holds, then stop it.
async fn run_until(backfills: Backfills, done: impl AsyncFn() -> bool) {
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(backfills.run(cancel.child_token()));
    tokio::time::timeout(Duration::from_secs(30), async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("worker reaches the expected state");
    cancel.cancel();
    worker.await.expect("worker stops on cancel");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn manual_mode_registers_without_starting_or_gating() {
    let db = db().await;
    let gate = Arc::new(AtomicBool::new(false));
    Backfills::prepare(
        &db,
        catalog(vec![counter("auto", 25, true)], false),
        Arc::clone(&gate),
    )
    .await
    .expect("prepare");

    assert_eq!(
        state(&db.backfill_store(), "auto").await,
        Some(BackfillState::Pending)
    );
    assert!(!gate.load(Ordering::Acquire), "manual mode never gates");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn automatic_mode_starts_required_work_and_gates_until_completed() {
    let db = db().await;
    let store = db.backfill_store();
    let gate = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(
        &db,
        catalog(
            vec![counter("auto", 25, true), counter("later", 5, false)],
            true,
        ),
        Arc::clone(&gate),
    )
    .await
    .expect("prepare");

    assert!(
        gate.load(Ordering::Acquire),
        "gate closed before the worker runs"
    );
    assert_eq!(
        state(&store, "auto").await,
        Some(BackfillState::Pending),
        "prepare starts nothing; the worker does"
    );
    assert_eq!(
        state(&store, "later").await,
        Some(BackfillState::Pending),
        "a manual-only definition is not started automatically"
    );

    run_until(backfills, async || !gate.load(Ordering::Acquire)).await;

    let record = store
        .get(&BackfillId::new("auto").expect("valid id"))
        .await
        .expect("read")
        .expect("row");
    assert_eq!(record.state, BackfillState::Completed);
    assert_eq!(record.items, 25);
    assert_eq!(state(&store, "later").await, Some(BackfillState::Pending));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn restart_rebuilds_the_gate_from_postgres() {
    let db = db().await;
    let first = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(
        &db,
        catalog(vec![counter("auto", 3, true)], true),
        Arc::clone(&first),
    )
    .await
    .expect("prepare");
    run_until(backfills, async || !first.load(Ordering::Acquire)).await;

    // A restarted process starts from a fresh, open flag; PostgreSQL decides.
    let second = Arc::new(AtomicBool::new(false));
    Backfills::prepare(
        &db,
        catalog(vec![counter("auto", 3, true)], true),
        Arc::clone(&second),
    )
    .await
    .expect("prepare after restart");
    assert!(
        !second.load(Ordering::Acquire),
        "completed work does not gate"
    );

    // An incomplete row keeps a restarted process unready.
    let store = db.backfill_store();
    let paused = BackfillId::new("paused").expect("valid id");
    let third = Arc::new(AtomicBool::new(false));
    let registration = counter("paused", 3, true);
    let definition = Arc::clone(&registration.definition);
    Backfills::prepare(
        &db,
        catalog(vec![registration], true),
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("prepare");
    definition
        .start(
            &store,
            &buzz_db::backfill::ExecutionLimits::default(),
            &op(),
        )
        .await
        .expect("start");
    assert!(matches!(
        store.pause(&paused, &op()).await.expect("pause"),
        Audited::Fresh(Control::Applied(_))
    ));
    Backfills::prepare(
        &db,
        catalog(vec![counter("paused", 3, true)], true),
        Arc::clone(&third),
    )
    .await
    .expect("prepare after restart");
    assert!(
        third.load(Ordering::Acquire),
        "paused required work keeps the gate closed"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn manual_mode_runs_operator_started_work_without_gating() {
    let db = db().await;
    let store = db.backfill_store();
    let gate = Arc::new(AtomicBool::new(false));
    let registration = counter("manual", 12, true);
    let definition = Arc::clone(&registration.definition);
    let backfills = Backfills::prepare(&db, catalog(vec![registration], false), Arc::clone(&gate))
        .await
        .expect("prepare");

    let control = definition
        .start(
            &store,
            &buzz_db::backfill::ExecutionLimits::default(),
            &op(),
        )
        .await
        .expect("operator start");
    assert!(matches!(control, Audited::Fresh(Control::Applied(_))));

    run_until(backfills, async || {
        state(&store, "manual").await == Some(BackfillState::Completed)
    })
    .await;
    assert!(!gate.load(Ordering::Acquire), "manual mode never gates");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn duplicate_ids_fail_startup() {
    let db = db().await;
    let result = Catalog::new(
        vec![counter("twice", 1, true), counter("twice", 1, false)],
        true,
    );
    assert!(result.is_err(), "duplicate stable IDs are a build defect");
    assert_eq!(
        state(&db.backfill_store(), "twice").await,
        None,
        "nothing registered"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn cancel_releases_the_claim() {
    let db = db().await;
    let store = db.backfill_store();
    // Large enough that the worker is still mid-work when cancelled.
    let backfills = Backfills::prepare(
        &db,
        catalog(vec![counter("long", 10_000_000, true)], true),
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("prepare");
    let id = BackfillId::new("long").expect("valid id");

    let cancel = CancellationToken::new();
    let worker = tokio::spawn(backfills.run(cancel.child_token()));
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = store.get(&id).await.expect("read").expect("row");
            if record.batches > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("worker makes progress");
    cancel.cancel();
    worker.await.expect("worker stops on cancel");

    let record = store.get(&id).await.expect("read").expect("row");
    assert_eq!(
        record.claim_owner, None,
        "the claim is given back on shutdown"
    );
    assert_eq!(record.state, BackfillState::Running);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_automatic_start_keeps_the_relay_up_behind_a_closed_gate() {
    let db = db().await;
    let store = db.backfill_store();
    let gate = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(
        &db,
        catalog(vec![failing_counter("auto", 25, true, 1)], true),
        Arc::clone(&gate),
    )
    .await
    .expect("prepare starts nothing, so a failing definition cannot fail it");
    assert!(gate.load(Ordering::Acquire), "required work gates");

    let id = BackfillId::new("auto").expect("valid id");
    let cancel = CancellationToken::new();
    let worker = tokio::spawn(backfills.run(cancel.child_token()));
    // The first start fails and is recorded with its backoff.
    let failed = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let record = store.get(&id).await.expect("read").expect("row");
            if record.attempts > 0 {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the worker attempts the start");
    assert_eq!(failed.state, BackfillState::Pending);
    assert_eq!(failed.last_error.as_deref(), Some("source not ready"));
    assert!(
        failed.retry_at.is_some(),
        "the next start waits out a backoff"
    );
    assert!(gate.load(Ordering::Acquire), "the gate stays closed");

    // After the backoff the worker starts and completes it.
    tokio::time::timeout(Duration::from_secs(60), async {
        while gate.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the gate opens");
    cancel.cancel();
    worker.await.expect("worker stops on cancel");
    let completed = store.get(&id).await.expect("read").expect("row");
    assert_eq!(completed.state, BackfillState::Completed);
    assert_eq!(completed.last_error, None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_validation_behind_an_operator_one_is_deferred_while_other_work_runs() {
    let db = db().await;
    let store = db.backfill_store();
    let hold = Hold(
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    // An empty source set: `held` goes straight to validation.
    let held = Registration {
        definition: Arc::new(Counter {
            id: BackfillId::new("held").expect("valid id"),
            total: 0,
            capture_failures: AtomicU32::new(0),
            hold: Some(hold.clone()),
        }),
        automatic: true,
    };
    let held_definition = Arc::clone(&held.definition);
    let backfills = Backfills::prepare(
        &db,
        catalog(vec![held, counter("other", 25, true)], false),
        Arc::new(AtomicBool::new(false)),
    )
    .await
    .expect("prepare");
    let limits = buzz_db::backfill::ExecutionLimits::default();
    held_definition
        .start(&store, &limits, &op())
        .await
        .expect("start held");
    let other = backfills
        .catalog
        .definition(&BackfillId::new("other").expect("valid id"));
    other
        .expect("in catalog")
        .start(&store, &limits, &op())
        .await
        .expect("start other");

    // An operator's validation of `held` holds its validation lock.
    let checking = {
        let store = store.clone();
        let definition = Arc::clone(&held_definition);
        tokio::spawn(async move {
            let limits = buzz_db::backfill::ExecutionLimits::default();
            definition.check(&store, &limits, &op()).await
        })
    };
    hold.0.notified().await;

    let cancel = CancellationToken::new();
    let worker = tokio::spawn(backfills.run(cancel.child_token()));
    let completed = tokio::time::timeout(Duration::from_secs(30), async {
        while state(&store, "other").await != Some(BackfillState::Completed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        completed.is_ok(),
        "other work completes while held waits: {:?}",
        store.list().await
    );
    // Each claim advances the generation. A worker that reclaimed the busy
    // row at once would claim it many times a second.
    let id = BackfillId::new("held").expect("valid id");
    let before = store.get(&id).await.expect("read").expect("row").generation;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = store.get(&id).await.expect("read").expect("row");
    assert!(
        after.generation - before <= 1,
        "the busy backfill is deferred, not reclaimed: {before} -> {}",
        after.generation
    );
    assert_eq!(after.state, BackfillState::Validating);
    cancel.cancel();
    worker.await.expect("worker stops on cancel");

    hold.1.notify_one();
    assert!(matches!(
        checking.await.expect("join").expect("check"),
        Audited::Fresh(buzz_db::backfill::Checked::Success(_))
    ));
}

/// The shipped moderation repair is registered but not automatic: it ships
/// with the writers it depends on, so even in automatic mode the relay starts
/// nothing and holds no readiness gate. An operator's start finds a legacy
/// NULL row, enters `running`, and the production worker, not the test, must
/// rewrite that row to the home id before the row completes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_moderation_home_channel_backfill_is_started_by_an_operator() {
    let db = db().await;
    let store = db.backfill_store();
    let id = "moderation.home_channel.v1";
    // Legacy rows store NULL. A later migration makes the columns NOT NULL,
    // so lift that to recreate the state this backfill repairs.
    for table in ["moderation_reports", "moderation_actions"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "ALTER TABLE {table} ALTER COLUMN channel_id DROP NOT NULL"
        )))
        .execute(db.pool())
        .await
        .expect("allow NULL channels");
    }
    let community = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("legacy-{}.example", community.simple()))
        .execute(db.pool())
        .await
        .expect("insert community");
    sqlx::query(
        "INSERT INTO moderation_reports \
         (community_id, report_event_id, reporter_pubkey, target_kind, target_pubkey, report_type) \
         VALUES ($1, sha256('r'::bytea), sha256('p'::bytea), 'pubkey', sha256('t'::bytea), 'spam')",
    )
    .bind(community)
    .execute(db.pool())
    .await
    .expect("seed a legacy report");

    let registrations = super::registrations(false).expect("build the registrations");
    let shipped = registrations
        .iter()
        .find(|registration| registration.definition.id().as_str() == id)
        .expect("the definition is registered");
    assert!(!shipped.automatic);
    let definition = Arc::clone(&shipped.definition);
    let gate = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(&db, catalog(registrations, true), Arc::clone(&gate))
        .await
        .expect("prepare");
    assert!(
        !gate.load(Ordering::Acquire),
        "a manual-only definition adds no gate"
    );
    assert_eq!(state(&store, id).await, Some(BackfillState::Pending));

    let control = definition
        .start(
            &store,
            &buzz_db::backfill::ExecutionLimits::default(),
            &op(),
        )
        .await
        .expect("operator start");
    assert!(
        matches!(
            &control,
            Audited::Fresh(Control::Applied(record)) if record.state == BackfillState::Running
        ),
        "a legacy row leaves work to do: {control:?}"
    );
    let legacy: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM moderation_reports WHERE community_id = $1 AND channel_id IS NULL",
    )
    .bind(community)
    .fetch_one(db.pool())
    .await
    .expect("count legacy rows");
    assert_eq!(legacy, 1, "nothing but the worker repairs it");

    run_until(backfills, async || {
        state(&store, id).await == Some(BackfillState::Completed)
    })
    .await;
    let stored: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT channel_id FROM moderation_reports WHERE community_id = $1")
            .bind(community)
            .fetch_one(db.pool())
            .await
            .expect("read the repaired row");
    assert_eq!(stored, Some(uuid::Uuid::nil()));
}

/// The shipped reminder repair is registered but not automatic. An operator's
/// start finds a reminder stored without a due item, and the production worker,
/// not the test, queues the item the reminder worker delivers from.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_reminder_due_items_backfill_is_started_by_an_operator() {
    use nostr::{EventBuilder, Keys, Kind, Tag};

    let db = db().await;
    let store = db.backfill_store();
    let id = "reminder.due_items.v1";
    let community = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("reminders-{}.example", community.simple()))
        .execute(db.pool())
        .await
        .expect("insert community");
    let now = chrono::Utc::now().timestamp();
    let event = EventBuilder::new(
        Kind::Custom(buzz_core::kind::KIND_EVENT_REMINDER as u16),
        "due",
    )
    .tags([
        Tag::parse(["d", "legacy"]).expect("d tag"),
        Tag::parse(["not_before", &(now + 60).to_string()]).expect("not_before tag"),
    ])
    .custom_created_at(nostr::Timestamp::from_secs(now as u64))
    .sign_with_keys(&Keys::generate())
    .expect("sign reminder");
    db.insert_event(
        buzz_db::Scope::Home(buzz_core::CommunityId::from_uuid(community)),
        &event,
    )
    .await
    .expect("store the reminder");
    // Stored by a relay that predates the queue: no item.
    sqlx::query("DELETE FROM outbox WHERE community_id = $1")
        .bind(community)
        .execute(db.pool())
        .await
        .expect("drop the item");

    let registrations = super::registrations(false).expect("build the registrations");
    let shipped = registrations
        .iter()
        .find(|registration| registration.definition.id().as_str() == id)
        .expect("the definition is registered");
    assert!(!shipped.automatic);
    let definition = Arc::clone(&shipped.definition);
    let gate = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(&db, catalog(registrations, true), Arc::clone(&gate))
        .await
        .expect("prepare");
    assert!(
        !gate.load(Ordering::Acquire),
        "a manual-only definition adds no gate"
    );
    assert_eq!(state(&store, id).await, Some(BackfillState::Pending));

    let control = definition
        .start(
            &store,
            &buzz_db::backfill::ExecutionLimits::default(),
            &op(),
        )
        .await
        .expect("operator start");
    assert!(
        matches!(
            &control,
            Audited::Fresh(Control::Applied(record)) if record.state == BackfillState::Running
        ),
        "an unqueued reminder leaves work to do: {control:?}"
    );
    let items = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox WHERE community_id = $1")
            .bind(community)
            .fetch_one(db.pool())
            .await
            .expect("count items")
    };
    assert_eq!(items().await, 0, "nothing but the worker queues it");

    run_until(backfills, async || {
        state(&store, id).await == Some(BackfillState::Completed)
    })
    .await;
    assert_eq!(items().await, 1);
    let dedup: String = sqlx::query_scalar(
        "SELECT dedup_key FROM outbox WHERE community_id = $1 AND kind = 'reminder.due'",
    )
    .bind(community)
    .fetch_one(db.pool())
    .await
    .expect("read the item");
    assert_eq!(dedup, event.id.to_hex());
}

/// Insert a community and return its id.
async fn legacy_community(db: &Db) -> uuid::Uuid {
    let community = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("legacy-{}.example", community.simple()))
        .execute(db.pool())
        .await
        .expect("insert community");
    community
}

/// Start the shipped definition `id` as an operator, check that nothing
/// repaired the legacy row yet (`legacy_rows` counts them), and let the
/// production worker run it to completion.
async fn operator_runs_shipped_definition(db: &Db, id: &str, legacy_rows: &str) {
    let store = db.backfill_store();
    let registrations = super::registrations(false).expect("build the registrations");
    let shipped = registrations
        .iter()
        .find(|registration| registration.definition.id().as_str() == id)
        .expect("the definition is registered");
    assert!(!shipped.automatic);
    let definition = Arc::clone(&shipped.definition);
    let gate = Arc::new(AtomicBool::new(false));
    let backfills = Backfills::prepare(db, catalog(registrations, true), Arc::clone(&gate))
        .await
        .expect("prepare");
    assert!(
        !gate.load(Ordering::Acquire),
        "a manual-only definition adds no gate"
    );
    assert_eq!(state(&store, id).await, Some(BackfillState::Pending));

    let control = definition
        .start(
            &store,
            &buzz_db::backfill::ExecutionLimits::default(),
            &op(),
        )
        .await
        .expect("operator start");
    assert!(
        matches!(
            &control,
            Audited::Fresh(Control::Applied(record)) if record.state == BackfillState::Running
        ),
        "a legacy row leaves work to do: {control:?}"
    );
    let legacy: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(legacy_rows.to_owned()))
        .fetch_one(db.pool())
        .await
        .expect("count legacy rows");
    assert!(legacy > 0, "nothing but the worker repairs them");

    run_until(backfills, async || {
        state(&store, id).await == Some(BackfillState::Completed)
    })
    .await;
}

/// The shipped workflow repair is registered but not automatic: it ships with
/// the writers it depends on. The production worker, not the test, rewrites a
/// legacy workflow to the home id and its run to the workflow's channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_workflow_home_channel_backfill_is_started_by_an_operator() {
    let db = db().await;
    let community = legacy_community(&db).await;
    let (home_workflow, channel_workflow) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let channel = uuid::Uuid::new_v4();
    for (id, workflow_channel) in [(home_workflow, None), (channel_workflow, Some(channel))] {
        sqlx::query(
            "INSERT INTO workflows (community_id, id, name, owner_pubkey, channel_id, definition, \
                                    definition_hash) \
             VALUES ($1, $2, 'w', sha256('o'::bytea), $3, '{}'::jsonb, sha256('d'::bytea))",
        )
        .bind(community)
        .bind(id)
        .bind(workflow_channel)
        .execute(db.pool())
        .await
        .expect("seed a legacy workflow");
        sqlx::query(
            "INSERT INTO workflow_runs (community_id, id, workflow_id) VALUES ($1, $2, $3)",
        )
        .bind(community)
        .bind(id)
        .bind(id)
        .execute(db.pool())
        .await
        .expect("seed a legacy run");
    }

    operator_runs_shipped_definition(
        &db,
        "workflow.home_channel.v1",
        "SELECT count(*) FROM workflow_runs WHERE channel_id IS NULL",
    )
    .await;
    let stored: Vec<(uuid::Uuid, Option<uuid::Uuid>, Option<uuid::Uuid>)> = sqlx::query_as(
        "SELECT w.id, w.channel_id, r.channel_id FROM workflows w \
         JOIN workflow_runs r ON r.community_id = w.community_id AND r.id = w.id \
         WHERE w.community_id = $1",
    )
    .bind(community)
    .fetch_all(db.pool())
    .await
    .expect("read the repaired rows");
    assert_eq!(stored.len(), 2);
    for (id, workflow, run) in stored {
        let want = if id == home_workflow {
            uuid::Uuid::nil()
        } else {
            channel
        };
        assert_eq!(run, Some(want));
        assert_eq!(
            workflow,
            Some(if id == home_workflow {
                uuid::Uuid::nil()
            } else {
                channel
            })
        );
    }
}

/// The shipped reaction repair is registered but not automatic. The
/// production worker rewrites a legacy reaction to its target's channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_reaction_channel_backfill_is_started_by_an_operator() {
    let db = db().await;
    let community = legacy_community(&db).await;
    let channel = uuid::Uuid::new_v4();
    let created = chrono::DateTime::parse_from_rfc3339("2026-03-15T00:00:00Z")
        .expect("a valid timestamp")
        .to_utc();
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             channel_id) \
         VALUES ($1, sha256('target'::bytea), sha256('p'::bytea), $2, 9, '[]'::jsonb, 'x', \
                 sha256('s'::bytea), $3)",
    )
    .bind(community)
    .bind(created)
    .bind(channel)
    .execute(db.pool())
    .await
    .expect("seed the target event");
    sqlx::query(
        "INSERT INTO reactions (community_id, event_created_at, event_id, pubkey, emoji) \
         VALUES ($1, $2, sha256('target'::bytea), sha256('u'::bytea), 'a')",
    )
    .bind(community)
    .bind(created)
    .execute(db.pool())
    .await
    .expect("seed a legacy reaction");

    operator_runs_shipped_definition(
        &db,
        "reaction.channel.v1",
        "SELECT count(*) FROM reactions WHERE channel_id IS NULL",
    )
    .await;
    let stored: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT channel_id FROM reactions WHERE community_id = $1")
            .bind(community)
            .fetch_one(db.pool())
            .await
            .expect("read the repaired row");
    assert_eq!(stored, Some(channel));
}
