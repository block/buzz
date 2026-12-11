use super::*;
#[path = "fences_postgres_tests.rs"]
mod fences_postgres_tests;
#[path = "manager_postgres_tests.rs"]
mod manager_postgres_tests;
#[path = "revision_postgres_tests.rs"]
mod revision_postgres_tests;

async fn fixture() -> (Db, CommunityId, Keys, String) {
    let db = Db::new(&crate::DbConfig {
        database_url: crate::test_support::database_url(),
        ..Default::default()
    })
    .await
    .unwrap();
    if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
        db.migrate().await.unwrap();
    }
    let community = CommunityId::from_uuid(uuid::Uuid::new_v4());
    sqlx::query("INSERT INTO communities(id,host) VALUES($1,$2)")
        .bind(community.as_uuid())
        .bind(format!("directory-{}.test", community.as_uuid()))
        .execute(db.pool())
        .await
        .unwrap();
    let subject = Keys::generate().public_key().to_hex();
    sqlx::query("INSERT INTO relay_members(community_id,pubkey,role) VALUES($1,$2,'member')")
        .bind(community.as_uuid())
        .bind(&subject)
        .execute(db.pool())
        .await
        .unwrap();
    (db, community, Keys::generate(), subject)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn directory_independent_lifecycle_and_cleanup() {
    let (db, c, keys, subject) = fixture().await;
    let fields = BTreeMap::from([
        ("title".into(), "Engineer".into()),
        ("email".into(), "alice@example.org".into()),
    ]);
    let at = Utc::now();
    let publish = |fields, issued_at| {
        db.publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: &subject,
                issued_at,
                admitted_at: at,
                fields,
                enabled: true,
                membership_required: true,
            },
            &keys,
        )
    };
    let event = publish(&fields, at).await.unwrap().unwrap();
    assert_eq!(tag(&event, "title"), Some("Engineer"));
    assert!(publish(&fields, at).await.unwrap().is_none());
    let empty = BTreeMap::new();
    assert!(publish(&empty, at - chrono::Duration::seconds(1))
        .await
        .unwrap()
        .is_none());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2 AND deleted_at IS NULL",
    )
    .bind(c.as_uuid())
    .bind(KIND_DIRECTORY_PROFILE as i32)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(count, 1);
    let keep = vec!["title".into()];
    let result = db
        .cleanup_directory_profiles(
            Scope::Home(c),
            DirectoryCleanup {
                issuer: "https://issuer.example.org",
                fields: &keep,
                after: "",
            },
            &keys,
        )
        .await
        .unwrap();
    assert_eq!(result.events.len(), 1);
    assert!(tag(&result.events[0], "email").is_none());
    assert!(result.events[0].created_at > event.created_at);
    let result = db
        .cleanup_directory_profiles(
            Scope::Home(c),
            DirectoryCleanup {
                issuer: "https://issuer.example.org",
                fields: &[],
                after: "",
            },
            &keys,
        )
        .await
        .unwrap();
    assert_eq!(result.deleted, 1);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2")
            .bind(c.as_uuid())
            .bind(KIND_DIRECTORY_PROFILE as i32)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn directory_revocation_is_durable_and_identity_independent() {
    let (db, c, keys, subject) = fixture().await;
    let fields = BTreeMap::from([("department".into(), "Engineering".into())]);
    let at = Utc::now() - chrono::Duration::seconds(5);
    db.publish_directory_profile(
        Scope::Home(c),
        DirectoryAdmission {
            issuer: "https://issuer.example.org",
            pubkey: &subject,
            issued_at: at,
            admitted_at: at,
            fields: &fields,
            enabled: true,
            membership_required: true,
        },
        &keys,
    )
    .await
    .unwrap()
    .unwrap();
    let now = Utc::now();
    db.claim_nip_fi_disconnect(
        crate::NipFiDisconnectMode::Enforce,
        &crate::NipFiCommandClaim {
            issuer: "https://issuer.example.org",
            jti: "directory-leaver",
            ttl_secs: 60,
            target_pubkey: nostr::PublicKey::from_hex(&subject).unwrap().to_bytes(),
            revoke_through: None,
            until_secs: now.timestamp() + 60,
            until_nanos: 0,
            active_capacity: 100,
            retained_capacity: 100,
            max_connection_lifetime_secs: 60,
        },
    )
    .await
    .unwrap();
    assert_eq!(db.sweep_revoked_directory_profiles().await.unwrap(), 1);
    assert_eq!(db.sweep_revoked_directory_profiles().await.unwrap(), 0);
    // Simulate eventual disconnect GC without sleeping: the head's durable
    // admission watermark must still reject an old in-flight completion.
    sqlx::query(
        "DELETE FROM nip_fi_disconnects WHERE issuer=$1 AND target_pubkey=decode($2,'hex')",
    )
    .bind("https://issuer.example.org")
    .bind(&subject)
    .execute(db.pool())
    .await
    .unwrap();
    assert!(db
        .publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: &subject,
                issued_at: at,
                admitted_at: at,
                fields: &fields,
                enabled: true,
                membership_required: true
            },
            &keys
        )
        .await
        .unwrap()
        .is_none());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2")
            .bind(c.as_uuid())
            .bind(KIND_DIRECTORY_PROFILE as i32)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(count, 0);
}
