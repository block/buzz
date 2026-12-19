//! User deletion and the per-user mentions index. The index rows belong to the
//! mentioned user, so deletion removes the deleted user's rows in that user's
//! own transactions, queues cleanup for the rows of the events it erases, and
//! keeps a bystander's rows.

use super::scrub_postgres_tests::{options, setup};
use super::*;
use crate::outbox::ClaimedItem;
use crate::user_deletion::account_batches::AccountBatchOptions;
use crate::user_mentions::{Applied, OUTBOX_KIND};
use crate::{user_deletion::ExecutionMode, CommunityId, Db, Scope, WriteScope};
use chrono::DateTime;
use nostr::{EventBuilder, Keys, Kind, Tag};
use std::time::Duration;

/// Store a message of `author` that mentions `who`, index it like production
/// (the event's transaction, then the worker), and return the event.
async fn indexed_message(
    db: &Db,
    community: CommunityId,
    channel: Uuid,
    author: &Keys,
    text: &str,
    who: &[&Keys],
) -> nostr::Event {
    crate::user_mentions::activate(db.pool()).await.unwrap();
    let mut tags = vec![Tag::parse(["h", &channel.to_string()]).unwrap()];
    tags.extend(
        who.iter()
            .map(|key| Tag::parse(["p", &key.public_key().to_hex()]).unwrap()),
    );
    let event = EventBuilder::new(Kind::Custom(9), text)
        .tags(tags)
        .sign_with_keys(author)
        .unwrap();
    let mut tx = crate::begin_community_event_write_transaction(
        db.pool(),
        WriteScope::Channel(community, channel),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    crate::event::insert_event_in_transaction(&mut tx, &event, Some(channel))
        .await
        .unwrap();
    crate::insert_mentions_in_transaction(&mut tx, &event, Some(channel))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for item in claim(db, community, channel).await {
        assert_eq!(
            db.user_mention_indexer().apply(&item).await.unwrap(),
            Applied::Done
        );
    }
    event
}

async fn claim(db: &Db, community: CommunityId, channel: Uuid) -> Vec<ClaimedItem> {
    db.outbox_store()
        .claim_due(
            &Scope::Channel(community, channel),
            &[OUTBOX_KIND],
            1000,
            Duration::from_secs(300),
        )
        .await
        .unwrap()
        .items
}

async fn rows_of(db: &Db, community: CommunityId, who: &Keys) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM user_mentions WHERE community_id=$1 AND pubkey_hex=$2")
        .bind(community.as_uuid())
        .bind(who.public_key().to_hex())
        .fetch_one(db.pool())
        .await
        .unwrap()
}

fn account_options(community: CommunityId, who: &Keys, batch_size: u16) -> AccountBatchOptions {
    AccountBatchOptions {
        community: *community.as_uuid(),
        pubkey: who.public_key().to_hex(),
        batch_size,
        max_items: 1000,
    }
}

/// A fence the deletion workflow installs before it erases anything.
async fn fence(db: &Db, who: &Keys) {
    sqlx::query(
        "INSERT INTO user_deletion_fences (pubkey, scope_community_id, request_id) \
         VALUES ($1, NULL, gen_random_uuid())",
    )
    .bind(who.public_key().to_hex())
    .execute(db.pool())
    .await
    .unwrap();
}

/// The account batch deletes the deleted user's own rows, a bounded number
/// per transaction, and keeps a bystander's rows for the same events. A
/// preview reports them and changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_deletes_the_users_index_rows_and_keeps_a_bystanders() {
    let (db, c, ch, alice, bob) = setup().await;
    let carol = Keys::generate();
    for n in 0..3 {
        indexed_message(&db, c, ch, &alice, &format!("hello {n}"), &[&bob, &carol]).await;
    }
    assert_eq!(rows_of(&db, c, &bob).await, 3);
    assert_eq!(rows_of(&db, c, &carol).await, 3);
    let store = db.user_deletion_store();

    let mut preview = Vec::new();
    let proposed = store
        .run_account_batches(
            &account_options(c, &bob, 2),
            ExecutionMode::ReadOnly,
            &mut preview,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows_of(&db, c, &bob).await, 3, "a preview deletes nothing");
    assert!(proposed.items >= 3);
    assert!(String::from_utf8(preview)
        .unwrap()
        .contains("user_mentions"));

    let mut output = Vec::new();
    let summary = store
        .run_account_batches(
            &account_options(c, &bob, 2),
            ExecutionMode::Delete,
            &mut output,
            None,
        )
        .await
        .unwrap();
    assert!(summary.supported_scope_exhausted);
    assert_eq!(rows_of(&db, c, &bob).await, 0, "the user's rows are gone");
    assert_eq!(rows_of(&db, c, &carol).await, 3, "a bystander keeps hers");
    let batches: Vec<_> = String::from_utf8(output)
        .unwrap()
        .lines()
        .filter(|line| line.contains("\"table\":\"user_mentions\"") && line.contains("committed"))
        .map(str::to_owned)
        .collect();
    assert_eq!(batches.len(), 2, "three rows, two per transaction");
}

/// A recipient-only erasure leaves the source event alive, so event liveness
/// does not stop a reconcile that read the truth before the erasure. The
/// fence the workflow installs does: the upsert checks it in the user's own
/// transaction and writes nothing for the erased recipient, while the
/// bystander's row is written.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_reconcile_in_flight_at_erasure_does_not_bring_back_the_recipients_row() {
    let (db, c, ch, alice, bob) = setup().await;
    crate::user_mentions::activate(db.pool()).await.unwrap();
    let carol = Keys::generate();
    // The event is stored and its item queued, but not applied yet.
    let mut tx = crate::begin_community_event_write_transaction(
        db.pool(),
        WriteScope::Channel(c, ch),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    let event = EventBuilder::new(Kind::Custom(9), "in flight")
        .tags([
            Tag::parse(["h", &ch.to_string()]).unwrap(),
            Tag::parse(["p", &bob.public_key().to_hex()]).unwrap(),
            Tag::parse(["p", &carol.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&alice)
        .unwrap();
    crate::event::insert_event_in_transaction(&mut tx, &event, Some(ch))
        .await
        .unwrap();
    crate::insert_mentions_in_transaction(&mut tx, &event, Some(ch))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let item = claim(&db, c, ch).await.remove(0);

    // The worker reads the truth: the event is live and mentions both.
    let indexer = db.user_mention_indexer();
    let reconcile = crate::user_mentions::UserMentionIndexer::parse(&item.payload).unwrap();
    let truth = indexer.truth(c, &reconcile).await.unwrap();
    assert_eq!(truth.len(), 2);

    // Bob is erased now: fenced, then his account cleaned. The event stays.
    fence(&db, &bob).await;
    db.user_deletion_store()
        .run_account_batches(
            &account_options(c, &bob, 10),
            ExecutionMode::Delete,
            &mut Vec::new(),
            None,
        )
        .await
        .unwrap();

    // The worker now writes what it read.
    indexer.write(c, &reconcile, &truth).await.unwrap();
    assert_eq!(
        rows_of(&db, c, &bob).await,
        0,
        "the erased user stays erased"
    );
    assert_eq!(rows_of(&db, c, &carol).await, 1);
    // The source event survives.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
            .bind(c.as_uuid())
            .bind(event.id.as_bytes().as_slice())
            .fetch_one(db.pool())
            .await
            .unwrap(),
        1
    );
}

/// When the author is erased, the content batches delete the author's events
/// and their `event_mentions` rows. The recipients' index rows are not deleted
/// in that community-keyed transaction: it queues a cleanup item naming each
/// recipient, and the worker deletes the rows. A message of someone else that
/// mentions the same recipient keeps its row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn content_deletion_queues_cleanup_for_the_erased_events_recipients() {
    let (db, c, ch, alice, bob) = setup().await;
    let carol = Keys::generate();
    let erased = indexed_message(&db, c, ch, &alice, "erase me", &[&bob, &carol]).await;
    let kept = indexed_message(&db, c, ch, &bob, "keep me", &[&carol]).await;
    assert_eq!(rows_of(&db, c, &carol).await, 2);

    // The erasing process is another handle with no feature setting of its
    // own: the marker in Postgres decides that it queues the cleanup.
    let erasing = Db::from_pool(db.pool().clone());
    erasing
        .user_deletion_store()
        .run_message_batches(
            &options(c, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        rows_of(&db, c, &bob).await,
        1,
        "the erasing transaction deletes no user row"
    );
    let items = claim(&db, c, ch).await;
    let mut recipients: Vec<String> = items
        .iter()
        .flat_map(|item| item.payload["recipients"].as_array().unwrap().clone())
        .map(|key| key.as_str().unwrap().to_owned())
        .collect();
    recipients.sort();
    let mut want = vec![bob.public_key().to_hex(), carol.public_key().to_hex()];
    want.sort();
    assert_eq!(
        recipients, want,
        "one cleanup item names who the event mentioned"
    );
    for item in &items {
        assert_eq!(
            db.user_mention_indexer().apply(item).await.unwrap(),
            Applied::Done
        );
    }
    assert_eq!(rows_of(&db, c, &bob).await, 0);
    assert_eq!(
        rows_of(&db, c, &carol).await,
        1,
        "the surviving message keeps its row"
    );
    let survivors: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT event_id FROM user_mentions WHERE community_id=$1 AND pubkey_hex=$2",
    )
    .bind(c.as_uuid())
    .bind(carol.public_key().to_hex())
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(survivors, vec![kept.id.as_bytes().to_vec()]);
    let _ = erased;
}

/// A reader's group-mention read marker names the erased message, as the
/// reader's mention row does. Content deletion removes the marker with the
/// event and keeps the markers of messages that stay.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn content_deletion_removes_group_mention_read_markers_of_erased_events() {
    let (db, c, ch, alice, bob) = setup().await;
    let erased = indexed_message(&db, c, ch, &alice, "erase me", &[&bob]).await;
    let kept = indexed_message(&db, c, ch, &bob, "keep me", &[&alice]).await;
    for event in [&erased, &kept] {
        sqlx::query(
            "INSERT INTO group_mention_reads \
             (community_id, actor, event_id, event_created_at, channel_id, received_at, read_at) \
             SELECT community_id, $3, id, created_at, channel_id, created_at, NOW() \
             FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(c.as_uuid())
        .bind(event.id.as_bytes().as_slice())
        .bind(bob.public_key().to_bytes().to_vec())
        .execute(db.pool())
        .await
        .unwrap();
    }
    db.user_deletion_store()
        .run_message_batches(
            &options(c, &alice),
            ExecutionMode::Delete,
            None,
            &mut Vec::new(),
        )
        .await
        .unwrap();
    let left: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT event_id FROM group_mention_reads WHERE community_id = $1 ORDER BY event_id",
    )
    .bind(c.as_uuid())
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(left, vec![kept.id.as_bytes().to_vec()]);
}

/// Install the erasure fence of `who` the way the workflow does: under an
/// approved deletion request's lease, with the identity locks taken
/// exclusively.
async fn install_fence(db: &Db, who: &Keys) {
    use crate::user_deletion_fences::{self as fences, FenceIdentity};
    let entity = db
        .user_deletion_store()
        .submit(&who.public_key().to_hex(), "operator", None)
        .await
        .unwrap();
    let entities = db.entity_deletion_store();
    entities
        .approve(
            entity.id,
            "approver",
            entity.inventory_digest.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let lease = entities
        .claim(entity.id, "fence-worker", Duration::from_secs(300))
        .await
        .unwrap()
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    fences::insert(&mut tx, FenceIdentity::user(who.public_key()), &lease, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// The production upsert of one recipient's row, run in that user's own
/// transaction and left open: its SQL has run, the commit has not.
async fn paused_upsert(
    db: &Db,
    community: CommunityId,
    channel: Uuid,
    recipient: &Keys,
    event: &nostr::Event,
) -> crate::CommunityTx {
    let mut tx = crate::begin_community_event_write_transaction(
        db.pool(),
        WriteScope::User(community, recipient.public_key()),
        crate::observability::WriterOperation::Maintenance,
    )
    .await
    .unwrap();
    crate::user_mentions::write_rows(
        &mut tx,
        &recipient.public_key().to_hex(),
        event.id.as_bytes(),
        DateTime::from_timestamp(event.created_at.as_secs() as i64, 0).unwrap(),
        &crate::user_mentions::Mention {
            channel_id: channel,
            kind: 9,
            author: event.pubkey.to_hex(),
        },
    )
    .await
    .unwrap();
    tx
}

/// A reconcile can pass the fence check, write its row and pause before it
/// commits. The erasure installs its fence, counts and verifies without
/// seeing that row, and the row would then commit behind it. The upsert holds
/// the shared identity locks of the fence protocol until its commit, so the
/// fence waits for it, and the erasure that follows sees the row and deletes
/// it. An unrelated recipient's paused upsert does not hold the erasure up.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_upsert_paused_before_commit_holds_the_erasure_until_it_commits() {
    let (db, c, ch, alice, bob) = setup().await;
    let (carol, dave) = (Keys::generate(), Keys::generate());
    for key in [&carol, &dave] {
        db.ensure_user(Scope::Home(c), key.public_key().as_bytes())
            .await
            .unwrap();
    }
    let event = EventBuilder::new(Kind::Custom(9), "pause")
        .tags([
            Tag::parse(["h", &ch.to_string()]).unwrap(),
            Tag::parse(["p", &bob.public_key().to_hex()]).unwrap(),
            Tag::parse(["p", &carol.public_key().to_hex()]).unwrap(),
            Tag::parse(["p", &dave.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&alice)
        .unwrap();

    // Control: carol's paused upsert does not hold up the erasure of dave.
    let carol_tx = paused_upsert(&db, c, ch, &carol, &event).await;
    tokio::time::timeout(Duration::from_secs(3), install_fence(&db, &dave))
        .await
        .expect("an unrelated recipient's upsert holds the erasure up");
    carol_tx.commit().await.unwrap();
    assert_eq!(rows_of(&db, c, &carol).await, 1);

    // Bob's own upsert has run its SQL and not committed.
    let mut bob_tx = paused_upsert(&db, c, ch, &bob, &event).await;
    let erasure = {
        let db = db.clone();
        let bob = bob.clone();
        tokio::spawn(async move { install_fence(&db, &bob).await })
    };
    let upsert_backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(bob_tx.conn())
        .await
        .unwrap();
    wait_until_blocked_on(&db, upsert_backend).await;
    assert!(
        !erasure.is_finished(),
        "the fence must wait for the upsert that has not committed"
    );
    bob_tx.commit().await.unwrap();
    erasure.await.unwrap();

    // The erasure that follows counts the row, and deletes it.
    db.user_deletion_store()
        .run_account_batches(
            &account_options(c, &bob, 10),
            ExecutionMode::Delete,
            &mut Vec::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows_of(&db, c, &bob).await, 0);
    assert_eq!(rows_of(&db, c, &carol).await, 1, "a bystander keeps hers");
}

/// Account erasure deletes the user's own rows without reading the
/// activation marker: on a database that was never activated it still purges
/// the rows a relay wrote before.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_deletion_purges_the_users_rows_without_the_marker() {
    let (pool, _scratch) = crate::test_support::ScratchDb::migrated(
        &crate::test_support::database_url(),
        "mentions_purge",
    )
    .await;
    let (db, c, ch, alice, bob) = super::scrub_postgres_tests::setup_on(pool).await;
    indexed_message(&db, c, ch, &alice, "hello", &[&bob]).await;
    sqlx::query("DELETE FROM user_mentions_activation")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(rows_of(&db, c, &bob).await, 1);
    db.user_deletion_store()
        .run_account_batches(
            &account_options(c, &bob, 10),
            ExecutionMode::Delete,
            &mut Vec::new(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(rows_of(&db, c, &bob).await, 0);
}

/// Wait, for a bounded time, until some backend is blocked on `pid`.
async fn wait_until_blocked_on(db: &Db, pid: i32) {
    for _ in 0..200 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(db.pool())
        .await
        .unwrap();
        if blocked > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no backend became blocked on backend {pid}");
}
