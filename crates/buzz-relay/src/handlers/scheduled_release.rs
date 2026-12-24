//! NIP-SL release: sending the schedules whose time has come, and storing the
//! statuses of the schedules the relay cancelled.
//!
//! One relay process at a time holds the [`SCHEDULED_RELEASE_LOCK_KEY`] session
//! advisory lock via [`buzz_db::SessionLeader`], polling every
//! [`LEADER_POLL_EVERY`] (waking immediately on local `Notify` nudges). Standby
//! processes check the session lock every [`FOLLOWER_POLL_EVERY`] and execute
//! zero queries against `scheduled_sends`.
//!
//! Leadership only coordinates which process polls. Every schedule still ends
//! by one conditional update of its row inside the same transaction as the
//! message insert, so even during a brief leader handoff overlap no duplicate
//! message can be stored or fanned out.

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use buzz_auth::LimitType;
use buzz_core::{StoredEvent, TenantContext};
use buzz_db::scheduled_send::{
    CancelTarget, DueNipFi, DueSchedule, MarkSentOutcome, OwnerProvenance, PendingSchedule,
};
use buzz_db::{DbError, SessionLeader};
use futures_util::StreamExt;
use nostr::{Event, PublicKey};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::ingest::{BanRefusal, ChannelWrite, IngestError};
pub use super::scheduled_send::relay_can_run_send_later;
use super::scheduled_send::{
    deliver, is_enabled, open_and_verify_scheduled_message, parse_instruction, status_event, Form,
    Instruction, OpenScheduledMessageError, Outcome, MAX_CONTENT_LEN, MAX_PENDING, RELEASE_WINDOW,
    STATUS_RETENTION, TEXT_RETENTION,
};
use crate::api::media_access::MediaReadMode;
use crate::state::AppState;

/// Deployment-wide PostgreSQL session advisory lock electing the single
/// scheduled-send release leader (`"BUZZSCHD"` in ASCII hex).
pub(crate) const SCHEDULED_RELEASE_LOCK_KEY: i64 = 0x4255_5A5A_5343_4844;
/// Maximum startup jitter so pods booting together do not race the lock in step.
const STARTUP_JITTER_MAX: Duration = Duration::from_secs(1);
/// Poll interval for the single active leader (~0.6–0.8 QPS total across the
/// fleet when idle: `is_live`, status sweep, due sweep, and NIP-FI max probe).
const LEADER_POLL_EVERY: Duration = Duration::from_secs(5);
/// How often standby pods attempt to acquire [`SCHEDULED_RELEASE_LOCK_KEY`].
const FOLLOWER_POLL_EVERY: Duration = Duration::from_secs(15);
/// Initial pause after a failed pass or lock attempt; doubles on consecutive
/// failures up to [`FAILED_PASS_MAX_PAUSE`].
const FAILED_PASS_MIN_PAUSE: Duration = Duration::from_secs(2);
/// Maximum pause after consecutive failed passes.
const FAILED_PASS_MAX_PAUSE: Duration = Duration::from_secs(30);
/// Consecutive pass/dependency failures at which the leader steps down so a
/// healthy standby can take over instead of stalling releases fleet-wide.
const FAILED_PASS_STEP_DOWN_THRESHOLD: u32 = 5;
/// Schedules read at a time.
const PAGE: i64 = 100;
/// Maximum due-schedule pages drained per pass before yielding back to the
/// outer leader loop to re-check `is_live()` and cancellation.
const MAX_RELEASE_PAGES_PER_PASS: usize = 20;
/// Watchdog ceiling for one bounded pass (well above normal 20-page drain time
/// and well below `RELEASE_WINDOW = 900s`). If a pass ever hangs past this
/// bound, the leader drops its session lock so a standby can take over.
const PASS_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(300);
/// Bounded in-flight releases / status publications per pod so bursts (e.g. top
/// of the hour) drain within `RELEASE_WINDOW` without saturating the writer pool.
const RELEASE_CONCURRENCY: usize = 8;
/// Short lease held while signing and storing a `missed` or `cancelled` status
/// so multiple pods do not sign duplicate statuses for the same row.
const STATUS_CLAIM_SECS: i64 = 15;
/// Wall-clock interval between retention sweeps.
const RETENTION_EVERY: Duration = Duration::from_secs(600);
/// Retry delay for a failed retention sweep, isolated from release cadence.
const RETENTION_RETRY_EVERY: Duration = Duration::from_secs(60);
/// A release that has to wait is tried again after as long as it has already
/// waited since its time, within these bounds, in seconds.
const RETRY_SECS: RangeInclusive<i64> = 5..=120;

/// The schedule a release ends when it stores the message.
pub(crate) struct Release<'a> {
    /// The pending generation being released.
    pub schedule: PendingSchedule<'a>,
    /// Stored NIP-FI admission metadata for release-time disconnect re-checking
    /// (protects communities that aborted deletion back to `active`).
    pub due_nip_fi: Option<DueNipFi<'a>>,
    /// Fallback end time (seconds) when `clock` is `None`.
    pub now: i64,
    /// Optional clock sampled inside the commit transaction AFTER acquiring
    /// all blocking locks (message insert, channel TTL/row lock, NIP-FI shared
    /// locks, and schedule row lock) so lock waits cannot release past
    /// `not_before + RELEASE_WINDOW` and `status.created_at == ended_at`.
    pub clock: Option<&'a (dyn Fn() -> i64 + Sync)>,
    /// Set when the post-lock window check aborted the release so the caller
    /// ends the schedule as `missed`.
    pub window_expired: AtomicBool,
    /// The signed `sent` status event committed atomically by [`store`].
    pub committed_status: std::sync::Mutex<Option<Event>>,
}

/// Outcome of [`store`].
pub(crate) enum StoreOutcome {
    /// Message and `sent` status committed atomically.
    Stored(Box<StoredEvent>, bool, Vec<StoredEvent>),
    /// Schedule was no longer pending at the released generation.
    AlreadyEnded,
    /// Schedule's NIP-FI admission is fenced by a durable disconnect record.
    Disconnected,
}

fn db_err(error: DbError) -> String {
    format!("database error: {}", error.kind())
}

fn count(outcome: &'static str) {
    metrics::counter!("buzz_scheduled_sends_total", "outcome" => outcome).increment(1);
}

/// Store a released `message` and end its schedule as sent, in one
/// transaction. Returns [`StoreOutcome::AlreadyEnded`] or
/// [`StoreOutcome::Disconnected`] when the transaction rolls back and nothing
/// is stored.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn store(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    message: &Event,
    channel: Option<Uuid>,
    dm: Option<Uuid>,
    thread_meta: Option<buzz_db::event::ThreadMetadataParams<'_>>,
    release: &Release<'_>,
    group_refusal: Option<IngestError>,
) -> Result<StoreOutcome, IngestError> {
    let internal =
        |error: DbError| IngestError::Internal(format!("error: database error: {}", error.kind()));
    let mut tx = state
        .db
        .begin_event_write_transaction(buzz_db::WriteScope::channel_or_home(
            tenant.community(),
            channel,
        ))
        .await
        .map_err(internal)?;
    // The message goes first, followed immediately by any staged ephemeral
    // channel TTL refresh (which takes the shared TTL advisory lock and the
    // `channels` row lock) BEFORE locking `scheduled_sends`. That matches
    // `soft_delete_channel_capturing_members`'s lock order (`channels` row
    // before `scheduled_sends`) and prevents deadlocks on TTL channels.
    // A group the message mentions refused it at release. It is sent only
    // if it is already stored (its full key, a soft-deleted row included),
    // decided here, under this transaction: then nothing is inserted or
    // delivered, and the schedule ends as sent below. Otherwise the refusal
    // stands and the transaction rolls back.
    let refused = group_refusal.is_some();
    if let Some(refusal) = group_refusal {
        if !buzz_db::event::event_key_stored_in_transaction(&mut tx, message)
            .await
            .map_err(internal)?
        {
            return Err(refusal);
        }
    }
    let (stored, inserted, snapshots) = match dm {
        // Refused but already stored (checked above): nothing to write.
        _ if refused => (
            StoredEvent::new(message.clone(), channel.or(dm)),
            false,
            Vec::new(),
        ),
        Some(dm) => super::side_effects::persist_dm_message_in_transaction(
            &mut tx,
            state,
            message,
            dm,
            thread_meta,
        )
        .await
        .map_err(|e| IngestError::Internal(format!("error: DM message write failed: {e}")))?,
        None => {
            let (stored, inserted) =
                buzz_db::event::insert_event_with_thread_metadata_in_transaction(
                    &mut tx,
                    message,
                    channel,
                    thread_meta,
                )
                .await
                .map_err(internal)?;
            (stored, inserted, Vec::new())
        }
    };
    tx.flush_channel_ttl_refreshes().await.map_err(internal)?;

    // Record `media_publications` BEFORE `mark_schedule_sent_in_transaction`
    // samples `commit_now` and checks the window: `INSERT ... ON CONFLICT DO
    // NOTHING` can wait on a concurrent uncommitted insert of the same hash,
    // and moving it before the window decision prevents a lock wait from
    // committing `sent` after `not_before + RELEASE_WINDOW`. If mark-sent
    // returns `WindowExpired`, `AlreadyEnded`, or `Disconnected`, dropping `tx`
    // rolls this insert back along with the message.
    let media_mode = state.config.media_read_mode;
    let pub_hashes = super::media_access::publication_hashes_for_release(tenant, state, message);
    if media_mode == MediaReadMode::Enforce && !pub_hashes.is_empty() {
        if let Err(e) =
            buzz_db::media::record_media_publications_in_transaction(&mut tx, &pub_hashes).await
        {
            metrics::counter!(
                "buzz_media_publication_access_total",
                "mode" => media_mode.label(),
                "reason" => "record_error"
            )
            .increment(1);
            return Err(internal(e));
        }
    }

    // Sample `commit_now` and sign the `sent` status INSIDE
    // `mark_schedule_sent_in_transaction`, after every blocking write and lock
    // (message insert, channel TTL/row lock, media publications, NIP-FI shared
    // locks, and schedule row lock) has been acquired. That ensures lock waits
    // cannot commit past `not_before + RELEASE_WINDOW` and
    // `status.created_at == ended_at`.
    match buzz_db::scheduled_send::mark_schedule_sent_in_transaction(
        &mut tx,
        &release.schedule,
        release.due_nip_fi,
        RELEASE_WINDOW,
        || {
            let commit_now = release.clock.map_or(release.now, |c| c());
            let sent = status(
                state,
                &release.schedule,
                Outcome::Sent(&message.id),
                commit_now,
            )
            .map_err(DbError::InvalidData)?;
            Ok((commit_now, sent))
        },
    )
    .await
    .map_err(internal)?
    {
        MarkSentOutcome::Sent(sent) => {
            tx.commit().await.map_err(internal)?;
            *release
                .committed_status
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(*sent);
            if media_mode == MediaReadMode::Shadow
                && !pub_hashes.is_empty()
                && state
                    .db
                    .record_media_publications(buzz_db::Scope::Home(tenant.community()), pub_hashes)
                    .await
                    .is_err()
            {
                metrics::counter!(
                    "buzz_media_publication_access_total",
                    "mode" => media_mode.label(),
                    "reason" => "record_error"
                )
                .increment(1);
            }
            Ok(StoreOutcome::Stored(Box::new(stored), inserted, snapshots))
        }
        MarkSentOutcome::WindowExpired => {
            release.window_expired.store(true, Ordering::Relaxed);
            Ok(StoreOutcome::AlreadyEnded)
        }
        MarkSentOutcome::AlreadyEnded => Ok(StoreOutcome::AlreadyEnded),
        MarkSentOutcome::Disconnected => Ok(StoreOutcome::Disconnected),
    }
}

/// Scale `base` down by up to 20% using `jitter_unit` in `[0.0, 1.0]`.
fn jittered_duration(base: Duration, jitter_unit: f64) -> Duration {
    let jitter_scale = 1.0 - jitter_unit.clamp(0.0, 1.0) * 0.2;
    base.mul_f64(jitter_scale)
}

/// Capped exponential backoff after consecutive failed passes or lock attempts,
/// jittered down by up to 20% so pods recovering from a shared DB outage do not
/// retry in lockstep.
fn failed_pass_pause_with_base(
    min_pause: Duration,
    consecutive_failures: u32,
    jitter_unit: f64,
) -> Duration {
    let n = consecutive_failures.max(1);
    let base = min_pause
        .saturating_mul(1u32 << (n - 1).min(16))
        .min(FAILED_PASS_MAX_PAUSE);
    jittered_duration(base, jitter_unit)
}

#[cfg(test)]
fn failed_pass_pause(consecutive_failures: u32, jitter_unit: f64) -> Duration {
    failed_pass_pause_with_base(FAILED_PASS_MIN_PAUSE, consecutive_failures, jitter_unit)
}

/// Pause between leader election attempts on standby pods.
fn follower_pause(base: Duration, consecutive_failures: u32, jitter_unit: f64) -> Duration {
    match consecutive_failures {
        0 => jittered_duration(base, jitter_unit),
        n => failed_pass_pause_with_base(FAILED_PASS_MIN_PAUSE, n, jitter_unit),
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(duration) => false,
    }
}

async fn wait_or_wake(duration: Duration, wake: &Notify, cancel: &CancellationToken) {
    tokio::select! {
        () = cancel.cancelled() => {}
        () = wake.notified() => {}
        () = tokio::time::sleep(duration) => {}
    }
}

fn record_leader_gauge(is_leader: bool) {
    metrics::gauge!("buzz_scheduled_release_is_leader").set(if is_leader { 1.0 } else { 0.0 });
}

/// Release due schedules until graceful shutdown (`scheduled_release_cancel`).
/// Intended for `tokio::spawn`.
///
/// Operational note: [`SessionLeader`] relies on Postgres session-scoped
/// advisory locks on a detached connection. [`buzz_db::Db::try_lock_session_leader`]
/// configures per-session TCP keepalives (`idle = 15s`, `interval = 5s`,
/// `count = 3`, ~30s dead-peer detection) automatically; server-side
/// `tcp_keepalives_idle` is only needed as a fallback if the database role
/// disallows per-session `SET tcp_keepalives_*`.
pub async fn run(state: Arc<AppState>) {
    if !relay_can_run_send_later(&state) {
        return;
    }
    // Spread pods across the startup window on boot / rolling restart.
    let jitter = STARTUP_JITTER_MAX.mul_f64(rand::random::<f64>());
    if sleep_or_cancel(jitter, &state.scheduled_release_cancel).await {
        return;
    }
    run_leader_loop(
        state,
        SCHEDULED_RELEASE_LOCK_KEY,
        LEADER_POLL_EVERY,
        FOLLOWER_POLL_EVERY,
    )
    .await;
}

/// Leader-elected release loop with injectable lock key and poll intervals for
/// Postgres integration tests. Exits cleanly on `state.scheduled_release_cancel`,
/// finishing any in-flight pass before dropping its [`SessionLeader`] guard.
pub(crate) async fn run_leader_loop(
    state: Arc<AppState>,
    lock_key: i64,
    leader_poll: Duration,
    follower_poll: Duration,
) {
    run_leader_loop_with_clock_and_backoff(
        state,
        lock_key,
        leader_poll,
        follower_poll,
        FAILED_PASS_MIN_PAUSE,
        Arc::new(|| chrono::Utc::now().timestamp()),
    )
    .await;
}

#[derive(Clone, Copy)]
pub(crate) struct ReleasePagination {
    pub(crate) page_size: i64,
    pub(crate) max_pages: usize,
}

impl Default for ReleasePagination {
    fn default() -> Self {
        Self {
            page_size: PAGE,
            max_pages: MAX_RELEASE_PAGES_PER_PASS,
        }
    }
}

pub(crate) async fn run_leader_loop_with_clock_and_backoff(
    state: Arc<AppState>,
    lock_key: i64,
    leader_poll: Duration,
    follower_poll: Duration,
    failed_min_pause: Duration,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
) {
    run_leader_loop_with_params(
        state,
        lock_key,
        leader_poll,
        follower_poll,
        failed_min_pause,
        ReleasePagination::default(),
        clock,
    )
    .await;
}

type PassTaskResult = (Result<PassOutcome, DbError>, DisconnectSweepWatermark);

pub(crate) async fn run_leader_loop_with_params(
    state: Arc<AppState>,
    lock_key: i64,
    leader_poll: Duration,
    follower_poll: Duration,
    failed_min_pause: Duration,
    pagination: ReleasePagination,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
) {
    let cancel = state.scheduled_release_cancel.clone();
    let wake = Arc::clone(&state.scheduled_release_wake);
    let mut leader: Option<SessionLeader> = None;
    let mut next_retention: Option<Instant> = None;
    let mut disconnect_watermark = DisconnectSweepWatermark::default();
    let mut release_cursor: Option<DueSchedule> = None;
    let mut continuation_attempted_release = false;
    let mut rescan_used = false;
    let mut draining_pass: Option<(tokio::task::JoinHandle<PassTaskResult>, Instant)> = None;
    let mut consecutive_failures: u32 = 0;
    record_leader_gauge(false);

    while !cancel.is_cancelled() {
        // Bound timed-out passes to at most one draining task per pod and a
        // finite drain deadline so a wedged pass cannot strand a single-replica
        // relay forever while still giving committed dispatches time to finish.
        if let Some((handle, deadline)) = draining_pass.as_mut() {
            if handle.is_finished() {
                let _ = handle.await;
                draining_pass = None;
            } else if Instant::now() >= *deadline {
                handle.abort();
                let _ = handle.await;
                draining_pass = None;
                error!(
                    timeout_secs = PASS_WATCHDOG_TIMEOUT.as_secs(),
                    "detached scheduled send pass exceeded drain deadline; aborting so pod can resume"
                );
            } else {
                let remaining = deadline.saturating_duration_since(Instant::now());
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = handle => {
                        draining_pass = None;
                    }
                    () = tokio::time::sleep(follower_poll.min(remaining)) => {}
                }
                continue;
            }
        }
        if let Some(guard) = leader.as_mut() {
            if !guard.is_live().await {
                warn!("scheduled send leader lock session lost; re-electing");
                leader = None;
                release_cursor = None;
                continuation_attempted_release = false;
                rescan_used = false;
                record_leader_gauge(false);
            }
        }
        if leader.is_none() {
            match state.db.try_lock_session_leader(lock_key).await {
                Ok(Some(acquired)) => {
                    info!("acquired scheduled send release leader lock");
                    leader = Some(acquired);
                    disconnect_watermark.reset();
                    release_cursor = None;
                    continuation_attempted_release = false;
                    rescan_used = false;
                    consecutive_failures = 0;
                    record_leader_gauge(true);
                }
                Ok(None) => {
                    consecutive_failures = 0;
                    let pause = follower_pause(follower_poll, 0, rand::random::<f64>());
                    if sleep_or_cancel(pause, &cancel).await {
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    error!(
                        consecutive_failures,
                        "scheduled send leader lock attempt failed: {e}"
                    );
                    let pause =
                        follower_pause(follower_poll, consecutive_failures, rand::random::<f64>());
                    if sleep_or_cancel(pause, &cancel).await {
                        break;
                    }
                    continue;
                }
            }
        }
        if cancel.is_cancelled() {
            break;
        }

        // Register notification before reading DB so any same-pod write that
        // commits during `run_pass` wakes the next sleep immediately.
        let notified = wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let retention = next_retention.is_none_or(|at| Instant::now() >= at);
        if retention {
            disconnect_watermark.reset();
        }
        // Spawn the pass on its own task with a child cancellation token so
        // `PASS_WATCHDOG_TIMEOUT` can stop new pages/releases and drop the
        // leader lock without aborting an already-committed release mid-audit
        // or mid-fan-out dispatch.
        let pass_cancel = cancel.child_token();
        let pass_state = Arc::clone(&state);
        let pass_clock = Arc::clone(&clock);
        let pass_cancel_task = pass_cancel.clone();
        let was_continuation = release_cursor.is_some();
        let pass_cursor = release_cursor.take();
        let mut pass_watermark = disconnect_watermark;
        let mut pass_handle = tokio::spawn(async move {
            let outcome = run_pass_with_watermark(
                &pass_state,
                pass_clock.as_ref(),
                retention,
                &mut pass_watermark,
                pass_cursor,
                pagination,
                &pass_cancel_task,
            )
            .await;
            (outcome, pass_watermark)
        });
        match tokio::time::timeout(PASS_WATCHDOG_TIMEOUT, &mut pass_handle).await {
            Ok(Ok((Ok(outcome), wm))) => {
                disconnect_watermark = wm;
                if let Some(succeeded) = outcome.retention_succeeded {
                    let delay = if succeeded {
                        RETENTION_EVERY
                    } else {
                        RETENTION_RETRY_EVERY
                    };
                    next_retention = Some(Instant::now() + delay);
                }
                if cancel.is_cancelled() {
                    break;
                }
                let mut stepped_down = false;
                let wait = if outcome.had_unclaimed_error {
                    continuation_attempted_release = false;
                    consecutive_failures = consecutive_failures.saturating_add(1);
                    if consecutive_failures >= FAILED_PASS_STEP_DOWN_THRESHOLD {
                        if leader.take().is_some() {
                            record_leader_gauge(false);
                            warn!(
                                consecutive_failures,
                                "scheduled send leader stepping down after consecutive dependency failures"
                            );
                        }
                        consecutive_failures = 0;
                        stepped_down = true;
                        follower_poll
                    } else {
                        failed_pass_pause_with_base(
                            failed_min_pause,
                            consecutive_failures,
                            rand::random::<f64>(),
                        )
                    }
                } else {
                    // Only clear a dependency-failure streak after a pass that
                    // actually succeeded on a release or checked dependencies
                    // cleanly; empty passes while a deferred row is still
                    // claimed must not reset the streak to 0.
                    if outcome.had_healthy_release {
                        consecutive_failures = 0;
                    }
                    if let Some(next_cursor) = outcome.next_release_cursor {
                        continuation_attempted_release |= outcome.had_attempted_release;
                        release_cursor = Some(next_cursor);
                        continue;
                    }
                    // After a continuation drains, allow at most one immediate
                    // head rescan per poll/wake cycle, and only when this
                    // continuation cycle actually attempted a release
                    // (disabled-community skips do not count). That picks up
                    // rows sorting before the cursor promptly while making
                    // cross-cycle hot loops impossible even under continuous
                    // trickles behind disabled communities.
                    let cycle_attempted_release =
                        continuation_attempted_release || outcome.had_attempted_release;
                    continuation_attempted_release = false;
                    if was_continuation && cycle_attempted_release && !rescan_used {
                        rescan_used = true;
                        continue;
                    }
                    leader_poll
                };
                rescan_used = false;
                if stepped_down {
                    if sleep_or_cancel(wait, &cancel).await {
                        break;
                    }
                } else {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        () = notified.as_mut() => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
            Ok(Ok((Err(e), wm))) => {
                disconnect_watermark = wm;
                continuation_attempted_release = false;
                rescan_used = false;
                consecutive_failures = consecutive_failures.saturating_add(1);
                error!(consecutive_failures, "scheduled send pass failed: {e}");
                if consecutive_failures >= FAILED_PASS_STEP_DOWN_THRESHOLD {
                    if leader.take().is_some() {
                        record_leader_gauge(false);
                        warn!(
                            consecutive_failures,
                            "scheduled send leader stepping down after consecutive pass failures"
                        );
                    }
                    consecutive_failures = 0;
                    if sleep_or_cancel(follower_poll, &cancel).await {
                        break;
                    }
                } else {
                    let pause = failed_pass_pause_with_base(
                        failed_min_pause,
                        consecutive_failures,
                        rand::random::<f64>(),
                    );
                    wait_or_wake(pause, &wake, &cancel).await;
                }
            }
            Ok(Err(join_err)) => {
                disconnect_watermark = DisconnectSweepWatermark::default();
                continuation_attempted_release = false;
                rescan_used = false;
                if leader.take().is_some() {
                    record_leader_gauge(false);
                    error!("scheduled send pass task terminated abnormally: {join_err}");
                }
                consecutive_failures = 0;
                if sleep_or_cancel(follower_poll, &cancel).await {
                    break;
                }
            }
            Err(_elapsed) => {
                // Cancel the pass token so no new pages or releases begin,
                // resign leadership immediately, and retain `pass_handle` with
                // a bounded drain deadline so any already-committed release
                // finishes post-commit dispatch before this pod attempts to
                // reacquire leadership.
                pass_cancel.cancel();
                draining_pass = Some((pass_handle, Instant::now() + PASS_WATCHDOG_TIMEOUT));
                disconnect_watermark = DisconnectSweepWatermark::default();
                continuation_attempted_release = false;
                rescan_used = false;
                if leader.take().is_some() {
                    record_leader_gauge(false);
                    error!(
                        timeout_secs = PASS_WATCHDOG_TIMEOUT.as_secs(),
                        "scheduled send pass exceeded watchdog timeout; resigning leadership"
                    );
                }
                consecutive_failures = 0;
                if sleep_or_cancel(follower_poll, &cancel).await {
                    break;
                }
            }
        }
    }

    if leader.take().is_some() {
        record_leader_gauge(false);
        info!("resigned scheduled send release leader lock for shutdown");
    }
}

pub(crate) struct PassOutcome {
    /// Whether at least one due schedule actually entered `release_one` during
    /// this pass (rows skipped because their community has Send Later disabled
    /// do not count).
    pub(crate) had_attempted_release: bool,
    /// Whether a pod/dependency failure occurred on this pass (counts toward
    /// leader step-down).
    pub(crate) had_unclaimed_error: bool,
    /// Whether at least one release in this pass passed dependency checks
    /// (completed or returned a non-dependency rate-limit decision from Redis),
    /// justifying resetting a prior dependency-failure streak.
    pub(crate) had_healthy_release: bool,
    /// When the bounded due-schedule pass hit `MAX_RELEASE_PAGES_PER_PASS`,
    /// carries the last seen row so the next loop iteration checks `is_live()`
    /// and resumes strictly after it (preventing disabled-community rows from
    /// spinning a hot loop or starving later enabled communities).
    pub(crate) next_release_cursor: Option<DueSchedule>,
    /// `Some(true)` if retention ran and succeeded, `Some(false)` if it failed
    /// (isolated from release backoff), or `None` if retention did not run.
    retention_succeeded: Option<bool>,
}

/// Watermark tracking the highest `nip_fi_disconnects.(recorded_at_secs, recorded_at_nanos)`
/// the leader has already swept. Resets to `None` on leadership acquisition and
/// on periodic retention passes so any community that recovered from
/// write-fencing or any concurrent accept-vs-disconnect race is also reconciled.
///
/// Using `(recorded_at_secs, recorded_at_nanos)` instead of `id` guarantees
/// in-place active-row merges (which widen scope without changing `id`) are
/// swept promptly. To guard against out-of-order commits across concurrent
/// issuers, `swept_through` only advances to a `max_recorded` after one full
/// subsequent pass completes.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisconnectSweepWatermark {
    swept_through: Option<(i64, i32)>,
    pending_max: Option<(i64, i32)>,
}

impl DisconnectSweepWatermark {
    pub(crate) fn after_recorded(&self) -> Option<(i64, i32)> {
        self.swept_through
    }

    pub(crate) fn reset(&mut self) {
        self.swept_through = None;
        self.pending_max = None;
    }

    pub(crate) fn record_drained(&mut self, max_recorded: Option<(i64, i32)>) {
        let Some(max_rec) = max_recorded else {
            self.pending_max = None;
            return;
        };
        if self.swept_through.is_some_and(|s| max_rec <= s) {
            self.pending_max = None;
            return;
        }
        match self.pending_max {
            Some(prev) if max_rec == prev => {
                self.swept_through = Some(max_rec);
                self.pending_max = None;
            }
            Some(prev) if max_rec > prev => {
                self.swept_through = Some(prev);
                self.pending_max = Some(max_rec);
            }
            _ => {
                self.pending_max = Some(max_rec);
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn run_pass(
    state: &Arc<AppState>,
    clock: &(dyn Fn() -> i64 + Sync),
    retention: bool,
) -> Result<PassOutcome, DbError> {
    let mut watermark = DisconnectSweepWatermark::default();
    run_pass_with_watermark(
        state,
        clock,
        retention,
        &mut watermark,
        None,
        ReleasePagination::default(),
        &state.scheduled_release_cancel,
    )
    .await
}

pub(crate) async fn run_pass_with_watermark(
    state: &Arc<AppState>,
    clock: &(dyn Fn() -> i64 + Sync),
    retention: bool,
    disconnect_watermark: &mut DisconnectSweepWatermark,
    release_after: Option<DueSchedule>,
    pagination: ReleasePagination,
    cancel: &CancellationToken,
) -> Result<PassOutcome, DbError> {
    // Cancel pending sends fenced by durable NIP-FI disconnect records first
    // (one community per admitted transaction) so their cancellation statuses
    // publish in the same tick ahead of due releases. Isolated from release
    // cadence: the sweep is an accelerator, and release-time checks still
    // enforce the durable disconnect fence even if a sweep query fails.
    if state.config.nip_fi.mode.evaluates() && !cancel.is_cancelled() {
        if let Err(e) = cancel_disconnected_pass(state, clock(), disconnect_watermark, cancel).await
        {
            warn!("scheduled send disconnect sweep failed (isolated from release cadence): {e}");
        }
    }
    if !cancel.is_cancelled() {
        // Virtual allowlists can be active even when JWT mode is Off; keep the
        // grant sweep running in every mode (indexed by the partial virtual
        // grant index) while release still rechecks the grant row itself.
        if let Err(e) = cancel_ungranted_pass(state, clock(), cancel).await {
            warn!("scheduled send grant sweep failed (isolated from release cadence): {e}");
        }
    }
    // Publish pre-existing cancellation statuses ahead of due releases so
    // cancellations do not wait behind a large burst of releases. If any
    // releases ran, sweep once more so newly discovered cancellations (e.g.
    // ban or channel deletion found at release) publish on the same tick.
    let cancel_before_err = publish_cancellations_pass(state, clock(), cancel).await?;
    let release_pass = if cancel.is_cancelled() {
        ReleasePassResult {
            had_attempted_release: false,
            had_unclaimed_error: false,
            had_healthy_release: false,
            next_release_cursor: None,
        }
    } else {
        release_due_pass_bounded(
            state,
            clock,
            release_after,
            pagination.page_size,
            pagination.max_pages,
            cancel,
        )
        .await?
    };
    let mut had_unclaimed_error = cancel_before_err || release_pass.had_unclaimed_error;
    if release_pass.had_attempted_release && !cancel.is_cancelled() {
        match publish_cancellations_pass(state, clock(), cancel).await {
            Ok(cancel_after_err) => had_unclaimed_error |= cancel_after_err,
            Err(_) => had_unclaimed_error = true,
        }
    }
    let retention_succeeded = if retention && !cancel.is_cancelled() {
        let now = clock();
        if state.config.nip_fi.mode.evaluates() {
            if let Err(e) = state.db.prune_expired_nip_fi_disconnects(1_000).await {
                warn!(
                    "nip-fi expired disconnect prune failed (isolated from release cadence): {e}"
                );
            }
        }
        match state
            .db
            .expire_schedules(now - TEXT_RETENTION, now - STATUS_RETENTION)
            .await
        {
            Ok(_) => Some(true),
            Err(e) => {
                warn!("scheduled send retention sweep failed (isolated from release cadence): {e}");
                Some(false)
            }
        }
    } else {
        None
    };
    Ok(PassOutcome {
        had_attempted_release: release_pass.had_attempted_release,
        had_unclaimed_error,
        had_healthy_release: release_pass.had_healthy_release,
        next_release_cursor: release_pass.next_release_cursor,
        retention_succeeded,
    })
}

pub(crate) struct ReleasePassResult {
    pub(crate) had_attempted_release: bool,
    pub(crate) had_unclaimed_error: bool,
    pub(crate) had_healthy_release: bool,
    pub(crate) next_release_cursor: Option<DueSchedule>,
}

/// Outcome of attempting one due schedule release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseOutcome {
    /// Completed (sent, failed, missed, cancelled, or skipped as already ended).
    /// `dependency_checked` is `true` only when `check_principal` (Redis rate
    /// limiter) answered cleanly during this attempt, so early exits (`missed`,
    /// banned, refused, disabled) cannot mask a broken local dependency.
    Done { dependency_checked: bool },
    /// Deferred for a non-dependency reason (author rate limit, fleet policy
    /// such as `deny_protected`, or per-schedule instruction state) and
    /// `claimed_until` was written; never triggers leader step-down.
    /// `dependency_checked` is `true` only when the pod's external dependency
    /// (e.g. Redis rate limiter) answered cleanly on this attempt.
    DeferredNonDependency { dependency_checked: bool },
    /// Deferred due to a pod/dependency error (e.g., broken Redis limiter or
    /// transient DB/storage failure) even though `claimed_until` was written.
    /// Counts toward `FAILED_PASS_STEP_DOWN_THRESHOLD` so a pod with a broken
    /// local dependency yields leadership to a healthy standby.
    DeferredDependencyError,
    /// Hit a transient error without setting `claimed_until`; leader backs off
    /// and counts toward step-down.
    UnclaimedError,
}

fn classify_claimed_deferral(deferral: &ReleaseDeferral) -> ReleaseOutcome {
    match deferral {
        ReleaseDeferral::RateLimited(_) => ReleaseOutcome::DeferredNonDependency {
            dependency_checked: true,
        },
        ReleaseDeferral::PolicyOrData(_) => ReleaseOutcome::DeferredNonDependency {
            dependency_checked: false,
        },
        ReleaseDeferral::Other(_) => ReleaseOutcome::DeferredDependencyError,
    }
}

fn counts_toward_step_down(outcome: ReleaseOutcome) -> bool {
    matches!(
        outcome,
        ReleaseOutcome::DeferredDependencyError | ReleaseOutcome::UnclaimedError
    )
}

fn proves_dependencies_healthy(outcome: ReleaseOutcome) -> bool {
    matches!(
        outcome,
        ReleaseOutcome::Done {
            dependency_checked: true
        } | ReleaseOutcome::DeferredNonDependency {
            dependency_checked: true
        }
    )
}

/// Bounded sweep cancelling pending schedules fenced by durable NIP-FI
/// disconnect records newer than `watermark.after_recorded()`, one active
/// community per admitted transaction.
async fn cancel_disconnected_pass(
    state: &Arc<AppState>,
    now: i64,
    watermark: &mut DisconnectSweepWatermark,
    cancel: &CancellationToken,
) -> Result<(), DbError> {
    const MAX_DISCONNECT_SWEEP_BATCHES: usize = 20;
    let modes = super::scheduled_send::deferred_disconnect_modes(state);
    let after_recorded = watermark.after_recorded();
    let mut observed_max: Option<(i64, i32)> = None;
    let mut drained = false;
    for _ in 0..MAX_DISCONNECT_SWEEP_BATCHES {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let outcome = state
            .db
            .cancel_disconnected_schedules(modes, now, after_recorded, PAGE)
            .await?;
        observed_max = match (observed_max, outcome.max_recorded) {
            (Some(prev), Some(curr)) => Some(prev.min(curr)),
            (None, curr) => curr,
            (prev, None) => prev,
        };
        if outcome.drained {
            drained = true;
            break;
        }
    }
    if drained {
        watermark.record_drained(observed_max);
    }
    Ok(())
}

/// Bounded sweep cancelling pending sends whose captured virtual grant
/// generation is no longer current.
pub(super) async fn cancel_ungranted_pass(
    state: &Arc<AppState>,
    now: i64,
    cancel: &CancellationToken,
) -> Result<(), DbError> {
    const MAX_GRANT_SWEEP_BATCHES: usize = 20;
    cancel_ungranted_pass_bounded(state, now, PAGE, MAX_GRANT_SWEEP_BATCHES, cancel).await
}

/// Parameterized helper for [`cancel_ungranted_pass`] so tests can exercise
/// multi-page draining, batch-cap stopping, and cancellation with small sets.
pub(super) async fn cancel_ungranted_pass_bounded(
    state: &Arc<AppState>,
    now: i64,
    page_size: i64,
    max_batches: usize,
    cancel: &CancellationToken,
) -> Result<(), DbError> {
    for _ in 0..max_batches {
        if cancel.is_cancelled() {
            break;
        }
        let (_, drained) = state.db.cancel_ungranted_schedules(now, page_size).await?;
        if drained {
            break;
        }
    }
    Ok(())
}

pub(crate) async fn release_due_pass_bounded(
    state: &Arc<AppState>,
    clock: &(dyn Fn() -> i64 + Sync),
    mut after: Option<DueSchedule>,
    page_size: i64,
    max_pages: usize,
    cancel: &CancellationToken,
) -> Result<ReleasePassResult, DbError> {
    if state.config.relay_private_key.is_none() {
        return Ok(ReleasePassResult {
            had_attempted_release: false,
            had_unclaimed_error: false,
            had_healthy_release: false,
            next_release_cursor: None,
        });
    }
    let had_attempted_release = AtomicBool::new(false);
    let had_unclaimed_error = AtomicBool::new(false);
    let had_healthy_release = AtomicBool::new(false);
    for _ in 0..max_pages {
        if cancel.is_cancelled() {
            return Ok(ReleasePassResult {
                had_attempted_release: had_attempted_release.load(Ordering::Relaxed),
                had_unclaimed_error: had_unclaimed_error.load(Ordering::Relaxed),
                had_healthy_release: had_healthy_release.load(Ordering::Relaxed),
                next_release_cursor: None,
            });
        }
        let page = state
            .db
            .due_schedules(clock(), after.as_ref(), page_size)
            .await?;
        let attempted_ref = &had_attempted_release;
        let unclaimed_err_ref = &had_unclaimed_error;
        let healthy_ref = &had_healthy_release;
        futures_util::stream::iter(&page)
            .for_each_concurrent(RELEASE_CONCURRENCY, |due| async move {
                if cancel.is_cancelled() {
                    return;
                }
                let now = clock();
                if now <= due.not_before.saturating_add(RELEASE_WINDOW)
                    && !is_enabled(state, due.community_id)
                {
                    return;
                }
                attempted_ref.store(true, Ordering::Relaxed);
                let outcome = release_one(state, due, clock, cancel).await;
                if counts_toward_step_down(outcome) {
                    unclaimed_err_ref.store(true, Ordering::Relaxed);
                } else if proves_dependencies_healthy(outcome) {
                    healthy_ref.store(true, Ordering::Relaxed);
                }
            })
            .await;
        if (page.len() as i64) < page_size {
            return Ok(ReleasePassResult {
                had_attempted_release: had_attempted_release.load(Ordering::Relaxed),
                had_unclaimed_error: had_unclaimed_error.load(Ordering::Relaxed),
                had_healthy_release: had_healthy_release.load(Ordering::Relaxed),
                next_release_cursor: None,
            });
        }
        after = page.into_iter().last();
    }
    Ok(ReleasePassResult {
        had_attempted_release: had_attempted_release.load(Ordering::Relaxed),
        had_unclaimed_error: had_unclaimed_error.load(Ordering::Relaxed),
        had_healthy_release: had_healthy_release.load(Ordering::Relaxed),
        next_release_cursor: after,
    })
}

/// Store the status of each schedule the relay cancelled, up to one page.
/// Uses direct single-tx CAS under the single leader and writes `claimed_until`
/// only on failure/deferral. Returns whether any backoff claim failed.
async fn publish_cancellations_pass(
    state: &Arc<AppState>,
    now: i64,
    cancel: &CancellationToken,
) -> Result<bool, DbError> {
    if state.config.relay_private_key.is_none() || cancel.is_cancelled() {
        return Ok(false);
    }
    let rows = state.db.schedules_awaiting_status(now, PAGE).await?;
    let had_claim_error = AtomicBool::new(false);
    let claim_err_ref = &had_claim_error;
    futures_util::stream::iter(rows)
        .for_each_concurrent(RELEASE_CONCURRENCY, |cancelled| async move {
            if cancel.is_cancelled() {
                return;
            }
            let schedule = PendingSchedule {
                author: &cancelled.author,
                schedule_id: &cancelled.schedule_id,
                generation: cancelled.generation,
            };
            // NIP-SL §Status: status `created_at` must never be earlier than
            // the end of the send (`ended_at`), even under cross-pod / DB skew.
            let signed_at = now.max(cancelled.ended_at);
            let defer_err = match status(
                state,
                &schedule,
                Outcome::Cancelled(&cancelled.reason),
                signed_at,
            ) {
                Ok(status) => match state
                    .db
                    .store_cancellation_status(
                        cancelled.community_id,
                        schedule.author,
                        schedule.schedule_id,
                        &status,
                    )
                    .await
                {
                    Ok(true) => {
                        let tenant =
                            TenantContext::resolved(cancelled.community_id, cancelled.host.clone());
                        deliver(&tenant, state, &status).await;
                        count("cancelled");
                        return;
                    }
                    Ok(false) => return,
                    Err(error) => db_err(error),
                },
                Err(reason) => reason,
            };
            if let Err(claim_err) = state
                .db
                .claim_cancellation_status(
                    cancelled.community_id,
                    &cancelled.author,
                    &cancelled.schedule_id,
                    now,
                    now + STATUS_CLAIM_SECS,
                )
                .await
            {
                claim_err_ref.store(true, Ordering::Relaxed);
                warn!(
                    community = %cancelled.community_id,
                    "schedule status deferred ({defer_err}); backoff claim failed: {}",
                    db_err(claim_err)
                );
            } else {
                warn!(
                    community = %cancelled.community_id,
                    "schedule status deferred: {defer_err}"
                );
            }
        })
        .await;
    Ok(had_claim_error.load(Ordering::Relaxed))
}

/// Sign the status of `schedule`.
fn status(
    state: &AppState,
    schedule: &PendingSchedule<'_>,
    outcome: Outcome<'_>,
    now: i64,
) -> Result<Event, String> {
    let author = PublicKey::from_slice(schedule.author).map_err(|e| e.to_string())?;
    status_event(
        &state.relay_keypair,
        &author,
        schedule.schedule_id,
        schedule.generation,
        outcome,
        now.max(0) as u64,
        STATUS_RETENTION,
    )
    .map_err(|e| format!("status signing failed: {e}"))
}

/// End `schedule` without sending its message: as `failed` for `reason`, or
/// as `missed` when there is none.
async fn end_unsent(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    schedule: &PendingSchedule<'_>,
    reason: Option<&str>,
    now: i64,
) -> Result<(), String> {
    let (label, outcome) = match reason {
        Some(reason) => ("failed", Outcome::Failed(reason)),
        None => ("missed", Outcome::Missed),
    };
    let status = status(state, schedule, outcome, now)?;
    let applied = state
        .db
        .end_schedule(
            tenant.community(),
            schedule,
            reason,
            &status,
            MAX_PENDING,
            now,
        )
        .await
        .map_err(db_err)?;
    if applied {
        deliver(tenant, state, &status).await;
        count(label);
    }
    Ok(())
}

/// Return the transient error reason if `error` represents a retryable runtime
/// or storage failure rather than a permanent policy/validity refusal.
fn transient_ingest_error(error: &IngestError) -> Option<&str> {
    match error {
        IngestError::Internal(reason) => Some(reason.as_str()),
        IngestError::Ban {
            refusal: BanRefusal::Unavailable,
            ..
        } => Some("restriction state unavailable"),
        _ => None,
    }
}

/// Why one release attempt was deferred for a later pass (typed so expected
/// rate-limit backpressure is separated from outages without string matching).
#[derive(Debug)]
pub(super) enum ReleaseDeferral {
    /// Author hit their per-minute message rate limit (`reset_in_secs`).
    RateLimited(u64),
    /// Fleet-wide policy or per-schedule data deferral (e.g., `deny_protected`
    /// repair mode or unreadable instruction). Not a pod-local dependency
    /// fault, so it does not trigger leader step-down.
    PolicyOrData(String),
    /// Transient pod/dependency error (storage, Redis limiter, runtime).
    /// Counts toward `FAILED_PASS_STEP_DOWN_THRESHOLD`.
    Other(String),
}

impl From<String> for ReleaseDeferral {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

/// Compute the `claimed_until` backoff deadline for a deferred release.
///
/// For `RateLimited(reset_in_secs)`, holds until `now + max(reset_in_secs, 1)`
/// (capped at the end of the release window) so a rate limit resetting within
/// seconds near the end of the window is not skipped by the 120s backoff floor.
fn deferral_held_until(not_before: i64, now: i64, deferral: &ReleaseDeferral) -> i64 {
    let retry_in = match deferral {
        ReleaseDeferral::RateLimited(reset_in_secs) => i64::try_from(*reset_in_secs)
            .unwrap_or(*RETRY_SECS.end())
            .max(1),
        ReleaseDeferral::PolicyOrData(_) | ReleaseDeferral::Other(_) => {
            (now - not_before).clamp(*RETRY_SECS.start(), *RETRY_SECS.end())
        }
    };
    // Always strictly greater than `now`, even when `now` is already past
    // `not_before + RELEASE_WINDOW` (for example, if `end_unsent` failed
    // transiently after expiry), so `claimed_until` is never written in the past.
    let cap = not_before
        .saturating_add(RELEASE_WINDOW + 1)
        .max(now.saturating_add(1));
    now.saturating_add(retry_in).min(cap)
}

/// Attempt to release `due` and classify the outcome so user rate-limit
/// deferrals do not trigger leader step-down while dependency errors
/// (`ReleaseDeferral::Other` or failed backoff claims) count toward step-down.
async fn release_one(
    state: &Arc<AppState>,
    due: &DueSchedule,
    clock: &(dyn Fn() -> i64 + Sync),
    cancel: &CancellationToken,
) -> ReleaseOutcome {
    match release_with_clock(state, due, clock, cancel).await {
        Ok(dependency_checked) => ReleaseOutcome::Done { dependency_checked },
        Err(deferral) => {
            if cancel.is_cancelled() {
                return ReleaseOutcome::Done {
                    dependency_checked: false,
                };
            }
            count("deferred");
            let now = clock();
            // Only write `claimed_until` on actual deferral (rate limit or
            // transient failure) rather than adding an extra write tx to every
            // happy-path release under the single leader.
            let schedule = PendingSchedule {
                author: &due.author,
                schedule_id: &due.schedule_id,
                generation: due.generation,
            };
            let held_until = deferral_held_until(due.not_before, now, &deferral);
            match state
                .db
                .claim_schedule(due.community_id, &schedule, now, held_until)
                .await
            {
                Ok(_) => {
                    match &deferral {
                        ReleaseDeferral::RateLimited(reset_in_secs) => {
                            debug!(
                                community = %due.community_id,
                                reset_in_secs,
                                "scheduled send rate-limited; deferred until {held_until}"
                            );
                        }
                        ReleaseDeferral::PolicyOrData(reason) => {
                            warn!(
                                community = %due.community_id,
                                "scheduled send deferred (policy/data) until {held_until}: {reason}"
                            );
                        }
                        ReleaseDeferral::Other(reason) => {
                            warn!(
                                community = %due.community_id,
                                "scheduled send deferred until {held_until}: {reason}"
                            );
                        }
                    }
                    classify_claimed_deferral(&deferral)
                }
                Err(claim_err) => {
                    warn!(
                        community = %due.community_id,
                        "scheduled send deferred ({deferral:?}); backoff claim failed: {}",
                        db_err(claim_err)
                    );
                    ReleaseOutcome::UnclaimedError
                }
            }
        }
    }
}

/// Take up one due schedule at a fixed timestamp (for deterministic tests).
#[cfg(test)]
pub(super) async fn release(
    state: &Arc<AppState>,
    due: &DueSchedule,
    now: i64,
) -> Result<(), ReleaseDeferral> {
    release_with_clock(state, due, &move || now, &state.scheduled_release_cancel)
        .await
        .map(|_| ())
}

/// Take up one due schedule: send its message, end it unsent, or return `Err`
/// to defer for a later pass. Returns `Ok(true)` only when the attempt passed
/// the external rate-limiter check (proving pod dependencies are healthy), and
/// `Ok(false)` for early exits before that check (`missed`, disabled, banned,
/// refused).
async fn release_with_clock(
    state: &Arc<AppState>,
    due: &DueSchedule,
    clock: &(dyn Fn() -> i64 + Sync),
    pass_cancel: &CancellationToken,
) -> Result<bool, ReleaseDeferral> {
    if state.config.relay_private_key.is_none() {
        return Ok(false);
    }
    let now = clock();
    let community = due.community_id;
    let tenant = TenantContext::resolved(community, due.host.clone());
    let schedule = PendingSchedule {
        author: &due.author,
        schedule_id: &due.schedule_id,
        generation: due.generation,
    };
    // The window closes whether or not the community is enabled; `end_unsent`
    // is a conditional CAS (`state = 'pending' AND generation = $4`), so no
    // pre-claim write is needed on the happy path (`release_one` claims on error).
    if now > due.not_before + RELEASE_WINDOW {
        end_unsent(state, &tenant, &schedule, None, now).await?;
        return Ok(false);
    }
    if due.virtual_grant_generation.is_some() && !state.config.nip_fi_virtual_issuer {
        return Ok(false);
    }
    if !is_enabled(state, community) {
        return Ok(false);
    }

    // Partition-pruned lookup on `(community_id, created_at, id)` avoids
    // probing every historical monthly `events` partition.
    let instruction = state
        .db
        .get_event_by_id_and_created_at_for_event_write(
            community,
            &due.instruction_id,
            due.instruction_created_at,
        )
        .await
        .map_err(db_err)?
        .ok_or_else(|| ReleaseDeferral::PolicyOrData("the instruction is not stored".into()))?;
    let Ok(Instruction {
        form: Form::Active { not_before },
        ..
    }) = parse_instruction(&instruction.event, MAX_CONTENT_LEN)
    else {
        return Err(ReleaseDeferral::PolicyOrData(
            "the stored instruction is not an active one".into(),
        ));
    };

    // NIP-SL §Acceptance checks: use the owner stored with the send for
    // release-time ban/timeout checks and inner message `auth` tag checks.
    let due_owner: Option<[u8; 32]> = due
        .owner
        .as_deref()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    let due_owner_pk = due_owner
        .as_ref()
        .and_then(|bytes| PublicKey::from_slice(bytes).ok());
    let (message, channel) =
        match open_and_verify_scheduled_message(instruction.event, not_before, due_owner_pk, None)
            .await
        {
            Ok(opened) => opened,
            Err(OpenScheduledMessageError::OwnerAuth(_)) => {
                end_unsent(state, &tenant, &schedule, Some("rejected"), now).await?;
                return Ok(false);
            }
            Err(OpenScheduledMessageError::Invalid(reason)) => {
                return Err(ReleaseDeferral::PolicyOrData(format!(
                    "the instruction does not open: {reason}"
                )));
            }
            Err(OpenScheduledMessageError::Internal(internal_err)) => {
                return Err(ReleaseDeferral::Other(internal_err));
            }
        };
    let now_dt = chrono::Utc::now();
    for key in [
        Some(due.author.as_slice()),
        due_owner.as_ref().map(<[u8; 32]>::as_slice),
    ]
    .into_iter()
    .flatten()
    {
        let restriction = state
            .restriction_state_cached(community, key)
            .await
            .map_err(db_err)?;
        if restriction.banned {
            cancel(state, community, CancelTarget::Pubkey(key), "banned", now).await?;
            return Ok(false);
        }
        if restriction.muted_until.is_some_and(|until| until > now_dt) {
            end_unsent(state, &tenant, &schedule, Some("restricted"), now).await?;
            return Ok(false);
        }
    }

    // NIP-SL §Release: recheck community-level membership (`relay_members`) and
    // `pubkey_allowlist` at release time so a removed/departed member or agent
    // whose owner lost community membership cannot post to a private community.
    if state.config.pubkey_allowlist_enabled {
        let allowed = state
            .db
            .is_pubkey_allowed(buzz_db::Scope::Home(community), &due.author)
            .await
            .map_err(db_err)?;
        if !allowed {
            end_unsent(state, &tenant, &schedule, Some("not_permitted"), now).await?;
            return Ok(false);
        }
    }
    // Always run the authoritative relay-membership check so both the
    // deployment-wide `require_relay_membership` floor and per-community
    // `communities.require_relay_membership` (#10170) are enforced at release.
    // Honor owner membership fallback only when `owner` was cryptographically
    // proven at acceptance — always for NIP-FI tokens, and for NIP-OA `auth`
    // tags only while `allow_nip_oa_auth` is enabled — matching live posts
    // exactly (never for unverified `users.agent_owner_pubkey` fallbacks).
    let membership_owner = match due.owner_provenance {
        OwnerProvenance::NipFi => due_owner_pk,
        OwnerProvenance::NipOa if state.config.allow_nip_oa_auth => due_owner_pk,
        OwnerProvenance::NipOa | OwnerProvenance::None => None,
    };
    let decision = crate::api::relay_members::check_relay_membership_authoritative(
        state,
        community,
        &due.author,
        None,
        None,
        membership_owner,
    )
    .await?;
    if decision == crate::api::relay_members::MembershipDecision::Denied {
        end_unsent(state, &tenant, &schedule, Some("not_permitted"), now).await?;
        return Ok(false);
    }

    // Re-check the community's current NIP-FI policy at release time so a send
    // scheduled without a NIP-FI assertion before an optional -> required
    // upgrade cannot release once the community requires NIP-FI.
    let effective_nip_fi_mode = state
        .config
        .nip_fi
        .effective_mode(*community.as_uuid(), due.community_requires_nip_fi);
    if effective_nip_fi_mode.denies_unconditionally() {
        return Err(ReleaseDeferral::PolicyOrData(
            "nip-fi deny_protected mode active".to_string(),
        ));
    }
    if effective_nip_fi_mode.enforces() && due.issuer.is_none() {
        end_unsent(state, &tenant, &schedule, Some("rejected"), now).await?;
        return Ok(false);
    }

    // The author's message rate limit, as a live session meets it.
    // `scheduled_send::accept` persists any agent owner in `scheduled_sends.owner`,
    // so `due_owner.is_some()` avoids querying `users` on every human release.
    let per_minute = if due_owner.is_some() {
        crate::admission::agent_tier::agent_messages_per_min(
            state,
            tenant.community(),
            &message.pubkey,
        )
        .await
    } else {
        Ok(state
            .feature_flags
            .for_community(&crate::settings::HUMAN_MESSAGES_PER_MIN, tenant.community()))
    };
    let admitted = match per_minute {
        Ok(limit) => {
            crate::admission::check_principal(
                state.admission_rate_limiter.as_ref(),
                &tenant,
                &message.pubkey,
                LimitType::Messages,
                60,
                limit,
            )
            .await
        }
        Err(error) => Err(error),
    };
    admitted.map_err(|e| match e {
        crate::admission::AdmissionError::Exceeded { reset_in_secs } => {
            ReleaseDeferral::RateLimited(reset_in_secs)
        }
        crate::admission::AdmissionError::Unavailable => {
            ReleaseDeferral::Other("rate limiter unavailable".to_string())
        }
    })?;

    let due_nip_fi = match (
        due.issuer.as_deref(),
        due.iat_secs,
        due.iat_nanos,
        due.admitted_at_secs,
        due.admitted_at_nanos,
    ) {
        (
            Some(issuer),
            Some(iat_secs),
            Some(iat_nanos),
            Some(admitted_at_secs),
            Some(admitted_at_nanos),
        ) => Some(DueNipFi {
            modes: super::scheduled_send::deferred_disconnect_modes(state),
            issuer,
            iat_secs,
            iat_nanos,
            admitted_at_secs,
            admitted_at_nanos,
            owner: due_owner,
            grant_generation: due.virtual_grant_generation,
        }),
        _ => None,
    };

    let max_release_at = due.not_before.saturating_add(RELEASE_WINDOW);
    let release_now = clock();
    if release_now > max_release_at {
        end_unsent(state, &tenant, &schedule, None, release_now).await?;
        return Ok(true);
    }
    if pass_cancel.is_cancelled() {
        return Ok(false);
    }

    let release = Release {
        schedule,
        due_nip_fi,
        now: release_now,
        clock: Some(clock),
        window_expired: AtomicBool::new(false),
        committed_status: std::sync::Mutex::new(None),
    };
    match super::ingest::release_scheduled_message(state, &tenant, message.clone(), &release).await
    {
        Ok(result) if result.accepted => {
            let sent = release
                .committed_status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(sent) = sent {
                deliver(&tenant, state, &sent).await;
            }
            count("sent");
            Ok(true)
        }
        Ok(_) if release.window_expired.load(Ordering::Relaxed) => {
            end_unsent(state, &tenant, &schedule, None, clock()).await?;
            Ok(true)
        }
        // A cancel or a replacement landed first.
        Ok(_) => Ok(true),
        Err(IngestError::NipFiDenied(_)) => {
            cancel(
                state,
                community,
                CancelTarget::Schedule {
                    author: &due.author,
                    schedule_id: &due.schedule_id,
                    generation: due.generation,
                },
                "disconnected",
                now,
            )
            .await?;
            Ok(true)
        }
        Err(ref err) if transient_ingest_error(err).is_some() => Err(ReleaseDeferral::Other(
            transient_ingest_error(err)
                .unwrap_or("transient error")
                .to_string(),
        )),
        Err(IngestError::Ban {
            refusal: BanRefusal::Banned(_),
            ..
        }) => {
            cancel(
                state,
                community,
                CancelTarget::Pubkey(&due.author),
                "banned",
                now,
            )
            .await?;
            Ok(true)
        }
        Err(_) => match refusal(state, &tenant, &message, channel, due_owner).await? {
            Refusal::ChannelDeleted => {
                cancel(
                    state,
                    community,
                    CancelTarget::Channel(channel),
                    "channel_deleted",
                    now,
                )
                .await?;
                Ok(true)
            }
            Refusal::Failed(reason) => {
                end_unsent(state, &tenant, &schedule, Some(reason), now).await?;
                Ok(true)
            }
        },
    }
}

/// Cancel the schedules a cause that is already in force covers. Their
/// statuses follow from [`publish_cancellations_pass`].
async fn cancel(
    state: &AppState,
    community: buzz_core::CommunityId,
    target: CancelTarget<'_>,
    reason: &str,
    now: i64,
) -> Result<(), String> {
    state
        .db
        .cancel_schedules(community, target, reason, now)
        .await
        .map(drop)
        .map_err(db_err)
}

/// Why the checks of a live send refuse a scheduled message for good.
enum Refusal {
    /// Its channel is gone, which cancels every schedule for the channel.
    ChannelDeleted,
    /// The schedule fails with this reason code.
    Failed(&'static str),
}

/// Find why ingest refused `message`, by asking its checks in the order
/// NIP-SL lists their outcomes. A check that no longer refuses leaves the
/// general reason.
async fn refusal(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    message: &Event,
    channel: Uuid,
    due_owner: Option<[u8; 32]>,
) -> Result<Refusal, String> {
    let community = tenant.community();
    let author = message.pubkey.to_bytes();
    let now_dt = chrono::Utc::now();
    for key in [
        Some(author.as_slice()),
        due_owner.as_ref().map(<[u8; 32]>::as_slice),
    ]
    .into_iter()
    .flatten()
    {
        let restriction = state
            .restriction_state_cached(community, key)
            .await
            .map_err(db_err)?;
        if restriction.muted_until.is_some_and(|until| until > now_dt) {
            return Ok(Refusal::Failed("restricted"));
        }
    }
    let row = match state
        .db
        .get_channel_for_event_write(buzz_db::Scope::Channel(community, channel))
        .await
    {
        Ok(row) => row,
        Err(DbError::ChannelNotFound(_)) => return Ok(Refusal::ChannelDeleted),
        Err(e) => return Err(db_err(e)),
    };
    if row.archived_at.is_some() {
        return Ok(Refusal::Failed("archived"));
    }
    let write = ChannelWrite::for_kind(u32::from(message.kind.as_u16()));
    match super::ingest::check_channel_membership(
        community,
        state,
        channel,
        &author,
        Some(&row),
        write,
    )
    .await
    {
        Ok(()) => {}
        Err(IngestError::Internal(reason)) => return Err(reason),
        Err(_) => return Ok(Refusal::Failed("not_permitted")),
    }
    let media_base =
        crate::api::media::media_base_url_for_tenant(&state.config.relay_url, tenant.host());
    let references =
        super::media_access::check_media_references_readonly(tenant, state, message).await;
    let imeta = super::ingest::validate_event_imeta(tenant, state, message, &media_base).await;
    match (references, imeta) {
        (Ok(()), Ok(())) => Ok(Refusal::Failed("rejected")),
        (Err(ref err), _) | (_, Err(ref err)) if transient_ingest_error(err).is_some() => {
            Err(transient_ingest_error(err)
                .unwrap_or("transient error")
                .to_string())
        }
        _ => Ok(Refusal::Failed("attachment")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_and_follower_pause_scale_with_cap_and_jitter() {
        assert_eq!(
            follower_pause(FOLLOWER_POLL_EVERY, 0, 0.0),
            FOLLOWER_POLL_EVERY
        );
        assert_eq!(
            follower_pause(FOLLOWER_POLL_EVERY, 0, 1.0),
            Duration::from_secs(12)
        );
        assert_eq!(failed_pass_pause(1, 0.0), Duration::from_secs(2));
        assert_eq!(failed_pass_pause(1, 1.0), Duration::from_millis(1_600));
        assert_eq!(failed_pass_pause(2, 0.0), Duration::from_secs(4));
        assert_eq!(failed_pass_pause(3, 0.0), Duration::from_secs(8));
        assert_eq!(failed_pass_pause(4, 0.0), Duration::from_secs(16));
        assert_eq!(failed_pass_pause(5, 0.0), FAILED_PASS_MAX_PAUSE);
        assert_eq!(failed_pass_pause(u32::MAX, 0.0), FAILED_PASS_MAX_PAUSE);
        assert_eq!(failed_pass_pause(u32::MAX, 1.0), Duration::from_secs(24));
    }

    #[test]
    fn transient_ingest_error_matches_typed_retryable_variants_only() {
        assert_eq!(
            transient_ingest_error(&IngestError::Internal("error: storage busy".into())),
            Some("error: storage busy")
        );
        assert_eq!(
            transient_ingest_error(&IngestError::ban(
                BanRefusal::Unavailable,
                IngestError::Internal("unavailable".into()),
            )),
            Some("restriction state unavailable")
        );
        assert_eq!(
            transient_ingest_error(&IngestError::Rejected(
                "restricted: not a channel member".into()
            )),
            None
        );
        assert_eq!(
            transient_ingest_error(&IngestError::Rejected("invalid: bad imeta".into())),
            None
        );
        assert_eq!(
            transient_ingest_error(&IngestError::AuthFailed("blocked: banned".into())),
            None
        );
    }

    #[test]
    fn disconnect_sweep_watermark_settles_before_advancing() {
        let mut wm = DisconnectSweepWatermark::default();
        assert_eq!(wm.after_recorded(), None);

        // Empty table stays at None.
        wm.record_drained(None);
        assert_eq!(wm.after_recorded(), None);

        // First observation holds watermark for one settling pass.
        wm.record_drained(Some((5, 0)));
        assert_eq!(wm.after_recorded(), None);

        // Unchanged max on the next pass advances swept_through.
        wm.record_drained(Some((5, 0)));
        assert_eq!(wm.after_recorded(), Some((5, 0)));

        // Steady stream of new timestamps advances past the previously settled one.
        wm.record_drained(Some((8, 100)));
        assert_eq!(wm.after_recorded(), Some((5, 0)));
        wm.record_drained(Some((10, 0)));
        assert_eq!(wm.after_recorded(), Some((8, 100)));
        wm.record_drained(Some((10, 0)));
        assert_eq!(wm.after_recorded(), Some((10, 0)));

        // Pruning shrinking max_recorded never regresses swept_through.
        wm.record_drained(None);
        assert_eq!(wm.after_recorded(), Some((10, 0)));

        // Reset returns to full sweep (leadership re-election / retention pass).
        wm.reset();
        assert_eq!(wm.after_recorded(), None);
    }

    #[test]
    fn rate_limit_deferral_uses_reset_in_secs_within_window() {
        let t = 1_900_000_000i64;
        // At T+810 with reset in 10s, must retry at T+820 instead of skipping
        // past T+900 via the 120s generic backoff.
        assert_eq!(
            deferral_held_until(t, t + 810, &ReleaseDeferral::RateLimited(10)),
            t + 820
        );
        // Zero reset clamps to +1s to avoid hot spinning.
        assert_eq!(
            deferral_held_until(t, t + 810, &ReleaseDeferral::RateLimited(0)),
            t + 811
        );
        // Reset beyond the window caps at T + RELEASE_WINDOW + 1.
        assert_eq!(
            deferral_held_until(t, t + 810, &ReleaseDeferral::RateLimited(600)),
            t + RELEASE_WINDOW + 1
        );
        // Non-rate-limit deferrals keep elapsed-time backoff within RETRY_SECS.
        assert_eq!(
            deferral_held_until(t, t + 30, &ReleaseDeferral::Other("blip".into())),
            t + 60
        );
        // Past-window deferrals still claim strictly in the future (`> now`).
        let past = t + RELEASE_WINDOW + 10;
        assert!(deferral_held_until(t, past, &ReleaseDeferral::Other("db".into())) > past);
    }

    #[test]
    fn deferral_classification_and_step_down_policy() {
        let rate = classify_claimed_deferral(&ReleaseDeferral::RateLimited(15));
        assert_eq!(
            rate,
            ReleaseOutcome::DeferredNonDependency {
                dependency_checked: true
            }
        );
        assert!(!counts_toward_step_down(rate));
        assert!(proves_dependencies_healthy(rate));

        let policy = classify_claimed_deferral(&ReleaseDeferral::PolicyOrData(
            "nip-fi deny_protected mode active".into(),
        ));
        assert_eq!(
            policy,
            ReleaseOutcome::DeferredNonDependency {
                dependency_checked: false
            }
        );
        assert!(!counts_toward_step_down(policy));
        assert!(!proves_dependencies_healthy(policy));

        let dep = classify_claimed_deferral(&ReleaseDeferral::Other("redis down".into()));
        assert_eq!(dep, ReleaseOutcome::DeferredDependencyError);
        assert!(counts_toward_step_down(dep));
        assert!(!proves_dependencies_healthy(dep));

        assert!(!counts_toward_step_down(ReleaseOutcome::Done {
            dependency_checked: false
        }));
        assert!(!proves_dependencies_healthy(ReleaseOutcome::Done {
            dependency_checked: false
        }));
        assert!(!counts_toward_step_down(ReleaseOutcome::Done {
            dependency_checked: true
        }));
        assert!(proves_dependencies_healthy(ReleaseOutcome::Done {
            dependency_checked: true
        }));
        assert!(counts_toward_step_down(ReleaseOutcome::UnclaimedError));
        assert!(!proves_dependencies_healthy(ReleaseOutcome::UnclaimedError));
    }
}
