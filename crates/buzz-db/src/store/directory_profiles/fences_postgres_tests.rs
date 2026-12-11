use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delayed_first_publication_has_a_database_clock_deadline() {
    let (db, c, keys, subject) = fixture().await;
    let fields = BTreeMap::from([("title".into(), "Engineer".into())]);
    let at = Utc::now() - chrono::Duration::minutes(3);
    let event = db
        .publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: &subject,
                issued_at: at,
                admitted_at: at,
                fields: &fields,
                membership_required: true,
                enabled: true,
            },
            &keys,
        )
        .await
        .unwrap();
    assert!(event.is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn cutoff_revocation_does_not_block_a_newer_assertion_or_its_refresh() {
    let (db, c, keys, subject) = fixture().await;
    let issuer = "https://issuer.example.org";
    let fields = BTreeMap::from([("title".into(), "Engineer".into())]);
    let at = Utc::now() - chrono::Duration::seconds(5);
    let publish = |issued_at, admitted_at| {
        db.publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer,
                pubkey: &subject,
                issued_at,
                admitted_at,
                fields: &fields,
                membership_required: true,
                enabled: true,
            },
            &keys,
        )
    };
    publish(at, at).await.unwrap().unwrap();
    let now = Utc::now();
    db.claim_nip_fi_disconnect(
        crate::NipFiDisconnectMode::Enforce,
        &crate::NipFiCommandClaim {
            issuer,
            jti: "directory-cutoff",
            ttl_secs: 60,
            target_pubkey: nostr::PublicKey::from_hex(&subject).unwrap().to_bytes(),
            revoke_through: Some(at.timestamp() + 1),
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
    let fresh = now;
    assert!(publish(fresh, now).await.unwrap().is_some());
    let changed = BTreeMap::from([("title".into(), "Staff engineer".into())]);
    assert!(db
        .publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer,
                pubkey: &subject,
                issued_at: fresh,
                admitted_at: now + chrono::Duration::milliseconds(1),
                fields: &changed,
                membership_required: true,
                enabled: true
            },
            &keys
        )
        .await
        .unwrap()
        .is_some());
    let current: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT event FROM nip_fi_directory_heads WHERE community_id=$1 AND pubkey=$2",
    )
    .bind(c.as_uuid())
    .bind(&subject)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(current.is_some());
}
