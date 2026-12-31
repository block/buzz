const DEFAULT_DATABASE_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1 -- local test-only credentials

/// Resolve the database URL shared by PostgreSQL-backed unit tests.
pub(crate) fn database_url() -> String {
    std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("TEST_DATABASE_URL"))
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| DEFAULT_DATABASE_URL.to_owned())
}

/// Exercise the operator prebuild path on a small isolated upgrade fixture.
/// Large deployments use concurrent child builds; tests own their entire database.
pub(crate) async fn prebuild_media_edit_index(pool: &sqlx::PgPool) {
    let expression = crate::store::media::MEDIA_EDIT_TARGET_SQL;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE INDEX idx_events_media_edit_target ON events(community_id,channel_id,({expression}),created_at DESC,id DESC) WHERE kind=40003 AND deleted_at IS NULL")))
        .execute(pool).await.expect("operator media index prebuild on isolated fixture");
}

/// Vacuum and analyze `tables` until every page is all-visible, so that the
/// planner can count on an index-only scan.
///
/// One `VACUUM` is a race. Another session in the database, such as an
/// autovacuum worker, can hold a snapshot from before the test's inserts, and
/// `VACUUM` then leaves those pages unmarked.
pub(crate) async fn vacuum_until_all_visible(pool: &sqlx::PgPool, tables: &[&str]) {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(30);
    for table in tables {
        loop {
            sqlx::query(sqlx::AssertSqlSafe(format!("VACUUM (ANALYZE) {table}")))
                .execute(pool)
                .await
                .expect("vacuum");
            let (visible, pages): (i32, i32) = sqlx::query_as(
                "SELECT relallvisible, relpages FROM pg_class WHERE oid = $1::text::regclass",
            )
            .bind(table)
            .fetch_one(pool)
            .await
            .expect("page counts");
            if visible == pages {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{table}: only {visible} of {pages} pages are all-visible"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A uniquely named database on the test server that is dropped when the
/// guard goes out of scope, including when the test panics.
///
/// The drop uses `WITH (FORCE)`, which ends every session still connected,
/// so pools on the database need not be closed first. Bind the guard to a
/// named variable for the whole test: `let (pool, _) = ScratchDb::migrated(..)`
/// drops the database immediately.
pub(crate) struct ScratchDb {
    name: String,
    url: String,
    admin_url: String,
}

impl ScratchDb {
    /// Create an empty database named `{prefix}_{uuid}` on the server
    /// `admin_url` connects to.
    pub(crate) async fn create(admin_url: &str, prefix: &str) -> Self {
        use sqlx::Connection as _;

        let name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        let mut admin = sqlx::PgConnection::connect(admin_url)
            .await
            .expect("connect admin database");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&mut admin)
            .await
            .expect("create scratch database");
        let _ = admin.close().await;
        // Swap the database path segment of the admin URL for the scratch name.
        let idx = admin_url.rfind('/').expect("db url has a path segment");
        let url = format!("{}/{name}", &admin_url[..idx]);
        Self {
            name,
            url,
            admin_url: admin_url.to_owned(),
        }
    }

    /// [`ScratchDb::create`], then connect a pool and run every migration.
    pub(crate) async fn migrated(admin_url: &str, prefix: &str) -> (sqlx::PgPool, Self) {
        let scratch = Self::create(admin_url, prefix).await;
        let pool = scratch.connect().await;
        crate::migration::run_migrations(&pool)
            .await
            .expect("migrate scratch db");
        (pool, scratch)
    }

    /// [`ScratchDb::create`], then connect a pool and run migrations through
    /// `target`.
    pub(crate) async fn migrated_through(
        admin_url: &str,
        prefix: &str,
        target: i64,
    ) -> (sqlx::PgPool, Self) {
        let scratch = Self::create(admin_url, prefix).await;
        let pool = scratch.connect().await;
        crate::migration::run_migrations_through(&pool, target)
            .await
            .expect("migrate scratch db through target");
        (pool, scratch)
    }

    /// A default pool on this database.
    pub(crate) async fn connect(&self) -> sqlx::PgPool {
        sqlx::PgPool::connect(&self.url)
            .await
            .expect("connect scratch db")
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for ScratchDb {
    fn drop(&mut self) {
        drop_cluster_object(
            &self.admin_url,
            &format!("scratch database {}", self.name),
            format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name),
        );
    }
}

/// A uniquely named role on the test server that is dropped when the guard
/// goes out of scope, including when the test panics. The role must not own
/// objects or hold privileges by then, or the drop fails with a warning.
pub(crate) struct ScratchRole {
    name: String,
    admin_url: String,
}

impl ScratchRole {
    /// Create a role named `{prefix}_{uuid}` with `options` (for example
    /// `LOGIN PASSWORD '...'`) on the server `admin_url` connects to.
    pub(crate) async fn create(admin_url: &str, prefix: &str, options: &str) -> Self {
        use sqlx::Connection as _;

        let name = format!("{prefix}_{}", uuid::Uuid::new_v4().simple());
        let mut admin = sqlx::PgConnection::connect(admin_url)
            .await
            .expect("connect admin database");
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE ROLE {name} {options}")))
            .execute(&mut admin)
            .await
            .expect("create scratch role");
        let _ = admin.close().await;
        Self {
            name,
            admin_url: admin_url.to_owned(),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for ScratchRole {
    fn drop(&mut self) {
        drop_cluster_object(
            &self.admin_url,
            &format!("scratch role {}", self.name),
            format!("DROP ROLE IF EXISTS {}", self.name),
        );
    }
}

/// Run one cleanup statement from `Drop` over a fresh admin connection.
///
/// Drop runs on the test's runtime thread, which cannot drive the test's
/// pools while it blocks here, so the statement runs on a thread with its
/// own runtime. Failures are printed rather than raised: a panic in Drop
/// while a failing test unwinds would abort the test binary.
fn drop_cluster_object(admin_url: &str, object: &str, statement: String) {
    use sqlx::Connection as _;

    let url = admin_url.to_owned();
    let cleanup = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?
            .block_on(async {
                let mut connection = sqlx::PgConnection::connect(&url)
                    .await
                    .map_err(|error| error.to_string())?;
                let result = sqlx::query(sqlx::AssertSqlSafe(statement))
                    .execute(&mut connection)
                    .await;
                let _ = connection.close().await;
                result.map(drop).map_err(|error| error.to_string())
            })
    })
    .join();
    let error = match cleanup {
        Ok(Ok(())) => return,
        Ok(Err(error)) => error,
        Err(_) => "cleanup thread panicked".to_owned(),
    };
    eprintln!("warning: failed to drop {object}: {error}");
}

/// One-session fixture with ordinary triggers disabled, so application
/// admission is the only community write fence it exercises (as it is in
/// production after migration 0090). Communities are active, quiescing, fenced.
pub(crate) async fn admission_fixture() -> (crate::Db, [buzz_core::CommunityId; 3]) {
    use buzz_core::CommunityId;
    use uuid::Uuid;

    let db = crate::Db::new(&crate::DbConfig {
        database_url: database_url(),
        max_connections: 1,
        min_connections: 1,
        ..crate::DbConfig::default()
    })
    .await
    .expect("connect test database");
    let pool = &db.pool;
    let mut communities = [CommunityId::from_uuid(Uuid::nil()); 3];
    for community in &mut communities {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(format!("admission-{id}.example"))
            .execute(pool)
            .await
            .expect("create community");
        *community = CommunityId::from_uuid(id);
    }
    set_deletion_state(pool, *communities[1].as_uuid(), "quiescing").await;
    set_deletion_state(pool, *communities[2].as_uuid(), "fenced").await;
    // The one physical session serves every API call in this fixture.
    sqlx::query("SET session_replication_role = replica")
        .execute(pool)
        .await
        .expect("disable ordinary triggers");
    let role: String = sqlx::query_scalar("SHOW session_replication_role")
        .fetch_one(pool)
        .await
        .expect("read replication role");
    assert_eq!(role, "replica");
    (db, communities)
}

/// In one per-test database, make any return to the retired SQL predicate
/// observable without changing the production function in the public schema.
pub(crate) async fn reject_legacy_sql_fence_predicate(pool: &sqlx::PgPool) -> String {
    let schema = format!("admission_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(pool)
        .await
        .expect("create test-only function schema");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {schema}.community_write_allowed(uuid) RETURNS boolean \
         LANGUAGE plpgsql VOLATILE AS $$ BEGIN \
           RAISE EXCEPTION 'legacy SQL fence predicate called'; END $$",
    )))
    .execute(pool)
    .await
    .expect("shadow legacy SQL predicate");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path = {schema}, public"
    )))
    .execute(pool)
    .await
    .expect("resolve test-local predicate first");
    let shadowed: bool = sqlx::query_scalar(
        "SELECT to_regprocedure('community_write_allowed(uuid)') = to_regprocedure($1)",
    )
    .bind(format!("{schema}.community_write_allowed(uuid)"))
    .fetch_one(pool)
    .await
    .expect("resolve shadowed predicate");
    assert!(shadowed);
    schema
}

/// Hold the executor's exclusive lock until a sweep reaches shared admission,
/// then quiesce in that same transaction before releasing it. The ordinary
/// second pool keeps lifecycle triggers enabled; the sweep fixture bypasses them.
pub(crate) async fn fence_while_sweep_waits<F, T>(community: buzz_core::CommunityId, sweep: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&database_url())
        .await
        .expect("connect deletion executor pool");
    let mut tx = pool.begin().await.expect("begin deletion executor");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(crate::deletion::community_deletion_lock_key(community))
        .execute(&mut *tx)
        .await
        .expect("hold exclusive deletion lock");
    let mut task = tokio::spawn(sweep);
    let waiting = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks \
                 WHERE locktype = 'advisory' AND NOT granted \
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *tx)
            .await
            .expect("inspect blocked advisory admission");
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if waiting.is_err() {
        task.abort();
        panic!("sweep did not block in admission before deadline");
    }
    set_deletion_state_in_transaction(&mut tx, *community.as_uuid(), "quiescing").await;
    tx.commit().await.expect("commit deletion fence");
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), &mut task).await;
    if result.is_err() {
        task.abort();
        panic!("sweep did not finish after deletion fence committed");
    }
    pool.close().await;
    result.unwrap().expect("sweep task")
}

/// Seed historical read fixtures through raw SQL on an unarmed test pool.
/// Supported serving APIs reject these old timestamps; this represents data
/// already in storage, while retaining admission, mentions and event follow-ups.
#[cfg(test)] // Keep raw fixture SQL visibly test-only to the source-policy scan.
pub(crate) async fn insert_historical_event(
    pool: &sqlx::PgPool,
    community: buzz_core::CommunityId,
    event: &nostr::Event,
    channel: uuid::Uuid,
) {
    let mut tx = crate::begin_community_write_transaction(
        pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("admit historical fixture");
    sqlx::query(
        "INSERT INTO events (community_id,id,pubkey,created_at,kind,tags,content,sig,channel_id,d_tag) \
         VALUES ($1,$2,$3,to_timestamp($4),$5,$6,$7,$8,$9,$10)",
    )
    .bind(community.as_uuid())
    .bind(event.id.as_bytes().as_slice())
    .bind(event.pubkey.to_bytes().as_slice())
    .bind(event.created_at.as_secs() as f64)
    .bind(i32::from(event.kind.as_u16()))
    .bind(serde_json::to_value(&event.tags).expect("fixture tags"))
    .bind(&event.content)
    .bind(event.sig.serialize().as_slice())
    .bind(channel)
    .bind(crate::event::extract_d_tag(event))
    .execute(tx.conn())
    .await
    .expect("insert historical fixture");
    let created_at = chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64, 0)
        .expect("fixture created_at");
    crate::store::event_follow_up::after_admitted_insert(
        &mut tx,
        event.id.as_bytes(),
        created_at,
        i32::from(event.kind.as_u16()),
        Some(channel),
    )
    .await
    .expect("fixture follow-ups");
    crate::insert_mentions_in_transaction(&mut tx, event, Some(channel))
        .await
        .expect("fixture mentions");
    tx.commit().await.expect("commit historical fixture");
}

/// [`insert_historical_event`] plus the thread metadata the serving writer
/// records for it, through the same `insert_thread_metadata` store function
/// (parent and root stubs, reply and descendant counters). For aged rows whose
/// thread state a test reads or deletes through the production paths.
#[cfg(test)]
pub(crate) async fn insert_historical_event_with_thread_metadata(
    pool: &sqlx::PgPool,
    community: buzz_core::CommunityId,
    event: &nostr::Event,
    channel: uuid::Uuid,
    meta: crate::event::ThreadMetadataParams<'_>,
) {
    insert_historical_event(pool, community, event, channel).await;
    crate::thread::insert_thread_metadata(
        pool,
        community,
        meta.event_id,
        meta.event_created_at,
        meta.channel_id,
        meta.parent_event_id,
        meta.parent_event_created_at,
        meta.root_event_id,
        meta.root_event_created_at,
        meta.depth,
        meta.broadcast,
    )
    .await
    .expect("fixture thread metadata");
}

/// Stand in for each [`EXPECTED_SCOPED_TABLES`] entry that a later migration
/// creates, in a database pinned to an older schema.
///
/// Deletion's catalog check is an exact set, so a pinned schema lacks the
/// tables a later expand migration adds. In production a release only meets
/// such a schema after an earlier one listed those tables in
/// [`PENDING_SCOPED_TABLES`]; a test pinned to an old schema to exercise
/// something else stands each one up bare instead, as the pending-table tests
/// do. Only for tests that never migrate further: the migration that creates
/// a stood-in table would fail. Call it after
/// `add_catalog_schema_after_fence_retirement`, which creates the
/// later tables whose migration only adds a table.
///
/// [`EXPECTED_SCOPED_TABLES`]: crate::deletion::EXPECTED_SCOPED_TABLES
/// [`PENDING_SCOPED_TABLES`]: crate::deletion::PENDING_SCOPED_TABLES
pub(crate) async fn stand_in_later_expected_tables(pool: &sqlx::PgPool) {
    for table in crate::deletion::EXPECTED_SCOPED_TABLES {
        let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(format!("public.{table}"))
            .fetch_one(pool)
            .await
            .expect("look up expected table");
        if !exists {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE TABLE public.{table} (community_id UUID NOT NULL)"
            )))
            .execute(pool)
            .await
            .expect("stand in for a later table");
        }
    }
}

/// Move a community fixture into a deletion lifecycle state the way the
/// executor does. Retain transaction-scoped executor GUCs for older catalogs
/// with a tombstone guard and fixtures that also write through universal fences.
pub(crate) async fn set_deletion_state(pool: &sqlx::PgPool, id: uuid::Uuid, state: &str) {
    let mut tx = pool.begin().await.expect("begin lifecycle fixture");
    set_deletion_state_in_transaction(&mut tx, id, state).await;
    tx.commit().await.expect("commit lifecycle fixture");
}

async fn set_deletion_state_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: uuid::Uuid,
    state: &str,
) {
    sqlx::query(
        "SELECT set_config('buzz.deletion_executor_community', $1, true), \
                set_config('buzz.deletion_fence_generation', \
                    (SELECT deletion_fence_generation::text FROM communities WHERE id = $2), true)",
    )
    .bind(id.to_string())
    .bind(id)
    .execute(&mut **tx)
    .await
    .expect("authorize lifecycle fixture");
    sqlx::query(
        "UPDATE communities SET deletion_state = $2, \
                deleted_at = CASE WHEN $2 = 'tombstone' THEN now() END \
         WHERE id = $1",
    )
    .bind(id)
    .bind(state)
    .execute(&mut **tx)
    .await
    .expect("set lifecycle state");
}

/// Move a disposable test community into `quiescing`, the state in which
/// admission must reject new serving writes.
pub(crate) async fn quiesce_community_for_tests(
    pool: &sqlx::PgPool,
    community: buzz_core::CommunityId,
) {
    set_deletion_state(pool, *community.as_uuid(), "quiescing").await;
}

/// Whether `error` is the community-admission rejection taken at transaction
/// entry, as opposed to a later database constraint rejection.
pub(crate) fn is_admission_rejection(error: &crate::DbError) -> bool {
    matches!(error, crate::DbError::AccessDenied(message) if message.contains("write-fenced (quiescing)"))
}

/// The desired-state schema as one SQL script.
///
/// `schema/schema.sql` is a manifest of `\i` includes resolved relative to the
/// including file (as `pgschema` does). This expands every include in place,
/// so text assertions and `sqlx::raw_sql` bootstraps see the same statements,
/// in the same order, that `pgschema apply` loads.
pub(crate) fn desired_state_schema_sql() -> String {
    fn expand(path: &std::path::Path, out: &mut String) {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let dir = path.parent().expect("schema file has a parent directory");
        for line in text.split_inclusive('\n') {
            match line.trim_end().strip_prefix("\\i ") {
                Some(include) => expand(&dir.join(include.trim()), out),
                None => out.push_str(line),
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    let mut out = String::new();
    expand(&desired_state_schema_dir().join("schema.sql"), &mut out);
    out
}

/// `schema/` at the workspace root.
pub(crate) fn desired_state_schema_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema")
}

/// A single-connection pool whose session carries `application_name`, so
/// [`wait_for_lock_wait`] can tell when its statement is blocked.
pub(crate) async fn named_pool(application_name: &str) -> sqlx::PgPool {
    named_pool_on(&database_url(), application_name).await
}

/// [`named_pool`] for the database at `database_url`, such as a scratch one.
pub(crate) async fn named_pool_on(database_url: &str, application_name: &str) -> sqlx::PgPool {
    use std::str::FromStr as _;
    let options = sqlx::postgres::PgConnectOptions::from_str(database_url)
        .expect("parse test database URL")
        .application_name(application_name);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connect named test pool")
}

/// Prebuild `idx_channels_listed_name` concurrently, as an operator of a
/// deployment that migrates out of band does before migration 0083
/// (docs/channel-name-uniqueness-deployment.md). Run it with no open
/// transaction in the database: the build waits for every one.
pub(crate) async fn prebuild_listed_channel_name_index(pool: &sqlx::PgPool) {
    sqlx::query(
        "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_channels_listed_name \
         ON channels (community_id, lower(name)) \
         WHERE visibility = 'open' AND NOT unlisted \
           AND channel_type IN ('stream', 'forum') AND deleted_at IS NULL",
    )
    .execute(pool)
    .await
    .expect("prebuild idx_channels_listed_name");
}

/// Wait until the session named `application_name` in this test's database is
/// blocked on a lock.
pub(crate) async fn wait_for_lock_wait(pool: &sqlx::PgPool, application_name: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND application_name = $1 \
                   AND wait_event_type = 'Lock')",
            )
            .bind(application_name)
            .fetch_one(pool)
            .await
            .expect("inspect lock wait");
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("session reached a lock wait");
}

/// Monthly `events` partitions (not their indexes) this backend holds a
/// relation lock on right now.
pub(crate) async fn locked_event_partitions(tx: &mut crate::CommunityTx) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT c.relname::text FROM pg_locks l \
         JOIN pg_class c ON c.oid = l.relation \
         WHERE l.locktype = 'relation' AND l.pid = pg_backend_pid() \
         AND c.relkind = 'r' AND c.relname LIKE 'events\\_p%' ORDER BY 1",
    )
    .fetch_all(tx.conn())
    .await
    .expect("observe partition locks")
}

/// Loopback TCP proxy that can pause the upstream database, like
/// `docker pause` on a replica. While paused, every session (established or
/// new) holds the bytes it receives with both sockets open; on resume the
/// held bytes are delivered in order and the sessions carry on.
///
/// [`PausingProxy::stall_established`] instead holds only the sessions open
/// at that moment, for good, while later sessions relay normally: a failover
/// whose old sockets stop answering without closing.
/// [`PausingProxy::stall_from`] is the reverse: sessions from a given number
/// on hold for good, so dials past that point stall mid-handshake.
pub(crate) struct PausingProxy {
    pub(crate) port: u16,
    hold: tokio::sync::watch::Sender<ProxyHold>,
    next_session: std::sync::Arc<std::sync::atomic::AtomicU64>,
    held_sessions: tokio::sync::watch::Sender<std::collections::BTreeSet<u64>>,
}

/// Which proxy sessions hold their bytes.
#[derive(Clone, Copy, Default)]
struct ProxyHold {
    all: bool,
    /// Sessions numbered below this hold their bytes.
    below: u64,
    /// Sessions numbered at or above this hold their bytes.
    from: Option<u64>,
}

impl ProxyHold {
    fn holds(self, session: u64) -> bool {
        self.all || session < self.below || self.from.is_some_and(|from| session >= from)
    }
}

impl PausingProxy {
    pub(crate) async fn spawn(upstream_host: String, upstream_port: u16) -> Self {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn pump(
            mut from: tokio::net::tcp::OwnedReadHalf,
            mut to: tokio::net::tcp::OwnedWriteHalf,
            mut hold: tokio::sync::watch::Receiver<ProxyHold>,
            session: u64,
            held_sessions: tokio::sync::watch::Sender<std::collections::BTreeSet<u64>>,
        ) {
            let mut buf = [0u8; 8192];
            loop {
                let Ok(n) = from.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                if hold.borrow().holds(session) {
                    held_sessions.send_if_modified(|sessions| sessions.insert(session));
                }
                if hold.wait_for(|hold| !hold.holds(session)).await.is_err() {
                    return;
                }
                if to.write_all(&buf[..n]).await.is_err() {
                    return;
                }
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        let (hold, _) = tokio::sync::watch::channel(ProxyHold::default());
        let accept_hold = hold.subscribe();
        let next_session = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let accept_next = next_session.clone();
        let (held_sessions, _) = tokio::sync::watch::channel(Default::default());
        let accept_held_sessions = held_sessions.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let session = accept_next.fetch_add(1, Ordering::SeqCst);
                let Ok(server) =
                    tokio::net::TcpStream::connect((upstream_host.as_str(), upstream_port)).await
                else {
                    continue;
                };
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                tokio::spawn(pump(
                    client_read,
                    server_write,
                    accept_hold.clone(),
                    session,
                    accept_held_sessions.clone(),
                ));
                tokio::spawn(pump(
                    server_read,
                    client_write,
                    accept_hold.clone(),
                    session,
                    accept_held_sessions.clone(),
                ));
            }
        });
        Self {
            port,
            hold,
            next_session,
            held_sessions,
        }
    }

    /// Resume all previously stalled test-proxy sessions.
    pub(crate) fn resume_all(&self) {
        self.hold.send_replace(ProxyHold::default());
    }

    /// Wait until traffic from at least `count` distinct sessions has hit a hold.
    pub(crate) async fn wait_for_held_sessions(&self, count: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            self.held_sessions
                .subscribe()
                .wait_for(|sessions| sessions.len() >= count)
                .await
                .expect("proxy observations remain open");
        })
        .await
        .expect("database traffic reached the proxy hold");
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.hold.send_modify(|hold| hold.all = paused);
    }

    /// Hold every session open now, for good; later sessions relay normally.
    pub(crate) fn stall_established(&self) {
        let below = self.next_session.load(std::sync::atomic::Ordering::SeqCst);
        self.hold.send_modify(|hold| hold.below = below);
    }

    /// Relay the first `from` sessions normally and hold every later one,
    /// for good.
    pub(crate) fn stall_from(&self, from: u64) {
        self.hold.send_modify(|hold| hold.from = Some(from));
    }

    /// Sessions accepted so far.
    pub(crate) fn sessions(&self) -> u64 {
        self.next_session.load(std::sync::atomic::Ordering::SeqCst)
    }
}

mod recent_pass_tests;
pub(crate) use recent_pass_tests::replace_between_passes;

/// Mint an invite as `created_by`, first seating them as an admin unless they
/// already hold a role, since claims refuse invites from non-admin issuers.
pub(crate) async fn mint_issued_invite(
    pool: &sqlx::PgPool,
    community: crate::CommunityId,
    created_by: &str,
    expiry: crate::relay_invite::InviteExpiry,
    max_uses: Option<i32>,
) -> crate::error::Result<crate::relay_invite::MintedInvite> {
    sqlx::query(
        "INSERT INTO relay_members (community_id, pubkey, role, added_by) \
         VALUES ($1, $2, 'admin', NULL) ON CONFLICT (community_id, pubkey) DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(created_by)
    .execute(pool)
    .await?;
    crate::relay_invite::mint_relay_invite(pool, community, created_by, expiry, max_uses).await
}
