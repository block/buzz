//! Event-reminder delivery: the due queue, and the claim and release of a
//! due reminder.
//!
//! A reminder is a `kind:30300` event with a `not_before` tag. Every write of
//! one queues a [`REMINDER_DUE_KIND`] item in the generic outbox
//! ([`crate::outbox`]), in the transaction that stores the event, due at
//! `not_before` ([`enqueue_due_in_transaction`]). A worker on the item's shard
//! reads the item, resolves it to the event with [`Db::pending_reminder`], and
//! publishes the reminder once it wins [`claim_due_reminder_with_stamp`]. The
//! worker is the only path that publishes.
//!
//! The queue holds one item per event version and is never edited. A version
//! that was replaced, deleted or purged no longer resolves, so the worker
//! finishes its item without publishing. No removal path needs to know about
//! the queue.
//!
//! [`query_due_reminders`] finds the pending reminders stored before relays
//! queued items. For each, [`Db::enqueue_pending_reminder`] queues the item the
//! worker then delivers, under the same dedup key, so a reminder that already
//! has an item gets no second one. The scan publishes nothing and claims
//! nothing: a crash in it only means the next pass queues again. It stays
//! until every relay writes items and the pending reminders without one are
//! backfilled.
//!
//! # The delivery claim
//!
//! `events.delivered_at` records who may publish a reminder. The worker
//! claims the row with a token derived from its item ([`claim_token`], a
//! negative number), publishes, then confirms, replacing the token with the
//! delivery time in Unix seconds. A failed publish releases the token.
//!
//! A claim carries no clock, so none ages out. An attempt of the item that
//! finds its own token on the row is the retry of an interrupted attempt
//! (a crash, a dropped future, a confirm that failed), and publishes again:
//! delivery is at least once, and clients drop a repeat by event id. Any other
//! non-null value is a delivery that is finished or held by another relay, and
//! the worker leaves it alone. Relays that predate this scheme stamp with a
//! random number and read any non-null value as delivered, so the claim
//! excludes them as it does the worker.

use std::time::Duration;

use buzz_core::kind::KIND_EVENT_REMINDER;
use buzz_core::CommunityId;
use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::error::Result;
use crate::outbox::{self, NewOutboxItem};
use crate::{CommunityTx, Db, Scope};

/// The outbox kind of a reminder's due item.
pub const REMINDER_DUE_KIND: &str = "reminder.due";

/// Claims the worker may spend on one reminder: no cap, in effect. An item
/// that ran out of attempts is failed by the next claim without its handler
/// running, which would leave a claim token on the row that nothing releases.
/// Retries stay spaced by the worker's capped backoff.
pub const REMINDER_MAX_ATTEMPTS: i32 = i32::MAX;

/// The `delivered_at` token of the claim item `item_id` takes on a reminder:
/// minus the low 63 bits of the id, never zero. Every attempt of one item
/// derives the same token, and no two items share one in practice.
pub fn claim_token(item_id: Uuid) -> i64 {
    let bits = (item_id.as_u128() & u128::from(i64::MAX as u64)) as i64;
    -bits.max(1)
}

/// A reminder event with its community's host, ready to publish.
#[derive(Debug)]
pub struct DueReminder {
    /// Server-resolved community this reminder row belongs to.
    pub community_id: CommunityId,
    /// Normalized host mapped to that community.
    pub host: String,
    /// The event's raw ID bytes.
    pub id: Vec<u8>,
    /// The event's pubkey bytes.
    pub pubkey: Vec<u8>,
    /// The event's `created_at` timestamp.
    pub created_at: DateTime<Utc>,
    /// The event's kind (always 30300).
    pub kind: i32,
    /// The event's JSONB tags.
    pub tags: serde_json::Value,
    /// The event's encrypted content.
    pub content: String,
    /// The event's signature bytes.
    pub sig: Vec<u8>,
    /// The channel ID (always None for reminders — global events).
    pub channel_id: Option<Uuid>,
    /// The event's `d` tag, which names the reminder among its author's.
    pub d_tag: String,
}

/// What the scan reads of a due reminder: the key of its item and its place in
/// the scan, not its body. The worker reads the event when the item runs.
#[derive(Debug)]
pub struct DueReminderKey {
    /// The community the reminder belongs to.
    pub community_id: CommunityId,
    /// The event's raw ID bytes.
    pub id: Vec<u8>,
    /// The event's `created_at` timestamp.
    pub created_at: DateTime<Utc>,
    /// The channel ID (always None for reminders, which are global events).
    pub channel_id: Option<Uuid>,
    /// The event's pubkey bytes.
    pub pubkey: Vec<u8>,
    /// The event's `d` tag, which names the reminder among its author's.
    pub d_tag: String,
}

impl DueReminderKey {
    /// Where a scan that ended on this row resumes.
    pub fn scan_cursor(&self) -> ReminderScanCursor {
        ReminderScanCursor {
            community_id: self.community_id,
            pubkey: self.pubkey.clone(),
            d_tag: self.d_tag.clone(),
        }
    }
}

/// The key a scan of [`query_due_reminders`] ended on: its rows come in the order
/// of `(community_id, pubkey, d_tag)`, and the next pass reads the rows after
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderScanCursor {
    community_id: CommunityId,
    pubkey: Vec<u8>,
    d_tag: String,
}

/// A reminder event a due item names, as [`Db::pending_reminder`] reads it.
#[derive(Debug)]
pub struct PendingReminder {
    /// The event, with the community's host.
    pub reminder: DueReminder,
    /// When the reminder is due, Unix seconds.
    pub not_before: i64,
    /// The community is archived: nothing is delivered for it.
    pub community_archived: bool,
    /// The row's `delivered_at`: `None` while undelivered, a claim token
    /// while a delivery holds it, the delivery time once it is confirmed.
    pub delivered_at: Option<i64>,
}

/// Query the keys of due reminders: latest-per-address `kind:30300` rows where
/// `not_before <= now`, `deleted_at IS NULL`, `delivered_at IS NULL`.
///
/// Returns the latest head per `(pubkey, d_tag)` using canonical NIP-16
/// ordering (`created_at DESC, id ASC`), in the order of
/// `(community_id, pubkey, d_tag)`. With `after`, only the rows whose key is
/// past the cursor, so a scan can walk past rows that stay due and keep none
/// of its batches. Every reminder has a `d` tag.
pub async fn query_due_reminders(
    pool: &PgPool,
    now_secs: i64,
    batch_limit: i64,
    after: Option<&ReminderScanCursor>,
) -> Result<Vec<DueReminderKey>> {
    let kind_i32 = KIND_EVENT_REMINDER as i32;
    let (after_community, after_pubkey, after_d_tag) = match after {
        Some(cursor) => (
            Some(cursor.community_id.as_uuid()),
            Some(cursor.pubkey.as_slice()),
            Some(cursor.d_tag.as_str()),
        ),
        None => (None, None, None),
    };
    // scope-lint: fleet: the reminder loop reads due reminders in every community
    let rows = sqlx::query(
        r#"
        SELECT DISTINCT ON (e.community_id, e.pubkey, e.d_tag)
            e.community_id, e.id, e.pubkey, e.created_at, e.channel_id, e.d_tag
        FROM events AS e
        JOIN communities AS c ON c.id = e.community_id
        WHERE e.kind = $1
          AND e.not_before IS NOT NULL
          AND e.not_before <= $2
          AND e.deleted_at IS NULL
          AND e.delivered_at IS NULL
          AND e.d_tag IS NOT NULL
          AND c.archived_at IS NULL
          AND ($4::uuid IS NULL OR (e.community_id, e.pubkey, e.d_tag) > ($4, $5, $6))
        ORDER BY e.community_id, e.pubkey, e.d_tag, e.created_at DESC, e.id ASC
        LIMIT $3
        "#,
    )
    .bind(kind_i32)
    .bind(now_secs)
    .bind(batch_limit)
    .bind(after_community)
    .bind(after_pubkey)
    .bind(after_d_tag)
    .fetch_all(pool)
    .await?;

    let results = rows
        .into_iter()
        .map(|row| DueReminderKey {
            community_id: CommunityId::from_uuid(row.get("community_id")),
            id: row.get("id"),
            pubkey: row.get("pubkey"),
            created_at: row.get("created_at"),
            channel_id: crate::channel_from_db(row.get("channel_id")),
            d_tag: row.get("d_tag"),
        })
        .collect();

    Ok(results)
}

/// Queue the due item of the reminder event `event_id`, which the caller has
/// just stored in `tx`, when the event has a `not_before`. A bookmark or a
/// terminal state (done, cancelled) has none and queues nothing.
///
/// The item is in the event's channel, or the home when it has none, with the
/// event id as its dedup key, so storing the same event twice queues one item.
/// It is due at `not_before`, at once when that is past.
pub(crate) async fn enqueue_due_in_transaction(
    tx: &mut CommunityTx,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
) -> Result<()> {
    let community = tx.community();
    let not_before = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT not_before FROM events WHERE community_id = $1 AND created_at = $2 AND id = $3",
    )
    .bind(community.as_uuid())
    .bind(created_at)
    .bind(event_id)
    .fetch_optional(tx.conn())
    .await?
    .flatten();
    let Some(not_before) = not_before else {
        return Ok(());
    };
    let run_after = u64::try_from(not_before.saturating_sub(Utc::now().timestamp())).unwrap_or(0);
    queue_due_item(tx, event_id, created_at, channel_id, run_after).await?;
    Ok(())
}

/// Queue the due item of a reminder, `run_after_secs` from now, under the event
/// id as its dedup key. Returns `false` when an item already holds the key.
async fn queue_due_item(
    tx: &mut CommunityTx,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
    run_after_secs: u64,
) -> Result<bool> {
    let dedup_key = hex::encode(event_id);
    let payload = serde_json::json!({
        "id": dedup_key,
        "created_at": created_at.timestamp(),
    });
    outbox::enqueue_in_transaction(
        tx,
        &NewOutboxItem {
            channel_id,
            kind: REMINDER_DUE_KIND,
            dedup_key: Some(&dedup_key),
            payload: &payload,
            max_attempts: REMINDER_MAX_ATTEMPTS,
            run_after: Duration::from_secs(run_after_secs),
            expires_after: None,
        },
    )
    .await
}

/// Queue the due item of a reminder the scan found, due at once. Returns
/// `false` when the reminder already has an item.
pub async fn enqueue_pending_reminder(pool: &PgPool, reminder: &DueReminderKey) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::Community(reminder.community_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let queued = queue_due_item(
        &mut tx,
        &reminder.id,
        reminder.created_at,
        reminder.channel_id,
        0,
    )
    .await?;
    tx.commit().await?;
    Ok(queued)
}

/// The reminder event `event_id` stored at `created_at`, when it is live (not
/// deleted) and has a `not_before`, with its `delivered_at`. `None`
/// when the event was replaced, deleted or purged, or never existed.
pub async fn pending_reminder(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    event_id: &[u8],
    created_at: DateTime<Utc>,
) -> Result<Option<PendingReminder>> {
    let rows = sqlx::query(
        r#"
        SELECT e.community_id, c.host, e.id, e.pubkey, e.created_at, e.kind, e.tags, e.content,
               e.sig, e.channel_id, e.d_tag, e.not_before, e.delivered_at,
               c.archived_at IS NOT NULL AS archived
        FROM events AS e
        JOIN communities AS c ON c.id = e.community_id
        WHERE e.community_id = $1
          AND e.created_at = $2
          AND e.id = $3
          AND e.kind = $4
          AND COALESCE(e.channel_id, '00000000-0000-0000-0000-000000000000'::uuid) = $5
          AND e.not_before IS NOT NULL
          AND e.deleted_at IS NULL
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(created_at)
    .bind(event_id)
    .bind(KIND_EVENT_REMINDER as i32)
    .bind(crate::channel_to_db(channel_id))
    .fetch_optional(pool)
    .await?;

    Ok(rows.map(|row| PendingReminder {
        reminder: DueReminder {
            community_id: CommunityId::from_uuid(row.get("community_id")),
            host: row.get("host"),
            id: row.get("id"),
            pubkey: row.get("pubkey"),
            created_at: row.get("created_at"),
            kind: row.get("kind"),
            tags: row.get("tags"),
            content: row.get("content"),
            sig: row.get("sig"),
            channel_id: crate::channel_from_db(row.get("channel_id")),
            d_tag: row.get::<Option<String>, _>("d_tag").unwrap_or_default(),
        },
        not_before: row.get("not_before"),
        community_archived: row.get("archived"),
        delivered_at: row.get("delivered_at"),
    }))
}

/// Atomically claim a due reminder with a caller-supplied delivery stamp.
///
/// The claim wins only while the row is live and its community is not
/// archived, checked in the same statement that sets the stamp: a reminder
/// replaced, completed or deleted after the caller read it is not claimed. It
/// wins over an unclaimed row, and over a row already stamped with the same
/// negative value (an item's token), which is the retry of an interrupted
/// claim. A positive stamp is a delivery time and is never claimed again. See [`claim_token`].
///
/// The same stamp should be passed to [`confirm_due_reminder`] once the publish
/// succeeds, or to [`release_due_reminder`] if it fails, so each can
/// compare-and-set only this claim.
///
/// Scoped by `community_id` and `channel_id` (`None` for a channel-less
/// reminder): the reminder is found only in its own channel. `events` is keyed `(community_id, created_at, id)`,
/// and the same Nostr event id (hence the same `id`/`created_at` pair) is
/// allowed across communities. Without the community predicate a claim for
/// `A/X` would also mark `B/X` delivered. The caller already holds the owning
/// community on the row it read.
pub async fn claim_due_reminder_with_stamp(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    delivery_stamp: i64,
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE events
        SET delivered_at = $1
        WHERE community_id = $2 AND created_at = $3 AND id = $4
          AND COALESCE(channel_id, '00000000-0000-0000-0000-000000000000'::uuid) = $5
          AND deleted_at IS NULL
          AND (delivered_at IS NULL OR (delivered_at = $1 AND $1 < 0))
          AND NOT EXISTS (
              SELECT 1 FROM communities
              WHERE communities.id = events.community_id AND communities.archived_at IS NOT NULL
          )
        "#,
    )
    .bind(delivery_stamp)
    .bind(community_id.as_uuid())
    .bind(event_created_at)
    .bind(event_id)
    .bind(crate::channel_to_db(channel_id))
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() > 0)
}

/// Confirm a claimed reminder after its publish succeeded, replacing the
/// claim's stamp with the delivery time. Returns `false` when the stamp is no
/// longer the row's.
///
/// Scoped by `community_id` like the claim.
pub async fn confirm_due_reminder(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    delivery_stamp: i64,
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE events
        SET delivered_at = $5
        WHERE community_id = $1
          AND created_at = $2
          AND id = $3
          AND COALESCE(channel_id, '00000000-0000-0000-0000-000000000000'::uuid) = $6
          AND delivered_at = $4
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(event_created_at)
    .bind(event_id)
    .bind(delivery_stamp)
    .bind(Utc::now().timestamp())
    .bind(crate::channel_to_db(channel_id))
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() == 1)
}

/// Release a previously claimed reminder when publish fails.
///
/// The `delivery_stamp` must be the exact value written by the claiming pod;
/// that compare-and-clear prevents one pod from rolling back another pod's
/// later claim after a retry/race.
///
/// Scoped by `community_id` for the same reason as the claim: a release for
/// `A/X` must not clear `B/X` even when their `id`/`created_at`/stamp coincide.
pub async fn release_due_reminder(
    pool: &PgPool,
    community_id: CommunityId,
    channel_id: Option<Uuid>,
    event_id: &[u8],
    event_created_at: DateTime<Utc>,
    delivery_stamp: i64,
) -> Result<bool> {
    let mut tx = crate::begin_community_event_write_transaction(
        pool,
        crate::WriteScope::channel_or_home(community_id, channel_id),
        crate::observability::WriterOperation::EventWrite,
    )
    .await?;
    let result = sqlx::query(
        r#"
        UPDATE events
        SET delivered_at = NULL
        WHERE community_id = $1
          AND created_at = $2
          AND id = $3
          AND COALESCE(channel_id, '00000000-0000-0000-0000-000000000000'::uuid) = $5
          AND delivered_at = $4
        "#,
    )
    .bind(community_id.as_uuid())
    .bind(event_created_at)
    .bind(event_id)
    .bind(delivery_stamp)
    .bind(crate::channel_to_db(channel_id))
    .execute(tx.conn())
    .await?;

    tx.commit().await?;

    Ok(result.rows_affected() == 1)
}

impl Db {
    /// Query due reminders ready for delivery, past `after` when given.
    ///
    /// Scope: [`Scope::Fleet`]. The scan reads every community until
    /// per-shard due queues exist.
    #[datastore_span(name = "query_due_reminders", system = "postgresql")]
    pub async fn query_due_reminders(
        &self,
        scope: Scope,
        now_secs: i64,
        batch_limit: i64,
        after: Option<&ReminderScanCursor>,
    ) -> Result<Vec<DueReminderKey>> {
        scope.fleet_key()?;
        crate::reminder::query_due_reminders(&self.pool, now_secs, batch_limit, after).await
    }

    /// Queue the due item of a reminder the scan found. See
    /// [`enqueue_pending_reminder`].
    ///
    /// Scope: [`Scope::Fleet`], like the scan whose rows it queues.
    #[datastore_span(name = "enqueue_pending_reminder", system = "postgresql")]
    pub async fn enqueue_pending_reminder(
        &self,
        scope: Scope,
        reminder: &DueReminderKey,
    ) -> Result<bool> {
        scope.fleet_key()?;
        crate::reminder::enqueue_pending_reminder(&self.pool, reminder).await
    }

    /// The reminder event a due item names, if it can still be delivered. See
    /// [`pending_reminder`].
    ///
    /// Scope: the item's scope, [`Scope::Channel`] or [`Scope::Home`]. A
    /// reminder in another channel is not found.
    #[datastore_span(name = "pending_reminder", system = "postgresql")]
    pub async fn pending_reminder(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<PendingReminder>> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        crate::reminder::pending_reminder(
            &self.pool,
            community_id,
            channel_id,
            event_id,
            event_created_at,
        )
        .await
    }

    /// Atomically claim a due reminder using a caller-supplied delivery stamp.
    ///
    /// Scope: [`Scope::Channel`] when the reminder has a channel, else
    /// [`Scope::Home`]. A reminder in another channel is not found.
    #[datastore_span(name = "claim_due_reminder_with_stamp", system = "postgresql")]
    pub async fn claim_due_reminder_with_stamp(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: chrono::DateTime<chrono::Utc>,
        delivery_stamp: i64,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        crate::reminder::claim_due_reminder_with_stamp(
            &self.pool,
            community_id,
            channel_id,
            event_id,
            event_created_at,
            delivery_stamp,
        )
        .await
    }

    /// Confirm a claimed due reminder after its publish succeeded. See
    /// [`confirm_due_reminder`].
    ///
    /// Scope: [`Scope::Channel`] when the reminder has a channel, else
    /// [`Scope::Home`]. A reminder in another channel is not found.
    #[datastore_span(name = "confirm_due_reminder", system = "postgresql")]
    pub async fn confirm_due_reminder(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: chrono::DateTime<chrono::Utc>,
        delivery_stamp: i64,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        crate::reminder::confirm_due_reminder(
            &self.pool,
            community_id,
            channel_id,
            event_id,
            event_created_at,
            delivery_stamp,
        )
        .await
    }

    /// Release a claimed due reminder after a publish failure.
    ///
    /// Scope: [`Scope::Channel`] when the reminder has a channel, else
    /// [`Scope::Home`]. A reminder in another channel is not found.
    #[datastore_span(name = "release_due_reminder", system = "postgresql")]
    pub async fn release_due_reminder(
        &self,
        scope: Scope,
        event_id: &[u8],
        event_created_at: chrono::DateTime<chrono::Utc>,
        delivery_stamp: i64,
    ) -> Result<bool> {
        let (community_id, channel_id) = scope.channel_or_home_key()?;
        crate::reminder::release_due_reminder(
            &self.pool,
            community_id,
            channel_id,
            event_id,
            event_created_at,
            delivery_stamp,
        )
        .await
    }
}

#[cfg(test)]
mod claim_token_tests {
    use super::*;

    #[test]
    fn a_claim_token_is_negative_and_one_per_item() {
        let id = Uuid::now_v7();
        assert_eq!(claim_token(id), claim_token(id));
        assert_ne!(claim_token(id), claim_token(Uuid::now_v7()));
        for id in [Uuid::nil(), Uuid::max(), Uuid::from_u128(1 << 63)] {
            assert!(claim_token(id) < 0, "{id}");
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::event::insert_event;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const TEST_DB_URL: &str = "postgres://buzz:buzz_dev@localhost:5432/buzz"; // sadscan:disable np.postgres.1 -- local test-only credentials

    async fn setup_pool() -> PgPool {
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());

        PgPool::connect(&database_url)
            .await
            .expect("connect to test DB")
    }

    async fn make_test_community(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        let host = format!("event-test-{}.example", id.simple());
        sqlx::query("INSERT INTO communities (id, host) VALUES ($1, $2)")
            .bind(id)
            .bind(host)
            .execute(pool)
            .await
            .expect("insert test community");
        id
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn query_due_reminders_returns_row_and_community_per_tenant() {
        let pool = setup_pool().await;
        let community_a_uuid = make_test_community(&pool).await;
        let community_b_uuid = make_test_community(&pool).await;
        let community_a = CommunityId::from_uuid(community_a_uuid);
        let community_b = CommunityId::from_uuid(community_b_uuid);

        let not_before = Utc::now().timestamp() - 1;
        let keys_a = Keys::generate();
        let keys_b = Keys::generate();
        let event_a = EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "a")
            .tags([
                Tag::parse(["d", "due-reminder-scope-a"]).unwrap(),
                Tag::parse(["not_before", &not_before.to_string()]).unwrap(),
            ])
            .sign_with_keys(&keys_a)
            .expect("sign A");
        let event_b = EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "b")
            .tags([
                Tag::parse(["d", "due-reminder-scope-b"]).unwrap(),
                Tag::parse(["not_before", &not_before.to_string()]).unwrap(),
            ])
            .sign_with_keys(&keys_b)
            .expect("sign B");

        insert_event(&pool, community_a, &event_a, None)
            .await
            .expect("insert A");
        insert_event(&pool, community_b, &event_b, None)
            .await
            .expect("insert B");

        let due = query_due_reminders(&pool, Utc::now().timestamp(), 100, None)
            .await
            .expect("query due reminders");

        assert!(due
            .iter()
            .any(|row| { row.id == event_a.id.as_bytes() && row.community_id == community_a }));
        assert!(due
            .iter()
            .any(|row| { row.id == event_b.id.as_bytes() && row.community_id == community_b }));
    }

    /// Two pods race to claim the same due reminder: exactly one wins. The
    /// scheduler publishes only on a winning claim (`Ok(true)`) and `continue`s
    /// on the loser (`Ok(false)`), so a single winning claim *is* the proof of
    /// exactly one publish side effect across N pods.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn claim_due_reminder_is_won_by_exactly_one_of_two_racing_pods() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let not_before = Utc::now().timestamp() - 1;
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "due")
            .tags([
                Tag::parse(["d", "due-reminder-claim-race"]).unwrap(),
                Tag::parse(["not_before", &not_before.to_string()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign reminder");
        insert_event(&pool, community, &event, None)
            .await
            .expect("insert reminder");

        let id = event.id.as_bytes().to_vec();
        let created_at = event.created_at.as_secs() as i64;
        let created_at = chrono::DateTime::from_timestamp(created_at, 0).expect("created_at");

        // Two pods, two distinct per-attempt stamps, same reminder.
        let stamp_p1: i64 = 0x1111_1111_1111_1111;
        let stamp_p2: i64 = 0x2222_2222_2222_2222;
        let won_p1 =
            claim_due_reminder_with_stamp(&pool, community, None, &id, created_at, stamp_p1)
                .await
                .expect("p1 claim");
        let won_p2 =
            claim_due_reminder_with_stamp(&pool, community, None, &id, created_at, stamp_p2)
                .await
                .expect("p2 claim");

        assert!(
            won_p1 ^ won_p2,
            "exactly one pod must win the claim (p1={won_p1}, p2={won_p2}) — \
         the loser never reaches the publish side effect"
        );
    }

    /// A failed publish releases the claim so the reminder is redeliverable,
    /// and the compare-and-clear stamp guard prevents one pod from rolling back
    /// another pod's claim.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn release_due_reminder_rolls_back_only_the_matching_stamp() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let not_before = Utc::now().timestamp() - 1;
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "due")
            .tags([
                Tag::parse(["d", "due-reminder-release"]).unwrap(),
                Tag::parse(["not_before", &not_before.to_string()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign reminder");
        insert_event(&pool, community, &event, None)
            .await
            .expect("insert reminder");

        let id = event.id.as_bytes().to_vec();
        let created_at = event.created_at.as_secs() as i64;
        let created_at = chrono::DateTime::from_timestamp(created_at, 0).expect("created_at");
        let stamp: i64 = 0x3333_3333_3333_3333;

        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created_at, stamp)
                .await
                .expect("claim"),
            "first claim wins"
        );

        // A release with the *wrong* stamp must be a no-op (does not clear
        // another pod's claim).
        assert!(
            !release_due_reminder(&pool, community, None, &id, created_at, stamp ^ 0xFFFF)
                .await
                .expect("wrong-stamp release"),
            "release with a non-matching stamp must not clear the claim"
        );
        assert!(
            !claim_due_reminder_with_stamp(&pool, community, None, &id, created_at, stamp ^ 0xF0F0)
                .await
                .expect("re-claim after no-op release"),
            "reminder must still be claimed after a no-op release"
        );

        // The matching-stamp release rolls the claim back; the reminder is
        // redeliverable and a subsequent claim wins again.
        assert!(
            release_due_reminder(&pool, community, None, &id, created_at, stamp)
                .await
                .expect("matching-stamp release"),
            "release with the claiming stamp must clear the claim"
        );
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created_at, stamp)
                .await
                .expect("re-claim after release"),
            "released reminder must be reclaimable for retry"
        );
    }

    /// Cross-community confinement: the same Nostr reminder event (identical
    /// `id` and `created_at`) inserted into communities A and B must claim and
    /// release independently. A claim/release for `A/X` must never touch `B/X`.
    ///
    /// This is the primitive the scheduler's exactly-once-publish proof rests
    /// on: `events` is keyed `(community_id, created_at, id)`, so without the
    /// community predicate a claim for A would mark B delivered (suppressing
    /// B's reminder) and a matching-stamp release for A would clear B.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reminder_claim_and_release_are_confined_to_their_community() {
        let pool = setup_pool().await;
        let community_a = CommunityId::from_uuid(make_test_community(&pool).await);
        let community_b = CommunityId::from_uuid(make_test_community(&pool).await);

        // One signed event, inserted into both communities — same id/created_at.
        let not_before = Utc::now().timestamp() - 1;
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "due")
            .tags([
                Tag::parse(["d", "due-reminder-cross-community"]).unwrap(),
                Tag::parse(["not_before", &not_before.to_string()]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .expect("sign reminder");
        insert_event(&pool, community_a, &event, None)
            .await
            .expect("insert A/X");
        insert_event(&pool, community_b, &event, None)
            .await
            .expect("insert B/X");

        let id = event.id.as_bytes().to_vec();
        let created_at = event.created_at.as_secs() as i64;
        let created_at = chrono::DateTime::from_timestamp(created_at, 0).expect("created_at");
        let stamp: i64 = 0x4444_4444_4444_4444;

        // Claim A/X. B/X must remain claimable — A's claim did not mark B.
        assert!(
            claim_due_reminder_with_stamp(&pool, community_a, None, &id, created_at, stamp)
                .await
                .expect("claim A"),
            "A/X claim wins"
        );
        assert!(
            claim_due_reminder_with_stamp(&pool, community_b, None, &id, created_at, stamp)
                .await
                .expect("claim B"),
            "B/X must still be claimable after A/X is claimed — \
         a claim for A must not mark B delivered"
        );

        // Both are now claimed under the same stamp. A matching-stamp release
        // for A/X must clear only A/X; B/X must stay claimed.
        assert!(
            release_due_reminder(&pool, community_a, None, &id, created_at, stamp)
                .await
                .expect("release A"),
            "A/X release with the claiming stamp clears A/X"
        );
        assert!(
            !claim_due_reminder_with_stamp(
                &pool,
                community_b,
                None,
                &id,
                created_at,
                stamp ^ 0xF0F0
            )
            .await
            .expect("re-claim B after A release"),
            "B/X must remain claimed after A/X is released — \
         a release for A must not clear B"
        );
        // And A/X is genuinely redeliverable (the release was real, not a no-op).
        assert!(
            claim_due_reminder_with_stamp(&pool, community_a, None, &id, created_at, stamp)
                .await
                .expect("re-claim A after release"),
            "A/X must be reclaimable after its own release"
        );
    }

    // ── Due queue ────────────────────────────────────────────────────────

    fn reminder_event(
        keys: &Keys,
        d: &str,
        not_before: Option<i64>,
        created_at: i64,
    ) -> nostr::Event {
        let mut tags = vec![Tag::parse(["d", d]).unwrap()];
        if let Some(not_before) = not_before {
            tags.push(Tag::parse(["not_before", &not_before.to_string()]).unwrap());
        }
        EventBuilder::new(Kind::Custom(KIND_EVENT_REMINDER as u16), "due")
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from_secs(created_at as u64))
            .sign_with_keys(keys)
            .expect("sign reminder")
    }

    /// One queued due item: `(channel_id, dedup_key, seconds until due, payload)`.
    type Item = (Uuid, Option<String>, f64, serde_json::Value);

    async fn due_items(pool: &PgPool, community: CommunityId) -> Vec<Item> {
        sqlx::query_as(
            "SELECT channel_id, dedup_key, \
                    EXTRACT(EPOCH FROM (next_attempt_at - now()))::float8, payload \
             FROM outbox WHERE community_id = $1 AND kind = $2 AND state = 'pending' \
             ORDER BY created_at, id",
        )
        .bind(community.as_uuid())
        .bind(REMINDER_DUE_KIND)
        .fetch_all(pool)
        .await
        .expect("read due items")
    }

    fn secs(created_at: DateTime<Utc>) -> i64 {
        created_at.timestamp()
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn storing_a_reminder_queues_one_item_due_at_not_before() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "queue-one", Some(now + 3600), now);
        insert_event(&pool, community, &event, None)
            .await
            .expect("insert reminder");
        // The same event again is a duplicate: no second item.
        let (_, inserted) = insert_event(&pool, community, &event, None)
            .await
            .expect("insert duplicate");
        assert!(!inserted);

        let items = due_items(&pool, community).await;
        assert_eq!(items.len(), 1, "{items:?}");
        let (channel, dedup, due_in, payload) = &items[0];
        assert_eq!(*channel, crate::HOME_CHANNEL_ID);
        assert_eq!(dedup.as_deref(), Some(event.id.to_hex().as_str()));
        assert!((3590.0..=3600.5).contains(due_in), "due in {due_in}");
        assert_eq!(payload["id"], event.id.to_hex());
        assert_eq!(payload["created_at"], now);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_reminder_that_is_already_due_is_queued_due_now() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "queue-past", Some(now - 500), now);
        insert_event(&pool, community, &event, None).await.unwrap();
        let items = due_items(&pool, community).await;
        assert_eq!(items.len(), 1);
        assert!(items[0].2 <= 0.5, "due in {}", items[0].2);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_reminder_without_not_before_queues_nothing() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let event = reminder_event(
            &Keys::generate(),
            "queue-none",
            None,
            Utc::now().timestamp(),
        );
        insert_event(&pool, community, &event, None).await.unwrap();
        assert!(due_items(&pool, community).await.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_channel_reminder_is_queued_in_its_channel() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let channel = Uuid::new_v4();
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "queue-chan", Some(now + 60), now);
        insert_event(&pool, community, &event, Some(channel))
            .await
            .unwrap();
        let items = due_items(&pool, community).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].0, channel);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_rolled_back_reminder_write_queues_nothing() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "queue-rollback", Some(now + 60), now);
        let mut tx = crate::begin_community_event_write_transaction(
            &pool,
            crate::WriteScope::Home(community),
            crate::observability::WriterOperation::EventWrite,
        )
        .await
        .expect("begin");
        crate::event::insert_event_in_transaction(&mut tx, &event, None)
            .await
            .expect("insert in tx");
        tx.rollback().await.expect("rollback");
        assert!(due_items(&pool, community).await.is_empty());
    }

    /// The relay's own write path: a replacement queues its own item and the
    /// replaced version stops resolving, so its item delivers nothing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_replacement_queues_its_own_item_and_retires_the_old_version() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .unwrap_or_else(|_| TEST_DB_URL.to_owned());
        let db = Db::new(&crate::DbConfig {
            database_url,
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect");
        let keys = Keys::generate();
        let now = Utc::now().timestamp();
        let first = reminder_event(&keys, "queue-replace", Some(now + 600), now - 10);
        let second = reminder_event(&keys, "queue-replace", Some(now + 7200), now - 5);
        for event in [&first, &second] {
            let (_, inserted) = db
                .replace_parameterized_event(Scope::Home(community), event, "queue-replace")
                .await
                .expect("replace");
            assert!(inserted);
        }

        let items = due_items(&pool, community).await;
        let ids: Vec<_> = items.iter().filter_map(|i| i.1.clone()).collect();
        assert_eq!(ids, vec![first.id.to_hex(), second.id.to_hex()]);

        let scope = Scope::Home(community);
        let created = |e: &nostr::Event| {
            DateTime::from_timestamp(e.created_at.as_secs() as i64, 0).expect("created_at")
        };
        assert!(db
            .pending_reminder(scope.clone(), first.id.as_bytes(), created(&first))
            .await
            .unwrap()
            .is_none());
        let live = db
            .pending_reminder(scope, second.id.as_bytes(), created(&second))
            .await
            .unwrap()
            .expect("the head resolves");
        assert_eq!(live.not_before, now + 7200);
        assert_eq!(secs(live.reminder.created_at), now - 5);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pending_reminder_resolves_only_a_live_reminder_of_its_community() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let other = CommunityId::from_uuid(make_test_community(&pool).await);
        let host: String = sqlx::query_scalar("SELECT host FROM communities WHERE id = $1")
            .bind(community.as_uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
        let now = Utc::now().timestamp();
        let keys = Keys::generate();
        let event = reminder_event(&keys, "lookup-live", Some(now + 5), now);
        insert_event(&pool, community, &event, None).await.unwrap();
        let id = event.id.as_bytes().to_vec();
        let created = DateTime::from_timestamp(now, 0).unwrap();

        let found = pending_reminder(&pool, community, None, &id, created)
            .await
            .unwrap()
            .expect("live reminder resolves");
        assert_eq!(found.reminder.host, host);
        assert_eq!(found.reminder.community_id, community);
        assert_eq!(found.not_before, now + 5);
        assert!(!found.community_archived);

        // The same id in another community is not this reminder.
        assert!(pending_reminder(&pool, other, None, &id, created)
            .await
            .unwrap()
            .is_none());
        // An unknown id and a wrong created_at resolve to nothing.
        assert!(pending_reminder(&pool, community, None, &[7; 32], created)
            .await
            .unwrap()
            .is_none());
        assert!(pending_reminder(
            &pool,
            community,
            None,
            &id,
            created + chrono::Duration::seconds(1)
        )
        .await
        .unwrap()
        .is_none());

        // An archived community still resolves, flagged.
        sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            pending_reminder(&pool, community, None, &id, created)
                .await
                .unwrap()
                .expect("archived community resolves")
                .community_archived
        );
        sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();

        // `delivered_at` follows the claim: held, released, confirmed.
        let delivered_at = || async {
            pending_reminder(&pool, community, None, &id, created)
                .await
                .unwrap()
                .expect("live reminder resolves")
                .delivered_at
        };
        assert_eq!(delivered_at().await, None);
        let token = claim_token(Uuid::now_v7());
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created, token)
                .await
                .unwrap()
        );
        assert_eq!(delivered_at().await, Some(token));
        assert!(
            release_due_reminder(&pool, community, None, &id, created, token)
                .await
                .unwrap()
        );
        assert_eq!(delivered_at().await, None);
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created, token)
                .await
                .unwrap()
        );
        assert!(
            confirm_due_reminder(&pool, community, None, &id, created, token)
                .await
                .unwrap()
        );
        assert!(delivered_at().await.is_some_and(|at| at > 0));

        // Soft-deleted (NIP-09 and the other retirement paths): gone.
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(pending_reminder(&pool, community, None, &id, created)
            .await
            .unwrap()
            .is_none());
    }

    async fn stored_reminder(
        pool: &PgPool,
        community: CommunityId,
        d: &str,
    ) -> (Vec<u8>, DateTime<Utc>) {
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), d, Some(now), now);
        insert_event(pool, community, &event, None).await.unwrap();
        (
            event.id.as_bytes().to_vec(),
            DateTime::from_timestamp(now, 0).unwrap(),
        )
    }

    async fn delivered_at(pool: &PgPool, community: CommunityId, id: &[u8]) -> Option<i64> {
        sqlx::query_scalar("SELECT delivered_at FROM events WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A reminder is claimed, confirmed and released only in its own channel: the
    /// same id with another channel (or none) is not found, and nothing changes.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_reminder_is_not_found_in_another_channel() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (channel, other) = (Uuid::new_v4(), Uuid::new_v4());
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "wrong-channel", Some(now), now);
        insert_event(&pool, community, &event, Some(channel))
            .await
            .unwrap();
        let id = event.id.as_bytes().to_vec();
        let created = DateTime::from_timestamp(now, 0).unwrap();
        let stamp = claim_token(Uuid::now_v7());

        for wrong in [None, Some(other)] {
            assert!(
                !claim_due_reminder_with_stamp(&pool, community, wrong, &id, created, stamp)
                    .await
                    .unwrap(),
                "claim in {wrong:?}"
            );
        }
        assert_eq!(delivered_at(&pool, community, &id).await, None);
        assert!(claim_due_reminder_with_stamp(
            &pool,
            community,
            Some(channel),
            &id,
            created,
            stamp
        )
        .await
        .unwrap());
        for wrong in [None, Some(other)] {
            assert!(
                !confirm_due_reminder(&pool, community, wrong, &id, created, stamp)
                    .await
                    .unwrap(),
                "confirm in {wrong:?}"
            );
            assert!(
                !release_due_reminder(&pool, community, wrong, &id, created, stamp)
                    .await
                    .unwrap(),
                "release in {wrong:?}"
            );
        }
        assert_eq!(delivered_at(&pool, community, &id).await, Some(stamp));
        assert!(
            release_due_reminder(&pool, community, Some(channel), &id, created, stamp)
                .await
                .unwrap()
        );

        let db = Db::new(&crate::DbConfig {
            database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| TEST_DB_URL.to_owned()),
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect");
        for (scope, found) in [
            (Scope::Channel(community, channel), true),
            (Scope::Channel(community, other), false),
            (Scope::Home(community), false),
        ] {
            let pending = db
                .pending_reminder(scope.clone(), &id, created)
                .await
                .unwrap();
            assert_eq!(pending.is_some(), found, "{scope:?}");
        }
    }

    /// The nil channel is the home channel: a home reminder stored with either
    /// home form (NULL or the nil id) is found, claimed, released and confirmed
    /// the same way through [`Scope::Home`] and through `Scope::Channel(nil)`,
    /// and no other channel reaches it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_home_reminder_is_reached_through_home_and_the_nil_channel() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let db = Db::new(&crate::DbConfig {
            database_url: std::env::var("BUZZ_TEST_DATABASE_URL")
                .or_else(|_| std::env::var("DATABASE_URL"))
                .unwrap_or_else(|_| TEST_DB_URL.to_owned()),
            ..crate::DbConfig::default()
        })
        .await
        .expect("connect");
        let channel_less = [
            ("home-null", "NULL::uuid"),
            ("home-nil", "'00000000-0000-0000-0000-000000000000'::uuid"),
        ];
        for (form, stored) in channel_less {
            for (name, scope) in [
                ("home", Scope::Home(community)),
                ("nil", Scope::Channel(community, crate::HOME_CHANNEL_ID)),
            ] {
                let d = format!("{form}-{name}");
                let (id, created) = stored_reminder(&pool, community, &d).await;
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE events SET channel_id = {stored} WHERE community_id = $1 AND id = $2"
                )))
                .bind(community.as_uuid())
                .bind(&id)
                .execute(&pool)
                .await
                .unwrap();
                let at = format!("{d} ({scope:?})");
                let stamp = claim_token(Uuid::now_v7());

                assert!(
                    db.pending_reminder(scope.clone(), &id, created)
                        .await
                        .unwrap()
                        .is_some(),
                    "pending {at}"
                );
                assert!(
                    db.claim_due_reminder_with_stamp(scope.clone(), &id, created, stamp)
                        .await
                        .unwrap(),
                    "claim {at}"
                );
                assert_eq!(delivered_at(&pool, community, &id).await, Some(stamp));
                assert!(
                    db.release_due_reminder(scope.clone(), &id, created, stamp)
                        .await
                        .unwrap(),
                    "release {at}"
                );
                assert_eq!(delivered_at(&pool, community, &id).await, None);
                assert!(
                    db.claim_due_reminder_with_stamp(scope.clone(), &id, created, stamp)
                        .await
                        .unwrap(),
                    "claim again {at}"
                );
                assert!(
                    db.confirm_due_reminder(scope.clone(), &id, created, stamp)
                        .await
                        .unwrap(),
                    "confirm {at}"
                );

                // A real channel reaches neither home form.
                let other = Scope::Channel(community, Uuid::new_v4());
                assert!(db
                    .pending_reminder(other.clone(), &id, created)
                    .await
                    .unwrap()
                    .is_none());
                assert!(!db
                    .claim_due_reminder_with_stamp(other, &id, created, stamp)
                    .await
                    .unwrap());
            }
        }
    }

    /// A reminder read as due and then deleted or replaced is not claimed: the
    /// claim itself checks the row is live.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_claim_is_refused_for_a_row_deleted_after_it_was_read() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (id, created) = stored_reminder(&pool, community, "claim-deleted").await;
        sqlx::query("UPDATE events SET deleted_at = now() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!claim_due_reminder_with_stamp(
            &pool,
            community,
            None,
            &id,
            created,
            claim_token(Uuid::now_v7())
        )
        .await
        .unwrap());
        assert_eq!(delivered_at(&pool, community, &id).await, None);
    }

    /// An archived community's reminders are not claimed, and are once the
    /// community is restored.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_claim_is_refused_in_an_archived_community() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (id, created) = stored_reminder(&pool, community, "claim-archived").await;
        sqlx::query("UPDATE communities SET archived_at = now() WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        assert!(!claim_due_reminder_with_stamp(
            &pool,
            community,
            None,
            &id,
            created,
            claim_token(Uuid::now_v7())
        )
        .await
        .unwrap());
        sqlx::query("UPDATE communities SET archived_at = NULL WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();
        assert!(claim_due_reminder_with_stamp(
            &pool,
            community,
            None,
            &id,
            created,
            claim_token(Uuid::now_v7())
        )
        .await
        .unwrap());
    }

    /// A claim carries no clock. The item that made it takes it again, however
    /// long ago; no other token does; a confirmed delivery is final.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn only_the_claims_own_token_reclaims_it_and_a_confirmed_delivery_is_final() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (id, created) = stored_reminder(&pool, community, "claim-own-token").await;
        let mine = claim_token(Uuid::now_v7());
        let other = claim_token(Uuid::now_v7());
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created, mine)
                .await
                .unwrap()
        );
        assert!(
            !claim_due_reminder_with_stamp(&pool, community, None, &id, created, other)
                .await
                .unwrap(),
            "another item's token does not take the claim"
        );
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created, mine)
                .await
                .unwrap(),
            "the item's own retry takes it again"
        );
        assert!(
            !confirm_due_reminder(&pool, community, None, &id, created, other)
                .await
                .unwrap()
        );
        assert!(
            confirm_due_reminder(&pool, community, None, &id, created, mine)
                .await
                .unwrap()
        );
        assert!(
            !claim_due_reminder_with_stamp(&pool, community, None, &id, created, mine)
                .await
                .unwrap(),
            "a confirmed delivery is final, even for the same token"
        );
    }

    /// Only a negative token, which an item owns, is claimed again by the same
    /// value. A positive stamp is a delivery time, so two claims with the same
    /// one, made in the same second, have one winner.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn identical_positive_stamps_have_one_winner() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (id, created) = stored_reminder(&pool, community, "claim-positive").await;
        let stamp = Utc::now().timestamp();
        assert!(
            claim_due_reminder_with_stamp(&pool, community, None, &id, created, stamp)
                .await
                .unwrap()
        );
        assert!(
            !claim_due_reminder_with_stamp(&pool, community, None, &id, created, stamp)
                .await
                .unwrap(),
            "the second caller with the same positive stamp loses"
        );
    }

    /// A random negative stamp of a relay that predates the scheme is not
    /// this item's token.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_foreign_negative_stamp_is_not_reclaimed() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let (id, created) = stored_reminder(&pool, community, "claim-foreign").await;
        sqlx::query("UPDATE events SET delivered_at = $3 WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(&id)
            .bind(-4_242_424_242_424_242_424_i64)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!claim_due_reminder_with_stamp(
            &pool,
            community,
            None,
            &id,
            created,
            claim_token(Uuid::now_v7())
        )
        .await
        .unwrap());
    }

    /// The scan queues a due item for a pending reminder that has none, once.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_scan_queues_a_pre_outbox_reminder_once() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "scan-queues", Some(now - 1), now - 1);
        insert_event(&pool, community, &event, None).await.unwrap();
        // Written by a relay that predates the queue.
        sqlx::query("DELETE FROM outbox WHERE community_id = $1")
            .bind(community.as_uuid())
            .execute(&pool)
            .await
            .unwrap();

        let due = query_due_reminders(&pool, now, 1000, None).await.unwrap();
        let row = due
            .iter()
            .find(|row| row.id == event.id.as_bytes())
            .expect("the scan finds it");
        assert!(enqueue_pending_reminder(&pool, row).await.unwrap());
        assert!(
            !enqueue_pending_reminder(&pool, row).await.unwrap(),
            "a second pass queues nothing"
        );
        let queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM outbox WHERE community_id = $1 AND kind = $2 AND state = 'pending'",
        )
        .bind(community.as_uuid())
        .bind(REMINDER_DUE_KIND)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued, 1);
    }

    /// With a cursor the scan returns the rows past it, in key order.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_scan_resumes_after_its_cursor() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let keys = Keys::generate();
        for d in ["scan-a", "scan-b", "scan-c"] {
            let event = reminder_event(&keys, d, Some(now - 1), now - 1);
            insert_event(&pool, community, &event, None).await.unwrap();
        }
        let ours = |rows: Vec<DueReminderKey>| -> Vec<String> {
            rows.into_iter()
                .filter(|row| row.community_id == community)
                .map(|row| row.d_tag)
                .collect()
        };
        let all = query_due_reminders(&pool, now, 1000, None).await.unwrap();
        let first = all
            .iter()
            .find(|row| row.community_id == community)
            .expect("ours")
            .scan_cursor();
        let rest = ours(
            query_due_reminders(&pool, now, 1000, Some(&first))
                .await
                .unwrap(),
        );
        assert_eq!(rest, ["scan-b", "scan-c"]);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pending_reminder_ignores_a_reminder_without_not_before() {
        let pool = setup_pool().await;
        let community = CommunityId::from_uuid(make_test_community(&pool).await);
        let now = Utc::now().timestamp();
        let event = reminder_event(&Keys::generate(), "lookup-none", None, now);
        insert_event(&pool, community, &event, None).await.unwrap();
        let created = DateTime::from_timestamp(now, 0).unwrap();
        assert!(
            pending_reminder(&pool, community, None, event.id.as_bytes(), created)
                .await
                .unwrap()
                .is_none()
        );
    }
}
