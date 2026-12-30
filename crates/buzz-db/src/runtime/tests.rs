use super::*;
use crate::test_support::ScratchDb;
use crate::{relay_members, thread, Scope};
use buzz_core::CommunityId;
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use sqlx::{Connection, PgPool};
use std::time::Instant;
use uuid::Uuid;

const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1 -- local test-only credentials

type ConnectionCounters = std::collections::BTreeMap<(String, String, Option<String>), u64>;

fn connection_counters(snapshotter: &Snapshotter) -> ConnectionCounters {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| {
            let metric_name = key.key().name();
            if ![
                "buzz_db_connection_step_started_total",
                "buzz_db_connection_step_attempts_total",
            ]
            .contains(&metric_name)
            {
                return None;
            }
            let DebugValue::Counter(value) = value else {
                panic!("{metric_name} must be a counter");
            };
            let labels = key
                .key()
                .labels()
                .map(|label| (label.key().to_owned(), label.value().to_owned()))
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(labels.get("pool_role").map(String::as_str), Some("writer"));
            Some((
                (
                    metric_name.to_owned(),
                    labels
                        .get("step")
                        .expect("connection step label")
                        .to_owned(),
                    labels.get("outcome").cloned(),
                ),
                value,
            ))
        })
        .collect()
}

fn connection_counter(
    counters: &ConnectionCounters,
    metric_name: &str,
    step: DbConnectionStep,
    outcome: Option<DbConnectionOutcome>,
) -> u64 {
    counters
        .get(&(
            metric_name.to_owned(),
            step.as_str().to_owned(),
            outcome.map(|outcome| outcome.as_str().to_owned()),
        ))
        .copied()
        .unwrap_or_default()
}

async fn setup_db() -> Db {
    let database_url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.into());
    let pool = PgPool::connect(&database_url)
        .await
        .expect("connect to test DB");
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() == Ok("migration") {
        crate::migration::run_migrations(&pool)
            .await
            .expect("apply migration schema");
    }
    Db::from_pool(pool)
}

/// A pool that becomes unavailable after the candidate read must end the
/// sweep at the first tenant, not cost one acquire attempt per tenant.
#[tokio::test]
async fn fleet_sweep_stops_at_first_unavailable_connection() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&crate::test_support::database_url())
        .expect("construct lazy sweep pool");
    pool.close().await;
    let attempted = std::cell::Cell::new(0);
    let candidates = (0..3).map(|_| {
        attempted.set(attempted.get() + 1);
        Uuid::new_v4()
    });

    let committed = sweep_admitted_communities(
        &pool,
        candidates,
        observability::WriterOperation::Maintenance,
        "test_sweep",
        |_, _| async { Ok(()) },
    )
    .await;

    assert!(committed.is_empty());
    assert_eq!(attempted.get(), 1, "sweep must stop after the outage");
}

#[tokio::test]
async fn event_write_transaction_preserves_legacy_acquisition_metrics() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&crate::test_support::database_url())
        .expect("construct lazy compatibility pool");
    pool.close().await;
    let db = Db::from_pool(pool);
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);

    let result = db
        .begin_event_write_transaction(crate::WriteScope::Community(CommunityId::from_uuid(
            Uuid::new_v4(),
        )))
        .await;
    assert!(matches!(
        result.as_ref().err().and_then(DbError::driver),
        Some(sqlx::Error::PoolClosed)
    ));

    let counters = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| {
            let name = key.key().name();
            if ![
                "buzz_db_pool_acquire_attempts_total",
                "buzz_db_pool_acquisitions_total",
            ]
            .contains(&name)
            {
                return None;
            }
            let DebugValue::Counter(value) = value else {
                panic!("pool acquisition terminals must be counters");
            };
            let labels = key
                .key()
                .labels()
                .map(|label| (label.key().to_owned(), label.value().to_owned()))
                .collect::<std::collections::BTreeMap<_, _>>();
            Some(((name.to_owned(), labels), value))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let expected = [
        (
            (
                "buzz_db_pool_acquire_attempts_total".to_owned(),
                [
                    ("operation".to_owned(), "event_write".to_owned()),
                    ("outcome".to_owned(), "error".to_owned()),
                    ("pool_role".to_owned(), "writer".to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
            1,
        ),
        (
            (
                "buzz_db_pool_acquisitions_total".to_owned(),
                [
                    ("operation".to_owned(), "event_write".to_owned()),
                    ("outcome".to_owned(), "error".to_owned()),
                    ("pool_role".to_owned(), "writer".to_owned()),
                ]
                .into_iter()
                .collect(),
            ),
            1,
        ),
    ]
    .into_iter()
    .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(counters, expected);
}

#[tokio::test]
async fn community_write_transaction_compatibility_metrics_are_limited_to_legacy_entrypoints() {
    use metrics_util::debugging::DebuggingRecorder;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&crate::test_support::database_url())
        .expect("construct lazy compatibility pool");
    pool.close().await;
    let db = Db::from_pool(pool);
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let community = CommunityId::from_uuid(Uuid::new_v4());

    let direct = begin_community_event_write_transaction(
        &db.pool,
        crate::WriteScope::Community(community),
        observability::WriterOperation::EventWrite,
    )
    .await;
    assert!(matches!(
        direct.as_ref().err().and_then(DbError::driver),
        Some(sqlx::Error::PoolClosed)
    ));
    assert_eq!(
        legacy_acquisition_count(&snapshotter.snapshot().into_vec()),
        0,
        "typed-only tenant-local chokepoint must not emit legacy compatibility metrics"
    );

    let legacy = db
        .begin_event_write_transaction(crate::WriteScope::Community(community))
        .await;
    assert!(matches!(
        legacy.as_ref().err().and_then(DbError::driver),
        Some(sqlx::Error::PoolClosed)
    ));
    assert_eq!(
        legacy_acquisition_count(&snapshotter.snapshot().into_vec()),
        1,
        "Db::begin_event_write_transaction must preserve the legacy compatibility population"
    );
}

fn legacy_acquisition_count(
    snapshot: &[(
        metrics_util::CompositeKey,
        Option<metrics::Unit>,
        Option<metrics::SharedString>,
        metrics_util::debugging::DebugValue,
    )],
) -> u64 {
    snapshot
        .iter()
        .filter_map(|(key, _, _, value)| {
            (key.key().name() == "buzz_db_pool_acquisitions_total")
                .then_some(value)
                .map(|value| match value {
                    metrics_util::debugging::DebugValue::Counter(value) => *value,
                    _ => panic!("legacy acquisitions must be a counter"),
                })
        })
        .sum()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_distinguishes_pool_exhaustion_from_success() {
    let database_url = crate::test_support::database_url();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect size-one readiness test pool");
    let held = pool
        .acquire()
        .await
        .expect("hold the only readiness test connection");
    let db = Db::from_pool(pool);

    let exhausted = db
        .readiness_check(tokio::time::Instant::now() + std::time::Duration::from_millis(25))
        .await;
    assert_eq!(exhausted, DbReadinessOutcome::PoolTimeout);

    drop(held);
    let recovered = db
        .readiness_check(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
    assert_eq!(recovered, DbReadinessOutcome::Success);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_classifies_closed_pool_query_timeout_and_query_error() {
    let database_url = crate::test_support::database_url();

    let closed_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect closed readiness test pool");
    closed_pool.close().await;
    let closed = Db::from_pool(closed_pool)
        .readiness_check(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
        .await;
    assert_eq!(closed, DbReadinessOutcome::PoolError);

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect query classification test pool");
    let db = Db::from_pool(pool);

    let timed_out = db
        .readiness_check_sql(
            tokio::time::Instant::now() + std::time::Duration::from_millis(25),
            "SELECT pg_sleep(0.2)",
        )
        .await;
    assert_eq!(timed_out, DbReadinessOutcome::QueryTimeout);

    let query_error = db
        .readiness_check_sql(
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            "SELECT 1 / 0",
        )
        .await;
    assert_eq!(query_error, DbReadinessOutcome::QueryError);

    assert_eq!(
        db.readiness_check(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
            .await,
        DbReadinessOutcome::Success,
        "query failures must return the acquired connection to the pool"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn readiness_check_cancellation_balances_waiter_and_inflight_connection() {
    let database_url = crate::test_support::database_url();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await
        .expect("connect cancellation readiness test pool");
    let held = pool
        .acquire()
        .await
        .expect("hold sole connection before waiter cancellation");
    let db = Db::from_pool(pool);

    let waiting_db = db.clone();
    let waiting = tokio::spawn(async move {
        waiting_db
            .readiness_check(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    waiting.abort();
    assert!(waiting
        .await
        .expect_err("waiting check must be cancelled")
        .is_cancelled());
    drop(held);

    assert_eq!(
        db.readiness_check(tokio::time::Instant::now() + std::time::Duration::from_secs(1))
            .await,
        DbReadinessOutcome::Success,
        "cancelled pool waiter must not consume the released connection"
    );

    let querying_db = db.clone();
    let querying = tokio::spawn(async move {
        querying_db
            .readiness_check_sql(
                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                "SELECT pg_sleep(1)",
            )
            .await
    });
    // Abort only once the server is running the query. sqlx's release ping
    // waits for it to finish, so the connection returns about 1 s later,
    // well inside the 5 s recovery bound below.
    let observer = PgPool::connect(&database_url)
        .await
        .expect("connect activity observer");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let running: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND state = 'active' \
                   AND query = 'SELECT pg_sleep(1)')",
            )
            .fetch_one(&observer)
            .await
            .expect("inspect readiness query");
            if running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("readiness query reached the server");
    querying.abort();
    assert!(querying
        .await
        .expect_err("querying check must be cancelled")
        .is_cancelled());

    let recovered = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let outcome = db
                .readiness_check(
                    tokio::time::Instant::now() + std::time::Duration::from_millis(250),
                )
                .await;
            match outcome {
                DbReadinessOutcome::Success => break outcome,
                DbReadinessOutcome::PoolTimeout => tokio::task::yield_now().await,
                unexpected => panic!(
                    "cancelled in-flight query produced unexpected recovery outcome: {unexpected:?}"
                ),
            }
        }
    })
    .await
    .expect("cancelled in-flight query must return or replace its connection");
    assert_eq!(recovered, DbReadinessOutcome::Success);
}

async fn make_community(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    let host = format!("communities-of-channels-{}.example", id.simple());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(host)
        .execute(pool)
        .await
        .expect("insert community");
    id
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_operator_listener_outbox_is_not_tenant_scoped() {
    let db = setup_db().await;
    let community = CommunityId::from_uuid(make_community(&db.pool).await);
    let inventory = db
        .deletion_store()
        .inventory_schema(community)
        .await
        .expect("migrated deletion catalog should validate");

    assert!(
        !inventory
            .scoped_tables
            .iter()
            .any(|table| table == "operator_listener_outbox"),
        "operator-listener outbox is deployment-global, not tenant-scoped"
    );
}

// ---- Read-replica routing ------------------------------------------------
//
// These tests pin the routing contract of `Db::read()` and the two routed
// methods. A second scratch database stands in for the replica; the
// fixtures are deliberately DIVERGENT (rows that exist in only one of the
// two databases) so every assertion observes which pool actually served
// the query instead of trusting the routing code's word for it.

async fn admin_url() -> String {
    std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| TEST_DB_URL.into())
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn push_gateway_profile_migration_converges_brownfield_authority() {
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin database");
    let (pool, _scratch) =
        ScratchDb::migrated_through(&admin_url().await, "push_profile", 42).await;
    let installation_id = Uuid::new_v4();
    let now = chrono::Utc::now();

    sqlx::query(
        "INSERT INTO push_gateway_installations(\
         id, app_attest_key_id, app_attest_public_key, assertion_counter, app_profile, \
         token_ciphertext, token_fingerprint, endpoint_epoch, expires_at) \
         VALUES($1, $2, $3, 0, 'buzz-ios-production', $4, $5, 1, $6)",
    )
    .bind(installation_id)
    .bind(vec![1_u8])
    .bind(vec![2_u8; 33])
    .bind(vec![3_u8])
    .bind(vec![4_u8; 32])
    .bind(now + chrono::Duration::days(1))
    .execute(&pool)
    .await
    .expect("insert legacy production installation");
    sqlx::query(
        "INSERT INTO push_gateway_delegations(\
         id, installation_id, relay_pubkey, endpoint_epoch, generation, not_before, expires_at) \
         VALUES($1, $2, $3, 1, 1, $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(installation_id)
    .bind(vec![5_u8; 32])
    .bind(now)
    .bind(now + chrono::Duration::hours(1))
    .execute(&pool)
    .await
    .expect("insert delegation for legacy installation");

    migration::run_migrations_through(&pool, 43)
        .await
        .expect("apply historical profile migration");

    let legacy_installations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM push_gateway_installations")
            .fetch_one(&pool)
            .await
            .expect("count legacy installations");
    let legacy_delegations: i64 =
        sqlx::query_scalar("SELECT count(*) FROM push_gateway_delegations")
            .fetch_one(&pool)
            .await
            .expect("count legacy delegations");
    assert_eq!(legacy_installations, 0);
    assert_eq!(legacy_delegations, 0);

    sqlx::query(
        "INSERT INTO push_gateway_installations(\
         id, app_attest_key_id, app_attest_public_key, assertion_counter, app_profile, \
         token_ciphertext, token_fingerprint, endpoint_epoch, expires_at) \
         VALUES($1, $2, $3, 0, 'buzz-ios-dogfood', $4, $5, 1, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(vec![6_u8])
    .bind(vec![7_u8; 33])
    .bind(vec![8_u8])
    .bind(vec![9_u8; 32])
    .bind(now + chrono::Duration::days(1))
    .execute(&pool)
    .await
    .expect("dogfood installation is accepted after migration");

    let sandbox = sqlx::query(
        "INSERT INTO push_gateway_installations(\
         id, app_attest_key_id, app_attest_public_key, assertion_counter, app_profile, \
         token_ciphertext, token_fingerprint, endpoint_epoch, expires_at) \
         VALUES($1, $2, $3, 0, 'buzz-ios-sandbox', $4, $5, 1, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(vec![10_u8])
    .bind(vec![11_u8; 33])
    .bind(vec![12_u8])
    .bind(vec![13_u8; 32])
    .bind(now + chrono::Duration::days(1))
    .execute(&pool)
    .await;
    assert!(sandbox.is_err(), "legacy sandbox profile must be rejected");

    admin.close().await;
}

/// Insert identical community + channel rows into a database so the same
/// (community, channel) ids resolve in both writer and replica.
///
/// Raw SQL with only columns from the initial schema: some callers seed a
/// scratch database migrated to an older version, which lacks columns that
/// the current channel store writes (for example `labels`).
async fn seed_community_channel(
    pool: &PgPool,
    community: Uuid,
    channel: Uuid,
    author: &nostr::Keys,
) {
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("replica-routing-{}.example", community.simple()))
        .execute(pool)
        .await
        .expect("insert community");
    let author = author.public_key().to_bytes();
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
         VALUES ($1, $2, $3, 'stream', 'open', $4)",
    )
    .bind(channel)
    .bind(community)
    .bind(format!("replica-routing-{channel}"))
    .bind(author.as_slice())
    .execute(pool)
    .await
    .expect("create channel");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by) \
         VALUES ($1, $2, $3, 'owner', $3)",
    )
    .bind(community)
    .bind(channel)
    .bind(author.as_slice())
    .execute(pool)
    .await
    .expect("add channel owner");
}

fn signed_event_at(keys: &nostr::Keys, content: &str, secs: u64) -> nostr::Event {
    nostr::EventBuilder::new(nostr::Kind::Custom(9), content)
        .custom_created_at(nostr::Timestamp::from(secs))
        .sign_with_keys(keys)
        .expect("sign event")
}

// Routing tests intentionally model stored history and divergent replicas.
// Raw fixture SQL keeps them independent of serving-time floor admission.
async fn insert_top_level(pool: &PgPool, community: Uuid, channel: Uuid, ev: &nostr::Event) {
    crate::test_support::insert_historical_event(
        pool,
        CommunityId::from_uuid(community),
        ev,
        channel,
    )
    .await;
    sqlx::query(
        "INSERT INTO thread_metadata (community_id,event_id,event_created_at,channel_id,depth,broadcast) \
         VALUES ($1,$2,to_timestamp($3),$4,0,true)",
    )
    .bind(community)
    .bind(ev.id.as_bytes().as_slice())
    .bind(ev.created_at.as_secs() as f64)
    .bind(channel)
    .execute(pool)
    .await
    .expect("seed top-level metadata");
}

async fn insert_thread_reply(
    pool: &PgPool,
    community: Uuid,
    channel: Uuid,
    root: &nostr::Event,
    reply: &nostr::Event,
) {
    crate::test_support::insert_historical_event(
        pool,
        CommunityId::from_uuid(community),
        reply,
        channel,
    )
    .await;
    sqlx::query(
        "INSERT INTO thread_metadata \
         (community_id,event_id,event_created_at,channel_id,parent_event_id,parent_event_created_at, \
          root_event_id,root_event_created_at,depth,broadcast) \
         VALUES ($1,$2,to_timestamp($3),$4,$5,to_timestamp($6),$5,to_timestamp($6),1,false)",
    )
    .bind(community)
    .bind(reply.id.as_bytes().as_slice())
    .bind(reply.created_at.as_secs() as f64)
    .bind(channel)
    .bind(root.id.as_bytes().as_slice())
    .bind(root.created_at.as_secs() as f64)
    .execute(pool)
    .await
    .expect("seed reply metadata");
    sqlx::query(
        "UPDATE thread_metadata SET reply_count=reply_count+1,descendant_count=descendant_count+1, \
         last_reply_at=now() WHERE community_id=$1 AND event_id=$2",
    )
    .bind(community)
    .bind(root.id.as_bytes().as_slice())
    .execute(pool)
    .await
    .expect("seed root counters");
}

/// Composite thread cursor: 8-byte BE seconds + raw event id.
fn thread_cursor(reply: &crate::thread::ThreadReply) -> Vec<u8> {
    let mut cur = reply.created_at.timestamp().to_be_bytes().to_vec();
    cur.extend_from_slice(&reply.event_id);
    cur
}

#[tokio::test]
async fn read_falls_back_to_writer_when_no_replica_configured() {
    // Pure wiring test — connect_lazy never touches the network.
    let pool = sqlx::PgPool::connect_lazy(TEST_DB_URL).expect("lazy pool");
    let db = Db::from_pool(pool);
    assert!(!db.has_read_pool());
    assert!(
        std::ptr::eq(db.read(), &db.pool),
        "read() must be the writer pool when no replica is configured"
    );
    assert!(db.read_pool_stats().is_none());
}

/// A match-nothing read is answered before any pool acquire, on every query
/// entry point, and an invalid query that would also match nothing still
/// returns its validation error. Replica routing is on and the fence is open,
/// so a routed read that reached `route_read` would try the reader first. Both
/// pools point at a closed port, and the `limit: 1` control proves that a real
/// page does try to acquire, from the reader and then the writer.
#[tokio::test]
async fn match_nothing_reads_take_no_connection() {
    use metrics_util::debugging::DebuggingRecorder;

    let dead_pool = || {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://unused@127.0.0.1:1/unused") // sadscan:disable np.postgres.1
            .expect("lazy pool")
    };
    let mut db = Db::from_pools(dead_pool(), dead_pool());
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(3600)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let page = |limit| {
        let mut q = EventQuery::for_community(community);
        q.limit = Some(limit);
        q
    };
    let with = |edit: fn(&mut EventQuery)| {
        let mut q = page(10);
        edit(&mut q);
        q
    };
    let empty_pages = [
        ("limit 0", page(0)),
        ("max_limit 0", with(|q| q.max_limit = Some(0))),
        ("empty kinds", with(|q| q.kinds = Some(vec![]))),
        (
            "ephemeral kinds",
            with(|q| q.kinds = Some(vec![20001, 24260])),
        ),
        ("empty authors", with(|q| q.authors = Some(vec![]))),
        ("empty ids", with(|q| q.ids = Some(vec![]))),
        ("empty #e", with(|q| q.e_tags = Some(vec![]))),
        ("empty #a", with(|q| q.a_tags = Some(vec![]))),
    ];
    // Validation runs before the match-nothing check, so the error wins.
    let invalid = [
        (
            "before_id without until",
            with(|q| {
                q.limit = Some(0);
                q.before_id = Some(vec![0; 32]);
            }),
        ),
        (
            "global_only with channel_id",
            with(|q| {
                q.kinds = Some(vec![]);
                q.global_only = true;
                q.channel_id = Some(Uuid::nil());
            }),
        ),
    ];
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let acquiring_roles = || {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| key.key().name() == "buzz_db_pool_acquire_attempts_total")
            .filter_map(|(key, _, _, _)| {
                key.key()
                    .labels()
                    .find(|label| label.key() == "pool_role")
                    .map(|label| label.value().to_owned())
            })
            .collect::<std::collections::BTreeSet<_>>()
    };

    for (case, q) in &empty_pages {
        let results = [
            db.query_events(q.scope(), q).await,
            db.query_events_routed(q.scope(), "test", q).await,
            db.query_events_routed_bounded(q.scope(), "test", q).await,
        ];
        for (entry, result) in ["writer", "routed", "routed bounded"].iter().zip(results) {
            let events = result.unwrap_or_else(|e| panic!("{case} via {entry}: {e}"));
            assert!(events.is_empty(), "{case} via {entry} must match nothing");
        }
    }
    for (case, q) in &invalid {
        let results = [
            db.query_events(q.scope(), q).await,
            db.query_events_routed(q.scope(), "test", q).await,
            db.query_events_routed_bounded(q.scope(), "test", q).await,
        ];
        for (entry, result) in ["writer", "routed", "routed bounded"].iter().zip(results) {
            assert!(
                matches!(result, Err(DbError::InvalidData(_))),
                "{case} via {entry} must fail validation, got {result:?}"
            );
        }
    }
    assert!(
        acquiring_roles().is_empty(),
        "a match-nothing read must not try to acquire: {:?}",
        acquiring_roles()
    );

    db.query_events_routed(Scope::Community(community), "test", &page(1))
        .await
        .expect_err("a real page needs the (unreachable) pools");
    assert_eq!(
        acquiring_roles(),
        ["reader", "writer"].map(str::to_owned).into(),
        "the control must have tried the reader, then the writer"
    );
}

/// Routed reads naming NIP-SL schedule kinds (`30360` or `30361`) must pin
/// directly to the writer pool without touching the reader pool across all
/// three routed entry points (`query_events_routed`,
/// `query_events_routed_bounded`, and `count_events_routed`), while a normal
/// kind (`9`) still routes through the reader first.
#[tokio::test]
async fn schedule_kind_routed_reads_skip_reader_pool() {
    use buzz_core::kind::{KIND_SCHEDULE_INSTRUCTION, KIND_SCHEDULE_STATUS};
    use metrics_util::debugging::DebuggingRecorder;

    let dead_pool = || {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://unused@127.0.0.1:1/unused") // sadscan:disable np.postgres.1
            .expect("lazy pool")
    };
    let mut db = Db::from_pools(dead_pool(), dead_pool());
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(3600)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    let community = CommunityId::from_uuid(Uuid::new_v4());

    let query_for = |kinds: Vec<i32>| {
        let mut q = EventQuery::for_community(community);
        q.kinds = Some(kinds);
        q.limit = Some(1);
        q
    };

    for (label, kinds) in [
        ("instruction", vec![KIND_SCHEDULE_INSTRUCTION as i32]),
        ("status", vec![KIND_SCHEDULE_STATUS as i32]),
        ("mixed", vec![9, KIND_SCHEDULE_INSTRUCTION as i32]),
    ] {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let q = query_for(kinds);

        db.query_events_routed(q.scope(), "test", &q)
            .await
            .expect_err("dead writer pool must fail");
        db.query_events_routed_bounded(q.scope(), "test", &q)
            .await
            .expect_err("dead writer pool must fail");
        db.count_events_routed(q.scope(), "test", &q)
            .await
            .expect_err("dead writer pool must fail");

        let roles: std::collections::BTreeSet<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| key.key().name() == "buzz_db_pool_acquire_attempts_total")
            .filter_map(|(key, _, _, _)| {
                key.key()
                    .labels()
                    .find(|label| label.key() == "pool_role")
                    .map(|label| label.value().to_owned())
            })
            .collect();
        assert_eq!(
            roles,
            ["writer"].map(str::to_owned).into(),
            "{label} routed reads must pin directly to writer without trying reader"
        );
    }

    // Control: a non-schedule kind still attempts the reader first.
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let control = query_for(vec![9]);
    db.query_events_routed(control.scope(), "test", &control)
        .await
        .expect_err("dead pools must fail");
    let control_roles: std::collections::BTreeSet<_> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, _, _, _)| key.key().name() == "buzz_db_pool_acquire_attempts_total")
        .filter_map(|(key, _, _, _)| {
            key.key()
                .labels()
                .find(|label| label.key() == "pool_role")
                .map(|label| label.value().to_owned())
        })
        .collect();
    assert_eq!(
        control_roles,
        ["reader", "writer"].map(str::to_owned).into(),
        "control kind:9 read must try reader before falling back to writer"
    );
}

#[test]
fn read_budget_zero_disables_and_large_values_clamp_to_staleness() {
    assert_eq!(read_budget_from_ms(0), None, "0 = bounded routing off");
    assert_eq!(
        read_budget_from_ms(1000),
        Some(std::time::Duration::from_millis(1000))
    );
    assert_eq!(
        read_budget_from_ms(10_000_000),
        Some(replica_fence::FENCE_STALENESS),
        "budgets above the staleness gate clamp to it"
    );
}

/// Truth table for [`RoutePredicate::for_query`]: the strongest sound
/// predicate per query shape, and — the deploy-day default row — that
/// `routing_enabled = false` (BUZZ_REPLICA_READ_MAX_AGE_MS unset)
/// forces `Bounded` even for covered-eligible shapes, so the zero
/// budget fails the new seams closed (Dawn's covered-at-zero-budget
/// catch, design doc rev 5).
#[test]
fn for_query_predicate_truth_table() {
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let channel = Uuid::new_v4();
    let until = chrono::Utc::now();

    let pinned_with_until = {
        let mut q = event::EventQuery::for_community(community);
        q.channel_id = Some(channel);
        q.until = Some(until);
        q
    };
    let pinned_no_until = {
        let mut q = event::EventQuery::for_community(community);
        q.channel_id = Some(channel);
        q
    };
    let unpinned_with_until = {
        let mut q = event::EventQuery::for_community(community);
        q.until = Some(until);
        q
    };
    let global_only = {
        let mut q = event::EventQuery::for_community(community);
        q.global_only = true;
        q.until = Some(until);
        q
    };

    // Deploy-day default: budget unset ⇒ Bounded regardless of shape.
    // The zero budget then fails Bounded closed, so the new seams
    // record writer/disabled — merging with no env var set is a no-op.
    assert!(
        matches!(
            RoutePredicate::for_query(&pinned_with_until, false),
            RoutePredicate::Bounded
        ),
        "budget unset must not reach the covered arm even when eligible"
    );

    // Budget set + channel pin + until ⇒ the strongest predicate.
    assert!(matches!(
        RoutePredicate::for_query(&pinned_with_until, true),
        RoutePredicate::BoundedOrCovered { .. }
    ));

    // Missing either covered precondition ⇒ Bounded.
    assert!(matches!(
        RoutePredicate::for_query(&pinned_no_until, true),
        RoutePredicate::Bounded
    ));
    assert!(matches!(
        RoutePredicate::for_query(&unpinned_with_until, true),
        RoutePredicate::Bounded
    ));
    // global_only implies `channel_id = None`, so the channel-pin
    // precondition fails and no covered arm is possible — `for_query`
    // never inspects `global_only` itself; the row holds because
    // constructor 1 (channel pin) returns None for an unpinned query.
    assert!(matches!(
        RoutePredicate::for_query(&global_only, true),
        RoutePredicate::Bounded
    ));
}

/// The pre-existing cursor paths are NOT budget-gated: a channel-window
/// cursor page still derives `Covered` with no `routing_enabled` input
/// at all — at B=0 today it routes covered, and that status quo is
/// intentionally unchanged by the `for_query` gate (Max's matrix row:
/// old paths route at budget-unset; only the new seams go dark).
#[test]
fn channel_cursor_predicate_is_not_budget_gated() {
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let channel = Uuid::new_v4();
    let cursor = Some((chrono::Utc::now(), vec![1u8; 32]));
    assert!(matches!(
        RoutePredicate::from_channel_cursor(community, channel, &cursor),
        RoutePredicate::Covered { .. }
    ));
    // Head fetch (no cursor) is bounded — gated by the budget.
    assert!(matches!(
        RoutePredicate::from_channel_cursor(community, channel, &None),
        RoutePredicate::Bounded
    ));
}

/// Channel-less rows store the home id, and a home row skips the application
/// floor check, so a read pinned to the home id is no covered-read proof.
#[test]
fn a_home_id_pin_is_no_covered_read_proof() {
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let cursor = Some((chrono::Utc::now(), vec![1u8; 32]));
    assert!(matches!(
        RoutePredicate::from_channel_cursor(community, HOME_CHANNEL_ID, &cursor),
        RoutePredicate::Bounded
    ));

    let mut q = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));
    q.until = Some(chrono::Utc::now());
    q.channel_id = Some(HOME_CHANNEL_ID);
    assert!(matches!(
        RoutePredicate::for_query(&q, true),
        RoutePredicate::Bounded
    ));
    q.channel_id = Some(Uuid::new_v4());
    assert!(matches!(
        RoutePredicate::for_query(&q, true),
        RoutePredicate::BoundedOrCovered { .. }
    ));
}

/// D5 wiring: `read_pool_stats().max` must be the READER pool's own
/// ceiling, not the writer's — `buzz_db_read_pool_active / _max` is the
/// operator's utilisation signal and inheriting the writer's max hides
/// reader saturation by exactly the sizing ratio. Pure wiring test:
/// `connect_lazy` never touches the network, but it does spawn the
/// pool reaper task, which needs a Tokio runtime — hence
/// `#[tokio::test]` despite the test body itself never awaiting.
#[tokio::test]
async fn read_pool_stats_reports_reader_ceiling_not_writer() {
    let writer = sqlx::postgres::PgPoolOptions::new()
        .max_connections(20)
        .connect_lazy(TEST_DB_URL)
        .expect("lazy writer pool");
    let reader = sqlx::postgres::PgPoolOptions::new()
        .max_connections(40)
        .connect_lazy(TEST_DB_URL)
        .expect("lazy reader pool");
    let db = Db::from_pools(writer, reader);
    assert_eq!(db.pool_stats().max, 20);
    assert_eq!(
        db.read_pool_stats().expect("read pool configured").max,
        40,
        "reader gauge must report the reader's own ceiling"
    );
}

/// D4 wiring: the reader pool is built lazily with the short reader
/// acquire timeout, a warm `min_connections` floor, and no pre-acquire
/// ping — construction must succeed with no replica listening
/// (reader-down at boot must not crash the relay), and
/// `read_max_connections` must honour `DbConfig::read_max_connections`
/// over the writer sizing.
/// `#[tokio::test]` because `connect_lazy` spawns the pool reaper task,
/// which needs a Tokio runtime even though nothing is dialed.
#[tokio::test]
async fn connect_read_pool_is_lazy_and_independently_sized() {
    let config = DbConfig {
        max_connections: 20,
        read_max_connections: Some(10),
        ..DbConfig::default()
    };
    // Unroutable per RFC 5737 TEST-NET-1: proves nothing is dialed at
    // construction time.
    let pool = Db::connect_read_pool(&config, "postgres://user:pw@192.0.2.1:5432/none", 10)
        .expect("lazy construction must not dial the replica");
    assert_eq!(pool.options().get_max_connections(), 10);
    assert_eq!(pool.options().get_min_connections(), 2);
    assert!(
        !pool.options().get_test_before_acquire(),
        "the idle ping must not spend the 150ms reader acquire budget"
    );
    assert_eq!(
        pool.options().get_acquire_timeout(),
        Db::READER_ACQUIRE_TIMEOUT
    );
    // A nonzero floor must not turn construction into a dial: sqlx 0.9 only
    // tops up the floor from the reaper or after a connection closes.
    tokio::task::yield_now().await;
    assert_eq!(pool.size(), 0, "construction must not dial the replica");
}

/// The reader warm floor is a fifth of the ceiling, never zero, and never
/// above the ceiling.
#[test]
fn reader_min_connections_is_a_fifth_of_max_with_a_floor_of_one() {
    for (max, min) in [(1, 1), (4, 1), (5, 1), (9, 1), (10, 2), (50, 10), (100, 20)] {
        assert_eq!(
            Db::reader_min_connections(max, None),
            min,
            "max_connections={max}"
        );
    }
}

/// A configured reader floor replaces the fifth, never zero, and never
/// above the ceiling.
#[test]
fn configured_reader_min_connections_is_capped_at_the_ceiling() {
    for (max, configured, min) in [(40, 30, 30), (40, 40, 40), (40, 90, 40), (40, 0, 1)] {
        assert_eq!(
            Db::reader_min_connections(max, Some(configured)),
            min,
            "max_connections={max} configured={configured}"
        );
    }
}

/// The relay's reader pool applies the configured floor and lifetime
/// ceiling (the production `connect_read_pool` seam, not a helper).
#[tokio::test]
async fn read_pool_applies_configured_floor_and_lifetime() {
    let config = DbConfig {
        read_min_connections: Some(12),
        max_lifetime_secs: 900,
        ..DbConfig::default()
    };
    let pool = Db::connect_read_pool(&config, "postgres://u@127.0.0.1:1/db", 40)
        .expect("lazy reader pool");
    assert_eq!(pool.options().get_min_connections(), 12);
    assert_eq!(
        pool.options().get_max_lifetime(),
        Some(std::time::Duration::from_secs(900))
    );
}

/// Channel window: head fetch (no cursor) reads the WRITER; cursor pages
/// read the REPLICA. Divergent fixtures prove which pool served each.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_window_routes_head_to_writer_and_cursor_pages_to_replica() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "routing_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "routing_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    // Shared history (both databases): m1 < m2 < m3.
    let base = 1_700_000_000u64;
    let m1 = signed_event_at(&author, "m1", base);
    let m2 = signed_event_at(&author, "m2", base + 10);
    let m3 = signed_event_at(&author, "m3", base + 20);
    for pool in [&writer, &replica] {
        for ev in [&m1, &m2, &m3] {
            insert_top_level(pool, community, channel, ev).await;
        }
    }
    // Lag: the newest event exists only on the writer.
    let fresh = signed_event_at(&author, "fresh-writer-only", base + 30);
    insert_top_level(&writer, community, channel, &fresh).await;
    // Marker: exists only on the "replica" (unphysical for a real replica,
    // but it makes replica-served pages unambiguous).
    let marker = signed_event_at(&author, "replica-only-marker", base + 5);
    insert_top_level(&replica, community, channel, &marker).await;

    let db = Db::from_pools(writer.clone(), replica.clone());
    // Open the fence through "now": the fixture's history is far in the
    // past, so every cursor falls below the fence and routing is
    // eligible. Fence-gating itself is pinned by the fence tests below.
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    // Head fetch (cursor: None) → writer: sees `fresh`, never `marker`.
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 2, None, None)
        .await
        .expect("head window");
    let head_contents: Vec<String> = head
        .rows
        .iter()
        .map(|r| r.stored_event.event.content.clone())
        .collect();
    assert_eq!(
        head_contents,
        vec!["fresh-writer-only".to_string(), "m3".to_string()],
        "head fetch must be served by the writer"
    );

    // Cursor page → replica: sees `marker`, never `fresh`.
    let cursor = head.next_cursor.expect("has_more implies next_cursor");
    let page2 = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("cursor window");
    let page2_contents: Vec<String> = page2
        .rows
        .iter()
        .map(|r| r.stored_event.event.content.clone())
        .collect();
    assert_eq!(
        page2_contents,
        vec![
            "m2".to_string(),
            "replica-only-marker".to_string(),
            "m1".to_string()
        ],
        "cursor page must be served by the replica"
    );
}

/// Fail-closed on a mid-request replica failure (Dawn, review of
/// 1b0aa0dfa): a replica-routed page whose query errors *after* the
/// proof (the live shape is a hot-standby recovery conflict — 40001 /
/// 25P02 — cancelling the held snapshot under `max_standby_streaming_delay`)
/// must be re-run on the writer and served, never surfaced as an error
/// the writer could have answered. Degraded capacity, never holes.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn replica_window_failure_falls_back_to_writer() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "fb_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "fb_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let m1 = signed_event_at(&author, "m1", base);
    let m2 = signed_event_at(&author, "m2", base + 10);
    let m3 = signed_event_at(&author, "m3", base + 20);
    for pool in [&writer, &replica] {
        for ev in [&m1, &m2, &m3] {
            insert_top_level(pool, community, channel, ev).await;
        }
    }
    let marker = signed_event_at(&author, "replica-only-marker", base + 5);
    insert_top_level(&replica, community, channel, &marker).await;

    let db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 1, None, None)
        .await
        .expect("head window");
    let cursor = head.next_cursor.expect("has_more implies next_cursor");

    // Guard against a vacuous pass: the cursor page must actually be
    // replica-eligible before we break the replica.
    let healthy = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor.clone()), None)
        .await
        .expect("healthy cursor window");
    assert!(
        healthy
            .rows
            .iter()
            .any(|r| r.stored_event.event.content == "replica-only-marker"),
        "fixture must route the cursor page to the replica while healthy"
    );

    // Break the replica AFTER the proof point: the heartbeat table stays
    // intact (the observation succeeds), the page query then fails.
    sqlx::query("DROP TABLE events CASCADE")
        .execute(&replica)
        .await
        .expect("drop replica events");

    let page = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("replica failure must fall back to the writer, not error");
    let contents: Vec<&str> = page
        .rows
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(
        contents,
        vec!["m2", "m1"],
        "fallback page must be the writer's answer (no replica marker)"
    );
}

/// [`replica_window_failure_falls_back_to_writer`] for the thread-replies
/// path: a replica-routed thread page whose query errors after the proof
/// re-runs on the writer instead of surfacing an error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn replica_thread_failure_falls_back_to_writer() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "fbt_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "fbt_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let root = signed_event_at(&author, "root", base);
    for pool in [&writer, &replica] {
        insert_top_level(pool, community, channel, &root).await;
    }
    let replies: Vec<nostr::Event> = (1..=3)
        .map(|i| signed_event_at(&author, &format!("r{i}"), base + 10 * i as u64))
        .collect();
    for pool in [&writer, &replica] {
        for reply in &replies {
            insert_thread_reply(pool, community, channel, &root, reply).await;
        }
    }
    // Replica-only divergent reply between r2 and r3 marks replica serves.
    let ghost = signed_event_at(&author, "replica-only-ghost", base + 25);
    insert_thread_reply(&replica, community, channel, &root, &ghost).await;

    let db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    let page1 = db
        .get_thread_replies(Scope::Community(cid), root.id.as_bytes(), Some(10), 2, None)
        .await
        .expect("head page");
    let cur = thread_cursor(page1.last().expect("page 1 non-empty"));

    // Healthy: the full page after r2 is the replica's [ghost].
    let healthy = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur),
        )
        .await
        .expect("healthy replica page");
    assert_eq!(
        healthy[0].stored_event.event.content, "replica-only-ghost",
        "fixture must route the cursor page to the replica while healthy"
    );

    sqlx::query("DROP TABLE events CASCADE")
        .execute(&replica)
        .await
        .expect("drop replica events");

    let page = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur),
        )
        .await
        .expect("replica failure must fall back to the writer, not error");
    assert_eq!(
        page[0].stored_event.event.content, "r3",
        "fallback page must be the writer's answer"
    );
}

/// Mid-request degradation of the held session (Dawn, review of
/// 1b0aa0dfa): when the proved replica transaction dies between the page
/// and an aux follow-up (stand-in: `pg_terminate_backend` on the reader
/// connection, the same tx-fatal shape as a recovery-conflict cancel),
/// [`ReadSession::query_events`] must re-run the query on the writer and
/// permanently degrade the session instead of surfacing the error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn read_session_degrades_to_writer_when_replica_connection_dies() {
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin");
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "deg_w").await;
    let (replica, replica_db) = ScratchDb::migrated(&admin_url().await, "deg_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let m1 = signed_event_at(&author, "m1", base);
    let m2 = signed_event_at(&author, "m2", base + 10);
    for pool in [&writer, &replica] {
        for ev in [&m1, &m2] {
            insert_top_level(pool, community, channel, ev).await;
        }
    }
    // Writer-only row proves the degraded aux ran on the writer.
    let fresh = signed_event_at(&author, "fresh-writer-only", base + 20);
    insert_top_level(&writer, community, channel, &fresh).await;

    let db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 1, None, None)
        .await
        .expect("head window");
    let cursor = head.next_cursor.expect("has_more implies next_cursor");
    let (_window, mut session) = db
        .get_channel_window_with_session(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("routed cursor window");
    assert!(
        session.is_replica(),
        "fixture must route this page to the replica"
    );

    // Kill the reader's backend out from under the held transaction.
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(replica_db.name())
    .execute(&admin)
    .await
    .expect("terminate replica backends");

    let mut aux = EventQuery::for_community(cid);
    aux.channel_id = Some(channel);
    let rows = session
        .query_events(&aux)
        .await
        .expect("session must degrade to the writer, not error");
    assert!(
        rows.iter()
            .any(|se| se.event.content == "fresh-writer-only"),
        "degraded aux must be served by the writer"
    );
    assert!(
        !session.is_replica(),
        "the session must be permanently degraded to the writer"
    );

    drop(session);
}

/// The history-read permit lives exactly as long as the reader transaction
/// it admitted, including a [`ReadSession`] held for follow-up queries; a
/// history read that cannot get a permit within the bounded wait is
/// rejected as retryable and never moves to the writer.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn history_permit_follows_the_read_session_and_a_full_gate_rejects() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "cap_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "cap_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;
    let base = 1_700_000_000u64;
    for pool in [&writer, &replica] {
        for (content, at) in [("m1", base), ("m2", base + 10)] {
            insert_top_level(
                pool,
                community,
                channel,
                &signed_event_at(&author, content, at),
            )
            .await;
        }
    }

    let db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);
    let cap = db.history_reads.available();
    assert_eq!(
        cap,
        super::history_reads::cap(db.read_max_connections) as usize
    );

    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 1, None, None)
        .await
        .expect("head window");
    let cursor = head.next_cursor.expect("has_more implies next_cursor");
    let (_window, session) = db
        .get_channel_window_with_session(
            Scope::Channel(cid, channel),
            10,
            Some(cursor.clone()),
            None,
        )
        .await
        .expect("routed cursor window");
    assert!(session.is_replica(), "fixture must route to the replica");
    assert_eq!(
        db.history_reads.available(),
        cap - 1,
        "the held session must keep its permit"
    );

    // Fill the gate: every remaining permit is held elsewhere.
    let mut others = Vec::new();
    for _ in 1..cap {
        others.push(
            db.history_reads
                .admit(super::history_reads::PERMIT_WAIT)
                .await
                .expect("free permit"),
        );
    }
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let started = Instant::now();
    let rejected = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        db.get_channel_window_with_session(
            Scope::Channel(cid, channel),
            10,
            Some(cursor.clone()),
            None,
        )
        .await
    }
    .err()
    .expect("a full gate must reject the history read");
    assert!(
        matches!(rejected.driver(), Some(sqlx::Error::PoolTimedOut)),
        "the rejection must be the retryable pool timeout; got {rejected:?}"
    );
    assert!(
        started.elapsed() >= super::history_reads::PERMIT_WAIT,
        "the read must wait out the bounded permit wait before rejecting"
    );
    let decisions: Vec<(String, String)> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "buzz_db_route_decision")
        .map(|(key, ..)| {
            let label = |name: &str| {
                key.key()
                    .labels()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default()
            };
            (label("decision"), label("reason"))
        })
        .collect();
    assert_eq!(
        decisions,
        vec![("rejected".to_owned(), "history_read_cap".to_owned())],
        "a capped history read is rejected once and never served by the writer"
    );

    // Dropping the session releases its permit, and the next read routes.
    drop(session);
    assert_eq!(db.history_reads.available(), 1);
    let (_window, session) = db
        .get_channel_window_with_session(
            Scope::Channel(cid, channel),
            10,
            Some(cursor.clone()),
            None,
        )
        .await
        .expect("a released permit admits the next read");
    assert!(session.is_replica());
    drop(session);
    drop(others);
    assert_eq!(db.history_reads.available(), cap);

    // An operator lowering the cap at runtime holds new reads to the new
    // limit while one is in flight, and raising it readmits them.
    let (_window, held) = db
        .get_channel_window_with_session(
            Scope::Channel(cid, channel),
            10,
            Some(cursor.clone()),
            None,
        )
        .await
        .expect("routed cursor window");
    assert_eq!(db.history_read_gate().set_limit(1), 1);
    let rejected = db
        .get_channel_window_with_session(
            Scope::Channel(cid, channel),
            10,
            Some(cursor.clone()),
            None,
        )
        .await
        .err()
        .expect("a lowered cap must reject the next history read");
    assert!(
        matches!(rejected.driver(), Some(sqlx::Error::PoolTimedOut)),
        "a lowered cap sheds as retryable; got {rejected:?}"
    );
    assert_eq!(db.history_read_gate().set_limit(cap), cap);
    let (_window, second) = db
        .get_channel_window_with_session(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("a raised cap admits the next read");
    drop((held, second));
    assert_eq!(db.history_reads.available(), cap);
}

/// Snapshot continuity (Wren, review of 17ea2ff6a): the routed request
/// runs inside ONE `REPEATABLE READ, READ ONLY` transaction whose first
/// statement was the heartbeat observation — so a row committed on the
/// replica *after* the proof must be invisible to every follow-up
/// statement in the same request (page, participants, aux). This
/// distinguishes the transaction contract from mere connection reuse:
/// autocommit statements on the same backend advance their snapshot
/// per statement and WOULD see the mid-request row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn routed_request_holds_one_snapshot_across_page_and_aux() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "snap_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "snap_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let m1 = signed_event_at(&author, "m1", base);
    let m2 = signed_event_at(&author, "m2", base + 10);
    for pool in [&writer, &replica] {
        for ev in [&m1, &m2] {
            insert_top_level(pool, community, channel, ev).await;
        }
    }

    let db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    // Head page on the writer yields the cursor for a replica-routed page.
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 1, None, None)
        .await
        .expect("head window");
    let cursor = head.next_cursor.expect("has_more implies next_cursor");

    // Route the cursor page to the replica and HOLD the session.
    let (window, mut session) = db
        .get_channel_window_with_session(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("routed cursor window");
    assert!(
        session.is_replica(),
        "fixture must route this page to the replica"
    );
    assert_eq!(window.rows.len(), 1, "page after m2 is [m1]");

    // Mid-request: a new event commits on the replica (stands in for
    // replay advancing between the page and the aux closure).
    let mid = signed_event_at(&author, "mid-request-commit", base + 5);
    insert_top_level(&replica, community, channel, &mid).await;

    // A fresh autocommit statement on ANOTHER session sees it — the row
    // is really there (control for the assertion below).
    let mut control = EventQuery::for_community(cid);
    control.channel_id = Some(channel);
    let visible_elsewhere = event::query_events(&replica, &control)
        .await
        .expect("control query");
    assert!(
        visible_elsewhere
            .iter()
            .any(|se| se.event.content == "mid-request-commit"),
        "control: the mid-request row must be committed and visible to a new snapshot"
    );

    // The held request session must NOT see it: its snapshot was
    // anchored by the heartbeat observation, before the commit.
    let mut aux = EventQuery::for_community(cid);
    aux.channel_id = Some(channel);
    let in_request = session.query_events(&aux).await.expect("aux query");
    assert!(
        !in_request
            .iter()
            .any(|se| se.event.content == "mid-request-commit"),
        "request transaction must hold the proof-time snapshot; a \
             mid-request commit leaking in means the aux ran outside the \
             request transaction (autocommit connection reuse)"
    );
    // Rows from the proof-time snapshot are still served.
    assert!(
        in_request.iter().any(|se| se.event.content == "m1"),
        "proof-time rows must remain visible in the request snapshot"
    );

    drop(session);
}

/// Head gate (Predicate A): with the budget unset, a head fetch reads
/// the writer even over an open fence; with a budget set and a fresh
/// proved entry, the head page is served by the replica session
/// (bounded staleness accepted); with a budget the fence entry exceeds,
/// the head page falls back to the writer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn head_fetch_routes_by_configured_budget() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "head_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "head_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let shared = signed_event_at(&author, "shared", base);
    for pool in [&writer, &replica] {
        insert_top_level(pool, community, channel, &shared).await;
    }
    // Divergent heads prove which pool served the fetch.
    let fresh = signed_event_at(&author, "fresh-writer-only", base + 30);
    insert_top_level(&writer, community, channel, &fresh).await;
    let marker = signed_event_at(&author, "replica-only-marker", base + 20);
    insert_top_level(&replica, community, channel, &marker).await;

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);
    let head_contents = |w: &thread::ChannelWindow| -> Vec<String> {
        w.rows
            .iter()
            .map(|r| r.stored_event.event.content.clone())
            .collect()
    };

    // Budget unset (rollout default): head → writer, fence open or not.
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 2, None, None)
        .await
        .expect("head, gate off");
    assert_eq!(
        head_contents(&head),
        vec!["fresh-writer-only".to_string(), "shared".to_string()],
        "head routing must default off"
    );

    // Budget set, entry fresh (just recorded): head → replica.
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 2, None, None)
        .await
        .expect("head, gate on");
    assert_eq!(
        head_contents(&head),
        vec!["replica-only-marker".to_string(), "shared".to_string()],
        "a fresh proved entry within budget must serve the head from the replica"
    );

    // Entry older than the budget: head falls back to the writer.
    db.fence().close();
    db.fence().force_open_for_tests_at(
        chrono::Utc::now(),
        std::time::Instant::now() - std::time::Duration::from_secs(10),
    );
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 2, None, None)
        .await
        .expect("head, entry too old");
    assert_eq!(
        head_contents(&head),
        vec!["fresh-writer-only".to_string(), "shared".to_string()],
        "an over-budget entry must fail the head gate closed"
    );
}

/// End-to-end deploy-default proof for the NEW routed seams: with the
/// budget unset, a covered-eligible query (channel-pinned + `until`)
/// through [`Db::query_events_routed`] is served by the WRITER — the
/// `for_query` gate keeps the covered arm dark (rev 5). With the budget
/// set and a fresh proved entry, the same query routes to the replica.
/// Divergent fixtures prove which pool served each read.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn query_events_routed_defaults_dark_and_routes_covered_when_enabled() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "qer_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "qer_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let shared = signed_event_at(&author, "shared", base);
    for pool in [&writer, &replica] {
        insert_top_level(pool, community, channel, &shared).await;
    }
    let writer_only = signed_event_at(&author, "writer-only", base + 10);
    insert_top_level(&writer, community, channel, &writer_only).await;
    let replica_only = signed_event_at(&author, "replica-only", base + 20);
    insert_top_level(&replica, community, channel, &replica_only).await;

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    // Covered-eligible shape: channel-pinned with an `until` upper
    // bound below the (now) fence wall.
    let q = {
        let mut q = EventQuery::for_community(cid);
        q.channel_id = Some(channel);
        q.until = chrono::DateTime::from_timestamp((base + 60) as i64, 0);
        q
    };
    let contents = |evs: &[StoredEvent]| -> std::collections::BTreeSet<String> {
        evs.iter().map(|e| e.event.content.clone()).collect()
    };

    // Deploy default: budget unset ⇒ writer, even though the shape is
    // covered-eligible and the fence is open.
    let rows = db
        .query_events_routed(q.scope(), "test_routed", &q)
        .await
        .expect("routed query, gate off");
    assert!(
        contents(&rows).contains("writer-only"),
        "budget unset must serve the writer"
    );
    assert!(
        !contents(&rows).contains("replica-only"),
        "budget unset must not reach the replica via the covered arm"
    );

    // Budget set ⇒ the covered arm serves it from the replica.
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    let rows = db
        .query_events_routed(q.scope(), "test_routed", &q)
        .await
        .expect("routed query, gate on");
    assert!(
        contents(&rows).contains("replica-only"),
        "budget set + covered-eligible must route to the replica"
    );
    assert!(!contents(&rows).contains("writer-only"));
}

/// Git-aware queries with no matching rows can stay on a fresh replica.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn git_visibility_routes_empty_history_and_count_to_replica() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "git_route_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "git_route_r").await;
    let mut db = Db::from_pools(writer, replica);
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(30)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let pubkey = nostr::Keys::generate().public_key().to_bytes();
    let reader = crate::git_visibility::Reader {
        pubkey,
        channel_ids: None,
    };
    let issue = buzz_core::kind::KIND_GIT_ISSUE as i32;
    let mut kindless_id = EventQuery::for_community(community);
    kindless_id.ids = Some(vec![vec![0; 32]]);
    let mut kindless_author = EventQuery::for_community(community);
    kindless_author.authors = Some(vec![pubkey.to_vec()]);

    let with_kinds = |kinds| {
        let mut query = EventQuery::for_community(community);
        query.kinds = Some(kinds);
        query
    };
    let sample = [
        (kindless_id, 2, 0),
        (kindless_author, 2, 0),
        (with_kinds(vec![issue]), 2, 0),
        (with_kinds(vec![9, issue]), 2, 0),
        (with_kinds(vec![9]), 2, 0),
        (with_kinds(vec![]), 1, 0),
    ];
    let mut baseline_replica = 0;
    let mut shifted = 0;
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (mut query, expected_replica, expected_shift) in sample {
        for (authorized, path) in [(false, "git_sample_baseline"), (true, "git_sample_current")] {
            let recorder = DebuggingRecorder::new();
            let snapshot = recorder.snapshotter();
            let _guard = metrics::set_default_local_recorder(&recorder);
            if authorized && crate::git_visibility::can_match(query.kinds.as_deref()) {
                query.git_reader = Some(reader.clone());
            }
            db.query_events_routed(query.scope(), path, &query)
                .await
                .unwrap();
            db.count_events_routed(query.scope(), path, &query)
                .await
                .unwrap();

            let mut replica_routes = 0;
            let mut forced_primary = 0;
            for (key, _, _, value) in snapshot.snapshot().into_vec() {
                if key.key().name() != "buzz_db_route_decision" {
                    continue;
                }
                let DebugValue::Counter(count) = value else {
                    continue;
                };
                let labels = || key.key().labels();
                replica_routes += count
                    * u64::from(
                        labels()
                            .any(|label| label.key() == "decision" && label.value() == "replica"),
                    );
                forced_primary +=
                    count
                        * u64::from(labels().any(|label| {
                            label.key() == "reason" && label.value() == "git_visibility"
                        }));
            }
            if authorized {
                observed.push((replica_routes, forced_primary));
                expected.push((expected_replica - expected_shift, expected_shift));
                shifted += forced_primary;
            } else {
                assert_eq!(replica_routes, expected_replica);
                assert_eq!(forced_primary, 0);
                baseline_replica += replica_routes;
            }
        }
    }
    eprintln!("Git route sample: {shifted}/{baseline_replica} baseline replica routes shifted");
    assert_eq!(observed, expected);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn discussion_stamps_route_history_count_and_mentions() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "discussion_route_w").await;
    let (replica, _replica_db) =
        ScratchDb::migrated(&admin_url().await, "discussion_route_r").await;
    let author = nostr::Keys::generate();
    let mentioned = nostr::Keys::generate().public_key();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let channel = Uuid::new_v4();
    let base = 1_700_000_000;
    let make_event = |kind, content, seconds, parent| {
        let mut builder = nostr::EventBuilder::new(nostr::Kind::Custom(kind), content)
            .tag(nostr::Tag::public_key(mentioned))
            .custom_created_at(nostr::Timestamp::from(seconds));
        if let Some(parent) = parent {
            builder = builder.tag(nostr::Tag::event(parent));
        }
        builder.sign_with_keys(&author).unwrap()
    };
    let chat = make_event(9, "historical chat", base, None);
    let note = make_event(1, "ordinary tagged note", base + 1, Some(chat.id));
    let missing = nostr::EventId::from_byte_array([0x5a; 32]);
    let unresolved = make_event(1, "unresolved note", base + 2, Some(missing));
    for pool in [&writer, &replica] {
        seed_community_channel(pool, *community.as_uuid(), channel, &author).await;
        crate::test_support::insert_historical_event(pool, community, &chat, channel).await;
        sqlx::query("UPDATE events SET repo_coordinate = NULL WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(chat.id.as_bytes().as_slice())
            .execute(pool)
            .await
            .unwrap();
    }
    crate::test_support::insert_historical_event(&replica, community, &note, channel).await;
    sqlx::query("UPDATE events SET repo_coordinate = '' WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(note.id.as_bytes().as_slice())
        .execute(&replica)
        .await
        .unwrap();

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(30)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    let mut q = EventQuery::for_community(community);
    q.git_reader = Some(crate::git_visibility::Reader {
        pubkey: mentioned.to_bytes(),
        channel_ids: None,
    });
    q.limit = Some(1);
    let read = async |q: &EventQuery| {
        db.query_events_routed(q.scope(), "discussion_stamps", q)
            .await
            .unwrap()
    };
    let count = async |q: &EventQuery| {
        db.count_events_routed(q.scope(), "discussion_stamps", q)
            .await
            .unwrap()
    };
    let mentions = async || {
        db.query_feed_mentions_routed(
            Scope::User(community, mentioned),
            "discussion_stamps",
            &[channel],
            None,
            1,
        )
        .await
        .unwrap()
    };
    for kinds in [Some(vec![9, 1, 7, 5]), None] {
        q.kinds = kinds;
        assert_eq!(contents(&read(&q).await), ["ordinary tagged note"]);
        assert_eq!(count(&q).await, 2);
    }
    assert_eq!(contents(&mentions().await), ["ordinary tagged note"]);

    for pool in [&writer, &replica] {
        crate::test_support::insert_historical_event(pool, community, &unresolved, channel).await;
    }
    assert_eq!(contents(&read(&q).await), ["historical chat"]);
    assert_eq!(count(&q).await, 1);
    assert_eq!(contents(&mentions().await), ["historical chat"]);

    // A clean first page can miss a hidden row further down. COUNT must
    // inspect every match, and OFFSET must apply to the authorized ordering.
    let newest = make_event(9, "newest chat", base + 3, None);
    for pool in [&writer, &replica] {
        crate::test_support::insert_historical_event(pool, community, &newest, channel).await;
    }
    assert_eq!(contents(&read(&q).await), ["newest chat"]);
    assert_eq!(count(&q).await, 2);
    q.offset = Some(2);
    assert!(read(&q).await.is_empty());

    let historical = make_event(9, "replica-only historical chat", base + 4, None);
    crate::test_support::insert_historical_event(&replica, community, &historical, channel).await;
    sqlx::query("UPDATE events SET repo_coordinate = NULL WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(historical.id.as_bytes().as_slice())
        .execute(&replica)
        .await
        .unwrap();
    q.offset = None;
    q.ids = Some(vec![historical.id.to_bytes().to_vec()]);
    assert_eq!(contents(&read(&q).await), ["replica-only historical chat"]);
    assert_eq!(count(&q).await, 1);
    assert_eq!(
        contents(&mentions().await),
        ["replica-only historical chat"]
    );
}

/// A Git candidate forces a fresh page and COUNT, even when the replica
/// still has channel membership the reader lost on the primary.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn kindless_replica_candidates_recheck_git_on_primary() {
    let (writer, writer_db) = ScratchDb::migrated(&admin_url().await, "git_probe_w").await;
    let (replica, replica_db) = ScratchDb::migrated(&admin_url().await, "git_probe_r").await;
    let owner = nostr::Keys::generate();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let channel = Uuid::new_v4();
    let public_channel = Uuid::new_v4();
    let base = 1_700_000_000;
    let chat = signed_event_at(&owner, "ordinary mixedquery", base);
    let repo = nostr::EventBuilder::new(nostr::Kind::Custom(30617), "repository mixedquery")
        .tag(nostr::Tag::identifier("app"))
        .custom_created_at(nostr::Timestamp::from(base + 1))
        .sign_with_keys(&owner)
        .unwrap();
    for pool in [&writer, &replica] {
        // Exercise deployments whose FTS projection includes Git metadata.
        // Empty migration-backed fixtures install a narrower allowlist in 0008.
        sqlx::raw_sql(
            "ALTER TABLE events DROP COLUMN search_tsv; \
             ALTER TABLE events ADD COLUMN search_tsv tsvector GENERATED ALWAYS AS (\
                 CASE WHEN kind IN (9, 30617) THEN to_tsvector('simple', content) END\
             ) STORED",
        )
        .execute(pool)
        .await
        .unwrap();
        seed_community_channel(pool, *community.as_uuid(), channel, &owner).await;
        sqlx::query("UPDATE channels SET visibility='private' WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(channel)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id) VALUES ($1, 'app', $2, $3)")
            .bind(community.as_uuid())
            .bind(owner.public_key().to_hex())
            .bind(channel)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
             VALUES ($1, $2, 'public chat', 'stream', 'open', $3)",
        )
        .bind(public_channel)
        .bind(community.as_uuid())
        .bind(owner.public_key().to_bytes().as_slice())
        .execute(pool)
        .await
        .unwrap();
        crate::test_support::insert_historical_event(pool, community, &chat, public_channel).await;
        crate::test_support::insert_historical_event(pool, community, &repo, channel).await;
        sqlx::query(
            "UPDATE events SET channel_id = NULL, repo_coordinate = $3 WHERE community_id=$1 AND id=$2",
        )
            .bind(community.as_uuid())
            .bind(repo.id.as_bytes().as_slice())
            .bind(format!("30617:{}:app", owner.public_key().to_hex()))
            .execute(pool)
            .await
            .unwrap();
    }
    let replica_only = signed_event_at(&owner, "ordinary replica", base + 2);
    crate::test_support::insert_historical_event(
        &replica,
        community,
        &replica_only,
        public_channel,
    )
    .await;
    let search = crate::SearchStore::connect(&DbConfig {
        database_url: writer_db.url().to_owned(),
        read_database_url: Some(replica_db.url().to_owned()),
        ..DbConfig::default()
    })
    .unwrap();
    let mut fts = crate::search::SearchQuery {
        community,
        q: "mixedquery".into(),
        channel_scope: crate::search::ChannelScope::Any,
        kinds: None,
        authors: None,
        since: None,
        until: None,
        page: 1,
        per_page: 1,
        mode: crate::search::SearchMode::FullText,
        sort: crate::search::SearchSort::Newest,
        from: None,
        has: Vec::new(),
    };
    let reader = crate::git_visibility::Reader {
        pubkey: owner.public_key().to_bytes(),
        channel_ids: None,
    };
    let hits = search
        .search_git_visible(&fts, reader.clone())
        .await
        .unwrap();
    assert_eq!(
        hits.hits[0].event_id,
        repo.id.to_bytes(),
        "positive Git search control"
    );
    let hit_key = [(repo.id.to_bytes(), repo.created_at.as_secs() as i64)];
    let hydrated = search
        .hydrate_git_visible(Scope::Community(community), &hit_key, reader.clone())
        .await
        .unwrap();
    assert_eq!(
        hydrated[0].event.id, repo.id,
        "positive Git hydration control"
    );
    // A writer of the bound channel is shown none of its Git metadata.
    let set_role = |role: &'static str| {
        let pools = [writer.clone(), replica.clone()];
        async move {
            for pool in pools {
                sqlx::query("UPDATE channel_members SET role = $3::member_role WHERE community_id=$1 AND channel_id=$2")
                    .bind(community.as_uuid())
                    .bind(channel)
                    .bind(role)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
    };
    set_role("writer").await;
    assert!(
        search
            .hydrate_git_visible(Scope::Community(community), &hit_key, reader.clone())
            .await
            .unwrap()
            .is_empty(),
        "a writer reads no Git metadata of its channel"
    );
    // Nor is it sent that metadata live.
    let live = Db::from_pools(writer.clone(), replica.clone());
    let stored = buzz_core::StoredEvent::new(repo.clone(), None);
    let recipient = || crate::git_visibility::Recipient {
        id: Uuid::nil(),
        pubkey: owner.public_key().to_bytes(),
        channel_ids: None,
    };
    assert!(
        live.repository_event_recipients(community, &stored, &[recipient()])
            .await
            .unwrap()
            .is_empty(),
        "a writer receives no Git metadata of its channel"
    );
    set_role("owner").await;
    assert_eq!(
        live.repository_event_recipients(community, &stored, &[recipient()])
            .await
            .unwrap(),
        [Uuid::nil()],
        "positive live Git delivery control"
    );
    sqlx::query(
        "UPDATE channel_members SET removed_at = now() WHERE community_id=$1 AND channel_id=$2",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .execute(&writer)
    .await
    .unwrap();
    let mut db = Db::from_pools(writer.clone(), replica);
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(30)));
    db.fence().force_open_for_tests(chrono::Utc::now());
    let mut query = EventQuery::for_community(community);
    query.ids = Some(vec![
        repo.id.to_bytes().to_vec(),
        chat.id.to_bytes().to_vec(),
    ]);
    query.limit = Some(1);
    query.git_reader = Some(reader.clone());
    let page = db
        .query_events_routed(query.scope(), "git_probe", &query)
        .await
        .unwrap();
    assert_eq!(
        page.iter().map(|row| row.event.id).collect::<Vec<_>>(),
        [chat.id]
    );
    assert_eq!(
        db.count_events_routed(query.scope(), "git_probe", &query)
            .await
            .unwrap(),
        1
    );
    let rows = db
        .query_events_routed_bounded(query.scope(), "git_probe", &query)
        .await
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.event.id).collect::<Vec<_>>(),
        [chat.id]
    );
    let hits = search
        .search_git_visible(&fts, reader.clone())
        .await
        .unwrap();
    assert_eq!(
        hits.hits[0].event_id,
        chat.id.to_bytes(),
        "primary fills the missed Git slot"
    );
    // Exhaust the application writer pool. The dedicated search pool can
    // still recheck and discard the previously authorized Git hit.
    let mut checked_out = Vec::new();
    for _ in 0..writer.options().get_max_connections() {
        checked_out.push(writer.acquire().await.unwrap());
    }
    let hydrated = search
        .hydrate_git_visible(
            Scope::Community(community),
            &hit_key,
            query.git_reader.unwrap(),
        )
        .await
        .expect("Git search hydration must not need an application writer connection");
    assert!(
        hydrated.is_empty(),
        "hydrate with current Git authorization"
    );
    drop(checked_out);
    eprintln!("Git visibility controls passed for page, COUNT, search, and hydration.");

    fts.q = "ordinary".into();
    let hits = search.search_git_visible(&fts, reader).await.unwrap();
    assert_eq!(
        hits.hits[0].event_id,
        replica_only.id.to_bytes(),
        "ordinary first page stays on replica"
    );
}

/// COUNT is bounded-only (rev 5 deletion-visibility rule): a
/// covered-eligible shape must NOT let a count take the covered arm.
/// With the budget unset the count reads the WRITER even with an open
/// fence; with the budget set and a fresh entry it reads the replica
/// under the bounded arm. Divergent row counts prove the serving pool.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn count_events_routed_is_bounded_only() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "cnt_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "cnt_r").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    // Writer: 2 rows. Replica: 1 row.
    for (i, content) in ["a", "b"].iter().enumerate() {
        let ev = signed_event_at(&author, content, base + i as u64);
        insert_top_level(&writer, community, channel, &ev).await;
    }
    let ev = signed_event_at(&author, "c", base);
    insert_top_level(&replica, community, channel, &ev).await;

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    // Covered-eligible shape on purpose: pinned + until. A count must
    // ignore that eligibility.
    let q = {
        let mut q = EventQuery::for_community(cid);
        q.channel_id = Some(channel);
        q.until = chrono::DateTime::from_timestamp((base + 60) as i64, 0);
        q
    };

    // Budget unset ⇒ bounded arm disabled ⇒ writer.
    let n = db
        .count_events_routed(q.scope(), "test_count", &q)
        .await
        .expect("count, gate off");
    assert_eq!(n, 2, "budget unset must count on the writer");

    // Budget set + fresh entry ⇒ bounded arm ⇒ replica.
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    let n = db
        .count_events_routed(q.scope(), "test_count", &q)
        .await
        .expect("count, gate on");
    assert_eq!(n, 1, "budget set must count on the replica (bounded)");

    // Entry older than the budget ⇒ bounded fails ⇒ writer. Covered
    // would still hold here (upper <= wall) — proving count never
    // consults it.
    db.fence().close();
    db.fence().force_open_for_tests_at(
        chrono::Utc::now(),
        std::time::Instant::now() - std::time::Duration::from_secs(10),
    );
    let n = db
        .count_events_routed(q.scope(), "test_count", &q)
        .await
        .expect("count, entry too old");
    assert_eq!(
        n, 2,
        "an over-budget entry must fail the count closed to the writer, \
             even when the covered arm would admit the shape"
    );
}

/// Routed relay-membership check: budget unset ⇒ writer; budget set +
/// fresh proved entry ⇒ replica (bounded arm); over-budget entry ⇒
/// writer. Divergent membership rows prove which pool answered.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn is_relay_member_is_bounded_routed_and_fails_closed() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "mem_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "mem_r").await;

    let community = Uuid::new_v4();
    for pool in [&writer, &replica] {
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("member-routing-{}.example", community.simple()))
            .execute(pool)
            .await
            .expect("insert community");
    }
    let cid = CommunityId::from_uuid(community);
    let writer_only = "aa".repeat(32);
    let replica_only = "bb".repeat(32);
    relay_members::add_relay_member(
        &writer,
        cid,
        &writer_only,
        "member",
        None,
        &nostr::Keys::generate(),
    )
    .await
    .map(|write| write.outcome)
    .expect("seed writer member");
    relay_members::add_relay_member(
        &replica,
        cid,
        &replica_only,
        "member",
        None,
        &nostr::Keys::generate(),
    )
    .await
    .map(|write| write.outcome)
    .expect("seed replica member");

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());

    // Budget unset ⇒ bounded arm disabled ⇒ writer.
    assert!(
        db.is_relay_member(Scope::Home(cid), &writer_only)
            .await
            .expect("gate off"),
        "budget unset must answer from the writer"
    );
    assert!(!db
        .is_relay_member(Scope::Home(cid), &replica_only)
        .await
        .unwrap());

    // Budget set + fresh entry ⇒ replica.
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    assert!(
        db.is_relay_member(Scope::Home(cid), &replica_only)
            .await
            .expect("gate on"),
        "budget set must answer from the replica"
    );
    assert!(!db
        .is_relay_member(Scope::Home(cid), &writer_only)
        .await
        .unwrap());

    // Entry older than the budget ⇒ fail closed to the writer. Close
    // first so no prior fresh entry can be the one proved (matches the
    // count test; today `force_open_for_tests_at` also clears the ring).
    db.fence().close();
    db.fence().force_open_for_tests_at(
        chrono::Utc::now(),
        std::time::Instant::now() - std::time::Duration::from_secs(10),
    );
    assert!(
        db.is_relay_member(Scope::Home(cid), &writer_only)
            .await
            .expect("entry too old"),
        "an over-budget entry must fail closed to the writer"
    );
}

/// The per-AUTH pending default-channel read is bounded-routed like
/// membership; the roster writers' read stays on the writer. A different
/// token on each pool proves which pool answered.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pending_default_channel_join_routed_reads_the_bounded_replica() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "pend_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "pend_r").await;

    let community = Uuid::new_v4();
    let pubkey = "cc".repeat(32);
    let (writer_token, replica_token) = (Uuid::new_v4(), Uuid::new_v4());
    for (pool, token) in [(&writer, writer_token), (&replica, replica_token)] {
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(format!("pending-routing-{}.example", community.simple()))
            .execute(pool)
            .await
            .expect("insert community");
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role, auto_join_pending) \
             VALUES ($1, $2, 'member', $3)",
        )
        .bind(community)
        .bind(&pubkey)
        .bind(token)
        .execute(pool)
        .await
        .expect("seed pending work");
    }
    let cid = CommunityId::from_uuid(community);
    let token = |pending: Option<relay_members::PendingDefaultChannelJoin>| {
        pending.expect("pending work").token
    };

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());

    // Budget unset ⇒ writer.
    let pending = db
        .pending_default_channel_join_routed(Scope::Home(cid), &pubkey)
        .await;
    assert_eq!(token(pending.expect("gate off")), writer_token);

    // Budget set + fresh entry ⇒ replica; the writer-only read ignores it.
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    let pending = db
        .pending_default_channel_join_routed(Scope::Home(cid), &pubkey)
        .await;
    assert_eq!(token(pending.expect("gate on")), replica_token);
    let pending = db
        .pending_default_channel_join(Scope::Home(cid), &pubkey)
        .await;
    assert_eq!(token(pending.expect("writer read")), writer_token);

    // Entry older than the budget ⇒ fail closed to the writer.
    db.fence().close();
    db.fence().force_open_for_tests_at(
        chrono::Utc::now(),
        std::time::Instant::now() - std::time::Duration::from_secs(10),
    );
    let pending = db
        .pending_default_channel_join_routed(Scope::Home(cid), &pubkey)
        .await;
    assert_eq!(token(pending.expect("entry too old")), writer_token);
}

/// Community separation across every routed seam, verified on
/// REPLICA-SERVED reads.
///
/// The pre-existing feed/event scoping tests prove the shared SQL
/// builders confine rows to one community, but they exercise those
/// builders through the WRITER wrapper. `_on` variants are
/// executor-only refactors, so scoping *should* be identical — this
/// test refuses to take that on faith and re-proves it through the
/// routed executor, on a snapshot the replica actually served.
///
/// Construction: two communities A and B exist in BOTH databases with
/// the same ids. The replica additionally holds a `replica-only` row in
/// each — divergent fixtures, so any row bearing that content proves
/// the replica (not the writer) served the read. Every assertion
/// requests A and demands B's rows never appear, including B's
/// `replica-only` row, which is the one a leaky predicate would surface.
/// A saturated reader must cost a routed read ONE reader acquire budget,
/// even when the Aurora capability cache is cold. A history read is then
/// rejected as retryable instead of moving to the writer; an authorization
/// read still falls back to the writer.
///
/// Regression test for a stacked-budget bug found at `9fa3c9c0b`: the
/// capability probe used to `acquire()` from the pool itself and return
/// `false` *uncached* on `PoolTimedOut`, so the routed read then spent a
/// SECOND `READER_ACQUIRE_TIMEOUT` inside `begin`. Measured 302ms against
/// a ~150ms documented bound. Boot priming
/// ([`Db::spawn_read_pool_boot_ping`]) hid it only when the boot ping
/// SUCCEEDED — and a reader that is unavailable at boot is exactly the
/// case the bound is specified for, so the two failures are correlated.
///
/// The fixture reproduces that state deliberately: a size-1 reader whose
/// sole connection is established and then HELD (so every further acquire
/// must time out), with `reader_aurora_identity` asserted cold. It routes
/// through `count_events_routed` rather than calling `proved_reader`
/// directly, because `buzz_db_route_decision` is emitted by `route_read`
/// — a direct call would prove the timing but never emit the label.
///
/// Timing uses an upper bound of 2x the budget minus a margin: it must
/// fail for two stacked budgets (~300ms) while tolerating scheduler
/// jitter on one (~150ms). Asserting a lower bound too would pin the
/// budget's own value, which `reader_acquire_timeout_is_the_documented_budget`
/// already covers.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn saturated_reader_spends_one_acquire_budget_and_rejects_history_reads() {
    let (seed, scratch) = ScratchDb::migrated(&admin_url().await, "one_budget").await;
    seed.close().await;
    let scratch_url = scratch.url().to_owned();

    // `Db::new` so the writer uses production session policy and the reader is the
    // real lazy `connect_read_pool` pool (warm floor of 1, 150ms
    // acquire timeout). Reader is sized 1 so holding one connection
    // saturates it.
    let mut db = Db::new(&DbConfig {
        database_url: scratch_url.clone(),
        read_database_url: Some(scratch_url),
        max_connections: 4,
        read_max_connections: Some(1),
        ..DbConfig::default()
    })
    .await
    .expect("connect armed Db with size-1 lazy reader");
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(Duration::from_secs(5)));

    let read_pool = db.read_pool.clone().expect("reader pool configured");
    // Establish and hold the reader's only connection: saturated. A fresh
    // connection can outlast the 150ms acquire budget on a loaded runner, and
    // the budget is under test only once the connection is held.
    let held = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match read_pool.acquire().await {
                Err(sqlx::Error::PoolTimedOut) => continue,
                connection => break connection,
            }
        }
    })
    .await
    .expect("reader connects within 5s")
    .expect("establish the reader's sole connection");
    assert_eq!(
        db.read_max_connections, 1,
        "reader max must report 1 for this fixture to test saturation"
    );
    assert_eq!(
        read_pool.size(),
        1,
        "the sole reader connection is established and held"
    );
    // The bug is only observable with the capability cache cold; if a
    // future change primes it here, this fixture would silently stop
    // discriminating.
    assert!(
        db.reader_aurora_identity.get().is_none(),
        "Aurora capability must be UNPRIMED (post-boot-ping-failure state)"
    );

    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let query = EventQuery::for_community(CommunityId::from_uuid(Uuid::new_v4()));

    // The recorder is installed thread-locally, so it must stay installed
    // across the `.await` — hence the guard form rather than
    // `with_local_recorder`, whose closure cannot host an await. The
    // `current_thread` flavor keeps the route decision on this thread; on
    // a multi-thread runtime the emit could land on a worker where no
    // local recorder is installed and the label assertions would vacuously
    // see an empty snapshot.
    let start = std::time::Instant::now();
    let rejected = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        db.count_events_routed(query.scope(), "one_budget_probe", &query)
            .await
    }
    .expect_err("a history read must not spill onto the writer");
    let elapsed = start.elapsed();

    assert!(
        matches!(rejected.driver(), Some(sqlx::Error::PoolTimedOut)),
        "the rejection must be the retryable pool timeout; got {rejected:?}"
    );
    assert!(
        elapsed < Duration::from_millis(250),
        "routed read must spend ONE {}ms acquire budget, not two; took {}ms",
        Db::READER_ACQUIRE_TIMEOUT.as_millis(),
        elapsed.as_millis()
    );
    assert_eq!(
        db.history_reads.available(),
        1,
        "a rejected history read must release its permit"
    );

    // An authorization read on the same saturated reader keeps the writer
    // fallback: only history reads are rejected.
    let is_member = {
        let _guard = metrics::set_default_local_recorder(&recorder);
        db.is_relay_member(
            Scope::Home(CommunityId::from_uuid(Uuid::new_v4())),
            &nostr::Keys::generate().public_key().to_hex(),
        )
        .await
    }
    .expect("authorization read falls back to the writer");
    assert!(!is_member, "writer answered on an empty scratch database");

    let reasons: std::collections::HashMap<(String, String), u64> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "buzz_db_route_decision")
        .map(|(key, _, _, value)| {
            let metrics_util::debugging::DebugValue::Counter(n) = value else {
                panic!("buzz_db_route_decision must be a counter");
            };
            let labels: Vec<_> = key.key().labels().collect();
            let get = |name: &str| {
                labels
                    .iter()
                    .find(|l| l.key() == name)
                    .map(|l| l.value().to_owned())
                    .unwrap_or_default()
            };
            ((get("decision"), get("reason")), n)
        })
        .collect();

    assert_eq!(
        reasons.get(&("rejected".to_owned(), "reader_acquire_timeout".to_owned())),
        Some(&1),
        "the history read must be rejected as reader_acquire_timeout; got {reasons:?}"
    );
    assert_eq!(
        reasons.get(&("writer".to_owned(), "reader_acquire_timeout".to_owned())),
        Some(&1),
        "only the authorization read may fall back to the writer; got {reasons:?}"
    );
    // `reader_validation_error` would mean we misclassified a timeout as a
    // broken reader, and `pool_busy` is the retired name — neither may
    // appear in ANY emitted label.
    assert!(
        !reasons
            .keys()
            .any(|(_, reason)| reason == "reader_validation_error" || reason == "pool_busy"),
        "no reader_validation_error or retired pool_busy label may be emitted; got {reasons:?}"
    );

    drop(held);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn routed_reads_are_confined_to_the_requested_community() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "sep_w").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "sep_r").await;

    let author = nostr::Keys::generate();
    let (comm_a, chan_a) = (Uuid::new_v4(), Uuid::new_v4());
    let (comm_b, chan_b) = (Uuid::new_v4(), Uuid::new_v4());
    for pool in [&writer, &replica] {
        seed_community_channel(pool, comm_a, chan_a, &author).await;
        seed_community_channel(pool, comm_b, chan_b, &author).await;
    }

    // A p-tag mention is what makes a row eligible for the mentions and
    // needs-action feeds. Kind 9 satisfies mentions + activity;
    // needs-action admits only approval/reminder kinds, so each
    // community also gets a kind-46010 row.
    let mentioned = nostr::Keys::generate();
    let mentioned_hex = mentioned.public_key().to_hex();
    let tagged_kind = |kind: u16, content: &str, secs: u64| {
        nostr::EventBuilder::new(nostr::Kind::Custom(kind), content)
            .tags([nostr::Tag::parse(["p", mentioned_hex.as_str()]).expect("p tag")])
            .custom_created_at(nostr::Timestamp::from(secs))
            .sign_with_keys(&author)
            .expect("sign event")
    };
    let tagged = |content: &str, secs: u64| tagged_kind(9, content, secs);

    let base = 1_700_000_000u64;
    // Shared rows (both DBs) + replica-only rows (divergence) per community.
    let a_shared = tagged("a-shared", base);
    let b_shared = tagged("b-shared", base + 1);
    for pool in [&writer, &replica] {
        insert_top_level(pool, comm_a, chan_a, &a_shared).await;
        insert_mentions(
            pool,
            crate::Scope::Channel(CommunityId::from_uuid(comm_a), chan_a),
            &a_shared,
        )
        .await
        .expect("mentions a-shared");
        insert_top_level(pool, comm_b, chan_b, &b_shared).await;
        insert_mentions(
            pool,
            crate::Scope::Channel(CommunityId::from_uuid(comm_b), chan_b),
            &b_shared,
        )
        .await
        .expect("mentions b-shared");
    }
    let a_replica_only = tagged("a-replica-only", base + 10);
    let b_replica_only = tagged("b-replica-only", base + 11);
    insert_top_level(&replica, comm_a, chan_a, &a_replica_only).await;
    insert_mentions(
        &replica,
        crate::Scope::Channel(CommunityId::from_uuid(comm_a), chan_a),
        &a_replica_only,
    )
    .await
    .expect("mentions a-replica-only");
    insert_top_level(&replica, comm_b, chan_b, &b_replica_only).await;
    insert_mentions(
        &replica,
        crate::Scope::Channel(CommunityId::from_uuid(comm_b), chan_b),
        &b_replica_only,
    )
    .await
    .expect("mentions b-replica-only");

    // Needs-action fixtures: approval kind, replica-only in BOTH
    // communities, so the assertion below is replica-served on A and
    // must still not see B's.
    let a_approval = tagged_kind(46010, "a-approval-replica-only", base + 20);
    let b_approval = tagged_kind(46010, "b-approval-replica-only", base + 21);
    insert_top_level(&replica, comm_a, chan_a, &a_approval).await;
    insert_mentions(
        &replica,
        crate::Scope::Channel(CommunityId::from_uuid(comm_a), chan_a),
        &a_approval,
    )
    .await
    .expect("mentions a-approval");
    insert_top_level(&replica, comm_b, chan_b, &b_approval).await;
    insert_mentions(
        &replica,
        crate::Scope::Channel(CommunityId::from_uuid(comm_b), chan_b),
        &b_approval,
    )
    .await
    .expect("mentions b-approval");

    let mut db = Db::from_pools(writer.clone(), replica.clone());
    db.fence().force_open_for_tests(chrono::Utc::now());
    db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
    let cid_a = CommunityId::from_uuid(comm_a);

    let contents = |evs: &[StoredEvent]| -> std::collections::BTreeSet<String> {
        evs.iter().map(|e| e.event.content.clone()).collect()
    };
    // Every routed seam must (a) have been served by the replica —
    // proven by a divergent row absent from the writer — and (b) contain
    // no row belonging to community B. All B fixtures are named `b-*`,
    // so the leak check is a single prefix scan.
    let assert_a_only = |rows: &[StoredEvent], marker: &str, seam: &str| {
        let got = contents(rows);
        assert!(
                got.contains(marker),
                "{seam}: must be replica-served (divergent row `{marker}` absent from writer); got {got:?}"
            );
        assert!(
            !got.iter().any(|c| c.starts_with("b-")),
            "{seam}: community B rows leaked into a community A read; got {got:?}"
        );
    };

    // 1. Generic query — covered arm (channel-pinned + `until`).
    let mut q = EventQuery::for_community(cid_a);
    q.channel_id = Some(chan_a);
    q.until = chrono::DateTime::from_timestamp((base + 60) as i64, 0);
    let rows = db
        .query_events_routed(q.scope(), "sep_query", &q)
        .await
        .expect("routed query");
    assert_a_only(&rows, "a-replica-only", "query_events_routed");

    // 2. Generic query — bounded arm (no channel pin at all, so a
    //    missing community predicate could not be masked by the pin).
    let unpinned = EventQuery::for_community(cid_a);
    let rows = db
        .query_events_routed_bounded(unpinned.scope(), "sep_query_bounded", &unpinned)
        .await
        .expect("routed bounded query");
    assert_a_only(&rows, "a-replica-only", "query_events_routed_bounded");

    // 3. COUNT — bounded-only. Community A holds 3 rows on the replica
    //    (shared + replica-only + approval) but only 1 on the writer,
    //    and 3 more exist in community B. Exactly 3 proves the read was
    //    both replica-served and community-confined.
    let count = db
        .count_events_routed(unpinned.scope(), "sep_count", &unpinned)
        .await
        .expect("routed count");
    assert_eq!(
        count, 3,
        "count must see A's three replica rows only — not B's, not the writer's one"
    );

    // 4. By-ID hydration — ids carry no channel pin, and B's ids are
    //    requested alongside A's. Only A's may hydrate.
    let hits: Vec<([u8; 32], i64)> = [&a_shared, &a_replica_only, &b_shared, &b_replica_only]
        .iter()
        .map(|e| (e.id.to_bytes(), e.created_at.as_secs() as i64))
        .collect();
    let rows = db
        .get_events_by_ids_at_routed(Scope::Community(cid_a), "sep_by_ids", &hits)
        .await
        .expect("routed by-ids");
    assert_a_only(&rows, "a-replica-only", "get_events_by_ids_at_routed");

    // 5-7. All three feed builders, each given BOTH channels as
    //      accessible — so only the community predicate can exclude B.
    let both = [chan_a, chan_b];
    let rows = db
        .query_feed_mentions_routed(
            Scope::User(cid_a, mentioned.public_key()),
            "sep_feed",
            &both,
            None,
            50,
        )
        .await
        .expect("routed mentions");
    assert_a_only(&rows, "a-replica-only", "query_feed_mentions_routed");

    let rows = db
        .query_feed_mentions(Scope::User(cid_a, mentioned.public_key()), &both, None, 50)
        .await
        .expect("primary mentions");
    assert_eq!(contents(&rows), ["a-shared".to_owned()].into());

    let rows = db
        .query_feed_needs_action_routed(
            Scope::User(cid_a, mentioned.public_key()),
            "sep_feed",
            &both,
            None,
            50,
        )
        .await
        .expect("routed needs action");
    assert_a_only(
        &rows,
        "a-approval-replica-only",
        "query_feed_needs_action_routed",
    );

    let rows = db
        .query_feed_activity_routed(Scope::Channels(cid_a, both.to_vec()), "sep_feed", None, 50)
        .await
        .expect("routed activity");
    assert_a_only(&rows, "a-replica-only", "query_feed_activity_routed");
}

/// D4: a LAZY reader pool (connect_lazy, never yet
/// used) must still let [`Db::spawn_fence_probe`] spawn — reader-down or
/// reader-idle at boot must not disable fence probing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lazy_reader_pool_still_spawns_fence_probe() {
    let (seed, scratch) = ScratchDb::migrated(&admin_url().await, "lazy_w").await;
    seed.close().await;

    let writer_url = scratch.url().to_owned();
    // Use the production writer policy and lazy `connect_read_pool`.
    let db = Db::new(&DbConfig {
        database_url: writer_url.clone(),
        read_database_url: Some(writer_url),
        max_connections: 2,
        ..DbConfig::default()
    })
    .await
    .expect("connect Db with lazy reader");

    let spawned = db.spawn_fence_probe();
    assert!(spawned, "a configured (lazy) reader must spawn the probe");
}

/// The fence probe must keep beating while every serving writer connection
/// is checked out. On the serving pool its beat queued behind request
/// traffic, so under load every pod's newest token aged past the
/// bounded-read budget and reads spilled onto the saturated writer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn fence_probe_beats_while_serving_writer_pool_is_exhausted() {
    let (seed, scratch) = ScratchDb::migrated(&admin_url().await, "fence_own_pool").await;
    seed.close().await;

    let url = scratch.url().to_owned();
    let db = Db::new(&DbConfig {
        database_url: url.clone(),
        read_database_url: Some(url),
        max_connections: 1,
        min_connections: 0,
        acquire_timeout_secs: 1,
        ..DbConfig::default()
    })
    .await
    .expect("connect armed Db with one serving writer connection");
    assert!(
        db.spawn_fence_probe(),
        "a configured reader must spawn the probe"
    );

    // Hold the serving writer pool's only connection for the whole test.
    let mut held = db.pool.acquire().await.expect("hold serving connection");
    let baseline = db.fence().newest().map(|entry| entry.token);

    // Two beats strictly after the hold: one in flight when the hold began
    // cannot satisfy this on its own.
    let mut beats = 0;
    let mut last = baseline;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while beats < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "probe stopped beating while the serving writer pool was exhausted"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        let newest = db.fence().newest().map(|entry| entry.token);
        if newest > last {
            beats += 1;
            last = newest;
        }
    }

    // The beats come from the probe's own, identifiable session.
    let probe_sessions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND application_name = $1",
    )
    .bind(replica_fence::PROBE_APPLICATION_NAME)
    .fetch_one(&mut *held)
    .await
    .expect("count probe sessions");
    assert_eq!(probe_sessions, 1, "the probe holds exactly one connection");
}

/// Thread replies: head fetch reads the writer; a FULL cursor page is
/// served by the replica; an UNDER-limit cursor page (candidate terminal
/// page) is re-run on the writer so a lagged replica can never truncate
/// the tail into a false EOF.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_replies_cursor_pages_route_to_replica_with_writer_terminal_verification() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "routing_tw").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "routing_tr").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let root = signed_event_at(&author, "root", base);
    for pool in [&writer, &replica] {
        insert_top_level(pool, community, channel, &root).await;
    }

    // Writer holds replies r1..r5; the lagged replica only has r1..r3.
    let replies: Vec<nostr::Event> = (1..=5)
        .map(|i| signed_event_at(&author, &format!("r{i}"), base + 10 * i as u64))
        .collect();
    for reply in &replies {
        insert_thread_reply(&writer, community, channel, &root, reply).await;
    }
    for reply in &replies[..3] {
        insert_thread_reply(&replica, community, channel, &root, reply).await;
    }

    let db = Db::from_pools(writer.clone(), replica.clone());
    // Open the fence through "now" — fixture history is far in the past.
    db.fence().force_open_for_tests(chrono::Utc::now());
    let cid = CommunityId::from_uuid(community);

    // Page 1 (no cursor) → writer.
    let page1 = db
        .get_thread_replies(Scope::Community(cid), root.id.as_bytes(), Some(10), 2, None)
        .await
        .expect("page 1");
    let contents: Vec<&str> = page1
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(contents, vec!["r1", "r2"], "head page from writer");

    // Page 2: replica serves a FULL page (r3 exists there) — but wait:
    // replica has r1..r3, page after r2 with limit 2 returns only [r3]
    // (under limit) → terminal-verification re-runs on the writer, which
    // returns [r3, r4]. A lag-truncated EOF must never surface.
    let cur2 = thread_cursor(page1.last().expect("page 1 non-empty"));
    let page2 = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            2,
            Some(&cur2),
        )
        .await
        .expect("page 2");
    let contents: Vec<&str> = page2
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(
        contents,
        vec!["r3", "r4"],
        "under-limit replica page must be re-verified on the writer"
    );

    // Full-page replica serve: with limit 1, the page after r2 is [r3] —
    // exactly `limit` rows, so the replica result stands. Prove it came
    // from the replica with a replica-only divergent reply.
    let ghost = signed_event_at(&author, "replica-only-ghost", base + 25);
    insert_thread_reply(&replica, community, channel, &root, &ghost).await;
    let page_replica = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur2),
        )
        .await
        .expect("full replica page");
    let contents: Vec<&str> = page_replica
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(
        contents,
        vec!["replica-only-ghost"],
        "a full cursor page must be served by the replica"
    );

    // Same query with no replica configured reads the writer and cannot
    // see the ghost.
    let db_writer_only = Db::from_pool(writer.clone());
    let page_writer = db_writer_only
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur2),
        )
        .await
        .expect("writer-only page");
    let contents: Vec<&str> = page_writer
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(contents, vec!["r3"], "unset replica falls back to writer");
}

/// Channel DESC scrollback, out-of-order commit adversary: the replica is
/// missing a MIDDLE row (`m2`) because a transaction with an older
/// client-signed `created_at` committed late and has not replayed yet.
/// The replica's cursor page would be `[m1]` — silently skipping `m2`
/// forever, since the next cursor advances past it. The fence must route
/// any cursor above it to the writer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn channel_cursor_above_fence_stays_on_writer_preventing_middle_hole() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "fence_cw").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "fence_cr").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let m1 = signed_event_at(&author, "m1", base);
    let m2 = signed_event_at(&author, "m2-late-commit", base + 10);
    let m3 = signed_event_at(&author, "m3", base + 20);
    let m4 = signed_event_at(&author, "m4", base + 30);
    for ev in [&m1, &m2, &m3, &m4] {
        insert_top_level(&writer, community, channel, ev).await;
    }
    // Replica replayed everything EXCEPT the late-committed m2.
    for ev in [&m1, &m3, &m4] {
        insert_top_level(&replica, community, channel, ev).await;
    }

    let db = Db::from_pools(writer.clone(), replica.clone());
    let cid = CommunityId::from_uuid(community);

    // Head page (writer): [m4, m3]; cursor lands on m3 (base+20).
    let head = db
        .get_channel_window(Scope::Channel(cid, channel), 2, None, None)
        .await
        .expect("head window");
    let cursor = head.next_cursor.expect("has_more implies next_cursor");

    // Fence closed → cursor page must come from the writer: m2 present.
    let contents = |w: &thread::ChannelWindow| -> Vec<String> {
        w.rows
            .iter()
            .map(|r| r.stored_event.event.content.clone())
            .collect()
    };
    let page_closed = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor.clone()), None)
        .await
        .expect("cursor page, fence closed");
    assert_eq!(
        contents(&page_closed),
        vec!["m2-late-commit".to_string(), "m1".to_string()],
        "fence closed: cursor pages route to the writer"
    );

    // Fence open but BELOW the cursor timestamp (covers base+5 only):
    // the cursor (base+20) is not covered → writer again.
    db.fence()
        .force_open_for_tests(chrono::DateTime::from_timestamp(base as i64 + 5, 0).expect("ts"));
    let page_below = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor.clone()), None)
        .await
        .expect("cursor page, fence below cursor");
    assert_eq!(
        contents(&page_below),
        vec!["m2-late-commit".to_string(), "m1".to_string()],
        "cursor above the fence must stay on the writer"
    );

    // Counterfactual pinning the hazard: were the fence (wrongly) open
    // through now, the replica would serve the page WITHOUT m2 — the
    // permanent-skip hole this fence exists to prevent.
    db.fence().force_open_for_tests(chrono::Utc::now());
    let page_hazard = db
        .get_channel_window(Scope::Channel(cid, channel), 10, Some(cursor), None)
        .await
        .expect("cursor page, fence wrongly open");
    assert_eq!(
        contents(&page_hazard),
        vec!["m1".to_string()],
        "fixture models the inversion: an over-open fence would skip m2"
    );
}

/// Thread ASC pagination, out-of-order commit adversary: the replica
/// holds a FULL page whose newest row (`r4`) has a later key than a
/// not-yet-replayed row (`r3`). The old under-limit check alone would
/// serve `[r4]` and the client cursor would advance past `r3` forever.
/// The fence rule (full AND tail ≤ fence) must send that page to the
/// writer instead.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_full_replica_page_above_fence_is_reverified_on_writer() {
    let (writer, _writer_db) = ScratchDb::migrated(&admin_url().await, "fence_tw").await;
    let (replica, _replica_db) = ScratchDb::migrated(&admin_url().await, "fence_tr").await;

    let author = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    seed_community_channel(&writer, community, channel, &author).await;
    seed_community_channel(&replica, community, channel, &author).await;

    let base = 1_700_000_000u64;
    let root = signed_event_at(&author, "root", base);
    for pool in [&writer, &replica] {
        insert_top_level(pool, community, channel, &root).await;
    }
    let replies: Vec<nostr::Event> = (1..=4)
        .map(|i| signed_event_at(&author, &format!("r{i}"), base + 10 * i as u64))
        .collect();
    for reply in &replies {
        insert_thread_reply(&writer, community, channel, &root, reply).await;
    }
    // Replica replayed r1, r2, r4 — the late-committed r3 is missing.
    for reply in [&replies[0], &replies[1], &replies[3]] {
        insert_thread_reply(&replica, community, channel, &root, reply).await;
    }

    let db = Db::from_pools(writer.clone(), replica.clone());
    let cid = CommunityId::from_uuid(community);

    // Fence covers r2 (base+20) but not r3/r4.
    db.fence()
        .force_open_for_tests(chrono::DateTime::from_timestamp(base as i64 + 20, 0).expect("ts"));

    // Page after r2 with limit 1: the replica would return the FULL page
    // [r4] — but its tail is above the fence, so the writer re-runs it
    // and returns [r3]. No skip.
    let page1 = db
        .get_thread_replies(Scope::Community(cid), root.id.as_bytes(), Some(10), 2, None)
        .await
        .expect("head page");
    let cur = thread_cursor(page1.last().expect("head page non-empty"));
    let page = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur),
        )
        .await
        .expect("cursor page");
    let contents: Vec<&str> = page
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(
        contents,
        vec!["r3"],
        "a full replica page above the fence must be re-run on the writer"
    );

    // Counterfactual: an over-open fence would serve the replica's [r4],
    // skipping r3 permanently.
    db.fence().force_open_for_tests(chrono::Utc::now());
    let hazard = db
        .get_thread_replies(
            Scope::Community(cid),
            root.id.as_bytes(),
            Some(10),
            1,
            Some(&cur),
        )
        .await
        .expect("hazard page");
    let contents: Vec<&str> = hazard
        .iter()
        .map(|r| r.stored_event.event.content.as_str())
        .collect();
    assert_eq!(
        contents,
        vec!["r4"],
        "fixture models the inversion: an over-open fence would skip r3"
    );
}

#[test]
fn writer_pool_safety_hook_is_single_and_composed() {
    let source = include_str!("mod.rs");
    let connect_pool = source
        .split("async fn connect_writer_pool")
        .nth(1)
        .and_then(|tail| tail.split("const READER_ACQUIRE_TIMEOUT").next())
        .expect("connect_writer_pool source block");
    assert_eq!(
        connect_pool.matches(".after_connect(").count(),
        1,
        "SQLx replaces after_connect hooks; writer safety must use exactly one"
    );
    assert!(connect_pool.contains("SHOW transaction_isolation"));
    assert!(connect_pool.contains("'lock_timeout'"));
    assert!(connect_pool.contains("'idle_in_transaction_session_timeout'"));
    assert!(connect_pool.contains("'statement_timeout'"));
    assert!(!connect_pool.contains("allow(unused_variables)"));

    let reader_doc = source
        .split("fn connect_read_pool")
        .next()
        .and_then(|prefix| prefix.rsplit("/// Connect the read-replica").next())
        .expect("reader pool documentation");
    assert!(reader_doc.contains("replica sessions are"));
    assert!(reader_doc.contains("read-only"));
    assert!(!reader_doc.contains("Db::connect_writer_pool"));
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn writer_pool_metrics_record_every_initial_connection_ready() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        max_connections: 2,
        min_connections: 2,
        ..DbConfig::default()
    })
    .await
    .expect("connect instrumented writer pool");
    let counters = connection_counters(&snapshotter);

    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_started_total",
            DbConnectionStep::WriterPool,
            None,
        ),
        1
    );
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::WriterPool,
            Some(DbConnectionOutcome::Succeeded),
        ),
        1
    );
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::PhysicalConnect,
            Some(DbConnectionOutcome::Succeeded),
        ),
        2
    );
    for step in [
        DbConnectionStep::SessionTimeouts,
        DbConnectionStep::Isolation,
    ] {
        assert_eq!(
            connection_counter(
                &counters,
                "buzz_db_connection_step_started_total",
                step,
                None,
            ),
            2,
            "every initial connection must start {}",
            step.as_str(),
        );
        assert_eq!(
            connection_counter(
                &counters,
                "buzz_db_connection_step_attempts_total",
                step,
                Some(DbConnectionOutcome::Succeeded),
            ),
            2,
            "every initial connection must complete {}",
            step.as_str(),
        );
    }
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Ready,
            Some(DbConnectionOutcome::Succeeded),
        ),
        2
    );
    db.pool.close().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn writer_pool_metrics_record_connection_created_after_startup() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let pool = Db::connect_writer_pool(&DbConfig {
        database_url: crate::test_support::database_url(),
        max_connections: 2,
        min_connections: 1,
        ..DbConfig::default()
    })
    .await
    .expect("connect instrumented size-one writer pool");
    let startup_counters = connection_counters(&snapshotter);
    assert_eq!(
        connection_counter(
            &startup_counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Ready,
            Some(DbConnectionOutcome::Succeeded),
        ),
        1
    );

    let first = pool.acquire().await.expect("hold initial connection");
    let second = pool
        .acquire()
        .await
        .expect("grow pool with a second connection");
    let growth_counters = connection_counters(&snapshotter);
    assert_eq!(
        connection_counter(
            &growth_counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Ready,
            Some(DbConnectionOutcome::Succeeded),
        ),
        1,
        "a post-startup pool growth connection must traverse the same instrumented safety hook"
    );
    assert_eq!(
        connection_counter(
            &growth_counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::PhysicalConnect,
            Some(DbConnectionOutcome::Succeeded),
        ),
        1,
    );

    drop(second);
    drop(first);
    pool.close().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn writer_pool_rejects_non_read_committed_database_default() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin");
    let (seed_pool, scratch) = ScratchDb::migrated(&admin_url().await, "writer_isolation").await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {} SET default_transaction_isolation = 'repeatable read'",
        scratch.name()
    )))
    .execute(&admin)
    .await
    .expect("set unsafe database default");
    seed_pool.close().await;

    let scratch_url = scratch.url().to_owned();
    let error = Db::new(&DbConfig {
        database_url: scratch_url,
        max_connections: 1,
        min_connections: 1,
        acquire_timeout_secs: 1,
        ..DbConfig::default()
    })
    .await
    .expect_err("writer pool must reject pinned-snapshot database defaults");
    assert!(
        error.to_string().contains("requires READ COMMITTED")
            || error.to_string().contains("pool timed out"),
        "unexpected isolation rejection: {error}"
    );
    let counters = connection_counters(&snapshotter);
    assert!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Isolation,
            Some(DbConnectionOutcome::Failed),
        ) > 0,
        "the failing production hook must record the isolation failure"
    );
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Ready,
            Some(DbConnectionOutcome::Succeeded),
        ),
        0,
        "an isolation-rejected connection must never reach ready"
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires Postgres"]
async fn writer_pool_metrics_stop_after_session_timeout_setup_failure() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let error = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        max_connections: 1,
        min_connections: 1,
        acquire_timeout_secs: 1,
        // The statement timeout is clamped before install; the lock timeout
        // is passed through, so it can still drive the setup failure.
        lock_timeout_ms: u64::MAX,
        ..DbConfig::default()
    })
    .await
    .expect_err("Postgres must reject an out-of-range lock timeout");
    assert!(
        error.to_string().contains("pool timed out")
            || error.to_string().contains("invalid value for parameter")
    );
    let counters = connection_counters(&snapshotter);

    assert!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::SessionTimeouts,
            Some(DbConnectionOutcome::Failed),
        ) > 0,
        "the failing production hook must record the timeout-setup failure"
    );
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_started_total",
            DbConnectionStep::Isolation,
            None,
        ),
        0,
        "a timeout-setup failure must stop before isolation"
    );
    assert_eq!(
        connection_counter(
            &counters,
            "buzz_db_connection_step_attempts_total",
            DbConnectionStep::Ready,
            Some(DbConnectionOutcome::Succeeded),
        ),
        0,
        "a timeout-setup failure must never reach ready"
    );
}

/// Session-timeout environment overrides retain PostgreSQL's `0 = disabled`
/// semantics and ignore invalid values.
#[test]
fn session_timeout_env_overlay_zero_passthrough_and_invalid_fallback() {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap();
    let keys = [
        "BUZZ_DB_LOCK_TIMEOUT_MS",
        "BUZZ_DB_IDLE_TXN_TIMEOUT_MS",
        "BUZZ_DB_STATEMENT_TIMEOUT_MS",
    ];
    let previous: Vec<_> = keys.iter().map(std::env::var_os).collect();
    let read = |config: DbConfig| {
        (
            config.lock_timeout_ms,
            config.idle_txn_timeout_ms,
            config.statement_timeout_ms,
        )
    };

    for key in keys {
        std::env::remove_var(key);
    }
    let unset = read(DbConfig::default().with_session_timeouts_from_env());

    std::env::set_var("BUZZ_DB_LOCK_TIMEOUT_MS", "2000");
    std::env::set_var("BUZZ_DB_IDLE_TXN_TIMEOUT_MS", "30000");
    std::env::set_var("BUZZ_DB_STATEMENT_TIMEOUT_MS", "10000");
    let overridden = read(DbConfig::default().with_session_timeouts_from_env());

    for key in keys {
        std::env::set_var(key, "0");
    }
    let zero = read(DbConfig::default().with_session_timeouts_from_env());

    for key in keys {
        std::env::set_var(key, "not-a-number");
    }
    let junk = read(DbConfig::default().with_session_timeouts_from_env());

    for (key, value) in keys.iter().zip(previous) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    let defaults = (
        DEFAULT_LOCK_TIMEOUT_MS,
        DEFAULT_IDLE_TXN_TIMEOUT_MS,
        DEFAULT_STATEMENT_TIMEOUT_MS,
    );
    assert_eq!(unset, defaults, "unset env must keep the defaults");
    assert_eq!(overridden, (2000, 30000, 10000));
    // The overlay passes an explicit 0 through; the writer constructor then
    // installs the maximum statement timeout for it (see
    // `writer_statement_timeout_is_always_bounded`).
    assert_eq!(zero, (0, 0, 0), "explicit 0 must pass through the overlay");
    assert_eq!(junk, defaults, "junk env must keep the defaults");
}

/// No writer session is unbounded: `0` and values above the maximum clamp to
/// [`MAX_STATEMENT_TIMEOUT_MS`]; in-range values pass through unchanged.
#[test]
fn writer_statement_timeout_is_always_bounded() {
    let effective = |statement_timeout_ms| {
        DbConfig {
            statement_timeout_ms,
            ..DbConfig::default()
        }
        .effective_statement_timeout_ms()
    };
    assert_eq!(
        DbConfig::default().effective_statement_timeout_ms(),
        120_000
    );
    assert_eq!(effective(0), MAX_STATEMENT_TIMEOUT_MS);
    assert_eq!(
        effective(MAX_STATEMENT_TIMEOUT_MS + 1),
        MAX_STATEMENT_TIMEOUT_MS
    );
    assert_eq!(effective(u64::MAX), MAX_STATEMENT_TIMEOUT_MS);
    assert_eq!(effective(30_000), 30_000);
    assert_eq!(MAX_STATEMENT_TIMEOUT_MS, 300_000);
}

/// Poll until the reader pool holds exactly `target` connections, all idle.
/// Returned and floor-maintenance connections land asynchronously, from
/// tasks sqlx spawns on drop.
async fn await_idle_floor(read_pool: &PgPool, target: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while read_pool.size() != target || read_pool.num_idle() != target as usize {
        assert!(
            Instant::now() < deadline,
            "reader pool never settled at {target} idle; size={} idle={}",
            read_pool.size(),
            read_pool.num_idle()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Through the production constructors, every writer session carries the
/// clamped statement timeout and every replica session the 20 s read
/// deadline. Mutation oracles: dropping the clamp leaves `0`/`10min` on the
/// writer; dropping the reader `after_connect` leaves the server default (`0`).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn session_statement_timeouts_bound_writer_and_reader_sessions() {
    let url = crate::test_support::database_url();
    for (configured, writer_expected) in [
        (DEFAULT_STATEMENT_TIMEOUT_MS, "2min"),
        (0, "5min"),
        (600_000, "5min"),
        (45_000, "45s"),
    ] {
        let db = Db::new(&DbConfig {
            database_url: url.clone(),
            read_database_url: Some(url.clone()),
            max_connections: 1,
            min_connections: 0,
            statement_timeout_ms: configured,
            ..DbConfig::default()
        })
        .await
        .expect("connect Db with reader");
        let writer: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&db.pool)
            .await
            .expect("writer timeout");
        assert_eq!(writer, writer_expected, "writer, configured {configured}");
        // Warm the reader the way the relay boots it: the routed-read acquire
        // budget is 150 ms, and a cold dial on a busy server can exceed it.
        let reader_pool = db.read_pool.clone().expect("reader configured");
        db.read_pool_boot_ping_for_tests().await;
        await_idle_floor(&reader_pool, 1).await;
        let reader: String = sqlx::query_scalar("SHOW statement_timeout")
            .fetch_one(&reader_pool)
            .await
            .expect("reader timeout");
        assert_eq!(reader, crate::event::READ_STATEMENT_TIMEOUT, "reader");
        db.pool.close().await;
        reader_pool.close().await;
    }
}

/// The production writer constructor installs all three timeout GUCs, bounds
/// ordinary lock waits, and exempts the intentional migration lock wait.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn session_timeouts_install_through_db_new_and_bound_lock_waits() {
    let (seed_pool, scratch) = ScratchDb::migrated(&admin_url().await, "session_timeouts").await;
    seed_pool.close().await;

    let scratch_url = scratch.url().to_owned();
    let db = Db::new(&DbConfig {
        database_url: scratch_url.clone(),
        max_connections: 2,
        lock_timeout_ms: 500,
        idle_txn_timeout_ms: 60_000,
        statement_timeout_ms: 0,
        ..DbConfig::default()
    })
    .await
    .expect("connect Db with session timeouts");

    let (lock, idle, statement): (String, String, String) = sqlx::query_as(
        "SELECT current_setting('lock_timeout'), \
                current_setting('idle_in_transaction_session_timeout'), \
                current_setting('statement_timeout')",
    )
    .fetch_one(&db.pool)
    .await
    .expect("read effective GUCs");
    assert_eq!(lock, "500ms");
    assert_eq!(idle, "1min");
    assert_eq!(
        statement, "5min",
        "a disabled statement timeout installs the maximum"
    );

    let mut holder = db.pool.acquire().await.expect("holder connection");
    sqlx::raw_sql("BEGIN; LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .expect("hold relation lock");
    let waited = std::time::Instant::now();
    let mut waiter_txn = db.pool.begin().await.expect("waiter transaction");
    let error = sqlx::query("LOCK TABLE events IN ACCESS SHARE MODE")
        .execute(&mut *waiter_txn)
        .await
        .expect_err("waiter must time out, not park");
    drop(waiter_txn);
    let code = match &error {
        sqlx::Error::Database(db_error) => db_error.code().map(|code| code.to_string()),
        other => panic!("expected database error, got {other:?}"),
    };
    assert_eq!(code.as_deref(), Some("55P03"));
    assert!(waited.elapsed() < std::time::Duration::from_secs(5));

    let mut advisory_holder = PgPool::connect(&scratch_url)
        .await
        .expect("advisory holder pool")
        .acquire()
        .await
        .expect("advisory holder conn")
        .detach();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(crate::deletion::SCHEMA_DESTRUCTION_LOCK_KEY)
        .execute(&mut advisory_holder)
        .await
        .expect("hold schema advisory lock");
    let release = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(crate::deletion::SCHEMA_DESTRUCTION_LOCK_KEY)
            .execute(&mut advisory_holder)
            .await;
        let _ = advisory_holder.close().await;
    });
    db.migrate()
        .await
        .expect("migrate must wait out the advisory holder");
    release.await.expect("release task");

    let _ = sqlx::query("ROLLBACK").execute(&mut *holder).await;
    drop(holder);
}

/// A writer transaction holding the shared replica-floor advisory lock, the
/// shape a floor-compliant writer takes before the exclusive probe can run.
async fn begin_replica_floor_locked_writer(db: &Db) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = db
        .pool
        .begin()
        .await
        .expect("begin floor-compliant writer tx");
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(crate::replica_fence::REPLICA_FLOOR_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .expect("take shared replica-floor lock");
    tx
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn replica_floor_writer_transaction_holds_shared_lock() {
    let (_seed_pool, scratch) =
        ScratchDb::migrated(&admin_url().await, "floor_writer_foundation").await;

    let scratch_url = scratch.url().to_owned();
    let db = Db::new(&DbConfig {
        database_url: scratch_url,
        max_connections: 3,
        ..DbConfig::default()
    })
    .await
    .expect("connect armed Db");

    let writer = begin_replica_floor_locked_writer(&db).await;

    let mut shared_contender = db.pool.begin().await.expect("begin shared contender");
    let shared_taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
        .bind(crate::replica_fence::REPLICA_FLOOR_LOCK_KEY)
        .fetch_one(&mut *shared_contender)
        .await
        .expect("probe shared floor lock");
    assert!(
        shared_taken,
        "compliant writer must allow another shared replica-floor lock holder"
    );
    shared_contender
        .rollback()
        .await
        .expect("rollback shared contender");

    let mut contender = db.pool.begin().await.expect("begin exclusive contender");
    let exclusive_taken: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(crate::replica_fence::REPLICA_FLOOR_LOCK_KEY)
        .fetch_one(&mut *contender)
        .await
        .expect("probe exclusive floor lock");
    assert!(
        !exclusive_taken,
        "compliant writer must hold the shared replica-floor advisory lock"
    );

    contender
        .rollback()
        .await
        .expect("rollback exclusive contender");
    writer.rollback().await.expect("rollback writer tx");
    db.pool.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn cluster_global_replica_floor_probe_waits_for_shared_writer_and_records_after_release() {
    let (_seed_pool, scratch) =
        ScratchDb::migrated(&admin_url().await, "floor_probe_foundation").await;

    let scratch_url = scratch.url().to_owned();
    let db = Db::new(&DbConfig {
        database_url: scratch_url,
        max_connections: 2,
        ..DbConfig::default()
    })
    .await
    .expect("connect armed Db");

    let token_before: i64 = sqlx::query_scalar("SELECT token FROM replica_heartbeat WHERE id = 1")
        .fetch_one(&db.pool)
        .await
        .expect("read token before probe");

    let writer = begin_replica_floor_locked_writer(&db).await;

    let probe_pool = db.pool.clone();
    let probe_fence = std::sync::Arc::clone(db.fence());
    let mut probing = tokio::spawn(async move {
        crate::replica_fence::probe_once(&probe_pool, probe_fence.as_ref()).await
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut probing)
            .await
            .is_err(),
        "probe must wait for the exclusive floor lock while compliant writer is open"
    );

    writer
        .rollback()
        .await
        .expect("release shared floor writer");
    let entry = tokio::time::timeout(std::time::Duration::from_secs(5), probing)
        .await
        .expect("probe must complete after writer release")
        .expect("probe task")
        .expect("probe succeeds");

    assert_eq!(
        entry.token,
        token_before + 1,
        "existing handshake must publish one token via probe_once"
    );
    assert_eq!(
        db.fence().verified_through(),
        Some(entry.fence_wall),
        "probe entry must be retained in the in-memory fence ring"
    );

    db.pool.close().await;
}

// ---- Statement-deadline cancellation vs. replica fallback ----------------
//
// A replica read cancelled by `statement_timeout` (SQLSTATE 57014) must be
// surfaced, not re-run on the writer (policy on
// `DbError::is_statement_cancelled`); the relay maps it to a distinct
// non-retried "query timed out". Every other replica failure keeps failing
// closed to the writer.

/// Writer and replica scratch DBs holding one root plus an `e`-tagged reply
/// that mentions `mentioned` — the writer copy says "writer-reply" so a
/// writer re-run is observable. Returns the reply-targeted query shape.
/// Dropping the fixture drops both databases.
struct EtagFixture {
    admin: PgPool,
    writer: PgPool,
    _writer_db: ScratchDb,
    replica: PgPool,
    replica_db: ScratchDb,
    cid: CommunityId,
    channel: Uuid,
    root_hex: String,
    root_seconds: i64,
    mentioned_hex: String,
}

async fn e_tag_fixture(prefix: &str) -> EtagFixture {
    let admin = PgPool::connect(&admin_url().await)
        .await
        .expect("connect admin");
    let (writer, writer_db) = ScratchDb::migrated(&admin_url().await, &format!("{prefix}_w")).await;
    let (replica, replica_db) =
        ScratchDb::migrated(&admin_url().await, &format!("{prefix}_r")).await;
    let author = nostr::Keys::generate();
    let mentioned = nostr::Keys::generate();
    let community = Uuid::new_v4();
    let channel = Uuid::new_v4();
    let base = 1_700_000_000u64;
    let root = signed_event_at(&author, "root", base);
    for (pool, content) in [(&writer, "writer-reply"), (&replica, "replica-reply")] {
        seed_community_channel(pool, community, channel, &author).await;
        insert_top_level(pool, community, channel, &root).await;
        let reply = nostr::EventBuilder::new(nostr::Kind::Custom(9), content)
            .tags([
                nostr::Tag::event(root.id),
                nostr::Tag::public_key(mentioned.public_key()),
            ])
            .custom_created_at(nostr::Timestamp::from(base + 10))
            .sign_with_keys(&author)
            .expect("sign reply");
        insert_top_level(pool, community, channel, &reply).await;
        insert_mentions(
            pool,
            crate::Scope::Channel(CommunityId::from_uuid(community), channel),
            &reply,
        )
        .await
        .expect("insert mentions");
    }
    EtagFixture {
        admin,
        writer,
        _writer_db: writer_db,
        replica,
        replica_db,
        cid: CommunityId::from_uuid(community),
        channel,
        root_hex: root.id.to_hex(),
        root_seconds: base as i64,
        mentioned_hex: mentioned.public_key().to_hex(),
    }
}

impl EtagFixture {
    fn e_tag_query(&self) -> EventQuery {
        let mut q = EventQuery::for_community(self.cid);
        q.e_tags = Some(vec![self.root_hex.clone(), "00".repeat(32)]);
        q
    }

    /// A routed `Db` whose reader pool connects fresh (so it picks up any
    /// `ALTER DATABASE` settings made on the replica), with the fence open
    /// and a bounded budget so unpinned reads route to the replica.
    async fn routed_db(&self) -> Db {
        let reader = PgPool::connect(self.replica_db.url())
            .await
            .expect("connect reader");
        let mut db = Db::from_pools(self.writer.clone(), reader);
        db.fence().force_open_for_tests(chrono::Utc::now());
        db.set_replica_read_max_age_for_tests(Some(std::time::Duration::from_secs(5)));
        db
    }
}

fn contents(rows: &[StoredEvent]) -> Vec<&str> {
    rows.iter().map(|e| e.event.content.as_str()).collect()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn replica_statement_cancel_propagates_without_writer_rerun() {
    let fx = e_tag_fixture("cxl").await;
    // A short operator cap on the replica (kept, not raised, by the e-tag
    // deadline), plus a lock that parks every `events` read past it: the
    // heartbeat proof still succeeds, then the routed read is cancelled.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {} SET statement_timeout = '300ms'",
        fx.replica_db.name()
    )))
    .execute(&fx.admin)
    .await
    .expect("set replica statement_timeout");
    let db = fx.routed_db().await;
    let q = fx.e_tag_query();
    let mentioned = nostr::PublicKey::from_hex(&fx.mentioned_hex).expect("hex");
    let channels = [fx.channel];

    // Healthy control: the replica serves before it is locked.
    let rows = db
        .query_events_routed(q.scope(), "t_cxl", &q)
        .await
        .expect("healthy");
    assert!(
        contents(&rows).contains(&"replica-reply"),
        "fixture must route to replica"
    );
    let rows = db
        .query_feed_mentions_routed(Scope::User(fx.cid, mentioned), "t_cxl", &channels, None, 10)
        .await
        .expect("healthy mentions");
    assert_eq!(contents(&rows), vec!["replica-reply"]);

    let mut locker = fx.replica.begin().await.expect("begin locker");
    sqlx::query("LOCK TABLE events, relay_members IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .expect("lock replica events and relay_members");

    let cancelled = |r: crate::Result<()>, what: &str| match r {
        Err(e) => assert!(e.is_statement_cancelled(), "{what}: want 57014, got {e}"),
        Ok(()) => panic!("{what}: replica cancel was re-run on the writer"),
    };
    cancelled(
        db.query_events_routed(q.scope(), "t_cxl", &q)
            .await
            .map(drop),
        "query_events_routed",
    );
    cancelled(
        db.query_events_routed_bounded(q.scope(), "t_cxl", &q)
            .await
            .map(drop),
        "query_events_routed_bounded",
    );
    cancelled(
        db.count_events_routed(q.scope(), "t_cxl", &q)
            .await
            .map(drop),
        "count_events_routed",
    );
    let root_id: [u8; 32] = hex::decode(&fx.root_hex)
        .expect("hex")
        .try_into()
        .expect("32-byte id");
    cancelled(
        db.get_events_by_ids_at_routed(
            Scope::Community(fx.cid),
            "t_cxl",
            &[(root_id, fx.root_seconds)],
        )
        .await
        .map(drop),
        "get_events_by_ids_at_routed",
    );
    // The routed reads with their own SQL (feed, thread, channel window,
    // relay membership) fall back to the writer on replica failure, but not
    // on a cancel: the writer would repeat the same expensive work.
    cancelled(
        db.query_feed_mentions_routed(Scope::User(fx.cid, mentioned), "t_cxl", &channels, None, 10)
            .await
            .map(drop),
        "query_feed_mentions_routed",
    );
    cancelled(
        db.query_feed_needs_action_routed(
            Scope::User(fx.cid, mentioned),
            "t_cxl",
            &channels,
            None,
            10,
        )
        .await
        .map(drop),
        "query_feed_needs_action_routed",
    );
    cancelled(
        db.query_feed_activity_routed(
            Scope::Channels(fx.cid, channels.to_vec()),
            "t_cxl",
            None,
            10,
        )
        .await
        .map(drop),
        "query_feed_activity_routed",
    );
    cancelled(
        db.get_thread_replies(Scope::Community(fx.cid), &root_id, None, 10, None)
            .await
            .map(drop),
        "get_thread_replies",
    );
    cancelled(
        db.get_channel_window_with_session(Scope::Channel(fx.cid, fx.channel), 10, None, None)
            .await
            .map(drop),
        "get_channel_window_with_session",
    );
    cancelled(
        db.is_relay_member(Scope::Home(fx.cid), &fx.mentioned_hex)
            .await
            .map(drop),
        "is_relay_member",
    );

    locker.rollback().await.expect("unlock");
    drop(db);
}

/// [`replica_statement_cancel_propagates_without_writer_rerun`] for the
/// request-scoped [`ReadSession`]: a cancelled aux read inside the proved
/// replica transaction surfaces 57014 and does not degrade to the writer.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn read_session_statement_cancel_propagates_without_writer_rerun() {
    let fx = e_tag_fixture("scxl").await;
    let db = fx.routed_db().await;
    let reader_tx = db
        .read_pool
        .as_ref()
        .expect("reader pool")
        .begin()
        .await
        .expect("begin reader tx");
    let mut session = ReadSession {
        inner: ReadSessionInner::Replica {
            tx: super::history_reads::ReaderTx::new(reader_tx, None),
            writer: fx.writer.clone(),
        },
    };
    let rows = session
        .query_events(&fx.e_tag_query())
        .await
        .expect("healthy");
    assert_eq!(contents(&rows), vec!["replica-reply"]);

    // Force the next statement in the session over a short cap.
    let ReadSessionInner::Replica { tx, .. } = &mut session.inner else {
        unreachable!()
    };
    sqlx::query("SET LOCAL statement_timeout = '50ms'")
        .execute(&mut ***tx)
        .await
        .expect("cap session");
    let mut locker = fx.replica.begin().await.expect("begin locker");
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .expect("lock replica events");

    match session.query_events(&fx.e_tag_query()).await {
        Err(e) => assert!(e.is_statement_cancelled(), "want 57014, got {e}"),
        Ok(rows) => panic!("cancel re-ran on the writer: {:?}", contents(&rows)),
    }
    assert!(
        session.is_replica(),
        "a cancel must not degrade the session"
    );

    locker.rollback().await.expect("unlock");
    drop(session);
    drop(db);
}

/// Cancels (57014) the backend on `db_name` parked behind a lock. The thread
/// window sets its own 1s `lock_timeout`, which would otherwise fire (55P03)
/// before any statement cap.
async fn cancel_lock_waiter(admin: &PgPool, db_name: &str) {
    for _ in 0..150 {
        let pid: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE datname = $1 AND wait_event_type = 'Lock' LIMIT 1",
        )
        .bind(db_name)
        .fetch_optional(admin)
        .await
        .expect("poll lock waiters");
        if let Some(pid) = pid {
            let cancelled: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
                .bind(pid)
                .fetch_one(admin)
                .await
                .expect("cancel lock waiter");
            assert!(cancelled, "pg_cancel_backend({pid}) refused");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("no lock waiter appeared on {db_name}");
}

/// The thread-window reads keep the same rule as the routed reads above: a
/// replica cancel surfaces 57014. The writer copy is unlocked, so a writer
/// re-run would succeed and fail the test.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_window_statement_cancel_propagates_without_writer_rerun() {
    use crate::thread_window::{AuxQuery, ScanBudget};
    let fx = e_tag_fixture("twcxl").await;
    let db = fx.routed_db().await;
    let request = buzz_core::thread_window::Request::parse(&serde_json::json!({
        "thread_window": true, "#h": [fx.channel], "#e": [fx.root_hex],
        "kinds": [9], "limit": 10,
    }))
    .expect("thread window request");

    // Healthy control: the window is served from the replica.
    let (_, session) = db
        .get_thread_window_with_session(
            Scope::Channel(fx.cid, request.channel),
            &request,
            &mut ScanBudget::default(),
        )
        .await
        .expect("healthy window");
    assert!(session.is_replica(), "fixture must route to replica");
    drop(session);

    let mut locker = fx.replica.begin().await.expect("begin locker");
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .expect("lock replica events");

    let mut budget = ScanBudget::default();
    let (window, ()) = tokio::join!(
        db.get_thread_window_with_session(
            Scope::Channel(fx.cid, request.channel),
            &request,
            &mut budget
        ),
        cancel_lock_waiter(&fx.admin, fx.replica_db.name()),
    );
    match window {
        Err(e) => assert!(e.is_statement_cancelled(), "window: want 57014, got {e}"),
        Ok(_) => panic!("window: replica cancel was re-run on the writer"),
    }

    // Auxiliary scan on a proved replica session: a cancel neither re-runs on
    // the writer nor degrades the session for the rest of the request.
    let reader_tx = db
        .read_pool
        .as_ref()
        .expect("reader pool")
        .begin()
        .await
        .expect("begin reader tx");
    let mut session = ReadSession {
        inner: ReadSessionInner::Replica {
            tx: super::history_reads::ReaderTx::new(reader_tx, None),
            writer: fx.writer.clone(),
        },
    };
    let ReadSessionInner::Replica { tx, .. } = &mut session.inner else {
        unreachable!()
    };
    sqlx::query("SET LOCAL statement_timeout = '50ms'")
        .execute(&mut ***tx)
        .await
        .expect("cap session");
    let targets = [fx.root_hex.clone()];
    let accessible = [fx.channel];
    let aux = AuxQuery {
        community: fx.cid,
        targets: &targets,
        kinds: &[40003],
        reader: crate::git_visibility::Reader {
            pubkey: [42; 32],
            channel_ids: None,
        },
        accessible: &accessible,
        cursor: None,
        since: None,
    };
    match session
        .thread_window_aux(&aux, &mut ScanBudget::default())
        .await
    {
        Err(e) => assert!(e.is_statement_cancelled(), "aux: want 57014, got {e}"),
        Ok(_) => panic!("aux: replica cancel was re-run on the writer"),
    }
    assert!(
        session.is_replica(),
        "aux: a cancel must not degrade the session"
    );

    locker.rollback().await.expect("unlock");
    drop(session);
    drop(db);
}

/// An auxiliary scan on a proved replica session that is dropped while it
/// waits on the replica names the reader on its span. The route is set
/// before the scan awaits; set after it, a cancelled scan would export the
/// macro's `writer` default.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn cancelled_thread_window_aux_names_the_replica_session() {
    use crate::thread_window::{AuxQuery, ScanBudget};
    let fx = e_tag_fixture("twaxd").await;
    let db = fx.routed_db().await;
    let reader_tx = db
        .read_pool
        .as_ref()
        .expect("reader pool")
        .begin()
        .await
        .expect("begin reader tx");
    let mut session = ReadSession {
        inner: ReadSessionInner::Replica {
            tx: super::history_reads::ReaderTx::new(reader_tx, None),
            writer: fx.writer.clone(),
        },
    };
    let mut locker = fx.replica.begin().await.expect("begin locker");
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *locker)
        .await
        .expect("lock replica events");
    let targets = [fx.root_hex.clone()];
    let accessible = [fx.channel];
    let aux = AuxQuery {
        community: fx.cid,
        targets: &targets,
        kinds: &[40003],
        reader: crate::git_visibility::Reader {
            pubkey: [42; 32],
            channel_ids: None,
        },
        accessible: &accessible,
        cursor: None,
        since: None,
    };
    let mut budget = ScanBudget::default();
    let (outcome, fields) = super::span_route_tests::named_records(tokio::time::timeout(
        std::time::Duration::from_millis(300),
        session.thread_window_aux(&aux, &mut budget),
    ))
    .await;
    assert!(
        outcome.is_err(),
        "the scan must still be waiting on the lock"
    );
    let span = "thread_window_aux";
    assert_eq!(fields.once(span, "db.pool.role"), Some("reader"));
    assert_eq!(fields.once(span, "db.route.decision"), Some("replica"));
    assert_eq!(fields.once(span, "db.route.reason"), Some("session"));
    assert_eq!(fields.once(span, "error.type"), None);

    locker.rollback().await.expect("unlock");
    drop(session);
    drop(db);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn replica_non_cancel_failure_still_falls_back_to_writer() {
    let fx = e_tag_fixture("nfb").await;
    let db = fx.routed_db().await;
    let q = fx.e_tag_query();
    let rows = db
        .query_events_routed(q.scope(), "t_nfb", &q)
        .await
        .expect("healthy");
    assert!(
        contents(&rows).contains(&"replica-reply"),
        "fixture must route to replica"
    );

    // Break the replica after the proof point (heartbeat table intact).
    sqlx::query("DROP TABLE events CASCADE")
        .execute(&fx.replica)
        .await
        .expect("drop replica events");

    for rows in [
        db.query_events_routed(q.scope(), "t_nfb", &q).await,
        db.query_events_routed_bounded(q.scope(), "t_nfb", &q).await,
    ] {
        let rows = rows.expect("non-cancel failure must fall back");
        assert!(
            contents(&rows).contains(&"writer-reply"),
            "{:?}",
            contents(&rows)
        );
    }
    assert_eq!(
        db.count_events_routed(q.scope(), "t_nfb", &q)
            .await
            .expect("count falls back"),
        1
    );

    drop(db);
}

/// The `#p`-joined SELECT (fenced, `e.` column prefix) and the COUNT `ANY`
/// path, executed with real bound values rather than only rendered SQL.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn e_tag_any_runs_with_real_binds_on_p_join_and_count() {
    let fx = e_tag_fixture("pjn").await;
    let mut q = fx.e_tag_query();

    let rows = event::query_events(&fx.writer, &q)
        .await
        .expect("e-tag select");
    assert_eq!(contents(&rows), vec!["writer-reply"]);
    assert_eq!(
        event::count_events(&fx.writer, &q)
            .await
            .expect("e-tag count"),
        1
    );

    q.p_tag_hex = Some(fx.mentioned_hex.clone());
    let rows = event::query_events(&fx.writer, &q)
        .await
        .expect("#p + e-tag select");
    assert_eq!(contents(&rows), vec!["writer-reply"]);
    assert_eq!(
        event::count_events(&fx.writer, &q)
            .await
            .expect("#p + e-tag count"),
        1
    );

    q.p_tag_hex = Some("11".repeat(32));
    assert!(event::query_events(&fx.writer, &q)
        .await
        .expect("miss")
        .is_empty());
    assert_eq!(
        event::count_events(&fx.writer, &q)
            .await
            .expect("miss count"),
        0
    );
}

#[path = "tests/thread_window_postgres_tests.rs"]
mod thread_window_postgres_tests;

#[path = "tests/listed_channel_name_postgres_tests.rs"]
mod listed_channel_name_postgres_tests;

#[path = "tests/auto_join_index_postgres_tests.rs"]
mod auto_join_index_postgres_tests;

#[path = "tests/virtual_allowlist_index_postgres_tests.rs"]
mod virtual_allowlist_index_postgres_tests;

#[path = "tests/moderation_not_null_postgres_tests.rs"]
mod moderation_not_null_postgres_tests;

#[path = "tests/reader_pool_postgres_tests.rs"]
mod reader_pool_postgres_tests;

#[path = "tests/writer_pool_postgres_tests.rs"]
mod writer_pool_postgres_tests;

#[path = "tests/event_hydration_postgres_tests.rs"]
mod event_hydration_postgres_tests;

/// `insert_event_with_serving_write_guard` indexes mentions in the event's own
/// transaction, and an indexing failure stays best-effort: the savepoint rolls
/// back only the mention rows, never the event.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn serving_write_guard_insert_indexes_mentions_in_event_transaction() {
    use nostr::{EventBuilder, Keys, Kind, Tag};

    let db = setup_db().await;
    let community = db
        .ensure_configured_community(
            Scope::Fleet,
            &format!("serving-mentions-{}.example", Uuid::new_v4().simple()),
        )
        .await
        .expect("create serving-write mention community")
        .id;
    let store = db.deletion_store();
    let lease = store
        .acquire_serving_write_lease(
            community,
            "mention_index_test",
            "mention-index-test",
            std::time::Duration::from_secs(30),
        )
        .await
        .expect("acquire serving-write lease");
    let mentioned = Keys::generate().public_key().to_hex();
    let build = |content: &str| {
        EventBuilder::new(Kind::TextNote, content)
            .tags([Tag::parse(["p", mentioned.as_str()]).expect("p tag")])
            .sign_with_keys(&Keys::generate())
            .expect("sign event")
    };
    let counts = |event_id: Vec<u8>| {
        let pool = db.pool.clone();
        async move {
            let live: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM events \
                 WHERE community_id = $1 AND id = $2 AND deleted_at IS NULL",
            )
            .bind(community.as_uuid())
            .bind(&event_id)
            .fetch_one(&pool)
            .await
            .expect("count live events");
            let mentions: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM event_mentions WHERE community_id = $1 AND event_id = $2",
            )
            .bind(community.as_uuid())
            .bind(&event_id)
            .fetch_one(&pool)
            .await
            .expect("count mentions");
            (live, mentions)
        }
    };

    // Pin in-transaction indexing: the mention insert must run in the same
    // top-level transaction that inserted the event row. A post-commit index
    // runs in a later transaction, raises here, is logged as a warning, and
    // leaves zero mentions.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION test_require_event_tx_mentions() RETURNS trigger AS $$ \
         BEGIN \
             IF NEW.community_id = '{}'::uuid AND NOT EXISTS ( \
                 SELECT 1 FROM events \
                 WHERE community_id = NEW.community_id AND id = NEW.event_id \
                   AND xmin = pg_current_xact_id()::xid) THEN \
                 RAISE EXCEPTION 'test: post-commit mention'; \
             END IF; \
             RETURN NEW; \
         END; $$ LANGUAGE plpgsql",
        community.as_uuid()
    )))
    .execute(&db.pool)
    .await
    .expect("create same-transaction mention function");
    sqlx::query(
        "CREATE TRIGGER trg_test_require_event_tx_mentions BEFORE INSERT ON event_mentions \
         FOR EACH ROW EXECUTE FUNCTION test_require_event_tx_mentions()",
    )
    .execute(&db.pool)
    .await
    .expect("install same-transaction mention trigger");

    let indexed = build("indexed");
    let result = db
        .insert_event_with_serving_write_guard(Scope::Home(community), &lease, &indexed)
        .await;

    sqlx::query("DROP TRIGGER trg_test_require_event_tx_mentions ON event_mentions")
        .execute(&db.pool)
        .await
        .expect("drop same-transaction mention trigger");
    sqlx::query("DROP FUNCTION test_require_event_tx_mentions()")
        .execute(&db.pool)
        .await
        .expect("drop same-transaction mention function");

    let (_, inserted) = result.expect("guarded insert");
    assert!(inserted);
    assert_eq!(
        counts(indexed.id.as_bytes().to_vec()).await,
        (1, 1),
        "mentions must be indexed in the event's own transaction"
    );

    // Make mention indexing fail for this community only. Without the
    // savepoint the aborted statement poisons the event transaction and the
    // commit fails.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION test_reject_mentions() RETURNS trigger AS $$ \
         BEGIN \
             IF NEW.community_id = '{}'::uuid THEN \
                 RAISE EXCEPTION 'test: mention indexing rejected'; \
             END IF; \
             RETURN NEW; \
         END; $$ LANGUAGE plpgsql",
        community.as_uuid()
    )))
    .execute(&db.pool)
    .await
    .expect("create mention rejection function");
    sqlx::query(
        "CREATE TRIGGER trg_test_reject_mentions BEFORE INSERT ON event_mentions \
         FOR EACH ROW EXECUTE FUNCTION test_reject_mentions()",
    )
    .execute(&db.pool)
    .await
    .expect("install mention rejection trigger");

    let rejected = build("mention indexing fails");
    let result = db
        .insert_event_with_serving_write_guard(Scope::Home(community), &lease, &rejected)
        .await;

    sqlx::query("DROP TRIGGER trg_test_reject_mentions ON event_mentions")
        .execute(&db.pool)
        .await
        .expect("drop mention rejection trigger");
    sqlx::query("DROP FUNCTION test_reject_mentions()")
        .execute(&db.pool)
        .await
        .expect("drop mention rejection function");

    let (_, inserted) = result.expect("mention failure must not reject the event");
    assert!(inserted);
    assert_eq!(counts(rejected.id.as_bytes().to_vec()).await, (1, 0));

    assert!(store
        .release_serving_write_lease(&lease)
        .await
        .expect("release serving-write lease"));
}

#[path = "tests/pool_release_postgres_tests.rs"]
mod pool_release_postgres_tests;

/// `Db::session_identity` reports the session's real read-only state, so
/// `buzz-admin partition-audit` can refuse a session that could write.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn session_identity_reports_database_and_read_only_state() {
    let database_url = crate::test_support::database_url();
    let config = |read_only: bool| DbConfig {
        database_url: database_url.clone(),
        max_connections: 1,
        min_connections: 0,
        default_transaction_read_only: read_only,
        ..DbConfig::default()
    };

    let read_only = Db::new(&config(true)).await.expect("connect read-only Db");
    let identity = read_only
        .session_identity()
        .await
        .expect("read-only session identity");
    let database = database_url
        .rsplit('/')
        .next()
        .and_then(|tail| tail.split('?').next())
        .expect("test url names its database");
    assert_eq!(identity.database, database);
    assert_eq!(identity.schema, "public");
    assert!(!identity.user.is_empty());
    assert!(identity.default_transaction_read_only);
    assert!(identity.transaction_read_only);
    assert!(identity.is_read_only());
    read_only.pool.close().await;

    let writer = Db::new(&config(false)).await.expect("connect writer Db");
    let identity = writer
        .session_identity()
        .await
        .expect("writer session identity");
    assert!(!identity.default_transaction_read_only);
    assert!(!identity.transaction_read_only);
    assert!(!identity.is_read_only());
    writer.pool.close().await;
}

#[test]
fn session_identity_is_read_only_only_when_both_settings_are_on() {
    for (default_transaction_read_only, transaction_read_only, expected) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
        (false, false, false),
    ] {
        let identity = SessionIdentity {
            database: "buzz".to_owned(),
            user: "buzz".to_owned(),
            schema: "public".to_owned(),
            default_transaction_read_only,
            transaction_read_only,
        };
        assert_eq!(
            identity.is_read_only(),
            expected,
            "default={default_transaction_read_only} current={transaction_read_only}"
        );
    }
}
