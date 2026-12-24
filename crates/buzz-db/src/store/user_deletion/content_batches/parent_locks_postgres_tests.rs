//! Replies and reactions lock the event they name `FOR KEY SHARE`; a content
//! batch locks the events it erases `FOR UPDATE`. These tests hold one side
//! open on a second connection and watch the other wait in `pg_stat_activity`,
//! so each order is observed, not timed.
//!
//! The batch side runs `grouped::execute` on an admitted transaction without
//! the exclusive deletion lock that `execute::admitted` also takes, so what is
//! proven is the row locks alone.
use super::scrub_postgres_tests::{message, options, setup, timestamp};
use super::*;
use crate::event::ThreadMetadataParams;
use crate::reaction::ReactionEventInsertOutcome;
use crate::{CommunityId, CommunityTx, Db, Scope};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use sqlx::PgPool;

const EMOJI: &str = "👍";

/// A pool with two connections whose sessions carry `name`. A writer on it
/// can be told apart from every other session in `pg_stat_activity`.
async fn writer_db(name: &str) -> Db {
    use std::str::FromStr as _;
    let options = sqlx::postgres::PgConnectOptions::from_str(&crate::test_support::database_url())
        .unwrap()
        .application_name(name);
    Db::from_pool(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .unwrap(),
    )
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

/// Wait until the session `name` is blocked on a lock `blocker` holds.
async fn wait_blocked_by(pool: &PgPool, name: &str, blocker: i32) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND application_name = $1 \
                   AND wait_event_type = 'Lock' AND $2 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(name)
            .bind(blocker)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("session {name} never waited on backend {blocker}"));
}

async fn backend_pid(tx: &mut CommunityTx) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(tx.conn())
        .await
        .unwrap()
}

fn reply_to(channel: Uuid, parent: &nostr::Event, author: &Keys) -> nostr::Event {
    EventBuilder::new(Kind::Custom(9), "racing reply")
        .tags([
            Tag::parse(["h", &channel.to_string()]).unwrap(),
            Tag::parse(["e", &parent.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["e", &parent.id.to_hex(), "", "reply"]).unwrap(),
        ])
        .custom_created_at(Timestamp::now())
        .sign_with_keys(author)
        .unwrap()
}

fn reply_meta<'a>(
    channel: Uuid,
    reply: &'a nostr::Event,
    parent: &'a nostr::Event,
) -> ThreadMetadataParams<'a> {
    ThreadMetadataParams {
        event_id: reply.id.as_bytes(),
        event_created_at: timestamp(reply),
        channel_id: channel,
        parent_event_id: Some(parent.id.as_bytes()),
        parent_event_created_at: Some(timestamp(parent)),
        root_event_id: Some(parent.id.as_bytes()),
        root_event_created_at: Some(timestamp(parent)),
        depth: 1,
        broadcast: false,
    }
}

fn reaction_to(target: &nostr::Event, author: &Keys) -> nostr::Event {
    EventBuilder::new(Kind::Custom(7), EMOJI)
        .tags([
            Tag::parse(["e", &target.id.to_hex()]).unwrap(),
            Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap(),
        ])
        .custom_created_at(Timestamp::now())
        .sign_with_keys(author)
        .unwrap()
}

/// Plan Alice's content on a one-connection session (the worklist is a
/// temporary table), and return the session with the plan's only batch.
async fn plan_alice(db: &Db, c: CommunityId, alice: &Keys) -> (PgPool, Value) {
    let _ = db;
    let session = crate::test_support::named_pool(&unique("batch")).await;
    let plan = super::execute::prepare_session(&session, &options(c, alice))
        .await
        .unwrap();
    assert_eq!(plan.batches.len(), 1, "one batch for one item");
    (session, plan.batches[0].clone())
}

/// What `execute::admitted` and `execute_owned_batch` do around
/// `grouped::execute`, less the exclusive deletion lock. The caller commits.
async fn run_batch(session: &PgPool, c: CommunityId, batch: &Value) -> Result<CommunityTx> {
    let mut tx = session.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout='20s'")
        .execute(&mut *tx)
        .await?;
    let mut tx = CommunityTx::admit(
        tx,
        &crate::deletion::DeletionStore::new(session.clone()),
        crate::WriteScope::Community(c),
    )
    .await?;
    super::grouped::execute(&mut tx, batch).await?;
    Ok(tx)
}

async fn event_exists(db: &Db, c: CommunityId, event: &nostr::Event) -> bool {
    db.get_event_by_id(Scope::Community(c), event.id.as_bytes())
        .await
        .unwrap()
        .is_some()
}

/// A batch has erased the parent and not committed. A reply to it waits on the
/// parent row, and refuses once the erase commits. The batch also deletes the
/// parent's thread metadata with the writer parked: the writer holds the event
/// before it touches thread metadata, as the batch does, so neither waits for
/// the other.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reply_waits_for_a_batch_erasing_its_parent_then_refuses() {
    let (db, c, ch, alice, bob) = setup().await;
    let parent = message(&db, c, ch, &alice, "parent", None).await;
    let reply = reply_to(ch, &parent, &bob);
    let (session, batch) = plan_alice(&db, c, &alice).await;

    let mut erase = run_batch(&session, c, &batch).await.unwrap();
    let erase_pid = backend_pid(&mut erase).await;

    let name = unique("reply-writer");
    let writer = writer_db(&name).await;
    let write = tokio::spawn({
        let reply = reply.clone();
        let parent = parent.clone();
        async move {
            let meta = reply_meta(ch, &reply, &parent);
            writer
                .insert_event_with_thread_metadata(Scope::Channel(c, ch), &reply, Some(meta))
                .await
        }
    });
    wait_blocked_by(db.pool(), &name, erase_pid).await;
    assert!(!write.is_finished());

    erase.commit().await.unwrap();
    let error = write.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("reply parent disappeared"),
        "{error}"
    );
    assert!(!event_exists(&db, c, &parent).await);
    assert!(!event_exists(&db, c, &reply).await, "no orphan reply");
}

/// A reply is in flight: it holds the parent `FOR KEY SHARE`. The batch waits
/// for it before its recheck, then sees the reply and refuses to erase.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_waits_for_an_in_flight_reply_then_sees_it() {
    let (db, c, ch, alice, bob) = setup().await;
    let parent = message(&db, c, ch, &alice, "parent", None).await;
    let reply = reply_to(ch, &parent, &bob);
    let (session, batch) = plan_alice(&db, c, &alice).await;

    let mut write = crate::begin_community_event_write_transaction(
        db.pool(),
        crate::WriteScope::channel_or_home(c, Some(ch)),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    let write_pid = backend_pid(&mut write).await;
    let meta = reply_meta(ch, &reply, &parent);
    crate::event::insert_event_with_thread_metadata_in_transaction(
        &mut write,
        &reply,
        Some(ch),
        Some(meta),
    )
    .await
    .unwrap();

    let session_name: String = sqlx::query_scalar("SELECT current_setting('application_name')")
        .fetch_one(&session)
        .await
        .unwrap();
    let run = tokio::spawn({
        let batch = batch.clone();
        async move { run_batch(&session, c, &batch).await.map(|_| ()) }
    });
    wait_blocked_by(db.pool(), &session_name, write_pid).await;
    assert!(!run.is_finished());

    write.commit().await.unwrap();
    let error = run.await.unwrap().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("new surviving references appeared"),
        "{error}"
    );
    assert!(event_exists(&db, c, &parent).await, "the parent stays");
    assert!(event_exists(&db, c, &reply).await);
}

/// The same race for a reaction, when the batch deletes the target and when it
/// scrubs it (another user's reply keeps the row, so the erase is an update).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reaction_waits_for_a_batch_erasing_its_target_then_refuses() {
    for scrub in [false, true] {
        let (db, c, ch, alice, bob) = setup().await;
        let target = message(&db, c, ch, &alice, "target", None).await;
        if scrub {
            message(
                &db,
                c,
                ch,
                &bob,
                "keeps the row",
                Some((&target, &target, 1)),
            )
            .await;
        }
        let reaction = reaction_to(&target, &bob);
        let (session, batch) = plan_alice(&db, c, &alice).await;

        let mut erase = run_batch(&session, c, &batch).await.unwrap();
        let erase_pid = backend_pid(&mut erase).await;

        let name = unique("reaction-writer");
        let writer = writer_db(&name).await;
        let write = tokio::spawn({
            let reaction = reaction.clone();
            let target = target.clone();
            let bob = bob.clone();
            async move {
                writer
                    .insert_reaction_event_with_thread_metadata(
                        Scope::Channel(c, ch),
                        &reaction,
                        None,
                        target.id.as_bytes(),
                        bob.public_key().as_bytes(),
                        EMOJI,
                        target.pubkey.as_bytes(),
                    )
                    .await
            }
        });
        wait_blocked_by(db.pool(), &name, erase_pid).await;
        assert!(!write.is_finished(), "scrub={scrub}");

        erase.commit().await.unwrap();
        let outcome = write.await.unwrap().unwrap();
        assert!(
            matches!(outcome, ReactionEventInsertOutcome::TargetMissing),
            "scrub={scrub}: {outcome:?}"
        );
        let rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM reactions WHERE community_id=$1 AND event_id=$2",
        )
        .bind(c.as_uuid())
        .bind(target.id.as_bytes().as_slice())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            rows, 0,
            "scrub={scrub}: no reaction row for an erased target"
        );
        assert!(!event_exists(&db, c, &reaction).await, "scrub={scrub}");
    }
}

/// A reaction is in flight: it holds the target `FOR KEY SHARE`. The batch
/// waits for it before its recheck, then sees the reaction and refuses.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_waits_for_an_in_flight_reaction_then_sees_it() {
    let (db, c, ch, alice, bob) = setup().await;
    let target = message(&db, c, ch, &alice, "target", None).await;
    let reaction = reaction_to(&target, &bob);
    let (session, batch) = plan_alice(&db, c, &alice).await;

    let mut write = crate::begin_community_event_write_transaction(
        db.pool(),
        crate::WriteScope::channel_or_home(c, Some(ch)),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    let write_pid = backend_pid(&mut write).await;
    let outcome = crate::reaction::insert_reaction_event_in_transaction(
        &mut write,
        &reaction,
        Some(ch),
        None,
        target.id.as_bytes(),
        bob.public_key().as_bytes(),
        EMOJI,
        target.pubkey.as_bytes(),
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        ReactionEventInsertOutcome::Inserted { .. }
    ));

    let session_name: String = sqlx::query_scalar("SELECT current_setting('application_name')")
        .fetch_one(&session)
        .await
        .unwrap();
    let run = tokio::spawn({
        let batch = batch.clone();
        async move { run_batch(&session, c, &batch).await.map(|_| ()) }
    });
    wait_blocked_by(db.pool(), &session_name, write_pid).await;
    assert!(!run.is_finished());

    write.commit().await.unwrap();
    let error = run.await.unwrap().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("new surviving references appeared"),
        "{error}"
    );
    assert!(event_exists(&db, c, &target).await, "the target stays");
    assert!(event_exists(&db, c, &reaction).await);
}

/// The reaction writer locks its reaction row before the target, the order a
/// batch locks them in (reactions, then events). While the writer waits for a
/// reaction row the batch holds, it holds no lock on the target, so the batch
/// takes the target `FOR UPDATE` without waiting. A writer that locked the
/// target first would hold it here: the batch and the writer would wait for
/// each other, and Postgres would cancel one with a deadlock error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reaction_writer_holds_no_target_lock_while_it_waits_for_its_reaction_row() {
    let (db, c, ch, alice, bob) = setup().await;
    let _ = bob;
    let target = message(&db, c, ch, &alice, "target", None).await;
    let first = reaction_to(&target, &alice);
    let outcome = db
        .insert_reaction_event_with_thread_metadata(
            Scope::Channel(c, ch),
            &first,
            None,
            target.id.as_bytes(),
            alice.public_key().as_bytes(),
            EMOJI,
            target.pubkey.as_bytes(),
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ReactionEventInsertOutcome::Inserted { .. }
    ));

    // The batch has locked the reaction row and wants the event next.
    let mut batch = db.pool().begin().await.unwrap();
    let batch_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *batch)
        .await
        .unwrap();
    sqlx::query("SET LOCAL lock_timeout='5s'")
        .execute(&mut *batch)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM reactions WHERE community_id=$1 AND event_id=$2 AND pubkey=$3 FOR UPDATE",
    )
    .bind(c.as_uuid())
    .bind(target.id.as_bytes().as_slice())
    .bind(alice.public_key().as_bytes().as_slice())
    .fetch_one(&mut *batch)
    .await
    .unwrap();

    // The same user reacts again: its upsert conflicts with the locked row.
    let name = unique("reaction-writer");
    let writer = writer_db(&name).await;
    let again = reaction_to(&target, &alice);
    let write = tokio::spawn({
        let target = target.clone();
        let alice = alice.clone();
        async move {
            writer
                .insert_reaction_event_with_thread_metadata(
                    Scope::Channel(c, ch),
                    &again,
                    None,
                    target.id.as_bytes(),
                    alice.public_key().as_bytes(),
                    EMOJI,
                    target.pubkey.as_bytes(),
                )
                .await
        }
    });
    wait_blocked_by(db.pool(), &name, batch_pid).await;

    sqlx::query(
        "SELECT 1 FROM events WHERE community_id=$1 AND id=$2 AND created_at=$3 FOR UPDATE",
    )
    .bind(c.as_uuid())
    .bind(target.id.as_bytes().as_slice())
    .bind(timestamp(&target))
    .fetch_one(&mut *batch)
    .await
    .expect("the target is free while the writer waits for the reaction row");
    batch.commit().await.unwrap();

    let outcome = write.await.unwrap().unwrap();
    assert!(
        matches!(outcome, ReactionEventInsertOutcome::Duplicate),
        "{outcome:?}"
    );
}

/// `lock_event` names the partition key, so Postgres locks one monthly
/// partition and is never a cached statement, and `live_only` refuses a
/// soft-deleted row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lock_event_locks_one_partition_and_honors_live_only() {
    let (db, c, ch, alice, _bob) = setup().await;
    let january = EventBuilder::new(Kind::Custom(9), "january")
        .tags([Tag::parse(["h", &ch.to_string()]).unwrap()])
        .custom_created_at(Timestamp::from(1_768_000_000))
        .sign_with_keys(&alice)
        .unwrap();
    crate::test_support::insert_historical_event(db.pool(), c, &january, ch).await;
    // A row in the current month, so a lock that ignored the key would show.
    message(&db, c, ch, &alice, "now", None).await;

    let mut tx = crate::begin_community_event_write_transaction(
        db.pool(),
        crate::WriteScope::Community(c),
        crate::observability::WriterOperation::EventWrite,
    )
    .await
    .unwrap();
    let created = timestamp(&january);
    // Past the five-execution custom-plan window of a cached statement, which
    // PostgreSQL 16 may then move to a generic plan that locks every `events`
    // partition before pruning. The helper must never be a cached statement.
    // (`plan_cache_mode = force_generic_plan` cannot stand in: it makes the
    // unnamed statement generic too.)
    for _ in 0..7 {
        assert!(crate::store::reference_check::lock_event(
            tx.conn(),
            c,
            january.id.as_bytes(),
            created,
            false,
        )
        .await
        .unwrap());
    }
    let cached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_prepared_statements \
         WHERE statement LIKE 'SELECT 1 FROM events WHERE%FOR KEY SHARE'",
    )
    .fetch_one(tx.conn())
    .await
    .unwrap();
    assert_eq!(cached, 0, "lock_event must not be a cached statement");
    assert_eq!(
        crate::test_support::locked_event_partitions(&mut tx).await,
        ["events_p2026_01"]
    );
    let other_month = timestamp(&january) + chrono::Duration::days(60);
    assert!(
        !crate::store::reference_check::lock_event(
            tx.conn(),
            c,
            january.id.as_bytes(),
            other_month,
            false
        )
        .await
        .unwrap(),
        "the partition key is part of the lookup"
    );
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id=$1 AND id=$2")
        .bind(c.as_uuid())
        .bind(january.id.as_bytes().as_slice())
        .execute(tx.conn())
        .await
        .unwrap();
    assert!(crate::store::reference_check::lock_event(
        tx.conn(),
        c,
        january.id.as_bytes(),
        created,
        false
    )
    .await
    .unwrap());
    assert!(!crate::store::reference_check::lock_event(
        tx.conn(),
        c,
        january.id.as_bytes(),
        created,
        true
    )
    .await
    .unwrap());
    tx.rollback().await.unwrap();
}
