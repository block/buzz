//! Exercise the real operator command, including historical pagination and retry.
use buzz_db::Db;
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde_json::Value;
use sqlx::PgPool;
use std::{process::Output, time::Duration};
use tokio::process::Command;
use uuid::Uuid;

const SECRET: &str = "0000000000000000000000000000000000000000000000000000000000000001";
const OWNER: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
const REMOVED: &str = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";

async fn cli(url: &str, host: &str, args: &[&str]) -> Output {
    let binary = std::env::var_os("NEXTEST_BIN_EXE_buzz_admin")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-admin").into());
    tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(binary)
            .arg("reconcile-channels")
            .args(args)
            .env("DATABASE_URL", url)
            .env_remove("READ_DATABASE_URL")
            .env("RELAY_URL", format!("wss://{host}"))
            .env("BUZZ_RELAY_PRIVATE_KEY", SECRET)
            .env("BUZZ_DB_POOL_SIZE", "2")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap()
}

fn document(output: Output, code: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn heads(pool: &PgPool, community: Uuid) -> Vec<(Uuid, i32, Vec<u8>)> {
    sqlx::query_as("SELECT channel_id, kind, id FROM events WHERE community_id = $1 AND kind IN (39000,39001,39002) AND deleted_at IS NULL ORDER BY channel_id,kind,id")
        .bind(community).fetch_all(pool).await.unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn historical_discovery_check_repair_and_retry_preserve_authority() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let db = Db::from_pool(pool.clone());
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
        db.migrate().await.unwrap();
    }
    let community = Uuid::new_v4();
    let other = Uuid::new_v4();
    let host = format!("{community}.example.org");
    sqlx::query("INSERT INTO communities(id,host) VALUES ($1,$2),($3,$4)")
        .bind(community)
        .bind(&host)
        .bind(other)
        .bind(format!("{other}.example.org"))
        .execute(&pool)
        .await
        .unwrap();
    // Eight old DMs enumerate every subset of missing discovery kinds. A
    // removed participant is never reconstructed from DM names/history.
    for tenant in [community, other] {
        for id in 1..=8u128 {
            let channel = Uuid::from_u128(id);
            sqlx::query("INSERT INTO channels(community_id,id,name,channel_type,visibility,created_by,created_at,labels,topic,ttl_seconds) VALUES ($1,$2,$3,'dm','private',decode($4,'hex'),now()-interval '30 days',ARRAY['synthetic'],'keep topic',3600)")
                .bind(tenant).bind(channel).bind(format!("synthetic-{id}"))
                .bind(OWNER).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey,role,removed_at) VALUES ($1,$2,decode($3,'hex'),'owner',NULL),($1,$2,decode($4,'hex'),'member',now())")
                .bind(tenant).bind(channel).bind(OWNER).bind(REMOVED).execute(&pool).await.unwrap();
        }
    }
    let initial = document(cli(&url, &host, &["--repair-missing"]).await, 0);
    assert_eq!(initial["channels"].as_array().unwrap().len(), 8);
    let original = heads(&pool, community).await;
    assert_eq!(original.len(), 24);
    let legacy_sweep = cli(&url, &host, &[]).await;
    assert!(legacy_sweep.status.success());
    assert!(String::from_utf8_lossy(&legacy_sweep.stdout).starts_with("Reconciled 0 channels"));
    assert_eq!(heads(&pool, community).await, original);
    // A wrong configured key must fail before ANY coordinate is written, not
    // merely report that the real relay's healthy coordinates look missing.
    let wrong_key = Keys::generate();
    let wrong_secret = wrong_key.secret_key().display_secret().to_string();
    let refused = cli(
        &url,
        &host,
        &["--repair-missing", "--relay-key", &wrong_secret],
    )
    .await;
    assert!(
        heads(&pool, community).await == original,
        "wrong-key repair must write nothing"
    );
    assert_eq!(refused.status.code(), Some(5));
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unrecognized relay signing key"));
    // Override is deliberate and target-bounded; it is not an implicit fallback
    // or a key-rotation implementation. Remove its synthetic records afterwards.
    let overridden = document(
        cli(
            &url,
            &host,
            &[
                "--repair-missing",
                "--channel",
                &Uuid::from_u128(1).to_string(),
                "--relay-key",
                &wrong_secret,
                "--allow-unrecognized-relay-key",
            ],
        )
        .await,
        0,
    );
    assert_eq!(
        overridden["channels"][0]["written"],
        serde_json::json!([39000, 39001, 39002])
    );
    assert_eq!(heads(&pool, community).await.len(), original.len() + 3);
    sqlx::query("DELETE FROM events WHERE community_id=$1 AND pubkey=$2")
        .bind(community)
        .bind(wrong_key.public_key().to_bytes().as_slice())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(heads(&pool, community).await, original);
    for id in 1..=8u128 {
        for (bit, kind) in [39000, 39001, 39002].into_iter().enumerate() {
            if (id - 1) & (1 << bit) != 0 {
                sqlx::query(
                    "DELETE FROM events WHERE community_id=$1 AND channel_id=$2 AND kind=$3",
                )
                .bind(community)
                .bind(Uuid::from_u128(id))
                .bind(kind)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
    }
    // A different signer's event is not evidence that the relay published it.
    let wrong = Keys::generate();
    let impostor = EventBuilder::new(Kind::Custom(39001), "")
        .tags([Tag::parse(["d", &Uuid::from_u128(8).to_string()]).unwrap()])
        .sign_with_keys(&wrong)
        .unwrap();
    db.replace_addressable_event(
        buzz_core::tenant::CommunityId::from_uuid(community),
        &impostor,
        Some(Uuid::from_u128(8)),
    )
    .await
    .unwrap();
    let damaged = heads(&pool, community).await;
    let audit = document(cli(&url, &host, &["--check"]).await, 6);
    for (index, row) in audit["channels"].as_array().unwrap().iter().enumerate() {
        let expected: Vec<i32> = [39000, 39001, 39002]
            .into_iter()
            .enumerate()
            .filter_map(|(bit, kind)| (index & (1 << bit) != 0).then_some(kind))
            .collect();
        assert_eq!(row["missing_before"], serde_json::json!(expected));
        assert_eq!(row["written"], serde_json::json!([]));
    }
    assert_eq!(
        heads(&pool, community).await,
        damaged,
        "audit must not write"
    );
    // Hold the first missing coordinate until BOTH real commands have read
    // absence and reached its publisher lock. This makes the stale precheck
    // race deterministic, rather than hoping the processes happen to overlap.
    let held = db
        .lock_group_state_snapshot(
            buzz_core::tenant::CommunityId::from_uuid(community),
            Uuid::from_u128(2),
            39000,
            &Keys::parse(SECRET).unwrap().public_key().to_bytes(),
        )
        .await
        .unwrap();
    let spawn = || {
        let url = url.clone();
        let host = host.clone();
        tokio::spawn(async move { cli(&url, &host, &["--repair-missing"]).await })
    };
    let a = spawn();
    let b = spawn();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiters: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() \
                 AND wait_event_type='Lock' AND query LIKE '%pg_advisory_xact_lock%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiters == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both operators reached the coordinate lock");
    drop(held);
    let a = document(a.await.unwrap(), 0);
    let b = document(b.await.unwrap(), 0);
    let total: usize = [&a, &b]
        .into_iter()
        .flat_map(|doc| doc["channels"].as_array().unwrap())
        .map(|row| row["written"].as_array().unwrap().len())
        .sum();
    assert_eq!(total, 12, "each missing coordinate is written once");
    let repaired = heads(&pool, community).await;
    for head in damaged {
        assert!(
            repaired.contains(&head),
            "never replace a present coordinate"
        );
    }
    let roster_tags: Vec<Value> = sqlx::query_scalar("SELECT tags FROM events WHERE community_id=$1 AND kind=39002 AND pubkey=$2 AND deleted_at IS NULL")
        .bind(community).bind(Keys::parse(SECRET).unwrap().public_key().to_bytes().as_slice())
        .fetch_all(&pool).await.unwrap();
    assert_eq!(roster_tags.len(), 8);
    for tags in roster_tags {
        let members: Vec<&Value> = tags
            .as_array()
            .unwrap()
            .iter()
            .filter(|tag| tag[0] == "p")
            .collect();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0][1], OWNER);
    }
    document(cli(&url, &host, &["--repair-missing"]).await, 0);
    assert_eq!(
        heads(&pool, community).await,
        repaired,
        "healthy repair is a write-free no-op"
    );
    assert!(
        heads(&pool, other).await.is_empty(),
        "same UUIDs in another community are untouched"
    );
    // Explicit roster refresh preserves richer canonical metadata/admin heads.
    let target = Uuid::from_u128(1).to_string();
    let legacy = cli(&url, &host, &["--channel", &target]).await;
    assert!(legacy.status.success());
    assert!(String::from_utf8_lossy(&legacy.stdout).starts_with("Reconciled 1 channels"));
    let forced = heads(&pool, community).await;
    for head in &repaired {
        if head.0 != Uuid::from_u128(1) || head.1 != 39002 {
            assert!(forced.contains(head));
        }
    }
    // Newest-1000 listing must not hide this oldest channel, even archived.
    sqlx::query("INSERT INTO channels(community_id,id,name,created_by) SELECT $1,gen_random_uuid(),'new-'||g,decode($2,'hex') FROM generate_series(1,1001) g")
        .bind(community).bind(OWNER).execute(&pool).await.unwrap();
    sqlx::query("UPDATE channels SET archived_at=now() WHERE community_id=$1 AND id=$2")
        .bind(community)
        .bind(Uuid::from_u128(1))
        .execute(&pool)
        .await
        .unwrap();
    let page = document(cli(&url, &host, &["--check", "--limit", "1"]).await, 0);
    assert_eq!(page["channels"][0]["channel"], target);
    assert_eq!(page["next_after"], target);
    let page2 = document(
        cli(
            &url,
            &host,
            &["--check", "--limit", "1", "--after", &target],
        )
        .await,
        0,
    );
    assert_eq!(
        page2["channels"][0]["channel"],
        Uuid::from_u128(2).to_string()
    );
    // Failure is not mistaken for absence: stop a blocked read at the deadline,
    // emit no success report, and leave the exact discovery heads unchanged.
    let before_timeout = heads(&pool, community).await;
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    let failed = cli(&url, &host, &["--repair-missing", "--timeout-seconds", "1"]).await;
    assert_eq!(failed.status.code(), Some(5));
    assert!(failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("deadline"));
    lock.rollback().await.unwrap();
    assert_eq!(heads(&pool, community).await, before_timeout);
    // A deletion committed before capture cannot be resurrected by the roster
    // writer. The same guard is used if a channel disappears mid-page.
    let scoped = buzz_core::tenant::CommunityId::from_uuid(community);
    db.soft_delete_channel(scoped, Uuid::from_u128(8))
        .await
        .unwrap();
    let mut snapshot = db
        .lock_member_snapshot(
            scoped,
            Uuid::from_u128(8),
            &Keys::parse(SECRET).unwrap().public_key().to_bytes(),
        )
        .await
        .unwrap();
    assert!(
        snapshot.identity.is_some(),
        "legacy capture semantics stay unchanged"
    );
    assert!(!snapshot.has_live_channel().await.unwrap());
    snapshot.release().await.unwrap();
    let deleted = cli(
        &url,
        &host,
        &[
            "--channel",
            &Uuid::from_u128(8).to_string(),
            "--repair-missing",
        ],
    )
    .await;
    assert_eq!(deleted.status.code(), Some(5));
    assert!(deleted.stdout.is_empty());
}
