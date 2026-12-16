//! Shared fixtures for the user-deletion tests of push wake items in the
//! generic outbox. The stage tests live beside each stage's own fixture.

use std::collections::BTreeSet;
use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use crate::outbox::{self, NewOutboxItem};
use crate::push::{wake_dedup_key, wake_payload, WAKE_OUTBOX_KIND};
use crate::{CommunityId, Db, WriteScope};

/// A kind that carries the same payload as a wake but is not one, so a stage
/// that selects on the payload alone would delete it.
pub(super) const OTHER_KIND: &str = "push.wake.test";

pub(super) const WAKE: &str = WAKE_OUTBOX_KIND;

/// Queue one item of `kind` in `community`, through the batch enqueue the
/// wake writer will use. `author` is the lease owner, `event_id` the event.
pub(super) async fn seed(
    pool: &PgPool,
    community: Uuid,
    kind: &str,
    author: &[u8],
    event_id: &[u8],
) {
    let payload = wake_payload(
        author,
        "phone",
        1,
        author,
        event_id,
        "default",
        i64::MAX / 2,
    );
    let key = wake_dedup_key(author, event_id);
    let item = NewOutboxItem {
        channel_id: None,
        kind,
        dedup_key: Some(&key),
        payload: &payload,
        max_attempts: 8,
        run_after: Duration::ZERO,
        expires_after: None,
    };
    let db = Db::from_pool(pool.clone());
    let mut tx = db
        .begin_event_write_transaction(WriteScope::Community(CommunityId::from_uuid(community)))
        .await
        .unwrap();
    assert_eq!(
        outbox::enqueue_batch_in_transaction(&mut tx, &[item])
            .await
            .unwrap(),
        1
    );
    tx.commit().await.unwrap();
}

/// `(kind, author, event id)`, in hex, of every wake-shaped item of `community`.
pub(super) async fn remaining(
    pool: &PgPool,
    community: Uuid,
) -> BTreeSet<(String, String, String)> {
    sqlx::query_as::<_, (String, String, String)>(
        "SELECT kind, payload->>'author', payload->>'event_id' FROM outbox \
         WHERE community_id = $1 AND kind IN ($2, $3)",
    )
    .bind(community)
    .bind(WAKE)
    .bind(OTHER_KIND)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .collect()
}

/// The `(kind, author, event id)` tuple [`remaining`] reports.
pub(super) fn item(kind: &str, author: &[u8], event_id: &[u8]) -> (String, String, String) {
    (kind.to_owned(), hex::encode(author), hex::encode(event_id))
}
