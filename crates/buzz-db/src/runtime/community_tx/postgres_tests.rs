//! PostgreSQL tests for `CommunityTx`: scope admission, and staging at the
//! real savepoint writer boundary, before a missing database row could hide
//! incorrectly staged work from the enqueue worker.

use super::*;
use crate::replaceable::{ParameterizedReplacePrecondition, ParameterizedReplaceStatus};
use crate::{Db, DbConfig, Scope};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

#[tokio::test]
#[ignore = "requires Postgres"]
async fn savepoint_failure_and_duplicate_preserve_only_surviving_timestamp_pairs() {
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        push_enabled: true,
        ..DbConfig::default()
    })
    .await
    .unwrap();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("push-savepoint-{community}.example"))
        .execute(db.pool())
        .await
        .unwrap();
    let keys = Keys::generate();
    let mention = Keys::generate().public_key().to_hex();
    // The generic transaction-bound replacement seam supports arbitrary kinds.
    // Use a push-eligible kind here so staging before savepoint release is
    // observable; ordinary NIP-33 kinds are not push eligible.
    let event = |slot: &str, timestamp: u64| {
        EventBuilder::new(Kind::Custom(9), slot)
            .tags([
                Tag::identifier(slot),
                Tag::parse(["p", mention.as_str()]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(timestamp))
            .sign_with_keys(&keys)
            .unwrap()
    };
    let retained = event("retained", 1_769_904_000);
    let failed = event("failed", 1_772_323_200);
    let duplicate = event("duplicate", 1_775_001_600);
    let later = event("later", 1_777_593_600);
    // A tombstoned row makes the replacement's insert take its actual
    // ON CONFLICT / ROLLBACK TO SAVEPOINT arm, not its early live-head no-op.
    crate::event::insert_event(db.pool(), community, &duplicate, None)
        .await
        .unwrap();
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(community.as_uuid())
        .bind(duplicate.id.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    // Test-local constraint injects an indexing failure after the event INSERT,
    // without changing production triggers or any persistent schema contract.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE event_mentions ADD CONSTRAINT reject_failed_timestamp_test \
         CHECK (event_id <> decode('{}', 'hex'))",
        hex::encode(failed.id.as_bytes()),
    )))
    .execute(db.pool())
    .await
    .unwrap();
    let mut tx = db
        .begin_event_write_transaction(Scope::Home(community))
        .await
        .unwrap();
    assert!(
        crate::event::insert_event_in_transaction(&mut tx, &retained, None)
            .await
            .unwrap()
            .1
    );
    assert_eq!(tx.push_events.len(), 1);
    let error = db
        .replace_parameterized_event_in_transaction(
            Scope::Home(tx.community()),
            &mut tx,
            &failed,
            "failed",
            ParameterizedReplacePrecondition::Unconditional,
        )
        .await
        .expect_err("index failure rolls replacement back to savepoint");
    assert!(error.to_string().contains("reject_failed_timestamp_test"));
    assert_eq!(tx.push_events.len(), 1, "failed savepoint stages nothing");
    let replay = db
        .replace_parameterized_event_in_transaction(
            Scope::Home(tx.community()),
            &mut tx,
            &duplicate,
            "duplicate",
            ParameterizedReplacePrecondition::Unconditional,
        )
        .await
        .unwrap();
    assert_eq!(replay.status, ParameterizedReplaceStatus::Duplicate);
    assert_eq!(
        tx.push_events.len(),
        1,
        "duplicate savepoint stages nothing"
    );
    let result = db
        .replace_parameterized_event_in_transaction(
            Scope::Home(tx.community()),
            &mut tx,
            &later,
            "later",
            ParameterizedReplacePrecondition::Unconditional,
        )
        .await
        .unwrap();
    assert_eq!(result.status, ParameterizedReplaceStatus::Inserted);
    assert_eq!(tx.push_events.len(), 2);
    for (staged, event) in tx.push_events.iter().zip([&retained, &later]) {
        assert_eq!(staged.event_id, event.id.as_bytes().as_slice());
        assert_eq!(
            staged.created_at.timestamp(),
            event.created_at.as_secs() as i64
        );
    }
    tx.commit().await.unwrap();
    db.push_enqueue.as_ref().unwrap().flush().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn admission_records_the_scope_and_rejects_fleet() {
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        ..DbConfig::default()
    })
    .await
    .unwrap();
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("community-tx-scope-{community}.example"))
        .execute(db.pool())
        .await
        .unwrap();
    let store = DeletionStore::new(db.pool().clone());

    let channel = Scope::Channel(community, Uuid::new_v4());
    let tx = db.pool().begin().await.unwrap();
    let admitted = CommunityTx::admit(tx, &store, channel.clone())
        .await
        .unwrap();
    assert_eq!(admitted.scope(), &channel);
    assert_eq!(admitted.community(), community);
    admitted.rollback().await.unwrap();

    // An event write transaction opened for a community records its home scope.
    let event_write = db
        .begin_event_write_transaction(Scope::Home(community))
        .await
        .unwrap();
    assert_eq!(event_write.scope(), &Scope::Home(community));
    event_write.rollback().await.unwrap();

    let tx = db.pool().begin().await.unwrap();
    let fleet = CommunityTx::admit(tx, &store, Scope::Fleet).await;
    assert!(
        matches!(fleet, Err(DbError::InvalidData(_))),
        "a fleet scope names no community to admit: {fleet:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn serving_lease_admission_records_the_scope_and_rejects_another_community() {
    let db = Db::new(&DbConfig {
        database_url: crate::test_support::database_url(),
        ..DbConfig::default()
    })
    .await
    .unwrap();
    let community = db
        .ensure_configured_community(
            Scope::Fleet,
            &format!("community-tx-lease-{}.example", Uuid::new_v4().simple()),
        )
        .await
        .unwrap()
        .id;
    let store = db.deletion_store();
    let lease = store
        .acquire_serving_write_lease(
            community,
            "scope_test",
            "community-tx-lease-scope",
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap();

    for scope in [
        Scope::Channel(community, Uuid::new_v4()),
        Scope::Home(community),
    ] {
        let tx = db.pool().begin().await.unwrap();
        let admitted = CommunityTx::admit_with_serving_lease(tx, &store, &lease, scope.clone())
            .await
            .unwrap();
        assert_eq!(admitted.scope(), &scope);
        assert_eq!(admitted.community(), community);
        admitted.rollback().await.unwrap();
    }

    let tx = db.pool().begin().await.unwrap();
    let other = CommunityId::from_uuid(Uuid::new_v4());
    let mismatched =
        CommunityTx::admit_with_serving_lease(tx, &store, &lease, Scope::Home(other)).await;
    let Err(DbError::InvalidData(_)) = mismatched else {
        panic!("a scope for another community must not use this lease");
    };
}
