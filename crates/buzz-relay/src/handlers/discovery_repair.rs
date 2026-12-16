//! Republishing relay-signed channel discovery events (kinds 39000–39002)
//! that a failed post-commit emission left missing.
//!
//! The relay publishes a channel's discovery events after its write commits,
//! best-effort. If that fails, the channel and its members are saved but
//! clients cannot read its metadata, admins or roster, and a 1.x client
//! refuses to confirm a DM it cannot see the roster of. Two paths repair
//! that: reopening a DM checks the one DM it returns, and a startup sweep
//! checks recently created channels. A second startup sweep, over every
//! channel and not only recent ones, re-signs the kind:39000 that predates
//! NIP-MA's `community` tag.

use buzz_db::Scope;
use std::sync::Arc;

use buzz_core::tenant::TenantContext;
use chrono::{DateTime, Utc};
use tracing::{info, warn};
use uuid::Uuid;

use super::side_effects::{
    emit_group_discovery_events, republish_untagged_group_metadata, ReconcileSummary,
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

/// Republish the kind:39000 of every live channel whose relay-signed one
/// lacks the `community` tag (NIP-MA: a supporting relay puts it on every
/// channel's metadata, so an owner can copy it into an upgrade list). The
/// events it finds were signed before the relay did so and no event replaces
/// them until the channel next changes, so this covers every channel, not
/// the recent ones.
///
/// It reads [`SWEEP_PAGE`] candidates per statement and re-signs only the
/// kind:39000, re-checking the tag behind its replacement lock before it
/// writes ([`republish_untagged_group_metadata`]). Replicas that start
/// together therefore re-sign a channel once between them, and the channel's
/// admins and roster events are not rewritten. A channel whose repair fails
/// is skipped, and the pass ends after one walk.
pub async fn reconcile_untagged_channel_metadata(
    state: &Arc<AppState>,
) -> anyhow::Result<ReconcileSummary> {
    reconcile_untagged_channel_metadata_paged(state, SWEEP_PAGE).await
}

/// [`reconcile_untagged_channel_metadata`], reading `page_size` channels per
/// statement.
pub(crate) async fn reconcile_untagged_channel_metadata_paged(
    state: &Arc<AppState>,
    page_size: i64,
) -> anyhow::Result<ReconcileSummary> {
    let relay_pubkey = state.relay_keypair.public_key().to_bytes();
    let mut cursor = None;
    let mut summary = ReconcileSummary::default();
    loop {
        let page = state
            .db
            .list_channels_with_untagged_metadata(Scope::Fleet, &relay_pubkey, cursor, page_size)
            .await?;
        for channel in &page {
            let tenant = TenantContext::resolved(channel.community_id, channel.host.clone());
            match republish_untagged_group_metadata(&tenant, state, channel.channel_id).await {
                Ok(true) => {
                    summary.repaired += 1;
                    metrics::counter!(
                        "buzz_channel_discovery_republished_total",
                        "path" => "community_tag"
                    )
                    .increment(1);
                }
                Ok(false) => {}
                Err(error) => {
                    summary.failed += 1;
                    warn!(
                        community_id = %channel.community_id,
                        channel_id = %channel.channel_id,
                        %error,
                        "channel metadata community tag repair failed"
                    );
                }
            }
        }
        match page.last() {
            Some(last) if page.len() as i64 == page_size => {
                cursor = Some((last.community_id, last.channel_id));
            }
            _ => break,
        }
    }
    if summary.failed > 0 {
        metrics::counter!("buzz_channel_discovery_repair_failures_total")
            .increment(summary.failed as u64);
    }
    Ok(summary)
}
