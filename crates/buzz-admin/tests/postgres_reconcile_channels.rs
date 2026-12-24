//! `reconcile-channels` backfills a channel's relay-signed discovery events,
//! but signs no member list (kind:39002) for a channel with a membership
//! authority: its list is the authority's own.

use nostr::Keys;
use sqlx::PgPool;
use tokio::process::Command;
use uuid::Uuid;

fn admin_binary() -> std::ffi::OsString {
    std::env::var_os("NEXTEST_BIN_EXE_buzz_admin")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_buzz-admin").into())
}

/// Live kinds among 39000-39002 that `relay` signed for `channel`.
async fn live_kinds(pool: &PgPool, channel: Uuid, relay: &Keys) -> Vec<i32> {
    sqlx::query_scalar(
        "SELECT kind FROM events WHERE channel_id = $1 AND pubkey = $2 \
         AND kind IN (39000, 39001, 39002) AND deleted_at IS NULL ORDER BY kind",
    )
    .bind(channel)
    .bind(relay.public_key().to_bytes().as_slice())
    .fetch_all(pool)
    .await
    .expect("read events")
}

async fn reconcile(url: &str, host: &str, relay: &Keys, channel: Option<Uuid>) {
    let mut command = Command::new(admin_binary());
    command
        .arg("reconcile-channels")
        .env("DATABASE_URL", url)
        .env("RELAY_URL", format!("ws://{host}"))
        .env("BUZZ_RELAY_PRIVATE_KEY", relay.secret_key().to_secret_hex());
    if let Some(channel) = channel {
        command.arg("--channel").arg(channel.to_string());
    }
    let output = command.output().await.expect("run buzz-admin");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A full backfill gives a channel with an authority a kind:39000 and a
/// kind:39001 and no kind:39002, and finishes; an ordinary channel gets all
/// three. A targeted roster repair of the channel with an authority writes
/// nothing.
/// Mutation: drop the authority check before the kind:39002 write in
/// `reconcile_channels` → the writer refuses it and the command fails → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reconcile_channels_signs_no_member_list_for_an_authority_channel() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .expect("run through scripts/postgres-test-run.sh for an isolated database");
    let pool = PgPool::connect(&url).await.expect("test DB");
    let community = Uuid::new_v4();
    let host = format!("reconcile-{}.example.org", community.simple());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(&host)
        .execute(&pool)
        .await
        .expect("community");
    let creator = Keys::generate().public_key().to_bytes().to_vec();
    let (sealed, ordinary) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, authority) in [
        (
            sealed,
            Some(Keys::generate().public_key().to_bytes().to_vec()),
        ),
        (ordinary, None),
    ] {
        sqlx::query(
            "INSERT INTO channels (community_id, id, name, created_by, membership_authority) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(community)
        .bind(id)
        .bind(format!("channel-{}", id.simple()))
        .bind(&creator)
        .bind(authority)
        .execute(&pool)
        .await
        .expect("channel");
    }
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
         VALUES ($1, $2, $3, 'owner')",
    )
    .bind(community)
    .bind(ordinary)
    .bind(&creator)
    .execute(&pool)
    .await
    .expect("owner");

    let relay = Keys::generate();
    reconcile(&url, &host, &relay, Some(sealed)).await;
    assert_eq!(live_kinds(&pool, sealed, &relay).await, Vec::<i32>::new());

    reconcile(&url, &host, &relay, None).await;
    assert_eq!(live_kinds(&pool, sealed, &relay).await, vec![39000, 39001]);
    assert_eq!(
        live_kinds(&pool, ordinary, &relay).await,
        vec![39000, 39001, 39002]
    );
}
