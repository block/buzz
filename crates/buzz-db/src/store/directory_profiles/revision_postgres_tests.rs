use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn seeded_provenance_survives_absent_claim_but_real_claim_and_cleanup_replace_it() {
    let (db, c, keys, subject) = fixture().await;
    let now = Utc::now();
    let seeded = BTreeMap::from([("title".into(), "Synthetic".into())]);
    let empty = BTreeMap::new();
    let input = |fields, issued_at, admitted_at| DirectoryAdmission {
        issuer: "https://issuer.example.org",
        pubkey: &subject,
        issued_at,
        admitted_at,
        fields,
        membership_required: true,
        enabled: true,
    };
    let event = db
        .seed_directory_profile(Scope::Home(c), input(&seeded, now, now), &keys)
        .await
        .unwrap()
        .unwrap();
    assert!(db
        .admit_directory_profile(
            Scope::Home(c),
            input(
                &empty,
                now + chrono::Duration::seconds(1),
                now + chrono::Duration::seconds(1)
            ),
            &keys,
            false
        )
        .await
        .unwrap()
        .is_none());
    let current: serde_json::Value = sqlx::query_scalar(
        "SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&subject)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(current["id"], event.id.to_hex());
    // A real claim can predate the synthetic issuance, but its admission is newer.
    let real = BTreeMap::from([("title".into(), "Real".into())]);
    assert!(db
        .admit_directory_profile(
            Scope::Home(c),
            input(
                &real,
                now - chrono::Duration::seconds(1),
                now + chrono::Duration::seconds(2)
            ),
            &keys,
            true
        )
        .await
        .unwrap()
        .is_some());
    let seeded: bool = sqlx::query_scalar(
        "SELECT seeded FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&subject)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(!seeded);
    // A genuine empty claim is an explicit removal, not a claimless reconnect.
    db.admit_directory_profile(
        Scope::Home(c),
        input(
            &empty,
            now + chrono::Duration::seconds(3),
            now + chrono::Duration::seconds(3),
        ),
        &keys,
        true,
    )
    .await
    .unwrap();
    let exists: bool = sqlx::query_scalar(
        "SELECT event IS NOT NULL FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&subject)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(!exists);
    let synthetic = BTreeMap::from([("title".into(), "Synthetic again".into())]);
    db.seed_directory_profile(
        Scope::Home(c),
        input(
            &synthetic,
            now + chrono::Duration::seconds(4),
            now + chrono::Duration::seconds(4),
        ),
        &keys,
    )
    .await
    .unwrap()
    .unwrap();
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
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn sweep_isolates_a_bad_head_and_banned_subject_cannot_publish() {
    let (db, c, keys, subject) = fixture().await;
    let now = Utc::now();
    let fields = BTreeMap::from([("title".into(), "Engineer".into())]);
    sqlx::query("INSERT INTO community_bans(community_id,pubkey,banned,actor_pubkey) VALUES($1,decode($2,'hex'),true,decode($2,'hex'))").bind(c.as_uuid()).bind(&subject).execute(db.pool()).await.unwrap();
    assert!(db
        .publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: &subject,
                issued_at: now,
                admitted_at: now,
                fields: &fields,
                membership_required: true,
                enabled: true
            },
            &keys
        )
        .await
        .unwrap()
        .is_none());
    sqlx::query("DELETE FROM community_bans WHERE community_id=$1 AND pubkey=decode($2,'hex')")
        .bind(c.as_uuid())
        .bind(&subject)
        .execute(db.pool())
        .await
        .unwrap();
    let bad = Keys::generate().public_key().to_hex();
    for key in [&subject, &bad] {
        if key == &bad {
            sqlx::query(
                "INSERT INTO relay_members(community_id,pubkey,role) VALUES($1,$2,'member')",
            )
            .bind(c.as_uuid())
            .bind(key)
            .execute(db.pool())
            .await
            .unwrap();
        }
        db.seed_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: key,
                issued_at: now,
                admitted_at: now,
                fields: &fields,
                membership_required: true,
                enabled: true,
            },
            &keys,
        )
        .await
        .unwrap()
        .unwrap();
        db.claim_nip_fi_disconnect(
            crate::NipFiDisconnectMode::Enforce,
            &crate::NipFiCommandClaim {
                issuer: "https://issuer.example.org",
                jti: key,
                ttl_secs: 60,
                target_pubkey: nostr::PublicKey::from_hex(key).unwrap().to_bytes(),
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
    }
    sqlx::query("UPDATE nip_fi_directory_heads SET event='{}' WHERE community_id=$1 AND pubkey=$2")
        .bind(c.as_uuid())
        .bind(&bad)
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(db.sweep_revoked_directory_profiles().await.unwrap(), 1);
    let good: bool = sqlx::query_scalar(
        "SELECT event IS NULL FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&subject)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(good);
    sqlx::query("DELETE FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2")
        .bind(c.as_uuid())
        .bind(&bad)
        .execute(db.pool())
        .await
        .unwrap();
}
