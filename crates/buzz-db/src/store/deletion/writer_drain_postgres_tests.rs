//! The writer drain: a deletion waits, on the database, for every transaction
//! that began before the fence, and no admitted transaction can outlive its
//! bounds.
//!
//! Each test names the guard whose removal turns it red.
//!
//! The drain counts every open transaction in the database, so the tests that
//! assert those counts need the database of their own that the Postgres lane
//! gives each test process; run alone against a shared database, other tests'
//! sessions are counted too.

use std::sync::Arc;
use std::time::Duration;

use super::postgres_tests::{inventoried_request, store};
use super::*;
use crate::deletion::test_hooks;
use sqlx::postgres::PgPoolOptions;

/// A request that has been approved and claimed, with its community.
async fn claimed(db: &Db, store: &DeletionStore) -> (DeletionRequest, LeaseToken) {
    let (request, _) = inventoried_request(db, store).await;
    store
        .approve(request.id, "approver", None)
        .await
        .expect("approve");
    let claim = store
        .claim_specific(request.id, "executor", DEFAULT_LEASE_DURATION)
        .await
        .expect("claim")
        .expect("won claim");
    (request, claim.lease)
}

/// Quiesce and fence, returning the fenced token.
async fn fence(store: &DeletionStore, lease: &LeaseToken) -> LeaseToken {
    store.begin_quiescing(lease).await.expect("quiesce");
    let generation = store.fence(lease).await.expect("fence");
    LeaseToken {
        fence_generation: Some(generation),
        ..lease.clone()
    }
}

async fn backend_pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
        .expect("backend pid")
}

/// Poll until the condition holds, for at most `$secs` seconds.
macro_rules! wait_until {
    ($secs:expr, $what:expr, $cond:expr) => {
        tokio::time::timeout(Duration::from_secs($secs), async {
            loop {
                if $cond {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {}", $what))
    };
}

/// A writer admitted before the flip, blocked on a lock (so its session is
/// active, not idle), holds the drain open until it ends. Enumeration is
/// refused while it is open.
///
/// Mutation oracle: delete the `pg_stat_activity` check from
/// `pre_fence_writers_on` (or from `mark_drained`) → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_blocked_on_a_lock_holds_the_drain_open() {
    let (db, store) = store().await;
    let (request, lease) = claimed(&db, &store).await;
    let scope = crate::WriteScope::Community(request.community_id);

    // A holder of an advisory lock the writer will wait on.
    let key = i64::from_be_bytes(Uuid::new_v4().as_bytes()[..8].try_into().expect("8 bytes"));
    let mut holder = db.pool.acquire().await.expect("holder connection");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("hold lock");

    let mut writer = db
        .begin_event_write_transaction(scope)
        .await
        .expect("admit writer");
    let writer_pid = backend_pid(writer.conn()).await;
    let blocked = tokio::spawn(async move {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(writer.conn())
            .await
            .expect("lock acquired once the holder lets go");
        writer
    });
    wait_until!(
        5,
        "the writer to wait on the lock",
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND state = 'active' \
             AND wait_event_type = 'Lock')",
        )
        .bind(writer_pid)
        .fetch_one(&db.pool)
        .await
        .expect("inspect writer")
    );

    let token = fence(&store, &lease).await;
    let cutoff = store.sample_drain_cutoff(&token).await.expect("cutoff");
    let writers = store.pre_fence_writers(&cutoff).await.expect("probe");
    assert!(!writers.is_drained(), "{writers:?}");
    assert_eq!(writers.open, 1);
    assert_eq!(writers.oldest.as_ref().map(|w| w.pid), Some(writer_pid));
    let refused = store
        .mark_drained(&token, &cutoff)
        .await
        .expect_err("enumeration must wait for the open writer");
    assert!(
        matches!(&refused, DbError::WritersNotDrained(message) if message.contains("open transaction")),
        "{refused:?}"
    );

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(&mut *holder)
        .await
        .expect("release lock");
    let writer = blocked.await.expect("join writer");
    writer.rollback().await.expect("writer ends");
    drop(holder);
    store
        .mark_drained_for_tests(&token)
        .await
        .expect("drained once the writer ended");
}

/// A transaction that begins after the fence transaction started but before it
/// committed is still waited for: the cutoff is sampled after the commit, not
/// taken from the fence transaction's `now()`.
///
/// Mutation oracle: use the fence checkpoint's `completed_at` as the cutoff
/// in `sample_drain_cutoff` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_writer_that_began_inside_the_fence_transaction_is_waited_for() {
    let (db, store) = store().await;
    let (request, lease) = claimed(&db, &store).await;
    store.begin_quiescing(&lease).await.expect("quiesce");

    // Hold the community row so the fence transaction starts and then waits.
    let mut holder = db.pool.begin().await.expect("begin holder");
    sqlx::query("SELECT id FROM communities WHERE id = $1 FOR NO KEY UPDATE")
        .bind(request.community_id.as_uuid())
        .execute(&mut *holder)
        .await
        .expect("hold the community row");
    let fencing = tokio::spawn({
        let store = store.clone();
        let lease = lease.clone();
        async move { store.fence(&lease).await }
    });
    // The fence transaction has begun and is waiting on the row.
    wait_until!(
        5,
        "the fence to wait on the community row",
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
             AND wait_event_type = 'Lock' AND query LIKE '%deletion_fence_generation%' \
             AND pid <> pg_backend_pid())",
        )
        .fetch_one(&db.pool)
        .await
        .expect("inspect fence")
    );

    // A writer begins now: after the fence transaction's start, before its
    // commit.
    let mut inside = db.pool.begin().await.expect("begin inside writer");
    let inside_pid = backend_pid(&mut inside).await;

    holder.commit().await.expect("release the community row");
    let generation = fencing.await.expect("join fence").expect("fence");
    let token = LeaseToken {
        fence_generation: Some(generation),
        ..lease
    };

    let cutoff = store.sample_drain_cutoff(&token).await.expect("cutoff");
    let fence_now: DateTime<Utc> = sqlx::query_scalar(
        "SELECT completed_at FROM community_deletion_checkpoints \
         WHERE request_id = $1 AND stage = 'approved' AND unit_key = $2",
    )
    .bind(token.request_id)
    .bind(FENCE_CHECKPOINT_UNIT)
    .fetch_one(&db.pool)
    .await
    .expect("fence checkpoint time");
    let writers = store.pre_fence_writers(&cutoff).await.expect("probe");
    let oldest = writers.oldest.clone().expect("the inside writer is open");
    assert_eq!(oldest.pid, inside_pid);
    assert!(
        oldest.xact_start > fence_now,
        "the writer began after the fence transaction's now(), which a cutoff taken from it would miss"
    );
    assert!(!writers.is_drained());

    inside.rollback().await.expect("writer ends");
    store.mark_drained_for_tests(&token).await.expect("drained");
}

/// An executor that crashes after the fence committed and resumes samples a
/// new cutoff and still waits for the writer from before the fence.
///
/// Mutation oracle: persist the cutoff, or return drained without sampling on
/// resume → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_resumed_executor_waits_for_a_writer_from_before_the_fence() {
    let (db, store) = store().await;
    let (request, lease) = claimed(&db, &store).await;
    let scope = crate::WriteScope::Community(request.community_id);
    let writer = db
        .begin_event_write_transaction(scope)
        .await
        .expect("admit writer");

    let token = fence(&store, &lease).await;
    let first = store.sample_drain_cutoff(&token).await.expect("cutoff");
    assert!(!store
        .pre_fence_writers(&first)
        .await
        .expect("probe")
        .is_drained());

    // The executor dies here. A new process has only the database.
    drop(store);
    let resumed = db.deletion_store();
    let second = resumed
        .sample_drain_cutoff(&token)
        .await
        .expect("new cutoff");
    assert!(second.at() > first.at(), "every attempt samples afresh");
    let writers = resumed.pre_fence_writers(&second).await.expect("probe");
    assert_eq!(writers.open, 1, "{writers:?}");
    assert!(resumed.mark_drained(&token, &second).await.is_err());

    writer.rollback().await.expect("writer ends");
    resumed
        .mark_drained_for_tests(&token)
        .await
        .expect("drained after the writer ended");
}

/// A session the probing role cannot read blocks the drain instead of being
/// skipped.
///
/// Mutation oracle: drop the `masked` count from `is_drained`, or filter the
/// probe by the probing role's own sessions → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_session_the_probe_role_cannot_see_blocks_the_drain() {
    let (db, store) = store().await;
    let (_request, lease) = claimed(&db, &store).await;
    let token = fence(&store, &lease).await;

    let role = format!("drain_probe_{}", Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE ROLE {role} NOLOGIN")))
        .execute(&db.pool)
        .await
        .expect("create the restricted role");

    // A writer under the test's own role, which the restricted role cannot read.
    let mut writer = db.pool.begin().await.expect("begin writer");
    sqlx::query("SELECT 1")
        .execute(&mut *writer)
        .await
        .expect("writer statement");

    let cutoff = store.sample_drain_cutoff(&token).await.expect("cutoff");
    let mut probe = db.pool.acquire().await.expect("probe connection");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
        .execute(&mut *probe)
        .await
        .expect("assume the restricted role");
    let masked = pre_fence_writers_on(&mut probe, &cutoff)
        .await
        .expect("probe as the restricted role");
    assert!(masked.masked >= 1, "{masked:?}");
    assert!(!masked.is_drained(), "{masked:?}");
    assert_eq!(masked.missing_privilege(), Some("pg_read_all_stats"));
    let refusal = masked.refusal();
    assert!(
        refusal.contains("pg_read_all_stats") && refusal.contains(&role),
        "the refusal names the privilege and the role: {refusal}"
    );

    // With the grant the same session is seen, and counted as an open writer.
    sqlx::query("RESET ROLE")
        .execute(&mut *probe)
        .await
        .expect("reset role");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "GRANT pg_read_all_stats TO {role}"
    )))
    .execute(&db.pool)
    .await
    .expect("grant");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET ROLE {role}")))
        .execute(&mut *probe)
        .await
        .expect("assume the granted role");
    let seen = pre_fence_writers_on(&mut probe, &cutoff)
        .await
        .expect("probe with the grant");
    assert_eq!(seen.masked, 0, "{seen:?}");
    assert!(seen.open >= 1, "{seen:?}");
    assert!(seen.reads_all_stats);

    sqlx::query("RESET ROLE")
        .execute(&mut *probe)
        .await
        .expect("reset role");
    drop(probe);
    writer.rollback().await.expect("writer ends");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP ROLE {role}")))
        .execute(&db.pool)
        .await
        .expect("drop role");
}

/// A stall between the final age check and `COMMIT` ends in Postgres closing
/// the session, so the insert rolls back. The bound is the one admission
/// installs, shortened for the test through the same statement.
///
/// Mutation oracle: delete `BOUND_IDLE_SQL` from `guard_community_write` → RED
/// (the session stays open and the wait times out).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stalled_audit_append_is_ended_by_postgres_and_rolls_back() {
    let (db, _store) = store().await;
    let (request, _) = inventoried_request(&db, &db.deletion_store()).await;
    let community = request.community_id;
    // A plain pool: no session idle timeout, as with `BUZZ_DB_IDLE_TXN_TIMEOUT_MS=0`.
    let plain = PgPoolOptions::new()
        .max_connections(2)
        .connect(&crate::test_support::database_url())
        .await
        .expect("connect plain pool");
    let audit = crate::audit_log::AuditLog::from_pool(plain.clone());

    let session_default: String = sqlx::query_scalar("SHOW idle_in_transaction_session_timeout")
        .fetch_one(&plain)
        .await
        .expect("session default");
    assert_eq!(session_default, "0", "the pool leaves the idle timeout off");

    let gate = Arc::new(tokio::sync::Notify::new());
    let append = tokio::spawn(test_hooks::with_idle_bound(
        Duration::from_secs(1),
        test_hooks::with_pause_before_commit(gate.clone(), async move {
            audit
                .append(community, |head| {
                    assert!(head.is_none());
                    Ok::<_, DbError>(crate::audit_log::AuditLogRow {
                        community_id: *community.as_uuid(),
                        seq: 1,
                        hash_version: 1,
                        hash: vec![1; 32],
                        prev_hash: None,
                        action: "event_created".into(),
                        actor_pubkey: None,
                        object_id: None,
                        detail: serde_json::json!({}),
                        created_at: Utc::now(),
                    })
                })
                .await
        }),
    ));

    // The append has inserted its row and is parked before COMMIT.
    let pid_query = "SELECT pid FROM pg_stat_activity WHERE datname = current_database() \
                     AND state = 'idle in transaction' AND query LIKE 'INSERT INTO audit_log%'";
    let mut pid: Option<i32> = None;
    wait_until!(10, "the append to park before COMMIT", {
        pid = sqlx::query_scalar(pid_query)
            .fetch_optional(&db.pool)
            .await
            .expect("find the parked append");
        pid.is_some()
    });
    let pid = pid.expect("parked pid");

    // Nobody sends COMMIT; Postgres ends the session on its own.
    wait_until!(
        10,
        "Postgres to end the idle session",
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1)"
        )
        .bind(pid)
        .fetch_one(&db.pool)
        .await
        .expect("look for the session")
    );

    gate.notify_one();
    let outcome = append.await.expect("join append");
    assert!(outcome.is_err(), "the commit lands on a closed session");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE community_id = $1")
        .bind(community.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("count audit rows");
    assert_eq!(rows, 0, "the stalled insert rolled back");
}

/// Admission sets the idle bound before the first idle period: the smaller of
/// its own bound and the session setting, and never "off".
///
/// Mutation oracle: bind the session value instead of the least, or skip the
/// `NULLIF` so a session `0` binds `0` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn admission_binds_the_smaller_idle_bound_and_never_zero() {
    let (db, store) = store().await;
    let (request, _) = inventoried_request(&db, &store).await;
    let bound = format!("{}s", WRITE_IDLE_BOUND.as_secs());
    for (session, expected) in [("0", "1min"), ("10min", "1min"), ("20s", "20s")] {
        let mut tx = db.pool.begin().await.expect("begin");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "SET LOCAL idle_in_transaction_session_timeout = '{session}'"
        )))
        .execute(&mut *tx)
        .await
        .expect("session setting");
        let _admission = guard_community_write(&mut tx, request.community_id)
            .await
            .expect("admit");
        let bound_now: String =
            sqlx::query_scalar("SELECT current_setting('idle_in_transaction_session_timeout')")
                .fetch_one(&mut *tx)
                .await
                .expect("read the bound");
        assert_eq!(bound_now, expected, "session {session}, bound {bound}");
        tx.rollback().await.expect("rollback");
    }
}

/// The age is checked after the channel TTL flush, as the last step before
/// COMMIT.
///
/// Mutation oracle: move the age check in `CommunityTx::commit` back before
/// the flush → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn community_commit_rechecks_the_age_after_the_flush() {
    let (db, store) = store().await;
    let (request, _) = inventoried_request(&db, &store).await;
    let scope = crate::WriteScope::Community(request.community_id);
    let mut tx = db
        .begin_event_write_transaction(scope)
        .await
        .expect("admit writer");
    sqlx::query(
        "INSERT INTO pubkey_allowlist (community_id, pubkey, added_by) VALUES ($1, $2, $3)",
    )
    .bind(request.community_id.as_uuid())
    .bind(vec![7_u8; 32])
    .bind(vec![9_u8; 32])
    .execute(tx.conn())
    .await
    .expect("insert");
    let late = test_hooks::with_age_after_flush(
        WRITE_TRANSACTION_LIMIT + Duration::from_secs(1),
        tx.commit(),
    )
    .await
    .expect_err("a transaction that outlived the limit during the flush is refused");
    assert!(
        matches!(late.driver(), Some(sqlx::Error::Io(io)) if io.kind() == std::io::ErrorKind::TimedOut),
        "{late:?}"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pubkey_allowlist WHERE community_id = $1")
            .bind(request.community_id.as_uuid())
            .fetch_one(&db.pool)
            .await
            .expect("count rows");
    assert_eq!(rows, 0);
}
