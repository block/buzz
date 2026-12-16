//! The per-user mentions index, written by an outbox worker.
//!
//! `user_mentions` holds one row for each (community, mentioned pubkey,
//! event): the keys a reader needs to page a user's mentions and fetch the
//! events by key. It belongs to the user key, not to the event's channel.
//!
//! # Shard boundaries
//!
//! No transaction writes two keys.
//!
//! - The event's transaction (channel key) writes the event, its
//!   `event_mentions` rows and outbox items ([`stage_add`]). It never writes
//!   `user_mentions`.
//! - A removal path (channel key) retires events and queues outbox items
//!   ([`stage_removed`]). It never deletes `user_mentions` rows.
//! - The worker ([`UserMentionIndexer::apply`]) reads the event and its
//!   `event_mentions` rows on their own, and writes `user_mentions` in
//!   transactions of its own, one user per transaction, each opened with
//!   [`WriteScope::User`]. [`write_rows`], [`delete_rows`] and
//!   [`delete_user_rows`] refuse a transaction of any other scope.
//! - User deletion deletes a user's rows with [`delete_user_rows`], in that
//!   user's own transactions, and queues the same items for the rows of the
//!   events it erases.
//! - The backfill ([`crate::user_mentions_backfill`]) fills the interval
//!   before activation. One of its batches is a transaction of the backfill
//!   framework, not a [`CommunityTx`]; it covers the rows of one user at most,
//!   and writes them through [`upsert_rows`], the statement the worker uses.
//!
//! # Items
//!
//! One kind of item: *reconcile this event for these recipients*. It names
//! the event and carries the recipients the writer saw: the new mentions of
//! an inserted event, or the mention rows a removal path deleted. A writer
//! never needs to look a user up by event key, so after the table is sharded
//! by user each user transaction is routed by the recipient it carries. At
//! most [`RECIPIENTS_PER_ITEM`] recipients ride in one item, so a roster-sized
//! event is many small items and a retry makes progress.
//!
//! # Ordering
//!
//! Delivery is at least once, items of one event run in any order or at once
//! on two pods, and a worker may stop at any point. So an item never applies
//! a change it was told about: it reads the truth. For each recipient the
//! truth is "the event is live and `event_mentions` holds a row for it". The
//! worker upserts the row of a recipient for whom the truth holds, deletes
//! the row of the others, and then reads the truth again. If it changed
//! while the worker wrote, the item is retried. A crash after a user write
//! and before the end repeats the whole item, which reconciles again.
//! Because a removal commits its item in the transaction that retires the
//! event, there is always an item that runs after the retirement.
//!
//! # Erased users
//!
//! A row is not written for a recipient, or for a source author, with an
//! erasure fence ([`crate::user_deletion_fences`]). The upsert first takes
//! the shared identity locks of both keys, the protocol the fence installer
//! takes exclusively, and then checks the fence, all in the user's
//! transaction. A reconcile that read the truth before an erasure cannot
//! bring a row back after it: either it sees the fence, or the fence waits
//! for its commit and the erasure's count sees the row.
//!
//! # Activation
//!
//! The index is off until a durable marker row exists in
//! `user_mentions_activation`. A relay whose `BUZZ_USER_MENTIONS_INDEX` is on
//! has its worker task call [`activate`] before it drains, and no index write may
//! start before it returns. Whether an add or removal path queues an item is
//! decided by the marker in Postgres alone, not by any flag or variable of
//! the process that runs it, so an erasure run by a process that never heard
//! of the feature still queues the cleanup of rows another process wrote.
//! Before the marker exists nothing queues an item, and nothing accumulates.
//! After it exists items always queue, also while every worker is stopped.
//! The backfill fills the interval before activation. Account erasure deletes
//! the user's own rows whatever the marker says. Readers still drop a row
//! whose event is missing or deleted, because a soft delete keeps its rows
//! (as `event_mentions` does).
//!
//! The guarantee: a path that read "not activated" has committed before the
//! first index write can see its source. A path that reads the marker first
//! takes `ROW SHARE` on the marker table (a statement of its own, then a
//! plain read after it, so the read has a fresh snapshot after any wait) and
//! holds it to commit. [`activate`] takes `EXCLUSIVE` on the table, which
//! conflicts with `ROW SHARE`, inserts the marker and commits. So activation
//! waits out every path that read "off", and a path that starts after the
//! activation request waits for it and reads "on". Only paths that have
//! mention rows to queue read the marker at all (an ordinary write with no
//! `p` tag and a removal that deleted no mention row take no lock). Nothing
//! caches "on": after activation nobody takes `EXCLUSIVE` again, so the
//! `ROW SHARE` request never waits, and the read is one row of a table that
//! never holds more than one.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use futures_util::stream::{self, TryStreamExt};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::observability::WriterOperation;
use crate::outbox::{self, ClaimedItem, NewOutboxItem};
use crate::user_deletion_fences::FenceIdentity;
use crate::{CommunityTx, DbError, Result, WriteScope, HOME_CHANNEL_ID};

/// The outbox kind of this index's items.
pub const OUTBOX_KIND: &str = "user_mentions";

/// Claims allowed before an item fails: no limit. An item that is pruned
/// after repeated failures would leave no record of which recipients still
/// hold stale rows, so items retry at the worker's capped backoff until they
/// succeed. They carry no expiry for the same reason.
const MAX_ATTEMPTS: i32 = i32::MAX;

/// How long one activation attempt waits for the table lock. A pending
/// `EXCLUSIVE` request blocks every later `ROW SHARE` request behind it, so
/// it must never wait long behind one slow removal.
const ACTIVATION_LOCK_TIMEOUT_MS: u64 = 300;

/// The longest pause between activation attempts.
const ACTIVATION_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether the index is active: the marker row exists. Takes `ROW SHARE` on
/// the marker table, held to the end of `tx` (see the module docs,
/// "Activation").
///
/// This runs only when a path has mention rows to queue. Once the index is
/// active the lock waits at most [`ACTIVATION_LOCK_TIMEOUT_MS`], and almost
/// never: an activator reads the marker before each attempt, so only one that
/// read it just before another pod committed can still request `EXCLUSIVE`,
/// once. The read is one row of a table that never holds more than one. The transaction must run at READ COMMITTED so the read after the
/// lock gets a fresh snapshot.
async fn is_active(tx: &mut CommunityTx) -> Result<bool> {
    // scope-lint: manual: a table lock reads no rows; the marker table is deployment-global
    sqlx::query("LOCK TABLE user_mentions_activation IN ROW SHARE MODE")
        .execute(tx.conn())
        .await?;
    let (isolation, on): (String, bool) = sqlx::query_as(
        "SELECT current_setting('transaction_isolation'), \
                EXISTS (SELECT 1 FROM user_mentions_activation)",
    )
    .fetch_one(tx.conn())
    .await?;
    if isolation != "read committed" {
        return Err(DbError::InvalidData(
            "the user mentions marker is read in a READ COMMITTED transaction".into(),
        ));
    }
    #[cfg(test)]
    pause_after_marker_read(tx).await;
    Ok(on)
}

/// Start the index: when this returns the marker is durable, every path that
/// read "not activated" has committed, and a worker or backfill may write.
/// Idempotent. Call it before the first index write, and never in the way of
/// serving: it retries until it commits, and a long removal can make that
/// take a while.
///
/// A failed attempt backs off with jitter, capped at
/// [`ACTIVATION_BACKOFF_MAX`], and tries again; only an error that is not a
/// lock timeout returns, for the caller to retry.
pub async fn activate(pool: &PgPool) -> Result<()> {
    let mut delay = std::time::Duration::from_millis(100);
    loop {
        // A committed marker means an earlier activation already waited. Read
        // it before every attempt, so an activator that lost the race to
        // another pod stops requesting `EXCLUSIVE`, which would queue writers.
        let marked: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM user_mentions_activation)")
                .fetch_one(pool)
                .await?;
        if marked || try_activate(pool).await? {
            return Ok(());
        }
        let jitter = rand::random::<u64>() % (delay.as_millis() as u64 / 2 + 1);
        tokio::time::sleep(delay + std::time::Duration::from_millis(jitter)).await;
        delay = (delay * 2).min(ACTIVATION_BACKOFF_MAX);
    }
}

/// One activation attempt. Returns false when the table lock timed out
/// behind a removal; nothing is changed then.
pub(crate) async fn try_activate(pool: &PgPool) -> Result<bool> {
    let mut tx = pool.begin().await?;
    // scope-lint: manual: sets a timeout and reads no table
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET LOCAL lock_timeout = '{ACTIVATION_LOCK_TIMEOUT_MS}ms'"
    )))
    .execute(&mut *tx)
    .await?;
    // scope-lint: manual: a table lock reads no rows; the marker table is deployment-global
    match sqlx::query("LOCK TABLE user_mentions_activation IN EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
    {
        Ok(_) => {}
        Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("55P03") => {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    }
    sqlx::query("INSERT INTO user_mentions_activation DEFAULT VALUES ON CONFLICT DO NOTHING")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Test hook: pause the first marker read of the task, after the read and
/// inside the transaction that holds the table lock.
#[cfg(test)]
async fn pause_after_marker_read(tx: &mut CommunityTx) {
    let Some(pause) = MARKER_READ
        .try_with(Arc::clone)
        .ok()
        .filter(|pause| !pause.paused.swap(true, Ordering::SeqCst))
    else {
        return;
    };
    if let Ok(pid) = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(tx.conn())
        .await
    {
        if let Ok(mut slot) = pause.backend.lock() {
            *slot = Some(pid);
        }
    }
    pause.reached.notify_one();
    pause.release.notified().await;
}

/// Test hook: a task-local pause right after the marker read, inside the
/// transaction that holds the table lock.
#[cfg(test)]
pub(crate) struct MarkerPause {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
    /// The backend of the paused transaction, once it has paused.
    pub(crate) backend: std::sync::Mutex<Option<i32>>,
    /// Set by the first read, which is the only one that pauses.
    paused: AtomicBool,
}

#[cfg(test)]
impl MarkerPause {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            backend: std::sync::Mutex::new(None),
            paused: AtomicBool::new(false),
        })
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static MARKER_READ: Arc<MarkerPause>;
}

/// Recipients one item carries at most. Each item is a bounded amount of
/// work for one lease, and a retry repeats only that chunk.
pub const RECIPIENTS_PER_ITEM: usize = 100;

/// User transactions one indexer runs at once, across all its items.
const USER_WRITE_CONCURRENCY: usize = 8;

/// What an item asks for: reconcile one event for some recipients.
#[derive(Debug, Serialize, Deserialize)]
struct Payload {
    /// The event id, in hex.
    id: String,
    /// The event's `created_at`, in seconds, which prunes its partition.
    created_at: i64,
    /// The recipients (lowercase hex pubkeys) to reconcile.
    recipients: Vec<String>,
}

/// One mention row a removal path deleted: event id, the event's
/// `created_at`, the row's channel, and the recipient.
pub(crate) type MentionRow = (Vec<u8>, DateTime<Utc>, Option<Uuid>, String);

/// An event whose mention rows a removal path deleted, with their
/// recipients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Removed {
    pub(crate) id: Vec<u8>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) channel_id: Option<Uuid>,
    pub(crate) recipients: Vec<String>,
}

/// The mentioned pubkeys of `event`: valid 64-hex `p` tags, lowercased, in tag
/// order. A workflow's owner attribution is not a mention.
pub(crate) fn mentioned_pubkeys(event: &nostr::Event) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            let tag_vec = tag.as_slice();
            if tag_vec.len() >= 2
                && tag_vec[0] == "p"
                && !buzz_core::filter::is_workflow_owner_attribution(event, tag)
            {
                Some(tag_vec[1].as_str())
            } else {
                None
            }
        })
        .filter(|pk| {
            if pk.len() != 64 || !pk.chars().all(|c| c.is_ascii_hexdigit()) {
                tracing::debug!(
                    event_id = %event.id,
                    invalid_ptag = pk,
                    "skipping malformed p-tag in insert_mentions"
                );
                false
            } else {
                true
            }
        })
        .map(|pk| pk.to_ascii_lowercase())
        .collect()
}

/// The channel to queue an item under: the event's own when `tx` may write
/// it, otherwise the transaction's. The worker finds the event by id, so the
/// channel only decides which outbox scope holds the item.
fn routing_channel(tx: &CommunityTx, channel_id: Option<Uuid>) -> Option<Uuid> {
    match tx.scope() {
        WriteScope::Channel(_, channel) => Some(channel),
        WriteScope::Home(_) => None,
        WriteScope::Community(_) | WriteScope::User(..) => channel_id,
    }
}

/// Queue the reconcile of one event for `recipients`, in chunks of
/// [`RECIPIENTS_PER_ITEM`]. There is no dedup key: an item is idempotent, and
/// a key held while an older item runs would drop a newer one.
async fn enqueue(
    tx: &mut CommunityTx,
    channel_id: Option<Uuid>,
    id: &[u8],
    created_at: i64,
    recipients: &[String],
) -> Result<()> {
    if recipients.is_empty() || !is_active(tx).await? {
        return Ok(());
    }
    let channel_id = routing_channel(tx, channel_id);
    for chunk in recipients.chunks(RECIPIENTS_PER_ITEM) {
        let payload = serde_json::to_value(Payload {
            id: hex::encode(id),
            created_at,
            recipients: chunk.to_vec(),
        })?;
        outbox::enqueue_in_transaction(
            tx,
            &NewOutboxItem {
                channel_id,
                kind: OUTBOX_KIND,
                dedup_key: None,
                payload: &payload,
                max_attempts: MAX_ATTEMPTS,
                run_after: std::time::Duration::ZERO,
                expires_after: None,
            },
        )
        .await?;
    }
    Ok(())
}

fn distinct(recipients: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    recipients
        .into_iter()
        .filter(|recipient| seen.insert(recipient.clone()))
        .collect()
}

/// Queue the indexing of `event`'s mentions in the transaction that stores
/// it: a few outbox inserts, whatever the number of mentions.
pub(crate) async fn stage_add(
    tx: &mut CommunityTx,
    event: &nostr::Event,
    channel_id: Option<Uuid>,
) -> Result<()> {
    let recipients = distinct(mentioned_pubkeys(event));
    if recipients.is_empty() {
        return Ok(());
    }
    enqueue(
        tx,
        channel_id,
        event.id.as_bytes(),
        event.created_at.as_secs() as i64,
        &recipients,
    )
    .await
}

/// Queue the cleanup of the events a removal path retired, in the
/// transaction that retires them. Each item carries the recipients whose
/// mention rows the path deleted.
pub(crate) async fn stage_removed(tx: &mut CommunityTx, removed: &[Removed]) -> Result<()> {
    for event in removed {
        enqueue(
            tx,
            event.channel_id,
            &event.id,
            event.created_at.timestamp(),
            &event.recipients,
        )
        .await?;
    }
    Ok(())
}

/// The events a statement that deleted mention rows `RETURNING` `rows`
/// retired, with their recipients.
pub(crate) fn removed_from_rows(rows: Vec<MentionRow>) -> Vec<Removed> {
    let mut events: BTreeMap<Vec<u8>, Removed> = BTreeMap::new();
    for (id, created_at, channel_id, recipient) in rows {
        let entry = events.entry(id.clone()).or_insert_with(|| Removed {
            id,
            created_at,
            channel_id,
            recipients: Vec::new(),
        });
        if !entry.recipients.contains(&recipient) {
            entry.recipients.push(recipient);
        }
    }
    events.into_values().collect()
}

/// What the truth is for one recipient of an event: the event is live and
/// `event_mentions` holds the recipient's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mention {
    pub(crate) channel_id: Uuid,
    pub(crate) kind: i32,
    /// The event's author, hex.
    pub(crate) author: String,
}

/// The recipients, among those asked about, for whom the truth holds.
pub(crate) type Truth = BTreeMap<String, Mention>;

/// Upsert one user's row for an event. `tx` must be that user's transaction.
/// Writes nothing for a recipient or an author under an erasure fence.
pub(crate) async fn write_rows(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    mention: &Mention,
) -> Result<()> {
    require_user_scope(tx, pubkey_hex)?;
    let community = tx.community();
    upsert_rows(
        tx.conn(),
        community,
        pubkey_hex,
        &[IndexRow {
            event_id: event_id.to_vec(),
            created_at,
            mention: mention.clone(),
        }],
    )
    .await
}

/// One row to upsert into a user's index.
pub(crate) struct IndexRow {
    pub(crate) event_id: Vec<u8>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) mention: Mention,
}

/// Upsert `rows` of one user, in one statement, on `conn`, a READ COMMITTED
/// transaction. Rows of one call must name distinct events. Both the worker
/// (in the user's own transaction, one row at a time) and the backfill
/// ([`crate::user_mentions_backfill`], a page of one user's rows) write
/// through this function, so they share one upsert key, one set of values and
/// one erasure protocol.
///
/// For the recipient and for every author in `rows` the call takes the shared
/// side of the identity-fence protocol before the fence is read. An erasure
/// that installs a fence takes those locks exclusively, so it waits for this
/// transaction, and its count then sees the rows this transaction writes.
/// Held until commit. A row whose recipient or author is under a fence is not
/// written.
pub(crate) async fn upsert_rows(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    pubkey_hex: &str,
    rows: &[IndexRow],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut identities = Vec::new();
    let mut seen = BTreeSet::new();
    let authors = rows.iter().map(|row| row.mention.author.as_str());
    for hex in std::iter::once(pubkey_hex).chain(authors) {
        if !seen.insert(hex) {
            continue;
        }
        let key = nostr::PublicKey::from_hex(hex)
            .map_err(|error| DbError::InvalidData(format!("fenced pubkey: {error}")))?;
        identities.push(FenceIdentity::user(key));
        identities.push(FenceIdentity::agent(community, key));
    }
    crate::user_deletion_fences::lock_shared_on(conn, &identities).await?;
    let ids: Vec<&[u8]> = rows.iter().map(|row| row.event_id.as_slice()).collect();
    let times: Vec<DateTime<Utc>> = rows.iter().map(|row| row.created_at).collect();
    let channels: Vec<Uuid> = rows.iter().map(|row| row.mention.channel_id).collect();
    let kinds: Vec<i32> = rows.iter().map(|row| row.mention.kind).collect();
    let authors: Vec<&str> = rows.iter().map(|row| row.mention.author.as_str()).collect();
    sqlx::query(
        "INSERT INTO user_mentions \
         (community_id, pubkey_hex, event_id, event_created_at, channel_id, event_kind) \
         SELECT $1, $2, r.event_id, r.created_at, r.channel_id, r.kind \
         FROM unnest($3::bytea[], $4::timestamptz[], $5::uuid[], $6::int4[], $7::text[]) \
              AS r(event_id, created_at, channel_id, kind, author) \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM user_deletion_fences fence \
             WHERE fence.pubkey = ANY(ARRAY[$2::text, r.author]) \
               AND (fence.scope_community_id IS NULL OR fence.scope_community_id = $1)) \
         ON CONFLICT (community_id, pubkey_hex, event_id) DO UPDATE SET \
         event_created_at = EXCLUDED.event_created_at, channel_id = EXCLUDED.channel_id, \
         event_kind = EXCLUDED.event_kind",
    )
    .bind(community.as_uuid())
    .bind(pubkey_hex)
    .bind(&ids)
    .bind(&times)
    .bind(&channels)
    .bind(&kinds)
    .bind(&authors)
    .execute(conn)
    .await?;
    Ok(())
}

/// Delete one user's row for an event. `tx` must be that user's transaction.
pub(crate) async fn delete_rows(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    event_id: &[u8],
) -> Result<()> {
    require_user_scope(tx, pubkey_hex)?;
    sqlx::query(
        "DELETE FROM user_mentions \
         WHERE community_id = $1 AND pubkey_hex = $2 AND event_id = $3",
    )
    .bind(tx.community().as_uuid())
    .bind(pubkey_hex)
    .bind(event_id)
    .execute(tx.conn())
    .await?;
    Ok(())
}

/// Delete up to `limit` of one user's rows, whatever their events. `tx` must
/// be that user's transaction. Returns the number deleted.
pub(crate) async fn delete_user_rows(
    tx: &mut CommunityTx,
    pubkey_hex: &str,
    limit: i64,
) -> Result<u64> {
    require_user_scope(tx, pubkey_hex)?;
    Ok(sqlx::query(
        "DELETE FROM user_mentions \
         WHERE community_id = $1 AND pubkey_hex = $2 AND event_id IN ( \
             SELECT event_id FROM user_mentions \
             WHERE community_id = $1 AND pubkey_hex = $2 ORDER BY event_id LIMIT $3)",
    )
    .bind(tx.community().as_uuid())
    .bind(pubkey_hex)
    .bind(limit)
    .execute(tx.conn())
    .await?
    .rows_affected())
}

/// Refuse a transaction that is not the transaction of `pubkey_hex`.
fn require_user_scope(tx: &CommunityTx, pubkey_hex: &str) -> Result<()> {
    match tx.scope() {
        WriteScope::User(_, key) if key.to_hex() == pubkey_hex => Ok(()),
        scope => Err(DbError::InvalidData(format!(
            "user_mentions rows of {pubkey_hex} are written in that user's transaction, not {scope:?}"
        ))),
    }
}

fn user_scope(community: CommunityId, pubkey_hex: &str) -> Result<WriteScope> {
    let key = nostr::PublicKey::from_hex(pubkey_hex)
        .map_err(|error| DbError::InvalidData(format!("mentioned pubkey: {error}")))?;
    Ok(WriteScope::User(community, key))
}

/// How an item ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The index matches the event for the item's recipients.
    Done,
    /// The event or its mentions changed while the item wrote. Retry the
    /// item: the change queued an item of its own, but this write may have
    /// landed after it.
    Changed,
}

/// Applies `user_mentions` outbox items. Hold one per worker.
#[derive(Clone)]
pub struct UserMentionIndexer {
    pool: PgPool,
    permits: Arc<Semaphore>,
}

impl crate::Db {
    /// An indexer for the items of [`OUTBOX_KIND`].
    pub fn user_mention_indexer(&self) -> UserMentionIndexer {
        UserMentionIndexer::new(self.pool.clone())
    }

    /// Mark the index active on the writer database; see [`activate`].
    pub async fn activate_user_mentions(&self) -> Result<()> {
        activate(&self.pool).await
    }
}

/// How many rows `pubkey_hex` holds in `community`. A plain read; user
/// deletion uses it to preview and to verify.
pub(crate) async fn count_user_rows(
    conn: &mut sqlx::PgConnection,
    community: Uuid,
    pubkey_hex: &str,
) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM user_mentions WHERE community_id = $1 AND pubkey_hex = $2",
    )
    .bind(community)
    .bind(pubkey_hex)
    .fetch_one(conn)
    .await?)
}

/// An item's payload, checked.
pub(crate) struct Reconcile {
    pub(crate) id: Vec<u8>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) recipients: Vec<String>,
}

impl UserMentionIndexer {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            permits: Arc::new(Semaphore::new(USER_WRITE_CONCURRENCY)),
        }
    }

    /// Do the work of one claimed item. Safe to run twice for one item, and
    /// in any order with any other item of the same event.
    ///
    /// A payload that cannot be read is an [`DbError::InvalidData`] that no
    /// retry will fix; any other error may succeed later.
    pub async fn apply(&self, item: &ClaimedItem) -> Result<Applied> {
        self.apply_with(item, || async {}).await
    }

    /// [`Self::apply`], running `between` after the user writes and before
    /// the second look at the truth. Tests use it to change the event at the
    /// one point where a race can hide.
    pub(crate) async fn apply_with<F, Fut>(&self, item: &ClaimedItem, between: F) -> Result<Applied>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        if item.kind != OUTBOX_KIND {
            return Err(DbError::InvalidData(format!(
                "not a user_mentions item: {}",
                item.kind
            )));
        }
        self.reconcile(item.community, &item.payload, between).await
    }

    /// Reconcile the event and recipients a payload names.
    pub(crate) async fn reconcile<F, Fut>(
        &self,
        community: CommunityId,
        payload: &serde_json::Value,
        between: F,
    ) -> Result<Applied>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let reconcile = Self::parse(payload)?;
        let before = self.truth(community, &reconcile).await?;
        self.write(community, &reconcile, &before).await?;
        between().await;
        let after = self.truth(community, &reconcile).await?;
        Ok(if after == before {
            Applied::Done
        } else {
            Applied::Changed
        })
    }

    pub(crate) fn parse(payload: &serde_json::Value) -> Result<Reconcile> {
        let payload: Payload = serde_json::from_value(payload.clone())
            .map_err(|error| DbError::InvalidData(format!("user_mentions payload: {error}")))?;
        let created_at = DateTime::from_timestamp(payload.created_at, 0)
            .ok_or(DbError::InvalidTimestamp(payload.created_at))?;
        for recipient in &payload.recipients {
            user_scope(CommunityId::from_uuid(Uuid::nil()), recipient)?;
        }
        Ok(Reconcile {
            id: decode_id(&payload.id)?,
            created_at,
            recipients: distinct(
                payload
                    .recipients
                    .into_iter()
                    .map(|recipient| recipient.to_ascii_lowercase()),
            ),
        })
    }

    /// The recipients of `reconcile` for whom the event is live and
    /// `event_mentions` holds a row. A plain read of the channel side; the
    /// partition is pruned by the event's `created_at`.
    pub(crate) async fn truth(
        &self,
        community: CommunityId,
        reconcile: &Reconcile,
    ) -> Result<Truth> {
        let rows: Vec<(String, Option<Uuid>, i32, Vec<u8>)> = sqlx::query_as(
            "SELECT mention.pubkey_hex, ev.channel_id, ev.kind, ev.pubkey \
             FROM event_mentions mention \
             JOIN events ev ON ev.community_id = $1 AND ev.id = mention.event_id \
              AND ev.created_at = $3 \
             WHERE mention.community_id = $1 AND mention.event_id = $2 \
               AND mention.pubkey_hex = ANY($4) AND ev.deleted_at IS NULL",
        )
        .persistent(false)
        .bind(community.as_uuid())
        .bind(&reconcile.id)
        .bind(reconcile.created_at)
        .bind(&reconcile.recipients)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(recipient, channel_id, kind, author)| {
                (
                    recipient,
                    Mention {
                        channel_id: channel_id.unwrap_or(HOME_CHANNEL_ID),
                        kind,
                        author: hex::encode(author),
                    },
                )
            })
            .collect())
    }

    /// Bring each recipient's row to `truth`, one transaction per user, a few
    /// at a time: upsert where the truth holds, delete where it does not.
    pub(crate) async fn write(
        &self,
        community: CommunityId,
        reconcile: &Reconcile,
        truth: &Truth,
    ) -> Result<()> {
        let id = reconcile.id.as_slice();
        let created_at = reconcile.created_at;
        self.for_each_user(
            community,
            reconcile.recipients.clone(),
            |mut tx, pubkey| async move {
                match truth.get(&pubkey) {
                    Some(mention) => write_rows(&mut tx, &pubkey, id, created_at, mention).await?,
                    None => delete_rows(&mut tx, &pubkey, id).await?,
                }
                tx.commit().await
            },
        )
        .await
    }

    /// Run `work` in one transaction for each user, a few at a time.
    async fn for_each_user<F, Fut>(
        &self,
        community: CommunityId,
        pubkeys: Vec<String>,
        work: F,
    ) -> Result<()>
    where
        F: Fn(CommunityTx, String) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        stream::iter(distinct(pubkeys).into_iter().map(Ok))
            .try_for_each_concurrent(Some(USER_WRITE_CONCURRENCY), |pubkey| {
                let work = &work;
                async move {
                    let _permit = self
                        .permits
                        .acquire()
                        .await
                        .map_err(|_| DbError::InvalidData("indexer stopped".into()))?;
                    let scope = user_scope(community, &pubkey)?;
                    let tx = crate::begin_community_event_write_transaction(
                        &self.pool,
                        scope,
                        WriterOperation::Maintenance,
                    )
                    .await?;
                    work(tx, pubkey).await
                }
            })
            .await
    }
}

fn decode_id(id: &str) -> Result<Vec<u8>> {
    match hex::decode(id) {
        Ok(bytes) if bytes.len() == 32 => Ok(bytes),
        _ => Err(DbError::InvalidData(format!(
            "user_mentions payload: bad event id {id:?}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_round_trip_and_ids_are_checked() {
        let one = "ab".repeat(32);
        let payload = serde_json::json!({
            "id": one,
            "created_at": 7,
            "recipients": [one.to_uppercase(), one, "cd".repeat(32)],
        });
        let parsed = UserMentionIndexer::parse(&payload).expect("payload");
        assert_eq!(parsed.created_at.timestamp(), 7);
        assert_eq!(
            parsed.recipients,
            vec!["ab".repeat(32), "cd".repeat(32)],
            "recipients are lowercased and distinct"
        );
        for bad in [
            serde_json::json!({"op": "add", "id": one, "created_at": 7}),
            serde_json::json!({"id": "abcd", "created_at": 7, "recipients": []}),
            serde_json::json!({"id": one, "created_at": 7, "recipients": ["nope"]}),
        ] {
            assert!(matches!(
                UserMentionIndexer::parse(&bad),
                Err(DbError::InvalidData(_))
            ));
        }
        assert!(decode_id(&"ab".repeat(32)).is_ok());
        assert!(decode_id("abcd").is_err());
        assert!(decode_id(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn removed_rows_group_by_event_and_keep_each_recipient_once() {
        let at = DateTime::from_timestamp(5, 0).expect("time");
        let row = |id: u8, who: &str| (vec![id; 32], at, None, who.to_owned());
        let removed =
            removed_from_rows(vec![row(1, "aa"), row(2, "aa"), row(1, "bb"), row(1, "aa")]);
        assert_eq!(removed.len(), 2);
        assert_eq!(
            removed[0].recipients,
            vec!["aa".to_owned(), "bb".to_owned()]
        );
        assert_eq!(removed[1].recipients, vec!["aa".to_owned()]);
    }

    #[test]
    fn mentioned_pubkeys_are_valid_lowercase_p_tags() {
        let keys = nostr::Keys::generate();
        let upper = keys.public_key().to_hex().to_uppercase();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(9), "x")
            .tags([
                nostr::Tag::parse(["p", upper.as_str()]).expect("tag"),
                nostr::Tag::parse(["p", "not-hex"]).expect("tag"),
                nostr::Tag::parse(["e", upper.as_str()]).expect("tag"),
            ])
            .sign_with_keys(&nostr::Keys::generate())
            .expect("event");
        assert_eq!(mentioned_pubkeys(&event), vec![keys.public_key().to_hex()]);
    }
}
