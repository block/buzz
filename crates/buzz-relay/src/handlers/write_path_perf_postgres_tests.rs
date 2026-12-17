//! Postgres-backed correctness tests and reproducible before-vs-after
//! wire-level benchmark for the channel event write-path optimizations:
//!
//! 1. Immediate cache invalidation on channel edit (including TTL enablement,
//!    archive, and unarchive), member role change/removal, and cross-pod
//!    `CacheInvalidation` application.
//! 2. 500 `kind:9` writes on a permanent channel comparing baseline (uncached
//!    pre-tx lookups including full `ChannelRecord` with 16 KiB `canvas TEXT`,
//!    separate created_at floor SELECT, and unconditional `SAVEPOINT` TTL
//!    refresh) against the optimized `ingest_event` write path through a
//!    loopback Postgres wire-protocol proxy that counts exact SQL executions,
//!    wire round-trips, and `SAVEPOINT` statements.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use buzz_auth::Scope as AuthScope;
use buzz_core::{CommunityId, TenantContext};
use buzz_db::channel::{ChannelType, ChannelVisibility, MemberRole};
use buzz_db::{migration, Scope};
use buzz_pubsub::cache_invalidation::CacheInvalidation;
use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::postgres::PgPoolOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

use crate::handlers::ingest::{ingest_event, HttpAuthMethod, IngestAuth, IngestError};
use crate::state::AppState;

struct WireCounters {
    /// Total SQL statements executed (`'Q'` SimpleQuery + `'E'` ExtendedQuery Execute).
    statements: AtomicUsize,
    /// Total client->server query round-trips (`'Q'` SimpleQuery + `'S'` Sync).
    round_trips: AtomicUsize,
    /// Total `SAVEPOINT` statements observed on the wire.
    savepoints: AtomicUsize,
    trace_enabled: AtomicBool,
    traced_sql: Mutex<Vec<String>>,
}

impl WireCounters {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            statements: AtomicUsize::new(0),
            round_trips: AtomicUsize::new(0),
            savepoints: AtomicUsize::new(0),
            trace_enabled: AtomicBool::new(false),
            traced_sql: Mutex::new(Vec::new()),
        })
    }

    fn reset(&self) {
        self.statements.store(0, Ordering::SeqCst);
        self.round_trips.store(0, Ordering::SeqCst);
        self.savepoints.store(0, Ordering::SeqCst);
        if let Ok(mut guard) = self.traced_sql.lock() {
            guard.clear();
        }
    }

    fn set_trace(&self, enabled: bool) {
        self.trace_enabled.store(enabled, Ordering::SeqCst);
    }

    fn take_traced_sql(&self) -> Vec<String> {
        self.traced_sql
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    fn record_sql(&self, sql: &str) {
        if sql_starts_savepoint(sql) {
            self.savepoints.fetch_add(1, Ordering::Relaxed);
        }
        if self.trace_enabled.load(Ordering::Relaxed) {
            if let Ok(mut guard) = self.traced_sql.lock() {
                guard.push(sql.to_owned());
            }
        }
    }

    fn snapshot(&self) -> (usize, usize, usize) {
        (
            self.statements.load(Ordering::SeqCst),
            self.round_trips.load(Ordering::SeqCst),
            self.savepoints.load(Ordering::SeqCst),
        )
    }
}

/// Transparent loopback TCP proxy for PostgreSQL v3 protocol that counts every
/// SQL statement, wire round-trip, and `SAVEPOINT` sent from client to server.
async fn start_pg_wire_proxy(
    upstream_addr: String,
    counters: Arc<WireCounters>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback pg proxy");
    let port = listener.local_addr().expect("proxy local_addr").port();
    let handle = tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream_addr = upstream_addr.clone();
            let counters = Arc::clone(&counters);
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(&upstream_addr).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (mut c_read, mut c_write) = client.into_split();
                let (mut s_read, mut s_write) = server.into_split();

                let s2c = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut s_read, &mut c_write).await;
                });

                // Parse PostgreSQL v3 startup packet(s) before entering message framing.
                loop {
                    let mut header = [0u8; 8];
                    if c_read.read_exact(&mut header).await.is_err() {
                        s2c.abort();
                        return;
                    }
                    let len =
                        u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
                    let code = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
                    if s_write.write_all(&header).await.is_err() {
                        s2c.abort();
                        return;
                    }
                    if len > 8 {
                        let mut rest = vec![0u8; len - 8];
                        if c_read.read_exact(&mut rest).await.is_err()
                            || s_write.write_all(&rest).await.is_err()
                        {
                            s2c.abort();
                            return;
                        }
                    }
                    // SSLRequest (80877103) or GSSENCRequest (80877104) is followed by
                    // the real StartupMessage after a 1-byte server reply.
                    if code != 80_877_103 && code != 80_877_104 {
                        break;
                    }
                }

                // Message mode: 1-byte tag + 4-byte length (including self).
                let mut prepared_stmts: HashMap<String, String> = HashMap::new();
                let mut portals: HashMap<String, String> = HashMap::new();
                let mut hdr = [0u8; 5];
                while c_read.read_exact(&mut hdr).await.is_ok() {
                    let tag = hdr[0];
                    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                    let payload_len = len.saturating_sub(4);
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 && c_read.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    match tag {
                        b'Q' => {
                            let sql = read_cstring(&payload, 0).0;
                            counters.statements.fetch_add(1, Ordering::Relaxed);
                            counters.round_trips.fetch_add(1, Ordering::Relaxed);
                            counters.record_sql(&sql);
                        }
                        b'P' => {
                            let (stmt_name, next) = read_cstring(&payload, 0);
                            let (sql, _) = read_cstring(&payload, next);
                            prepared_stmts.insert(stmt_name, sql);
                        }
                        b'B' => {
                            let (portal_name, next) = read_cstring(&payload, 0);
                            let (stmt_name, _) = read_cstring(&payload, next);
                            portals.insert(portal_name, stmt_name);
                        }
                        b'E' => {
                            let (portal_name, _) = read_cstring(&payload, 0);
                            counters.statements.fetch_add(1, Ordering::Relaxed);
                            let sql = portals
                                .get(&portal_name)
                                .and_then(|stmt| prepared_stmts.get(stmt))
                                .map(String::as_str)
                                .unwrap_or("<unknown>");
                            counters.record_sql(sql);
                        }
                        b'C' => {
                            if let Some(&kind) = payload.first() {
                                let (name, _) = read_cstring(&payload, 1);
                                match kind {
                                    b'S' => {
                                        prepared_stmts.remove(&name);
                                    }
                                    b'P' => {
                                        portals.remove(&name);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        b'S' => {
                            counters.round_trips.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    if s_write.write_all(&hdr).await.is_err()
                        || (!payload.is_empty() && s_write.write_all(&payload).await.is_err())
                    {
                        break;
                    }
                }
                s2c.abort();
            });
        }
    });
    (port, handle)
}

fn read_cstring(buf: &[u8], start: usize) -> (String, usize) {
    let slice = buf.get(start..).unwrap_or(&[]);
    match slice.iter().position(|&b| b == 0) {
        Some(pos) => (
            String::from_utf8_lossy(&slice[..pos]).into_owned(),
            start + pos + 1,
        ),
        None => (String::from_utf8_lossy(slice).into_owned(), buf.len()),
    }
}

fn sql_starts_savepoint(sql: &str) -> bool {
    let upper = sql.trim_start().to_ascii_uppercase();
    upper.starts_with("SAVEPOINT ")
}

struct TempRelayDb {
    admin_url: String,
    db_name: String,
    direct_url: String,
    upstream_host_port: String,
}

impl TempRelayDb {
    async fn create() -> Self {
        let admin_url = std::env::var("BUZZ_POSTGRES_ADMIN_URL")
            .unwrap_or_else(|_| "postgres://localhost:5432/postgres".to_owned());
        let db_name = format!("buzz_relay_write_perf_{}", Uuid::new_v4().simple());
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("connect to postgres admin url");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
            .execute(&admin)
            .await
            .expect("create temporary database");
        admin.close().await;

        let direct_url = match admin_url.rfind('/') {
            Some(idx) => format!("{}/{db_name}", &admin_url[..idx]),
            None => format!("{admin_url}/{db_name}"),
        };
        let parsed = url::Url::parse(&direct_url).expect("parse postgres url");
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let port = parsed.port().unwrap_or(5432);
        let upstream_host_port = format!("{host}:{port}");

        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&direct_url)
            .await
            .expect("connect to temporary database");
        migration::run_migrations(&pool)
            .await
            .expect("run migrations on temporary database");
        pool.close().await;

        Self {
            admin_url,
            db_name,
            direct_url,
            upstream_host_port,
        }
    }

    fn proxied_url(&self, proxy_port: u16) -> String {
        let mut parsed = url::Url::parse(&self.direct_url).expect("parse postgres url");
        parsed.set_host(Some("127.0.0.1")).expect("set proxy host");
        parsed.set_port(Some(proxy_port)).expect("set proxy port");
        parsed.to_string()
    }

    async fn drop_db(self) {
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.admin_url)
            .await
            .expect("connect to postgres admin url for drop");
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.db_name
        )))
        .execute(&admin)
        .await;
        admin.close().await;
    }
}

async fn build_state(database_url: &str) -> Arc<AppState> {
    crate::state::tests::test_state_with_database_url_and_pool_options(
        database_url,
        PgPoolOptions::new(),
    )
    .await
}

async fn build_bench_state(database_url: &str) -> Arc<AppState> {
    let mut config = crate::config::Config::for_test();
    config.require_relay_membership = false;
    config.redis_url = "redis://127.0.0.1:1".to_string();
    config.database_url = database_url.to_owned();
    config.read_database_url = None;
    let pool = PgPoolOptions::new()
        .connect_lazy(&config.database_url)
        .expect("lazy pg pool");
    let db = buzz_db::Db::from_pool(pool.clone());
    let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).expect("redis pool");
    let pubsub = Arc::new(
        buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
            .await
            .expect("pubsub manager"),
    );
    let auth = buzz_auth::AuthService::new();
    let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool));
    let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
        db.clone(),
        buzz_workflow::WorkflowConfig::default(),
    ));
    let media_storage = buzz_media::MediaStorage::new(&config.media).expect("media storage");
    // Pass `None` for the background audit worker so the loopback wire proxy
    // isolates pure `ingest_event` write-path SQL queries apples-to-apples
    // against the pre-optimization write-path baseline.
    let (state, _audit_shutdown) = AppState::new(
        config,
        db,
        redis_pool,
        None,
        pubsub,
        auth,
        search,
        workflow_engine,
        nostr::Keys::generate(),
        media_storage,
    );
    Arc::new(state)
}

fn auth_for(keys: &Keys) -> IngestAuth {
    IngestAuth::Http {
        pubkey: keys.public_key(),
        scopes: vec![
            AuthScope::ChannelsWrite,
            AuthScope::MessagesWrite,
            AuthScope::AdminChannels,
            AuthScope::ChannelsRead,
        ],
        auth_method: HttpAuthMethod::Nip98,
        issuer: None,
    }
}

fn kind9_event(keys: &Keys, channel_id: Uuid, body: &str) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9), body)
        .tag(Tag::parse(["h", &channel_id.to_string()]).expect("h tag"))
        .sign_with_keys(keys)
        .expect("sign kind:9")
}

/// Mutation-testable verification that `channel_write_meta_cache` and
/// `member_role_cache` invalidate immediately on:
/// 1. `kind:9002` TTL enablement (next `kind:9` refreshes `ttl_deadline`),
/// 2. `kind:9002` archive (next `kind:9` is immediately rejected),
/// 3. `kind:9002` unarchive (next `kind:9` is immediately accepted),
/// 4. `kind:9000` role demotion to `guest` and `kind:9001` member removal
///    (next `kind:9` is immediately rejected),
/// 5. Cross-pod `CacheInvalidation::ChannelWriteMeta` and `Membership`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn write_path_cache_invalidation_on_edit_archive_ttl_and_role_change() {
    let tmp = TempRelayDb::create().await;
    let state = build_state(&tmp.direct_url).await;

    let community_uuid = Uuid::new_v4();
    let community = CommunityId::from_uuid(community_uuid);
    let host = format!("cache-inv-{}.example", community_uuid.simple());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community_uuid)
        .bind(&host)
        .execute(state.db.pool())
        .await
        .expect("create community");
    let tenant = TenantContext::resolved(community, &host);

    let owner = Keys::generate();
    let member = Keys::generate();
    let owner_bytes = owner.public_key().to_bytes();
    let member_bytes = member.public_key().to_bytes();

    // Private permanent channel so member_role_cache is always exercised.
    let channel = state
        .db
        .create_channel(
            Scope::Home(community),
            "cache-test-private",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &owner_bytes,
            None,
        )
        .await
        .expect("create private permanent channel");
    state
        .db
        .add_member(
            Scope::Channel(community, channel.id),
            &member_bytes,
            MemberRole::Member,
            Some(&owner_bytes),
        )
        .await
        .expect("add member");

    // Warm both caches with an initial kind:9 write by `member`.
    let warmup = kind9_event(&member, channel.id, "warm caches");
    let res = ingest_event(&state, &tenant, warmup, auth_for(&member))
        .await
        .expect("warmup kind:9 must succeed");
    assert!(res.accepted);
    assert!(
        state
            .channel_write_meta_cache
            .entry(&(community, channel.id))
            .is_some(),
        "channel_write_meta_cache must be populated after live write"
    );
    assert_eq!(
        state
            .member_role_cache
            .entry(&(community, channel.id, member_bytes.to_vec()))
            .map(|(v, _)| v),
        Some(Some("member".to_owned())),
        "member_role_cache must be populated after live write"
    );

    // 1. Enable TTL via kind:9002 edit -> channel_write_meta_cache must drop
    //    immediately so the next kind:9 refreshes ttl_deadline.
    let enable_ttl = EventBuilder::new(Kind::Custom(9002), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["ttl", "3600"]).expect("ttl"))
        .sign_with_keys(&owner)
        .expect("sign ttl edit");
    let res = ingest_event(&state, &tenant, enable_ttl, auth_for(&owner))
        .await
        .expect("ttl edit must succeed");
    assert!(res.accepted);
    assert!(
        state
            .channel_write_meta_cache
            .entry(&(community, channel.id))
            .is_none(),
        "kind:9002 must invalidate channel_write_meta_cache immediately"
    );

    let rewound = Utc::now() + chrono::Duration::seconds(300);
    sqlx::query("UPDATE channels SET ttl_deadline = $3 WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(channel.id)
        .bind(rewound)
        .execute(state.db.pool())
        .await
        .expect("rewind deadline");

    let post_ttl = kind9_event(&member, channel.id, "after ttl enabled");
    let res = ingest_event(&state, &tenant, post_ttl, auth_for(&member))
        .await
        .expect("write after ttl enable must succeed");
    assert!(res.accepted);

    let refreshed: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT ttl_deadline FROM channels WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(channel.id)
            .fetch_one(state.db.pool())
            .await
            .expect("read refreshed deadline");
    assert!(
        refreshed.is_some_and(|d| d > rewound + chrono::Duration::seconds(2400)),
        "write after TTL enablement must refresh ttl_deadline immediately; rewound={rewound}, got={refreshed:?}"
    );

    // 2. Archive via kind:9002 -> next kind:9 must be rejected immediately.
    let archive_ev = EventBuilder::new(Kind::Custom(9002), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["archived", "true"]).expect("archived"))
        .sign_with_keys(&owner)
        .expect("sign archive");
    let res = ingest_event(&state, &tenant, archive_ev, auth_for(&owner))
        .await
        .expect("archive edit must succeed");
    assert!(res.accepted);

    let blocked = kind9_event(&member, channel.id, "blocked by archive");
    let err = match ingest_event(&state, &tenant, blocked, auth_for(&member)).await {
        Err(err) => err,
        Ok(res) => panic!(
            "write to archived channel must be rejected immediately, got accepted={} message={}",
            res.accepted, res.message
        ),
    };
    assert!(
        matches!(err, IngestError::Rejected(ref msg) if msg.contains("archived")),
        "expected archived rejection, got {err:?}"
    );

    // 3. Unarchive via kind:9002 -> next kind:9 must be accepted immediately.
    let unarchive_ev = EventBuilder::new(Kind::Custom(9002), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["archived", "false"]).expect("unarchived"))
        .sign_with_keys(&owner)
        .expect("sign unarchive");
    let res = ingest_event(&state, &tenant, unarchive_ev, auth_for(&owner))
        .await
        .expect("unarchive edit must succeed");
    assert!(res.accepted);

    let resumed = kind9_event(&member, channel.id, "resumed after unarchive");
    let res = ingest_event(&state, &tenant, resumed, auth_for(&member))
        .await
        .expect("write after unarchive must succeed immediately");
    assert!(res.accepted);

    // 4. Demote member role to guest via kind:9000 put-user -> member_role_cache
    //    must invalidate immediately so the next kind:9 is rejected.
    let demote = EventBuilder::new(Kind::Custom(9000), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["p", &member.public_key().to_hex(), "guest"]).expect("p guest"))
        .sign_with_keys(&owner)
        .expect("sign demote");
    let res = ingest_event(&state, &tenant, demote, auth_for(&owner))
        .await
        .expect("demote to guest must succeed");
    assert!(res.accepted);
    assert!(
        state
            .member_role_cache
            .entry(&(community, channel.id, member_bytes.to_vec()))
            .is_none(),
        "role change must invalidate member_role_cache immediately"
    );

    let guest_post = kind9_event(&member, channel.id, "guest cannot post");
    let err = match ingest_event(&state, &tenant, guest_post, auth_for(&member)).await {
        Err(err) => err,
        Ok(res) => panic!(
            "demoted guest must be rejected immediately, got accepted={} message={}",
            res.accepted, res.message
        ),
    };
    assert!(
        matches!(err, IngestError::Rejected(_)),
        "expected guest rejection, got {err:?}"
    );

    // Re-promote to member, warm cache, then remove member via kind:9001.
    let promote = EventBuilder::new(Kind::Custom(9000), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["p", &member.public_key().to_hex(), "member"]).expect("p member"))
        .sign_with_keys(&owner)
        .expect("sign promote");
    ingest_event(&state, &tenant, promote, auth_for(&owner))
        .await
        .expect("promote");
    ingest_event(
        &state,
        &tenant,
        kind9_event(&member, channel.id, "member again"),
        auth_for(&member),
    )
    .await
    .expect("re-promoted member writes");
    assert!(state
        .member_role_cache
        .entry(&(community, channel.id, member_bytes.to_vec()))
        .is_some());

    let remove = EventBuilder::new(Kind::Custom(9001), "")
        .tag(Tag::parse(["h", &channel.id.to_string()]).expect("h"))
        .tag(Tag::parse(["p", &member.public_key().to_hex()]).expect("p remove"))
        .sign_with_keys(&owner)
        .expect("sign remove");
    ingest_event(&state, &tenant, remove, auth_for(&owner))
        .await
        .expect("remove member");
    assert!(
        state
            .member_role_cache
            .entry(&(community, channel.id, member_bytes.to_vec()))
            .is_none(),
        "member removal must invalidate member_role_cache immediately"
    );
    let removed_post = kind9_event(&member, channel.id, "removed member cannot post");
    assert!(
        ingest_event(&state, &tenant, removed_post, auth_for(&member))
            .await
            .is_err(),
        "removed member must be rejected immediately"
    );

    // 5. Cross-pod invalidation drops both caches immediately.
    let _ = state
        .channel_write_meta_cached(community, channel.id)
        .await
        .expect("refill write meta cache");
    let _ = state
        .member_role_cached(community, channel.id, &owner_bytes)
        .await
        .expect("refill owner role cache");
    assert!(state
        .channel_write_meta_cache
        .entry(&(community, channel.id))
        .is_some());
    assert!(state
        .member_role_cache
        .entry(&(community, channel.id, owner_bytes.to_vec()))
        .is_some());

    state.apply_cache_invalidation(
        community,
        CacheInvalidation::ChannelWriteMeta {
            channel_id: channel.id,
        },
    );
    state.apply_cache_invalidation(
        community,
        CacheInvalidation::Membership {
            channel_id: channel.id,
            pubkey: owner_bytes.to_vec(),
        },
    );
    assert!(state
        .channel_write_meta_cache
        .entry(&(community, channel.id))
        .is_none());
    assert!(state
        .member_role_cache
        .entry(&(community, channel.id, owner_bytes.to_vec()))
        .is_none());

    state.db.pool().close().await;
    tmp.drop_db().await;
}

/// Reproducible before-vs-after Postgres benchmark of 500 `kind:9` message
/// writes to a permanent private channel (carrying a realistic 16 KiB canvas
/// document), measuring exact wire-level SQL statement count, round-trip count,
/// `SAVEPOINT` count, wall-clock latency, and throughput (writes/sec).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn bench_500_permanent_channel_kind9_writes_before_vs_after() {
    const N: usize = 500;

    let tmp = TempRelayDb::create().await;
    let counters = WireCounters::new();
    let (proxy_port, proxy_task) =
        start_pg_wire_proxy(tmp.upstream_host_port.clone(), Arc::clone(&counters)).await;
    let proxied_url = tmp.proxied_url(proxy_port);

    let state = build_bench_state(&proxied_url).await;

    let community_uuid = Uuid::new_v4();
    let community = CommunityId::from_uuid(community_uuid);
    let host = format!("bench-write-{}.example", community_uuid.simple());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community_uuid)
        .bind(&host)
        .execute(state.db.pool())
        .await
        .expect("create community");
    let tenant = TenantContext::resolved(community, &host);

    let author = Keys::generate();
    let author_bytes = author.public_key().to_bytes();

    // Permanent private channel with a realistic 16 KiB canvas column.
    let channel = state
        .db
        .create_channel(
            Scope::Home(community),
            "bench-permanent-channel",
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &author_bytes,
            None,
        )
        .await
        .expect("create permanent channel");
    let big_canvas = "x".repeat(16 * 1024);
    state
        .db
        .set_canvas(Scope::Channel(community, channel.id), Some(&big_canvas))
        .await
        .expect("set canvas");

    // Pre-sign 500 events for each leg so signing CPU time does not skew DB latency.
    let baseline_events: Vec<nostr::Event> = (0..N)
        .map(|i| kind9_event(&author, channel.id, &format!("baseline message {i}")))
        .collect();
    let optimized_db_events: Vec<nostr::Event> = (0..N)
        .map(|i| kind9_event(&author, channel.id, &format!("optimized db message {i}")))
        .collect();
    let ingest_events: Vec<nostr::Event> = (0..N)
        .map(|i| {
            kind9_event(
                &author,
                channel.id,
                &format!("optimized ingest message {i}"),
            )
        })
        .collect();

    // Warm connection pool & caches with one throwaway write.
    let warmup = kind9_event(&author, channel.id, "warmup");
    ingest_event(&state, &tenant, warmup, auth_for(&author))
        .await
        .expect("warmup");
    tokio::time::sleep(Duration::from_millis(150)).await;

    // --- BASELINE (BEFORE) ---
    // Exact pre-optimization sequence per warm kind:9 write in a permanent
    // private channel:
    //   1. is_serving_active
    //   2. get_channel_for_event_write (all 29 cols incl. 16 KiB canvas)
    //   3. get_member_role (uncached)
    //   4. separate SELECT created_at floor check (pre-optimization RTT)
    //   5. BEGIN + community admission + INSERT INTO events
    //      + SAVEPOINT channel_ttl_refresh + advisory lock + 0-row UPDATE channels + RELEASE SAVEPOINT
    //      + COMMIT
    let deletion_store = buzz_deletion::store(&state.db);
    counters.reset();
    let t0 = Instant::now();
    for ev in &baseline_events {
        let active = deletion_store
            .is_serving_active(community)
            .await
            .expect("is_serving_active");
        assert!(active);
        let ch = state
            .db
            .get_channel_for_event_write(Scope::Channel(community, channel.id))
            .await
            .expect("get_channel_for_event_write");
        assert!(ch.archived_at.is_none());
        let role = state
            .db
            .get_member_role(Scope::Channel(community, channel.id), &author_bytes)
            .await
            .expect("get_member_role");
        assert!(role.is_some());
        let _floor_ok: bool = sqlx::query_scalar(
            "SELECT $1::timestamptz < clock_timestamp() - make_interval(secs => $2::double precision)",
        )
        .bind(DateTime::from_timestamp(ev.created_at.as_secs() as i64, 0).expect("ts"))
        .bind(buzz_db::replica_fence::CREATED_AT_FLOOR_SECS as f64)
        .fetch_one(state.db.pool())
        .await
        .expect("baseline floor select");
        let (_stored, inserted) = state
            .db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, channel.id),
                ev,
                None,
                true,
            )
            .await
            .expect("baseline insert");
        assert!(inserted);
    }
    let baseline_elapsed = t0.elapsed();
    let (base_stmts, base_rtts, base_savepoints) = counters.snapshot();

    // Drain any background channel-activity flush before measuring optimized path.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // --- OPTIMIZED DB WRITE PATH (AFTER, apples-to-apples) ---
    // Exact post-optimization sequence for a warm kind:9 write in a permanent
    // private channel:
    //   1. is_serving_active
    //   2. channel_write_meta_cached (FencedCache hit — 0 SQL)
    //   3. member_role_cached (FencedCache hit — 0 SQL)
    //   4. BEGIN + community admission + INSERT INTO events RETURNING floor check + COMMIT
    //      (0 SAVEPOINTs, 0 TTL advisory lock, 0 0-row UPDATE channels)
    let _ = state
        .channel_write_meta_cached(community, channel.id)
        .await
        .expect("warm write meta");
    let _ = state
        .member_role_cached(community, channel.id, &author_bytes)
        .await
        .expect("warm role");
    let _ = state
        .restriction_state_cached(community, &author_bytes)
        .await
        .expect("warm restriction");
    let _ = state
        .is_member_cached(community, channel.id, &author_bytes)
        .await
        .expect("warm membership");

    counters.reset();
    let t_opt_db = Instant::now();
    for ev in &optimized_db_events {
        let active = deletion_store
            .is_serving_active(community)
            .await
            .expect("is_serving_active");
        assert!(active);
        let ch = state
            .channel_write_meta_cached(community, channel.id)
            .await
            .expect("channel_write_meta_cached");
        assert!(ch.archived_at.is_none());
        let role = state
            .member_role_cached(community, channel.id, &author_bytes)
            .await
            .expect("member_role_cached");
        assert!(role.is_some());
        let (_stored, inserted) = state
            .db
            .insert_event_with_thread_metadata_with_ttl_refresh(
                Scope::Channel(community, channel.id),
                ev,
                None,
                ch.ttl_seconds.is_some(),
            )
            .await
            .expect("optimized insert");
        assert!(inserted);
    }
    let opt_db_elapsed = t_opt_db.elapsed();
    let (opt_db_stmts, opt_db_rtts, opt_db_savepoints) = counters.snapshot();

    // Verify exact SQL statements executed by 1 warm `ingest_event` call.
    counters.reset();
    counters.set_trace(true);
    let probe = kind9_event(&author, channel.id, "sql trace probe");
    let probe_res = ingest_event(&state, &tenant, probe, auth_for(&author))
        .await
        .expect("probe ingest_event");
    assert!(probe_res.accepted);
    tokio::time::sleep(Duration::from_millis(50)).await;
    counters.set_trace(false);
    let traced = counters.take_traced_sql();
    println!(
        "\n=== SQL TRACE FOR 1 WARM ingest_event kind:9 ({} stmts) ===",
        traced.len()
    );
    for (idx, sql) in traced.iter().enumerate() {
        let compact = sql.split_whitespace().collect::<Vec<_>>().join(" ");
        println!("  {:02}. {}", idx + 1, compact);
    }

    // --- FULL END-TO-END `ingest_event` (AFTER, 500 writes) ---
    counters.reset();
    let t_ingest = Instant::now();
    for ev in ingest_events {
        let res = ingest_event(&state, &tenant, ev, auth_for(&author))
            .await
            .expect("optimized ingest_event");
        assert!(res.accepted);
    }
    let ingest_elapsed = t_ingest.elapsed();
    let (ingest_stmts, ingest_rtts, ingest_savepoints) = counters.snapshot();

    let base_wps = N as f64 / baseline_elapsed.as_secs_f64();
    let opt_db_wps = N as f64 / opt_db_elapsed.as_secs_f64();
    let ingest_wps = N as f64 / ingest_elapsed.as_secs_f64();
    let base_ms = baseline_elapsed.as_secs_f64() * 1000.0 / N as f64;
    let opt_db_ms = opt_db_elapsed.as_secs_f64() * 1000.0 / N as f64;
    let ingest_ms = ingest_elapsed.as_secs_f64() * 1000.0 / N as f64;

    println!("\n=== WRITE-PATH BENCHMARK (500 kind:9 permanent-channel writes) ===");
    println!(
        "BEFORE (write path)     : total={:.2}ms ({:.3}ms/write, {:.1} writes/sec) | SQL stmts={} ({:.2}/write) | wire RTTs={} ({:.2}/write) | SAVEPOINTs={}",
        baseline_elapsed.as_secs_f64() * 1000.0,
        base_ms,
        base_wps,
        base_stmts,
        base_stmts as f64 / N as f64,
        base_rtts,
        base_rtts as f64 / N as f64,
        base_savepoints,
    );
    println!(
        "AFTER  (write path)     : total={:.2}ms ({:.3}ms/write, {:.1} writes/sec) | SQL stmts={} ({:.2}/write) | wire RTTs={} ({:.2}/write) | SAVEPOINTs={}",
        opt_db_elapsed.as_secs_f64() * 1000.0,
        opt_db_ms,
        opt_db_wps,
        opt_db_stmts,
        opt_db_stmts as f64 / N as f64,
        opt_db_rtts,
        opt_db_rtts as f64 / N as f64,
        opt_db_savepoints,
    );
    println!(
        "AFTER  (full ingest_ev) : total={:.2}ms ({:.3}ms/write, {:.1} writes/sec) | SQL stmts={} ({:.2}/write) | wire RTTs={} ({:.2}/write) | SAVEPOINTs={}",
        ingest_elapsed.as_secs_f64() * 1000.0,
        ingest_ms,
        ingest_wps,
        ingest_stmts,
        ingest_stmts as f64 / N as f64,
        ingest_rtts,
        ingest_rtts as f64 / N as f64,
        ingest_savepoints,
    );
    println!(
        "DELTA  (write path)     : stmts -{:.1}% | RTTs -{:.1}% | latency -{:.1}% | throughput {:.2}x | SAVEPOINTs {} -> {}",
        (1.0 - opt_db_stmts as f64 / base_stmts as f64) * 100.0,
        (1.0 - opt_db_rtts as f64 / base_rtts as f64) * 100.0,
        (1.0 - opt_db_ms / base_ms) * 100.0,
        opt_db_wps / base_wps,
        base_savepoints,
        opt_db_savepoints,
    );

    // Close pool & drop temp DB before asserting so even a failed assertion
    // leaves zero temporary databases behind.
    state.db.pool().close().await;
    proxy_task.abort();
    tmp.drop_db().await;

    assert_eq!(
        base_savepoints, N,
        "baseline must execute 1 SAVEPOINT per write"
    );
    assert_eq!(
        opt_db_savepoints, 0,
        "optimized write path must execute ZERO SAVEPOINTs"
    );
    assert_eq!(
        ingest_savepoints, 0,
        "optimized ingest_event must execute ZERO SAVEPOINTs"
    );
    assert_eq!(
        base_stmts,
        N * 13,
        "baseline must execute 13 SQL statements per write"
    );
    assert_eq!(
        opt_db_stmts,
        N * 6,
        "optimized write path must execute 6 SQL statements per write"
    );
    assert_eq!(
        ingest_stmts,
        N * 6,
        "optimized permanent-channel ingest_event must execute 6 SQL statements per write"
    );
    assert!(
        opt_db_rtts < base_rtts && ingest_rtts < base_rtts,
        "optimized path must cut wire round-trips: before={base_rtts}, after_db={opt_db_rtts}, after_ingest={ingest_rtts}"
    );
}
