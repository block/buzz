//! In-memory reference store: the semantics the Postgres store must match.
use super::{
    initial_message_state, storable, transition, AppliedOperation, ApplyOutcome, ClaimedDelivery,
    ClaimedMessage, DeliveryPage, DeliveryState, DeliverySummary, FanoutCommit, FanoutOutcome,
    FollowUp, ForwardOutcome, InsertOutcome, Integration, IntegrationSecret, IntegrationView,
    MessageCounts, MessageGroup, MessageKey, NewDelivery, Operation, OutboxStore, OwnedIntegration,
    Store, StoreError, VerifiedOwner, NO_THREAD_GROUP,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;
use std::sync::Mutex;
use uuid::Uuid;

/// A delivery row as the memory store holds it; exposed for tests only.
#[derive(Clone, Debug)]
pub struct StoredDelivery {
    pub delivery: NewDelivery,
    pub state: DeliveryState,
    pub attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub completed_at: Option<DateTime<Utc>>,
}

impl StoredDelivery {
    fn summary(&self, messages: MessageCounts) -> DeliverySummary {
        DeliverySummary {
            delivery_id: self.delivery.delivery_id.clone(),
            event_type: self.delivery.event_type.clone(),
            state: self.state,
            attempts: self.attempts,
            received_at: self.delivery.received_at,
            completed_at: self.completed_at,
            last_error: self.last_error.clone(),
            messages,
        }
    }
}

/// A message row as the memory store holds it; exposed for tests only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMessage {
    /// Prepared event retained across a retry.
    pub signed_event: Option<nostr::Event>,
    required_author: Option<nostr::PublicKey>,
    group: Option<MessageGroup>,
    thread_group: Option<String>,
    pub mentions: Vec<nostr::PublicKey>,
    position: i64,
    pub channel_id: Uuid,
    pub content: String,
    pub data: Option<String>,
    pub state: DeliveryState,
    pub event_id: Option<String>,
    pub attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub received_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub signed_at: Option<DateTime<Utc>>,
    join_signed_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct GroupState {
    last_position: i64,
    root_event_id: Option<String>,
    last_signed_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct MemoryState {
    proofs: HashMap<nostr::EventId, DateTime<Utc>>,
    bindings: HashMap<nostr::PublicKey, Uuid>,
    owners: HashMap<Uuid, nostr::PublicKey>,
    groups: HashMap<String, GroupState>,
    integrations: HashMap<Uuid, Integration>,
    secrets: HashMap<Uuid, Vec<IntegrationSecret>>,
    operations: HashMap<Uuid, AppliedOperation>,
    deliveries: HashMap<(Uuid, String), StoredDelivery>,
    quotas: HashMap<Uuid, (i64, u32)>,
    messages: HashMap<MessageKey, StoredMessage>,
}

impl MemoryState {
    fn source_agent(&self, integration_id: Uuid) -> Option<nostr::PublicKey> {
        self.bindings
            .iter()
            .find_map(|(agent, id)| (*id == integration_id).then_some(*agent))
    }

    /// Whether a thread reply to `id` can still get a root: the group has one,
    /// or a queued message may yet become it.
    fn thread_group_can_start(&self, id: &str) -> bool {
        self.groups.get(id).is_some_and(|group| {
            group.root_event_id.is_some()
                || self.messages.values().any(|other| {
                    other.state == DeliveryState::Queued
                        && other.group.as_ref().is_some_and(|g| g.id == id)
                })
        })
    }

    fn message_counts(&self, integration_id: Uuid, delivery_id: &str) -> MessageCounts {
        let mut counts = MessageCounts::default();
        for (_, message) in self
            .messages
            .iter()
            .filter(|(k, _)| k.integration_id == integration_id && k.delivery_id == delivery_id)
        {
            match message.state {
                DeliveryState::Queued => counts.queued += 1,
                DeliveryState::Accepted => counts.accepted += 1,
                DeliveryState::Failed => counts.failed += 1,
            }
        }
        counts
    }
}

/// Reference store for tests. One lock gives every transition a single
/// linearization point, as a Postgres transaction does in production.
#[derive(Default)]
pub struct MemoryStore(Mutex<MemoryState>);

fn verifying_from(
    s: &MemoryState,
    integration_id: Uuid,
    now: DateTime<Utc>,
) -> Vec<IntegrationSecret> {
    s.secrets
        .get(&integration_id)
        .map(|secrets| {
            secrets
                .iter()
                .filter(|secret| secret.verifies_at(now))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl Store for MemoryStore {
    async fn consume_proof(
        &self,
        id: nostr::EventId,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        s.proofs
            .retain(|_, seen| *seen >= now - Duration::minutes(5));
        Ok(s.proofs.insert(id, now).is_none())
    }
    async fn ready(&self) -> Result<(), StoreError> {
        self.0
            .lock()
            .map(|_| ())
            .map_err(|_| StoreError::Unavailable(None))
    }

    async fn integration(&self, id: Uuid) -> Result<Option<Integration>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        Ok(s.integrations.get(&id).cloned())
    }

    async fn individual_binding(
        &self,
        id: Uuid,
        community: &str,
    ) -> Result<Option<VerifiedOwner>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let Some(&owner) = s.owners.get(&id).filter(|_| {
            s.integrations
                .get(&id)
                .is_some_and(|i| i.community_host == community)
        }) else {
            return Ok(None);
        };
        Ok(s.bindings.iter().find_map(|(agent, bound)| {
            (*bound == id).then_some(VerifiedOwner {
                agent: *agent,
                owner,
            })
        }))
    }

    async fn owned_integrations(
        &self,
        community: &str,
        owner: nostr::PublicKey,
        after: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<OwnedIntegration>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let mut result: Vec<_> = s
            .bindings
            .iter()
            .filter_map(|(&source_agent, &id)| {
                let integration = s.integrations.get(&id)?;
                (integration.community_host == community
                    && s.owners.get(&id) == Some(&owner)
                    && after.is_none_or(|cursor| id > cursor))
                .then(|| OwnedIntegration {
                    id,
                    source_agent,
                    provider: integration.provider,
                    revision: integration.revision,
                    config: integration.config.clone(),
                })
            })
            .collect();
        result.sort_by_key(|entry| entry.id);
        result.truncate(limit);
        Ok(result)
    }

    async fn delete_owned_integration(
        &self,
        id: Uuid,
        community: &str,
        owner: nostr::PublicKey,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        if !s
            .integrations
            .get(&id)
            .is_some_and(|entry| entry.community_host == community)
            || s.owners.get(&id) != Some(&owner)
        {
            return Ok(false);
        }
        s.integrations.remove(&id);
        s.quotas.remove(&id);
        s.secrets.remove(&id);
        s.owners.remove(&id);
        s.bindings.retain(|_, bound| *bound != id);
        for ((integration, _), delivery) in &mut s.deliveries {
            if *integration == id && delivery.state == DeliveryState::Queued {
                delivery.state = DeliveryState::Failed;
                delivery.next_attempt_at = None;
                delivery.completed_at = Some(now);
                delivery.last_error = Some("integration deleted".into());
            }
        }
        for (key, message) in &mut s.messages {
            if key.integration_id == id && message.state == DeliveryState::Queued {
                message.state = DeliveryState::Failed;
                message.next_attempt_at = None;
                message.completed_at = Some(now);
                message.last_error = Some("integration deleted".into());
            }
        }
        Ok(true)
    }

    async fn integration_with_secrets(
        &self,
        id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<(Integration, Vec<IntegrationSecret>)>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        Ok(s.integrations
            .get(&id)
            .cloned()
            .map(|integration| (integration, verifying_from(&s, id, now))))
    }

    async fn verifying_secrets(
        &self,
        integration_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<IntegrationSecret>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        Ok(verifying_from(&s, integration_id, now))
    }

    async fn applied_operation(
        &self,
        operation_id: Uuid,
    ) -> Result<Option<AppliedOperation>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        Ok(s.operations
            .get(&operation_id)
            .filter(|applied| s.integrations.contains_key(&applied.integration_id))
            .cloned())
    }

    async fn apply(
        &self,
        operation: Operation,
        now: DateTime<Utc>,
    ) -> Result<ApplyOutcome, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        if let Some(applied) = s.operations.get(&operation.operation_id) {
            return Ok(if !applied.matches(&operation) {
                ApplyOutcome::Conflict
            } else if s.integrations.contains_key(&applied.integration_id) {
                ApplyOutcome::Replayed(applied.clone())
            } else {
                ApplyOutcome::NotFound
            });
        }
        let mut secrets = s
            .secrets
            .get(&operation.integration_id)
            .cloned()
            .unwrap_or_default();
        let integration = s.integrations.get(&operation.integration_id).cloned();
        if let Err(outcome) = operation.check_target(integration.is_some()) {
            return Ok(outcome);
        }
        let binding = operation.verified_owner();
        if let Some(r) = binding {
            if s.bindings
                .get(&r.agent)
                .map_or(integration.is_some(), |id| *id != operation.integration_id)
                || operation.recorded_owner().is_some_and(|recorded| {
                    s.owners.get(&operation.integration_id) != Some(&recorded)
                })
            {
                return Ok(ApplyOutcome::BindingConflict);
            }
        }
        let next = match transition(integration, &mut secrets, &operation, now) {
            Ok(next) => next,
            Err(outcome) => return Ok(outcome),
        };
        let verifying: Vec<_> = secrets
            .iter()
            .filter(|x| x.verifies_at(now))
            .cloned()
            .collect();
        let response = serde_json::to_value(IntegrationView::new(&next, &verifying, now))
            .map_err(|_| StoreError::Unavailable(None))?;
        let applied = AppliedOperation {
            operation_id: operation.operation_id,
            integration_id: operation.integration_id,
            fingerprint: operation.fingerprint(),
            response,
            applied_at: now,
        };
        if let Some(r) = binding {
            s.bindings.insert(r.agent, next.id);
            s.owners.insert(next.id, r.owner);
        }
        s.integrations.insert(next.id, next);
        s.secrets.insert(operation.integration_id, secrets);
        s.operations.insert(operation.operation_id, applied.clone());
        Ok(ApplyOutcome::Applied(applied))
    }

    async fn admit_delivery(
        &self,
        delivery: NewDelivery,
        per_minute: u32,
    ) -> Result<InsertOutcome, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        if !s.integrations.contains_key(&delivery.integration_id) {
            return Ok(InsertOutcome::MissingIntegration);
        }
        let now = Utc::now();
        let valid_secret = s
            .secrets
            .get(&delivery.integration_id)
            .is_some_and(|secrets| {
                secrets
                    .iter()
                    .any(|secret| secret.id == delivery.secret_id && secret.verifies_at(now))
            });
        if !valid_secret {
            return Ok(InsertOutcome::InvalidSecret);
        }
        let minute = now.timestamp().div_euclid(60);
        let quota = s
            .quotas
            .entry(delivery.integration_id)
            .or_insert((minute, 0));
        if quota.0 != minute {
            *quota = (minute, 0);
        }
        if quota.1 >= per_minute {
            return Ok(InsertOutcome::RateLimited);
        }
        quota.1 += 1;
        let key = (delivery.integration_id, delivery.delivery_id.clone());
        if s.deliveries.contains_key(&key) {
            return Ok(InsertOutcome::Duplicate);
        }
        let next_attempt_at = Some(delivery.received_at);
        s.deliveries.insert(
            key,
            StoredDelivery {
                delivery,
                state: DeliveryState::Queued,
                attempts: 0,
                next_attempt_at,
                last_error: None,
                completed_at: None,
            },
        );
        Ok(InsertOutcome::Inserted)
    }

    async fn list_deliveries(
        &self,
        integration_id: Uuid,
        page: DeliveryPage,
    ) -> Result<Vec<DeliverySummary>, StoreError> {
        let s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let mut rows: Vec<_> = s
            .deliveries
            .values()
            .filter(|d| d.delivery.integration_id == integration_id)
            .filter(|d| page.state.is_none_or(|state| d.state == state))
            .filter(|d| {
                page.since
                    .is_none_or(|since| d.delivery.received_at > since)
            })
            .filter(|d| {
                page.before.as_ref().is_none_or(|before| {
                    (d.delivery.received_at, d.delivery.delivery_id.as_str())
                        < (before.received_at, before.delivery_id.as_str())
                })
            })
            .map(|d| d.summary(s.message_counts(integration_id, &d.delivery.delivery_id)))
            .collect();
        rows.sort_by(|a, b| {
            b.received_at
                .cmp(&a.received_at)
                .then_with(|| b.delivery_id.cmp(&a.delivery_id))
        });
        rows.truncate(page.limit);
        Ok(rows)
    }

    async fn claim_due(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedDelivery>, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let mut due: Vec<(Uuid, String)> = s
            .deliveries
            .iter()
            .filter(|(_, d)| d.state == DeliveryState::Queued)
            .filter(|(_, d)| d.next_attempt_at.is_some_and(|at| at <= now))
            .filter(|((id, delivery_id), d)| {
                s.integrations.get(id).is_none_or(|i| {
                    i.config.expressions.group_key_expr.is_none()
                        && i.config.expressions.thread_key_expr.is_none()
                }) || !s.deliveries.iter().any(|((other, other_id), older)| {
                    other == id
                        && older.state == DeliveryState::Queued
                        && (older.delivery.received_at, other_id)
                            < (d.delivery.received_at, delivery_id)
                })
            })
            .map(|(key, _)| key.clone())
            .collect();
        due.sort_by(|a, b| {
            let at = |key: &(Uuid, String)| s.deliveries[key].next_attempt_at;
            at(a).cmp(&at(b)).then_with(|| a.cmp(b))
        });
        due.truncate(limit);
        let mut claimed = Vec::with_capacity(due.len());
        for key in due {
            let Some(integration) = s.integrations.get(&key.0).cloned() else {
                continue;
            };
            let source_agent = s.source_agent(key.0);
            let Some(row) = s.deliveries.get_mut(&key) else {
                continue;
            };
            row.attempts += 1;
            row.next_attempt_at = Some(now + lease);
            claimed.push(ClaimedDelivery {
                community_host: integration.community_host,
                source_agent,
                integration_id: key.0,
                delivery_id: key.1.clone(),
                provider: integration.provider,
                config: integration.config,
                event_type: row.delivery.event_type.clone(),
                body: row.delivery.body.clone(),
                received_at: row.delivery.received_at,
                attempts: row.attempts,
            });
        }
        Ok(claimed)
    }
}

#[async_trait]
impl OutboxStore for MemoryStore {
    async fn complete_fanout(
        &self,
        integration_id: Uuid,
        delivery_id: &str,
        attempts: i32,
        outcome: FanoutOutcome,
        now: DateTime<Utc>,
    ) -> Result<FanoutCommit, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let Some(row) = s
            .deliveries
            .get_mut(&(integration_id, delivery_id.to_owned()))
            .filter(|row| row.state == DeliveryState::Queued && row.attempts == attempts)
        else {
            return Ok(FanoutCommit::Lost);
        };
        let (messages, required_author) = match outcome {
            FanoutOutcome::Failed(error) => {
                row.state = DeliveryState::Failed;
                row.completed_at = Some(now);
                row.next_attempt_at = None;
                row.last_error = Some(storable(&error));
                return Ok(FanoutCommit::Settled);
            }
            FanoutOutcome::Fanned { messages } => (messages, None),
            FanoutOutcome::Directed { message, author } => (vec![message], Some(author)),
        };
        row.state = DeliveryState::Accepted;
        row.completed_at = Some(now);
        row.next_attempt_at = None;
        row.last_error = None;
        row.delivery.body.clear();
        let received_at = row.delivery.received_at;
        for message in messages {
            let key = MessageKey {
                integration_id,
                delivery_id: delivery_id.to_owned(),
                subscription_id: message.subscription_id,
            };
            let (mut state, mut content, mut error) = initial_message_state(&message);
            if state == DeliveryState::Queued
                && message
                    .thread_group
                    .as_ref()
                    .is_some_and(|id| !s.thread_group_can_start(id))
            {
                (state, content, error) =
                    (DeliveryState::Failed, "", Some(NO_THREAD_GROUP.to_owned()));
            }
            let content = content.to_owned();
            let queued = state == DeliveryState::Queued;
            let group = message
                .group
                .clone()
                .filter(|_| state == DeliveryState::Queued);
            let position = group.as_ref().map_or(0, |group| {
                let group = s.groups.entry(group.id.clone()).or_default();
                group.last_position += 1;
                group.last_position
            });
            let stored = StoredMessage {
                signed_event: None,
                required_author,
                group,
                thread_group: message.thread_group.filter(|_| queued),
                mentions: if queued { message.mentions } else { Vec::new() },
                position,
                channel_id: message.channel_id,
                content,
                data: message
                    .data
                    .as_deref()
                    .filter(|_| state == DeliveryState::Queued)
                    .map(str::to_owned),
                state,
                event_id: None,
                attempts: 0,
                next_attempt_at: (state == DeliveryState::Queued).then_some(received_at),
                last_error: error,
                received_at,
                completed_at: (state != DeliveryState::Queued).then_some(now),
                signed_at: None,
                join_signed_at: None,
            };
            s.messages.entry(key).or_insert(stored);
        }
        Ok(FanoutCommit::Settled)
    }

    async fn claim_due_messages(
        &self,
        now: DateTime<Utc>,
        lease: Duration,
        limit: usize,
    ) -> Result<Vec<ClaimedMessage>, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let stuck: Vec<MessageKey> = s
            .messages
            .iter()
            .filter(|(_, m)| m.state == DeliveryState::Queued)
            .filter(|(_, m)| m.next_attempt_at.is_some_and(|at| at <= now))
            .filter(|(_, m)| {
                m.thread_group
                    .as_ref()
                    .is_some_and(|id| !s.thread_group_can_start(id))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stuck {
            if let Some(row) = s.messages.get_mut(&key) {
                row.state = DeliveryState::Failed;
                row.completed_at = Some(now);
                row.next_attempt_at = None;
                row.last_error = Some(NO_THREAD_GROUP.to_owned());
            }
        }
        let mut due: Vec<(Option<DateTime<Utc>>, MessageKey)> = s
            .messages
            .iter()
            .filter(|(_, m)| m.state == DeliveryState::Queued)
            .filter(|(_, m)| m.next_attempt_at.is_some_and(|at| at <= now))
            .filter(|(_, m)| {
                m.thread_group
                    .as_ref()
                    .is_none_or(|id| s.groups.get(id).is_some_and(|g| g.root_event_id.is_some()))
            })
            .filter(|(_, m)| {
                m.group.as_ref().is_none_or(|MessageGroup { id, action }| {
                    let blocked = s.messages.values().any(|other| {
                        other.state == DeliveryState::Queued
                            && other.position < m.position
                            && other.group.as_ref().is_some_and(|other| &other.id == id)
                    });
                    !blocked
                        && (*action == super::GroupKeyAction::ReplyInThread
                            || s.groups[id]
                                .last_signed_at
                                .is_none_or(|last| last.timestamp() < now.timestamp()))
                })
            })
            .map(|(key, m)| (m.next_attempt_at, key.clone()))
            .collect();
        due.sort();
        due.truncate(limit);
        let mut claimed = Vec::with_capacity(due.len());
        for (_, key) in due {
            let Some(host) = s
                .integrations
                .get(&key.integration_id)
                .map(|i| i.community_host.clone())
            else {
                continue;
            };
            let stored = &s.messages[&key];
            let follow_up = match (&stored.thread_group, &stored.group) {
                (Some(id), _) => match s.groups[id].root_event_id.clone() {
                    Some(root_event_id) => Some(FollowUp {
                        action: super::GroupKeyAction::ReplyInThread,
                        root_event_id,
                    }),
                    None => continue,
                },
                (None, Some(group)) => {
                    s.groups[&group.id]
                        .root_event_id
                        .clone()
                        .map(|root_event_id| FollowUp {
                            action: group.action,
                            root_event_id,
                        })
                }
                (None, None) => None,
            };
            let source_agent = s.source_agent(key.integration_id);
            let Some(row) = s.messages.get_mut(&key) else {
                continue;
            };
            row.attempts += 1;
            row.next_attempt_at = Some(now + lease);
            let signed_at = *row.signed_at.get_or_insert(now);
            claimed.push(ClaimedMessage {
                caller_selected: row.required_author.is_some(),
                signed_event: row.signed_event.clone(),
                required_author: row.required_author.or(source_agent),
                follow_up,
                mentions: row.mentions.clone(),
                community_host: host,
                channel_id: row.channel_id,
                content: row.content.clone(),
                data: row.data.clone(),
                received_at: row.received_at,
                attempts: row.attempts,
                signed_at,
                join_signed_at: row.join_signed_at,
                event_id: row.event_id.clone(),
                key,
            });
        }
        Ok(claimed)
    }

    async fn save_signed_event(
        &self,
        message: &ClaimedMessage,
        event: &nostr::Event,
    ) -> Result<bool, StoreError> {
        let mut state = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let Some(row) = state.messages.get_mut(&message.key).filter(|row| {
            row.state == DeliveryState::Queued
                && row.attempts == message.attempts
                && row.signed_at.is_some()
                && row.signed_event.is_none()
        }) else {
            return Ok(false);
        };
        row.signed_event = Some(event.clone());
        Ok(true)
    }

    async fn complete_message(
        &self,
        message: &ClaimedMessage,
        outcome: ForwardOutcome,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut s = self.0.lock().map_err(|_| StoreError::Unavailable(None))?;
        let Some(row) = s.messages.get_mut(&message.key).filter(|row| {
            row.state == DeliveryState::Queued
                && row.attempts == message.attempts
                && row.signed_at.is_some()
        }) else {
            return Ok(false);
        };
        match outcome {
            ForwardOutcome::Accepted { event_id } => {
                row.last_error = None;
                row.state = DeliveryState::Accepted;
                row.event_id = Some(event_id.clone());
                row.completed_at = Some(now);
                row.next_attempt_at = None;
                if let Some(MessageGroup { id, .. }) = row.group.clone() {
                    let group = s
                        .groups
                        .get_mut(&id)
                        .ok_or(StoreError::Invalid("missing message group"))?;
                    group.root_event_id.get_or_insert(event_id);
                    group.last_signed_at = Some(message.signed_at);
                }
            }
            ForwardOutcome::Failed { event_id, error } => {
                row.state = DeliveryState::Failed;
                row.event_id = event_id.or(row.event_id.take());
                row.completed_at = Some(now);
                row.next_attempt_at = None;
                row.last_error = Some(storable(&error));
            }
            ForwardOutcome::Retry {
                event_id,
                error,
                next_attempt_at,
                renew_join,
            } => {
                if renew_join {
                    row.join_signed_at = Some(next_attempt_at);
                }
                row.event_id = event_id.or(row.event_id.take());
                row.next_attempt_at = Some(next_attempt_at);
                row.last_error = Some(storable(&error));
            }
            ForwardOutcome::Restamp { error } => {
                row.event_id = None;
                row.signed_at = None;
                row.join_signed_at = None;
                row.signed_event = None;
                row.next_attempt_at = Some(now);
                row.last_error = Some(storable(&error));
            }
        }
        Ok(true)
    }
}

impl MemoryStore {
    /// Test seam: the stored message row.
    pub fn message(&self, key: &MessageKey) -> Option<StoredMessage> {
        self.0.lock().ok()?.messages.get(key).cloned()
    }

    /// Test seam: forget every message group, as retention does once a group
    /// is old and has nothing queued.
    pub fn expire_groups(&self) {
        if let Ok(mut state) = self.0.lock() {
            state.groups.clear();
        }
    }

    /// Test seam: the stored delivery row, payload included.
    pub fn delivery(&self, integration_id: Uuid, delivery_id: &str) -> Option<StoredDelivery> {
        self.0
            .lock()
            .ok()?
            .deliveries
            .get(&(integration_id, delivery_id.to_owned()))
            .cloned()
    }
}

#[cfg(test)]
mod tests;
