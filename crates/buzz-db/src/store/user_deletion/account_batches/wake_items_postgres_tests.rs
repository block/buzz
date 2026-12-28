//! Account cleanup and push wake items in the generic outbox: the items of the
//! user's personal-state events go with those events; items of other events,
//! other kinds and other communities stay.

use super::*;
use crate::store::user_deletion::wake_items_postgres_tests::{
    claim, item, release, remaining, seed, OTHER_KIND, WAKE,
};

async fn event(f: &Fixture, community: Uuid, id: &[u8], kind: i32) {
    sqlx::query("INSERT INTO events(community_id,id,pubkey,kind,created_at,content,tags,sig) VALUES($1,$2,decode($3,'hex'),$4,now(),'setting','[]',decode(repeat('00',64),'hex'))")
        .bind(community).bind(id).bind(TARGET).bind(kind)
        .execute(&f.pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_cleanup_deletes_wake_items_of_personal_event_copies() {
    let f = Fixture::new().await;
    let (community, other) = (f.options.community, f.other);
    let (personal, message) = ([0x51_u8; 32], [0x52_u8; 32]);
    let recipient = [0x61_u8; 32];
    for c in [community, other] {
        event(&f, c, &personal, 10002).await;
    }
    event(&f, community, &message, 9).await;
    seed(&f.pool, community, WAKE, &recipient, &personal).await;
    seed(&f.pool, community, WAKE, &recipient, &message).await;
    seed(&f.pool, community, OTHER_KIND, &recipient, &personal).await;
    seed(&f.pool, other, WAKE, &recipient, &personal).await;

    let mut preview = Vec::new();
    f.run(ExecutionMode::ReadOnly, &mut preview).await.unwrap();
    let proposed = records(&preview)
        .into_iter()
        .filter(|r| r["record"] == "proposed_batch" && r["table"] == "outbox")
        .map(|r| r["keys"].as_array().unwrap().len())
        .sum::<usize>();
    assert_eq!(proposed, 1);
    assert_eq!(remaining(&f.pool, community).await.len(), 3);

    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    assert_eq!(
        remaining(&f.pool, community).await,
        [
            item(WAKE, &recipient, &message),
            item(OTHER_KIND, &recipient, &personal)
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        remaining(&f.pool, other).await,
        [item(WAKE, &recipient, &personal)].into_iter().collect()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_cleanup_refuses_a_claimed_wake_item_and_keeps_its_event() {
    let f = Fixture::new().await;
    let community = f.options.community;
    let personal = [0x53_u8; 32];
    let recipient = [0x62_u8; 32];
    event(&f, community, &personal, 10002).await;
    seed(&f.pool, community, WAKE, &recipient, &personal).await;
    // A worker of another user holds the item before the run plans it.
    claim(&f.pool, community, &personal).await;

    let mut preview = Vec::new();
    f.run(ExecutionMode::ReadOnly, &mut preview).await.unwrap();
    let planned = records(&preview)
        .into_iter()
        .filter(|r| r["record"] == "proposed_batch" && r["table"] == "outbox")
        .count();
    assert_eq!(planned, 1, "a claimed item stays visible to planning");

    let refused = f
        .run(ExecutionMode::Delete, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("claimed"), "{refused}");
    assert_eq!(
        remaining(&f.pool, community).await,
        [item(WAKE, &recipient, &personal)].into_iter().collect(),
        "the claimed item stays"
    );
    let events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE community_id=$1 AND id=$2")
            .bind(community)
            .bind(personal.as_slice())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(events, 1, "its event stays too");

    release(&f.pool, community).await;
    f.run(ExecutionMode::Delete, &mut Vec::new()).await.unwrap();
    assert!(remaining(&f.pool, community).await.is_empty());
}
