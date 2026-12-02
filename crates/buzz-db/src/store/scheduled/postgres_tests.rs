use super::*;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};

async fn fixture() -> (Db, crate::test_support::ScratchDb, CommunityId, Keys, Uuid) {
    let (pool, scratch) =
        crate::test_support::ScratchDb::migrated(&crate::test_support::database_url(), "scheduled")
            .await;
    let db = Db::from_pool(pool);
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("scheduled-{}.example", community.as_uuid()))
        .execute(db.pool())
        .await
        .unwrap();
    let keys = Keys::generate();
    let channel = db
        .create_channel(
            community,
            "scheduled",
            buzz_core::channel::ChannelType::Stream,
            buzz_core::channel::ChannelVisibility::Open,
            None,
            &keys.public_key().to_bytes(),
            None,
        )
        .await
        .unwrap();
    (db, scratch, community, keys, channel.id)
}
fn queued_event(keys: &Keys, channel: Uuid, at: i64) -> Event {
    EventBuilder::new(Kind::Custom(9), "A scheduled message")
        .tags([Tag::parse(["h".to_string(), channel.to_string()]).unwrap()])
        .custom_created_at(Timestamp::from(at as u64))
        .sign_with_keys(keys)
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_owner_isolation_revision_and_cancelled_duplicate() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let at = chrono::Utc::now().timestamp() + 3600;
    let value = serde_json::to_value(queued_event(&keys, channel, at)).unwrap();
    let id = Uuid::new_v4();
    let owner = keys.public_key().to_bytes();
    db.scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .unwrap();
    db.scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .unwrap();
    assert_eq!(db.scheduled_list(c, &owner).await.unwrap().len(), 1);
    assert!(db.scheduled_list(c, &[7; 32]).await.unwrap().is_empty());
    assert!(db
        .scheduled_mutate(c, &owner, id, Some(2), None, at)
        .await
        .is_err());
    db.scheduled_mutate(c, &owner, id, Some(1), None, at)
        .await
        .unwrap();
    assert!(db.scheduled_list(c, &owner).await.unwrap().is_empty());
    // A separate ordinary publish cannot change a settled queue cancellation.
    let event = serde_json::from_value(value.clone()).unwrap();
    db.insert_event(c, &event, Some(channel)).await.unwrap();
    db.scheduled_mutate(c, &owner, id, Some(1), None, at + 1)
        .await
        .expect("exact cancel remains replayable after the row leaves list");
    assert!(db
        .scheduled_mutate(c, &owner, id, Some(2), None, at)
        .await
        .is_err());
    assert!(db
        .scheduled_mutate(c, &owner, Uuid::new_v4(), None, Some(&value), at)
        .await
        .is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_overdue_dispatch_atomically_stores_message_and_sent_state() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let at = chrono::Utc::now().timestamp() - 7200;
    let event = queued_event(&keys, channel, at);
    let value = serde_json::to_value(&event).unwrap();
    let id = Uuid::new_v4();
    let owner = keys.public_key().to_bytes();
    assert!(db
        .scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .is_err());
    assert!(matches!(
        crate::event::insert_event(db.pool(), c, &event, Some(channel)).await,
        Err(crate::DbError::CreatedAtFloorRejected)
    ));
    let future = chrono::Utc::now().timestamp() + 3600;
    let initial = serde_json::to_value(queued_event(&keys, channel, future)).unwrap();
    db.scheduled_mutate(c, &owner, id, None, Some(&initial), future)
        .await
        .unwrap();
    // Simulate elapsed downtime without waiting hours. Only the fixture may
    // bypass admission; production cannot introduce a retroactive reservation.
    sqlx::query("UPDATE scheduled_messages SET event=$2,event_id=$3,send_at=$4,next_attempt_at=$4 WHERE id=$1")
        .bind(id).bind(&value).bind(event.id.to_bytes().as_slice()).bind(at).execute(db.pool()).await.unwrap();
    let fence = crate::replica_fence::ReplicaFence::new();
    let reserved = crate::replica_fence::probe_once(db.pool(), &fence)
        .await
        .unwrap();
    assert_eq!(reserved.fence_wall.timestamp(), at - 301);
    assert!(!fence.covers(chrono::DateTime::from_timestamp(at, 0).unwrap()));
    let mut claim = db
        .scheduled_claim(c, &owner, id, chrono::Utc::now().timestamp())
        .await
        .unwrap()
        .unwrap();
    let (stored, inserted) = claim.persist(&event, channel, None).await.unwrap();
    assert_eq!(stored.event.id, event.id);
    assert!(inserted);
    let rows = db.scheduled_list(c, &owner).await.unwrap();
    assert_eq!(rows[0].status, "sent");
    // The reservation cannot authorize a different event with the same old
    // timestamp, even on an admitted transaction carrying the reserved id.
    let unrelated = EventBuilder::new(Kind::Custom(9), "Unreserved old message")
        .tags([Tag::parse(["h".to_string(), channel.to_string()]).unwrap()])
        .custom_created_at(event.created_at)
        .sign_with_keys(&keys)
        .unwrap();
    let mut unrelated_tx = db.begin_event_write_transaction(c).await.unwrap();
    unrelated_tx.authorize_scheduled_event(event.id);
    assert!(matches!(
        crate::event::insert_event_with_thread_metadata_tx(
            &mut unrelated_tx,
            &unrelated,
            Some(channel),
            None
        )
        .await,
        Err(crate::DbError::CreatedAtFloorRejected)
    ));
    unrelated_tx.rollback().await.unwrap();
    let released = crate::replica_fence::probe_once(db.pool(), &fence)
        .await
        .unwrap();
    assert!(released.token > reserved.token);
    assert!(released.fence_wall.timestamp() > at);
    assert!(db
        .get_event_by_id(c, &event.id.to_bytes())
        .await
        .unwrap()
        .is_some());
    assert!(db
        .scheduled_claim(c, &owner, id, chrono::Utc::now().timestamp())
        .await
        .unwrap()
        .is_none());
    assert!(db
        .scheduled_mutate(c, &owner, id, Some(1), None, at)
        .await
        .is_err());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_claim_rollback_allows_recovery_and_excludes_other_workers() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let at = chrono::Utc::now().timestamp();
    let value = serde_json::to_value(queued_event(&keys, channel, at)).unwrap();
    let id = Uuid::new_v4();
    let owner = keys.public_key().to_bytes();
    db.scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .unwrap();
    let claim = db
        .scheduled_claim(c, &owner, id, at)
        .await
        .unwrap()
        .unwrap();
    assert!(db
        .scheduled_claim(c, &owner, id, at)
        .await
        .unwrap()
        .is_none());
    drop(claim);
    let claim = db
        .scheduled_claim(c, &owner, id, at)
        .await
        .unwrap()
        .unwrap();
    claim
        .finish("scheduled", Some("transient failure"))
        .await
        .unwrap();
    assert!(db
        .scheduled_claim(c, &owner, id, at)
        .await
        .unwrap()
        .is_none());
    let mut recovered = db
        .scheduled_claim(c, &owner, id, at + 10)
        .await
        .unwrap()
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(recovered.tx.as_mut().unwrap().conn())
        .await
        .unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(db.pool())
        .await
        .unwrap();
    let event: Event = serde_json::from_value(value.clone()).unwrap();
    assert!(recovered.persist(&event, channel, None).await.is_err());
    recovered
        .finish("scheduled", Some("Persistence interrupted"))
        .await
        .unwrap();
    let (attempts, retry): (i32, i64) =
        sqlx::query_as("SELECT attempts,next_attempt_at-ceil(extract(epoch FROM updated_at))::bigint FROM scheduled_messages WHERE id=$1")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(retry, 2, "backoff starts at the recorded failure time");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_lost_claim_cannot_publish_after_successful_cancellation() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let at = chrono::Utc::now().timestamp();
    let event = queued_event(&keys, channel, at);
    let value = serde_json::to_value(&event).unwrap();
    let id = Uuid::new_v4();
    let owner = keys.public_key().to_bytes();
    db.scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .unwrap();
    let mut claim = db
        .scheduled_claim(c, &owner, id, at)
        .await
        .unwrap()
        .unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(claim.tx.as_mut().unwrap().conn())
        .await
        .unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(db.pool())
        .await
        .unwrap();
    db.scheduled_mutate(c, &owner, id, Some(1), None, at)
        .await
        .unwrap();
    assert!(claim.persist(&event, channel, None).await.is_err());
    assert!(db
        .get_event_by_id(c, &event.id.to_bytes())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_writers_and_claims_honor_community_deletion_admission() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let at = chrono::Utc::now().timestamp();
    let value = serde_json::to_value(queued_event(&keys, channel, at)).unwrap();
    let id = Uuid::new_v4();
    let owner = keys.public_key().to_bytes();
    db.scheduled_mutate(c, &owner, id, None, Some(&value), at)
        .await
        .unwrap();
    crate::test_support::set_deletion_state(db.pool(), *c.as_uuid(), "fenced").await;
    assert!(db.scheduled_claim(c, &owner, id, at).await.is_err());
    assert!(db
        .scheduled_mutate(c, &owner, id, Some(1), None, at)
        .await
        .is_err());
    assert!(db
        .scheduled_due(at)
        .await
        .unwrap()
        .iter()
        .all(|(community, _, _, _)| *community != c));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_replay_uses_committed_event_and_revision_after_delivery() {
    let (db, _scratch, c, keys, channel) = fixture().await;
    let owner = keys.public_key().to_bytes();
    let id = Uuid::new_v4();
    let now = chrono::Utc::now().timestamp();
    let initial = serde_json::to_value(queued_event(&keys, channel, now + 3600)).unwrap();
    db.scheduled_mutate(c, &owner, id, None, Some(&initial), now + 3600)
        .await
        .unwrap();
    assert!(db
        .scheduled_replayed(c, &owner, id, None, &initial)
        .await
        .unwrap());
    assert!(!db
        .scheduled_replayed(c, &[7; 32], id, None, &initial)
        .await
        .unwrap());
    assert!(!db
        .scheduled_replayed(
            CommunityId::from_uuid(Uuid::new_v4()),
            &owner,
            id,
            None,
            &initial
        )
        .await
        .unwrap());
    assert!(!db
        .scheduled_replayed(c, &owner, id, Some(1), &initial)
        .await
        .unwrap());
    let immediate = queued_event(&keys, channel, now - 2);
    let value = serde_json::to_value(&immediate).unwrap();
    db.scheduled_mutate(c, &owner, id, Some(1), Some(&value), now - 2)
        .await
        .unwrap();
    assert!(db
        .scheduled_replayed(c, &owner, id, Some(1), &value)
        .await
        .unwrap());
    assert!(!db
        .scheduled_replayed(c, &owner, id, None, &initial)
        .await
        .unwrap());
    assert!(!db
        .scheduled_replayed(c, &owner, id, Some(2), &value)
        .await
        .unwrap());
    assert!(db
        .scheduled_mutate(c, &owner, id, None, Some(&value), now - 2)
        .await
        .is_err());
    let mut claim = db
        .scheduled_claim(c, &owner, id, now)
        .await
        .unwrap()
        .unwrap();
    claim.persist(&immediate, channel, None).await.unwrap();
    assert!(db
        .scheduled_replayed(c, &owner, id, Some(1), &value)
        .await
        .unwrap());
    let rows = db.scheduled_list(c, &owner).await.unwrap();
    assert_eq!(rows[0].revision, 2);
    assert_eq!(rows[0].status, "sent");
    assert_eq!(rows[0].send_at, now - 2);

    let cancelled = Uuid::new_v4();
    let other = serde_json::to_value(queued_event(&keys, channel, now + 7200)).unwrap();
    db.scheduled_mutate(c, &owner, cancelled, None, Some(&other), now + 7200)
        .await
        .unwrap();
    db.scheduled_mutate(c, &owner, cancelled, Some(1), None, now)
        .await
        .unwrap();
    assert!(!db
        .scheduled_replayed(c, &owner, cancelled, None, &other)
        .await
        .unwrap());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_user_content_cleanup_removes_private_queue_and_fences_worker() {
    use crate::user_deletion::{content_batches::ContentBatchOptions, ExecutionMode};

    let (db, _scratch, community, keys, channel) = fixture().await;
    let owner = keys.public_key().to_bytes();
    let id = Uuid::new_v4();
    let now = chrono::Utc::now().timestamp();
    let event = queued_event(&keys, channel, now);
    let value = serde_json::to_value(&event).unwrap();
    db.scheduled_mutate(community, &owner, id, None, Some(&value), now)
        .await
        .unwrap();
    let claim = db
        .scheduled_claim(community, &owner, id, now)
        .await
        .unwrap()
        .unwrap();
    let mut admission = db.pool().begin().await.unwrap();
    let exclusive: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1,0))")
            .bind(crate::deletion::community_deletion_lock_key(community))
            .fetch_one(&mut *admission)
            .await
            .unwrap();
    assert!(!exclusive, "a claim must exclude destructive user cleanup");
    admission.rollback().await.unwrap();
    drop(claim);

    let bystander = Keys::generate();
    let other = bystander.public_key().to_bytes();
    let other_channel = db
        .create_channel(
            community,
            "bystander",
            buzz_core::channel::ChannelType::Stream,
            buzz_core::channel::ChannelVisibility::Open,
            None,
            &other,
            None,
        )
        .await
        .unwrap();
    let other_event =
        serde_json::to_value(queued_event(&bystander, other_channel.id, now)).unwrap();
    db.scheduled_mutate(community, &other, id, None, Some(&other_event), now)
        .await
        .unwrap();
    let cancelled_id = Uuid::new_v4();
    let cancelled_at = now + 60;
    let cancelled_event = serde_json::to_value(queued_event(&keys, channel, cancelled_at)).unwrap();
    db.scheduled_mutate(
        community,
        &owner,
        cancelled_id,
        None,
        Some(&cancelled_event),
        cancelled_at,
    )
    .await
    .unwrap();
    db.scheduled_mutate(community, &owner, cancelled_id, Some(1), None, now)
        .await
        .unwrap();
    let options = ContentBatchOptions {
        community: *community.as_uuid(),
        pubkey: keys.public_key().to_hex(),
        relay_pubkey: None,
        batch_size: 1,
        max_items: 100,
    };
    let summary = db
        .user_deletion_store()
        .run_message_batches(&options, ExecutionMode::Delete, None, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(summary.items, 2);
    assert!(db
        .scheduled_list(community, &owner)
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .scheduled_claim(community, &owner, id, now)
        .await
        .unwrap()
        .is_none());
    assert!(db
        .get_event_by_id(community, event.id.as_bytes())
        .await
        .unwrap()
        .is_none());
    assert!(db
        .scheduled_mutate(community, &owner, cancelled_id, Some(1), None, now)
        .await
        .is_err());
    assert_eq!(db.scheduled_list(community, &other).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_scheduled_queue_expands_populated_ordinary_history() {
    let (pool, _scratch) = crate::test_support::ScratchDb::migrated_through(
        &crate::test_support::database_url(),
        "scheduled_upgrade",
        111,
    )
    .await;
    let db = Db::from_pool(pool);
    let community = db
        .ensure_configured_community("scheduled-upgrade.example")
        .await
        .unwrap()
        .id;
    let keys = Keys::generate();
    let owner = keys.public_key().to_bytes();
    let channel = db
        .create_channel(
            community,
            "history",
            buzz_core::channel::ChannelType::Stream,
            buzz_core::channel::ChannelVisibility::Open,
            None,
            &owner,
            None,
        )
        .await
        .unwrap()
        .id;
    let now = chrono::Utc::now().timestamp();
    let authored = queued_event(&keys, channel, now);
    db.insert_event(community, &authored, Some(channel))
        .await
        .unwrap();
    crate::migration::run_migrations(db.pool()).await.unwrap();
    assert!(db
        .get_event_by_id(community, authored.id.as_bytes())
        .await
        .unwrap()
        .is_some());
    let due = now + 3600;
    let scheduled = serde_json::to_value(queued_event(&keys, channel, due)).unwrap();
    db.scheduled_mutate(
        community,
        &owner,
        Uuid::new_v4(),
        None,
        Some(&scheduled),
        due,
    )
    .await
    .unwrap();
    assert_eq!(db.scheduled_list(community, &owner).await.unwrap().len(), 1);
    assert!(
        db.insert_event(
            community,
            &queued_event(&keys, channel, now + 1),
            Some(channel)
        )
        .await
        .unwrap()
        .1
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_terminal_receipts_compact_expire_and_bound_owner_storage() {
    let (db, _scratch, community, keys, channel) = fixture().await;
    let owner = keys.public_key().to_bytes();
    let receipt = Uuid::new_v4();
    let now = chrono::Utc::now().timestamp();
    let past = now - 1;
    let future = now + 3600;
    let event = serde_json::to_value(queued_event(&keys, channel, future)).unwrap();
    db.scheduled_mutate(community, &owner, receipt, None, Some(&event), future)
        .await
        .unwrap();
    db.scheduled_mutate(community, &owner, receipt, Some(1), None, now)
        .await
        .unwrap();
    let compact: bool =
        sqlx::query_scalar("SELECT event='null'::jsonb FROM scheduled_messages WHERE id=$1")
            .bind(receipt)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(compact);
    // An old cancellation cannot expire while the chosen send time is still
    // fresh. Seed the cleanup boundary without waiting 120 days.
    sqlx::query("UPDATE scheduled_messages SET updated_at=to_timestamp($2) WHERE id=$1")
        .bind(receipt)
        .bind(past - RETAIN_SECONDS)
        .execute(db.pool())
        .await
        .unwrap();
    db.scheduled_prune().await.unwrap();
    db.scheduled_mutate(community, &owner, receipt, Some(1), None, now)
        .await
        .unwrap();

    // Fill the retained population cheaply. The actual create/cancel above and
    // create below use the production quota and mutation paths.
    sqlx::query("INSERT INTO scheduled_messages(community_id,owner,id,event,event_id,send_at,next_attempt_at,status,updated_at)
        SELECT $1,$2,gen_random_uuid(),'null',decode(lpad(to_hex(n),64,'0'),'hex'),1,1,'cancelled',to_timestamp($4)
        FROM generate_series(1,$3::bigint) n")
        .bind(community.as_uuid()).bind(owner.as_slice()).bind(OWNER_LIMIT-1)
        .bind(past-RETAIN_SECONDS).execute(db.pool()).await.unwrap();
    let next = Uuid::new_v4();
    let value = serde_json::to_value(queued_event(&keys, channel, future + 1)).unwrap();
    assert!(db
        .scheduled_mutate(community, &owner, next, None, Some(&value), future + 1)
        .await
        .is_err());
    db.scheduled_prune().await.unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_messages WHERE community_id=$1 AND owner=$2",
    )
    .bind(community.as_uuid())
    .bind(owner.as_slice())
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(count, OWNER_LIMIT - 100);
    db.scheduled_mutate(community, &owner, next, None, Some(&value), future + 1)
        .await
        .unwrap();
    sqlx::query("UPDATE scheduled_messages SET send_at=1 WHERE id=$1")
        .bind(receipt)
        .execute(db.pool())
        .await
        .unwrap();
    // This exact receipt is eligible but may fall beyond the first bounded page.
    for _ in 0..41 {
        db.scheduled_prune().await.unwrap();
    }
    assert!(db
        .scheduled_mutate(community, &owner, receipt, Some(1), None, now)
        .await
        .is_err());
    assert_eq!(
        db.scheduled_list(community, &owner).await.unwrap()[0].id,
        next
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_schema_scheduled_expiry_verifies_prebuilt_index() {
    let url = crate::test_support::database_url();
    let (pool, _scratch) =
        crate::test_support::ScratchDb::migrated_through(&url, "scheduled_valid_index", 112).await;
    let schema = include_str!("../../../../../schema/tables/public/scheduled_messages.sql");
    let start = schema
        .find("CREATE INDEX scheduled_messages_expiry")
        .unwrap();
    sqlx::raw_sql(&schema[start..])
        .execute(&pool)
        .await
        .unwrap();
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE scheduled_messages IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    crate::migration::run_migrations(&pool)
        .await
        .expect("verify exact prebuild while a writer holds a lock that would block CREATE INDEX");
    writer.rollback().await.unwrap();

    let (pool, _scratch) =
        crate::test_support::ScratchDb::migrated_through(&url, "scheduled_wrong_index", 112).await;
    sqlx::query("CREATE INDEX scheduled_messages_expiry ON scheduled_messages (status)")
        .execute(&pool)
        .await
        .unwrap();
    let error = crate::migration::run_migrations(&pool).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("scheduled_messages_expiry invalid or wrong definition"),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn scheduled_late_archive_rolls_back_the_message_and_sent_state() {
    let (db, _scratch, community, keys, channel) = fixture().await;
    let owner = keys.public_key().to_bytes();
    let id = Uuid::new_v4();
    let now = chrono::Utc::now().timestamp();
    let event = queued_event(&keys, channel, now);
    let payload = serde_json::to_value(&event).unwrap();
    db.scheduled_mutate(community, &owner, id, None, Some(&payload), now)
        .await
        .unwrap();
    let mut claim = db
        .scheduled_claim(community, &owner, id, now)
        .await
        .unwrap()
        .unwrap();
    claim.lock_access(channel, false).await.unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        db.archive_channel(community, channel),
    )
    .await
    .expect("archive can commit before the scheduler's final channel lock")
    .unwrap();
    assert!(matches!(
        claim.persist(&event, channel, None).await,
        Err(DbError::AccessDenied(_))
    ));
    claim
        .finish("failed", Some("Archived before delivery"))
        .await
        .unwrap();
    assert!(db
        .get_event_by_id(community, event.id.as_bytes())
        .await
        .unwrap()
        .is_none());
    let rows = db.scheduled_list(community, &owner).await.unwrap();
    assert_eq!((rows[0].status.as_str(), rows[0].revision), ("failed", 1));
}
