use super::*;
use crate::CreateCommunityWithOwnerResult;
use crate::Scope;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

const ALLOW: AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());

#[tokio::test]
#[ignore = "requires Postgres"]
async fn cluster_global_concurrent_dm_creation_reports_only_the_inserter() {
    // Exercise both interactive opens racing each other, and a workflow's
    // visibility-preserving create racing an interactive open.
    for second_is_interactive in [true, false] {
        let url = crate::test_support::database_url();
        let db = Db::from_pool(PgPool::connect(&url).await.expect("database"));
        let author = nostr::Keys::generate().public_key().to_bytes();
        let recipient = nostr::Keys::generate().public_key().to_bytes();
        let community = match db
            .create_community_with_owner(
                Scope::Fleet,
                &format!("dm-race-{}.example.org", Uuid::new_v4().simple()),
                &hex::encode(author),
                &nostr::Keys::generate(),
            )
            .await
            .expect("community")
            .outcome
        {
            CreateCommunityWithOwnerResult::Created(row) => row.id,
            other => panic!("unexpected community: {other:?}"),
        };
        for key in [&author, &recipient] {
            db.ensure_user(Scope::Home(community), key)
                .await
                .expect("user");
        }
        // Dedicated one-connection pools let the barrier identify both writers
        // exactly, without relying on scheduling or sleeping before the race.
        let first = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("first pool");
        let second = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("second pool");
        let mut pids = Vec::new();
        for pool in [&first, &second] {
            pids.push(
                sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
                    .fetch_one(pool)
                    .await
                    .expect("writer PID"),
            );
        }
        let mut barrier = db.pool().begin().await.expect("barrier");
        sqlx::query("LOCK TABLE channels IN SHARE MODE")
            .execute(&mut *barrier)
            .await
            .expect("block inserts, allow lookups");
        let first_pool = first.clone();
        let first_task = tokio::spawn(async move {
            open_dm(&first_pool, community, &[&recipient], &author, false, ALLOW).await
        });
        let second_pool = second.clone();
        let second_task = tokio::spawn(async move {
            if second_is_interactive {
                open_dm(
                    &second_pool,
                    community,
                    &[&recipient],
                    &author,
                    false,
                    ALLOW,
                )
                .await
            } else {
                create_dm_if_missing(&second_pool, community, &[&author, &recipient], &author).await
            }
        });
        let both_at_insert = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_locks WHERE pid = ANY($1) \
                     AND relation = 'channels'::regclass AND NOT granted",
                )
                .bind(&pids)
                .fetch_one(db.pool())
                .await
                .expect("blocked writers");
                if waiting == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        barrier.rollback().await.expect("release inserts");
        both_at_insert.expect("both callers must reach INSERT before the barrier is released");
        let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(first_task, second_task)
        })
        .await
        .expect("writers finish");
        let (first_channel, first_created) = first_result.expect("first task").expect("first open");
        let (second_channel, second_created) =
            second_result.expect("second task").expect("second open");
        assert_eq!(first_channel.id, second_channel.id);
        assert_ne!(
            first_created, second_created,
            "exactly one caller created the DM"
        );
        assert_eq!(
            db.get_members(Scope::Channel(community, first_channel.id))
                .await
                .expect("members")
                .len(),
            2
        );

        db.hide_dm(Scope::Channel(community, first_channel.id), &author)
            .await
            .expect("hide");
        let (reused, created) = db
            .create_dm_if_missing(Scope::Home(community), &[&author, &recipient], &author)
            .await
            .expect("workflow reuse");
        assert_eq!(reused.id, first_channel.id);
        assert!(!created);
        assert!(db
            .list_hidden_dms(Scope::User(
                community,
                nostr::PublicKey::from_slice(&author).unwrap()
            ))
            .await
            .expect("hidden DMs")
            .contains(&reused.id));
        let (reopened, created) = db
            .open_dm(Scope::Home(community), &[&recipient], &author, false, ALLOW)
            .await
            .expect("interactive reuse");
        assert_eq!(reopened.id, reused.id);
        assert!(!created);
        assert!(!db
            .list_hidden_dms(Scope::User(
                community,
                nostr::PublicKey::from_slice(&author).unwrap()
            ))
            .await
            .expect("hidden DMs")
            .contains(&reused.id));
        first.close().await;
        second.close().await;
        db.pool().close().await;
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleted_dm_does_not_block_reopening_the_same_pair() {
    let url = crate::test_support::database_url();
    let db = Db::from_pool(PgPool::connect(&url).await.expect("database"));
    let author = nostr::Keys::generate().public_key().to_bytes();
    let recipient = nostr::Keys::generate().public_key().to_bytes();
    let community = match db
        .create_community_with_owner(
            Scope::Fleet,
            &format!("dm-reopen-{}.example.org", Uuid::new_v4().simple()),
            &hex::encode(author),
            &nostr::Keys::generate(),
        )
        .await
        .expect("community")
        .outcome
    {
        CreateCommunityWithOwnerResult::Created(row) => row.id,
        other => panic!("unexpected community: {other:?}"),
    };
    let home = Scope::Home(community);
    for key in [&author, &recipient] {
        db.ensure_user(home.clone(), key).await.expect("user");
    }

    let (first, created) = db
        .open_dm(home.clone(), &[&recipient], &author, false, ALLOW)
        .await
        .expect("open dm");
    assert!(created);
    assert!(db
        .soft_delete_channel(Scope::Channel(community, first.id))
        .await
        .expect("delete dm"));

    // The deleted DM keeps its participant_hash; reopening must create a new
    // DM instead of failing on the unique index.
    let (second, created) = db
        .open_dm(home.clone(), &[&recipient], &author, false, ALLOW)
        .await
        .expect("reopen dm after delete");
    assert!(created);
    assert_ne!(second.id, first.id);

    // Two live DMs for one pair stay impossible.
    let (again, created) = db
        .open_dm(home.clone(), &[&recipient], &author, false, ALLOW)
        .await
        .expect("open dm again");
    assert!(!created);
    assert_eq!(again.id, second.id);

    // The index itself, not only the lookup, refuses a second live row: a
    // direct insert with a fresh id and the same hash fails on the new index.
    let hash = compute_participant_hash(&[&author, &recipient]);
    let duplicate = sqlx::query(
        "INSERT INTO channels \
             (id, community_id, name, channel_type, visibility, created_by, participant_hash) \
         VALUES ($1, $2, 'DM', 'dm', 'private', $3, $4)",
    )
    .bind(Uuid::new_v4())
    .bind(community.as_uuid())
    .bind(author.as_slice())
    .bind(hash.as_slice())
    .execute(db.pool())
    .await
    .expect_err("a second live DM row with the same hash is refused");
    let violation = duplicate.as_database_error().expect("database error");
    assert_eq!(violation.code().as_deref(), Some("23505"));
    assert_eq!(violation.constraint(), Some("idx_channels_dm_hash_live"));
}
