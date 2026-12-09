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
