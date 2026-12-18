//! Replica freshness fence for keyset-cursor read routing.
//!
//! A read replica may serve a cursor page only when every row the page could
//! contain is provably present on the replica. The proof rests on two parts:
//!
//! 1. **Insert-time floor**: supported channel-event writers check `created_at`
//!    against database `clock_timestamp()` on their admitted transaction for
//!    each new row. Duplicate INSERTs need no floor check. This is the only
//!    guard: migration 0089 retired 0021's deferred trigger and the
//!    writer-pool `buzz.created_at_floor` GUC.
//! 2. **Ordered heartbeat handshake** (this module): on one pinned writer
//!    connection, one transaction first takes the exclusive replica-floor
//!    advisory lock (draining compliant shared-lock channel writers), then
//!    separately-awaited statements sample `S = clock_timestamp()`, scan
//!    `pg_stat_activity` for the oldest open transaction, and — **last** —
//!    commit heartbeat token `M` via a single-row
//!    `UPDATE replica_heartbeat ... RETURNING token, epoch`
//!    (migration 0026). Because the single-row UPDATE serializes all pods'
//!    probes, tokens are globally commit-ordered. A reader **session** that
//!    observes `token >= M` on its own connection has, by WAL/storage replay
//!    order, also replayed every commit that preceded M's commit; every
//!    transaction then partitions into exactly three buckets:
//!    (a) finished before the activity scan — its commit precedes `M`'s
//!    commit, so the replica session has replayed it;
//!    (b) open at the activity scan — represented by `xact_start`, so it is
//!    bounded by the `oldest_xact_start` term (a prepared transaction has
//!    no `xact_start` to read, so one existing fails the sample closed);
//!    (c) started after the activity scan — its insert-time app guard runs
//!    after `S`, so it cannot commit a row with
//!    `created_at < S - floor`.
//!    There is no fourth bucket. Each committed token `M` therefore proves a
//!    **fence wall** of `min(oldest_xact_start, S) - floor - clock_margin`:
//!    every channel-window row with `created_at <= fence_wall(M)` is present
//!    on any reader session observing `token >= M`.
//!
//! Unlike the previous WAL-LSN observation (`pg_last_wal_replay_lsn()`, which
//! Aurora reader endpoints hide), the token observation is portable and —
//! critically — **snapshot-local**: routing opens a `REPEATABLE READ, READ
//! ONLY` transaction on the reader session that will serve the page and
//! observes the heartbeat as its first statement, so the proof binds to the
//! exact snapshot every follow-up statement in the request (page,
//! participants, aux closure) reads from — never to a different pooled
//! session (readers behind one endpoint may sit at different replay
//! positions), and never to a later autocommit snapshot on the same wire.
//! An observed token lower than the newest retained `M` is ordinary
//! replication lag, not a fault; the resolver simply proves from an older
//! retained `M`. Regression detection is writer-side only: a non-monotonic
//! `RETURNING token` or an epoch change (restore/re-seed) clears the retained
//! ring, so no stale entry can masquerade as fresh coverage.
//!
//! Everything fails **closed**: an unreadable heartbeat row on the reader
//! session, an epoch mismatch, or an observed token below every retained
//! entry all route the request back to the writer — degraded capacity, never
//! holes. A failed probe (a writer error or masked `pg_stat_activity`
//! visibility) proves nothing new, so it records no entry; the entries
//! already retained stay valid, because a proof never decays. If the probe
//! keeps failing, the newest entry ages past [`FENCE_STALENESS`] and the
//! fence closes.
//!
//! Raw SQL and `session_replication_role = replica` restores bypass the
//! application floor check. These operational bypasses are outside the proof
//! and require holding the fence closed.
//!
//! Per-channel historical imports (`store/channel_import.rs`) deliberately
//! bypass the `created_at` floor for backdated history. Covered reads stay
//! sound with zero extra per-read queries: each writer probe collects active
//! and recently-ended `channel_import_jobs` pins on the writer clock and
//! publishes them into [`ReplicaFence`]. Any importing channel warms up for
//! [`crate::channel_import::IMPORT_WARMUP_SECS`] (exceeding `FENCE_STALENESS`
//! plus `PROBE_DEADLINE`) before admitting backdated rows, and covered reads
//! for that channel route to the writer until the reader session proves a
//! writer heartbeat committed strictly after the import ended.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use buzz_core::CommunityId;
use chrono::{DateTime, Utc};
use sqlx::pool::PoolConnection;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgConnection, PgPool, Postgres, Row};
use uuid::Uuid;

use buzz_datastore_tracing::datastore_span;

/// Seconds of `created_at` history the application floor check tolerates.
///
/// Must exceed the relay's ingest envelope (±900 s) by enough slack that a
/// legitimately accepted event still passes the check after slow
/// validation/lock waits. Application checks and the fence wall use this
/// same value; the two uses must never diverge.
pub const CREATED_AT_FLOOR_SECS: i64 = 960;

/// Enforce the channel-event floor on the admitted INSERT connection.
///
/// One SELECT keeps the five existing INSERT shapes intact. Every writer
/// checks after its INSERT, only when it inserted a row, before follow-ups, so
/// replaying a stored id (even a soft-deleted one) stays a duplicate.
/// Replacements roll back the supersede with it (savepoint or caller).
/// The caller must propagate failure and roll back the write transaction. Its
/// database clock is sampled after BEGIN: transactions open at the probe scan
/// are bounded by xact_start; transactions starting later sample after S. No
/// commit hook, candidate tracking or ordering against TTL refresh is needed.
/// NULL-channel rows never enter covered channel windows and need no query.
pub(crate) async fn guard_event_created_at_floor(
    tx: &mut crate::CommunityTx,
    created_at: DateTime<Utc>,
    channel_id: Option<Uuid>,
) -> crate::Result<()> {
    if channel_id.is_none() {
        return Ok(());
    }
    let below_floor: bool = sqlx::query_scalar(
        "SELECT $1::timestamptz < clock_timestamp() - make_interval(secs => $2::double precision)",
    )
    .bind(created_at)
    .bind(CREATED_AT_FLOOR_SECS as f64)
    .fetch_one(tx.conn())
    .await?;
    check_event_created_at_floor(channel_id, below_floor)
}

pub(crate) fn check_event_created_at_floor(
    channel_id: Option<Uuid>,
    below_floor: bool,
) -> crate::Result<()> {
    if channel_id.is_some() && below_floor {
        return Err(crate::DbError::CreatedAtFloorRejected);
    }
    Ok(())
}

/// Replica-fence gate for historical per-channel import batch transactions.
///
/// Backdated channel events are admitted ONLY when `job_id` is currently
/// active (`warming_up` or `active`) for `(tx.community(), channel_id)`,
/// `session_expires_at` still has at least
/// [`crate::channel_import::IMPORT_EXPIRY_COMMIT_MARGIN_SECS`] remaining on the
/// database clock (leaving the full reader grace window untouched for lagging
/// replicas), and its post-commit `warm_until` barrier has elapsed.
pub(crate) async fn guard_event_created_at_floor_for_channel_import(
    tx: &mut crate::CommunityTx,
    channel_id: Uuid,
    job_id: Uuid,
) -> crate::Result<()> {
    let row = sqlx::query(
        "SELECT \
             COALESCE( \
                 status IN ('warming_up', 'active') \
                     AND session_expires_at > clock_timestamp() + make_interval(secs => $4::double precision), \
                 false \
             ) AS session_live, \
             (warm_until <= clock_timestamp()) AS warmed \
         FROM channel_import_jobs \
         WHERE community_id = $1 \
           AND channel_id = $2 \
           AND id = $3 \
         FOR SHARE",
    )
    .bind(tx.community().as_uuid())
    .bind(channel_id)
    .bind(job_id)
    .bind(crate::channel_import::IMPORT_EXPIRY_COMMIT_MARGIN_SECS as f64)
    .fetch_optional(tx.conn())
    .await?;

    let Some(row) = row else {
        return Err(crate::DbError::CreatedAtFloorRejected);
    };
    let session_live: bool = row.try_get("session_live")?;
    let warmed: bool = row.try_get("warmed")?;
    if !session_live || !warmed {
        return Err(crate::DbError::CreatedAtFloorRejected);
    }
    Ok(())
}

/// Deployment-global advisory-lock key ordering compliant channel-event write
/// transactions against the writer probe handshake.
///
/// Shared holders are channel-event write transactions validating `created_at`
/// under the application floor contract; the probe takes the exclusive lock
/// before sampling and publishing its heartbeat token.
pub const REPLICA_FLOOR_LOCK_KEY: i64 = 0x62757a7a666c6f72;

/// Safety margin subtracted from the fence on top of the floor.
///
/// All proof timestamps (`clock_timestamp()`, `xact_start`, the floor check's
/// clock) come from the writer host, so this only needs to absorb
/// `created_at` second-truncation and scheduling noise, not clock skew
/// between machines.
pub const FENCE_CLOCK_MARGIN_SECS: i64 = 5;

/// Default interval at which the probe samples the writer and commits a
/// heartbeat token (env `BUZZ_REPLICA_FENCE_PROBE_INTERVAL_MS`).
///
/// Every beat takes the deployment-wide exclusive floor lock, and channel
/// writes queue behind it while it is held, so beating faster costs more
/// lock drains per pod, not just WAL. Tolerating a slow beat is the read
/// budget's job (see [`min_read_budget`]), not the interval's.
pub const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_millis(500);

/// Shortest accepted probe interval. Bounded by the retained ring, which
/// must hold more history than [`FENCE_STALENESS`] (see the assertion at
/// [`RING_CAPACITY`]), and by the writer cost of beating faster.
pub const MIN_PROBE_INTERVAL: Duration = Duration::from_millis(300);

/// Longest accepted probe interval: a probe slower than this leaves only a
/// few beats inside [`FENCE_STALENESS`] and needs a multi-second read
/// budget to route at all.
pub const MAX_PROBE_INTERVAL: Duration = Duration::from_secs(10);

/// Map a configured probe interval in milliseconds to the effective one:
/// `0` selects [`DEFAULT_PROBE_INTERVAL`]; other values are clamped to
/// [`MIN_PROBE_INTERVAL`]..=[`MAX_PROBE_INTERVAL`].
pub fn probe_interval_from_ms(ms: u64) -> Duration {
    if ms == 0 {
        return DEFAULT_PROBE_INTERVAL;
    }
    Duration::from_millis(ms).clamp(MIN_PROBE_INTERVAL, MAX_PROBE_INTERVAL)
}

/// Commit and scheduling latency a bounded-read budget should absorb on
/// top of one lock-timed-out beat.
const READ_BUDGET_LATENCY_MARGIN: Duration = Duration::from_millis(200);

/// Smallest bounded-read budget (`BUZZ_REPLICA_READ_MAX_AGE_MS`) that
/// survives one beat failing on [`PROBE_LOCK_TIMEOUT`] at `probe_interval`:
/// the newest entry is one interval old when that beat starts, ages by the
/// lock wait, and the next beat (fired at once, since missed ticks are
/// delayed rather than skipped) commits after
/// [`READ_BUDGET_LATENCY_MARGIN`]. 1700ms at the default interval. A
/// smaller budget still works, but bounded reads spill to the writer
/// whenever a beat waits out the floor lock; the relay warns at startup.
pub const fn min_read_budget(probe_interval: Duration) -> Duration {
    probe_interval
        .saturating_add(PROBE_LOCK_TIMEOUT)
        .saturating_add(READ_BUDGET_LATENCY_MARGIN)
}

/// A fence whose newest entry is older than this is stale: the probe has
/// stopped committing tokens and routing eligibility closes until a new
/// handshake completes.
///
/// Note this is an availability hygiene gate, not a soundness requirement:
/// a retained entry's proof (`token >= M` on a session implies every row
/// `<= fence_wall(M)` is present there) never decays. Closing on staleness
/// just stops spending reader checkouts once the probe is evidently dead.
pub const FENCE_STALENESS: Duration = Duration::from_secs(30);

/// Maximum age of a retained heartbeat proof for which the writer-probe
/// channel-import pin retention window (`IMPORT_PIN_RETENTION_SECS = 1800s`) is
/// guaranteed to retain every recently-ended import. Strictly greater than the
/// maximum possible ring span (`RING_CAPACITY * MAX_PROBE_INTERVAL = 1200s`) so
/// lagging replicas on non-importing channels are never evicted, while failing
/// closed on pathological >25-minute-old proofs.
pub const MAX_IMPORT_RING_PROOF_AGE: Duration = Duration::from_secs(1500);

const _: () = assert!(
    MAX_IMPORT_RING_PROOF_AGE.as_secs() > RING_CAPACITY as u64 * MAX_PROBE_INTERVAL.as_secs(),
    "MAX_IMPORT_RING_PROOF_AGE must exceed maximum ring span (RING_CAPACITY * MAX_PROBE_INTERVAL)"
);

/// `application_name` of the probe's dedicated connection, so it is
/// identifiable in `pg_stat_activity` and database-side wait reports.
pub const PROBE_APPLICATION_NAME: &str = "buzz-replica-fence-probe";

/// Bound on waiting for the probe's connection. The probe loop is the
/// pool's only, strictly sequential user, so this only ever covers a
/// (re)dial — never queueing behind serving traffic.
const PROBE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// Session `lock_timeout` on the probe connection.
///
/// While the probe waits for the exclusive floor lock, new shared
/// requesters (channel-event writes) queue behind it, so a long wait
/// stalls channel writes deployment-wide. A beat that gives up costs
/// nothing — retained proofs stand — so fail fast instead of inheriting
/// the serving writer's longer lock budget.
///
/// Every pod's probe takes the same exclusive lock and the same heartbeat
/// row lock, so probes also queue behind each other. Each holds them for a
/// few milliseconds, so this budget assumes well under a hundred relay
/// processes per writer.
const PROBE_LOCK_TIMEOUT: Duration = Duration::from_secs(1);

/// Session `statement_timeout` and `idle_in_transaction_session_timeout`
/// on the probe connection. Every probe statement is a sub-millisecond
/// point operation; the idle bound reaps a stalled client that still
/// holds the exclusive floor lock.
const PROBE_STATEMENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Client-side bound on one whole probe, covering stalls no server-side
/// timeout observes (for example a dead TCP peer). Comfortably above the
/// acquire timeout plus one lock wait plus the remaining statements.
const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// How many `(token, fence_wall)` entries the fence retains. At one probe
/// per [`DEFAULT_PROBE_INTERVAL`] (500ms) this is ~60 seconds of history,
/// and at least 36 seconds at [`MIN_PROBE_INTERVAL`] — a reader
/// session lagging further than that behind the newest token fails closed
/// (routes to the writer) rather than proving from thin air. Aurora reader
/// lag is typically tens of milliseconds; a reader minutes behind is a
/// fault, not a routing candidate.
const RING_CAPACITY: usize = 120;

// The retained window must outlast the staleness gate: if the ring held
// less than FENCE_STALENESS of history, a non-stale newest entry could
// coexist with proved-but-evicted older entries, failing sessions closed
// for capacity rather than lag. Compile-checked so a future cadence or
// capacity tweak can't silently shrink the window below the gate.
const _: () = assert!(
    RING_CAPACITY as u64 * MIN_PROBE_INTERVAL.as_millis() as u64
        > FENCE_STALENESS.as_millis() as u64,
    "fence ring must retain more history than the staleness gate"
);

/// One retained heartbeat observation: proof material for reader sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenEntry {
    /// The committed heartbeat token `M`.
    pub token: i64,
    /// Monotonic instant captured just before `M` was committed. `elapsed()`
    /// bounds (from above) how old a session observing `token >= M` can be —
    /// the freshness term of the head-routing predicate.
    pub committed_at: Instant,
    /// `min(oldest_xact_start, S) - floor - clock_margin` for `M`'s
    /// handshake: every channel-window row with `created_at <= fence_wall`
    /// is present on any session observing `token >= M`.
    pub fence_wall: DateTime<Utc>,
}

/// Channel-level historical import pin state sampled on the writer clock by
/// [`probe_once`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelImportPinState {
    /// An import session is currently warming up or active (`session_expires_at > db_now`).
    Active,
    /// The most recent import session on this channel ended (completed, aborted,
    /// or reached `session_expires_at`) at `ended_at` on the writer clock.
    EndedAt(DateTime<Utc>),
}

impl ChannelImportPinState {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Active, _) | (_, Self::Active) => Self::Active,
            (Self::EndedAt(a), Self::EndedAt(b)) => Self::EndedAt(a.max(b)),
        }
    }
}

#[derive(Debug, Default)]
struct FenceInner {
    /// Epoch the retained ring belongs to. `None` until the first probe —
    /// or after the test hook, whose injected entry deliberately bypasses
    /// the epoch comparison in [`ReplicaFence::resolve`].
    epoch: Option<Uuid>,
    /// Retained entries in strictly increasing token order.
    ring: VecDeque<TokenEntry>,
    /// Channel import pins captured on the writer during the most recent probe,
    /// keyed by `(community_id, channel_id)`. Empty whenever no channel has an
    /// active import or one within [`crate::channel_import::IMPORT_PIN_RETENTION_SECS`].
    import_pins: HashMap<(CommunityId, Uuid), ChannelImportPinState>,
}

/// Outcome of recording one probe sample.
#[derive(Debug, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Entry retained; proofs may cite it.
    Recorded,
    /// The token went backwards within the same epoch — a restore that kept
    /// the old epoch. The ring was cleared and the entry discarded; the
    /// probe must rotate the epoch before recording again (a reader still on
    /// the pre-rewind timeline could otherwise observe a *higher* token that
    /// proves nothing about the new timeline).
    TokenRegression,
}

/// Outcome of resolving one reader-session observation against the ring.
/// Everything but [`ResolveOutcome::Proved`] fails closed (routes to the
/// writer); the variants exist so route metrics can name the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// The observation proves this retained entry.
    Proved(TokenEntry),
    /// The observed epoch is not the ring's epoch — the session is on a
    /// different timeline (restore) or the ring was rotated under it.
    EpochMismatch,
    /// The observed token is below every retained entry: the reader lags
    /// further than the ring remembers (or the ring is empty).
    TokenBehind,
}

impl ResolveOutcome {
    /// The proved entry, if any.
    pub fn proved(self) -> Option<TokenEntry> {
        match self {
            ResolveOutcome::Proved(entry) => Some(entry),
            _ => None,
        }
    }
}

/// Shared fence state. `Db` holds an `Arc` of this; the probe task records
/// entries and per-request routing resolves proofs against it.
#[derive(Debug, Default)]
pub struct ReplicaFence {
    inner: Mutex<FenceInner>,
    /// Woken after every recorded entry, for readers waiting on a newer beat.
    recorded: tokio::sync::Notify,
}

impl ReplicaFence {
    /// A new fence, initially closed (empty ring).
    pub fn new() -> Self {
        Self::default()
    }

    /// Test hook: drop all retained proofs, so reads route to the writer.
    #[cfg(test)]
    pub(crate) fn close(&self) {
        let mut inner = self.inner.lock().expect("fence lock poisoned");
        inner.ring.clear();
    }

    /// Record one probe sample. Epoch changes (re-seed) clear the ring and
    /// start a new one under the observed epoch — sound, because an entry
    /// only proves commits on its own timeline and readers must match the
    /// epoch to cite it. A same-epoch token regression is the unsafe case:
    /// see [`RecordOutcome::TokenRegression`].
    pub fn record(
        &self,
        token: i64,
        epoch: Uuid,
        committed_at: Instant,
        fence_wall: DateTime<Utc>,
    ) -> RecordOutcome {
        self.record_with_import_pins(token, epoch, committed_at, fence_wall, HashMap::new())
    }

    /// Record one probe sample along with the writer-sampled channel-import pin
    /// table observed before `token` committed.
    pub fn record_with_import_pins(
        &self,
        token: i64,
        epoch: Uuid,
        committed_at: Instant,
        fence_wall: DateTime<Utc>,
        import_pins: HashMap<(CommunityId, Uuid), ChannelImportPinState>,
    ) -> RecordOutcome {
        let mut inner = self.inner.lock().expect("fence lock poisoned");
        if inner.epoch != Some(epoch) {
            inner.ring.clear();
            inner.epoch = Some(epoch);
        } else if inner.ring.back().is_some_and(|last| token <= last.token) {
            inner.ring.clear();
            return RecordOutcome::TokenRegression;
        }
        if inner.ring.len() == RING_CAPACITY {
            inner.ring.pop_front();
        }
        inner.ring.push_back(TokenEntry {
            token,
            committed_at,
            fence_wall,
        });
        inner.import_pins = import_pins;
        drop(inner);
        self.recorded.notify_waiters();
        RecordOutcome::Recorded
    }

    /// Check in memory (zero DB queries) whether covered reads for
    /// `(community_id, channel_id)` — or any channel in `community_id` when
    /// `channel_id` is `None` — must route to the writer for a reader session
    /// that proved `entry`.
    ///
    /// Both `entry.fence_wall + CREATED_AT_FLOOR_SECS` (equal to
    /// `min(oldest_xact_start, S) - FENCE_CLOCK_MARGIN_SECS`) and `ended_at`
    /// originate from the writer's database clock, eliminating cross-host clock
    /// skew.
    pub fn is_channel_import_pinned(
        &self,
        community_id: CommunityId,
        channel_id: Option<Uuid>,
        entry: &TokenEntry,
    ) -> bool {
        if entry.committed_at.elapsed() > MAX_IMPORT_RING_PROOF_AGE {
            return true;
        }
        let inner = self.inner.lock().expect("fence lock poisoned");
        if inner.import_pins.is_empty() {
            return false;
        }
        let entry_barrier = entry.fence_wall + chrono::Duration::seconds(CREATED_AT_FLOOR_SECS);
        let pinned = |state: &ChannelImportPinState| match *state {
            ChannelImportPinState::Active => true,
            ChannelImportPinState::EndedAt(ended_at) => entry_barrier <= ended_at,
        };
        match channel_id {
            Some(ch) => inner
                .import_pins
                .get(&(community_id, ch))
                .is_some_and(pinned),
            None => inner
                .import_pins
                .iter()
                .any(|((cid, _), state)| *cid == community_id && pinned(state)),
        }
    }

    /// Wait until the fence holds a heartbeat sent at or after `since`, or
    /// until `deadline`. Returns whether it does. Wakes on each recorded
    /// beat rather than polling, so a reconnect wave of waiters costs no
    /// work between beats.
    pub async fn wait_for_beat_sent_since(&self, since: Instant, deadline: Instant) -> bool {
        loop {
            let recorded = self.recorded.notified();
            tokio::pin!(recorded);
            // Register before checking, so a beat recorded in between wakes us.
            recorded.as_mut().enable();
            if self
                .newest()
                .is_some_and(|entry| entry.committed_at >= since)
            {
                return true;
            }
            if tokio::time::timeout_at(deadline.into(), recorded)
                .await
                .is_err()
            {
                return false;
            }
        }
    }

    /// Resolve the strongest proof a reader session's observation supports:
    /// the greatest retained entry with `entry.token <= observed_token`,
    /// provided the observed epoch matches the ring's. Non-`Proved` outcomes
    /// fail closed; they are distinguished only for route metrics.
    pub fn resolve(&self, observed_token: i64, observed_epoch: Uuid) -> ResolveOutcome {
        let inner = self.inner.lock().expect("fence lock poisoned");
        match inner.epoch {
            Some(e) if e != observed_epoch => return ResolveOutcome::EpochMismatch,
            // `None` with a non-empty ring only happens via the test hook;
            // the epoch comparison is deliberately skipped there.
            _ => {}
        }
        inner
            .ring
            .iter()
            .rev()
            .find(|entry| entry.token <= observed_token)
            .copied()
            .map_or(ResolveOutcome::TokenBehind, ResolveOutcome::Proved)
    }

    /// The newest retained entry, staleness-gated. Used as the cheap
    /// pre-check before spending a reader checkout, and for observability.
    pub fn newest(&self) -> Option<TokenEntry> {
        let inner = self.inner.lock().expect("fence lock poisoned");
        inner
            .ring
            .back()
            .filter(|entry| entry.committed_at.elapsed() <= FENCE_STALENESS)
            .copied()
    }

    /// Age of the newest retained entry, ungated (observability: how long
    /// since the probe last committed a token).
    pub fn heartbeat_age(&self) -> Option<Duration> {
        self.last_committed_at().map(|at| at.elapsed())
    }

    /// Commit instant of the newest retained entry, ungated.
    fn last_committed_at(&self) -> Option<Instant> {
        let inner = self.inner.lock().expect("fence lock poisoned");
        inner.ring.back().map(|entry| entry.committed_at)
    }

    /// The newest fence wall, or `None` when closed or stale.
    ///
    /// Rows with `created_at <= fence` are verified present on a reader
    /// session that proves the newest entry; whether a *given* session does
    /// is decided per request via [`ReplicaFence::resolve`].
    pub fn verified_through(&self) -> Option<DateTime<Utc>> {
        self.newest().map(|entry| entry.fence_wall)
    }

    /// Whether some retained entry's wall covers `ts` — the cheap routing
    /// pre-check (the connection-local observation still has to prove it).
    pub fn covers(&self, ts: DateTime<Utc>) -> bool {
        self.verified_through().is_some_and(|fence| ts <= fence)
    }

    /// Test hook: force the fence open through `ts` without a probe.
    /// Injects an entry any observed token satisfies (`i64::MIN`) with no
    /// epoch recorded, so the epoch comparison is bypassed — routing tests
    /// stand up a divergent fake replica whose heartbeat epoch differs from
    /// the writer's.
    pub fn force_open_for_tests(&self, ts: DateTime<Utc>) {
        self.force_open_for_tests_at(ts, Instant::now());
    }

    /// [`ReplicaFence::force_open_for_tests`] with an explicit commit
    /// instant, for pinning age-gated behavior (head-budget and staleness
    /// tests inject entries "committed" in the past).
    pub fn force_open_for_tests_at(&self, ts: DateTime<Utc>, committed_at: Instant) {
        let mut inner = self.inner.lock().expect("fence lock poisoned");
        inner.epoch = None;
        inner.ring.clear();
        inner.ring.push_back(TokenEntry {
            token: i64::MIN,
            committed_at,
            fence_wall: ts,
        });
        drop(inner);
        self.recorded.notify_waiters();
    }
}

/// One writer-side sample of the ordered handshake.
#[derive(Debug)]
struct WriterSample {
    /// `S`: writer `clock_timestamp()` captured first.
    sampled_at: DateTime<Utc>,
    /// Oldest open transaction among other client backends at scan time,
    /// or `None` when no transaction was open.
    oldest_xact_start: Option<DateTime<Utc>>,
    /// `M`: the heartbeat token committed **last**, after the scan.
    token: i64,
    /// Heartbeat epoch returned with `M`.
    epoch: Uuid,
    /// Monotonic instant captured immediately before committing `M` — an
    /// upper bound on how old a session observing `token >= M` can be.
    committed_at: Instant,
    /// Active and recently-ended channel import pins observed on the writer
    /// before `M` committed.
    import_pins: HashMap<(CommunityId, Uuid), ChannelImportPinState>,
}

/// Errors that fail one probe. All variants are logged and treated
/// identically: the probe records no entry, and the retained entries stand.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    /// A probe query against the writer failed.
    #[error("writer probe query failed: {0}")]
    Writer(#[from] sqlx::Error),
    /// `pg_stat_activity` hid state for another backend that could hold an
    /// open transaction — the oldest-xact term cannot be trusted.
    #[error(
        "pg_stat_activity visibility incomplete: {masked} other client backend(s) with masked or \
         unrecognized state — probe role needs pg_monitor"
    )]
    MaskedActivity {
        /// Number of other client backends with masked/unknown state.
        masked: i64,
    },
    /// A prepared (2PC) transaction exists. Its rows were floor-checked at
    /// insert time, which `pg_prepared_xacts` cannot bound, and no supported
    /// writer prepares transactions — treat it as out-of-band.
    #[error(
        "{prepared} prepared transaction(s) in pg_prepared_xacts — out-of-band writer; \
         replica floor cannot bound their rows"
    )]
    PreparedTransactions {
        /// Number of prepared transactions in the cluster.
        prepared: i64,
    },
    /// The single heartbeat row (migration 0026) is missing on the writer.
    #[error("replica_heartbeat row missing on the writer — migration 0026 not applied?")]
    HeartbeatRowMissing,
    /// The whole probe overran [`PROBE_DEADLINE`] without any server-side
    /// timeout firing (for example a stalled connection).
    #[error("replica fence probe exceeded its {0:?} deadline")]
    Deadline(Duration),
}

impl ProbeError {
    /// Stable, low-cardinality failure class for spans and logs.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Writer(sqlx::Error::PoolTimedOut) => "acquire_timeout",
            Self::Writer(sqlx::Error::PoolClosed) => "pool_closed",
            Self::Writer(sqlx::Error::Database(e)) => match e.code().as_deref() {
                // lock_not_available: the probe's `lock_timeout` fired.
                Some("55P03") => "lock_timeout",
                // query_canceled: the probe's `statement_timeout` fired.
                Some("57014") => "statement_timeout",
                _ => "database",
            },
            Self::Writer(sqlx::Error::Io(_)) => "io",
            Self::Writer(_) => "writer",
            Self::MaskedActivity { .. } => "masked_activity",
            Self::PreparedTransactions { .. } => "prepared_transactions",
            Self::HeartbeatRowMissing => "heartbeat_row_missing",
            Self::Deadline(_) => "deadline",
        }
    }
}

impl crate::error::DatastoreSpanError for ProbeError {
    fn span_error_type(&self) -> &'static str {
        match self {
            Self::Writer(e) => e.span_error_type(),
            Self::MaskedActivity { .. } => "masked_activity",
            Self::PreparedTransactions { .. } => "prepared_transactions",
            Self::HeartbeatRowMissing => "heartbeat_row_missing",
            Self::Deadline(_) => "deadline",
        }
    }

    fn span_driver_error(&self) -> Option<crate::error::SpanDriverError<'_>> {
        match self {
            Self::Writer(e) => e.span_driver_error(),
            _ => None,
        }
    }
}

/// Connect the probe's dedicated one-connection pool.
///
/// The probe must not borrow the serving writer pool: under load its beat
/// then queues behind request traffic for up to that pool's acquire
/// timeout, every pod's newest token ages past the bounded-read budget at
/// once, and reads spill onto the writer that is already saturated. A pool
/// of its own keeps the beat independent of serving load, the way the push
/// producer's pool keeps push work off it. It costs one extra writer
/// connection per relay process.
///
/// It reuses the writer's credentials and connection lifetime, so it
/// follows writer failover the same way. It does not run the writer pool's
/// `after_connect` policy: the probe never writes `events`, so it needs no
/// floor-guard arming, and it installs its own tighter timeouts (see
/// [`PROBE_LOCK_TIMEOUT`], [`PROBE_STATEMENT_TIMEOUT`]). The pool is lazy,
/// so a writer outage cannot make startup depend on it.
pub fn connect_probe_pool(writer: &PgPool) -> PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .acquire_timeout(PROBE_ACQUIRE_TIMEOUT)
        .max_lifetime(writer.options().get_max_lifetime())
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::query(
                    "SELECT set_config('lock_timeout', $1, false), \
                            set_config('statement_timeout', $2, false), \
                            set_config('idle_in_transaction_session_timeout', $2, false)",
                )
                .bind(millis(PROBE_LOCK_TIMEOUT).to_string())
                .bind(millis(PROBE_STATEMENT_TIMEOUT).to_string())
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect_lazy_with(
            (*writer.connect_options())
                .clone()
                .application_name(PROBE_APPLICATION_NAME),
        )
}

/// Wall time of each probe phase, recorded on the probe span and in the
/// failure log. Phases a failed probe never reached stay zero.
#[derive(Debug, Default, Clone, Copy)]
struct ProbeTimings {
    /// Waiting for the probe connection (a dial, at most).
    acquire: Duration,
    /// `BEGIN` plus waiting for the exclusive floor lock.
    lock: Duration,
    /// Sampling `S` and scanning `pg_stat_activity`.
    scan: Duration,
    /// The heartbeat `UPDATE ... RETURNING`.
    heartbeat: Duration,
    /// `COMMIT`.
    commit: Duration,
}

/// What one probe observed about itself, beyond its result.
#[derive(Debug, Default, Clone, Copy)]
struct ProbeTrace {
    timings: ProbeTimings,
    /// Time between the previously retained beat and this one's commit;
    /// `None` before the first beat or when this probe failed.
    beat_gap: Option<Duration>,
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Await `phase`, storing its wall time in `slot` whatever its outcome.
///
/// The time is stored on drop, so a phase cut off by [`PROBE_DEADLINE`]
/// still reports how long it had been running — the stalled phase is the
/// one the failure log most needs to name.
async fn timed<T>(slot: &mut Duration, phase: impl std::future::Future<Output = T>) -> T {
    struct Stamp<'a> {
        slot: &'a mut Duration,
        started: Instant,
    }
    impl Drop for Stamp<'_> {
        fn drop(&mut self) {
            *self.slot = self.started.elapsed();
        }
    }
    let _stamp = Stamp {
        slot,
        started: Instant::now(),
    };
    phase.await
}

/// Check out the probe connection. Its own span (and the
/// `buzz_db_operation_duration_seconds` series the span macro records)
/// makes the probe's connection wait directly visible.
#[datastore_span(name = "replica_fence_probe_acquire", system = "postgresql")]
async fn acquire_probe_connection(pool: &PgPool) -> Result<PoolConnection<Postgres>, sqlx::Error> {
    pool.acquire().await
}

/// Take the exclusive replica-floor lock, draining compliant shared-lock
/// channel writers. Spanned separately: this is the probe's only wait on
/// other database sessions.
#[datastore_span(name = "replica_fence_probe_lock", system = "postgresql")]
async fn take_floor_lock(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(REPLICA_FLOOR_LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

/// Take one ordered writer sample: under the exclusive replica-floor lock,
/// sample S, then activity scan, then commit the heartbeat token **last**.
///
/// The statements are separately awaited on one pinned writer transaction;
/// a single SELECT would not guarantee evaluation order across the
/// subexpressions, reopening the race this ordering exists to close.
async fn sample_writer(
    writer: &PgPool,
    timings: &mut ProbeTimings,
) -> Result<WriterSample, ProbeError> {
    let connection = timed(&mut timings.acquire, acquire_probe_connection(writer)).await?;

    let mut tx = timed(&mut timings.lock, async {
        let mut tx = sqlx::Transaction::begin(connection, None).await?;
        take_floor_lock(&mut tx).await?;
        Ok::<_, sqlx::Error>(tx)
    })
    .await?;

    let (sampled_at, oldest_xact_start, import_pins) = timed(&mut timings.scan, async {
        // 1. S first.
        let sampled_at: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;

        // 2. Activity scan. Classification (fail closed on anything unknown):
        //    - `backend_type IS NULL` → masked. CRITICAL: an unprivileged view
        //      masks `backend_type` itself along with `state`/`xact_start`
        //      (verified on PG 16/17), so filtering on
        //      `backend_type = 'client backend'` would silently EXCLUDE masked
        //      rows and fail open. Masked rows must be detected before any
        //      backend-type filter;
        //    - client backend with `state IS NULL`, or a transactional/unknown
        //      state with NULL `xact_start` → masked → error;
        //    - client backend, `state = 'idle'`, NULL `xact_start`
        //                                 → no transaction → safely ignore;
        //    - any row with non-NULL `xact_start` (any backend type)
        //                                 → include in the minimum. Background
        //      workers cannot insert events rows, but counting them is the
        //      conservative direction (a long autovacuum merely holds the fence
        //      back), and it keeps the classification simple.
        //    Scope is every other backend regardless of role or application
        //    name: every open transaction must be representable in the
        //    oldest-xact term. Out-of-band writes require a closed breaker.
        //
        //    Prepared transactions (2PC) are a bucket of their own: while
        //    prepared they have left `pg_stat_activity` but can still commit
        //    after the token. Only the retired deferred trigger checked their
        //    rows at PREPARE; the insert-time app guard runs earlier, at a clock
        //    `pg_prepared_xacts` does not expose, so `prepared` no longer bounds
        //    their rows. No supported writer issues PREPARE TRANSACTION (the
        //    source policy enforces it) and `max_prepared_transactions` defaults
        //    to 0, so any prepared transaction is out-of-band: fail closed. The
        //    count is cluster-wide, like the activity scan: a prepared
        //    transaction in any database on the writer is outside the supported
        //    deploy, so it closes the fence rather than being scoped away.
        let row = sqlx::query(
            r#"
            SELECT
                (SELECT min(xact_start)
                   FROM pg_stat_activity
                  WHERE pid <> pg_backend_pid()) AS oldest_xact_start,
                (SELECT count(*) FROM pg_prepared_xacts) AS prepared,
                (SELECT count(*)
                   FROM pg_stat_activity
                  WHERE pid <> pg_backend_pid()
                    AND (backend_type IS NULL
                         OR (backend_type = 'client backend'
                             AND (state IS NULL
                                  OR (state <> 'idle' AND xact_start IS NULL))))
                ) AS masked
            "#,
        )
        .fetch_one(&mut *tx)
        .await?;
        let masked: i64 = row.get("masked");
        if masked > 0 {
            return Err(ProbeError::MaskedActivity { masked });
        }
        let prepared: i64 = row.get("prepared");
        if prepared > 0 {
            return Err(ProbeError::PreparedTransactions { prepared });
        }
        let oldest_xact_start: Option<DateTime<Utc>> = row.get("oldest_xact_start");

        // 2b. Collect active and recently-ended channel import pins on the
        //     sampled writer clock (`sampled_at`). Binding `sampled_at` as a
        //     parameter (instead of volatile `clock_timestamp()`) lets
        //     `idx_channel_import_jobs_writer_pin` serve this as a narrow index
        //     range scan regardless of historical job count, and excludes
        //     long-expired abandoned sessions whose `writer_pinned_until` has
        //     elapsed.
        // scope-lint: fleet: deployment-wide replica-fence probe collects active/recent channel import pins across all communities
        let pin_rows = sqlx::query(
            "SELECT community_id, channel_id, \
                    CASE \
                        WHEN status IN ('warming_up', 'active') AND session_expires_at > $1 THEN NULL \
                        WHEN status IN ('warming_up', 'active') THEN session_expires_at \
                        ELSE COALESCE(completed_at, updated_at) \
                    END AS ended_at \
             FROM channel_import_jobs \
             WHERE writer_pinned_until > $1",
        )
        .bind(sampled_at)
        .fetch_all(&mut *tx)
        .await?;
        let mut import_pins: HashMap<(CommunityId, Uuid), ChannelImportPinState> =
            HashMap::with_capacity(pin_rows.len());
        for pin_row in pin_rows {
            let cid = CommunityId::from_uuid(pin_row.get::<Uuid, _>("community_id"));
            let ch_id: Uuid = pin_row.get("channel_id");
            let ended_at: Option<DateTime<Utc>> = pin_row.get("ended_at");
            let state = match ended_at {
                None => ChannelImportPinState::Active,
                Some(ts) => ChannelImportPinState::EndedAt(ts),
            };
            import_pins
                .entry((cid, ch_id))
                .and_modify(|cur| *cur = cur.merge(state))
                .or_insert(state);
        }

        Ok((sampled_at, oldest_xact_start, import_pins))
    })
    .await?;

    // 3. Token commit LAST, on the same pinned connection. The single-row
    //    UPDATE serializes concurrent pods' probes, so RETURNING token is
    //    globally commit-ordered. `committed_at` is captured before the
    //    round trip so `elapsed()` over-estimates the observation's age —
    //    the conservative direction for the head-freshness bound.
    let committed_at = Instant::now();
    let row = timed(
        &mut timings.heartbeat,
        sqlx::query(
            "UPDATE replica_heartbeat SET token = token + 1 WHERE id = 1 RETURNING token, epoch",
        )
        .fetch_optional(&mut *tx),
    )
    .await?
    .ok_or(ProbeError::HeartbeatRowMissing)?;

    let sample = WriterSample {
        sampled_at,
        oldest_xact_start,
        token: row.get("token"),
        epoch: row.get("epoch"),
        committed_at,
        import_pins,
    };
    timed(&mut timings.commit, tx.commit()).await?;
    Ok(sample)
}

/// The fence wall proved by one handshake:
/// `min(oldest_xact_start, S) - floor - clock_margin`.
fn fence_wall(sample_s: DateTime<Utc>, oldest_xact_start: Option<DateTime<Utc>>) -> DateTime<Utc> {
    let lower = match oldest_xact_start {
        Some(oldest) => oldest.min(sample_s),
        None => sample_s,
    };
    lower
        - chrono::Duration::seconds(CREATED_AT_FLOOR_SECS)
        - chrono::Duration::seconds(FENCE_CLOCK_MARGIN_SECS)
}

/// Run one full handshake and record the resulting `(token, fence_wall)`.
///
/// On a same-epoch token regression (the writer was restored from a backup
/// that kept its epoch), the retained ring has already been cleared by
/// [`ReplicaFence::record`]; this additionally **rotates the epoch** on the
/// writer and records the rotated token, so a reader still serving the
/// pre-rewind timeline (whose old, higher token would otherwise satisfy
/// `token >= M`) fails the epoch check instead of proving stale coverage.
///
/// `writer` is the probe's own pool in production ([`connect_probe_pool`]).
pub async fn probe_once(writer: &PgPool, fence: &ReplicaFence) -> Result<TokenEntry, ProbeError> {
    probe_traced(writer, fence, &mut ProbeTrace::default()).await
}

/// [`probe_once`] under one span carrying every phase's wall time, the gap
/// since the previous beat, and the failure class, bounded by
/// [`PROBE_DEADLINE`].
#[datastore_span(
    name = "replica_fence_probe",
    system = "postgresql",
    fields(
        acquire_ms = ::tracing::field::Empty,
        lock_ms = ::tracing::field::Empty,
        scan_ms = ::tracing::field::Empty,
        heartbeat_ms = ::tracing::field::Empty,
        commit_ms = ::tracing::field::Empty,
        beat_gap_ms = ::tracing::field::Empty,
        token = ::tracing::field::Empty,
        error_kind = ::tracing::field::Empty,
    )
)]
async fn probe_traced(
    writer: &PgPool,
    fence: &ReplicaFence,
    trace: &mut ProbeTrace,
) -> Result<TokenEntry, ProbeError> {
    let previous = fence.last_committed_at();
    let result = match tokio::time::timeout(
        PROBE_DEADLINE,
        probe_untraced(writer, fence, &mut trace.timings),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(ProbeError::Deadline(PROBE_DEADLINE)),
    };
    if let Ok(entry) = &result {
        trace.beat_gap = previous.map(|at| entry.committed_at.saturating_duration_since(at));
    }

    let span = tracing::Span::current();
    let timings = trace.timings;
    span.record("acquire_ms", millis(timings.acquire));
    span.record("lock_ms", millis(timings.lock));
    span.record("scan_ms", millis(timings.scan));
    span.record("heartbeat_ms", millis(timings.heartbeat));
    span.record("commit_ms", millis(timings.commit));
    match &result {
        Ok(entry) => {
            span.record("token", entry.token);
            if let Some(gap) = trace.beat_gap {
                span.record("beat_gap_ms", millis(gap));
            }
        }
        Err(error) => {
            span.record("error_kind", error.kind());
        }
    }
    result
}

async fn probe_untraced(
    writer: &PgPool,
    fence: &ReplicaFence,
    timings: &mut ProbeTimings,
) -> Result<TokenEntry, ProbeError> {
    let sample = sample_writer(writer, timings).await?;
    let wall = fence_wall(sample.sampled_at, sample.oldest_xact_start);
    let import_pins = sample.import_pins;
    match fence.record_with_import_pins(
        sample.token,
        sample.epoch,
        sample.committed_at,
        wall,
        import_pins.clone(),
    ) {
        RecordOutcome::Recorded => Ok(TokenEntry {
            token: sample.token,
            committed_at: sample.committed_at,
            fence_wall: wall,
        }),
        RecordOutcome::TokenRegression => {
            tracing::warn!(
                token = sample.token,
                "replica heartbeat token regressed within its epoch (restore?); rotating epoch"
            );
            // The rotation commit happens after this sample's activity scan,
            // so the same three-bucket argument (and the same wall) holds
            // for the rotated token.
            let committed_at = Instant::now();
            let mut connection = acquire_probe_connection(writer).await?;
            let row = sqlx::query(
                "UPDATE replica_heartbeat SET epoch = gen_random_uuid(), token = token + 1 \
                 WHERE id = 1 RETURNING token, epoch",
            )
            .fetch_optional(&mut *connection)
            .await?
            .ok_or(ProbeError::HeartbeatRowMissing)?;
            let token: i64 = row.get("token");
            let epoch: Uuid = row.get("epoch");
            // A fresh epoch always clears and records; regression is
            // impossible against an empty ring.
            fence.record_with_import_pins(token, epoch, committed_at, wall, import_pins);
            Ok(TokenEntry {
                token,
                committed_at,
                fence_wall: wall,
            })
        }
    }
}

/// The Aurora **PostgreSQL** instance-identity function. Named once so the
/// capability probe and the observation query can never disagree — and
/// pinned by a unit test, because the MySQL-family spelling
/// (`aurora_server_id`) is a near-miss that would make the capability probe
/// cache a permanent `false` on real Aurora (42883) and silently strip the
/// instance id from canary evidence.
pub const AURORA_IDENTITY_FN: &str = "aurora_db_instance_identifier";

/// Whether this reader endpoint supports [`AURORA_IDENTITY_FN`] — probed
/// ONCE per process on a plain autocommit checkout, never inside a request
/// transaction (an undefined-function error would abort the transaction
/// and fail the proof). `Ok(false)` is the definitive "not Aurora" answer
/// (undefined_function, SQLSTATE 42883); transient errors surface as `Err`
/// so the caller can retry the probe on a later request instead of caching
/// a wrong answer.
#[datastore_span(
    name = "replica_fence_reader_supports_aurora_identity",
    system = "postgresql",
    pool = "reader"
)]
pub async fn reader_supports_aurora_identity(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    // scope-lint: manual: calls an Aurora identity function, touches no table
    match sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {AURORA_IDENTITY_FN}()"
    )))
    .fetch_one(&mut *conn)
    .await
    {
        Ok(_) => Ok(true),
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42883") => Ok(false),
        Err(e) => Err(e),
    }
}

/// Observe the heartbeat on a specific reader session — the
/// connection-local half of the proof. Returns the observed token/epoch
/// plus the backend identity of the session for route-decision evidence:
/// `addr:port pid=N` (`local` on unix sockets), prefixed with the Aurora
/// instance id when `aurora` is set (only pass `true` after
/// [`reader_supports_aurora_identity`] confirmed it — the function
/// reference fails at parse time on plain Postgres). `None` when the row
/// is missing there (migration not yet replayed): fail closed.
pub async fn observe_heartbeat(
    conn: &mut PgConnection,
    aurora: bool,
) -> Result<Option<HeartbeatObservation>, sqlx::Error> {
    // scope-lint: manual: reads replica_heartbeat only, not a tenant table
    const ADDR_PID: &str = "COALESCE(host(inet_server_addr()) || ':' || \
         inet_server_port()::text, 'local') || ' pid=' || pg_backend_pid()::text";
    let sql = if aurora {
        format!(
            "SELECT token, epoch, {AURORA_IDENTITY_FN}() || ' @ ' || {ADDR_PID} AS backend \
             FROM replica_heartbeat WHERE id = 1"
        )
    } else {
        format!(
            "SELECT token, epoch, {ADDR_PID} AS backend \
             FROM replica_heartbeat WHERE id = 1"
        )
    };
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.map(|r| HeartbeatObservation {
        token: r.get("token"),
        epoch: r.get("epoch"),
        backend: r.get("backend"),
    }))
}

/// One reader-session heartbeat observation (see [`observe_heartbeat`]).
#[derive(Debug, Clone)]
pub struct HeartbeatObservation {
    /// The token the session has replayed through.
    pub token: i64,
    /// The epoch the session observes — must match the ring's.
    pub epoch: Uuid,
    /// Backend identity of the observed session, so live evidence records
    /// which reader served both proof and page.
    pub backend: String,
}

/// Background probe loop: commit a heartbeat token every `probe_interval`
/// (see [`probe_interval_from_ms`]). Runs for the life of the process.
/// `writer` is the probe's own pool ([`connect_probe_pool`]), never the
/// serving writer pool.
pub async fn run_probe(writer: PgPool, fence: Arc<ReplicaFence>, probe_interval: Duration) {
    let mut interval = tokio::time::interval(probe_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut state = ProbeLoopState::default();
    loop {
        interval.tick().await;
        probe_tick(&writer, &fence, &mut state).await;
    }
}

/// How often a run of failed, slow or late beats is logged. Every beat is
/// still on its span; the log only marks the
/// episode, so a degraded writer cannot turn the probe cadence into a log
/// flood.
const PROBE_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Admits at most one log line per [`PROBE_LOG_INTERVAL`], counting the
/// rest.
#[derive(Debug, Default)]
struct LogThrottle {
    last: Option<Instant>,
    suppressed: u64,
}

impl LogThrottle {
    /// `Some(suppressed since the last admitted line)` when a line may be
    /// logged now.
    fn admit(&mut self, now: Instant) -> Option<u64> {
        if self
            .last
            .is_some_and(|at| now.duration_since(at) < PROBE_LOG_INTERVAL)
        {
            self.suppressed += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// Log state carried across probe ticks.
#[derive(Debug, Default)]
struct ProbeLoopState {
    /// Failed probes since the last success.
    consecutive_failures: u64,
    /// Failure lines; reset on recovery so a new run's first failure
    /// always logs.
    failure_log: LogThrottle,
}

/// One probe-loop tick. A failure is logged and keeps the retained entries:
/// they were proved by earlier handshakes and stay valid, so one failed
/// probe must not route every read to the writer. Only staleness
/// ([`FENCE_STALENESS`]) closes a fence whose probe keeps failing.
async fn probe_tick(writer: &PgPool, fence: &ReplicaFence, state: &mut ProbeLoopState) {
    let mut trace = ProbeTrace::default();
    let result = probe_traced(writer, fence, &mut trace).await;
    let timings = trace.timings;
    match result {
        Err(e) => {
            state.consecutive_failures += 1;
            let Some(suppressed) = state.failure_log.admit(Instant::now()) else {
                return;
            };
            tracing::warn!(
                error = %e,
                error_kind = e.kind(),
                consecutive_failures = state.consecutive_failures,
                suppressed,
                heartbeat_age_ms = fence.heartbeat_age().map(millis),
                acquire_ms = millis(timings.acquire),
                lock_ms = millis(timings.lock),
                scan_ms = millis(timings.scan),
                heartbeat_ms = millis(timings.heartbeat),
                commit_ms = millis(timings.commit),
                "replica fence probe failed; retained proofs stand"
            );
        }
        Ok(entry) if state.consecutive_failures > 0 => {
            tracing::info!(
                token = entry.token,
                failed_probes = state.consecutive_failures,
                beat_gap_ms = trace.beat_gap.map(millis),
                "replica fence probe recovered"
            );
            state.consecutive_failures = 0;
            state.failure_log = LogThrottle::default();
        }
        Ok(_) => {}
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;
    use crate::test_support::{ScratchDb, ScratchRole};

    /// A private scratch database with migrations applied: the probe tests
    /// mutate the singleton heartbeat row (rewind/rotate), which must never
    /// race the shared dev database or each other. Dropping the guard drops
    /// the database.
    async fn scratch_db() -> (PgPool, ScratchDb) {
        ScratchDb::migrated(&crate::test_support::database_url(), "fence_probe").await
    }

    #[test]
    fn fence_starts_closed_and_opens_on_record() {
        let fence = ReplicaFence::new();
        assert!(fence.verified_through().is_none(), "must start closed");
        assert!(!fence.covers(Utc::now() - chrono::Duration::days(365)));

        let ts = Utc::now();
        let epoch = Uuid::new_v4();
        assert_eq!(
            fence.record(1, epoch, Instant::now(), ts),
            RecordOutcome::Recorded
        );
        assert_eq!(fence.verified_through(), Some(ts));
        assert!(fence.covers(ts - chrono::Duration::seconds(1)));
        assert!(fence.covers(ts), "boundary is inclusive");
        assert!(!fence.covers(ts + chrono::Duration::seconds(1)));

        fence.close();
        assert!(fence.verified_through().is_none(), "close() must close");
        assert!(!fence.covers(ts - chrono::Duration::days(365)));
    }

    #[test]
    fn stale_fence_reads_as_closed() {
        let fence = ReplicaFence::new();
        let ts = Utc::now();
        // Newest entry committed longer ago than the staleness budget.
        let stale_instant = Instant::now() - (FENCE_STALENESS + Duration::from_secs(1));
        fence.record(1, Uuid::new_v4(), stale_instant, ts);
        assert!(
            fence.verified_through().is_none(),
            "a fence the probe stopped confirming must read as closed"
        );
        // heartbeat_age is deliberately ungated (observability).
        assert!(fence.heartbeat_age().expect("entry retained") > FENCE_STALENESS);
    }

    /// A failed probe proves nothing new but must keep what earlier probes
    /// proved: the retained entry still answers `newest()` and `resolve()`.
    /// Closing here routed every read to the writer until the next success.
    #[tokio::test]
    async fn failed_probe_keeps_retained_proofs() {
        let fence = ReplicaFence::new();
        let epoch = Uuid::new_v4();
        let wall = Utc::now();
        fence.record(7, epoch, Instant::now(), wall);

        let writer = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy(&crate::test_support::database_url())
            .expect("construct lazy writer pool");
        writer.close().await;
        probe_once(&writer, &fence)
            .await
            .expect_err("a closed writer pool fails the probe");

        probe_tick(&writer, &fence, &mut ProbeLoopState::default()).await;

        let newest = fence
            .newest()
            .expect("retained proof survives a failed probe");
        assert_eq!((newest.token, newest.fence_wall), (7, wall));
        assert!(matches!(
            fence.resolve(7, epoch),
            ResolveOutcome::Proved(entry) if entry.token == 7
        ));

        // The retained entry is also what catches an epoch-keeping restore
        // across the outage: a rewound token is a regression, not a fresh
        // start. An emptied ring here would accept it under the old epoch.
        assert_eq!(
            fence.record(5, epoch, Instant::now(), wall),
            RecordOutcome::TokenRegression
        );
    }

    /// An unset interval selects the default, a set one is clamped to the
    /// accepted range, and the budget floor covers one lock-timed-out beat.
    #[test]
    fn probe_interval_defaults_and_clamps() {
        assert_eq!(probe_interval_from_ms(0), DEFAULT_PROBE_INTERVAL);
        assert_eq!(probe_interval_from_ms(400), Duration::from_millis(400));
        assert_eq!(probe_interval_from_ms(1), MIN_PROBE_INTERVAL);
        assert_eq!(probe_interval_from_ms(u64::MAX), MAX_PROBE_INTERVAL);
        assert_eq!(
            min_read_budget(DEFAULT_PROBE_INTERVAL),
            Duration::from_millis(1700)
        );
        assert_eq!(
            min_read_budget(Duration::from_millis(400)),
            Duration::from_millis(1600)
        );
    }

    /// The probe's log throttle admits one line per interval and reports
    /// how many it held back.
    #[test]
    fn probe_log_throttle_admits_one_line_per_interval() {
        let mut throttle = LogThrottle::default();
        let start = Instant::now();
        assert_eq!(throttle.admit(start), Some(0), "first line always logs");
        assert_eq!(throttle.admit(start + Duration::from_secs(1)), None);
        assert_eq!(throttle.admit(start + Duration::from_secs(2)), None);
        assert_eq!(
            throttle.admit(start + PROBE_LOG_INTERVAL),
            Some(2),
            "next line reports what was suppressed"
        );
        assert_eq!(throttle.admit(start + PROBE_LOG_INTERVAL), None);
    }

    /// Resolve picks the greatest retained entry <= the observed token —
    /// a lagged reader proves from an older wall, never from thin air.
    #[test]
    fn resolve_picks_greatest_retained_token_at_or_below_observation() {
        let fence = ReplicaFence::new();
        let epoch = Uuid::new_v4();
        let base = Utc::now();
        for (token, secs) in [(10i64, 0i64), (20, 10), (30, 20)] {
            fence.record(
                token,
                epoch,
                Instant::now(),
                base + chrono::Duration::seconds(secs),
            );
        }

        // Exact hit.
        assert_eq!(fence.resolve(20, epoch).proved().expect("proof").token, 20);
        // Between entries: prove from the older one.
        assert_eq!(fence.resolve(25, epoch).proved().expect("proof").token, 20);
        // Ahead of everything retained: newest.
        assert_eq!(
            fence.resolve(1000, epoch).proved().expect("proof").token,
            30
        );
        // Behind everything retained: no proof.
        assert_eq!(
            fence.resolve(9, epoch),
            ResolveOutcome::TokenBehind,
            "token below ring fails closed"
        );
        // Wrong epoch: no proof, regardless of token.
        assert_eq!(
            fence.resolve(1000, Uuid::new_v4()),
            ResolveOutcome::EpochMismatch,
            "epoch mismatch fails closed"
        );
    }

    /// Channel-import pins scope writer routing to the importing channel (or
    /// community when channel is unknown), unpin once a post-completion writer
    /// heartbeat advances past `ended_at`, never penalize non-importing
    /// channels on lagging replicas, and fail closed past
    /// `MAX_IMPORT_RING_PROOF_AGE`.
    #[test]
    fn channel_import_pin_scopes_by_channel_and_unpins_after_writer_heartbeat() {
        let fence = ReplicaFence::new();
        let epoch = Uuid::new_v4();
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let other_community = CommunityId::from_uuid(Uuid::new_v4());
        let importing_ch = Uuid::new_v4();
        let quiet_ch = Uuid::new_v4();

        let now = Utc::now();
        let wall_before = fence_wall(now - chrono::Duration::seconds(30), None);
        let wall_after = fence_wall(now + chrono::Duration::seconds(10), None);

        let mut active_pins = HashMap::new();
        active_pins.insert((community, importing_ch), ChannelImportPinState::Active);
        fence.record_with_import_pins(
            10,
            epoch,
            Instant::now() - Duration::from_secs(90),
            wall_before,
            active_pins,
        );

        // Lagging >60s proof STILL resolves on non-importing channels (no global 60s eviction).
        let old_entry = fence
            .resolve(10, epoch)
            .proved()
            .expect("90s proof still resolves");
        assert!(fence.is_channel_import_pinned(community, Some(importing_ch), &old_entry));
        assert!(fence.is_channel_import_pinned(community, None, &old_entry));
        assert!(!fence.is_channel_import_pinned(community, Some(quiet_ch), &old_entry));
        assert!(!fence.is_channel_import_pinned(other_community, None, &old_entry));

        // Once the import ends at `now`, old_entry (sampled before `now`) stays pinned,
        // while a new entry sampled past `now + FENCE_CLOCK_MARGIN_SECS` unpins immediately.
        let mut ended_pins = HashMap::new();
        ended_pins.insert(
            (community, importing_ch),
            ChannelImportPinState::EndedAt(now),
        );
        fence.record_with_import_pins(20, epoch, Instant::now(), wall_after, ended_pins);
        let new_entry = fence.resolve(20, epoch).proved().expect("new entry");
        assert!(fence.is_channel_import_pinned(community, Some(importing_ch), &old_entry));
        assert!(!fence.is_channel_import_pinned(community, Some(importing_ch), &new_entry));

        // Proof older than MAX_IMPORT_RING_PROOF_AGE fails closed for import pinning.
        let ancient = TokenEntry {
            token: 1,
            committed_at: Instant::now() - (MAX_IMPORT_RING_PROOF_AGE + Duration::from_secs(1)),
            fence_wall: wall_before,
        };
        assert!(fence.is_channel_import_pinned(other_community, Some(quiet_ch), &ancient));
    }

    /// An epoch change clears the ring and starts a new one; a same-epoch
    /// token regression clears the ring and reports the fault.
    #[test]
    fn record_epoch_change_resets_and_same_epoch_regression_fails() {
        let fence = ReplicaFence::new();
        let epoch_a = Uuid::new_v4();
        let ts = Utc::now();
        fence.record(10, epoch_a, Instant::now(), ts);
        fence.record(11, epoch_a, Instant::now(), ts);

        // New epoch, lower token: fine — new timeline, old proofs dropped.
        let epoch_b = Uuid::new_v4();
        assert_eq!(
            fence.record(3, epoch_b, Instant::now(), ts),
            RecordOutcome::Recorded
        );
        assert_eq!(
            fence.resolve(11, epoch_a),
            ResolveOutcome::EpochMismatch,
            "entries from the old epoch must be gone"
        );
        assert_eq!(fence.resolve(3, epoch_b).proved().expect("proof").token, 3);

        // Same epoch, non-increasing token: regression → cleared + reported.
        assert_eq!(
            fence.record(3, epoch_b, Instant::now(), ts),
            RecordOutcome::TokenRegression
        );
        assert!(
            fence.verified_through().is_none(),
            "ring cleared on regression"
        );
        assert_eq!(
            fence.resolve(i64::MAX, epoch_b),
            ResolveOutcome::TokenBehind
        );
    }

    /// The ring is bounded: old entries fall off and stop proving coverage.
    #[test]
    fn ring_capacity_evicts_oldest_entries() {
        let fence = ReplicaFence::new();
        let epoch = Uuid::new_v4();
        let ts = Utc::now();
        for token in 0..(RING_CAPACITY as i64 + 10) {
            fence.record(token, epoch, Instant::now(), ts);
        }
        assert_eq!(
            fence.resolve(5, epoch),
            ResolveOutcome::TokenBehind,
            "evicted tokens must no longer prove coverage"
        );
        assert_eq!(
            fence
                .resolve(i64::MAX, epoch)
                .proved()
                .expect("proof")
                .token,
            RING_CAPACITY as i64 + 9
        );
    }

    /// The activity scan must (a) represent another session's open
    /// transaction in the oldest-xact term and (b) ignore plain-idle
    /// sessions, per the agreed classification.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn migration_schema_cluster_global_sample_writer_sees_open_transactions_and_ignores_idle()
    {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect");
        crate::migration::run_migrations(&pool)
            .await
            .expect("apply migration schema");

        // A plain idle session: pinned connection, no transaction.
        let idle_pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect idle");
        let _idle_conn = idle_pool.acquire().await.expect("idle conn");

        let before = sample_writer(&pool, &mut ProbeTimings::default())
            .await
            .expect("sample without tx");

        // Now hold a transaction open on a second connection.
        let tx_pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect tx");
        let mut tx = tx_pool.begin().await.expect("begin");
        sqlx::query("SELECT 1")
            .execute(&mut *tx)
            .await
            .expect("touch tx");

        let during = sample_writer(&pool, &mut ProbeTimings::default())
            .await
            .expect("sample with open tx");
        let oldest = during
            .oldest_xact_start
            .expect("open transaction must appear in the oldest-xact term");
        assert!(
            oldest <= during.sampled_at,
            "xact_start precedes the sample that observed it"
        );
        // S is captured before the activity scan, the token commit after:
        // the sample's ordering invariant.
        assert!(during.sampled_at >= before.sampled_at);
        assert!(
            during.token > before.token,
            "each sample must commit a strictly newer token"
        );
        assert_eq!(during.epoch, before.epoch, "epoch is stable across samples");

        tx.rollback().await.expect("rollback");
    }

    /// The probe pool installs its own lock budget: while a shared floor
    /// lock outlives it, the probe fails fast with `lock_timeout` rather
    /// than holding an exclusive request (which queues every new channel
    /// write behind it) for the serving writer's longer budget. Retained
    /// proofs are untouched and the next beat succeeds once the lock clears.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_probe_pool_bounds_the_floor_lock_wait() {
        let (pool, _scratch) = scratch_db().await;
        let probe_pool = connect_probe_pool(&pool);
        let fence = ReplicaFence::new();
        let first = probe_once(&probe_pool, &fence)
            .await
            .expect("probe through its own pool");
        let (statement, idle): (String, String) = sqlx::query_as(
            "SELECT current_setting('statement_timeout'), \
                    current_setting('idle_in_transaction_session_timeout')",
        )
        .fetch_one(&probe_pool)
        .await
        .expect("read probe session timeouts");
        // PROBE_STATEMENT_TIMEOUT, as Postgres renders it.
        assert_eq!(
            (statement.as_str(), idle.as_str()),
            ("2s", "2s"),
            "probe session must bound statements and idle transactions"
        );

        let mut blocker = pool.begin().await.expect("begin shared-lock blocker");
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(REPLICA_FLOOR_LOCK_KEY)
            .execute(&mut *blocker)
            .await
            .expect("hold shared floor lock");

        let started = Instant::now();
        let err = probe_once(&probe_pool, &fence)
            .await
            .expect_err("a held shared floor lock must time the probe out");
        let waited = started.elapsed();
        assert_eq!(err.kind(), "lock_timeout", "unexpected error: {err:?}");
        assert!(
            waited >= PROBE_LOCK_TIMEOUT && waited < PROBE_LOCK_TIMEOUT + Duration::from_secs(1),
            "probe waited {waited:?}, expected about {PROBE_LOCK_TIMEOUT:?}"
        );
        assert_eq!(
            fence.newest().map(|entry| entry.token),
            Some(first.token),
            "a timed-out beat keeps the retained proof"
        );

        blocker
            .rollback()
            .await
            .expect("release shared-lock blocker");
        let next = probe_once(&probe_pool, &fence)
            .await
            .expect("probe recovers once the lock clears");
        assert!(next.token > first.token);
    }

    /// The sample must not capture `S` while a compliant shared writer lock is
    /// still held. It must block until release, then sample.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_sample_writer_waits_for_shared_floor_lock_before_sampling_time() {
        let (pool, _scratch) = scratch_db().await;

        let mut blocker = pool.begin().await.expect("begin shared-lock blocker");
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(REPLICA_FLOOR_LOCK_KEY)
            .execute(&mut *blocker)
            .await
            .expect("hold shared floor lock");

        let sample_pool = pool.clone();
        let mut sampling =
            tokio::spawn(
                async move { sample_writer(&sample_pool, &mut ProbeTimings::default()).await },
            );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut sampling)
                .await
                .is_err(),
            "sample_writer should block while a shared floor lock is held"
        );

        let marker_before_release: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&pool)
            .await
            .expect("capture marker while lock held");

        blocker
            .rollback()
            .await
            .expect("release shared-lock blocker");

        let sample = tokio::time::timeout(Duration::from_secs(5), sampling)
            .await
            .expect("sample should complete after shared lock release")
            .expect("sampling task")
            .expect("sample writer");
        assert!(
            sample.sampled_at >= marker_before_release,
            "sample time {:?} must be at or after marker {:?}",
            sample.sampled_at,
            marker_before_release
        );
    }

    /// An unprivileged probe role sees NULL `state`/`xact_start` for other
    /// sessions' rows in `pg_stat_activity`. The oldest-xact term is then
    /// untrustworthy and the sample must fail closed (`MaskedActivity`) —
    /// never silently `MIN()` the hidden row away.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_sample_writer_fails_closed_when_activity_is_masked() {
        // Hold a transaction open as the privileged user: this is the row
        // the unprivileged probe must notice it cannot classify.
        let tx_pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect tx");
        let mut tx = tx_pool.begin().await.expect("begin");
        sqlx::query("SELECT 1")
            .execute(&mut *tx)
            .await
            .expect("touch tx");

        // An unprivileged login role (no pg_monitor): pg_stat_activity masks
        // other sessions' state columns for it.
        let role = ScratchRole::create(
            &crate::test_support::database_url(),
            "fence_probe",
            "LOGIN PASSWORD 'fence_probe_test'", // sadscan:disable np.postgres.1
        )
        .await;

        let base = crate::test_support::database_url();
        let unpriv_url = {
            let rest = base.strip_prefix("postgres://").expect("pg url");
            let at = rest.rfind('@').expect("credentials in url");
            format!(
                "postgres://{}:fence_probe_test@{}",
                role.name(),
                &rest[at + 1..]
            )
        };
        let unpriv = PgPool::connect(&unpriv_url).await.expect("connect unpriv");

        let err = sample_writer(&unpriv, &mut ProbeTimings::default())
            .await
            .expect_err("masked pg_stat_activity must fail closed");
        assert!(
            matches!(err, ProbeError::MaskedActivity { masked } if masked >= 1),
            "expected MaskedActivity, got {err:?}"
        );

        tx.rollback().await.expect("rollback");
        unpriv.close().await;
    }

    /// With the floor trigger retired, nothing bounds a prepared (2PC)
    /// transaction's rows by `pg_prepared_xacts.prepared`, so the sample must
    /// fail closed while one exists. On a server with the default
    /// `max_prepared_transactions = 0` (CI, compose, chart) the test instead
    /// pins that 2PC is unavailable, which is the supported-writer exclusion.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_sample_writer_fails_closed_on_prepared_transaction() {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect");
        let max_prepared: String = sqlx::query_scalar("SHOW max_prepared_transactions")
            .fetch_one(&pool)
            .await
            .expect("show max_prepared_transactions");

        let gid = format!("fence_probe_{}", uuid::Uuid::new_v4().simple());
        let mut conn = pool.acquire().await.expect("acquire");
        sqlx::query("BEGIN")
            .execute(&mut *conn)
            .await
            .expect("begin");
        sqlx::query("SELECT 1")
            .execute(&mut *conn)
            .await
            .expect("touch tx");
        let prepare = sqlx::query(sqlx::AssertSqlSafe(format!("PREPARE TRANSACTION '{gid}'")))
            .execute(&mut *conn)
            .await;

        if max_prepared == "0" {
            prepare.expect_err("PREPARE TRANSACTION must fail when 2PC is disabled");
            sqlx::query("ROLLBACK")
                .execute(&mut *conn)
                .await
                .expect("rollback");
            return;
        }

        prepare.expect("prepare transaction");
        drop(conn);
        let result = sample_writer(&pool, &mut ProbeTimings::default()).await;
        sqlx::query(sqlx::AssertSqlSafe(format!("ROLLBACK PREPARED '{gid}'")))
            .execute(&pool)
            .await
            .expect("rollback prepared");
        let err = result.expect_err("a prepared transaction must fail the sample closed");
        assert!(
            matches!(err, ProbeError::PreparedTransactions { prepared } if prepared >= 1),
            "expected PreparedTransactions, got {err:?}"
        );
        sample_writer(&pool, &mut ProbeTimings::default())
            .await
            .expect("sample succeeds once no transaction is prepared");
    }

    /// The Aurora PostgreSQL identity function name is exact — the
    /// MySQL-family near-miss (`aurora_server_id`) would make the
    /// capability probe cache a permanent false on real Aurora and
    /// silently strip the instance id from canary evidence (Wren, delta
    /// review of a472327). AWS reference: aurora_db_instance_identifier()
    /// (Aurora PostgreSQL user guide; also awslabs/pg-collector).
    #[test]
    fn aurora_identity_function_name_is_the_postgres_one() {
        assert_eq!(AURORA_IDENTITY_FN, "aurora_db_instance_identifier");
    }

    /// The Aurora identity capability probe must answer a definitive
    /// `false` on plain Postgres (undefined_function), not error — and the
    /// error path must not poison the connection for later statements.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn aurora_identity_probe_reports_false_on_plain_postgres() {
        let pool = PgPool::connect(&crate::test_support::database_url())
            .await
            .expect("connect");
        let mut conn = pool.acquire().await.expect("conn");
        assert!(
            !reader_supports_aurora_identity(&mut conn)
                .await
                .expect("probe must not error on plain postgres"),
            "plain postgres must report no aurora identity support"
        );
        // The failed function lookup must not have wedged the session.
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&mut *conn)
            .await
            .expect("connection usable after probe");
        assert_eq!(one, 1);
    }

    /// End-to-end probe against a real database: each probe commits a
    /// strictly newer token, records a retained entry, and a session on the
    /// same database observes a token/epoch that resolves that entry.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_probe_commits_tokens_and_sessions_prove_coverage() {
        let (pool, _scratch) = scratch_db().await;
        let fence = ReplicaFence::new();

        let first = probe_once(&pool, &fence).await.expect("first probe");
        let second = probe_once(&pool, &fence).await.expect("second probe");
        assert!(second.token > first.token, "tokens strictly increase");
        assert!(
            second.fence_wall >= first.fence_wall
                || second.fence_wall
                    > first.fence_wall - chrono::Duration::seconds(FENCE_CLOCK_MARGIN_SECS),
            "walls advance with the clock (modulo an open transaction)"
        );

        // A "reader" session on the same database observes at least the
        // second token and proves the newest retained entry.
        let mut conn = pool.acquire().await.expect("reader conn");
        let obs = observe_heartbeat(&mut conn, false)
            .await
            .expect("observe")
            .expect("heartbeat row present");
        assert!(obs.token >= second.token);
        assert!(
            obs.backend.contains(" pid="),
            "backend identity must carry the backend pid, got {:?}",
            obs.backend
        );
        // TCP fixtures also carry addr:port; unix-socket fixtures read 'local'.
        assert!(
            obs.backend.starts_with("local pid=") || obs.backend.contains(':'),
            "backend identity must carry addr:port or 'local', got {:?}",
            obs.backend
        );
        let proof = fence
            .resolve(obs.token, obs.epoch)
            .proved()
            .expect("proof resolves");
        assert_eq!(proof.token, second.token, "newest retained entry cited");

        // An epoch nobody committed proves nothing.
        assert_eq!(
            fence.resolve(obs.token, Uuid::new_v4()),
            ResolveOutcome::EpochMismatch
        );

        drop(conn);
    }

    /// A same-epoch token rewind on the writer (restore adversary) must not
    /// leave proofs standing: the probe rotates the epoch, so a reader still
    /// on the pre-rewind timeline — observing a *higher* token under the old
    /// epoch — fails the epoch check instead of proving stale coverage.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cluster_global_probe_rotates_epoch_on_same_epoch_token_regression() {
        let (pool, _scratch) = scratch_db().await;
        // Through the production one-connection pool: rotation re-acquires
        // after the sample has released its connection.
        let probe_pool = connect_probe_pool(&pool);
        let fence = ReplicaFence::new();

        let before = probe_once(&probe_pool, &fence).await.expect("probe");
        let mut conn = pool.acquire().await.expect("conn");
        let old_epoch = observe_heartbeat(&mut conn, false)
            .await
            .expect("observe")
            .expect("row")
            .epoch;

        // Rewind the token in place, keeping the epoch: the restore shape.
        sqlx::query("UPDATE replica_heartbeat SET token = 0 WHERE id = 1")
            .execute(&pool)
            .await
            .expect("rewind token");

        let after = probe_once(&probe_pool, &fence)
            .await
            .expect("recovery probe");
        // The pre-rewind observation must no longer prove anything.
        assert_eq!(
            fence.resolve(before.token, old_epoch),
            ResolveOutcome::EpochMismatch,
            "old-epoch observations must fail closed after rotation"
        );
        // A fresh observation on the new timeline proves the rotated entry.
        let obs = observe_heartbeat(&mut conn, false)
            .await
            .expect("observe")
            .expect("row");
        assert_ne!(obs.epoch, old_epoch, "epoch rotated");
        assert_eq!(
            fence
                .resolve(obs.token, obs.epoch)
                .proved()
                .expect("proof")
                .token,
            after.token
        );

        drop(conn);
    }
}
