//! Republishing relay-signed channel discovery events (kinds 39000–39002)
//! that a failed post-commit emission left missing.
//!
//! The relay publishes a channel's discovery events after its write commits,
//! best-effort. If that fails, the channel and its members are saved but
//! clients cannot read its metadata, admins or roster, and a 1.x client
//! refuses to confirm a DM it cannot see the roster of. Two paths repair
//! that: reopening a DM checks the one DM it returns, and a startup sweep
//! checks recently created channels.

use buzz_db::Scope;
use std::sync::Arc;
use std::time::Duration;

use buzz_core::tenant::TenantContext;
use chrono::{DateTime, Utc};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::side_effects::{
    emit_group_discovery_events, emit_group_metadata_event, ReconcileSummary,
};
use crate::state::AppState;

/// Channels the startup sweep reads per statement.
const SWEEP_PAGE: i64 = 200;

/// Channels created this recently are skipped: their creation may still be
/// publishing.
const IN_FLIGHT_GRACE: chrono::Duration = chrono::Duration::minutes(1);

/// The default startup sweep window, in hours.
const DEFAULT_LOOKBACK_HOURS: i64 = 72;

/// The startup sweep window, in hours, from
/// `BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS`. Unset means the default; an
/// invalid value logs a warning and uses the default. Zero or less disables
/// the sweep.
pub fn lookback_hours_from_env(value: Result<String, std::env::VarError>) -> i64 {
    let parsed = match value {
        Ok(value) => value.parse::<i64>().ok(),
        Err(std::env::VarError::NotPresent) => return DEFAULT_LOOKBACK_HOURS,
        Err(std::env::VarError::NotUnicode(_)) => None,
    };
    if parsed.is_none() {
        warn!(
            setting = "BUZZ_DISCOVERY_REPAIR_LOOKBACK_HOURS",
            fallback_hours = DEFAULT_LOOKBACK_HOURS,
            "invalid discovery repair lookback; using default"
        );
    }
    parsed.unwrap_or(DEFAULT_LOOKBACK_HOURS)
}

/// The sweep window for `hours`. There is no upper bound: an operator who
/// changed the relay key sets a window that covers the oldest channel. A
/// value too large for a duration means every channel.
pub fn lookback(hours: i64) -> chrono::Duration {
    chrono::Duration::try_hours(hours).unwrap_or(chrono::Duration::MAX)
}

/// Publish `channel_id`'s discovery events again if any of them is missing.
/// Returns whether it published. Healthy channels cost one indexed read and
/// no writes. `path` names the caller in the republish metric.
pub async fn republish_missing_discovery(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    channel_id: Uuid,
    path: &'static str,
) -> anyhow::Result<bool> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    if !state
        .db
        .channel_missing_discovery(
            Scope::Channel(tenant.community(), channel_id),
            &relay_pubkey,
        )
        .await?
    {
        return Ok(false);
    }
    emit_group_discovery_events(tenant, state, channel_id).await?;
    metrics::counter!("buzz_channel_discovery_republished_total", "path" => path).increment(1);
    info!(channel = %channel_id, path, "republished missing channel discovery events");
    Ok(true)
}

/// Republish discovery events for live channels in active communities that
/// were created in the `lookback` before now and lack any of them.
///
/// The scan reads [`SWEEP_PAGE`] channels per statement and moves past a
/// channel whose repair fails, so it ends after one pass over the window.
pub async fn reconcile_missing_channel_discovery(
    state: &Arc<AppState>,
    lookback: chrono::Duration,
) -> anyhow::Result<ReconcileSummary> {
    reconcile_missing_channel_discovery_paged(state, lookback, SWEEP_PAGE).await
}

/// [`reconcile_missing_channel_discovery`], reading `page_size` channels per
/// statement.
pub(crate) async fn reconcile_missing_channel_discovery_paged(
    state: &Arc<AppState>,
    lookback: chrono::Duration,
    page_size: i64,
) -> anyhow::Result<ReconcileSummary> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let now = Utc::now();
    // A window wider than the epoch covers every channel. Clamping keeps a
    // huge lookback from overflowing and gives Postgres a valid timestamp.
    let created_since = now
        .checked_sub_signed(lookback)
        .map_or(DateTime::UNIX_EPOCH, |since| {
            since.max(DateTime::UNIX_EPOCH)
        });
    let created_before = now - IN_FLIGHT_GRACE;
    let mut cursor: Option<(DateTime<Utc>, Uuid)> = None;
    let mut summary = ReconcileSummary::default();

    loop {
        let page = state
            .db
            .list_channels_missing_discovery(
                Scope::Fleet,
                &relay_pubkey,
                created_since,
                created_before,
                cursor,
                page_size,
            )
            .await?;
        for channel in &page {
            let tenant = TenantContext::resolved(channel.community_id, channel.host.clone());
            match emit_group_discovery_events(&tenant, state, channel.channel_id).await {
                Ok(()) => summary.repaired += 1,
                Err(error) => {
                    summary.failed += 1;
                    warn!(
                        community_id = %channel.community_id,
                        channel_id = %channel.channel_id,
                        %error,
                        "missing channel discovery repair failed"
                    );
                }
            }
        }
        match page.last() {
            Some(last) if page.len() as i64 == page_size => {
                cursor = Some((last.created_at, last.channel_id));
            }
            _ => break,
        }
    }

    metrics::counter!("buzz_channel_discovery_republished_total", "path" => "sweep")
        .increment(summary.repaired as u64);
    if summary.failed > 0 {
        metrics::counter!("buzz_channel_discovery_repair_failures_total")
            .increment(summary.failed as u64);
    }
    Ok(summary)
}

/// Runs [`reconcile_mentionable_group_flags`] until a pass repairs every
/// group it finds out of line, backing off with jitter between passes, for at
/// most [`RECONCILE_MAX_PASSES`] passes. Each pass re-reads which groups are
/// still out of line from the database, so a group whose refresh failed is
/// retried by the next pass and one fixed meanwhile by an edit is skipped.
/// A group that keeps failing is left to the next operator run or edit,
/// which read the same database record, rather than swept for as long as the
/// relay runs.
///
/// An operator runs it on purpose (`BUZZ_RECONCILE_MENTIONABLE_GROUPS`, see
/// `docs/relay-settings.md`), once, after the old pods of a rollout have
/// drained, when `BUZZ_MENTIONABLE_GROUPS` is turned on or back off. It is
/// not part of ordinary startup: a pod still running the old setting would
/// publish the old flag again after a sweep.
pub async fn reconcile_mentionable_group_flags_until_clean(state: &Arc<AppState>) {
    let clean = retry_until_clean(RECONCILE_MAX_PASSES, || async {
        reconcile_mentionable_group_flags(state)
            .await
            .map(|summary| summary.failed)
    })
    .await;
    if !clean {
        error!(
            passes = RECONCILE_MAX_PASSES,
            "mentionable group discovery refresh gave up; a later operator run or an edit retries"
        );
    }
}

/// Runs `pass` until it reports no failures, at most `max_passes` times,
/// sleeping with jittered backoff between passes. Returns whether a pass was
/// clean.
async fn retry_until_clean<F, Fut>(max_passes: usize, mut pass: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<usize>>,
{
    let mut delay = RECONCILE_RETRY_START;
    for attempt in 1..=max_passes {
        match pass().await {
            Ok(0) => return true,
            Ok(failed) => warn!(
                attempt,
                failed, "mentionable group discovery refresh incomplete"
            ),
            Err(error) => warn!(attempt, %error, "mentionable group discovery refresh failed"),
        }
        if attempt == max_passes {
            break;
        }
        let jitter =
            Duration::from_millis(rand::random::<u64>() % (delay.as_millis() as u64 / 2 + 1));
        tokio::time::sleep(delay + jitter).await;
        delay = next_reconcile_delay(delay);
    }
    false
}

/// The first wait before a retry of the mentionable-groups refresh.
const RECONCILE_RETRY_START: Duration = Duration::from_secs(5);
/// The longest wait between its retries.
const RECONCILE_RETRY_MAX: Duration = Duration::from_secs(300);
/// How many passes it makes before leaving the rest to the next run:
/// six backoff steps to the cap, then three passes at the cap (about 25
/// minutes in all).
const RECONCILE_MAX_PASSES: usize = 10;

fn next_reconcile_delay(delay: Duration) -> Duration {
    (delay * 2).min(RECONCILE_RETRY_MAX)
}

/// Republish kind:39000 (and only kind:39000) for every group that is stored
/// as mentionable or published as mentionable and whose live snapshot
/// disagrees with what the relay publishes now: the `mentionable` flag while
/// the group is stored as mentionable, is not archived and the relay has group
/// mentions on, none otherwise. The flag is set when kind:39000 is written, so
/// turning the switch on or off, an emitter that does not read it (account
/// deletion, `buzz-admin`), and a failed emission after an opt-out leave stale
/// snapshots until this runs. Groups that are neither stored nor published
/// as mentionable are not read into the page; only disagreeing ones are
/// written.
pub async fn reconcile_mentionable_group_flags(
    state: &Arc<AppState>,
) -> anyhow::Result<ReconcileSummary> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let mut after = None;
    let mut summary = ReconcileSummary::default();
    loop {
        let page = state
            .db
            .list_mentionable_group_publication(Scope::Fleet, &relay_pubkey, after, SWEEP_PAGE)
            .await?;
        for group in &page {
            let expected = group.mentionable && state.config.mentionable_groups && !group.archived;
            if group.published == expected {
                continue;
            }
            let tenant = TenantContext::resolved(group.community_id, group.host.clone());
            match emit_group_metadata_event(&tenant, state, group.channel_id).await {
                Ok(()) => summary.repaired += 1,
                Err(error) => {
                    summary.failed += 1;
                    warn!(
                        community_id = %group.community_id,
                        channel_id = %group.channel_id,
                        %error,
                        "mentionable group discovery refresh failed"
                    );
                }
            }
        }
        match page.last() {
            Some(last) if page.len() as i64 == SWEEP_PAGE => {
                after = Some((last.community_id, last.channel_id));
            }
            _ => break,
        }
    }
    if summary.repaired > 0 || summary.failed > 0 {
        info!(
            repaired = summary.repaired,
            failed = summary.failed,
            "mentionable group discovery refreshed"
        );
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retry wait doubles from the start and stops at the cap.
    /// Mutation: drop the cap → RED.
    #[test]
    fn reconcile_retry_backs_off_to_a_cap() {
        let mut delay = RECONCILE_RETRY_START;
        let mut waits = Vec::new();
        for _ in 0..8 {
            waits.push(delay.as_secs());
            delay = next_reconcile_delay(delay);
        }
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
    }

    /// A pass that keeps failing is retried a bounded number of times, then
    /// given up; a clean pass stops at once.
    /// Mutations: drop the pass limit, or keep going after a clean pass → RED.
    #[tokio::test(start_paused = true)]
    async fn reconcile_retry_stops() {
        let mut passes = 0;
        let clean = retry_until_clean(4, || {
            passes += 1;
            async { Ok(1) }
        })
        .await;
        assert!(!clean);
        assert_eq!(passes, 4);

        let mut passes = 0;
        let clean = retry_until_clean(4, || {
            passes += 1;
            let failed = if passes < 3 { 1 } else { 0 };
            async move { Ok(failed) }
        })
        .await;
        assert!(clean);
        assert_eq!(passes, 3);
    }
}
