use nostr::{EventBuilder, Keys, Kind, Tag};

use super::*;
use crate::{event::EventQuery, test_support, Scope};

#[tokio::test]
#[ignore = "requires Postgres"]
async fn repository_scope_is_stamped_and_missing_roots_can_resolve_on_read() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_scope").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    let coordinate = format!("30617:{}:example", keys.public_key().to_hex());

    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-scope-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();

    let issue = EventBuilder::new(Kind::Custom(1621), "Example issue")
        .tag(Tag::parse(["a", &coordinate]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    let assignment = EventBuilder::new(Kind::TextNote, "Example assignment")
        .tags([
            Tag::parse(["e", &issue.id.to_hex(), "", "root"]).unwrap(),
            Tag::parse(["a", &coordinate]).unwrap(),
            Tag::parse(["t", "assignment"]).unwrap(),
            Tag::parse(["prior", &"42".repeat(32)]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();
    let ordinary = EventBuilder::new(Kind::TextNote, "Example note")
        .sign_with_keys(&keys)
        .unwrap();
    let conflicting = EventBuilder::new(Kind::Custom(1111), "Conflicting addresses")
        .tags([
            Tag::parse(["A", &coordinate]).unwrap(),
            Tag::parse(["a", &format!("{coordinate}-other")]).unwrap(),
        ])
        .sign_with_keys(&keys)
        .unwrap();

    let stamp = |event_id: nostr::EventId| {
        let pool = &pool;
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
            )
            .bind(community.as_uuid())
            .bind(event_id.to_bytes().to_vec())
            .fetch_one(pool)
            .await
            .unwrap()
        }
    };
    let mut query = EventQuery::for_community(community);
    query.ids = Some(vec![assignment.id.to_bytes().to_vec()]);
    query.git_reader = Some(Reader {
        pubkey: keys.public_key().to_bytes(),
        channel_ids: None,
    });
    for event in [&ordinary, &assignment, &conflicting] {
        assert!(
            db.insert_event(Scope::Home(community), event)
                .await
                .unwrap()
                .1
        );
    }
    assert_eq!(stamp(ordinary.id).await.as_deref(), Some(""));
    assert_eq!(stamp(assignment.id).await, None);
    assert_eq!(stamp(conflicting.id).await, None);
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 0);

    assert!(
        db.insert_event(Scope::Home(community), &issue)
            .await
            .unwrap()
            .1
    );
    assert_eq!(stamp(issue.id).await.as_deref(), Some(coordinate.as_str()));
    assert_eq!(db.count_events(query.scope(), &query).await.unwrap(), 1);
    let events = db.query_events(query.scope(), &query).await.unwrap();
    assert_eq!(events[0].event.id, assignment.id);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ref_state_addresses_stamp_the_ref_state_coordinate() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_ref_state").await;
    let db = Db::from_pool(pool.clone());
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
        .bind(community.as_uuid())
        .bind(format!("repo-ref-state-{}.example", community.as_uuid()))
        .execute(&pool)
        .await
        .unwrap();

    let address = format!("30618:{}:example", keys.public_key().to_hex());
    let deletion = EventBuilder::new(Kind::EventDeletion, "")
        .tag(Tag::parse(["a", &address]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    let malformed = EventBuilder::new(Kind::EventDeletion, "")
        .tag(Tag::parse(["a", "30618"]).unwrap())
        .sign_with_keys(&keys)
        .unwrap();
    for event in [&deletion, &malformed] {
        assert!(needs_audience_lookup(event));
        assert!(
            db.insert_event(Scope::Home(community), event)
                .await
                .unwrap()
                .1
        );
    }
    let stamp = |event_id: nostr::EventId| {
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT repo_coordinate FROM events WHERE community_id = $1 AND id = $2",
        )
        .bind(community.as_uuid())
        .bind(event_id.to_bytes().to_vec())
        .fetch_one(&pool)
    };
    // Ref-state is addressed by registry name, as its own stamp is.
    assert_eq!(
        stamp(deletion.id).await.unwrap().as_deref(),
        Some("30618:example")
    );
    assert_eq!(stamp(malformed.id).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn distinct_ancestry_budget_accepts_shared_parents_and_rejects_cycles() {
    let (pool, _database) =
        test_support::ScratchDb::migrated(&test_support::database_url(), "repo_ancestry").await;
    let community = CommunityId::from_uuid(Uuid::new_v4());
    let keys = Keys::generate();
    let coordinate = format!("30617:{}:example", keys.public_key().to_hex());
    let mut tx = pool.begin().await.unwrap();
    // Exercise the resolver against synthetic historical rows, including a
    // cycle that normal signed event IDs cannot express.
    sqlx::query(
        "CREATE TEMP TABLE events (
            community_id uuid, id bytea PRIMARY KEY, kind int, tags jsonb,
            d_tag text, pubkey bytea, created_at timestamptz
         ) ON COMMIT DROP",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    for marked in [false, true] {
        let id = |n| format!("{:064x}", n + if marked { 1000 } else { 0 });
        let root = id(1);
        for n in 1..=129 {
            let tags = if n == 1 {
                serde_json::json!([["a", coordinate]])
            } else if marked {
                serde_json::json!([["e", root, "", "root"], ["e", id(n - 1), "", "reply"]])
            } else {
                serde_json::json!([["e", root], ["e", id(n - 1)]])
            };
            sqlx::query(
                "INSERT INTO events VALUES ($1, decode($2, 'hex'), $3, $4, NULL, $5, now())",
            )
            .bind(community.as_uuid())
            .bind(id(n))
            .bind(if n == 1 { 1621 } else { 1 })
            .bind(tags)
            .bind(keys.public_key().to_bytes().to_vec())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        for (n, expected) in [
            (21, Some(coordinate.as_str())),
            (128, Some(coordinate.as_str())),
            (129, None),
        ] {
            let actual = resolve_ancestry(&mut tx, community, &id(n)).await;
            assert_eq!(actual.as_deref(), expected, "marked={marked}, nodes={n}");
        }
        sqlx::query("UPDATE events SET tags = $1 WHERE id = decode($2, 'hex')")
            .bind(serde_json::json!([["a", coordinate], ["e", id(2)]]))
            .bind(&root)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(resolve_ancestry(&mut tx, community, &id(2)).await, None);
    }
}

async fn resolve_ancestry(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    community: CommunityId,
    event_id: &str,
) -> Option<String> {
    let mut query = QueryBuilder::new("SELECT ");
    push_resolve_coordinate(&mut query, "candidate");
    query
        .push(" FROM events candidate WHERE candidate.community_id = ")
        .push_bind(community.as_uuid())
        .push(" AND candidate.id = decode(")
        .push_bind(event_id)
        .push(", 'hex')");
    query
        .build_query_scalar()
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}
