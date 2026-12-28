//! The generic transactional outbox.
//!
//! A writer queues an item with [`enqueue_in_transaction`] in the admitted
//! transaction that makes the change, so the change and its follow-up work
//! commit or roll back together. A worker holds an [`OutboxStore`] from
//! [`Db::outbox_store`](crate::Db::outbox_store). A worker for the item's `kind` finds scopes
//! with due items with [`due_scopes`](OutboxStore::due_scopes), leases a scope's due items with
//! [`claim_due`](OutboxStore::claim_due), does the work, and ends each claim with [`finish`](OutboxStore::finish).
//! [`finished_scopes`](OutboxStore::finished_scopes) and [`prune`](OutboxStore::prune) remove finished items once they are old
//! enough.
//!
//! Every item belongs to one [`Scope`]: a [`Scope::Channel`] or the
//! community's [`Scope::Home`] for an item with no channel.
//! [`claim_due`](OutboxStore::claim_due), [`finish`](OutboxStore::finish) and [`prune`](OutboxStore::prune) each read and write one scope, so
//! they stay on the shard that holds it. [`due_scopes`](OutboxStore::due_scopes) and
//! [`finished_scopes`](OutboxStore::finished_scopes) are the only reads across scopes: plain scans of this
//! table, with no admission and no other table, that a worker runs on each
//! shard to find work.
//!
//! Delivery is at least once while a worker reaches the database within its
//! lease. A lease that ends without a finish counts as an attempt, so an
//! item with `max_attempts` 1 can be exhausted without a handler run if its
//! worker stalls for a full lease. A claim leases its items: it moves each item's
//! `next_attempt_at` to the end of the lease and stamps it with a new claim
//! id. A worker that dies leaves its items due again when the lease ends.
//! [`finish`](OutboxStore::finish) changes an item only while it still carries the claim id the
//! worker was given and its lease has not ended, so a worker whose lease ran
//! out changes nothing, whether or not another claim has taken the item. The
//! one exception is a release, which reports no work: it hands back an item
//! no other claim took, even after the lease ended, and the attempt is not
//! counted.
//!
//! Every write runs under community admission (`docs/database.md`): writers
//! pass their [`CommunityTx`], whose [`WriteScope`] must cover the item's
//! channel, and the claim, finish and prune paths admit the scope's community. A community whose deletion has started is refused; its
//! rows go with the deletion purge.
//!
//! The SQL avoids `RETURNING`, `= ANY`, casts and partial indexes where that
//! is cheap, so the queue stays portable to other stores.

use std::time::Duration;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::observability::WriterOperation;
use crate::{CommunityTx, DbError, Result, Scope, WriteScope, HOME_CHANNEL_ID};

/// Longest `kind`, in characters. The table checks the same bound.
pub const MAX_KIND_LEN: usize = 64;

/// Longest `dedup_key`, in characters. The table checks the same bound.
pub const MAX_DEDUP_KEY_LEN: usize = 255;

/// Longest stored error message, in characters. Longer messages are cut.
pub const MAX_ERROR_LEN: usize = 1024;

/// Largest payload, in bytes of its JSON text.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// Most items one claim or one prune touches, most scopes one scan returns,
/// and most communities a scan may skip.
pub const MAX_BATCH: i64 = 1000;

/// Longest delay, lease, or age these functions accept. Longer ones are cut
/// to it.
pub const MAX_INTERVAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Rows a scope scan reads, oldest first, before it groups them by scope.
/// This bounds the scan's cost whatever the backlog.
const SCAN_ROWS: i64 = 10 * MAX_BATCH;

/// An item to queue.
#[derive(Debug, Clone)]
pub struct NewOutboxItem<'a> {
    /// Channel the item belongs to, or `None` for community-level work.
    pub channel_id: Option<Uuid>,
    /// Which worker handles the item. 1 to [`MAX_KIND_LEN`] characters.
    pub kind: &'a str,
    /// When set, at most one item of this channel and kind holds the key at
    /// a time, until [`finish`] deletes the item or [`prune`] removes it.
    /// The key is local to the channel, so it stays on the channel's shard;
    /// a producer that needs one key across the community queues its items
    /// with no channel. 1 to [`MAX_DEDUP_KEY_LEN`] characters.
    pub dedup_key: Option<&'a str>,
    /// Data the worker needs, stored as given. A few readers also filter on
    /// its fields, always with `kind` (user deletion, the search `promote`
    /// check), so keep a field's name and type once a reader uses it. At most
    /// [`MAX_PAYLOAD_BYTES`] of JSON text, with no NUL character in any
    /// string, which Postgres cannot store.
    pub payload: &'a serde_json::Value,
    /// Claims allowed before the item fails as exhausted. At least 1.
    pub max_attempts: i32,
    /// Delay before the first claim.
    pub run_after: Duration,
    /// When set, the item fails as expired if it is still unfinished this
    /// long after it was queued.
    pub expires_after: Option<Duration>,
}

/// An item a claim leased to its worker.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedItem {
    /// Community the item belongs to.
    pub community: CommunityId,
    /// Channel the item belongs to, or `None` for community-level work.
    pub channel_id: Option<Uuid>,
    /// Item id.
    pub id: Uuid,
    /// The item's kind.
    pub kind: String,
    /// The payload it was queued with.
    pub payload: serde_json::Value,
    /// This claim's attempt number, starting at 1.
    pub attempt: i32,
    /// Claims allowed in all.
    pub max_attempts: i32,
    /// When the item was queued, by the database clock.
    pub created_at: DateTime<Utc>,
    /// The lease this claim holds. [`finish`] changes the item only while it
    /// still carries this id and the lease has not ended.
    pub claim_id: Uuid,
}

/// Why a claim failed an item instead of leasing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbandonReason {
    /// Its `expires_after` passed.
    Expired,
    /// It used every attempt, and its last lease ended without a finish.
    Exhausted,
}

impl AbandonReason {
    /// The `last_error` stored on the item.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Exhausted => "exhausted",
        }
    }
}

/// A due item that a claim failed instead of leasing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbandonedItem {
    /// The item's kind.
    pub kind: String,
    /// Why it failed.
    pub reason: AbandonReason,
    /// When the item was queued, by the database clock.
    pub created_at: DateTime<Utc>,
}

/// The result of one [`claim_due`] call, for one scope.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Claim {
    /// Items leased to the caller, oldest due first.
    pub items: Vec<ClaimedItem>,
    /// Due items that expired or used every attempt; they are now failed.
    pub abandoned: Vec<AbandonedItem>,
    /// Community admission refused the claim because the community's
    /// deletion has started. The claim is then empty. An empty claim with
    /// this unset means the scope had nothing free to claim.
    pub refused: bool,
}

/// How a worker ends a claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    /// The work is done. With `keep`, the item stays as a done record (its
    /// dedup key stays taken) until [`prune`] removes it; without, it is
    /// deleted now.
    Done {
        /// Keep a done record.
        keep: bool,
    },
    /// The work failed and may succeed later: claim it again after `after`.
    /// An item on its last attempt fails as exhausted instead.
    Retry {
        /// Delay before the next claim.
        after: Duration,
        /// Why this attempt failed.
        error: String,
    },
    /// The worker did not do the work this time, for example because it is
    /// shutting down or the work is not ready yet. The item is due again
    /// after `after` and the attempt is not counted.
    Release {
        /// Delay before the next claim.
        after: Duration,
    },
    /// The work can never succeed. The item stays as a failed record until
    /// [`prune`] removes it.
    Fail {
        /// Why it cannot succeed.
        error: String,
    },
}

/// What [`finish`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finished {
    /// The item is done.
    Done,
    /// The item is due again later, as a new attempt.
    Retrying,
    /// The item is due again after the release delay, on the same attempt.
    Released,
    /// The item failed.
    Failed,
    /// The item failed because it was on its last attempt.
    Exhausted,
    /// Nothing changed: the lease ended, the claim no longer holds the item
    /// (another claim took it, or it was finished already), or the
    /// community's deletion has started.
    Lost,
}

fn invalid(message: impl Into<String>) -> DbError {
    DbError::InvalidData(message.into())
}

/// `duration` in whole microseconds, at most [`MAX_INTERVAL`]: the
/// precision and range Postgres intervals take without error.
fn interval(duration: Duration) -> Duration {
    let capped = duration.min(MAX_INTERVAL);
    Duration::from_micros(u64::try_from(capped.as_micros()).unwrap_or(u64::MAX))
}

/// `error` with each NUL, which Postgres text cannot hold, replaced by
/// U+FFFD, cut to [`MAX_ERROR_LEN`] characters.
fn bounded_error(error: &str) -> String {
    error
        .chars()
        .map(|c| {
            if c == '\0' {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .take(MAX_ERROR_LEN)
        .collect()
}

fn validate_text(name: &str, value: &str, max: usize) -> Result<()> {
    let len = value.chars().count();
    if len == 0 || len > max {
        return Err(invalid(format!(
            "outbox {name} must be 1 to {max} characters"
        )));
    }
    if value.contains('\0') {
        return Err(invalid(format!("outbox {name} must not contain NUL")));
    }
    Ok(())
}

fn validate_kind(kind: &str) -> Result<()> {
    validate_text("kind", kind, MAX_KIND_LEN)
}

/// Whether any string or object key in `value` holds a NUL.
fn has_nul(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => text.contains('\0'),
        serde_json::Value::Array(values) => values.iter().any(has_nul),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(key, value)| key.contains('\0') || has_nul(value)),
        _ => false,
    }
}

fn validate(item: &NewOutboxItem<'_>) -> Result<()> {
    validate_kind(item.kind)?;
    if let Some(key) = item.dedup_key {
        validate_text("dedup key", key, MAX_DEDUP_KEY_LEN)?;
    }
    if item.max_attempts < 1 {
        return Err(invalid("outbox max_attempts must be at least 1"));
    }
    let payload_len = serde_json::to_vec(item.payload)
        .map_err(|error| invalid(format!("outbox payload is not JSON: {error}")))?
        .len();
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(invalid(format!(
            "outbox payload is {payload_len} bytes; the limit is {MAX_PAYLOAD_BYTES}"
        )));
    }
    if has_nul(item.payload) {
        return Err(invalid("outbox payload must not contain NUL"));
    }
    Ok(())
}

fn validate_skip(skip: &[CommunityId]) -> Result<()> {
    if i64::try_from(skip.len()).unwrap_or(i64::MAX) > MAX_BATCH {
        return Err(invalid(format!(
            "an outbox scan skips at most {MAX_BATCH} communities"
        )));
    }
    Ok(())
}

/// Append ` IN (v1, v2, ...)` for `values`, which must not be empty.
// scope-lint: manual: appends only an IN list; callers add the community filter
fn push_in_list<T>(qb: &mut QueryBuilder<Postgres>, values: impl IntoIterator<Item = T>)
where
    T: for<'q> sqlx::Encode<'q, Postgres> + sqlx::Type<Postgres>,
{
    qb.push(" IN (");
    let mut separated = qb.separated(", ");
    for value in values {
        separated.push_bind(value);
    }
    qb.push(")");
}

/// Append ` WHERE community_id = .. AND channel_id = ..` for one scope.
// scope-lint: manual: appends the community_id filter itself
fn push_scope(qb: &mut QueryBuilder<Postgres>, community: CommunityId, channel_id: Option<Uuid>) {
    qb.push(" WHERE community_id = ");
    qb.push_bind(community.as_uuid());
    qb.push(" AND channel_id = ");
    qb.push_bind(channel_id.unwrap_or(HOME_CHANNEL_ID));
}

fn scope(community: Uuid, channel: Uuid) -> Scope {
    Scope::channel_or_home(
        CommunityId::from_uuid(community),
        (channel != HOME_CHANNEL_ID).then_some(channel),
    )
}

/// The outbox worker's handle to the queue, over the writer pool. Clone is
/// cheap. Writers queue items with [`enqueue_in_transaction`] instead.
#[derive(Debug, Clone)]
pub struct OutboxStore {
    pool: PgPool,
}

impl crate::Db {
    /// The generic outbox, for its workers.
    pub fn outbox_store(&self) -> OutboxStore {
        OutboxStore {
            pool: self.pool.clone(),
        }
    }
}

impl OutboxStore {
    /// Up to `limit` scopes with due items of `kinds`, outside the communities
    /// in `skip`, the scope with the oldest due item first.
    ///
    /// This is the one read across scopes on the claim path: a plain scan of
    /// this table, which a worker runs on each shard. It applies no admission,
    /// so it may return a scope whose community deletion has fenced; claiming
    /// that scope returns nothing. It reads at most 10 000 due rows, oldest
    /// first, so a caller passes communities whose claims were refused
    /// ([`Claim::refused`]) in `skip` to see past them.
    pub async fn due_scopes(
        &self,
        kinds: &[&str],
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>> {
        due_scopes(&self.pool, kinds, skip, limit).await
    }

    /// Up to `limit` scopes holding done items of `kind` finished more than
    /// `done_age` ago or failed items finished more than `failed_age` ago,
    /// outside the communities in `skip`, the scope with the oldest such item
    /// first.
    ///
    /// This is the one read across scopes on the prune path, a plain scan like
    /// [`Self::due_scopes`] with the same 10 000-row bound.
    pub async fn finished_scopes(
        &self,
        kind: &str,
        done_age: Duration,
        failed_age: Duration,
        skip: &[CommunityId],
        limit: i64,
    ) -> Result<Vec<Scope>> {
        finished_scopes(&self.pool, kind, done_age, failed_age, skip, limit).await
    }

    /// Lease up to `limit` due items of `kinds` in one scope, oldest due first,
    /// for `lease`. Due items another claim has locked are passed over. Due
    /// items that expired or used every attempt are failed instead and reported
    /// in [`Claim::abandoned`].
    ///
    /// Returns an empty claim when the scope has no due items free to claim,
    /// and an empty claim marked [`Claim::refused`] when the community's
    /// deletion has started.
    ///
    /// A lease that ends without a finish or release counts as an attempt, the
    /// same as a crash; the worker releases a late batch at once, so this
    /// happens only when the release itself is delayed past the lease.
    ///
    /// `scope` must be a [`Scope::Channel`] or [`Scope::Home`].
    pub async fn claim_due(
        &self,
        scope: &Scope,
        kinds: &[&str],
        limit: i64,
        lease: Duration,
    ) -> Result<Claim> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        claim_due(&self.pool, community, channel_id, kinds, limit, lease).await
    }

    /// End `item`'s claim as `finish` says, in one admitted transaction.
    ///
    /// Changes nothing and returns [`Finished::Lost`] when the item no longer
    /// carries `item.claim_id` or is no longer pending, or when the community's
    /// deletion has started. Every finish but [`Finish::Release`] is also lost
    /// when its lease has ended by the database clock at the moment the item's
    /// row is locked. A release reports no work, so it may hand an item back
    /// after its lease ended, as long as no other claim took it; its attempt
    /// is then not counted.
    pub async fn finish(&self, item: &ClaimedItem, finish: Finish) -> Result<Finished> {
        self::finish(&self.pool, item, finish).await
    }

    /// Delete up to `limit` finished items of `kind` in one scope: done items
    /// finished more than `done_age` ago and failed items finished more than
    /// `failed_age` ago, oldest first. Returns how many it deleted, which is 0
    /// when the community's deletion has started; call it again while that
    /// equals `limit`. `scope` must be a [`Scope::Channel`] or
    /// [`Scope::Home`].
    pub async fn prune(
        &self,
        scope: &Scope,
        kind: &str,
        done_age: Duration,
        failed_age: Duration,
        limit: i64,
    ) -> Result<u64> {
        let (community, channel_id) = scope.channel_or_home_key()?;
        prune(
            &self.pool, community, channel_id, kind, done_age, failed_age, limit,
        )
        .await
    }
}

/// Queue `item` in `tx`'s community. Returns `false`, queuing nothing, when
/// an item of the same channel and kind already holds its dedup key.
///
/// `tx`'s [`WriteScope`] must cover the item's channel: the same channel, the
/// home for an item with no channel, or the whole community.
///
/// The item is due `item.run_after` after the transaction's start, by the
/// database clock. Its id is a new UUIDv7.
pub async fn enqueue_in_transaction(
    tx: &mut CommunityTx,
    item: &NewOutboxItem<'_>,
) -> Result<bool> {
    enqueue_carrying(tx, item, Carryover::default()).await
}

/// State a requeued item keeps from the queue it moved out of.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Carryover {
    /// Claims already spent. At most `max_attempts - 1` is kept, so the item
    /// can still be claimed once.
    pub attempts: i32,
    /// When the item was first queued, which delivery signs its events with.
    /// `None` is now.
    pub created_at: Option<DateTime<Utc>>,
    /// When the item is next due, exactly. `None` is `run_after` from now.
    pub next_attempt_at: Option<DateTime<Utc>>,
}

/// [`enqueue_in_transaction`] for an item that moves in from another queue
/// and keeps its `carryover`.
pub(crate) async fn enqueue_carrying(
    tx: &mut CommunityTx,
    item: &NewOutboxItem<'_>,
    carryover: Carryover,
) -> Result<bool> {
    validate(item)?;
    let community = tx.community();
    if !covers(tx.scope(), item.channel_id) {
        return Err(invalid(format!(
            "outbox item for channel {:?} is outside the transaction's scope {:?}",
            item.channel_id,
            tx.scope()
        )));
    }
    let inserted = sqlx::query(
        "INSERT INTO outbox \
         (community_id, channel_id, id, kind, dedup_key, payload, state, attempts, \
          max_attempts, next_attempt_at, expires_at, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', $10, $7, COALESCE($12, now() + $8), now() + $9, \
                 COALESCE($11, now())) \
         ON CONFLICT DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(item.channel_id.unwrap_or(HOME_CHANNEL_ID))
    .bind(Uuid::now_v7())
    .bind(item.kind)
    .bind(item.dedup_key)
    .bind(item.payload)
    .bind(item.max_attempts)
    .bind(interval(item.run_after))
    .bind(item.expires_after.map(interval))
    .bind(carryover.attempts.clamp(0, item.max_attempts - 1))
    .bind(carryover.created_at)
    .bind(carryover.next_attempt_at)
    .execute(tx.conn())
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Queue `items` in `tx`'s community with one statement. Returns how many it
/// queued: an item whose channel and kind already hold its dedup key is
/// skipped, as [`enqueue_in_transaction`] skips it, and two items of the batch
/// with one key queue once.
///
/// Every item is checked as [`enqueue_in_transaction`] checks it, and `tx`'s
/// [`WriteScope`] must cover every item's channel; nothing is queued when any
/// item fails the check. At most [`MAX_BATCH`] items. The statement inserts
/// in (channel, kind, dedup key) order, so two transactions that queue
/// overlapping keys wait for each other instead of deadlocking.
pub async fn enqueue_batch_in_transaction(
    tx: &mut CommunityTx,
    items: &[NewOutboxItem<'_>],
) -> Result<u64> {
    if items.is_empty() {
        return Ok(0);
    }
    if i64::try_from(items.len()).unwrap_or(i64::MAX) > MAX_BATCH {
        return Err(invalid(format!(
            "an outbox batch queues at most {MAX_BATCH} items"
        )));
    }
    for item in items {
        validate(item)?;
        if !covers(tx.scope(), item.channel_id) {
            return Err(invalid(format!(
                "outbox item for channel {:?} is outside the transaction's scope {:?}",
                item.channel_id,
                tx.scope()
            )));
        }
    }
    let mut ordered: Vec<&NewOutboxItem<'_>> = items.iter().collect();
    ordered.sort_by_key(|item| {
        (
            item.channel_id.unwrap_or(HOME_CHANNEL_ID),
            item.kind,
            item.dedup_key,
        )
    });
    let micros =
        |duration: Duration| i64::try_from(interval(duration).as_micros()).unwrap_or(i64::MAX);
    let channels: Vec<Uuid> = ordered
        .iter()
        .map(|item| item.channel_id.unwrap_or(HOME_CHANNEL_ID))
        .collect();
    let ids: Vec<Uuid> = ordered.iter().map(|_| Uuid::now_v7()).collect();
    let kinds: Vec<&str> = ordered.iter().map(|item| item.kind).collect();
    let keys: Vec<Option<&str>> = ordered.iter().map(|item| item.dedup_key).collect();
    let payloads: Vec<&serde_json::Value> = ordered.iter().map(|item| item.payload).collect();
    let attempts: Vec<i32> = ordered.iter().map(|item| item.max_attempts).collect();
    let run_after: Vec<i64> = ordered.iter().map(|item| micros(item.run_after)).collect();
    let expires: Vec<Option<i64>> = ordered
        .iter()
        .map(|item| item.expires_after.map(micros))
        .collect();
    let inserted = sqlx::query(
        "INSERT INTO outbox \
         (community_id, channel_id, id, kind, dedup_key, payload, state, attempts, \
          max_attempts, next_attempt_at, expires_at, created_at) \
         SELECT $1, t.channel_id, t.id, t.kind, t.dedup_key, t.payload, 'pending', 0, \
                t.max_attempts, \
                now() + t.run_after::float8 * interval '1 microsecond', \
                now() + t.expires_after::float8 * interval '1 microsecond', now() \
         FROM unnest($2::uuid[], $3::uuid[], $4::text[], $5::text[], $6::jsonb[], \
                     $7::int[], $8::bigint[], $9::bigint[]) \
              AS t(channel_id, id, kind, dedup_key, payload, max_attempts, run_after, \
                   expires_after) \
         ON CONFLICT DO NOTHING",
    )
    .bind(tx.community().as_uuid())
    .bind(&channels)
    .bind(&ids)
    .bind(&kinds)
    .bind(&keys)
    .bind(&payloads)
    .bind(&attempts)
    .bind(&run_after)
    .bind(&expires)
    .execute(tx.conn())
    .await?
    .rows_affected();
    Ok(inserted)
}

/// Whether a write in `scope` may queue an item in `channel_id`.
fn covers(scope: WriteScope, channel_id: Option<Uuid>) -> bool {
    match scope {
        WriteScope::Community(_) => true,
        WriteScope::Channel(_, channel) => channel_id == Some(channel),
        WriteScope::Home(_) => channel_id.is_none(),
        WriteScope::User(..) => false,
    }
}

/// Group the rows `inner` selects by scope, oldest `order_by` first.
// scope-lint: fleet: groups a scan of every community's outbox rows into scopes
async fn scan_scopes(
    pool: &PgPool,
    mut qb: QueryBuilder<Postgres>,
    order_by: &str,
    skip: &[CommunityId],
    limit: i64,
) -> Result<Vec<Scope>> {
    if !skip.is_empty() {
        qb.push(" AND community_id NOT");
        push_in_list(&mut qb, skip.iter().map(|community| community.as_uuid()));
    }
    qb.push(format!(" ORDER BY {order_by} LIMIT "));
    qb.push_bind(SCAN_ROWS);
    qb.push(format!(
        ") rows GROUP BY community_id, channel_id \
         ORDER BY min({order_by}), community_id, channel_id LIMIT "
    ));
    qb.push_bind(limit);
    let rows: Vec<(Uuid, Uuid)> = qb.build_query_as().fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(community, channel)| scope(community, channel))
        .collect())
}

/// See [`OutboxStore::due_scopes`].
pub(crate) async fn due_scopes(
    pool: &PgPool,
    kinds: &[&str],
    skip: &[CommunityId],
    limit: i64,
) -> Result<Vec<Scope>> {
    for kind in kinds {
        validate_kind(kind)?;
    }
    validate_skip(skip)?;
    let limit = limit.clamp(0, MAX_BATCH);
    if kinds.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    // scope-lint: fleet: finds scopes with due items in every community
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT community_id, channel_id FROM ( \
         SELECT community_id, channel_id, next_attempt_at FROM outbox \
         WHERE state = 'pending' AND next_attempt_at <= now() AND kind",
    );
    push_in_list(&mut qb, kinds.iter().map(|kind| (*kind).to_owned()));
    scan_scopes(pool, qb, "next_attempt_at", skip, limit).await
}

/// Append the filter for finished items of `kind` old enough to prune.
// scope-lint: manual: appends AND terms only; callers add the community filter
fn push_finished(
    qb: &mut QueryBuilder<Postgres>,
    kind: &str,
    done_age: Duration,
    failed_age: Duration,
) {
    let (done_age, failed_age) = (interval(done_age), interval(failed_age));
    // The redundant bound on the younger age lets the planner use the
    // `(kind, finished_at)` index.
    qb.push(" AND kind = ");
    qb.push_bind(kind.to_owned());
    qb.push(" AND finished_at < now() - ");
    qb.push_bind(done_age.min(failed_age));
    qb.push(" AND ((state = 'done' AND finished_at < now() - ");
    qb.push_bind(done_age);
    qb.push(") OR (state = 'failed' AND finished_at < now() - ");
    qb.push_bind(failed_age);
    qb.push("))");
}

/// See [`OutboxStore::finished_scopes`].
pub(crate) async fn finished_scopes(
    pool: &PgPool,
    kind: &str,
    done_age: Duration,
    failed_age: Duration,
    skip: &[CommunityId],
    limit: i64,
) -> Result<Vec<Scope>> {
    validate_kind(kind)?;
    validate_skip(skip)?;
    let limit = limit.clamp(0, MAX_BATCH);
    if limit == 0 {
        return Ok(Vec::new());
    }
    // scope-lint: fleet: finds scopes with old finished items in every community
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT community_id, channel_id FROM ( \
         SELECT community_id, channel_id, finished_at FROM outbox WHERE TRUE",
    );
    push_finished(&mut qb, kind, done_age, failed_age);
    scan_scopes(pool, qb, "finished_at", skip, limit).await
}

/// A due row a claim locked.
type DueRow = (
    Uuid,              // id
    String,            // kind
    serde_json::Value, // payload
    i32,               // attempts
    i32,               // max_attempts
    DateTime<Utc>,     // created_at
    bool,              // expired
);

/// See [`OutboxStore::claim_due`].
pub(crate) async fn claim_due(
    pool: &PgPool,
    community: CommunityId,
    channel_id: Option<Uuid>,
    kinds: &[&str],
    limit: i64,
    lease: Duration,
) -> Result<Claim> {
    for kind in kinds {
        validate_kind(kind)?;
    }
    let limit = limit.clamp(0, MAX_BATCH);
    if kinds.is_empty() || limit == 0 {
        return Ok(Claim::default());
    }
    let Some(mut tx) =
        crate::begin_community_sweep_transaction(pool, community, WriterOperation::Maintenance)
            .await?
    else {
        return Ok(Claim {
            refused: true,
            ..Claim::default()
        });
    };
    let claim = claim_in_scope(&mut tx, channel_id, kinds, limit, interval(lease)).await?;
    if claim.items.is_empty() && claim.abandoned.is_empty() {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(claim)
}

async fn claim_in_scope(
    tx: &mut CommunityTx,
    channel_id: Option<Uuid>,
    kinds: &[&str],
    limit: i64,
    lease: Duration,
) -> Result<Claim> {
    let community = tx.community();
    // scope-lint: manual: push_scope adds community_id = the scope's community
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT id, kind, payload, attempts, max_attempts, created_at, \
                (expires_at IS NOT NULL AND expires_at <= now()) AS expired \
         FROM outbox",
    );
    push_scope(&mut qb, community, channel_id);
    qb.push(" AND state = 'pending' AND next_attempt_at <= now() AND kind");
    push_in_list(&mut qb, kinds.iter().map(|kind| (*kind).to_owned()));
    qb.push(" ORDER BY next_attempt_at LIMIT ");
    qb.push_bind(limit);
    qb.push(" FOR UPDATE SKIP LOCKED");
    let rows: Vec<DueRow> = qb.build_query_as().fetch_all(tx.conn()).await?;

    let claim_id = Uuid::now_v7();
    let mut claim = Claim::default();
    let mut leased: Vec<Uuid> = Vec::new();
    let mut failed: Vec<(Uuid, AbandonReason)> = Vec::new();
    for (id, kind, payload, attempts, max_attempts, created_at, expired) in rows {
        let reason = if expired {
            Some(AbandonReason::Expired)
        } else if attempts >= max_attempts {
            Some(AbandonReason::Exhausted)
        } else {
            None
        };
        if let Some(reason) = reason {
            failed.push((id, reason));
            claim.abandoned.push(AbandonedItem {
                kind,
                reason,
                created_at,
            });
            continue;
        }
        leased.push(id);
        claim.items.push(ClaimedItem {
            community,
            channel_id,
            id,
            kind,
            payload,
            attempt: attempts + 1,
            max_attempts,
            created_at,
            claim_id,
        });
    }

    for reason in [AbandonReason::Expired, AbandonReason::Exhausted] {
        let ids: Vec<Uuid> = failed
            .iter()
            .filter(|(_, r)| *r == reason)
            .map(|(id, _)| *id)
            .collect();
        if ids.is_empty() {
            continue;
        }
        // scope-lint: manual: push_scope adds community_id = the scope's community
        let mut qb = QueryBuilder::<Postgres>::new(
            "UPDATE outbox SET state = 'failed', finished_at = now(), \
             next_attempt_at = NULL, claim_id = NULL, last_error = ",
        );
        qb.push_bind(reason.as_str());
        push_scope(&mut qb, community, channel_id);
        qb.push(" AND id");
        push_in_list(&mut qb, ids);
        qb.build().execute(tx.conn()).await?;
    }

    if !leased.is_empty() {
        // scope-lint: manual: push_scope adds community_id = the scope's community
        let mut qb = QueryBuilder::<Postgres>::new("UPDATE outbox SET claim_id = ");
        qb.push_bind(claim_id);
        qb.push(", attempts = attempts + 1, next_attempt_at = now() + ");
        qb.push_bind(lease);
        push_scope(&mut qb, community, channel_id);
        qb.push(" AND id");
        push_in_list(&mut qb, leased);
        qb.build().execute(tx.conn()).await?;
    }
    Ok(claim)
}

/// See [`OutboxStore::finish`].
pub(crate) async fn finish(pool: &PgPool, item: &ClaimedItem, finish: Finish) -> Result<Finished> {
    let Some(mut tx) = crate::begin_community_sweep_transaction(
        pool,
        item.community,
        WriterOperation::Maintenance,
    )
    .await?
    else {
        return Ok(Finished::Lost);
    };
    // Lock the row, then, except for a release, check the lease in a second
    // statement against the clock at that moment. Postgres computes a
    // locking SELECT's output before it waits for the lock and does not
    // recompute it for a row the holder did not change, so a check in the
    // locking statement would pass for a finish that waited past the end of
    // the lease.
    // scope-lint: manual: push_scope adds community_id = the scope's community
    let mut qb = QueryBuilder::<Postgres>::new("SELECT claim_id FROM outbox");
    push_scope(&mut qb, item.community, item.channel_id);
    qb.push(" AND id = ");
    qb.push_bind(item.id);
    qb.push(" AND claim_id = ");
    qb.push_bind(item.claim_id);
    qb.push(" AND state = 'pending' FOR UPDATE");
    let held: Option<Uuid> = qb.build_query_scalar().fetch_optional(tx.conn()).await?;
    let live = match held {
        Some(_) if matches!(finish, Finish::Release { .. }) => true,
        Some(_) => {
            // scope-lint: manual: push_scope adds community_id = the scope's community
            let mut qb = QueryBuilder::<Postgres>::new(
                "SELECT COALESCE(next_attempt_at > clock_timestamp(), FALSE) FROM outbox",
            );
            push_scope(&mut qb, item.community, item.channel_id);
            qb.push(" AND id = ");
            qb.push_bind(item.id);
            qb.build_query_scalar::<bool>().fetch_one(tx.conn()).await?
        }
        None => false,
    };
    if !live {
        tx.rollback().await?;
        return Ok(Finished::Lost);
    }

    // A retry on the last attempt fails the item instead.
    let exhausted = matches!(finish, Finish::Retry { .. }) && item.attempt >= item.max_attempts;
    let finish = match finish {
        Finish::Retry { error, .. } if exhausted => Finish::Fail { error },
        finish => finish,
    };
    // Each arm builds the statement; push_scope below adds community_id.
    let (mut qb, finished) = match &finish {
        // scope-lint: manual: push_scope adds community_id = the scope's community
        Finish::Done { keep: false } => (QueryBuilder::new("DELETE FROM outbox"), Finished::Done),
        // scope-lint: manual: push_scope adds community_id = the scope's community
        Finish::Done { keep: true } => (
            QueryBuilder::new(
                "UPDATE outbox SET state = 'done', finished_at = now(), \
                 next_attempt_at = NULL, claim_id = NULL, last_error = NULL",
            ),
            Finished::Done,
        ),
        Finish::Retry { after, error } => {
            // scope-lint: manual: push_scope adds community_id = the scope's community
            let mut qb =
                QueryBuilder::new("UPDATE outbox SET claim_id = NULL, next_attempt_at = now() + ");
            qb.push_bind(interval(*after));
            qb.push(", last_error = ");
            qb.push_bind(bounded_error(error));
            (qb, Finished::Retrying)
        }
        Finish::Release { after } => {
            // scope-lint: manual: push_scope adds community_id = the scope's community
            let mut qb = QueryBuilder::new(
                "UPDATE outbox SET claim_id = NULL, attempts = attempts - 1, \
                 next_attempt_at = now() + ",
            );
            qb.push_bind(interval(*after));
            (qb, Finished::Released)
        }
        Finish::Fail { error } => {
            // scope-lint: manual: push_scope adds community_id = the scope's community
            let mut qb = QueryBuilder::new(
                "UPDATE outbox SET state = 'failed', finished_at = now(), \
                 next_attempt_at = NULL, claim_id = NULL, last_error = ",
            );
            qb.push_bind(bounded_error(error));
            let finished = if exhausted {
                Finished::Exhausted
            } else {
                Finished::Failed
            };
            (qb, finished)
        }
    };
    push_scope(&mut qb, item.community, item.channel_id);
    qb.push(" AND id = ");
    qb.push_bind(item.id);
    qb.build().execute(tx.conn()).await?;
    tx.commit().await?;
    Ok(finished)
}

/// See [`OutboxStore::prune`].
pub(crate) async fn prune(
    pool: &PgPool,
    community: CommunityId,
    channel_id: Option<Uuid>,
    kind: &str,
    done_age: Duration,
    failed_age: Duration,
    limit: i64,
) -> Result<u64> {
    validate_kind(kind)?;
    let limit = limit.clamp(0, MAX_BATCH);
    if limit == 0 {
        return Ok(0);
    }
    let Some(mut tx) =
        crate::begin_community_sweep_transaction(pool, community, WriterOperation::Maintenance)
            .await?
    else {
        return Ok(0);
    };
    // scope-lint: manual: push_scope adds community_id = the scope's community
    let mut qb = QueryBuilder::<Postgres>::new("DELETE FROM outbox");
    push_scope(&mut qb, community, channel_id);
    qb.push(" AND id IN (SELECT id FROM outbox");
    push_scope(&mut qb, community, channel_id);
    push_finished(&mut qb, kind, done_age, failed_age);
    qb.push(" ORDER BY finished_at LIMIT ");
    qb.push_bind(limit);
    qb.push(")");
    let deleted = qb.build().execute(tx.conn()).await?.rows_affected();
    tx.commit().await?;
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(payload: &serde_json::Value) -> NewOutboxItem<'_> {
        NewOutboxItem {
            channel_id: None,
            kind: "test.kind",
            dedup_key: None,
            payload,
            max_attempts: 3,
            run_after: Duration::ZERO,
            expires_after: None,
        }
    }

    #[test]
    fn validation_bounds_every_stored_field() {
        let payload = serde_json::json!({"a": 1});
        assert!(validate(&item(&payload)).is_ok());

        let long_kind = "k".repeat(MAX_KIND_LEN + 1);
        let exact_kind = "k".repeat(MAX_KIND_LEN);
        let long_key = "d".repeat(MAX_DEDUP_KEY_LEN + 1);
        let exact_key = "d".repeat(MAX_DEDUP_KEY_LEN);
        let big = serde_json::Value::String("x".repeat(MAX_PAYLOAD_BYTES));
        let nul_value = serde_json::json!({"a": [1, {"b": "x\u{0}y"}]});
        let nul_key = serde_json::json!({"a\u{0}": 1});
        let cases: [(NewOutboxItem<'_>, bool); 12] = [
            (
                NewOutboxItem {
                    kind: "",
                    ..item(&payload)
                },
                false,
            ),
            (
                NewOutboxItem {
                    kind: &long_kind,
                    ..item(&payload)
                },
                false,
            ),
            (
                NewOutboxItem {
                    kind: &exact_kind,
                    ..item(&payload)
                },
                true,
            ),
            (
                NewOutboxItem {
                    dedup_key: Some(""),
                    ..item(&payload)
                },
                false,
            ),
            (
                NewOutboxItem {
                    dedup_key: Some(&long_key),
                    ..item(&payload)
                },
                false,
            ),
            (
                NewOutboxItem {
                    dedup_key: Some(&exact_key),
                    ..item(&payload)
                },
                true,
            ),
            (
                NewOutboxItem {
                    max_attempts: 0,
                    ..item(&payload)
                },
                false,
            ),
            (item(&big), false),
            (
                NewOutboxItem {
                    kind: "a\0b",
                    ..item(&payload)
                },
                false,
            ),
            (
                NewOutboxItem {
                    dedup_key: Some("a\0b"),
                    ..item(&payload)
                },
                false,
            ),
            (item(&nul_value), false),
            (item(&nul_key), false),
        ];
        for (case, ok) in cases {
            assert_eq!(validate(&case).is_ok(), ok, "{case:?}");
        }
    }

    #[test]
    fn a_write_scope_covers_only_its_own_channel_or_home() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let (channel, other) = (Uuid::new_v4(), Uuid::new_v4());
        let pubkey = nostr::Keys::generate().public_key();
        let cases = [
            (WriteScope::Community(community), Some(channel), true),
            (WriteScope::Community(community), None, true),
            (WriteScope::Channel(community, channel), Some(channel), true),
            (WriteScope::Channel(community, channel), Some(other), false),
            (WriteScope::Channel(community, channel), None, false),
            (WriteScope::Home(community), None, true),
            (WriteScope::Home(community), Some(channel), false),
            (WriteScope::User(community, pubkey), None, false),
            (WriteScope::User(community, pubkey), Some(channel), false),
        ];
        for (scope, channel_id, ok) in cases {
            assert_eq!(covers(scope, channel_id), ok, "{scope:?} {channel_id:?}");
        }
    }

    #[test]
    fn scanned_rows_map_the_nil_channel_to_home() {
        let (community, channel) = (Uuid::new_v4(), Uuid::new_v4());
        let id = CommunityId::from_uuid(community);
        assert_eq!(scope(community, channel), Scope::Channel(id, channel));
        assert_eq!(scope(community, HOME_CHANNEL_ID), Scope::Home(id));
    }

    #[test]
    fn intervals_are_whole_microseconds_and_capped() {
        assert_eq!(
            interval(Duration::from_nanos(1_500_999)),
            Duration::from_micros(1_500)
        );
        assert_eq!(interval(Duration::MAX), MAX_INTERVAL);
        assert_eq!(interval(Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn errors_lose_nul_and_are_cut_to_the_column_bound() {
        let long = "é".repeat(MAX_ERROR_LEN + 10);
        assert_eq!(bounded_error(&long).chars().count(), MAX_ERROR_LEN);
        assert_eq!(bounded_error("short"), "short");
        assert_eq!(bounded_error("a\0b"), "a\u{FFFD}b");
        let nul_at_bound = format!("{}\0", "x".repeat(MAX_ERROR_LEN - 1));
        assert!(bounded_error(&nul_at_bound).ends_with('\u{FFFD}'));
    }
}
