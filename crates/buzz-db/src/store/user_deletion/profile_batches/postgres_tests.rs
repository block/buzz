use super::*;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use std::collections::BTreeMap;

struct Fixture {
    pool: PgPool,
    store: UserDeletionStore,
    community: Uuid,
    elsewhere: Uuid,
    human: Keys,
    agent: Keys,
    other: Keys,
    relay: Keys,
}
impl Fixture {
    async fn new() -> Self {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        let store = crate::Db::from_pool(pool.clone()).user_deletion_store();
        let f = Self {
            pool,
            store,
            community: Uuid::new_v4(),
            elsewhere: Uuid::new_v4(),
            human: Keys::generate(),
            agent: Keys::generate(),
            other: Keys::generate(),
            relay: Keys::generate(),
        };
        for c in [f.community, f.elsewhere] {
            sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
                .bind(c)
                .bind(format!("{c}.example.org"))
                .execute(&f.pool)
                .await
                .unwrap();
            for k in [&f.human, &f.agent, &f.other] {
                sqlx::query("INSERT INTO users(community_id,pubkey,display_name) VALUES($1,$2,'profile fixture')").bind(c).bind(k.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
            }
            sqlx::query(
                "UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=$3",
            )
            .bind(c)
            .bind(f.human.public_key().to_bytes().as_slice())
            .bind(f.agent.public_key().to_bytes().as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
        }
        f
    }
    fn options(&self, batch_size: u16) -> ProfileBatchOptions {
        ProfileBatchOptions {
            community: self.community,
            pubkey: self.human.public_key().to_hex(),
            relay_pubkeys: vec![self.relay.public_key().to_hex()],
            batch_size,
            max_items: 1000,
        }
    }
    async fn event(
        &self,
        c: Uuid,
        key: &Keys,
        kind: u16,
        tags: Vec<Vec<String>>,
        content: &str,
    ) -> Event {
        // Self-archive requests must retain the author as their explicit p subject.
        let event = EventBuilder::new(Kind::Custom(kind), content)
            .allow_self_tagging()
            .tags(tags.into_iter().map(|v| Tag::parse(v).unwrap()))
            .custom_created_at(Timestamp::now())
            .sign_with_keys(key)
            .unwrap();
        sqlx::query("INSERT INTO events(community_id,id,pubkey,created_at,kind,tags,content,sig) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
            .bind(c).bind(event.id.to_bytes().as_slice()).bind(event.pubkey.to_bytes().as_slice())
            .bind(chrono::DateTime::from_timestamp(event.created_at.as_secs() as i64,0).unwrap())
            .bind(i32::from(kind)).bind(serde_json::to_value(&event.tags).unwrap()).bind(&event.content).bind(event.sig.serialize().as_slice())
            .execute(&self.pool).await.unwrap();
        event
    }
    async fn profiles(&self) {
        for c in [self.community, self.elsewhere] {
            self.event(c, &self.human, 0, vec![], "human profile").await;
            self.event(c, &self.agent, 10100, vec![], "agent profile")
                .await;
            self.event(c, &self.other, 0, vec![], "surviving profile")
                .await;
            self.event(
                c,
                &self.human,
                30177,
                vec![vec!["d".into(), self.agent.public_key().to_hex()]],
                "configuration",
            )
            .await;
        }
        let subject = self.human.public_key().to_hex();
        let event = self
            .event(
                self.community,
                &self.relay,
                30382,
                vec![
                    vec!["d".into(), subject.clone()],
                    vec!["p".into(), subject.clone()],
                ],
                "",
            )
            .await;
        sqlx::query("INSERT INTO nip_fi_profile_heads(community_id,pubkey,issuer,issued_at,event) VALUES($1,$2,'https://issuer.example.org',1,$3)")
            .bind(self.community).bind(&subject).bind(serde_json::to_value(&event).unwrap()).execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO event_mentions(community_id,pubkey_hex,event_id,event_created_at,event_kind) VALUES($1,$2,$3,now(),30382)")
            .bind(self.community).bind(&subject).bind(event.id.to_bytes().as_slice()).execute(&self.pool).await.unwrap();
        for key in [&self.human, &self.other] {
            sqlx::query("INSERT INTO archived_identities(community_id,pubkey,consent_path,actor,request_event_id) VALUES($1,$2,'self',$2,$3)")
                .bind(self.community).bind(key.public_key().to_hex()).bind("a".repeat(64)).execute(&self.pool).await.unwrap();
        }
        self.event(
            self.community,
            &self.relay,
            13535,
            vec![
                vec!["-".into()],
                vec!["p".into(), subject],
                vec!["p".into(), self.other.public_key().to_hex()],
            ],
            "",
        )
        .await;
    }
}

async fn export(pool: &PgPool) -> BTreeMap<String, Value> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename FROM pg_tables WHERE schemaname='public' ORDER BY tablename",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut result = BTreeMap::new();
    for table in tables {
        let sql=format!("SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text),'[]'::jsonb) FROM public.\"{}\" t",table.replace('"',"\"\""));
        result.insert(
            table,
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    result
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn preview_delete_retry_preserve_other_identities_and_communities() {
    let f = Fixture::new().await;
    f.profiles().await;
    let before = export(&f.pool).await;
    let mut preview = Vec::new();
    let opts = f.options(2);
    let expected = f
        .store
        .run_profile_batches(&opts, false, None, &mut preview)
        .await
        .unwrap();
    assert_eq!(before, export(&f.pool).await, "preview changed database");
    assert!(expected.items > 2);
    assert!(expected.batches > 1);
    let output = String::from_utf8(preview).unwrap();
    assert!(output.contains("replace_archive_snapshot"));
    assert!(!output.contains("configuration"));
    assert!(!output.contains("human profile"));
    let mut deletion = Vec::new();
    let actual = f
        .store
        .run_profile_batches(
            &opts,
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut deletion,
        )
        .await
        .unwrap();
    assert_eq!(actual.items, expected.items);
    let after = export(&f.pool).await;
    for (table, rows) in &before {
        if ![
            "events",
            "users",
            "nip_fi_profile_heads",
            "archived_identities",
            "event_mentions",
            // Removing a mention row queues the cleanup of its index row.
            "outbox",
        ]
        .contains(&table.as_str())
            && !table.starts_with("events_")
        {
            assert_eq!(rows, &after[table], "unexpected change to {table}");
        }
    }
    let remaining: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT pubkey FROM users WHERE community_id=$1")
            .bind(f.community)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(remaining, vec![f.other.public_key().to_bytes().to_vec()]);
    for (table, old_rows) in &before {
        for row in old_rows.as_array().unwrap() {
            let key = row["pubkey"]
                .as_str()
                .unwrap_or("")
                .trim_start_matches("\\x");
            if row["community_id"] == json!(f.elsewhere) || key == f.other.public_key().to_hex() {
                assert!(
                    after[table].as_array().unwrap().contains(row),
                    "survivor changed in {table}"
                );
            }
        }
    }
    let other_count: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE community_id=$1")
        .bind(f.elsewhere)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(other_count, 3);
    let snapshot=sqlx::query("SELECT id,pubkey,extract(epoch FROM created_at)::bigint AS created_at,kind,tags,content,sig FROM events WHERE community_id=$1 AND kind=13535").bind(f.community).fetch_one(&f.pool).await.unwrap();
    use sqlx::Row;
    let signed:Event=serde_json::from_value(json!({"id":hex::encode(snapshot.get::<Vec<u8>,_>("id")),"pubkey":hex::encode(snapshot.get::<Vec<u8>,_>("pubkey")),"created_at":snapshot.get::<i64,_>("created_at"),"kind":13535,"tags":snapshot.get::<Value,_>("tags"),"content":snapshot.get::<String,_>("content"),"sig":hex::encode(snapshot.get::<Vec<u8>,_>("sig"))})).unwrap();
    signed.verify().unwrap();
    assert_eq!(
        signed
            .tags
            .iter()
            .filter(|t| t.as_slice().first().map(String::as_str) == Some("p"))
            .count(),
        1
    );
    assert!(serde_json::to_string(&signed.tags)
        .unwrap()
        .contains(&f.other.public_key().to_hex()));
    assert!(!serde_json::to_string(&signed.tags)
        .unwrap()
        .contains(&f.human.public_key().to_hex()));
    let second = f
        .store
        .run_profile_batches(&opts, true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(second.items, 0);
    assert_eq!(after, export(&f.pool).await);
}

/// Profile cleanup deletes the subject's `event_mentions` rows in a
/// community-keyed transaction. The subject's `user_mentions` row is not
/// deleted there: the transaction queues an item that names the subject, and
/// the indexer removes the row in the subject's own transaction.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_cleanup_queues_removal_of_the_subjects_index_row() {
    let f = Fixture::new().await;
    crate::user_mentions::activate(&f.pool).await.unwrap();
    f.profiles().await;
    let subject = f.human.public_key().to_hex();
    let event: Vec<u8> =
        sqlx::query_scalar("SELECT id FROM events WHERE community_id=$1 AND kind=30382")
            .bind(f.community)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO user_mentions(community_id,pubkey_hex,event_id,event_created_at,channel_id,event_kind) VALUES($1,$2,$3,now(),$4,30382)")
        .bind(f.community).bind(&subject).bind(&event).bind(crate::HOME_CHANNEL_ID)
        .execute(&f.pool).await.unwrap();
    let rows = |pool: PgPool| {
        let subject = subject.clone();
        let community = f.community;
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM user_mentions WHERE community_id=$1 AND pubkey_hex=$2",
            )
            .bind(community)
            .bind(subject)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };

    f.store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        rows(f.pool.clone()).await,
        1,
        "the community-keyed transaction deletes no user row"
    );
    let db = crate::Db::from_pool(f.pool.clone());
    let items = db
        .outbox_store()
        .claim_due(
            &crate::Scope::Home(buzz_core::CommunityId::from_uuid(f.community)),
            &[crate::user_mentions::OUTBOX_KIND],
            100,
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].payload["recipients"], json!([subject]));
    db.user_mention_indexer().apply(&items[0]).await.unwrap();
    assert_eq!(rows(f.pool.clone()).await, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn limits_dependencies_and_signer_fail_before_any_mutation() {
    let f = Fixture::new().await;
    f.profiles().await;
    let before = export(&f.pool).await;
    let mut opts = f.options(1);
    opts.max_items = 1;
    assert!(f
        .store
        .run_profile_batches(&opts, true, None, &mut Vec::new())
        .await
        .is_err());
    opts.max_items = 1000;
    for key in [None, Some(f.other.secret_key().to_secret_hex())] {
        assert!(f
            .store
            .run_profile_batches(&opts, true, key.as_deref(), &mut Vec::new())
            .await
            .is_err());
        assert_eq!(before, export(&f.pool).await);
    }
    opts.relay_pubkeys.clear();
    assert!(f
        .store
        .run_profile_batches(&opts, false, None, &mut Vec::new())
        .await
        .is_err());
    assert_eq!(before, export(&f.pool).await);
    opts = f.options(1);
    f.event(
        f.community,
        &f.agent,
        1,
        vec![],
        "content must be cleaned first",
    )
    .await;
    let before = export(&f.pool).await;
    let mut output = Vec::new();
    assert!(f
        .store
        .run_profile_batches(
            &opts,
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut output
        )
        .await
        .is_err());
    assert!(String::from_utf8(output)
        .unwrap()
        .contains(plan::CONTENT_BLOCKER));
    assert_eq!(before, export(&f.pool).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn owned_workflow_with_retained_history_blocks_profile_removal() {
    let f = Fixture::new().await;
    f.profiles().await;
    let workflow: Uuid = sqlx::query_scalar(
        "INSERT INTO workflows(community_id,name,owner_pubkey,definition,definition_hash)
         VALUES($1,'shared workflow',$2,'{}',$3) RETURNING id",
    )
    .bind(f.community)
    .bind(f.agent.public_key().to_bytes().as_slice())
    .bind(vec![0u8; 32])
    .fetch_one(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workflow_runs(community_id,workflow_id,status) VALUES($1,$2,'completed')",
    )
    .bind(f.community)
    .bind(workflow)
    .execute(&f.pool)
    .await
    .unwrap();
    let before = export(&f.pool).await;
    let mut output = Vec::new();
    assert!(f
        .store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut output
        )
        .await
        .is_err());
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("Transfer it to a continuing owner"));
    assert_eq!(before, export(&f.pool).await);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn content_then_profile_cleanup_retains_canvases_and_repositories() {
    use crate::user_deletion::{content_batches::ContentBatchOptions, ExecutionMode};

    let f = Fixture::new().await;
    f.profiles().await;
    let mut repository_ids = Vec::new();
    for community in [f.community, f.elsewhere] {
        for owner in [&f.human, &f.agent, &f.other] {
            let repo = format!("repo-{}", owner.public_key());
            for kind in [30617, 30618] {
                let event = f
                    .event(
                        community,
                        owner,
                        kind,
                        vec![vec!["d".into(), repo.clone()]],
                        "retained repository metadata",
                    )
                    .await;
                repository_ids.push(json!(format!("\\x{}", event.id)));
                sqlx::query("INSERT INTO event_mentions(community_id,pubkey_hex,event_id,event_created_at,event_kind) VALUES($1,$2,$3,now(),$4)")
                    .bind(community).bind(f.other.public_key().to_hex())
                    .bind(event.id.to_bytes().as_slice()).bind(i32::from(kind))
                    .execute(&f.pool).await.unwrap();
            }
            sqlx::query(
                "INSERT INTO git_repo_names(community_id,repo_id,owner_pubkey) VALUES($1,$2,$3)",
            )
            .bind(community)
            .bind(repo)
            .bind(owner.public_key().to_hex())
            .execute(&f.pool)
            .await
            .unwrap();
        }
    }
    let canvas = f
        .event(f.community, &f.human, 40100, vec![], "shared canvas")
        .await;
    for owner in [&f.human, &f.agent] {
        f.event(f.community, owner, 1, vec![], "remove content first")
            .await;
    }
    let before = export(&f.pool).await;
    let opts = f.options(2);
    let secret = f.relay.secret_key().to_secret_hex();
    let mut blocked = Vec::new();
    assert!(f
        .store
        .run_profile_batches(&opts, true, Some(&secret), &mut blocked)
        .await
        .is_err());
    assert!(String::from_utf8(blocked)
        .unwrap()
        .contains(plan::CONTENT_BLOCKER));
    assert_eq!(before, export(&f.pool).await);
    f.store
        .run_message_batches(
            &ContentBatchOptions {
                community: f.community,
                pubkey: f.human.public_key().to_hex(),
                relay_pubkey: Some(f.relay.public_key().to_hex()),
                batch_size: 2,
                max_items: 1000,
            },
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
    let after_content = export(&f.pool).await;
    let mut preview = Vec::new();
    let proposed = f
        .store
        .run_profile_batches(&opts, false, None, &mut preview)
        .await
        .unwrap();
    let start: Value =
        serde_json::from_slice(preview.split(|b| *b == b'\n').next().unwrap()).unwrap();
    assert_eq!(start["blockers"], json!([]));
    assert_eq!(after_content, export(&f.pool).await);
    let deleted = f
        .store
        .run_profile_batches(&opts, true, Some(&secret), &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(proposed.items, deleted.items);
    let after = export(&f.pool).await;
    assert_eq!(before["git_repo_names"], after["git_repo_names"]);
    let canvas_id = json!(format!("\\x{}", canvas.id));
    for (table, rows) in &before {
        for row in rows.as_array().unwrap() {
            if row["community_id"] == json!(f.elsewhere)
                || (table == "events"
                    && (row["id"] == canvas_id || repository_ids.contains(&row["id"])))
                || (table == "event_mentions" && repository_ids.contains(&row["event_id"]))
            {
                assert!(
                    after[table].as_array().unwrap().contains(row),
                    "retained row changed in {table}"
                );
            }
        }
    }
    let remaining: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT pubkey FROM users WHERE community_id=$1")
            .bind(f.community)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(remaining, vec![f.other.public_key().to_bytes().to_vec()]);
    assert_eq!(
        f.store
            .run_profile_batches(&opts, true, None, &mut Vec::new())
            .await
            .unwrap()
            .items,
        0
    );
    assert_eq!(after, export(&f.pool).await);
}

/// Profile reruns content's and account's own completion checks: channel
/// commands are removed while the channel and its other members stay; account
/// rows of the human and of an owned agent (personal state, feedback) block
/// until account runs; content rows attributed to the target (a relay-signed
/// message, a schedule status, a reaction) block until content runs; and
/// kinds no stage deletes neither block nor disappear.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_checks_exactly_what_content_and_account_delete() {
    use crate::user_deletion::{
        account_batches::AccountBatchOptions, content_batches::ContentBatchOptions, ExecutionMode,
    };
    use buzz_core::channel::{ChannelType, ChannelVisibility};

    let f = Fixture::new().await;
    f.profiles().await;
    let db = crate::Db::from_pool(f.pool.clone());
    let human = f.human.public_key().to_hex();
    let human_bytes = f.human.public_key().to_bytes();
    let other_bytes = f.other.public_key().to_bytes().to_vec();

    // The human creates a channel through the relay's kind:9007 path, adding
    // the other member.
    let channel_id = Uuid::new_v4();
    let channel = channel_id.to_string();
    let create = EventBuilder::new(Kind::Custom(9007), "")
        .tags([
            Tag::parse(["h", &channel]).unwrap(),
            Tag::parse(["name", "kept"]).unwrap(),
        ])
        .sign_with_keys(&f.human)
        .unwrap();
    let created = db
        .create_channel_with_event(
            crate::Scope::Channel(buzz_core::CommunityId::from_uuid(f.community), channel_id),
            crate::channel::NewChannel {
                name: "kept",
                channel_type: ChannelType::Stream,
                visibility: ChannelVisibility::Open,
                description: None,
                created_by: &human_bytes,
                ttl_seconds: None,
                labels: &[],
                unlisted: false,
                admin_adds: false,
                handle: Default::default(),
                mentionable: false,
                membership_authority: None,
                members: std::slice::from_ref(&other_bytes),
            },
            &create,
        )
        .await
        .unwrap();
    assert!(matches!(
        created,
        crate::channel::ChannelCreate::Created(..)
    ));
    let h = || vec![vec!["h".to_string(), channel.clone()]];
    let mut removed = vec![create.id];
    for kind in [9021, 9022, 9] {
        removed.push(f.event(f.community, &f.human, kind, h(), "target").await.id);
    }
    // Personal state only account cleanup deletes.
    removed.push(
        f.event(f.community, &f.human, 10030, vec![], "emoji list")
            .await
            .id,
    );
    let mut kept = vec![
        f.event(f.community, &f.other, 9, h(), "other's message")
            .await
            .id,
    ];
    // A kind no stage deletes (`event_kinds::NOT_DELETED`) never blocks.
    kept.push(
        f.event(f.community, &f.human, 1617, vec![], "patch")
            .await
            .id,
    );

    let opts = f.options(10);
    let secret = f.relay.secret_key().to_secret_hex();
    let prerequisites = || async {
        f.store
            .preview_profile_plan(&opts, &mut Vec::new())
            .await
            .unwrap()
            .prerequisites
    };
    let content_blocker = vec![plan::CONTENT_BLOCKER.to_string()];
    let account_blocker = vec![plan::ACCOUNT_BLOCKER.to_string()];
    assert!(prerequisites().await.contains(&content_blocker[0]));

    let content = || async {
        f.store
            .run_message_batches(
                &ContentBatchOptions {
                    community: f.community,
                    pubkey: human.clone(),
                    relay_pubkey: Some(f.relay.public_key().to_hex()),
                    batch_size: 10,
                    max_items: 1000,
                },
                ExecutionMode::Delete,
                None,
                &mut Vec::new(),
            )
            .await
            .unwrap();
    };
    // Membership cleanup publishes relay-signed snapshots.
    let account_store = crate::Db::from_pool(f.pool.clone())
        .user_deletion_store()
        .with_account_snapshot_signer(f.relay.clone());
    let account = || async {
        account_store
            .run_account_batches(
                &AccountBatchOptions {
                    community: f.community,
                    pubkey: human.clone(),
                    batch_size: 10,
                    max_items: 1000,
                },
                ExecutionMode::Delete,
                &mut Vec::new(),
                None,
            )
            .await
            .unwrap();
    };
    content().await;
    // Content is done, but account's personal state and membership remain.
    assert!(prerequisites().await.contains(&account_blocker[0]));
    assert!(f
        .store
        .run_profile_batches(&opts, true, Some(&secret), &mut Vec::new())
        .await
        .is_err());
    account().await;
    assert!(prerequisites().await.is_empty());

    // Account cleanup also deletes each owned agent's personal state.
    removed.push(
        f.event(f.community, &f.agent, 10030, vec![], "agent emoji list")
            .await
            .id,
    );
    assert_eq!(prerequisites().await, account_blocker);
    account().await;
    assert!(prerequisites().await.is_empty());

    // A message the relay publishes for the target after content ran (a
    // scheduled send, say) is signed by the relay, not the target. Content's
    // own selector still attributes it to the target, so profile waits for it.
    let mut relayed = h();
    relayed.push(vec!["actor".into(), human.clone()]);
    removed.push(
        f.event(f.community, &f.relay, 9, relayed, "relayed")
            .await
            .id,
    );
    assert_eq!(prerequisites().await, content_blocker);
    content().await;
    assert!(prerequisites().await.is_empty());

    // A finished schedule whose instruction is gone: its row is the only
    // pointer to the relay-signed status, which content deletes.
    let status = f
        .event(
            f.community,
            &f.relay,
            30361,
            vec![vec!["d".into(), "s".repeat(32)]],
            "",
        )
        .await;
    let at = status.created_at.as_secs() as i64;
    sqlx::query(
        "INSERT INTO scheduled_sends(community_id,author,schedule_id,generation,state,not_before,
            instruction_id,instruction_created_at,instruction_stored,ended_at,status_id,status_created_at)
         VALUES($1,$2,$3,1,'sent',$4,$5,$4,false,$4,$6,$4)",
    )
    .bind(f.community)
    .bind(human_bytes.as_slice())
    .bind("s".repeat(32))
    .bind(at)
    .bind([7u8; 32].as_slice())
    .bind(status.id.to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    removed.push(status.id);
    assert_eq!(prerequisites().await, content_blocker);
    content().await;
    assert!(prerequisites().await.is_empty());

    // Content's reaction rows: a reaction to a surviving message.
    sqlx::query(
        "INSERT INTO reactions(community_id,event_created_at,event_id,pubkey,emoji)
         SELECT community_id,created_at,id,$3,'+' FROM events WHERE community_id=$1 AND id=$2",
    )
    .bind(f.community)
    .bind(kept[0].to_bytes().as_slice())
    .bind(human_bytes.as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(prerequisites().await, content_blocker);
    content().await;
    assert!(prerequisites().await.is_empty());

    // Account's product feedback rows.
    sqlx::query(
        "INSERT INTO product_feedback(community_id,event_id,submitter_pubkey,body,event_created_at)
         VALUES($1,$2,$3,'feedback',now())",
    )
    .bind(f.community)
    .bind([9u8; 32].as_slice())
    .bind(human_bytes.as_slice())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(prerequisites().await, account_blocker);
    account().await;
    assert!(prerequisites().await.is_empty());

    f.store
        .run_profile_batches(&opts, true, Some(&secret), &mut Vec::new())
        .await
        .unwrap();

    let present = |ids: Vec<nostr::EventId>| {
        let pool = f.pool.clone();
        async move {
            let ids: Vec<Vec<u8>> = ids.iter().map(|id| id.to_bytes().to_vec()).collect();
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM events WHERE community_id=$1 AND id=ANY($2)",
            )
            .bind(f.community)
            .bind(&ids)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(present(removed).await, 0);
    let kept_count = kept.len() as i64;
    assert_eq!(present(kept).await, kept_count);
    // The channel the human created stays, with the other member in it.
    let record = db
        .get_channel(crate::Scope::Channel(
            buzz_core::CommunityId::from_uuid(f.community),
            channel_id,
        ))
        .await
        .unwrap();
    assert_eq!(record.id, channel_id);
    let members: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT pubkey FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND removed_at IS NULL",
    )
    .bind(f.community)
    .bind(channel_id)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(members, vec![other_bytes]);
    let users: i64 =
        sqlx::query_scalar("SELECT count(*) FROM users WHERE community_id=$1 AND pubkey=ANY($2)")
            .bind(f.community)
            .bind(vec![
                human_bytes.to_vec(),
                f.agent.public_key().to_bytes().to_vec(),
            ])
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(users, 0);
}

struct FailAfterCommit;
impl Write for FailAfterCommit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(bytes).contains("batch_committed") {
            Err(std::io::Error::other("injected output loss"))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
#[tokio::test]
#[ignore = "requires Postgres"]
async fn commit_before_output_loss_resumes_from_same_target_scope() {
    let f = Fixture::new().await;
    f.profiles().await;
    let opts = f.options(2);
    assert!(f
        .store
        .run_profile_batches(
            &opts,
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut FailAfterCommit
        )
        .await
        .is_err());
    let mut output = Vec::new();
    f.store
        .run_profile_batches(
            &opts,
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut output,
        )
        .await
        .unwrap();
    assert!(String::from_utf8(output)
        .unwrap()
        .contains("delete_complete"));
    assert_eq!(
        f.store
            .run_profile_batches(&opts, true, None, &mut Vec::new())
            .await
            .unwrap()
            .items,
        0
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn changed_source_rolls_back_batch_and_changed_owner_is_refused() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "initial").await;
    let mut conn = f.pool.acquire().await.unwrap();
    let plan = plan::build(&mut conn, &f.options(100)).await.unwrap();
    sqlx::query("UPDATE events SET content='changed' WHERE community_id=$1")
        .bind(f.community)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut raw = f.pool.begin().await.unwrap();
    lock(&mut raw, &plan.scope).await.unwrap();
    let mut tx = crate::CommunityTx::admit(
        raw,
        &crate::deletion::DeletionStore::new(f.pool.clone()),
        crate::WriteScope::Community(buzz_core::CommunityId::from_uuid(f.community)),
    )
    .await
    .unwrap();
    assert!(
        rows::apply(&mut tx, &plan.scope, &plan.ops[0], &Default::default())
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    let before = export(&f.pool).await;
    sqlx::query("UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=$3")
        .bind(f.community)
        .bind(f.other.public_key().to_bytes().as_slice())
        .bind(f.agent.public_key().to_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        ownership::recheck(&mut tx, &plan.scope, &plan.scope.targets)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    assert_eq!(before["events"], export(&f.pool).await["events"]);
    // A new invocation excludes the transferred agent instead of trusting the old plan.
    let result = f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(result.target_pubkeys, vec![f.human.public_key().to_hex()]);
    let owner: Vec<u8> = sqlx::query_scalar(
        "SELECT agent_owner_pubkey FROM users WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(f.community)
    .bind(f.agent.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(owner, f.other.public_key().to_bytes());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mismatched_verified_subject_and_survivor_archive_actor_are_not_erased() {
    let f = Fixture::new().await;
    f.event(
        f.community,
        &f.relay,
        30382,
        vec![
            vec!["p".into(), f.human.public_key().to_hex()],
            vec!["d".into(), f.other.public_key().to_hex()],
        ],
        "",
    )
    .await;
    let before = export(&f.pool).await;
    assert!(f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut Vec::new())
        .await
        .is_err());
    assert_eq!(before, export(&f.pool).await);
}

// Hooks run at the public handler's output boundary, exercising the real batch path.
struct RecordHook<F>(F);
impl<F: FnMut(Value) -> std::io::Result<()>> Write for RecordHook<F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Ok(record) = serde_json::from_slice(bytes) {
            (self.0)(record)?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn community_ownership_and_retry_after_identity_removal() {
    // Ownership elsewhere is neither conflicting local ownership nor missing local evidence.
    for missing in [false, true] {
        let f = Fixture::new().await;
        f.event(f.community, &f.human, 0, vec![], "human").await;
        f.event(f.community, &f.agent, 10100, vec![], "retain agent")
            .await;
        if missing {
            sqlx::query("DELETE FROM users WHERE community_id=$1 AND pubkey=$2")
                .bind(f.community)
                .bind(f.agent.public_key().to_bytes().as_slice())
                .execute(&f.pool)
                .await
                .unwrap();
        } else {
            sqlx::query(
                "UPDATE users SET agent_owner_pubkey=$3 WHERE community_id=$1 AND pubkey=$2",
            )
            .bind(f.community)
            .bind(f.agent.public_key().to_bytes().as_slice())
            .bind(f.other.public_key().to_bytes().as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
        }
        let before = export(&f.pool).await;
        let preview = f
            .store
            .run_profile_batches(&f.options(1), false, None, &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(preview.target_pubkeys, vec![f.human.public_key().to_hex()]);
        assert_eq!(before, export(&f.pool).await);
        f.store
            .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
            .await
            .unwrap();
        let after = export(&f.pool).await;
        for (table, rows) in &before {
            for row in rows.as_array().unwrap() {
                if row["community_id"] == json!(f.elsewhere)
                    || row["pubkey"] == format!("\\x{}", f.agent.public_key())
                {
                    assert!(
                        after[table].as_array().unwrap().contains(row),
                        "survivor changed in {table}"
                    );
                }
            }
        }
    }
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    f.event(f.community, &f.agent, 10100, vec![], "agent").await;
    let mut removing_agent = false;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" {
            removing_agent = record["items"][0]["table"] == "users"
                && record["items"][0]["key"]["pubkey"] == format!("\\x{}", f.agent.public_key());
        }
        if record["record"] == "batch_committed" && removing_agent {
            return Err(std::io::Error::other(
                "lost output after agent identity commit",
            ));
        }
        Ok(())
    });
    assert!(f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut output)
        .await
        .is_err());
    let remaining: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT pubkey FROM users WHERE community_id=$1")
            .bind(f.community)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert!(!remaining.contains(&f.agent.public_key().to_bytes().to_vec()));
    assert!(remaining.contains(&f.human.public_key().to_bytes().to_vec()));
    let agent_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND pubkey=$2")
            .bind(f.community)
            .bind(f.agent.public_key().to_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        agent_events, 0,
        "identity removal stranded undiscoverable profile data"
    );

    let retry = f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(retry.target_pubkeys, vec![f.human.public_key().to_hex()]);
    assert_eq!(retry.items, 1);
    assert_eq!(
        f.store
            .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
            .await
            .unwrap()
            .items,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn ownership_changes_before_write_are_refused_and_retry_rediscovers() {
    for change in ["transfer", "missing", "new"] {
        let f = Fixture::new().await;
        f.event(f.community, &f.human, 0, vec![], "human").await;
        f.event(f.community, &f.agent, 10100, vec![], "agent").await;
        let mut changed = false;
        let mut output = RecordHook(|record: Value| {
            if record["record"] == "proposed_batch" && !changed {
                changed = true;
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                    let sql = match change {
                        "transfer" => "UPDATE users SET agent_owner_pubkey=$3 WHERE community_id=$1 AND pubkey=$2",
                        "missing" => "UPDATE users SET agent_owner_pubkey=NULL WHERE community_id=$1 AND pubkey=$2 AND $3::bytea IS NOT NULL",
                        _ => "UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=$3",
                    };
                    let key = if change == "new" { &f.human } else { &f.agent };
                    sqlx::query(sql).bind(f.community).bind(key.public_key().to_bytes().as_slice())
                        .bind(f.other.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
                })
                });
            }
            Ok(())
        });
        let before = export(&f.pool).await;
        let error = f
            .store
            .run_profile_batches(&f.options(1), true, None, &mut output)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ownership changed"), "{error}");
        assert!(changed);
        assert_eq!(before["events"], export(&f.pool).await["events"]);
        let retry = f
            .store
            .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(
            retry.target_pubkeys.len(),
            if change == "new" { 3 } else { 1 }
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn final_check_keeps_removed_agent_scope_and_locks_ownership() {
    let f = Fixture::new().await;
    f.event(f.community, &f.agent, 10100, vec![], "initial")
        .await;
    let mut conn = f.pool.acquire().await.unwrap();
    let plan = plan::build(&mut conn, &f.options(1)).await.unwrap();
    let mut checked = f.pool.begin().await.unwrap();
    ownership::recheck(&mut checked, &plan.scope, &plan.scope.targets)
        .await
        .unwrap();
    let mut transfer = f.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL lock_timeout='100ms'")
        .execute(&mut *transfer)
        .await
        .unwrap();
    let error =
        sqlx::query("UPDATE users SET agent_owner_pubkey=$3 WHERE community_id=$1 AND pubkey=$2")
            .bind(f.community)
            .bind(f.agent.public_key().to_bytes().as_slice())
            .bind(f.other.public_key().to_bytes().as_slice())
            .execute(&mut *transfer)
            .await
            .unwrap_err();
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("55P03")
    );
    transfer.rollback().await.unwrap();
    checked.rollback().await.unwrap();
    drop(conn);

    let mut removing_human = false;
    let mut inserted = false;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" {
            removing_human = record["items"][0]["table"] == "users"
                && record["items"][0]["key"]["pubkey"] == format!("\\x{}", f.human.public_key());
        }
        if record["record"] == "batch_committed" && removing_human {
            // Simulate an out-of-contract writer: final verification must still see
            // the erased agent's residual data after ownership discovery shrinks.
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(f.event(
                    f.community,
                    &f.agent,
                    10100,
                    vec![],
                    "late residual profile",
                ))
            });
            inserted = true;
        }
        Ok(())
    });
    let error = f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut output)
        .await
        .unwrap_err();
    assert!(inserted);
    assert!(
        error
            .to_string()
            .contains("profile rows or dependencies remain"),
        "{error}"
    );
}

async fn historical_replacement_blocks_cleanup_after_unarchive(kind: u16) {
    for agent in [false, true] {
        let f = Fixture::new().await;
        let replacement = if agent { &f.agent } else { &f.human };
        let subject = f.other.public_key().to_hex();
        let replacement = replacement.public_key().to_hex();
        let signer = if kind == 9035 { &f.other } else { &f.relay };
        let mut tags = vec![
            vec!["-".into()],
            vec!["p".into(), subject.clone()],
            vec!["replaced-by".into(), replacement.clone()],
        ];
        if kind == 8002 {
            tags.push(vec!["consent".into(), "relay".into()]);
        }
        let event = f.event(f.community, signer, kind, tags, "").await;
        event.verify().unwrap();
        let community = buzz_core::CommunityId::from_uuid(f.community);
        assert!(crate::archived_identities::archive(
            &f.pool,
            community,
            &subject,
            "self",
            &subject,
            None,
            Some(&replacement),
            &event.id.to_hex(),
        )
        .await
        .unwrap());
        assert!(
            crate::archived_identities::unarchive(&f.pool, community, &subject)
                .await
                .unwrap()
        );
        assert!(
            !crate::archived_identities::is_archived(&f.pool, community, &subject)
                .await
                .unwrap()
        );
        let before = export(&f.pool).await;
        for delete in [false, true] {
            let mut output = Vec::new();
            let result = f
                .store
                .run_profile_batches(&f.options(1), delete, None, &mut output)
                .await;
            assert!(result.is_err(), "kind {kind}, agent {agent}, delete {delete}: unresolved historical replacement was accepted");
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("shared-history disposition required"),
                "{error}"
            );
            assert!(!String::from_utf8(output)
                .unwrap()
                .contains("delete_complete"));
            assert_eq!(
                before,
                export(&f.pool).await,
                "blocked cleanup mutated database"
            );
        }
        // The same historical reference in another community does not block cleanup here.
        sqlx::query("UPDATE events SET community_id=$2 WHERE community_id=$1 AND id=$3")
            .bind(f.community)
            .bind(f.elsewhere)
            .bind(event.id.to_bytes().as_slice())
            .execute(&f.pool)
            .await
            .unwrap();
        let foreign = export(&f.pool).await;
        f.store
            .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(foreign["events"], export(&f.pool).await["events"]);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn historical_archive_request_replacement_blocks_after_unarchive() {
    historical_replacement_blocks_cleanup_after_unarchive(9035).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn historical_archive_delta_replacement_blocks_after_unarchive() {
    historical_replacement_blocks_cleanup_after_unarchive(8002).await;
}

/// A profile row that stores the home id is channel-less, so profile
/// cleanup runs instead of asking for content cleanup first.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn home_id_profiles_are_channel_less() {
    let f = Fixture::new().await;
    f.profiles().await;
    sqlx::query("UPDATE events SET channel_id = $2 WHERE community_id = $1 AND channel_id IS NULL")
        .bind(f.community)
        .bind(crate::HOME_CHANNEL_ID)
        .execute(&f.pool)
        .await
        .unwrap();
    let summary = f
        .store
        .run_profile_batches(&f.options(2), false, None, &mut Vec::new())
        .await
        .expect("home-id profiles are channel-less");
    assert!(summary.items > 2);
}

/// The account phase clears a survivor's replacement without republishing the
/// snapshot, which can still name the target as that replacement (`p[2]`)
/// while the target itself is not archived. Cleanup must rebuild it rather
/// than report completion. RED-on-revert: drop the `p[2]` selector, and the
/// old snapshot survives.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn snapshot_naming_a_target_only_as_replacement_is_rebuilt() {
    use crate::user_deletion::{account_batches::AccountBatchOptions, ExecutionMode};
    let f = Fixture::new().await;
    f.profiles().await;
    let target = f.human.public_key().to_hex();
    let survivor = f.other.public_key().to_hex();
    sqlx::query("DELETE FROM archived_identities WHERE community_id=$1 AND pubkey=$2")
        .bind(f.community)
        .bind(&target)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE archived_identities SET replaced_by=$3 WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(f.community)
    .bind(&survivor)
    .bind(&target)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM events WHERE community_id=$1 AND kind=13535")
        .bind(f.community)
        .execute(&f.pool)
        .await
        .unwrap();
    f.event(
        f.community,
        &f.relay,
        13535,
        vec![
            vec!["-".into()],
            vec!["p".into(), survivor.clone(), target.clone()],
        ],
        "",
    )
    .await;
    // The documented order: the account phase runs first and clears the
    // survivor's replacement.
    f.store
        .run_account_batches(
            &AccountBatchOptions {
                community: f.community,
                pubkey: target.clone(),
                batch_size: 2,
                max_items: 1000,
            },
            ExecutionMode::Delete,
            &mut Vec::new(),
            None,
        )
        .await
        .unwrap();
    let cleared: Option<String> = sqlx::query_scalar(
        "SELECT replaced_by FROM archived_identities WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(f.community)
    .bind(&survivor)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(cleared, None);
    let summary = f
        .store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(summary.record, "delete_complete");
    let tags: Value =
        sqlx::query_scalar("SELECT tags FROM events WHERE community_id=$1 AND kind=13535")
            .bind(f.community)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(tags, json!([["-"], ["p", survivor]]));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rebuilt_snapshot_keeps_a_survivor_replacement_and_never_names_a_target() {
    let f = Fixture::new().await;
    f.profiles().await;
    let replacement = Keys::generate().public_key().to_hex();
    sqlx::query(
        "UPDATE archived_identities SET replaced_by=$3 WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(f.community)
    .bind(f.other.public_key().to_hex())
    .bind(&replacement)
    .execute(&f.pool)
    .await
    .unwrap();
    f.store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();
    let tags: Value =
        sqlx::query_scalar("SELECT tags FROM events WHERE community_id=$1 AND kind=13535")
            .bind(f.community)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        tags,
        json!([["-"], ["p", f.other.public_key().to_hex(), replacement]])
    );

    let f = Fixture::new().await;
    f.profiles().await;
    sqlx::query(
        "UPDATE archived_identities SET replaced_by=$3 WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(f.community)
    .bind(f.other.public_key().to_hex())
    .bind(f.human.public_key().to_hex())
    .execute(&f.pool)
    .await
    .unwrap();
    let before = export(&f.pool).await;
    let error = f
        .store
        .run_profile_batches(&f.options(2), false, None, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("names a target"),
        "unexpected error: {error}"
    );
    assert_eq!(before, export(&f.pool).await);
}

/// An agent definition is only its signer's claim. The departing account's
/// own definition goes even when this community has no row for the agent;
/// one this community cannot confirm is the account's to delete stays, is
/// reported as skipped, and does not stop the cleanup. RED-on-revert: restore
/// either hard stop and the deletion fails.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn unconfirmed_agent_definitions_are_skipped_not_blocking() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let definition = |agent: &Keys| vec![vec!["d".into(), agent.public_key().to_hex()]];
    // An agent never seen in this community.
    let absent = Keys::generate();
    let own = f
        .event(
            f.community,
            &f.human,
            30177,
            definition(&absent),
            "absent agent",
        )
        .await;
    // An agent this community records under another owner.
    let foreign = Keys::generate();
    sqlx::query("INSERT INTO users(community_id,pubkey,display_name,agent_owner_pubkey) VALUES($1,$2,'foreign agent',$3)")
        .bind(f.community).bind(foreign.public_key().to_bytes().as_slice())
        .bind(f.other.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
    let claimed = f
        .event(
            f.community,
            &f.human,
            30177,
            definition(&foreign),
            "foreign agent",
        )
        .await;
    // Another key's definition of the departing account's agent.
    let others = f
        .event(
            f.community,
            &f.other,
            30179,
            definition(&f.agent),
            "other's definition",
        )
        .await;
    let preview = f
        .store
        .preview_profile_plan(&f.options(1), &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(preview.record, "preview_complete");
    assert_eq!(
        preview.skipped.definitions.len(),
        2,
        "{:?}",
        preview.skipped
    );
    for kept in [&claimed, &others] {
        assert!(
            preview
                .skipped
                .definitions
                .iter()
                .any(|s| s.event == kept.id.to_hex()),
            "{:?}",
            preview.skipped
        );
    }
    let deleted = f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(deleted.record, "delete_complete");
    let remaining: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT id FROM events WHERE community_id=$1 AND kind IN (30177,30179)")
            .bind(f.community)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert!(!remaining.contains(&own.id.to_bytes().to_vec()));
    assert!(remaining.contains(&claimed.id.to_bytes().to_vec()));
    assert!(remaining.contains(&others.id.to_bytes().to_vec()));
    let foreign_kept: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2)",
    )
    .bind(f.community)
    .bind(foreign.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(foreign_kept);
}

/// A definition planned for deletion because its agent had no user row here
/// is not deleted once another owner's row for that agent appears before the
/// write. The batch rolls back, and the retry skips the definition.
/// RED-on-revert: drop the per-batch recheck and the definition is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn agent_row_appearing_after_planning_keeps_the_definition() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let late = Keys::generate();
    let definition = f
        .event(
            f.community,
            &f.human,
            30177,
            vec![vec!["d".into(), late.public_key().to_hex()]],
            "late agent",
        )
        .await;
    let mut inserted = false;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" && !inserted {
            inserted = true;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    sqlx::query("INSERT INTO users(community_id,pubkey,display_name,agent_owner_pubkey) VALUES($1,$2,'late agent',$3)")
                        .bind(f.community).bind(late.public_key().to_bytes().as_slice())
                        .bind(f.other.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
                })
            });
        }
        Ok(())
    });
    let error = f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut output)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("now has a user row"), "{error}");
    assert!(inserted);
    let retry = f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(retry.record, "delete_complete");
    assert_eq!(retry.skipped.definitions.len(), 1, "{:?}", retry.skipped);
    assert_eq!(retry.skipped.definitions[0].event, definition.id.to_hex());
    let kept: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)")
            .bind(f.community)
            .bind(definition.id.to_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(kept);
}

/// A definition selected only because its agent has no user row goes in one
/// batch with its dependents, so an agent row appearing between batches can
/// never leave a kept definition without its mention row. RED-on-revert:
/// with the dependents in an earlier batch, the mention is deleted and the
/// definition kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn absent_agent_definition_commits_with_its_dependents() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let late = Keys::generate();
    let survivor = f.other.public_key().to_hex();
    let definition = f
        .event(
            f.community,
            &f.human,
            30177,
            vec![
                vec!["d".into(), late.public_key().to_hex()],
                vec!["p".into(), survivor.clone()],
            ],
            "absent agent",
        )
        .await;
    sqlx::query("INSERT INTO event_mentions(community_id,pubkey_hex,event_id,event_created_at,event_kind) VALUES($1,$2,$3,now(),30177)")
        .bind(f.community).bind(&survivor).bind(definition.id.to_bytes().as_slice()).execute(&f.pool).await.unwrap();
    // Order the human's profile first, so without the grouping the mention
    // and the definition land in different batches.
    sqlx::query("UPDATE events SET created_at=created_at-interval '1 hour' WHERE community_id=$1 AND kind=0")
        .bind(f.community)
        .execute(&f.pool)
        .await
        .unwrap();
    let narrow = f
        .store
        .preview_profile_plan(&f.options(1), &mut Vec::new())
        .await
        .unwrap();
    assert!(
        narrow
            .prerequisites
            .iter()
            .any(|p| p.contains("batch-size of at least 2")),
        "{:?}",
        narrow.prerequisites
    );
    let before = export(&f.pool).await;
    assert!(f
        .store
        .run_profile_batches(&f.options(1), true, None, &mut Vec::new())
        .await
        .is_err());
    assert_eq!(before, export(&f.pool).await, "narrow batch changed data");
    // The agent gains another owner's row right after the batch that
    // removes the mention commits.
    let mut mentions_batch = false;
    let mut inserted = false;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" {
            mentions_batch = record["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["table"] == "event_mentions");
        }
        if record["record"] == "batch_committed" && mentions_batch && !inserted {
            inserted = true;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    sqlx::query("INSERT INTO users(community_id,pubkey,display_name,agent_owner_pubkey) VALUES($1,$2,'late agent',$3)")
                        .bind(f.community).bind(late.public_key().to_bytes().as_slice())
                        .bind(f.other.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
                })
            });
        }
        Ok(())
    });
    let first = f
        .store
        .run_profile_batches(&f.options(2), true, None, &mut output)
        .await;
    assert!(inserted);
    if first.is_err() {
        f.store
            .run_profile_batches(&f.options(2), true, None, &mut Vec::new())
            .await
            .unwrap();
    }
    let exists = |sql: &'static str| {
        let pool = f.pool.clone();
        let community = f.community;
        let id = definition.id.to_bytes().to_vec();
        async move {
            sqlx::query_scalar::<_, bool>(sql)
                .bind(community)
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let kept = exists("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)").await;
    let mentioned =
        exists("SELECT EXISTS(SELECT 1 FROM event_mentions WHERE community_id=$1 AND event_id=$2)")
            .await;
    assert_eq!(
        kept, mentioned,
        "definition kept={kept} but mention kept={mentioned}"
    );
}

/// Independent definitions selected because their agents have no user row
/// commit in separate batches, so more of them than one batch holds still
/// complete. RED-on-revert: with all of them in one group, 101 never fits.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn many_absent_agent_definitions_fit_separate_batches() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    for _ in 0..101 {
        let agent = Keys::generate();
        f.event(
            f.community,
            &f.human,
            30177,
            vec![vec!["d".into(), agent.public_key().to_hex()]],
            "absent agent",
        )
        .await;
    }
    let summary = f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(summary.record, "delete_complete");
    assert!(summary.batches >= 2);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=30177")
            .bind(f.community)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

/// An agent gaining an owner while a later batch is pending rolls back only
/// that batch: its definition and mention row both survive and are reported,
/// and the definitions in other batches still go with their mentions.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn late_owner_in_a_later_batch_keeps_that_group_whole() {
    let f = Fixture::new().await;
    let survivor = f.other.public_key().to_hex();
    let mut definitions = Vec::new();
    for _ in 0..3 {
        let agent = Keys::generate();
        let event = f
            .event(
                f.community,
                &f.human,
                30177,
                vec![
                    vec!["d".into(), agent.public_key().to_hex()],
                    vec!["p".into(), survivor.clone()],
                ],
                "absent agent",
            )
            .await;
        sqlx::query("INSERT INTO event_mentions(community_id,pubkey_hex,event_id,event_created_at,event_kind) VALUES($1,$2,$3,now(),30177)")
            .bind(f.community).bind(&survivor).bind(event.id.to_bytes().as_slice()).execute(&f.pool).await.unwrap();
        definitions.push((event, agent));
    }
    let mut proposed = 0;
    let mut claimed: Option<String> = None;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" {
            proposed += 1;
            if proposed == 2 {
                let item = record["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|i| i["table"] == "events")
                    .unwrap();
                let (event, agent) = definitions
                    .iter()
                    .find(|(e, _)| item["key"]["id"] == format!("\\x{}", e.id.to_hex()))
                    .unwrap();
                claimed = Some(event.id.to_hex());
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        sqlx::query("INSERT INTO users(community_id,pubkey,display_name,agent_owner_pubkey) VALUES($1,$2,'late agent',$3)")
                            .bind(f.community).bind(agent.public_key().to_bytes().as_slice())
                            .bind(f.other.public_key().to_bytes().as_slice()).execute(&f.pool).await.unwrap();
                    })
                });
            }
        }
        Ok(())
    });
    let error = f
        .store
        .run_profile_batches(&f.options(2), true, None, &mut output)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("now has a user row"), "{error}");
    let claimed = claimed.unwrap();
    let retry = f
        .store
        .run_profile_batches(&f.options(2), true, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(retry.record, "delete_complete");
    assert_eq!(retry.skipped.definitions.len(), 1, "{:?}", retry.skipped);
    assert_eq!(retry.skipped.definitions[0].event, claimed);
    for (event, _) in &definitions {
        let id = event.id.to_bytes().to_vec();
        let kept: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)",
        )
        .bind(f.community)
        .bind(&id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        let mentioned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM event_mentions WHERE community_id=$1 AND event_id=$2)",
        )
        .bind(f.community)
        .bind(&id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        let expected = event.id.to_hex() == claimed;
        assert_eq!((kept, mentioned), (expected, expected), "{}", event.id);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Postgres"]
async fn late_malformed_agent_signed_definition_keeps_the_agent() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human profile")
        .await;
    let mut inserted = false;
    let mut output = RecordHook(|record: Value| {
        if record["record"] == "proposed_batch" && !inserted {
            inserted = true;
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    f.event(
                        f.community,
                        &f.agent,
                        30177,
                        vec![
                            vec!["d".into(), Keys::generate().public_key().to_hex()],
                            vec!["d".into(), Keys::generate().public_key().to_hex()],
                        ],
                        "late malformed",
                    )
                    .await;
                })
            });
        }
        Ok(())
    });
    let error = f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut output)
        .await
        .unwrap_err();
    assert!(inserted);
    assert!(
        error.to_string().contains("exactly one d subject"),
        "{error}"
    );
    let agent_row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2)",
    )
    .bind(f.community)
    .bind(f.agent.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(agent_row, "the agent's removal must roll back");
    let retry = f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(
        retry.to_string().contains("exactly one d subject"),
        "{retry}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn absent_agent_group_over_the_maximum_needs_operator_review() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let definition = f
        .event(
            f.community,
            &f.human,
            30177,
            vec![vec!["d".into(), Keys::generate().public_key().to_hex()]],
            "absent agent",
        )
        .await;
    for _ in 0..100 {
        sqlx::query("INSERT INTO event_mentions(community_id,pubkey_hex,event_id,event_created_at,event_kind) VALUES($1,$2,$3,now(),30177)")
            .bind(f.community).bind(Keys::generate().public_key().to_hex()).bind(definition.id.to_bytes().as_slice()).execute(&f.pool).await.unwrap();
    }
    let before = export(&f.pool).await;
    let preview = f
        .store
        .preview_profile_plan(&f.options(100), &mut Vec::new())
        .await
        .unwrap();
    assert!(
        preview
            .prerequisites
            .iter()
            .any(|p| p.contains("needs 101 row mutations")
                && p.contains("operator review required")
                && !p.contains("rerun with")),
        "{:?}",
        preview.prerequisites
    );
    assert!(f
        .store
        .run_profile_batches(&f.options(100), true, None, &mut Vec::new())
        .await
        .is_err());
    assert_eq!(export(&f.pool).await, before);
}

/// Profile cleanup takes the community deletion lock in shared mode, like a
/// serving writer, so it finishes while a write holds the lock open.
/// RED-on-revert: take the lock exclusive, and the cleanup waits for the
/// writer's transaction and misses the deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn cleanup_finishes_while_a_writer_holds_the_community_lock() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let mut writer = f.pool.begin().await.unwrap();
    crate::deletion::guard_community_write(
        &mut writer,
        buzz_core::CommunityId::from_uuid(f.community),
    )
    .await
    .unwrap();
    let options = f.options(100);
    let mut output = Vec::new();
    let run = f
        .store
        .run_profile_batches(&options, true, None, &mut output);
    tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("cleanup must not wait for the writer")
        .unwrap();
    writer.rollback().await.unwrap();
    let left: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2)",
    )
    .bind(f.community)
    .bind(f.human.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!left, "the human's identity row is removed");
}

/// Deleting definitions of agents with no user row never waits for the
/// community's writers, even one that is creating such an agent's row. That
/// row survives, and the account's own definition goes, as if the agent had
/// joined just after cleanup. RED-on-revert: take the community lock
/// exclusively for such a batch, and cleanup waits for the writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn absent_agent_cleanup_does_not_wait_for_writers() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let late = Keys::generate();
    let definition = f
        .event(
            f.community,
            &f.human,
            30177,
            vec![vec!["d".into(), late.public_key().to_hex()]],
            "late agent",
        )
        .await;
    let mut writer = crate::begin_community_write_transaction(
        &f.pool,
        buzz_core::CommunityId::from_uuid(f.community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO users(community_id,pubkey,display_name,agent_owner_pubkey) VALUES($1,$2,'late agent',$3)")
        .bind(f.community).bind(late.public_key().to_bytes().as_slice())
        .bind(f.other.public_key().to_bytes().as_slice()).execute(writer.conn()).await.unwrap();
    let options = f.options(100);
    let mut output = Vec::new();
    let run = f
        .store
        .run_profile_batches(&options, true, None, &mut output);
    tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("cleanup must not wait for the writer")
        .unwrap();
    writer.commit().await.unwrap();
    let (kept, joined): (bool, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2),
                EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$3)",
    )
    .bind(f.community)
    .bind(definition.id.to_bytes().as_slice())
    .bind(late.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(!kept, "the account's own definition is deleted");
    assert!(joined, "the agent's row is untouched");
}

/// Profile cleanup keeps a target user while another writer is adding a
/// workflow the user owns: the writer has locked the user row and its insert
/// is still uncommitted when cleanup reaches the user. RED-on-revert: drop
/// the FOR UPDATE before the dependency check, and cleanup deletes the user,
/// orphaning the workflow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn workflow_being_created_keeps_its_owner() {
    let f = Fixture::new().await;
    f.event(f.community, &f.human, 0, vec![], "human").await;
    let community = buzz_core::CommunityId::from_uuid(f.community);
    let owner = f.human.public_key().to_bytes();
    let mut writer = crate::begin_community_write_transaction(
        &f.pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    crate::store::reference_check::require_user(
        writer.conn(),
        community,
        owner.as_slice(),
        "owner",
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workflows(community_id,name,owner_pubkey,definition,definition_hash)
         VALUES($1,'late workflow',$2,'{}',$3)",
    )
    .bind(f.community)
    .bind(owner.as_slice())
    .bind(vec![0u8; 32])
    .execute(writer.conn())
    .await
    .unwrap();
    let options = f.options(100);
    let mut output = Vec::new();
    let run = f
        .store
        .run_profile_batches(&options, true, None, &mut output);
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        writer.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(run, commit);
    let error = result.unwrap_err();
    assert!(error.to_string().contains("late workflow"), "{error}");
    let kept: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE community_id=$1 AND pubkey=$2)",
    )
    .bind(f.community)
    .bind(owner.as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(kept, "the workflow's owner is kept");
}

/// Profile cleanup keeps an event while another writer is reacting to it: the
/// writer has inserted the reaction and locked the event, uncommitted, when
/// cleanup reaches the event. RED-on-revert: skip the event's `FOR UPDATE`
/// and recheck, and cleanup deletes the event, orphaning the reaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Postgres"]
async fn reaction_being_added_keeps_its_event() {
    let f = Fixture::new().await;
    let profile = f.event(f.community, &f.human, 0, vec![], "human").await;
    let community = buzz_core::CommunityId::from_uuid(f.community);
    let created_at =
        chrono::DateTime::from_timestamp(profile.created_at.as_secs() as i64, 0).unwrap();
    let mut writer = crate::begin_community_write_transaction(
        &f.pool,
        community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO reactions (community_id,event_created_at,event_id,pubkey,emoji)
         VALUES ($1,$2,$3,$4,'+')",
    )
    .bind(f.community)
    .bind(created_at)
    .bind(profile.id.to_bytes().as_slice())
    .bind(f.other.public_key().to_bytes().as_slice())
    .execute(writer.conn())
    .await
    .unwrap();
    assert!(crate::store::reference_check::lock_event(
        writer.conn(),
        community,
        profile.id.to_bytes().as_slice(),
        created_at,
        true,
    )
    .await
    .unwrap());
    let options = f.options(100);
    let mut output = Vec::new();
    let run = f
        .store
        .run_profile_batches(&options, true, None, &mut output);
    let commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        writer.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(run, commit);
    let error = result.unwrap_err();
    assert!(error.to_string().contains("new reactions rows"), "{error}");
    let kept: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM events WHERE community_id=$1 AND id=$2)")
            .bind(f.community)
            .bind(profile.id.to_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert!(kept, "the reacted-to event is kept");
}

/// Profile removal is not held up by membership rows that account deletion
/// leaves in a channel with a membership authority: the user is removed and
/// the row stays.
/// Mutation: drop `account_memberships!` from the `channel_members` check in
/// `dependencies` or from the account operation → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_removal_is_not_blocked_by_authority_channel_memberships() {
    let f = Fixture::new().await;
    f.profiles().await;
    let channel = Uuid::new_v4();
    sqlx::query("INSERT INTO channels(community_id,id,name,created_by,membership_authority) VALUES($1,$2,'sealed',$3,$4)")
        .bind(f.community)
        .bind(channel)
        .bind(f.other.public_key().to_bytes().as_slice())
        .bind(Keys::generate().public_key().to_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_members(community_id,channel_id,pubkey) VALUES($1,$2,$3)")
        .bind(f.community)
        .bind(channel)
        .bind(f.human.public_key().to_bytes().as_slice())
        .execute(&f.pool)
        .await
        .unwrap();

    f.store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();

    let users: Vec<Vec<u8>> = sqlx::query_scalar("SELECT pubkey FROM users WHERE community_id=$1")
        .bind(f.community)
        .fetch_all(&f.pool)
        .await
        .unwrap();
    assert_eq!(users, vec![f.other.public_key().to_bytes().to_vec()]);
    let kept: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_members WHERE community_id=$1 AND channel_id=$2 AND pubkey=$3",
    )
    .bind(f.community)
    .bind(channel)
    .bind(f.human.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(kept, 1);
}
