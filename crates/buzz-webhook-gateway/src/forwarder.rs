//! Background delivery of queued channel messages to community relays.
//!
//! ```text
//!   messages (state = queued, next_attempt_at <= now)
//!        │ claim_due_messages: lease rows, bump attempts, signed_at ??= now
//!        ▼
//!   MessageSigner::poster(bound agent) ── the author: the local key, or an
//!        │                                agent whose key a custodian holds
//!        │
//!        ├─ signed_at fresh ── sign the event at signed_at: the same id on
//!        │                     every retry, so the relay dedupes a resend.
//!        │                     A custodian's event is journaled and reused.
//!        │
//!        └─ signed_at stale ── the relay would refuse it, so ask whether an
//!                              earlier send landed:
//!                                found   → state accepted
//!                                missing → Restamp: due now, re-signed fresh
//!        ▼
//!   event over MAX_FRAME_BYTES ── state failed, never sent
//!        ▼
//!   RelayClient::submit ──▶ Accepted  → state accepted
//!                       ──▶ Rejected  → state failed
//!                       ──▶ Retry     → next_attempt_at = backoff(attempts),
//!                                       or failed once the budget is spent
//! ```
mod event;
#[cfg(test)]
mod tests;

pub use event::{
    build_message_event, message_event_id, message_tag, relay_url, CHANNEL_MESSAGE_KIND,
    MESSAGE_DATA_TAG, MESSAGE_TAG,
};

use crate::config::RelayScheme;
use crate::metrics::{
    record_forward, record_forwarder_failure, record_queue_age, ForwardResult, QueueStage,
};
use crate::relay_client::{LookupResult, RelayClient, SubmitResult};
use crate::signer::{Identity, MessageSigner, SignerError};
use crate::store::{ClaimedMessage, ForwardOutcome, Store, StoreError};
use crate::worker::{budget_spent, poll_forever, CLAIM_LEASE};
use chrono::{DateTime, Duration, Utc};
use nostr::{JsonUtil, Url};
use std::sync::Arc;
use tokio::task::JoinSet;

const BACKOFF: [Duration; 6] = [
    Duration::seconds(1),
    Duration::seconds(5),
    Duration::seconds(30),
    Duration::minutes(2),
    Duration::minutes(10),
    Duration::minutes(30),
];

/// How long one `signed_at` is used. The relay refuses an event whose
/// `created_at` is more than 15 minutes from its clock, duplicates included;
/// the margin covers clock skew and the time from claim to send.
pub const RESTAMP_AFTER: Duration = Duration::minutes(10);

/// The largest signed event sent, measured as the WebSocket message that
/// carries it: the relay's default limit on one message. A relay closes the
/// connection on a larger one, which would be retried as a transport failure.
pub const MAX_FRAME_BYTES: usize = 512 * 1024;

/// The size of the WebSocket message `["EVENT",<event>]`.
fn frame_bytes(event: &nostr::Event) -> usize {
    r#"["EVENT",]"#.len() + event.as_json().len()
}

/// Delay before the next attempt after `attempts` tries so far.
pub fn next_attempt(attempts: i32, now: DateTime<Utc>) -> DateTime<Utc> {
    let index = usize::try_from(attempts.max(1) - 1).unwrap_or(usize::MAX);
    now + BACKOFF[index.min(BACKOFF.len() - 1)]
}

/// Drains queued messages to their community relays.
pub struct Forwarder {
    pub store: Arc<dyn Store>,
    /// Transport to the community relays.
    pub client: Arc<dyn RelayClient>,
    /// Picks the identity that authors each message.
    pub signer: Arc<dyn MessageSigner>,
    /// Scheme used to reach community hosts.
    pub scheme: RelayScheme,
    /// Messages claimed and sent per poll.
    pub concurrency: usize,
    /// How long after the delivery's receipt a message keeps retrying.
    pub retry_max_age: Duration,
    /// Injectable clock so tests can drive the backoff schedule.
    pub now: fn() -> DateTime<Utc>,
}

impl Forwarder {
    /// Claim one batch and send it. Returns how many messages were claimed.
    pub async fn run_once(&self) -> Result<usize, StoreError> {
        // The store dates the lease from this poll, including the time it takes to claim.
        // A shared socket may already be writing when its publisher is cancelled.
        // Reserve its write timeout and five more seconds to settle the claim.
        let lease = std::time::Duration::from_secs(CLAIM_LEASE.num_seconds() as u64);
        let deadline = tokio::time::Instant::now() + lease
            - crate::relay_ws::WRITE_TIMEOUT
            - std::time::Duration::from_secs(5);
        let now = (self.now)();
        let batch = self
            .store
            .claim_due_messages(now, CLAIM_LEASE, self.concurrency.max(1))
            .await?;
        let claimed = batch.len();
        let mut tasks = JoinSet::new();
        for message in batch {
            let store = Arc::clone(&self.store);
            let send = Sender {
                store: Arc::clone(&store),
                client: Arc::clone(&self.client),
                signer: Arc::clone(&self.signer),
                scheme: self.scheme,
                retry_max_age: self.retry_max_age,
                now: self.now,
            };
            tasks.spawn(async move {
                let outcome = tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline) => send.retry_or_fail(
                        &message, None, "forwarding attempt reached its lease deadline".into(), None,
                    ),
                    outcome = send.attempt(&message) => outcome,
                };
                let now = (send.now)();
                let result = match &outcome {
                    ForwardOutcome::Accepted { .. } => ForwardResult::Accepted,
                    ForwardOutcome::Failed { .. } => ForwardResult::Failed,
                    ForwardOutcome::Retry { .. } | ForwardOutcome::Restamp { .. } => {
                        ForwardResult::Retry
                    }
                };
                match store.complete_message(&message, outcome, now).await {
                    // Only a stored outcome counts: a lost claim or a store
                    // error leaves the message queued for another attempt.
                    Ok(true) => {
                        record_queue_age(QueueStage::Forward, result.label(), message.received_at, now)
                    }
                    Ok(false) => {}
                    Err(error) => {
                        record_forwarder_failure();
                        tracing::warn!(%error, "webhook gateway could not record send outcome");
                    }
                }
            });
        }
        while tasks.join_next().await.is_some() {}
        Ok(claimed)
    }

    /// Poll the store until the task is aborted.
    pub async fn run(self) {
        let failed = |error| {
            record_forwarder_failure();
            tracing::warn!(%error, "webhook gateway forwarder poll failed");
        };
        poll_forever(|| self.run_once(), failed).await
    }
}

/// One attempt's collaborators.
struct Sender {
    store: Arc<dyn Store>,
    client: Arc<dyn RelayClient>,
    signer: Arc<dyn MessageSigner>,
    scheme: RelayScheme,
    retry_max_age: Duration,
    now: fn() -> DateTime<Utc>,
}

fn failed(event_id: Option<String>, error: String) -> ForwardOutcome {
    record_forward(ForwardResult::Failed, None);
    ForwardOutcome::Failed { event_id, error }
}

impl Sender {
    fn budget_spent(&self, message: &ClaimedMessage, now: DateTime<Utc>) -> bool {
        budget_spent(message.received_at, self.retry_max_age, now)
    }

    fn retry_or_fail(
        &self,
        message: &ClaimedMessage,
        event_id: Option<String>,
        error: String,
        elapsed: Option<f64>,
    ) -> ForwardOutcome {
        let now = (self.now)();
        if self.budget_spent(message, now) {
            record_forward(ForwardResult::Failed, elapsed);
            return ForwardOutcome::Failed {
                event_id,
                error: format!("retry budget exhausted: {error}"),
            };
        }
        record_forward(ForwardResult::Retry, elapsed);
        ForwardOutcome::Retry {
            event_id,
            error,
            next_attempt_at: next_attempt(message.attempts, now),
            renew_join: false,
        }
    }

    async fn attempt(&self, message: &ClaimedMessage) -> ForwardOutcome {
        let host = &message.community_host;
        let (Some(events), Some(query)) = (
            relay_url(self.scheme, host, "events"),
            relay_url(self.scheme, host, "query"),
        ) else {
            return failed(None, "community host is not a valid relay URL".to_owned());
        };
        let (author, pubkey) = match self.signer.poster(message.required_author).await {
            Ok(poster) => poster,
            Err(error @ SignerError::Unavailable(_)) => {
                return self.retry_or_fail(message, None, error.to_string(), None)
            }
            Err(error @ SignerError::Unconfigured(_)) => return failed(None, error.to_string()),
        };
        if (self.now)() - message.signed_at >= RESTAMP_AFTER {
            return self.recover(&query, &author, pubkey, message).await;
        }
        let event = match &message.signed_event {
            Some(event) => event.clone(),
            None => match self.sign(&author, message).await {
                Ok(event) => event,
                Err(outcome) => return outcome,
            },
        };
        if frame_bytes(&event) > MAX_FRAME_BYTES {
            let error = format!("signed message exceeds {MAX_FRAME_BYTES} bytes");
            return failed(None, error);
        }
        // A new claimant can take over while the custodian is responding.
        if message.signed_event.is_none()
            && matches!(author, Identity::Remote { .. })
            && !matches!(
                self.store.save_signed_event(message, &event).await,
                Ok(true)
            )
        {
            let error = "signed event could not be journaled under this claim".into();
            return self.retry_or_fail(message, None, error, None);
        }
        if message.caller_selected && message.dm_recipient.is_none() {
            if let Err(outcome) = self
                .ensure_membership(message, &events, pubkey, &author)
                .await
            {
                return outcome;
            }
        }
        let event_id = event.id.to_hex();
        let started = std::time::Instant::now();
        let result = self.client.submit(&events, &event, &author).await;
        self.submitted(message, event_id, result, started.elapsed().as_secs_f64())
    }

    /// A provider-selected channel may accept posts from nonmembers, so
    /// check membership before publishing even when a post would succeed.
    async fn ensure_membership(
        &self,
        message: &ClaimedMessage,
        events: &Url,
        agent: nostr::PublicKey,
        author: &Identity,
    ) -> Result<(), ForwardOutcome> {
        let mut count = events.clone();
        count.set_path("/count");
        let retry = |reason| self.retry_or_fail(message, None, reason, None);
        let is_member = || {
            self.client
                .is_member(&count, message.channel_id, agent, author)
        };
        if is_member().await.map_err(retry)? {
            return Ok(());
        }
        let stamp = message.join_signed_at.unwrap_or(message.signed_at);
        let at = nostr::Timestamp::from_secs(stamp.timestamp().max(0) as u64);
        let join = author
            .sign_join(message.channel_id, at)
            .await
            .map_err(|e| match e {
                SignerError::Unavailable(_) => retry(e.to_string()),
                SignerError::Unconfigured(_) => failed(None, e.to_string()),
            })?;
        match self.client.submit(events, &join, author).await {
            SubmitResult::Accepted => {
                if is_member().await.map_err(retry)? {
                    return Ok(());
                }
                // Replaying a stored 9021 skips its membership write on the relay.
                let mut outcome = retry("agent still absent after accepted channel join".into());
                if let ForwardOutcome::Retry { renew_join, .. } = &mut outcome {
                    *renew_join = true;
                }
                Err(outcome)
            }
            // The relay refuses private self-joins even for an invited member
            // whose roster entry has not been published yet.
            SubmitResult::Rejected(reason) if reason == "restricted: channel is private" => {
                Err(retry(format!("channel join rejected: {reason}")))
            }
            SubmitResult::Rejected(reason) => {
                Err(failed(None, format!("channel join rejected: {reason}")))
            }
            SubmitResult::Retry(reason) => Err(retry(format!("channel join: {reason}"))),
        }
    }

    /// Sign the message as `author`.
    async fn sign(
        &self,
        author: &Identity,
        message: &ClaimedMessage,
    ) -> Result<nostr::Event, ForwardOutcome> {
        match author {
            Identity::Local(signer) => {
                build_message_event(signer, message).await.map_err(|error| {
                    let error = format!("event signing failed: {error}");
                    self.retry_or_fail(message, None, error, None)
                })
            }
            Identity::Remote { custodian, agent } => custodian
                .sign_message(*agent, message)
                .await
                .map_err(|error| match error {
                    SignerError::Unconfigured(_) => failed(None, error.to_string()),
                    SignerError::Unavailable(_) => {
                        self.retry_or_fail(message, None, error.to_string(), None)
                    }
                }),
        }
    }

    fn submitted(
        &self,
        message: &ClaimedMessage,
        event_id: String,
        result: SubmitResult,
        elapsed: f64,
    ) -> ForwardOutcome {
        match result {
            SubmitResult::Accepted => {
                record_forward(ForwardResult::Accepted, Some(elapsed));
                ForwardOutcome::Accepted { event_id }
            }
            SubmitResult::Rejected(error) => {
                record_forward(ForwardResult::Failed, Some(elapsed));
                ForwardOutcome::Failed {
                    event_id: Some(event_id),
                    error,
                }
            }
            SubmitResult::Retry(error) => {
                self.retry_or_fail(message, Some(event_id), error, Some(elapsed))
            }
        }
    }

    fn restamp(&self, message: &ClaimedMessage) -> ForwardOutcome {
        if self.budget_spent(message, (self.now)()) {
            return failed(
                None,
                "retry budget exhausted: signed timestamp expired".into(),
            );
        }
        record_forward(ForwardResult::Retry, None);
        ForwardOutcome::Restamp {
            error: "signed timestamp expired; re-signing".into(),
        }
    }

    /// `signed_at` is too old to send again. An earlier attempt may have
    /// landed without its answer arriving, so look for it before signing a
    /// new event that the relay would not recognize as its duplicate.
    async fn recover(
        &self,
        query: &Url,
        author: &Identity,
        pubkey: nostr::PublicKey,
        message: &ClaimedMessage,
    ) -> ForwardOutcome {
        let ids = recovery_ids(pubkey, message);
        let checking = |e: String| format!("could not check for an earlier send: {e}");
        match self
            .client
            .find(query, &ids, message.channel_id, author)
            .await
        {
            LookupResult::Found(event_id) => {
                record_forward(ForwardResult::Accepted, None);
                ForwardOutcome::Accepted { event_id }
            }
            LookupResult::Missing => self.restamp(message),
            LookupResult::Retry(error) => self.retry_or_fail(message, None, checking(error), None),
            LookupResult::Rejected(error) => failed(None, checking(error)),
        }
    }
}

fn recovery_ids(agent: nostr::PublicKey, message: &ClaimedMessage) -> Vec<String> {
    let mut ids = vec![message.signed_event.as_ref().map_or_else(
        || message_event_id(agent, message).to_hex(),
        |event| event.id.to_hex(),
    )];
    if let Some(sent) = message.event_id.as_ref().filter(|id| !ids.contains(id)) {
        ids.push(sent.clone());
    }
    ids
}
