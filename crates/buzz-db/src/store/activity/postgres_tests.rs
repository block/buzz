//! PostgreSQL contract for the activity list: ingest upkeep, unread, read
//! intents, mentions, paging, `since`, repair on read and scoping.
use super::*;
use crate::{
    channel::{ChannelType, ChannelVisibility},
    event::ThreadMetadataParams,
    migration,
    personal_read::{
        Follow, IntentOutcome, IntentResult, ReadIntent, ReadState, ReadTarget,
        DEFAULT_RETENTION_SECONDS,
    },
    scheduled_send::{
        mark_schedule_sent_in_transaction, ActiveSchedule, InstructionOutcome, MarkSentOutcome,
        OwnerProvenance, PendingSchedule, ScheduleInstruction,
    },
    Db,
};
use buzz_core::{channel::MemberRole, CommunityId};
use chrono::DateTime;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    db: Db,
    pool: PgPool,
    community: CommunityId,
    channel: Uuid,
    /// The person whose list is read.
    me: Keys,
    /// Someone else in every channel.
    other: Keys,
    /// A signed time inside the ingest floor; tests add small offsets.
    base: u64,
}

async fn fixture() -> Fixture {
    // Off by default, as in any process but a relay serving `/buzz/v1`.
    set_writer_enabled(true);
    unwritten_fixture().await
}

/// A fixture in a process that never turned the writer on.
async fn unwritten_fixture() -> Fixture {
    let pool = PgPool::connect(&crate::test_support::database_url())
        .await
        .expect("connect to isolated database");
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() == Ok("migration") {
        migration::run_migrations(&pool)
            .await
            .expect("apply embedded migrations");
    }
    let db = Db::from_pool(pool.clone());
    let community = db
        .ensure_configured_community(
            crate::Scope::Fleet,
            &format!("activity-{}.local", Uuid::new_v4()),
        )
        .await
        .expect("create community")
        .id;
    let mut f = Fixture {
        db,
        pool,
        community,
        channel: Uuid::nil(),
        me: Keys::generate(),
        other: Keys::generate(),
        base: Timestamp::now().as_secs() - 600,
    };
    f.channel = f.channel().await;
    f
}

fn all() -> Query {
    Query {
        kinds: RowKind::LIST.to_vec(),
        select: Select::Page {
            before: None,
            limit: DEFAULT_LIMIT,
        },
    }
}

impl Fixture {
    /// A channel both people are in.
    async fn channel(&self) -> Uuid {
        let id = self
            .db
            .create_channel(
                crate::Scope::Home(self.community),
                &format!("activity-{}", Uuid::new_v4().simple()),
                ChannelType::Stream,
                ChannelVisibility::Open,
                None,
                &self.other.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create channel")
            .id;
        for member in [&self.me, &self.other] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey) \
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(self.community.as_uuid())
            .bind(id)
            .bind(member.public_key().to_bytes().as_slice())
            .execute(&self.pool)
            .await
            .expect("join channel");
        }
        id
    }

    fn event(&self, author: &Keys, kind: u16, text: &str, offset: u64, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::Custom(kind), text)
            .tags(tags)
            .custom_created_at(Timestamp::from(self.base + offset))
            .sign_with_keys(author)
            .expect("sign test event")
    }

    /// Store a message as the relay does: the event, then its mention rows
    /// in a later transaction.
    async fn store(&self, event: &Event, channel: Uuid, reply: Option<(&Event, bool)>) {
        self.insert(event, channel, reply).await;
        // Tests observe the background writer, not only a read's repair.
        flush().await;
        // Arrival times order the list; keep them distinct.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    /// [`Self::store`] without waiting for the background writer.
    async fn insert(&self, event: &Event, channel: Uuid, reply: Option<(&Event, bool)>) {
        let at = |event: &Event| {
            DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
        };
        let meta = reply.map(|(parent, broadcast)| ThreadMetadataParams {
            event_id: event.id.as_bytes(),
            event_created_at: at(event),
            channel_id: channel,
            parent_event_id: Some(parent.id.as_bytes()),
            parent_event_created_at: Some(at(parent)),
            root_event_id: Some(parent.id.as_bytes()),
            root_event_created_at: Some(at(parent)),
            depth: 1,
            broadcast,
        });
        let (_, inserted) = self
            .db
            .insert_event_with_thread_metadata(
                crate::Scope::Channel(self.community, channel),
                event,
                meta,
            )
            .await
            .expect("store event");
        assert!(inserted);
        crate::runtime::insert_mentions(
            &self.pool,
            crate::Scope::Channel(self.community, channel),
            event,
        )
        .await
        .expect("store mentions");
    }

    async fn post(&self, author: &Keys, text: &str, offset: u64) -> Event {
        let event = self.event(author, 9, text, offset, vec![]);
        self.store(&event, self.channel, None).await;
        event
    }

    async fn reply(&self, author: &Keys, parent: &Event, text: &str, offset: u64) -> Event {
        let event = self.event(author, 9, text, offset, vec![]);
        self.store(&event, self.channel, Some((parent, false)))
            .await;
        event
    }

    fn tag_me(&self) -> Tag {
        Tag::parse(["p", &self.me.public_key().to_hex()]).expect("tag")
    }

    async fn read(&self, query: &Query) -> Page {
        self.db
            .activity(
                self.community,
                &self.me.public_key(),
                DEFAULT_RETENTION_SECONDS,
                query,
            )
            .await
            .expect("read activity")
    }

    async fn list(&self) -> Page {
        self.read(&all()).await
    }

    /// One page of my mention feed.
    async fn mentions(&self, before: Option<Cursor>, limit: usize, unread: bool) -> Page {
        self.read(&Query {
            select: Select::Mentions {
                before,
                limit,
                unread,
            },
            ..all()
        })
        .await
    }

    /// `(id, unread)` of the newest mentions, or of the unread ones.
    async fn mention_ids(&self, unread: bool) -> Vec<(String, bool)> {
        self.mentions(None, DEFAULT_LIMIT, unread)
            .await
            .rows
            .into_iter()
            .map(|row| (row.id, row.unread))
            .collect()
    }

    /// The one row with this id.
    async fn row(&self, id: &str) -> Row {
        let rows: Vec<Row> = self
            .list()
            .await
            .rows
            .into_iter()
            .filter(|row| row.id == id)
            .collect();
        assert_eq!(rows.len(), 1, "one row with id {id}");
        rows.into_iter().next().expect("row")
    }

    async fn conversation(&self) -> Row {
        self.row(&self.channel.to_string()).await
    }

    /// Change my role in the fixture's channel; returns the role written.
    async fn put_my_role(&self, role: MemberRole) -> String {
        self.db
            .put_member(
                crate::Scope::Channel(self.community, self.channel),
                &self.me.public_key().to_bytes(),
                Some(role),
                // The channel's creator, its owner, makes the change.
                Some(&self.other.public_key().to_bytes()),
            )
            .await
            .expect("change my role")
            .role
    }

    fn target(&self, root: Option<&Event>) -> ReadTarget {
        ReadTarget {
            channel_id: self.channel,
            root_id: root.map(|root| root.id.to_hex()),
        }
    }

    async fn intent(&self, intent: ReadIntent) -> IntentOutcome {
        self.intent_result(intent).await.outcome
    }

    /// Whether an intent that must apply changed read state.
    async fn changed(&self, intent: ReadIntent) -> bool {
        let result = self.intent_result(intent.clone()).await;
        assert_eq!(result.outcome, IntentOutcome::Applied, "{intent:?}");
        result.changed
    }

    async fn intent_result(&self, intent: ReadIntent) -> IntentResult {
        self.db
            .apply_personal_read_intent(
                crate::Scope::User(self.community, self.me.public_key()),
                &intent,
            )
            .await
            .expect("apply intent")
    }

    async fn mark_through(&self, root: Option<&Event>, message: &Event) -> IntentOutcome {
        self.intent(ReadIntent::MarkThrough {
            target: self.target(root),
            message_id: message.id.to_hex(),
        })
        .await
    }

    /// Age the shared rows' change stamps out of the commit-skew window, so
    /// `since` can report a row only through the person's own counter.
    async fn quiet(&self) {
        for sql in [
            "UPDATE channel_heads SET updated_at = updated_at - interval '1 hour' \
             WHERE community_id = $1",
            "UPDATE thread_heads SET updated_at = updated_at - interval '1 hour' \
             WHERE community_id = $1",
            "UPDATE channel_members SET sync_modified_at = sync_modified_at - interval '1 hour' \
             WHERE community_id = $1",
        ] {
            sqlx::query(sql)
                .bind(self.community.as_uuid())
                .execute(&self.pool)
                .await
                .expect("age shared rows");
        }
    }

    /// Forget shared rows, as for history older than the tables.
    async fn forget(&self) {
        for table in ["channel_heads", "thread_heads"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE community_id = $1"
            )))
            .bind(self.community.as_uuid())
            .execute(&self.pool)
            .await
            .expect("forget rows");
        }
    }

    /// Move every stamp a `since` read compares back an hour. Rows stamped
    /// inside the commit-skew window are sent again: at least once, never
    /// missed. Age them out to see the quiet case.
    async fn age(&self) {
        for table in ["channel_heads", "thread_heads"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET updated_at = updated_at - interval '1 hour' \
                 WHERE community_id = $1"
            )))
            .bind(self.community.as_uuid())
            .execute(&self.pool)
            .await
            .expect("age rows");
        }
        sqlx::query(
            "UPDATE personal_read_frontiers SET \
                through_timestamp = through_timestamp - interval '1 hour', \
                engaged_at = engaged_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age read positions");
        // The account ages with them, so an aged mention is still newer
        // than the account's start.
        sqlx::query(
            "UPDATE personal_read_accounts SET started_at = started_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age account");
        sqlx::query(
            "UPDATE event_mentions SET received_at = received_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age mentions");
        sqlx::query(
            "UPDATE channel_members SET sync_modified_at = sync_modified_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(self.community.as_uuid())
        .execute(&self.pool)
        .await
        .expect("age memberships");
    }

    async fn delete(&self, event: &Event) {
        assert!(self
            .db
            .soft_delete_event_and_update_thread(
                crate::Scope::Community(self.community),
                event.id.as_bytes().as_slice(),
                None,
                None
            )
            .await
            .expect("delete event"));
    }

    async fn received(&self, event: &Event) -> DateTime<chrono::Utc> {
        sqlx::query_scalar("SELECT received_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(self.community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(&self.pool)
            .await
            .expect("arrival")
    }

    async fn head_text(&self) -> Option<String> {
        sqlx::query_scalar(
            "SELECT head_text FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(self.channel)
        .fetch_optional(&self.pool)
        .await
        .expect("head text")
        .flatten()
    }

    /// Erase messages as a user deletion does: forget the previews that show
    /// them, scrub `scrubbed` and delete `deleted` with its thread entry.
    async fn erase(&self, scrubbed: &[&Event], deleted: &[&Event]) {
        let ids = |events: &[&Event]| -> Vec<Vec<u8>> {
            events
                .iter()
                .map(|event| event.id.as_bytes().to_vec())
                .collect()
        };
        let every = [ids(scrubbed), ids(deleted)].concat();
        for (sql, ids) in [
            (
                "UPDATE channel_heads SET head_id = NULL, head_created_at = NULL, \
                    head_received_at = NULL, head_pubkey = NULL, head_text = NULL, \
                    head_edit_at = NULL, head_edit_id = NULL, seen_at = NULL \
                 WHERE community_id = $1 AND head_id = ANY($2)",
                every.clone(),
            ),
            (
                "UPDATE thread_heads SET activity_at = NULL, activity_id = NULL, \
                    activity_created_at = NULL, activity_pubkey = NULL, activity_text = NULL, \
                    seen_at = NULL \
                 WHERE community_id = $1 AND activity_id = ANY($2)",
                every,
            ),
            (
                "UPDATE events SET pubkey = ''::bytea, content = '', \
                    deleted_at = clock_timestamp() \
                 WHERE community_id = $1 AND id = ANY($2)",
                ids(scrubbed),
            ),
            (
                "DELETE FROM thread_metadata WHERE community_id = $1 AND event_id = ANY($2)",
                ids(deleted),
            ),
            (
                "DELETE FROM events WHERE community_id = $1 AND id = ANY($2)",
                ids(deleted),
            ),
        ] {
            let done = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(self.community.as_uuid())
                .bind(ids)
                .execute(&self.pool)
                .await
                .expect("erase");
            assert!(done.rows_affected() > 0, "{sql}");
        }
    }
}

fn preview_text(row: &Row) -> Option<&str> {
    row.preview.as_ref().map(|preview| preview.text.as_str())
}

/// A conversation goes unread on someone else's message and is read by
/// marking through it; flags and states change what unread means.
async fn conversation_unread_follows_read_intents() {
    let f = fixture().await;
    f.post(&f.other, "before I started", 10).await;
    // The first read starts the account: nothing older is unread.
    let page = f.list().await;
    assert_eq!(page.rows.len(), 1);
    assert!(!page.rows[0].unread);
    assert_eq!(page.totals.expect("totals"), Totals::default());
    assert!(page.marker.is_some());

    let hello = f.post(&f.other, "hello", 20).await;
    let row = f.conversation().await;
    assert_eq!(row.kind, RowKind::Channel);
    assert!(row.unread);
    assert_eq!(preview_text(&row), Some("hello"));
    assert_eq!(
        row.preview.as_ref().map(|p| p.id.clone()),
        Some(hello.id.to_hex())
    );
    assert_eq!(
        row.preview.as_ref().map(|p| p.created_at),
        Some((f.base + 20) as i64)
    );
    assert_eq!(f.list().await.totals.expect("totals").channel, 1);

    // Marking the row read marks through its preview.
    assert_eq!(f.mark_through(None, &hello).await, IntentOutcome::Applied);
    assert!(!f.conversation().await.unread);
    // The position never moves back.
    let newer = f.post(&f.other, "newer", 30).await;
    assert!(f.conversation().await.unread);
    assert_eq!(f.mark_through(None, &newer).await, IntentOutcome::Applied);
    assert_eq!(f.mark_through(None, &hello).await, IntentOutcome::Applied);
    assert!(!f.conversation().await.unread);

    // My own post is read by me, and is the preview.
    f.post(&f.other, "theirs", 40).await;
    assert!(f.conversation().await.unread);
    f.post(&f.me, "mine", 50).await;
    let row = f.conversation().await;
    assert!(!row.unread);
    assert_eq!(preview_text(&row), Some("mine"));

    // A manual unread lasts until the next mark_through.
    let mine = f.conversation().await.preview.expect("preview").id;
    let flag = ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: None,
    };
    assert_eq!(f.intent(flag).await, IntentOutcome::Applied);
    assert!(f.conversation().await.unread);
    // My own later post leaves the flag and the position: its write runs
    // after the post committed and cannot tell which came first.
    let again = f.post(&f.me, "mine again", 35).await;
    assert!(f.conversation().await.unread);
    let position: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT through_message_id FROM personal_read_frontiers \
         WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = ''::bytea",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("position");
    assert_eq!(position.map(hex::encode), Some(mine));
    assert_eq!(f.mark_through(None, &again).await, IntentOutcome::Applied);
    assert!(!f.conversation().await.unread);

    // Muted is never unread; back to default it is again.
    let state = |state| ReadIntent::SetState {
        target: f.target(None),
        state,
    };
    assert_eq!(
        f.intent(state(ReadState::Muted)).await,
        IntentOutcome::Applied
    );
    f.post(&f.other, "while muted", 60).await;
    let row = f.conversation().await;
    assert_eq!((row.unread, row.state), (false, "muted"));
    assert_eq!(f.list().await.totals.expect("totals").channel, 0);
    assert_eq!(
        f.intent(state(ReadState::Default)).await,
        IntentOutcome::Applied
    );
    assert!(f.conversation().await.unread);

    // A conversation with no message is listed, with no preview.
    let quiet = f.channel().await;
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .any(|row| row.channel_id == quiet && row.preview.is_none()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_conversation_unread_follows_read_intents() {
    conversation_unread_follows_read_intents().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_activity_conversation_unread_follows_read_intents() {
    conversation_unread_follows_read_intents().await;
}

/// A reply pulls the parent's author and the people it tags into the thread;
/// the thread row and the mention row follow the thread's read position.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_threads_and_mentions_follow_the_thread_position() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    // Nobody replied: no thread row.
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.kind != RowKind::Thread));

    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let thread = f.row(&root.id.to_hex()).await;
    assert_eq!(thread.kind, RowKind::Thread);
    assert!(thread.unread);
    assert_eq!(preview_text(&thread), Some("an answer"));
    assert_eq!(thread.root_id, Some(root.id.to_hex()));
    // A reply that is not broadcast is not channel activity: the
    // conversation is not unread and keeps its place and preview.
    let row = f.conversation().await;
    assert!(!row.unread && row.sort_at < thread.sort_at);
    assert_eq!(preview_text(&row), Some("my question"));

    // A reply that tags me is also a mention: counted with the list, and a
    // row of the mention feed, never of the list.
    let ping = f.event(&f.other, 9, "ping", 30, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&root, false))).await;
    let page = f.list().await;
    let totals = page.totals.expect("totals");
    assert_eq!((totals.thread, totals.mention), (1, 1));
    // The conversation sorts by its own preview, which is older.
    let order: Vec<RowKind> = page.rows.iter().map(|row| row.kind).collect();
    assert_eq!(order, [RowKind::Thread, RowKind::Channel]);
    let feed = f.mentions(None, DEFAULT_LIMIT, false).await;
    assert!(feed.totals.is_none() && feed.marker.is_none() && feed.next.is_none());
    let [mention] = feed.rows.as_slice() else {
        panic!("one mention, got {:?}", feed.rows);
    };
    assert_eq!(mention.kind, RowKind::Mention);
    assert_eq!(mention.id, ping.id.to_hex());
    assert!(mention.unread);
    assert_eq!(mention.root_id, Some(root.id.to_hex()));
    assert_eq!(preview_text(mention), Some("ping"));
    // A mention cannot be asked for with the list.
    assert!(f
        .db
        .activity(
            f.community,
            &f.me.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &Query {
                kinds: RowKind::ALL.to_vec(),
                ..all()
            },
        )
        .await
        .is_err());

    // Reading the thread through the first reply leaves the ping unread.
    assert_eq!(
        f.mark_through(Some(&root), &answer).await,
        IntentOutcome::Applied
    );
    assert!(f.row(&root.id.to_hex()).await.unread);
    assert_eq!(
        f.mark_through(Some(&root), &ping).await,
        IntentOutcome::Applied
    );
    assert!(!f.row(&root.id.to_hex()).await.unread);
    // The mention is read with its thread: it stays in the feed and leaves
    // the unread one.
    assert_eq!(f.mention_ids(false).await, [(ping.id.to_hex(), false)]);
    assert_eq!(f.mention_ids(true).await, []);
    assert_eq!(f.list().await.totals.expect("totals").mention, 0);

    // Someone else's thread is not mine until I am tagged, or set its state.
    let theirs = f.post(&f.other, "their topic", 40).await;
    f.reply(&f.other, &theirs, "talking to myself", 50).await;
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.id != theirs.id.to_hex()));
    let mute = ReadIntent::SetState {
        target: f.target(Some(&theirs)),
        state: ReadState::Muted,
    };
    assert_eq!(f.intent(mute).await, IntentOutcome::Applied);
    let muted = f.row(&theirs.id.to_hex()).await;
    assert_eq!((muted.unread, muted.state), (false, "muted"));

    // Unmuting takes it off the list, and a `since` read says so.
    let marker = f.list().await.marker.expect("marker");
    let unmute = ReadIntent::SetState {
        target: f.target(Some(&theirs)),
        state: ReadState::Default,
    };
    assert_eq!(f.intent(unmute).await, IntentOutcome::Applied);
    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert_eq!(
        page.removed,
        [Removed {
            kind: RowKind::Thread,
            id: theirs.id.to_hex()
        }]
    );
    assert!(page.rows.iter().all(|row| row.id != theirs.id.to_hex()));
    // A flagged thread is listed, and rebuilt when its shared row is missing.
    f.forget().await;
    let flag = ReadIntent::MarkUnread {
        target: f.target(Some(&theirs)),
        message_id: None,
    };
    assert_eq!(f.intent(flag).await, IntentOutcome::Applied);
    assert!(f.row(&theirs.id.to_hex()).await.unread);

    // A mention at the top level follows the channel's read position.
    let shout = f.event(&f.other, 9, "hey you", 60, vec![f.tag_me()]);
    f.store(&shout, f.channel, None).await;
    assert!(f.conversation().await.unread);
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);
    // The unread feed skips the read mention that is newer in no way but
    // order: only the unread one passes.
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.mention_ids(false).await.len(), 2);
    // A deleted mention is neither listed nor counted.
    f.delete(&shout).await;
    assert_eq!(f.list().await.totals.expect("totals").mention, 0);
    assert_eq!(f.mention_ids(false).await, [(ping.id.to_hex(), false)]);

    // A deleted channel's mentions leave the totals with its rows.
    let last = f.event(&f.other, 9, "still there?", 70, vec![f.tag_me()]);
    f.store(&last, f.channel, None).await;
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);
    assert!(f
        .db
        .soft_delete_channel(crate::Scope::Channel(f.community, f.channel))
        .await
        .expect("delete channel"));
    let page = f.list().await;
    assert_eq!(page.totals.expect("totals").mention, 0);
    assert!(page.rows.iter().all(|row| row.channel_id != f.channel));
    assert_eq!(f.mention_ids(false).await, []);
}

/// A message for agents only earns no attention: it neither moves its
/// thread's row nor makes it unread, a tag in it is no mention, and it pulls
/// no one else into its thread. Mutations: drop the attention check from the
/// writer's thread reply → RED (the row moves to the quiet reply); from the
/// thread rebuild → RED (the rebuilt row previews it); from the thread
/// freshness probe → RED (the warm finds the row wanting); from the mention
/// reads → RED (the quiet tag is listed and counted); from the writer's
/// engagement of tagged and answered people → RED (a quiet reply lists a
/// thread for the person it tags or answers).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_agents_only_replies_earn_no_attention() {
    let f = fixture().await;
    f.list().await;
    let agents = || Tag::parse(["audience", "agents"]).expect("tag");
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    assert!(f.row(&root.id.to_hex()).await.unread);
    f.mark_through(Some(&root), &answer).await;
    let thread = f.row(&root.id.to_hex()).await;

    // A quiet reply that tags me leaves the row as it was: not moved, not
    // unread, still previewing the answer, as written and as rebuilt. The
    // tag is no mention: neither counted nor in the feed.
    let status = f.event(&f.other, 9, "agent status", 30, vec![f.tag_me(), agents()]);
    f.store(&status, f.channel, Some((&root, false))).await;
    let unmoved = |row: &Row| {
        (
            row.sort_at,
            row.unread,
            preview_text(row).map(str::to_owned),
        )
    };
    let expected = (thread.sort_at, false, Some("an answer".to_owned()));
    assert_eq!(unmoved(&f.row(&root.id.to_hex()).await), expected);
    sqlx::query("DELETE FROM thread_heads WHERE community_id = $1 AND root_id = $2")
        .bind(f.community.as_uuid())
        .bind(root.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("drop the thread row");
    assert_eq!(unmoved(&f.row(&root.id.to_hex()).await), expected);
    let warmed = f.db.warm_activity(f.community).await.expect("warm");
    assert_eq!(warmed.threads, 0, "a quiet reply leaves the row fresh");
    assert_eq!(f.list().await.totals.expect("totals").mention, 0);
    assert_eq!(f.mention_ids(false).await, []);

    // A quiet reply that answers me, or tags me, puts no thread on my
    // list: not my own note, and not someone else's thread, though it has
    // a reply I have not read.
    let note = f.post(&f.me, "my note", 70).await;
    let quiet = f.event(&f.other, 9, "noted", 80, vec![agents()]);
    f.store(&quiet, f.channel, Some((&note, false))).await;
    let other_topic = f.post(&f.other, "another topic", 100).await;
    f.reply(&f.other, &other_topic, "thinking aloud", 110).await;
    let quiet = f.event(&f.other, 9, "fyi", 120, vec![f.tag_me(), agents()]);
    f.store(&quiet, f.channel, Some((&other_topic, false)))
        .await;
    let listed: Vec<String> = f.list().await.rows.into_iter().map(|row| row.id).collect();
    assert!(!listed.contains(&note.id.to_hex()), "answered quietly");
    assert!(!listed.contains(&other_topic.id.to_hex()), "tagged quietly");
}

impl Fixture {
    async fn follow(&self, root: &Event, follow: Follow) -> IntentOutcome {
        self.intent(ReadIntent::SetFollow {
            target: self.target(Some(root)),
            follow,
            at: None,
        })
        .await
    }

    /// Whether my list shows this thread.
    async fn listed(&self, root: &Event) -> bool {
        let id = root.id.to_hex();
        self.list().await.rows.iter().any(|row| row.id == id)
    }

    /// Move my last part in a thread past the horizon.
    async fn disengage(&self, root: &Event) {
        sqlx::query(
            "UPDATE personal_read_frontiers SET engaged_at = now() - make_interval(secs => $4) \
             WHERE community_id = $1 AND actor = $2 AND root_id = $3",
        )
        .bind(self.community.as_uuid())
        .bind(self.me.public_key().to_bytes().as_slice())
        .bind(root.id.as_bytes().as_slice())
        .bind((HORIZON_SECONDS + 60) as f64)
        .execute(&self.pool)
        .await
        .expect("age my part in it");
    }
}

/// `set_follow`: a followed thread is listed and unread from a newer reply,
/// though the person never took part in it or last did so past the horizon. A
/// channel has no follow.
///
/// Mutations: drop `f.state = 'followed'` from the thread's unread → RED (the
/// followed thread's unread is false); report the stored
/// state as is → RED (state `followed`); drop the channel-target guard → RED
/// (applied).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_followed_threads_need_no_engagement() {
    let f = fixture().await;
    f.list().await;
    // Someone else's thread I never took part in is not mine until I follow it.
    let theirs = f.post(&f.other, "their topic", 10).await;
    let aloud = f.reply(&f.other, &theirs, "thinking aloud", 20).await;
    assert!(!f.listed(&theirs).await);
    assert_eq!(
        f.follow(&theirs, Follow::Followed).await,
        IntentOutcome::Applied
    );
    let row = f.row(&theirs.id.to_hex()).await;
    // An old client sees a thread in the default state; a new one sees the follow.
    assert_eq!(
        (row.unread, row.state, row.follow),
        (true, "default", Some("followed"))
    );
    assert_eq!(f.list().await.totals.expect("totals").thread, 1);
    f.mark_through(Some(&theirs), &aloud).await;
    assert!(!f.row(&theirs.id.to_hex()).await.unread);
    // A newer reply from someone else makes it unread, as for every thread,
    // unless it is for agents only.
    let agents = Tag::parse(["audience", "agents"]).expect("tag");
    let quiet = f.event(&f.other, 9, "agent status", 30, vec![agents]);
    f.store(&quiet, f.channel, Some((&theirs, false))).await;
    assert!(!f.row(&theirs.id.to_hex()).await.unread);
    f.reply(&f.other, &theirs, "more thoughts", 40).await;
    assert!(f.row(&theirs.id.to_hex()).await.unread);

    // A thread I was part of too long ago is off the list; followed, it is
    // back and unread.
    let mine = f.post(&f.me, "my question", 50).await;
    f.reply(&f.other, &mine, "an answer", 60).await;
    f.disengage(&mine).await;
    assert!(!f.listed(&mine).await);
    f.follow(&mine, Follow::Followed).await;
    assert!(f.row(&mine.id.to_hex()).await.unread);

    let channel = ReadIntent::SetFollow {
        target: f.target(None),
        follow: Follow::Followed,
        at: None,
    };
    assert_eq!(f.intent(channel).await, IntentOutcome::Invalid);

    // A mention in a followed thread's replies says so. A mention on the
    // root message itself does not: the list joins a mention to the thread's
    // row by its `root_id`, which a root message has none of.
    let ping = f.event(&f.other, 9, "you there?", 70, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&theirs, false))).await;
    let rooted = f.event(&f.other, 9, "a topic for you", 80, vec![f.tag_me()]);
    f.store(&rooted, f.channel, None).await;
    f.follow(&rooted, Follow::Followed).await;
    let mut mentions: Vec<(String, Option<&str>)> = f
        .mentions(None, DEFAULT_LIMIT, false)
        .await
        .rows
        .into_iter()
        .map(|row| (row.id, row.follow))
        .collect();
    mentions.sort();
    let mut expected = [
        (ping.id.to_hex(), Some("followed")),
        (rooted.id.to_hex(), None),
    ];
    expected.sort();
    assert_eq!(mentions, expected);
}

impl Fixture {
    /// A follow chosen `at` seconds after the base. Whether it changed my row.
    async fn follow_at(&self, root: &Event, follow: Follow, at: u64) -> bool {
        self.changed(ReadIntent::SetFollow {
            target: self.target(Some(root)),
            follow,
            at: Some((self.base + at) as u32),
        })
        .await
    }

    async fn leave(&self) {
        self.db
            .remove_member(
                crate::Scope::Channel(self.community, self.channel),
                &self.me.public_key().to_bytes(),
                &self.me.public_key().to_bytes(),
            )
            .await
            .expect("leave");
    }

    /// My thread choices after `after`, as `(root, follow, at)`.
    async fn follows(&self, after: i64) -> (Vec<(String, Follow, i64)>, i64) {
        let scope = crate::Scope::User(self.community, self.me.public_key());
        let page = self
            .db
            .personal_thread_follows(scope, after, MAX_LIMIT, None)
            .await
            .expect("read follows");
        assert!(!page.more && !page.reset);
        let follows = page
            .follows
            .into_iter()
            .map(|f| (f.root_id, f.follow, f.at))
            .collect();
        (follows, page.next)
    }
}

/// A follow that says when it was chosen applies only over an older choice,
/// in whatever order they arrive: a late import or a retry changes nothing.
///
/// Mutations: drop `follow_at`'s WHERE → RED (the late follow applies); drop
/// its equal-time arm → RED (the unfollow of the same second is lost).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_dated_follow_never_undoes_a_newer_choice() {
    use Follow::{Auto, Followed, Unfollowed};
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "topic", 10).await;
    let stands = |follow, at: u64| vec![(root.id.to_hex(), follow, (f.base + at) as i64)];
    for (follow, at, changed, then) in [
        (Followed, 20, true, (Followed, 20)),
        // The retry of an applied write.
        (Followed, 20, false, (Followed, 20)),
        (Unfollowed, 30, true, (Unfollowed, 30)),
        // The first device's retry, after the second device's unfollow.
        (Followed, 20, false, (Unfollowed, 30)),
        // Made in the same second: the unfollow wins, whichever came first.
        (Followed, 30, false, (Unfollowed, 30)),
        (Followed, 40, true, (Followed, 40)),
        (Unfollowed, 40, true, (Unfollowed, 40)),
        (Auto, 50, true, (Auto, 50)),
        // The same choice made again later moves only its time.
        (Auto, 60, false, (Auto, 60)),
        // Same-second total order: unfollowed > auto > followed, in any arrival order.
        (Followed, 60, false, (Auto, 60)),
        (Followed, 65, true, (Followed, 65)),
        (Auto, 65, true, (Auto, 65)),
        (Unfollowed, 65, true, (Unfollowed, 65)),
        (Auto, 65, false, (Unfollowed, 65)),
    ] {
        assert_eq!(
            f.follow_at(&root, follow, at).await,
            changed,
            "{follow:?} {at}"
        );
        assert_eq!(
            f.follows(0).await.0,
            stands(then.0, then.1),
            "{follow:?} {at}"
        );
    }

    // A choice with no time is made now, so an earlier one never undoes it,
    // and a mute import does not either.
    f.follow(&root, Followed).await;
    assert!(!f.follow_at(&root, Unfollowed, 70).await);
    let carry = ReadIntent::CarryState {
        target: f.target(Some(&root)),
        state: ReadState::Muted,
    };
    assert!(!f.changed(carry).await);
    assert_eq!(f.follows(0).await.0[0].1, Followed);

    // An import with no known time (0) applies where nothing was chosen, and
    // yields to any real choice.
    let other = f.post(&f.other, "another", 80).await;
    let import = |follow| ReadIntent::SetFollow {
        target: f.target(Some(&other)),
        follow,
        at: Some(0),
    };
    assert!(f.changed(import(Followed)).await);
    assert!(f.follow_at(&other, Unfollowed, 90).await);
    assert!(!f.changed(import(Followed)).await);

    // A time no honest clock could send is refused.
    let ahead = ReadIntent::SetFollow {
        target: f.target(Some(&other)),
        follow: Followed,
        at: Some((Timestamp::now().as_secs() + 600) as u32),
    };
    assert_eq!(f.intent(ahead).await, IntentOutcome::Invalid);
}

/// A retried follow never undoes the undated mute that came after it: not when
/// a fast clock dated the follow ahead, nor when the mute, stored within a
/// second, reads back as made at the next one.
///
/// Mutations: stamp an undated state `now()` in `write` → RED (the first);
/// compare the stored time unrounded in `follow_at` → RED (the second).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_retried_follow_never_undoes_a_later_mute() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "topic", 10).await;
    let follow = |at: i64| ReadIntent::SetFollow {
        target: f.target(Some(&root)),
        follow: Follow::Followed,
        at: Some(at as u32),
    };
    let mute = ReadIntent::SetState {
        target: f.target(Some(&root)),
        state: ReadState::Muted,
    };
    let ahead = Timestamp::now().as_secs() as i64 + 60;
    assert!(f.changed(follow(ahead)).await);
    assert!(f.changed(mute.clone()).await);
    assert!(!f.changed(follow(ahead)).await);
    let stands = f.follows(0).await.0;
    assert_eq!(stands[0].1, Follow::Unfollowed);
    assert!(stands[0].2 > ahead);

    // At the 120 s lead limit, a different undated choice (unmute) still gets
    // a strictly later visible second so retrying the old unfollow loses, while
    // repeating that same undated choice does not keep advancing `state_set_at`.
    let limit = Timestamp::now().as_secs() as i64 + crate::personal_read::MAX_FOLLOW_LEAD_SECONDS;
    let unfollow = ReadIntent::SetFollow {
        target: f.target(Some(&root)),
        follow: Follow::Unfollowed,
        at: Some(limit as u32),
    };
    let unmute = ReadIntent::SetState {
        target: f.target(Some(&root)),
        state: ReadState::Default,
    };
    assert_eq!(f.intent(unfollow.clone()).await, IntentOutcome::Applied);
    assert_eq!(f.follows(0).await.0[0].2, limit);
    assert!(f.changed(unmute.clone()).await);
    assert!(!f.changed(unfollow).await);
    let after_unmute = f.follows(0).await.0;
    assert_eq!(after_unmute[0].1, Follow::Auto);
    assert_eq!(after_unmute[0].2, limit + 1);
    for _ in 0..5 {
        assert!(!f.changed(unmute.clone()).await);
    }
    assert_eq!(f.follows(0).await.0[0].2, limit + 1);

    // As a relay before this rule stored it.
    let second = (f.base + 100) as i64;
    sqlx::query(
        "UPDATE personal_read_frontiers SET state_set_at = to_timestamp($3) + interval '0.4 s' \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .bind(second as f64)
    .execute(&f.pool)
    .await
    .expect("stored within a second");
    assert_eq!(f.follows(0).await.0[0].2, second + 1);
    assert!(!f.changed(follow(second + 1)).await);
    assert!(f.changed(follow(second + 2)).await);

    // Simulate a database clock trailing the relay by 2 s: a stored unfollow
    // sits past the DB's `now() + 120 s` limit. An undated follow must still
    // take a strictly later visible second (`skewed + 1`), so retrying the old
    // unfollow once its timestamp is valid changes nothing. Restoring a
    // `now() + 120 s` cap on distinct choices fails here.
    let skewed =
        Timestamp::now().as_secs() as i64 + crate::personal_read::MAX_FOLLOW_LEAD_SECONDS + 2;
    sqlx::query(
        "UPDATE personal_read_frontiers SET state = 'muted', state_set_at = to_timestamp($3) \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .bind(skewed as f64)
    .execute(&f.pool)
    .await
    .expect("skewed unfollow past DB lead limit");
    let undated_follow = ReadIntent::SetFollow {
        target: f.target(Some(&root)),
        follow: Follow::Followed,
        at: None,
    };
    assert!(f.changed(undated_follow).await);
    let after_skewed_follow = f.follows(0).await.0;
    assert_eq!(after_skewed_follow[0].1, Follow::Followed);
    assert_eq!(after_skewed_follow[0].2, skewed + 1);
    let retry_skewed = ReadIntent::SetFollow {
        target: f.target(Some(&root)),
        follow: Follow::Unfollowed,
        at: Some(skewed as u32),
    };
    let skewed_at = DateTime::from_timestamp(skewed, 0).expect("skewed timestamp");
    while skewed_at
        > chrono::Utc::now()
            + chrono::Duration::seconds(crate::personal_read::MAX_FOLLOW_LEAD_SECONDS)
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(f.intent(retry_skewed.clone()).await, IntentOutcome::Applied);
    assert!(!f.changed(retry_skewed).await);
    assert_eq!(f.follows(0).await.0[0].1, Follow::Followed);
}

/// The choices read back, a thread with no reply included, in the order they
/// changed and from where the last read ended. A channel I left hides its
/// own.
///
/// Mutations: drop `state_set_at IS NOT NULL` from `follows_sql` → RED (the
/// reset is not reported); drop its membership join → RED (the left channel's).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_follows_read_back_without_a_reply() {
    let f = fixture().await;
    f.list().await;
    let first = f.post(&f.other, "no reply yet", 10).await;
    let second = f.post(&f.other, "nor here", 20).await;
    assert_eq!(f.follows(0).await.0, []);
    f.follow_at(&second, Follow::Unfollowed, 30).await;
    f.follow_at(&first, Follow::Followed, 40).await;
    assert!(!f.listed(&first).await, "the list needs a reply");
    let at = |at: u64| (f.base + at) as i64;
    let (follows, next) = f.follows(0).await;
    assert_eq!(
        follows,
        [
            (second.id.to_hex(), Follow::Unfollowed, at(30)),
            (first.id.to_hex(), Follow::Followed, at(40)),
        ]
    );
    // Nothing since; then only what changed, a reset included. A mark on a
    // thread never chosen is not a choice.
    assert_eq!(f.follows(next).await, (vec![], next));
    let read = f.post(&f.other, "only read", 50).await;
    f.mark_through(Some(&read), &read).await;
    f.follow_at(&second, Follow::Auto, 60).await;
    let (follows, last) = f.follows(next).await;
    assert_eq!(follows, [(second.id.to_hex(), Follow::Auto, at(60))]);
    // The position passes writes that are no choice, so they are walked once.
    f.mark_through(Some(&read), &read).await;
    let unread = f.post(&f.other, "read later", 70).await;
    f.mark_through(Some(&unread), &unread).await;
    let (follows, passed) = f.follows(last).await;
    assert_eq!((follows, passed > last), (vec![], true));

    // Pages, and a position no account of mine reached.
    let scope = || crate::Scope::User(f.community, f.me.public_key());
    let page = f.db.personal_thread_follows(scope(), 0, 1, None).await;
    let page = page.expect("page");
    assert_eq!((page.follows.len(), page.more), (1, true));
    let rest = f.follows(page.next).await.0;
    assert_eq!(rest.len(), 1);
    assert_ne!(rest[0].0, page.follows[0].root_id);
    let ahead =
        f.db.personal_thread_follows(scope(), i64::MAX, 1, None)
            .await;
    assert!(ahead.expect("page").reset);

    f.leave().await;
    assert_eq!(f.follows(0).await.0, []);
}

/// A complete `since` read covering threads reports `follow_changes` for the
/// sequence range `(after, next]`, flagging resets, threads with no replies,
/// and channel joins while staying `false` for channel reads and marks on
/// unchosen threads; pages, resets, and channel-only `since` reads omit it.
///
/// Mutations: omit `state_set_at IS NOT NULL` in `changed_sql` → RED (reset
/// reported false); drop `changed.joined` propagation → RED (rejoin reported
/// false); report `follow_changes` when `kinds` omits `thread` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_reports_follow_changes_range() {
    let f = fixture().await;
    f.quiet().await;
    let first = f.list().await;
    assert_eq!(first.follow_changes, None);
    let m0 = first.marker.expect("marker");
    let since_all = |marker| Query {
        select: Select::Since(marker),
        ..all()
    };

    // Channel-only `since` and `reset` omit `follow_changes`.
    let ch_only = f
        .read(&Query {
            kinds: vec![RowKind::Channel],
            select: Select::Since(m0),
        })
        .await;
    assert_eq!(ch_only.follow_changes, None);
    let reset = f
        .read(&since_all(Marker {
            seq: i64::MAX,
            micros: m0.micros,
        }))
        .await;
    assert!(reset.reset);
    assert_eq!(reset.follow_changes, None);

    // Channel read and mark on an unchosen thread move seq without changing follows.
    let root = f.post(&f.other, "no reply yet", 10).await;
    let unchosen = f.post(&f.other, "unchosen thread", 15).await;
    f.mark_through(None, &root).await;
    f.mark_through(Some(&unchosen), &unchosen).await;
    let p1 = f.read(&since_all(m0)).await;
    let m1 = p1.marker.expect("m1");
    assert_eq!(
        p1.follow_changes,
        Some(FollowChanges {
            after: m0.seq,
            next: m1.seq,
            changed: false,
        })
    );
    assert!(m1.seq > m0.seq);

    // Follow on a thread with no replies flips `changed` even with no thread row.
    assert!(f.follow_at(&root, Follow::Followed, 20).await);
    let p2 = f.read(&since_all(m1)).await;
    let m2 = p2.marker.expect("m2");
    assert!(!p2.rows.iter().any(|r| r.id == root.id.to_hex()));
    assert_eq!(
        p2.follow_changes,
        Some(FollowChanges {
            after: m1.seq,
            next: m2.seq,
            changed: true,
        })
    );

    // Reset to `auto` flips `changed` too.
    assert!(f.follow_at(&root, Follow::Auto, 30).await);
    let p3 = f.read(&since_all(m2)).await;
    let m3 = p3.marker.expect("m3");
    assert_eq!(
        p3.follow_changes,
        Some(FollowChanges {
            after: m2.seq,
            next: m3.seq,
            changed: true,
        })
    );

    // A later quiet window reports `after == m3.seq`, so a follows cursor stuck
    // at `m1.seq` sees `m1.seq < after` and does not skip `/me/follows`.
    let another = f.post(&f.other, "later", 40).await;
    f.mark_through(None, &another).await;
    let p4 = f.read(&since_all(m3)).await;
    let m4 = p4.marker.expect("m4");
    assert_eq!(
        p4.follow_changes,
        Some(FollowChanges {
            after: m3.seq,
            next: m4.seq,
            changed: false,
        })
    );
    assert!(m1.seq < m3.seq && m4.seq > m3.seq);

    // Rejoining a channel flags `changed` even with no new follow write.
    f.leave().await;
    f.db.add_member(
        crate::Scope::Channel(f.community, f.channel),
        &f.me.public_key().to_bytes(),
        buzz_core::channel::MemberRole::Member,
        None,
    )
    .await
    .expect("rejoin");
    let p5 = f.read(&since_all(m4)).await;
    assert_eq!(
        p5.follow_changes,
        Some(FollowChanges {
            after: m4.seq,
            next: p5.marker.expect("m5").seq,
            changed: true,
        })
    );
}

/// A follow no list would show is refused, not reported applied, and a
/// target that is itself a reply is refused for good, not retried forever.
///
/// Mutations: drop the membership check in `apply_one` → RED (applied); drop
/// `msg.unresolved` from `valid_target` → RED (applied to a reply).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_follow_is_refused_where_no_list_shows_it() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "topic", 10).await;
    let marker = Tag::parse(["e", &root.id.to_hex(), "", "reply"]).expect("tag");
    // Stored with no thread row, as before they existed.
    let reply = f.event(&f.other, 9, "a reply", 20, vec![marker]);
    f.store(&reply, f.channel, None).await;
    assert_eq!(
        f.follow(&reply, Follow::Followed).await,
        IntentOutcome::Blocked
    );
    f.leave().await;
    assert_eq!(
        f.follow(&root, Follow::Followed).await,
        IntentOutcome::Blocked
    );
    // Only a follow needs the membership: the channel is open.
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);
}

/// A followed thread I never took part in is checked for a stale row before
/// the threads I did, however many those are.
///
/// Mutation: rank the probe by `engaged_at` alone → RED (the stale preview).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_repair_checks_followed_threads_first() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "their topic", 10).await;
    let first = f.reply(&f.other, &root, "first", 20).await;
    f.reply(&f.other, &root, "second", 30).await;
    f.follow(&root, Follow::Followed).await;
    // The second reply's write was lost.
    sqlx::query(
        "UPDATE thread_heads SET activity_id = $3, activity_text = 'first', \
             activity_created_at = to_timestamp($4), seen_at = to_timestamp($4), \
             activity_at = $5 \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root.id.as_bytes().as_slice())
    .bind(first.id.as_bytes().as_slice())
    .bind(first.created_at.as_secs() as f64)
    .bind(f.received(&first).await)
    .execute(&f.pool)
    .await
    .expect("stale row");
    // As many engaged threads as one read checks, their rows in place.
    for sql in [
        "INSERT INTO personal_read_frontiers (community_id, actor, channel_id, root_id, engaged_at) \
         SELECT $1, $2, $3, sha256(n::text::bytea), now() FROM generate_series(1, 512) n",
        "INSERT INTO thread_heads (community_id, root_id, channel_id, seen_at, updated_at) \
         SELECT $1, sha256(n::text::bytea), $3, now(), now() FROM generate_series(1, 512) n \
         WHERE $2::bytea IS NOT NULL",
    ] {
        sqlx::query(sql)
            .bind(f.community.as_uuid())
            .bind(f.me.public_key().to_bytes().as_slice())
            .bind(f.channel)
            .execute(&f.pool)
            .await
            .expect("engaged threads");
    }
    assert_eq!(
        preview_text(&f.row(&root.id.to_hex()).await),
        Some("second")
    );
}

/// Leaving the list is reported to a `since` read: `auto` on a followed
/// thread the person never took part in removes it, and following or
/// unfollowing, which keep it listed, remove nothing. Mutation: test only
/// `muted` instead of `<> 'default'` in `removed_threads` → RED (following
/// the thread reports it removed).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_reports_a_followed_thread_leaving_the_list() {
    let f = fixture().await;
    f.list().await;
    let theirs = f.post(&f.other, "their topic", 10).await;
    f.reply(&f.other, &theirs, "thinking aloud", 20).await;
    let mut marker = f.list().await.marker.expect("marker");
    let removed = [Removed {
        kind: RowKind::Thread,
        id: theirs.id.to_hex(),
    }];
    for (follow, gone) in [
        (Follow::Followed, false),
        (Follow::Unfollowed, false),
        (Follow::Followed, false),
        (Follow::Auto, true),
    ] {
        assert_eq!(f.follow(&theirs, follow).await, IntentOutcome::Applied);
        let page = f
            .read(&Query {
                select: Select::Since(marker),
                ..all()
            })
            .await;
        let expected: &[Removed] = if gone { &removed } else { &[] };
        assert_eq!(page.removed, expected, "{follow:?}");
        marker = page.marker.expect("marker");
    }
    assert!(!f.listed(&theirs).await);
}

/// Unfollowed, a thread is listed and never unread, but a mention in it still
/// counts; `auto` hands a thread back to the engagement rule.
///
/// Mutation: store an unfollow as `default` → RED (the thread I posted in
/// turns unread on a reply).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_unfollowed_threads_wait_for_a_mention() {
    let f = fixture().await;
    f.list().await;
    let asked = f.post(&f.me, "my question", 10).await;
    f.reply(&f.other, &asked, "a reply", 20).await;
    assert!(f.row(&asked.id.to_hex()).await.unread);
    assert_eq!(
        f.follow(&asked, Follow::Unfollowed).await,
        IntentOutcome::Applied
    );
    let row = f.row(&asked.id.to_hex()).await;
    assert_eq!((row.unread, row.state, row.follow), (false, "muted", None));
    f.reply(&f.other, &asked, "another reply", 30).await;
    assert!(!f.row(&asked.id.to_hex()).await.unread);
    let ping = f.event(&f.other, 9, "ping", 40, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&asked, false))).await;
    assert!(!f.row(&asked.id.to_hex()).await.unread);
    assert_eq!(f.mention_ids(true).await, [(ping.id.to_hex(), true)]);

    // `auto`: the thread I posted in recently is unread again; one I never
    // took part in leaves the list.
    f.follow(&asked, Follow::Auto).await;
    let row = f.row(&asked.id.to_hex()).await;
    assert_eq!((row.unread, row.state, row.follow), (true, "default", None));
    let theirs = f.post(&f.other, "their topic", 50).await;
    f.reply(&f.other, &theirs, "thinking aloud", 60).await;
    f.follow(&theirs, Follow::Followed).await;
    assert!(f.listed(&theirs).await);
    f.follow(&theirs, Follow::Auto).await;
    assert!(!f.listed(&theirs).await);
}

impl Fixture {
    /// A thread's unread as a relay older than follows computes it: the
    /// expression in `threads_sql` before follows, verbatim but for its
    /// binds. NULL is what fails that relay's whole read.
    async fn unread_before_follows(&self, root: &Event) -> Option<bool> {
        sqlx::query_scalar(
            "SELECT f.state <> 'muted' AND (f.marked_unread
                OR (f.engaged_at >= now() - make_interval(secs => $4)
                    AND e.id IS NOT NULL AND h.activity_pubkey <> $2 AND h.activity_at >
                        GREATEST(COALESCE(f.through_timestamp, '-infinity'),
                            COALESCE(a.started_at, 'infinity'))))
             FROM personal_read_frontiers f
             JOIN personal_read_accounts a ON a.community_id = f.community_id
                AND a.actor = f.actor
             JOIN thread_heads h ON h.community_id = $1 AND h.root_id = f.root_id
             LEFT JOIN events e ON e.community_id = $1 AND e.created_at = h.activity_created_at
                AND e.id = h.activity_id AND e.deleted_at IS NULL
             WHERE f.community_id = $1 AND f.actor = $2 AND f.root_id = $3",
        )
        .bind(self.community.as_uuid())
        .bind(self.me.public_key().to_bytes().as_slice())
        .bind(root.id.as_bytes().as_slice())
        .bind(HORIZON_SECONDS as f64)
        .fetch_one(&self.pool)
        .await
        .expect("old unread")
    }

    async fn engaged_at(&self, root: &Event) -> Option<chrono::DateTime<chrono::Utc>> {
        sqlx::query_scalar(
            "SELECT engaged_at FROM personal_read_frontiers \
             WHERE community_id = $1 AND actor = $2 AND root_id = $3",
        )
        .bind(self.community.as_uuid())
        .bind(self.me.public_key().to_bytes().as_slice())
        .bind(root.id.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await
        .expect("engaged_at")
    }

    async fn carry(&self, root: &Event) -> IntentOutcome {
        self.intent(ReadIntent::CarryUnread {
            target: self.target(Some(root)),
        })
        .await
    }

    /// A DM between both people, as this fixture's channel.
    async fn in_a_dm(mut self) -> Self {
        let dm = self
            .db
            .create_channel(
                crate::Scope::Home(self.community),
                &format!("dm-{}", Uuid::new_v4().simple()),
                ChannelType::Dm,
                ChannelVisibility::Private,
                None,
                &self.other.public_key().to_bytes(),
                None,
            )
            .await
            .expect("create dm")
            .id;
        for member in [&self.me, &self.other] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey) \
                 VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
            )
            .bind(self.community.as_uuid())
            .bind(dm)
            .bind(member.public_key().to_bytes().as_slice())
            .execute(&self.pool)
            .await
            .expect("join dm");
        }
        self.channel = dm;
        self
    }
}

/// A relay older than follows reads a followed row: its unread is false, not
/// NULL, for a thread the person never took part in, so a rollback or a mixed
/// fleet doesn't fail their list. A real engagement time is kept, and the
/// older relay reads that thread as it did before the follow.
///
/// Mutations: drop the epoch fill → RED (NULL); let a follow overwrite a real
/// engagement time → RED (the time changes).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_relay_older_than_follows_reads_a_followed_thread() {
    let f = fixture().await;
    f.list().await;
    let theirs = f.post(&f.other, "their topic", 10).await;
    f.follow(&theirs, Follow::Followed).await;
    f.reply(&f.other, &theirs, "a reply after the follow", 20)
        .await;
    assert!(f.row(&theirs.id.to_hex()).await.unread, "this relay");
    assert_eq!(f.unread_before_follows(&theirs).await, Some(false));

    let mine = f.post(&f.me, "my question", 30).await;
    f.reply(&f.other, &mine, "an answer", 40).await;
    let engaged = f.engaged_at(&mine).await;
    assert!(engaged.is_some());
    f.follow(&mine, Follow::Followed).await;
    assert_eq!(f.engaged_at(&mine).await, engaged);
    assert_eq!(f.unread_before_follows(&mine).await, Some(true));
}

/// A follow leaves the NIP-RS carryover open, so a carried thread that is
/// followed stays unread as long as marks come after the carries. A mark sent
/// with the carried thread's follow clears the flag, and the first mark closes
/// the carryover for every thread not yet carried. A follow import
/// has to keep this order.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_follow_keeps_carried_unread() {
    let f = fixture().await;
    f.list().await;
    let carried = f.post(&f.other, "unread under NIP-RS", 10).await;
    f.reply(&f.other, &carried, "unseen", 20).await;
    let seen = f.post(&f.other, "read under NIP-RS", 30).await;
    let newest = f.reply(&f.other, &seen, "seen", 40).await;
    let late = f.post(&f.other, "carried by a slower device", 50).await;
    f.reply(&f.other, &late, "unseen too", 60).await;

    assert_eq!(f.carry(&carried).await, IntentOutcome::Applied);
    for root in [&carried, &seen] {
        assert_eq!(
            f.follow(root, Follow::Followed).await,
            IntentOutcome::Applied
        );
    }
    f.mark_through(Some(&seen), &newest).await;
    let unread = (
        f.row(&carried.id.to_hex()).await.unread,
        f.row(&seen.id.to_hex()).await.unread,
    );
    assert_eq!(unread, (true, false), "(carried, seen)");
    // The mark closed the carryover, which is why it waits for every carry:
    // a carry after it is applied and flags nothing.
    let late_carry = f.carry(&late).await;
    assert_eq!(
        (late_carry, f.listed(&late).await),
        (IntentOutcome::Applied, false)
    );

    // A mark with the carried thread's follow clears it.
    let g = fixture().await;
    g.list().await;
    let carried = g.post(&g.other, "unread under NIP-RS", 10).await;
    let unseen = g.reply(&g.other, &carried, "unseen", 20).await;
    g.carry(&carried).await;
    g.follow(&carried, Follow::Followed).await;
    g.mark_through(Some(&carried), &unseen).await;
    assert!(
        !g.row(&carried.id.to_hex()).await.unread,
        "the flag is lost"
    );
}

/// An unfollow of a thread in a DM is `invalid` and changes nothing: an
/// unfollow is stored as a mute, and NIP-RS says it never silences a DM. A
/// follow and `auto` stay valid there. Someone outside the DM is `blocked`
/// first, so the answer never tells them the DM exists.
///
/// Mutations: drop the DM check → RED (applied, and the thread stops being
/// unread); check for a DM before access → RED (the outsider gets `invalid`).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_dm_thread_cannot_be_unfollowed() {
    let f = fixture().await.in_a_dm().await;
    f.list().await;
    let asked = f.post(&f.me, "a question in our DM", 10).await;
    f.reply(&f.other, &asked, "an answer", 20).await;
    assert!(f.row(&asked.id.to_hex()).await.unread);
    assert_eq!(
        f.follow(&asked, Follow::Unfollowed).await,
        IntentOutcome::Invalid
    );
    let row = f.row(&asked.id.to_hex()).await;
    assert_eq!((row.unread, row.state), (true, "default"));
    for follow in [Follow::Followed, Follow::Auto] {
        assert_eq!(f.follow(&asked, follow).await, IntentOutcome::Applied);
    }
    let outsider = Keys::generate();
    let unfollow = ReadIntent::SetFollow {
        target: f.target(Some(&asked)),
        follow: Follow::Unfollowed,
        at: None,
    };
    let result =
        f.db.apply_personal_read_intent(
            crate::Scope::User(f.community, outsider.public_key()),
            &unfollow,
        )
        .await
        .expect("apply intent");
    assert_eq!(result.outcome, IntentOutcome::Blocked);
}

/// [`earns_attention_sql`](super::attention::earns_attention_sql) gives the
/// answer of [`buzz_core::attention::earns_attention`] for every tag shape.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_attention_sql_matches_the_rule() {
    let f = fixture().await;
    let shapes: [&[&[&str]]; 13] = [
        &[],
        &[&["audience", "details"]],
        &[&["audience"]],
        &[&["audience", "Agents"]],
        &[&["p", "agents"]],
        &[&["audience", "agents"]],
        &[&["t", "x"], &["audience", "agents", "extra"]],
        &[&["audience", "details"], &["audience", "agents"]],
        &[&["Audience", "agents"]],
        &[&["buzz:import-source", "slack:T01"]],
        &[&["buzz:import-source"]],
        &[&["t", "x"], &["buzz:import-source", "slack"]],
        &[&["Buzz:import-source", "slack"]],
    ];
    for (offset, shape) in shapes.into_iter().enumerate() {
        let tags = shape
            .iter()
            .map(|parts| Tag::parse(parts.iter().copied()).expect("tag"))
            .collect();
        let event = f.event(&f.other, 9, "shape", offset as u64, tags);
        f.store(&event, f.channel, None).await;
        let sql = format!(
            "SELECT {} FROM events WHERE community_id = $1 AND id = $2",
            super::attention::earns_attention_sql("tags")
        );
        let earns: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(f.community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(&f.pool)
            .await
            .expect("attention");
        assert_eq!(
            earns,
            buzz_core::attention::earns_attention(&event),
            "{shape:?}"
        );
    }
}

/// A cold cache with more live threads than one read checks for staleness
/// still lists every thread: each read builds the missing rows, not the same
/// most recently engaged ones again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_repair_reaches_every_thread_of_a_cold_cache() {
    const THREADS: usize = 600;
    let f = fixture().await;
    f.list().await;
    for n in 0..THREADS {
        let root = f.event(&f.other, 9, &format!("root {n}"), 10, vec![]);
        f.insert(&root, f.channel, None).await;
        let mine = f.event(&f.me, 9, &format!("mine {n}"), 20, vec![]);
        f.insert(&mine, f.channel, Some((&root, false))).await;
    }
    flush().await;
    // As for history older than the tables: no shared rows at all.
    f.forget().await;
    let built = || {
        let (pool, community) = (f.pool.clone(), f.community);
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM thread_heads WHERE community_id = $1 AND seen_at IS NOT NULL",
            )
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("count thread rows")
        }
    };
    assert_eq!(built().await, 0);
    // Each read rebuilds what its budget allows and the next continues. A
    // read that finds nothing missing leaves the count where it was, so a
    // read that picks the same threads again stops short of all of them.
    for _ in 0..20 {
        f.list().await;
        if built().await == THREADS as i64 {
            break;
        }
    }
    assert_eq!(built().await, THREADS as i64);
    // And the list shows them all.
    let mut threads = 0;
    let mut before = None;
    loop {
        let page = f
            .read(&Query {
                select: Select::Page {
                    before,
                    limit: MAX_LIMIT,
                },
                ..all()
            })
            .await;
        threads += page
            .rows
            .iter()
            .filter(|row| row.kind == RowKind::Thread)
            .count();
        before = page.next;
        if before.is_none() {
            break;
        }
    }
    assert_eq!(threads, THREADS);
}

/// Marking is bound to the timeline the anchor is in.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_mark_through_takes_only_an_anchor_of_its_timeline() {
    let f = fixture().await;
    let marker = f.list().await.marker.expect("marker");
    let root = f.post(&f.other, "root", 10).await;
    let reply = f.reply(&f.other, &root, "reply", 20).await;
    let broadcast = f.event(&f.other, 9, "also to channel", 30, vec![]);
    f.store(&broadcast, f.channel, Some((&root, true))).await;

    // A broadcast reply is the channel's newest top-level message.
    let row = f.conversation().await;
    assert_eq!(preview_text(&row), Some("also to channel"));
    assert_eq!(f.mark_through(None, &reply).await, IntentOutcome::Blocked);
    assert_eq!(
        f.mark_through(None, &broadcast).await,
        IntentOutcome::Applied
    );
    assert!(!f.conversation().await.unread);

    let elsewhere = f.post(&f.other, "another root", 40).await;
    assert_eq!(
        f.mark_through(Some(&elsewhere), &reply).await,
        IntentOutcome::Blocked
    );
    let invalid = ReadIntent::MarkThrough {
        target: f.target(None),
        message_id: "nope".into(),
    };
    assert_eq!(f.intent(invalid).await, IntentOutcome::Invalid);
    // Only the applied intent moved the person's counter.
    assert_eq!(f.list().await.marker.expect("marker").seq, marker.seq + 1);
}

/// Reading a broadcast reply in its thread reads the conversation it heads.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_broadcast_reply_read_in_its_thread_reads_the_conversation() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let broadcast = f.event(&f.other, 9, "also to channel", 30, vec![]);
    f.store(&broadcast, f.channel, Some((&root, true))).await;
    assert!(f.conversation().await.unread);
    let marker = f.list().await.marker.expect("marker");
    f.age().await;

    assert_eq!(
        f.mark_through(Some(&root), &broadcast).await,
        IntentOutcome::Applied
    );
    let row = f.conversation().await;
    assert!(!row.unread);
    // `since` reports the conversation the thread read changed.
    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let conversation = page
        .rows
        .iter()
        .find(|row| row.id == f.channel.to_string())
        .expect("conversation reported");
    assert!(!conversation.unread);

    // Mark unread from the reply in its thread brings it back.
    let unread_from = ReadIntent::MarkUnread {
        target: f.target(Some(&root)),
        message_id: Some(broadcast.id.to_hex()),
    };
    assert_eq!(f.intent(unread_from).await, IntentOutcome::Applied);
    assert!(f.conversation().await.unread);
    assert_eq!(
        f.mark_through(Some(&root), &broadcast).await,
        IntentOutcome::Applied
    );
    assert!(!f.conversation().await.unread);

    // A flag on the conversation still shows, and the next message is unread.
    let flag = ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: None,
    };
    assert_eq!(f.intent(flag).await, IntentOutcome::Applied);
    assert!(f.conversation().await.unread);
    assert_eq!(
        f.mark_through(None, &broadcast).await,
        IntentOutcome::Applied
    );
    f.post(&f.other, "next", 40).await;
    assert!(f.conversation().await.unread);
}

/// My own reply in a thread moves my position there without bumping my
/// counter. If that reads the conversation's broadcast head, `since` must
/// still report the conversation so rows and totals agree.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_my_reply_reads_a_broadcast_head_for_since() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let broadcast = f.event(&f.other, 9, "also to channel", 30, vec![]);
    f.store(&broadcast, f.channel, Some((&root, true))).await;
    let marker = f.list().await.marker.expect("marker");
    f.age().await;
    f.reply(&f.me, &root, "mine", 35).await;
    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let conversation = page
        .rows
        .iter()
        .find(|row| row.id == f.channel.to_string())
        .expect("conversation reported");
    assert!(!conversation.unread);
    assert_eq!(page.totals.expect("totals").channel, 0);
}

/// Pages walk the whole list once, in order, across kinds.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_pages_cover_every_row_once_in_order() {
    let f = fixture().await;
    f.list().await;
    let mut expected = Vec::new();
    let mut pings = Vec::new();
    for n in 0..3u64 {
        let root = f.post(&f.me, &format!("root {n}"), 10 + n * 10).await;
        let ping = f.event(&f.other, 9, "ping", 15 + n * 10, vec![f.tag_me()]);
        f.store(&ping, f.channel, Some((&root, false))).await;
        expected.push(vec![(RowKind::Thread, root.id.to_hex())]);
        pings.push(ping.id.to_hex());
    }
    let newest_thread = expected[2][0].1.clone();
    // The channel sorts by its preview, the last root: after that root's
    // thread, whose newest reply is later, and before the older ones.
    expected.insert(2, vec![(RowKind::Channel, f.channel.to_string())]);
    // A conversation with no message sorts by when it was created.
    let empty = f.channel().await;
    expected.push(vec![(RowKind::Channel, empty.to_string())]);
    expected.reverse();
    let expected: Vec<(RowKind, String)> = expected.into_iter().flatten().collect();

    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = f
            .read(&Query {
                select: Select::Page { before, limit: 2 },
                ..all()
            })
            .await;
        assert!(page.rows.len() <= 2);
        // Totals and the marker come with the first page only.
        assert_eq!(page.totals.is_some(), seen.is_empty());
        assert_eq!(page.marker.is_some(), seen.is_empty());
        seen.extend(page.rows.iter().map(|row| (row.kind, row.id.clone())));
        before = page.next;
        if before.is_none() {
            break;
        }
    }
    assert_eq!(seen, expected);

    // The mention feed pages on its own, newest first.
    pings.reverse();
    let first = f.mentions(None, 2, false).await;
    let ids = |page: &Page| -> Vec<String> { page.rows.iter().map(|row| row.id.clone()).collect() };
    assert_eq!(ids(&first), pings[..2]);
    let rest = f.mentions(first.next, 2, false).await;
    assert_eq!(ids(&rest), pings[2..]);
    assert!(rest.next.is_none());
    // A page scans a bounded run of my mentions. When none of a run can be
    // shown (here: mentions whose messages are gone), the page is empty and
    // still says where to continue, so paging reaches the ones beyond it.
    sqlx::query(
        "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
            channel_id, event_kind, received_at) \
         SELECT $1, $2, sha256(n::text::bytea), now(), $3, 9, now() + n * interval '1 microsecond' \
         FROM generate_series(1, $4) AS n",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_hex())
    .bind(f.channel)
    .bind(MENTION_SCAN)
    .execute(&f.pool)
    .await
    .expect("add unshowable mentions");
    let empty_page = f.mentions(None, 2, false).await;
    assert!(empty_page.rows.is_empty() && empty_page.next.is_some());
    assert_eq!(
        ids(&f.mentions(empty_page.next, 2, false).await),
        pings[..2]
    );

    // A kind filter pages the same way.
    let threads = f
        .read(&Query {
            kinds: vec![RowKind::Thread],
            ..all()
        })
        .await;
    assert_eq!(threads.rows.len(), 3);
    // Named rows, in list order.
    let named = f
        .read(&Query {
            select: Select::Ids {
                channels: vec![f.channel],
                roots: vec![hex::decode(&newest_thread)
                    .expect("hex")
                    .try_into()
                    .expect("id")],
            },
            ..all()
        })
        .await;
    let ids: Vec<&str> = named.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        [newest_thread.as_str(), f.channel.to_string().as_str()]
    );
    assert!(named.totals.is_none());
}

/// Mentions in the home, stored with either channel-less form, take no part
/// of a scan's budget: the unread total and the feed still reach the
/// channel mention behind a full scan of them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_mention_scans_skip_home_mentions() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let ping = f.event(&f.other, 9, "ping", 20, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&root, false))).await;
    for home in [None, Some(crate::HOME_CHANNEL_ID)] {
        sqlx::query(
            "INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                channel_id, event_kind, received_at) \
             SELECT $1, $2, sha256((n::text || $3::text)::bytea), now(), $4, 9, \
                now() + n * interval '1 microsecond' \
             FROM generate_series(1, $5) AS n",
        )
        .bind(f.community.as_uuid())
        .bind(f.me.public_key().to_hex())
        .bind(home.is_some().to_string())
        .bind(home)
        .bind(MENTION_SCAN)
        .execute(&f.pool)
        .await
        .expect("add home mentions");
    }
    let totals = f.list().await.totals.expect("totals");
    assert_eq!(totals.mention, 1);
    let feed = f.mentions(None, 2, false).await;
    let ids: Vec<&str> = feed.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, [ping.id.to_hex().as_str()]);
    assert!(feed.next.is_none());
}

/// A forced reset makes a `since` read from an older marker rebuild the list
/// exactly once: the fresh marker carries the reset's counter, so later reads,
/// however soon, are ordinary. A reset committed before a marker was taken
/// never reaches it, and an actor without one is never reset.
///
/// Mutation: compare the marker with `reset_seq` by time, or drop the check →
/// RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_forced_reset_rebuilds_the_list_once() {
    let f = fixture().await;
    f.post(&f.other, "first", 10).await;
    let since = |marker: Marker| Query {
        select: Select::Since(marker),
        ..all()
    };
    let (pool, community) = (f.pool.clone(), f.community);
    let force = |actors: Vec<Vec<u8>>| {
        let pool = pool.clone();
        async move {
            let mut tx = crate::begin_community_write_transaction(
                &pool,
                community,
                crate::observability::WriterOperation::EventWrite,
            )
            .await
            .expect("tx");
            super::force_reset(&mut tx, &actors)
                .await
                .expect("force reset");
            tx.commit().await.expect("commit");
        }
    };
    let me = f.me.public_key().to_bytes().to_vec();

    // No reset: an ordinary read.
    let marker = f.list().await.marker.expect("marker");
    assert!(!f.read(&since(marker)).await.reset);

    // A reset after the marker rebuilds once, then never again.
    force(vec![me.clone()]).await;
    assert!(
        f.read(&since(marker)).await.reset,
        "the older marker resets"
    );
    let fresh = f.list().await.marker.expect("fresh marker");
    assert!(fresh.seq > marker.seq);
    for _ in 0..3 {
        let page = f.read(&since(fresh)).await;
        assert!(!page.reset, "the fresh marker never resets again");
    }

    // Someone else's reset leaves my list alone.
    let other = f.other.public_key().to_bytes().to_vec();
    force(vec![other]).await;
    assert!(!f.read(&since(fresh)).await.reset);
}

/// A forced reset that races a person's first read is not lost: the read waits
/// for the reset's account row, so its marker is never older than the reset.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_forced_reset_is_not_lost_to_a_first_read() {
    let f = fixture().await;
    f.post(&f.other, "first", 10).await;
    let me = f.me.public_key().to_bytes().to_vec();
    let started: Option<Option<chrono::DateTime<chrono::Utc>>> = sqlx::query_scalar(
        "SELECT started_at FROM personal_read_accounts WHERE community_id=$1 AND actor=$2",
    )
    .bind(f.community.as_uuid())
    .bind(&me)
    .fetch_optional(&f.pool)
    .await
    .expect("account");
    assert!(started.flatten().is_none(), "I have not read the list yet");

    let mut tx = crate::begin_community_write_transaction(
        &f.pool,
        f.community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("tx");
    super::force_reset(&mut tx, &[me.clone(), me.clone()])
        .await
        .expect("force reset");
    let first = f.list();
    tokio::pin!(first);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut first)
            .await
            .is_err(),
        "the first read waits for the reset to commit"
    );
    tx.commit().await.expect("commit");
    let marker = first.await.marker.expect("marker");
    assert!(marker.seq >= 1, "the marker is taken after the reset");
    let since = Query {
        select: Select::Since(marker),
        ..all()
    };
    assert!(!f.read(&since).await.reset, "and it does not reset again");
}

/// A `since` read returns what changed after its marker, and what left.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_returns_changes_and_removals() {
    let f = fixture().await;
    let quiet = f.channel().await;
    let first = f.post(&f.other, "first", 10).await;
    let marker = f.list().await.marker.expect("marker");
    let since = |marker: Marker| Query {
        select: Select::Since(marker),
        ..all()
    };
    f.age().await;
    let page = f.read(&since(marker)).await;
    assert!(page.rows.is_empty() && page.removed.is_empty() && !page.reset);
    // Nothing changed, so nothing is counted again.
    assert!(page.totals.is_none() && page.marker.is_some());

    // A shared change: a new message.
    f.post(&f.other, "second", 20).await;
    let page = f.read(&since(marker)).await;
    let ids: Vec<&str> = page.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, [f.channel.to_string().as_str()]);
    assert!(page.rows[0].unread);
    assert_eq!(page.totals.expect("totals").channel, 1);
    let marker = page.marker.expect("marker");

    // A personal change: my own read intent, found by counter.
    f.age().await;
    assert_eq!(f.mark_through(None, &first).await, IntentOutcome::Applied);
    let page = f.read(&since(marker)).await;
    let ids: Vec<&str> = page.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, [f.channel.to_string().as_str()]);
    let marker = page.marker.expect("marker");
    f.age().await;
    assert_eq!(f.read(&since(marker)).await.rows.len(), 0);

    // My own post for agents only moves my read position past "second"
    // without a counter or a new preview; the conversation is still reported,
    // now read.
    f.age().await;
    let aside = f.event(
        &f.me,
        9,
        "aside",
        25,
        vec![Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&aside, f.channel, None).await;
    let page = f.read(&since(marker)).await;
    let ids: Vec<&str> = page.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, [f.channel.to_string().as_str()]);
    assert!(!page.rows[0].unread);
    assert_eq!(preview_text(&page.rows[0]), Some("second"));
    let marker = page.marker.expect("marker");

    // A reply inside a thread changes the thread's row, not the channel's.
    let root = f.post(&f.me, "my question", 30).await;
    let marker = f.read(&since(marker)).await.marker.expect("marker");
    f.age().await;
    f.reply(&f.other, &root, "an answer", 40).await;
    let page = f.read(&since(marker)).await;
    let ids: Vec<String> = page.rows.iter().map(|row| row.id.clone()).collect();
    assert_eq!(ids, [root.id.to_hex()]);
    let marker = page.marker.expect("marker");

    // A mention is not a row of the list. One that changes no row still
    // refreshes the totals: this one is for agents only, so it is not the
    // conversation's preview, and it earns no attention, so it counts
    // nothing.
    f.age().await;
    let ping = f.event(
        &f.other,
        9,
        "quiet ping",
        50,
        vec![f.tag_me(), Tag::parse(["audience", "agents"]).expect("tag")],
    );
    f.store(&ping, f.channel, None).await;
    let page = f.read(&since(marker)).await;
    assert!(page.rows.is_empty());
    assert_eq!(page.totals.expect("totals").mention, 0);
    let marker = page.marker.expect("marker");
    f.age().await;
    assert!(f.read(&since(marker)).await.totals.is_none());
    // A tag in a private channel I'm not in changes no total of mine, so
    // nothing is counted again.
    let closed =
        f.db.create_channel(
            crate::Scope::Home(f.community),
            &format!("closed-{}", Uuid::new_v4().simple()),
            ChannelType::Stream,
            ChannelVisibility::Private,
            None,
            &f.other.public_key().to_bytes(),
            None,
        )
        .await
        .expect("create channel")
        .id;
    let aside = f.event(&f.other, 9, "not for you", 55, vec![f.tag_me()]);
    f.store(&aside, closed, None).await;
    let page = f.read(&since(marker)).await;
    assert!(page.rows.is_empty() && page.removed.is_empty());
    assert!(page.totals.is_none(), "a tag outside my channels");
    // Nor does a reply, or a tag, in a channel of a type the list leaves out.
    let system =
        f.db.create_channel(
            crate::Scope::Home(f.community),
            &format!("system-{}", Uuid::new_v4().simple()),
            ChannelType::System,
            ChannelVisibility::Private,
            None,
            &f.other.public_key().to_bytes(),
            None,
        )
        .await
        .expect("create channel")
        .id;
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, sync_modified_at) \
         VALUES ($1, $2, $3, now() - interval '1 hour')",
    )
    .bind(f.community.as_uuid())
    .bind(system)
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("join system channel");
    let question = f.event(&f.me, 9, "for the system", 56, vec![]);
    f.store(&question, system, None).await;
    let aside = f.event(&f.other, 9, "noted", 57, vec![f.tag_me()]);
    f.store(&aside, system, Some((&question, false))).await;
    let page = f.read(&since(marker)).await;
    assert!(page.rows.is_empty() && page.removed.is_empty());
    assert!(page.totals.is_none(), "a tag in an unlisted channel type");
    f.age().await;
    // Marking the channel read reads the mention; the channel's row reports
    // it and the totals follow.
    assert_eq!(f.mark_through(None, &ping).await, IntentOutcome::Applied);
    let page = f.read(&since(marker)).await;
    assert!(page.rows.iter().all(|row| row.kind != RowKind::Mention));
    assert_eq!(page.totals.expect("totals").mention, 0);
    let marker = page.marker.expect("marker");

    // Joining a channel returns its row, however old its last message is,
    // rebuilt from history when it has no shared row.
    f.age().await;
    let joined = f.channel().await;
    let ancient = f.event(&f.other, 9, "long ago", 5, vec![]);
    f.store(&ancient, joined, None).await;
    sqlx::query("DELETE FROM channel_heads WHERE community_id = $1 AND channel_id = $2")
        .bind(f.community.as_uuid())
        .bind(joined)
        .execute(&f.pool)
        .await
        .expect("forget row");
    sqlx::query(
        "UPDATE channel_members SET sync_modified_at = clock_timestamp() \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(joined)
    .execute(&f.pool)
    .await
    .expect("join now");
    let page = f.read(&since(marker)).await;
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].channel_id, joined);
    assert_eq!(preview_text(&page.rows[0]), Some("long ago"));
    let marker = page.marker.expect("marker");
    f.age().await;

    // Leaving a channel removes its row.
    f.db.remove_member(
        crate::Scope::Channel(f.community, quiet),
        &f.me.public_key().to_bytes(),
        &f.me.public_key().to_bytes(),
    )
    .await
    .expect("leave");
    let page = f.read(&since(marker)).await;
    assert_eq!(
        page.removed,
        [Removed {
            kind: RowKind::Channel,
            id: quiet.to_string()
        }]
    );
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.channel_id != quiet));

    // Rejoining a channel returns its thread rows too: the client dropped
    // them when I left, and nothing else about them changed.
    let marker = f.read(&since(marker)).await.marker.expect("marker");
    f.age().await;
    f.db.remove_member(
        crate::Scope::Channel(f.community, f.channel),
        &f.me.public_key().to_bytes(),
        &f.me.public_key().to_bytes(),
    )
    .await
    .expect("leave");
    let page = f.read(&since(marker)).await;
    assert!(page
        .removed
        .iter()
        .any(|gone| gone.id == f.channel.to_string()));
    let marker = page.marker.expect("marker");
    f.age().await;
    sqlx::query(
        "UPDATE channel_members SET removed_at = NULL, sync_modified_at = clock_timestamp() \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("rejoin");
    let page = f.read(&since(marker)).await;
    let mut ids: Vec<String> = page.rows.iter().map(|row| row.id.clone()).collect();
    ids.sort();
    let mut expected = vec![f.channel.to_string(), root.id.to_hex()];
    expected.sort();
    assert_eq!(ids, expected);
    let marker = page.marker.expect("marker");

    // Deleting a channel removes its row for its members only: I left
    // `quiet` long ago and was told then.
    f.age().await;
    sqlx::query(
        "UPDATE channels SET deleted_at = clock_timestamp() \
         WHERE community_id = $1 AND id = ANY($2)",
    )
    .bind(f.community.as_uuid())
    .bind(vec![quiet, joined])
    .execute(&f.pool)
    .await
    .expect("delete channels");
    let page = f.read(&since(marker)).await;
    assert_eq!(
        page.removed,
        [Removed {
            kind: RowKind::Channel,
            id: joined.to_string()
        }]
    );
    let marker = page.marker.expect("marker");

    // A marker past the horizon, or from another counter, starts over.
    let old = Marker {
        seq: marker.seq,
        micros: marker.micros - (HORIZON_SECONDS + 60) * 1_000_000,
    };
    assert!(f.read(&since(old)).await.reset);
    let ahead = Marker {
        seq: marker.seq + 100,
        ..marker
    };
    assert!(f.read(&since(ahead)).await.reset);

    // More changed conversations than one read returns: a read of every kind
    // starts over, but one for threads only never looks at them.
    sqlx::query(
        "INSERT INTO channels (community_id, id, name, visibility, channel_type, created_by) \
         SELECT $1, gen_random_uuid(), 'bulk-' || g, 'open', 'stream', $2 \
         FROM generate_series(1, $3) g",
    )
    .bind(f.community.as_uuid())
    .bind(f.other.public_key().to_bytes().as_slice())
    .bind(MAX_SINCE_ROWS as i32 + 1)
    .execute(&f.pool)
    .await
    .expect("create channels");
    sqlx::query(
        "INSERT INTO channel_heads (community_id, channel_id, seen_at, updated_at) \
         SELECT community_id, id, now(), clock_timestamp() FROM channels \
         WHERE community_id = $1 AND name LIKE 'bulk-%'",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("change their rows");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, sync_modified_at) \
         SELECT community_id, id, $2, now() - interval '1 day' FROM channels \
         WHERE community_id = $1 AND name LIKE 'bulk-%'",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("join long ago");
    // A new database has no statistics, so the planner takes these thousand
    // memberships for one row and scans every channel once per membership.
    // A served database is analyzed; give this one the same.
    sqlx::query("ANALYZE channels, channel_members, channel_heads")
        .execute(&f.pool)
        .await
        .expect("analyze the bulk rows");
    assert!(f.read(&since(marker)).await.reset);
    let threads = f
        .read(&Query {
            kinds: vec![RowKind::Thread],
            select: Select::Since(marker),
        })
        .await;
    assert!(!threads.reset);
}

/// Shared rows are a cache: a read rebuilds what is missing or stale.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_read_rebuilds_missing_and_stale_rows() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let reply = f.reply(&f.other, &root, "reply", 20).await;
    let typo = f.post(&f.other, "typo", 30).await;
    let edit = f.event(
        &f.other,
        40003,
        "fixed",
        40,
        vec![Tag::parse(["e", &typo.id.to_hex()]).expect("tag")],
    );
    f.store(&edit, f.channel, None).await;
    let before = (f.conversation().await, f.row(&root.id.to_hex()).await);
    // The preview is the edited text of the message, still under its id.
    assert_eq!(preview_text(&before.0), Some("fixed"));
    assert_eq!(
        before.0.preview.as_ref().map(|p| p.id.clone()),
        Some(typo.id.to_hex())
    );

    // History older than the tables: the first read fills the same rows.
    f.forget().await;
    let after = (f.conversation().await, f.row(&root.id.to_hex()).await);
    assert_eq!(after, before);

    // A deleted edit is never shown; the row falls back to the edit before
    // it.
    let again = f.event(
        &f.other,
        40003,
        "fixed again",
        45,
        vec![Tag::parse(["e", &typo.id.to_hex()]).expect("tag")],
    );
    f.store(&again, f.channel, None).await;
    assert_eq!(preview_text(&f.conversation().await), Some("fixed again"));
    f.delete(&again).await;
    assert_eq!(preview_text(&f.conversation().await), Some("fixed"));

    // A head that reaches its row after its edit is installed with the edit.
    // Here the head's write stands in for one from another relay that ran
    // late, after the edit's upsert found no head to apply it to.
    sqlx::query(
        "UPDATE channel_heads SET head_id = NULL, head_created_at = NULL, \
            head_received_at = NULL, head_pubkey = NULL, head_text = NULL, \
            head_edit_at = NULL, head_edit_id = NULL \
         WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&f.pool)
    .await
    .expect("forget the head");
    let late = super::writer::LateWrite {
        head: Some((&typo, f.received(&typo).await)),
        ..Default::default()
    };
    super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
    assert_eq!(f.head_text().await.as_deref(), Some("fixed"));

    // A deleted message is never shown; the row falls back.
    f.delete(&typo).await;
    let row = f.conversation().await;
    assert_eq!(preview_text(&row), Some("root"));
    // Deleting a thread's only reply takes it off the list, and a `since`
    // read says so: nothing of mine changed, only the shared row.
    let marker = f.list().await.marker.expect("marker");
    f.delete(&reply).await;
    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert!(page.rows.iter().all(|row| row.kind != RowKind::Thread));
    assert!(page.removed.contains(&Removed {
        kind: RowKind::Thread,
        id: root.id.to_hex()
    }));
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.kind != RowKind::Thread));

    // A message stored while the writer was down is found by the next read.
    let lost = f.event(&f.other, 9, "lost update", 50, vec![]);
    f.store(&lost, f.channel, None).await;
    f.forget().await;
    assert_eq!(preview_text(&f.conversation().await), Some("lost update"));

    // An edit the writer dropped at its bound is found by the next read,
    // though no new message arrived.
    let late = f.event(
        &f.other,
        40003,
        "lost edit",
        55,
        vec![Tag::parse(["e", &lost.id.to_hex()]).expect("tag")],
    );
    set_writer_enabled(false);
    f.insert(&late, f.channel, None).await;
    set_writer_enabled(true);
    super::writer::drop_an_edit_for_test(
        &f.pool,
        f.community,
        f.channel,
        &late,
        *lost.id.as_bytes(),
    )
    .await;
    assert_eq!(preview_text(&f.conversation().await), Some("lost edit"));
}

/// Contributions dropped while the writer's queue is full mark their rows
/// unverified, the touched thread rows by primary key, in one run per
/// community per round however many were dropped.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_overflow_marks_rows_unverified_once_per_round() {
    let f = fixture().await;
    let root = f.post(&f.me, "root", 10).await;
    f.reply(&f.other, &root, "reply", 20).await;
    f.list().await;
    let verified = || async {
        let channel: Option<DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT seen_at FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(f.channel)
        .fetch_one(&f.pool)
        .await
        .expect("channel row");
        let thread: Option<DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT seen_at FROM thread_heads WHERE community_id = $1 AND root_id = $2",
        )
        .bind(f.community.as_uuid())
        .bind(root.id.as_bytes().as_slice())
        .fetch_one(&f.pool)
        .await
        .expect("thread row");
        (channel.is_some(), thread.is_some())
    };
    assert_eq!(verified().await, (true, true));

    let quiet = f.channel().await;
    let before = writer::distrusts_for_test();
    writer::overflow_for_test(&f.pool, f.community, f.channel, *root.id.as_bytes());
    writer::overflow_for_test(&f.pool, f.community, quiet, [7; 32]);
    flush().await;
    assert_eq!(verified().await, (false, false));
    assert_eq!(writer::distrusts_for_test() - before, 1);
}

/// A batch is written in chunks, each in its own transaction: a chunk held
/// up past the write's bound fails on its own, and the rest still land.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_write_chunk_held_up_leaves_the_others_written() {
    let f = fixture().await;
    let mut channels: Vec<Uuid> = (0..100).map(|_| Uuid::new_v4()).collect();
    channels.sort();
    // A reader holds the first chunk's rows: each waits out the write's lock
    // timeout, so the chunk runs past its bound.
    let held = &channels[..24];
    sqlx::query(
        "INSERT INTO channel_heads (community_id, channel_id, updated_at) \
         SELECT $1, unnest($2::uuid[]), clock_timestamp()",
    )
    .bind(f.community.as_uuid())
    .bind(held)
    .execute(&f.pool)
    .await
    .expect("rows to hold");
    let mut reader = f.pool.begin().await.expect("begin");
    sqlx::query(
        "SELECT 1 FROM channel_heads WHERE community_id = $1 AND channel_id = ANY($2) FOR UPDATE",
    )
    .bind(f.community.as_uuid())
    .bind(held)
    .execute(&mut *reader)
    .await
    .expect("hold rows");

    let mut failed = writer::write_community_for_test(&f.pool, f.community, &channels).await;
    reader.rollback().await.expect("release rows");
    failed.sort();
    assert_eq!(failed, channels[..64]);
    let written: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_heads WHERE community_id = $1 AND channel_id = ANY($2)",
    )
    .bind(f.community.as_uuid())
    .bind(&channels[64..])
    .fetch_one(&f.pool)
    .await
    .expect("count written");
    assert_eq!(written, 36);
}

/// A flush waits for a write that failed and is being retried, rather than
/// counting it done when its retry leaves the queue.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_flush_waits_for_retried_writes() {
    let f = fixture().await;
    f.post(&f.other, "first", 10).await;
    // A reader's rebuild holds the shared row, so the writer's attempts time
    // out on its lock and are retried.
    let mut holder = f.pool.begin().await.expect("begin holder");
    sqlx::query(
        "SELECT 1 FROM channel_heads WHERE community_id = $1 AND channel_id = $2 FOR UPDATE",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&mut *holder)
    .await
    .expect("hold the row");
    let held = f.event(&f.other, 9, "held", 20, vec![]);
    let (_, inserted) =
        f.db.insert_event_with_thread_metadata(
            crate::Scope::Channel(f.community, f.channel),
            &held,
            None,
        )
        .await
        .expect("store event");
    assert!(inserted);
    // Long enough for the first attempt to fail and its retry to start, short
    // of the attempts running out.
    assert!(!flush_pending(std::time::Duration::from_millis(900)).await);
    holder.rollback().await.expect("release the row");
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);
    let head: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT head_id FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("head");
    assert_eq!(head.as_deref(), Some(held.id.as_bytes().as_slice()));
}

/// With the writer off, as the relay runs while `/buzz/v1` is off, a stored
/// message leaves the shared row alone, and the next read rebuilds it.
/// nextest runs each test in its own process, so the switch reaches no other
/// test.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_writer_off_leaves_rows_to_the_next_read() {
    let f = fixture().await;
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);
    set_writer_enabled(false);
    let quiet = f.event(&f.other, 9, "while off", 10, vec![]);
    let (_, inserted) =
        f.db.insert_event_with_thread_metadata(
            crate::Scope::Channel(f.community, f.channel),
            &quiet,
            None,
        )
        .await
        .expect("store event");
    assert!(inserted);
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);
    let named: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_heads WHERE community_id = $1 AND head_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(quiet.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count rows");
    assert_eq!(named, 0);
    set_writer_enabled(true);
    assert_eq!(preview_text(&f.conversation().await), Some("while off"));
}

/// A process that never turns the writer on (`buzz-admin`, a tool) stores
/// messages without writing activity rows: the writer is off by default.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_writer_is_off_until_turned_on() {
    let f = unwritten_fixture().await;
    let quiet = f.event(&f.other, 9, "never on", 10, vec![]);
    let (_, inserted) =
        f.db.insert_event_with_thread_metadata(
            crate::Scope::Channel(f.community, f.channel),
            &quiet,
            None,
        )
        .await
        .expect("store event");
    assert!(inserted);
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);
    let rows: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM channel_heads WHERE community_id = $1) \
             + (SELECT count(*) FROM personal_read_frontiers WHERE community_id = $1)",
    )
    .bind(f.community.as_uuid())
    .fetch_one(&f.pool)
    .await
    .expect("count rows");
    assert_eq!(rows, 0);
}

/// A message signed in the same second as the head, whose hand-off to the
/// writer was lost, is found by the next read: its conversation shows it and
/// is unread again, and so is a thread's. Arrival, not signed time, decides
/// the head, so the check looks back over the ingest clock window.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_read_finds_a_lost_message_signed_in_the_heads_second() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let first = f.post(&f.other, "first", 20).await;
    let first_reply = f.reply(&f.other, &root, "first reply", 20).await;
    assert!(matches!(
        f.mark_through(None, &first).await,
        IntentOutcome::Applied
    ));
    assert!(matches!(
        f.mark_through(Some(&root), &first_reply).await,
        IntentOutcome::Applied
    ));
    assert!(!f.conversation().await.unread);
    assert!(!f.row(&root.id.to_hex()).await.unread);

    // The same second as the heads; the writer loses both hand-offs.
    set_writer_enabled(false);
    f.post(&f.other, "same second", 20).await;
    let late = f.reply(&f.other, &root, "same second reply", 20).await;
    set_writer_enabled(true);

    let conversation = f.conversation().await;
    assert_eq!(preview_text(&conversation), Some("same second"));
    assert!(conversation.unread);
    let thread = f.row(&root.id.to_hex()).await;
    assert_eq!(
        thread.preview.as_ref().map(|p| p.id.clone()),
        Some(late.id.to_hex())
    );
    assert!(thread.unread);

    // The rebuild clears the check: the next read finds nothing to repair.
    let mut conn = f.pool.acquire().await.expect("connection");
    let me = f.me.public_key().to_bytes();
    let channels = super::fill::wanting_channels(&mut conn, f.community, &me, None)
        .await
        .expect("wanting channels");
    let threads = super::fill::wanting_threads(&mut conn, f.community, &me, None)
        .await
        .expect("wanting threads");
    assert!(channels.is_empty() && threads.is_empty());
}

/// Every writer of the activity tables goes through community admission: once
/// a community's deletion has started (quiescing) or fenced it, the
/// background writer, its distrust pass and the on-read repair are all
/// refused and leave no row. An active community's writes land in both
/// tables.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_writers_are_refused_once_deletion_starts() {
    let (db, communities) = crate::test_support::admission_fixture().await;
    let keys = Keys::generate();
    let head = EventBuilder::new(Kind::Custom(9), "head")
        .sign_with_keys(&keys)
        .expect("sign head");
    let reply = EventBuilder::new(Kind::Custom(9), "reply")
        .sign_with_keys(&keys)
        .expect("sign reply");
    let root = *head.id.as_bytes();
    let rows = |community: CommunityId| {
        let pool = db.pool.clone();
        async move {
            let mut counts = Vec::new();
            for table in ["channel_heads", "thread_heads"] {
                let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT count(*) FROM {table} WHERE community_id = $1"
                )))
                .bind(community.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("count rows");
                counts.push(count);
            }
            counts
        }
    };
    let assert_fenced = |error: crate::DbError| {
        assert!(
            matches!(&error, crate::DbError::AccessDenied(message) if message.contains("write-fenced")),
            "expected application admission rejection, got {error:?}"
        );
    };

    for community in &communities[1..] {
        let channel = Uuid::new_v4();
        let (written, distrusted) =
            writer::admitted_writes_for_test(&db.pool, *community, channel, &head, &reply, root)
                .await;
        assert_fenced(written.expect_err("the writer's batch must be refused"));
        assert_fenced(distrusted.expect_err("the distrust pass must be refused"));
        assert_fenced(
            db.begin_repair_for_test(*community)
                .await
                .expect_err("the on-read repair must be refused"),
        );
        assert_eq!(rows(*community).await, [0, 0]);
    }

    let active = communities[0];
    let (written, distrusted) =
        writer::admitted_writes_for_test(&db.pool, active, Uuid::new_v4(), &head, &reply, root)
            .await;
    assert!(written.expect("active batch").is_empty(), "nothing failed");
    distrusted.expect("active distrust");
    db.begin_repair_for_test(active)
        .await
        .expect("active repair");
    assert_eq!(rows(active).await, [1, 1]);
}

/// Rows never cross communities or outlive membership.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_lists_only_current_memberships_of_one_community() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let ping = f.event(&f.other, 9, "ping", 20, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&root, false))).await;
    assert_eq!(f.list().await.rows.len(), 2);
    assert_eq!(f.mention_ids(false).await.len(), 1);

    let elsewhere =
        f.db.ensure_configured_community(
            crate::Scope::Fleet,
            &format!("activity-other-{}.local", Uuid::new_v4()),
        )
        .await
        .expect("create community")
        .id;
    let other =
        f.db.activity(
            elsewhere,
            &f.me.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &all(),
        )
        .await
        .expect("read other community");
    assert!(other.rows.is_empty());

    f.db.remove_member(
        crate::Scope::Channel(f.community, f.channel),
        &f.me.public_key().to_bytes(),
        &f.me.public_key().to_bytes(),
    )
    .await
    .expect("leave");
    let page = f.list().await;
    assert!(page.rows.is_empty());
    assert!(f.mention_ids(false).await.is_empty());
    assert_eq!(page.totals.expect("totals"), Totals::default());
    // Intents on a private channel I left are refused; an open one I can
    // still read keeps taking them.
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);
    sqlx::query("UPDATE channels SET visibility = 'private' WHERE id = $1")
        .bind(f.channel)
        .execute(&f.pool)
        .await
        .expect("make private");
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Blocked);
}

/// History stored before these tables existed: the operator's backfill script
/// and warm command put back what the relay would have written.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_backfill_restores_history_from_before_the_tables() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "root", 10).await;
    f.reply(&f.me, &root, "mine", 20).await;
    f.reply(&f.other, &root, "answer", 30).await;
    let ping = f.event(&f.other, 9, "ping", 40, vec![f.tag_me()]);
    f.store(&ping, f.channel, None).await;
    let before = (
        f.list().await.rows,
        f.mention_ids(false).await,
        f.read(&all()).await.totals,
    );
    assert!(before.0.iter().any(|row| row.kind == RowKind::Thread));
    assert_eq!(before.1.len(), 1);

    // As the rows were before migration 0118.
    f.forget().await;
    for sql in [
        "DELETE FROM personal_read_frontiers WHERE community_id = $1 AND root_id <> ''::bytea",
        "UPDATE event_mentions SET received_at = NULL, root_id = NULL WHERE community_id = $1",
    ] {
        sqlx::query(sql)
            .bind(f.community.as_uuid())
            .execute(&f.pool)
            .await
            .expect("age rows");
    }
    assert!(f.mention_ids(false).await.is_empty());

    let heads = |table: &'static str| {
        let (pool, community) = (f.pool.clone(), f.community);
        async move {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) FROM {table} WHERE community_id = $1 AND seen_at IS NOT NULL"
            )))
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("count rows")
        }
    };
    assert_eq!(
        (heads("channel_heads").await, heads("thread_heads").await),
        (0, 0)
    );
    let warmed = f.db.warm_activity(f.community).await.expect("warm");
    assert_eq!((warmed.channels, warmed.threads), (1, 1));
    assert_eq!(
        (heads("channel_heads").await, heads("thread_heads").await),
        (1, 1)
    );
    // Nothing left for a second run.
    let again = f.db.warm_activity(f.community).await.expect("warm again");
    assert_eq!(again, Warmed::default());

    // A client that read the list before the backfill learns of the thread
    // from `since`, though nothing in the thread changed.
    for (table, column) in [
        ("channel_heads", "updated_at"),
        ("thread_heads", "updated_at"),
        ("channel_members", "sync_modified_at"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column} = {column} - interval '1 hour' \
             WHERE community_id = $1"
        )))
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .expect("age rows");
    }
    let stale = f.list().await;
    assert!(stale.rows.iter().all(|row| row.kind != RowKind::Thread));
    let marker = stale.marker.expect("marker");

    // A reply in a channel whose row is gone since, its messages not yet
    // purged: the backfill skips it, so the validation must not count it.
    let gone = f.channel().await;
    let gone_root = f.event(&f.other, 9, "gone root", 50, vec![]);
    f.store(&gone_root, gone, None).await;
    let gone_reply = f.event(&f.me, 9, "gone reply", 51, vec![]);
    f.store(&gone_reply, gone, Some((&gone_root, false))).await;
    for table in [
        "personal_read_frontiers",
        "channel_heads",
        "thread_heads",
        "channel_members",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE community_id = $1 AND channel_id = $2"
        )))
        .bind(f.community.as_uuid())
        .bind(gone)
        .execute(&f.pool)
        .await
        .expect("forget the channel");
    }
    sqlx::query("DELETE FROM channels WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(gone)
        .execute(&f.pool)
        .await
        .expect("delete the channel");

    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/maintenance/backfill-activity.sql");
    // Twice: a rerun changes nothing and still validates.
    for _ in 0..2 {
        let output = tokio::process::Command::new("psql")
            .args(["-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1", "-f"])
            .arg(&script)
            .arg("--dbname")
            .arg(crate::test_support::database_url())
            .output()
            .await
            .expect("run psql");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The validation query: nothing left to fill.
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "0|0");
    }
    let changed = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert!(changed
        .rows
        .iter()
        .any(|row| row.kind == RowKind::Thread && row.id == root.id.to_hex()));

    let after = (
        f.list().await.rows,
        f.mention_ids(false).await,
        f.read(&all()).await.totals,
    );
    assert_eq!(after, before);
}

/// A thread in a channel deleted since is not rebuilt by a read: the repair
/// looks only at threads in channels the read lists.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_read_leaves_a_deleted_channels_threads_alone() {
    let mut f = fixture().await;
    let kept = f.channel;
    f.channel = f.channel().await;
    let root = f.post(&f.other, "root", 10).await;
    f.reply(&f.me, &root, "mine", 20).await;
    assert_eq!(f.row(&root.id.to_hex()).await.kind, RowKind::Thread);
    sqlx::query("UPDATE channels SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(f.channel)
        .execute(&f.pool)
        .await
        .expect("delete the channel");
    sqlx::query("DELETE FROM thread_heads WHERE community_id = $1 AND root_id = $2")
        .bind(f.community.as_uuid())
        .bind(root.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("drop the thread row");
    f.channel = kept;
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.id != root.id.to_hex()));
    let rebuilt: i64 =
        sqlx::query_scalar("SELECT count(*) FROM thread_heads WHERE community_id = $1")
            .bind(f.community.as_uuid())
            .fetch_one(&f.pool)
            .await
            .expect("count rows");
    assert_eq!(rebuilt, 0);
}

/// A `since` read says nothing more about a conversation the person left, or
/// one that was deleted, or its threads: that was reported once, and its
/// threads went with it. A new reply or post there is not a change to count,
/// and deleting its replies is not a thread to remove.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_skips_threads_of_left_and_deleted_channels() {
    let mut f = fixture().await;
    for (leave, at) in [(true, 10), (false, 50)] {
        f.channel = f.channel().await;
        let root = f.post(&f.me, "my question", at).await;
        let first = f.reply(&f.other, &root, "an answer", at + 10).await;
        assert_eq!(f.row(&root.id.to_hex()).await.kind, RowKind::Thread);
        if leave {
            f.db.remove_member(
                crate::Scope::Channel(f.community, f.channel),
                &f.me.public_key().to_bytes(),
                &f.me.public_key().to_bytes(),
            )
            .await
            .expect("leave");
        } else {
            sqlx::query(
                "UPDATE channels SET deleted_at = now() - interval '1 hour' \
                 WHERE community_id = $1 AND id = $2",
            )
            .bind(f.community.as_uuid())
            .bind(f.channel)
            .execute(&f.pool)
            .await
            .expect("delete the channel");
        }
        let since = |marker: Marker| Query {
            select: Select::Since(marker),
            ..all()
        };
        let marker = f.list().await.marker.expect("marker");
        f.age().await;

        let second = f.reply(&f.other, &root, "another answer", at + 20).await;
        f.post(&f.other, "a new post", at + 25).await;
        let page = f.read(&since(marker)).await;
        assert!(page.rows.is_empty() && page.removed.is_empty(), "{page:?}");
        assert!(
            page.totals.is_none(),
            "a reply or post in a channel I'm not in"
        );
        let marker = page.marker.expect("marker");

        f.age().await;
        f.delete(&first).await;
        f.delete(&second).await;
        // Someone still in the conversation reads it, which clears the
        // thread's last activity.
        f.db.repair_activity(
            f.community,
            &super::fill::Wanting {
                threads: vec![(f.channel, root.id.as_bytes().to_vec())],
                ..Default::default()
            },
        )
        .await;
        let page = f.read(&since(marker)).await;
        assert!(page.rows.is_empty() && page.removed.is_empty(), "{page:?}");
        assert!(page.totals.is_none(), "a deletion in a channel I'm not in");
    }
}

/// A write that reaches the writer after its message was erased brings no
/// preview back. User deletion clears the previews of the messages it
/// erases, so a late write from another relay, still queued or retrying,
/// must not restore their text or author, or leave a row that the
/// deletion's own check finds.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_late_write_restores_no_erased_preview() {
    let f = fixture().await;
    let root = f.post(&f.me, "my question", 10).await;
    let reply = f.reply(&f.other, &root, "their secret answer", 20).await;
    let head = f.post(&f.other, "their secret post", 30).await;
    let edit = f.event(
        &f.other,
        40003,
        "their secret edit",
        40,
        vec![Tag::parse(["e", &head.id.to_hex()]).expect("tag")],
    );
    f.store(&edit, f.channel, None).await;
    let late = super::writer::LateWrite {
        head: Some((&head, f.received(&head).await)),
        other: None,
        edit: Some((&edit, *head.id.as_bytes())),
        reply: Some((*root.id.as_bytes(), &reply, f.received(&reply).await)),
    };

    f.erase(&[&head, &edit], &[&reply]).await;
    super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
    let remains: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM channel_heads WHERE community_id = $1 \
                AND (head_pubkey = $2 OR head_text LIKE '%secret%')) \
            OR EXISTS(SELECT 1 FROM thread_heads WHERE community_id = $1 \
                AND (activity_pubkey = $2 OR activity_text LIKE '%secret%'))",
    )
    .bind(f.community.as_uuid())
    .bind(f.other.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("look for their previews");
    assert!(!remains, "a late write brought an erased preview back");
    assert_eq!(preview_text(&f.conversation().await), Some("my question"));
}

/// A deleted edit is never shown, and a late write of it changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_late_write_applies_no_deleted_edit() {
    let f = fixture().await;
    let kept = f.post(&f.other, "kept", 50).await;
    let fix = f.event(
        &f.other,
        40003,
        "deleted fix",
        60,
        vec![Tag::parse(["e", &kept.id.to_hex()]).expect("tag")],
    );
    f.store(&fix, f.channel, None).await;
    f.delete(&fix).await;
    assert_eq!(preview_text(&f.conversation().await), Some("kept"));
    let late = super::writer::LateWrite {
        edit: Some((&fix, *kept.id.as_bytes())),
        ..Default::default()
    };
    super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
    assert_eq!(f.head_text().await.as_deref(), Some("kept"));
}

/// A read whose check for rows behind the log passes its statement timeout
/// serves the rows as stored instead of failing, and still shows no deleted
/// edit; one whose check fails as a bug would fails; either way, what the
/// check found before it stopped is rebuilt.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_read_serves_stored_rows_when_the_freshness_check_times_out() {
    let f = fixture().await;
    f.list().await;
    let kept = f.post(&f.other, "kept", 50).await;
    let fix = f.event(
        &f.other,
        40003,
        "deleted fix",
        60,
        vec![Tag::parse(["e", &kept.id.to_hex()]).expect("tag")],
    );
    f.store(&fix, f.channel, None).await;
    assert_eq!(preview_text(&f.conversation().await), Some("deleted fix"));
    // The edit is deleted behind the row's back: the row still holds its
    // text, as when the deletion's upkeep has not reached it yet.
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(fix.id.as_bytes().as_slice())
        .execute(&f.pool)
        .await
        .expect("delete the edit");
    assert_eq!(f.head_text().await.as_deref(), Some("deleted fix"));

    use super::test_hooks::{set_freshness, Freshness, Query};
    set_freshness(f.community, Some(Freshness::Stalls(Query::Channels)));
    let row = f.conversation().await;
    assert_eq!(row.preview, None, "a deleted edit's text was shown");
    assert!(
        row.unread,
        "the message under the deleted edit still counts"
    );
    assert_eq!(f.head_text().await.as_deref(), Some("deleted fix"));
    // A missing row is served as stored too: the conversation, no preview.
    f.forget().await;
    assert_eq!(f.conversation().await.preview, None);

    // A check that stops at its second query still rebuilds the channels its
    // first one found.
    set_freshness(f.community, Some(Freshness::Stalls(Query::Threads)));
    assert_eq!(preview_text(&f.conversation().await), Some("kept"));

    // A check that fails as a bug would fails the read: it is not hidden
    // behind stale rows.
    set_freshness(f.community, Some(Freshness::Breaks(Query::Channels)));
    let broken =
        f.db.activity(
            f.community,
            &f.me.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &all(),
        )
        .await;
    assert!(
        matches!(broken, Err(crate::DbError::InvalidData(_))),
        "{broken:?}"
    );

    // One that fails at its second query still rebuilds what the first
    // found before failing.
    f.forget().await;
    set_freshness(f.community, Some(Freshness::Breaks(Query::Threads)));
    let broken =
        f.db.activity(
            f.community,
            &f.me.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &all(),
        )
        .await;
    assert!(
        matches!(broken, Err(crate::DbError::InvalidData(_))),
        "{broken:?}"
    );
    assert_eq!(f.head_text().await.as_deref(), Some("kept"));

    set_freshness(f.community, None);
    assert_eq!(preview_text(&f.conversation().await), Some("kept"));
}

/// Reading one message on one device holds on every device: a mention read
/// on its own stops being unread without reading the rest of its timeline.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_one_mention_reads_on_its_own() {
    let f = fixture().await;
    f.list().await;
    let shout = f.event(&f.other, 9, "hey you", 20, vec![f.tag_me()]);
    f.store(&shout, f.channel, None).await;
    let later = f.post(&f.other, "later", 30).await;
    assert!(f.conversation().await.unread);
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);

    f.quiet().await;
    let marker = f.list().await.marker.expect("marker");

    let mark_read = |root: Option<&Event>, message: &Event| ReadIntent::MarkRead {
        target: f.target(root),
        message_id: message.id.to_hex(),
    };
    // Reading the mention by itself leaves the rest of the channel unread.
    assert_eq!(
        f.intent(mark_read(None, &shout)).await,
        IntentOutcome::Applied
    );
    assert!(f.mention_ids(true).await.is_empty());
    assert_eq!(f.mention_ids(false).await, [(shout.id.to_hex(), false)]);
    assert!(f.conversation().await.unread);
    assert_eq!(f.list().await.totals.expect("totals").mention, 0);
    // Another device learns of it from `since`, with fresh totals, through
    // the person's counter alone: the shared rows are quiet.
    let changed = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert_eq!(changed.totals.expect("totals").mention, 0);
    assert!(changed
        .rows
        .iter()
        .any(|row| row.id == f.channel.to_string()));
    // A message that does not tag me has nothing of its own to read.
    assert_eq!(
        f.intent(mark_read(None, &later)).await,
        IntentOutcome::Applied
    );
    assert!(f.conversation().await.unread);

    // Operands are checked.
    let bad = ReadIntent::MarkRead {
        target: f.target(None),
        message_id: "not hex".into(),
    };
    assert_eq!(f.intent(bad).await, IntentOutcome::Invalid);
    let bad = ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: Some("ab".repeat(32)),
    };
    assert_eq!(f.intent(bad).await, IntentOutcome::Blocked);
}

/// A `since` read that found a change names the unread mentions, exactly those
/// the feed shows unread, so an open feed is not read again. Mutations, each
/// RED: leave out those the totals leave out, or name them only when the read
/// counts.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_names_the_unread_mentions() {
    let f = fixture().await;
    f.list().await;
    let target = |channel: Uuid, root: Option<&Event>| ReadTarget {
        channel_id: channel,
        root_id: root.map(|root| root.id.to_hex()),
    };
    let through = |target: ReadTarget, message: &Event| ReadIntent::MarkThrough {
        target,
        message_id: message.id.to_hex(),
    };
    let read = |target: ReadTarget, message: &Event| ReadIntent::MarkRead {
        target,
        message_id: message.id.to_hex(),
    };
    let unread_from = |target: ReadTarget, message: &Event| ReadIntent::MarkUnread {
        target,
        message_id: Some(message.id.to_hex()),
    };
    // Age every stamp out of the commit-skew window, then take a marker. The
    // messages age with their mentions, so "unread from here" still finds them.
    let marker = async || {
        f.age().await;
        sqlx::query(
            "UPDATE events SET received_at = received_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .expect("age messages");
        f.list().await.marker.expect("marker")
    };
    let since = async |marker: Marker, kinds: &[RowKind]| {
        let query = Query {
            kinds: kinds.to_vec(),
            select: Select::Since(marker),
        };
        let page = f.read(&query).await;
        if let Some(unread) = &page.unread_mentions {
            let feed: Vec<String> = f.mention_ids(true).await.into_iter().map(|m| m.0).collect();
            assert_eq!(unread.ids, feed, "as the feed shows them");
        }
        page
    };
    let named = |page: Page| page.unread_mentions.expect("a change names them").ids;
    let after = async |intent: ReadIntent| {
        let marker = marker().await;
        assert!(f.changed(intent).await);
        named(since(marker, &RowKind::LIST).await)
    };
    let ids = |events: &[&Event]| -> Vec<String> {
        events.iter().map(|event| event.id.to_hex()).collect()
    };

    assert!(f.list().await.unread_mentions.is_none(), "`since` only");
    let start = marker().await;
    let shout = f.event(&f.other, 9, "hey you", 20, vec![f.tag_me()]);
    f.store(&shout, f.channel, None).await;
    let page = since(start, &RowKind::LIST).await;
    let reach = page.unread_mentions.as_ref().expect("list").after;
    assert_eq!(named(page), ids(&[&shout]));
    let started: DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT started_at FROM personal_read_accounts WHERE community_id = $1 AND actor = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("account start");
    assert_eq!(reach, started.timestamp(), "it reaches the account's start");
    let start = marker().await;
    let idle = since(start, &RowKind::LIST).await;
    assert!(idle.unread_mentions.is_none(), "idle");

    let home = || target(f.channel, None);
    let elsewhere = f.channel().await;
    let noise = f.event(&f.other, 9, "noise", 30, vec![]);
    f.store(&noise, elsewhere, None).await;
    let unread = after(through(target(elsewhere, None), &noise)).await;
    assert_eq!(unread, ids(&[&shout]), "a read elsewhere");
    assert!(after(read(home(), &shout)).await.is_empty(), "on its own");
    assert_eq!(after(unread_from(home(), &shout)).await, ids(&[&shout]));
    assert!(after(through(home(), &shout)).await.is_empty(), "channel");

    // A read of threads alone counts nothing for a channel's change, and
    // still names its mention.
    let start = marker().await;
    assert!(f.changed(unread_from(home(), &shout)).await);
    let page = since(start, &[RowKind::Thread]).await;
    assert!(page.totals.is_none());
    assert_eq!(named(page), ids(&[&shout]));

    // My own post reads the channel without moving my counter, once it is no
    // longer marked unread.
    assert!(f.changed(through(home(), &shout)).await);
    let again = f.event(&f.other, 9, "you again", 35, vec![f.tag_me()]);
    f.store(&again, f.channel, None).await;
    assert_eq!(f.mention_ids(true).await.len(), 1);
    let start = marker().await;
    f.post(&f.me, "on it", 40).await;
    assert!(named(since(start, &RowKind::LIST).await).is_empty());
    assert!(named(since(start, &[RowKind::Thread]).await).is_empty());

    // The totals leave out an archived channel and a hidden DM. The feed
    // still shows their mentions unread, so they are still named.
    let archived = f.channel().await;
    let hidden = f.channel().await;
    sqlx::query("UPDATE channels SET channel_type = 'dm' WHERE community_id = $1 AND id = $2")
        .bind(f.community.as_uuid())
        .bind(hidden)
        .execute(&f.pool)
        .await
        .expect("make it a DM");
    let old = f.event(&f.other, 9, "before the archive", 50, vec![f.tag_me()]);
    f.store(&old, archived, None).await;
    let aside = f.event(&f.other, 9, "between us", 60, vec![f.tag_me()]);
    f.store(&aside, hidden, None).await;
    let start = marker().await;
    f.db.archive_channel(crate::Scope::Channel(f.community, archived))
        .await
        .expect("archive channel");
    f.db.hide_dm(
        crate::Scope::Channel(f.community, hidden),
        &f.me.public_key().to_bytes(),
    )
    .await
    .expect("hide dm");
    let page = since(start, &RowKind::LIST).await;
    assert_eq!(page.totals.expect("totals").mention, 0);
    let unread = page.unread_mentions.as_ref().expect("list");
    assert_eq!(unread.channels, [hidden, archived].into());
    assert_eq!(named(page), ids(&[&aside, &old]));
    let unread = after(read(target(archived, None), &old)).await;
    assert_eq!(unread, ids(&[&aside]), "read in the archived channel");

    // Starting over names none: the client reads its open feed again.
    let page = since(Marker { seq: 0, micros: 0 }, &RowKind::LIST).await;
    assert!(page.reset && page.unread_mentions.is_none());
}

/// The unread mentions a `since` read names stop at a cap and at the scan's
/// bound, and `after` says where, so a client does not take the older ones it
/// did not name for read. Mutations, each RED: report the floor at either
/// bound.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_since_says_how_far_back_its_unread_mentions_reach() {
    let f = fixture().await;
    let marker = f.list().await.marker.expect("marker");
    let model = f.post(&f.other, "model", 10).await;
    sqlx::query(
        "UPDATE personal_read_accounts SET started_at = now() - interval '1 day' \
         WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("start earlier");
    // One unread mention a second, newest first.
    let most = MAX_UNREAD_MENTIONS as i64;
    let arrivals: Vec<(Vec<u8>, DateTime<chrono::Utc>)> = sqlx::query_as(
        "WITH added AS ( \
            INSERT INTO events (community_id, id, pubkey, created_at, kind, tags, content, sig, \
                received_at, channel_id) \
            SELECT e.community_id, sha256(n::text::bytea), e.pubkey, \
                now() - n * interval '1 second', e.kind, e.tags, e.content, e.sig, \
                now() - n * interval '1 second', e.channel_id \
            FROM events e, generate_series(1, $4) AS n WHERE e.community_id = $1 AND e.id = $3 \
            RETURNING id, created_at, channel_id, received_at), \
         tagged AS ( \
            INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                channel_id, event_kind, received_at) \
            SELECT $1, $2, id, created_at, channel_id, 9, received_at FROM added) \
         SELECT id, received_at FROM added ORDER BY received_at DESC",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_hex())
    .bind(model.id.as_bytes().as_slice())
    .bind(most + 100)
    .fetch_all(&f.pool)
    .await
    .expect("add mentions");
    let since = async || {
        let query = Query {
            select: Select::Since(marker),
            ..all()
        };
        f.read(&query).await
    };
    let page = since().await;
    assert_eq!(page.totals.expect("totals").mention, MAX_MENTIONS);
    let unread = page.unread_mentions.expect("list");
    let newest = &arrivals[..MAX_UNREAD_MENTIONS];
    let ids: Vec<String> = newest.iter().map(|(id, _)| hex::encode(id)).collect();
    assert_eq!(unread.ids, ids);
    assert_eq!(unread.after, newest[newest.len() - 1].1.timestamp());

    // A full scan of newer mentions that cannot be shown hides them all.
    let oldest: DateTime<chrono::Utc> = sqlx::query_scalar(
        "WITH added AS ( \
            INSERT INTO event_mentions (community_id, pubkey_hex, event_id, event_created_at, \
                channel_id, event_kind, received_at) \
            SELECT $1, $2, sha256(('gone' || n)::bytea), now(), $3, 9, \
                now() + n * interval '1 millisecond' \
            FROM generate_series(1, $4) AS n RETURNING received_at) \
         SELECT min(received_at) FROM added",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_hex())
    .bind(f.channel)
    .bind(MENTION_SCAN)
    .fetch_one(&f.pool)
    .await
    .expect("add unshowable mentions");
    let unread = since().await.unread_mentions.expect("list");
    assert!(unread.ids.is_empty());
    assert_eq!(unread.after, oldest.timestamp());
}

/// Marking a message unread brings it and everything after it back on every
/// device, never reading what came before it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_unread_from_here_brings_back_a_message_and_what_follows() {
    let f = fixture().await;
    f.list().await;
    let shout = f.event(&f.other, 9, "hey you", 20, vec![f.tag_me()]);
    f.store(&shout, f.channel, None).await;
    let later = f.post(&f.other, "later", 30).await;
    assert!(f.conversation().await.unread);
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);

    let unread_from = |message: &Event| ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: Some(message.id.to_hex()),
    };
    // Marking a later message unread only moves back: the earlier mention
    // stays unread.
    assert_eq!(f.intent(unread_from(&later)).await, IntentOutcome::Applied);
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);

    // The mention read on its own, then the whole channel read through.
    let read_shout = ReadIntent::MarkRead {
        target: f.target(None),
        message_id: shout.id.to_hex(),
    };
    assert_eq!(f.intent(read_shout).await, IntentOutcome::Applied);
    assert_eq!(f.mark_through(None, &later).await, IntentOutcome::Applied);
    assert!(!f.conversation().await.unread);

    // Mark unread from the mention: it and everything after it is unread
    // again, though the position had passed both.
    assert_eq!(f.intent(unread_from(&shout)).await, IntentOutcome::Applied);
    assert!(f.conversation().await.unread);
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);
    assert_eq!(f.list().await.totals.expect("totals").mention, 1);
    // My own post, whose write lands after the rewind, leaves it standing.
    f.post(&f.me, "while rewound", 35).await;
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);
    // Reading through clears it all.
    assert_eq!(f.mark_through(None, &later).await, IntentOutcome::Applied);
    assert!(!f.conversation().await.unread);
    assert!(f.mention_ids(true).await.is_empty());
    // Mark unread from the last message flags the row even with my own
    // post on top.
    f.post(&f.me, "mine", 40).await;
    assert_eq!(f.intent(unread_from(&later)).await, IntentOutcome::Applied);
    assert!(f.conversation().await.unread);
}

/// A mention in a thread is read with the thread as its target, whether or
/// not the thread is still on the person's list.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_thread_mention_is_read_with_its_thread() {
    let f = fixture().await;
    f.list().await;
    let mark_read = |root: Option<&Event>, message: &Event| ReadIntent::MarkRead {
        target: f.target(root),
        message_id: message.id.to_hex(),
    };
    let root = f.post(&f.me, "my root", 50).await;
    // A mention in a thread is read with the thread as its target; the
    // thread's own position does not move.
    let tagged = f.event(
        &f.other,
        9,
        "reply for you",
        60,
        vec![
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).expect("tag"),
            f.tag_me(),
        ],
    );
    f.store(&tagged, f.channel, Some((&root, false))).await;
    f.reply(&f.other, &root, "after it", 70).await;
    assert_eq!(
        f.intent(mark_read(None, &tagged)).await,
        IntentOutcome::Blocked,
        "a reply is not a message of the channel timeline"
    );
    assert_eq!(
        f.intent(mark_read(Some(&root), &tagged)).await,
        IntentOutcome::Applied
    );
    assert!(f.mention_ids(true).await.is_empty());
    assert!(f.row(&root.id.to_hex()).await.unread);

    // A mention in a thread no longer on my list (the tag pulled me in, but
    // longer ago than the list reaches back) is read with the thread as its
    // target too: another device learns of it through the conversation, and
    // never sees a thread it did not list removed.
    let theirs = f.post(&f.other, "their root", 72).await;
    let aside = f.event(
        &f.other,
        9,
        "you might like this",
        74,
        vec![
            Tag::parse(["e", &theirs.id.to_hex(), "", "root"]).expect("tag"),
            f.tag_me(),
        ],
    );
    f.store(&aside, f.channel, Some((&theirs, false))).await;
    sqlx::query(
        "UPDATE personal_read_frontiers SET engaged_at = now() - make_interval(secs => $4) \
         WHERE community_id = $1 AND actor = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(theirs.id.as_bytes().as_slice())
    .bind((HORIZON_SECONDS + 60) as f64)
    .execute(&f.pool)
    .await
    .expect("age my part in it");
    f.quiet().await;
    let marker = f.list().await.marker.expect("marker");
    assert_eq!(f.mention_ids(true).await, [(aside.id.to_hex(), true)]);
    assert_eq!(
        f.intent(mark_read(Some(&theirs), &aside)).await,
        IntentOutcome::Applied
    );
    assert!(f.mention_ids(true).await.is_empty());
    let changed = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert!(changed.removed.is_empty(), "{:?}", changed.removed);
    assert!(changed
        .rows
        .iter()
        .any(|row| row.id == f.channel.to_string()));
    let unread = changed.unread_mentions.expect("list");
    assert!(unread.ids.is_empty(), "read: {unread:?}");
    let stamped: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND actor = $2 AND root_id = $3 AND seq > 0",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(theirs.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("thread row");
    assert_eq!(stamped, 0, "the thread row is not stamped");
}

/// Mark unread from here unreads every mention its context can read on its
/// own.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_unread_from_here_unreads_the_mentions_its_context_reads() {
    let f = fixture().await;
    f.list().await;
    let mark_read = |root: Option<&Event>, message: &Event| ReadIntent::MarkRead {
        target: f.target(root),
        message_id: message.id.to_hex(),
    };
    let root = f.post(&f.me, "my root", 50).await;
    // Mark unread from here unreads every mention its context can read on
    // its own: a broadcast reply on the channel, and a thread's own root.
    let unread = |root: Option<&Event>, message: &Event| ReadIntent::MarkUnread {
        target: f.target(root),
        message_id: Some(message.id.to_hex()),
    };
    let echoed = f.event(
        &f.other,
        9,
        "for you, and the channel",
        80,
        vec![
            Tag::parse(["e", &root.id.to_hex(), "", "root"]).expect("tag"),
            f.tag_me(),
        ],
    );
    f.store(&echoed, f.channel, Some((&root, true))).await;
    assert_eq!(
        f.intent(mark_read(None, &echoed)).await,
        IntentOutcome::Applied
    );
    assert!(f.mention_ids(true).await.is_empty());
    assert_eq!(
        f.intent(unread(None, &echoed)).await,
        IntentOutcome::Applied
    );
    assert_eq!(f.mention_ids(true).await, [(echoed.id.to_hex(), true)]);
    assert_eq!(
        f.intent(mark_read(None, &echoed)).await,
        IntentOutcome::Applied
    );
    let asked = f.event(&f.other, 9, "a question for you", 90, vec![f.tag_me()]);
    f.store(&asked, f.channel, None).await;
    f.reply(&f.me, &asked, "an answer", 100).await;
    assert_eq!(
        f.intent(mark_read(Some(&asked), &asked)).await,
        IntentOutcome::Applied
    );
    assert!(f.mention_ids(true).await.is_empty());
    assert_eq!(
        f.intent(unread(Some(&asked), &asked)).await,
        IntentOutcome::Applied
    );
    assert_eq!(f.mention_ids(true).await, [(asked.id.to_hex(), true)]);
}

/// When only the shared rows fail, the writer's retry leaves the people's rows
/// it already wrote alone, so "mark unread from here" made between the two
/// attempts stands.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_writer_retry_keeps_a_rewind_between_attempts() {
    let f = fixture().await;
    f.list().await;
    let shout = f.event(&f.other, 9, "hey you", 20, vec![f.tag_me()]);
    f.store(&shout, f.channel, None).await;
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);

    // A reader's rebuild holds the shared row, so the writer's shared write
    // times out on its lock and is retried; my own row is written first.
    let mut holder = f.pool.begin().await.expect("begin holder");
    sqlx::query(
        "SELECT 1 FROM channel_heads WHERE community_id = $1 AND channel_id = $2 FOR UPDATE",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .execute(&mut *holder)
    .await
    .expect("hold the row");
    let mine = f.event(&f.me, 9, "mine", 30, vec![]);
    let (_, inserted) =
        f.db.insert_event_with_thread_metadata(
            crate::Scope::Channel(f.community, f.channel),
            &mine,
            None,
        )
        .await
        .expect("store event");
    assert!(inserted);
    // My post moved my position past the mention, before the shared write
    // failed. Read the row directly: a list read would wait on the held row.
    let position = || {
        let (pool, community, channel) = (f.pool.clone(), f.community, f.channel);
        let me = f.me.public_key().to_bytes();
        async move {
            sqlx::query_scalar::<_, Option<Vec<u8>>>(
                "SELECT through_message_id FROM personal_read_frontiers \
                 WHERE community_id = $1 AND actor = $2 AND channel_id = $3 \
                    AND root_id = ''::bytea",
            )
            .bind(community.as_uuid())
            .bind(me.as_slice())
            .bind(channel)
            .fetch_optional(&pool)
            .await
            .expect("my position")
            .flatten()
        }
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while position().await.as_deref() != Some(mine.id.as_bytes().as_slice()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "my post moved my position"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Between the attempts: mark unread from the mention.
    assert_eq!(
        f.intent(ReadIntent::MarkUnread {
            target: f.target(None),
            message_id: Some(shout.id.to_hex()),
        })
        .await,
        IntentOutcome::Applied
    );
    holder.rollback().await.expect("release the row");
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);
    // The retry ran: the shared row has my post.
    let head: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT head_id FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_one(&f.pool)
    .await
    .expect("head");
    assert_eq!(head.as_deref(), Some(mine.id.as_bytes().as_slice()));
    // And it did not move my position past the mention again.
    assert_eq!(f.mention_ids(true).await, [(shout.id.to_hex(), true)]);
    assert!(f.conversation().await.unread);
}

/// The one-time carryover of NIP-RS unread state: a conversation or thread
/// the floor made read is flagged unread, a retry changes nothing more, and
/// once the person makes any other read-state change a late carryover is
/// ignored.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_carry_unread_flags_once_and_never_after_the_person_acts() {
    let f = fixture().await;
    let root = f.post(&f.other, "old root", 10).await;
    f.reply(&f.other, &root, "old reply", 20).await;
    let quiet = f.channel().await;
    let quiet_msg = f.event(&f.other, 9, "old elsewhere", 30, vec![]);
    f.store(&quiet_msg, quiet, None).await;
    // The account starts now: everything above is read by the floor, and
    // the thread I was never part of is not listed.
    let marker = f.list().await.marker.expect("marker");
    assert!(!f.conversation().await.unread);
    assert!(f
        .list()
        .await
        .rows
        .iter()
        .all(|row| row.id != root.id.to_hex()));

    let carry = |target: ReadTarget| ReadIntent::CarryUnread { target };
    assert_eq!(
        f.intent(carry(f.target(None))).await,
        IntentOutcome::Applied
    );
    assert_eq!(
        f.intent(carry(f.target(Some(&root)))).await,
        IntentOutcome::Applied
    );
    // A retry is harmless.
    assert_eq!(
        f.intent(carry(f.target(None))).await,
        IntentOutcome::Applied
    );
    assert!(f.conversation().await.unread);
    assert!(f.row(&root.id.to_hex()).await.unread);
    // Other devices learn of it from `since`.
    let changed = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert!(changed
        .rows
        .iter()
        .any(|row| row.id == f.channel.to_string()));
    assert!(changed.rows.iter().any(|row| row.id == root.id.to_hex()));
    // A conversation I cannot see is blocked, as for any intent.
    let unseen = ReadTarget {
        channel_id: Uuid::new_v4(),
        root_id: None,
    };
    assert_eq!(f.intent(carry(unseen)).await, IntentOutcome::Blocked);

    // I read the conversation. A carryover that arrives after that, a late
    // retry or another device's, changes nothing, here or anywhere else, and
    // each one ignored is counted.
    let recorder = metrics_util::debugging::DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let ignored = || {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, ..)| key.key().name() == "buzz_db_activity_carry_unread_after_close_total")
            .map(|(.., value)| match value {
                metrics_util::debugging::DebugValue::Counter(count) => count,
                other => panic!("not a counter: {other:?}"),
            })
            .unwrap_or(0)
    };
    assert_eq!(f.mark_through(None, &root).await, IntentOutcome::Applied);
    assert_eq!(ignored(), 0);
    assert!(!f.conversation().await.unread);
    assert_eq!(
        f.intent(carry(f.target(None))).await,
        IntentOutcome::Applied
    );
    assert!(!f.conversation().await.unread);
    let elsewhere = ReadTarget {
        channel_id: quiet,
        root_id: None,
    };
    assert_eq!(f.intent(carry(elsewhere)).await, IntentOutcome::Applied);
    assert!(!f.row(&quiet.to_string()).await.unread);
    assert_eq!(ignored(), 2);
    // The thread's flag from the carryover stands until the thread is read.
    assert!(f.row(&root.id.to_hex()).await.unread);
}

/// Moving mutes over is the client's other one-time startup step, and nothing
/// orders it before or after the carryover: a `set_state` first leaves the
/// carryover open, and a carried flag on a muted scope shows once unmuted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_carry_unread_survives_moving_mutes_first() {
    let f = fixture().await;
    f.post(&f.other, "old here", 10).await;
    let muted = f.channel().await;
    let muted_msg = f.event(&f.other, 9, "old in the muted one", 20, vec![]);
    f.store(&muted_msg, muted, None).await;
    // The account starts now: both conversations are read by the floor.
    f.list().await;
    assert!(!f.conversation().await.unread);
    let in_muted = ReadTarget {
        channel_id: muted,
        root_id: None,
    };

    // The client moves the mute over before it carries anything.
    let state = |target, state| ReadIntent::SetState { target, state };
    assert_eq!(
        f.intent(state(in_muted.clone(), ReadState::Muted)).await,
        IntentOutcome::Applied
    );
    let carry = |target: ReadTarget| ReadIntent::CarryUnread { target };
    assert_eq!(
        f.intent(carry(f.target(None))).await,
        IntentOutcome::Applied
    );
    assert_eq!(
        f.intent(carry(in_muted.clone())).await,
        IntentOutcome::Applied
    );
    // The carryover still ran: the conversation is unread, and the muted one
    // shows nothing while muted.
    assert!(f.conversation().await.unread);
    let row = f.row(&muted.to_string()).await;
    assert_eq!((row.unread, row.state), (false, "muted"));
    // Unmuted, its carried flag shows.
    assert_eq!(
        f.intent(state(in_muted, ReadState::Default)).await,
        IntentOutcome::Applied
    );
    assert!(f.row(&muted.to_string()).await.unread);
}

/// Whether my NIP-RS carryover is still open, reopening it for the next step.
async fn carry_open_then_reopen(f: &Fixture) -> bool {
    let open: bool = sqlx::query_scalar(
        "SELECT carry_closed_at IS NULL FROM personal_read_accounts \
         WHERE community_id = $1 AND actor = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("account");
    sqlx::query(
        "UPDATE personal_read_accounts SET carry_closed_at = NULL \
         WHERE community_id = $1 AND actor = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("reopen");
    open
}

/// Every applied mark or unread closes the carryover, a `mark_read` of a
/// message that does not tag me included; a `set_state` or `set_follow` of
/// any kind, a carryover and a blocked intent leave it open.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_carry_closes_on_any_mark_or_unread_and_on_nothing_else() {
    let f = fixture().await;
    let ping = f.event(&f.other, 9, "ping", 10, vec![f.tag_me()]);
    f.store(&ping, f.channel, None).await;
    let plain = f.post(&f.other, "plain", 20).await;
    f.list().await;
    let here = || f.target(None);
    let unseen = ReadTarget {
        channel_id: Uuid::new_v4(),
        root_id: None,
    };

    let leave_open = [
        (
            ReadIntent::SetState {
                target: here(),
                state: ReadState::Muted,
            },
            IntentOutcome::Applied,
        ),
        (
            ReadIntent::SetState {
                target: here(),
                state: ReadState::Default,
            },
            IntentOutcome::Applied,
        ),
        (
            ReadIntent::CarryUnread { target: here() },
            IntentOutcome::Applied,
        ),
        (
            ReadIntent::CarryState {
                target: here(),
                state: ReadState::Muted,
            },
            IntentOutcome::Applied,
        ),
        (
            ReadIntent::SetFollow {
                target: f.target(Some(&ping)),
                follow: Follow::Followed,
                at: None,
            },
            IntentOutcome::Applied,
        ),
        (
            ReadIntent::MarkThrough {
                target: unseen,
                message_id: plain.id.to_hex(),
            },
            IntentOutcome::Blocked,
        ),
    ];
    for (intent, outcome) in leave_open {
        assert_eq!(f.intent(intent.clone()).await, outcome, "{intent:?}");
        assert!(carry_open_then_reopen(&f).await, "{intent:?} closed it");
    }

    let close = [
        ReadIntent::MarkRead {
            target: here(),
            message_id: ping.id.to_hex(),
        },
        ReadIntent::MarkRead {
            target: here(),
            message_id: plain.id.to_hex(),
        },
        ReadIntent::MarkUnread {
            target: here(),
            message_id: None,
        },
        ReadIntent::MarkUnread {
            target: here(),
            message_id: Some(ping.id.to_hex()),
        },
        ReadIntent::MarkThrough {
            target: here(),
            message_id: plain.id.to_hex(),
        },
    ];
    for intent in close {
        assert_eq!(
            f.intent(intent.clone()).await,
            IntentOutcome::Applied,
            "{intent:?}"
        );
        assert!(!carry_open_then_reopen(&f).await, "{intent:?} left it open");
    }
}

/// A row's read anchor: where every device draws "New messages".
fn anchor(row: &Row) -> (Option<String>, i64, Option<String>) {
    let anchor = row
        .anchor
        .as_ref()
        .expect("a conversation or thread anchor");
    let through = anchor.read_through.as_ref().expect("a read position");
    (through.id.clone(), through.at, anchor.unread_from.clone())
}

fn hex(event: &Event) -> Option<String> {
    Some(event.id.to_hex())
}

impl Fixture {
    /// The second of `event`'s arrival: a read position through it.
    async fn arrival(&self, event: &Event) -> i64 {
        self.received(event).await.timestamp()
    }

    /// The second of the instant before `event` arrived: the position "mark
    /// unread from here" moves back to.
    async fn before_arrival(&self, event: &Event) -> i64 {
        (self.received(event).await - chrono::Duration::microseconds(1)).timestamp()
    }

    /// "Mark unread from here" at `message`, in the channel or a thread.
    async fn mark_unread_from(&self, root: Option<&Event>, message: &Event) {
        let intent = ReadIntent::MarkUnread {
            target: self.target(root),
            message_id: Some(message.id.to_hex()),
        };
        assert_eq!(self.intent(intent).await, IntentOutcome::Applied);
    }

    /// The account start, in whole seconds, as the anchor floors it.
    async fn start_second(&self) -> i64 {
        sqlx::query_scalar(
            "SELECT floor(extract(epoch FROM started_at))::bigint FROM personal_read_accounts \
             WHERE community_id = $1 AND actor = $2",
        )
        .bind(self.community.as_uuid())
        .bind(self.me.public_key().to_bytes().as_slice())
        .fetch_one(&self.pool)
        .await
        .expect("account start")
    }

    /// A message stamped as arriving a second before `later`, so a mark
    /// through it does not advance a position at `later`.
    async fn post_arriving_before(&self, later: &Event) -> Event {
        let early = self.post(&self.other, "early", 5).await;
        sqlx::query(
            "UPDATE events SET received_at = $3 - interval '1 second' \
             WHERE community_id = $1 AND id = $2",
        )
        .bind(self.community.as_uuid())
        .bind(early.id.as_bytes().as_slice())
        .bind(self.received(later).await)
        .execute(&self.pool)
        .await
        .expect("arrive earlier");
        early
    }
}

/// A scope never marked is read through the account's start, a mark through
/// stores its message, and below a later start the start is the anchor.
/// Mention rows have none.
async fn rows_carry_the_read_anchor() {
    let f = fixture().await;
    f.list().await;
    let second = f.post(&f.other, "second", 20).await;
    assert_eq!(
        anchor(&f.conversation().await),
        (None, f.start_second().await, None)
    );
    assert_eq!(f.mark_through(None, &second).await, IntentOutcome::Applied);
    assert_eq!(
        anchor(&f.conversation().await),
        (hex(&second), f.arrival(&second).await, None)
    );

    sqlx::query(
        "UPDATE personal_read_accounts SET started_at = now() + interval '1 hour' \
         WHERE community_id = $1 AND actor = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("start later");
    assert_eq!(
        anchor(&f.conversation().await),
        (None, f.start_second().await, None)
    );

    let ping = f.event(&f.other, 9, "ping", 70, vec![f.tag_me()]);
    f.store(&ping, f.channel, None).await;
    let feed = f.mentions(None, DEFAULT_LIMIT, false).await;
    assert!(!feed.rows.is_empty());
    assert!(feed.rows.iter().all(|row| row.anchor.is_none()));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_rows_carry_the_read_anchor() {
    rows_carry_the_read_anchor().await;
}

/// "Mark unread from here" names the first unread message on every device. A
/// later one moves nothing back, so the first stays; a mark through that does
/// not advance and an unread with no message leave it; an advance reads it.
async fn unread_from_here_names_the_line_until_an_advance() {
    let f = fixture().await;
    f.list().await;
    let first = f.post(&f.other, "first", 10).await;
    let third = f.post(&f.other, "third", 30).await;
    assert_eq!(f.mark_through(None, &third).await, IntentOutcome::Applied);
    let rewound = (None, f.before_arrival(&first).await, hex(&first));

    f.mark_unread_from(None, &first).await;
    assert_eq!(anchor(&f.conversation().await), rewound);
    f.mark_unread_from(None, &third).await;
    assert_eq!(anchor(&f.conversation().await), rewound);

    let early = f.post_arriving_before(&first).await;
    assert_eq!(f.mark_through(None, &early).await, IntentOutcome::Applied);
    let flag = ReadIntent::MarkUnread {
        target: f.target(None),
        message_id: None,
    };
    assert_eq!(f.intent(flag).await, IntentOutcome::Applied);
    let row = f.conversation().await;
    assert!(row.unread);
    assert_eq!(anchor(&row), rewound);

    let read_first = (hex(&first), f.arrival(&first).await, None);
    assert_eq!(f.mark_through(None, &first).await, IntentOutcome::Applied);
    assert_eq!(anchor(&f.conversation().await), read_first);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_unread_from_here_names_the_line_until_an_advance() {
    unread_from_here_names_the_line_until_an_advance().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_activity_unread_from_here_names_the_line_until_an_advance() {
    unread_from_here_names_the_line_until_an_advance().await;
}

/// A relay build that does not know the unread-from columns, standing in
/// for one during a rollout or after a rollback: it sets the position and its
/// message, and leaves the columns as they were.
async fn older_relay_moves(f: &Fixture, position: DateTime<chrono::Utc>, id: Option<&Event>) {
    sqlx::query(
        "UPDATE personal_read_frontiers SET through_timestamp = $3, through_message_id = $4 \
         WHERE community_id = $1 AND actor = $2 AND root_id = ''::bytea",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .bind(position)
    .bind(id.map(|event| event.id.as_bytes().to_vec()))
    .execute(&f.pool)
    .await
    .expect("an older relay's write");
}

/// A read shows the unread-from message only while the position is the one
/// its "mark unread from here" set: my own post once a mark through has
/// cleared the flag, an older relay's mark, or an older relay's own "mark
/// unread from here" at another message hides it.
async fn a_later_move_by_any_writer_hides_the_unread_from_message() {
    let f = fixture().await;
    f.list().await;
    let first = f.post(&f.other, "first", 10).await;
    let second = f.post(&f.other, "second", 20).await;
    assert_eq!(f.mark_through(None, &second).await, IntentOutcome::Applied);
    f.mark_unread_from(None, &second).await;
    // A mark through clears the flag, so my own post moves the position.
    assert_eq!(f.mark_through(None, &first).await, IntentOutcome::Applied);
    let mine = f.post(&f.me, "mine", 40).await;
    let read_mine = (hex(&mine), f.arrival(&mine).await, None);
    assert_eq!(anchor(&f.conversation().await), read_mine);

    f.mark_unread_from(None, &second).await;
    older_relay_moves(&f, f.received(&mine).await, Some(&mine)).await;
    assert_eq!(anchor(&f.conversation().await), read_mine);

    f.mark_unread_from(None, &second).await;
    let first_rewound = f.received(&first).await - chrono::Duration::microseconds(1);
    older_relay_moves(&f, first_rewound, None).await;
    assert_eq!(
        anchor(&f.conversation().await),
        (None, first_rewound.timestamp(), None)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_later_move_by_any_writer_hides_the_unread_from_message() {
    a_later_move_by_any_writer_hides_the_unread_from_message().await;
}

/// A thread's anchor is its own: "mark unread from here" in the thread moves
/// neither the channel's position nor its anchor.
async fn a_thread_keeps_its_own_read_anchor() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "a question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let follow = f.reply(&f.other, &root, "a follow-up", 30).await;
    assert_eq!(
        f.mark_through(Some(&root), &follow).await,
        IntentOutcome::Applied
    );
    f.mark_unread_from(Some(&root), &answer).await;
    assert_eq!(
        anchor(&f.row(&root.id.to_hex()).await),
        (None, f.before_arrival(&answer).await, hex(&answer))
    );
    assert_eq!(
        anchor(&f.conversation().await),
        (hex(&root), f.arrival(&root).await, None)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_thread_keeps_its_own_read_anchor() {
    a_thread_keeps_its_own_read_anchor().await;
}

/// A move to the very position "mark unread from here" set, but with a
/// message, hides the unread-from message: the position alone does not prove
/// it current.
async fn an_anchored_position_hides_the_unread_from_message() {
    let f = fixture().await;
    f.list().await;
    let first = f.post(&f.other, "first", 10).await;
    let second = f.post(&f.other, "second", 20).await;
    assert_eq!(f.mark_through(None, &second).await, IntentOutcome::Applied);
    f.mark_unread_from(None, &second).await;
    let rewound = f.received(&second).await - chrono::Duration::microseconds(1);
    older_relay_moves(&f, rewound, Some(&first)).await;
    assert_eq!(
        anchor(&f.conversation().await),
        (hex(&first), rewound.timestamp(), None)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_an_anchored_position_hides_the_unread_from_message() {
    an_anchored_position_hides_the_unread_from_message().await;
}

/// "Mark unread from here" at a message from before the account started
/// leaves the position below the floor: the row names no unread-from message.
async fn unread_from_below_the_floor_names_nothing() {
    let f = fixture().await;
    f.list().await;
    let first = f.post(&f.other, "first", 10).await;
    let second = f.post(&f.other, "second", 20).await;
    assert_eq!(f.mark_through(None, &second).await, IntentOutcome::Applied);
    sqlx::query(
        "UPDATE personal_read_accounts SET started_at = now() + interval '1 hour' \
         WHERE community_id = $1 AND actor = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.me.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("start later");
    f.mark_unread_from(None, &first).await;
    assert_eq!(
        anchor(&f.conversation().await),
        (None, f.start_second().await, None)
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_unread_from_below_the_floor_names_nothing() {
    unread_from_below_the_floor_names_nothing().await;
}

/// A `writer` reads nothing in its channels, so its list holds none of their
/// rows. Demoting a member to `writer` reports the conversation as left, and
/// promoting it back lists it again.
///
/// Mutation: drop the `role <> 'writer'` filter from the list, mention or
/// removal queries and a writer sees the channel's rows or is never told the
/// conversation is gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_leaves_out_a_writers_channels() {
    let f = fixture().await;
    let root = f.post(&f.me, "root", 10).await;
    let ping = f.event(&f.other, 9, "ping", 20, vec![f.tag_me()]);
    f.store(&ping, f.channel, Some((&root, false))).await;
    assert_eq!(f.list().await.rows.len(), 2);
    assert_eq!(f.mention_ids(false).await.len(), 1);
    let since = |marker: Marker| Query {
        select: Select::Since(marker),
        ..all()
    };
    let marker = f.list().await.marker.expect("marker");
    f.age().await;

    assert_eq!(f.put_my_role(MemberRole::Writer).await, "writer");
    let page = f.read(&since(marker)).await;
    assert_eq!(
        page.removed,
        [Removed {
            kind: RowKind::Channel,
            id: f.channel.to_string()
        }]
    );
    assert!(page.rows.is_empty(), "{page:?}");
    let marker = page.marker.expect("marker");
    let page = f.list().await;
    assert!(page.rows.is_empty(), "{page:?}");
    assert_eq!(page.totals.expect("totals"), Totals::default());
    assert!(f.mention_ids(false).await.is_empty());

    f.age().await;
    f.put_my_role(MemberRole::Member).await;
    let page = f.read(&since(marker)).await;
    assert!(page.removed.is_empty(), "{page:?}");
    assert!(page.rows.iter().any(|row| row.id == f.channel.to_string()));
    assert_eq!(f.mention_ids(false).await.len(), 1);
}

/// An intent that leaves everything as it was is `applied` on the wire but
/// reports no change, so the relay tells no other device about it. A repeat,
/// an older position, a mention already read, a state already set and a
/// carryover after it closed change nothing; each real change is reported,
/// including a mention unread alone.
///
/// Mutations: report `changed` for every write (skip the comparison in
/// `frontier_upsert`) → RED on the repeats; drop `|| mentions_changed` →
/// RED on the mention-only unread; report a no-op `mark_read` as
/// changed → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_an_intent_reports_whether_it_changed_anything() {
    let f = fixture().await;
    // A mention that arrives before the account starts is never unread.
    let early = f.event(&f.other, 9, "early", 5, vec![f.tag_me()]);
    f.store(&early, f.channel, None).await;
    f.list().await;
    let ping = f.event(&f.other, 9, "ping", 10, vec![f.tag_me()]);
    f.store(&ping, f.channel, None).await;
    let later = f.post(&f.other, "later", 20).await;
    let target = || f.target(None);
    let through = |message: &Event| ReadIntent::MarkThrough {
        target: target(),
        message_id: message.id.to_hex(),
    };
    let read = |message: &Event| ReadIntent::MarkRead {
        target: target(),
        message_id: message.id.to_hex(),
    };
    let unread_from = |message: &Event| ReadIntent::MarkUnread {
        target: target(),
        message_id: Some(message.id.to_hex()),
    };
    let flag = ReadIntent::MarkUnread {
        target: target(),
        message_id: None,
    };
    let set_state = |state| ReadIntent::SetState {
        target: target(),
        state,
    };

    // Each intent in turn, and whether it changed anything. The carryover
    // while it is open flags the row, and a retry flags it again for nothing;
    // the first mark or read closes it, so a late carry changes nothing. An older
    // position after a newer one moves nothing, but clears a manual unread.
    // A mention the position or the account's start already covers reads as
    // nothing new. Unread from a message moves the position back and unreads
    // its mention, which then reads as a change; with the row already there,
    // the mention alone is a change.
    let carry = ReadIntent::CarryUnread { target: target() };
    let steps = [
        ("carry", carry.clone(), true),
        ("carry again", carry.clone(), false),
        ("mention from before the start", read(&early), false),
        ("first mark", through(&later), true),
        ("mark again", through(&later), false),
        ("older mark", through(&ping), false),
        ("carry after close", carry, false),
        ("manual unread", flag.clone(), true),
        ("manual unread again", flag, false),
        ("older mark clears it", through(&ping), true),
        ("mute", set_state(ReadState::Muted), true),
        ("mute again", set_state(ReadState::Muted), false),
        ("unmute", set_state(ReadState::Default), true),
        ("mention read by position", read(&ping), false),
        ("mention read again", read(&ping), false),
        ("message with no mention", read(&later), false),
        ("unread from mention", unread_from(&ping), true),
        ("unread from it again", unread_from(&ping), false),
        ("mention read", read(&ping), true),
        ("mention read twice", read(&ping), false),
        ("unread mention alone", unread_from(&ping), true),
    ];
    for (what, intent, changed) in steps {
        assert_eq!(f.changed(intent).await, changed, "{what}");
    }
}

/// `carry_state` applies only when no explicit `set_state` (or `set_follow`)
/// has ever been recorded for that scope (`state_set_at IS NULL`):
/// - fresh conversation (no row) and a conversation with only a read mark both
///   accept `carry_state` and keep `state_set_at` NULL;
/// - `set_state` after `carry_state` applies and stamps `state_set_at`;
/// - `carry_state` after `set_state` mute or unmute is `applied` as a no-op
///   (`changed = false`) and preserves the explicit state;
/// - `carry_state` after `set_follow` on a thread is likewise a no-op.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_carry_state_applies_once_and_never_overwrites_set_state() {
    let f = fixture().await;
    let fresh = f.channel().await;
    let read_only = f.channel().await;
    let muted_first = f.channel().await;
    let unmuted_first = f.channel().await;
    let read_msg = f.event(&f.other, 9, "read me", 10, vec![]);
    f.store(&read_msg, read_only, None).await;
    let root = f.post(&f.other, "thread root", 20).await;
    f.reply(&f.other, &root, "thread reply", 30).await;
    f.list().await;

    let target = |channel_id| ReadTarget {
        channel_id,
        root_id: None,
    };
    let carry = |channel_id, state| ReadIntent::CarryState {
        target: target(channel_id),
        state,
    };
    let set = |channel_id, state| ReadIntent::SetState {
        target: target(channel_id),
        state,
    };
    let state_set_at = |channel_id: Uuid, root_id: &[u8]| {
        let pool = f.pool.clone();
        let community = f.community.as_uuid();
        let actor = f.me.public_key().to_bytes();
        let root_id = root_id.to_vec();
        async move {
            sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
                "SELECT state_set_at FROM personal_read_frontiers \
                 WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = $4",
            )
            .bind(community)
            .bind(actor.as_slice())
            .bind(channel_id)
            .bind(root_id.as_slice())
            .fetch_one(&pool)
            .await
            .expect("frontier row")
        }
    };

    // 1. Carry on a conversation with no state (no row yet): applies, leaves state_set_at NULL.
    assert!(f.changed(carry(fresh, ReadState::Muted)).await);
    assert_eq!(f.row(&fresh.to_string()).await.state, "muted");
    assert!(state_set_at(fresh, &[]).await.is_none());
    // Repeating carry before any set_state is an idempotent no-op.
    assert!(!f.changed(carry(fresh, ReadState::Muted)).await);
    assert_eq!(f.row(&fresh.to_string()).await.state, "muted");

    // 2. Carry on a conversation that has a row from mark_through (state_set_at NULL): applies.
    assert_eq!(
        f.intent(ReadIntent::MarkThrough {
            target: target(read_only),
            message_id: read_msg.id.to_hex(),
        })
        .await,
        IntentOutcome::Applied
    );
    assert!(state_set_at(read_only, &[]).await.is_none());
    assert!(f.changed(carry(read_only, ReadState::Muted)).await);
    assert_eq!(f.row(&read_only.to_string()).await.state, "muted");
    assert!(state_set_at(read_only, &[]).await.is_none());

    // 3. set_state after carry: applies, stamps state_set_at, and blocks later carry_state.
    assert!(f.changed(set(fresh, ReadState::Default)).await);
    assert_eq!(f.row(&fresh.to_string()).await.state, "default");
    assert!(state_set_at(fresh, &[]).await.is_some());
    assert!(!f.changed(carry(fresh, ReadState::Muted)).await);
    assert_eq!(f.row(&fresh.to_string()).await.state, "default");

    // 4. Carry after set_state mute: no-op for both muted and default.
    assert!(f.changed(set(muted_first, ReadState::Muted)).await);
    assert!(state_set_at(muted_first, &[]).await.is_some());
    assert!(!f.changed(carry(muted_first, ReadState::Muted)).await);
    assert!(!f.changed(carry(muted_first, ReadState::Default)).await);
    assert_eq!(f.row(&muted_first.to_string()).await.state, "muted");

    // 5. Carry after set_state unmute (even with no prior row): no-op, stays unmuted.
    assert!(f.changed(set(unmuted_first, ReadState::Default)).await);
    assert!(state_set_at(unmuted_first, &[]).await.is_some());
    assert!(!f.changed(carry(unmuted_first, ReadState::Muted)).await);
    assert_eq!(f.row(&unmuted_first.to_string()).await.state, "default");

    // 6. Carry after set_follow on a thread: no-op, follow is preserved.
    let thread_target = f.target(Some(&root));
    assert!(
        f.changed(ReadIntent::SetFollow {
            target: thread_target.clone(),
            follow: Follow::Followed,
            at: None,
        })
        .await
    );
    assert!(state_set_at(f.channel, root.id.as_bytes()).await.is_some());
    assert!(
        !f.changed(ReadIntent::CarryState {
            target: thread_target,
            state: ReadState::Muted,
        })
        .await
    );
    let thread_row = f.row(&root.id.to_hex()).await;
    assert_eq!(
        (thread_row.state, thread_row.follow),
        ("default", Some("followed"))
    );
}

/// The totals leave out a DM I hid and an archived channel, while their rows
/// stay listed and unread. Hiding, archiving and restoring report their
/// conversation to `since`, which recounts. A reply, a re-open or `fork_dm`
/// that brings the DM back reports it too, and it counts again; re-opening a
/// shown DM reports nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_totals_leave_out_hidden_dms_and_archived_channels() {
    let f = fixture().await.in_a_dm().await;
    let dm = f.channel;
    let normal = f.channel().await;
    let archived = f.channel().await;
    f.list().await;

    let hello = f.event(&f.other, 9, "hello", 10, vec![]);
    f.store(&hello, dm, None).await;
    let news = f.event(&f.other, 9, "news", 11, vec![]);
    f.store(&news, normal, None).await;
    // A reply that tags me puts its thread on my list, unread.
    let asked = f.event(&f.other, 9, "a question", 12, vec![]);
    f.store(&asked, archived, None).await;
    let answer = f.event(&f.other, 9, "over to you", 13, vec![f.tag_me()]);
    f.store(&answer, archived, Some((&asked, false))).await;

    let totals = f.list().await.totals.expect("totals");
    assert_eq!(
        (totals.dm, totals.channel, totals.thread, totals.mention),
        (1, 2, 1, 1),
        "everything counts before the hide and the archive"
    );

    let since = |marker: Marker| Query {
        select: Select::Since(marker),
        ..all()
    };
    let marker = f.list().await.marker.expect("marker");
    f.age().await;
    assert!(
        f.read(&since(marker)).await.totals.is_none(),
        "nothing changed yet"
    );

    f.db.hide_dm(
        crate::Scope::Channel(f.community, dm),
        &f.me.public_key().to_bytes(),
    )
    .await
    .expect("hide dm");
    f.db.archive_channel(crate::Scope::Channel(f.community, archived))
        .await
        .expect("archive channel");

    let changed = f.read(&since(marker)).await;
    let mut ids: Vec<String> = changed.rows.iter().map(|row| row.id.clone()).collect();
    ids.sort();
    let mut expected = vec![dm.to_string(), archived.to_string()];
    expected.sort();
    assert_eq!(ids, expected, "the hide and the archive report their rows");
    let totals = changed.totals.expect("fresh totals");
    assert_eq!(
        (totals.dm, totals.channel, totals.thread, totals.mention),
        (0, 1, 0, 0)
    );

    let page = f.list().await;
    assert_eq!(page.totals.expect("totals"), totals);
    for id in [dm.to_string(), archived.to_string(), asked.id.to_hex()] {
        let row = page.rows.iter().find(|row| row.id == id).expect("listed");
        assert!(row.unread, "{id} stays listed and unread");
    }

    // Age the hide and the archive out of the window, so only the resurfacing
    // can report anything.
    f.age().await;
    for sql in [
        "UPDATE channels SET archived_at = archived_at - interval '1 hour' \
         WHERE community_id = $1 AND archived_at IS NOT NULL",
        "UPDATE channel_members SET hidden_at = hidden_at - interval '1 hour' \
         WHERE community_id = $1 AND hidden_at IS NOT NULL",
    ] {
        sqlx::query(sql)
            .bind(f.community.as_uuid())
            .execute(&f.pool)
            .await
            .expect("age hide and archive");
    }
    let marker = f.list().await.marker.expect("marker");
    let quiet = f.read(&since(marker)).await;
    assert!(
        quiet.rows.is_empty() && quiet.totals.is_none(),
        "nothing changed since the marker"
    );

    // The other member replies to their own message: no broadcast, no tag,
    // so no mention and no new conversation preview. The relay stores it
    // (pulling me into the DM thread) and clears the hide in one transaction.
    let reply = f.event(&f.other, 9, "and another thing", 20, vec![]);
    let at = |event: &Event| {
        DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
    };
    let mut tx = crate::begin_community_write_transaction(
        &f.pool,
        f.community,
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("begin");
    let author = f.other.public_key().to_bytes();
    assert!(crate::dm::lock_dm_for_unhide(&mut tx, dm, &author)
        .await
        .expect("lock dm"));
    let (_, inserted) = crate::event::insert_event_with_thread_metadata_in_transaction(
        &mut tx,
        &reply,
        Some(dm),
        Some(ThreadMetadataParams {
            event_id: reply.id.as_bytes(),
            event_created_at: at(&reply),
            channel_id: dm,
            parent_event_id: Some(hello.id.as_bytes()),
            parent_event_created_at: Some(at(&hello)),
            root_event_id: Some(hello.id.as_bytes()),
            root_event_created_at: Some(at(&hello)),
            depth: 1,
            broadcast: false,
        }),
    )
    .await
    .expect("store reply");
    assert!(inserted);
    let unhidden = crate::dm::unhide_dm_for_recipients(&mut tx, dm, &author)
        .await
        .expect("resurface dm");
    assert_eq!(unhidden, [f.me.public_key().to_bytes().to_vec()]);
    tx.commit().await.expect("commit");
    flush().await;

    let resurfaced = f.read(&since(marker)).await;
    let ids: Vec<&str> = resurfaced.rows.iter().map(|row| row.id.as_str()).collect();
    let thread_id = hello.id.to_hex();
    let dm_id = dm.to_string();
    assert_eq!(
        ids,
        [thread_id.as_str(), dm_id.as_str()],
        "the resurfaced DM and its new thread are reported"
    );
    let totals = resurfaced.totals.expect("fresh totals");
    assert_eq!((totals.dm, totals.channel, totals.thread), (1, 1, 1));

    // Hidden again, then re-opened without a message: reported too.
    let me = f.me.public_key().to_bytes();
    f.db.hide_dm(crate::Scope::Channel(f.community, dm), &me)
        .await
        .expect("hide dm");
    f.age().await;
    sqlx::query(
        "UPDATE channel_members SET hidden_at = hidden_at - interval '1 hour', \
             unhidden_at = unhidden_at - interval '1 hour' \
         WHERE community_id = $1 AND hidden_at IS NOT NULL",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("age hide");
    let marker = f.list().await.marker.expect("marker");
    assert!(f.read(&since(marker)).await.totals.is_none(), "quiet again");
    f.db.unhide_dm(crate::Scope::Channel(f.community, dm), &me)
        .await
        .expect("re-open dm");
    let reopened = f.read(&since(marker)).await;
    let ids: Vec<&str> = reopened.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        [dm.to_string().as_str()],
        "the re-opened DM is reported"
    );
    assert_eq!(reopened.totals.expect("fresh totals").dm, 1);

    // Re-opening a DM that is already shown changes nothing to report.
    let age_visibility = || async {
        f.age().await;
        sqlx::query(
            "UPDATE channel_members SET hidden_at = hidden_at - interval '1 hour', \
                 unhidden_at = unhidden_at - interval '1 hour' \
             WHERE community_id = $1",
        )
        .bind(f.community.as_uuid())
        .execute(&f.pool)
        .await
        .expect("age visibility");
    };
    age_visibility().await;
    let marker = f.list().await.marker.expect("marker");
    f.db.unhide_dm(crate::Scope::Channel(f.community, dm), &me)
        .await
        .expect("re-open a shown dm");
    let shown = f.read(&since(marker)).await;
    assert!(
        shown.rows.is_empty() && shown.totals.is_none(),
        "re-opening a shown DM reports nothing"
    );

    // Landing in an existing hidden DM through "add people" brings it back.
    let other = f.other.public_key().to_bytes();
    let allow: crate::dm::AgentAddPolicy<'static> = &|_: &str, _: &[u8]| Ok(());
    let (pair, created) =
        crate::dm::create_dm(&f.pool, f.community, &[&me, &other], &other, false, allow)
            .await
            .expect("create dm");
    assert!(created);
    let pair = pair.id;
    let ping = f.event(&f.other, 9, "ping", 30, vec![]);
    f.store(&ping, pair, None).await;
    f.db.hide_dm(crate::Scope::Channel(f.community, pair), &me)
        .await
        .expect("hide pair");
    age_visibility().await;
    let marker = f.list().await.marker.expect("marker");
    assert!(
        f.read(&since(marker)).await.totals.is_none(),
        "quiet before the fork"
    );
    let (landed, created, _) =
        f.db.fork_dm(
            crate::Scope::Channel(f.community, pair),
            &me,
            &[],
            false,
            allow,
        )
        .await
        .expect("fork into the existing dm");
    assert_eq!((landed.id, created), (pair, false));
    let forked = f.read(&since(marker)).await;
    let ids: Vec<&str> = forked.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        [pair.to_string().as_str()],
        "the DM landed in is reported"
    );
    assert_eq!(forked.totals.expect("fresh totals").dm, 2);

    // Restoring an archived channel after the overlap window reports it and
    // counts its unread conversation, thread and mention again.
    age_visibility().await;
    let marker = f.list().await.marker.expect("marker");
    assert!(
        f.read(&since(marker)).await.totals.is_none(),
        "quiet before the restore"
    );
    f.db.unarchive_channel(crate::Scope::Channel(f.community, archived))
        .await
        .expect("unarchive channel");
    let restored = f.read(&since(marker)).await;
    let ids: Vec<&str> = restored.rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(
        ids,
        [archived.to_string().as_str()],
        "the restored channel is reported"
    );
    let totals = restored.totals.expect("fresh totals");
    assert_eq!(
        (totals.dm, totals.channel, totals.thread, totals.mention),
        (2, 2, 2, 1)
    );
}

impl Fixture {
    /// My message at its scheduled time, as the relay sends it: stored in the
    /// transaction that ends its schedule as sent.
    async fn release(&self, event: &Event, reply: Option<(&Event, bool)>) {
        let schedule_id = Uuid::new_v4().simple().to_string();
        let due = event.created_at.as_secs() as i64;
        let instruction = self.event(&self.me, 30360, &schedule_id, 0, vec![]);
        let stored = self
            .db
            .store_schedule_instruction(
                self.community,
                &ScheduleInstruction {
                    event: &instruction,
                    schedule_id: &schedule_id,
                    generation: 1,
                    active: Some(ActiveSchedule {
                        not_before: due,
                        channel_id: self.channel,
                        owner: None,
                        owner_provenance: OwnerProvenance::None,
                    }),
                    max_pending: 100,
                    nip_fi: None,
                    disconnect_modes: &[],
                },
                due,
            )
            .await
            .expect("store instruction");
        assert_eq!(stored, InstructionOutcome::Stored);

        let at = |event: &Event| {
            DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).expect("timestamp")
        };
        let mut tx = self
            .db
            .begin_event_write_transaction(crate::WriteScope::Channel(self.community, self.channel))
            .await
            .expect("release transaction");
        let (_, inserted) = crate::event::insert_event_with_thread_metadata_in_transaction(
            &mut tx,
            event,
            Some(self.channel),
            reply.map(|(parent, broadcast)| ThreadMetadataParams {
                event_id: event.id.as_bytes(),
                event_created_at: at(event),
                channel_id: self.channel,
                parent_event_id: Some(parent.id.as_bytes()),
                parent_event_created_at: Some(at(parent)),
                root_event_id: Some(parent.id.as_bytes()),
                root_event_created_at: Some(at(parent)),
                depth: 1,
                broadcast,
            }),
        )
        .await
        .expect("store released message");
        assert!(inserted);
        let status = self.event(&self.other, 30361, &schedule_id, 0, vec![]);
        let ended = mark_schedule_sent_in_transaction(
            &mut tx,
            &PendingSchedule {
                author: &self.me.public_key().to_bytes(),
                schedule_id: &schedule_id,
                generation: 1,
            },
            None,
            300,
            || Ok((due, status)),
        )
        .await
        .expect("end the schedule");
        assert!(matches!(ended, MarkSentOutcome::Sent(_)), "{ended:?}");
        tx.commit().await.expect("commit release");
        flush().await;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }

    /// My top-level message, sent for me at its scheduled time.
    async fn release_post(&self, text: &str, offset: u64) -> Event {
        let event = self.event(&self.me, 9, text, offset, vec![]);
        self.release(&event, None).await;
        event
    }

    /// `(preview, unread, id read through)` of a row.
    async fn seen(&self, id: &str) -> (String, bool, Option<String>) {
        let row = self.row(id).await;
        let text = preview_text(&row).expect("a preview").to_owned();
        (text, row.unread, anchor(&row).0)
    }
}

/// A scheduled message becomes the conversation's preview and is never unread
/// for its author, but it does not read what came before it. A list, a `since`
/// read and a rebuilt row all agree. A post the author makes themselves does
/// read what came before it.
///
/// Mutations: end a schedule without `activity::released` → RED (the first
/// release moves the position); drop `other` from the read → RED (`unseen`
/// reads as read after the release); let it be the reader's own → RED (`on
/// time` is unread); drop it from the fill → RED (after `forget`).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_scheduled_message_leaves_earlier_messages_unread() {
    let f = fixture().await;
    let marker = f.list().await.marker.expect("marker");
    let channel = f.channel.to_string();
    let seen = |text: &str, unread: bool, through: &Event| (text.into(), unread, hex(through));

    f.post(&f.other, "hello", 10).await;
    let mine = f.post(&f.me, "mine", 20).await;
    assert_eq!(f.seen(&channel).await, seen("mine", false, &mine));

    // Nothing unread before it: the message itself is not unread for me.
    f.release_post("on time", 30).await;
    assert_eq!(f.seen(&channel).await, seen("on time", false, &mine));
    // Nor when a relay from before `other` made it the head, after the message
    // that followed it was deleted.
    sqlx::query(
        "UPDATE channel_heads SET other_id = head_id, other_created_at = head_created_at, \
            other_received_at = head_received_at WHERE community_id = $1",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("name the head twice");
    assert_eq!(f.seen(&channel).await, seen("on time", false, &mine));

    let unseen = f.event(&f.other, 9, "unseen", 40, vec![f.tag_me()]);
    f.store(&unseen, f.channel, None).await;
    assert_eq!(f.seen(&channel).await, seen("unseen", true, &mine));
    let later = f.release_post("later", 50).await;
    assert_eq!(f.seen(&channel).await, seen("later", true, &mine));
    assert_eq!(f.mention_ids(true).await, [(unseen.id.to_hex(), true)]);
    let totals = f.list().await.totals.expect("totals");
    assert_eq!((totals.channel, totals.mention), (1, 1));
    // The same in a `since` read, and once the shared row is rebuilt.
    let since = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    assert_eq!(since.rows.len(), 1);
    assert!(since.rows[0].unread);
    f.forget().await;
    assert_eq!(f.seen(&channel).await, seen("later", true, &mine));

    // Reading to the preview clears it, and so does a post of my own.
    assert_eq!(f.mark_through(None, &later).await, IntentOutcome::Applied);
    assert_eq!(f.seen(&channel).await, seen("later", false, &later));
    f.post(&f.other, "more", 60).await;
    f.release_post("again", 70).await;
    assert_eq!(f.seen(&channel).await, seen("again", true, &later));
    let back = f.post(&f.me, "back", 80).await;
    assert_eq!(f.seen(&channel).await, seen("back", false, &back));
    assert!(f.mention_ids(true).await.is_empty());
}

/// The same in a thread. A scheduled reply also makes its author part of a
/// thread they had not been in.
///
/// Mutations: drop the thread from `released`'s kept rows → RED (`theirs` is
/// not listed); drop `other` from the read → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_scheduled_reply_leaves_earlier_replies_unread() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let thread = root.id.to_hex();
    let mine = f.reply(&f.me, &root, "a detail", 20).await;
    f.reply(&f.other, &root, "an answer", 30).await;
    let release = |text: &str, offset| f.event(&f.me, 9, text, offset, vec![]);

    let bump = release("bump", 40);
    f.release(&bump, Some((&root, false))).await;
    assert_eq!(f.seen(&thread).await, ("bump".into(), true, hex(&mine)));
    let totals = f.list().await.totals.expect("totals");
    assert_eq!((totals.channel, totals.thread), (0, 1));
    assert_eq!(
        f.mark_through(Some(&root), &bump).await,
        IntentOutcome::Applied
    );
    assert_eq!(f.seen(&thread).await, ("bump".into(), false, hex(&bump)));
    // What was read before it stays read.
    f.release(&release("nudge", 45), Some((&root, false))).await;
    assert_eq!(f.seen(&thread).await, ("nudge".into(), false, hex(&bump)));

    // A broadcast reply is in both timelines and moves neither.
    f.reply(&f.other, &root, "one more", 50).await;
    let theirs = f.post(&f.other, "a new topic", 60).await;
    let both = release("to both", 70);
    f.release(&both, Some((&root, true))).await;
    assert_eq!(f.seen(&thread).await, ("to both".into(), true, hex(&bump)));
    assert_eq!(
        f.seen(&f.channel.to_string()).await,
        ("to both".into(), true, hex(&root))
    );

    let first = release("my first here", 80);
    f.release(&first, Some((&theirs, false))).await;
    let joined = f.row(&theirs.id.to_hex()).await;
    assert_eq!(preview_text(&joined), Some("my first here"));
    assert!(!joined.unread, "no one else has replied");
}

/// A message an agent wrote and the relay stored as mine (`relayed-from`) reads
/// nothing before it, in the channel or the thread, and is never unread for me.
/// It still makes me part of its thread. My own posts move my position.
///
/// Mutation: ignore `relayed` in `stage`, or `engaged_at` in `changed_sql` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_relayed_message_leaves_earlier_messages_unread() {
    let f = fixture().await;
    f.list().await;
    let channel = f.channel.to_string();
    let agent = Keys::generate().public_key().to_hex();
    let relayed = |text: &str, offset| {
        let tag = Tag::parse(["relayed-from", &agent]).expect("tag");
        f.event(&f.me, 9, text, offset, vec![tag])
    };

    let mine = f.post(&f.me, "mine", 10).await;
    f.store(&relayed("quiet", 20), f.channel, None).await;
    assert_eq!(f.seen(&channel).await, ("quiet".into(), false, hex(&mine)));
    let theirs = f.post(&f.other, "a question", 30).await;
    f.store(&relayed("an update", 40), f.channel, None).await;
    assert_eq!(
        f.seen(&channel).await,
        ("an update".into(), true, hex(&mine))
    );

    // A broadcast reply is in both timelines and moves neither.
    let thread = theirs.id.to_hex();
    let reply = f.reply(&f.me, &theirs, "my reply", 50).await;
    f.reply(&f.other, &theirs, "their reply", 60).await;
    f.store(&relayed("to both", 70), f.channel, Some((&theirs, true)))
        .await;
    assert_eq!(f.seen(&thread).await, ("to both".into(), true, hex(&reply)));
    assert_eq!(f.seen(&channel).await, ("to both".into(), true, hex(&mine)));

    let joined = f.post(&f.other, "a new topic", 80).await;
    f.store(&relayed("joining", 90), f.channel, Some((&joined, false)))
        .await;
    let row = f.row(&joined.id.to_hex()).await;
    assert_eq!(preview_text(&row), Some("joining"));
    assert!(!row.unread, "no one else has replied");

    let back = f.post(&f.me, "back", 100).await;
    assert_eq!(f.seen(&channel).await, ("back".into(), false, hex(&back)));

    // One for agents only joins the thread and changes nothing else about it.
    let old = f.post(&f.other, "an old topic", 110).await;
    f.reply(&f.other, &old, "an answer", 120).await;
    let marker = f.list().await.marker.expect("marker");
    f.age().await;
    let tags =
        [["relayed-from", &agent], ["audience", "agents"]].map(|tag| Tag::parse(tag).expect("tag"));
    let aside = f.event(&f.me, 9, "aside", 130, tags.to_vec());
    f.store(&aside, f.channel, Some((&old, false))).await;
    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let row = page.rows.iter().find(|row| row.id == old.id.to_hex());
    assert!(row.expect("the joined thread").unread);
}

impl Fixture {
    /// Store more events of `kind` than one rebuild reads, without the writer
    /// seeing them. They are signed at `offset` and arrive now, as replies to
    /// `root` when it is given.
    async fn burst(&self, kind: i32, root: Option<&Event>, offset: u64) {
        sqlx::query(
            "INSERT INTO events (community_id, id, pubkey, created_at, received_at, kind, tags, \
                content, sig, channel_id) \
             SELECT $1, sha256(convert_to($4::text || g, 'UTF8')), $2, to_timestamp($4), \
                clock_timestamp(), $6, '[]', '+', ''::bytea, $3 \
             FROM generate_series(1, $5) g",
        )
        .bind(self.community.as_uuid())
        .bind(self.other.public_key().to_bytes().as_slice())
        .bind(self.channel)
        .bind((self.base + offset) as i64)
        .bind(FILL_SCAN + 1)
        .bind(kind)
        .execute(&self.pool)
        .await
        .expect("store a burst of events");
        let Some(root) = root else {
            return;
        };
        sqlx::query(
            "INSERT INTO thread_metadata (community_id, event_created_at, event_id, channel_id, \
                parent_event_id, root_event_id, depth) \
             SELECT $1, created_at, id, channel_id, $4, $4, 1 FROM events \
             WHERE community_id = $1 AND channel_id = $2 AND created_at = to_timestamp($3)",
        )
        .bind(self.community.as_uuid())
        .bind(self.channel)
        .bind((self.base + offset) as i64)
        .bind(root.id.as_bytes().as_slice())
        .execute(&self.pool)
        .await
        .expect("store their thread entries");
    }

    /// Store `event` with its hand-off to the writer lost.
    async fn lose(&self, event: &Event, reply: Option<(&Event, bool)>) {
        set_writer_enabled(false);
        self.store(event, self.channel, reply).await;
        set_writer_enabled(true);
    }

    /// Have the stored `event` arrive at `at`.
    async fn arrive(&self, event: &Event, at: DateTime<chrono::Utc>) {
        sqlx::query("UPDATE events SET received_at = $3 WHERE community_id = $1 AND id = $2")
            .bind(self.community.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .bind(at)
            .execute(&self.pool)
            .await
            .expect("set arrival");
    }

    /// The ids of the row's newest message and of the newest by anyone other
    /// than its author, as stored.
    async fn newest(&self, root: Option<&Event>) -> (Option<String>, Option<String>) {
        let (table, id, key, value) = match root {
            Some(root) => (
                "thread_heads",
                "activity_id",
                "encode(root_id, 'hex')",
                root.id.to_hex(),
            ),
            None => (
                "channel_heads",
                "head_id",
                "channel_id::text",
                self.channel.to_string(),
            ),
        };
        let row: (Option<Vec<u8>>, Option<Vec<u8>>) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {id}, other_id FROM {table} WHERE community_id = $1 AND {key} = $2"
        )))
        .bind(self.community.as_uuid())
        .bind(value)
        .fetch_one(&self.pool)
        .await
        .expect("stored row");
        (row.0.map(hex::encode), row.1.map(hex::encode))
    }
}

/// Relays can write a row's messages in any order. The row still ends up with
/// its newest message and the newest by anyone other than that one's author.
///
/// Mutation: break any branch of `other_sql` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_any_write_order_keeps_the_newest_two_authors() {
    let f = fixture().await;
    let root = f.post(&f.me, "root", 1).await;
    let third = Keys::generate();
    // Newest last: `m5` is the head, and `m3` the newest by anyone else.
    let authors = [&f.other, &third, &f.me, &f.other, &f.me, &f.me];
    let mut messages = Vec::new();
    for (i, author) in authors.into_iter().enumerate() {
        let event = f.event(author, 9, &format!("m{i}"), 10 + i as u64, vec![]);
        f.lose(&event, Some((&root, true))).await;
        let received = f.received(&event).await;
        messages.push((event, received));
    }
    let want = (hex(&messages[5].0), hex(&messages[3].0));
    let mut order: Vec<usize> = (0..messages.len()).collect();
    for round in 0..60 {
        // A different order each round, the same on every run.
        order.rotate_left(1 + round % 5);
        order.swap(round % 6, (round / 6) % 6);
        f.forget().await;
        for &i in &order {
            let (event, received) = &messages[i];
            let late = super::writer::LateWrite {
                head: Some((event, *received)),
                reply: Some((*root.id.as_bytes(), event, *received)),
                ..Default::default()
            };
            super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
        }
        assert_eq!(f.newest(None).await, want, "channel, written {order:?}");
        assert_eq!(
            f.newest(Some(&root)).await,
            want,
            "thread, written {order:?}"
        );
    }
}

/// Someone else's message is still unread when another relay writes it only
/// after the scheduled one that followed it. A `since` read reports its channel
/// and thread, though `other` is all that changed on them.
///
/// Mutation: leave `updated_at` alone when only `other` changes, on either row
/// → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_message_written_after_a_scheduled_one_is_unread() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 40).await;
    f.reply(&f.me, &root, "a detail", 41).await;
    let sent = f.event(&f.me, 9, "on time", 60, vec![]);
    f.release(&sent, Some((&root, true))).await;
    f.age().await;
    let marker = f.list().await.marker.expect("marker");
    let late = f.event(&f.other, 9, "late", 50, vec![]);
    f.lose(&late, Some((&root, true))).await;
    let received = f.received(&sent).await - chrono::Duration::microseconds(1);
    f.arrive(&late, received).await;
    let late = super::writer::LateWrite {
        head: Some((&late, received)),
        reply: Some((*root.id.as_bytes(), &late, received)),
        ..Default::default()
    };
    super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
    let since = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    for id in [f.channel.to_string(), root.id.to_hex()] {
        let row = since.rows.iter().find(|row| row.id == id);
        let row = row.expect("the row changed");
        assert_eq!(preview_text(row), Some("on time"));
        assert!(row.unread);
    }
}

/// A read repairs `other` as it repairs the head. It finds a message whose
/// hand-off was lost, or that a relay from before the column passed over, and
/// falls back to the one before when `other` is deleted.
///
/// Mutations: drop `other` from the arrival probe of `channel_wanting` or
/// `thread_wanting` → RED (`lost`); drop its liveness check there or in the
/// rebuild → RED (after the first deletion).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_read_repairs_what_a_scheduled_message_followed() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let (channel, thread) = (f.channel.to_string(), root.id.to_hex());
    let seen = f.post(&f.other, "seen", 20).await;
    let seen_reply = f.reply(&f.other, &root, "seen reply", 20).await;
    f.mark_through(None, &seen).await;
    f.mark_through(Some(&root), &seen_reply).await;
    let expect = async |unread: bool, step: &str| {
        let want = |text: &str, through: &Event| (text.to_owned(), unread, hex(through));
        assert_eq!(f.seen(&channel).await, want("later", &seen), "{step}");
        assert_eq!(
            f.seen(&thread).await,
            want("later reply", &seen_reply),
            "{step}"
        );
    };

    let first = f.post(&f.other, "first", 30).await;
    let first_reply = f.reply(&f.other, &root, "first reply", 30).await;
    f.delete(&first).await;
    f.delete(&first_reply).await;
    let lost = f.event(&f.other, 9, "lost", 40, vec![]);
    f.lose(&lost, None).await;
    let lost_reply = f.event(&f.other, 9, "lost reply", 41, vec![]);
    f.lose(&lost_reply, Some((&root, false))).await;
    f.release_post("later", 50).await;
    let reply = f.event(&f.me, 9, "later reply", 51, vec![]);
    f.release(&reply, Some((&root, false))).await;
    expect(true, "a lost one is found").await;

    let last = f.event(&f.other, 9, "last", 45, vec![]);
    let last_reply = f.event(&f.other, 9, "last reply", 46, vec![]);
    for (event, reply) in [(&last, None), (&last_reply, Some((&root, false)))] {
        f.lose(event, reply).await;
        // Between the lost one and the scheduled one.
        let after = f.received(&lost_reply).await + chrono::Duration::microseconds(1);
        f.arrive(event, after).await;
    }
    expect(true, "a newer lost one is found").await;
    assert_eq!(f.newest(None).await.1, hex(&last));
    assert_eq!(f.newest(Some(&root)).await.1, hex(&last_reply));
    f.delete(&last).await;
    f.delete(&last_reply).await;
    expect(true, "the one before it is still unread").await;
    f.delete(&lost).await;
    f.delete(&lost_reply).await;
    expect(false, "nothing unread is left").await;
}

/// Deleting `other` leaves the newest message on its row, even when more has
/// happened since than a rebuild reads: reactions in the channel, and diffs in
/// the thread.
///
/// Mutation: clear the whole row when only `other` is deleted → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_deleting_a_message_behind_the_newest_keeps_the_newest() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "my question", 10).await;
    let answer = f.reply(&f.other, &root, "an answer", 20).await;
    let aside = f.post(&f.other, "an aside", 20).await;
    f.reply(&f.me, &root, "thanks", 30).await;
    let newest = f.post(&f.me, "all done", 30).await;
    f.burst(7, None, 40).await;
    f.burst(40008, Some(&root), 50).await;
    f.list().await;
    f.delete(&answer).await;
    f.delete(&aside).await;
    let (channel, thread) = (f.channel.to_string(), root.id.to_hex());
    assert_eq!(
        f.seen(&channel).await,
        ("all done".into(), false, hex(&newest))
    );
    assert_eq!(f.seen(&thread).await.0, "thanks");
    assert_eq!(f.newest(None).await.1, None);
    assert_eq!(f.newest(Some(&root)).await.1, None);
}

/// A relay from before `other` clears a deleted head and leaves `other` behind.
/// One read repairs the row. If `other` is live it is now the head, and the row
/// gets a new `other`. If it is deleted too it is cleared, so the row does not
/// ask for a rebuild on every read.
///
/// Mutations: clear `other` only on a row with a head → RED (still wanting);
/// keep a live one on a row without a head → RED (the head names itself).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_row_an_older_relay_cleared_is_repaired_once() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.other, "a question", 10).await;
    let first = f.reply(&f.other, &root, "first", 20).await;
    let mine = f.post(&f.me, "mine", 30).await;
    let my_reply = f.reply(&f.me, &root, "my reply", 30).await;
    let gone = f.post(&f.other, "gone", 40).await;
    let gone_reply = f.reply(&f.other, &root, "gone reply", 40).await;
    let clear_heads = async || {
        for sql in [
            "UPDATE channel_heads SET head_id = NULL, head_created_at = NULL, \
                head_received_at = NULL, head_pubkey = NULL, head_text = NULL, seen_at = NULL \
             WHERE community_id = $1",
            "UPDATE thread_heads SET activity_at = NULL, activity_id = NULL, \
                activity_created_at = NULL, activity_pubkey = NULL, activity_text = NULL, \
                seen_at = NULL \
             WHERE community_id = $1",
        ] {
            sqlx::query(sql)
                .bind(f.community.as_uuid())
                .execute(&f.pool)
                .await
                .expect("clear the head as an older relay does");
        }
    };
    let me = f.me.public_key().to_bytes();
    let wanting = async || {
        let mut conn = f.pool.acquire().await.expect("connection");
        let channels = fill::wanting_channels(&mut conn, f.community, &me, None).await;
        let threads = fill::wanting_threads(&mut conn, f.community, &me, None).await;
        (
            channels.expect("channels").len(),
            threads.expect("threads").len(),
        )
    };

    // `other` is live, and is the newest message left.
    f.delete(&gone).await;
    f.delete(&gone_reply).await;
    clear_heads().await;
    assert_eq!(f.newest(None).await, (None, hex(&mine)));
    f.list().await;
    assert_eq!(f.newest(None).await, (hex(&mine), hex(&root)));
    assert_eq!(f.newest(Some(&root)).await, (hex(&my_reply), hex(&first)));

    // Every message is deleted, `other` included.
    for event in [&root, &first, &mine, &my_reply] {
        f.delete(event).await;
    }
    clear_heads().await;
    assert_eq!(f.newest(None).await, (None, hex(&root)));
    assert_eq!(wanting().await, (1, 1));
    f.list().await;
    assert_eq!(f.newest(None).await, (None, None));
    assert_eq!(f.newest(Some(&root)).await, (None, None));
    assert_eq!(wanting().await, (0, 0));
}

/// Reading a broadcast reply in its thread still reads the conversation when
/// the author's own scheduled message became the conversation's preview after
/// it. `IntentResult::conversation`, `since`, and thread "mark unread from
/// here" all agree.
///
/// Mutations: check only `head_*` in `HEAD_READ_IN_THREAD`, `changed_sql`, or
/// `head_in_thread` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_broadcast_reply_behind_a_scheduled_message_is_read_in_its_thread() {
    let f = fixture().await;
    f.list().await;
    let root = f.post(&f.me, "root", 10).await;
    let broadcast = f.event(&f.other, 9, "also to channel", 20, vec![]);
    f.store(&broadcast, f.channel, Some((&root, true))).await;
    let scheduled = f.release_post("on time", 30).await;
    assert_eq!(f.newest(None).await, (hex(&scheduled), hex(&broadcast)));
    assert!(f.conversation().await.unread);

    let marker = f.list().await.marker.expect("marker");
    f.age().await;
    let read = f
        .intent_result(ReadIntent::MarkThrough {
            target: f.target(Some(&root)),
            message_id: broadcast.id.to_hex(),
        })
        .await;
    assert_eq!(read.outcome, IntentOutcome::Applied);
    assert!(
        read.conversation,
        "write response must include conversation"
    );
    assert!(!f.conversation().await.unread);

    let page = f
        .read(&Query {
            select: Select::Since(marker),
            ..all()
        })
        .await;
    let conversation = page
        .rows
        .iter()
        .find(|row| row.id == f.channel.to_string())
        .expect("since must report conversation");
    assert!(!conversation.unread);
    assert_eq!(page.totals.expect("totals").channel, 0);

    let unread_from = f
        .intent_result(ReadIntent::MarkUnread {
            target: f.target(Some(&root)),
            message_id: Some(broadcast.id.to_hex()),
        })
        .await;
    assert_eq!(unread_from.outcome, IntentOutcome::Applied);
    assert!(unread_from.conversation);
    assert!(f.conversation().await.unread);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_mixed_batch_promotes_the_live_message_with_its_edit() {
    let f = fixture().await;
    let root = f.post(&f.me, "root", 1).await;
    let other = f.event(&f.other, 9, "first", 10, vec![]);
    let head = f.event(&f.me, 9, "second", 20, vec![]);
    for event in [&other, &head] {
        f.lose(event, Some((&root, true))).await;
    }
    let edit = f.event(
        &f.other,
        40003,
        "edited",
        30,
        vec![Tag::parse(["e", &other.id.to_hex()]).expect("tag")],
    );
    f.lose(&edit, None).await;
    let first = f.received(&other).await;
    let second = f.received(&head).await;
    for deleted in [false, true] {
        if deleted {
            f.delete(&head).await;
        }
        f.forget().await;
        let late = super::writer::LateWrite {
            head: Some((&head, second)),
            other: Some((&other, first)),
            reply: Some((*root.id.as_bytes(), &head, second)),
            ..Default::default()
        };
        super::writer::write_late_for_test(&f.pool, f.community, f.channel, late).await;
        let want = if deleted {
            (hex(&other), None)
        } else {
            (hex(&head), hex(&other))
        };
        assert_eq!(f.newest(None).await, want);
        assert_eq!(f.newest(Some(&root)).await, want);
        assert_eq!(
            f.head_text().await.as_deref(),
            Some(if deleted { "edited" } else { "second" })
        );
    }
}

/// When a channel and thread have no prior `other` (only the author's own
/// posts) and no deletion, losing the first peer broadcast reply before a
/// scheduled broadcast reply is still repaired on the first list read, and a
/// second read needs no further repair. Legacy rows where the author already
/// read through their own post stay untouched (rollout safeguard).
///
/// Mutations: drop `missing_other` from `wanting_channels` or `wanting_threads`
/// → RED (first read returns 0 unread); remove the position gate → RED (legacy
/// row rebuilt on rollout).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_a_read_repairs_the_first_missed_reply_behind_a_scheduled_one() {
    let f = fixture().await;
    let me = f.me.public_key().to_bytes();
    let wanting = async || {
        let mut conn = f.pool.acquire().await.expect("connection");
        let channels = fill::wanting_channels(&mut conn, f.community, &me, None)
            .await
            .expect("wanting channels");
        let threads = fill::wanting_threads(&mut conn, f.community, &me, None)
            .await
            .expect("wanting threads");
        (channels.len(), threads.len())
    };

    // Start with only my own posts in both channel and thread, and warm both rows.
    let root = f.post(&f.me, "my topic", 10).await;
    f.reply(&f.me, &root, "my opening reply", 20).await;
    let initial = f.list().await.totals.expect("totals");
    assert_eq!(
        (initial.channel, initial.thread, initial.mention),
        (0, 0, 0)
    );
    assert_eq!(f.newest(None).await.1, None);
    assert_eq!(f.newest(Some(&root)).await.1, None);

    // Peer's first broadcast reply tagging me misses the activity writer, then my
    // scheduled broadcast reply advances `seen_at` and wins both previews.
    let missed = f.event(&f.other, 9, "ping", 30, vec![f.tag_me()]);
    f.lose(&missed, Some((&root, true))).await;
    let scheduled = f.event(&f.me, 9, "on time", 40, vec![]);
    f.release(&scheduled, Some((&root, true))).await;
    assert_eq!(f.newest(None).await, (hex(&scheduled), None));
    assert_eq!(f.newest(Some(&root)).await, (hex(&scheduled), None));

    // First list read repairs both rows; second read needs no further repair.
    let first = f.list().await.totals.expect("totals");
    assert_eq!((first.channel, first.thread, first.mention), (1, 1, 1));
    assert_eq!(f.newest(None).await, (hex(&scheduled), hex(&missed)));
    assert_eq!(f.newest(Some(&root)).await, (hex(&scheduled), hex(&missed)));
    assert_eq!(wanting().await, (0, 0));
    let second = f.list().await.totals.expect("totals");
    assert_eq!((second.channel, second.thread, second.mention), (1, 1, 1));

    // Rollout safeguard: a live post moves my position past `missed`; simulating
    // a pre-migration row (`other_* = NULL`) does not trigger a rebuild.
    let live = f.event(&f.me, 9, "caught up", 50, vec![]);
    f.store(&live, f.channel, Some((&root, true))).await;
    for sql in [
        "UPDATE channel_heads SET other_id = NULL, other_created_at = NULL, \
            other_received_at = NULL WHERE community_id = $1",
        "UPDATE thread_heads SET other_id = NULL, other_created_at = NULL, \
            other_received_at = NULL WHERE community_id = $1",
    ] {
        sqlx::query(sql)
            .bind(f.community.as_uuid())
            .execute(&f.pool)
            .await
            .expect("simulate pre-migration row");
    }
    assert_eq!(wanting().await, (0, 0));
}

/// A pre-upgrade `thread_heads` row whose cached reply was tagged
/// `["audience","agents"]` gets demoted into `other_id` when the author's
/// scheduled reply lands. It must never produce an unread badge, and the
/// repair probe + cleanup must clear it so any earlier eligible reply is
/// recovered.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_pre_upgrade_agents_only_alternate_is_ignored_and_repaired() {
    let f = fixture().await;
    f.list().await;
    let me = f.me.public_key().to_bytes();
    let agents_tag = Tag::parse(["audience", "agents"]).expect("tag");

    // Thread 1: only earlier reply is agents-only.
    let root1 = f.post(&f.me, "t1", 10).await;
    let quiet1 = f.event(&f.other, 9, "agent note", 20, vec![agents_tag.clone()]);
    f.store(&quiet1, f.channel, Some((&root1, false))).await;
    let q1_at = f.received(&quiet1).await;
    let q1_created = DateTime::from_timestamp(quiet1.created_at.as_secs() as i64, 0).unwrap();
    sqlx::query(
        "INSERT INTO thread_heads (community_id, root_id, channel_id, activity_at, activity_id, \
            activity_created_at, activity_pubkey, activity_text, seen_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $6, clock_timestamp()) \
         ON CONFLICT (community_id, root_id) DO UPDATE SET \
            activity_at = EXCLUDED.activity_at, activity_id = EXCLUDED.activity_id, \
            activity_created_at = EXCLUDED.activity_created_at, \
            activity_pubkey = EXCLUDED.activity_pubkey, activity_text = EXCLUDED.activity_text, \
            other_id = NULL, other_created_at = NULL, other_received_at = NULL, \
            seen_at = EXCLUDED.seen_at, updated_at = clock_timestamp()",
    )
    .bind(f.community.as_uuid())
    .bind(root1.id.as_bytes().as_slice())
    .bind(f.channel)
    .bind(q1_at)
    .bind(quiet1.id.as_bytes().as_slice())
    .bind(q1_created)
    .bind(f.other.public_key().to_bytes().as_slice())
    .bind("agent note")
    .execute(&f.pool)
    .await
    .expect("seed pre-upgrade thread head");
    let sched1 = f.event(&f.me, 9, "scheduled 1", 30, vec![]);
    f.release(&sched1, Some((&root1, false))).await;
    assert_eq!(f.newest(Some(&root1)).await, (hex(&sched1), hex(&quiet1)));
    assert!(!f.row(&root1.id.to_hex()).await.unread);
    assert_eq!(f.newest(Some(&root1)).await, (hex(&sched1), None));

    // Thread 2: an eligible reply precedes the pre-upgrade agents-only reply.
    let root2 = f.post(&f.me, "t2", 40).await;
    let earlier = f.reply(&f.other, &root2, "real reply", 50).await;
    let quiet2 = f.event(&f.other, 9, "agent note 2", 60, vec![agents_tag]);
    f.store(&quiet2, f.channel, Some((&root2, false))).await;
    let q2_at = f.received(&quiet2).await;
    let q2_created = DateTime::from_timestamp(quiet2.created_at.as_secs() as i64, 0).unwrap();
    sqlx::query(
        "UPDATE thread_heads SET activity_at = $3, activity_id = $4, activity_created_at = $5, \
            activity_pubkey = $6, activity_text = 'agent note 2', \
            other_id = NULL, other_created_at = NULL, other_received_at = NULL, \
            seen_at = $5, updated_at = clock_timestamp() \
         WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(root2.id.as_bytes().as_slice())
    .bind(q2_at)
    .bind(quiet2.id.as_bytes().as_slice())
    .bind(q2_created)
    .bind(f.other.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("seed pre-upgrade thread head 2");
    let sched2 = f.event(&f.me, 9, "scheduled 2", 70, vec![]);
    f.release(&sched2, Some((&root2, false))).await;
    assert_eq!(f.newest(Some(&root2)).await, (hex(&sched2), hex(&quiet2)));
    assert!(f.row(&root2.id.to_hex()).await.unread);
    assert_eq!(f.newest(Some(&root2)).await, (hex(&sched2), hex(&earlier)));

    let mut conn = f.pool.acquire().await.expect("connection");
    let threads = fill::wanting_threads(&mut conn, f.community, &me, None)
        .await
        .expect("wanting threads");
    assert!(threads.is_empty());
}

/// In a DM, a reply that earns attention makes every current member part of
/// its thread even when the sender replies on their own message without
/// tagging anyone. The same reply in a regular channel, or an agents-only
/// reply in a DM, leaves the other member off the thread.
///
/// Mutations: drop the DM branch in `apply_people` → RED (missing from `me`'s
/// list and `since`); drop `chan.channel_type = 'dm'` → RED (channel reply
/// leaks into `me`'s list); drop the `thread.newest.head.is_some()` filter →
/// RED (agents-only DM reply engages `me`).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_dm_reply_on_senders_own_message_is_unread_for_other_members() {
    let mut f = fixture().await;
    let channel = f.channel;
    f = f.in_a_dm().await;
    let dm = f.channel;
    // Start both accounts before any message arrives.
    let start = f.list().await.marker.expect("marker");
    f.db.activity(
        f.community,
        &f.other.public_key(),
        DEFAULT_RETENTION_SECONDS,
        &all(),
    )
    .await
    .expect("start sender account");

    // 1. DM: sender replies on their own message without tagging `me`.
    let dm_root = f.post(&f.other, "dm root", 10).await;
    let dm_reply = f.reply(&f.other, &dm_root, "dm follow-up", 20).await;
    let changed = f
        .read(&Query {
            select: Select::Since(start),
            ..all()
        })
        .await;
    let thread_row = changed
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Thread && row.id == dm_root.id.to_hex())
        .expect("dm thread returned by since");
    assert!(thread_row.unread);
    assert_eq!(
        thread_row.preview.as_ref().map(|p| p.id.as_str()),
        Some(dm_reply.id.to_hex().as_str())
    );
    assert_eq!(changed.totals.expect("totals").thread, 1);
    assert!(f.row(&dm_root.id.to_hex()).await.unread);

    // Sender's own read position still advanced: the thread is read for them.
    let sender_page =
        f.db.activity(
            f.community,
            &f.other.public_key(),
            DEFAULT_RETENTION_SECONDS,
            &all(),
        )
        .await
        .expect("sender list");
    let sender_thread = sender_page
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Thread && row.id == dm_root.id.to_hex())
        .expect("dm thread listed for sender");
    assert!(!sender_thread.unread);
    assert_eq!(anchor(sender_thread).0, hex(&dm_reply));

    // 2. Regular channel: the same self-reply does not list or unread for `me`.
    let ch_root = f.event(&f.other, 9, "channel root", 30, vec![]);
    f.store(&ch_root, channel, None).await;
    let ch_reply = f.event(&f.other, 9, "channel follow-up", 40, vec![]);
    f.store(&ch_reply, channel, Some((&ch_root, false))).await;
    assert!(!f.listed(&ch_root).await);

    // 3. DM, agents-only reply: stays silent and does not list for `me`.
    let quiet_root = f.post(&f.other, "dm quiet root", 50).await;
    let agents_tag = Tag::parse(["audience", "agents"]).expect("audience tag");
    let quiet_reply = f.event(&f.other, 9, "agents only", 60, vec![agents_tag]);
    f.store(&quiet_reply, dm, Some((&quiet_root, false))).await;
    assert!(!f.listed(&quiet_root).await);
    assert_eq!(f.list().await.totals.expect("totals").thread, 1);

    // 4. DM, agents-only reply on an existing thread with an earlier reply for
    // everyone: still stays silent and does not re-engage `me`.
    sqlx::query(
        "DELETE FROM personal_read_frontiers WHERE community_id = $1 AND root_id <> ''::bytea",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("clear thread frontiers");
    assert!(!f.listed(&dm_root).await);
    let agents_tag = Tag::parse(["audience", "agents"]).expect("audience tag");
    let quiet = f.event(&f.other, 9, "agents only again", 70, vec![agents_tag]);
    f.store(&quiet, dm, Some((&dm_root, false))).await;
    assert!(!f.listed(&dm_root).await);
}

/// Live DM member expansion caps `(member, thread)` pairs at `MAX_STAGED_PEOPLE`
/// (1,024) in `(root, pubkey)` order and reports truncation, even when a DM has
/// more than 1,024 members (agents do not count toward the 9-person DM limit).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_dm_live_member_expansion_caps_pairs_and_reports_truncation() {
    let f = fixture().await.in_a_dm().await;
    let dm = f.channel;
    let mut author = [0u8; 32];
    author[31] = 1;
    // Replace the fixture's DM members with deterministic pubkeys 1..=600,
    // plus one writer-role member and one removed member.
    sqlx::query("DELETE FROM channel_members WHERE community_id = $1 AND channel_id = $2")
        .bind(f.community.as_uuid())
        .bind(dm)
        .execute(&f.pool)
        .await
        .expect("clear dm members");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey) \
         SELECT $1, $2, decode(lpad(to_hex(i), 64, '0'), 'hex') \
         FROM generate_series(1, 600) AS i",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .execute(&f.pool)
    .await
    .expect("seed 600 members");
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey, role, removed_at) VALUES \
         ($1, $2, decode(lpad(to_hex(9001), 64, '0'), 'hex'), 'writer', NULL), \
         ($1, $2, decode(lpad(to_hex(9002), 64, '0'), 'hex'), 'member', clock_timestamp())",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .execute(&f.pool)
    .await
    .expect("seed writer and removed");

    let root_a = [0x10u8; 32];
    let root_b = [0x20u8; 32];

    // 600 members x 1 root = 600 <= 1,024: no truncation, writer/removed excluded.
    let truncated =
        super::writer::apply_dm_roots_for_test(&f.pool, f.community, dm, author, &[root_a])
            .await
            .expect("apply 1 root");
    assert!(!truncated);
    let count_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_a.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count root_a");
    assert_eq!(count_a, 600);

    // 600 members x 2 roots = 1,200 > 1,024: truncated; root_a gets all 600,
    // root_b gets the lowest 424 pubkeys.
    sqlx::query(
        "DELETE FROM personal_read_frontiers WHERE community_id = $1 AND root_id <> ''::bytea",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("clear frontiers");
    let truncated =
        super::writer::apply_dm_roots_for_test(&f.pool, f.community, dm, author, &[root_a, root_b])
            .await
            .expect("apply 2 roots");
    assert!(truncated);
    let count_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_a.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count root_a");
    let count_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_b.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count root_b");
    assert_eq!((count_a, count_b), (600, 424));

    // 1,025 members x 2 roots: root_a caps at 1,024 lowest pubkeys (1,025th
    // excluded), root_b keeps only the explicit author row, and truncation fires.
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey) \
         SELECT $1, $2, decode(lpad(to_hex(i), 64, '0'), 'hex') \
         FROM generate_series(601, 1025) AS i",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .execute(&f.pool)
    .await
    .expect("seed up to 1025 members");
    sqlx::query(
        "DELETE FROM personal_read_frontiers WHERE community_id = $1 AND root_id <> ''::bytea",
    )
    .bind(f.community.as_uuid())
    .execute(&f.pool)
    .await
    .expect("clear frontiers");
    let truncated =
        super::writer::apply_dm_roots_for_test(&f.pool, f.community, dm, author, &[root_a, root_b])
            .await
            .expect("apply 2 roots on 1025-member dm");
    assert!(truncated);
    let count_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_a.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count root_a");
    let count_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_b.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("count root_b");
    let has_1025: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM personal_read_frontiers \
         WHERE community_id = $1 AND channel_id = $2 AND root_id = $3 \
           AND actor = decode(lpad(to_hex(1025), 64, '0'), 'hex'))",
    )
    .bind(f.community.as_uuid())
    .bind(dm)
    .bind(root_a.as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("check 1025th member");
    assert_eq!((count_a, count_b, has_1025), (1024, 1, false));
}

/// When a DM reply's personal rows land but its shared `thread_heads` write
/// retries after lock contention, merging a later unrelated post into the
/// retrying batch must not re-expand the old thread against the current DM
/// roster: existing members' `engaged_at` must stay put, and a member added
/// between attempts must not receive an unread thread row.
///
/// Mutation: derive `dm_roots` from `thread.newest.head.is_some()` instead of
/// `thread.engage_dm_members` (or omit clearing `engage_dm_members` on
/// `!people_unwritten`) → RED (old `engaged_at` moves and `late_joiner` gets a
/// frontier row for `dm_root`).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn activity_dm_shared_retry_does_not_replay_member_expansion() {
    let f = fixture().await.in_a_dm().await;
    f.list().await;
    let dm_root = f.post(&f.other, "dm root", 10).await;
    let _first = f.reply(&f.other, &dm_root, "first reply", 20).await;

    // Hold the shared thread_heads row so attempt 1 commits personal rows
    // (including DM member expansion) while the shared write times out and
    // queues a retry.
    let mut holder = f.pool.begin().await.expect("begin holder");
    sqlx::query("SELECT 1 FROM thread_heads WHERE community_id = $1 AND root_id = $2 FOR UPDATE")
        .bind(f.community.as_uuid())
        .bind(dm_root.id.as_bytes().as_slice())
        .execute(&mut *holder)
        .await
        .expect("hold thread_heads row");

    let dm_reply = f.event(&f.other, 9, "second reply", 30, vec![]);
    f.insert(&dm_reply, f.channel, Some((&dm_root, false)))
        .await;

    // Wait until attempt 1 commits personal rows (and therefore already rolled
    // back its failed shared-row savepoint and queued the shared-only retry).
    let sender_position = |root: Vec<u8>| {
        let (pool, community, channel) = (f.pool.clone(), f.community, f.channel);
        let sender = f.other.public_key().to_bytes();
        async move {
            sqlx::query_scalar::<_, Option<Vec<u8>>>(
                "SELECT through_message_id FROM personal_read_frontiers \
                 WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = $4",
            )
            .bind(community.as_uuid())
            .bind(sender.as_slice())
            .bind(channel)
            .bind(&root)
            .fetch_optional(&pool)
            .await
            .expect("sender position")
            .flatten()
        }
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while sender_position(dm_root.id.as_bytes().to_vec())
        .await
        .as_deref()
        != Some(dm_reply.id.as_bytes().as_slice())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "attempt 1 committed personal rows"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let me = f.me.public_key().to_bytes();
    let engaged_before: DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT engaged_at FROM personal_read_frontiers \
         WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = $4",
    )
    .bind(f.community.as_uuid())
    .bind(me.as_slice())
    .bind(f.channel)
    .bind(dm_root.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("engaged_at after attempt 1");

    // Add a new DM member between attempts and post an unrelated top-level
    // message while `holder` still pins `thread_heads`, so `later` merges with
    // the retrying `dm_root` and triggers `apply_people` again.
    let late_joiner = Keys::generate();
    sqlx::query(
        "INSERT INTO channel_members (community_id, channel_id, pubkey) VALUES ($1, $2, $3)",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .bind(late_joiner.public_key().to_bytes().as_slice())
    .execute(&f.pool)
    .await
    .expect("add late joiner");
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;

    let later = f.event(&f.other, 9, "unrelated top-level", 40, vec![]);
    f.insert(&later, f.channel, None).await;

    // Wait for the merged retry's `apply_people` to commit `later`'s personal
    // row while `holder` still forces `dm_root` to remain in `staged.threads`.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while sender_position(Vec::new()).await.as_deref() != Some(later.id.as_bytes().as_slice()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "merged retry committed later's personal row"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    holder.rollback().await.expect("release thread_heads row");
    assert!(flush_pending(std::time::Duration::from_secs(10)).await);

    // The shared retry succeeded for both the old thread and the new post.
    let thread_head: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT activity_id FROM thread_heads WHERE community_id = $1 AND root_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(dm_root.id.as_bytes().as_slice())
    .fetch_optional(&f.pool)
    .await
    .expect("thread head")
    .flatten();
    assert_eq!(
        thread_head.as_deref(),
        Some(dm_reply.id.as_bytes().as_slice())
    );
    let channel_head: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT head_id FROM channel_heads WHERE community_id = $1 AND channel_id = $2",
    )
    .bind(f.community.as_uuid())
    .bind(f.channel)
    .fetch_optional(&f.pool)
    .await
    .expect("channel head")
    .flatten();
    assert_eq!(
        channel_head.as_deref(),
        Some(later.id.as_bytes().as_slice())
    );

    // The old DM root was NOT re-expanded on the merged retry.
    let engaged_after: DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT engaged_at FROM personal_read_frontiers \
         WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = $4",
    )
    .bind(f.community.as_uuid())
    .bind(me.as_slice())
    .bind(f.channel)
    .bind(dm_root.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("engaged_at after retry");
    assert_eq!(
        engaged_after, engaged_before,
        "shared-only retry must not re-engage existing DM members on old root"
    );
    let late_joiner_has_row: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM personal_read_frontiers \
         WHERE community_id = $1 AND actor = $2 AND channel_id = $3 AND root_id = $4)",
    )
    .bind(f.community.as_uuid())
    .bind(late_joiner.public_key().to_bytes().as_slice())
    .bind(f.channel)
    .bind(dm_root.id.as_bytes().as_slice())
    .fetch_one(&f.pool)
    .await
    .expect("late joiner frontier");
    assert!(
        !late_joiner_has_row,
        "member added between retry attempts must not get an unread row for the old DM thread"
    );
}
