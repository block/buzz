//! The generic transactional outbox.
//!
//! A writer queues an item with [`enqueue_in_transaction`] in the admitted
//! transaction that makes the change, so the change and its follow-up work
//! commit or roll back together. A worker for the item's `kind` claims due
//! items with [`claim_due`], does the work, and ends each claim with
//! [`finish`]. [`prune`] removes finished items once they are old enough.
//!
//! Delivery is at least once. A claim leases its items: it moves each item's
//! `next_attempt_at` to the end of the lease and stamps it with a new claim
//! id. A worker that dies leaves its items due again when the lease ends, and
//! [`finish`] changes an item only while it still carries the claim id the
//! worker was given, so a worker whose lease was taken over changes nothing.
//!
//! Every statement here runs under community admission
//! (`docs/database.md`): writers pass their [`AdmittedTx`], and the claim,
//! finish and prune paths admit one community at a time. A community whose
//! deletion has started is skipped; its rows go with the deletion purge.
//!
//! The SQL avoids `RETURNING`, `= ANY`, casts and partial indexes where that
//! is cheap, so the queue stays portable to other stores.

use std::time::Duration;

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::observability::WriterOperation;
use crate::{AdmittedTx, DbError, Result};

/// Longest `kind`, in characters. The table checks the same bound.
pub const MAX_KIND_LEN: usize = 64;

/// Longest `dedup_key`, in characters. The table checks the same bound.
pub const MAX_DEDUP_KEY_LEN: usize = 255;

/// Longest stored error message, in characters. Longer messages are cut.
pub const MAX_ERROR_LEN: usize = 1024;

/// Largest payload, in bytes of its JSON text.
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// Most items one claim or one community's prune touches.
pub const MAX_BATCH: i64 = 1000;

/// Longest delay, lease, or age these functions accept. Longer ones are cut
/// to it.
pub const MAX_INTERVAL: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Channel id stored for an item that belongs to no channel.
const NO_CHANNEL: Uuid = Uuid::nil();

/// Communities a claim may pass over because their deletion fenced them
/// between candidate selection and admission, or another worker holds all of
/// their due items.
const CLAIM_COMMUNITY_CANDIDATES: usize = 8;

/// Communities one [`prune`] call visits.
const PRUNE_COMMUNITIES: i64 = 16;

/// An item to queue.
#[derive(Debug, Clone)]
pub struct NewOutboxItem<'a> {
    /// Channel the item belongs to, or `None` for community-level work.
    pub channel_id: Option<Uuid>,
    /// Which worker handles the item. 1 to [`MAX_KIND_LEN`] characters.
    pub kind: &'a str,
    /// When set, at most one item of this community and kind holds the key
    /// at a time, until [`finish`] deletes the item or [`prune`] removes it.
    /// 1 to [`MAX_DEDUP_KEY_LEN`] characters.
    pub dedup_key: Option<&'a str>,
    /// Data the worker needs. Stored as given and never queried. At most
    /// [`MAX_PAYLOAD_BYTES`] of JSON text.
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
    /// still carries this id.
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

/// The result of one [`claim_due`] call. Every item belongs to one
/// community.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Claim {
    /// Items leased to the caller, oldest due first.
    pub items: Vec<ClaimedItem>,
    /// Due items that expired or used every attempt; they are now failed.
    pub abandoned: Vec<AbandonedItem>,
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
    /// The worker did not attempt the work, for example because it is
    /// shutting down. The item is due again now and the attempt is not
    /// counted.
    Release,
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
    /// The item is due again later.
    Retrying,
    /// The item is due again now.
    Released,
    /// The item failed.
    Failed,
    /// The item failed because it was on its last attempt.
    Exhausted,
    /// Nothing changed: the claim no longer holds the item (its lease ended
    /// and another claim took it, or it was finished already), or the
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

/// `error` cut to [`MAX_ERROR_LEN`] characters.
fn bounded_error(error: &str) -> String {
    error.chars().take(MAX_ERROR_LEN).collect()
}

fn validate_kind(kind: &str) -> Result<()> {
    let len = kind.chars().count();
    if len == 0 || len > MAX_KIND_LEN {
        return Err(invalid(format!(
            "outbox kind must be 1 to {MAX_KIND_LEN} characters"
        )));
    }
    Ok(())
}

fn validate(item: &NewOutboxItem<'_>) -> Result<()> {
    validate_kind(item.kind)?;
    if let Some(key) = item.dedup_key {
        let len = key.chars().count();
        if len == 0 || len > MAX_DEDUP_KEY_LEN {
            return Err(invalid(format!(
                "outbox dedup key must be 1 to {MAX_DEDUP_KEY_LEN} characters"
            )));
        }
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
    Ok(())
}

/// Append ` IN (v1, v2, ...)` for `values`, which must not be empty.
fn push_in_list(qb: &mut QueryBuilder<Postgres>, values: &[&str]) {
    qb.push(" IN (");
    let mut separated = qb.separated(", ");
    for value in values {
        separated.push_bind(*value);
    }
    qb.push(")");
}

/// Queue `item` in `tx`'s community. Returns `false`, queuing nothing, when
/// an item of the same kind already holds its dedup key.
///
/// The item is due `item.run_after` after the transaction's start, by the
/// database clock. Its id is a new UUIDv7.
pub async fn enqueue_in_transaction(tx: &mut AdmittedTx, item: &NewOutboxItem<'_>) -> Result<bool> {
    validate(item)?;
    let community = tx.community();
    let inserted = sqlx::query(
        "INSERT INTO outbox \
         (community_id, channel_id, id, kind, dedup_key, payload, state, attempts, \
          max_attempts, next_attempt_at, expires_at, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, 'pending', 0, $7, now() + $8, now() + $9, now()) \
         ON CONFLICT DO NOTHING",
    )
    .bind(community.as_uuid())
    .bind(item.channel_id.unwrap_or(NO_CHANNEL))
    .bind(Uuid::now_v7())
    .bind(item.kind)
    .bind(item.dedup_key)
    .bind(item.payload)
    .bind(item.max_attempts)
    .bind(interval(item.run_after))
    .bind(item.expires_after.map(interval))
    .execute(tx.conn())
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// The community holding the earliest due item of `kinds`, among active
/// communities not in `skip`.
async fn due_community(pool: &PgPool, kinds: &[&str], skip: &[Uuid]) -> Result<Option<Uuid>> {
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT o.community_id FROM outbox o \
         JOIN communities c ON c.id = o.community_id \
         WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL \
           AND o.state = 'pending' AND o.next_attempt_at <= now() AND o.kind",
    );
    push_in_list(&mut qb, kinds);
    if !skip.is_empty() {
        qb.push(" AND o.community_id NOT IN (");
        let mut separated = qb.separated(", ");
        for community in skip {
            separated.push_bind(*community);
        }
        qb.push(")");
    }
    qb.push(" ORDER BY o.next_attempt_at LIMIT 1");
    Ok(qb.build_query_scalar::<Uuid>().fetch_optional(pool).await?)
}

/// A due row a claim locked.
type DueRow = (
    Uuid,              // channel_id
    Uuid,              // id
    String,            // kind
    serde_json::Value, // payload
    i32,               // attempts
    i32,               // max_attempts
    DateTime<Utc>,     // created_at
    bool,              // expired
);

/// Lease up to `limit` due items of `kinds` from one active community,
/// oldest due first, for `lease`. Due items that expired or used every
/// attempt are failed instead and reported in [`Claim::abandoned`].
///
/// Returns an empty claim when no active community has due items that
/// another worker has not locked.
pub async fn claim_due(
    pool: &PgPool,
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
    let lease = interval(lease);
    let mut refused: Vec<Uuid> = Vec::new();
    for _ in 0..CLAIM_COMMUNITY_CANDIDATES {
        let Some(id) = due_community(pool, kinds, &refused).await? else {
            return Ok(Claim::default());
        };
        let community = CommunityId::from_uuid(id);
        let Some(mut tx) =
            crate::begin_community_sweep_transaction(pool, community, WriterOperation::Maintenance)
                .await?
        else {
            refused.push(id);
            continue;
        };
        let claim = claim_in_community(&mut tx, kinds, limit, lease).await?;
        if claim.items.is_empty() && claim.abandoned.is_empty() {
            // Another worker holds every due item of this community.
            tx.rollback().await?;
            refused.push(id);
            continue;
        }
        tx.commit().await?;
        return Ok(claim);
    }
    Ok(Claim::default())
}

async fn claim_in_community(
    tx: &mut AdmittedTx,
    kinds: &[&str],
    limit: i64,
    lease: Duration,
) -> Result<Claim> {
    let community = tx.community();
    let mut qb = QueryBuilder::<Postgres>::new(
        "SELECT channel_id, id, kind, payload, attempts, max_attempts, created_at, \
                (expires_at IS NOT NULL AND expires_at <= now()) AS expired \
         FROM outbox WHERE community_id = ",
    );
    qb.push_bind(community.as_uuid());
    qb.push(" AND state = 'pending' AND next_attempt_at <= now() AND kind");
    push_in_list(&mut qb, kinds);
    qb.push(" ORDER BY next_attempt_at LIMIT ");
    qb.push_bind(limit);
    qb.push(" FOR UPDATE SKIP LOCKED");
    let rows: Vec<DueRow> = qb.build_query_as().fetch_all(tx.conn()).await?;

    let claim_id = Uuid::now_v7();
    let mut claim = Claim::default();
    let mut leased: Vec<(Uuid, Uuid)> = Vec::new();
    let mut failed: Vec<(Uuid, Uuid, AbandonReason)> = Vec::new();
    for (channel_id, id, kind, payload, attempts, max_attempts, created_at, expired) in rows {
        let reason = if expired {
            Some(AbandonReason::Expired)
        } else if attempts >= max_attempts {
            Some(AbandonReason::Exhausted)
        } else {
            None
        };
        if let Some(reason) = reason {
            failed.push((channel_id, id, reason));
            claim.abandoned.push(AbandonedItem {
                kind,
                reason,
                created_at,
            });
            continue;
        }
        leased.push((channel_id, id));
        claim.items.push(ClaimedItem {
            community,
            channel_id: (channel_id != NO_CHANNEL).then_some(channel_id),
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
        let keys: Vec<(Uuid, Uuid)> = failed
            .iter()
            .filter(|(_, _, r)| *r == reason)
            .map(|(channel, id, _)| (*channel, *id))
            .collect();
        if keys.is_empty() {
            continue;
        }
        let mut qb = QueryBuilder::<Postgres>::new(
            "UPDATE outbox SET state = 'failed', finished_at = now(), \
             next_attempt_at = NULL, claim_id = NULL, last_error = ",
        );
        qb.push_bind(reason.as_str());
        qb.push(" WHERE community_id = ");
        qb.push_bind(community.as_uuid());
        push_keys(&mut qb, keys);
        qb.build().execute(tx.conn()).await?;
    }

    if !leased.is_empty() {
        let mut qb = QueryBuilder::<Postgres>::new("UPDATE outbox SET claim_id = ");
        qb.push_bind(claim_id);
        qb.push(", attempts = attempts + 1, next_attempt_at = now() + ");
        qb.push_bind(lease);
        qb.push(" WHERE community_id = ");
        qb.push_bind(community.as_uuid());
        push_keys(&mut qb, leased);
        qb.build().execute(tx.conn()).await?;
    }
    Ok(claim)
}

/// Append ` AND (channel_id, id) IN ((c1, i1), ...)` for `keys`, which must
/// not be empty.
fn push_keys(qb: &mut QueryBuilder<Postgres>, keys: Vec<(Uuid, Uuid)>) {
    qb.push(" AND (channel_id, id) IN");
    qb.push_tuples(keys, |mut tuple, (channel, id)| {
        tuple.push_bind(channel).push_bind(id);
    });
}

/// End `item`'s claim as `finish` says, in one admitted transaction.
///
/// Changes nothing and returns [`Finished::Lost`] when the item no longer
/// carries `item.claim_id`, or when the community's deletion has started.
pub async fn finish(pool: &PgPool, item: &ClaimedItem, finish: Finish) -> Result<Finished> {
    let Some(mut tx) = crate::begin_community_sweep_transaction(
        pool,
        item.community,
        WriterOperation::Maintenance,
    )
    .await?
    else {
        return Ok(Finished::Lost);
    };
    // A retry on the last attempt fails the item instead.
    let exhausted = matches!(finish, Finish::Retry { .. }) && item.attempt >= item.max_attempts;
    let finish = match finish {
        Finish::Retry { error, .. } if exhausted => Finish::Fail { error },
        finish => finish,
    };
    let (sql, finished, value) = match &finish {
        Finish::Done { keep: false } => ("DELETE FROM outbox", Finished::Done, None),
        Finish::Done { keep: true } => (
            "UPDATE outbox SET state = 'done', finished_at = now(), next_attempt_at = NULL, \
             claim_id = NULL, last_error = NULL",
            Finished::Done,
            None,
        ),
        Finish::Retry { error, .. } => (
            "UPDATE outbox SET claim_id = NULL, next_attempt_at = now() + $6, last_error = $5",
            Finished::Retrying,
            Some(bounded_error(error)),
        ),
        Finish::Release => (
            "UPDATE outbox SET claim_id = NULL, next_attempt_at = now(), \
             attempts = attempts - 1",
            Finished::Released,
            None,
        ),
        Finish::Fail { error } => (
            "UPDATE outbox SET state = 'failed', finished_at = now(), next_attempt_at = NULL, \
             claim_id = NULL, last_error = $5",
            if exhausted {
                Finished::Exhausted
            } else {
                Finished::Failed
            },
            Some(bounded_error(error)),
        ),
    };
    let statement = format!(
        "{sql} WHERE community_id = $1 AND channel_id = $2 AND id = $3 AND claim_id = $4 \
         AND state = 'pending'"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(statement))
        .bind(item.community.as_uuid())
        .bind(item.channel_id.unwrap_or(NO_CHANNEL))
        .bind(item.id)
        .bind(item.claim_id);
    if let Some(value) = value {
        query = query.bind(value);
    }
    if let Finish::Retry { after, .. } = &finish {
        query = query.bind(interval(*after));
    }
    let changed = query.execute(tx.conn()).await?.rows_affected();
    if changed == 0 {
        tx.rollback().await?;
        return Ok(Finished::Lost);
    }
    tx.commit().await?;
    Ok(finished)
}

/// Delete up to `limit` finished items of `kind` per community: done items
/// finished more than `done_age` ago and failed items finished more than
/// `failed_age` ago. Visits at most 16 active communities per call and
/// returns how many items it deleted; call it again while that is nonzero.
pub async fn prune(
    pool: &PgPool,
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
    let (done_age, failed_age) = (interval(done_age), interval(failed_age));
    let newest = done_age.min(failed_age);
    // Parameters $2 to $5 are shared by both statements. The redundant
    // `newest` bound lets the planner use the `finished_at` index.
    let finished_filter = "kind = $2 AND finished_at < now() - $5 \
         AND ((state = 'done' AND finished_at < now() - $3) \
              OR (state = 'failed' AND finished_at < now() - $4))";
    let candidates: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT DISTINCT community_id FROM outbox \
         WHERE {finished_filter} \
           AND community_id IN ( \
               SELECT id FROM communities \
               WHERE deletion_state = 'active' AND deleted_at IS NULL) \
         LIMIT $1"
    )))
    .bind(PRUNE_COMMUNITIES)
    .bind(kind)
    .bind(done_age)
    .bind(failed_age)
    .bind(newest)
    .fetch_all(pool)
    .await?;

    let delete = format!(
        "DELETE FROM outbox WHERE community_id = $1 AND (channel_id, id) IN ( \
             SELECT channel_id, id FROM outbox \
             WHERE community_id = $1 AND {finished_filter} \
             ORDER BY finished_at LIMIT $6)"
    );
    let mut deleted = 0;
    for id in candidates {
        let Some(mut tx) = crate::begin_community_sweep_transaction(
            pool,
            CommunityId::from_uuid(id),
            WriterOperation::Maintenance,
        )
        .await?
        else {
            continue;
        };
        deleted += sqlx::query(sqlx::AssertSqlSafe(delete.clone()))
            .bind(id)
            .bind(kind)
            .bind(done_age)
            .bind(failed_age)
            .bind(newest)
            .bind(limit)
            .execute(tx.conn())
            .await?
            .rows_affected();
        tx.commit().await?;
    }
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
        let cases: [(NewOutboxItem<'_>, bool); 8] = [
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
        ];
        for (case, ok) in cases {
            assert_eq!(validate(&case).is_ok(), ok, "{case:?}");
        }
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
    fn errors_are_cut_to_the_column_bound() {
        let long = "é".repeat(MAX_ERROR_LEN + 10);
        assert_eq!(bounded_error(&long).chars().count(), MAX_ERROR_LEN);
        assert_eq!(bounded_error("short"), "short");
    }
}
