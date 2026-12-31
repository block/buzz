//! Durable fan-out and the per-channel message outbox.
//!
//! ```text
//!   delivery (queued) ── fan-out: evaluate each subscription rule's filter
//!        │                and render the integration's message, then in one
//!        │                transaction:
//!        ▼
//!   delivery → accepted, payload dropped
//!   one message row per matching subscription (queued, or failed when its
//!   filter or the integration's message expression errored, or when it
//!   replies under a group that does not exist)
//!        │
//!        ▼
//!   sender: signed message or edit to the subscription's channel on the community relay
//! ```
//!
//! Every settlement names the attempt it claimed, so a worker whose lease
//! ended cannot overwrite the claim of the worker that took the row over.
//!
use super::{DeliveryState, ForwardOutcome, StoreError};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use std::sync::Arc;
use uuid::Uuid;

/// The group a message joins, and what it does to the group's first message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageGroup {
    /// Channel- and integration-scoped digest of the evaluated group key.
    pub id: String,
    pub action: super::GroupKeyAction,
}

/// What a claimed message does to the first accepted message of its group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowUp {
    pub action: super::GroupKeyAction,
    /// The group's first accepted event.
    pub root_event_id: String,
}

/// One subscription's share of a fanned-out delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMessage {
    /// Set when the integration groups its messages.
    pub group: Option<MessageGroup>,
    pub subscription_id: Uuid,
    pub channel_id: Uuid,
    /// The rendered message text, or why the filter or message expression
    /// failed.
    /// A failed message is stored terminal so the failure stays visible.
    pub content: Result<Arc<str>, String>,
    /// The rendered `message_data_expr` as compact JSON, when the integration
    /// sets one and the message did not fail.
    pub data: Option<Arc<str>>,
    /// The people the message notifies, resolved once when the delivery fans
    /// out so that every attempt signs the same event.
    pub mentions: Vec<nostr::PublicKey>,
    /// Set when the message replies in thread under the first message of this
    /// group, whatever that group's own action is. The message joins no group.
    pub thread_group: Option<String>,
}

/// Why a thread reply was not queued: its group does not exist, or never
/// produced a first message. The `skipped:` prefix tells it from a delivery
/// failure.
pub const NO_THREAD_GROUP: &str = "skipped: no live message group for thread_key";

/// Result of fanning out one claimed delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FanoutOutcome {
    /// Store messages selected by the current NIP-AR snapshot.
    Fanned { messages: Vec<NewMessage> },
    /// One destination selected by the integration, independent of subscriptions.
    Directed {
        message: NewMessage,
        author: nostr::PublicKey,
    },
    /// The delivery can never be fanned out.
    Failed(String),
}

/// What [`OutboxStore::complete_fanout`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanoutCommit {
    /// The messages are stored and the delivery is settled.
    Settled,
    /// The claim was no longer this worker's: its lease ended and another
    /// worker claimed the delivery, or the delivery is already settled.
    Lost,
}

/// Identity of a message: one delivery's share for one subscription.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageKey {
    pub integration_id: Uuid,
    pub delivery_id: String,
    pub subscription_id: Uuid,
}

/// A queued message the sender has leased, joined with its community host.
/// `attempts` already counts this attempt and fences its settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedMessage {
    /// The destination came from the provider and needs a membership check before posting.
    pub caller_selected: bool,
    /// A managed registration must publish as its bound agent in either routing mode.
    pub required_author: Option<nostr::PublicKey>,
    /// Set once the message's group, or the group it replies under, has an
    /// accepted first message.
    pub follow_up: Option<FollowUp>,
    /// Pubkeys the delivery mentions, in the order they were stored.
    pub mentions: Vec<nostr::PublicKey>,
    pub key: MessageKey,
    pub community_host: String,
    pub channel_id: Uuid,
    pub content: String,
    /// Compact JSON the event carries in its `message-data` tag.
    pub data: Option<String>,
    pub received_at: DateTime<Utc>,
    pub attempts: i32,
    /// The `created_at` every attempt signs with, set by the first claim and
    /// kept until [`ForwardOutcome::Restamp`] clears it.
    pub signed_at: DateTime<Utc>,
    /// Timestamp for a replacement join after the relay stored an unapplied join.
    /// The first join uses the post timestamp.
    pub join_signed_at: Option<DateTime<Utc>>,
    /// Signed wire event committed before the first remote publication.
    pub signed_event: Option<nostr::Event>,
    /// The event an earlier attempt sent, if one reported back.
    pub event_id: Option<String>,
}

impl ClaimedMessage {
    /// The pubkeys the signed event tags with `p`. An edit tags none: clients
    /// read an edited message's mentions from the message it edits.
    pub fn tagged_mentions(&self) -> &[nostr::PublicKey] {
        match &self.follow_up {
            Some(FollowUp {
                action: super::GroupKeyAction::UpdateMessage,
                ..
            }) => &[],
            _ => &self.mentions,
        }
    }
}

/// Durable delivery settlement and the per-channel message outbox.
#[async_trait]
pub trait OutboxStore: Send + Sync {
    /// Store the messages and settle the delivery atomically if the worker still owns its claim.
    async fn complete_fanout(
        &self,
        integration_id: Uuid,
        delivery_id: &str,
        attempts: i32,
        outcome: FanoutOutcome,
        now: DateTime<Utc>,
    ) -> Result<FanoutCommit, StoreError>;
    /// Lease up to `limit` queued messages due at `now`, as
    /// [`Store::claim_due`](super::Store::claim_due) does for deliveries, and
    /// stamp `signed_at` with `now` on rows that have none.
    async fn claim_due_messages(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedMessage>, StoreError>;
    /// Journal the signed event before publication, fenced by the active outbox claim.
    /// Returns false if the claim is no longer active or already has a signed event.
    async fn save_signed_event(
        &self,
        message: &ClaimedMessage,
        event: &nostr::Event,
    ) -> Result<bool, StoreError>;
    /// Record the result of a send attempt if the worker still owns the claim.
    /// Returns false if the claim is no longer active, so nothing was stored.
    async fn complete_message(
        &self,
        message: &ClaimedMessage,
        outcome: ForwardOutcome,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
}

/// The stored state of a new message.
pub(crate) fn initial_state(message: &NewMessage) -> (DeliveryState, &str, Option<String>) {
    match &message.content {
        Ok(content) => (DeliveryState::Queued, content, None),
        Err(error) => (DeliveryState::Failed, "", Some(storable(error))),
    }
}

/// `text` as PostgreSQL `TEXT` can hold it: NUL, which provider strings and
/// relay answers may carry, becomes U+FFFD. For error text only; a message
/// whose content holds NUL fails instead of being altered.
pub fn storable(text: &str) -> String {
    text.replace('\0', "\u{FFFD}")
}
