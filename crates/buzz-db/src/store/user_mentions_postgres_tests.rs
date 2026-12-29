//! PostgreSQL contract for the per-user mentions index: what the event's
//! transaction writes, what the worker writes and in whose transaction, and
//! how the index converges when items arrive in any order or a worker stops
//! half way. The community-deletion fence and purge are covered in
//! `deletion::postgres_tests::user_mentions_are_fenced_and_purged`, and user
//! deletion in `user_deletion::content_batches::user_mentions_postgres_tests`.

use std::time::Duration;

use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;
use uuid::Uuid;

use crate::outbox::{ClaimedItem, Finish, NewOutboxItem};
use crate::user_mentions::{Applied, UserMentionIndexer, OUTBOX_KIND, RECIPIENTS_PER_ITEM};
use crate::{Db, DbError, Scope, WriteScope};

const LEASE: Duration = Duration::from_secs(300);

#[path = "user_mentions_activation_postgres_tests.rs"]
mod activation_postgres_tests;

#[path = "user_mentions_backfill_postgres_tests.rs"]
mod backfill_postgres_tests;

struct Fixture {
    db: Db,
    community: CommunityId,
    channel: Uuid,
    _scratch: Option<crate::test_support::ScratchDb>,
}

/// A fixture on the shared test database with the index activated, as a
/// relay with the feature on leaves it.
async fn fixture() -> Fixture {
    let f = fixture_on(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(8)
            .connect(&crate::test_support::database_url())
            .await
            .expect("test database"),
        None,
    )
    .await;
    crate::user_mentions::activate(&f.db.pool)
        .await
        .expect("activate the index");
    f
}

/// A fixture on a database of its own that nobody has activated.
async fn inactive_fixture() -> Fixture {
    let (pool, scratch) = crate::test_support::ScratchDb::migrated(
        &crate::test_support::database_url(),
        "mentions_marker",
    )
    .await;
    fixture_on(pool, Some(scratch)).await
}

async fn fixture_on(pool: PgPool, scratch: Option<crate::test_support::ScratchDb>) -> Fixture {
    let db = Db::from_pool(pool);
    let community = Uuid::new_v4();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community)
        .bind(format!("user-mentions-{}.example", community.simple()))
        .execute(&db.pool)
        .await
        .expect("community");
    Fixture {
        db,
        community: CommunityId::from_uuid(community),
        channel: Uuid::new_v4(),
        _scratch: scratch,
    }
}

fn mention(keys: &Keys) -> Tag {
    Tag::parse(["p", keys.public_key().to_hex().as_str()]).expect("p tag")
}

fn event(kind: u16, content: &str, tags: Vec<Tag>, secs: u64) -> nostr::Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(tags)
        .custom_created_at(Timestamp::from(secs))
        .sign_with_keys(&Keys::generate())
        .expect("signed event")
}

fn now() -> u64 {
    Timestamp::now().as_secs()
}

impl Fixture {
    /// Store `event` in the channel and index its mentions, as a message
    /// write does, in one channel-scoped transaction.
    async fn write_message(&self, event: &nostr::Event, commit: bool) {
        let mut tx = crate::begin_community_event_write_transaction(
            &self.db.pool,
            WriteScope::Channel(self.community, self.channel),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("admit message write");
        crate::event::insert_event_in_transaction(&mut tx, event, Some(self.channel))
            .await
            .expect("insert event");
        crate::insert_mentions_in_transaction(&mut tx, event, Some(self.channel))
            .await
            .expect("index mentions");
        if commit {
            tx.commit().await.expect("commit");
        } else {
            tx.rollback().await.expect("rollback");
        }
    }

    async fn claim(&self, scope: &Scope) -> Vec<ClaimedItem> {
        self.db
            .outbox_store()
            .claim_due(scope, &[OUTBOX_KIND], 100, LEASE)
            .await
            .expect("claim")
            .items
    }

    async fn done(&self, item: &ClaimedItem) {
        self.db
            .outbox_store()
            .finish(item, Finish::Done { keep: false })
            .await
            .expect("finish");
    }

    async fn user_rows(&self, event_id: &[u8]) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT pubkey_hex FROM user_mentions \
             WHERE community_id = $1 AND event_id = $2 ORDER BY pubkey_hex",
        )
        .bind(self.community.as_uuid())
        .bind(event_id)
        .fetch_all(&self.db.pool)
        .await
        .expect("user rows")
    }

    async fn all_user_rows(&self) -> i64 {
        count(
            &self.db.pool,
            "SELECT count(*) FROM user_mentions WHERE community_id = $1",
            self.community,
        )
        .await
    }

    /// The queued items: channel and recipients, smallest recipient list
    /// last, so a test can read them in a stable order.
    async fn outbox_items(&self) -> Vec<(Uuid, Vec<String>)> {
        let rows: Vec<(Uuid, serde_json::Value)> = sqlx::query_as(
            "SELECT channel_id, payload FROM outbox \
             WHERE community_id = $1 AND kind = $2 ORDER BY id",
        )
        .bind(self.community.as_uuid())
        .bind(OUTBOX_KIND)
        .fetch_all(&self.db.pool)
        .await
        .expect("outbox items");
        rows.into_iter()
            .map(|(channel, payload)| (channel, recipients(&payload)))
            .collect()
    }

    fn indexer(&self) -> UserMentionIndexer {
        self.db.user_mention_indexer()
    }
}

async fn count(pool: &PgPool, sql: &'static str, community: CommunityId) -> i64 {
    sqlx::query_scalar(sql)
        .bind(community.as_uuid())
        .fetch_one(pool)
        .await
        .expect("count")
}

fn recipients(payload: &serde_json::Value) -> Vec<String> {
    let mut recipients: Vec<String> = payload["recipients"]
        .as_array()
        .expect("recipients")
        .iter()
        .map(|recipient| recipient.as_str().expect("recipient").to_owned())
        .collect();
    recipients.sort();
    recipients
}

fn hex_id(event: &nostr::Event) -> String {
    hex::encode(event.id.as_bytes())
}

fn sorted(keys: &[&Keys]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|key| key.public_key().to_hex()).collect();
    keys.sort();
    keys
}

/// The payload of an item for `event` and `recipients`.
fn payload(event: &nostr::Event, recipients: &[&Keys]) -> serde_json::Value {
    serde_json::json!({
        "id": hex_id(event),
        "created_at": event.created_at.as_secs(),
        "recipients": sorted(recipients),
    })
}

impl Fixture {
    /// Run the production reconcile for `event` and `recipients`, as a
    /// finished item would.
    async fn index(&self, event: &nostr::Event, recipients: &[&Keys]) -> Applied {
        self.indexer()
            .reconcile(self.community, &payload(event, recipients), || async {})
            .await
            .expect("reconcile")
    }

    /// Replace a contact list: the removal path of the old head.
    async fn replace_contact_list(
        &self,
        author: &Keys,
        mentioned: &[&Keys],
        secs: u64,
    ) -> nostr::Event {
        let event = EventBuilder::new(Kind::ContactList, "")
            .tags(mentioned.iter().map(|key| mention(key)))
            .custom_created_at(Timestamp::from(secs))
            .sign_with_keys(author)
            .expect("contact list");
        self.db
            .replace_addressable_event(Scope::Home(self.community), &event)
            .await
            .expect("replace");
        event
    }

    async fn claim_home(&self) -> Vec<ClaimedItem> {
        self.claim(&Scope::Home(self.community)).await
    }
}

/// The event's transaction writes the event, its `event_mentions` rows and
/// outbox items that name the recipients, and never a `user_mentions` row. A
/// rolled-back write leaves no item.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_event_transaction_queues_an_item_and_writes_no_user_rows() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let message = event(9, "hi", vec![mention(&a), mention(&b), mention(&a)], now());
    f.write_message(&message, true).await;
    let rolled_back = event(9, "no", vec![mention(&a)], now());
    f.write_message(&rolled_back, false).await;

    assert_eq!(
        count(
            &f.db.pool,
            "SELECT count(*) FROM event_mentions WHERE community_id = $1",
            f.community
        )
        .await,
        2
    );
    assert_eq!(
        f.all_user_rows().await,
        0,
        "the event transaction never writes user rows"
    );
    assert_eq!(
        f.outbox_items().await,
        vec![(f.channel, sorted(&[&a, &b]))],
        "one item for the committed write, naming its recipients once; none for the rolled-back one"
    );
}

/// An event with no mention queues nothing, so the write path pays nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_event_without_mentions_queues_nothing() {
    let f = fixture().await;
    f.write_message(&event(9, "plain", vec![], now()), true)
        .await;
    assert!(f.outbox_items().await.is_empty());
}

/// The worker writes each mentioned user's row in that user's transaction,
/// and a second run of the same item, as after a crash before it finished,
/// changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn applying_an_item_twice_leaves_one_row_per_user() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let message = event(9, "hi", vec![mention(&a), mention(&b)], now());
    f.write_message(&message, true).await;

    let items = f.claim(&Scope::Channel(f.community, f.channel)).await;
    assert_eq!(items.len(), 1);
    let indexer = f.indexer();
    assert_eq!(
        indexer.apply(&items[0]).await.expect("first apply"),
        Applied::Done
    );
    assert_eq!(
        indexer
            .apply(&items[0])
            .await
            .expect("second apply, after a crash"),
        Applied::Done
    );

    assert_eq!(f.user_rows(message.id.as_bytes()).await, sorted(&[&a, &b]));
    let (channel, kind): (Uuid, i32) = sqlx::query_as(
        "SELECT channel_id, event_kind FROM user_mentions \
         WHERE community_id = $1 AND event_id = $2 LIMIT 1",
    )
    .bind(f.community.as_uuid())
    .bind(message.id.as_bytes().as_slice())
    .fetch_one(&f.db.pool)
    .await
    .expect("row");
    assert_eq!((channel, kind), (f.channel, 9));
    f.done(&items[0]).await;
    assert!(
        f.outbox_items().await.is_empty(),
        "a finished item is deleted"
    );
}

/// A row is written only in the transaction of its own user.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_user_row_is_refused_outside_that_users_transaction() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let mut broad = crate::begin_community_event_write_transaction(
        &f.db.pool,
        WriteScope::Community(f.community),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("community transaction");
    let refused =
        crate::user_mentions::delete_rows(&mut broad, &a.public_key().to_hex(), &[0_u8; 32])
            .await
            .expect_err("a community transaction may not write user rows");
    assert!(matches!(refused, DbError::InvalidData(_)), "{refused:?}");
    broad.rollback().await.expect("rollback");

    let mut other = crate::begin_community_event_write_transaction(
        &f.db.pool,
        WriteScope::User(f.community, b.public_key()),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .expect("other user's transaction");
    let refused =
        crate::user_mentions::delete_rows(&mut other, &a.public_key().to_hex(), &[0_u8; 32])
            .await
            .expect_err("another user's transaction may not write this user's rows");
    assert!(matches!(refused, DbError::InvalidData(_)), "{refused:?}");
    other.rollback().await.expect("rollback");
}

/// A removal path queues a cleanup item in its own transaction, naming the
/// recipients whose mention rows it deleted, and deletes no user row; the
/// worker applies it. Superseding a replaceable event is the removal path
/// here. One recipient has a row and the other does not yet: the item names
/// both, and nothing looks a user up by event key.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_superseding_write_queues_cleanup_that_names_its_recipients() {
    let f = fixture().await;
    let (a, b, c) = (Keys::generate(), Keys::generate(), Keys::generate());
    let author = Keys::generate();
    let first = f.replace_contact_list(&author, &[&a, &b], now() - 10).await;
    // Only `a` has been indexed when the list is replaced.
    for item in f.claim_home().await {
        f.done(&item).await;
    }
    assert_eq!(f.index(&first, &[&a]).await, Applied::Done);
    assert_eq!(f.user_rows(first.id.as_bytes()).await, sorted(&[&a]));

    let second = f.replace_contact_list(&author, &[&c], now()).await;
    assert_eq!(
        f.user_rows(first.id.as_bytes()).await,
        sorted(&[&a]),
        "the superseding transaction deletes no user row"
    );
    let mut queued = f.outbox_items().await;
    queued.sort();
    let mut want = vec![
        (Uuid::nil(), sorted(&[&c])),
        (Uuid::nil(), sorted(&[&a, &b])),
    ];
    want.sort();
    assert_eq!(
        queued, want,
        "the new head's recipients, and the old head's recipients"
    );
    for item in f.claim_home().await {
        assert_eq!(
            f.indexer().apply(&item).await.expect("apply"),
            Applied::Done
        );
    }
    assert!(f.user_rows(first.id.as_bytes()).await.is_empty());
    assert_eq!(f.user_rows(second.id.as_bytes()).await, sorted(&[&c]));
}

/// Superseding a NIP-33 parameterized event queues a cleanup of the old
/// version, carrying its recipients, and deletes no user row itself.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_parameterized_replacement_queues_cleanup_of_the_old_version() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let home = Scope::Home(f.community);
    let author = Keys::generate();
    let sign = |who: &Keys, secs: u64| {
        EventBuilder::new(Kind::Custom(30023), "")
            .tags([Tag::identifier("doc"), mention(who)])
            .custom_created_at(Timestamp::from(secs))
            .sign_with_keys(&author)
            .expect("parameterized event")
    };
    let (first, second) = (sign(&a, now() - 10), sign(&b, now()));
    f.db.replace_parameterized_event(home.clone(), &first, "doc")
        .await
        .expect("first");
    for item in f.claim(&home).await {
        f.indexer().apply(&item).await.expect("apply add");
        f.done(&item).await;
    }
    assert_eq!(f.user_rows(first.id.as_bytes()).await.len(), 1);

    f.db.replace_parameterized_event(home.clone(), &second, "doc")
        .await
        .expect("second");
    assert_eq!(
        f.user_rows(first.id.as_bytes()).await.len(),
        1,
        "the replacing transaction deletes no user row"
    );
    let items = f.claim(&home).await;
    let remove = items
        .iter()
        .find(|item| item.payload["id"] == hex_id(&first))
        .expect("an item for the old version");
    assert_eq!(recipients(&remove.payload), sorted(&[&a]));
    f.indexer().apply(remove).await.expect("apply cleanup");
    assert!(f.user_rows(first.id.as_bytes()).await.is_empty());
}

/// The cleanup item processed before the item that indexes the event leaves
/// no row, and so does the order the other way: both read the truth, which
/// says the event is gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn items_of_a_removed_event_leave_no_row_in_either_order() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let author = Keys::generate();
    let first = f.replace_contact_list(&author, &[&a], now() - 10).await;
    f.replace_contact_list(&author, &[&b], now()).await;

    // The add of the first list and the cleanup the replacement queued: two
    // items that name the first list, and one for the second list.
    let items = f.claim_home().await;
    let for_first: Vec<_> = items
        .iter()
        .filter(|item| item.payload["id"] == hex_id(&first))
        .collect();
    assert_eq!(for_first.len(), 2);
    let indexer = f.indexer();
    for order in [[0, 1], [1, 0]] {
        for index in order {
            indexer.apply(for_first[index]).await.expect("apply");
            assert!(f.user_rows(first.id.as_bytes()).await.is_empty());
        }
    }
}

/// A worker that stops after a user write and before its second look is
/// retried through `apply`. The retry reads the truth, finds the event gone
/// and takes the row back: an early return for a missing event would leave
/// it forever.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_after_a_crash_between_the_write_and_the_second_look_takes_the_row_back() {
    let f = fixture().await;
    let (a, b) = (Keys::generate(), Keys::generate());
    let author = Keys::generate();
    let first = f.replace_contact_list(&author, &[&a], now() - 10).await;
    let items = f.claim_home().await;
    let add = items
        .iter()
        .find(|item| item.payload["id"] == hex_id(&first))
        .expect("the add of the first list")
        .clone();
    // The add reads the truth while the list is live.
    let indexer = f.indexer();
    let reconcile = UserMentionIndexer::parse(&add.payload).expect("payload");
    let truth = indexer.truth(f.community, &reconcile).await.expect("truth");
    assert_eq!(truth.len(), 1, "the list is live when the add reads it");

    // The list is replaced and the cleanup runs, before the add writes.
    f.replace_contact_list(&author, &[&b], now()).await;
    let later = f.claim_home().await;
    let cleanup = later
        .iter()
        .find(|item| item.payload["id"] == hex_id(&first))
        .expect("the cleanup of the first list");
    indexer.apply(cleanup).await.expect("cleanup finds no row");
    assert!(f.user_rows(first.id.as_bytes()).await.is_empty());

    // The add writes its late row, then its worker stops.
    indexer
        .write(f.community, &reconcile, &truth)
        .await
        .expect("late write");
    assert_eq!(
        f.user_rows(first.id.as_bytes()).await,
        sorted(&[&a]),
        "the late write left a row for the removed list"
    );

    // The retry of the same item repairs it.
    assert_eq!(indexer.apply(&add).await.expect("retry"), Applied::Done);
    assert!(
        f.user_rows(first.id.as_bytes()).await.is_empty(),
        "the retry took the late row back"
    );
}

/// If the event changes between the user writes and the second look, the
/// item is not finished: it reports `Changed`, and a retry converges.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_change_during_the_run_makes_the_item_retry() {
    let f = fixture().await;
    let a = Keys::generate();
    let message = event(9, "hi", vec![mention(&a)], now());
    f.write_message(&message, true).await;
    let items = f.claim(&Scope::Channel(f.community, f.channel)).await;
    let indexer = f.indexer();
    let id = message.id.as_bytes().as_slice().to_vec();

    let applied = indexer
        .apply_with(&items[0], || async {
            sqlx::query("DELETE FROM events WHERE community_id = $1 AND id = $2")
                .bind(f.community.as_uuid())
                .bind(&id)
                .execute(&f.db.pool)
                .await
                .expect("remove the event");
        })
        .await
        .expect("apply");
    assert_eq!(applied, Applied::Changed);
    assert_eq!(f.user_rows(&id).await.len(), 1, "the late row is there");
    assert_eq!(
        indexer.apply(&items[0]).await.expect("retry"),
        Applied::Done
    );
    assert!(f.user_rows(&id).await.is_empty());
}

/// A roster-sized event queues items of bounded size. Each is a bounded
/// amount of work for one lease, so retries after a lease ends make progress
/// and the tail is reached.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_roster_sized_event_is_split_into_bounded_items_that_finish_across_leases() {
    let f = fixture().await;
    let members: Vec<Keys> = (0..(2 * RECIPIENTS_PER_ITEM + 50))
        .map(|_| Keys::generate())
        .collect();
    let message = event(9, "roster", members.iter().map(mention).collect(), now());
    f.write_message(&message, true).await;

    let queued = f.outbox_items().await;
    let mut sizes: Vec<usize> = queued
        .iter()
        .map(|(_, recipients)| recipients.len())
        .collect();
    sizes.sort();
    assert_eq!(sizes, vec![50, RECIPIENTS_PER_ITEM, RECIPIENTS_PER_ITEM]);

    // A worker takes every item on a short lease and finishes one.
    let scope = Scope::Channel(f.community, f.channel);
    let short = Duration::from_secs(1);
    let claimed =
        f.db.outbox_store()
            .claim_due(&scope, &[OUTBOX_KIND], 100, short)
            .await
            .expect("claim")
            .items;
    assert_eq!(claimed.len(), 3);
    let smallest = claimed
        .iter()
        .min_by_key(|item| recipients(&item.payload).len())
        .expect("an item")
        .clone();
    f.indexer().apply(&smallest).await.expect("apply");
    f.done(&smallest).await;
    assert_eq!(f.all_user_rows().await, 50);

    // The worker stops; the other leases end; the next claim gets the rest.
    tokio::time::sleep(short + Duration::from_millis(300)).await;
    let rest =
        f.db.outbox_store()
            .claim_due(&scope, &[OUTBOX_KIND], 100, LEASE)
            .await
            .expect("claim again")
            .items;
    assert_eq!(rest.len(), 2, "the unfinished items are due again");
    for item in &rest {
        assert_eq!(item.attempt, 2);
        f.indexer().apply(item).await.expect("apply");
        f.done(item).await;
    }
    assert_eq!(
        f.all_user_rows().await,
        i64::try_from(members.len()).expect("count"),
        "every recipient is indexed, tail included"
    );
}

/// An item that cannot be read is an error no retry will fix.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unreadable_item_is_invalid_data() {
    let f = fixture().await;
    for (n, payload) in [
        serde_json::json!({"id": "zz", "created_at": 1, "recipients": []}),
        serde_json::json!({"id": "ab".repeat(32), "created_at": 1, "recipients": ["nope"]}),
        serde_json::json!({"op": "add", "id": "ab".repeat(32)}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut tx = crate::begin_community_write_transaction(
            &f.db.pool,
            f.community,
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("admit");
        crate::outbox::enqueue_in_transaction(
            &mut tx,
            &NewOutboxItem {
                channel_id: None,
                kind: OUTBOX_KIND,
                dedup_key: Some(&format!("bad:{n}")),
                payload: &payload,
                max_attempts: 3,
                run_after: Duration::ZERO,
                expires_after: None,
            },
        )
        .await
        .expect("enqueue");
        tx.commit().await.expect("commit");
    }
    let items = f.claim(&Scope::Home(f.community)).await;
    assert_eq!(items.len(), 3);
    for item in &items {
        let error = f.indexer().apply(item).await.expect_err("bad item");
        assert!(matches!(error, DbError::InvalidData(_)), "{error:?}");
    }
}

fn mesh_status(author: &Keys, d: &str, who: &Keys, secs: u64) -> nostr::Event {
    EventBuilder::new(Kind::Custom(30003), "")
        .tags([
            Tag::identifier(d),
            Tag::parse(["k", "buzz-mesh-status"]).expect("k tag"),
            mention(who),
        ])
        .custom_created_at(Timestamp::from(secs))
        .sign_with_keys(author)
        .expect("mesh status event")
}

/// After a removal: the event is gone, its user row is not yet, one cleanup
/// item names the recipient, and applying it deletes the row.
async fn cleanup(f: &Fixture, expected: &Keys, gone: &nostr::Event) {
    let expected = sorted(&[expected]);
    let id = hex_id(gone);
    assert_eq!(
        f.user_rows(gone.id.as_bytes()).await,
        expected,
        "the removing transaction deletes no user row"
    );
    let items: Vec<_> = f
        .claim_home()
        .await
        .into_iter()
        .filter(|item| item.payload["id"] == id.as_str())
        .collect();
    assert_eq!(items.len(), 1, "one cleanup item for the purged event");
    assert_eq!(recipients(&items[0].payload), expected);
    f.indexer().apply(&items[0]).await.expect("apply cleanup");
    assert!(f.user_rows(gone.id.as_bytes()).await.is_empty());
}

/// Retention-free events (here a mesh heartbeat) are purged physically with
/// their mention rows. Each production caller that purges them queues a
/// cleanup item naming the recipients and deletes no user row itself: the
/// NIP-09 coordinate deletion, the delete by event id, and the replacement of
/// a parameterized event.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retention_free_purge_queues_cleanup_through_each_production_caller() {
    let f = fixture().await;
    let home = Scope::Home(f.community);
    let author = Keys::generate();
    let (r1, r2, r3, r4) = (
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
        Keys::generate(),
    );
    let (d1, d2, d3) = (
        "buzz-mesh-member-status:one",
        "buzz-mesh-member-status:two",
        "buzz-mesh-member-status:three",
    );
    let (e1, e2, e3) = (
        mesh_status(&author, d1, &r1, now() - 30),
        mesh_status(&author, d2, &r2, now() - 30),
        mesh_status(&author, d3, &r3, now() - 30),
    );
    for (event, d) in [(&e1, d1), (&e2, d2), (&e3, d3)] {
        f.db.replace_parameterized_event(home.clone(), event, d)
            .await
            .expect("store");
    }
    for item in f.claim_home().await {
        f.indexer().apply(&item).await.expect("index");
    }
    for event in [&e1, &e2, &e3] {
        assert_eq!(f.user_rows(event.id.as_bytes()).await.len(), 1);
    }

    // NIP-09 coordinate deletion.
    assert!(f
        .db
        .soft_delete_by_coordinate(
            home.clone(),
            30003,
            &author.public_key().to_bytes(),
            d1,
            i64::try_from(now() + 5).expect("secs"),
        )
        .await
        .expect("delete by coordinate"));
    cleanup(&f, &r1, &e1).await;

    // Delete by event id.
    assert!(f
        .db
        .soft_delete_event_and_update_thread(home.clone(), e2.id.as_bytes(), None, None)
        .await
        .expect("delete by id"));
    cleanup(&f, &r2, &e2).await;

    // Replacement of a parameterized event.
    let replacement = mesh_status(&author, d3, &r4, now());
    f.db.replace_parameterized_event(home.clone(), &replacement, d3)
        .await
        .expect("replace");
    cleanup(&f, &r3, &e3).await;
}
