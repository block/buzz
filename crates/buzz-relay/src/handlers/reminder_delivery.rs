//! NIP-ER due-time delivery.
//!
//! [`ReminderHandler`], run by [`run_worker`], drains the `reminder.due` items
//! the relay queues when it stores a reminder ([`buzz_db::reminder`]). It is
//! the only code that claims and publishes a reminder. [`scan_pass`], run in a
//! loop by `main.rs`, finds the pending reminders that have no item, stored
//! before relays queued items, and queues one for each: it publishes nothing.
//!
//! Delivery is at least once. A worker claims the row with a token derived from
//! its item, publishes, and confirms. An attempt that finds its own token on
//! the row, left by an attempt that crashed, was dropped, or could not confirm,
//! publishes again. Clients drop the repeat by event id (NIP-ER).

use std::sync::Arc;
use std::time::Duration;

use buzz_core::TenantContext;
use buzz_db::reminder::{
    claim_token, DueReminder, DueReminderKey, ReminderScanCursor, REMINDER_DUE_KIND,
};
use buzz_db::Scope;
use buzz_outbox::{ClaimedItem, DbError, Handler, Outcome, Policy, Worker};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::state::AppState;

/// How long the handler leaves a due reminder of an archived community: it
/// is delivered after the community is restored.
const ARCHIVED_RECHECK: Duration = Duration::from_secs(600);

/// How long the handler waits before it looks again at a reminder whose claim
/// it lost to a change after it read the row.
const CLAIM_RECHECK: Duration = Duration::from_secs(30);

/// Tries to confirm a claim after a successful publish, and the pause before
/// each retry of it.
const CONFIRM_ATTEMPTS: u32 = 3;
const CONFIRM_PAUSE: Duration = Duration::from_millis(100);

/// Why [`deliver`] did not publish a reminder it should have.
#[derive(Debug)]
pub enum DeliveryError {
    /// The row cannot be turned into an event. Retrying cannot help.
    Malformed(String),
    /// The claim failed. Nothing was claimed.
    Claim(String),
    /// The publish failed. The claim was released, or its release failed and
    /// the item's retry finds its own token on the row.
    Publish(String),
    /// The reminder was published but its claim could not be confirmed. The
    /// item's retry publishes it again.
    Confirm(String),
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(error) => write!(f, "malformed reminder row: {error}"),
            Self::Claim(error) => write!(f, "claim failed: {error}"),
            Self::Publish(error) => write!(f, "publish failed: {error}"),
            Self::Confirm(error) => write!(f, "confirming a published reminder failed: {error}"),
        }
    }
}

/// Rebuild the `nostr::Event` of a reminder row, for Redis pub/sub.
fn reminder_to_event(reminder: &DueReminder) -> Result<nostr::Event, serde_json::Error> {
    serde_json::from_value(serde_json::json!({
        "id": hex::encode(&reminder.id),
        "pubkey": hex::encode(&reminder.pubkey),
        "created_at": reminder.created_at.timestamp(),
        "kind": reminder.kind as u16,
        "tags": reminder.tags,
        "content": reminder.content,
        "sig": hex::encode(&reminder.sig),
    }))
}

/// Claim `reminder` with `token` and publish it to its community's global
/// topic, where each relay's fan-out consumer applies the author-only gate.
///
/// Returns `Ok(true)` when this call published it and `Ok(false)` when the claim
/// was refused, because another relay holds or has delivered the reminder, or it
/// was replaced or deleted, or its community was archived, since the caller read
/// it. Nothing was published then. A failed publish releases the claim,
/// comparing the token, and returns the error so the caller can try again. A
/// successful one confirms the claim.
pub async fn deliver(
    state: &AppState,
    reminder: &DueReminder,
    token: i64,
) -> Result<bool, DeliveryError> {
    let scope = Scope::channel_or_home(reminder.community_id, reminder.channel_id);
    deliver_with(state, reminder, token, || {
        state
            .db
            .confirm_due_reminder(scope.clone(), &reminder.id, reminder.created_at, token)
    })
    .await
}

/// [`deliver`] with the confirmation of the claim given as `confirm`, so a test
/// can make it fail. `confirm` is tried up to [`CONFIRM_ATTEMPTS`] times once
/// the reminder is published. If every try fails, the claim is released when
/// it can be, and the error is returned; either way the retry publishes again.
pub(crate) async fn deliver_with<C, F>(
    state: &AppState,
    reminder: &DueReminder,
    token: i64,
    mut confirm: C,
) -> Result<bool, DeliveryError>
where
    C: FnMut() -> F,
    F: std::future::Future<Output = Result<bool, DbError>>,
{
    // Build the event before the claim: a row that cannot become an event must
    // not be claimed and then lost.
    let event = reminder_to_event(reminder).map_err(|e| DeliveryError::Malformed(e.to_string()))?;
    let tenant = TenantContext::resolved(reminder.community_id, reminder.host.clone());
    let scope = Scope::channel_or_home(reminder.community_id, reminder.channel_id);
    let claimed = state
        .db
        .claim_due_reminder_with_stamp(scope.clone(), &reminder.id, reminder.created_at, token)
        .await
        .map_err(|e| {
            warn!(
                event_id = hex::encode(&reminder.id),
                "Reminder delivery: claim failed, skipping publish: {e}"
            );
            DeliveryError::Claim(e.to_string())
        })?;
    if !claimed {
        return Ok(false);
    }
    if let Err(e) = state
        .pubsub
        .publish_event(&tenant, buzz_pubsub::EventTopic::Global, &event)
        .await
    {
        error!(
            event_id = hex::encode(&reminder.id),
            "Reminder delivery: Redis publish failed after claim, releasing: {e}"
        );
        release(state, reminder, scope, token).await;
        return Err(DeliveryError::Publish(e.to_string()));
    }
    // The reminder is published. Without a confirmed claim the item's retry
    // would publish it again, so try a few times before giving up.
    let mut last_error = String::new();
    for attempt in 0..CONFIRM_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(CONFIRM_PAUSE).await;
        }
        match confirm().await {
            Ok(_) => return Ok(true),
            Err(e) => {
                warn!(
                    event_id = hex::encode(&reminder.id),
                    attempt, "Reminder delivery: confirming a published reminder failed: {e}"
                );
                last_error = e.to_string();
            }
        }
    }
    release(state, reminder, scope, token).await;
    Err(DeliveryError::Confirm(last_error))
}

/// Give the claim back, so a replacement item or the scan sees an undelivered
/// reminder. A failure leaves the token, which the item's retry recognises.
async fn release(state: &AppState, reminder: &DueReminder, scope: Scope, token: i64) {
    if let Err(release_error) = state
        .db
        .release_due_reminder(scope, &reminder.id, reminder.created_at, token)
        .await
    {
        warn!(
            event_id = hex::encode(&reminder.id),
            "Reminder delivery: releasing the claim failed (the item's retry recognises it): \
             {release_error}"
        );
    }
}

/// One pass of the scan over pending reminders that have no due item: queue an
/// item for each of up to `limit` due reminders after `cursor`, and return where
/// the next pass starts. A pass that returns fewer rows than `limit` has reached
/// the end, so the next one starts over.
///
/// A reminder whose item exists, finished or failed, queues nothing: the item
/// keeps its dedup key until it is pruned, so a row whose item failed is queued
/// again at most once per retention period.
pub async fn scan_pass(
    state: &AppState,
    now_secs: i64,
    limit: i64,
    cursor: Option<&ReminderScanCursor>,
) -> Result<Option<ReminderScanCursor>, DbError> {
    let due = state
        .db
        .query_due_reminders(Scope::Fleet, now_secs, limit, cursor)
        .await?;
    for reminder in &due {
        match state
            .db
            .enqueue_pending_reminder(Scope::Fleet, reminder)
            .await
        {
            Ok(true) => debug!(
                event_id = hex::encode(&reminder.id),
                "Reminder scan: queued a due item"
            ),
            Ok(false) => {}
            Err(e) => warn!(
                event_id = hex::encode(&reminder.id),
                "Reminder scan: queuing a due item failed: {e}"
            ),
        }
    }
    let reached_end = i64::try_from(due.len()).unwrap_or(i64::MAX) < limit;
    Ok(if reached_end {
        None
    } else {
        due.last().map(DueReminderKey::scan_cursor)
    })
}

/// What a due item's payload names: the reminder event and its `created_at`.
fn item_target(item: &ClaimedItem) -> Option<(Vec<u8>, DateTime<Utc>)> {
    let id = hex::decode(item.payload.get("id")?.as_str()?).ok()?;
    let created_at = DateTime::from_timestamp(item.payload.get("created_at")?.as_i64()?, 0)?;
    Some((id, created_at))
}

/// Delivers the reminder a `reminder.due` item names.
pub struct ReminderHandler {
    state: Arc<AppState>,
}

impl ReminderHandler {
    /// A handler that reads and publishes through `state`.
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

impl Handler for ReminderHandler {
    async fn handle(&self, item: &ClaimedItem) -> Outcome {
        let Some((event_id, created_at)) = item_target(item) else {
            return Outcome::Fail {
                error: "reminder item payload names no event".to_owned(),
            };
        };
        let scope = Scope::channel_or_home(item.community, item.channel_id);
        let token = claim_token(item.id);
        let pending = match self
            .state
            .db
            .pending_reminder(scope, &event_id, created_at)
            .await
        {
            Ok(pending) => pending,
            Err(e) => {
                return Outcome::Retry {
                    error: format!("reminder lookup failed: {e}"),
                    after: None,
                }
            }
        };
        // Replaced, deleted, or purged: nothing is due for this version of the
        // reminder.
        let Some(pending) = pending else {
            return Outcome::Done;
        };
        // Undelivered, or held by an earlier attempt of this item that never
        // finished: deliver. Any other value is a delivery, finished or by a
        // relay that predates the claim, so leave it alone.
        if pending.delivered_at.is_some_and(|stamp| stamp != token) {
            return Outcome::Done;
        }
        if pending.community_archived {
            return Outcome::Defer {
                after: ARCHIVED_RECHECK,
            };
        }
        let early = pending.not_before.saturating_sub(Utc::now().timestamp());
        if early > 0 {
            // The item's clock is the database's; this relay's is ahead of it
            // or the delay was capped.
            return Outcome::Defer {
                after: Duration::from_secs(early.unsigned_abs()),
            };
        }
        match deliver(&self.state, &pending.reminder, token).await {
            Ok(true) => Outcome::Done,
            // The row changed after it was read. Look again to learn how.
            Ok(false) => Outcome::Defer {
                after: CLAIM_RECHECK,
            },
            Err(DeliveryError::Malformed(error)) => Outcome::Fail { error },
            Err(error) => Outcome::Retry {
                error: error.to_string(),
                after: None,
            },
        }
    }
}

/// The worker for `reminder.due` items. `SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS`
/// (default 10) is its poll interval and `SPROUT_REMINDER_SCHEDULER_BATCH_LIMIT`
/// (default 100) its batch, the settings of the scan loop it replaces.
pub async fn run_worker(state: Arc<AppState>, shutdown: CancellationToken) {
    let queue = state.db.outbox_store();
    let policy = Policy {
        batch: env_or("SPROUT_REMINDER_SCHEDULER_BATCH_LIMIT", 100),
        poll_interval: Duration::from_secs(env_or("SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS", 10)),
        backoff_base: Duration::from_secs(5),
        backoff_max: Duration::from_secs(300),
        ..Policy::new(REMINDER_DUE_KIND)
    };
    Worker::new(queue, ReminderHandler::new(state), policy)
        .run(shutdown)
        .await;
}

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}
