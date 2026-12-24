use super::*;
use crate::CreateCommunityWithOwnerResult;
use crate::Scope;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

const ALLOW: AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());

#[tokio::test]
#[ignore = "requires Postgres"]
async fn device_dm_reuses_existing_history_in_either_open_order() {
    let (pool, _scratch) =
        crate::test_support::ScratchDb::migrated(&crate::test_support::database_url(), "device_dm")
            .await;
    let db = Db::from_pool(pool);
    let relay = nostr::Keys::generate();
    let owner = nostr::Keys::generate().public_key().to_hex();
    let community = match db
        .create_community_with_owner(Scope::Fleet, "devices.example.org", &owner, &relay)
        .await
        .unwrap()
        .outcome
    {
        CreateCommunityWithOwnerResult::Created(row) => row.id,
        other => panic!("unexpected community: {other:?}"),
    };
    let next = || nostr::Keys::generate().public_key().to_bytes();
    for first in [true, false] {
        let original = nostr::Keys::generate();
        let primary = original.public_key().to_bytes();
        let other = nostr::Keys::generate();
        let second = other.public_key().to_bytes();
        let service = next();
        for key in [primary, second, service] {
            db.ensure_user(Scope::Home(community), &key).await.unwrap();
            let _write = crate::relay_members::add_relay_member(
                db.pool(),
                community,
                &hex::encode(key),
                "member",
                Some(&owner),
                &relay,
            )
            .await
            .unwrap();
        }
        let peers = [service.as_slice()];
        let open = || open_dm(db.pool(), community, &peers, &primary, false, ALLOW);
        let sign = |keys: &nostr::Keys, id: uuid::Uuid, text: &str| {
            nostr::EventBuilder::new(nostr::Kind::Custom(9), text)
                .tags([nostr::Tag::parse(["h", &id.to_string()]).unwrap()])
                .sign_with_keys(keys)
                .unwrap()
        };
        let prior = if first {
            let id = open().await.unwrap().0.id;
            db.insert_event(
                Scope::Channel(community, id),
                &sign(&original, id, "before enrollment"),
            )
            .await
            .unwrap();
            Some(id)
        } else {
            None
        };
        let (channel, created, joined) = db
            .open_device_dm(Scope::Home(community), &primary, &service, &second)
            .await
            .unwrap();
        assert_eq!(created, !first);
        assert!(joined);
        if let Some(id) = prior {
            assert_eq!(channel.id, id);
        }
        let scope = Scope::Channel(community, channel.id);
        db.insert_event(
            scope.clone(),
            &sign(&other, channel.id, "from second device"),
        )
        .await
        .unwrap();
        let query = crate::event::EventQuery {
            channel_id: Some(channel.id),
            kinds: Some(vec![9]),
            ..crate::event::EventQuery::for_community(community)
        };
        for reader in [primary, second] {
            assert!(
                crate::channel_members::is_member(db.pool(), community, channel.id, &reader)
                    .await
                    .unwrap()
            );
            assert_eq!(
                db.query_events(scope.clone(), &query).await.unwrap().len(),
                if first { 2 } else { 1 }
            );
        }
        assert!(
            matches!(db.grow_dm(scope, &primary, &[], ALLOW, DmGrowMode::Include).await.unwrap(),DmGrowth::Grown{added} if added.is_empty())
        );
        assert_eq!(open().await.unwrap().0.id, channel.id);
        let (again, created, joined) = db
            .open_device_dm(Scope::Home(community), &primary, &service, &second)
            .await
            .unwrap();
        assert_eq!(channel.id, again.id);
        assert!(!created && !joined);
        assert!(
            crate::channel_members::is_member(db.pool(), community, channel.id, &second)
                .await
                .unwrap()
        );
        assert!(db
            .open_device_dm(Scope::Home(community), &primary, &service, &next())
            .await
            .is_err());
        sqlx::query("UPDATE channel_members SET removed_at = clock_timestamp() WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3")
            .bind(community.as_uuid()).bind(channel.id).bind(second.as_slice()).execute(db.pool()).await.unwrap();
        assert!(db
            .open_device_dm(Scope::Home(community), &primary, &service, &second)
            .await
            .is_err());
        assert!(
            !crate::channel_members::is_member(db.pool(), community, channel.id, &second)
                .await
                .unwrap()
        );
    }
}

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
