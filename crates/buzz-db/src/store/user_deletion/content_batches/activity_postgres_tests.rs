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

/// A message the trusted relay signed for her keeps the relay's key in its
/// preview. Only the batch that erases the message clears that preview; the
/// last step looks for her key.
///
/// Mutation: drop any of the three UPDATEs from `forget_activity_previews` →
/// RED (the third clears the thread row's attention pointer).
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
            ("relayed sign-off".to_owned(), relay_key.clone()),
        ]
    );
    assert_eq!(pointed_at(&db, community).await, [relay_key]);

    let mut options = options(community, &alice);
    options.relay_pubkey = Some(relay.public_key().to_hex());
    db.user_deletion_store()
        .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
        .await
        .expect("delete the messages relayed for alice");
    assert!(cached(&db, community).await.is_empty());
    assert!(pointed_at(&db, community).await.is_empty());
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

/// The authors of the replies that thread rows point at as the newest to
/// earn attention.
async fn pointed_at(db: &crate::Db, community: buzz_core::CommunityId) -> Vec<Vec<u8>> {
    sqlx::query_scalar(
        "SELECT attention_pubkey FROM thread_heads
            WHERE community_id = $1 AND attention_pubkey IS NOT NULL ORDER BY 1",
    )
    .bind(community.as_uuid())
    .fetch_all(db.pool())
    .await
    .expect("read attention pointers")
}

/// A channel of a community, for the rows a test adds to it.
struct Room<'a> {
    db: &'a crate::Db,
    community: buzz_core::CommunityId,
    channel: Uuid,
}

impl Room<'_> {
    /// A reply to `question` that is for agents only, so it earns no
    /// attention.
    async fn reply_for_agents(&self, author: &nostr::Keys, question: &nostr::Event) {
        use super::scrub_postgres_tests::timestamp;
        use nostr::{EventBuilder, Kind, Tag, Timestamp};
        let status = EventBuilder::new(Kind::Custom(9), "bob's status")
            .tags([
                Tag::parse(["h", &self.channel.to_string()]).unwrap(),
                Tag::parse(["e", &question.id.to_hex(), "", "root"]).unwrap(),
                Tag::parse(["e", &question.id.to_hex(), "", "reply"]).unwrap(),
                Tag::parse(["audience", "agents"]).unwrap(),
            ])
            .custom_created_at(Timestamp::now())
            .sign_with_keys(author)
            .unwrap();
        let thread = crate::event::ThreadMetadataParams {
            event_id: status.id.as_bytes(),
            event_created_at: timestamp(&status),
            channel_id: self.channel,
            parent_event_id: Some(question.id.as_bytes()),
            parent_event_created_at: Some(timestamp(question)),
            root_event_id: Some(question.id.as_bytes()),
            root_event_created_at: Some(timestamp(question)),
            depth: 1,
            broadcast: false,
        };
        let scope = crate::Scope::Channel(self.community, self.channel);
        self.db
            .insert_event_with_thread_metadata(scope, &status, Some(thread))
            .await
            .unwrap();
    }

    /// A thread row that points at a reply of `key`'s, as a write in flight
    /// leaves one after an erasure.
    async fn late_pointer(&self, key: &[u8]) {
        sqlx::query(
            "INSERT INTO thread_heads (community_id, root_id, channel_id, attention_pubkey,
                updated_at)
             VALUES ($1, $2, $3, $4, now())",
        )
        .bind(self.community.as_uuid())
        .bind(Uuid::new_v4().as_bytes().repeat(2))
        .bind(self.channel)
        .bind(key)
        .execute(self.db.pool())
        .await
        .expect("a late pointer");
    }
}

/// A thread row whose newest reply is another person's, for agents only,
/// still points at her reply as the newest to earn attention. Erasing her
/// messages clears the pointer, and so does the run's last step for one that
/// reappears; the run refuses to finish while one remains.
///
/// Mutation: drop the attention UPDATE from `forget_stale_previews` → RED
/// (the late pointer outlives the rerun); the pointer check from `remains` →
/// RED (the check does not refuse it); the pointer owner from
/// `stale_previews` → RED. The batch's own clearing is covered by
/// [`account_deletion_forgets_previews_of_messages_relayed_for_her`], since
/// the run's last step clears her own pointers too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_forgets_attention_pointers_to_her_replies() {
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
    let room = Room {
        db: &db,
        community,
        channel,
    };
    room.reply_for_agents(&bob, &question).await;
    activity::flush().await;
    let alice_key = alice.public_key().to_bytes().to_vec();
    let bob_key = bob.public_key().to_bytes().to_vec();
    assert_eq!(
        cached(&db, community).await,
        [
            ("bob asks".to_owned(), bob_key.clone()),
            ("bob's status".to_owned(), bob_key.clone()),
        ],
        "the thread previews bob's status",
    );
    assert_eq!(
        pointed_at(&db, community).await,
        std::slice::from_ref(&alice_key)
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
    assert!(pointed_at(&db, community).await.is_empty());

    // A pointer of hers that reappears, as from a write still in flight, is
    // not planned again; the run's last step clears it, so a rerun finishes.
    room.late_pointer(&alice_key).await;
    let start = serde_json::json!({
        "target_pubkeys": [hex::encode(&alice_key)],
        "trusted_relay_pubkey": null,
    });
    let refused = super::grouped::verify_remaining(
        &mut db.pool().acquire().await.expect("connection"),
        &options(community, &alice),
        &start,
    )
    .await
    .expect_err("a pointer of hers remains");
    assert!(refused.to_string().contains("rows remain"), "{refused}");
    db.user_deletion_store()
        .run_message_batches(
            &options(community, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .expect("a rerun clears what reappeared");
    assert!(pointed_at(&db, community).await.is_empty());
}
