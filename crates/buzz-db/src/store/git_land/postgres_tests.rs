//! The land's locks against the writers that revoke a push, on a real
//! Postgres: each writer waits for a held land, lands never wait on each
//! other, and the row swap is a compare-and-set that a second land misses.
use super::*;
use sqlx::PgPool;

const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1

async fn setup_pool() -> PgPool {
    let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap_or_else(|_| TEST_DB_URL.to_owned());
    PgPool::connect(&database_url)
        .await
        .expect("connect to test DB")
}

fn pk() -> [u8; 32] {
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(&Uuid::new_v4().as_u128().to_be_bytes());
    key[16..].copy_from_slice(&Uuid::new_v4().as_u128().to_be_bytes());
    key
}

struct Fixture {
    pool: PgPool,
    community: CommunityId,
    repo: RepoCoordinate,
    channel: Uuid,
    member: [u8; 32],
}

/// A community with a repository row bound to a channel, and a community
/// member who is a channel member.
async fn fixture() -> Fixture {
    let pool = setup_pool().await;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(id)
        .bind(format!("git-land-test-{}.example", id.simple()))
        .execute(&pool)
        .await
        .expect("insert community");
    let community = CommunityId::from_uuid(id);
    let owner = pk();
    let member = pk();
    let channel = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
         VALUES ($1, $2, $3, 'stream', 'open', $4)",
    )
    .bind(channel)
    .bind(id)
    .bind(format!("git-land-{}", channel.simple()))
    .bind(owner.as_slice())
    .execute(&pool)
    .await
    .expect("insert channel");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, invited_by) \
         VALUES ($1, $2, $3, 'member', $3)",
    )
    .bind(id)
    .bind(channel)
    .bind(member.as_slice())
    .execute(&pool)
    .await
    .expect("insert channel member");
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(id)
        .bind(hex::encode(member))
        .execute(&pool)
        .await
        .expect("insert community member");
    let repo = RepoCoordinate {
        owner: hex::encode(owner),
        name: format!("repo-{}", Uuid::new_v4().simple()),
    };
    sqlx::query(
        "INSERT INTO git_repo_names (community_id, repo_id, owner_pubkey, channel_id, manifest) \
         VALUES ($1, $2, $3, $4, 'm0')",
    )
    .bind(id)
    .bind(&repo.name)
    .bind(&repo.owner)
    .bind(channel)
    .execute(&pool)
    .await
    .expect("insert repository row");
    Fixture {
        pool,
        community,
        repo,
        channel,
        member,
    }
}

impl Fixture {
    async fn tx(&self) -> CommunityTx {
        crate::begin_community_write_transaction(
            &self.pool,
            self.community,
            crate::observability::WriterOperation::Authorization,
        )
        .await
        .expect("begin")
    }

    /// A transaction that gives up on any lock after a short wait.
    async fn impatient_tx(&self) -> CommunityTx {
        let mut tx = self.tx().await;
        sqlx::query("SET LOCAL lock_timeout = '200ms'")
            .execute(tx.conn())
            .await
            .expect("lock_timeout");
        tx
    }
}

/// Wait until another session is waiting on a lock `holder` holds.
async fn wait_until_blocked_by(holder: &mut sqlx::PgConnection) {
    for _ in 0..400 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks \
             WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
        )
        .fetch_one(&mut *holder)
        .await
        .expect("blocked sessions");
        if blocked > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no session waited on the held lock");
}

fn is_lock_timeout(result: Result<impl std::fmt::Debug>) -> bool {
    match result {
        Err(error) => error.is_lock_timeout(),
        other => panic!("expected a lock timeout, got {other:?}"),
    }
}

/// A removal waiting on the Git community fence leaves admission available
/// to the decision that holds the fence. Exercise both removal entry points.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_removal_leaves_admission_available_to_a_git_decision() {
    for conditional in [false, true] {
        let f = fixture().await;
        let mut decision = f.tx().await;
        crate::governance::fence_community_shared(&mut decision, f.community)
            .await
            .expect("start Git decision");
        let pool = f.pool.clone();
        let community = f.community;
        let member = hex::encode(f.member);
        let removal = tokio::spawn(async move {
            let signer = nostr::Keys::generate();
            if conditional {
                crate::relay_members::remove_relay_member_if_role(
                    &pool, community, &member, "member", &signer,
                )
                .await
            } else {
                crate::relay_members::remove_relay_member(&pool, community, &member, &signer).await
            }
        });
        wait_until_blocked_by(decision.conn()).await;
        let available: bool = sqlx::query_scalar(
            "SELECT pg_try_advisory_xact_lock_shared(hashtextextended('invite-admission:' || $1::text, 0))",
        )
        .bind(community.as_uuid())
        .fetch_one(decision.conn())
        .await
        .expect("probe admission without blocking");
        assert!(available, "waiting removal already holds admission");
        hold(&mut decision, &f.repo)
            .await
            .expect("hold")
            .expect("repo");
        decision.commit().await.expect("commit decision");
        let write = removal.await.expect("join removal").expect("remove member");
        assert_eq!(write.outcome, crate::relay_members::RemoveResult::Removed);
    }
}

/// Every writer that can revoke a push waits while a land holds the repo,
/// and gets through once the land commits.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_held_land_blocks_every_revoking_writer() {
    let f = fixture().await;
    let mut land = f.tx().await;
    let held = hold(&mut land, &f.repo).await.expect("hold").expect("row");
    assert_eq!(held.channel, Some(f.channel));
    assert_eq!(held.manifest.as_deref(), Some("m0"));
    let facts = key_facts(&mut land, f.channel, &f.member)
        .await
        .expect("facts");
    assert!(facts.key.community_member && !facts.key.banned);
    assert_eq!(facts.key.channel_role.as_deref(), Some("member"));
    assert_eq!(facts.owner, None);

    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        crate::governance::fence_repo_exclusive(&mut w, &f.repo).await
    ));
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        crate::governance::fence_community_exclusive(&mut w, f.community)
            .await
            .map(|()| 0)
    ));
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        crate::relay_invite::lock_admission(w.conn(), f.community)
            .await
            .map(|()| 0)
    ));
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        crate::channel_members::acquire_channel_membership_lock(w.conn(), f.community, f.channel)
            .await
            .map(|()| 0)
    ));
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        crate::channel_members::lock_channel_archived_at_in_transaction(&mut w, f.channel).await
    ));
    // The key a replacement of the repository's announcement takes.
    let announcement = crate::replaceable::event_replacement_lock_key(
        f.community,
        30617,
        &hex::decode(&f.repo.owner).expect("owner"),
        Some(f.repo.name.as_bytes()),
    );
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(announcement)
            .execute(w.conn())
            .await
            .map(|_| 0)
            .map_err(crate::DbError::from)
    ));
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        sqlx::query("DELETE FROM relay_members WHERE community_id = $1 AND pubkey = $2")
            .bind(f.community.as_uuid())
            .bind(hex::encode(f.member))
            .execute(w.conn())
            .await
            .map(|_| 0)
            .map_err(crate::DbError::from)
    ));

    land.commit().await.expect("commit land");
    let mut w = f.impatient_tx().await;
    assert_eq!(
        crate::governance::fence_repo_exclusive(&mut w, &f.repo)
            .await
            .expect("writer after the land"),
        1
    );
    crate::governance::fence_community_exclusive(&mut w, f.community)
        .await
        .expect("community writer after the land");
    w.commit().await.expect("commit writer");
}

/// An agent's land holds its owner's community membership too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_agent_land_holds_its_owner() {
    let f = fixture().await;
    let owner = pk();
    sqlx::query("INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')")
        .bind(f.community.as_uuid())
        .bind(hex::encode(owner))
        .execute(&f.pool)
        .await
        .expect("insert owner");
    sqlx::query("INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)")
        .bind(f.community.as_uuid())
        .bind(f.member.as_slice())
        .bind(owner.as_slice())
        .execute(&f.pool)
        .await
        .expect("record owner");
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    let facts = key_facts(&mut land, f.channel, &f.member)
        .await
        .expect("facts");
    let (recorded, theirs) = facts.owner.expect("owner facts");
    assert_eq!(recorded, owner);
    assert!(theirs.community_member && !theirs.banned);
    assert_eq!(theirs.channel_role, None, "the owner is not in the channel");
    let mut w = f.impatient_tx().await;
    assert!(is_lock_timeout(
        sqlx::query("DELETE FROM relay_members WHERE community_id = $1 AND pubkey = $2")
            .bind(f.community.as_uuid())
            .bind(hex::encode(owner))
            .execute(w.conn())
            .await
            .map(|_| 0)
            .map_err(crate::DbError::from)
    ));
    land.commit().await.expect("commit");
}

/// The owner relation is read one level deep: with P owning O and O owning
/// A, A's facts name O and O's standing, never P's, so banning P leaves A's
/// admission standing (PR limit: owner chains).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_facts_are_read_one_level() {
    let f = fixture().await;
    let (p, o) = (pk(), pk());
    for (key, owner) in [(o, p), (f.member, o)] {
        sqlx::query(
            "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
        )
        .bind(f.community.as_uuid())
        .bind(key.as_slice())
        .bind(owner.as_slice())
        .execute(&f.pool)
        .await
        .expect("record owner");
    }
    for key in [p, o] {
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'member')",
        )
        .bind(f.community.as_uuid())
        .bind(hex::encode(key))
        .execute(&f.pool)
        .await
        .expect("insert member");
    }
    sqlx::query(
        "INSERT INTO community_bans (community_id, pubkey, banned, actor_pubkey) \
         VALUES ($1, $2, true, $3)",
    )
    .bind(f.community.as_uuid())
    .bind(p.as_slice())
    .bind(o.as_slice())
    .execute(&f.pool)
    .await
    .expect("ban P");
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    let facts = key_facts(&mut land, f.channel, &f.member)
        .await
        .expect("facts");
    let (recorded, theirs) = facts.owner.clone().expect("owner facts");
    assert_eq!(recorded, o, "A's owner is O");
    assert!(!theirs.banned, "O's own standing, not P's ban");
    assert!(
        facts.git_admitted(false),
        "a ban two levels up does not reach A"
    );
    land.rollback().await.expect("rollback");
}

/// Two lands hold the same repository at once; the second swap waits for the
/// first to commit, then misses because the row moved.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lands_share_the_hold_and_the_second_swap_misses() {
    let f = fixture().await;
    let mut first = f.tx().await;
    let mut second = f.impatient_tx().await;
    let a = hold(&mut first, &f.repo).await.expect("first hold");
    let b = hold(&mut second, &f.repo).await.expect("second hold");
    assert_eq!(a, b, "lands never wait on each other to hold");
    key_facts(&mut second, f.channel, &f.member)
        .await
        .expect("second reads facts");
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(second.conn())
        .await
        .expect("lock_timeout");

    let won = swap(&mut first, &f.repo, Some("m0"), "m1", None, None, None)
        .await
        .expect("first swap")
        .expect("first wins");
    assert_eq!(won.version, 0);
    let repo = f.repo.clone();
    let racer = tokio::spawn(async move {
        let lost = swap(&mut second, &repo, Some("m0"), "m2", None, None, None).await;
        second.rollback().await.expect("rollback");
        lost
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!racer.is_finished(), "the second swap waits on the row");
    first.commit().await.expect("commit");
    assert_eq!(
        racer.await.expect("join").expect("second swap"),
        Err(Miss::Superseded)
    );
    assert_eq!(
        f.pool_manifest().await.as_deref(),
        Some("m1"),
        "only the winner moved the row"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn virtual_git_swap_requires_the_admitted_generation() {
    let f = fixture().await;
    sqlx::query(
        "INSERT INTO nip_fi_virtual_grants (community_id, pubkey, generation) VALUES ($1, $2, 8)",
    )
    .bind(f.community.as_uuid())
    .bind(f.member.as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.unwrap();
    let grant = |generation| {
        Some(crate::nip_fi_virtual::VirtualGrant {
            principal: f.member,
            generation,
        })
    };
    assert_eq!(
        swap(&mut land, &f.repo, Some("m0"), "m1", None, None, grant(7))
            .await
            .unwrap(),
        Err(Miss::GrantRetired)
    );
    swap(&mut land, &f.repo, Some("m0"), "m1", None, None, grant(8))
        .await
        .unwrap()
        .expect("current grant wins");
    land.commit().await.unwrap();
    assert_eq!(f.pool_manifest().await.as_deref(), Some("m1"));
}

/// A swap past the authority's expiry does not move the row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_expired_authority_does_not_swap() {
    let f = fixture().await;
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    let past = Utc::now() - chrono::Duration::seconds(1);
    assert_eq!(
        swap(&mut land, &f.repo, Some("m0"), "m1", Some(past), None, None)
            .await
            .expect("swap"),
        Err(Miss::Superseded)
    );
    let future = Utc::now() + chrono::Duration::seconds(60);
    let won = swap(
        &mut land,
        &f.repo,
        Some("m0"),
        "m1",
        Some(future),
        None,
        None,
    )
    .await
    .expect("swap")
    .expect("unexpired wins");
    assert!(won.swapped_at < future);
    land.commit().await.expect("commit");
    assert_eq!(f.pool_manifest().await.as_deref(), Some("m1"));
}

/// An issuer deadline that has passed refuses a swap that would otherwise
/// win, and says so; the row stays put. It is reported only when the CAS and
/// the grant both held under the same clock read, so a CAS miss or an expired
/// grant is still `Superseded`, even when the issuer deadline also passed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_expired_issuer_is_reported_only_when_the_swap_would_win() {
    let f = fixture().await;
    let past = Utc::now() - chrono::Duration::seconds(1);
    let future = Utc::now() + chrono::Duration::seconds(60);
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    for (seen, grant, issuer, want) in [
        // Unbounded route, issuer deadline alone.
        (Some("m0"), None, Some(past), Miss::IssuerExpired),
        // Bounded route with a live grant.
        (Some("m0"), Some(future), Some(past), Miss::IssuerExpired),
        // The grant expired first: df81's miss, whatever the issuer says.
        (Some("m0"), Some(past), Some(past), Miss::Superseded),
        (Some("m0"), Some(past), Some(future), Miss::Superseded),
        // The CAS missed: df81's miss, whatever the issuer says.
        (Some("other"), None, Some(past), Miss::Superseded),
        (Some("other"), None, Some(future), Miss::Superseded),
    ] {
        assert_eq!(
            swap(&mut land, &f.repo, seen, "m1", grant, issuer, None)
                .await
                .expect("swap"),
            Err(want),
            "seen {seen:?} grant {grant:?} issuer {issuer:?}"
        );
    }
    let won = swap(
        &mut land,
        &f.repo,
        Some("m0"),
        "m1",
        Some(future),
        Some(future),
        None,
    )
    .await
    .expect("swap")
    .expect("both live wins");
    assert!(won.swapped_at < future);
    land.rollback().await.expect("rollback");
    assert_eq!(
        f.pool_manifest().await.as_deref(),
        Some("m0"),
        "no refused swap moved the row"
    );
}

/// The issuer deadline is checked after the row lock, like the grant's: a
/// swap that waits on a holder past it is refused as expired.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_swap_that_outwaits_its_issuer_does_not_swap() {
    let f = fixture().await;
    let mut reader = f.pool.begin().await.expect("begin reader");
    sqlx::query(
        "SELECT 1 FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR SHARE",
    )
    .bind(f.community.as_uuid())
    .bind(&f.repo.name)
    .bind(&f.repo.owner)
    .execute(&mut *reader)
    .await
    .expect("reader holds the row");
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    let deadline = Utc::now() + chrono::Duration::seconds(3);
    let repo = f.repo.clone();
    let racer = tokio::spawn(async move {
        let swapped = swap(
            &mut land,
            &repo,
            Some("m0"),
            "m1",
            None,
            Some(deadline),
            None,
        )
        .await;
        land.commit().await.expect("commit");
        swapped
    });
    wait_until_blocked_by(&mut reader).await;
    assert!(
        Utc::now() < deadline,
        "the swap was waiting before its deadline"
    );
    tokio::time::sleep((deadline - Utc::now()).to_std().unwrap_or_default()).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    reader.rollback().await.expect("reader lets go");
    assert_eq!(
        racer.await.expect("join").expect("swap"),
        Err(Miss::IssuerExpired)
    );
    assert_eq!(f.pool_manifest().await.as_deref(), Some("m0"));
}

/// A swap that waits on a lock-only holder of the row past the authority's
/// expiry is refused once the holder lets go, even though the row never
/// changed: the deadline is checked after the row lock, not before the wait.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_swap_that_outwaits_its_deadline_does_not_swap() {
    let f = fixture().await;
    let mut reader = f.pool.begin().await.expect("begin reader");
    sqlx::query(
        "SELECT 1 FROM git_repo_names \
         WHERE community_id = $1 AND repo_id = $2 AND owner_pubkey = $3 FOR SHARE",
    )
    .bind(f.community.as_uuid())
    .bind(&f.repo.name)
    .bind(&f.repo.owner)
    .execute(&mut *reader)
    .await
    .expect("reader holds the row");
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold");
    let deadline = Utc::now() + chrono::Duration::seconds(5);
    let repo = f.repo.clone();
    let racer = tokio::spawn(async move {
        let swapped = swap(
            &mut land,
            &repo,
            Some("m0"),
            "m1",
            Some(deadline),
            None,
            None,
        )
        .await;
        land.commit().await.expect("commit");
        swapped
    });
    wait_until_blocked_by(&mut reader).await;
    assert!(
        Utc::now() < deadline,
        "the swap was waiting before its deadline"
    );
    tokio::time::sleep((deadline - Utc::now()).to_std().unwrap_or_default()).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!racer.is_finished(), "the swap still waits on the reader");
    reader.rollback().await.expect("reader lets go");
    assert_eq!(
        racer.await.expect("join").expect("swap"),
        Err(Miss::Superseded)
    );
    assert_eq!(f.pool_manifest().await.as_deref(), Some("m0"));
}

/// Two first-touch reads of an unpinned row both pin it and then share it
/// without deadlocking: the second waits on the first's pin, then sees it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn first_touch_reads_pin_then_share_the_row() {
    let f = fixture().await;
    sqlx::query(
        "UPDATE git_repo_names SET channel_id = NULL WHERE community_id = $1 AND repo_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&f.repo.name)
    .execute(&f.pool)
    .await
    .expect("unpin");
    let mut first = f.tx().await;
    let mut second = f.tx().await;
    assert_eq!(
        hold(&mut first, &f.repo)
            .await
            .expect("hold")
            .expect("row")
            .channel,
        None
    );
    assert_eq!(
        hold(&mut second, &f.repo)
            .await
            .expect("hold")
            .expect("row")
            .channel,
        None
    );
    assert_eq!(
        bind_channel(&mut first, &f.repo, Some(f.channel))
            .await
            .expect("pin"),
        Some(f.channel)
    );
    let repo = f.repo.clone();
    let racer = tokio::spawn(async move {
        let pinned = bind_channel(&mut second, &repo, Some(Uuid::new_v4())).await;
        let manifest = hold_manifest(&mut second, &repo).await;
        second.commit().await.expect("commit second");
        (pinned, manifest)
    });
    assert_eq!(
        hold_manifest(&mut first, &f.repo)
            .await
            .expect("share")
            .as_deref(),
        Some("m0")
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!racer.is_finished(), "the second pin waits on the first");
    first.commit().await.expect("commit first");
    let (pinned, manifest) = racer.await.expect("join");
    assert_eq!(
        pinned.expect("second pin"),
        Some(f.channel),
        "the first pin wins"
    );
    assert_eq!(manifest.expect("second share").as_deref(), Some("m0"));
}

/// A read's share of the row holds a land's swap until the read ends.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_held_manifest_holds_the_swap() {
    let f = fixture().await;
    let mut read = f.tx().await;
    hold(&mut read, &f.repo).await.expect("hold");
    assert_eq!(
        hold_manifest(&mut read, &f.repo)
            .await
            .expect("share")
            .as_deref(),
        Some("m0")
    );
    let mut land = f.impatient_tx().await;
    hold(&mut land, &f.repo).await.expect("land hold");
    assert!(is_lock_timeout(
        swap(&mut land, &f.repo, Some("m0"), "m1", None, None, None).await
    ));
    land.rollback().await.expect("rollback");
    read.commit().await.expect("commit");
}

/// Seeding fills only an empty row; pinning keeps the first channel.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn seed_and_pin_never_move_an_existing_value() {
    let f = fixture().await;
    let db = Db::from_pool(f.pool.clone());
    assert_eq!(
        db.git_repo_bootstrap_manifest(f.community, &f.repo, "other", false, true)
            .await
            .expect("seed")
            .as_deref(),
        Some("m0")
    );
    sqlx::query(
        "UPDATE git_repo_names SET manifest = NULL, channel_id = NULL \
         WHERE community_id = $1 AND repo_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(&f.repo.name)
    .execute(&f.pool)
    .await
    .expect("clear");
    assert_eq!(
        db.git_repo_bootstrap_manifest(f.community, &f.repo, "s3", false, true)
            .await
            .expect("seed")
            .as_deref(),
        Some("s3")
    );
    assert_eq!(
        db.git_repo_manifest(f.community, &f.repo)
            .await
            .expect("read")
            .as_deref(),
        Some("s3")
    );

    let mut tx = f.tx().await;
    assert_eq!(
        pin_channel(&mut tx, &f.repo, f.channel).await.expect("pin"),
        Some(f.channel)
    );
    assert_eq!(
        pin_channel(&mut tx, &f.repo, Uuid::new_v4())
            .await
            .expect("re-pin"),
        Some(f.channel),
        "the first pin wins"
    );
    tx.commit().await.expect("commit");
}

/// A repository with no row holds nothing and reports it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unknown_repository_holds_nothing() {
    let f = fixture().await;
    let mut tx = f.tx().await;
    let unknown = RepoCoordinate {
        owner: f.repo.owner.clone(),
        name: "missing".into(),
    };
    assert_eq!(hold(&mut tx, &unknown).await.expect("hold"), None);
    assert_eq!(
        swap(&mut tx, &unknown, None, "m1", None, None, None)
            .await
            .expect("swap"),
        Err(Miss::Superseded)
    );
    assert_eq!(
        announcement_tags(&mut tx, &unknown).await.expect("tags"),
        None
    );
    assert!(channel_closed(&mut tx, Uuid::new_v4())
        .await
        .expect("closed"));
    assert!(!channel_closed(&mut tx, f.channel).await.expect("open"));
    tx.rollback().await.expect("rollback");
}

impl Fixture {
    async fn pool_manifest(&self) -> Option<String> {
        sqlx::query_scalar(
            "SELECT manifest FROM git_repo_names WHERE community_id = $1 AND repo_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(&self.repo.name)
        .fetch_one(&self.pool)
        .await
        .expect("read manifest")
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_delayed_seed_rollback_preserves_a_committed_land() {
    let f = fixture().await;
    let mut tx = f.tx().await;
    hold(&mut tx, &f.repo).await.unwrap();
    assert!(swap(&mut tx, &f.repo, Some("m0"), "m1", None, None, None)
        .await
        .unwrap()
        .is_ok());
    tx.commit().await.unwrap();
    let removed =
        crate::git_repo::release_repo_name(&f.pool, f.community, &f.repo.name, &f.repo.owner)
            .await
            .unwrap();
    assert_eq!(
        removed, 0,
        "a late failed seed must not delete a row another request has landed"
    );
}

/// NIP-IA archival is visibility, not access (NIP-IA.md:436): an archive
/// committing while a land holds the repository neither waits on the land nor
/// changes the facts the land credits.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_archive_racing_a_land_changes_nothing() {
    let f = fixture().await;
    let mut land = f.tx().await;
    hold(&mut land, &f.repo).await.expect("hold").expect("row");
    let before = key_facts(&mut land, f.channel, &f.member)
        .await
        .expect("facts");
    assert!(before.admitted(false));
    let archived = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::archived_identities::archive(
            &f.pool,
            f.community,
            &hex::encode(f.member),
            "self",
            &hex::encode(f.member),
            None,
            None,
            &"c".repeat(64),
        ),
    )
    .await
    .expect("archiving does not wait on a land")
    .expect("archive");
    assert!(archived);
    let after = key_facts(&mut land, f.channel, &f.member)
        .await
        .expect("facts");
    assert_eq!(after, before, "archival changes no land fact");
    assert!(swap(&mut land, &f.repo, Some("m0"), "m1", None, None, None)
        .await
        .expect("swap")
        .is_ok());
    land.commit().await.expect("commit");
    assert_eq!(f.pool_manifest().await.as_deref(), Some("m1"));
}

/// Prior introducers come from the repository's own push receipts through
/// their index, not a scan of the community's whole audit history.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn introducers_read_only_this_repositorys_receipts() {
    let f = fixture().await;
    let (alice, bob) = (hex::encode(pk()), hex::encode(pk()));
    // A long history: reads of this repository and lands on others.
    sqlx::query(
        "INSERT INTO audit_log (community_id, seq, hash, action, actor_pubkey, object_id, detail) \
         SELECT $1, n, decode(lpad(to_hex(n), 64, '0'), 'hex'), \
                CASE WHEN n % 2 = 0 THEN 'git_read' ELSE 'git_landed' END, decode($2, 'hex'), \
                CASE WHEN n % 2 = 0 THEN $3 ELSE 'other-' || n END, \
                jsonb_build_object('kind', 'push', 'brought', jsonb_build_array('c')) \
         FROM generate_series(1, 20000) n",
    )
    .bind(f.community.as_uuid())
    .bind(&bob)
    .bind(f.repo.to_string())
    .execute(&f.pool)
    .await
    .expect("history");
    for (seq, brought) in [(20001_i64, "c"), (20002, "d")] {
        sqlx::query(
            "INSERT INTO audit_log (community_id, seq, hash, action, actor_pubkey, object_id, detail) \
             VALUES ($1, $2, decode(lpad(to_hex($2), 64, '0'), 'hex'), 'git_landed', decode($3, 'hex'), $4, \
                     jsonb_build_object('kind', 'push', 'brought', jsonb_build_array($5::text)))",
        )
        .bind(f.community.as_uuid())
        .bind(seq)
        .bind(&alice)
        .bind(f.repo.to_string())
        .bind(brought)
        .execute(&f.pool)
        .await
        .expect("receipt");
    }
    sqlx::raw_sql("ANALYZE audit_log")
        .execute(&f.pool)
        .await
        .expect("analyze");
    let mut tx = f.tx().await;
    let commits = vec!["c".to_owned()];
    assert_eq!(
        introducers(&mut tx, &f.repo, &commits)
            .await
            .expect("introducers"),
        vec![alice.clone()]
    );
    // Only a fixed EXPLAIN prefix and the production SQL are concatenated.
    let explain = format!("EXPLAIN (ANALYZE, FORMAT JSON) {INTRODUCERS_SQL}");
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(explain.as_str()))
        .bind(f.community.as_uuid())
        .bind(f.repo.to_string())
        .bind(&commits)
        .fetch_one(tx.conn())
        .await
        .expect("explain");
    fn indexes(node: &serde_json::Value, found: &mut Vec<String>) {
        assert!(
            node["Node Type"] != "Seq Scan" || node["Relation Name"] != "audit_log",
            "audit_log scanned: {node}"
        );
        if let Some(index) = node["Index Name"].as_str() {
            found.push(index.to_owned());
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            indexes(child, found);
        }
    }
    let mut found = Vec::new();
    indexes(&plan[0]["Plan"], &mut found);
    assert!(
        found.iter().any(|index| index == "idx_audit_git_landed"),
        "{found:?}: {plan}"
    );
    tx.rollback().await.expect("rollback");
}

/// A revoke's replay lookup runs while the revoke holds the fences, so it
/// reads its index, not every grant the community ever revoked.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_revoke_replay_reads_its_index() {
    let f = fixture().await;
    sqlx::query(
        "INSERT INTO git_grants (community_id, grant_event_id, owner_pubkey, agent_pubkey, \
                                 level, created_at, revoked_at, revoke_event_id) \
         SELECT $1, 'grant-' || n, $2, $2, 'push', now(), now(), 'revoke-' || n \
         FROM generate_series(1, 20000) n",
    )
    .bind(f.community.as_uuid())
    .bind(f.member.as_slice())
    .execute(&f.pool)
    .await
    .expect("grants");
    sqlx::raw_sql("ANALYZE git_grants")
        .execute(&f.pool)
        .await
        .expect("analyze");
    let mut tx = f.tx().await;
    // Only a fixed EXPLAIN prefix and the production SQL are concatenated.
    let explain = format!(
        "EXPLAIN (FORMAT JSON) {}",
        crate::git_grants::REVOKE_REPLAY_SQL
    );
    let plan: serde_json::Value = sqlx::query_scalar(sqlx::AssertSqlSafe(explain.as_str()))
        .bind(f.community.as_uuid())
        .bind("revoke-7")
        .fetch_one(tx.conn())
        .await
        .expect("explain");
    let plan = plan[0]["Plan"].to_string();
    assert!(
        plan.contains("idx_git_grants_revoke_event") && !plan.contains("Seq Scan"),
        "{plan}"
    );
    tx.rollback().await.expect("rollback");
}

/// Store a kind:30618 row for `repo` signed by `relay` at `at`, retained
/// (soft-deleted) or live.
async fn plant_ref_state(f: &Fixture, relay: &[u8], repo: &str, at: i64, retained: bool) {
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             d_tag, deleted_at) \
         VALUES ($1, $2, $3, to_timestamp($4), 30618, '[]', '', $5, $6, \
                 CASE WHEN $7 THEN now() END)",
    )
    .bind(f.community.as_uuid())
    .bind(pk().as_slice())
    .bind(relay)
    .bind(at)
    .bind([0u8; 64].as_slice())
    .bind(repo)
    .bind(retained)
    .execute(&f.pool)
    .await
    .expect("plant kind:30618");
}

/// The stamp clears every stored event at or after the candidate, retained
/// ones included, however they are spaced, and nothing below it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_next_stamp_clears_every_stored_event_from_the_candidate_on() {
    let f = fixture().await;
    let relay = pk();
    let t = Utc::now().timestamp() + 1000;
    let next = |repo: String| {
        let f = &f;
        async move {
            let mut tx = f.tx().await;
            let at = next_ref_state_at(&mut tx, &relay, &repo, t as u64)
                .await
                .expect("next stamp");
            tx.rollback().await.expect("rollback");
            at
        }
    };
    let repo = |name: &str| format!("{name}-{}", Uuid::new_v4().simple());

    // Below the candidate, live or retained: the candidate stands.
    let below = repo("below");
    plant_ref_state(&f, &relay, &below, t - 5, false).await;
    plant_ref_state(&f, &relay, &below, t - 1, true).await;
    assert_eq!(next(below).await, t as u64);

    // Consecutive retained stamps: one bump would still collide.
    let consecutive = repo("consecutive");
    plant_ref_state(&f, &relay, &consecutive, t - 1, false).await;
    plant_ref_state(&f, &relay, &consecutive, t, true).await;
    plant_ref_state(&f, &relay, &consecutive, t + 1, true).await;
    assert_eq!(next(consecutive).await, t as u64 + 2);

    // A retained stamp past a gap.
    let gap = repo("gap");
    plant_ref_state(&f, &relay, &gap, t + 10, true).await;
    assert_eq!(next(gap).await, t as u64 + 11);

    // Another repository's rows and another key's rows are not this one's.
    let other = repo("other");
    plant_ref_state(&f, &pk(), &other, t + 50, false).await;
    plant_ref_state(&f, &relay, &repo("neighbor"), t + 50, false).await;
    assert_eq!(next(other).await, t as u64);
}

/// The stamp read runs under the repository row's lock, so every scan it
/// makes is bounded by the candidate in its index condition, not a walk of
/// every kind:30618 the relay has signed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_next_stamp_reads_its_index() {
    let f = fixture().await;
    let relay = pk();
    sqlx::query(
        "INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                             d_tag, deleted_at) \
         SELECT $1, sha256(convert_to($3 || n, 'UTF8')), $2, \
                now() - (n % 300) * interval '1 day' - n * interval '1 second', 30618, '[]', '', \
                $4, 'repo-' || (n % 4000), CASE WHEN n % 7 = 0 THEN now() END \
         FROM generate_series(1, 20000) n",
    )
    .bind(f.community.as_uuid())
    .bind(relay.as_slice())
    .bind(Uuid::new_v4().to_string())
    .bind([0u8; 64].as_slice())
    .execute(&f.pool)
    .await
    .expect("kind:30618 rows");
    sqlx::raw_sql("ANALYZE events")
        .execute(&f.pool)
        .await
        .expect("analyze");
    let mut tx = f.tx().await;
    let default = stamp_plan(&mut tx, &f, &relay).await;
    assert_bounded(&default);
    // A bitmap plan bounds its index scan the same way.
    sqlx::raw_sql("SET LOCAL enable_indexscan = off; SET LOCAL enable_seqscan = off")
        .execute(tx.conn())
        .await
        .expect("force a bitmap plan");
    let bitmap = stamp_plan(&mut tx, &f, &relay).await;
    assert!(bitmap.to_string().contains("Bitmap Index Scan"), "{bitmap}");
    assert_bounded(&bitmap);
    tx.rollback().await.expect("rollback");
}

async fn stamp_plan(tx: &mut CommunityTx, f: &Fixture, relay: &[u8]) -> serde_json::Value {
    // Only a fixed EXPLAIN prefix and the production SQL are concatenated.
    let explain = format!("EXPLAIN (FORMAT JSON) {NEXT_REF_STATE_SQL}");
    sqlx::query_scalar(sqlx::AssertSqlSafe(explain.as_str()))
        .bind(f.community.as_uuid())
        .bind(buzz_core::kind::KIND_GIT_REPO_STATE as i32)
        .bind(relay)
        .bind("repo-quiet")
        .bind(Utc::now().timestamp())
        .fetch_one(tx.conn())
        .await
        .expect("explain")
}

/// Every scan bounds its index by the candidate: without the lower bound it
/// walks every kind:30618 the relay signed and filters on `d_tag`. A bitmap
/// heap scan only rechecks; its bitmap index scans carry the bound.
fn assert_bounded(plan: &serde_json::Value) {
    fn scans(node: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
        if node["Node Type"]
            .as_str()
            .is_some_and(|t| t.contains("Scan") && t != "Bitmap Heap Scan")
        {
            out.push(node.clone());
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            scans(child, out);
        }
    }
    let mut found = Vec::new();
    scans(&plan[0]["Plan"], &mut found);
    assert!(!found.is_empty(), "{plan}");
    for scan in &found {
        assert!(
            scan["Index Cond"]
                .as_str()
                .is_some_and(|cond| cond.contains("created_at >=")),
            "{scan}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn historical_git_attribution_resolves_the_controlling_person() {
    for reverse in [false, true] {
        let f = fixture().await;
        let (agent, owner, person) = (pk(), pk(), pk());
        let mut edges = [(agent, owner), (owner, person)];
        if reverse {
            edges.reverse();
        }
        for (key, parent) in edges {
            sqlx::query(
                "INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)",
            )
            .bind(f.community.as_uuid())
            .bind(key.as_slice())
            .bind(parent.as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,object_id,detail)
            VALUES ($1,1,$2,'git_landed',$3,$4,$5)",
        )
        .bind(f.community.as_uuid())
        .bind(pk().as_slice())
        .bind(agent.as_slice())
        .bind(f.repo.to_string())
        .bind(serde_json::json!({"kind":"push","for":hex::encode(owner)}))
        .execute(&f.pool)
        .await
        .unwrap();
        let mut tx = f.tx().await;
        assert!(introducers(&mut tx, &f.repo, &["a".repeat(40)])
            .await
            .unwrap()
            .contains(&hex::encode(person)));
        assert_eq!(
            controlling_person(&mut tx, f.channel, &agent, true)
                .await
                .unwrap(),
            Ok(person.to_vec())
        );
        assert_eq!(
            controlling_person(&mut tx, f.channel, &owner, true)
                .await
                .unwrap(),
            Ok(person.to_vec())
        );
        assert_eq!(
            controlling_person(&mut tx, f.channel, &agent, false)
                .await
                .unwrap(),
            Err("controlling owner is not admitted")
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn git_controller_bounds_depth_and_rejects_cycles() {
    let f = fixture().await;
    let keys: Vec<_> = (0..MAX_OWNER_DEPTH + 2).map(|_| pk()).collect();
    for pair in keys.windows(2) {
        sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
            .bind(f.community.as_uuid())
            .bind(pair[0].as_slice())
            .bind(pair[1].as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let mut tx = f.tx().await;
    assert_eq!(
        controlling_person(&mut tx, f.channel, &keys[0], true)
            .await
            .unwrap(),
        Err("agent ownership chain is cyclic or longer than 16 edges")
    );
    assert_eq!(
        controlling_person(&mut tx, f.channel, &keys[1], true)
            .await
            .unwrap(),
        Ok(keys.last().unwrap().to_vec())
    );
    sqlx::query(
        r#"INSERT INTO audit_log (community_id,seq,hash,action,actor_pubkey,object_id,detail)
        VALUES ($1,1,$2,'git_landed',$3,$4,'{"kind":"push"}'::jsonb)"#,
    )
    .bind(f.community.as_uuid())
    .bind(pk().as_slice())
    .bind(keys[0].as_slice())
    .bind(f.repo.to_string())
    .execute(tx.conn())
    .await
    .unwrap();
    let root = hex::encode(keys.last().unwrap());
    let independent_key = pk();
    let independent = hex::encode(independent_key);
    sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
        .bind(f.community.as_uuid())
        .bind(pk().as_slice())
        .bind(independent_key.as_slice())
        .execute(tx.conn())
        .await
        .unwrap();
    let excluded = introducers(&mut tx, &f.repo, &["a".repeat(40)])
        .await
        .unwrap();
    assert!(excluded.contains(&root));
    assert!(!excluded.contains(&independent));
    sqlx::query("INSERT INTO users (community_id,pubkey,agent_owner_pubkey) VALUES ($1,$2,$3)")
        .bind(f.community.as_uuid())
        .bind(keys.last().unwrap().as_slice())
        .bind(keys[0].as_slice())
        .execute(tx.conn())
        .await
        .unwrap();
    assert_eq!(
        controlling_person(&mut tx, f.channel, &keys[0], true)
            .await
            .unwrap(),
        Err("agent ownership chain is cyclic or longer than 16 edges")
    );
}

/// `owner_edges` returns each key and every owner recorded above it, each
/// with its own recorded owner: a chain ends at an unowned key, a cycle is
/// visited once, and another community's ownership adds no edge.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn owner_edges_follow_recorded_owners_in_this_community() {
    let f = fixture().await;
    let other = fixture().await;
    let (agent, owner, top, x, y, lone) = (pk(), pk(), pk(), pk(), pk(), pk());
    let record = |pool: &PgPool, community: CommunityId, key: [u8; 32], to: [u8; 32]| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) VALUES ($1, $2, $3)",
            )
            .bind(community.as_uuid())
            .bind(key.as_slice())
            .bind(to.as_slice())
            .execute(&pool)
            .await
            .expect("record owner");
        }
    };
    record(&f.pool, f.community, agent, owner).await;
    record(&f.pool, f.community, owner, top).await;
    record(&f.pool, f.community, x, y).await;
    record(&f.pool, f.community, y, x).await;
    // Elsewhere `lone` is owned and `top` has an owner; neither counts here.
    record(&other.pool, other.community, lone, agent).await;
    record(&other.pool, other.community, top, lone).await;

    let mut tx = f.tx().await;
    let edges = owner_edges(&mut tx, &[agent, x, lone].map(hex::encode))
        .await
        .expect("owner edges");
    tx.rollback().await.expect("rollback");
    let h = hex::encode;
    assert_eq!(
        edges,
        BTreeMap::from([
            (h(agent), Some(h(owner))),
            (h(owner), Some(h(top))),
            (h(top), None),
            (h(x), Some(h(y))),
            (h(y), Some(h(x))),
            (h(lone), None),
        ])
    );

    let mut tx = f.tx().await;
    assert!(owner_edges(&mut tx, &[]).await.expect("empty").is_empty());
    assert!(
        owner_edges(&mut tx, &["not hex".into()]).await.is_err(),
        "a malformed key is refused"
    );
    tx.rollback().await.expect("rollback");
}
