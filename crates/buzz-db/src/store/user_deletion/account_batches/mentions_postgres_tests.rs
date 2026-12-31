//! The worker-owned delete of the target's `user_mentions` rows runs its
//! lease and ownership checks in the transaction that deletes, so an
//! invocation that has lost its footing cannot commit a chunk.

use super::ownership::agents;
use super::*;
use std::sync::Mutex;
use std::time::Duration;

const AGENT: &str = "2222222222222222222222222222222222222222222222222222222222222222";

async fn seed_rows(f: &Fixture, n: i64) {
    sqlx::query(
        "INSERT INTO user_mentions (community_id, pubkey_hex, event_id, event_created_at, \
         channel_id, event_kind) \
         SELECT $1, $2, decode(lpad(to_hex(n), 64, '0'), 'hex'), now(), gen_random_uuid(), 9 \
         FROM generate_series(1, $3) n",
    )
    .bind(f.options.community)
    .bind(TARGET)
    .bind(n)
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn rows(f: &Fixture) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM user_mentions WHERE community_id=$1 AND pubkey_hex=$2")
        .bind(f.options.community)
        .bind(TARGET)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn preflight(f: &Fixture) -> Options {
    let mut options = validated(&f.options).unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    options.agents = agents(&mut conn, f.options.community, &options.target, false)
        .await
        .unwrap();
    assert_eq!(options.agents, vec![AGENT.to_owned()]);
    options
}

fn summary() -> AccountBatchSummary {
    AccountBatchSummary {
        record: "account_batches_summary",
        read_only: false,
        items: 0,
        batches: 0,
        supported_scope_exhausted: true,
    }
}

async fn own_agent(f: &Fixture, owner: Option<&str>) {
    sqlx::query("UPDATE users SET agent_owner_pubkey=decode($1,'hex') WHERE community_id=$2 AND pubkey=decode($3,'hex')")
        .bind(owner).bind(f.options.community).bind(AGENT).execute(&f.pool).await.unwrap();
}

/// Ownership revoked after the preflight, with rows still present: the
/// delete does not commit.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_delete_after_ownership_was_revoked_does_not_commit() {
    let f = Fixture::new().await;
    own_agent(&f, Some(TARGET)).await;
    seed_rows(&f, 3).await;
    let options = preflight(&f).await;
    own_agent(&f, None).await;

    let error = f
        .store()
        .delete_user_mentions(&options, &mut Vec::new(), None, &mut summary())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("agent ownership changed"));
    assert_eq!(rows(&f).await, 3, "nothing was deleted");
}

/// The check and the delete share a transaction: the agent rows the check
/// read stay locked until the chunk commits, so a change of ownership made
/// after the check waits for it instead of landing between the check and the
/// commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn the_ownership_check_holds_until_the_chunk_commits() {
    let f = Fixture::new().await;
    own_agent(&f, Some(TARGET)).await;
    seed_rows(&f, 2).await;
    let options = preflight(&f).await;

    let revoke = Mutex::new(None);
    let blocked = Mutex::new(false);
    let result = f
        .store()
        .delete_user_mentions_with(&options, &mut Vec::new(), None, &mut summary(), || async {
            // Between the checks and the delete of the first chunk only.
            if revoke.lock().unwrap().is_some() {
                return;
            }
            let pool = f.pool.clone();
            let community = f.options.community;
            let task = tokio::spawn(async move {
                sqlx::query("UPDATE users SET agent_owner_pubkey=NULL WHERE community_id=$1 AND pubkey=decode($2,'hex')")
                    .bind(community).bind(AGENT).execute(&pool).await.unwrap();
            });
            tokio::time::sleep(Duration::from_millis(600)).await;
            *blocked.lock().unwrap() = !task.is_finished();
            *revoke.lock().unwrap() = Some(task);
        })
        .await;
    // The chunk the check covered committed. The change of ownership then
    // went through, and the loop's next check either ran before it and found
    // nothing left, or after it and refused.
    if let Err(error) = &result {
        assert!(error.to_string().contains("agent ownership changed"));
    }
    let task = revoke.lock().unwrap().take().unwrap();
    task.await.unwrap();
    assert!(
        *blocked.lock().unwrap(),
        "the change of ownership must wait for the chunk's transaction"
    );
    assert_eq!(rows(&f).await, 0);
}

/// The same account step deletes the target's `user_channels` rows, in bounded
/// chunks, and keeps a bystander's.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_deletes_the_targets_channel_index_rows_only() {
    let f = Fixture::new().await;
    own_agent(&f, Some(TARGET)).await;
    let bystander = "3333333333333333333333333333333333333333333333333333333333333333";
    for who in [TARGET, bystander] {
        sqlx::query(
            "INSERT INTO user_channels (community_id, pubkey_hex, channel_id, role, joined_at) \
             SELECT $1, $2, gen_random_uuid(), 'member', now() FROM generate_series(1, 3)",
        )
        .bind(f.options.community)
        .bind(who)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let options = preflight(&f).await;
    let mut summary = summary();
    f.store()
        .delete_user_index(
            mentions::UserIndex::Channels,
            &options,
            &mut Vec::new(),
            None,
            &mut summary,
        )
        .await
        .unwrap();
    let count = |who: &'static str| {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM user_channels WHERE community_id=$1 AND pubkey_hex=$2",
        )
        .bind(f.options.community)
        .bind(who)
        .fetch_one(&f.pool)
    };
    assert_eq!(count(TARGET).await.unwrap(), 0);
    assert_eq!(count(bystander).await.unwrap(), 3);
    assert_eq!(summary.items, 3);
}
