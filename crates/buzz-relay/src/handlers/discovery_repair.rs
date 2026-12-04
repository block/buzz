//! Republishing relay-signed channel discovery events (kinds 39000–39002)
//! that a failed post-commit emission left missing or with stale Official labels.
//!
//! The relay publishes a channel's discovery events after its write commits,
//! best-effort. If that fails, the channel and its members are saved but
//! clients cannot read its metadata, admins or roster, and a 1.x client
//! refuses to confirm a DM it cannot see the roster of. Two paths repair
//! that: reopening a DM checks the one DM it returns, and a startup sweep
//! checks recently created or updated channels.

use buzz_db::Scope;
use std::{future::Future, sync::Arc, time::Duration};

use buzz_core::tenant::TenantContext;
use chrono::{DateTime, Utc};
use tracing::{info, warn};
use uuid::Uuid;

use super::side_effects::{emit_group_discovery_events, ReconcileSummary};
use crate::state::AppState;

/// Channels the startup sweep reads per statement.
const SWEEP_PAGE: i64 = 200;

/// Channels updated this recently are skipped: their events may still be publishing.
const IN_FLIGHT_GRACE: Duration = Duration::from_secs(60);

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

/// Publish `channel_id`'s discovery events again if any are missing or the Official labels are stale.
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

/// Repair older discovery events immediately, then revisit the edits that
/// were still inside the grace period when startup began.
pub async fn reconcile_missing_channel_discovery(
    state: &Arc<AppState>,
    lookback: chrono::Duration,
) -> anyhow::Result<ReconcileSummary> {
    let started_at = Utc::now();
    let after_grace = tokio::time::sleep(IN_FLIGHT_GRACE);
    reconcile_startup_windows(state, started_at, lookback, after_grace).await
}

pub(crate) async fn reconcile_startup_windows(
    state: &Arc<AppState>,
    started_at: DateTime<Utc>,
    lookback: chrono::Duration,
    after_grace: impl Future<Output = ()>,
) -> anyhow::Result<ReconcileSummary> {
    let since = window_start(started_at, lookback);
    let cutoff = (started_at - IN_FLIGHT_GRACE).max(since);
    let earlier = reconcile_window(state, since, cutoff, SWEEP_PAGE).await;
    after_grace.await;
    let skipped = reconcile_window(state, cutoff, started_at, SWEEP_PAGE).await;
    let earlier = earlier?;
    let skipped = skipped?;
    Ok(ReconcileSummary {
        repaired: earlier.repaired + skipped.repaired,
        failed: earlier.failed + skipped.failed,
    })
}

#[cfg(test)]
pub(crate) async fn reconcile_missing_channel_discovery_paged(
    state: &Arc<AppState>,
    lookback: chrono::Duration,
    page_size: i64,
) -> anyhow::Result<ReconcileSummary> {
    let now = Utc::now();
    reconcile_window(
        state,
        window_start(now, lookback),
        now - IN_FLIGHT_GRACE,
        page_size,
    )
    .await
}

/// The start of a `lookback` window ending at `now`. A window wider than the
/// epoch covers every channel. Clamping keeps a huge lookback from
/// overflowing and gives Postgres a valid timestamp.
fn window_start(now: DateTime<Utc>, lookback: chrono::Duration) -> DateTime<Utc> {
    now.checked_sub_signed(lookback)
        .map_or(DateTime::UNIX_EPOCH, |since| {
            since.max(DateTime::UNIX_EPOCH)
        })
}

/// Scan one half-open window, moving past failed repairs and bounding each
/// query to a page.
async fn reconcile_window(
    state: &Arc<AppState>,
    updated_since: DateTime<Utc>,
    updated_before: DateTime<Utc>,
    page_size: i64,
) -> anyhow::Result<ReconcileSummary> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let mut cursor: Option<(DateTime<Utc>, Uuid)> = None;
    let mut summary = ReconcileSummary::default();

    loop {
        let page = state
            .db
            .list_channels_missing_discovery(
                Scope::Fleet,
                &relay_pubkey,
                updated_since,
                updated_before,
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
                cursor = Some((last.updated_at, last.channel_id));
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
