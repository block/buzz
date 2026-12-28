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

/// Mutation: drop either UPDATE from `forget_stale_previews` → RED. The run's
/// last step clears her own previews too, so the batch's clearing is covered
/// by [`account_deletion_forgets_previews_of_messages_relayed_for_her`].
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

    // Previews of hers that reappear, as from a write still in flight, or
    // that name a message an earlier run erased, are not planned again. The
    // run's last step clears them, so a rerun finishes.
    Late {
        db: &db,
        community,
        channel,
        key: &alice_key,
    }
    .in_both()
    .await;
    db.user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("a rerun clears what reappeared");
    assert!(cached(&db, community).await.is_empty());
}

/// A row whose newest message is his forgets that hers was the newest by
/// anyone else. His preview stays as it was.
///
/// Mutations: drop either `other_id` UPDATE from `forget_activity_previews` →
/// RED; have one clear the whole row → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_forgets_messages_behind_the_newest() {
    let (db, community, channel, alice, bob) = setup().await;
    activity::set_writer_enabled(true);
    let question = message(&db, community, channel, &alice, "alice asks", None).await;
    let thread = Some((&question, &question, 1));
    message(&db, community, channel, &alice, "alice adds", thread).await;
    message(&db, community, channel, &bob, "bob answers", thread).await;
    message(&db, community, channel, &bob, "bob moves on", None).await;
    activity::flush().await;
    let named = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM channel_heads \
                    WHERE community_id = $1 AND other_id IS NOT NULL) \
                + (SELECT count(*) FROM thread_heads \
                    WHERE community_id = $1 AND other_id IS NOT NULL)",
        )
        .bind(community.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("count rows that name another message")
    };
    assert_eq!(named().await, 2);
    let his = cached(&db, community).await;
    assert_eq!(his.len(), 2);
    db.user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("delete alice's messages");
    assert_eq!(named().await, 0);
    assert_eq!(cached(&db, community).await, his);
}

/// Deleting a person's account clears `person_*` and marks `seen_at = NULL` on
/// channel and thread rows where an agent posted after her, without erasing the
/// agent's preview.
///
/// Mutations: drop either `person_id` UPDATE from `forget_activity_previews` -> RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_forgets_person_messages_behind_an_agent_head() {
    let (db, community, channel, alice, owner) = setup().await;
    let agent = nostr::Keys::generate();
    sqlx::query(
        "INSERT INTO users (community_id, pubkey, agent_owner_pubkey) \
         VALUES ($1, $2, $3) ON CONFLICT (community_id, pubkey) DO UPDATE \
         SET agent_owner_pubkey = EXCLUDED.agent_owner_pubkey",
    )
    .bind(community.as_uuid())
    .bind(agent.public_key().to_bytes().as_slice())
    .bind(owner.public_key().to_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("register agent");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey) \
         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(channel)
    .bind(agent.public_key().to_bytes().as_slice())
    .execute(db.pool())
    .await
    .expect("join agent");

    activity::set_writer_enabled(true);
    let question = message(&db, community, channel, &alice, "alice asks", None).await;
    let thread = Some((&question, &question, 1));
    message(&db, community, channel, &alice, "alice replies", thread).await;
    message(&db, community, channel, &agent, "agent replies", thread).await;
    message(&db, community, channel, &agent, "agent follows up", None).await;
    activity::flush().await;

    let named_person = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM channel_heads \
                    WHERE community_id = $1 AND person_id IS NOT NULL) \
                + (SELECT count(*) FROM thread_heads \
                    WHERE community_id = $1 AND person_id IS NOT NULL)",
        )
        .bind(community.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("count rows with person_id")
    };
    let verified = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM channel_heads \
                    WHERE community_id = $1 AND seen_at IS NOT NULL) \
                + (SELECT count(*) FROM thread_heads \
                    WHERE community_id = $1 AND seen_at IS NOT NULL)",
        )
        .bind(community.as_uuid())
        .fetch_one(db.pool())
        .await
        .expect("count verified rows")
    };
    sqlx::query("UPDATE channel_heads SET seen_at = now() WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("mark channel head verified");
    sqlx::query("UPDATE thread_heads SET seen_at = now() WHERE community_id = $1")
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("mark thread head verified");
    assert_eq!(named_person().await, 2);
    assert_eq!(verified().await, 2);
    let agent_previews = cached(&db, community).await;
    assert_eq!(agent_previews.len(), 2);

    db.user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("delete alice's messages");
    assert_eq!(named_person().await, 0);
    assert_eq!(verified().await, 0);
    assert_eq!(cached(&db, community).await, agent_previews);
}

/// A message the trusted relay signed for her keeps the relay's key in its
/// preview. Only the batch that erases the message clears that preview; the
/// last step looks for her key.
///
/// Mutation: drop either UPDATE from `forget_activity_previews` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_forgets_previews_of_messages_relayed_for_her() {
    use super::scrub_postgres_tests::timestamp;
    use nostr::{EventBuilder, Kind, Tag, Timestamp};
    let (db, community, channel, alice, bob) = setup().await;
    activity::set_writer_enabled(true);
    let relay = nostr::Keys::generate();
    let question = message(&db, community, channel, &bob, "bob asks", None).await;
    let for_alice = |text: &str, thread: Option<&nostr::Event>| {
        let mut tags = vec![
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["actor", &alice.public_key().to_hex()]).unwrap(),
        ];
        if let Some(root) = thread {
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "root"]).unwrap());
            tags.push(Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap());
        }
        EventBuilder::new(Kind::Custom(9), text)
            .tags(tags)
            .custom_created_at(Timestamp::now())
            .sign_with_keys(&relay)
            .unwrap()
    };
    let answer = for_alice("relayed answer", Some(&question));
    let thread = crate::event::ThreadMetadataParams {
        event_id: answer.id.as_bytes(),
        event_created_at: timestamp(&answer),
        channel_id: channel,
        parent_event_id: Some(question.id.as_bytes()),
        parent_event_created_at: Some(timestamp(&question)),
        root_event_id: Some(question.id.as_bytes()),
        root_event_created_at: Some(timestamp(&question)),
        depth: 1,
        broadcast: false,
    };
    let scope = crate::Scope::Channel(community, channel);
    db.insert_event_with_thread_metadata(scope.clone(), &answer, Some(thread))
        .await
        .unwrap();
    let sign_off = for_alice("relayed sign-off", None);
    db.insert_event_with_thread_metadata(scope, &sign_off, None)
        .await
        .unwrap();
    activity::flush().await;
    let relay_key = relay.public_key().to_bytes().to_vec();
    assert_eq!(
        cached(&db, community).await,
        [
            ("relayed answer".to_owned(), relay_key.clone()),
            ("relayed sign-off".to_owned(), relay_key),
        ]
    );

    let mut options = options(community, &alice);
    options.relay_pubkey = Some(relay.public_key().to_hex());
    db.user_deletion_store()
        .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
        .await
        .expect("delete the messages relayed for alice");
    assert!(cached(&db, community).await.is_empty());
}

/// Where a late preview of hers goes: a new row in a cache table.
struct Late<'a> {
    db: &'a crate::Db,
    community: buzz_core::CommunityId,
    channel: Uuid,
    key: &'a [u8],
}

impl Late<'_> {
    /// A late preview in a new channel row and a new thread row.
    async fn in_both(&self) {
        for table in ["channel_heads", "thread_heads"] {
            self.in_table(table).await;
        }
    }

    async fn in_table(&self, table: &str) {
        let Self {
            db,
            community,
            channel,
            key,
        } = *self;
        // The channel row takes a channel of its own, so it does not
        // collide with the channel's row; the thread row takes a new root.
        let query = if table == "channel_heads" {
            sqlx::query(
                "INSERT INTO channel_heads (community_id, channel_id, head_text, head_pubkey,
                    updated_at)
                 VALUES ($1, $2, 'late', $3, now())",
            )
            .bind(community.as_uuid())
            .bind(Uuid::new_v4())
            .bind(key)
        } else {
            sqlx::query(
                "INSERT INTO thread_heads (community_id, root_id, channel_id, activity_text,
                    activity_pubkey, updated_at)
                 VALUES ($1, $2, $3, 'late', $4, now())",
            )
            .bind(community.as_uuid())
            .bind(Uuid::new_v4().as_bytes().repeat(2))
            .bind(channel)
            .bind(key)
        };
        query.execute(db.pool()).await.expect("a late preview");
    }
}

/// The check that ends a run refuses while either cache still names her: a
/// preview that lands after the run's last step.
///
/// Mutation: drop either cache check from `verify_remaining` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_check_refuses_either_late_preview() {
    let (db, community, channel, alice, _bob) = setup().await;
    let alice_key = alice.public_key().to_bytes().to_vec();
    let options = options(community, &alice);
    let start = serde_json::json!({
        "target_pubkeys": [hex::encode(&alice_key)],
        "trusted_relay_pubkey": null,
    });
    let late = Late {
        db: &db,
        community,
        channel,
        key: &alice_key,
    };
    let verify = || async {
        super::grouped::verify_remaining(
            &mut db.pool().acquire().await.expect("connection"),
            &options,
            &start,
        )
        .await
    };
    for table in ["channel_heads", "thread_heads"] {
        verify().await.expect("nothing of hers remains yet");
        late.in_table(table).await;
        let refused = verify().await.expect_err(table);
        assert!(
            refused.to_string().contains("rows remain"),
            "{table}: {refused}"
        );
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE community_id = $1"
        )))
        .bind(community.as_uuid())
        .execute(db.pool())
        .await
        .expect("clear the late row");
    }
}
