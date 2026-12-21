//! Content cleanup and push wake items in the generic outbox: the items
//! addressed to the user (by the payload's author) and the items of the events
//! it erases (by the payload's event id) go with them; a claimed item blocks
//! the run; every other item stays.

use super::scrub_postgres_tests::{message, options, setup};
use super::*;
use crate::store::user_deletion::wake_items_postgres_tests::{
    item, remaining, seed, OTHER_KIND, WAKE,
};
use crate::user_deletion::ExecutionMode;
use crate::{Db, Scope};
use std::time::Duration;

fn outbox_items(output: &[u8]) -> usize {
    std::str::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|record| record["items"].as_array().cloned())
        .flatten()
        .filter(|item| item["table"] == "outbox")
        .count()
}

async fn run(db: &Db, options: &ContentBatchOptions, mode: ExecutionMode) -> Result<usize> {
    let mut output = Vec::new();
    db.user_deletion_store()
        .run_message_batches(options, mode, None, &mut output)
        .await?;
    Ok(outbox_items(&output))
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn content_cleanup_deletes_wake_items_for_the_user_and_their_events() {
    let (db, c, ch, alice, bob) = setup().await;
    let pool = db.pool();
    let (mine, theirs) = (
        message(&db, c, ch, &alice, "mine", None).await,
        message(&db, c, ch, &bob, "theirs", None).await,
    );
    let (a, b) = (alice.public_key().to_bytes(), bob.public_key().to_bytes());
    let elsewhere = db
        .ensure_configured_community(
            Scope::Fleet,
            &format!("wake-elsewhere-{}.example", Uuid::new_v4()),
        )
        .await
        .unwrap()
        .id;
    sqlx::query("INSERT INTO push_leases (community_id,author,installation_id,source_event_id,source_created_at,generation,active,expires_at) VALUES ($1,$2,'phone',decode(repeat('00',32),'hex'),0,1,false,0)")
        .bind(c.as_uuid()).bind(a.as_slice()).execute(pool).await.unwrap();
    // To alice for bob's event, and to bob for alice's event: both go.
    seed(pool, *c.as_uuid(), WAKE, &a, theirs.id.as_bytes()).await;
    seed(pool, *c.as_uuid(), WAKE, &b, mine.id.as_bytes()).await;
    // To bob for his own event; a payload-alike of another kind; the same
    // wake to alice in another community: all stay.
    seed(pool, *c.as_uuid(), WAKE, &b, theirs.id.as_bytes()).await;
    seed(pool, *c.as_uuid(), OTHER_KIND, &a, mine.id.as_bytes()).await;
    seed(pool, *elsewhere.as_uuid(), WAKE, &a, mine.id.as_bytes()).await;
    let before = remaining(pool, *c.as_uuid()).await;
    assert_eq!(before.len(), 4);
    let options = options(c, &alice);

    assert_eq!(
        run(&db, &options, ExecutionMode::ReadOnly).await.unwrap(),
        2
    );
    assert_eq!(
        remaining(pool, *c.as_uuid()).await,
        before,
        "a preview deletes nothing"
    );

    // A claimed item is in flight: the run refuses and deletes nothing.
    let claim = db
        .outbox_store()
        .claim_due(&Scope::Home(c), &[WAKE], 10, Duration::from_secs(300))
        .await
        .unwrap();
    assert_eq!(claim.items.len(), 3);
    let refused = run(&db, &options, ExecutionMode::Delete).await.unwrap_err();
    assert!(refused.to_string().contains("active-work"), "{refused}");
    assert_eq!(remaining(pool, *c.as_uuid()).await, before);
    for claimed in &claim.items {
        let release = crate::outbox::Finish::Release {
            after: Duration::ZERO,
        };
        db.outbox_store().finish(claimed, release).await.unwrap();
    }

    assert_eq!(run(&db, &options, ExecutionMode::Delete).await.unwrap(), 2);
    assert_eq!(
        remaining(pool, *c.as_uuid()).await,
        [
            item(WAKE, &b, theirs.id.as_bytes()),
            item(OTHER_KIND, &a, mine.id.as_bytes())
        ]
        .into_iter()
        .collect()
    );
    assert_eq!(
        remaining(pool, *elsewhere.as_uuid()).await,
        [item(WAKE, &a, mine.id.as_bytes())].into_iter().collect()
    );
    assert_eq!(run(&db, &options, ExecutionMode::Delete).await.unwrap(), 0);
}
