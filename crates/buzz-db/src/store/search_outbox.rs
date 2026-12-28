//! The search outbox: the durable queue between Postgres and the search
//! index.
//!
//! When [`crate::Db::enable_search_outbox`] has been called (the relay does
//! so when it is configured with an OpenSearch address; account deletion
//! calls [`enable_if_indexed`] instead), every write that changes what search should return queues a
//! `search_outbox` row in the same transaction, so a change always has its
//! index update queued and a rolled-back write never does. The write makes
//! no call to the search engine.
//!
//! The indexer re-reads `events` for every row it claims, so duplicate or
//! out-of-order rows for one event are harmless.
//!
//! Each event belongs to one of [`CLAIM_PARTITIONS`] partitions of its
//! community, and a batch locks every partition it claims from until it
//! commits. So two batches never hold states of one message at once, and
//! an older state is never written after a newer one.
//!
//! Purging a community's documents is not queued here: the purge deletes
//! the community's rows, this queue included.

use std::sync::atomic::{AtomicBool, Ordering};

use buzz_core::{media::EDIT_GOVERNED_KINDS, CommunityId};
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{CommunityTx, Result};

/// Event kinds the search index holds; no other kind is ever indexed. They
/// are the message kinds an edit can replace, so the list has one owner.
pub const SEARCHABLE_KINDS: [i32; EDIT_GOVERNED_KINDS.len()] = {
    let mut kinds = [0; EDIT_GOVERNED_KINDS.len()];
    let mut i = 0;
    while i < kinds.len() {
        kinds[i] = EDIT_GOVERNED_KINDS[i] as i32;
        i += 1;
    }
    kinds
};

/// A message edit: its content replaces the text of the message its first
/// valid `e` tag names, in the same channel.
const KIND_MESSAGE_EDIT: i32 = buzz_core::kind::KIND_STREAM_MESSAGE_EDIT as i32;

/// Communities a claim may pass over because their deletion fenced them
/// between candidate selection and admission, or another worker is
/// indexing a batch of theirs.
const CLAIM_COMMUNITY_CANDIDATES: usize = 8;

/// Partitions of a community's queue. An event's partition is the first
/// byte of its id modulo this, so it never changes. Batches of one
/// community run at once only on disjoint partitions, so this caps the
/// workers one community can use. A power of two dividing 256 keeps the
/// partitions equal.
pub const CLAIM_PARTITIONS: i32 = 64;

/// First key of the transaction advisory lock a batch holds on each
/// partition it claims from; the second is a hash of the community id and
/// partition. Two-key advisory locks never collide with single-key ones such
/// as the indexer lease, and a hash collision only makes a claim pass over a
/// free partition.
const CLAIM_LOCK_CLASS: i32 = 0x5345_4152;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Start writing outbox rows on admission, for the life of the process.
///
/// Process-wide because the outbox follows every event insert path. Call it
/// once at startup, before serving writes, when a search index is configured.
/// Fails, leaving the outbox off, if migrations have not created the table
/// and the version sequence: enabled without the table, every searchable
/// insert would fail, and without the sequence, every batch.
pub(crate) async fn enable(pool: &PgPool) -> Result<()> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS ( \
                    SELECT 1 FROM information_schema.columns \
                    WHERE table_schema = 'public' \
                      AND table_name = 'search_outbox' \
                      AND column_name = 'parked_at' \
                ) \
                AND EXISTS ( \
                    SELECT 1 FROM information_schema.columns \
                    WHERE table_schema = 'public' \
                      AND table_name = 'search_outbox' \
                      AND column_name = 'generation' \
                ) \
                AND to_regclass('public.search_index_version') IS NOT NULL \
                AND EXISTS ( \
                    SELECT 1 FROM information_schema.columns \
                    WHERE table_schema = 'public' \
                      AND table_name = 'search_index_generations' \
                      AND column_name = 'promoted_at' \
                )",
    )
    .fetch_one(pool)
    .await?;
    if !exists {
        return Err(crate::DbError::InvalidData(
            "the search_outbox table (with parked_at and generation), search_index_version \
             sequence or search_index_generations table (with promoted_at) is missing; run \
             migrations before enabling search indexing"
                .into(),
        ));
    }
    // Mark the index as maintained for `enable_if_indexed`: a sequence that
    // has handed out a value stays that way when both queues are empty.
    sqlx::query("SELECT nextval('search_index_version')")
        .execute(pool)
        .await?;
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Whether this process queues index changes: [`enable`] or
/// [`enable_if_indexed`] turned the outbox on.
pub(crate) fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Turn the outbox on, for the life of the process, if this database's
/// search index is maintained, and return whether it is on. For processes
/// other than the relay that change searchable events (account deletion),
/// which have no OpenSearch address of their own.
pub async fn enable_if_indexed(conn: &mut sqlx::PgConnection) -> Result<bool> {
    if ENABLED.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let maintained = index_maintained(conn).await?;
    if maintained {
        ENABLED.store(true, Ordering::Relaxed);
    }
    Ok(maintained)
}

/// Whether an indexing relay has ever run against this database: `enable`
/// took a value from the version sequence, or (for a relay older than that)
/// the outbox or the backfill holds rows. The sequence keeps its state while
/// both tables are empty, as they are before the first backfill and after an
/// operator resets it. A deployment that never had an indexer has none of
/// the three, so nothing is queued that no one would drain.
pub(crate) async fn index_maintained(conn: &mut sqlx::PgConnection) -> Result<bool> {
    let tables: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.search_outbox') IS NOT NULL \
                AND to_regclass('public.search_backfill') IS NOT NULL \
                AND to_regclass('public.search_index_version') IS NOT NULL",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !tables {
        return Ok(false);
    }
    // scope-lint: fleet: checks whether the search index holds rows in any community
    Ok(sqlx::query_scalar(
        "SELECT (SELECT is_called FROM search_index_version) \
                OR EXISTS (SELECT 1 FROM search_outbox) \
                OR EXISTS (SELECT 1 FROM search_backfill)",
    )
    .fetch_one(conn)
    .await?)
}

/// Whether an indexing relay has ever run against this database.
///
/// Used by out-of-band processes such as community deletion to fail closed
/// when a search index is maintained but no OpenSearch address was configured.
pub async fn is_index_maintained(pool: &PgPool) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    index_maintained(&mut conn).await
}

/// Take the next monotonic external version from `search_index_version`.
///
/// Used when writing or deleting documents outside a normal outbox batch
/// (such as whole-community purge) so late requests with older versions cannot
/// overwrite newer deletes.
pub async fn next_index_version(pool: &PgPool) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT nextval('search_index_version')")
        .fetch_one(pool)
        .await?)
}

/// Queue the index change for an event this admitted transaction inserted,
/// soft-deleted or otherwise changed: the event itself when it is
/// searchable, or the message it edits when it is a message edit.
///
/// Call while the event's row still exists, before any physical delete in the
/// same transaction.
pub(crate) async fn enqueue_in_transaction(
    tx: &mut CommunityTx,
    event_id: &[u8],
    created_at: DateTime<Utc>,
    kind: i32,
) -> Result<()> {
    if !ENABLED.load(Ordering::Relaxed) {
        return Ok(());
    }
    if SEARCHABLE_KINDS.contains(&kind) {
        let community = tx.community();
        sqlx::query(
            "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
             VALUES ($1, $2, $3)",
        )
        .bind(community.as_uuid())
        .bind(event_id)
        .bind(created_at)
        .execute(tx.conn())
        .await?;
    } else if kind == KIND_MESSAGE_EDIT {
        enqueue_events_in_transaction(tx, &[event_id.to_vec()], &[created_at]).await?;
    }
    Ok(())
}

/// [`enqueue_in_transaction`] for events named by key whose kinds the caller
/// does not hold. Events of other kinds are skipped.
pub(crate) async fn enqueue_events_in_transaction(
    tx: &mut CommunityTx,
    event_ids: &[Vec<u8>],
    created_at: &[DateTime<Utc>],
) -> Result<()> {
    if !ENABLED.load(Ordering::Relaxed) || event_ids.is_empty() {
        return Ok(());
    }
    let community = tx.community();
    // An edit queues the message it targets in its own channel.
    // scope-lint: manual: every events join and the search_outbox insert bind community_id = $1
    let sql = format!(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
         SELECT $1, e.id, e.created_at \
         FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at) \
         JOIN events e ON e.community_id = $1 AND e.created_at = k.created_at AND e.id = k.id \
         WHERE e.kind = ANY($4) \
         UNION ALL \
         SELECT $1, original.id, original.created_at \
         FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at) \
         JOIN events edit \
           ON edit.community_id = $1 AND edit.created_at = k.created_at AND edit.id = k.id \
         JOIN events original \
           ON original.community_id = $1 AND original.channel_id = edit.channel_id \
          AND original.id = {target} \
         WHERE edit.kind = {KIND_MESSAGE_EDIT} AND original.kind = ANY($4)",
        target = crate::store::media::edit_target("edit"),
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(event_ids)
        .bind(created_at)
        .bind(SEARCHABLE_KINDS.as_slice())
        .execute(tx.conn())
        .await?;
    Ok(())
}

/// Queue every live searchable event `author` wrote in `community`, in the
/// transaction that links the author to an agent owner: the index stores the
/// owner on each of the author's documents.
///
/// The scan reads each `events` partition through
/// `idx_events_community_pubkey_kind_created` while the caller holds the
/// admission lock. That is cheap because an owner is linked once per
/// identity, and an identity has usually written little or nothing before.
pub(crate) async fn enqueue_author_in_transaction(
    conn: &mut sqlx::PgConnection,
    community: CommunityId,
    author: &[u8],
) -> Result<()> {
    if !ENABLED.load(Ordering::Relaxed) {
        return Ok(());
    }
    crate::runtime::request_deadline::limit(conn).await?;
    sqlx::query(
        "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
         SELECT community_id, id, created_at FROM events \
         WHERE community_id = $1 AND pubkey = $2 AND kind = ANY($3) \
           AND deleted_at IS NULL",
    )
    .bind(community.as_uuid())
    .bind(author)
    .bind(SEARCHABLE_KINDS.as_slice())
    .execute(conn)
    .await?;
    Ok(())
}

/// The generic outbox (`crate::outbox`) kind of the job that queues every
/// live searchable message of one channel, a chunk per run. A change to
/// whether every reader reads a channel ([`SearchDocument::open`]) queues it
/// in the transaction that makes the change; [`ChannelRequeuer`] runs it.
pub const CHANNEL_REQUEUE_KIND: &str = "search.channel_requeue";

/// Events one [`CHANNEL_REQUEUE_KIND`] run reads, so one run's transaction
/// stays small however many messages the channel holds.
const CHANNEL_REQUEUE_CHUNK: i64 = 2_000;

/// Queue a [`CHANNEL_REQUEUE_KIND`] job for `channel` in `tx`, which changes
/// whether every reader reads it. The job starts from the channel's newest
/// event once `tx` commits, so the indexer reads every message's channel
/// state after this change. A job already running from an earlier change
/// keeps going; this one queues every message again from the start.
pub(crate) async fn enqueue_channel_in_transaction(
    tx: &mut CommunityTx,
    channel: Uuid,
) -> Result<()> {
    if !is_enabled() {
        return Ok(());
    }
    enqueue_channel_requeue(tx, channel, None).await
}

/// Where a [`CHANNEL_REQUEUE_KIND`] run starts: just past the last event the
/// run before it read, in the order newest first (`created_at` descending,
/// then `id` ascending). `None` starts at the channel's newest event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RequeueCursor {
    /// The event's `created_at`, in microseconds since the epoch.
    created_at: i64,
    /// The event id, as lowercase hex.
    id: String,
}

/// A [`CHANNEL_REQUEUE_KIND`] item's payload.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RequeuePayload {
    after: Option<RequeueCursor>,
}

async fn enqueue_channel_requeue(
    tx: &mut CommunityTx,
    channel: Uuid,
    continuation: Option<(Uuid, RequeueCursor)>,
) -> Result<()> {
    // Retries of the same job share a follow-up. A later visibility change
    // must continue even if an older job at the same cursor is still leased.
    let dedup_key = continuation
        .as_ref()
        .map(|(parent, cursor)| format!("{parent}:{}:{}", cursor.created_at, cursor.id));
    let after = continuation.map(|(_, cursor)| cursor);
    let payload = serde_json::to_value(RequeuePayload { after })
        .map_err(|error| crate::DbError::InvalidData(format!("requeue payload: {error}")))?;
    crate::outbox::enqueue_in_transaction(
        tx,
        &crate::outbox::NewOutboxItem {
            channel_id: Some(channel),
            kind: CHANNEL_REQUEUE_KIND,
            dedup_key: dedup_key.as_deref(),
            payload: &payload,
            // A dropped job would leave documents with a stale `open`, so a
            // failure only delays it, at the worker's capped backoff.
            max_attempts: i32::MAX,
            run_after: std::time::Duration::ZERO,
            expires_after: None,
        },
    )
    .await?;
    Ok(())
}

/// Runs [`CHANNEL_REQUEUE_KIND`] outbox items. Clone is cheap.
#[derive(Debug, Clone)]
pub struct ChannelRequeuer {
    pool: PgPool,
    chunk: i64,
}

impl crate::Db {
    /// A runner for [`CHANNEL_REQUEUE_KIND`] items.
    pub fn search_channel_requeuer(&self) -> ChannelRequeuer {
        ChannelRequeuer {
            pool: self.pool.clone(),
            chunk: CHANNEL_REQUEUE_CHUNK,
        }
    }
}

impl ChannelRequeuer {
    /// This runner reading `chunk` events per run. Tests use a small one.
    #[cfg(test)]
    pub(crate) fn with_chunk(mut self, chunk: i64) -> Self {
        self.chunk = chunk;
        self
    }

    /// Do one run of `item`: in one transaction, queue the live searchable
    /// events among the next chunk of the channel's events in
    /// `search_outbox`, and, when the chunk was full, queue the item that
    /// continues after it. Each run reads at most one chunk through
    /// `idx_events_community_channel_created`, and the cursor only moves
    /// on, so the chain ends. Safe to run twice: the indexer re-reads every
    /// queued event, so a duplicate row costs only a second write.
    ///
    /// An item that cannot be read is an [`crate::DbError::InvalidData`] that
    /// no retry will fix; any other error leaves the item to run again.
    pub async fn apply(&self, item: &crate::outbox::ClaimedItem) -> Result<()> {
        let invalid = |reason: String| crate::DbError::InvalidData(reason);
        if item.kind != CHANNEL_REQUEUE_KIND {
            return Err(invalid(format!(
                "not a {CHANNEL_REQUEUE_KIND} item: {}",
                item.kind
            )));
        }
        let channel = item
            .channel_id
            .ok_or_else(|| invalid(format!("a {CHANNEL_REQUEUE_KIND} item needs a channel")))?;
        let payload: RequeuePayload = serde_json::from_value(item.payload.clone())
            .map_err(|error| invalid(format!("{CHANNEL_REQUEUE_KIND} payload: {error}")))?;
        let after = payload
            .after
            .map(|cursor| -> Result<(DateTime<Utc>, Vec<u8>)> {
                let created_at = DateTime::<Utc>::from_timestamp_micros(cursor.created_at)
                    .ok_or_else(|| invalid(format!("cursor time {}", cursor.created_at)))?;
                let id = hex::decode(&cursor.id)
                    .map_err(|error| invalid(format!("cursor id: {error}")))?;
                Ok((created_at, id))
            })
            .transpose()?;

        let community = item.community;
        let mut tx = crate::begin_community_event_write_transaction(
            &self.pool,
            crate::WriteScope::Channel(community, channel),
            crate::observability::WriterOperation::Maintenance,
        )
        .await?;
        // Newest first, so the messages searched most get the new state
        // first. Deleted and unsearchable events count toward the chunk, so
        // a run reads at most `chunk` index entries whatever they hold.
        let page = "SELECT created_at, id, kind = ANY($3) AND deleted_at IS NULL \
                    FROM events WHERE community_id = $1 AND channel_id = $2";
        let order = "ORDER BY created_at DESC, id LIMIT $4";
        let sql = match after {
            None => format!("{page} {order}"),
            Some(_) => {
                format!("{page} AND created_at <= $5 AND (created_at < $5 OR id > $6) {order}")
            }
        };
        // scope-lint: manual: both forms read events WHERE community_id = $1 AND channel_id = $2
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(community.as_uuid())
            .bind(channel)
            .bind(SEARCHABLE_KINDS.as_slice())
            .bind(self.chunk);
        if let Some((created_at, id)) = after {
            query = query.bind(created_at).bind(id);
        }
        let rows: Vec<(DateTime<Utc>, Vec<u8>, bool)> = query.fetch_all(tx.conn()).await?;

        let (ids, created): (Vec<&[u8]>, Vec<DateTime<Utc>>) = rows
            .iter()
            .filter(|(_, _, searchable)| *searchable)
            .map(|(created_at, id, _)| (id.as_slice(), *created_at))
            .unzip();
        if !ids.is_empty() {
            sqlx::query(
                "INSERT INTO search_outbox (community_id, event_id, event_created_at) \
                 SELECT $1, k.id, k.created_at \
                 FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at)",
            )
            .bind(community.as_uuid())
            .bind(&ids)
            .bind(&created)
            .execute(tx.conn())
            .await?;
        }
        let full = i64::try_from(rows.len()).unwrap_or(i64::MAX) >= self.chunk;
        if let (true, Some((created_at, id, _))) = (full, rows.last()) {
            let cursor = RequeueCursor {
                created_at: created_at.timestamp_micros(),
                id: hex::encode(id),
            };
            enqueue_channel_requeue(&mut tx, channel, Some((item.id, cursor))).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

/// The current state of a queued event, as the index should hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchDocument {
    /// Event id.
    pub event_id: [u8; 32],
    /// Event kind.
    pub kind: i32,
    /// Author public key.
    pub pubkey: [u8; 32],
    /// Channel, for channel-scoped events.
    pub channel_id: Option<Uuid>,
    /// Signed creation time.
    pub created_at: DateTime<Utc>,
    /// Message text.
    pub content: String,
    /// The channel's type (`stream`, `forum`, `dm`, ...), when it has one.
    pub channel_type: Option<String>,
    /// The owner of the author, when the author is an agent. An owner is
    /// set once and never changes, so it stays true of every document the
    /// author wrote; [`enqueue_author_in_transaction`] queues them when it
    /// is set.
    pub author_owner: Option<[u8; 32]>,
    /// Root of the thread the event replies in, if it is a reply.
    pub thread_root: Option<[u8; 32]>,
    /// Hex public keys the event mentions.
    pub mentions: Vec<String>,
    /// Sorted, deduplicated content and attachment facets (`"code"`, `"file"`,
    /// `"image"`, `"link"`, `"video"`).
    pub has: Vec<String>,
    /// Whether the event's channel is one every reader of the community
    /// reads: a listed open channel of a legacy type, the open half of
    /// [`crate::channel_members::get_listed_open_channel_ids`]. False for a
    /// channel-less event. A change that flips it queues the channel's
    /// messages (see [`CHANNEL_REQUEUE_KIND`]).
    pub open: bool,
}

/// One claimed row in [`SearchOutboxBatch`].
struct ClaimedRow {
    id: Uuid,
    event_id: [u8; 32],
    event_created_at: DateTime<Utc>,
    generation: Option<i64>,
    /// When the row was queued, on the Postgres clock (`created_at`).
    queued_at: DateTime<Utc>,
    /// The transaction that last wrote the row (`xmin`, as text).
    xmin: String,
}

/// A message a batch indexes for the first time: its row is the one the
/// transaction that stored the message queued, untouched since.
///
/// The row and the event share their `xmin`, the transaction that wrote
/// both, which tells this row apart from every other kind: backfill and
/// rows the indexer re-queues are queued by later transactions, an edit or
/// an author's new owner queues an event stored earlier, and a row the indexer parks or narrows to one generation is
/// updated, which changes its `xmin`. A row left untouched for a retry, as
/// after a failed bulk write, is still new: its sample then covers the wait
/// for the retry, as a user's search would. A deletion's event is in
/// [`SearchOutboxBatch::removed`], never here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewMessage {
    /// Event id.
    pub event_id: [u8; 32],
    /// How long before the claim the transaction that stored the message
    /// started, on the Postgres clock (the row's `created_at`, which is that
    /// transaction's `now()`). Neither the signed `created_at` nor a relay's
    /// clock is involved.
    pub age_at_claim: std::time::Duration,
    /// When the claim read that age, on this process's monotonic clock.
    pub claimed: std::time::Instant,
}

impl NewMessage {
    /// How long ago the transaction that stored the message started.
    pub fn age(&self) -> std::time::Duration {
        self.age_at_claim + self.claimed.elapsed()
    }
}

/// Per-generation outcomes for a batch's events, passed to
/// [`SearchOutboxBatch::complete_for_generations`].
#[derive(Debug, Clone, Default)]
pub struct GenerationOutcome {
    /// The generation that was written.
    pub generation: i64,
    /// Events that failed transiently for this generation.
    pub retry: Vec<[u8; 32]>,
    /// Events this generation refused for good.
    pub park: Vec<[u8; 32]>,
}

/// Rows claimed for one community, with the current state of their events.
///
/// Holds an admitted transaction, so the community cannot be fenced for
/// deletion while the batch is being indexed. Dropping the batch without
/// [`SearchOutboxBatch::complete`] rolls back and leaves the rows queued.
#[must_use = "dropping a batch leaves its rows queued; call complete()"]
pub struct SearchOutboxBatch {
    tx: CommunityTx,
    /// Claimed rows and the events they name.
    rows: Vec<ClaimedRow>,
    /// Events to write to the index.
    pub documents: Vec<SearchDocument>,
    /// Queued events that are gone, deleted or not searchable: their
    /// documents must be removed from the index.
    pub removed: Vec<[u8; 32]>,
    /// The next value of the `search_index_version` sequence, read while
    /// the batch holds its partitions. A later batch of the same event can
    /// only be claimed once this one ends, so it reads a later state and,
    /// since the sequence does not repeat values while Postgres runs, a
    /// larger version: the index keeps the newest write by this external
    /// version, even when an older batch's request lands after it.
    pub version: i64,
    /// How long Postgres lets this batch's transaction sit idle before it
    /// ends the session (`idle_in_transaction_session_timeout`), if it does.
    /// The transaction is idle for the whole index write, so a write that
    /// outlasts this loses the batch: its rows stay queued and its
    /// partitions are free while the request may still be applied.
    pub idle_limit: Option<std::time::Duration>,
    /// Whether this batch was claimed from the parked lane (`parked_at IS NOT NULL`).
    parked: bool,
    /// The documents this batch writes for the first time; see [`NewMessage`].
    new_messages: Vec<NewMessage>,
}

impl SearchOutboxBatch {
    /// The documents this batch writes for the first time, in event order:
    /// messages whose row was queued by the transaction that stored them. A
    /// parked batch has none.
    pub fn new_messages(&self) -> &[NewMessage] {
        &self.new_messages
    }

    /// The community every row in the batch belongs to.
    pub fn community(&self) -> CommunityId {
        self.tx.community()
    }

    /// Whether this batch was claimed from the parked lane.
    pub fn is_parked(&self) -> bool {
        self.parked
    }

    /// Whether this batch has no documents to write or remove (for example,
    /// when a claim only dropped rows tagged with retired generations).
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty() && self.removed.is_empty()
    }

    /// Whether every claimed row in this batch targets `generation` (either
    /// untagged `NULL` or explicitly tagged with `generation`).
    pub fn all_target(&self, generation: i64) -> bool {
        self.rows
            .iter()
            .all(|row| row.generation.is_none() || row.generation == Some(generation))
    }

    /// The documents and removals in this batch that target `generation`:
    /// events with a `NULL` (all writable) row or a row tagged with
    /// `generation`.
    pub fn targets_for(&self, generation: i64) -> (Vec<SearchDocument>, Vec<[u8; 32]>) {
        let targeted: std::collections::BTreeSet<[u8; 32]> = self
            .rows
            .iter()
            .filter(|row| row.generation.is_none() || row.generation == Some(generation))
            .map(|row| row.event_id)
            .collect();
        let documents = self
            .documents
            .iter()
            .filter(|doc| targeted.contains(&doc.event_id))
            .cloned()
            .collect();
        let removed = self
            .removed
            .iter()
            .copied()
            .filter(|event| targeted.contains(event))
            .collect();
        (documents, removed)
    }

    /// Finish a batch with per-generation outcomes and commit:
    ///
    /// 1. **Re-read the writable set** (`state IN ('active', 'building')`)
    ///    inside this transaction. If a generation became writable since the
    ///    pass read its targets, any `NULL` row is narrowed to it instead of
    ///    being deleted.
    /// 2. **Split on divergence.** An event with unfinished generations keeps
    ///    one row per unfinished generation, narrowing claimed rows in place
    ///    and inserting a second row only when two generations end in
    ///    different unfinished states (e.g. one parked, one retried). When all
    ///    writable generations end in the same unfinished state for a `NULL`
    ///    row, one `NULL` row is kept. A tagged row (`generation = Some(g)`)
    ///    is never widened to `NULL`.
    /// 3. **Generation-aware parked cleanup.** A success (or re-park) in one
    ///    generation clears stale parked rows for that generation only; parked
    ///    `NULL` rows are cleared only when every writable generation
    ///    succeeded (or when every writable generation was re-parked into one
    ///    `NULL` row). After a split, a pre-existing parked `NULL` row for the
    ///    same event can briefly coexist with a narrowed row until the parked
    ///    retry clears it (counted twice in `buzz_search_outbox_parked` in the
    ///    meantime, which is harmless).
    ///
    /// Safe because this batch holds the partition advisory lock for every
    /// event it claimed, and new writes insert rows with `parked_at IS NULL`.
    pub async fn complete_for_generations(mut self, outcomes: &[GenerationOutcome]) -> Result<()> {
        if self.rows.is_empty() {
            return self.tx.commit().await;
        }
        let community = self.tx.community();
        let current_writable: Vec<i64> = sqlx::query_scalar(
            "SELECT generation FROM search_index_generations \
             WHERE state IN ('active', 'building') \
             ORDER BY generation",
        )
        .fetch_all(self.tx.conn())
        .await?;
        if current_writable.is_empty() {
            // Never delete claimed rows if no writable generation is recorded;
            // returning an error drops and rolls back the transaction.
            return Err(crate::DbError::InvalidData(
                "no writable search index generation recorded".into(),
            ));
        }

        let outcome_by_gen: std::collections::HashMap<i64, &GenerationOutcome> = outcomes
            .iter()
            .map(|outcome| (outcome.generation, outcome))
            .collect();

        let mut by_event: std::collections::BTreeMap<[u8; 32], Vec<&ClaimedRow>> =
            std::collections::BTreeMap::new();
        for row in &self.rows {
            by_event.entry(row.event_id).or_default().push(row);
        }

        let mut kept_row_ids: Vec<Uuid> = Vec::new();
        let mut update_ids: Vec<Uuid> = Vec::new();
        let mut update_gens: Vec<Option<i64>> = Vec::new();
        let mut update_parked: Vec<bool> = Vec::new();
        let mut insert_events: Vec<&[u8]> = Vec::new();
        let mut insert_created_at: Vec<DateTime<Utc>> = Vec::new();
        let mut insert_gens: Vec<Option<i64>> = Vec::new();
        let mut insert_parked: Vec<bool> = Vec::new();
        let mut delete_row_ids: Vec<Uuid> = Vec::new();
        let mut clear_null_parked_events: Vec<&[u8]> = Vec::new();
        let mut clear_gen_parked_events: Vec<&[u8]> = Vec::new();
        let mut clear_gen_parked_gens: Vec<i64> = Vec::new();

        for (event_id, event_rows) in &by_event {
            let has_null_row = event_rows.iter().any(|row| row.generation.is_none());
            let required_gens: Vec<i64> = if has_null_row {
                current_writable.clone()
            } else {
                let mut gens: Vec<i64> = event_rows
                    .iter()
                    .filter_map(|row| row.generation)
                    .filter(|generation| current_writable.contains(generation))
                    .collect();
                gens.sort_unstable();
                gens.dedup();
                gens
            };

            let mut done_gens: Vec<i64> = Vec::new();
            let mut retry_gens: Vec<i64> = Vec::new();
            let mut new_target_gens: Vec<i64> = Vec::new();
            let mut park_gens: Vec<i64> = Vec::new();

            for &generation in &required_gens {
                if let Some(outcome) = outcome_by_gen.get(&generation) {
                    if outcome.retry.contains(event_id) {
                        retry_gens.push(generation);
                    } else if outcome.park.contains(event_id) {
                        park_gens.push(generation);
                    } else {
                        done_gens.push(generation);
                    }
                } else {
                    // This generation became writable after the pass read its
                    // targets, so it has not seen this batch yet.
                    new_target_gens.push(generation);
                }
            }

            // Desired surviving rows: (generation, is_parked).
            let desired: Vec<(Option<i64>, bool)> = if retry_gens.is_empty()
                && new_target_gens.is_empty()
                && park_gens.is_empty()
            {
                Vec::new()
            } else if has_null_row && done_gens.is_empty() && park_gens.is_empty() && !self.parked {
                // Active batch where every writable generation needs an unparked retry.
                vec![(None, false)]
            } else if has_null_row
                && done_gens.is_empty()
                && park_gens.is_empty()
                && new_target_gens.is_empty()
                && self.parked
            {
                // Parked batch where every writable generation failed transiently.
                vec![(None, true)]
            } else if has_null_row
                && done_gens.is_empty()
                && retry_gens.is_empty()
                && new_target_gens.is_empty()
            {
                // Every writable generation rejected the document.
                vec![(None, true)]
            } else {
                let mut rows =
                    Vec::with_capacity(retry_gens.len() + new_target_gens.len() + park_gens.len());
                for &generation in &retry_gens {
                    rows.push((Some(generation), self.parked));
                }
                for &generation in &new_target_gens {
                    rows.push((Some(generation), false));
                }
                for &generation in &park_gens {
                    rows.push((Some(generation), true));
                }
                rows
            };

            for (idx, &(target_gen, target_parked)) in desired.iter().enumerate() {
                if let Some(row) = event_rows.get(idx) {
                    kept_row_ids.push(row.id);
                    if !target_parked && !self.parked && row.generation == target_gen {
                        // Already unparked with the exact right generation.
                        continue;
                    }
                    update_ids.push(row.id);
                    update_gens.push(target_gen);
                    update_parked.push(target_parked);
                } else {
                    insert_events.push(event_id.as_slice());
                    insert_created_at.push(event_rows[0].event_created_at);
                    insert_gens.push(target_gen);
                    insert_parked.push(target_parked);
                }
            }
            for row in event_rows.iter().skip(desired.len()) {
                delete_row_ids.push(row.id);
            }

            // Generation-aware parked cleanup.
            for &generation in done_gens.iter().chain(park_gens.iter()) {
                clear_gen_parked_events.push(event_id.as_slice());
                clear_gen_parked_gens.push(generation);
            }
            let all_writable_succeeded = done_gens.len() == current_writable.len();
            let all_writable_reparked_null = desired.len() == 1 && desired[0] == (None, true);
            if all_writable_succeeded || all_writable_reparked_null {
                clear_null_parked_events.push(event_id.as_slice());
            }
        }

        if !update_ids.is_empty() {
            sqlx::query(
                "UPDATE search_outbox o \
                 SET generation = u.generation, \
                     parked_at = CASE WHEN u.parked THEN now() ELSE NULL END \
                 FROM unnest($2::uuid[], $3::bigint[], $4::bool[]) AS u(id, generation, parked) \
                 WHERE o.community_id = $1 AND o.id = u.id",
            )
            .bind(community.as_uuid())
            .bind(&update_ids)
            .bind(&update_gens)
            .bind(&update_parked)
            .execute(self.tx.conn())
            .await?;
        }
        if !insert_events.is_empty() {
            let inserted_ids: Vec<Uuid> = sqlx::query_scalar(
                "INSERT INTO search_outbox \
                     (community_id, event_id, event_created_at, parked_at, generation) \
                 SELECT $1, i.event_id, i.event_created_at, \
                        CASE WHEN i.parked THEN now() ELSE NULL END, \
                        i.generation \
                 FROM unnest($2::bytea[], $3::timestamptz[], $4::bigint[], $5::bool[]) \
                   AS i(event_id, event_created_at, generation, parked) \
                 RETURNING id",
            )
            .bind(community.as_uuid())
            .bind(&insert_events)
            .bind(&insert_created_at)
            .bind(&insert_gens)
            .bind(&insert_parked)
            .fetch_all(self.tx.conn())
            .await?;
            kept_row_ids.extend(inserted_ids);
        }
        if !delete_row_ids.is_empty() {
            sqlx::query(
                "DELETE FROM search_outbox \
                 WHERE community_id = $1 AND id = ANY($2)",
            )
            .bind(community.as_uuid())
            .bind(&delete_row_ids)
            .execute(self.tx.conn())
            .await?;
        }
        if !clear_null_parked_events.is_empty() {
            sqlx::query(
                "DELETE FROM search_outbox \
                 WHERE community_id = $1 \
                   AND parked_at IS NOT NULL \
                   AND generation IS NULL \
                   AND event_id = ANY($2) \
                   AND NOT (id = ANY($3))",
            )
            .bind(community.as_uuid())
            .bind(&clear_null_parked_events)
            .bind(&kept_row_ids)
            .execute(self.tx.conn())
            .await?;
        }
        if !clear_gen_parked_events.is_empty() {
            sqlx::query(
                "DELETE FROM search_outbox o \
                 USING unnest($2::bytea[], $3::bigint[]) AS c(event_id, generation) \
                 WHERE o.community_id = $1 \
                   AND o.parked_at IS NOT NULL \
                   AND o.event_id = c.event_id \
                   AND o.generation = c.generation \
                   AND NOT (o.id = ANY($4))",
            )
            .bind(community.as_uuid())
            .bind(&clear_gen_parked_events)
            .bind(&clear_gen_parked_gens)
            .bind(&kept_row_ids)
            .execute(self.tx.conn())
            .await?;
        }
        self.tx.commit().await
    }
}

/// Completion shortcuts for tests that do not care which generation a row
/// targets. Production code completes through
/// [`SearchOutboxBatch::complete_for_generations`].
#[cfg(test)]
impl SearchOutboxBatch {
    /// Delete the claimed rows and commit. Call once the index holds the
    /// batch. Test-only: production code must use [`Self::complete_for_generations`]
    /// so outcomes are tied to the specific generations that were actually written.
    pub async fn complete(self) -> Result<()> {
        self.complete_with(&[], &[]).await
    }

    /// Finish a batch with uniform per-event outcomes across all currently
    /// writable generations and commit. Test-only.
    pub async fn complete_with(mut self, retry: &[[u8; 32]], park: &[[u8; 32]]) -> Result<()> {
        let current_writable: Vec<i64> = sqlx::query_scalar(
            "SELECT generation FROM search_index_generations \
             WHERE state IN ('active', 'building') \
             ORDER BY generation",
        )
        .fetch_all(self.tx.conn())
        .await?;
        if current_writable.is_empty() {
            return self.complete_without_generations(retry, park).await;
        }
        let outcomes: Vec<GenerationOutcome> = current_writable
            .into_iter()
            .map(|generation| GenerationOutcome {
                generation,
                retry: retry.to_vec(),
                park: park.to_vec(),
            })
            .collect();
        self.complete_for_generations(&outcomes).await
    }

    /// Completion for tests that exercise the outbox without recording any
    /// generation in `search_index_generations`.
    async fn complete_without_generations(
        mut self,
        retry: &[[u8; 32]],
        park: &[[u8; 32]],
    ) -> Result<()> {
        let community = self.tx.community();
        let mut done_rows: Vec<Uuid> = Vec::new();
        let mut park_rows: Vec<Uuid> = Vec::new();
        let mut parked_events = std::collections::BTreeSet::<[u8; 32]>::new();
        let mut settled_events = std::collections::BTreeSet::<[u8; 32]>::new();

        for row in &self.rows {
            let is_retry = retry.contains(&row.event_id);
            if is_retry && !self.parked {
                continue;
            }
            if is_retry || park.contains(&row.event_id) {
                if parked_events.insert(row.event_id) {
                    park_rows.push(row.id);
                } else {
                    done_rows.push(row.id);
                }
                settled_events.insert(row.event_id);
            } else {
                done_rows.push(row.id);
                settled_events.insert(row.event_id);
            }
        }

        if !park_rows.is_empty() {
            sqlx::query(
                "UPDATE search_outbox SET parked_at = now() \
                 WHERE community_id = $1 AND id = ANY($2)",
            )
            .bind(community.as_uuid())
            .bind(&park_rows)
            .execute(self.tx.conn())
            .await?;
        }
        if !done_rows.is_empty() || !settled_events.is_empty() {
            let settled: Vec<&[u8]> = settled_events.iter().map(|e| e.as_slice()).collect();
            sqlx::query(
                "DELETE FROM search_outbox \
                 WHERE community_id = $1 \
                   AND (id = ANY($2) \
                        OR (parked_at IS NOT NULL AND event_id = ANY($3) \
                            AND NOT (id = ANY($4))))",
            )
            .bind(community.as_uuid())
            .bind(&done_rows)
            .bind(&settled)
            .bind(&park_rows)
            .execute(self.tx.conn())
            .await?;
        }
        self.tx.commit().await
    }
}

/// Which lane of `search_outbox` a claim reads from.
enum ClaimMode {
    /// Active (unparked) rows, ordered by `created_at`, partitioned across
    /// `workers` concurrent workers.
    Active { workers: usize },
    /// Parked rows whose `parked_at` is at least `cooldown` old (evaluated by
    /// Postgres `now()`), ordered by `parked_at`.
    Parked { cooldown: std::time::Duration },
}

/// Maximum consecutive batches of retired/retiring rows dropped inside a
/// single [`claim_batch_inner`] call before returning an empty batch so the
/// caller can check its drain budget and lease.
const MAX_RETIRED_DROP_BATCHES: usize = 16;

/// Claim up to `limit` of the oldest queued rows of one community not in
/// `skip` and not being indexed by another worker, and read their events'
/// current state. The batch may take every free partition of the
/// community's queue head, so this suits a single worker; see
/// [`claim_batch_share`]. Test-only.
///
/// Returns `None` when no other active community has unclaimed rows.
#[cfg(any(test, feature = "test-support"))]
pub async fn claim_batch(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_share(pool, limit, skip, 1).await
}

/// [`claim_batch`] for one of `workers` workers, without a generation
/// filter; see [`SearchOutboxStore::claim_batch_share_for`] for how the
/// workers share a community. Test-only.
#[cfg(any(test, feature = "test-support"))]
pub async fn claim_batch_share(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    workers: usize,
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_inner(
        pool,
        limit,
        skip,
        ClaimMode::Active { workers },
        None,
        crate::observability::WriterOperation::Maintenance,
    )
    .await
}

/// [`SearchOutboxStore::claim_batch_share_for`] over a raw pool. Test-only.
#[cfg(test)]
pub async fn claim_batch_share_for(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    workers: usize,
    generations: &[i64],
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_inner(
        pool,
        limit,
        skip,
        ClaimMode::Active { workers },
        Some(generations),
        crate::observability::WriterOperation::Maintenance,
    )
    .await
}

fn generation_filter_sql(table_alias: &str, writable_param: Option<usize>) -> String {
    match writable_param {
        Some(param) => format!(
            "({table_alias}.generation IS NULL \
              OR {table_alias}.generation = ANY(${param}) \
              OR EXISTS ( \
                  SELECT 1 FROM search_index_generations g \
                  WHERE g.generation = {table_alias}.generation \
                    AND g.state IN ('retiring', 'retired') \
              ))"
        ),
        None => format!(
            "({table_alias}.generation IS NULL \
              OR EXISTS ( \
                  SELECT 1 FROM search_index_generations g \
                  WHERE g.generation = {table_alias}.generation \
              ))"
        ),
    }
}

async fn claim_batch_inner(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    mode: ClaimMode,
    known_writable: Option<&[i64]>,
    operation: crate::observability::WriterOperation,
) -> Result<Option<SearchOutboxBatch>> {
    let workers = match mode {
        ClaimMode::Active { workers } => i32::try_from(workers.max(1)).unwrap_or(CLAIM_PARTITIONS),
        ClaimMode::Parked { .. } => 1,
    };
    let share = (CLAIM_PARTITIONS + workers - 1) / workers;
    let cooldown_secs = match mode {
        ClaimMode::Active { .. } => None,
        ClaimMode::Parked { cooldown } => Some(cooldown.as_secs_f64()),
    };
    let (filter_sql, order_col) = match mode {
        ClaimMode::Active { .. } => ("o.parked_at IS NULL", "created_at"),
        ClaimMode::Parked { .. } => (
            "o.parked_at IS NOT NULL AND o.parked_at <= now() - make_interval(secs => $6)",
            "parked_at",
        ),
    };
    let candidate_gen_filter = generation_filter_sql(
        "o",
        known_writable.map(|_| if cooldown_secs.is_some() { 3 } else { 2 }),
    );
    let part_gen_filter = generation_filter_sql(
        "o",
        known_writable.map(|_| if cooldown_secs.is_some() { 7 } else { 6 }),
    );
    let claim_gen_filter = generation_filter_sql(
        "o",
        known_writable.map(|_| if cooldown_secs.is_some() { 6 } else { 5 }),
    );

    let mut refused: Vec<Uuid> = skip.iter().map(|community| *community.as_uuid()).collect();
    let mut candidate_attempts = 0usize;
    let mut retired_drop_batches = 0usize;
    while candidate_attempts < CLAIM_COMMUNITY_CANDIDATES {
        // scope-lint: fleet: picks the next community with queued rows
        let candidate_sql = match mode {
            ClaimMode::Active { .. } => format!(
                "SELECT o.community_id FROM search_outbox o \
                 JOIN communities c ON c.id = o.community_id \
                 WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
                   AND o.parked_at IS NULL \
                   AND o.community_id <> ALL($1) \
                   AND {candidate_gen_filter} \
                 ORDER BY o.created_at LIMIT 1"
            ),
            ClaimMode::Parked { .. } => format!(
                "SELECT o.community_id FROM search_outbox o \
                 JOIN communities c ON c.id = o.community_id \
                 WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
                   AND o.parked_at IS NOT NULL \
                   AND o.parked_at <= now() - make_interval(secs => $2) \
                   AND o.community_id <> ALL($1) \
                   AND {candidate_gen_filter} \
                 ORDER BY o.parked_at LIMIT 1"
            ),
        };
        let mut candidate_query =
            sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(candidate_sql)).bind(&refused);
        if let Some(secs) = cooldown_secs {
            candidate_query = candidate_query.bind(secs);
        }
        if let Some(writable) = known_writable {
            candidate_query = candidate_query.bind(writable);
        }
        let Some(id) = candidate_query.fetch_optional(pool).await? else {
            return Ok(None);
        };
        let community = CommunityId::from_uuid(id);
        let Some(mut tx) =
            crate::begin_community_sweep_transaction(pool, community, operation).await?
        else {
            refused.push(id);
            candidate_attempts += 1;
            continue;
        };
        // Lock up to `share` free partitions among those of the community's
        // oldest rows, so no other batch claims a row of their events until
        // this one completes. The shuffle is fenced with `OFFSET 0`, so the
        // lock call runs on shuffled partitions one at a time and stops at
        // the limit; flattened, the planner would lock every candidate before
        // sorting. The locks end with the batch's transaction.
        let head = limit.saturating_mul(2 * i64::from(workers));
        let windows: &[i64] = match mode {
            ClaimMode::Active { .. } => &[head, head.saturating_mul(16)],
            ClaimMode::Parked { .. } => &[head],
        };
        // scope-lint: manual: search_outbox WHERE o.community_id = $2; {filter_sql} and {part_gen_filter} only add AND terms
        let part_sql = format!(
            "SELECT p FROM ( \
                 SELECT p FROM ( \
                     SELECT DISTINCT get_byte(event_id, 0) % $3 AS p FROM ( \
                         SELECT o.event_id FROM search_outbox o \
                         WHERE o.community_id = $2 AND {filter_sql} \
                           AND {part_gen_filter} \
                         ORDER BY o.{order_col} LIMIT $5 \
                     ) head \
                 ) candidates ORDER BY random() OFFSET 0 \
             ) shuffled \
             WHERE pg_try_advisory_xact_lock($1, hashtext($2::text || '/' || p)) \
             LIMIT $4"
        );
        let mut partitions: Vec<i32> = Vec::new();
        for &window in windows {
            let mut q = sqlx::query_scalar::<_, i32>(sqlx::AssertSqlSafe(part_sql.clone()))
                .bind(CLAIM_LOCK_CLASS)
                .bind(id)
                .bind(CLAIM_PARTITIONS)
                .bind(share)
                .bind(window);
            if let Some(secs) = cooldown_secs {
                q = q.bind(secs);
            }
            if let Some(writable) = known_writable {
                q = q.bind(writable);
            }
            partitions = q.fetch_all(tx.conn()).await?;
            if !partitions.is_empty() {
                break;
            }
        }
        if partitions.is_empty() {
            refused.push(id);
            candidate_attempts += 1;
            continue;
        }
        let claim_sql = match mode {
            ClaimMode::Active { .. } => format!(
                "SELECT o.id, o.event_id, o.event_created_at, o.generation, \
                        o.created_at, o.xmin::text AS row_xmin \
                 FROM search_outbox o \
                 WHERE o.community_id = $1 AND o.parked_at IS NULL \
                   AND get_byte(o.event_id, 0) % $3 = ANY($4) \
                   AND {claim_gen_filter} \
                 ORDER BY o.created_at \
                 FOR UPDATE SKIP LOCKED \
                 LIMIT $2"
            ),
            ClaimMode::Parked { .. } => format!(
                "SELECT o.id, o.event_id, o.event_created_at, o.generation, \
                        o.created_at, o.xmin::text AS row_xmin \
                 FROM search_outbox o \
                 WHERE o.community_id = $1 AND o.parked_at IS NOT NULL \
                   AND o.parked_at <= now() - make_interval(secs => $5) \
                   AND get_byte(o.event_id, 0) % $3 = ANY($4) \
                   AND {claim_gen_filter} \
                 ORDER BY o.parked_at \
                 FOR UPDATE SKIP LOCKED \
                 LIMIT $2"
            ),
        };
        // scope-lint: manual: search_outbox WHERE o.community_id = $1; {claim_gen_filter} only adds AND terms
        let mut claim_query = sqlx::query(sqlx::AssertSqlSafe(claim_sql))
            .bind(community.as_uuid())
            .bind(limit)
            .bind(CLAIM_PARTITIONS)
            .bind(&partitions);
        if let Some(secs) = cooldown_secs {
            claim_query = claim_query.bind(secs);
        }
        if let Some(writable) = known_writable {
            claim_query = claim_query.bind(writable);
        }
        let rows = claim_query.fetch_all(tx.conn()).await?;
        if rows.is_empty() {
            // Other workers hold every partition with rows, or the rows
            // were completed since the candidate read.
            refused.push(id);
            candidate_attempts += 1;
            continue;
        }

        // Check tagged rows against search_index_generations: rows tagged with
        // a retiring or retired generation are deleted at claim without writing
        // to OpenSearch; rows tagged with an unknown generation are left alone.
        let mut tagged_gens: Vec<i64> = rows
            .iter()
            .filter_map(|row| row.try_get::<Option<i64>, _>("generation").ok().flatten())
            .collect();
        tagged_gens.sort_unstable();
        tagged_gens.dedup();
        let gen_states: std::collections::HashMap<i64, String> = if tagged_gens.is_empty() {
            std::collections::HashMap::new()
        } else {
            let state_rows: Vec<(i64, String)> = sqlx::query_as(
                "SELECT generation, state FROM search_index_generations \
                 WHERE generation = ANY($1)",
            )
            .bind(&tagged_gens)
            .fetch_all(tx.conn())
            .await?;
            state_rows.into_iter().collect()
        };

        let mut claimed = Vec::with_capacity(rows.len());
        let mut drop_ids: Vec<Uuid> = Vec::new();
        let mut queued = std::collections::BTreeMap::<[u8; 32], DateTime<Utc>>::new();
        for row in &rows {
            let row_id: Uuid = row.try_get("id")?;
            let event = bytes32(row.try_get("event_id")?)?;
            let event_created_at: DateTime<Utc> = row.try_get("event_created_at")?;
            let generation: Option<i64> = row.try_get("generation")?;
            if let Some(target_gen) = generation {
                match gen_states.get(&target_gen).map(String::as_str) {
                    Some("retiring" | "retired") => {
                        drop_ids.push(row_id);
                        continue;
                    }
                    Some("active" | "building")
                        if known_writable.is_none_or(|w| w.contains(&target_gen)) => {}
                    _ => {
                        // Generation unknown to this leader: leave the row alone.
                        continue;
                    }
                }
            }
            claimed.push(ClaimedRow {
                id: row_id,
                event_id: event,
                event_created_at,
                generation,
                queued_at: row.try_get("created_at")?,
                xmin: row.try_get("row_xmin")?,
            });
            queued.insert(event, event_created_at);
        }

        if !drop_ids.is_empty() {
            sqlx::query(
                "DELETE FROM search_outbox \
                 WHERE community_id = $1 AND id = ANY($2)",
            )
            .bind(community.as_uuid())
            .bind(&drop_ids)
            .execute(tx.conn())
            .await?;
        }

        if claimed.is_empty() {
            if !drop_ids.is_empty() {
                retired_drop_batches += 1;
                if retired_drop_batches < MAX_RETIRED_DROP_BATCHES {
                    tx.commit().await?;
                    continue;
                }
                return Ok(Some(SearchOutboxBatch {
                    tx,
                    rows: Vec::new(),
                    documents: Vec::new(),
                    removed: Vec::new(),
                    version: 0,
                    idle_limit: None,
                    parked: matches!(mode, ClaimMode::Parked { .. }),
                    new_messages: Vec::new(),
                }));
            }
            refused.push(id);
            candidate_attempts += 1;
            continue;
        }

        let read = read_documents_with_xmin(&mut tx, &queued).await?;
        let (version, idle_limit_ms, read_at): (i64, i64, DateTime<Utc>) = sqlx::query_as(
            "SELECT nextval('search_index_version'), \
                    (EXTRACT(EPOCH FROM current_setting('idle_in_transaction_session_timeout')::interval) \
                     * 1000)::bigint, \
                    clock_timestamp()",
        )
        .fetch_one(tx.conn())
        .await?;
        let read_instant = std::time::Instant::now();
        let idle_limit = u64::try_from(idle_limit_ms)
            .ok()
            .filter(|limit| *limit > 0)
            .map(std::time::Duration::from_millis);
        let mut documents = Vec::with_capacity(read.len());
        let mut event_xmins = std::collections::HashMap::with_capacity(read.len());
        for (document, xmin) in read {
            queued.remove(&document.event_id);
            event_xmins.insert(document.event_id, xmin);
            documents.push(document);
        }
        let removed = queued.into_keys().collect();
        let new_messages = new_messages(&claimed, &event_xmins, read_at, read_instant);
        return Ok(Some(SearchOutboxBatch {
            tx,
            rows: claimed,
            documents,
            removed,
            version,
            idle_limit,
            parked: matches!(mode, ClaimMode::Parked { .. }),
            new_messages,
        }));
    }
    Ok(None)
}

/// The claimed rows queued by the transaction that stored their event and
/// untouched since, whose event is written now (see [`NewMessage`]), in
/// event order. `event_xmins` holds the `xmin` of each event written;
/// `read_at` is the Postgres clock at the claim, read at `read_instant`.
fn new_messages(
    rows: &[ClaimedRow],
    event_xmins: &std::collections::HashMap<[u8; 32], String>,
    read_at: DateTime<Utc>,
    read_instant: std::time::Instant,
) -> Vec<NewMessage> {
    let mut found = std::collections::BTreeMap::new();
    for row in rows {
        if event_xmins.get(&row.event_id) == Some(&row.xmin) {
            found.insert(
                row.event_id,
                NewMessage {
                    event_id: row.event_id,
                    age_at_claim: (read_at - row.queued_at).to_std().unwrap_or_default(),
                    claimed: read_instant,
                },
            );
        }
    }
    found.into_values().collect()
}

/// Read the current state of each live, searchable queued event, with the
/// text of its latest live edit in place of its own, each with the `xmin`
/// of its event row, as text.
async fn read_documents_with_xmin(
    tx: &mut CommunityTx,
    queued: &std::collections::BTreeMap<[u8; 32], DateTime<Utc>>,
) -> Result<Vec<(SearchDocument, String)>> {
    let community = tx.community();
    let ids: Vec<&[u8]> = queued.keys().map(|id| id.as_slice()).collect();
    let created: Vec<DateTime<Utc>> = queued.values().copied().collect();
    // The (created_at, id) pair is the events key, so each lookup prunes to
    // one partition. The latest edit is the one clients show (see
    // `media::latest_message_edit_sql`), read through the partial
    // `idx_events_media_edit_target`, whose predicate needs the literal kind.
    // scope-lint: manual: every events, channels, users, thread_metadata join is on community_id = $1
    let sql = format!(
        "SELECT e.id, e.kind, e.pubkey, e.channel_id, e.created_at, e.xmin::text AS event_xmin, \
                COALESCE(edit.content, e.content) AS content, \
                COALESCE(edit.tags, e.tags) AS tags, \
                c.channel_type::text AS channel_type, \
                COALESCE({open}, false) AS open, \
                u.agent_owner_pubkey AS author_owner, \
                t.root_event_id, \
                ARRAY(SELECT m.pubkey_hex::text FROM event_mentions m \
                      WHERE m.community_id = e.community_id AND m.event_id = e.id \
                      ORDER BY m.pubkey_hex) AS mentions \
         FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at) \
         JOIN events e \
           ON e.community_id = $1 AND e.created_at = k.created_at AND e.id = k.id \
         LEFT JOIN LATERAL ( \
             SELECT ed.content, ed.tags FROM events ed \
             WHERE ed.community_id = e.community_id AND ed.channel_id = e.channel_id \
               AND ed.kind = {KIND_MESSAGE_EDIT} AND ed.deleted_at IS NULL \
               AND {target} = e.id \
             ORDER BY ed.created_at DESC, ed.id DESC LIMIT 1 \
         ) edit ON true \
         LEFT JOIN channels c ON c.community_id = e.community_id AND c.id = e.channel_id \
         LEFT JOIN users u ON u.community_id = e.community_id AND u.pubkey = e.pubkey \
         LEFT JOIN thread_metadata t \
           ON t.community_id = e.community_id \
          AND t.event_created_at = e.created_at AND t.event_id = e.id \
         WHERE e.deleted_at IS NULL AND e.kind = ANY($4)",
        target = crate::store::media::edit_target("ed"),
        open = crate::store::channel::open_to_every_reader_sql("c."),
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(community.as_uuid())
        .bind(&ids)
        .bind(&created)
        .bind(SEARCHABLE_KINDS.as_slice())
        .fetch_all(tx.conn())
        .await?;
    let mut documents = Vec::with_capacity(rows.len());
    for row in rows {
        let content: String = row.try_get("content")?;
        let tags: serde_json::Value = row.try_get("tags")?;
        let has = extract_has(&content, &tags);
        let document = SearchDocument {
            event_id: bytes32(row.try_get("id")?)?,
            kind: row.try_get("kind")?,
            pubkey: bytes32(row.try_get("pubkey")?)?,
            channel_id: crate::channel_from_db(row.try_get("channel_id")?),
            created_at: row.try_get("created_at")?,
            content,
            channel_type: row.try_get("channel_type")?,
            author_owner: row
                .try_get::<Option<Vec<u8>>, _>("author_owner")?
                .map(bytes32)
                .transpose()?,
            thread_root: row
                .try_get::<Option<Vec<u8>>, _>("root_event_id")?
                .map(bytes32)
                .transpose()?,
            mentions: row.try_get("mentions")?,
            has,
            open: row.try_get("open")?,
        };
        documents.push((document, row.try_get("event_xmin")?));
    }
    Ok(documents)
}

/// Active (unparked) queued rows, for lag checks and tests.
pub async fn depth(pool: &PgPool) -> Result<i64> {
    Ok(
        // scope-lint: fleet: queue depth across all communities
        sqlx::query_scalar("SELECT count(*) FROM search_outbox WHERE parked_at IS NULL")
            .fetch_one(pool)
            .await?,
    )
}

/// Parked rows waiting for a rate-limited retry, across all communities.
pub async fn parked_depth(pool: &PgPool) -> Result<i64> {
    Ok(
        // scope-lint: fleet: parked queue depth across all communities
        sqlx::query_scalar("SELECT count(*) FROM search_outbox WHERE parked_at IS NOT NULL")
            .fetch_one(pool)
            .await?,
    )
}

/// Parked row count for each active community that currently has parked rows.
/// Scans only the partial `search_outbox_parked_queue` index.
pub async fn parked_counts(pool: &PgPool) -> Result<Vec<(CommunityId, u64)>> {
    // scope-lint: fleet: parked rows per community, across all communities
    let rows: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT o.community_id, count(*) \
         FROM search_outbox o \
         JOIN communities c ON c.id = o.community_id \
         WHERE o.parked_at IS NOT NULL \
           AND c.deletion_state = 'active' AND c.deleted_at IS NULL \
         GROUP BY o.community_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, count)| {
            (
                CommunityId::from_uuid(id),
                u64::try_from(count).unwrap_or(0),
            )
        })
        .collect())
}

/// One reading of the active (unparked) queue, from
/// [`SearchOutboxStore::stats`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutboxStats {
    /// Queued rows, at most the cap passed to [`SearchOutboxStore::stats`].
    pub depth: i64,
    /// Age of the oldest queued row; zero when the queue is empty.
    pub lag: std::time::Duration,
}

/// Outbox readiness snapshot for promoting a `building` generation, from
/// [`SearchOutboxStore::promote_readiness`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromoteOutboxStatus {
    /// Unparked outbox rows tagged with the `building` generation, across
    /// active communities.
    pub building_queued: i64,
    /// Parked outbox rows tagged with the `building` generation, across
    /// active communities. Parked `NULL` rows from before `start` are excluded
    /// (the parked retry narrows them per generation).
    pub building_parked: i64,
    /// Age of the oldest unparked `NULL`-generation row across active
    /// communities, on the Postgres clock, or `None` if there are none.
    pub oldest_null_lag: Option<std::time::Duration>,
}

/// The search indexer's handle to the queue and its backfill, over the
/// writer pool. Clone is cheap.
#[derive(Debug, Clone)]
pub struct SearchOutboxStore {
    pool: PgPool,
    /// The pool and operation its checkouts are counted under: the serving
    /// writer's maintenance, or the search indexer pool's.
    operation: crate::observability::WriterOperation,
}

impl crate::Db {
    /// The search outbox and backfill, for the search indexer.
    pub fn search_outbox_store(&self) -> SearchOutboxStore {
        SearchOutboxStore {
            pool: self.pool.clone(),
            operation: crate::observability::WriterOperation::Maintenance,
        }
    }
}

/// The search indexer's own writer pool, so its claim transactions, which
/// stay open for a whole OpenSearch bulk request, never take connections
/// that serving writes need. Clone is cheap.
///
/// It opens no connection until the indexer first uses it, keeps no warm
/// floor (`min_connections` 0), so idle connections close once the pool's
/// reaper finds them past their max lifetime or idle timeout, and allows
/// `workers + 2`: one per drain worker, one for the lease holder's queries
/// between drains (generation reads, backfill, parked retries and gauges),
/// and one for the outbox depth sampler. Only the lease holder uses it, so
/// on every other relay it stays empty.
#[derive(Debug, Clone)]
pub struct SearchIndexerPool {
    pub(crate) pool: PgPool,
    workers: usize,
}

impl SearchIndexerPool {
    /// Create the pool for `workers` (at least one) drain workers, without
    /// connecting. An indexer given this pool runs that many workers, so the
    /// pool and the workers are sized from one number. It gets the same
    /// session timeouts and isolation checks as every writer pool (see
    /// `Db::connect_writer_pool`), which the indexer relies on to size each
    /// bulk request. `config`'s reader URL and pool sizes are not used.
    /// Fails only if the database URL is invalid.
    pub fn connect(config: &crate::DbConfig, workers: usize) -> Result<Self> {
        let workers = workers.max(1);
        let config = crate::DbConfig {
            read_database_url: None,
            max_connections: u32::try_from(workers).unwrap_or(u32::MAX).saturating_add(2),
            min_connections: 0,
            writer_pool_role: crate::DbPoolRole::SearchIndexer,
            ..config.clone()
        };
        Ok(Self {
            pool: crate::Db::connect_lazy_writer_pool(&config)?,
            workers,
        })
    }

    /// The drain workers this pool was sized for.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// The search outbox and backfill over this pool.
    pub fn search_outbox_store(&self) -> SearchOutboxStore {
        SearchOutboxStore {
            pool: self.pool.clone(),
            operation: crate::observability::WriterOperation::SearchIndexerMaintenance,
        }
    }

    /// Pool utilisation, for the relay's pool metrics.
    pub fn pool_stats(&self) -> crate::DbPoolStats {
        crate::DbPoolStats::from_pool(&self.pool)
    }
}

impl SearchOutboxStore {
    /// [`claim_batch_share`] through this store. Test-only.
    #[cfg(test)]
    pub async fn claim_batch_share(
        &self,
        limit: i64,
        skip: &[CommunityId],
        workers: usize,
    ) -> Result<Option<SearchOutboxBatch>> {
        claim_batch_inner(
            &self.pool,
            limit,
            skip,
            ClaimMode::Active { workers },
            None,
            self.operation,
        )
        .await
    }

    /// Claim up to `limit` of the oldest queued rows of one community not in
    /// `skip` and not being indexed by another worker, and read their
    /// events' current state, for one of `workers` workers: the batch locks
    /// at most `ceil(64 / workers)` of the community's partitions, picked at
    /// random among the free ones holding its oldest rows, and claims only
    /// their rows, so the other workers can index the same community at the
    /// same time. Every row of one event is in one partition, and the
    /// partition stays locked until the batch completes, so no two batches
    /// in flight hold rows of the same event.
    ///
    /// The claim is scoped to the leader's known writable `generations`.
    /// Rows tagged with a `retiring` or `retired` generation are deleted at
    /// claim; rows tagged with a generation not in `generations` and not
    /// `retiring` or `retired` are left alone.
    ///
    /// Returns `None` when no other active community has unclaimed rows.
    pub async fn claim_batch_share_for(
        &self,
        limit: i64,
        skip: &[CommunityId],
        workers: usize,
        generations: &[i64],
    ) -> Result<Option<SearchOutboxBatch>> {
        claim_batch_inner(
            &self.pool,
            limit,
            skip,
            ClaimMode::Active { workers },
            Some(generations),
            self.operation,
        )
        .await
    }

    /// Claim up to `limit` parked rows of one active community whose
    /// `parked_at` is at least `cooldown` old (measured by Postgres `now()`),
    /// oldest parked first, and re-read their events' current state from
    /// Postgres, scoped to the leader's known writable `generations` as in
    /// [`Self::claim_batch_share_for`].
    ///
    /// Uses the same partition advisory locks as
    /// [`Self::claim_batch_share_for`] so a parked retry never overlaps with
    /// a live batch for the same event.
    pub async fn claim_parked_batch_for(
        &self,
        limit: i64,
        cooldown: std::time::Duration,
        skip: &[CommunityId],
        generations: &[i64],
    ) -> Result<Option<SearchOutboxBatch>> {
        claim_batch_inner(
            &self.pool,
            limit,
            skip,
            ClaimMode::Parked { cooldown },
            Some(generations),
            self.operation,
        )
        .await
    }

    /// See [`parked_counts`].
    pub async fn parked_counts(&self) -> Result<Vec<(CommunityId, u64)>> {
        parked_counts(&self.pool).await
    }

    /// The active queue's depth, counted up to `depth_cap` rows so a long
    /// outage cannot make the count itself slow, and the age of its oldest
    /// row, read through the queue's `created_at` index.
    pub async fn stats(&self, depth_cap: i64) -> Result<OutboxStats> {
        // scope-lint: fleet: queue depth and lag across all communities
        let (depth, lag_seconds): (i64, Option<f64>) = sqlx::query_as(
            "SELECT \
                 (SELECT count(*) FROM (SELECT 1 FROM search_outbox WHERE parked_at IS NULL LIMIT $1) AS capped), \
                 (SELECT EXTRACT(EPOCH FROM now() - min(created_at))::float8 FROM search_outbox WHERE parked_at IS NULL)",
        )
        .bind(depth_cap)
        .fetch_one(&self.pool)
        .await?;
        Ok(OutboxStats {
            depth,
            lag: std::time::Duration::from_secs_f64(lag_seconds.unwrap_or(0.0).max(0.0)),
        })
    }

    /// Read the outbox state needed by the blue/green `promote` guards for
    /// `building_generation`: unparked and parked rows tagged with that
    /// generation (via the partial `search_outbox_generation` index), plus the
    /// age of the oldest unparked `NULL`-generation row, across active
    /// communities.
    pub async fn promote_readiness(&self, building_generation: i64) -> Result<PromoteOutboxStatus> {
        // scope-lint: fleet: promote checks outbox readiness across all active communities
        let (building_queued, building_parked, oldest_null_lag_ms): (i64, i64, Option<i64>) =
            sqlx::query_as(
                "SELECT \
                     (SELECT count(*) FROM search_outbox o \
                      JOIN communities c ON c.id = o.community_id \
                      WHERE o.generation = $1 AND o.parked_at IS NULL \
                        AND c.deletion_state = 'active' AND c.deleted_at IS NULL), \
                     (SELECT count(*) FROM search_outbox o \
                      JOIN communities c ON c.id = o.community_id \
                      WHERE o.generation = $1 AND o.parked_at IS NOT NULL \
                        AND c.deletion_state = 'active' AND c.deleted_at IS NULL), \
                     (SELECT (EXTRACT(EPOCH FROM now() - min(o.created_at)) * 1000)::bigint \
                      FROM search_outbox o \
                      JOIN communities c ON c.id = o.community_id \
                      WHERE o.generation IS NULL AND o.parked_at IS NULL \
                        AND c.deletion_state = 'active' AND c.deleted_at IS NULL)",
            )
            .bind(building_generation)
            .fetch_one(&self.pool)
            .await?;
        Ok(PromoteOutboxStatus {
            building_queued,
            building_parked,
            oldest_null_lag: oldest_null_lag_ms
                .map(|ms| std::time::Duration::from_millis(u64::try_from(ms).unwrap_or_default())),
        })
    }

    /// Count unparked outbox rows tagged for `generation` across active
    /// communities, using the partial `search_outbox_generation` index.
    pub async fn generation_queued_count(&self, generation: i64) -> Result<i64> {
        // scope-lint: fleet: indexer gauge reports stalled-build backlog across all active communities
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM search_outbox o \
             JOIN communities c ON c.id = o.community_id \
             WHERE o.generation = $1 AND o.parked_at IS NULL \
               AND c.deletion_state = 'active' AND c.deleted_at IS NULL",
        )
        .bind(generation)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// See [`crate::search_backfill::outbox_below`].
    pub async fn backfill_outbox_below(&self, bound: i64) -> Result<bool> {
        crate::search_backfill::outbox_below(&self.pool, bound).await
    }

    /// See [`crate::search_backfill::step`].
    pub async fn backfill_step(
        &self,
        limit: i64,
        skip: &[CommunityId],
        generation: i64,
    ) -> Result<Option<crate::search_backfill::BackfillStep>> {
        crate::search_backfill::step_counted_as(&self.pool, limit, skip, generation, self.operation)
            .await
    }

    /// See [`crate::search_backfill::remaining`].
    pub async fn backfill_remaining(&self, generation: i64) -> Result<u64> {
        crate::search_backfill::remaining(&self.pool, generation).await
    }

    /// See [`crate::search_backfill::reset`].
    pub async fn backfill_reset(&self) -> Result<u64> {
        crate::search_backfill::reset(&self.pool).await
    }
}

fn bytes32(bytes: Vec<u8>) -> Result<[u8; 32]> {
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| crate::DbError::InvalidData(format!("expected 32 bytes, got {}", bytes.len())))
}

/// Extract sorted, deduplicated content and attachment facets (`"code"`,
/// `"file"`, `"image"`, `"link"`, `"video"`) from a message's effective
/// `content` and `tags` JSON array.
pub fn extract_has(content: &str, tags: &serde_json::Value) -> Vec<String> {
    let mut has_image = false;
    let mut has_video = false;
    let mut has_file = false;
    let mut imeta_urls: std::collections::HashSet<&str> = std::collections::HashSet::new();

    if let Some(tag_list) = tags.as_array() {
        for tag in tag_list {
            let Some(parts) = tag.as_array() else {
                continue;
            };
            if parts.first().and_then(serde_json::Value::as_str) != Some("imeta") {
                continue;
            }
            let mut mime: Option<&str> = None;
            for entry in parts.iter().skip(1) {
                let Some(field) = entry.as_str() else {
                    continue;
                };
                let Some((key, value)) = field.split_once(' ') else {
                    continue;
                };
                match key {
                    "url" if !value.is_empty() => {
                        imeta_urls.insert(value);
                    }
                    "m" if !value.is_empty() => {
                        mime = Some(value);
                    }
                    _ => {}
                }
            }
            match mime.map(str::as_bytes) {
                Some(m)
                    if m.get(..6)
                        .is_some_and(|p| p.eq_ignore_ascii_case(b"image/")) =>
                {
                    has_image = true;
                }
                Some(m)
                    if m.get(..6)
                        .is_some_and(|p| p.eq_ignore_ascii_case(b"video/")) =>
                {
                    has_video = true;
                }
                _ => {
                    has_file = true;
                }
            }
        }
    }

    let (has_code, has_link) = scan_content_for_code_and_links(content, &imeta_urls);

    // Push in alphabetical order so the result is always sorted and deduplicated.
    let mut facets = Vec::new();
    if has_code {
        facets.push("code".to_string());
    }
    if has_file {
        facets.push("file".to_string());
    }
    if has_image {
        facets.push("image".to_string());
    }
    if has_link {
        facets.push("link".to_string());
    }
    if has_video {
        facets.push("video".to_string());
    }
    facets
}

/// Scan `content` line by line for fenced code blocks (`"code"`) and, outside
/// fenced/inline code and markdown images (`![...](...)`), for links (`"link"`).
fn scan_content_for_code_and_links(
    content: &str,
    imeta_urls: &std::collections::HashSet<&str>,
) -> (bool, bool) {
    let mut has_code = false;
    let mut has_link = false;
    let mut open_fence: Option<(u8, usize)> = None;

    for line in content.lines() {
        let trimmed = line.trim_start();
        if let Some((fence_byte, open_len)) = open_fence {
            if is_closing_fence(trimmed, fence_byte, open_len) {
                open_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(trimmed) {
            has_code = true;
            open_fence = Some(fence);
            continue;
        }
        if !has_link {
            let cleaned = strip_inline_code_and_markdown_images(line);
            if contains_link(&cleaned, imeta_urls) {
                has_link = true;
            }
        }
    }

    (has_code, has_link)
}

/// Parse a CommonMark opening code fence (` ``` ` or `~~~`) at the start of a
/// trimmed line. Backtick info strings may not contain backticks (so single-line
/// `` ```inline``` `` is not treated as a fenced code block).
fn parse_opening_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    if first == b'`' && rest.contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fence_byte: u8, open_len: usize) -> bool {
    let count = trimmed.bytes().take_while(|&b| b == fence_byte).count();
    count >= open_len && trimmed[count..].trim().is_empty()
}

/// Remove inline code spans (`` `...` ``) and markdown image syntax
/// (`![alt](url)`) from a single line outside fenced code blocks.
fn strip_inline_code_and_markdown_images(line: &str) -> String {
    let bytes = line.as_bytes();
    // Pre-index the last start position of each backtick run length so an
    // unmatched run is skipped in O(1) instead of rescanning to EOL.
    let last_backtick_run = if bytes.contains(&b'`') {
        let mut last = std::collections::HashMap::<usize, usize>::new();
        let mut j = 0;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                last.insert(run, j);
                j += run;
            } else {
                j += 1;
            }
        }
        Some(last)
    } else {
        None
    };

    // Pre-match unescaped `(` -> byte index right after its matching `)` so
    // malformed `![a](![b](...` sequences never rescan to EOL.
    let close_paren = if line.contains("![") {
        let mut map = std::collections::HashMap::<usize, usize>::new();
        let mut stack = Vec::<usize>::new();
        let mut j = 0;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if j + 1 < bytes.len() => j += 2,
                b'(' => {
                    stack.push(j);
                    j += 1;
                }
                b')' => {
                    if let Some(open) = stack.pop() {
                        map.insert(open, j + 1);
                    }
                    j += 1;
                }
                _ => j += 1,
            }
        }
        Some(map)
    } else {
        None
    };

    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    // Lower bound on `i` before we will attempt another `![...](...)` scan:
    // if scanning from `i + 2` stopped at `j` (either no `]` or no valid
    // `](...)`), every `![` in `(i..=j)` would hit the same `j` and fail.
    let mut next_image_retry = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let has_closer = last_backtick_run
                .as_ref()
                .and_then(|m| m.get(&run))
                .is_some_and(|&last| last > i);
            if has_closer {
                if let Some(end) = find_closing_backticks(bytes, i + run, run) {
                    out.push(' ');
                    i = end;
                    continue;
                }
            }
            out.push_str(&line[i..i + run]);
            i += run;
            continue;
        }
        if i >= next_image_retry && bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some(close_paren) = close_paren.as_ref() {
                match find_unescaped_close_bracket(bytes, i + 2) {
                    None => {
                        // No `]` exists anywhere in `bytes[i + 2..]`.
                        next_image_retry = bytes.len();
                    }
                    Some(bracket) => {
                        if bytes.get(bracket + 1) == Some(&b'(') {
                            if let Some(&end) = close_paren.get(&(bracket + 1)) {
                                out.push(' ');
                                i = end;
                                continue;
                            }
                        }
                        next_image_retry = bracket + 1;
                    }
                }
            }
        }
        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Find the byte index right after a matching closing run of exactly `run`
/// backticks starting at or after `start`.
fn find_closing_backticks(bytes: &[u8], start: usize, run: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if count == run {
                return Some(i + count);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

/// Find the byte index of the first unescaped `]` at or after `start`.
fn find_unescaped_close_bracket(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn contains_link(text: &str, imeta_urls: &std::collections::HashSet<&str>) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Match on bytes: `i` can sit inside a multi-byte character, where
        // slicing `text` would panic. A match starts on an ASCII byte, so
        // `text[i..]` below is always on a character boundary.
        let starts_with = |scheme: &[u8]| {
            bytes[i..]
                .get(..scheme.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(scheme))
        };
        let scheme_len = if starts_with(b"https://") {
            8
        } else if starts_with(b"http://") || starts_with(b"buzz://") {
            7
        } else {
            i += 1;
            continue;
        };
        let rest = &text[i..];

        // Require a non-alphanumeric boundary before the scheme so words like
        // `foohttps://bar` are not misclassified.
        if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }

        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | ']' | '>' | '"' | '\'' | '`'))
            .unwrap_or(rest.len());
        let raw_url = &rest[..end];
        let url = raw_url.trim_end_matches(['.', ',', ';', ':', '!']);

        if rest[..scheme_len].eq_ignore_ascii_case("buzz://") {
            if is_allowed_buzz_link(url) {
                return true;
            }
        } else if has_valid_http_host(&url[scheme_len..])
            && !imeta_urls.contains(url)
            && !is_buzz_media_url(url)
        {
            return true;
        }

        i += end.max(scheme_len);
    }
    false
}

/// Only `buzz://message?...` and `buzz://repo?...` cross-links count as links.
/// All other `buzz://` schemes (notably `buzz://channel/...` and
/// `buzz://profile/...`) are excluded because `#channel` and `@user` mentions
/// serialize as those links in the rich composer and would otherwise
/// false-positive `has:link` on every mention.
fn is_allowed_buzz_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower
        .strip_prefix("buzz://message?")
        .or_else(|| lower.strip_prefix("buzz://repo?"))
        .is_some_and(|rest| !rest.is_empty())
}

fn has_valid_http_host(after_scheme: &str) -> bool {
    let host = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && host.bytes().any(|b| b.is_ascii_alphanumeric())
}

/// Whether `url` is a Buzz `/media/<64-hex>.<ext>` attachment (or thumbnail)
/// URL, which should not count as an external `has:link`.
fn is_buzz_media_url(url: &str) -> bool {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let Some(idx) = without_query.find("/media/") else {
        return false;
    };
    let after_media = &without_query[idx + 7..];
    let bytes = after_media.as_bytes();
    bytes.len() >= 66
        && bytes[..64].iter().all(u8::is_ascii_hexdigit)
        && bytes[64] == b'.'
        && bytes[65].is_ascii_alphanumeric()
        && !after_media[65..].contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Replacing a replaceable or addressable event soft-deletes its previous
    /// version without queuing a row. That is correct only while no such kind
    /// is searchable or a message edit; adding one needs the replacement paths
    /// to queue the superseded version too.
    #[test]
    fn searchable_kinds_are_regular_events() {
        for kind in SEARCHABLE_KINDS.into_iter().chain([KIND_MESSAGE_EDIT]) {
            let nostr_kind = nostr::Kind::from(kind as u16);
            assert!(
                !nostr_kind.is_replaceable()
                    && !nostr_kind.is_addressable()
                    && !nostr_kind.is_ephemeral(),
                "kind {kind} is replaceable, addressable or ephemeral"
            );
        }
    }

    #[test]
    fn extract_has_imeta_mime_classification() {
        let hash = "a".repeat(64);
        let img_url = format!("https://relay.example.org/media/{hash}.png");
        let vid_url = format!("https://relay.example.org/media/{hash}.mp4");
        let pdf_url = format!("https://relay.example.org/media/{hash}.pdf");

        let img_tags = json!([["imeta", format!("url {img_url}"), "m image/png"]]);
        assert_eq!(extract_has(&img_url, &img_tags), vec!["image"]);

        let vid_tags = json!([["imeta", format!("url {vid_url}"), "m video/mp4"]]);
        assert_eq!(extract_has(&vid_url, &vid_tags), vec!["video"]);

        let file_tags = json!([["imeta", format!("url {pdf_url}"), "m application/pdf"]]);
        assert_eq!(extract_has(&pdf_url, &file_tags), vec!["file"]);

        let mixed = json!([
            ["imeta", format!("url {img_url}"), "m image/webp"],
            ["imeta", format!("url {vid_url}"), "m video/mp4"],
            ["imeta", format!("url {pdf_url}"), "m text/csv"],
        ]);
        assert_eq!(
            extract_has("attached all three", &mixed),
            vec!["file", "image", "video"]
        );

        // Non-ASCII MIME types where byte 6 falls inside a multi-byte UTF-8
        // character must not panic and must fall back to `file`.
        let non_ascii = json!([
            ["imeta", "url https://cdn.example/a", "m text/é"],
            ["imeta", "url https://cdn.example/b", "m ééé/bin"],
        ]);
        assert_eq!(extract_has("", &non_ascii), vec!["file"]);
    }

    #[test]
    fn extract_has_excludes_media_urls_from_links() {
        let hash = "0123456789abcdef".repeat(4);
        let media_url = format!("https://relay.example.org/media/{hash}.png");
        let thumb_url = format!("https://relay.example.org/media/{hash}.thumb.webp");

        // Even without matching imeta tags, `/media/<64-hex>.<ext>` is excluded.
        assert!(extract_has(&media_url, &json!([])).is_empty());
        assert!(extract_has(&thumb_url, &json!([])).is_empty());

        // An imeta URL on any custom path is also excluded.
        let custom_url = "https://cdn.example.org/uploads/photo.jpg";
        let tags = json!([["imeta", format!("url {custom_url}"), "m image/jpeg"]]);
        assert_eq!(extract_has(custom_url, &tags), vec!["image"]);

        // An external link alongside a media URL still counts as `link`.
        let content = format!("{media_url}\nSee https://example.org/docs for details.");
        let tags = json!([["imeta", format!("url {media_url}"), "m image/png"]]);
        assert_eq!(extract_has(&content, &tags), vec!["image", "link"]);
    }

    #[test]
    fn extract_has_buzz_cross_links_and_exclusions() {
        let msg_link = "See buzz://message?channel=11111111-1111-1111-1111-111111111111&id=abcd";
        assert_eq!(extract_has(msg_link, &json!([])), vec!["link"]);

        let repo_link = "Check buzz://repo?owner=deadbeef&d=demo";
        assert_eq!(extract_has(repo_link, &json!([])), vec!["link"]);

        // `#channel` and `@user` rich-composer mentions must NOT count as links.
        let mentions = "Ping [@alice](buzz://profile/npub1abc) in [#general](buzz://channel/1111)";
        assert!(extract_has(mentions, &json!([])).is_empty());

        // Bare prefixes without query parameters are not links.
        assert!(extract_has("buzz://message? buzz://repo? https://", &json!([])).is_empty());
    }

    #[test]
    fn extract_has_code_blocks_and_code_link_exclusions() {
        // Fenced backtick block with URL inside -> `code` only, not `link`.
        let fenced = "Try this:\n```bash\ncurl https://example.org/api\n```";
        assert_eq!(extract_has(fenced, &json!([])), vec!["code"]);

        // Fenced tilde block -> `code`.
        let tilde = "~~~\nlet x = 1;\n~~~";
        assert_eq!(extract_has(tilde, &json!([])), vec!["code"]);

        // Inline code URL -> neither `code` nor `link`.
        let inline = "Run `curl https://example.org/api` locally";
        assert!(extract_has(inline, &json!([])).is_empty());

        // Single-line triple-backtick inline code -> not a fenced block.
        let inline_triple = "Use ```https://example.org``` here";
        assert!(extract_has(inline_triple, &json!([])).is_empty());

        // Markdown image syntax -> not `link`.
        let md_image = "Diagram: ![arch](https://example.org/arch.png)";
        assert!(extract_has(md_image, &json!([])).is_empty());

        // Markdown link syntax -> `link`.
        let md_link = "Read [the guide](https://example.org/guide) please";
        assert_eq!(extract_has(md_link, &json!([])), vec!["link"]);

        // Fenced code AND external link outside the fence -> both `code` and `link`.
        let both = "Docs: https://example.org\n```rust\nfn main() {}\n```";
        assert_eq!(extract_has(both, &json!([])), vec!["code", "link"]);

        // Non-ASCII text before, around and inside links is scanned without
        // slicing through a multi-byte character.
        assert!(extract_has("café 🎉 naïve 日本語", &json!([])).is_empty());
        let unicode_link = "Voilà 🎉 https://example.org/café";
        assert_eq!(extract_has(unicode_link, &json!([])), vec!["link"]);
    }

    #[test]
    fn extract_has_is_linear_on_malformed_markdown_and_backticks() {
        // 256 KiB of unclosed `![` markers must complete in milliseconds, not seconds.
        let unclosed_brackets = "![".repeat(128 * 1024);
        assert!(extract_has(&unclosed_brackets, &json!([])).is_empty());

        // Repeated unclosed `![a](` followed by a valid markdown image (still not a link).
        let mut unclosed_parens = "![a](".repeat(32 * 1024);
        unclosed_parens.push_str(" ![ok](https://example.org/pic.png)");
        assert!(extract_has(&unclosed_parens, &json!([])).is_empty());

        // Malformed `![` followed by a real external link still detects `link`.
        let malformed_then_link = format!("{} https://example.org/docs", "![".repeat(32 * 1024));
        assert_eq!(extract_has(&malformed_then_link, &json!([])), vec!["link"]);

        // Many unmatched backtick runs of distinct lengths stay linear.
        let mut backticks = String::new();
        for n in 1..=400 {
            for _ in 0..n {
                backticks.push('`');
            }
            backticks.push('a');
        }
        assert!(extract_has(&backticks, &json!([])).is_empty());
    }
}
