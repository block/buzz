use super::*;
use buzz_core::CommunityId;
use nostr::{Event, JsonUtil, Keys};
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn directory_subject_erasure_and_report_manager_detach() {
    let db = crate::Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        ..Default::default()
    })
    .await
    .unwrap();
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
        db.migrate().await.unwrap();
    }
    let c = CommunityId::from_uuid(Uuid::new_v4());
    let relay = Keys::generate();
    let human = Keys::generate().public_key().to_hex();
    let report = Keys::generate().public_key().to_hex();
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(c.as_uuid())
        .bind(format!("directory-delete-{}.test", c.as_uuid()))
        .execute(db.pool())
        .await
        .unwrap();
    for key in [&human, &report] {
        sqlx::query("INSERT INTO users(community_id,pubkey,display_name) VALUES($1,decode($2,'hex'),'Fictional user')").bind(c.as_uuid()).bind(key).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO relay_members(community_id,pubkey,role) VALUES($1,$2,'member')")
            .bind(c.as_uuid())
            .bind(key)
            .execute(db.pool())
            .await
            .unwrap();
    }
    let now = chrono::Utc::now();
    let issuer = "https://issuer.example.org";
    db.publish_verified_profile(
        crate::Scope::Home(c),
        crate::verified_profiles::ProfileAdmission {
            community: c,
            issuer,
            pubkey: &human,
            issued_at: now,
            admitted_at: now,
            display_name: "Alice",
            username: "alice",
            full_name: None,
            label: "Example",
            refresh_seconds: 3600,
            membership_required: true,
        },
        &relay,
    )
    .await
    .unwrap()
    .unwrap();
    for (key, fields) in [
        (&human, BTreeMap::from([("title".into(), "Manager".into())])),
        (
            &report,
            BTreeMap::from([
                ("manager".into(), "alice".into()),
                ("title".into(), "Engineer".into()),
            ]),
        ),
    ] {
        db.seed_directory_profile(
            crate::Scope::Home(c),
            crate::directory_profiles::DirectoryAdmission {
                issuer,
                pubkey: key,
                issued_at: now,
                admitted_at: now,
                fields: &fields,
                enabled: true,
                membership_required: true,
            },
            &relay,
        )
        .await
        .unwrap()
        .unwrap();
    }
    let old: serde_json::Value = sqlx::query_scalar(
        "SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&report)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(old["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t[0] == "m" && t[1] == human));
    sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
        .bind(c.as_uuid())
        .bind(&human)
        .execute(db.pool())
        .await
        .unwrap();
    let options = ProfileBatchOptions {
        community: *c.as_uuid(),
        pubkey: human.clone(),
        relay_pubkeys: vec![relay.public_key().to_hex()],
        batch_size: 100,
        max_items: 1000,
    };
    // Wrong signing authority fails before deleting the subject's own directory.
    assert!(db
        .user_deletion_store()
        .run_profile_batches(
            &options,
            true,
            Some(&Keys::generate().secret_key().to_secret_hex()),
            &mut Vec::new()
        )
        .await
        .is_err());
    let result = db
        .user_deletion_store()
        .run_profile_batches(
            &options,
            true,
            Some(&relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.record, "delete_complete");
    let own: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&human)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(own, 0);
    let new: serde_json::Value = sqlx::query_scalar(
        "SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&report)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let event = Event::from_json(new.to_string()).unwrap();
    event.verify().unwrap();
    assert!(new["created_at"].as_u64().unwrap() > old["created_at"].as_u64().unwrap());
    assert!(new["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t[0] == "manager" && t[1] == "alice"));
    assert!(!new["tags"].as_array().unwrap().iter().any(|t| t[0] == "m"));
    let remaining:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2 AND (d_tag=$3 OR tags @> $4::jsonb)").bind(c.as_uuid()).bind(buzz_core::kind::KIND_DIRECTORY_PROFILE as i32).bind(&human).bind(json!([["m",human]])).fetch_one(db.pool()).await.unwrap();
    assert_eq!(remaining, 0);
}
