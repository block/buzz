//! Operator-global NIP-FI command replay seen-set and durable disconnect store.
//!
//! Replaces the Redis command replay / deny persistence (`ACCEPT_SCRIPT`) so
//! disconnect durability lives in PostgreSQL while Redis carries cross-pod
//! pub/sub only.
//!
//! ## Lock ordering
//!
//! Every write in [`Db::claim_nip_fi_disconnect`] acquires:
//! 1. Exclusive per-`(mode, issuer)` advisory lock ([`lock_nip_fi_issuer`]),
//! 2. Exclusive per-`(mode, issuer, target)` advisory lock
//!    ([`lock_nip_fi_target_exclusive`]).
//!
//! Deferred-action release transactions acquire only shared per-`(mode, issuer, target)`
//! advisory locks ([`lock_nip_fi_targets_shared`]) in deterministic sorted
//! `(mode, target)` order and never take the issuer lock, keeping the lock
//! graph acyclic.
//!
//! ## Active vs. historical rows
//!
//! At most one row with `is_active = true` exists per `(mode, issuer, target_pubkey)`,
//! enforced by `idx_nip_fi_disconnects_active_target`.  Active commands merge
//! into that row in place (`max(until)`, whole-key wins over cutoff, larger
//! cutoff wins, `max(recorded_at)`, `max(retain_until)`).  Expired rows are
//! demoted to `is_active = false` and never overwritten, and past-`until`
//! commands insert immutable `is_active = false` historical rows without
//! touching the active row or active cap.

use buzz_datastore_tracing::datastore_span;
use chrono::{DateTime, Duration, Utc};
use sqlx::{PgConnection, Row};

use crate::error::{DbError, Result};
use crate::observability::WriterOperation;
use crate::Db;

/// Default maximum retained (`is_active = false`) disconnect records per
/// `(mode, issuer)`.
pub const DEFAULT_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER: i64 = 50_000;

/// Minimum connection lifetime floor applied when sizing `retain_until_secs`,
/// matching `ceil(max(recorded_at, until)) + max(L, 60s) + drift`.
pub const MIN_DISCONNECT_LIFETIME_SECS: i64 = 60;

/// Fixed clock-drift cushion added on top of the 500 ppm proportional margin.
pub const DRIFT_RETENTION_CUSHION_SECS: i64 = 60;

/// Maximum expired replay rows pruned inline per `(mode, issuer)` command write.
const INLINE_REPLAY_PRUNE_LIMIT: i64 = 128;

/// NIP-FI operating mode namespace in `nip_fi_command_replays` and
/// `nip_fi_disconnects`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NipFiDisconnectMode {
    /// Enforce mode (real production disconnects).
    Enforce,
    /// Shadow mode (observation-only disconnects, isolated from enforce unless
    /// explicitly bridged).
    Shadow,
}

impl NipFiDisconnectMode {
    /// Canonical database value stored in the `mode` column.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enforce => "enforce",
            Self::Shadow => "shadow",
        }
    }
}

/// Authenticated NIP-FI disconnect command submitted to PostgreSQL.
#[derive(Debug, Clone, Copy)]
pub struct NipFiCommandClaim<'a> {
    /// Exact `iss` URI of the command.
    pub issuer: &'a str,
    /// The command's `jti`.
    pub jti: &'a str,
    /// Replay retention TTL in seconds (caller clamps to protocol bounds).
    pub ttl_secs: u64,
    /// 32-byte target Nostr public key.
    pub target_pubkey: [u8; 32],
    /// Optional `revoke_through` cutoff in Unix seconds (`None` = whole key).
    pub revoke_through: Option<i64>,
    /// Exact `until` seconds since the Unix epoch.
    pub until_secs: i64,
    /// Exact `until` sub-second nanoseconds (`0..1_000_000_000`).
    pub until_nanos: i32,
    /// Per-issuer cap on active (`is_active = true`) rows.
    pub active_capacity: i64,
    /// Per-issuer cap on retained historical (`is_active = false`) rows.
    pub retained_capacity: i64,
    /// Configured `max_connection_lifetime_secs` used to size `retain_until_secs`.
    pub max_connection_lifetime_secs: i64,
}

/// Outcome of [`Db::claim_nip_fi_disconnect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NipFiClaimOutcome {
    /// `(mode, issuer, jti)` was newly claimed and the disconnect record persisted.
    Claimed,
    /// `(mode, issuer, jti)` was already claimed and unexpired. Nothing was written.
    Replay,
    /// Active or retained per-issuer capacity was exhausted. Nothing was written.
    Full,
}

/// One stored active disconnect entry loaded for deny-map restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredNipFiDeny {
    /// Raw target public key bytes stored in `target_pubkey`.
    pub target_pubkey: Vec<u8>,
    /// Exact `until` seconds since the Unix epoch.
    pub until_secs: i64,
    /// Exact `until` sub-second nanoseconds.
    pub until_nanos: i32,
    /// Optional `revoke_through` cutoff (`None` = whole key).
    pub revoke_through: Option<i64>,
}

/// Compute `retain_until_secs = ceil(max(recorded_at, until)) + max(L, 60s) + drift`.
pub fn compute_retain_until_secs(
    recorded_at_secs: i64,
    recorded_at_nanos: i32,
    until_secs: i64,
    until_nanos: i32,
    max_connection_lifetime_secs: i64,
) -> i64 {
    let (max_s, max_n) = if (recorded_at_secs, recorded_at_nanos) >= (until_secs, until_nanos) {
        (recorded_at_secs, recorded_at_nanos)
    } else {
        (until_secs, until_nanos)
    };
    let ceil_max_secs = if max_n > 0 {
        max_s.saturating_add(1)
    } else {
        max_s
    };
    let lifetime = max_connection_lifetime_secs.max(MIN_DISCONNECT_LIFETIME_SECS);
    let drift =
        ((lifetime as u64).div_ceil(2_000) as i64).saturating_add(DRIFT_RETENTION_CUSHION_SECS);
    ceil_max_secs.saturating_add(lifetime).saturating_add(drift)
}

/// Read the durable storage clock (`clock_timestamp()`) on an open connection,
/// returning `(ts, secs, nanos)` with `nanos` in `0..1_000_000_000`.
pub async fn storage_clock_now_on(conn: &mut PgConnection) -> Result<(DateTime<Utc>, i64, i32)> {
    let row = sqlx::query(
        "SELECT ts, \
                FLOOR(EXTRACT(EPOCH FROM ts))::bigint AS secs, \
                FLOOR((EXTRACT(EPOCH FROM ts) - FLOOR(EXTRACT(EPOCH FROM ts))) * 1000000000)::int AS nanos \
         FROM (SELECT clock_timestamp() AS ts) t",
    )
    .fetch_one(conn)
    .await?;
    Ok((
        row.try_get("ts")?,
        row.try_get("secs")?,
        row.try_get("nanos")?,
    ))
}

/// Acquire the exclusive per-`(mode, issuer)` advisory lock.
pub async fn lock_nip_fi_issuer(
    conn: &mut PgConnection,
    mode: NipFiDisconnectMode,
    issuer: &str,
) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
             hashtextextended('buzz_nip_fi_issuer:' || $1 || ':' || $2, 0))",
    )
    .bind(mode.as_str())
    .bind(issuer)
    .execute(conn)
    .await?;
    Ok(())
}

/// Acquire the exclusive per-`(mode, issuer, target)` advisory lock.
pub async fn lock_nip_fi_target_exclusive(
    conn: &mut PgConnection,
    mode: NipFiDisconnectMode,
    issuer: &str,
    target: &[u8; 32],
) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(\
             hashtextextended('buzz_nip_fi_target:' || $1 || ':' || $2 || ':' || encode($3, 'hex'), 0))",
    )
    .bind(mode.as_str())
    .bind(issuer)
    .bind(target.as_slice())
    .execute(conn)
    .await?;
    Ok(())
}

/// Acquire shared per-`(mode, issuer, target)` advisory locks in deterministic
/// sorted `(mode, target)` order.
///
/// Used by deferred-action release transactions so concurrent releases never
/// block each other while any concurrent disconnect waits for an in-flight
/// release past its fence check before committing and answering `200`.
pub async fn lock_nip_fi_targets_shared(
    conn: &mut PgConnection,
    modes: &[NipFiDisconnectMode],
    issuer: &str,
    author: &[u8; 32],
    owner: Option<[u8; 32]>,
) -> Result<()> {
    let mut keys: Vec<(NipFiDisconnectMode, &[u8; 32])> = Vec::with_capacity(modes.len() * 2);
    for &mode in modes {
        keys.push((mode, author));
        if let Some(ref owner) = owner {
            if owner != author {
                keys.push((mode, owner));
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();
    for (mode, target) in keys {
        sqlx::query(
            "SELECT pg_advisory_xact_lock_shared(\
                 hashtextextended('buzz_nip_fi_target:' || $1 || ':' || $2 || ':' || encode($3, 'hex'), 0))",
        )
        .bind(mode.as_str())
        .bind(issuer)
        .bind(target.as_slice())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

impl Db {
    /// Read the current time from the durable storage clock (`clock_timestamp()`),
    /// returning `(secs, nanos)` with `nanos` in `0..1_000_000_000`.
    #[datastore_span(name = "storage_clock_now", system = "postgresql")]
    pub async fn storage_clock_now(&self) -> Result<(i64, i32)> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Authorization)
                .await?;
        let (_, secs, nanos) = storage_clock_now_on(&mut conn).await?;
        Ok((secs, nanos))
    }

    /// Atomically check command replay, demote expired active entries, enforce
    /// active/retained per-issuer capacities, merge or insert the disconnect
    /// row, and claim `(mode, issuer, jti)` in one transaction.
    ///
    /// Samples `clock_timestamp()` after acquiring the per-`(mode, issuer)` and
    /// per-`(mode, issuer, target)` advisory locks so lock waits never skew
    /// `recorded_at` or expiry checks backward.
    #[datastore_span(name = "claim_nip_fi_disconnect", system = "postgresql")]
    pub async fn claim_nip_fi_disconnect(
        &self,
        mode: NipFiDisconnectMode,
        claim: &NipFiCommandClaim<'_>,
    ) -> Result<NipFiClaimOutcome> {
        if !(0..1_000_000_000).contains(&claim.until_nanos) {
            return Err(DbError::InvalidData(format!(
                "invalid until_nanos: {}",
                claim.until_nanos
            )));
        }
        if let Some(c) = claim.revoke_through {
            if DateTime::from_timestamp(c, 0).is_none() {
                return Err(DbError::InvalidData(format!(
                    "out-of-range revoke_through: {c}"
                )));
            }
        }
        if claim.active_capacity <= 0 || claim.retained_capacity <= 0 {
            return Err(DbError::InvalidData(
                "disconnect capacities must be positive".to_string(),
            ));
        }

        let mode_str = mode.as_str();
        let connection =
            crate::observability::acquire_writer(&self.pool, WriterOperation::EventWrite).await?;
        let mut tx = sqlx::Transaction::begin(connection, None).await?;

        // Lock order: (mode, issuer) -> (mode, issuer, target).
        lock_nip_fi_issuer(&mut tx, mode, claim.issuer).await?;
        lock_nip_fi_target_exclusive(&mut tx, mode, claim.issuer, &claim.target_pubkey).await?;

        // Sample clock_timestamp() after acquiring locks.
        let (now_ts, now_secs, now_nanos) = storage_clock_now_on(&mut tx).await?;

        // 1. Replay check before any mutation.
        let already_claimed: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM nip_fi_command_replays \
                 WHERE mode = $1 AND issuer = $2 AND jti = $3 \
                   AND expires_at > $4 \
             )",
        )
        .bind(mode_str)
        .bind(claim.issuer)
        .bind(claim.jti)
        .bind(now_ts)
        .fetch_one(&mut *tx)
        .await?;
        if already_claimed {
            return Ok(NipFiClaimOutcome::Replay);
        }

        // 2. Demote expired active rows for (mode, issuer) to historical without
        // overwriting or deleting them so expired whole-key fences survive for
        // deferred-action consumers.
        sqlx::query(
            "UPDATE nip_fi_disconnects \
             SET is_active = false \
             WHERE mode = $1 AND issuer = $2 \
               AND is_active \
               AND (until_secs, until_nanos) <= ($3, $4)",
        )
        .bind(mode_str)
        .bind(claim.issuer)
        .bind(now_secs)
        .bind(now_nanos)
        .execute(&mut *tx)
        .await?;

        let retain_until_secs = compute_retain_until_secs(
            now_secs,
            now_nanos,
            claim.until_secs,
            claim.until_nanos,
            claim.max_connection_lifetime_secs,
        );
        let incoming_active = (claim.until_secs, claim.until_nanos) > (now_secs, now_nanos);

        if incoming_active {
            // 3a. Active command: merge into the single active row for
            // (mode, issuer, target) if one exists, otherwise enforce active cap
            // and insert a new active row.
            let existing = sqlx::query(
                "SELECT id, revoke_through, recorded_at_secs, recorded_at_nanos, \
                        until_secs, until_nanos, retain_until_secs \
                 FROM nip_fi_disconnects \
                 WHERE mode = $1 AND issuer = $2 AND target_pubkey = $3 AND is_active",
            )
            .bind(mode_str)
            .bind(claim.issuer)
            .bind(claim.target_pubkey.as_slice())
            .fetch_optional(&mut *tx)
            .await?;

            if let Some(row) = existing {
                let row_id: i64 = row.try_get("id")?;
                let existing_cutoff: Option<i64> = row.try_get("revoke_through")?;
                let existing_rec_secs: i64 = row.try_get("recorded_at_secs")?;
                let existing_rec_nanos: i32 = row.try_get("recorded_at_nanos")?;
                let existing_until_secs: i64 = row.try_get("until_secs")?;
                let existing_until_nanos: i32 = row.try_get("until_nanos")?;
                let existing_retain_until: i64 = row.try_get("retain_until_secs")?;

                // Verify stored cutoff is representable before mutating,
                // mirroring ACCEPT_SCRIPT's unreadable-cutoff check.
                if let Some(c) = existing_cutoff {
                    if DateTime::from_timestamp(c, 0).is_none() {
                        return Err(DbError::InvalidData(format!(
                            "unreadable stored revoke_through: {c}"
                        )));
                    }
                }

                // DenyEntry::merge: whole-key wins over cutoff; later cutoff wins.
                let merged_cutoff = match (existing_cutoff, claim.revoke_through) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                let (merged_until_secs, merged_until_nanos) =
                    if (existing_until_secs, existing_until_nanos)
                        >= (claim.until_secs, claim.until_nanos)
                    {
                        (existing_until_secs, existing_until_nanos)
                    } else {
                        (claim.until_secs, claim.until_nanos)
                    };
                let (merged_rec_secs, merged_rec_nanos) =
                    if (existing_rec_secs, existing_rec_nanos) >= (now_secs, now_nanos) {
                        (existing_rec_secs, existing_rec_nanos)
                    } else {
                        (now_secs, now_nanos)
                    };
                let merged_retain_until = existing_retain_until.max(retain_until_secs);

                sqlx::query(
                    "UPDATE nip_fi_disconnects \
                     SET revoke_through = $2, \
                         recorded_at_secs = $3, \
                         recorded_at_nanos = $4, \
                         until_secs = $5, \
                         until_nanos = $6, \
                         retain_until_secs = $7 \
                     WHERE id = $1",
                )
                .bind(row_id)
                .bind(merged_cutoff)
                .bind(merged_rec_secs)
                .bind(merged_rec_nanos)
                .bind(merged_until_secs)
                .bind(merged_until_nanos)
                .bind(merged_retain_until)
                .execute(&mut *tx)
                .await?;
            } else {
                let active_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM nip_fi_disconnects \
                     WHERE mode = $1 AND issuer = $2 AND is_active",
                )
                .bind(mode_str)
                .bind(claim.issuer)
                .fetch_one(&mut *tx)
                .await?;

                if active_count >= claim.active_capacity {
                    return Ok(NipFiClaimOutcome::Full);
                }

                sqlx::query(
                    "INSERT INTO nip_fi_disconnects ( \
                         mode, issuer, target_pubkey, is_active, revoke_through, \
                         recorded_at_secs, recorded_at_nanos, \
                         until_secs, until_nanos, retain_until_secs \
                     ) VALUES ($1, $2, $3, true, $4, $5, $6, $7, $8, $9)",
                )
                .bind(mode_str)
                .bind(claim.issuer)
                .bind(claim.target_pubkey.as_slice())
                .bind(claim.revoke_through)
                .bind(now_secs)
                .bind(now_nanos)
                .bind(claim.until_secs)
                .bind(claim.until_nanos)
                .bind(retain_until_secs)
                .execute(&mut *tx)
                .await?;
            }
        } else {
            // 3b. Past-until command: never touches the active row or active cap.
            // Insert an immutable historical row (is_active = false) unless an
            // existing row for (mode, issuer, target) already fences every
            // admission this command fences and stays retained at least as long.
            let already_dominated: bool = sqlx::query_scalar(
                "SELECT EXISTS( \
                     SELECT 1 FROM nip_fi_disconnects \
                     WHERE mode = $1 AND issuer = $2 AND target_pubkey = $3 \
                       AND (revoke_through IS NULL \
                            OR ($4::bigint IS NOT NULL AND revoke_through >= $4)) \
                       AND (($5, $6) <= (recorded_at_secs, recorded_at_nanos) \
                            OR ($5, $6) < (until_secs, until_nanos)) \
                       AND retain_until_secs >= $7 \
                 )",
            )
            .bind(mode_str)
            .bind(claim.issuer)
            .bind(claim.target_pubkey.as_slice())
            .bind(claim.revoke_through)
            .bind(now_secs)
            .bind(now_nanos)
            .bind(retain_until_secs)
            .fetch_one(&mut *tx)
            .await?;

            if !already_dominated {
                let retained_count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM nip_fi_disconnects \
                     WHERE mode = $1 AND issuer = $2 AND NOT is_active",
                )
                .bind(mode_str)
                .bind(claim.issuer)
                .fetch_one(&mut *tx)
                .await?;

                if retained_count >= claim.retained_capacity {
                    return Ok(NipFiClaimOutcome::Full);
                }

                sqlx::query(
                    "INSERT INTO nip_fi_disconnects ( \
                         mode, issuer, target_pubkey, is_active, revoke_through, \
                         recorded_at_secs, recorded_at_nanos, \
                         until_secs, until_nanos, retain_until_secs \
                     ) VALUES ($1, $2, $3, false, $4, $5, $6, $7, $8, $9)",
                )
                .bind(mode_str)
                .bind(claim.issuer)
                .bind(claim.target_pubkey.as_slice())
                .bind(claim.revoke_through)
                .bind(now_secs)
                .bind(now_nanos)
                .bind(claim.until_secs)
                .bind(claim.until_nanos)
                .bind(retain_until_secs)
                .execute(&mut *tx)
                .await?;
            }
        }

        // 4. Record the replay claim and prune a small batch of expired replay
        // rows for this (mode, issuer).
        let ttl = i64::try_from(claim.ttl_secs).unwrap_or(i64::MAX);
        let expires_at = now_ts + Duration::seconds(ttl);
        sqlx::query(
            "INSERT INTO nip_fi_command_replays (mode, issuer, jti, expires_at) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (mode, issuer, jti) \
             DO UPDATE SET expires_at = EXCLUDED.expires_at",
        )
        .bind(mode_str)
        .bind(claim.issuer)
        .bind(claim.jti)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "DELETE FROM nip_fi_command_replays \
             WHERE ctid IN ( \
                 SELECT ctid FROM nip_fi_command_replays \
                 WHERE mode = $1 AND issuer = $2 AND expires_at <= $3 \
                 LIMIT $4 \
             )",
        )
        .bind(mode_str)
        .bind(claim.issuer)
        .bind(now_ts)
        .bind(INLINE_REPLAY_PRUNE_LIMIT)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        Ok(NipFiClaimOutcome::Claimed)
    }

    /// Load every active (`is_active = true` and `until > now`) disconnect
    /// entry for `(mode, issuer)` from the writer pool for deny-map restoration.
    #[datastore_span(name = "load_active_nip_fi_denies", system = "postgresql")]
    pub async fn load_active_nip_fi_denies(
        &self,
        mode: NipFiDisconnectMode,
        issuer: &str,
        now_secs: i64,
        now_nanos: i32,
    ) -> Result<Vec<StoredNipFiDeny>> {
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Authorization)
                .await?;
        let rows = sqlx::query(
            "SELECT target_pubkey, until_secs, until_nanos, revoke_through \
             FROM nip_fi_disconnects \
             WHERE mode = $1 AND issuer = $2 \
               AND is_active \
               AND (until_secs, until_nanos) > ($3, $4)",
        )
        .bind(mode.as_str())
        .bind(issuer)
        .bind(now_secs)
        .bind(now_nanos)
        .fetch_all(&mut *conn)
        .await?;

        rows.into_iter()
            .map(|row| {
                Ok(StoredNipFiDeny {
                    target_pubkey: row.try_get("target_pubkey")?,
                    until_secs: row.try_get("until_secs")?,
                    until_nanos: row.try_get("until_nanos")?,
                    revoke_through: row.try_get("revoke_through")?,
                })
            })
            .collect()
    }

    /// Delete up to `limit` expired rows from `nip_fi_command_replays`.
    #[datastore_span(name = "prune_expired_nip_fi_command_replays", system = "postgresql")]
    pub async fn prune_expired_nip_fi_command_replays(&self, limit: i64) -> Result<u64> {
        if limit <= 0 {
            return Ok(0);
        }
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        let (now_ts, _, _) = storage_clock_now_on(&mut conn).await?;
        let deleted = sqlx::query(
            "DELETE FROM nip_fi_command_replays \
             WHERE ctid IN ( \
                 SELECT ctid FROM nip_fi_command_replays \
                 WHERE expires_at <= $1 \
                 ORDER BY expires_at \
                 LIMIT $2 \
                 FOR UPDATE SKIP LOCKED \
             )",
        )
        .bind(now_ts)
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        Ok(deleted)
    }

    /// Delete up to `limit` expired rows from `nip_fi_disconnects` whose
    /// `retain_until_secs` has elapsed and that are no longer active.
    #[datastore_span(name = "prune_expired_nip_fi_disconnects", system = "postgresql")]
    pub async fn prune_expired_nip_fi_disconnects(&self, limit: i64) -> Result<u64> {
        if limit <= 0 {
            return Ok(0);
        }
        let mut conn =
            crate::observability::acquire_writer(&self.pool, WriterOperation::Maintenance).await?;
        let (_, now_secs, now_nanos) = storage_clock_now_on(&mut conn).await?;
        let deleted = sqlx::query(
            "DELETE FROM nip_fi_disconnects \
             WHERE id IN ( \
                 SELECT id FROM nip_fi_disconnects \
                 WHERE retain_until_secs <= $1 \
                   AND (NOT is_active OR (until_secs, until_nanos) <= ($1, $2)) \
                 ORDER BY retain_until_secs, id \
                 LIMIT $3 \
                 FOR UPDATE SKIP LOCKED \
             )",
        )
        .bind(now_secs)
        .bind(now_nanos)
        .bind(limit)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_retain_until_ceils_fractional_max_and_floors_lifetime() {
        // Sub-second max(recorded_at, until) rounds up by 1 second; lifetime
        // below 60s floors at 60s; 500 ppm drift on 60s = 1s + 60s cushion.
        assert_eq!(
            compute_retain_until_secs(1_000, 1, 900, 0, 10),
            1_001 + 60 + 1 + DRIFT_RETENTION_CUSHION_SECS
        );
        // Exact second does not add an extra ceiling second.
        assert_eq!(
            compute_retain_until_secs(1_000, 0, 2_000, 0, 3_600),
            2_000 + 3_600 + 2 + DRIFT_RETENTION_CUSHION_SECS
        );
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::ScratchDb;

    fn claim<'a>(
        issuer: &'a str,
        jti: &'a str,
        target: [u8; 32],
        until_secs: i64,
        until_nanos: i32,
        revoke_through: Option<i64>,
    ) -> NipFiCommandClaim<'a> {
        NipFiCommandClaim {
            issuer,
            jti,
            ttl_secs: 300,
            target_pubkey: target,
            revoke_through,
            until_secs,
            until_nanos,
            active_capacity: 10,
            retained_capacity: 10,
            max_connection_lifetime_secs: 3_600,
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn claim_replay_merge_demote_past_until_and_caps() {
        let admin_url = crate::test_support::database_url();
        let (pool, _scratch) = ScratchDb::migrated(&admin_url, "nip_fi_disconnect_store").await;
        let db = Db::from_pool(pool.clone());

        let (now_secs, _) = db.storage_clock_now().await.expect("clock");
        let issuer = "https://idp.example";
        let issuer_b = "https://idp-b.example";
        let target = [0x11; 32];
        let other = [0x22; 32];

        // 1. Active cutoff command inserts one active row and claims jti.
        let c1 = claim(
            issuer,
            "jti-1",
            target,
            now_secs + 120,
            456_789_000,
            Some(now_secs - 10),
        );
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &c1)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );

        // Replay in same mode is refused; shadow mode has disjoint namespace.
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &c1)
                .await
                .unwrap(),
            NipFiClaimOutcome::Replay
        );
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Shadow, &c1)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );

        // 2. Active merge: later cutoff + shorter until keeps max(until) and max(cutoff).
        let c2 = claim(issuer, "jti-2", target, now_secs + 60, 0, Some(now_secs));
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &c2)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );
        let denies = db
            .load_active_nip_fi_denies(NipFiDisconnectMode::Enforce, issuer, now_secs, 0)
            .await
            .unwrap();
        assert_eq!(denies.len(), 1);
        assert_eq!(denies[0].until_secs, now_secs + 120);
        assert_eq!(denies[0].until_nanos, 456_789_000);
        assert_eq!(denies[0].revoke_through, Some(now_secs));

        // 3. Past-until whole-key command does NOT widen active cutoff row and
        // does NOT consume active capacity, instead inserting a historical row.
        let mut past = claim(issuer, "jti-past", target, now_secs - 5, 0, None);
        past.active_capacity = 1; // already at active cap (1)
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &past)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );
        let denies = db
            .load_active_nip_fi_denies(NipFiDisconnectMode::Enforce, issuer, now_secs, 0)
            .await
            .unwrap();
        assert_eq!(denies.len(), 1);
        assert_eq!(
            denies[0].revoke_through,
            Some(now_secs),
            "past-until whole-key must not widen the active cutoff row"
        );
        let historical_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM nip_fi_disconnects \
             WHERE mode = 'enforce' AND issuer = $1 AND target_pubkey = $2 AND NOT is_active",
        )
        .bind(issuer)
        .bind(target.as_slice())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(historical_count, 1);

        // 4. Active whole-key merge widens active row to whole key.
        let c3 = claim(issuer, "jti-3", target, now_secs + 90, 0, None);
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &c3)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );
        let denies = db
            .load_active_nip_fi_denies(NipFiDisconnectMode::Enforce, issuer, now_secs, 0)
            .await
            .unwrap();
        assert_eq!(denies.len(), 1);
        assert_eq!(denies[0].until_secs, now_secs + 120);
        assert_eq!(denies[0].revoke_through, None);

        // 5. Active capacity refusal writes nothing (jti remains retryable) and
        // does not affect another issuer.
        let mut capped = claim(issuer, "jti-cap", other, now_secs + 120, 0, None);
        capped.active_capacity = 1;
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &capped)
                .await
                .unwrap(),
            NipFiClaimOutcome::Full
        );
        // Same jti succeeds once capacity allows.
        capped.active_capacity = 2;
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &capped)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );
        // Other issuer has independent capacity.
        let mut other_iss = claim(issuer_b, "jti-b", other, now_secs + 120, 0, None);
        other_iss.active_capacity = 1;
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &other_iss)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );

        // 6. Expired active row is demoted (never overwritten) when a fresh
        // cutoff command arrives for the same target.
        sqlx::query(
            "UPDATE nip_fi_disconnects \
             SET until_secs = $1, until_nanos = 0 \
             WHERE mode = 'enforce' AND issuer = $2 AND target_pubkey = $3 AND is_active",
        )
        .bind(now_secs - 1)
        .bind(issuer)
        .bind(target.as_slice())
        .execute(&pool)
        .await
        .unwrap();

        let fresh_cutoff = claim(
            issuer,
            "jti-fresh",
            target,
            now_secs + 300,
            0,
            Some(now_secs - 2),
        );
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &fresh_cutoff)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );
        let denies = db
            .load_active_nip_fi_denies(NipFiDisconnectMode::Enforce, issuer, now_secs, 0)
            .await
            .unwrap();
        let target_deny = denies
            .iter()
            .find(|d| d.target_pubkey == target.as_slice())
            .expect("fresh active deny");
        assert_eq!(target_deny.revoke_through, Some(now_secs - 2));
        let preserved_whole_keys: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM nip_fi_disconnects \
             WHERE mode = 'enforce' AND issuer = $1 AND target_pubkey = $2 \
               AND NOT is_active AND revoke_through IS NULL",
        )
        .bind(issuer)
        .bind(target.as_slice())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            preserved_whole_keys, 2,
            "both the earlier past-until row and the demoted expired whole-key row stay intact"
        );

        // 7. Retained-row cap blocks unbounded past-until inserts without consuming jti.
        let mut past_cap = claim(issuer, "jti-past-cap", [0x33; 32], now_secs - 5, 0, None);
        past_cap.retained_capacity = 2; // already 2 historical rows for issuer
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &past_cap)
                .await
                .unwrap(),
            NipFiClaimOutcome::Full
        );
        past_cap.retained_capacity = 3;
        assert_eq!(
            db.claim_nip_fi_disconnect(NipFiDisconnectMode::Enforce, &past_cap)
                .await
                .unwrap(),
            NipFiClaimOutcome::Claimed
        );

        // 8. Pruners delete expired replays and expired historical disconnects.
        sqlx::query("UPDATE nip_fi_command_replays SET expires_at = now() - interval '1 minute'")
            .execute(&pool)
            .await
            .unwrap();
        let pruned_replays = db.prune_expired_nip_fi_command_replays(100).await.unwrap();
        assert!(pruned_replays >= 1);

        sqlx::query("UPDATE nip_fi_disconnects SET retain_until_secs = $1 WHERE NOT is_active")
            .bind(now_secs - 1)
            .execute(&pool)
            .await
            .unwrap();
        let pruned_disconnects = db.prune_expired_nip_fi_disconnects(100).await.unwrap();
        assert_eq!(pruned_disconnects, 3);
    }
}
