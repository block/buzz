//! Account cleanup and push wake items in the generic outbox: the items of the
//! user's personal-state events go with those events; items of other events,
//! other kinds and other communities stay.

use super::*;
use crate::store::user_deletion::wake_items_postgres_tests::{
    item, remaining, seed, OTHER_KIND, WAKE,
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
