//! scripts/maintenance/delete_superseded_relay_lists.sh deletes the old copies
//! of the lists the relay signs (kinds 13534, 13535, 39000, 39001 and 39002)
//! that relays before #9586 soft-deleted. It keeps the newest row of every
//! list, rows a moderation report targets, rows other keys signed, other
//! kinds, and every row of a community that is not active.
//! plan_superseded_relay_list_deletes.sql defines the rows; the script deletes
//! them in batches under the community deletion lock.

use super::*;

const RELAY: [u8; 32] = [0xaa; 32];
const OLD_RELAY: [u8; 32] = [0xbb; 32];
const USER: [u8; 32] = [0xcc; 32];

struct Seed {
    community: Uuid,
    host: String,
    next_id: u8,
}

impl Seed {
    async fn new(pool: &PgPool) -> Self {
        let community = Uuid::new_v4();
        let host = format!("relay-lists-{}.example", community.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(community)
            .bind(&host)
            .execute(pool)
            .await
            .expect("insert community");
        Self {
            community,
            host,
            next_id: 0x10,
        }
    }

    /// Inserts an event row with plain SQL, as relays before #9586 left it,
    /// and returns its id. The id starts with `id_lead`, so a test can order
    /// rows with one `created_at`.
    #[allow(clippy::too_many_arguments)]
    async fn row(
        &mut self,
        pool: &PgPool,
        kind: i32,
        pubkey: [u8; 32],
        channel: Option<Uuid>,
        created_at: i64,
        id_lead: u8,
        deleted: bool,
    ) -> Vec<u8> {
        let mut id = vec![id_lead; 32];
        id[31] = self.next_id;
        self.next_id += 1;
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                                 channel_id, deleted_at) \
             VALUES ($1, $2, $3, to_timestamp($4), $5, '[]', '', $6, $7, \
                     CASE WHEN $8 THEN to_timestamp($4) + interval '1 second' END)",
        )
        .bind(self.community)
        .bind(&id)
        .bind(pubkey.as_slice())
        .bind(1_700_000_000.0 + created_at as f64)
        .bind(kind)
        .bind([0u8; 64].as_slice())
        .bind(channel)
        .bind(deleted)
        .execute(pool)
        .await
        .expect("insert event");
        id
    }

    async fn mention(&self, pool: &PgPool, id: &[u8], pubkey_hex: &str) {
        sqlx::query(
            "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at) \
             SELECT community_id, $3, id, created_at FROM events \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community)
        .bind(id)
        .bind(pubkey_hex)
        .execute(pool)
        .await
        .expect("insert mention");
    }

    /// Reports the row in its own channel, or in the home channel (the nil
    /// UUID) when it has none, as the relay's writer does.
    async fn report(&self, pool: &PgPool, id: &[u8]) {
        let inserted = sqlx::query(
            "INSERT INTO moderation_reports (community_id, channel_id, report_event_id, \
                                             reporter_pubkey, target_kind, target_event_id, \
                                             report_type) \
             SELECT $1, COALESCE(e.channel_id, $5), $2, $3, 'event', $4, 'other' \
             FROM events e WHERE e.community_id = $1 AND e.id = $4",
        )
        .bind(self.community)
        .bind([0x77u8; 32].as_slice())
        .bind(USER.as_slice())
        .bind(id)
        .bind(Uuid::nil())
        .execute(pool)
        .await
        .expect("insert report");
        assert_eq!(inserted.rows_affected(), 1, "the reported row must exist");
    }

    async fn ids(&self, pool: &PgPool) -> Vec<Vec<u8>> {
        sqlx::query_scalar("SELECT id FROM events WHERE community_id = $1 ORDER BY id")
            .bind(self.community)
            .fetch_all(pool)
            .await
            .expect("read event ids")
    }

    async fn mentioned(&self, pool: &PgPool) -> Vec<Vec<u8>> {
        sqlx::query_scalar(
            "SELECT event_id FROM event_mentions WHERE community_id = $1 ORDER BY event_id",
        )
        .bind(self.community)
        .fetch_all(pool)
        .await
        .expect("read mention ids")
    }
}

fn sorted(mut ids: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    ids.sort();
    ids
}

async fn database_url(db: &str) -> String {
    let base = admin_url().await;
    format!("{}/{}", &base[..base.rfind('/').unwrap()], db)
}

fn with_pg_bin(command: &mut std::process::Command) -> &mut std::process::Command {
    let mut path = std::env::var("PATH").unwrap_or_default();
    if let Ok(bin) = std::env::var("PG_BIN_DIR") {
        path = format!("{bin}:{path}");
    }
    command.env("PATH", path)
}

fn script(db_url: &str, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../scripts/maintenance/delete_superseded_relay_lists.sh"
    ));
    command.args(args).env("DATABASE_URL", db_url);
    with_pg_bin(&mut command);
    command
}

/// Runs the plan in summary mode and returns (host, kind, candidate_rows,
/// reported_rows, mention_rows) for each community and kind line.
fn plan_summary(db_url: &str, host: Option<&str>) -> Vec<(String, String, i64, i64, i64)> {
    let mut command = std::process::Command::new("psql");
    command.args([
        db_url,
        "-X",
        "-q",
        "-v",
        "ON_ERROR_STOP=1",
        "-A",
        "-t",
        "-v",
        &format!("relay_pubkey={}", hex::encode(RELAY)),
        "-f",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/maintenance/plan_superseded_relay_list_deletes.sql"
        ),
    ]);
    if let Some(host) = host {
        command.args(["-v", &format!("community_host={host}")]);
    }
    let output = with_pg_bin(&mut command).output().expect("run the plan");
    assert!(
        output.status.success(),
        "plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let f: Vec<&str> = line.split('|').collect();
            assert_eq!(f.len(), 9, "{line}");
            (
                f[0].to_owned(),
                f[1].to_owned(),
                f[5].parse().unwrap(),
                f[6].parse().unwrap(),
                f[8].parse().unwrap(),
            )
        })
        .collect()
}

/// Deletes each superseded relay-signed list row and its mention rows, and
/// nothing else, then deletes nothing on a second run.
///
/// Mutations: drop `place > 1` (the newest row of a list) → RED; drop the
/// report check → RED; partition the plan by kind but not channel → RED;
/// order ties by `id DESC` → RED; drop the mention delete → RED; partition
/// the plan without the community → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_deletes_only_superseded_relay_lists() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_script").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let (open, deleted_channel) = (Uuid::new_v4(), Uuid::new_v4());
    let mut gone = Vec::new();
    let mut kept = Vec::new();

    // 13534: two retired heads below a live one.
    gone.push(seed.row(&pool, 13534, RELAY, None, 100, 0x50, true).await);
    gone.push(seed.row(&pool, 13534, RELAY, None, 200, 0x50, true).await);
    kept.push(seed.row(&pool, 13534, RELAY, None, 300, 0x50, false).await);
    // 13535 with no live head: of two rows in one second, the lower id is
    // the newest in the relay's head order, so it stays.
    kept.push(seed.row(&pool, 13535, RELAY, None, 100, 0x01, true).await);
    gone.push(seed.row(&pool, 13535, RELAY, None, 100, 0x02, true).await);
    // 39000: a reported retired head stays.
    gone.push(
        seed.row(&pool, 39000, RELAY, Some(open), 100, 0x50, true)
            .await,
    );
    let reported = seed
        .row(&pool, 39000, RELAY, Some(open), 200, 0x50, true)
        .await;
    seed.report(&pool, &reported).await;
    kept.push(reported);
    kept.push(
        seed.row(&pool, 39000, RELAY, Some(open), 300, 0x50, false)
            .await,
    );
    // 39001 in a deleted channel: its last head stays soft-deleted.
    gone.push(
        seed.row(&pool, 39001, RELAY, Some(deleted_channel), 100, 0x50, true)
            .await,
    );
    kept.push(
        seed.row(&pool, 39001, RELAY, Some(deleted_channel), 200, 0x50, true)
            .await,
    );
    // 39002: the retired head's mention rows go with it. The other channel's
    // only row is older than this channel's live head and stays.
    let mentioned = seed
        .row(&pool, 39002, RELAY, Some(open), 100, 0x50, true)
        .await;
    seed.mention(&pool, &mentioned, &"11".repeat(32)).await;
    seed.mention(&pool, &mentioned, &"22".repeat(32)).await;
    gone.push(mentioned);
    let live_roster = seed
        .row(&pool, 39002, RELAY, Some(open), 200, 0x50, false)
        .await;
    seed.mention(&pool, &live_roster, &"11".repeat(32)).await;
    kept.push(live_roster.clone());
    kept.push(
        seed.row(&pool, 39002, RELAY, Some(deleted_channel), 150, 0x50, true)
            .await,
    );
    // Lists another key signed, and other kinds, stay.
    kept.push(
        seed.row(&pool, 39000, USER, Some(open), 100, 0x50, true)
            .await,
    );
    kept.push(
        seed.row(&pool, 39000, USER, Some(open), 200, 0x50, false)
            .await,
    );
    kept.push(
        seed.row(&pool, 13534, OLD_RELAY, None, 100, 0x50, true)
            .await,
    );
    kept.push(
        seed.row(&pool, 13534, OLD_RELAY, None, 200, 0x50, false)
            .await,
    );
    kept.push(seed.row(&pool, 3, RELAY, None, 100, 0x50, true).await);
    kept.push(seed.row(&pool, 3, RELAY, None, 200, 0x50, false).await);

    // A community being deleted keeps every row, and the plan does not list it.
    let mut deleting = Seed::new(&pool).await;
    let deleting_rows = vec![
        deleting
            .row(&pool, 13534, RELAY, None, 100, 0x50, true)
            .await,
        deleting
            .row(&pool, 13534, RELAY, None, 200, 0x50, false)
            .await,
    ];
    crate::test_support::set_deletion_state(&pool, deleting.community, "quiescing").await;

    // Another active community's only 13534 is older than this community's
    // head, and stays: each community has its own lists.
    let mut neighbour = Seed::new(&pool).await;
    let neighbour_rows = vec![
        neighbour
            .row(&pool, 13534, RELAY, None, 150, 0x50, true)
            .await,
    ];

    let host = seed.host.clone();
    let mut summary = plan_summary(&db_url, None);
    assert!(
        summary.contains(&(neighbour.host.clone(), "13534".into(), 0, 0, 0)),
        "{summary:?}"
    );
    summary.retain(|line| line.0 != neighbour.host);
    assert_eq!(
        summary,
        vec![
            (host.clone(), "13534".into(), 2, 0, 0),
            (host.clone(), "13535".into(), 1, 0, 0),
            (host.clone(), "39000".into(), 1, 1, 0),
            (host.clone(), "39001".into(), 1, 0, 0),
            (host.clone(), "39002".into(), 1, 0, 2),
            (String::new(), String::new(), 6, 1, 2),
        ]
    );

    let relay_hex = hex::encode(RELAY);
    let dry = script(&db_url, &["--dry-run", &relay_hex])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(
        seed.ids(&pool).await.len(),
        gone.len() + kept.len(),
        "dry run deletes nothing"
    );

    // A batch of 2 splits the community's 6 rows over 3 batches.
    let run = script(&db_url, &["--batch-size", "2", &relay_hex])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        stdout.contains("deleted 6 events and 2 event_mentions rows")
            && stdout.contains("remaining candidates 0"),
        "{stdout}"
    );
    assert_eq!(seed.ids(&pool).await, sorted(kept.clone()));
    assert_eq!(seed.mentioned(&pool).await, vec![live_roster]);
    assert_eq!(deleting.ids(&pool).await, sorted(deleting_rows));
    assert_eq!(neighbour.ids(&pool).await, neighbour_rows);
    assert!(
        plan_summary(&db_url, None).iter().all(|line| line.2 == 0),
        "validation: no candidate row remains"
    );

    let again = script(&db_url, &[&relay_hex]).output().unwrap();
    let stdout = String::from_utf8_lossy(&again.stdout);
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(stdout.contains("deleted 0 events"), "{stdout}");
    assert_eq!(seed.ids(&pool).await, sorted(kept));
}

/// A host scopes the plan and the script to that community.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn script_with_a_host_touches_only_that_community() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_host").await;
    let db_url = database_url(scratch.name()).await;
    let mut target = Seed::new(&pool).await;
    let mut other = Seed::new(&pool).await;
    target.row(&pool, 13534, RELAY, None, 100, 0x50, true).await;
    let target_head = target
        .row(&pool, 13534, RELAY, None, 200, 0x50, false)
        .await;
    let other_rows = vec![
        other.row(&pool, 13534, RELAY, None, 100, 0x50, true).await,
        other.row(&pool, 13534, RELAY, None, 200, 0x50, false).await,
    ];

    let scoped = plan_summary(&db_url, Some(&target.host.to_uppercase()));
    assert_eq!(scoped[0], (target.host.clone(), "13534".into(), 1, 0, 0));
    assert_eq!(scoped.len(), 2, "one kind line and the total: {scoped:?}");

    let run = script(&db_url, &[&hex::encode(RELAY), &target.host])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(target.ids(&pool).await, vec![target_head]);
    assert_eq!(other.ids(&pool).await, sorted(other_rows));
}

/// Takes the exclusive community deletion lock, as the deletion executor
/// does, in a transaction the caller ends.
async fn hold_deletion_lock(
    pool: &PgPool,
    community: Uuid,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut executor = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(crate::store::deletion::community_deletion_lock_key(
            CommunityId::from_uuid(community),
        ))
        .execute(&mut *executor)
        .await
        .unwrap();
    executor
}

/// Starts the script and waits until its batch waits for the deletion lock.
async fn start_script_behind_lock(pool: &PgPool, db_url: &str, app: &str) -> std::process::Child {
    start_script_behind_lock_with(pool, db_url, app, &[]).await
}

/// As `start_script_behind_lock`, with options before the relay pubkey.
async fn start_script_behind_lock_with(
    pool: &PgPool,
    db_url: &str,
    app: &str,
    options: &[&str],
) -> std::process::Child {
    let relay_hex = hex::encode(RELAY);
    let mut args = options.to_vec();
    args.push(&relay_hex);
    let child = script(db_url, &args)
        .env("PGAPPNAME", app)
        .env("LOCK_TIMEOUT", "30s")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    crate::test_support::wait_for_lock_wait(pool, app).await;
    child
}

async fn finish(child: std::process::Child) -> std::process::Output {
    tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

/// A batch takes the community deletion lock before it reads the community.
/// When deletion fences the community while the batch waits for the lock, the
/// batch deletes nothing and the script skips the community.
///
/// Mutation: check the community before taking the lock → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_reads_the_community_after_the_deletion_lock() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_lock").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let rows = vec![
        seed.row(&pool, 13534, RELAY, None, 100, 0x50, true).await,
        seed.row(&pool, 13534, RELAY, None, 200, 0x50, false).await,
    ];

    let mut executor = hold_deletion_lock(&pool, seed.community).await;
    let child = start_script_behind_lock(&pool, &db_url, "relay-lists-fence").await;
    sqlx::query(
        "SELECT set_config('buzz.deletion_executor_community', $1::text, true), \
                set_config('buzz.deletion_fence_generation', \
                    (SELECT deletion_fence_generation::text FROM communities WHERE id = $1), true)",
    )
    .bind(seed.community)
    .execute(&mut *executor)
    .await
    .unwrap();
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(seed.community)
        .execute(&mut *executor)
        .await
        .unwrap();
    executor.commit().await.unwrap();

    let output = finish(child).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("no longer active"), "{stderr}");
    assert_eq!(seed.ids(&pool).await, sorted(rows));
}

/// One batch covers several communities. It takes each community's deletion
/// lock and checks each community after its lock: here deletion fences the
/// middle one while the batch waits for that lock, and the batch deletes only
/// the rows of the other two.
///
/// Mutations: lock only the first community → RED; check only the first
/// community → RED; keep every batch in one community → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn one_batch_spans_communities_and_checks_each_after_its_lock() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_span").await;
    let db_url = database_url(scratch.name()).await;
    let mut seeds = [
        Seed::new(&pool).await,
        Seed::new(&pool).await,
        Seed::new(&pool).await,
    ];
    // The plan orders by community, so the fenced one is the middle one.
    seeds.sort_by_key(|seed| seed.community);
    let mut heads = Vec::new();
    let mut fenced_rows = Vec::new();
    for (i, seed) in seeds.iter_mut().enumerate() {
        let old = seed.row(&pool, 13534, RELAY, None, 100, 0x50, true).await;
        let head = seed.row(&pool, 13534, RELAY, None, 200, 0x50, false).await;
        if i == 1 {
            fenced_rows = vec![old, head.clone()];
        }
        heads.push(head);
    }
    let fenced = seeds[1].community;

    let mut executor = hold_deletion_lock(&pool, fenced).await;
    let child = start_script_behind_lock(&pool, &db_url, "relay-lists-span").await;
    sqlx::query(
        "SELECT set_config('buzz.deletion_executor_community', $1::text, true), \
                set_config('buzz.deletion_fence_generation', \
                    (SELECT deletion_fence_generation::text FROM communities WHERE id = $1), true)",
    )
    .bind(fenced)
    .execute(&mut *executor)
    .await
    .unwrap();
    sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
        .bind(fenced)
        .execute(&mut *executor)
        .await
        .unwrap();
    executor.commit().await.unwrap();

    let output = finish(child).await;
    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!("community {fenced} is no longer active")),
        "{stderr}"
    );
    assert!(
        stdout.contains("deleted 2 events") && stdout.contains("ran 1 batches"),
        "{stdout}"
    );
    assert_eq!(seeds[0].ids(&pool).await, vec![heads[0].clone()]);
    assert_eq!(seeds[1].ids(&pool).await, sorted(fenced_rows));
    assert_eq!(seeds[2].ids(&pool).await, vec![heads[2].clone()]);
}

/// The batch checks each row again after it takes the lock. A row that a
/// moderation report targets by then stays, though the plan listed it.
///
/// Mutation: drop the report check from the batch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_keeps_a_row_reported_after_the_plan() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_report").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let reported = seed.row(&pool, 13534, RELAY, None, 100, 0x50, true).await;
    seed.row(&pool, 13534, RELAY, None, 150, 0x50, true).await;
    let head = seed.row(&pool, 13534, RELAY, None, 200, 0x50, false).await;

    let executor = hold_deletion_lock(&pool, seed.community).await;
    let child = start_script_behind_lock(&pool, &db_url, "relay-lists-report").await;
    seed.report(&pool, &reported).await;
    executor.commit().await.unwrap();

    let output = finish(child).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("listed 2 candidates; deleted 1 events"),
        "{stdout}"
    );
    assert_eq!(seed.ids(&pool).await, sorted(vec![reported, head]));
}

/// A batch that fails in the database (here, it times out waiting for the
/// deletion lock) skips its community. The script goes on with the others,
/// then fails because candidates remain.
///
/// Mutation: let a failed batch stop the script → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_batch_skips_only_its_community() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_failed").await;
    let db_url = database_url(scratch.name()).await;
    let mut seeds = [Seed::new(&pool).await, Seed::new(&pool).await];
    // The plan orders by community, so the locked one goes first.
    seeds.sort_by_key(|seed| seed.community);
    let [mut locked, mut free] = seeds;
    let locked_rows = vec![
        locked.row(&pool, 13534, RELAY, None, 100, 0x50, true).await,
        locked
            .row(&pool, 13534, RELAY, None, 200, 0x50, false)
            .await,
    ];
    free.row(&pool, 13534, RELAY, None, 100, 0x50, true).await;
    let free_head = free.row(&pool, 13534, RELAY, None, 200, 0x50, false).await;

    let executor = hold_deletion_lock(&pool, locked.community).await;
    let mut run = script(&db_url, &[&hex::encode(RELAY)]);
    run.env("LOCK_TIMEOUT", "200ms");
    let output = tokio::task::spawn_blocking(move || run.output())
        .await
        .unwrap()
        .unwrap();
    executor.rollback().await.unwrap();

    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("a batch in community {} failed", locked.community)),
        "{stderr}"
    );
    assert!(
        stdout.contains("deleted 1 events") && stdout.contains("remaining candidates 1"),
        "{stdout}"
    );
    assert_eq!(locked.ids(&pool).await, sorted(locked_rows));
    assert_eq!(free.ids(&pool).await, vec![free_head]);
}

/// Seeds one 13534 list: soft-deleted rows below a live head, the i-th with
/// `mentions[i]` mention rows. Returns the soft-deleted ids and the head.
async fn seed_list(pool: &PgPool, seed: &mut Seed, mentions: &[usize]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut old = Vec::new();
    for (i, n) in mentions.iter().enumerate() {
        let id = seed
            .row(pool, 13534, RELAY, None, 100 + i as i64, 0x50, true)
            .await;
        for m in 0..*n {
            seed.mention(pool, &id, &format!("{m:064x}")).await;
        }
        old.push(id);
    }
    let head = seed.row(pool, 13534, RELAY, None, 1000, 0x50, false).await;
    (old, head)
}

/// --rehearse runs every batch, then rolls it back. It reports what each
/// batch would delete and leaves every row.
///
/// Mutation: commit the rehearsal batches → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn rehearse_rolls_back_every_batch() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_rehearse").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    seed_list(&pool, &mut seed, &[2, 0, 1]).await;
    let (rows, mentioned) = (seed.ids(&pool).await, seed.mentioned(&pool).await);

    let run = script(
        &db_url,
        &["--rehearse", "--batch-size", "2", &hex::encode(RELAY)],
    )
    .output()
    .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr),
    );
    assert!(run.status.success(), "{stderr}");
    assert!(
        stdout.contains(
            "rehearsal, every batch rolled back: listed 3 candidates; \
             would delete 3 events and 3 event_mentions rows"
        ) && stdout.contains("remaining candidates 3")
            && stdout.contains("ran 2 batches"),
        "{stdout}"
    );
    assert!(
        stderr.contains(&format!(
            "batch 2 in community {}: would delete 1 events and 1 event_mentions rows",
            seed.community
        )),
        "{stderr}"
    );
    assert_eq!(seed.ids(&pool).await, rows);
    assert_eq!(seed.mentioned(&pool).await, mentioned);
}

/// A rehearsal fails when a batch fails, so it can prove the timeouts.
///
/// Mutation: let a rehearsal succeed after a failed batch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rehearsal_with_a_failed_batch_fails() {
    let (pool, scratch) =
        ScratchDb::migrated(&admin_url().await, "relay_lists_rehearse_fail").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    seed_list(&pool, &mut seed, &[0]).await;

    let executor = hold_deletion_lock(&pool, seed.community).await;
    let mut run = script(&db_url, &["--rehearse", &hex::encode(RELAY)]);
    run.env("LOCK_TIMEOUT", "200ms");
    let output = tokio::task::spawn_blocking(move || run.output())
        .await
        .unwrap()
        .unwrap();
    executor.rollback().await.unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("a batch in community {} failed", seed.community)),
        "{stderr}"
    );
}

/// --max-mentions closes a batch before the row that would take it over the
/// limit, and a row over the limit goes alone.
///
/// Mutation: ignore the mention limit → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn max_mentions_bounds_the_mention_rows_of_a_batch() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_mentions").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    // Batches: the first three rows (3 mentions), the 6-mention row alone,
    // then the last row.
    let (_, head) = seed_list(&pool, &mut seed, &[1, 1, 1, 6, 1]).await;

    let run = script(&db_url, &["--max-mentions", "4", &hex::encode(RELAY)])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        stdout.contains("deleted 5 events and 10 event_mentions rows")
            && stdout.contains("remaining candidates 0")
            && stdout.contains("ran 3 batches"),
        "{stdout}"
    );
    assert_eq!(seed.ids(&pool).await, vec![head]);
}

/// --max-batches stops early. The run succeeds and reports what remains; the
/// next run goes on.
///
/// Mutation: ignore the batch limit → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn max_batches_stops_after_the_limit() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_max_batches").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let (old, head) = seed_list(&pool, &mut seed, &[0, 0, 0]).await;
    let relay_hex = hex::encode(RELAY);

    let run = script(
        &db_url,
        &[
            "--batch-size",
            "1",
            "--target-ms",
            "0",
            "--max-batches",
            "2",
            &relay_hex,
        ],
    )
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        stdout.contains("deleted 2 events")
            && stdout.contains("remaining candidates 1")
            && stdout.contains("stopped after 2 batches"),
        "{stdout}"
    );
    // The plan orders by created_at, so the newest old row is left.
    assert_eq!(
        seed.ids(&pool).await,
        sorted(vec![old[2].clone(), head.clone()])
    );

    let again = script(&db_url, &[&relay_hex]).output().unwrap();
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert_eq!(seed.ids(&pool).await, vec![head]);
}

/// Returns the event counts of the "batch N in community C: deleted E events"
/// lines, in order.
fn batch_events(stderr: &str) -> Vec<usize> {
    stderr
        .lines()
        .filter(|line| line.starts_with("batch ") && line.contains(": deleted "))
        .map(|line| {
            let rest = &line[line.find(": deleted ").unwrap() + ": deleted ".len()..];
            rest[..rest.find(' ').unwrap()].parse().unwrap()
        })
        .collect()
}

/// A full batch that takes less than --target-ms grows the next one, by at
/// most half.
///
/// Mutation: keep the batch size fixed → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fast_full_batch_grows_the_next() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_grow").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let (_, head) = seed_list(&pool, &mut seed, &[0; 20]).await;

    let run = script(
        &db_url,
        &[
            "--batch-size",
            "2",
            "--target-ms",
            "60000",
            &hex::encode(RELAY),
        ],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{stderr}");
    // 2, then half as many again each time (3, 4, 6), then the 5 left.
    assert_eq!(batch_events(&stderr), vec![2, 3, 4, 6, 5], "{stderr}");
    assert_eq!(seed.ids(&pool).await, vec![head]);
}

/// A batch that takes longer than --target-ms shrinks the next one. Here the
/// first batch waits for the deletion lock, and the wait counts.
///
/// Mutation: never shrink the batch → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_slow_batch_shrinks_the_next() {
    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_shrink").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let (_, head) = seed_list(&pool, &mut seed, &[0; 20]).await;

    let executor = hold_deletion_lock(&pool, seed.community).await;
    let child = start_script_behind_lock_with(
        &pool,
        &db_url,
        "relay-lists-shrink",
        &["--batch-size", "10", "--target-ms", "100"],
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    executor.commit().await.unwrap();

    let output = finish(child).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    // The first batch took over 600 ms against a 100 ms target, so the next
    // holds a tenth of it: one event.
    let events = batch_events(&stderr);
    assert_eq!(&events[..2], &[10, 1], "{stderr}");
    assert!(stderr.contains("batch size now up to 1 events"), "{stderr}");
    assert_eq!(seed.ids(&pool).await, vec![head]);
}

/// One psql session runs every batch: the script starts psql three times
/// (the plan, the session, the plan again), however many batches it runs.
/// The plan reads go to PLAN_DATABASE_URL, the batches to DATABASE_URL.
///
/// Mutations: start psql for each batch → RED; read the plan from
/// DATABASE_URL → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn one_psql_session_runs_every_batch_and_the_plan_reads_its_own_url() {
    use std::os::unix::fs::PermissionsExt;

    let (pool, scratch) = ScratchDb::migrated(&admin_url().await, "relay_lists_session").await;
    let db_url = database_url(scratch.name()).await;
    let mut seed = Seed::new(&pool).await;
    let (_, head) = seed_list(&pool, &mut seed, &[0; 6]).await;

    // A psql on PATH that records the URL of each start, then runs the real
    // one.
    let mut which = std::process::Command::new("sh");
    which.args(["-c", "command -v psql"]);
    let real = String::from_utf8(with_pg_bin(&mut which).output().unwrap().stdout).unwrap();
    let dir = std::env::temp_dir().join(format!("relay-lists-psql-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let calls = dir.join("calls");
    let shim = dir.join("psql");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\necho \"$1\" >> '{}'\nexec '{}' \"$@\"\n",
            calls.display(),
            real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut run = script(
        &db_url,
        &["--batch-size", "1", "--target-ms", "0", &hex::encode(RELAY)],
    );
    let path = run
        .get_envs()
        .find(|(key, _)| *key == "PATH")
        .and_then(|(_, value)| value)
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The same database under another URL, so the log tells them apart.
    let plan_url = format!("{db_url}?application_name=relay-lists-plan");
    run.env("PATH", format!("{}:{path}", dir.display()))
        .env("PLAN_DATABASE_URL", &plan_url);
    let output = run.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let starts = std::fs::read_to_string(&calls).unwrap_or_default();
    std::fs::remove_dir_all(&dir).unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("ran 6 batches"), "{stdout}");
    assert_eq!(
        starts.lines().collect::<Vec<_>>(),
        vec![plan_url.as_str(), db_url.as_str(), plan_url.as_str()],
        "psql starts: {starts}"
    );
    assert_eq!(seed.ids(&pool).await, vec![head]);
}
