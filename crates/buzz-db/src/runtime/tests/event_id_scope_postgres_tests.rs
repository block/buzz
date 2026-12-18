//! Lookups by event id read only the channels their scope names: an id that
//! belongs to another channel reads as missing, whichever lookup finds it.
use super::*;
use crate::{Scope, HOME_CHANNEL_ID};

fn key(event: &nostr::Event) -> ([u8; 32], i64) {
    (event.id.to_bytes(), event.created_at.as_secs() as i64)
}

struct Fixture {
    db: Db,
    pool: PgPool,
    community: CommunityId,
    a: Uuid,
    b: Uuid,
    in_a: nostr::Event,
    in_b: nostr::Event,
    home: nostr::Event,
    _scratch: ScratchDb,
}

async fn fixture() -> Fixture {
    let admin_url = crate::test_support::database_url();
    let (pool, scratch) = ScratchDb::migrated(&admin_url, "id_scope").await;
    let keys = nostr::Keys::generate();
    let (cid, a, b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    seed_community_channel(&pool, cid, a, &keys).await;
    sqlx::query(
        "INSERT INTO channels (id, community_id, name, channel_type, visibility, created_by) \
         VALUES ($1, $2, 'second', 'stream', 'open', $3)",
    )
    .bind(b)
    .bind(cid)
    .bind(keys.public_key().to_bytes().as_slice())
    .execute(&pool)
    .await
    .expect("second channel");
    let in_a = signed_event_at(&keys, "in-a", 1_773_532_800);
    let in_b = signed_event_at(&keys, "in-b", 1_773_532_801);
    let home = signed_event_at(&keys, "home", 1_773_532_802);
    insert_top_level(&pool, cid, a, &in_a).await;
    insert_top_level(&pool, cid, b, &in_b).await;
    let community = CommunityId::from_uuid(cid);
    crate::test_support::insert_historical_event(&pool, community, &home, HOME_CHANNEL_ID).await;
    Fixture {
        db: Db::from_pools(pool.clone(), pool.clone()),
        pool,
        community,
        a,
        b,
        in_a,
        in_b,
        home,
        _scratch: scratch,
    }
}

/// `(scope, expected)` for the three events: `in_a`, `in_b`, `home`.
fn scopes(fx: &Fixture) -> Vec<(Scope, [bool; 3])> {
    let c = fx.community;
    vec![
        (Scope::Channel(c, fx.a), [true, false, false]),
        (Scope::Channel(c, fx.b), [false, true, false]),
        (Scope::Channel(c, Uuid::new_v4()), [false, false, false]),
        (Scope::Home(c), [false, false, true]),
        // The nil channel is the home channel.
        (Scope::Channel(c, HOME_CHANNEL_ID), [false, false, true]),
        (Scope::Channels(c, vec![fx.a, fx.b]), [true, true, false]),
        (
            Scope::Channels(c, vec![fx.b, HOME_CHANNEL_ID]),
            [false, true, true],
        ),
        (Scope::Community(c), [true, true, true]),
    ]
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_id_finds_only_an_event_in_the_scope_channels() {
    let fx = fixture().await;
    let events = [&fx.in_a, &fx.in_b, &fx.home];
    for (scope, expected) in scopes(&fx) {
        for (event, found) in events.iter().zip(expected) {
            let id = event.id.as_bytes();
            let live = fx.db.get_event_by_id(scope.clone(), id).await.unwrap();
            let for_write = fx
                .db
                .get_event_by_id_for_event_write(scope.clone(), id)
                .await
                .unwrap();
            let with_deleted = fx
                .db
                .get_event_by_id_including_deleted(scope.clone(), id)
                .await
                .unwrap();
            let with_deleted_for_write = fx
                .db
                .get_event_by_id_including_deleted_for_event_write(scope.clone(), id)
                .await
                .unwrap();
            let by_time = fx
                .db
                .get_event_by_id_and_created_at_for_event_write(
                    scope.clone(),
                    id,
                    event.created_at.as_secs() as i64,
                )
                .await
                .unwrap();
            for (name, got) in [
                ("get_event_by_id", live),
                ("for_event_write", for_write),
                ("including_deleted", with_deleted),
                ("including_deleted_for_event_write", with_deleted_for_write),
                ("and_created_at", by_time),
            ] {
                assert_eq!(got.is_some(), found, "{name} in {scope:?}");
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_deleted_event_is_missing_in_another_channel_and_a_tombstone_in_its_own() {
    let fx = fixture().await;
    sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
        .bind(fx.community.as_uuid())
        .bind(fx.in_a.id.as_bytes().as_slice())
        .execute(&fx.pool)
        .await
        .unwrap();
    let id = fx.in_a.id.as_bytes();
    let own = Scope::Channel(fx.community, fx.a);
    let other = Scope::Channel(fx.community, fx.b);
    assert!(fx
        .db
        .get_event_by_id(own.clone(), id)
        .await
        .unwrap()
        .is_none());
    assert!(fx
        .db
        .get_event_by_id_including_deleted(own, id)
        .await
        .unwrap()
        .is_some());
    assert!(fx
        .db
        .get_event_by_id_including_deleted(other, id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_legacy_null_channel_row_is_a_home_row() {
    let fx = fixture().await;
    sqlx::query("UPDATE events SET channel_id = NULL WHERE community_id = $1 AND id = $2")
        .bind(fx.community.as_uuid())
        .bind(fx.home.id.as_bytes().as_slice())
        .execute(&fx.pool)
        .await
        .unwrap();
    let id = fx.home.id.as_bytes();
    assert!(fx
        .db
        .get_event_by_id(Scope::Home(fx.community), id)
        .await
        .unwrap()
        .is_some());
    assert!(fx
        .db
        .get_event_by_id(Scope::Channel(fx.community, fx.a), id)
        .await
        .unwrap()
        .is_none());
}

fn sorted(mut got: Vec<&str>) -> Vec<&str> {
    got.sort_unstable();
    got
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn batch_and_hydration_reads_drop_events_of_other_channels() {
    let fx = fixture().await;
    let events = [&fx.in_a, &fx.in_b, &fx.home];
    let ids: Vec<&[u8]> = events.iter().map(|e| e.id.as_bytes().as_slice()).collect();
    let hits: Vec<_> = events.iter().map(|e| key(e)).collect();
    for (scope, expected) in scopes(&fx) {
        let want: Vec<&str> = events
            .iter()
            .zip(expected)
            .filter(|(_, found)| *found)
            .map(|(event, _)| event.content.as_str())
            .collect();
        let mut want = want;
        want.sort_unstable();
        let batch = fx.db.get_events_by_ids(scope.clone(), &ids).await.unwrap();
        assert_eq!(
            sorted(contents(&batch)),
            want,
            "get_events_by_ids in {scope:?}"
        );
        let hydrated = fx
            .db
            .get_events_by_ids_at_routed(scope.clone(), "req_search_hydrate", &hits)
            .await
            .unwrap();
        assert_eq!(sorted(contents(&hydrated)), want, "hydration in {scope:?}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thread_metadata_by_event_is_missing_in_another_channel() {
    let fx = fixture().await;
    let id = fx.in_a.id.as_bytes();
    for (scope, expected) in scopes(&fx) {
        let found = fx
            .db
            .get_thread_metadata_by_event(scope.clone(), id)
            .await
            .unwrap();
        assert_eq!(found.is_some(), expected[0], "{scope:?}");
    }
}

/// A row of another channel is not decoded: one with an unreadable stored kind
/// cannot fail a read of a valid event, a batch, or a hydration in its sibling
/// channel, and a read that does name its channel still reports the error.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unreadable_row_in_another_channel_does_not_fail_a_scoped_read() {
    let fx = fixture().await;
    sqlx::query("UPDATE events SET kind = 70000 WHERE community_id = $1 AND id = $2")
        .bind(fx.community.as_uuid())
        .bind(fx.in_b.id.as_bytes().as_slice())
        .execute(&fx.pool)
        .await
        .unwrap();
    let ids: Vec<&[u8]> = [&fx.in_a, &fx.in_b, &fx.home]
        .iter()
        .map(|e| e.id.as_bytes().as_slice())
        .collect();
    let hits = [key(&fx.in_a), key(&fx.in_b), key(&fx.home)];
    let a_only = [
        Scope::Channel(fx.community, fx.a),
        Scope::Channels(fx.community, vec![fx.a]),
    ];
    for scope in a_only {
        let id_a = fx.in_a.id.as_bytes();
        let id_b = fx.in_b.id.as_bytes();
        assert!(fx
            .db
            .get_event_by_id(scope.clone(), id_a)
            .await
            .unwrap()
            .is_some());
        assert!(fx
            .db
            .get_event_by_id(scope.clone(), id_b)
            .await
            .unwrap()
            .is_none());
        assert!(fx
            .db
            .get_event_by_id_including_deleted(scope.clone(), id_b)
            .await
            .unwrap()
            .is_none());
        assert!(fx
            .db
            .get_event_by_id_and_created_at_for_event_write(
                scope.clone(),
                id_b,
                fx.in_b.created_at.as_secs() as i64,
            )
            .await
            .unwrap()
            .is_none());
        let batch = fx.db.get_events_by_ids(scope.clone(), &ids).await.unwrap();
        assert_eq!(contents(&batch), ["in-a"], "batch in {scope:?}");
        let hydrated = fx
            .db
            .get_events_by_ids_at_routed(scope.clone(), "req_search_hydrate", &hits)
            .await
            .unwrap();
        assert_eq!(contents(&hydrated), ["in-a"], "hydration in {scope:?}");
    }
    // Control: the row really is unreadable where it is read.
    let own = Scope::Channel(fx.community, fx.b);
    assert!(fx
        .db
        .get_event_by_id(own, fx.in_b.id.as_bytes())
        .await
        .is_err());
    assert!(fx
        .db
        .get_events_by_ids(Scope::Community(fx.community), &ids)
        .await
        .is_err());
}
