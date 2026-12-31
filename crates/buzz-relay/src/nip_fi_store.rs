//! PostgreSQL-backed NIP-FI command replay guard, durable deny store, and
//! single-leader retention pruner.
//!
//! Replaces the Redis `ACCEPT_SCRIPT` / `SNAPSHOT_SCRIPT` command store so
//! disconnect durability lives in one Postgres store (`nip_fi_command_replays`
//! and `nip_fi_disconnects`) while Redis carries cross-pod pub/sub only.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use buzz_auth::{
    error::AuthError, ClaimOutcome, CommandClaim, CommandReplayGuard, DenyEntry, DenyScope,
    LoadDenies, LoadDeniesError, DEFAULT_REPLAY_TTL_SECS, MAX_REPLAY_TTL_SECS,
};
use buzz_db::{
    Db, NipFiClaimOutcome, NipFiCommandClaim, NipFiDisconnectMode, SessionLeader, StoredNipFiDeny,
    DEFAULT_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER,
};
use chrono::{DateTime, Utc};
use nostr::PublicKey;
use tokio_util::sync::CancellationToken;

use crate::handlers::scheduled_release::DisconnectSweepWatermark;

/// Session advisory lock key for the deployment-wide NIP-FI table pruner
/// (`b"BUZZNIPF"`).
pub const NIP_FI_PRUNE_LOCK_KEY: i64 = 0x4255_5A5A_4E49_5046;

/// How often the leader runs a bounded prune pass for expired replays and
/// expired historical disconnect rows.
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);

/// How often a follower checks whether leadership opened up.
const FOLLOWER_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum rows deleted per batch inside a single prune transaction.
const PRUNE_BATCH_LIMIT: i64 = 500;

/// Maximum batches per pass so a single wake never monopolizes the writer pool.
const MAX_BATCHES_PER_PASS: usize = 20;
const FULL_GRANT_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// PostgreSQL-backed [`CommandReplayGuard`] for NIP-FI disconnect commands.
#[derive(Clone)]
pub struct PostgresCommandReplayGuard {
    db: Db,
    mode: NipFiDisconnectMode,
    max_connection_lifetime_secs: i64,
    max_retained_records_per_issuer: i64,
}

impl PostgresCommandReplayGuard {
    /// Enforce-mode command replay seen-set and disconnect store.
    pub fn new(
        db: Db,
        max_connection_lifetime_secs: u64,
        max_retained_records_per_issuer: i64,
    ) -> Self {
        Self {
            db,
            mode: NipFiDisconnectMode::Enforce,
            max_connection_lifetime_secs: i64::try_from(max_connection_lifetime_secs)
                .unwrap_or(i64::MAX),
            max_retained_records_per_issuer: max_retained_records_per_issuer.max(1),
        }
    }

    /// Shadow-mode command replay seen-set and disconnect store, disjoint from
    /// enforce.
    pub fn shadow(
        db: Db,
        max_connection_lifetime_secs: u64,
        max_retained_records_per_issuer: i64,
    ) -> Self {
        Self {
            db,
            mode: NipFiDisconnectMode::Shadow,
            max_connection_lifetime_secs: i64::try_from(max_connection_lifetime_secs)
                .unwrap_or(i64::MAX),
            max_retained_records_per_issuer: max_retained_records_per_issuer.max(1),
        }
    }

    /// Read-only restore handle for `mode` (only [`CommandReplayGuard::load_denies`]
    /// is used by restore consumers).
    pub fn for_restore(db: Db, mode: NipFiDisconnectMode) -> Self {
        Self {
            db,
            mode,
            max_connection_lifetime_secs: 0,
            max_retained_records_per_issuer: DEFAULT_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER,
        }
    }
}

fn internal_store_error(e: impl std::fmt::Display) -> AuthError {
    // [FI-TRACE-PRIVACY-NONPUBLIC]: never include raw issuer or pubkey in logs.
    tracing::warn!(error = %e, "nip-fi command store: postgres failed");
    AuthError::Internal(format!("nip-fi command store: {e}"))
}

fn decode_stored_denies(
    rows: Vec<StoredNipFiDeny>,
    now: DateTime<Utc>,
) -> Result<Vec<(PublicKey, DenyEntry)>, LoadDeniesError> {
    let mut bad: Option<String> = None;
    let mut denies = Vec::with_capacity(rows.len());

    let mut note = |record: String| {
        tracing::warn!(record, "nip-fi command store: unreadable deny record");
        bad.get_or_insert(record);
    };

    for row in rows {
        let Ok(pubkey) = PublicKey::from_slice(&row.target_pubkey) else {
            note(format!("deny key length {}", row.target_pubkey.len()));
            continue;
        };
        let Ok(nanos) = u32::try_from(row.until_nanos) else {
            note(format!(
                "deny until_nanos {} for {}",
                row.until_nanos,
                pubkey.to_hex()
            ));
            continue;
        };
        let Some(until) = DateTime::from_timestamp(row.until_secs, nanos) else {
            note(format!(
                "deny until {}:{} for {}",
                row.until_secs,
                row.until_nanos,
                pubkey.to_hex()
            ));
            continue;
        };
        if until <= now {
            continue;
        }
        let scope = match row.revoke_through {
            None => DenyScope::WholeKey,
            Some(c) if DateTime::from_timestamp(c, 0).is_some() => DenyScope::IssuedThrough(c),
            Some(c) => {
                note(format!("revoke_through {c} for {}", pubkey.to_hex()));
                // Keep the entry as whole-key (fail-closed) while still
                // reporting the load as unreadable.
                DenyScope::WholeKey
            }
        };
        denies.push((pubkey, DenyEntry { until, scope }));
    }

    match bad {
        None => Ok(denies),
        Some(record) => Err(LoadDeniesError::Unreadable {
            record,
            readable: denies,
        }),
    }
}

impl CommandReplayGuard for PostgresCommandReplayGuard {
    fn try_claim<'a>(
        &'a self,
        claim: CommandClaim<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ClaimOutcome, AuthError>> + Send + 'a>> {
        Box::pin(async move {
            let ttl_secs = claim
                .ttl_secs
                .clamp(DEFAULT_REPLAY_TTL_SECS, MAX_REPLAY_TTL_SECS);
            let active_capacity = i64::try_from(claim.capacity).unwrap_or(i64::MAX);
            let db_claim = NipFiCommandClaim {
                issuer: claim.issuer,
                jti: claim.jti,
                ttl_secs,
                target_pubkey: claim.target.to_bytes(),
                revoke_through: claim.scope.revoke_through(),
                until_secs: claim.until.timestamp(),
                until_nanos: claim.until.timestamp_subsec_nanos() as i32,
                active_capacity,
                retained_capacity: self.max_retained_records_per_issuer,
                max_connection_lifetime_secs: self.max_connection_lifetime_secs,
            };
            let outcome = self
                .db
                .control_plane()
                .claim_nip_fi_disconnect(self.mode, &db_claim)
                .await
                .map_err(internal_store_error)?;
            match outcome {
                NipFiClaimOutcome::Claimed => Ok(ClaimOutcome::Claimed),
                NipFiClaimOutcome::Replay => Ok(ClaimOutcome::Replay),
                NipFiClaimOutcome::Full => Ok(ClaimOutcome::Full),
            }
        })
    }

    fn load_denies<'a>(&'a self, issuer: &'a str, now: DateTime<Utc>) -> LoadDenies<'a> {
        Box::pin(async move {
            let rows = self
                .db
                .control_plane()
                .load_active_nip_fi_denies(
                    self.mode,
                    issuer,
                    now.timestamp(),
                    now.timestamp_subsec_nanos() as i32,
                )
                .await
                .map_err(internal_store_error)?;
            decode_stored_denies(rows, now)
        })
    }
}

/// Run one bounded prune pass over expired NIP-FI command replays, expired
/// historical disconnect rows and expired allowlist command receipts.
pub async fn prune_nip_fi_store_once(db: &Db) -> buzz_db::Result<(u64, u64, u64)> {
    let mut replays_total = 0u64;
    for _ in 0..MAX_BATCHES_PER_PASS {
        let deleted = db
            .control_plane()
            .prune_expired_nip_fi_command_replays(PRUNE_BATCH_LIMIT)
            .await?;
        replays_total += deleted;
        if (deleted as i64) < PRUNE_BATCH_LIMIT {
            break;
        }
    }

    let mut disconnects_total = 0u64;
    for _ in 0..MAX_BATCHES_PER_PASS {
        let deleted = db
            .control_plane()
            .prune_expired_nip_fi_disconnects(PRUNE_BATCH_LIMIT)
            .await?;
        disconnects_total += deleted;
        if (deleted as i64) < PRUNE_BATCH_LIMIT {
            break;
        }
    }

    let mut receipts_total = 0u64;
    for _ in 0..MAX_BATCHES_PER_PASS {
        let deleted = db
            .prune_expired_nip_fi_virtual_replays(PRUNE_BATCH_LIMIT)
            .await?;
        receipts_total += deleted;
        if (deleted as i64) < PRUNE_BATCH_LIMIT {
            break;
        }
    }

    Ok((replays_total, disconnects_total, receipts_total))
}

async fn disable_disconnected_grants(
    db: &Db,
    modes: &[NipFiDisconnectMode],
    watermark: &mut DisconnectSweepWatermark,
    cancel: &CancellationToken,
) -> buzz_db::Result<u64> {
    let after_recorded = watermark.after_recorded();
    let mut observed_max = None;
    let mut disabled = 0;
    for _ in 0..MAX_BATCHES_PER_PASS {
        if cancel.is_cancelled() {
            break;
        }
        let batch = db
            .disable_disconnected_grants(modes, after_recorded, PRUNE_BATCH_LIMIT)
            .await?;
        disabled += batch.disabled;
        if let Some(max) = batch.max_recorded {
            observed_max = Some(observed_max.map_or(max, |prev: (i64, i32)| prev.min(max)));
        }
        if batch.drained {
            watermark.record_drained(observed_max);
            break;
        }
    }
    Ok(disabled)
}

struct GrantSweep {
    watermark: DisconnectSweepWatermark,
    last_full: tokio::time::Instant,
}

impl GrantSweep {
    fn new() -> Self {
        Self {
            watermark: DisconnectSweepWatermark::default(),
            last_full: tokio::time::Instant::now(),
        }
    }

    async fn maintain(
        &mut self,
        db: &Db,
        modes: &[NipFiDisconnectMode],
        cancel: &CancellationToken,
    ) {
        // Revisit disconnects that raced with acceptance or a community fence.
        if self.last_full.elapsed() >= FULL_GRANT_SWEEP_INTERVAL {
            self.watermark.reset();
            self.last_full = tokio::time::Instant::now();
        }
        match disable_disconnected_grants(db, modes, &mut self.watermark, cancel).await {
            Ok(disabled) if disabled > 0 => {
                tracing::debug!(disabled, "nip-fi pruner: disabled grants")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "nip-fi pruner: grant sweep failed"),
        }
        match disable_ungranted_grants(db, cancel).await {
            Ok(disabled) if disabled > 0 => {
                tracing::debug!(disabled, "nip-fi pruner: disabled virtual grants")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "nip-fi pruner: virtual grant sweep failed"),
        }
    }
}

async fn disable_ungranted_grants(db: &Db, cancel: &CancellationToken) -> buzz_db::Result<u64> {
    let mut disabled = 0;
    for _ in 0..MAX_BATCHES_PER_PASS {
        if cancel.is_cancelled() {
            break;
        }
        let (batch_disabled, drained) = db.disable_ungranted_grants(PRUNE_BATCH_LIMIT).await?;
        disabled += batch_disabled;
        if drained {
            break;
        }
    }
    Ok(disabled)
}

/// Single-leader background grant sweep and retention pruner for NIP-FI commands.
///
/// Resigns leadership cleanly when `cancel` fires.
pub async fn run_nip_fi_store_pruner(
    db: Db,
    modes: &[NipFiDisconnectMode],
    cancel: CancellationToken,
) {
    let mut leader: Option<SessionLeader> = None;
    let mut grant_sweep = GrantSweep::new();
    loop {
        if cancel.is_cancelled() {
            return;
        }

        if let Some(guard) = leader.as_mut() {
            if !guard.is_live().await {
                tracing::warn!("nip-fi pruner: leader session lost, stepping down");
                leader = None;
            }
        }

        if leader.is_none() {
            match db.try_lock_session_leader(NIP_FI_PRUNE_LOCK_KEY).await {
                Ok(Some(guard)) => {
                    tracing::info!("nip-fi pruner: acquired leader lock");
                    leader = Some(guard);
                    grant_sweep = GrantSweep::new();
                }
                Ok(None) => {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(FOLLOWER_POLL_INTERVAL) => continue,
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "nip-fi pruner: failed to acquire leader lock");
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(FOLLOWER_POLL_INTERVAL) => continue,
                    }
                }
            }
        }

        grant_sweep.maintain(&db, modes, &cancel).await;
        match prune_nip_fi_store_once(&db).await {
            Ok((replays, disconnects, receipts)) => {
                if replays > 0 || disconnects > 0 || receipts > 0 {
                    tracing::debug!(
                        replays,
                        disconnects,
                        receipts,
                        "nip-fi pruner: pruned expired rows"
                    );
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "nip-fi pruner: prune pass failed");
            }
        }

        tokio::select! {
            () = cancel.cancelled() => {
                drop(leader);
                return;
            }
            () = tokio::time::sleep(PRUNE_INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn pruner_acquires_leader_prunes_expired_rows_and_exits_on_cancel() {
        let admin_url = crate::test_support::database_url();
        let db_name = format!("buzz_test_nip_fi_pruner_{}", uuid::Uuid::new_v4().simple());
        let admin_pool = sqlx::PgPool::connect(&admin_url).await.expect("admin pool");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
            .execute(&admin_pool)
            .await
            .expect("create scratch db");

        let mut parsed = url::Url::parse(&admin_url).expect("db url");
        parsed.set_path(&format!("/{db_name}"));
        let db_url = parsed.to_string();
        let pool = sqlx::PgPool::connect(&db_url)
            .await
            .expect("connect scratch db");
        let db = Db::from_pool(pool);
        db.migrate().await.expect("migrate scratch db");

        let (now_secs, _) = db.storage_clock_now().await.expect("clock");
        let issuer = "https://pruner.example";
        let live_key = [0x11u8; 32];
        let expired_key = [0x22u8; 32];

        // Seed one expired replay, one live replay, one expired historical
        // disconnect, and one live active disconnect.
        sqlx::query(
            "INSERT INTO nip_fi_command_replays (mode, issuer, jti, expires_at) VALUES \
             ('enforce', $1, 'expired-jti', now() - interval '1 minute'), \
             ('enforce', $1, 'live-jti', now() + interval '10 minutes')",
        )
        .bind(issuer)
        .execute(db.pool())
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO nip_fi_disconnects ( \
                 mode, issuer, target_pubkey, is_active, revoke_through, \
                 recorded_at_secs, recorded_at_nanos, until_secs, until_nanos, retain_until_secs \
             ) VALUES \
             ('enforce', $1, $2, false, NULL, $4, 0, $4, 0, $4), \
             ('enforce', $1, $3, true, NULL, $5, 0, $6, 0, $6)",
        )
        .bind(issuer)
        .bind(expired_key.as_slice())
        .bind(live_key.as_slice())
        .bind(now_secs - 10)
        .bind(now_secs)
        .bind(now_secs + 600)
        .execute(db.pool())
        .await
        .unwrap();

        // One expired and one live allowlist receipt in a community whose
        // list never changes again, so only the pruner can remove the first.
        let dormant = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO nip_fi_virtual_replays (community_id, event_id, expires_at) VALUES \
             ($1, $2, $4), ($1, $3, $5)",
        )
        .bind(dormant)
        .bind([0x33u8; 32].as_slice())
        .bind([0x44u8; 32].as_slice())
        .bind(now_secs - 1)
        .bind(now_secs + 600)
        .execute(db.pool())
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_nip_fi_store_pruner(
            db.clone(),
            buzz_db::scheduled_send::deferred_disconnect_modes(false),
            cancel.clone(),
        ));

        // Wait until the leader pruner finishes its initial pass.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining_replays: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM nip_fi_command_replays WHERE issuer = $1")
                    .bind(issuer)
                    .fetch_one(db.pool())
                    .await
                    .unwrap();
            let remaining_disconnects: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM nip_fi_disconnects WHERE issuer = $1")
                    .bind(issuer)
                    .fetch_one(db.pool())
                    .await
                    .unwrap();
            let remaining_receipts: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT event_id FROM nip_fi_virtual_replays WHERE community_id = $1",
            )
            .bind(dormant)
            .fetch_all(db.pool())
            .await
            .unwrap();
            if remaining_replays == 1
                && remaining_disconnects == 1
                && remaining_receipts == [vec![0x44u8; 32]]
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "pruner did not delete expired rows in time: replays={remaining_replays}, disconnects={remaining_disconnects}, receipts={}",
                remaining_receipts.len()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // While the pruner holds leadership, another contender cannot acquire it.
        assert!(
            db.try_lock_session_leader(NIP_FI_PRUNE_LOCK_KEY)
                .await
                .unwrap()
                .is_none(),
            "active pruner must hold the session leader lock"
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("pruner exits promptly on cancel")
            .expect("pruner task join");

        // After exit, leadership is released cleanly once Postgres observes the
        // dropped detached socket; poll briefly (matching `leader_lock.rs`).
        let release_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let reacquired = loop {
            let attempt = db
                .try_lock_session_leader(NIP_FI_PRUNE_LOCK_KEY)
                .await
                .unwrap();
            if attempt.is_some() || tokio::time::Instant::now() >= release_deadline {
                break attempt;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(reacquired.is_some(), "leader lock released after cancel");
        drop(reacquired);

        db.pool().close().await;
        let _ = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS {db_name} WITH (FORCE)"
        )))
        .execute(&admin_pool)
        .await;
        admin_pool.close().await;
    }

    /// `GrantSweep::maintain` disables retired virtual-issuer rows in
    /// `agent_grant_admissions`.
    /// Mutation: removing `disable_ungranted_grants` from `GrantSweep::maintain`
    /// leaves `disabled = false` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn grant_sweep_maintain_disables_retired_virtual_agent_grants() {
        let db = Db::from_pool(
            sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .expect("connect test db"),
        );
        let community_id = uuid::Uuid::new_v4();
        let host = format!("grant-sweep-{}.example.org", community_id.simple());
        sqlx::query(
            "INSERT INTO communities (id, host, nip_fi_allowlist_enabled) VALUES ($1, $2, true)",
        )
        .bind(community_id)
        .bind(&host)
        .execute(db.pool())
        .await
        .expect("insert community");
        let owner = [0x11u8; 32];
        let event_id = [0x22u8; 32];
        let issuer = format!("{}https://{host}", buzz_core::nip_fi::VIRTUAL_ISSUER_PREFIX);
        sqlx::query(
            "INSERT INTO agent_grant_admissions                 (community_id, event_id, owner, d_tag, issuer, iat_secs, iat_nanos,                  admitted_at_secs, admitted_at_nanos, virtual_grant_generation, disabled)              VALUES ($1, $2, $3, 'd', $4, 100, 0, 100, 0, 99, false)",
        )
        .bind(community_id)
        .bind(event_id.as_slice())
        .bind(owner.as_slice())
        .bind(&issuer)
        .execute(db.pool())
        .await
        .expect("seed retired virtual grant admission");

        let mut sweep = GrantSweep::new();
        sweep
            .maintain(
                &db,
                &[NipFiDisconnectMode::Enforce],
                &CancellationToken::new(),
            )
            .await;

        let disabled: bool = sqlx::query_scalar(
            "SELECT disabled FROM agent_grant_admissions WHERE community_id = $1 AND event_id = $2",
        )
        .bind(community_id)
        .bind(event_id.as_slice())
        .fetch_one(db.pool())
        .await
        .expect("read admission");
        assert!(
            disabled,
            "GrantSweep::maintain must disable retired virtual grant"
        );
    }
}
