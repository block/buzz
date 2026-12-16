//! Durable gateway state behind a trait, so the HTTP surface is tested against
//! an in-memory reference store and production runs on Postgres.
#[cfg(test)]
pub(crate) mod grouping_tests;
mod integration_config;
#[cfg(any(test, feature = "test-support"))]
mod memory;
mod outbox;

pub use integration_config::{
    DeliveryMode, GroupKeyAction, IntegrationConfig, IntegrationExpressions,
};

/// The in-memory reference store, for tests here and in `tests/`. Not for production use.
#[cfg(any(test, feature = "test-support"))]
pub use memory::MemoryStore;
pub(crate) use outbox::initial_state as initial_message_state;
pub use outbox::{
    storable, ClaimedMessage, FanoutCommit, FanoutOutcome, FollowUp, MessageGroup, MessageKey,
    NewMessage, OutboxStore,
};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use thiserror::Error;
use uuid::Uuid;

/// Webhook providers the gateway can verify. Stored as the wire name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Github,
    Pagerduty,
    Internal,
}

impl Provider {
    /// Stable storage and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Github => "github",
            Provider::Pagerduty => "pagerduty",
            Provider::Internal => "internal",
        }
    }

    /// Inverse of [`Provider::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "github" => Some(Provider::Github),
            "pagerduty" => Some(Provider::Pagerduty),
            "internal" => Some(Provider::Internal),
            _ => None,
        }
    }
}

/// A provider integration owned by one community.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Integration {
    pub id: Uuid,
    pub community_host: String,
    pub provider: Provider,
    pub config: IntegrationConfig,
    pub revision: i64,
    pub disabled_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

/// A sealed provider secret. A retired secret keeps verifying deliveries until
/// `expires_at`, so a provider-side rotation never drops in-flight deliveries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationSecret {
    pub id: Uuid,
    pub integration_id: Uuid,
    pub ciphertext: Vec<u8>,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl IntegrationSecret {
    /// Whether deliveries signed with this secret are still accepted at `now`.
    pub fn verifies_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|expires_at| now < expires_at)
    }
}

/// Verified source-agent binding and optional encrypted provider secret at creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub agent: nostr::PublicKey,
    pub owner: nostr::PublicKey,
    pub secret: Option<Vec<u8>>,
}

/// The source agent and its individual owner, verified against the current profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedOwner {
    pub agent: nostr::PublicKey,
    pub owner: nostr::PublicKey,
}

/// An owner edit, verified against the owner recorded for the binding. The store
/// applies it only while that record is unchanged, so a takeover can't race another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerEdit {
    pub verified: VerifiedOwner,
    pub recorded: nostr::PublicKey,
}

/// A management mutation. Every mutation carries the caller's `operation_id`
/// and the integration revision it produces; the store applies it at most once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    /// Create at a gateway-assigned ID.
    CreateIntegration {
        registration: Option<Registration>,
        community_host: String,
        provider: Provider,
        config: IntegrationConfig,
    },
    /// Replace only the CEL expressions on an existing integration.
    ReplaceExpressions {
        binding: Option<OwnerEdit>,
        expressions: IntegrationExpressions,
    },
    PutSecret {
        binding: Option<OwnerEdit>,
        ciphertext: Vec<u8>,
        grace: Duration,
    },
    Disable,
    Enable,
}

/// One idempotent management mutation addressed to an integration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub operation_id: Uuid,
    pub integration_id: Uuid,
    pub revision: i64,
    pub mutation: Mutation,
}

impl Operation {
    pub(crate) fn verified_owner(&self) -> Option<VerifiedOwner> {
        match &self.mutation {
            Mutation::CreateIntegration {
                registration: Some(r),
                ..
            } => Some(VerifiedOwner {
                agent: r.agent,
                owner: r.owner,
            }),
            Mutation::ReplaceExpressions { binding, .. } | Mutation::PutSecret { binding, .. } => {
                binding.map(|edit| edit.verified)
            }
            _ => None,
        }
    }

    /// The owner an edit expects to replace; not part of the fingerprint, since a
    /// replay must still match after the edit itself changed the owner.
    pub(crate) fn recorded_owner(&self) -> Option<nostr::PublicKey> {
        match &self.mutation {
            Mutation::ReplaceExpressions { binding, .. } | Mutation::PutSecret { binding, .. } => {
                binding.map(|edit| edit.recorded)
            }
            _ => None,
        }
    }

    pub(crate) fn creates_integration(&self) -> bool {
        matches!(&self.mutation, Mutation::CreateIntegration { .. })
    }

    pub(crate) fn check_target(&self, exists: bool) -> Result<(), ApplyOutcome> {
        match (self.creates_integration(), exists) {
            (true, true) => Err(ApplyOutcome::Conflict),
            (false, false) => Err(ApplyOutcome::NotFound),
            _ => Ok(()),
        }
    }

    /// Hex SHA-256 of everything that identifies this request except secret
    /// material. A replayed `operation_id` must carry the same fingerprint to
    /// receive the stored response. The sealed secret is excluded because
    /// sealing is randomized, and the plaintext is excluded so the idempotency
    /// table never holds anything derived from a provider secret.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        if self.creates_integration() {
            hasher.update(b"create_integration\0");
        } else {
            hasher.update(self.integration_id.as_bytes());
        }
        hasher.update(self.revision.to_be_bytes());
        if !self.creates_integration() {
            if let Some(binding) = self.verified_owner() {
                hasher.update(b"owner_edit\0");
                hasher.update(binding.agent.as_bytes());
                hasher.update(binding.owner.as_bytes());
            }
        }
        match &self.mutation {
            Mutation::CreateIntegration {
                community_host,
                provider,
                config,
                registration,
                ..
            } => {
                if let Some(r) = registration {
                    hasher.update(b"user_registration\0");
                    hasher.update(r.agent.as_bytes());
                    hasher.update(r.owner.as_bytes());
                    hasher.update([u8::from(r.secret.is_some())]);
                }
                hasher.update(b"put_integration\0");
                hasher.update(community_host.as_bytes());
                hasher.update(b"\0");
                hasher.update(provider.as_str().as_bytes());
                hasher.update(b"\0");
                config.fingerprint(&mut hasher);
            }
            Mutation::ReplaceExpressions { expressions, .. } => {
                hasher.update(b"replace_expressions\0");
                expressions.fingerprint(&mut hasher);
            }
            Mutation::PutSecret { grace, .. } => {
                hasher.update(b"put_secret\0");
                hasher.update(grace.num_seconds().to_be_bytes());
            }
            Mutation::Disable => hasher.update(b"disable\0"),
            Mutation::Enable => hasher.update(b"enable\0"),
        }
        hex::encode(hasher.finalize())
    }
}

/// Durable record of an applied operation and the response it produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedOperation {
    pub operation_id: Uuid,
    pub integration_id: Uuid,
    pub fingerprint: String,
    pub response: serde_json::Value,
    pub applied_at: DateTime<Utc>,
}

impl AppliedOperation {
    /// Whether `operation` is a retry of this applied operation rather than a
    /// different request reusing its `operation_id`.
    pub fn matches(&self, operation: &Operation) -> bool {
        (operation.creates_integration() || self.integration_id == operation.integration_id)
            && self.fingerprint == operation.fingerprint()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied now; `response` is the integration view after the change.
    Applied(AppliedOperation),
    /// The same request was applied before; the stored response is returned.
    Replayed(AppliedOperation),
    /// `operation_id` was already used by a different request.
    Conflict,
    /// `revision` is not newer than the current integration revision.
    StaleRevision { current: i64 },
    /// The mutation needs an integration that does not exist.
    NotFound,
    /// Caller-selected delivery requires a destination channel expression.
    MissingChannelExpression,
    /// A routing expression is missing or belongs to another mode.
    InvalidRoutingExpression(&'static str, &'static str),
    /// This integration or agent is already bound to another registration.
    BindingConflict,
    /// A new registration for a shared-secret provider requires its secret.
    MissingSecret,
}

/// Lifecycle of a stored delivery, and of each message fanned out from it.
/// A delivery is `accepted` once it has been fanned out to its matching
/// subscriptions; a message is `accepted` once the relay stored it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Accepted,
    Failed,
}

impl DeliveryState {
    /// Stable storage and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryState::Queued => "queued",
            DeliveryState::Accepted => "accepted",
            DeliveryState::Failed => "failed",
        }
    }

    /// Inverse of [`DeliveryState::as_str`].
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(DeliveryState::Queued),
            "accepted" => Some(DeliveryState::Accepted),
            "failed" => Some(DeliveryState::Failed),
            _ => None,
        }
    }
}

/// A verified delivery about to be stored. The provider is acknowledged only
/// once this row is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDelivery {
    pub integration_id: Uuid,
    /// The stored secret that verified this delivery.
    pub secret_id: Uuid,
    pub delivery_id: String,
    pub event_type: String,
    pub body: Vec<u8>,
    pub received_at: DateTime<Utc>,
}

/// Result of storing a delivery keyed by `(integration_id, delivery_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertOutcome {
    Inserted,
    Duplicate,
    MissingIntegration,
    InvalidSecret,
}

/// A stored delivery without its payload, for the admin timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliverySummary {
    pub delivery_id: String,
    pub event_type: String,
    pub state: DeliveryState,
    pub attempts: i32,
    pub received_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// Where the delivery's messages stand, so the timeline shows what
    /// reached a channel without returning any payload.
    pub messages: MessageCounts,
}

/// How many of a delivery's messages are in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MessageCounts {
    pub queued: i64,
    pub accepted: i64,
    pub failed: i64,
}

/// Keyset position in the newest-first delivery timeline. Encoded as
/// `{received_at_micros}.{delivery_id}` so a client can hand it back opaquely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCursor {
    pub received_at: DateTime<Utc>,
    pub delivery_id: String,
}

impl DeliveryCursor {
    /// Inverse of [`DeliveryCursor::encode`]; `None` for anything malformed.
    pub fn parse(value: &str) -> Option<Self> {
        let (micros, delivery_id) = value.split_once('.')?;
        if delivery_id.is_empty() || delivery_id.len() > MAX_DELIVERY_ID_CURSOR_BYTES {
            return None;
        }
        Some(Self {
            received_at: DateTime::from_timestamp_micros(micros.parse().ok()?)?,
            delivery_id: delivery_id.to_owned(),
        })
    }

    /// Opaque cursor string for the admin client.
    pub fn encode(&self) -> String {
        format!(
            "{}.{}",
            self.received_at.timestamp_micros(),
            self.delivery_id
        )
    }
}

const MAX_DELIVERY_ID_CURSOR_BYTES: usize = 256;

/// Page selector for [`Store::list_deliveries`]: newest first, optionally
/// bounded below by `since`, continued from `before`, filtered by `state`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeliveryPage {
    pub since: Option<DateTime<Utc>>,
    pub before: Option<DeliveryCursor>,
    pub state: Option<DeliveryState>,
    pub limit: usize,
}

/// Failures of the durable store. Callers treat every variant as retryable
/// except [`StoreError::Invalid`].
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store unavailable")]
    Unavailable(#[source] Option<sqlx::Error>),
    #[error("migration failed")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("{0}")]
    Invalid(&'static str),
}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        StoreError::Unavailable(Some(error))
    }
}

/// Public view of an integration returned by the management API and stored as
/// the idempotent response of the operation that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationView {
    pub id: Uuid,
    pub community_host: String,
    pub provider: Provider,
    #[serde(flatten)]
    pub config: IntegrationConfig,
    pub revision: i64,
    pub enabled: bool,
    pub has_secret: bool,
    pub rotating_until: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl IntegrationView {
    /// Project an integration and its currently verifying secrets at `now`.
    pub fn new(
        integration: &Integration,
        secrets: &[IntegrationSecret],
        now: DateTime<Utc>,
    ) -> Self {
        let has_secret = secrets.iter().any(|s| s.expires_at.is_none());
        let rotating_until = secrets
            .iter()
            .filter_map(|s| s.expires_at)
            .filter(|expiry| *expiry > now)
            .max();
        Self {
            id: integration.id,
            community_host: integration.community_host.clone(),
            provider: integration.provider,
            config: integration.config.clone(),
            revision: integration.revision,
            enabled: integration.disabled_at.is_none(),
            has_secret,
            rotating_until,
            updated_at: integration.updated_at,
        }
    }
}

#[derive(Debug)]
pub struct OwnedIntegration {
    pub id: Uuid,
    pub source_agent: nostr::PublicKey,
    pub provider: Provider,
    pub revision: i64,
    pub config: IntegrationConfig,
}

/// Integrations, secrets, idempotent operations and stored deliveries. The
/// message outbox half lives in [`OutboxStore`].
#[async_trait]
pub trait Store: OutboxStore + Send + Sync {
    /// Readiness must fail closed when durable state cannot participate.
    async fn ready(&self) -> Result<(), StoreError>;
    /// Claim one verified NIP-98 proof across gateway replicas while it can be accepted.
    async fn consume_proof(
        &self,
        id: nostr::EventId,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
    /// Look up an integration by id.
    async fn integration(&self, id: Uuid) -> Result<Option<Integration>, StoreError>;
    /// Source agent and recorded owner of a user-registered integration in this community:
    /// the NIP-OA owner of a personal agent, or the listed admin who registered a shared one.
    async fn individual_binding(
        &self,
        id: Uuid,
        community: &str,
    ) -> Result<Option<VerifiedOwner>, StoreError>;
    async fn owned_integrations(
        &self,
        community: &str,
        owner: nostr::PublicKey,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<OwnedIntegration>, StoreError>;
    /// Remove an individually owned configuration and its secrets. A matching
    /// previous deletion also succeeds so the caller can retry safely.
    async fn delete_owned_integration(
        &self,
        id: Uuid,
        community: &str,
        owner: nostr::PublicKey,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
    /// An integration and its verifying secrets read from one snapshot, so a
    /// concurrent write cannot pair one revision with another's secrets.
    async fn integration_with_secrets(
        &self,
        id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<(Integration, Vec<IntegrationSecret>)>, StoreError>;
    /// Secrets that still verify at `now`, current first.
    async fn verifying_secrets(
        &self,
        integration_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<IntegrationSecret>, StoreError>;
    /// The idempotency record for `operation_id`, if it was ever applied.
    async fn applied_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<AppliedOperation>, StoreError>;
    /// Apply a mutation exactly once, atomically with its idempotency record.
    async fn apply(
        &self,
        operation: Operation,
        now: DateTime<Utc>,
    ) -> Result<ApplyOutcome, StoreError>;
    /// Record a delivery exactly once if the verifying secret is still valid at admission.
    async fn insert_delivery(&self, delivery: NewDelivery) -> Result<InsertOutcome, StoreError>;
    /// Delivery summaries for one integration, newest first, payloads omitted.
    async fn list_deliveries(
        &self,
        integration_id: Uuid,
        page: DeliveryPage,
    ) -> Result<Vec<DeliverySummary>, StoreError>;
    /// Lease up to `limit` queued deliveries due for fan-out at `now`, pushing
    /// their `next_attempt_at` to `now + lease` so a crashed worker's claims
    /// return.
    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedDelivery>, StoreError>;
}

/// Give an outbox fixture a secret if its integration was created without one.
#[cfg(test)]
pub(crate) async fn seed_test_secret(
    store: &dyn Store,
    integration_id: Uuid,
    now: DateTime<Utc>,
) -> Uuid {
    if let Some(secret) = store
        .verifying_secrets(integration_id, now)
        .await
        .unwrap()
        .first()
    {
        return secret.id;
    }
    let integration = store.integration(integration_id).await.unwrap().unwrap();
    let outcome = store
        .apply(
            Operation {
                operation_id: Uuid::new_v4(),
                integration_id,
                revision: integration.revision + 1,
                mutation: Mutation::PutSecret {
                    binding: None,
                    ciphertext: vec![1],
                    grace: Duration::zero(),
                },
            },
            now,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ApplyOutcome::Applied(_)));
    store.verifying_secrets(integration_id, now).await.unwrap()[0].id
}

/// Pure in-process transition shared by the memory store and the Postgres
/// implementation's tests, so both agree on revision and secret semantics.
pub fn transition(
    integration: Option<Integration>,
    secrets: &mut Vec<IntegrationSecret>,
    operation: &Operation,
    now: DateTime<Utc>,
) -> Result<Integration, ApplyOutcome> {
    if let Some(current) = &integration {
        if operation.revision <= current.revision {
            return Err(ApplyOutcome::StaleRevision {
                current: current.revision,
            });
        }
    }
    let replacement = match &operation.mutation {
        Mutation::CreateIntegration {
            registration: Some(registration),
            provider,
            ..
        } => {
            let secret_added_later = crate::providers::adapter(*provider).secret_policy()
                == crate::providers::SecretPolicy::Optional;
            if registration.secret.is_none() && !secret_added_later {
                return Err(ApplyOutcome::MissingSecret);
            }
            registration
                .secret
                .as_ref()
                .map(|bytes| (bytes, Duration::zero()))
        }
        Mutation::PutSecret {
            ciphertext, grace, ..
        } => Some((ciphertext, *grace)),
        _ => None,
    };
    let mut next = match (&operation.mutation, integration) {
        (
            Mutation::CreateIntegration {
                community_host,
                provider,
                config,
                ..
            },
            None,
        ) => Integration {
            id: operation.integration_id,
            community_host: community_host.clone(),
            provider: *provider,
            config: config.clone(),
            revision: operation.revision,
            disabled_at: None,
            updated_at: now,
        },
        (Mutation::CreateIntegration { .. }, Some(_)) => return Err(ApplyOutcome::Conflict),
        (_, None) => return Err(ApplyOutcome::NotFound),
        (Mutation::ReplaceExpressions { expressions, .. }, Some(mut existing)) => {
            existing.config.expressions = expressions.clone();
            existing
        }
        (Mutation::PutSecret { .. }, Some(existing)) => existing,
        (Mutation::Disable, Some(mut existing)) => {
            existing.disabled_at = Some(now);
            existing
        }
        (Mutation::Enable, Some(mut existing)) => {
            existing.disabled_at = None;
            existing
        }
    };
    if matches!(
        operation.mutation,
        Mutation::CreateIntegration { .. } | Mutation::ReplaceExpressions { .. }
    ) && next.config.delivery_mode == DeliveryMode::CallerSelectsChannel
        && next.config.expressions.channel_expr.is_none()
    {
        return Err(ApplyOutcome::MissingChannelExpression);
    }
    let expressions = &next.config.expressions;
    match next.config.delivery_mode {
        DeliveryMode::CallerSelectsDm if expressions.recipient_pubkey_expr.is_none() => {
            return Err(ApplyOutcome::InvalidRoutingExpression(
                "recipient_pubkey_expr",
                "required for caller_selects_dm",
            ))
        }
        DeliveryMode::CallerSelectsDm if expressions.channel_expr.is_some() => {
            return Err(ApplyOutcome::InvalidRoutingExpression(
                "channel_expr",
                "unavailable for caller_selects_dm",
            ))
        }
        DeliveryMode::CallerSelectsChannel | DeliveryMode::ChannelSubscriptions
            if expressions.recipient_pubkey_expr.is_some() =>
        {
            return Err(ApplyOutcome::InvalidRoutingExpression(
                "recipient_pubkey_expr",
                "requires caller_selects_dm",
            ))
        }
        _ => {}
    }
    if let Some((ciphertext, grace)) = replacement {
        for secret in secrets.iter_mut().filter(|s| s.expires_at.is_none()) {
            secret.expires_at = Some(now + grace);
        }
        secrets.insert(
            0,
            IntegrationSecret {
                id: Uuid::new_v4(),
                integration_id: next.id,
                ciphertext: ciphertext.clone(),
                created_at: now,
                expires_at: None,
            },
        );
    }
    next.revision = operation.revision;
    next.updated_at = now;
    Ok(next)
}

/// A queued delivery the fan-out stage has leased, joined with its
/// integration's provider and message expressions. `attempts` already counts
/// this attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedDelivery {
    /// Resolved DM route kept across worker retries.
    pub dm_snapshot: Option<DmSnapshot>,
    /// Relay hosting the integration and its channel subscriptions.
    pub community_host: String,
    /// Source-agent bound by an owner registration.
    pub source_agent: Option<nostr::PublicKey>,
    /// Routing and rendering settings in the same snapshot as the claim.
    pub config: IntegrationConfig,
    pub integration_id: Uuid,
    pub delivery_id: String,
    pub provider: Provider,
    pub event_type: String,
    pub body: Vec<u8>,
    pub received_at: DateTime<Utc>,
    pub attempts: i32,
}

/// A rendered DM frozen before the first relay command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmSnapshot {
    /// Registered key that must open and post to the DM.
    pub author: nostr::PublicKey,
    /// Recipient selected from the verified webhook.
    pub recipient: nostr::PublicKey,
    /// Rendered message body.
    pub content: Arc<str>,
    /// Optional structured display data.
    pub data: Option<Arc<str>>,
    /// Grouping key to scope to the channel returned by the relay.
    pub group_key: Option<String>,
}

/// Terminal or deferred result of one attempt to send a message to a relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardOutcome {
    /// The relay stored the event.
    Accepted { event_id: String },
    /// The relay refused the event or the retry budget is spent.
    Failed {
        event_id: Option<String>,
        error: String,
    },
    /// Transient failure; the row stays queued until `next_attempt_at`.
    Retry {
        event_id: Option<String>,
        error: String,
        next_attempt_at: DateTime<Utc>,
        /// Use a fresh join ID on the next try after confirming an accepted join did not take effect.
        renew_join: bool,
    },
    /// The relay would now refuse `signed_at` as too old, and holds no event
    /// an earlier attempt sent. The row stays queued, due now, and its next
    /// claim signs with a fresh timestamp.
    Restamp { error: String },
}
