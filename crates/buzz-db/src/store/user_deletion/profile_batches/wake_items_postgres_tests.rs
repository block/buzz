//! Profile cleanup and push wake items in the generic outbox: the items of the
//! profile events it erases go with them; items of surviving events, other
//! kinds and other communities stay.

use super::*;
use crate::store::user_deletion::wake_items_postgres_tests::{
    claim, item, release, remaining, seed, OTHER_KIND, WAKE,
};

async fn profile_id(f: &Fixture, community: Uuid, key: &Keys) -> Vec<u8> {
    sqlx::query_scalar("SELECT id FROM events WHERE community_id=$1 AND pubkey=$2 AND kind=0")
        .bind(community)
        .bind(key.public_key().to_bytes().as_slice())
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_cleanup_deletes_wake_items_of_erased_profile_events() {
    let f = Fixture::new().await;
    f.profiles().await;
    let erased = profile_id(&f, f.community, &f.human).await;
    let kept = profile_id(&f, f.community, &f.other).await;
    let recipient = f.other.public_key().to_bytes();
    seed(&f.pool, f.community, WAKE, &recipient, &erased).await;
    seed(&f.pool, f.community, WAKE, &recipient, &kept).await;
    seed(&f.pool, f.community, OTHER_KIND, &recipient, &erased).await;
    seed(&f.pool, f.elsewhere, WAKE, &recipient, &erased).await;

    let mut preview = Vec::new();
    f.store
        .run_profile_batches(&f.options(2), false, None, &mut preview)
        .await
        .unwrap();
    assert!(String::from_utf8(preview).unwrap().contains("\"outbox\""));
    assert_eq!(remaining(&f.pool, f.community).await.len(), 3);

    f.store
        .run_profile_batches(
            &f.options(2),
            true,
            Some(&f.relay.secret_key().to_secret_hex()),
            &mut Vec::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        remaining(&f.pool, f.community).await,
        [
            item(WAKE, &recipient, &kept),
            item(OTHER_KIND, &recipient, &erased)
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        remaining(&f.pool, f.elsewhere).await,
        [item(WAKE, &recipient, &erased)].into_iter().collect()
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn profile_cleanup_refuses_a_claimed_wake_item_and_keeps_the_profile() {
    let f = Fixture::new().await;
    f.profiles().await;
    let erased = profile_id(&f, f.community, &f.human).await;
    let recipient = f.other.public_key().to_bytes();
    seed(&f.pool, f.community, WAKE, &recipient, &erased).await;
    // A worker holds the item before the run plans it.
    claim(&f.pool, f.community, &erased).await;
    let secret = f.relay.secret_key().to_secret_hex();

    let mut preview = Vec::new();
    f.store
        .run_profile_batches(&f.options(2), false, None, &mut preview)
        .await
        .unwrap();
    assert!(
        String::from_utf8(preview).unwrap().contains("\"outbox\""),
        "a claimed item stays visible to planning"
    );

    let refused = f
        .store
        .run_profile_batches(&f.options(2), true, Some(&secret), &mut Vec::new())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("claimed"), "{refused}");
    assert_eq!(
        remaining(&f.pool, f.community).await,
        [item(WAKE, &recipient, &erased)].into_iter().collect(),
        "the claimed item stays"
    );
    assert_eq!(
        profile_id(&f, f.community, &f.human).await,
        erased,
        "the profile event stays"
    );

    release(&f.pool, f.community).await;
    f.store
        .run_profile_batches(&f.options(2), true, Some(&secret), &mut Vec::new())
        .await
        .unwrap();
    assert!(remaining(&f.pool, f.community).await.is_empty());
}
