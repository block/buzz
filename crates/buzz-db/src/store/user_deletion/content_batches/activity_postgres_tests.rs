//! Account deletion clears the activity list's cached previews of the
//! messages it erases or scrubs, and refuses to finish while one remains.
use super::scrub_postgres_tests::{message, options, setup};
use crate::store::activity;
use crate::user_deletion::ExecutionMode;
use uuid::Uuid;

/// The texts and authors the shared rows of `channel` keep.
async fn cached(db: &crate::Db, community: buzz_core::CommunityId) -> Vec<(String, Vec<u8>)> {
    sqlx::query_as(
        "SELECT head_text, head_pubkey FROM channel_heads
            WHERE community_id = $1 AND head_text IS NOT NULL
         UNION ALL
         SELECT activity_text, activity_pubkey FROM thread_heads
            WHERE community_id = $1 AND activity_text IS NOT NULL
         ORDER BY 1",
    )
    .bind(community.as_uuid())
    .fetch_all(db.pool())
    .await
    .expect("read cached previews")
}

/// Mutation: drop either UPDATE from `forget_activity_previews`, or the two
/// cache checks from `verify_remaining` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_forgets_cached_previews() {
    let (db, community, channel, alice, bob) = setup().await;
    activity::set_writer_enabled(true);
    let question = message(&db, community, channel, &bob, "bob asks", None).await;
    message(
        &db,
        community,
        channel,
        &alice,
        "alice answers",
        Some((&question, &question, 1)),
    )
    .await;
    message(&db, community, channel, &alice, "alice signs off", None).await;
    activity::flush().await;
    let alice_key = alice.public_key().to_bytes().to_vec();
    assert_eq!(
        cached(&db, community).await,
        [
            ("alice answers".to_owned(), alice_key.clone()),
            ("alice signs off".to_owned(), alice_key.clone()),
        ]
    );

    db.user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("delete alice's messages");
    assert!(cached(&db, community).await.is_empty());
    let unverified: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_heads WHERE community_id = $1 AND seen_at IS NULL",
    )
    .bind(community.as_uuid())
    .fetch_one(db.pool())
    .await
    .expect("count unverified rows");
    assert_eq!(unverified, 1, "the next read rebuilds the channel's row");

    // A preview of hers that reappears, as from a write still in flight, keeps
    // the job from reporting it done.
    sqlx::query(
        "INSERT INTO thread_heads (community_id, root_id, channel_id, activity_text,
            activity_pubkey, updated_at)
         VALUES ($1, $2, $3, 'late', $4, now())",
    )
    .bind(community.as_uuid())
    .bind(Uuid::new_v4().as_bytes().repeat(2))
    .bind(channel)
    .bind(&alice_key)
    .execute(db.pool())
    .await
    .expect("a late preview");
    let refused = db
        .user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect_err("a preview remains");
    assert!(refused.to_string().contains("rows remain"), "{refused}");
}
