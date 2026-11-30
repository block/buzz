use super::*;
use buzz_core::CommunityId;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn drain_counts_only_current_uploads_for_the_requested_user() {
    let url = std::env::var("BUZZ_TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .unwrap();
    let db = Db::from_pool(sqlx::PgPool::connect(&url).await.unwrap());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("{}.example.org", community.as_uuid()))
        .execute(db.pool())
        .await
        .unwrap();
    let alice = nostr::Keys::generate().public_key();
    let bob = nostr::Keys::generate().public_key();
    assert!(handle(&db, &alice.to_hex(), false).await.is_err());
    let a = crate::acquire_media_upload(&db, community, &alice)
        .await
        .unwrap();
    let b = crate::acquire_media_upload(&db, community, &bob)
        .await
        .unwrap();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        handle(&db, &alice.to_hex(), true),
    )
    .await
    .unwrap()
    .unwrap_err()
    .to_string();
    assert!(error.contains("active=1"), "{error}");
    a.finish().await.unwrap();
    assert!(handle(&db, &alice.to_hex(), true).await.unwrap().drained);
    assert!(handle(&db, &bob.to_hex(), true).await.is_err());
    sqlx::query("UPDATE community_serving_write_leases SET lease_until=now()-interval '1 second' WHERE id=$1")
        .bind(b.lease().id).execute(db.pool()).await.unwrap();
    assert!(handle(&db, &bob.to_hex(), true).await.unwrap().drained);
    b.finish().await.unwrap();
    let agent = nostr::Keys::generate().public_key();
    let other = CommunityId::from_uuid(Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(other.as_uuid())
        .bind(format!("{}.example.org", other.as_uuid()))
        .execute(db.pool())
        .await
        .unwrap();
    for (id, owner) in [(community, alice), (other, bob)] {
        sqlx::query("INSERT INTO users(community_id,pubkey,agent_owner_pubkey) VALUES($1,$2,$3)")
            .bind(id.as_uuid())
            .bind(agent.as_bytes().as_slice())
            .bind(owner.as_bytes().as_slice())
            .execute(db.pool())
            .await
            .unwrap();
    }
    let upload = crate::acquire_media_upload(&db, community, &agent)
        .await
        .unwrap();
    assert_eq!(
        inspect(&db, &alice.to_hex(), true).await.unwrap().activity[0].active,
        1
    );
    assert!(handle(&db, &bob.to_hex(), true).await.unwrap().drained);
    sqlx::query("UPDATE users SET agent_owner_pubkey=$3 WHERE community_id=$1 AND pubkey=$2")
        .bind(community.as_uuid())
        .bind(agent.as_bytes().as_slice())
        .bind(bob.as_bytes().as_slice())
        .execute(db.pool())
        .await
        .unwrap();
    assert!(handle(&db, &alice.to_hex(), true).await.unwrap().drained);
    assert_eq!(
        inspect(&db, &bob.to_hex(), true).await.unwrap().activity[0].active,
        1
    );
    upload.finish().await.unwrap();
    let legacy = crate::acquire_serving_write(&db, community, "media_upload")
        .await
        .unwrap();
    let report = inspect(&db, &alice.to_hex(), true).await.unwrap();
    assert_eq!(report.activity[0].active, 0);
    assert_eq!(report.activity[0].unattributed, 1);
    legacy.finish().await.unwrap();
}
