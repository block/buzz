//! Delivery of an admin action's artifacts and notices.
//!
//! Finalizing an enforcement queues its deliveries as items of the generic
//! outbox (`buzz_db::outbox`, kind [`KIND`]) in the finalizing transaction.
//! [`worker`] runs a `buzz_outbox::Worker` over them: it claims due items per
//! scope with a lease, runs [`AdminDeliveryHandler`], and records done, retry
//! with backoff, or failed.
//!
//! Task types:
//! - `tombstone`: publish an admin-deletion system message in the target channel.
//! - `system_message`: publish a kick notification system message.
//! - `reporter_notice`: send a moderation DM to the reporter.
//! - `affected_user_notice`: send a moderation DM to the actioned user (the
//!   author whose content was deleted, or the kicked/banned/timed-out user).
//!
//! Delivery is at least once. Every delivery signs its events at the item's
//! `created_at` and stores them `ON CONFLICT DO NOTHING`, so under stable
//! inputs a delivery stores one durable event however often it runs. The live
//! side is not deduplicated: a worker that stores and publishes but loses its
//! finish write is retried, and the retry publishes again (system-message
//! fan-out, the notice DM dispatch and its membership hint). Clients dedupe
//! by event id.
//!
//! The legacy `relay_admin_outbox` table is only drained. Relays that predate
//! the generic outbox queued deliveries there, and may still do so during a
//! rolling deploy, so [`run_legacy_drain`] keeps delivering its rows until a
//! later release drops the table. Both paths run the same deliveries.

use buzz_db::relay_admin_actions::ADMIN_DELIVERY_KIND;
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, Handler, Outcome, Policy, Worker};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use buzz_db::relay_admin_actions::OutboxRecord;

use crate::state::AppState;

/// The generic outbox kind of admin deliveries.
pub const KIND: &str = ADMIN_DELIVERY_KIND;

/// How a worker runs [`KIND`]: batches of 16 under a 30-second lease, so a
/// pod that dies mid-delivery hands its items to another pod when the lease
/// ends; `OUTBOX_MAX_ATTEMPTS` (the items' own limit) attempts with backoff from one second to
/// five minutes; done and failed records kept for 30 days, so the dedup key
/// of a delivered item stays taken for that long.
pub fn policy() -> Policy {
    Policy {
        batch: 16,
        lease: Duration::from_secs(30),
        backoff_base: Duration::from_secs(1),
        backoff_max: Duration::from_secs(300),
        keep_done: true,
        done_retention: RECORD_RETENTION,
        failed_retention: RECORD_RETENTION,
        ..Policy::new(KIND)
    }
}

const RECORD_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The handler that runs admin deliveries.
pub fn handler(state: &Arc<AppState>) -> AdminDeliveryHandler {
    AdminDeliveryHandler {
        state: Arc::clone(state),
    }
}

/// A worker over the generic outbox that delivers admin actions' artifacts
/// and notices.
pub fn worker(state: &Arc<AppState>) -> Worker<buzz_outbox::OutboxStore, AdminDeliveryHandler> {
    Worker::new(state.db.outbox_store(), handler(state), policy())
}

/// One delivery to make, whichever table queued it.
pub(crate) struct Delivery {
    /// The enforcement action the delivery belongs to.
    pub action_id: Uuid,
    /// `tombstone`, `system_message`, `reporter_notice` or `affected_user_notice`.
    pub task_type: String,
    /// What the delivery needs.
    pub payload: Value,
    /// When it was queued. Signing time of the events it emits, so a retry
    /// produces the same event ids.
    pub created_at: DateTime<Utc>,
}

impl From<&OutboxRecord> for Delivery {
    fn from(row: &OutboxRecord) -> Self {
        Self {
            action_id: row.action_id,
            task_type: row.task_type.clone(),
            payload: row.payload.clone(),
            created_at: row.created_at,
        }
    }
}

impl TryFrom<&ClaimedItem> for Delivery {
    type Error = String;

    fn try_from(item: &ClaimedItem) -> Result<Self, String> {
        let action_id = item.payload["action_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .ok_or("outbox item has no valid action_id")?;
        let task_type = item.payload["task_type"]
            .as_str()
            .ok_or("outbox item has no task_type")?
            .to_owned();
        Ok(Self {
            action_id,
            task_type,
            payload: item.payload.clone(),
            created_at: item.created_at,
        })
    }
}

/// Runs a claimed admin delivery. A delivery that fails is retried with the
/// policy's backoff until the item's attempts are used.
pub struct AdminDeliveryHandler {
    state: Arc<AppState>,
}

impl Handler for AdminDeliveryHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let delivery = match Delivery::try_from(item) {
            Ok(delivery) => delivery,
            // No retry can fix an item that does not say what to deliver.
            Err(error) => return Outcome::Fail { error },
        };
        match deliver(&self.state, &delivery).await {
            Ok(()) => {
                info!(
                    outbox_id = %item.id,
                    action_id = %delivery.action_id,
                    task_type = %delivery.task_type,
                    "Outbox item delivered"
                );
                Outcome::Done
            }
            Err(error) => {
                warn!(
                    outbox_id = %item.id,
                    action_id = %delivery.action_id,
                    task_type = %delivery.task_type,
                    attempt = item.attempt,
                    error = %error,
                    "Outbox delivery failed"
                );
                Outcome::Retry { error, after: None }
            }
        }
    }
}

/// Lease duration of a legacy row: if the worker pod dies mid-delivery,
/// another pod picks up the row once the lease expires.
const LEASE_SECS: i64 = 30;
/// Legacy rows claimed per tick.
const BATCH_SIZE: i64 = 16;

/// Drain the legacy `relay_admin_outbox` table until `shutdown` is cancelled.
/// Idle, it polls on a backoff of up to 10 seconds, one cheap indexed read,
/// until a release drops the table. Once cancelled it claims no more rows,
/// and rows it claimed but has not started are given back (see
/// [`drain_legacy_batch`]).
pub async fn run_legacy_drain(state: Arc<AppState>, shutdown: CancellationToken) {
    let worker_id = format!("admin-outbox-{}", Uuid::new_v4());
    info!(worker_id = %worker_id, "Legacy admin outbox drain started");

    let mut idle_delay = Duration::from_millis(500);

    while !shutdown.is_cancelled() {
        let pause = match drain_legacy_batch(&state, &worker_id, &shutdown).await {
            Err(()) => Duration::from_secs(5),
            Ok(0) => {
                // Back off exponentially when idle, capped at 10 s.
                let pause = idle_delay;
                idle_delay = (idle_delay * 2).min(Duration::from_secs(10));
                pause
            }
            Ok(_) => {
                idle_delay = Duration::from_millis(500);
                continue;
            }
        };
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = shutdown.cancelled() => {}
        }
    }
    info!(worker_id = %worker_id, "Legacy admin outbox drain stopped");
}

/// Claim one batch of legacy rows and deliver each. Returns how many rows it
/// claimed, or `Err` when the claim failed. A cancelled `shutdown` claims
/// nothing.
pub(crate) async fn drain_legacy_batch(
    state: &Arc<AppState>,
    worker_id: &str,
    shutdown: &CancellationToken,
) -> Result<usize, ()> {
    if shutdown.is_cancelled() {
        return Ok(0);
    }
    let lease_until = Utc::now() + chrono::Duration::seconds(LEASE_SECS);
    let batch = state
        .db
        .claim_pending_admin_outbox_batch(Scope::Fleet, worker_id, lease_until, BATCH_SIZE)
        .await
        .map_err(|e| error!(worker_id = %worker_id, "Admin outbox claim failed: {e}"))?;
    let claimed = batch.len();
    deliver_claimed(state, batch, shutdown).await;
    Ok(claimed)
}

/// Deliver claimed legacy rows one after another. Once `shutdown` is
/// cancelled the rows not yet started are given back, due at once and with
/// their attempts untouched, so another pod takes them without waiting out
/// the lease. The row in flight finishes.
pub(crate) async fn deliver_claimed(
    state: &Arc<AppState>,
    batch: Vec<OutboxRecord>,
    shutdown: &CancellationToken,
) {
    for row in batch {
        if shutdown.is_cancelled() {
            match state
                .db
                .release_admin_outbox_row(Scope::Fleet, row.id, row.claim_token)
                .await
            {
                Ok(_) => {}
                // The lease still ends, and then another pod claims the row.
                Err(e) => warn!(outbox_id = %row.id, "Outbox release failed: {e}"),
            }
            continue;
        }
        deliver_one(state, &row).await;
    }
}

/// Attempt to deliver one legacy outbox row and update its state.
/// Made pub(crate) for integration tests.
pub(crate) async fn deliver_one(state: &Arc<AppState>, row: &OutboxRecord) {
    let result = deliver(state, &Delivery::from(row)).await;

    match result {
        Ok(()) => {
            match state
                .db
                .mark_admin_outbox_delivered(Scope::Fleet, row.id, row.claim_token)
                .await
            {
                Ok(true) => {
                    info!(
                        outbox_id = %row.id,
                        action_id = %row.action_id,
                        task_type = %row.task_type,
                        "Outbox row delivered"
                    );
                }
                Ok(false) => {
                    // Ownership was lost before we could mark delivered (lease expired,
                    // another worker reclaimed and may have already completed this row).
                    // Stop processing — the row is in safe hands.
                    warn!(
                        outbox_id = %row.id,
                        "Outbox mark_delivered: ownership lost (stale worker), stopping"
                    );
                }
                Err(e) => {
                    warn!(outbox_id = %row.id, "mark_delivered failed: {e}");
                }
            }
        }
        Err(e) => {
            warn!(
                outbox_id = %row.id,
                action_id = %row.action_id,
                task_type = %row.task_type,
                error = %e,
                "Outbox delivery failed"
            );
            match state
                .db
                .fail_admin_outbox_row(Scope::Fleet, row.id, row.claim_token, &e)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    // Ownership lost — another worker holds this row now. Don't
                    // double-record the failure.
                    warn!(outbox_id = %row.id, "fail_outbox_row: ownership lost (stale worker)");
                }
                Err(db_err) => {
                    error!(outbox_id = %row.id, "fail_outbox_row DB call failed: {db_err}");
                }
            }
        }
    }
}

/// Make `delivery`, whichever table queued it.
async fn deliver(state: &Arc<AppState>, delivery: &Delivery) -> Result<(), String> {
    match delivery.task_type.as_str() {
        "tombstone" => deliver_tombstone(state, delivery).await,
        "system_message" => deliver_system_message(state, delivery).await,
        "reporter_notice" => deliver_reporter_notice(state, delivery).await,
        "affected_user_notice" => deliver_affected_user_notice(state, delivery).await,
        other => Err(format!("unknown task_type: {other}")),
    }
}

/// Resolve community TenantContext by community_id.
async fn resolve_tenant(
    state: &AppState,
    community_id: buzz_core::CommunityId,
    task_type: &str,
) -> Result<buzz_core::tenant::TenantContext, String> {
    let host = state
        .db
        .lookup_community_host(Scope::Fleet, community_id)
        .await
        .map_err(|e| format!("{task_type}: host lookup failed: {e}"))?
        .ok_or_else(|| format!("{task_type}: community not found"))?;
    Ok(buzz_core::tenant::TenantContext::resolved(
        community_id,
        host,
    ))
}

/// Deliver a tombstone: publish an admin-deletion system message in the channel.
///
/// The emitted system message matches the channel-moderation tombstone schema
/// (`side_effects.rs` NIP-29 DELETE_EVENT: `type: "message_deleted"` with
/// `actor`, `target_event_id`, and an optional public reason) so the room
/// renders it identically. Without `target_event_id` the room cannot tell which
/// message was removed, and without a reason it renders as a bare self-delete
/// rather than a moderator removal — `SystemMessageRow` keys "Removed by
/// community moderators" on `public_reason`.
///
/// The `reason_code`/`public_reason` fields are the operator's `reason` string
/// verbatim (an operator-authored public reason, not a sanitized derivative);
/// the resolve API documents that this text is public.
async fn deliver_tombstone(state: &Arc<AppState>, delivery: &Delivery) -> Result<(), String> {
    let payload = &delivery.payload;
    let community_uuid: Uuid = payload["community_id"]
        .as_str()
        .ok_or("tombstone: missing community_id")?
        .parse()
        .map_err(|_| "tombstone: invalid community_id")?;
    let channel_id: Uuid = payload["channel_id"]
        .as_str()
        .ok_or("tombstone: missing channel_id")?
        .parse()
        .map_err(|_| "tombstone: invalid channel_id")?;
    let target_event_id = payload["target_event_id"]
        .as_str()
        .ok_or("tombstone: missing target_event_id")?;
    let actor = payload["actor"]
        .as_str()
        .ok_or("tombstone: missing actor")?;

    let community_id = buzz_core::CommunityId::from_uuid(community_uuid);
    let tenant = resolve_tenant(state, community_id, "tombstone").await?;

    // Match the established channel-moderation `message_deleted` schema
    // (`side_effects.rs`): `type`, `actor` (the acting operator's pubkey hex),
    // and `target_event_id`, plus the admin `action_id`. `reason_code` is the
    // operator's `reason` string (see `finalize_success`) — forwarded as the
    // room-facing public reason; the room renders the moderator-removal template
    // only when a non-empty reason is present.
    let mut content = serde_json::json!({
        "type": "message_deleted",
        "actor": actor,
        "target_event_id": target_event_id,
        "action_id": delivery.action_id.to_string(),
    });
    if let Some(reason_code) = payload["reason_code"].as_str().filter(|r| !r.is_empty()) {
        content["reason_code"] = serde_json::Value::String(reason_code.to_string());
        content["public_reason"] = serde_json::Value::String(reason_code.to_string());
    }

    crate::handlers::side_effects::emit_system_message(
        &tenant,
        state,
        channel_id,
        content,
        delivery.created_at,
    )
    .await
    .map_err(|e| format!("tombstone: system message failed: {e}"))
}

/// Deliver a system message for a kick action; a group gets none.
async fn deliver_system_message(state: &Arc<AppState>, delivery: &Delivery) -> Result<(), String> {
    let payload = &delivery.payload;
    let community_uuid: Uuid = payload["community_id"]
        .as_str()
        .ok_or("system_message: missing community_id")?
        .parse()
        .map_err(|_| "system_message: invalid community_id")?;
    let channel_id: Uuid = payload["channel_id"]
        .as_str()
        .ok_or("system_message: missing channel_id")?
        .parse()
        .map_err(|_| "system_message: invalid channel_id")?;
    let target_hex = payload["target"]
        .as_str()
        .ok_or("system_message: missing target")?;

    let community_id = buzz_core::CommunityId::from_uuid(community_uuid);
    let tenant = resolve_tenant(state, community_id, "system_message").await?;

    // A group keeps no member notices (see `emit_member_notice`); a failed
    // type read fails the row, which is retried.
    let group = crate::handlers::side_effects::channel_is_group(&tenant, state, channel_id)
        .await
        .map_err(|e| format!("system_message: channel type read failed: {e}"))?;
    crate::handlers::side_effects::emit_member_notice(
        &tenant,
        state,
        channel_id,
        group,
        serde_json::json!({
            "type": "admin_kick",
            "target": target_hex,
            "action_id": delivery.action_id.to_string(),
        }),
        delivery.created_at,
    )
    .await
    .map_err(|e| format!("system_message: failed: {e}"))
}

/// Deliver a reporter notice DM.
async fn deliver_reporter_notice(state: &Arc<AppState>, delivery: &Delivery) -> Result<(), String> {
    let payload = &delivery.payload;
    let action_id: Uuid = payload["action_id"]
        .as_str()
        .ok_or("reporter_notice: missing action_id")?
        .parse()
        .map_err(|_| "reporter_notice: invalid action_id")?;
    let community_uuid: Uuid = payload["community_id"]
        .as_str()
        .ok_or("reporter_notice: missing community_id")?
        .parse()
        .map_err(|_| "reporter_notice: invalid community_id")?;
    let community_id = buzz_core::CommunityId::from_uuid(community_uuid);

    // Load the action record to find the report_id.
    let action = state
        .db
        .control_plane()
        .get_admin_action(action_id)
        .await
        .map_err(|e| format!("reporter_notice: action lookup failed: {e}"))?
        .ok_or_else(|| "reporter_notice: action not found".to_string())?;

    // Only report actions enqueue a reporter notice; a direct action has none.
    let report_id = action
        .report_id
        .ok_or("reporter_notice: action has no report")?;

    // Load the report to find reporter_pubkey (hex string in AdminReportDetail).
    let report = state
        .db
        .control_plane()
        .admin_get_report(report_id)
        .await
        .map_err(|e| format!("reporter_notice: report lookup failed: {e}"))?
        .ok_or_else(|| "reporter_notice: report not found".to_string())?;

    let tenant = resolve_tenant(state, community_id, "reporter_notice").await?;

    let reporter_bytes = hex::decode(&report.report.reporter_pubkey)
        .map_err(|_| "reporter_notice: invalid reporter_pubkey hex".to_string())?;

    let summary = payload["summary"]
        .as_str()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Your report was reviewed and acted on.".to_string());

    use crate::handlers::moderation_notices::{send_moderation_notice, ModerationNotice};
    send_moderation_notice(
        &tenant,
        state,
        &reporter_bytes,
        ModerationNotice::ReportResolved {
            report_id,
            status: "resolved".to_string(),
            summary,
        },
        delivery.created_at,
    )
    .await
    .map_err(|e| format!("reporter_notice: send failed: {e}"))
}

/// Deliver a moderation DM to the actioned user. `delete`/`kick` map to the
/// `ContentActioned` notice, `ban`/`timeout` to `Restriction`. The recipient
/// pubkey and public reason travel in the payload (enqueued in the same
/// finalization transaction as the enforcement), so no extra DB lookup is
/// needed here.
async fn deliver_affected_user_notice(
    state: &Arc<AppState>,
    delivery: &Delivery,
) -> Result<(), String> {
    let payload = &delivery.payload;
    let community_uuid: Uuid = payload["community_id"]
        .as_str()
        .ok_or("affected_user_notice: missing community_id")?
        .parse()
        .map_err(|_| "affected_user_notice: invalid community_id")?;
    let recipient = hex::decode(
        payload["recipient"]
            .as_str()
            .ok_or("affected_user_notice: missing recipient")?,
    )
    .map_err(|_| "affected_user_notice: invalid recipient hex")?;
    let notice_kind = payload["notice_kind"]
        .as_str()
        .ok_or("affected_user_notice: missing notice_kind")?;
    let public_reason = payload["public_reason"].as_str().unwrap_or("").to_string();

    use crate::handlers::moderation_notices::{send_moderation_notice, ModerationNotice};
    let notice = match notice_kind {
        "content_actioned" => ModerationNotice::ContentActioned {
            action_id: delivery.action_id,
            public_reason,
        },
        "restriction" => ModerationNotice::Restriction {
            action_id: delivery.action_id,
            kind: payload["restriction_kind"]
                .as_str()
                .ok_or("affected_user_notice: missing restriction_kind")?
                .to_string(),
            public_reason,
            // Present for `timeout` (the expiry the notice renders); absent for
            // an indefinite `ban`. A malformed timestamp is treated as absent
            // rather than failing delivery — the notice is best-effort.
            timeout_until: payload["timeout_until"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc)),
        },
        other => {
            return Err(format!(
                "affected_user_notice: unknown notice_kind: {other}"
            ))
        }
    };

    let community_id = buzz_core::CommunityId::from_uuid(community_uuid);
    let tenant = resolve_tenant(state, community_id, "affected_user_notice").await?;

    send_moderation_notice(&tenant, state, &recipient, notice, delivery.created_at)
        .await
        .map_err(|e| format!("affected_user_notice: send failed: {e}"))
}
