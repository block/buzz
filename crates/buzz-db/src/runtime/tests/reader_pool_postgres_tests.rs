//! Reader-pool warm floor and fence-proof bounds, against a real Postgres
//! standing in for the replica (the scratch writer database doubles as the
//! reader).

use super::*;

/// A `Db` whose writer and lazy reader both point at one scratch database,
/// with the fence open so routed reads attempt the reader.
async fn same_db_reader(prefix: &str, read_max: u32) -> (Db, ScratchDb) {
    let (seed, scratch) = ScratchDb::migrated(&admin_url().await, prefix).await;
    seed.close().await;
    let mut db = Db::new(&DbConfig {
        database_url: scratch.url().to_owned(),
        read_database_url: Some(scratch.url().to_owned()),
        max_connections: 4,
        read_max_connections: Some(read_max),
        ..DbConfig::default()
    })
    .await
    .expect("connect Db with lazy reader");
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(30)));
    (db, scratch)
}

/// Counters keyed by `(name, decision, reason)` labels, drained: each
/// snapshot resets the recorder's counters to zero.
fn drain_counters(
    snapshotter: &Snapshotter,
) -> std::collections::HashMap<(String, String, String), u64> {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| {
            let DebugValue::Counter(n) = value else {
                return None;
            };
            let labels: Vec<_> = key.key().labels().collect();
            let get = |name: &str| {
                labels
                    .iter()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default()
            };
            Some((
                (key.key().name().to_owned(), get("decision"), get("reason")),
                n,
            ))
        })
        .collect()
}

/// `buzz_db_route_decision` counters keyed by `(decision, reason)`.
fn route_reasons(snapshotter: &Snapshotter) -> std::collections::HashMap<(String, String), u64> {
    drain_counters(snapshotter)
        .into_iter()
        .filter(|((name, ..), _)| name == "buzz_db_route_decision")
        .map(|((_, decision, reason), n)| ((decision, reason), n))
        .collect()
}

/// `buzz_db_reader_release_closed_total` counters keyed by `reason`.
fn release_closes(snapshotter: &Snapshotter) -> std::collections::HashMap<String, u64> {
    drain_counters(snapshotter)
        .into_iter()
        .filter(|((name, ..), _)| name == "buzz_db_reader_release_closed_total")
        .map(|((_, _, reason), n)| (reason, n))
        .collect()
}

/// The boot ping fills the reader pool to its warm floor, so a freshly
/// started pod meets its first routed reads with established connections
/// instead of dialing each one inside the 150ms reader acquire budget.
/// Without the warm-up the ping leaves exactly one connection behind.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reader_boot_ping_warms_pool_to_min_connections() {
    let (db, _scratch) = same_db_reader("warm_r", 15).await;
    let read_pool = db.read_pool.clone().expect("reader pool configured");
    let target = Db::reader_min_connections(15, None);
    assert_eq!(
        target, 3,
        "fixture needs a floor above the ping's one connection"
    );
    assert_eq!(
        read_pool.size(),
        0,
        "lazy reader dials nothing before the ping"
    );

    db.read_pool_boot_ping_for_tests().await;

    await_idle_floor(&read_pool, target).await;
    // Settled at the floor and no further: hold briefly and re-check that
    // maintenance does not keep dialing.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(read_pool.size(), target, "warm-up must stop at the floor");
}

/// After the boot ping the background warm pass opens the reader pool to its
/// ceiling and releases every connection idle. Without the warm pass the pool
/// stops at the floor; if the pass closed its connections instead of
/// releasing them, `size` and `idle` never reach the ceiling together.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reader_boot_ping_warms_pool_to_max_in_background() {
    let max = 15;
    let (mut db, scratch) = same_db_reader("warm_max", max).await;
    // The production reader acquire budget (150ms) lets a dial on a loaded
    // test host miss; this test is about the warm pass reaching the ceiling,
    // so give each dial room.
    db.read_pool = Some(
        Db::read_pool_options(max)
            .acquire_timeout(Duration::from_secs(5))
            .connect_lazy_with(Db::reader_connect_options(
                scratch.url().parse().expect("parse scratch url"),
            )),
    );
    let read_pool = db.read_pool.clone().expect("reader pool configured");
    assert!(
        Db::reader_min_connections(max, None) < max,
        "fixture needs a floor below the ceiling"
    );

    db.spawn_read_pool_boot_ping();

    await_idle_floor(&read_pool, max).await;
    // Settled at the ceiling and no further.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        read_pool.size(),
        max,
        "warm pass must stay within the ceiling"
    );
    assert_eq!(
        read_pool.num_idle(),
        max as usize,
        "warmed connections stay idle"
    );
}

/// At the production acquire budget, a reader that admits only some dials
/// ends the warm pass bounded and partial, with no re-dialing. The pool is
/// built by the production constructor, so each warm acquire, dial
/// included, gets only [`Db::READER_ACQUIRE_TIMEOUT`]. The boot ping first
/// fills the warm floor of 3, dialed outside that budget, and the proxy then
/// stalls every later dial mid-handshake: the first wave of 5 holds the 3
/// idle connections and its 2 dials miss, the second wave's 5 dials all
/// miss, and that wave's lack of progress ends the pass after exactly 7
/// dials. The pass needs no dial to beat the budget: on a loaded host every
/// dial can miss it, which would end the pass after one empty wave.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reader_warm_at_production_budget_ends_partial_when_dials_stall() {
    let max = 15;
    let (writer, scratch) = ScratchDb::migrated(&admin_url().await, "warm_stall").await;
    let writer_options = writer.connect_options();
    let (host, port) = (writer_options.get_host(), writer_options.get_port());
    let proxy = crate::test_support::PausingProxy::spawn(host.to_owned(), port).await;
    let scratch_url = scratch.url();
    let proxied_url = scratch_url.replacen(
        &format!("{host}:{port}"),
        &format!("127.0.0.1:{}", proxy.port),
        1,
    );
    assert_ne!(
        proxied_url, scratch_url,
        "reader url must route through the proxy"
    );
    let read_pool = Db::connect_read_pool(&DbConfig::default(), &proxied_url, max)
        .expect("production reader pool");
    assert!(
        Db::read_pool_boot_ping_once(read_pool.clone(), Default::default()).await,
        "boot ping must reach the reader"
    );
    await_idle_floor(&read_pool, 3).await;
    let relayed = proxy.sessions();
    proxy.stall_from(relayed);

    let started = Instant::now();
    let report = Db::warm_read_pool(&read_pool).await;
    let elapsed = started.elapsed();

    assert_eq!(
        (report.target, report.held, report.failed),
        (max, 3, 7),
        "one partial wave, then one wave that opens nothing"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "two waves at the production budget must end promptly: {elapsed:?}"
    );
    await_idle_floor(&read_pool, 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Counted after the settle: the proxy accepts on this runtime, so a dial
    // that missed its budget can still be queued for accept when the pass ends.
    assert_eq!(
        proxy.sessions() - relayed,
        7,
        "the pass must stop dialing, and nothing re-dials after it"
    );

    read_pool.close().await;
}

/// A warm reader connection whose server stops answering (here: the
/// heartbeat observation blocks behind an exclusive lock) must fail the
/// routed read closed to the writer within the proof budget, not hang the
/// request. Without a pre-acquire ping, the proof is the first round trip
/// on the checkout and carries the liveness bound.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn routed_read_proof_times_out_to_writer_on_unresponsive_reader() {
    let (db, scratch) = same_db_reader("proof_to", 5).await;
    let read_pool = db.read_pool.clone().expect("reader pool configured");
    db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&read_pool, Db::reader_min_connections(5, None)).await;

    let mut locker = sqlx::PgConnection::connect(scratch.url())
        .await
        .expect("connect locker");
    sqlx::query("BEGIN").execute(&mut locker).await.unwrap();
    sqlx::query("LOCK TABLE replica_heartbeat IN ACCESS EXCLUSIVE MODE")
        .execute(&mut locker)
        .await
        .expect("lock heartbeat");

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let start = Instant::now();
    let count = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        tokio::time::timeout(
            Duration::from_secs(10),
            db.count_events_routed(query.scope(), "proof_timeout_probe", &query),
        )
        .await
        .expect("routed read must not hang on an unresponsive reader")
    }
    .expect("writer fallback still answers the read");
    let elapsed = start.elapsed();

    assert_eq!(count, 0, "writer answered on an empty scratch database");
    assert!(
        elapsed >= Db::READER_PROOF_TIMEOUT && elapsed < Db::READER_PROOF_TIMEOUT * 3,
        "fallback must wait out one proof budget ({}ms) and no more; took {}ms",
        Db::READER_PROOF_TIMEOUT.as_millis(),
        elapsed.as_millis()
    );
    let reasons = route_reasons(&snapshotter);
    assert_eq!(
        reasons.get(&("writer".to_owned(), "reader_proof_timeout".to_owned())),
        Some(&1),
        "unresponsive reader must fall back as writer/reader_proof_timeout; got {reasons:?}"
    );

    sqlx::query("ROLLBACK").execute(&mut locker).await.unwrap();
    locker.close().await.ok();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn preview_membership_releases_reader_while_heartbeat_is_locked() {
    let (db, scratch) = same_db_reader("preview_proof", 1).await;
    let reader = db.read_pool.as_ref().unwrap();
    db.read_pool_boot_ping_for_tests().await;
    const SESSION: &str = "SELECT pg_backend_pid(), current_setting('statement_timeout')";
    let before: (i32, String) = sqlx::query_as(SESSION).fetch_one(reader).await.unwrap();
    let mut locker = sqlx::PgConnection::connect(scratch.url()).await.unwrap();
    let mut lock = locker.begin().await.unwrap();
    sqlx::query("LOCK TABLE replica_heartbeat IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();

    let actor = "ab".repeat(32);
    let scope = Scope::Home(CommunityId::from_uuid(Uuid::new_v4()));
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    let membership = crate::with_request_deadline(deadline, db.is_relay_member(scope, &actor));
    let blocked = async {
        loop {
            if sqlx::query_scalar::<_, bool>("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
                .bind(before.0)
                .fetch_one(&mut *lock)
                .await
                .unwrap()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let (result, observed) = tokio::join!(membership, tokio::time::timeout_at(deadline, blocked));
    observed.expect("membership must attempt the locked replica proof");
    // The request timer may win the race with writer fallback.
    if let Ok(result) = result {
        assert!(!result.unwrap());
    }
    // SQLx may retire the cancelled connection. Allow the release check
    // to finish before the pool's short checkout timeout starts.
    let after: (i32, String) = tokio::time::timeout(Duration::from_millis(750), async {
        while reader.size() != 0 && reader.num_idle() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sqlx::query_as(SESSION).fetch_one(reader).await.unwrap()
    })
    .await
    .expect("the sole reader must answer before the heartbeat is unlocked");
    assert_eq!(after.1, before.1);
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1))")
            .bind(before.0)
            .fetch_one(&mut *lock)
            .await
            .unwrap()
    );
    lock.rollback().await.unwrap();
}

/// Route decisions keyed by `(decision, reason)`, zero counts dropped.
type Routes = std::collections::HashMap<(String, String), u64>;

/// One live-history read with `live_since`: its result and route decisions.
async fn live_history_read(db: &Db, live_since: Instant) -> (Result<Vec<StoredEvent>>, Routes) {
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let result = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        db.query_events_live_history(query.scope(), "live_probe", &query, live_since)
            .await
    };
    let mut routes = route_reasons(&snapshotter);
    routes.retain(|_, n| *n > 0);
    (result, routes)
}

/// [`live_history_read`]'s routes, for a read that must succeed.
async fn live_history_routes(db: &Db, live_since: Instant) -> Routes {
    let (result, routes) = live_history_read(db, live_since).await;
    result.expect("live-history read");
    routes
}

fn only(decision: &str, reason: &str) -> Routes {
    Routes::from([((decision.to_owned(), reason.to_owned()), 1)])
}

/// Assert a live-history read was refused for `reason`, retryably, with no
/// writer read.
fn assert_rejected(result: Result<Vec<StoredEvent>>, routes: &Routes, reason: &str) {
    let err = result.expect_err("refused");
    assert!(
        err.is_live_history_unavailable(),
        "retryable refusal: {err:?}"
    );
    assert_eq!(
        routes,
        &only("rejected", reason),
        "and nothing on the writer"
    );
}

/// The scratch database's heartbeat `(token, epoch)`.
async fn heartbeat(db: &Db) -> (i64, Uuid) {
    let row = sqlx::query("SELECT token, epoch FROM replica_heartbeat WHERE id = 1")
        .fetch_one(&db.pool)
        .await
        .expect("heartbeat row");
    use sqlx::Row as _;
    (row.get("token"), row.get("epoch"))
}

/// A history read overlapping a live interest confirmed at `live_since` reads
/// the replica once the fence holds a heartbeat sent after `live_since`. With
/// no such beat by the deadline it is refused, retryably, and never read on
/// the writer; with routing off it is a writer read as before.
///
/// Mutations: admitting any proved entry routes the stale case to the
/// replica; dropping the beat wait refuses the late-beat case; falling back
/// to the writer records a writer decision.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn live_history_reads_a_replica_only_after_a_beat_sent_since_the_confirm() {
    let (mut db, _scratch) = same_db_reader("live_h", 5).await;
    db.read_pool_boot_ping_for_tests().await;
    let wall = chrono::Utc::now();

    // A beat sent after the confirm is already recorded.
    let confirmed = Instant::now();
    db.fence().force_open_for_tests_at(wall, Instant::now());
    assert_eq!(
        live_history_routes(&db, confirmed).await,
        only("replica", "sent_since"),
        "a beat sent after the confirm proves the replica complete"
    );

    // Only a beat from before the confirm, and none arrives: refused.
    let beat = Instant::now();
    db.fence().force_open_for_tests_at(wall, beat);
    let confirmed = beat + Duration::from_millis(1);
    let (result, routes) = live_history_read(&db, confirmed).await;
    assert_rejected(result, &routes, "heartbeat_behind_live");
    assert!(
        confirmed.elapsed() >= Duration::from_secs(1),
        "the read waited for a newer beat"
    );

    // The next beat lands while the read waits: the replica.
    let confirmed = Instant::now();
    db.fence()
        .force_open_for_tests_at(wall, confirmed - Duration::from_millis(1));
    let fence = db.fence().clone();
    let beat = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        fence.force_open_for_tests_at(wall, Instant::now());
    });
    assert_eq!(
        live_history_routes(&db, confirmed).await,
        only("replica", "sent_since"),
        "the read waits for the next beat"
    );
    beat.await.expect("beat task");

    // No read budget configured: replica routing is off, so the writer.
    db.set_replica_read_max_age_for_tests(None);
    db.fence().force_open_for_tests_at(wall, Instant::now());
    assert_eq!(
        live_history_routes(&db, Instant::now() - Duration::from_secs(1)).await,
        only("writer", "disabled"),
        "with routing off it reads the writer, like every other history read"
    );
}

/// A pod that just started has no heartbeat yet. A reconnect wave of live
/// history reads arriving then is refused, retryably, without one writer read.
///
/// Mutation: return the writer on an empty ring → writer decisions appear.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn a_cold_start_reconnect_wave_reads_nothing_on_the_writer() {
    let (db, _scratch) = same_db_reader("live_c", 5).await;
    db.read_pool_boot_ping_for_tests().await;
    db.fence().close();
    let confirmed = Instant::now();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let results =
        {
            let _guard = metrics::set_default_local_recorder(&recorder);
            futures_util::future::join_all((0..10).map(|_| {
                db.query_events_live_history(query.scope(), "live_probe", &query, confirmed)
            }))
            .await
        };
    for result in results {
        let err = result.expect_err("refused");
        assert!(err.is_live_history_unavailable(), "{err:?}");
    }
    let mut routes = route_reasons(&snapshotter);
    routes.retain(|_, n| *n > 0);
    assert_eq!(
        routes,
        Routes::from([(
            ("rejected".to_owned(), "heartbeat_behind_live".to_owned()),
            10
        )]),
        "every read refused, none on the writer"
    );
}

/// A replica that stops answering is not replaced by the writer: the read is
/// refused within its deadline.
///
/// Mutation: fall back to the writer on a failed proof → a writer decision.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn an_unresponsive_replica_is_not_replaced_by_the_writer() {
    let (db, scratch) = same_db_reader("live_o", 5).await;
    db.read_pool_boot_ping_for_tests().await;
    let mut locker = sqlx::PgConnection::connect(scratch.url())
        .await
        .expect("locker");
    sqlx::query("BEGIN").execute(&mut locker).await.unwrap();
    sqlx::query("LOCK TABLE replica_heartbeat IN ACCESS EXCLUSIVE MODE")
        .execute(&mut locker)
        .await
        .expect("lock heartbeat");

    let confirmed = Instant::now();
    db.fence()
        .force_open_for_tests_at(chrono::Utc::now(), Instant::now());
    let (result, routes) = live_history_read(&db, confirmed).await;
    let err = result.expect_err("refused");
    assert!(err.is_live_history_unavailable(), "{err:?}");
    assert!(
        routes.keys().all(|(decision, _)| decision == "rejected"),
        "nothing on the writer: {routes:?}"
    );
    assert!(
        confirmed.elapsed() < Duration::from_secs(3),
        "refused within its deadline"
    );

    sqlx::query("ROLLBACK").execute(&mut locker).await.unwrap();
    locker.close().await.ok();
}

/// Stop polling the live read as soon as it yields without its permit.
/// The fixture has already recorded the required beat, so the live read
/// takes the permit before its first reader proof.
async fn wait_for_live_history_backoff(
    db: &Db,
    mut read: std::pin::Pin<&mut impl std::future::Future>,
) {
    std::future::poll_fn(|cx| {
        assert!(
            read.as_mut().poll(cx).is_pending(),
            "live history finished without yielding its permit during backoff"
        );
        if db.history_reads.available() == 0 {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
}

/// A reader session that has not replayed the beat the fence recorded is
/// retried, releasing its history permit between attempts, and is served
/// once it catches up; one that never does is refused. Meanwhile an ordinary
/// history read, whose snapshot the older beat suffices for, is not blocked.
///
/// The fence records a beat whose token the database does not hold yet, the
/// way a replica that has not replayed it looks; the "replay" is the
/// database's token reaching it.
///
/// Mutations: keep the permit across the backoff → the ordinary read is shed
/// as `history_read_cap` at a limit of one; never retry → the catching-up
/// read is refused.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn a_lagging_reader_is_retried_without_holding_its_permit() {
    let (db, _scratch) = same_db_reader("live_l", 5).await;
    db.read_pool_boot_ping_for_tests().await;
    db.history_reads.set_limit(1);
    let wall = chrono::Utc::now();
    let (token, epoch) = heartbeat(&db).await;
    let lead = 1_000;

    // The session sees an old beat; the fence also holds a newer one sent
    // after the confirm that the session has not replayed.
    let old = Instant::now();
    db.fence().record(token, epoch, old, wall);
    let confirmed = Instant::now();
    db.fence().record(token + lead, epoch, Instant::now(), wall);

    // It never catches up: refused, and an ordinary history read during the
    // retries is still admitted.
    let live = live_history_read(&db, confirmed);
    tokio::pin!(live);
    wait_for_live_history_backoff(&db, live.as_mut()).await;
    // Keep the live read parked in backoff while the ordinary read uses its
    // permit. A separate task keeps the ordinary read out of live's recorder.
    let ordinary_db = db.clone();
    tokio::spawn(async move {
        let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
        ordinary_db
            .query_events_routed(query.scope(), "ordinary_probe", &query)
            .await
    })
    .await
    .expect("ordinary read task")
    .expect("ordinary read admitted");
    let (result, routes) = live.await;
    let err = result.expect_err("refused");
    assert!(err.is_live_history_unavailable(), "{err:?}");
    assert_eq!(
        routes.get(&("rejected".to_owned(), "replica_lag".to_owned())),
        Some(&1)
    );
    assert!(
        routes.keys().all(|(decision, _)| decision != "writer"),
        "nothing on the writer: {routes:?}"
    );
    // It catches up during the retries: served by the replica.
    let confirmed = Instant::now();
    let caught_up = token + lead + 1;
    db.fence().record(caught_up, epoch, Instant::now(), wall);
    let live = live_history_read(&db, confirmed);
    tokio::pin!(live);
    wait_for_live_history_backoff(&db, live.as_mut()).await;
    sqlx::query("UPDATE replica_heartbeat SET token = $1 WHERE id = 1")
        .bind(caught_up)
        .execute(&db.pool)
        .await
        .expect("replay the beat");
    let (result, routes) = live.await;
    result.expect("served once the reader caught up");
    assert_eq!(routes, only("replica", "sent_since"));
}

/// With no pre-acquire ping, a warm reader connection killed server-side is
/// handed out as-is; the routed read must still fail closed to the writer as
/// `reader_validation_error` with no error reaching the caller.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn terminated_warm_reader_connection_fails_closed_to_writer() {
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin");
    let (db, _scratch) = same_db_reader("term_r", 5).await;
    let read_pool = db.read_pool.clone().expect("reader pool configured");
    db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&read_pool, 1).await;

    let pid: i32 = {
        let mut conn = read_pool.acquire().await.expect("warm reader connection");
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await
            .expect("reader backend pid")
    };
    await_idle_floor(&read_pool, 1).await;
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(pid)
        .fetch_one(&admin)
        .await
        .expect("terminate warm reader backend");
    assert!(terminated, "warm reader backend must be terminated");

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let count = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        db.count_events_routed(query.scope(), "terminated_reader_probe", &query)
            .await
    }
    .expect("a dead reader connection must not surface as a client error");

    assert_eq!(count, 0, "writer answered on an empty scratch database");
    let reasons = route_reasons(&snapshotter);
    assert_eq!(
        reasons.get(&("writer".to_owned(), "reader_validation_error".to_owned())),
        Some(&1),
        "dead warm connection must fall back as writer/reader_validation_error; got {reasons:?}"
    );
}

/// A proof that times out while its `BEGIN` is still in flight must not
/// return the connection to the pool with a server-side transaction open.
/// sqlx queues a `ROLLBACK` for a begin cancelled in flight
/// (transact-rs/sqlx#4394), so the connection comes back clean and the
/// reader pool's release check has nothing to close. Before that fix the
/// release ping consumed the late `BEGIN` reply and only the release check
/// kept the connection from returning `idle in transaction`. The database
/// defaults to `REPEATABLE READ`, the isolation routed reads begin with, so
/// the check can only see an open transaction because reader sessions pin
/// their own default.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn proof_timeout_mid_begin_leaves_no_reader_transaction_open() {
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin");
    let (writer, scratch) = ScratchDb::migrated(&admin_url().await, "proof_tx").await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE \"{}\" SET default_transaction_isolation = 'repeatable read'",
        scratch.name()
    )))
    .execute(&admin)
    .await
    .expect("default the scratch database to repeatable read");
    let writer_options = writer.connect_options();
    let proxy = crate::test_support::PausingProxy::spawn(
        writer_options.get_host().to_owned(),
        writer_options.get_port(),
    )
    .await;
    let read_pool = Db::read_pool_options(5).connect_lazy_with(Db::reader_connect_options(
        (*writer_options).clone().host("127.0.0.1").port(proxy.port),
    ));
    let mut db = Db::from_pools(writer.clone(), read_pool.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(30)));
    // Primes the Aurora capability cache, so `BEGIN` is the proof's first
    // round trip, and warms the floor the routed read will check out.
    db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&read_pool, 1).await;

    proxy.set_paused(true);
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    // Held until the release check has run: sqlx runs it in a task spawned
    // on this (current-thread) runtime.
    let guard = metrics::set_default_local_recorder(&recorder);
    let count = db
        .count_events_routed(query.scope(), "proof_mid_begin_probe", &query)
        .await
        .expect("writer fallback answers while the reader is paused");
    assert_eq!(count, 0, "writer answered on an empty scratch database");
    let reasons = route_reasons(&snapshotter);
    assert_eq!(
        reasons.get(&("writer".to_owned(), "reader_proof_timeout".to_owned())),
        Some(&1),
        "paused reader must fall back as writer/reader_proof_timeout; got {reasons:?}"
    );

    proxy.set_paused(false);
    await_idle_floor(&read_pool, 1).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = $1 AND state = 'idle in transaction'",
        )
        .bind(scratch.name())
        .fetch_one(&admin)
        .await
        .expect("read pg_stat_activity");
        if open == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{open} reader connection(s) returned to the pool idle in transaction"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(guard);
    let closes = release_closes(&snapshotter);
    assert_eq!(
        closes.get("open_transaction"),
        None,
        "sqlx must roll back the cancelled BEGIN before the release check runs; got {closes:?}"
    );

    read_pool.close().await;
}

/// A reader failover whose old sockets stop answering without closing must
/// not strand the reader pool. Each stalled warm connection costs one routed
/// read a proof timeout; once the release check gives up on those sockets,
/// their slots are freed and routed reads reach the reader again through
/// new connections, instead of falling back to the writer (or, for history
/// reads on the saturated pool, being rejected) until the kernel gives up on
/// the old sockets.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn stalled_reader_sessions_release_their_slots_for_new_connections() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "stall_r").await;
    let writer_options = writer.connect_options();
    let proxy = crate::test_support::PausingProxy::spawn(
        writer_options.get_host().to_owned(),
        writer_options.get_port(),
    )
    .await;
    // Floor 1, ceiling 2: both slots end up on stalled sessions.
    let read_pool = Db::read_pool_options(2).connect_lazy_with(Db::reader_connect_options(
        (*writer_options).clone().host("127.0.0.1").port(proxy.port),
    ));
    let mut db = Db::from_pools(writer.clone(), read_pool.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(30)));
    db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&read_pool, 1).await;
    {
        let first = read_pool.acquire().await.expect("first warm connection");
        // The floor maintenance stops at one, so the second slot is a cold
        // dial inside the 150ms acquire budget, which a loaded runner can
        // outlast. Warm-up is not under test; the stall below is.
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match read_pool.acquire().await {
                    Err(sqlx::Error::PoolTimedOut) => continue,
                    connection => break connection,
                }
            }
        })
        .await
        .expect("second reader connects within 5s")
        .expect("second warm connection");
        drop((first, second));
    }
    await_idle_floor(&read_pool, 2).await;

    proxy.stall_established();
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let _guard = metrics::set_default_local_recorder(&recorder);
    for _ in 0..2 {
        db.count_events_routed(query.scope(), "stalled_reader_probe", &query)
            .await
            .expect("writer fallback answers while the reader is stalled");
    }
    let reasons = route_reasons(&snapshotter);
    assert_eq!(
        reasons.get(&("writer".to_owned(), "reader_proof_timeout".to_owned())),
        Some(&2),
        "each stalled warm connection must cost one proof timeout; got {reasons:?}"
    );

    // The 5s release bound plus slack, as a literal so a loosened bound
    // fails here. Snapshots drain the recorder, so totals accumulate.
    let stalled_at = Instant::now();
    let bound = Duration::from_secs(8);
    let mut totals = std::collections::HashMap::<(String, String, String), u64>::new();
    let served_by_reader = |totals: &std::collections::HashMap<(String, String, String), u64>| {
        totals
            .iter()
            .filter(|((name, decision, _), _)| {
                name == "buzz_db_route_decision" && decision == "replica"
            })
            .map(|(_, n)| n)
            .sum::<u64>()
    };
    loop {
        // While both slots sit in the release check the reader pool is
        // saturated, so a history read is rejected as retryable rather than
        // moved to the writer; the caller retries, as a client would.
        match db
            .count_events_routed(query.scope(), "stalled_reader_probe", &query)
            .await
        {
            Ok(_) => {}
            Err(e) if matches!(e.driver(), Some(sqlx::Error::PoolTimedOut)) => {}
            Err(e) => panic!("routed read answers or is rejected as retryable: {e:?}"),
        }
        for (key, n) in drain_counters(&snapshotter) {
            *totals.entry(key).or_default() += n;
        }
        if served_by_reader(&totals) > 0 {
            break;
        }
        assert!(
            stalled_at.elapsed() < bound,
            "routed reads never reached the reader through a new connection within {bound:?}; \
             size={} idle={} counters={totals:?}",
            read_pool.size(),
            read_pool.num_idle(),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let timeout_closes = totals
        .get(&(
            "buzz_db_reader_release_closed_total".to_owned(),
            String::new(),
            "timeout".to_owned(),
        ))
        .copied()
        .unwrap_or_default();
    assert!(
        timeout_closes >= 1,
        "stalled sessions must be closed by the release timeout; got {totals:?}"
    );
    drop(_guard);
    read_pool.close().await;
}

/// Reads that spill to the writer are counted by cause, so a late fence
/// heartbeat is distinguishable from a busy or lagging reader, while the
/// legacy `buzz_db_route_decision` reasons stay as they were.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reader_spills_are_counted_by_cause() {
    let (mut db, _scratch) = same_db_reader("spill_cause", 2).await;
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(1)));
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    // Counters drained since the last step: (route decisions, spills).
    let step = || {
        let mut routes = std::collections::HashMap::new();
        let mut spills = std::collections::HashMap::new();
        for ((name, decision, reason), n) in drain_counters(&snapshotter) {
            // Drained counters linger at zero.
            if n == 0 {
                continue;
            }
            match name.as_str() {
                "buzz_db_route_decision" => {
                    routes.insert((decision, reason), n);
                }
                "buzz_db_reader_spill_total" => {
                    spills.insert(reason, n);
                }
                _ => {}
            }
        }
        (routes, spills)
    };
    let writer = |reason: &str| ("writer".to_owned(), reason.to_owned());

    // A fresh heartbeat: the replica serves the read, nothing spills.
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.count_events_routed(query.scope(), "spill_cause", &query)
        .await
        .expect("replica read");
    let (_, spills) = step();
    assert!(
        spills.is_empty(),
        "a served read is not a spill: {spills:?}"
    );

    // Older than the 1s budget but inside the staleness gate: the probe is
    // late, the replica is fine.
    db.fence()
        .force_open_for_tests_at(chrono::Utc::now(), Instant::now() - Duration::from_secs(2));
    db.count_events_routed(query.scope(), "spill_cause", &query)
        .await
        .expect("writer answers a late-heartbeat read");
    let (routes, spills) = step();
    assert_eq!(routes.get(&writer("stale")), Some(&1), "{routes:?}");
    assert_eq!(
        spills,
        [("heartbeat_stale".to_owned(), 1)].into(),
        "a late heartbeat must be its own spill reason"
    );

    // Past the staleness gate: no live heartbeat proof at all.
    db.fence().force_open_for_tests_at(
        chrono::Utc::now(),
        Instant::now() - replica_fence::FENCE_STALENESS - Duration::from_secs(1),
    );
    db.count_events_routed(query.scope(), "spill_cause", &query)
        .await
        .expect("writer answers a missing-heartbeat read");
    let (routes, spills) = step();
    assert_eq!(routes.get(&writer("uninitialized")), Some(&1), "{routes:?}");
    assert_eq!(spills, [("heartbeat_missing".to_owned(), 1)].into());

    // A disabled bounded arm is configuration, not a spill.
    db.set_replica_read_max_age_for_tests(None);
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.count_events_routed(query.scope(), "spill_cause", &query)
        .await
        .expect("writer answers with routing disabled");
    let (routes, spills) = step();
    assert_eq!(routes.get(&writer("disabled")), Some(&1), "{routes:?}");
    assert!(
        spills.is_empty(),
        "disabled routing is not a spill: {spills:?}"
    );
}

/// The reader pool retires connections at jittered points on release, as the
/// writer pool does. A cohort warmed in a burst that then serves a trickle
/// of reads retires across the jitter window, not in one reaper pass, and
/// the floor holds. Built through [`Db::connect_read_pool`], so
/// `max_lifetime_secs`, `max_lifetime_jitter_secs` and `read_min_connections`
/// reach the reader hook from `DbConfig`.
///
/// Mutation oracles: dropping the reader hook's early `Ok(false)` leaves the
/// cohort to sqlx's reaper, which closes it in one pass (the spread
/// assertion fails). Dropping its `retire_on_release` call leaves
/// `buzz_db_pool_lifetime_retired_total{pool_role="reader"}` at zero. A
/// retiring release closes before `reader_release_check` runs, so it never
/// counts a `buzz_db_reader_release_closed_total` close. Every session here
/// is healthy, so that assertion alone cannot tell whether retirement runs
/// before the release check; see
/// `retiring_reader_release_skips_the_release_check`.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn reader_trickle_cycles_idle_cohort_through_jittered_retirement() {
    const MAX: u32 = 12;
    const FLOOR: u32 = 3;
    let scratch = ScratchDb::create(&crate::test_support::database_url(), "reader_cohort").await;
    let config = DbConfig {
        max_lifetime_secs: 4,
        max_lifetime_jitter_secs: 3,
        read_min_connections: Some(FLOOR),
        ..DbConfig::default()
    };
    let read_pool =
        Db::connect_read_pool(&config, scratch.url(), MAX).expect("production reader pool");
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    // Held for the whole test: sqlx runs the release hook in tasks spawned
    // on this (current-thread) runtime.
    let _guard = metrics::set_default_local_recorder(&recorder);

    // Burst-warm the whole cohort. Each acquire has the production 150ms
    // reader budget, which a cold dial on a loaded test host can miss, so
    // retry until every slot is held instead of failing on one slow dial.
    let warm_deadline = Instant::now() + Duration::from_secs(30);
    let mut held = Vec::new();
    while held.len() < MAX as usize {
        assert!(
            Instant::now() < warm_deadline,
            "could not warm the reader cohort; held {}",
            held.len()
        );
        if let Ok(mut conn) = read_pool.acquire().await {
            sqlx::query("SELECT 1").execute(&mut *conn).await.unwrap();
            held.push(conn);
        }
    }
    drop(held);

    let started = Instant::now();
    let mut previous = read_pool.size();
    let mut drops = Vec::new();
    while started.elapsed() < Duration::from_secs(6) {
        // One short read every 20ms: far below the pool's capacity.
        sqlx::query("SELECT 1").execute(&read_pool).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let size = read_pool.size();
        if size < previous {
            drops.push(started.elapsed());
        }
        previous = size;
    }
    eprintln!("reader idle cohort: retirement samples at {drops:?}");
    assert!(
        drops.len() >= 3,
        "the reader cohort must retire over several releases, got {drops:?}"
    );
    // Retirement points are random, so a valid run can cluster: assert a
    // spread well above one reaper pass, not a share of the 3s window.
    let span = drops[drops.len() - 1] - drops[0];
    assert!(
        span >= Duration::from_millis(500),
        "reader retirements must spread beyond one reaper pass, got {drops:?}"
    );
    await_idle_floor(&read_pool, FLOOR).await;

    let snapshot = snapshotter.snapshot().into_vec();
    let counter = |name: &str, label: Option<(&str, &str)>| -> u64 {
        snapshot
            .iter()
            .filter_map(|(key, _, _, value)| {
                let DebugValue::Counter(n) = value else {
                    return None;
                };
                let key = key.key();
                let labelled =
                    label.is_none_or(|(k, v)| key.labels().any(|l| l.key() == k && l.value() == v));
                (key.name() == name && labelled).then_some(*n)
            })
            .sum()
    };
    let retired = counter(
        "buzz_db_pool_lifetime_retired_total",
        Some(("pool_role", "reader")),
    );
    assert!(
        retired >= 3,
        "reader retirements must be counted by pool_role=reader, got {retired}"
    );
    assert_eq!(
        counter("buzz_db_reader_release_closed_total", None),
        0,
        "a retiring release must close before the release check runs"
    );

    read_pool.close().await;
}

/// Reader-pool counters keyed by `(name, reason)`, summed over every drained
/// snapshot taken so far.
fn accumulate_counters(
    snapshotter: &Snapshotter,
    totals: &mut std::collections::HashMap<(String, String), u64>,
) {
    for ((name, _, reason), n) in drain_counters(snapshotter) {
        *totals.entry((name, reason)).or_default() += n;
    }
}

/// Wait until none of `pids` is still a backend, so every release hook that
/// closes those connections has finished and emitted its counters.
async fn wait_for_backends_gone(url: &str, pids: &[i32]) {
    use sqlx::Connection as _;
    let mut observer = sqlx::PgConnection::connect(url)
        .await
        .expect("observer connection");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let live: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE pid = ANY($1)")
                .bind(pids)
                .fetch_one(&mut observer)
                .await
                .expect("count cohort backends");
        if live == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{live} cohort connections were released but never closed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    observer.close().await.expect("close observer");
}

/// Acquire a reader connection, retrying the production 150ms budget, which
/// a cold dial on a loaded test host can miss.
async fn acquire_reader(pool: &PgPool) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(conn) = pool.acquire().await {
            return conn;
        }
        assert!(
            Instant::now() < deadline,
            "could not acquire a reader connection"
        );
    }
}

/// A reader connection past its retirement point closes before the release
/// check runs. Each connection here is released inside an open transaction,
/// which the check would close as `open_transaction`; a retiring release
/// must instead close it as a lifetime retirement without running the check.
/// The control pool, with jitter off, shows the check does catch such a
/// session.
///
/// Mutation oracles: running the check before the retirement decision
/// counts every connection as `open_transaction` and none as retired;
/// running both counts each retiring connection twice.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn retiring_reader_release_skips_the_release_check() {
    const COHORT: u32 = 8;
    const RETIRED: &str = "buzz_db_pool_lifetime_retired_total";
    const CLOSED: &str = "buzz_db_reader_release_closed_total";
    let scratch =
        ScratchDb::create(&crate::test_support::database_url(), "reader_retire_order").await;
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    // Held for the whole test: sqlx runs the release hook in tasks spawned
    // on this (current-thread) runtime.
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut totals = std::collections::HashMap::new();
    let settle = |totals: &std::collections::HashMap<(String, String), u64>, want: u64| {
        let retired = totals
            .get(&(RETIRED.to_owned(), String::new()))
            .copied()
            .unwrap_or(0);
        let open = totals
            .get(&(CLOSED.to_owned(), "open_transaction".to_owned()))
            .copied()
            .unwrap_or(0);
        (retired, open, retired + open >= want)
    };

    // Control: with jitter off nothing retires early, so the release check
    // sees the open transaction and closes the connection.
    let control_config = DbConfig {
        max_lifetime_secs: 300,
        max_lifetime_jitter_secs: 0,
        read_min_connections: Some(1),
        ..DbConfig::default()
    };
    let control =
        Db::connect_read_pool(&control_config, scratch.url(), 2).expect("control reader pool");
    let mut conn = acquire_reader(&control).await;
    sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut *conn)
        .await
        .expect("begin on the control connection");
    drop(conn);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        accumulate_counters(&snapshotter, &mut totals);
        let (retired, open, settled) = settle(&totals, 1);
        if settled {
            assert_eq!(
                (retired, open),
                (0, 1),
                "the release check must close a session left in a transaction"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the control release never finished"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    control.close().await;
    totals.clear();

    // Jitter equal to the lifetime puts retirement points anywhere in
    // [0, 10s). Released at an age of about 8s, each connection is past its
    // point with probability 0.8 (all eight miss with probability 0.2^8),
    // and still under the 10s ceiling sqlx enforces before the hook runs.
    let config = DbConfig {
        max_lifetime_secs: 10,
        max_lifetime_jitter_secs: 10,
        read_min_connections: Some(1),
        ..DbConfig::default()
    };
    let read_pool =
        Db::connect_read_pool(&config, scratch.url(), COHORT).expect("production reader pool");
    let mut held = Vec::new();
    for _ in 0..COHORT {
        held.push(acquire_reader(&read_pool).await);
    }
    let warmed = Instant::now();
    tokio::time::sleep(Duration::from_secs(8)).await;
    let mut pids = Vec::new();
    for conn in &mut held {
        pids.push(
            sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
                .fetch_one(&mut **conn)
                .await
                .expect("cohort backend pid"),
        );
        sqlx::query("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut **conn)
            .await
            .expect("begin on a cohort connection");
    }
    assert!(
        warmed.elapsed() < Duration::from_millis(9_500),
        "the host stalled past the lifetime ceiling; ages are no longer under 10s"
    );
    drop(held);

    // Every cohort connection closes on release, by retirement or by the
    // check, so its backend exits only after its hook has counted it. Wait
    // for all eight before the final snapshot rather than stopping at a sum
    // that a double-counting release could reach early.
    wait_for_backends_gone(scratch.url(), &pids).await;
    accumulate_counters(&snapshotter, &mut totals);
    let (retired, open, _) = settle(&totals, u64::from(COHORT));
    assert!(retired >= 1, "no connection retired; got {totals:?}");
    assert_eq!(
        retired + open,
        u64::from(COHORT),
        "each release must either retire or run the check, never both; got {totals:?}"
    );

    read_pool.close().await;
}

/// With the real heartbeat probe running, a live-history read confirmed now
/// waits for the next beat and reads the replica.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn live_history_reads_the_replica_on_the_next_real_beat() {
    let (db, _scratch) = same_db_reader("live_p", 5).await;
    db.read_pool_boot_ping_for_tests().await;
    assert!(db.spawn_fence_probe(), "a reader is configured");
    // Let the probe replace the forced entry with real, epoch-bound beats.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        live_history_routes(&db, std::time::Instant::now()).await,
        only("replica", "sent_since"),
        "the next beat after the confirm proves the replica complete"
    );
}

struct SqlCountingProxy {
    port: u16,
    counts: std::sync::Arc<std::sync::Mutex<SqlWireCounts>>,
}

#[derive(Default, Debug, Clone)]
struct SqlWireCounts {
    total_sql: u64,
    begin: u64,
    heartbeat: u64,
    savepoint: u64,
    rollback_savepoint: u64,
    release_savepoint: u64,
    rollback: u64,
    release_check: u64,
    events_select: u64,
    other_sql: u64,
    wire_rtts: u64,
    bare_syncs: u64,
}

impl SqlWireCounts {
    fn record_sql(&mut self, sql: &str) {
        self.total_sql += 1;
        let trimmed = sql.trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("BEGIN") {
            self.begin += 1;
        } else if upper.starts_with("SAVEPOINT") {
            self.savepoint += 1;
        } else if upper.starts_with("ROLLBACK TO SAVEPOINT") {
            self.rollback_savepoint += 1;
        } else if upper.starts_with("RELEASE SAVEPOINT") {
            self.release_savepoint += 1;
        } else if upper == "ROLLBACK" || upper.starts_with("ROLLBACK;") {
            self.rollback += 1;
        } else if trimmed.contains("replica_heartbeat") {
            self.heartbeat += 1;
        } else if trimmed.contains("transaction_isolation")
            && trimmed.contains("default_transaction_isolation")
        {
            self.release_check += 1;
        } else if trimmed.contains("FROM events") {
            self.events_select += 1;
        } else {
            self.other_sql += 1;
        }
    }
}

impl SqlCountingProxy {
    async fn spawn(upstream_host: String, upstream_port: u16) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind counting proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        let counts = std::sync::Arc::new(std::sync::Mutex::new(SqlWireCounts::default()));
        let task_counts = counts.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let host = upstream_host.clone();
                let counts = task_counts.clone();
                tokio::spawn(async move {
                    let Ok(upstream) = tokio::net::TcpStream::connect((host, upstream_port)).await
                    else {
                        return;
                    };
                    let _ = client.set_nodelay(true);
                    let _ = upstream.set_nodelay(true);
                    let (mut cr, mut cw) = client.into_split();
                    let (mut ur, mut uw) = upstream.into_split();
                    // Queries and Syncs the server has not yet answered with
                    // ReadyForQuery. A Query or Sync sent while this is zero
                    // starts a new round trip; one sent while it is non-zero was
                    // pipelined.
                    let awaiting_ready = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                    let server_awaiting_ready = awaiting_ready.clone();
                    let s2c = tokio::spawn(async move {
                        use std::sync::atomic::Ordering;
                        let mut buf = Vec::<u8>::new();
                        let mut chunk = [0u8; 8192];
                        let mut startup_done = false;
                        while let Ok(n) = ur.read(&mut chunk).await {
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            loop {
                                // Untyped single-byte 'N' refuses an SSLRequest or
                                // GSSENCRequest before the first typed message.
                                if !startup_done {
                                    match buf.first() {
                                        Some(b'N') => {
                                            buf.drain(..1);
                                            continue;
                                        }
                                        Some(_) => startup_done = true,
                                        None => break,
                                    }
                                }
                                if buf.len() < 5 {
                                    break;
                                }
                                let len =
                                    u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                                let total = 1 + len;
                                if buf.len() < total {
                                    break;
                                }
                                if buf[0] == b'Z' {
                                    let _ = server_awaiting_ready.fetch_update(
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                        |pending| Some(pending.saturating_sub(1)),
                                    );
                                }
                                buf.drain(..total);
                            }
                            // Forward only after recording ReadyForQuery, so the
                            // client cannot answer before the count drops.
                            if cw.write_all(&chunk[..n]).await.is_err() {
                                break;
                            }
                        }
                    });
                    let mut buf = Vec::<u8>::new();
                    let mut chunk = [0u8; 8192];
                    let mut startup_done = false;
                    let mut stmts = std::collections::HashMap::<String, String>::new();
                    let mut portals = std::collections::HashMap::<String, String>::new();
                    let mut executed_since_sync = false;
                    while let Ok(n) = cr.read(&mut chunk).await {
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        loop {
                            if !startup_done {
                                if buf.len() < 8 {
                                    break;
                                }
                                let len =
                                    u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                                if buf.len() < len {
                                    break;
                                }
                                let code = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                                buf.drain(..len);
                                // 80877103 = SSLRequest, 80877104 = GSSENCRequest;
                                // real StartupMessage has protocol 196608 (3.0).
                                if code == 196_608 {
                                    startup_done = true;
                                }
                                continue;
                            }
                            if buf.len() < 5 {
                                break;
                            }
                            let tag = buf[0];
                            let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                            let total = 1 + len;
                            if buf.len() < total {
                                break;
                            }
                            let payload = &buf[5..total];
                            match tag {
                                b'Q' => {
                                    if let Some(end) = payload.iter().position(|&b| b == 0) {
                                        if let Ok(sql) = std::str::from_utf8(&payload[..end]) {
                                            counts.lock().unwrap().record_sql(sql);
                                        }
                                    }
                                    let mut c = counts.lock().unwrap();
                                    if awaiting_ready
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                        == 0
                                    {
                                        c.wire_rtts += 1;
                                    }
                                    executed_since_sync = false;
                                }
                                b'P' => {
                                    if let Some(n1) = payload.iter().position(|&b| b == 0) {
                                        let name =
                                            String::from_utf8_lossy(&payload[..n1]).into_owned();
                                        let rest = &payload[n1 + 1..];
                                        if let Some(n2) = rest.iter().position(|&b| b == 0) {
                                            let sql =
                                                String::from_utf8_lossy(&rest[..n2]).into_owned();
                                            stmts.insert(name, sql);
                                        }
                                    }
                                }
                                b'B' => {
                                    if let Some(n1) = payload.iter().position(|&b| b == 0) {
                                        let portal =
                                            String::from_utf8_lossy(&payload[..n1]).into_owned();
                                        let rest = &payload[n1 + 1..];
                                        if let Some(n2) = rest.iter().position(|&b| b == 0) {
                                            let stmt =
                                                String::from_utf8_lossy(&rest[..n2]).into_owned();
                                            portals.insert(portal, stmt);
                                        }
                                    }
                                }
                                b'E' => {
                                    if let Some(n1) = payload.iter().position(|&b| b == 0) {
                                        let portal =
                                            String::from_utf8_lossy(&payload[..n1]).into_owned();
                                        if let Some(stmt) = portals.get(&portal) {
                                            if let Some(sql) = stmts.get(stmt) {
                                                counts.lock().unwrap().record_sql(sql);
                                            }
                                        }
                                    }
                                    executed_since_sync = true;
                                }
                                b'S' => {
                                    let mut c = counts.lock().unwrap();
                                    if awaiting_ready
                                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                        == 0
                                    {
                                        c.wire_rtts += 1;
                                        if !executed_since_sync {
                                            c.bare_syncs += 1;
                                        }
                                    }
                                    executed_since_sync = false;
                                }
                                _ => {}
                            }
                            buf.drain(..total);
                        }
                        // Count before forwarding, so the server's ReadyForQuery
                        // cannot arrive ahead of the increment.
                        if uw.write_all(&chunk[..n]).await.is_err() {
                            break;
                        }
                    }
                    s2c.abort();
                });
            }
        });
        Self { port, counts }
    }

    fn reset(&self) {
        *self.counts.lock().unwrap() = SqlWireCounts::default();
    }

    fn snapshot(&self) -> SqlWireCounts {
        self.counts.lock().unwrap().clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn bench_proved_reader_500_queries() {
    const QUERIES: usize = 500;
    let (writer, scratch) = ScratchDb::migrated(&admin_url().await, "bench_rr").await;
    let community_uuid = Uuid::new_v4();
    let community = CommunityId::from_uuid(community_uuid);
    let channel = Uuid::new_v4();
    let keys = nostr::Keys::generate();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community_uuid)
        .bind(format!("bench-{}.example", community_uuid.simple()))
        .execute(&writer)
        .await
        .expect("insert community");
    crate::channel::create_channel_with_id(
        &writer,
        community,
        channel,
        "bench-ch",
        crate::channel::ChannelType::Stream,
        crate::channel::ChannelVisibility::Open,
        None,
        keys.public_key().to_bytes().as_slice(),
        None,
        &[],
    )
    .await
    .expect("insert channel");

    let now = nostr::Timestamp::now().as_secs();
    for i in 0..50u64 {
        let ev = nostr::EventBuilder::new(nostr::Kind::Custom(9), format!("bench msg {i}"))
            .custom_created_at(nostr::Timestamp::from(now - (60 - i)))
            .tag(nostr::Tag::custom(
                nostr::TagKind::SingleLetter(nostr::SingleLetterTag::lowercase(nostr::Alphabet::H)),
                vec![channel.to_string()],
            ))
            .sign_with_keys(&keys)
            .expect("sign");
        let id = ev.id.to_bytes().to_vec();
        let pubkey = ev.pubkey.to_bytes().to_vec();
        let sig = ev.sig.as_ref().to_vec();
        let tags = serde_json::to_value(&ev.tags).expect("tags");
        let created_at =
            chrono::DateTime::<chrono::Utc>::from_timestamp(ev.created_at.as_secs() as i64, 0)
                .expect("ts");
        sqlx::query(
            "INSERT INTO events (id, community_id, pubkey, created_at, kind, tags, content, sig, channel_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&id)
        .bind(community_uuid)
        .bind(&pubkey)
        .bind(created_at)
        .bind(i32::from(ev.kind.as_u16()))
        .bind(&tags)
        .bind(&ev.content)
        .bind(&sig)
        .bind(channel)
        .execute(&writer)
        .await
        .expect("insert event");
    }

    let writer_options = writer.connect_options();
    let proxy = SqlCountingProxy::spawn(
        writer_options.get_host().to_owned(),
        writer_options.get_port(),
    )
    .await;
    let proxied_read_pool = Db::read_pool_options(1).connect_lazy_with(Db::reader_connect_options(
        (*writer_options).clone().host("127.0.0.1").port(proxy.port),
    ));
    let mut proxied_db = Db::from_pools(writer.clone(), proxied_read_pool.clone());
    proxied_db.fence().force_open_for_tests(chrono::Utc::now());
    proxied_db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(60)));
    proxied_db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&proxied_read_pool, 1).await;

    let mut q = EventQuery::for_community(community);
    q.channel_id = Some(channel);
    q.kinds = Some(vec![9]);
    q.limit = Some(20);

    for _ in 0..5 {
        let rows = proxied_db
            .query_events_routed(q.scope(), "bench_warm", &q)
            .await
            .expect("warm query");
        assert_eq!(rows.len(), 20);
    }
    await_idle_floor(&proxied_read_pool, 1).await;
    proxy.reset();

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let guard = metrics::set_default_local_recorder(&recorder);
    for _ in 0..100 {
        let rows = proxied_db
            .query_events_routed(q.scope(), "bench_wire", &q)
            .await
            .expect("proxied query");
        assert_eq!(rows.len(), 20);
    }
    await_idle_floor(&proxied_read_pool, 1).await;
    drop(guard);
    let routes = route_reasons(&snapshotter);
    assert_eq!(
        routes.get(&("replica".to_owned(), "fresh".to_owned())),
        Some(&100),
        "all 100 proxied queries must route to replica: {routes:?}"
    );
    let wire = proxy.snapshot();
    proxied_read_pool.close().await;

    let direct_read_pool = Db::read_pool_options(4)
        .connect_lazy_with(Db::reader_connect_options((*writer_options).clone()));
    let mut direct_db = Db::from_pools(writer.clone(), direct_read_pool.clone());
    direct_db.fence().force_open_for_tests(chrono::Utc::now());
    direct_db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(60)));
    direct_db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&direct_read_pool, 1).await;
    for _ in 0..10 {
        let rows = direct_db
            .query_events_routed(q.scope(), "bench_direct_warm", &q)
            .await
            .expect("direct warm");
        assert_eq!(rows.len(), 20);
    }
    await_idle_floor(&direct_read_pool, direct_read_pool.size()).await;

    let _ = sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(&writer)
        .await;
    let stat_before: (i64, i64) = sqlx::query_as(
        "SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = $1",
    )
    .bind(scratch.name())
    .fetch_one(&writer)
    .await
    .expect("pg_stat_database before");

    let mut latencies_us = Vec::with_capacity(QUERIES);
    let started = Instant::now();
    for _ in 0..QUERIES {
        let t0 = Instant::now();
        let rows = direct_db
            .query_events_routed(q.scope(), "bench_direct", &q)
            .await
            .expect("direct query");
        latencies_us.push(t0.elapsed().as_micros() as u64);
        assert_eq!(rows.len(), 20);
    }
    let total_elapsed = started.elapsed();
    await_idle_floor(&direct_read_pool, direct_read_pool.size()).await;
    // Closing the reader pool forces Postgres backends to flush their
    // pg_stat_database transaction counters before we sample stat_after.
    direct_read_pool.close().await;

    let _ = sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(&writer)
        .await;
    let stat_after: (i64, i64) = sqlx::query_as(
        "SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = $1",
    )
    .bind(scratch.name())
    .fetch_one(&writer)
    .await
    .expect("pg_stat_database after");

    latencies_us.sort_unstable();
    let p50 = latencies_us[QUERIES / 2];
    let p95 = latencies_us[(QUERIES * 95) / 100];
    let p99 = latencies_us[(QUERIES * 99) / 100];
    let mean_us = latencies_us.iter().sum::<u64>() as f64 / QUERIES as f64;
    let qps = QUERIES as f64 / total_elapsed.as_secs_f64();

    eprintln!(
        "\n=== REPLICA READ BENCHMARK ({QUERIES} direct queries + 100 wire-counted queries) ===\n\
         Wire counts per read (over 100 reads):\n\
           total_sql/read          = {:.2} (total={})\n\
           wire_rtts/read          = {:.2} (total={}, bare_syncs={})\n\
           begin/read              = {:.2}\n\
           heartbeat/read          = {:.2}\n\
           savepoint/read          = {:.2}\n\
           events_select/read      = {:.2}\n\
           rollback_savepoint/read = {:.2}\n\
           release_savepoint/read  = {:.2}\n\
           rollback/read           = {:.2}\n\
           release_check/read      = {:.2}\n\
           other_sql/read          = {:.2}\n\
         pg_stat_database delta over {QUERIES} direct reads:\n\
           xact_commit_delta       = {}\n\
           xact_rollback_delta     = {}\n\
         Direct latency ({QUERIES} reads):\n\
           total_ms = {:.2} ms | qps = {:.1} | mean = {:.1} us | p50 = {} us | p95 = {} us | p99 = {} us\n",
        wire.total_sql as f64 / 100.0,
        wire.total_sql,
        wire.wire_rtts as f64 / 100.0,
        wire.wire_rtts,
        wire.bare_syncs,
        wire.begin as f64 / 100.0,
        wire.heartbeat as f64 / 100.0,
        wire.savepoint as f64 / 100.0,
        wire.events_select as f64 / 100.0,
        wire.rollback_savepoint as f64 / 100.0,
        wire.release_savepoint as f64 / 100.0,
        wire.rollback as f64 / 100.0,
        wire.release_check as f64 / 100.0,
        wire.other_sql as f64 / 100.0,
        stat_after.0 - stat_before.0,
        stat_after.1 - stat_before.1,
        total_elapsed.as_secs_f64() * 1000.0,
        qps,
        mean_us,
        p50,
        p95,
        p99,
    );

    assert_eq!(wire.savepoint, 0, "must emit zero SAVEPOINT statements");
    assert_eq!(
        wire.rollback_savepoint, 0,
        "must emit zero ROLLBACK TO SAVEPOINT statements"
    );
    assert_eq!(
        wire.release_savepoint, 0,
        "must emit zero RELEASE SAVEPOINT statements"
    );
    assert_eq!(
        wire.release_check, 0,
        "clean proved_reader returns must skip reader_release_check"
    );
    assert_eq!(
        wire.total_sql, 400,
        "100 reads must execute exactly 400 SQL statements (4/read), got {wire:?}"
    );
    assert_eq!(
        wire.wire_rtts, 400,
        "100 reads must execute exactly 400 wire RTTs (4/read), got {wire:?}"
    );

    writer.close().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn dirty_reader_session_is_caught_and_evicted_by_release_check() {
    let scratch = ScratchDb::create(&crate::test_support::database_url(), "dirty_reader_chk").await;
    let config = DbConfig {
        max_lifetime_secs: 300,
        max_lifetime_jitter_secs: 0,
        read_min_connections: Some(1),
        ..DbConfig::default()
    };
    let read_pool = Db::connect_read_pool(&config, scratch.url(), 1).expect("reader pool");

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    for (label, dirty_sql) in [
        ("leaked open tx", "BEGIN ISOLATION LEVEL REPEATABLE READ"),
        (
            "leaked session characteristics",
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        ),
    ] {
        let mut conn = acquire_reader(&read_pool).await;
        let dirty_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await
            .expect("dirty pid");
        sqlx::query(dirty_sql)
            .execute(&mut *conn)
            .await
            .expect(label);
        drop(conn);

        wait_for_backends_gone(scratch.url(), &[dirty_pid]).await;
        let closes = release_closes(&snapshotter);
        assert_eq!(
            closes.get("open_transaction"),
            Some(&1),
            "{label}: reader_release_check must evict dirty session; got {closes:?}"
        );

        let mut fresh = acquire_reader(&read_pool).await;
        let fresh_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *fresh)
            .await
            .expect("fresh pid");
        assert_ne!(
            fresh_pid, dirty_pid,
            "{label}: dirty backend must not be reused"
        );
        let iso: String = sqlx::query_scalar("SHOW default_transaction_isolation")
            .fetch_one(&mut *fresh)
            .await
            .expect("fresh isolation");
        assert_eq!(iso, "read committed", "{label}: fresh session isolation");
        drop(fresh);
        await_idle_floor(&read_pool, 1).await;
    }

    read_pool.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn proved_reader_enforces_read_deadline_across_one_shot_split_passes() {
    use sqlx::Row as _;
    let (writer, scratch) = ScratchDb::migrated(&admin_url().await, "rr_deadline").await;
    let writer_options = writer.connect_options();
    let proxy = SqlCountingProxy::spawn(
        writer_options.get_host().to_owned(),
        writer_options.get_port(),
    )
    .await;
    let read_pool = Db::read_pool_options(1).connect_lazy_with(Db::reader_connect_options(
        (*writer_options).clone().host("127.0.0.1").port(proxy.port),
    ));
    let mut db = Db::from_pools(writer.clone(), read_pool.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(60)));
    db.read_pool_boot_ping_for_tests().await;
    await_idle_floor(&read_pool, 1).await;

    let mut conn = acquire_reader(&read_pool).await;
    let session_timeout: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut *conn)
        .await
        .expect("show reader statement_timeout");
    assert_eq!(
        session_timeout,
        crate::event::READ_STATEMENT_TIMEOUT,
        "reader pool must install READ_STATEMENT_TIMEOUT at connect"
    );

    let mut tx = crate::runtime::history_reads::ReaderTx::begin(
        conn,
        Some(sqlx::SqlStr::from_static(
            "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        )),
    )
    .await
    .expect("begin reader tx");
    sqlx::query("SET LOCAL statement_timeout = '50ms'")
        .execute(&mut *tx)
        .await
        .expect("set tight timeout");
    let err = crate::event::fetch_with_read_deadline(
        &mut tx,
        sqlx::query("SELECT pg_sleep(2)"),
        crate::event::ReadDeadline::SessionOneShot,
    )
    .await
    .expect_err("slow query must be cancelled by statement_timeout");
    assert!(
        err.is_statement_cancelled(),
        "expected SQLSTATE 57014 query_canceled, got {err}"
    );
    drop(tx);
    await_idle_floor(&read_pool, 1).await;

    let conn2 = acquire_reader(&read_pool).await;
    let mut tx2 = crate::runtime::history_reads::ReaderTx::begin(
        conn2,
        Some(sqlx::SqlStr::from_static(
            "BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        )),
    )
    .await
    .expect("begin reader tx2");
    proxy.reset();
    let mut read =
        crate::event::ReadTransaction::begin(&mut tx2, crate::event::ReadDeadline::SessionOneShot)
            .await
            .expect("begin borrowed read");
    let timeout_ms = || {
        sqlx::query(
            "SELECT (EXTRACT(EPOCH FROM current_setting('statement_timeout')::interval) \
             * 1000)::float8",
        )
    };
    let full = crate::event::READ_DEADLINE.as_millis() as f64;
    let first: f64 = read.fetch(timeout_ms()).await.expect("pass 1")[0].get(0);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let second: f64 = read.fetch(timeout_ms()).await.expect("pass 2")[0].get(0);
    let passes_wire = proxy.snapshot();
    assert_eq!(
        passes_wire.savepoint, 0,
        "SessionOneShot must borrow outer tx without a savepoint"
    );
    proxy.reset();
    read.finish().await.expect("finish borrowed read");
    let finish_wire = proxy.snapshot();
    assert_eq!(
        finish_wire.total_sql, 0,
        "Borrowed::finish must be a no-op without a restore round-trip, got {finish_wire:?}"
    );
    assert_eq!(first, full, "pass 1 runs under full session deadline");
    assert!(
        (1.0..full).contains(&second),
        "pass 2 must tighten to remaining budget, got {second} ms"
    );
    tx2.mark_clean();
    drop(tx2);
    await_idle_floor(&read_pool, 1).await;

    let mut conn3 = acquire_reader(&read_pool).await;
    let after_rollback: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&mut *conn3)
        .await
        .expect("timeout on next checkout");
    assert_eq!(
        after_rollback,
        crate::event::READ_STATEMENT_TIMEOUT,
        "ROLLBACK must discard SET LOCAL statement_timeout before next checkout"
    );
    drop(conn3);
    await_idle_floor(&read_pool, 1).await;

    read_pool.close().await;
    writer.close().await;
    drop(scratch);
}
