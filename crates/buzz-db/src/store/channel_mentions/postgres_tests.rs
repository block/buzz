use super::*;
use crate::{Db, Scope};
use buzz_core::CommunityId;
use nostr::{EventBuilder, Keys, Kind, Tag};
use sqlx::{postgres::PgPoolOptions, PgPool};

async fn fixture(count: i32) -> (Db, CommunityId, Uuid, Keys) {
    set_enabled(true);
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&crate::test_support::database_url())
        .await
        .unwrap();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let channel = Uuid::new_v4();
    let author = Keys::generate();
    sqlx::query("INSERT INTO communities (id,host) VALUES ($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("audience-{}.example", channel))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channels (community_id,id,name,channel_type,created_by) VALUES ($1,$2,'audience','stream',$3)")
        .bind(community.as_uuid()).bind(channel).bind(author.public_key().as_bytes().as_slice()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO users (community_id,pubkey) SELECT $1,decode(lpad(to_hex(n),64,'0'),'hex') FROM generate_series(1,$2) n")
        .bind(community.as_uuid()).bind(count).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) SELECT community_id,$2,pubkey,'member' FROM users WHERE community_id=$1")
        .bind(community.as_uuid()).bind(channel).execute(&pool).await.unwrap();
    (Db::from_pool(pool), community, channel, author)
}
fn message(author: &Keys, channel: Uuid, content: &str, tags: &[Vec<String>], kind: u16) -> Event {
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(
            std::iter::once(Tag::parse(["h", &channel.to_string()]).unwrap())
                .chain(tags.iter().map(|t| Tag::parse(t).unwrap())),
        )
        .sign_with_keys(author)
        .unwrap()
}
fn marker() -> Vec<Vec<String>> {
    vec![vec!["mention-all".into(), "people".into()]]
}
async fn recipients(pool: &PgPool, c: CommunityId, e: &Event) -> Vec<String> {
    sqlx::query_scalar("SELECT pubkey_hex::text FROM event_channel_mentions WHERE community_id=$1 AND event_id=$2 ORDER BY pubkey_hex")
        .bind(c.as_uuid()).bind(e.id.as_bytes().as_slice()).fetch_all(pool).await.unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn snapshots_exclude_ineligible_members_and_do_not_expand_on_replay() {
    let (db, c, ch, author) = fixture(8).await;
    sqlx::query("UPDATE channel_members SET role=CASE encode(pubkey,'hex') WHEN $3 THEN 'bot'::member_role ELSE 'writer'::member_role END WHERE community_id=$1 AND channel_id=$2 AND pubkey IN (decode($3,'hex'),decode($4,'hex'))")
        .bind(c.as_uuid()).bind(ch).bind(format!("{:064x}",2)).bind(format!("{:064x}",3)).execute(db.pool()).await.unwrap();
    sqlx::query(
        "UPDATE users SET agent_owner_pubkey=$2 WHERE community_id=$1 AND pubkey=decode($3,'hex')",
    )
    .bind(c.as_uuid())
    .bind(author.public_key().as_bytes().as_slice())
    .bind(format!("{:064x}", 4))
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE users SET deactivated_at=now() WHERE community_id=$1 AND pubkey=decode($2,'hex')",
    )
    .bind(c.as_uuid())
    .bind(format!("{:064x}", 5))
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND pubkey=decode($2,'hex')")
        .bind(c.as_uuid()).bind(format!("{:064x}",6)).execute(db.pool()).await.unwrap();
    sqlx::query("DELETE FROM users WHERE community_id=$1 AND pubkey=decode($2,'hex')")
        .bind(c.as_uuid())
        .bind(format!("{:064x}", 7))
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (community_id,pubkey) VALUES ($1,$2)")
        .bind(c.as_uuid())
        .bind(author.public_key().as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,$3,'member')")
        .bind(c.as_uuid()).bind(ch).bind(author.public_key().as_bytes().as_slice()).execute(db.pool()).await.unwrap();
    let mut tags = marker();
    tags.extend(marker());
    tags.push(vec!["p".into(), format!("{:064x}", 1)]);
    let e = message(&author, ch, "first", &tags, 9);
    assert!(db.insert_event(Scope::Channel(c, ch), &e).await.unwrap().1);
    assert_eq!(
        recipients(db.pool(), c, &e).await,
        vec![format!("{:064x}", 1), format!("{:064x}", 8)]
    );
    sqlx::query("UPDATE channel_members SET removed_at=NULL WHERE community_id=$1")
        .bind(c.as_uuid())
        .execute(db.pool())
        .await
        .unwrap();
    assert!(!db.insert_event(Scope::Channel(c, ch), &e).await.unwrap().1);
    assert_eq!(recipients(db.pool(), c, &e).await.len(), 2);
    let direct: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM event_mentions WHERE community_id=$1 AND event_id=$2",
    )
    .bind(c.as_uuid())
    .bind(e.id.as_bytes().as_slice())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(direct, 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_markers_and_non_channel_destinations_stay_inert() {
    let (db, c, ch, a) = fixture(1).await;
    for (kind, tags) in [
        (9, vec![]),
        (40003, marker()),
        (
            9,
            vec![vec!["mention-all".into(), "people".into(), "extra".into()]],
        ),
        (9, vec![vec!["mention-all".into(), "agents".into()]]),
        (
            9,
            vec![marker()[0].clone(), vec!["h".into(), ch.to_string()]],
        ),
        (
            9,
            vec![
                marker()[0].clone(),
                vec!["buzz:sent-from-thread".into(), "copy".into()],
            ],
        ),
    ] {
        let e = message(&a, ch, "@everyone", &tags, kind);
        db.insert_event(Scope::Channel(c, ch), &e).await.unwrap();
        assert!(recipients(db.pool(), c, &e).await.is_empty());
    }
    for ty in ["dm", "group", "workflow", "system"] {
        sqlx::query(
            "UPDATE channels SET channel_type=$2::channel_type WHERE community_id=$1 AND id=$3",
        )
        .bind(c.as_uuid())
        .bind(ty)
        .bind(ch)
        .execute(db.pool())
        .await
        .unwrap();
        let e = message(&a, ch, ty, &marker(), 9);
        db.insert_event(Scope::Channel(c, ch), &e).await.unwrap();
        assert!(recipients(db.pool(), c, &e).await.is_empty());
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn recipient_failure_rolls_back_message_acceptance() {
    let (db, c, ch, a) = fixture(1).await;
    sqlx::query(
        "ALTER TABLE event_channel_mentions ADD CONSTRAINT reject_test_audience CHECK (false)",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let e = message(&a, ch, "must rollback", &marker(), 9);
    assert!(db.insert_event(Scope::Channel(c, ch), &e).await.is_err());
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
            .bind(c.as_uuid())
            .bind(e.id.as_bytes().as_slice())
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(stored, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn large_channel_snapshot_orders_membership_and_retains_every_recipient() {
    let (db, c, ch, a) = fixture(4000).await;
    let mut membership = db.pool().begin().await.unwrap();
    crate::channel_members::acquire_channel_membership_lock(&mut membership, c, ch)
        .await
        .unwrap();
    sqlx::query("UPDATE channel_members SET removed_at=now() WHERE community_id=$1 AND pubkey=decode($2,'hex')")
        .bind(c.as_uuid()).bind(format!("{:064x}",4000)).execute(&mut *membership).await.unwrap();
    let joined = format!("{:064x}", 4001);
    sqlx::query("INSERT INTO users (community_id,pubkey) VALUES ($1,decode($2,'hex'))")
        .bind(c.as_uuid())
        .bind(&joined)
        .execute(&mut *membership)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_members (community_id,channel_id,pubkey,role) VALUES ($1,$2,decode($3,'hex'),'member')")
        .bind(c.as_uuid()).bind(ch).bind(&joined).execute(&mut *membership).await.unwrap();
    let e = message(&a, ch, "large audience", &marker(), 9);
    let pool = db.pool().clone();
    let publishing = e.clone();
    let start = std::time::Instant::now();
    let task =
        tokio::spawn(
            async move { crate::event::insert_event(&pool, c, &publishing, Some(ch)).await },
        );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND NOT granted AND database=(SELECT oid FROM pg_database WHERE datname=current_database()))")
                .fetch_one(db.pool()).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await.expect("publisher waits for membership snapshot");
    membership.commit().await.unwrap();
    assert!(task.await.unwrap().unwrap().1);
    let elapsed = start.elapsed();
    let actual = recipients(db.pool(), c, &e).await;
    assert_eq!(actual.len(), 4000);
    assert!(actual.contains(&joined));
    assert!(!actual.contains(&format!("{:064x}", 4000)));
    eprintln!("4000-member acceptance including membership contention: {elapsed:?}");
    let e2 = message(&a, ch, "measure held lock", &marker(), 9);
    let mut tx = db
        .begin_event_write_transaction(crate::WriteScope::Channel(c, ch))
        .await
        .unwrap();
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), c, ch)
        .await
        .unwrap();
    // Another marked send must complete while this shared lock remains held.
    let concurrent = message(&a, ch, "concurrent send", &marker(), 9);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        db.insert_event(Scope::Channel(c, ch), &concurrent),
    )
    .await
    .expect("shared sends do not serialize")
    .unwrap();
    // Membership in another channel uses a different advisory key.
    let mut unrelated = db.pool().begin().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::channel_members::acquire_channel_membership_lock(&mut unrelated, c, Uuid::new_v4()),
    )
    .await
    .expect("other channels do not wait")
    .unwrap();
    unrelated.rollback().await.unwrap();
    tx.rollback().await.unwrap();
    let mut tx = db
        .begin_event_write_transaction(crate::WriteScope::Channel(c, ch))
        .await
        .unwrap();
    crate::channel_members::acquire_channel_membership_lock_shared(tx.conn(), c, ch)
        .await
        .unwrap();
    let held_start = std::time::Instant::now();
    crate::event::insert_event_in_transaction(&mut tx, &e2, Some(ch))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let held = held_start.elapsed();
    eprintln!("4000-member shared membership lock held through commit: {held:?}");
    assert!(
        held < std::time::Duration::from_secs(5),
        "membership lock held beyond 5s budget: {held:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "acceptance exceeds existing 5s lock budget: {elapsed:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn solo_messages_never_gain_recipients_after_channel_conversion() {
    let (db, c, ch, author) = fixture(2).await;
    sqlx::query("UPDATE channels SET labels=ARRAY['buzz.solo'] WHERE community_id=$1 AND id=$2")
        .bind(c.as_uuid())
        .bind(ch)
        .execute(db.pool())
        .await
        .unwrap();
    let event = message(&author, ch, "solo audience", &marker(), 9);
    db.insert_event(Scope::Channel(c, ch), &event)
        .await
        .unwrap();
    assert!(recipients(db.pool(), c, &event).await.is_empty());
    sqlx::query("UPDATE channels SET labels='{}' WHERE community_id=$1 AND id=$2")
        .bind(c.as_uuid())
        .bind(ch)
        .execute(db.pool())
        .await
        .unwrap();
    db.insert_event(Scope::Channel(c, ch), &event)
        .await
        .unwrap();
    assert!(recipients(db.pool(), c, &event).await.is_empty());
    let later = message(&author, ch, "regular channel audience", &marker(), 9);
    db.insert_event(Scope::Channel(c, ch), &later)
        .await
        .unwrap();
    assert_eq!(recipients(db.pool(), c, &later).await.len(), 2);
}
