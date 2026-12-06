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
                AND to_regclass('public.search_index_version') IS NOT NULL \
                AND to_regclass('public.search_index_generations') IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    if !exists {
        return Err(crate::DbError::InvalidData(
            "the search_outbox table (with parked_at), search_index_version sequence or \
             search_index_generations table is missing; run migrations before enabling \
             search indexing"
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
    rows: Vec<(Uuid, [u8; 32])>,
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
}

impl SearchOutboxBatch {
    /// The community every row in the batch belongs to.
    pub fn community(&self) -> CommunityId {
        self.tx.community()
    }

    /// Whether this batch was claimed from the parked lane.
    pub fn is_parked(&self) -> bool {
        self.parked
    }

    /// Delete the claimed rows and commit. Call once the index holds the
    /// batch.
    pub async fn complete(self) -> Result<()> {
        self.complete_with(&[], &[]).await
    }

    /// Finish a batch with per-event outcomes and commit:
    /// - For an active batch, events in `retry` stay untouched (`parked_at IS NULL`)
    ///   so a later batch claims them again immediately.
    /// - For a parked batch, events in `retry` have `parked_at` refreshed to
    ///   `now()`, rotating them behind the cooldown so a persistently failing
    ///   parked batch cannot starve other communities.
    /// - Events in `park` (and not in `retry`) keep one row marked with
    ///   `parked_at = now()`, so normal claims and backfill skip them while
    ///   rate-limited parked retries still re-read them later.
    /// - Every other event's claimed rows, and any stale parked rows for the
    ///   events that succeeded or were re-parked, are deleted.
    ///
    /// Safe because this batch holds the partition advisory lock for every
    /// event it claimed, and new writes insert rows with `parked_at IS NULL`.
    pub async fn complete_with(mut self, retry: &[[u8; 32]], park: &[[u8; 32]]) -> Result<()> {
        let community = self.tx.community();
        let mut done_rows: Vec<Uuid> = Vec::new();
        let mut park_rows: Vec<Uuid> = Vec::new();
        let mut parked_events = std::collections::BTreeSet::<[u8; 32]>::new();
        let mut settled_events = std::collections::BTreeSet::<[u8; 32]>::new();

        for (id, event) in &self.rows {
            let is_retry = retry.contains(event);
            if is_retry && !self.parked {
                continue;
            }
            if is_retry || park.contains(event) {
                if parked_events.insert(*event) {
                    park_rows.push(*id);
                } else {
                    // Collapse duplicate claimed rows for the same parked event.
                    done_rows.push(*id);
                }
                settled_events.insert(*event);
            } else {
                done_rows.push(*id);
                settled_events.insert(*event);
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

/// Claim up to `limit` of the oldest queued rows of one community not in
/// `skip` and not being indexed by another worker, and read their events'
/// current state. The batch may take every free partition of the
/// community's queue head, so this suits a single worker; see
/// [`claim_batch_share`].
///
/// Returns `None` when no other active community has unclaimed rows.
pub async fn claim_batch(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_share(pool, limit, skip, 1).await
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

/// [`claim_batch`] for one of `workers` workers: the batch locks at most
/// `ceil(64 / workers)` of the community's partitions, picked at random
/// among the free ones holding its oldest rows, and claims only their rows,
/// so the other workers can index the same community at the same time.
/// Every row of one event is in one partition, and the partition stays
/// locked until the batch completes, so no two batches in flight hold rows
/// of the same event.
pub async fn claim_batch_share(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    workers: usize,
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_inner(pool, limit, skip, ClaimMode::Active { workers }).await
}

/// Claim up to `limit` parked rows of one active community whose `parked_at`
/// is at least `cooldown` old (measured by Postgres `now()`), oldest parked
/// first, and re-read their events' current state from Postgres.
///
/// Uses the same partition advisory locks as [`claim_batch_share`] so a
/// parked retry never overlaps with a live batch for the same event.
pub async fn claim_parked_batch(
    pool: &PgPool,
    limit: i64,
    cooldown: std::time::Duration,
    skip: &[CommunityId],
) -> Result<Option<SearchOutboxBatch>> {
    claim_batch_inner(pool, limit, skip, ClaimMode::Parked { cooldown }).await
}

async fn claim_batch_inner(
    pool: &PgPool,
    limit: i64,
    skip: &[CommunityId],
    mode: ClaimMode,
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
        ClaimMode::Active { .. } => ("parked_at IS NULL", "created_at"),
        ClaimMode::Parked { .. } => (
            "parked_at IS NOT NULL AND parked_at <= now() - make_interval(secs => $6)",
            "parked_at",
        ),
    };
    let mut refused: Vec<Uuid> = skip.iter().map(|community| *community.as_uuid()).collect();
    for _ in 0..CLAIM_COMMUNITY_CANDIDATES {
        // scope-lint: fleet: picks the next community with queued rows
        let candidate_sql = match mode {
            ClaimMode::Active { .. } => {
                "SELECT o.community_id FROM search_outbox o \
                 JOIN communities c ON c.id = o.community_id \
                 WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
                   AND o.parked_at IS NULL \
                   AND o.community_id <> ALL($1) \
                 ORDER BY o.created_at LIMIT 1"
            }
            ClaimMode::Parked { .. } => {
                "SELECT o.community_id FROM search_outbox o \
                 JOIN communities c ON c.id = o.community_id \
                 WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
                   AND o.parked_at IS NOT NULL \
                   AND o.parked_at <= now() - make_interval(secs => $2) \
                   AND o.community_id <> ALL($1) \
                 ORDER BY o.parked_at LIMIT 1"
            }
        };
        let mut candidate_query = sqlx::query_scalar::<_, Uuid>(candidate_sql).bind(&refused);
        if let Some(secs) = cooldown_secs {
            candidate_query = candidate_query.bind(secs);
        }
        let Some(id) = candidate_query.fetch_optional(pool).await? else {
            return Ok(None);
        };
        let community = CommunityId::from_uuid(id);
        let Some(mut tx) = crate::begin_community_sweep_transaction(
            pool,
            community,
            crate::observability::WriterOperation::Maintenance,
        )
        .await?
        else {
            refused.push(id);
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
        // scope-lint: manual: search_outbox WHERE community_id = $2; {filter_sql} only adds AND terms
        let part_sql = format!(
            "SELECT p FROM ( \
                 SELECT p FROM ( \
                     SELECT DISTINCT get_byte(event_id, 0) % $3 AS p FROM ( \
                         SELECT event_id FROM search_outbox \
                         WHERE community_id = $2 AND {filter_sql} \
                         ORDER BY {order_col} LIMIT $5 \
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
            partitions = q.fetch_all(tx.conn()).await?;
            if !partitions.is_empty() {
                break;
            }
        }
        if partitions.is_empty() {
            refused.push(id);
            continue;
        }
        let claim_sql = match mode {
            ClaimMode::Active { .. } => {
                "SELECT id, event_id, event_created_at FROM search_outbox \
                 WHERE community_id = $1 AND parked_at IS NULL \
                   AND get_byte(event_id, 0) % $3 = ANY($4) \
                 ORDER BY created_at \
                 FOR UPDATE SKIP LOCKED \
                 LIMIT $2"
            }
            ClaimMode::Parked { .. } => {
                "SELECT id, event_id, event_created_at FROM search_outbox \
                 WHERE community_id = $1 AND parked_at IS NOT NULL \
                   AND parked_at <= now() - make_interval(secs => $5) \
                   AND get_byte(event_id, 0) % $3 = ANY($4) \
                 ORDER BY parked_at \
                 FOR UPDATE SKIP LOCKED \
                 LIMIT $2"
            }
        };
        let mut claim_query = sqlx::query(claim_sql)
            .bind(community.as_uuid())
            .bind(limit)
            .bind(CLAIM_PARTITIONS)
            .bind(&partitions);
        if let Some(secs) = cooldown_secs {
            claim_query = claim_query.bind(secs);
        }
        let rows = claim_query.fetch_all(tx.conn()).await?;
        if rows.is_empty() {
            // Other workers hold every partition with rows, or the rows
            // were completed since the candidate read.
            refused.push(id);
            continue;
        }
        let mut claimed = Vec::with_capacity(rows.len());
        let mut queued = std::collections::BTreeMap::<[u8; 32], DateTime<Utc>>::new();
        for row in &rows {
            let event = bytes32(row.try_get("event_id")?)?;
            claimed.push((row.try_get("id")?, event));
            queued.insert(event, row.try_get("event_created_at")?);
        }
        let documents = read_documents(&mut tx, &queued).await?;
        let (version, idle_limit_ms): (i64, i64) = sqlx::query_as(
            "SELECT nextval('search_index_version'), \
                    (EXTRACT(EPOCH FROM current_setting('idle_in_transaction_session_timeout')::interval) \
                     * 1000)::bigint",
        )
        .fetch_one(tx.conn())
        .await?;
        let idle_limit = u64::try_from(idle_limit_ms)
            .ok()
            .filter(|limit| *limit > 0)
            .map(std::time::Duration::from_millis);
        for document in &documents {
            queued.remove(&document.event_id);
        }
        let removed = queued.into_keys().collect();
        return Ok(Some(SearchOutboxBatch {
            tx,
            rows: claimed,
            documents,
            removed,
            version,
            idle_limit,
            parked: matches!(mode, ClaimMode::Parked { .. }),
        }));
    }
    Ok(None)
}

/// Read the current state of each live, searchable queued event, with the
/// text of its latest live edit in place of its own.
async fn read_documents(
    tx: &mut CommunityTx,
    queued: &std::collections::BTreeMap<[u8; 32], DateTime<Utc>>,
) -> Result<Vec<SearchDocument>> {
    let community = tx.community();
    let ids: Vec<&[u8]> = queued.keys().map(|id| id.as_slice()).collect();
    let created: Vec<DateTime<Utc>> = queued.values().copied().collect();
    // The (created_at, id) pair is the events key, so each lookup prunes to
    // one partition. The latest edit is the one clients show (see
    // `media::latest_message_edit_sql`), read through the partial
    // `idx_events_media_edit_target`, whose predicate needs the literal kind.
    // scope-lint: manual: every events, channels, users, thread_metadata join is on community_id = $1
    let sql = format!(
        "SELECT e.id, e.kind, e.pubkey, e.channel_id, e.created_at, \
                COALESCE(edit.content, e.content) AS content, \
                c.channel_type::text AS channel_type, \
                u.agent_owner_pubkey AS author_owner, \
                t.root_event_id, \
                ARRAY(SELECT m.pubkey_hex::text FROM event_mentions m \
                      WHERE m.community_id = e.community_id AND m.event_id = e.id \
                      ORDER BY m.pubkey_hex) AS mentions \
         FROM unnest($2::bytea[], $3::timestamptz[]) AS k(id, created_at) \
         JOIN events e \
           ON e.community_id = $1 AND e.created_at = k.created_at AND e.id = k.id \
         LEFT JOIN LATERAL ( \
             SELECT ed.content FROM events ed \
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
        documents.push(SearchDocument {
            event_id: bytes32(row.try_get("id")?)?,
            kind: row.try_get("kind")?,
            pubkey: bytes32(row.try_get("pubkey")?)?,
            channel_id: row.try_get("channel_id")?,
            created_at: row.try_get("created_at")?,
            content: row.try_get("content")?,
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
        });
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

/// The search indexer's handle to the queue and its backfill, over the
/// writer pool. Clone is cheap.
#[derive(Debug, Clone)]
pub struct SearchOutboxStore {
    pool: PgPool,
}

impl crate::Db {
    /// The search outbox and backfill, for the search indexer.
    pub fn search_outbox_store(&self) -> SearchOutboxStore {
        SearchOutboxStore {
            pool: self.pool.clone(),
        }
    }
}

impl SearchOutboxStore {
    /// See [`claim_batch_share`].
    pub async fn claim_batch_share(
        &self,
        limit: i64,
        skip: &[CommunityId],
        workers: usize,
    ) -> Result<Option<SearchOutboxBatch>> {
        claim_batch_share(&self.pool, limit, skip, workers).await
    }

    /// See [`claim_parked_batch`].
    pub async fn claim_parked_batch(
        &self,
        limit: i64,
        cooldown: std::time::Duration,
        skip: &[CommunityId],
    ) -> Result<Option<SearchOutboxBatch>> {
        claim_parked_batch(&self.pool, limit, cooldown, skip).await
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
        crate::search_backfill::step(&self.pool, limit, skip, generation).await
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
#[cfg(test)]
mod tests {
    use super::*;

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
}
