//! Safe operator inspection and cleanup of carried unread markers on threads.
//!
//! Two shapes of rows can hold carried thread unread state:
//!
//! 1. **Separated (`carried_unread_at IS NOT NULL`)**: written by relays with
//!    migration `20261219190000`. Always distinct from manual `marked_unread`,
//!    so clearing `carried_unread_at = NULL` can never touch a manual "Mark as
//!    unread".
//! 2. **Unseparated (`marked_unread = true` with `carried_unread_at IS NULL`)**:
//!    includes both pre-`20261219190000` `carry_unread` rows and whole-thread
//!    manual `mark_unread` rows (without `message_id`), which still write
//!    `marked_unread = true, carried_unread_at = NULL`.
//!    - Rows with `unread_from_message_id IS NOT NULL`, `unread_from_at IS NOT
//!      NULL`, or `through_timestamp >= carry_closed_at` are proven manual
//!      `mark_unread` and are **never** touched in any mode.
//!    - When `personal_read_accounts.carry_closed_at IS NULL` and `started_at`
//!      is at or after `legacy_accounts_started_after` — which MUST be after the
//!      last relay older than migration `0123` stopped serving, because only
//!      relays at or after `0123` close carryover atomically on every
//!      `mark_unread` — no `mark_unread` has ever applied to that account, so
//!      those thread rows are provably carried.
//!    - When `carry_closed_at IS NOT NULL`, remaining `marked_unread = true`
//!      rows without `unread_from_*` or `through_timestamp >= carry_closed_at`
//!      are ambiguous (no stored fact separates pre-`20261219190000` carried
//!      marks from whole-thread manual `mark_unread`). They are reported in
//!      dry-run inspection and are **never** modified.
//!
//! Every write requires an explicit scope (`--actor` or `--all-accounts`) and
//! commits in bounded per-actor batches under [`crate::CommunityTx`] in
//! canonical lock order (`personal_read_accounts` before
//! `personal_read_frontiers` ordered by `(channel_id, root_id)`), bumping
//! `seq` so connected clients observe cleared flags on their next `since` read.

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row as _;
use uuid::Uuid;

use super::writes::deadlines;
use crate::{observability, Db, DbError, Result, Scope};

/// Default thread rows updated per cleanup transaction.
pub const DEFAULT_CLEANUP_BATCH_SIZE: usize = 200;

/// Maximum thread rows updated per cleanup transaction.
pub const MAX_CLEANUP_BATCH_SIZE: usize = 1000;

/// Options controlling carried-thread inspection and cleanup.
#[derive(Clone, Debug)]
pub struct CarriedThreadCleanupOptions {
    /// Scope to one actor (32-byte pubkey). Mutually exclusive with
    /// `all_accounts`. Required when `apply` is `true` unless `all_accounts`
    /// is set.
    pub actor: Option<[u8; 32]>,
    /// Explicitly allow `--apply` to mutate all matching accounts in the
    /// community instead of a single `actor`. Mutually exclusive with `actor`.
    pub all_accounts: bool,
    /// When `false`, run read-only inspection and mutate nothing.
    pub apply: bool,
    /// Maximum thread rows updated per committed transaction (`1..=1000`).
    pub batch_size: usize,
    /// Allow clearing `marked_unread = true` thread rows (where
    /// `carried_unread_at IS NULL`) on accounts that still have
    /// `carry_closed_at IS NULL` and `started_at >= this timestamp`. The floor
    /// must be after the last relay older than migration `0123` stopped
    /// serving.
    pub legacy_accounts_started_after: Option<DateTime<Utc>>,
}

impl Default for CarriedThreadCleanupOptions {
    fn default() -> Self {
        Self {
            actor: None,
            all_accounts: false,
            apply: false,
            batch_size: DEFAULT_CLEANUP_BATCH_SIZE,
            legacy_accounts_started_after: None,
        }
    }
}

/// Per-account inspection summary for carried and legacy thread unread flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LegacyAccountInspection {
    /// Actor pubkey, 64-char lowercase hex.
    pub actor: String,
    /// When unread tracking started for this account.
    pub started_at: Option<DateTime<Utc>>,
    /// When NIP-RS carryover closed (`None` means still open).
    pub carry_closed_at: Option<DateTime<Utc>>,
    /// Current account change counter (`personal_read_accounts.seq`).
    pub account_seq: i64,
    /// Thread rows with `carried_unread_at IS NOT NULL` (provably carried).
    pub carried_unread_rows: u64,
    /// `marked_unread = true` (with `carried_unread_at IS NULL`) thread rows on
    /// an account with `carry_closed_at IS NULL` (excluding proven-manual rows).
    pub legacy_open_carry_rows: u64,
    /// Thread rows proven to be manual `mark_unread` (`unread_from_*` set, or
    /// `through_timestamp >= carry_closed_at`). Never modified.
    pub legacy_proven_manual_rows: u64,
    /// `marked_unread = true` (with `carried_unread_at IS NULL`) thread rows on
    /// an account with `carry_closed_at IS NOT NULL` without `unread_from_*` or
    /// `through_timestamp >= carry_closed_at`. Includes whole-thread manual
    /// `mark_unread` marks and any pre-`20261219190000` carried marks; never
    /// modified.
    pub legacy_ambiguous_rows: u64,
}

/// Aggregate result of inspecting or clearing carried thread unread flags.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CarriedThreadCleanupReport {
    /// Whether this run was read-only (`!options.apply`).
    pub dry_run: bool,
    /// Number of accounts with at least one carried or `marked_unread` thread row.
    pub accounts_inspected: u64,
    /// Thread rows with `carried_unread_at IS NOT NULL` matched.
    pub carried_unread_rows_matched: u64,
    /// Thread rows whose `carried_unread_at` was cleared.
    pub carried_unread_rows_cleared: u64,
    /// Open-carry `marked_unread` thread rows eligible under
    /// `legacy_accounts_started_after`.
    pub legacy_open_carry_rows_matched: u64,
    /// Open-carry `marked_unread` thread rows cleared.
    pub legacy_open_carry_rows_cleared: u64,
    /// Proven manual `mark_unread` thread rows preserved untouched.
    pub legacy_proven_manual_rows_skipped: u64,
    /// Ambiguous (and ineligible open-carry) thread rows left untouched.
    pub legacy_ambiguous_rows_skipped: u64,
    /// Number of write transactions committed.
    pub batches_committed: u64,
    /// Per-account inspection breakdown (before any writes in this run).
    pub accounts: Vec<LegacyAccountInspection>,
}

fn validate_options(options: &CarriedThreadCleanupOptions) -> Result<()> {
    if !(1..=MAX_CLEANUP_BATCH_SIZE).contains(&options.batch_size) {
        return Err(DbError::InvalidData(format!(
            "batch_size must be between 1 and {MAX_CLEANUP_BATCH_SIZE}"
        )));
    }
    if options.actor.is_some() && options.all_accounts {
        return Err(DbError::InvalidData(
            "cannot specify both --actor and --all-accounts".into(),
        ));
    }
    if options.apply && options.actor.is_none() && !options.all_accounts {
        return Err(DbError::InvalidData(
            "--apply requires either --actor or --all-accounts".into(),
        ));
    }
    Ok(())
}

/// Which class of eligible thread rows a single bounded write batch clears.
#[derive(Clone, Copy)]
enum BatchKind {
    /// Post-20261219190000 separated `carried_unread_at IS NOT NULL` rows.
    CarriedColumn,
    /// `marked_unread = true` (with `carried_unread_at IS NULL`) rows while
    /// `carry_closed_at IS NULL` and `started_at >= threshold`.
    LegacyOpenCarry(DateTime<Utc>),
}

impl Db {
    /// Inspect, and when `options.apply` is `true`, safely clear carried thread
    /// unread flags in one community without ever touching manual
    /// `mark_unread` rows.
    ///
    /// Scope: [`Scope::Community`] naming the target community.
    pub async fn clear_carried_thread_unreads(
        &self,
        scope: Scope,
        options: &CarriedThreadCleanupOptions,
    ) -> Result<CarriedThreadCleanupReport> {
        let community = scope.community_key()?;
        validate_options(options)?;

        let inspections = self.inspect_carried_threads(community, options).await?;
        let mut report = CarriedThreadCleanupReport {
            dry_run: !options.apply,
            accounts_inspected: inspections.len() as u64,
            ..CarriedThreadCleanupReport::default()
        };

        for info in &inspections {
            report.carried_unread_rows_matched += info.carried_unread_rows;
            report.legacy_proven_manual_rows_skipped += info.legacy_proven_manual_rows;

            let open_eligible = match (
                options.legacy_accounts_started_after,
                info.carry_closed_at,
                info.started_at,
            ) {
                (Some(after), None, Some(started)) if started >= after => {
                    info.legacy_open_carry_rows
                }
                _ => 0,
            };
            report.legacy_open_carry_rows_matched += open_eligible;
            if open_eligible == 0 {
                // Open-carry legacy rows without an explicit floor after the
                // last pre-0123 relay stopped serving stay untouched.
                report.legacy_ambiguous_rows_skipped += info.legacy_open_carry_rows;
            }
            report.legacy_ambiguous_rows_skipped += info.legacy_ambiguous_rows;
        }

        if options.apply {
            for info in &inspections {
                let actor_bytes = parse_actor_hex(&info.actor)?;
                if info.carried_unread_rows > 0 {
                    let (cleared, batches) = self
                        .clear_actor_batches(
                            community,
                            &actor_bytes,
                            BatchKind::CarriedColumn,
                            options.batch_size,
                        )
                        .await?;
                    report.carried_unread_rows_cleared += cleared;
                    report.batches_committed += batches;
                }
                if let Some(after) = options.legacy_accounts_started_after {
                    if info.carry_closed_at.is_none()
                        && info.started_at.is_some_and(|s| s >= after)
                        && info.legacy_open_carry_rows > 0
                    {
                        let (cleared, batches) = self
                            .clear_actor_batches(
                                community,
                                &actor_bytes,
                                BatchKind::LegacyOpenCarry(after),
                                options.batch_size,
                            )
                            .await?;
                        report.legacy_open_carry_rows_cleared += cleared;
                        report.batches_committed += batches;
                    }
                }
            }
        }

        report.accounts = inspections;
        Ok(report)
    }

    async fn inspect_carried_threads(
        &self,
        community: CommunityId,
        options: &CarriedThreadCleanupOptions,
    ) -> Result<Vec<LegacyAccountInspection>> {
        let actor_filter = options.actor.map(|a| a.to_vec());
        // Single read-only summary grouped by actor over thread rows that hold
        // either `carried_unread_at` or `marked_unread`. Channel rows
        // (`root_id = ''::bytea`) are excluded from candidate counts.
        let rows = sqlx::query(
            "WITH thread_flags AS (
                SELECT f.actor,
                       f.carried_unread_at IS NOT NULL AS is_carried,
                       f.marked_unread AND f.carried_unread_at IS NULL AS is_unseparated_marked,
                       (f.unread_from_message_id IS NOT NULL
                        OR f.unread_from_at IS NOT NULL
                        OR (a.carry_closed_at IS NOT NULL
                            AND f.through_timestamp IS NOT NULL
                            AND f.through_timestamp >= a.carry_closed_at)) AS is_proven_manual,
                       a.started_at,
                       a.carry_closed_at,
                       COALESCE(a.seq, 0) AS account_seq
                FROM personal_read_frontiers f
                LEFT JOIN personal_read_accounts a
                  ON a.community_id = f.community_id AND a.actor = f.actor
                WHERE f.community_id = $1
                  AND f.root_id <> ''::bytea
                  AND (f.carried_unread_at IS NOT NULL OR f.marked_unread)
                  AND ($2::bytea IS NULL OR f.actor = $2)
            )
            SELECT actor,
                   started_at,
                   carry_closed_at,
                   account_seq,
                   count(*) FILTER (WHERE is_carried) AS carried_unread_rows,
                   count(*) FILTER (
                       WHERE is_unseparated_marked AND carry_closed_at IS NULL
                         AND NOT is_proven_manual
                   ) AS legacy_open_carry_rows,
                   count(*) FILTER (
                       WHERE is_unseparated_marked AND is_proven_manual
                   ) AS legacy_proven_manual_rows,
                   count(*) FILTER (
                       WHERE is_unseparated_marked AND carry_closed_at IS NOT NULL
                         AND NOT is_proven_manual
                   ) AS legacy_ambiguous_rows
            FROM thread_flags
            GROUP BY actor, started_at, carry_closed_at, account_seq
            ORDER BY actor",
        )
        .bind(community.as_uuid())
        .bind(actor_filter)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|row| {
                let actor: Vec<u8> = row.try_get("actor")?;
                Ok(LegacyAccountInspection {
                    actor: hex::encode(actor),
                    started_at: row.try_get("started_at")?,
                    carry_closed_at: row.try_get("carry_closed_at")?,
                    account_seq: row.try_get("account_seq")?,
                    carried_unread_rows: row.try_get::<i64, _>("carried_unread_rows")?.max(0)
                        as u64,
                    legacy_open_carry_rows: row.try_get::<i64, _>("legacy_open_carry_rows")?.max(0)
                        as u64,
                    legacy_proven_manual_rows: row
                        .try_get::<i64, _>("legacy_proven_manual_rows")?
                        .max(0) as u64,
                    legacy_ambiguous_rows: row.try_get::<i64, _>("legacy_ambiguous_rows")?.max(0)
                        as u64,
                })
            })
            .collect()
    }

    async fn clear_actor_batches(
        &self,
        community: CommunityId,
        actor: &[u8; 32],
        kind: BatchKind,
        batch_size: usize,
    ) -> Result<(u64, u64)> {
        let mut total_cleared = 0u64;
        let mut batches = 0u64;
        loop {
            let cleared = self
                .clear_actor_one_batch(community, actor, kind, batch_size)
                .await?;
            if cleared == 0 {
                break;
            }
            total_cleared += cleared;
            batches += 1;
        }
        Ok((total_cleared, batches))
    }

    async fn clear_actor_one_batch(
        &self,
        community: CommunityId,
        actor: &[u8; 32],
        kind: BatchKind,
        batch_size: usize,
    ) -> Result<u64> {
        let mut tx = crate::begin_community_write_transaction(
            &self.pool,
            community,
            observability::WriterOperation::EventWrite,
        )
        .await?;
        deadlines(tx.conn()).await?;

        // Canonical lock order: take personal_read_accounts FIRST, then lock
        // personal_read_frontiers in (channel_id, root_id) order. Re-checking
        // account fields after locking closes any TOCTOU window with a live
        // mark_unread.
        let account = sqlx::query(
            "SELECT started_at, carry_closed_at
             FROM personal_read_accounts
             WHERE community_id = $1 AND actor = $2
             FOR UPDATE",
        )
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .fetch_optional(tx.conn())
        .await?;

        let Some(account) = account else {
            tx.rollback().await?;
            return Ok(0);
        };
        let started_at: Option<DateTime<Utc>> = account.try_get("started_at")?;
        let carry_closed_at: Option<DateTime<Utc>> = account.try_get("carry_closed_at")?;

        let limit = batch_size as i64;
        let picked = match kind {
            BatchKind::CarriedColumn => {
                sqlx::query(
                    "SELECT channel_id, root_id
                     FROM personal_read_frontiers
                     WHERE community_id = $1
                       AND actor = $2
                       AND root_id <> ''::bytea
                       AND carried_unread_at IS NOT NULL
                     ORDER BY channel_id, root_id
                     LIMIT $3
                     FOR UPDATE",
                )
                .bind(community.as_uuid())
                .bind(actor.as_slice())
                .bind(limit)
                .fetch_all(tx.conn())
                .await?
            }
            BatchKind::LegacyOpenCarry(after) => {
                if carry_closed_at.is_some() || !started_at.is_some_and(|s| s >= after) {
                    tx.rollback().await?;
                    return Ok(0);
                }
                sqlx::query(
                    "SELECT channel_id, root_id
                     FROM personal_read_frontiers
                     WHERE community_id = $1
                       AND actor = $2
                       AND root_id <> ''::bytea
                       AND marked_unread
                       AND carried_unread_at IS NULL
                       AND unread_from_message_id IS NULL
                       AND unread_from_at IS NULL
                     ORDER BY channel_id, root_id
                     LIMIT $3
                     FOR UPDATE",
                )
                .bind(community.as_uuid())
                .bind(actor.as_slice())
                .bind(limit)
                .fetch_all(tx.conn())
                .await?
            }
        };

        if picked.is_empty() {
            tx.rollback().await?;
            return Ok(0);
        }

        let mut channels = Vec::with_capacity(picked.len());
        let mut roots = Vec::with_capacity(picked.len());
        for row in &picked {
            channels.push(row.try_get::<Uuid, _>("channel_id")?);
            roots.push(row.try_get::<Vec<u8>, _>("root_id")?);
        }

        // Advance seq once per batch and stamp every updated row so connected
        // clients' `since` reads observe the cleared flags immediately.
        let new_seq: i64 = sqlx::query_scalar(
            "UPDATE personal_read_accounts
             SET seq = seq + 1
             WHERE community_id = $1 AND actor = $2
             RETURNING seq",
        )
        .bind(community.as_uuid())
        .bind(actor.as_slice())
        .fetch_one(tx.conn())
        .await?;

        let updated = match kind {
            BatchKind::CarriedColumn => sqlx::query(
                "UPDATE personal_read_frontiers AS f
                     SET carried_unread_at = NULL, seq = $3
                     FROM unnest($4::uuid[], $5::bytea[]) AS t(channel_id, root_id)
                     WHERE f.community_id = $1
                       AND f.actor = $2
                       AND f.channel_id = t.channel_id
                       AND f.root_id = t.root_id
                       AND f.root_id <> ''::bytea
                       AND f.carried_unread_at IS NOT NULL",
            )
            .bind(community.as_uuid())
            .bind(actor.as_slice())
            .bind(new_seq)
            .bind(&channels)
            .bind(&roots)
            .execute(tx.conn())
            .await?
            .rows_affected(),
            BatchKind::LegacyOpenCarry(_) => sqlx::query(
                "UPDATE personal_read_frontiers AS f
                     SET marked_unread = false, seq = $3
                     FROM unnest($4::uuid[], $5::bytea[]) AS t(channel_id, root_id)
                     WHERE f.community_id = $1
                       AND f.actor = $2
                       AND f.channel_id = t.channel_id
                       AND f.root_id = t.root_id
                       AND f.root_id <> ''::bytea
                       AND f.marked_unread
                       AND f.carried_unread_at IS NULL",
            )
            .bind(community.as_uuid())
            .bind(actor.as_slice())
            .bind(new_seq)
            .bind(&channels)
            .bind(&roots)
            .execute(tx.conn())
            .await?
            .rows_affected(),
        };

        tx.commit().await?;
        Ok(updated)
    }
}

fn parse_actor_hex(value: &str) -> Result<[u8; 32]> {
    let bytes =
        hex::decode(value).map_err(|_| DbError::InvalidData("invalid actor pubkey hex".into()))?;
    bytes
        .try_into()
        .map_err(|_| DbError::InvalidData("actor pubkey must be 32 bytes".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cleanup_options_strictly() {
        // Dry-run defaults to inspecting all accounts without requiring flags.
        assert!(validate_options(&CarriedThreadCleanupOptions::default()).is_ok());

        let zero_batch = CarriedThreadCleanupOptions {
            batch_size: 0,
            ..Default::default()
        };
        assert!(validate_options(&zero_batch).is_err());

        let huge_batch = CarriedThreadCleanupOptions {
            batch_size: MAX_CLEANUP_BATCH_SIZE + 1,
            ..Default::default()
        };
        assert!(validate_options(&huge_batch).is_err());

        // --apply requires an explicit --actor or --all-accounts.
        let unscoped_apply = CarriedThreadCleanupOptions {
            apply: true,
            ..Default::default()
        };
        assert!(validate_options(&unscoped_apply).is_err());

        // --actor and --all-accounts are mutually exclusive.
        let conflicting = CarriedThreadCleanupOptions {
            actor: Some([1u8; 32]),
            all_accounts: true,
            apply: true,
            ..Default::default()
        };
        assert!(validate_options(&conflicting).is_err());

        let single_actor_apply = CarriedThreadCleanupOptions {
            actor: Some([1u8; 32]),
            apply: true,
            ..Default::default()
        };
        assert!(validate_options(&single_actor_apply).is_ok());

        let all_accounts_apply = CarriedThreadCleanupOptions {
            all_accounts: true,
            apply: true,
            ..Default::default()
        };
        assert!(validate_options(&all_accounts_apply).is_ok());
    }
}
