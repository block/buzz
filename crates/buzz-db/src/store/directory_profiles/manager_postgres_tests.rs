use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn manager_same_issuer_order_and_sql_limit() {
    let (db, c, keys, subject) = fixture().await;
    let fields = BTreeMap::from([("manager".into(), "alice".into())]);
    let now = Utc::now();
    let publish = || {
        db.publish_directory_profile(
            Scope::Home(c),
            DirectoryAdmission {
                issuer: "https://issuer.example.org",
                pubkey: &subject,
                issued_at: now,
                admitted_at: now,
                fields: &fields,
                membership_required: true,
                enabled: true,
            },
            &keys,
        )
    };
    let unmatched = publish().await.unwrap().unwrap();
    assert_eq!(tag(&unmatched, "manager"), Some("alice"));
    assert!(tag(&unmatched, "m").is_none());
    let mut managers = [
        Keys::generate().public_key().to_hex(),
        Keys::generate().public_key().to_hex(),
    ];
    managers.sort();
    let wrong_issuer = Keys::generate().public_key().to_hex();
    for (key, issuer) in [
        (&managers[0], "https://issuer.example.org"),
        (&managers[1], "https://issuer.example.org"),
        (&wrong_issuer, "https://other.example.org"),
    ] {
        sqlx::query("INSERT INTO relay_members(community_id,pubkey,role) VALUES($1,$2,'member')")
            .bind(c.as_uuid())
            .bind(key)
            .execute(db.pool())
            .await
            .unwrap();
        db.publish_verified_profile(
            Scope::Home(c),
            crate::verified_profiles::ProfileAdmission {
                community: c,
                issuer,
                pubkey: key,
                issued_at: now,
                admitted_at: now,
                display_name: "Alice",
                username: "alice",
                full_name: None,
                label: "Example",
                refresh_seconds: 3600,
                membership_required: true,
            },
            &keys,
        )
        .await
        .unwrap()
        .unwrap();
    }
    let event = publish().await.unwrap().unwrap();
    assert_eq!(tag(&event, "m"), Some(managers[0].as_str()));
    for i in 1..=4 {
        let noise = EventBuilder::new(Kind::Custom(KIND_DIRECTORY_PROFILE as u16), "")
            .tags([
                Tag::parse(["d", Keys::generate().public_key().to_hex().as_str()]).unwrap(),
                Tag::parse(["m", wrong_issuer.as_str()]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(event.created_at.as_secs() + i))
            .sign_with_keys(&keys)
            .unwrap();
        db.insert_event(Scope::Home(c), &noise).await.unwrap();
    }
    let mut query = crate::event::EventQuery::for_community(c);
    query.kinds = Some(vec![KIND_DIRECTORY_PROFILE as i32]);
    query.tag_values = vec![("m".into(), vec![managers[0].clone()])];
    query.limit = Some(1);
    let found = db.query_events(query.scope(), &query).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].event.id, event.id);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn disabled_creates_no_rows_and_empty_claim_keeps_ordering_tombstone() {
    let (db, c, keys, subject) = fixture().await;
    let now = Utc::now();
    let empty = BTreeMap::new();
    let fields = BTreeMap::from([("title".into(), "Engineer".into())]);
    db.publish_directory_profile(
        Scope::Home(c),
        DirectoryAdmission {
            issuer: "https://issuer.example.org",
            pubkey: &subject,
            issued_at: now,
            admitted_at: now,
            fields: &empty,
            membership_required: true,
            enabled: false,
        },
        &keys,
    )
    .await
    .unwrap();
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nip_fi_directory_heads WHERE community_id=$1")
            .bind(c.as_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(rows, 0);
    db.publish_directory_profile(
        Scope::Home(c),
        DirectoryAdmission {
            issuer: "https://issuer.example.org",
            pubkey: &subject,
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
    db.publish_directory_profile(
        Scope::Home(c),
        DirectoryAdmission {
            issuer: "https://issuer.example.org",
            pubkey: &subject,
            issued_at: now + chrono::Duration::seconds(1),
            admitted_at: now + chrono::Duration::seconds(1),
            fields: &empty,
            membership_required: true,
            enabled: true,
        },
        &keys,
    )
    .await
    .unwrap();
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
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND kind=$2")
            .bind(c.as_uuid())
            .bind(KIND_DIRECTORY_PROFILE as i32)
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(rows, 0);
}
